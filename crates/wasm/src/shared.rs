use crate::overlay::Overlay;
use nanoversion_core::{FramedStore, Hash, Namespace, ObjectStore, RefStore, StoreError};
use std::sync::Arc;

pub type EdgeStore<H> = FramedStore<Overlay<Arc<H>>>;
pub type EdgeService<H> = nanoversion_protocol::RepoService<Shared<EdgeStore<H>>>;

pub struct Shared<S>(pub Arc<S>);

impl<S: ObjectStore> ObjectStore for Shared<S> {
    fn put(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) -> Result<(), StoreError> {
        self.0.put(namespace, key, bytes)
    }
    fn get(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        self.0.get(namespace, key)
    }
    fn put_delta(&self, namespace: Namespace, key: &Hash, bytes: &[u8], base: &Hash) -> Result<(), StoreError> {
        self.0.put_delta(namespace, key, bytes, base)
    }
    fn get_frame(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        self.0.get_frame(namespace, key)
    }
}

impl<S: RefStore> RefStore for Shared<S> {
    fn get_ref(&self, name: &str) -> Result<Option<Hash>, StoreError> {
        self.0.get_ref(name)
    }
    fn compare_and_swap(&self, name: &str, expected: Option<Hash>, new: Hash) -> Result<bool, StoreError> {
        self.0.compare_and_swap(name, expected, new)
    }
    fn list_refs(&self, prefix: &str) -> Result<Vec<(String, Hash)>, StoreError> {
        self.0.list_refs(prefix)
    }
}
