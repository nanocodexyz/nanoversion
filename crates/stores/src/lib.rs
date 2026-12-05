pub mod address;
pub mod crypto;
pub mod dir;
pub mod postgres;
pub mod s3;
pub mod scram;
pub mod sigv4;
pub mod wire;

use address::{Address, AddressError, Credentials};
use nanoversion_core::{Hash, MemoryStore, Namespace, ObjectStore, RefStore, StoreError};

pub use dir::DirStore;
pub use postgres::PostgresStore;
pub use s3::S3Store;
use wire::PostgresError;

#[derive(Debug, Clone)]
pub struct Config {
    pub object_bytes_max: u64,
    pub ref_name_bytes_max: u64,
    pub refs_listed_max: u64,
    pub ref_lock_wait_ms: u64,
    pub ref_lock_poll_ms: u64,
    pub io_timeout_ms: u64,
    pub pool_connections_max: u32,
    pub pool_wait_ms: u64,
    pub message_bytes_max: u64,
    pub scram_iterations_max: u32,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            object_bytes_max: 64 * 1024 * 1024,
            ref_name_bytes_max: 200,
            refs_listed_max: 10_000,
            ref_lock_wait_ms: 5_000,
            ref_lock_poll_ms: 1,
            io_timeout_ms: 30_000,
            pool_connections_max: 16,
            pool_wait_ms: 5_000,
            message_bytes_max: 128 * 1024 * 1024,
            scram_iterations_max: 1_000_000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenError {
    Address(AddressError),
    Store(StoreError),
    Postgres(PostgresError),
}

impl From<AddressError> for OpenError {
    fn from(error: AddressError) -> Self {
        OpenError::Address(error)
    }
}

impl From<PostgresError> for OpenError {
    fn from(error: PostgresError) -> Self {
        OpenError::Postgres(error)
    }
}

impl From<StoreError> for OpenError {
    fn from(error: StoreError) -> Self {
        OpenError::Store(error)
    }
}

pub enum AnyStore {
    Memory(MemoryStore),
    Directory(DirStore),
    Postgres(PostgresStore),
    S3(S3Store),
}

pub fn open(text: &str, credentials: &Credentials, config: Config) -> Result<AnyStore, OpenError> {
    match address::parse(text, credentials)? {
        Address::Memory => Ok(AnyStore::Memory(MemoryStore::new())),
        Address::Directory { root } => Ok(AnyStore::Directory(DirStore::open(&root, config)?)),
        Address::Postgres(address) => Ok(AnyStore::Postgres(PostgresStore::open(address, config)?)),
        Address::S3(address) => Ok(AnyStore::S3(S3Store::open(address, config)?)),
    }
}

pub fn check_ref_name(name: &str, config: &Config) -> Result<(), StoreError> {
    if name.is_empty() || name.len() as u64 > config.ref_name_bytes_max {
        return Err(StoreError::Protocol {
            what: format!(
                "ref name of {} bytes outside 1..=ref_name_bytes_max {}",
                name.len(),
                config.ref_name_bytes_max
            ),
        });
    }
    if name.bytes().any(|byte| byte.is_ascii_control()) {
        return Err(StoreError::Protocol {
            what: "ref name has a control byte".to_string(),
        });
    }
    Ok(())
}

impl AnyStore {
    fn objects(&self) -> &dyn ObjectStore {
        match self {
            AnyStore::Memory(store) => store,
            AnyStore::Directory(store) => store,
            AnyStore::Postgres(store) => store,
            AnyStore::S3(store) => store,
        }
    }
    fn refs(&self) -> &dyn RefStore {
        match self {
            AnyStore::Memory(store) => store,
            AnyStore::Directory(store) => store,
            AnyStore::Postgres(store) => store,
            AnyStore::S3(store) => store,
        }
    }
}

impl ObjectStore for AnyStore {
    fn put(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) -> Result<(), StoreError> {
        self.objects().put(namespace, key, bytes)
    }
    fn get(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        self.objects().get(namespace, key)
    }
}

impl RefStore for AnyStore {
    fn get_ref(&self, name: &str) -> Result<Option<Hash>, StoreError> {
        self.refs().get_ref(name)
    }
    fn compare_and_swap(&self, name: &str, expected: Option<Hash>, new: Hash) -> Result<bool, StoreError> {
        self.refs().compare_and_swap(name, expected, new)
    }
    fn list_refs(&self, prefix: &str) -> Result<Vec<(String, Hash)>, StoreError> {
        self.refs().list_refs(prefix)
    }
}
