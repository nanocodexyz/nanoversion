use nanoversion_core::{Hash, Namespace, StoreError};
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lookup {
    Found(Vec<u8>),
    Absent,
    Unknown,
}

pub trait Host: Send + Sync + 'static {
    fn object_get(&self, namespace: Namespace, key: &Hash) -> Lookup;
    fn object_put(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) -> Result<(), StoreError>;
    fn object_fresh(&self, namespace: Namespace, key: &Hash) -> bool;
    fn ref_get(&self, name: &str) -> Result<Option<Hash>, StoreError>;
    fn ref_cas(&self, name: &str, expected: Option<Hash>, new: Hash) -> Result<bool, StoreError>;
    fn ref_list(&self, prefix: &str) -> Result<Vec<(String, Hash)>, StoreError>;
}

impl<H: Host> Host for Arc<H> {
    fn object_get(&self, namespace: Namespace, key: &Hash) -> Lookup {
        (**self).object_get(namespace, key)
    }
    fn object_put(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) -> Result<(), StoreError> {
        (**self).object_put(namespace, key, bytes)
    }
    fn object_fresh(&self, namespace: Namespace, key: &Hash) -> bool {
        (**self).object_fresh(namespace, key)
    }
    fn ref_get(&self, name: &str) -> Result<Option<Hash>, StoreError> {
        (**self).ref_get(name)
    }
    fn ref_cas(&self, name: &str, expected: Option<Hash>, new: Hash) -> Result<bool, StoreError> {
        (**self).ref_cas(name, expected, new)
    }
    fn ref_list(&self, prefix: &str) -> Result<Vec<(String, Hash)>, StoreError> {
        (**self).ref_list(prefix)
    }
}
