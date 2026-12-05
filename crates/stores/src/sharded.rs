use crate::{AnyStore, StoreCanary};
use nanoversion_core::{Hash, Namespace, ObjectStore, RefStore, StoreError};

pub const SHARDS_MAX: usize = 256;
pub const SHARD_SEPARATOR: char = '|';
const PREFIX_SPAN: usize = 1 << 16;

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
}

impl ObjectStore for ShardedStore {
    fn put(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) -> Result<(), StoreError> {
        self.shards[self.shard_of(key)].put(namespace, key, bytes)
    }
    fn get(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        let shard = match self.canary {
            StoreCanary::ShardsRouteGetsBySecondByte => usize::from(key.0[1]) % self.shards.len(),
            _ => self.shard_of(key),
        };
        self.shards[shard].get(namespace, key)
    }
}

impl RefStore for ShardedStore {
    fn get_ref(&self, name: &str) -> Result<Option<Hash>, StoreError> {
        self.shards[0].get_ref(name)
    }
    fn compare_and_swap(&self, name: &str, expected: Option<Hash>, new: Hash) -> Result<bool, StoreError> {
        self.shards[0].compare_and_swap(name, expected, new)
    }
    fn list_refs(&self, prefix: &str) -> Result<Vec<(String, Hash)>, StoreError> {
        self.shards[0].list_refs(prefix)
    }
}
