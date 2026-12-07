use crate::{AnyStore, StoreCanary};
use nanoversion_core::store::{has_put_staged, is_put_batching};
use nanoversion_core::{Hash, Namespace, ObjectStore, RefStore, StoreError};

pub const SHARDS_MAX: usize = 256;
pub const SHARD_SEPARATOR: char = '|';
const PREFIX_SPAN: usize = 1 << 16;

type Puts<'a> = Vec<(Namespace, Hash, &'a [u8])>;

pub struct ShardedStore {
    shards: Vec<AnyStore>,
    canary: StoreCanary,
}

impl ShardedStore {
    pub fn new(shards: Vec<AnyStore>, canary: StoreCanary) -> ShardedStore {
        assert!(!shards.is_empty() && shards.len() <= SHARDS_MAX);
        ShardedStore { shards, canary }
    }

    pub fn shards(&self) -> &[AnyStore] {
        &self.shards
    }

    pub fn shard_of(&self, key: &Hash) -> usize {
        let prefix = usize::from(u16::from_be_bytes([key.0[0], key.0[1]]));
        let shard = prefix * self.shards.len() / PREFIX_SPAN;
        assert!(shard < self.shards.len());
        shard
    }

    fn read_shard_of(&self, key: &Hash) -> usize {
        match self.canary {
            StoreCanary::ShardsRouteGetsBySecondByte => usize::from(key.0[1]) % self.shards.len(),
            _ => self.shard_of(key),
        }
    }

    fn settle(&self) -> Result<(), StoreError> {
        match !is_put_batching() && has_put_staged() {
            true => self.flush_staged(None),
            false => Ok(()),
        }
    }

    fn flush_staged(&self, skip: Option<usize>) -> Result<(), StoreError> {
        for (index, shard) in self.shards.iter().enumerate() {
            if !has_put_staged() {
                return Ok(());
            }
            if Some(index) != skip {
                shard.put_many(&[])?;
            }
        }
        Ok(())
    }
}

impl ObjectStore for ShardedStore {
    fn put(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) -> Result<(), StoreError> {
        self.shards[self.shard_of(key)].put(namespace, key, bytes)?;
        self.settle()
    }

    fn put_many(&self, objects: &[(Namespace, Hash, &[u8])]) -> Result<(), StoreError> {
        if has_put_staged() {
            self.flush_staged(None)?;
        }
        if objects.is_empty() {
            return Ok(());
        }
        if self.shards.len() == 1 {
            return self.shards[0].put_many(objects);
        }
        let mut groups: Vec<Puts> = vec![Vec::new(); self.shards.len()];
        for object in objects {
            groups[self.shard_of(&object.1)].push(*object);
        }
        let busy: Vec<(usize, &Puts)> = groups.iter().enumerate().filter(|(_, group)| !group.is_empty()).collect();
        if busy.len() == 1 {
            let (index, group) = busy[0];
            return self.shards[index].put_many(group);
        }
        std::thread::scope(|scope| {
            let (first, rest) = busy.split_first().expect("two or more shards hold puts");
            let handles: Vec<_> = rest
                .iter()
                .map(|&(index, group)| scope.spawn(move || self.shards[index].put_many(group)))
                .collect();
            let mut result = self.shards[first.0].put_many(first.1);
            for handle in handles {
                let joined = handle.join().expect("shard put thread");
                if result.is_ok() {
                    result = joined;
                }
            }
            result
        })
    }

    fn get(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        self.shards[self.read_shard_of(key)].get(namespace, key)
    }

    fn put_delta(&self, namespace: Namespace, key: &Hash, bytes: &[u8], base: &Hash) -> Result<(), StoreError> {
        self.shards[self.shard_of(key)].put_delta(namespace, key, bytes, base)?;
        self.settle()
    }

    fn get_frame(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        self.shards[self.read_shard_of(key)].get_frame(namespace, key)
    }
}

impl RefStore for ShardedStore {
    fn get_ref(&self, name: &str) -> Result<Option<Hash>, StoreError> {
        self.shards[0].get_ref(name)
    }
    fn compare_and_swap(&self, name: &str, expected: Option<Hash>, new: Hash) -> Result<bool, StoreError> {
        if has_put_staged() {
            self.flush_staged(Some(0))?;
        }
        self.shards[0].compare_and_swap(name, expected, new)
    }
    fn list_refs(&self, prefix: &str) -> Result<Vec<(String, Hash)>, StoreError> {
        self.shards[0].list_refs(prefix)
    }
}
