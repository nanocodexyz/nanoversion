use crate::address::PostgresAddress;
use crate::wire::{Connection, Outcome, Param, PostgresError, Step};
use crate::{Config, check_ref_name};
use nanoversion_core::{Hash, Namespace, ObjectStore, RefStore, StoreError};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS nv_object (namespace text NOT NULL, key bytea NOT NULL, bytes bytea NOT NULL, \
     PRIMARY KEY (namespace, key)); CREATE TABLE IF NOT EXISTS nv_ref (name text PRIMARY KEY, hash bytea NOT NULL)";
const SCHEMA_ATTEMPTS_MAX: u32 = 3;
const CODE_UNIQUE_VIOLATION: &str = "23505";
const CODE_DUPLICATE_TABLE: &str = "42P07";

const STMT_PUT: &str = "nv_put";
const STMT_PUT_MANY: &str = "nv_put_many";
const STMT_PUT_MANY_FRESH: &str = "nv_put_many_fresh";
const STMT_GET: &str = "nv_get";
const STMT_GET_MANY: &str = "nv_get_many";
const STMT_REF: &str = "nv_ref";
const STMT_REF_CREATE: &str = "nv_ref_create";
const STMT_REF_UPDATE: &str = "nv_ref_update";
const STMT_REF_LIST: &str = "nv_ref_list";

const PUT_SQL: &str = "INSERT INTO nv_object (namespace, key, bytes) VALUES ($1, $2, $3) ON CONFLICT DO NOTHING";
const PUT_MANY_SQL: &str =
    "INSERT INTO nv_object (namespace, key, bytes) SELECT * FROM UNNEST($1::text[], $2::bytea[], $3::bytea[]) ON CONFLICT DO NOTHING";
const PUT_MANY_FRESH_SQL: &str = "INSERT INTO nv_object (namespace, key, bytes) SELECT * FROM UNNEST($1::text[], $2::bytea[], $3::bytea[])";
const GET_SQL: &str = "SELECT bytes FROM nv_object WHERE namespace = $1 AND key = $2";
const GET_MANY_SQL: &str = "SELECT o.namespace, o.key, o.bytes FROM nv_object o JOIN UNNEST($1::text[], $2::bytea[]) AS t(n, k) ON o.namespace = t.n AND o.key = t.k";
const REF_SQL: &str = "SELECT hash FROM nv_ref WHERE name = $1";
const CREATE_SQL: &str = "INSERT INTO nv_ref (name, hash) VALUES ($1, $2) ON CONFLICT DO NOTHING";
const UPDATE_SQL: &str = "UPDATE nv_ref SET hash = $3 WHERE name = $1 AND hash = $2";
const LIST_SQL: &str = "SELECT name, hash FROM nv_ref WHERE starts_with(name, $1) ORDER BY name COLLATE \"C\" LIMIT $2";

thread_local! {
    static STAGED_PUTS: std::cell::RefCell<Vec<(u64, Vec<StagedPut>)>> = const { std::cell::RefCell::new(Vec::new()) };
}

static STORE_IDS: AtomicU64 = AtomicU64::new(0);

pub const PUT_BATCH_ROWS_MAX: usize = 1024;
pub const PUT_BATCH_BYTES_MAX: usize = 16 << 20;
pub const PUT_LEADERS_MAX: u32 = 16;
pub const PUT_COALESCE_WAIT_US: u64 = 150;
pub const PUT_LEADER_BACKLOG_MIN: usize = 128;

fn addressed(namespace: Namespace) -> bool {
    matches!(namespace, Namespace::Blob | Namespace::Tree | Namespace::Changeset)
}

type StagedPut = (Namespace, Hash, Vec<u8>);

fn take_staged(store: u64) -> Vec<StagedPut> {
    STAGED_PUTS.with(|cell| {
        let mut stores = cell.borrow_mut();
        let staged = match stores.iter().position(|(id, _)| *id == store) {
            Some(index) => stores.swap_remove(index).1,
            None => Vec::new(),
        };
        nanoversion_core::store::set_put_staged(!stores.is_empty());
        staged
    })
}

fn stage(store: u64, item: StagedPut) -> usize {
    STAGED_PUTS.with(|cell| {
        let mut stores = cell.borrow_mut();
        let index = match stores.iter().position(|(id, _)| *id == store) {
            Some(index) => index,
            None => {
                stores.push((store, Vec::new()));
                stores.len() - 1
            }
        };
        stores[index].1.push(item);
        nanoversion_core::store::set_put_staged(true);
        stores[index].1.len()
    })
}

fn has_staged(store: u64) -> bool {
    nanoversion_core::store::has_put_staged() && STAGED_PUTS.with(|cell| cell.borrow().iter().any(|(id, _)| *id == store))
}

fn pipelined(staged: &[StagedPut]) -> bool {
    !staged.is_empty()
        && staged.len() <= PUT_BATCH_ROWS_MAX
        && staged.iter().all(|(namespace, _, _)| addressed(*namespace))
        && staged.iter().map(|(_, _, bytes)| bytes.len()).sum::<usize>() <= PUT_BATCH_BYTES_MAX
}

#[derive(Clone, Copy)]
struct NamespacePrefix {
    bytes: [u8; 12],
    len: u8,
}

impl NamespacePrefix {
    fn of(namespace: Namespace) -> NamespacePrefix {
        let mut bytes = [0u8; 12];
        let static_str = match namespace {
            Namespace::Blob => Some("blob"),
            Namespace::Changeset => Some("changeset"),
            Namespace::Tree => Some("tree"),
            Namespace::Derived(_) => None,
        };
        if let Some(text) = static_str {
            let src = text.as_bytes();
            bytes[..src.len()].copy_from_slice(src);
            return NamespacePrefix {
                bytes,
                len: src.len() as u8,
            };
        }
        let Namespace::Derived(kind) = namespace else { unreachable!() };
        bytes[..8].copy_from_slice(b"derived-");
        let mut len = 8usize;
        if kind >= 100 {
            bytes[len] = b'0' + kind / 100;
            len += 1;
        }
        if kind >= 10 {
            bytes[len] = b'0' + (kind / 10) % 10;
            len += 1;
        }
        bytes[len] = b'0' + kind % 10;
        len += 1;
        NamespacePrefix { bytes, len: len as u8 }
    }

    fn as_str(&self) -> &str {
        std::str::from_utf8(&self.bytes[..usize::from(self.len)]).expect("ascii namespace prefix")
    }
}

pub struct PostgresStore {
    id: u64,
    address: PostgresAddress,
    config: Config,
    pool: Mutex<Pool>,
    available: Condvar,
    group: Mutex<Group>,
    group_ready: Condvar,
    put_active: Mutex<u32>,
    put_slot: Condvar,
}

#[derive(Default)]
struct Waiter {
    results: Mutex<Option<Vec<Result<(), StoreError>>>>,
    done: Condvar,
}

struct Queued {
    namespace: Namespace,
    key: Hash,
    bytes: Vec<u8>,
}

struct PendingBatch {
    items: Vec<Queued>,
    bytes_total: usize,
    waiter: Arc<Waiter>,
}

impl Default for PendingBatch {
    fn default() -> PendingBatch {
        PendingBatch {
            items: Vec::with_capacity(512),
            bytes_total: 0,
            waiter: Arc::new(Waiter::default()),
        }
    }
}

#[derive(Default)]
struct Group {
    batches: std::collections::VecDeque<PendingBatch>,
    total_queued: usize,
    leaders: u32,
}

struct Pool {
    idle: Vec<Connection>,
    open: u32,
}

struct Lease<'a> {
    store: &'a PostgresStore,
    connection: Option<Connection>,
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        let connection = self.connection.take().expect("lease holds a connection until drop");
        let mut pool = self.store.pool.lock().expect("postgres pool lock");
        if connection.broken {
            pool.open -= 1;
        } else {
            pool.idle.push(connection);
        }
        self.store.available.notify_one();
    }
}

impl Lease<'_> {
    fn query_prepared(&mut self, name: &'static str, sql: &str, params: &[Param], rows_max: u64) -> Result<Outcome, StoreError> {
        let connection = self.connection.as_mut().expect("lease holds a connection until drop");
        connection.query_prepared(name, sql, params, rows_max).map_err(store_error)
    }

    fn pipeline(&mut self, steps: &[Step]) -> Result<Vec<Outcome>, StoreError> {
        let connection = self.connection.as_mut().expect("lease holds a connection until drop");
        connection.pipeline(steps).map_err(store_error)
    }

    fn query_fresh(&mut self, params: &[Param]) -> Result<Option<Outcome>, StoreError> {
        let connection = self.connection.as_mut().expect("lease holds a connection until drop");
        match connection.query_prepared(STMT_PUT_MANY_FRESH, PUT_MANY_FRESH_SQL, params, 0) {
            Ok(outcome) => Ok(Some(outcome)),
            Err(PostgresError::Server { code, .. }) if code == CODE_UNIQUE_VIOLATION => Ok(None),
            Err(error) => Err(store_error(error)),
        }
    }

    fn pipeline_fresh(&mut self, steps: &[Step]) -> Result<Option<Vec<Outcome>>, StoreError> {
        let connection = self.connection.as_mut().expect("lease holds a connection until drop");
        match connection.pipeline(steps) {
            Ok(outcomes) => Ok(Some(outcomes)),
            Err(PostgresError::Server { code, .. }) if code == CODE_UNIQUE_VIOLATION => Ok(None),
            Err(error) => Err(store_error(error)),
        }
    }
}

impl PostgresStore {
    pub fn open(address: PostgresAddress, config: Config) -> Result<PostgresStore, PostgresError> {
        assert!(config.pool_connections_max > 0, "pool_connections_max must be positive");
        let mut connection = Connection::connect(&address, &config)?;
        for attempt in 1..=SCHEMA_ATTEMPTS_MAX {
            match connection.simple(SCHEMA) {
                Ok(()) => break,
                Err(PostgresError::Server { code, .. })
                    if attempt < SCHEMA_ATTEMPTS_MAX && (code == CODE_UNIQUE_VIOLATION || code == CODE_DUPLICATE_TABLE) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(PostgresStore {
            id: STORE_IDS.fetch_add(1, Ordering::Relaxed),
            address,
            config,
            pool: Mutex::new(Pool {
                idle: vec![connection],
                open: 1,
            }),
            available: Condvar::new(),
            group: Mutex::new(Group::default()),
            group_ready: Condvar::new(),
            put_active: Mutex::new(0),
            put_slot: Condvar::new(),
        })
    }

    fn put_grouped(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) -> Result<(), StoreError> {
        let (waiter, index, lead) = {
            let mut group = self.group.lock().expect("postgres group lock");
            let need_new = match group.batches.back() {
                None => true,
                Some(back) => {
                    back.items.len() >= PUT_BATCH_ROWS_MAX
                        || (!back.items.is_empty() && back.bytes_total + bytes.len() > PUT_BATCH_BYTES_MAX)
                }
            };
            if need_new {
                group.batches.push_back(PendingBatch::default());
            }
            let back = group.batches.back_mut().expect("batch present");
            let index = back.items.len();
            back.bytes_total += bytes.len();
            back.items.push(Queued {
                namespace,
                key: *key,
                bytes: bytes.to_vec(),
            });
            let waiter = Arc::clone(&back.waiter);
            group.total_queued += 1;
            if group.total_queued >= PUT_LEADER_BACKLOG_MIN {
                self.group_ready.notify_all();
            }
            let lead = group.leaders == 0 || (group.leaders < PUT_LEADERS_MAX && group.total_queued >= PUT_LEADER_BACKLOG_MIN);
            if lead {
                group.leaders += 1;
            }
            (waiter, index, lead)
        };
        if lead {
            self.lead();
        }
        let mut results = waiter.results.lock().expect("postgres waiter lock");
        while results.is_none() {
            results = waiter.done.wait(results).expect("postgres waiter lock");
        }
        results.as_ref().expect("waiter answered")[index].clone()
    }

    fn lead(&self) {
        loop {
            let batch = {
                let mut group = self.group.lock().expect("postgres group lock");
                if group.leaders == 1 && !group.batches.is_empty() && group.total_queued < PUT_LEADER_BACKLOG_MIN {
                    let deadline = Instant::now() + Duration::from_micros(PUT_COALESCE_WAIT_US);
                    while group.total_queued < PUT_LEADER_BACKLOG_MIN {
                        let now = Instant::now();
                        if now >= deadline {
                            break;
                        }
                        group = self.group_ready.wait_timeout(group, deadline - now).expect("postgres group lock").0;
                    }
                }
                let Some(_front) = group.batches.front() else {
                    group.leaders -= 1;
                    return;
                };
                if group.leaders > 1 && group.total_queued < PUT_LEADER_BACKLOG_MIN {
                    group.leaders -= 1;
                    return;
                }
                let batch = group.batches.pop_front().expect("front checked");
                group.total_queued -= batch.items.len();
                batch
            };
            let results = self.insert_batch(&batch.items);
            *batch.waiter.results.lock().expect("postgres waiter lock") = Some(results);
            batch.waiter.done.notify_all();
        }
    }

    fn insert_batch(&self, batch: &[Queued]) -> Vec<Result<(), StoreError>> {
        assert!(!batch.is_empty() && batch.len() <= PUT_BATCH_ROWS_MAX);
        let failed = |error: StoreError| batch.iter().map(|_| Err(error.clone())).collect();
        let mut lease = match self.acquire() {
            Ok(lease) => lease,
            Err(error) => return failed(error),
        };
        let objects: Vec<(Namespace, Hash, &[u8])> = batch
            .iter()
            .map(|queued| (queued.namespace, queued.key, queued.bytes.as_slice()))
            .collect();
        self.insert_chunk(&mut lease, &objects)
    }

    fn insert_chunk(&self, lease: &mut Lease, objects: &[(Namespace, Hash, &[u8])]) -> Vec<Result<(), StoreError>> {
        assert!(!objects.is_empty() && objects.len() <= PUT_BATCH_ROWS_MAX);
        let failed = |error: StoreError| objects.iter().map(|_| Err(error.clone())).collect();
        let prefixes: Vec<NamespacePrefix> = objects.iter().map(|(namespace, _, _)| NamespacePrefix::of(*namespace)).collect();
        let mut order: Vec<usize> = (0..objects.len()).collect();
        order.sort_by(|&left, &right| {
            (prefixes[left].as_str(), &objects[left].1.0[..]).cmp(&(prefixes[right].as_str(), &objects[right].1.0[..]))
        });
        let mut unique: Vec<usize> = Vec::with_capacity(order.len());
        let mut duplicate_conflict = false;
        for index in order {
            if let Some(&prev) = unique.last()
                && prefixes[prev].as_str() == prefixes[index].as_str()
                && objects[prev].1 == objects[index].1
            {
                if objects[prev].2 != objects[index].2 && !addressed(objects[index].0) {
                    duplicate_conflict = true;
                }
                continue;
            }
            unique.push(index);
        }
        let ns_arr: Vec<&str> = unique.iter().map(|&index| prefixes[index].as_str()).collect();
        let key_arr: Vec<&[u8]> = unique.iter().map(|&index| &objects[index].1.0[..]).collect();
        let val_arr: Vec<&[u8]> = unique.iter().map(|&index| objects[index].2).collect();
        let params = [Param::TextArray(&ns_arr), Param::BytesArray(&key_arr), Param::BytesArray(&val_arr)];
        let outcome = match lease.query_fresh(&params) {
            Ok(Some(outcome)) => outcome,
            Ok(None) => match lease.query_prepared(STMT_PUT_MANY, PUT_MANY_SQL, &params, 0) {
                Ok(outcome) => outcome,
                Err(error) => return failed(error),
            },
            Err(error) => return failed(error),
        };
        if outcome.affected == unique.len() as u64 && !duplicate_conflict {
            return objects.iter().map(|_| Ok(())).collect();
        }
        let existing_outcome = match lease.query_prepared(
            STMT_GET_MANY,
            GET_MANY_SQL,
            &[Param::TextArray(&ns_arr), Param::BytesArray(&key_arr)],
            unique.len() as u64,
        ) {
            Ok(outcome) => outcome,
            Err(error) => return failed(error),
        };
        let mut existing: BTreeMap<(Vec<u8>, [u8; 32]), Vec<u8>> = BTreeMap::new();
        for row in existing_outcome.rows {
            let mut columns = row.into_iter();
            if let (Some(Some(namespace)), Some(Some(key)), Some(Some(bytes))) = (columns.next(), columns.next(), columns.next())
                && let Ok(key) = <[u8; 32]>::try_from(key)
            {
                existing.insert((namespace, key), bytes);
            }
        }
        objects
            .iter()
            .zip(&prefixes)
            .map(
                |((namespace, key, bytes), prefix)| match existing.get(&(prefix.as_str().as_bytes().to_vec(), key.0)) {
                    Some(found) if found.as_slice() == *bytes || addressed(*namespace) => Ok(()),
                    _ => Err(StoreError::Corrupt {
                        namespace: *namespace,
                        key: *key,
                    }),
                },
            )
            .collect()
    }

    fn acquire(&self) -> Result<Lease<'_>, StoreError> {
        let deadline = Instant::now() + Duration::from_millis(self.config.pool_wait_ms);
        let mut pool = self.pool.lock().expect("postgres pool lock");
        loop {
            if let Some(connection) = pool.idle.pop() {
                return Ok(Lease {
                    store: self,
                    connection: Some(connection),
                });
            }
            if pool.open < self.config.pool_connections_max {
                pool.open += 1;
                drop(pool);
                return match Connection::connect(&self.address, &self.config) {
                    Ok(connection) => Ok(Lease {
                        store: self,
                        connection: Some(connection),
                    }),
                    Err(error) => {
                        self.pool.lock().expect("postgres pool lock").open -= 1;
                        self.available.notify_one();
                        Err(store_error(error))
                    }
                };
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(StoreError::Timeout {
                    what: format!(
                        "postgres pool of pool_connections_max {} busy past pool_wait_ms {}",
                        self.config.pool_connections_max, self.config.pool_wait_ms
                    ),
                });
            }
            pool = self.available.wait_timeout(pool, deadline - now).expect("postgres pool lock").0;
        }
    }

    fn read_object(&self, lease: &mut Lease, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        let prefix = NamespacePrefix::of(namespace);
        let outcome = lease.query_prepared(STMT_GET, GET_SQL, &[Param::Text(prefix.as_str()), Param::Bytes(&key.0)], 1)?;
        let Some(row) = outcome.rows.into_iter().next() else {
            return Ok(None);
        };
        let bytes = column(row, 0)?;
        if bytes.len() as u64 > self.config.object_bytes_max {
            return Err(StoreError::Protocol {
                what: format!(
                    "object of {} bytes over object_bytes_max {}",
                    bytes.len(),
                    self.config.object_bytes_max
                ),
            });
        }
        Ok(Some(bytes))
    }
}

impl PostgresStore {
    fn flush_staged(&self, extra: Option<(Namespace, Hash, &[u8])>) -> Result<(), StoreError> {
        let staged = take_staged(self.id);
        if staged.is_empty() {
            return match extra {
                Some((namespace, key, bytes)) => self.put_single_direct(namespace, &key, bytes),
                None => Ok(()),
            };
        }
        let mut refs: Vec<(Namespace, Hash, &[u8])> = Vec::with_capacity(staged.len() + usize::from(extra.is_some()));
        for (namespace, key, bytes) in &staged {
            refs.push((*namespace, *key, bytes.as_slice()));
        }
        if let Some(item) = extra {
            refs.push(item);
        }
        self.put_many_direct(&refs)
    }

    fn put_single_direct(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) -> Result<(), StoreError> {
        if bytes.len() <= PUT_BATCH_BYTES_MAX {
            return self.put_grouped(namespace, key, bytes);
        }
        let mut lease = self.acquire()?;
        let prefix = NamespacePrefix::of(namespace);
        let outcome = lease.query_prepared(
            STMT_PUT,
            PUT_SQL,
            &[Param::Text(prefix.as_str()), Param::Bytes(&key.0), Param::Bytes(bytes)],
            0,
        )?;
        if outcome.affected == 1 {
            return Ok(());
        }
        match self.read_object(&mut lease, namespace, key)? {
            Some(existing) if existing == bytes || addressed(namespace) => Ok(()),
            _ => Err(StoreError::Corrupt { namespace, key: *key }),
        }
    }

    fn put_and_swap(&self, staged: &[StagedPut], name: &str, expected: Option<Hash>, new: Hash) -> Result<bool, StoreError> {
        assert!(pipelined(staged));
        let prefixes: Vec<NamespacePrefix> = staged.iter().map(|(namespace, _, _)| NamespacePrefix::of(*namespace)).collect();
        let mut order: Vec<usize> = (0..staged.len()).collect();
        order.sort_by(|&left, &right| {
            (prefixes[left].as_str(), &staged[left].1.0[..]).cmp(&(prefixes[right].as_str(), &staged[right].1.0[..]))
        });
        order.dedup_by(|later, earlier| prefixes[*later].as_str() == prefixes[*earlier].as_str() && staged[*later].1 == staged[*earlier].1);
        let ns_arr: Vec<&str> = order.iter().map(|&index| prefixes[index].as_str()).collect();
        let key_arr: Vec<&[u8]> = order.iter().map(|&index| &staged[index].1.0[..]).collect();
        let val_arr: Vec<&[u8]> = order.iter().map(|&index| staged[index].2.as_slice()).collect();
        let put_params = [Param::TextArray(&ns_arr), Param::BytesArray(&key_arr), Param::BytesArray(&val_arr)];
        let swap_params: Vec<Param> = match &expected {
            None => vec![Param::Text(name), Param::Bytes(&new.0)],
            Some(expected) => vec![Param::Text(name), Param::Bytes(&expected.0), Param::Bytes(&new.0)],
        };
        let (swap_name, swap_sql) = match expected {
            None => (STMT_REF_CREATE, CREATE_SQL),
            Some(_) => (STMT_REF_UPDATE, UPDATE_SQL),
        };
        let steps = |name: &'static str, sql: &'static str| {
            [
                Step {
                    name,
                    sql,
                    params: &put_params,
                    rows_max: 0,
                },
                Step {
                    name: swap_name,
                    sql: swap_sql,
                    params: &swap_params,
                    rows_max: 0,
                },
            ]
        };
        let mut lease = self.acquire()?;
        let outcomes = match lease.pipeline_fresh(&steps(STMT_PUT_MANY_FRESH, PUT_MANY_FRESH_SQL))? {
            Some(outcomes) => outcomes,
            None => lease.pipeline(&steps(STMT_PUT_MANY, PUT_MANY_SQL))?,
        };
        assert!(outcomes.len() == 2);
        assert!(outcomes[0].affected <= order.len() as u64);
        assert!(outcomes[1].affected <= 1, "a ref name is a primary key");
        Ok(outcomes[1].affected == 1)
    }

    fn put_many_direct(&self, objects: &[(Namespace, Hash, &[u8])]) -> Result<(), StoreError> {
        if objects.is_empty() {
            return Ok(());
        }
        {
            let mut active = self.put_active.lock().expect("postgres put slot lock");
            while *active >= PUT_LEADERS_MAX {
                active = self.put_slot.wait(active).expect("postgres put slot lock");
            }
            *active += 1;
        }
        struct PutSlotGuard<'a>(&'a PostgresStore);
        impl Drop for PutSlotGuard<'_> {
            fn drop(&mut self) {
                let mut active = self.0.put_active.lock().expect("postgres put slot lock");
                *active -= 1;
                self.0.put_slot.notify_one();
            }
        }
        let _guard = PutSlotGuard(self);
        let mut lease = self.acquire()?;
        let mut start = 0usize;
        while start < objects.len() {
            let mut end = start;
            let mut bytes_total = 0usize;
            while end < objects.len() && end - start < PUT_BATCH_ROWS_MAX {
                let len = objects[end].2.len();
                if end > start && bytes_total + len > PUT_BATCH_BYTES_MAX {
                    break;
                }
                bytes_total += len;
                end += 1;
            }
            for result in self.insert_chunk(&mut lease, &objects[start..end]) {
                result?;
            }
            start = end;
        }
        Ok(())
    }
}

impl ObjectStore for PostgresStore {
    fn put(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) -> Result<(), StoreError> {
        if nanoversion_core::store::is_put_batching() && !matches!(namespace, Namespace::Derived(200)) && bytes.len() <= PUT_BATCH_BYTES_MAX
        {
            if stage(self.id, (namespace, *key, bytes.to_vec())) >= PUT_BATCH_ROWS_MAX {
                return self.flush_staged(None);
            }
            return Ok(());
        }
        if has_staged(self.id) {
            return self.flush_staged(Some((namespace, *key, bytes)));
        }
        self.put_single_direct(namespace, key, bytes)
    }

    fn put_many(&self, objects: &[(Namespace, Hash, &[u8])]) -> Result<(), StoreError> {
        if objects.is_empty() {
            if has_staged(self.id) {
                return self.flush_staged(None);
            }
            return Ok(());
        }
        if has_staged(self.id) {
            self.flush_staged(None)?;
        }
        if objects.len() == 1 {
            let (namespace, key, bytes) = objects[0];
            return self.put_single_direct(namespace, &key, bytes);
        }
        self.put_many_direct(objects)
    }

    fn get(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        if has_staged(self.id) {
            self.flush_staged(None)?;
        }
        let mut lease = self.acquire()?;
        self.read_object(&mut lease, namespace, key)
    }
}

impl RefStore for PostgresStore {
    fn get_ref(&self, name: &str) -> Result<Option<Hash>, StoreError> {
        check_ref_name(name, &self.config)?;
        let mut lease = self.acquire()?;
        let outcome = lease.query_prepared(STMT_REF, REF_SQL, &[Param::Text(name)], 1)?;
        match outcome.rows.into_iter().next() {
            None => Ok(None),
            Some(row) => Ok(Some(hash_column(row, 0)?)),
        }
    }
    fn compare_and_swap(&self, name: &str, expected: Option<Hash>, new: Hash) -> Result<bool, StoreError> {
        check_ref_name(name, &self.config)?;
        if has_staged(self.id) {
            let staged = take_staged(self.id);
            if pipelined(&staged) {
                return self.put_and_swap(&staged, name, expected, new);
            }
            let refs: Vec<(Namespace, Hash, &[u8])> = staged
                .iter()
                .map(|(namespace, key, bytes)| (*namespace, *key, bytes.as_slice()))
                .collect();
            self.put_many_direct(&refs)?;
        }
        let mut lease = self.acquire()?;
        let outcome = match expected {
            None => lease.query_prepared(STMT_REF_CREATE, CREATE_SQL, &[Param::Text(name), Param::Bytes(&new.0)], 0)?,
            Some(expected) => lease.query_prepared(
                STMT_REF_UPDATE,
                UPDATE_SQL,
                &[Param::Text(name), Param::Bytes(&expected.0), Param::Bytes(&new.0)],
                0,
            )?,
        };
        assert!(outcome.affected <= 1, "a ref name is a primary key");
        Ok(outcome.affected == 1)
    }
    fn list_refs(&self, prefix: &str) -> Result<Vec<(String, Hash)>, StoreError> {
        let mut lease = self.acquire()?;
        let limit = i64::try_from(self.config.refs_listed_max + 1).expect("refs_listed_max fits i64");
        let outcome = lease.query_prepared(
            STMT_REF_LIST,
            LIST_SQL,
            &[Param::Text(prefix), Param::Int8(limit)],
            self.config.refs_listed_max + 1,
        )?;
        if outcome.rows.len() as u64 > self.config.refs_listed_max {
            return Err(StoreError::Protocol {
                what: format!("refs under {prefix:?} over refs_listed_max {}", self.config.refs_listed_max),
            });
        }
        let mut refs = Vec::with_capacity(outcome.rows.len());
        for row in outcome.rows {
            let name = String::from_utf8(column(row.clone(), 0)?).map_err(|_| protocol("ref name is not utf-8"))?;
            refs.push((name, hash_column(row, 1)?));
        }
        assert!(refs.is_sorted_by(|left, right| left.0 < right.0), "refs listed in byte order");
        Ok(refs)
    }
}

fn column(row: Vec<Option<Vec<u8>>>, index: usize) -> Result<Vec<u8>, StoreError> {
    row.into_iter().nth(index).flatten().ok_or_else(|| protocol("missing column"))
}

fn hash_column(row: Vec<Option<Vec<u8>>>, index: usize) -> Result<Hash, StoreError> {
    let bytes = column(row, index)?;
    let hash: [u8; 32] = bytes.try_into().map_err(|_| protocol("ref hash is not 32 bytes"))?;
    Ok(Hash(hash))
}

fn protocol(what: &str) -> StoreError {
    StoreError::Protocol { what: what.to_string() }
}

fn store_error(error: PostgresError) -> StoreError {
    match error {
        PostgresError::Io {
            kind: std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock,
            what,
        } => StoreError::Timeout {
            what: format!("postgres {what}"),
        },
        PostgresError::Io { what, .. } => StoreError::Unavailable {
            what: format!("postgres {what}"),
        },
        PostgresError::Server { code, message, .. } if code.starts_with("08") || code.starts_with("57P") || code == "53300" => {
            StoreError::Unavailable {
                what: format!("postgres {code}: {message}"),
            }
        }
        PostgresError::Server { severity, code, message } => StoreError::Protocol {
            what: format!("postgres {severity} {code}: {message}"),
        },
        PostgresError::Protocol { what } => StoreError::Protocol {
            what: format!("postgres {what}"),
        },
        PostgresError::Unsupported { what } => StoreError::Protocol {
            what: format!("postgres unsupported: {what}"),
        },
        PostgresError::Authentication { what } => StoreError::Protocol {
            what: format!("postgres authentication: {what}"),
        },
    }
}
