use nanoversion_core::{FramedConfig, FramedStore, Hash, Namespace, ObjectStore, RefStore, StoreError};
use nanoversion_stores::AnyStore;
use nanoversion_stores::log::LogUsage;

pub enum Layer {
    Plain(Box<AnyStore>),
    Framed(Box<FramedStore<AnyStore>>),
}

impl Layer {
    pub fn new(store: AnyStore, framed: bool) -> Result<Layer, StoreError> {
        match framed {
            true => Ok(Layer::Framed(Box::new(FramedStore::open(store, FramedConfig::standard())?))),
            false => Ok(Layer::Plain(Box::new(store))),
        }
    }

    pub fn backend(&self) -> &AnyStore {
        match self {
            Layer::Plain(store) => store.as_ref(),
            Layer::Framed(store) => &store.inner,
        }
    }

    pub fn log_usage(&self) -> LogUsage {
        self.backend().log_usage()
    }

    fn objects(&self) -> &dyn ObjectStore {
        match self {
            Layer::Plain(store) => store.as_ref(),
            Layer::Framed(store) => store.as_ref(),
        }
    }
}

impl ObjectStore for Layer {
    fn put(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) -> Result<(), StoreError> {
        self.objects().put(namespace, key, bytes)
    }
    fn get(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        self.objects().get(namespace, key)
    }
    fn put_delta(&self, namespace: Namespace, key: &Hash, bytes: &[u8], base: &Hash) -> Result<(), StoreError> {
        self.objects().put_delta(namespace, key, bytes, base)
    }
    fn get_frame(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        self.objects().get_frame(namespace, key)
    }
}

impl RefStore for Layer {
    fn get_ref(&self, name: &str) -> Result<Option<Hash>, StoreError> {
        self.backend().get_ref(name)
    }
    fn compare_and_swap(&self, name: &str, expected: Option<Hash>, new: Hash) -> Result<bool, StoreError> {
        self.backend().compare_and_swap(name, expected, new)
    }
    fn list_refs(&self, prefix: &str) -> Result<Vec<(String, Hash)>, StoreError> {
        self.backend().list_refs(prefix)
    }
}
