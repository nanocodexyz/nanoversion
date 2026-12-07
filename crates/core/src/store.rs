use crate::hash::Hash;
use std::collections::{BTreeMap, HashMap};
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

pub const MEMORY_SHARDS_COUNT: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Namespace {
    Blob,
    Changeset,
    Tree,
    Derived(u8),
}

impl Namespace {
    pub fn prefix(self) -> String {
        match self {
            Namespace::Blob => "blob".to_string(),
            Namespace::Changeset => "changeset".to_string(),
            Namespace::Tree => "tree".to_string(),
            Namespace::Derived(kind) => format!("derived-{kind}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreError {
    Unavailable { what: String },
    Timeout { what: String },
    Corrupt { namespace: Namespace, key: Hash },
    Protocol { what: String },
}

pub trait ObjectStore: Send + Sync {
    fn put(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) -> Result<(), StoreError>;
    fn put_many(&self, objects: &[(Namespace, Hash, &[u8])]) -> Result<(), StoreError> {
        let Some(((namespace, key, bytes), rest)) = objects.split_last() else {
            return Ok(());
        };
        if !rest.is_empty() {
            let _batch = enter_put_batch();
            for (namespace, key, bytes) in rest {
                self.put(*namespace, key, bytes)?;
            }
        }
        self.put(*namespace, key, bytes)
    }
    fn get(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError>;
    fn put_delta(&self, namespace: Namespace, key: &Hash, bytes: &[u8], base: &Hash) -> Result<(), StoreError> {
        assert_ne!(key, base, "an object is not its own delta base");
        self.put(namespace, key, bytes)
    }
    fn get_frame(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        Ok(self.get(namespace, key)?.map(|bytes| crate::frame::raw(&bytes)))
    }
}

pub trait RefStore: Send + Sync {
    fn get_ref(&self, name: &str) -> Result<Option<Hash>, StoreError>;
    fn compare_and_swap(&self, name: &str, expected: Option<Hash>, new: Hash) -> Result<bool, StoreError>;
    fn list_refs(&self, prefix: &str) -> Result<Vec<(String, Hash)>, StoreError>;
}

#[derive(Default, Clone)]
pub struct MemoryStore {
    inner: Arc<MemoryInner>,
}

#[derive(Default)]
pub struct KeyHasher {
    state: u64,
}

impl Hasher for KeyHasher {
    fn finish(&self) -> u64 {
        self.state
    }
    fn write(&mut self, bytes: &[u8]) {
        if let Some(prefix) = bytes.first_chunk::<8>() {
            self.state ^= u64::from_le_bytes(*prefix);
            return;
        }
        for byte in bytes {
            self.state = self.state.rotate_left(8) ^ u64::from(*byte);
        }
    }
}

pub type KeyHashed = BuildHasherDefault<KeyHasher>;

type ObjectMap = HashMap<(Namespace, Hash), Arc<[u8]>, KeyHashed>;

struct MemoryInner {
    shards: Vec<RwLock<ObjectMap>>,
    refs: Mutex<BTreeMap<String, Hash>>,
    puts: AtomicU64,
    gets: AtomicU64,
    bytes_put: AtomicU64,
    bytes_got: AtomicU64,
}

impl Default for MemoryInner {
    fn default() -> Self {
        MemoryInner {
            shards: (0..MEMORY_SHARDS_COUNT).map(|_| RwLock::new(ObjectMap::default())).collect(),
            refs: Mutex::new(BTreeMap::new()),
            puts: AtomicU64::new(0),
            gets: AtomicU64::new(0),
            bytes_put: AtomicU64::new(0),
            bytes_got: AtomicU64::new(0),
        }
    }
}

impl MemoryInner {
    fn shard(&self, key: &Hash) -> &RwLock<ObjectMap> {
        &self.shards[key.0[0] as usize % MEMORY_SHARDS_COUNT]
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StoreCounters {
    pub puts: u64,
    pub gets: u64,
    pub bytes_put: u64,
    pub bytes_got: u64,
    pub objects: u64,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn counters(&self) -> StoreCounters {
        StoreCounters {
            puts: self.inner.puts.load(Ordering::Relaxed),
            gets: self.inner.gets.load(Ordering::Relaxed),
            bytes_put: self.inner.bytes_put.load(Ordering::Relaxed),
            bytes_got: self.inner.bytes_got.load(Ordering::Relaxed),
            objects: self
                .inner
                .shards
                .iter()
                .map(|shard| shard.read().expect("memory store lock").len() as u64)
                .sum(),
        }
    }
}

impl ObjectStore for MemoryStore {
    fn put(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) -> Result<(), StoreError> {
        self.inner.puts.fetch_add(1, Ordering::Relaxed);
        self.inner.bytes_put.fetch_add(bytes.len() as u64, Ordering::Relaxed);
        let mut objects = self.inner.shard(key).write().expect("memory store lock");
        if let Some(existing) = objects.get(&(namespace, *key)) {
            if &existing[..] != bytes {
                return Err(StoreError::Corrupt { namespace, key: *key });
            }
            return Ok(());
        }
        objects.insert((namespace, *key), Arc::from(bytes));
        Ok(())
    }
    fn get(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        self.inner.gets.fetch_add(1, Ordering::Relaxed);
        let shared = self
            .inner
            .shard(key)
            .read()
            .expect("memory store lock")
            .get(&(namespace, *key))
            .map(Arc::clone);
        let found = shared.map(|bytes| bytes.to_vec());
        if let Some(bytes) = &found {
            self.inner.bytes_got.fetch_add(bytes.len() as u64, Ordering::Relaxed);
        }
        Ok(found)
    }
}

impl RefStore for MemoryStore {
    fn get_ref(&self, name: &str) -> Result<Option<Hash>, StoreError> {
        Ok(self.inner.refs.lock().expect("memory store lock").get(name).copied())
    }
    fn compare_and_swap(&self, name: &str, expected: Option<Hash>, new: Hash) -> Result<bool, StoreError> {
        let mut refs = self.inner.refs.lock().expect("memory store lock");
        if refs.get(name).copied() != expected {
            return Ok(false);
        }
        refs.insert(name.to_string(), new);
        Ok(true)
    }
    fn list_refs(&self, prefix: &str) -> Result<Vec<(String, Hash)>, StoreError> {
        let refs = self.inner.refs.lock().expect("memory store lock");
        Ok(refs
            .range(prefix.to_string()..)
            .take_while(|(name, _)| name.starts_with(prefix))
            .map(|(name, hash)| (name.clone(), *hash))
            .collect())
    }
}

thread_local! {
    static PUT_BATCHING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static PUT_STAGED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub struct PutBatchGuard {
    previous: bool,
}

impl Drop for PutBatchGuard {
    fn drop(&mut self) {
        PUT_BATCHING.with(|cell| cell.set(self.previous));
    }
}

pub fn enter_put_batch() -> PutBatchGuard {
    let previous = PUT_BATCHING.with(|cell| cell.replace(true));
    PutBatchGuard { previous }
}

pub fn is_put_batching() -> bool {
    PUT_BATCHING.with(|cell| cell.get())
}

pub fn set_put_staged(staged: bool) {
    PUT_STAGED.with(|cell| cell.set(staged));
}

pub fn has_put_staged() -> bool {
    PUT_STAGED.with(|cell| cell.get())
}
