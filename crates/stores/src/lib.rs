pub mod address;
pub mod cached;
pub mod crypto;
pub mod dir;
pub mod index;
pub mod log;
pub mod postgres;
pub mod s3;
pub mod scram;
pub mod sharded;
pub mod sigv4;
pub mod wire;

use address::{Address, AddressError, Credentials};
use nanoversion_core::{Hash, MemoryStore, Namespace, ObjectStore, RefStore, StoreError};

pub use cached::Cached;
pub use dir::DirStore;
pub use log::LogStore;
pub use postgres::PostgresStore;
pub use s3::S3Store;
pub use sharded::ShardedStore;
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
    pub log_segment_bytes_max: u64,
    pub log_index_entries_max: u64,
    pub sync_writes: bool,
    pub canary: StoreCanary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreCanary {
    None,
    LogSkipsPeerRefresh,
    LogSealDropsLastEntry,
    LogCasIgnoresExpected,
    ShardsRouteGetsBySecondByte,
}

impl StoreCanary {
    pub const PLANTED: [StoreCanary; 4] = [
        StoreCanary::LogSkipsPeerRefresh,
        StoreCanary::LogSealDropsLastEntry,
        StoreCanary::LogCasIgnoresExpected,
        StoreCanary::ShardsRouteGetsBySecondByte,
    ];

    pub fn name(self) -> &'static str {
        match self {
            StoreCanary::None => "none",
            StoreCanary::LogSkipsPeerRefresh => "log-skips-peer-refresh",
            StoreCanary::LogSealDropsLastEntry => "log-seal-drops-last-entry",
            StoreCanary::LogCasIgnoresExpected => "log-cas-ignores-expected",
            StoreCanary::ShardsRouteGetsBySecondByte => "shards-route-gets-by-second-byte",
        }
    }

    pub fn from_name(name: &str) -> Option<StoreCanary> {
        std::iter::once(StoreCanary::None)
            .chain(StoreCanary::PLANTED)
            .find(|canary| canary.name() == name)
    }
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
            pool_connections_max: 64,
            pool_wait_ms: 5_000,
            message_bytes_max: 128 * 1024 * 1024,
            scram_iterations_max: 1_000_000,
            log_segment_bytes_max: 1 << 30,
            log_index_entries_max: 1 << 27,
            sync_writes: true,
            canary: StoreCanary::None,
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
    Log(LogStore),
    Postgres(PostgresStore),
    S3(S3Store),
    Sharded(ShardedStore),
}

pub fn open(text: &str, credentials: &Credentials, config: Config) -> Result<AnyStore, OpenError> {
    if let Some(list) = text.strip_prefix("shards:") {
        let urls: Vec<&str> = list.split(sharded::SHARD_SEPARATOR).collect();
        if urls.len() > sharded::SHARDS_MAX || urls.iter().any(|url| url.is_empty() || url.starts_with("shards:")) {
            return Err(OpenError::Address(AddressError::Invalid {
                what: "shards: takes 1..=SHARDS_MAX store URLs separated by |, none of them shards:",
            }));
        }
        let shards = urls
            .into_iter()
            .map(|url| open(url, credentials, config.clone()))
            .collect::<Result<Vec<AnyStore>, OpenError>>()?;
        return Ok(AnyStore::Sharded(ShardedStore::new(shards, config.canary)));
    }
    match address::parse(text, credentials)? {
        Address::Memory => Ok(AnyStore::Memory(MemoryStore::new())),
        Address::Directory { root } => Ok(AnyStore::Directory(DirStore::open(&root, config)?)),
        Address::Log { root } => Ok(AnyStore::Log(LogStore::open(&root, config)?)),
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
            AnyStore::Log(store) => store,
            AnyStore::Postgres(store) => store,
            AnyStore::S3(store) => store,
            AnyStore::Sharded(store) => store,
        }
    }
    fn refs(&self) -> &dyn RefStore {
        match self {
            AnyStore::Memory(store) => store,
            AnyStore::Directory(store) => store,
            AnyStore::Log(store) => store,
            AnyStore::Postgres(store) => store,
            AnyStore::S3(store) => store,
            AnyStore::Sharded(store) => store,
        }
    }
    pub fn log_usage(&self) -> log::LogUsage {
        match self {
            AnyStore::Log(store) => store.usage(),
            AnyStore::Sharded(store) => store
                .shards()
                .iter()
                .map(AnyStore::log_usage)
                .fold(log::LogUsage::default(), |sum, usage| log::LogUsage {
                    objects: sum.objects + usage.objects,
                    index_bytes: sum.index_bytes + usage.index_bytes,
                    segments: sum.segments + usage.segments,
                    refreshes: sum.refreshes + usage.refreshes,
                }),
            _ => log::LogUsage::default(),
        }
    }
}

impl ObjectStore for AnyStore {
    fn put(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) -> Result<(), StoreError> {
        self.objects().put(namespace, key, bytes)
    }
    fn put_many(&self, objects: &[(Namespace, Hash, &[u8])]) -> Result<(), StoreError> {
        self.objects().put_many(objects)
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
