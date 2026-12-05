use nanoversion_core::{Hash, Namespace, StoreError};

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
