use nanoversion_core::store::KeyHashed;
use nanoversion_core::{Hash, Namespace, ObjectStore, RefStore, StoreError};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

pub const CACHE_SHARDS_COUNT: usize = 64;

type Objects = HashMap<(Namespace, Hash), Arc<[u8]>, KeyHashed>;

#[derive(Default)]
struct Shard {
    young: Objects,
    old: Objects,
    young_bytes: u64,
}

pub struct Cached<S> {
    pub inner: S,
    shards: Vec<Mutex<Shard>>,
    shard_bytes_max: u64,
}

impl<S> Cached<S> {
    pub fn new(inner: S, bytes_max: u64) -> Cached<S> {
        Cached {
            inner,
            shards: (0..CACHE_SHARDS_COUNT).map(|_| Mutex::new(Shard::default())).collect(),
            shard_bytes_max: bytes_max / CACHE_SHARDS_COUNT as u64 / 2,
        }
    }

    fn shard(&self, key: &Hash) -> &Mutex<Shard> {
        &self.shards[usize::from(key.0[0]) % CACHE_SHARDS_COUNT]
    }

    fn lookup(&self, namespace: Namespace, key: &Hash) -> Option<Arc<[u8]>> {
        if self.shard_bytes_max == 0 {
            return None;
        }
        let mut shard = self.shard(key).lock().expect("object cache lock");
        if let Some(found) = shard.young.get(&(namespace, *key)) {
            return Some(Arc::clone(found));
        }
        let found = shard.old.remove(&(namespace, *key))?;
        self.admit(&mut shard, namespace, key, Arc::clone(&found));
        Some(found)
    }

    fn remember(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) {
        let size = bytes.len() as u64;
        if self.shard_bytes_max == 0 || size > self.shard_bytes_max / 4 {
            return;
        }
        let mut shard = self.shard(key).lock().expect("object cache lock");
        if shard.young.contains_key(&(namespace, *key)) {
            return;
        }
        self.admit(&mut shard, namespace, key, Arc::from(bytes));
    }

    fn admit(&self, shard: &mut Shard, namespace: Namespace, key: &Hash, bytes: Arc<[u8]>) {
        let size = bytes.len() as u64;
        if shard.young_bytes + size > self.shard_bytes_max {
            shard.old = std::mem::take(&mut shard.young);
            shard.young_bytes = 0;
        }
        shard.young_bytes += size;
        shard.young.insert((namespace, *key), bytes);
    }
}

impl<S: ObjectStore> ObjectStore for Cached<S> {
    fn put(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) -> Result<(), StoreError> {
        if let Some(found) = self.lookup(namespace, key)
            && found[..] == bytes[..]
        {
            return Ok(());
        }
        self.inner.put(namespace, key, bytes)?;
        self.remember(namespace, key, bytes);
        Ok(())
    }

    fn put_many(&self, objects: &[(Namespace, Hash, &[u8])]) -> Result<(), StoreError> {
        let missing: Vec<(Namespace, Hash, &[u8])> = objects
            .iter()
            .copied()
            .filter(|(namespace, key, bytes)| !matches!(self.lookup(*namespace, key), Some(found) if found[..] == bytes[..]))
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        self.inner.put_many(&missing)?;
        for (namespace, key, bytes) in missing {
            self.remember(namespace, &key, bytes);
        }
        Ok(())
    }

    fn get(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        if let Some(found) = self.lookup(namespace, key) {
            return Ok(Some(found.to_vec()));
        }
        let found = self.inner.get(namespace, key)?;
        if let Some(bytes) = &found {
            self.remember(namespace, key, bytes);
        }
        Ok(found)
    }
}

impl<S: RefStore> RefStore for Cached<S> {
    fn get_ref(&self, name: &str) -> Result<Option<Hash>, StoreError> {
        self.inner.get_ref(name)
    }
    fn compare_and_swap(&self, name: &str, expected: Option<Hash>, new: Hash) -> Result<bool, StoreError> {
        self.inner.compare_and_swap(name, expected, new)
    }
    fn list_refs(&self, prefix: &str) -> Result<Vec<(String, Hash)>, StoreError> {
        self.inner.list_refs(prefix)
    }
}
