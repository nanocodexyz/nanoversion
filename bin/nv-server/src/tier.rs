use nanoversion_core::{Hash, Namespace, StoreError};
use nanoversion_protocol::wire::namespace_parse;
use nanoversion_protocol::{ObjectSource, RemoteRepo};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

type Key = (Namespace, Hash);
type Fetched = Result<Option<Vec<u8>>, StoreError>;

#[derive(Default)]
pub struct Counters {
    pub hits: AtomicU64,
    pub misses: AtomicU64,
    pub coalesced: AtomicU64,
    pub served_objects: AtomicU64,
    pub served_bytes: AtomicU64,
    pub upstream_objects: AtomicU64,
    pub upstream_bytes: AtomicU64,
}

impl Counters {
    pub fn add(counter: &AtomicU64, value: u64) {
        counter.fetch_add(value, Ordering::Relaxed);
    }
    pub fn lines(&self) -> String {
        let read = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        format!(
            "hits {}\nmisses {}\ncoalesced {}\nserved_objects {}\nserved_bytes {}\nupstream_objects {}\nupstream_bytes {}\n",
            read(&self.hits),
            read(&self.misses),
            read(&self.coalesced),
            read(&self.served_objects),
            read(&self.served_bytes),
            read(&self.upstream_objects),
            read(&self.upstream_bytes)
        )
    }
}

pub struct Usage {
    pub objects: u64,
    pub bytes: u64,
    pub bytes_max: u64,
    pub evictions: u64,
}

pub trait Cache: Send + Sync {
    fn lookup(&self, namespace: Namespace, key: &Hash) -> Option<Vec<u8>>;
    fn insert(&self, namespace: Namespace, key: &Hash, bytes: &[u8]);
    fn usage(&self) -> Usage;
}

struct Lru<V> {
    entries: BTreeMap<Key, (u64, u64, V)>,
    order: BTreeMap<u64, Key>,
    tick: u64,
    bytes: u64,
    bytes_max: u64,
    evictions: u64,
}

impl<V: Clone> Lru<V> {
    fn new(bytes_max: u64) -> Self {
        Lru {
            entries: BTreeMap::new(),
            order: BTreeMap::new(),
            tick: 0,
            bytes: 0,
            bytes_max,
            evictions: 0,
        }
    }

    fn touch(&mut self, key: &Key) -> Option<V> {
        self.tick += 1;
        let tick = self.tick;
        let (_, last, value) = self.entries.get_mut(key)?;
        self.order.remove(last);
        *last = tick;
        self.order.insert(tick, *key);
        Some(value.clone())
    }

    fn remove(&mut self, key: &Key) {
        if let Some((bytes, tick, _)) = self.entries.remove(key) {
            self.order.remove(&tick);
            self.bytes -= bytes;
        }
    }

    fn admit(&mut self, key: Key, bytes: u64, value: V) -> Vec<Key> {
        let mut evicted = Vec::new();
        if bytes > self.bytes_max || self.entries.contains_key(&key) {
            return evicted;
        }
        while self.bytes + bytes > self.bytes_max {
            let (_, oldest) = self.order.pop_first().expect("bytes in use means an entry to evict");
            let (oldest_bytes, _, _) = self.entries.remove(&oldest).expect("order and entries agree");
            self.bytes -= oldest_bytes;
            self.evictions += 1;
            evicted.push(oldest);
        }
        self.tick += 1;
        self.order.insert(self.tick, key);
        self.entries.insert(key, (bytes, self.tick, value));
        self.bytes += bytes;
        assert!(self.bytes <= self.bytes_max);
        assert_eq!(self.order.len(), self.entries.len());
        evicted
    }

    fn usage(&self) -> Usage {
        Usage {
            objects: self.entries.len() as u64,
            bytes: self.bytes,
            bytes_max: self.bytes_max,
            evictions: self.evictions,
        }
    }
}

pub struct MemoryCache {
    lru: Mutex<Lru<Arc<[u8]>>>,
}

impl MemoryCache {
    pub fn new(bytes_max: u64) -> Self {
        MemoryCache {
            lru: Mutex::new(Lru::new(bytes_max)),
        }
    }
}

impl Cache for MemoryCache {
    fn lookup(&self, namespace: Namespace, key: &Hash) -> Option<Vec<u8>> {
        let bytes = self.lru.lock().expect("cache lock").touch(&(namespace, *key))?;
        Some(bytes.to_vec())
    }
    fn insert(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) {
        let _ = self
            .lru
            .lock()
            .expect("cache lock")
            .admit((namespace, *key), bytes.len() as u64, Arc::from(bytes));
    }
    fn usage(&self) -> Usage {
        self.lru.lock().expect("cache lock").usage()
    }
}

pub struct DiskCache {
    root: PathBuf,
    lru: Mutex<Lru<()>>,
    temporary: AtomicU64,
}

impl DiskCache {
    pub fn open(root: PathBuf, bytes_max: u64) -> Result<DiskCache, String> {
        let cache = DiskCache {
            root,
            lru: Mutex::new(Lru::new(bytes_max)),
            temporary: AtomicU64::new(0),
        };
        let temporary = cache.root.join("tmp");
        let _ = std::fs::remove_dir_all(&temporary);
        std::fs::create_dir_all(&temporary).map_err(|error| format!("create {}: {error}", temporary.display()))?;
        let mut found = Vec::new();
        for directory in std::fs::read_dir(&cache.root).map_err(|error| format!("read {}: {error}", cache.root.display()))? {
            let directory = directory.map_err(|error| format!("read dir: {error}"))?;
            let Some(namespace) = directory.file_name().to_str().and_then(namespace_parse) else {
                continue;
            };
            for file in std::fs::read_dir(directory.path()).map_err(|error| format!("read dir: {error}"))? {
                let file = file.map_err(|error| format!("read dir: {error}"))?;
                let key = file.file_name().to_str().and_then(|name| Hash::from_hex(name).ok());
                let bytes = file.metadata().map(|metadata| metadata.len());
                if let (Some(key), Ok(bytes)) = (key, bytes) {
                    found.push(((namespace, key), bytes));
                }
            }
        }
        found.sort();
        for (key, bytes) in found {
            cache.admit(key, bytes);
        }
        Ok(cache)
    }

    fn path(&self, key: &Key) -> PathBuf {
        self.root.join(key.0.prefix()).join(key.1.to_hex())
    }

    fn admit(&self, key: Key, bytes: u64) {
        let evicted = self.lru.lock().expect("cache lock").admit(key, bytes, ());
        for old in evicted {
            let _ = std::fs::remove_file(self.path(&old));
        }
    }
}

impl Cache for DiskCache {
    fn lookup(&self, namespace: Namespace, key: &Hash) -> Option<Vec<u8>> {
        let key = (namespace, *key);
        self.lru.lock().expect("cache lock").touch(&key)?;
        match std::fs::read(self.path(&key)) {
            Ok(bytes) => Some(bytes),
            Err(_) => {
                self.lru.lock().expect("cache lock").remove(&key);
                None
            }
        }
    }
    fn insert(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) {
        let key = (namespace, *key);
        if bytes.len() as u64 > self.lru.lock().expect("cache lock").bytes_max {
            return;
        }
        let path = self.path(&key);
        let temporary = self
            .root
            .join("tmp")
            .join(self.temporary.fetch_add(1, Ordering::Relaxed).to_string());
        let parent = path.parent().expect("object path has a namespace directory");
        let written = std::fs::create_dir_all(parent)
            .and_then(|()| std::fs::write(&temporary, bytes))
            .and_then(|()| std::fs::rename(&temporary, &path));
        if written.is_ok() {
            self.admit(key, bytes.len() as u64);
        }
    }
    fn usage(&self) -> Usage {
        self.lru.lock().expect("cache lock").usage()
    }
}

struct Flight {
    done: Mutex<Option<Fetched>>,
    ready: Condvar,
}

impl Flight {
    fn wait(&self) -> Fetched {
        let mut done = self.done.lock().expect("flight lock");
        while done.is_none() {
            done = self.ready.wait(done).expect("flight lock");
        }
        done.clone().expect("flight finished")
    }
}

pub struct Tier<C> {
    pub cache: C,
    pub upstream: RemoteRepo,
    pub counters: Counters,
    flights: Mutex<BTreeMap<Key, Arc<Flight>>>,
}

impl<C: Cache> Tier<C> {
    pub fn new(cache: C, upstream: RemoteRepo) -> Self {
        Tier {
            cache,
            upstream,
            counters: Counters::default(),
            flights: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn stats(&self) -> String {
        let usage = self.cache.usage();
        format!(
            "{}cached_objects {}\ncached_bytes {}\nbytes_max {}\nevictions {}\n",
            self.counters.lines(),
            usage.objects,
            usage.bytes,
            usage.bytes_max,
            usage.evictions
        )
    }

    fn claim(&self, key: Key) -> (Arc<Flight>, bool) {
        let mut flights = self.flights.lock().expect("flights lock");
        if let Some(flight) = flights.get(&key) {
            return (Arc::clone(flight), false);
        }
        let flight = Arc::new(Flight {
            done: Mutex::new(None),
            ready: Condvar::new(),
        });
        flights.insert(key, Arc::clone(&flight));
        (flight, true)
    }

    fn finish(&self, key: Key, flight: &Flight, fetched: Fetched) {
        if let Ok(Some(bytes)) = &fetched {
            Counters::add(&self.counters.upstream_objects, 1);
            Counters::add(&self.counters.upstream_bytes, bytes.len() as u64);
            self.cache.insert(key.0, &key.1, bytes);
        }
        *flight.done.lock().expect("flight lock") = Some(fetched);
        flight.ready.notify_all();
        self.flights.lock().expect("flights lock").remove(&key);
    }

    fn served(&self, found: &Option<Vec<u8>>) {
        if let Some(bytes) = found {
            Counters::add(&self.counters.served_objects, 1);
            Counters::add(&self.counters.served_bytes, bytes.len() as u64);
        }
    }
}

impl<C: Cache> ObjectSource for Tier<C> {
    fn get(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        let found = self.get_many(&[(namespace, *key)])?;
        Ok(found.into_iter().next().expect("one answer per want"))
    }

    fn get_many(&self, wants: &[(Namespace, Hash)]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        let mut answers: Vec<Option<Option<Vec<u8>>>> = vec![None; wants.len()];
        let mut led = Vec::new();
        let mut waiting = Vec::new();
        for (index, want) in wants.iter().enumerate() {
            if let Some(bytes) = self.cache.lookup(want.0, &want.1) {
                Counters::add(&self.counters.hits, 1);
                answers[index] = Some(Some(bytes));
                continue;
            }
            let (flight, leader) = self.claim(*want);
            if leader {
                led.push((index, flight));
            } else {
                Counters::add(&self.counters.coalesced, 1);
                waiting.push((index, flight));
            }
        }
        if !led.is_empty() {
            Counters::add(&self.counters.misses, led.len() as u64);
            let batch: Vec<Key> = led.iter().map(|(index, _)| wants[*index]).collect();
            let fetched = self.upstream.get_many(&batch);
            for (position, (index, flight)) in led.iter().enumerate() {
                let one = match &fetched {
                    Ok(found) => Ok(found[position].clone()),
                    Err(error) => Err(error.clone()),
                };
                if let Ok(found) = &one {
                    answers[*index] = Some(found.clone());
                }
                self.finish(wants[*index], flight, one);
            }
            fetched?;
        }
        for (index, flight) in waiting {
            answers[index] = Some(flight.wait()?);
        }
        let answers: Vec<Option<Vec<u8>>> = answers.into_iter().map(|answer| answer.expect("every want answered")).collect();
        answers.iter().for_each(|found| self.served(found));
        Ok(answers)
    }
}
