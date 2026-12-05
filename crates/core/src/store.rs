use crate::hash::Hash;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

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
    fn get(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError>;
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

type ObjectMap = BTreeMap<(Namespace, Hash), Arc<[u8]>>;

#[derive(Default)]
struct MemoryInner {
    objects: Mutex<ObjectMap>,
    refs: Mutex<BTreeMap<String, Hash>>,
    puts: AtomicU64,
    gets: AtomicU64,
    bytes_put: AtomicU64,
    bytes_got: AtomicU64,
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
            objects: self.inner.objects.lock().expect("memory store lock").len() as u64,
        }
    }
}

impl ObjectStore for MemoryStore {
    fn put(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) -> Result<(), StoreError> {
        self.inner.puts.fetch_add(1, Ordering::Relaxed);
        self.inner.bytes_put.fetch_add(bytes.len() as u64, Ordering::Relaxed);
        let mut objects = self.inner.objects.lock().expect("memory store lock");
        if let Some(existing) = objects.get(&(namespace, *key)) {
            assert_eq!(&existing[..], bytes, "immutable object rewritten with different bytes");
            return Ok(());
        }
        objects.insert((namespace, *key), Arc::from(bytes));
        Ok(())
    }
    fn get(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        self.inner.gets.fetch_add(1, Ordering::Relaxed);
        let objects = self.inner.objects.lock().expect("memory store lock");
        let found = objects.get(&(namespace, *key)).map(|bytes| bytes.to_vec());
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
