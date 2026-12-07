use nanoversion_core::store::{KeyHashed, has_put_staged, is_put_batching};
use nanoversion_core::{Hash, Namespace, ObjectStore, RefStore, StoreError};
use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::{Arc, RwLock};

pub const CACHE_SHARDS_COUNT: usize = 256;

type PendingEntry = (Namespace, Hash, Arc<[u8]>);

thread_local! {
    static PENDING_CACHE: RefCell<Vec<PendingEntry>> = const { RefCell::new(Vec::new()) };
}

#[repr(align(128))]
struct PaddedShard(RwLock<Shard>);

pub struct Cached<S> {
    pub inner: S,
    shards: Vec<PaddedShard>,
    shard_bytes_max: u64,
}

#[derive(Default)]
struct Shard {
    young: HashMap<(Namespace, Hash), Arc<[u8]>, KeyHashed>,
    old: HashMap<(Namespace, Hash), Arc<[u8]>, KeyHashed>,
    young_bytes: u64,
}

impl<S> Cached<S> {
    pub fn new(inner: S, bytes_max: u64) -> Cached<S> {
        let shard_bytes_max = bytes_max / CACHE_SHARDS_COUNT as u64;
        let shards = (0..CACHE_SHARDS_COUNT)
            .map(|_| PaddedShard(RwLock::new(Shard::default())))
            .collect();
        Cached {
            inner,
            shards,
            shard_bytes_max,
        }
    }

    pub fn into_inner(self) -> S {
        self.inner
    }

    fn shard(&self, key: &Hash) -> &RwLock<Shard> {
        &self.shards[usize::from(key.0[0]) & (CACHE_SHARDS_COUNT - 1)].0
    }

    fn lookup(&self, namespace: Namespace, key: &Hash) -> Option<Arc<[u8]>> {
        if self.shard_bytes_max == 0 {
            return None;
        }
        let lock = self.shard(key);
        let shard = lock.read().expect("object cache lock");
        if let Some(bytes) = shard.young.get(&(namespace, *key)) {
            return Some(Arc::clone(bytes));
        }
        let promoted = shard.old.get(&(namespace, *key)).map(Arc::clone)?;
        drop(shard);
        if let Ok(mut shard) = lock.try_write()
            && let Some(bytes) = shard.old.remove(&(namespace, *key))
        {
            shard.insert((namespace, *key), Arc::clone(&bytes), self.shard_bytes_max);
        }
        Some(promoted)
    }

    fn remember(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) {
        if self.shard_bytes_max == 0 || bytes.len() as u64 > self.shard_bytes_max {
            return;
        }
        self.remember_arc(namespace, key, Arc::from(bytes));
    }

    fn remember_arc(&self, namespace: Namespace, key: &Hash, bytes: Arc<[u8]>) {
        if self.shard_bytes_max == 0 || bytes.len() as u64 > self.shard_bytes_max {
            return;
        }
        let mut shard = self.shard(key).write().expect("object cache lock");
        shard.insert((namespace, *key), bytes, self.shard_bytes_max);
    }

    fn commit_pending(&self) {
        PENDING_CACHE.with(|cell| {
            let mut pending = cell.borrow_mut();
            for (namespace, key, bytes) in pending.drain(..) {
                self.remember_arc(namespace, &key, bytes);
            }
        });
    }

    fn discard_pending(&self) {
        PENDING_CACHE.with(|cell| cell.borrow_mut().clear());
    }
}

impl Shard {
    fn insert(&mut self, key: (Namespace, Hash), bytes: Arc<[u8]>, bytes_max: u64) {
        if self.young.contains_key(&key) {
            return;
        }
        let size = bytes.len() as u64;
        if self.young_bytes + size > bytes_max {
            self.old = std::mem::take(&mut self.young);
            self.young_bytes = 0;
        }
        self.old.remove(&key);
        self.young_bytes += size;
        self.young.insert(key, bytes);
    }
}

impl<S: ObjectStore> ObjectStore for Cached<S> {
    fn put(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) -> Result<(), StoreError> {
        if let Some(found) = self.lookup(namespace, key)
            && found[..] == bytes[..]
        {
            if !is_put_batching() && has_put_staged() {
                if let Err(error) = self.inner.put_many(&[]) {
                    self.discard_pending();
                    return Err(error);
                }
                self.commit_pending();
            }
            return Ok(());
        }
        if let Err(error) = self.inner.put(namespace, key, bytes) {
            self.discard_pending();
            return Err(error);
        }
        if is_put_batching() {
            if self.shard_bytes_max > 0 && (bytes.len() as u64) <= self.shard_bytes_max {
                PENDING_CACHE.with(|cell| cell.borrow_mut().push((namespace, *key, Arc::from(bytes))));
            }
            if !has_put_staged() {
                self.commit_pending();
            }
        } else {
            self.commit_pending();
            self.remember(namespace, key, bytes);
        }
        Ok(())
    }

    fn put_many(&self, objects: &[(Namespace, Hash, &[u8])]) -> Result<(), StoreError> {
        if objects.is_empty() {
            if has_put_staged() {
                if let Err(error) = self.inner.put_many(&[]) {
                    self.discard_pending();
                    return Err(error);
                }
                self.commit_pending();
            }
            return Ok(());
        }
        let missing: Vec<(Namespace, Hash, &[u8])> = objects
            .iter()
            .copied()
            .filter(|(namespace, key, bytes)| !matches!(self.lookup(*namespace, key), Some(found) if found[..] == bytes[..]))
            .collect();
        if missing.is_empty() {
            if has_put_staged() {
                if let Err(error) = self.inner.put_many(&[]) {
                    self.discard_pending();
                    return Err(error);
                }
                self.commit_pending();
            }
            return Ok(());
        }
        if let Err(error) = self.inner.put_many(&missing) {
            self.discard_pending();
            return Err(error);
        }
        self.commit_pending();
        for (namespace, key, bytes) in missing {
            self.remember(namespace, &key, bytes);
        }
        Ok(())
    }

    fn get(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        if let Some(bytes) = self.lookup(namespace, key) {
            return Ok(Some(bytes.to_vec()));
        }
        let found = self.inner.get(namespace, key)?;
        if let Some(bytes) = &found {
            self.remember(namespace, key, bytes);
        }
        Ok(found)
    }

    fn put_delta(&self, namespace: Namespace, key: &Hash, bytes: &[u8], base: &Hash) -> Result<(), StoreError> {
        self.inner.put_delta(namespace, key, bytes, base)?;
        self.remember(namespace, key, bytes);
        Ok(())
    }

    fn get_frame(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        self.inner.get_frame(namespace, key)
    }
}

impl<S: RefStore> RefStore for Cached<S> {
    fn get_ref(&self, name: &str) -> Result<Option<Hash>, StoreError> {
        self.inner.get_ref(name)
    }

    fn compare_and_swap(&self, name: &str, expected: Option<Hash>, new: Hash) -> Result<bool, StoreError> {
        if !has_put_staged() {
            return self.inner.compare_and_swap(name, expected, new);
        }
        match self.inner.compare_and_swap(name, expected, new) {
            Ok(swapped) => {
                self.commit_pending();
                Ok(swapped)
            }
            Err(error) => {
                self.discard_pending();
                Err(error)
            }
        }
    }

    fn list_refs(&self, prefix: &str) -> Result<Vec<(String, Hash)>, StoreError> {
        self.inner.list_refs(prefix)
    }
}
