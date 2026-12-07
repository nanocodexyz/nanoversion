mod pack;
mod pool;
mod refs;
mod scan;

use crate::dir::{FILE_NAME_BYTES_MAX, escape, unescape};
use crate::index::{Index, LENGTH_INLINE_MAX, Location, SEGMENT_OFFSET_BITS, SEGMENTS_MAX, namespace_code, namespace_from_code, tag};
use crate::{Config, StoreCanary, crypto};
use nanoversion_core::store::KeyHashed;
use nanoversion_core::{Hash, Namespace, ObjectStore, StoreError};
use pack::{BlockCache, PackSegment, PendingRecord, decode_solid_block, read_passthrough_header, reconstruct_passthrough_frame};
use pool::{HASHES_SUFFIX, OwnPool, PeerPools};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::ErrorKind;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::SystemTime;

pub const RECORD_HEADER_BYTES: u64 = 38;
pub const RECORD_TRAILER_BYTES: u64 = 8;
pub const REF_FILE_BYTES: u64 = 40;
pub const SCAN_CHUNK_BYTES: u64 = 1 << 20;
pub const SEGMENT_SUFFIX: &str = ".log";
pub const SEALED_SUFFIX: &str = ".index";
const INSTANCE_BYTES: usize = 8;
const CHECKSUM_SEED: u64 = 0x6E61_6E6F_7665_7273;

#[derive(Clone)]
enum Segment {
    Log(Arc<File>),
    Pack(Arc<PackSegment>),
    Reserved,
}

type ActiveMap = HashMap<(Namespace, Hash), Arc<[u8]>, KeyHashed>;

struct PackState {
    own_pool: RwLock<OwnPool>,
    peer_pools: Mutex<PeerPools>,
    block_cache: Mutex<BlockCache>,
    unsynced_packs: Mutex<Vec<Arc<File>>>,
}

pub struct LogStore {
    root: PathBuf,
    segments_dir: PathBuf,
    config: Config,
    instance: String,
    index: RwLock<Index>,
    active: RwLock<ActiveMap>,
    segments: RwLock<Vec<Segment>>,
    pack: Box<PackState>,
    peers: Mutex<Peers>,
    writer: Mutex<Option<Writer>>,
    appended_bytes: AtomicU64,
    synced: Mutex<u64>,
    refs: Mutex<()>,
    sequence: AtomicU64,
    refreshes: AtomicU64,
}

struct Peers {
    known: BTreeMap<String, Peer>,
    directory: File,
    directory_modified: Option<SystemTime>,
}

struct Peer {
    segment: u16,
    scanned_bytes: u64,
    sealed: bool,
}

enum WriterMode {
    Pack(Vec<PendingRecord>),
    Log { segment: u16, entries: Vec<(u64, u64)> },
}

struct Writer {
    name: String,
    file: Arc<File>,
    bytes: u64,
    mode: WriterMode,
    record_buf: Vec<u8>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LogUsage {
    pub objects: u64,
    pub index_bytes: u64,
    pub segments: u64,
    pub refreshes: u64,
}

pub fn checksum(parts: &[&[u8]]) -> u64 {
    let mut state = CHECKSUM_SEED;
    let mut total: u64 = 0;
    for part in parts {
        total += part.len() as u64;
        let (words, remainder) = part.as_chunks::<8>();
        for word in words {
            state = (state ^ u64::from_le_bytes(*word))
                .wrapping_mul(0x9E37_79B9_7F4A_7C15)
                .rotate_left(29);
        }
        for byte in remainder {
            state = (state ^ u64::from(*byte)).wrapping_mul(0xBF58_476D_1CE4_E5B9).rotate_left(23);
        }
    }
    state ^ total
}

pub fn encode_record_into(record: &mut Vec<u8>, namespace: Namespace, key: &Hash, bytes: &[u8]) {
    record.clear();
    append_record(record, namespace, key, bytes);
}

pub fn append_record(record: &mut Vec<u8>, namespace: Namespace, key: &Hash, bytes: &[u8]) {
    let (code, kind) = namespace_code(namespace);
    let length = u32::try_from(bytes.len()).expect("object under 4 GiB");
    let start = record.len();
    record.reserve(bytes.len() + (RECORD_HEADER_BYTES + RECORD_TRAILER_BYTES) as usize);
    record.push(code);
    record.push(kind);
    record.extend_from_slice(&key.0);
    record.extend_from_slice(&length.to_le_bytes());
    record.extend_from_slice(bytes);
    let sum = checksum(&[&record[start..]]);
    record.extend_from_slice(&sum.to_le_bytes());
}

pub fn encode_record(namespace: Namespace, key: &Hash, bytes: &[u8]) -> Vec<u8> {
    let mut record = Vec::with_capacity(bytes.len() + (RECORD_HEADER_BYTES + RECORD_TRAILER_BYTES) as usize);
    encode_record_into(&mut record, namespace, key, bytes);
    record
}

struct Header {
    namespace: Option<Namespace>,
    key: Hash,
    length: u64,
}

fn parse_header(bytes: &[u8]) -> Header {
    assert!(bytes.len() >= RECORD_HEADER_BYTES as usize);
    Header {
        namespace: namespace_from_code(bytes[0], bytes[1]),
        key: Hash(bytes[2..34].try_into().expect("32 key bytes")),
        length: u64::from(u32::from_le_bytes(bytes[34..38].try_into().expect("4 length bytes"))),
    }
}

impl LogStore {
    pub fn open(root: &Path, config: Config) -> Result<LogStore, StoreError> {
        assert!(config.log_segment_bytes_max < 1 << SEGMENT_OFFSET_BITS);
        assert!(config.object_bytes_max + RECORD_HEADER_BYTES + RECORD_TRAILER_BYTES <= config.log_segment_bytes_max);
        for directory in ["segments", "refs", "tmp"] {
            let path = root.join(directory);
            fs::create_dir_all(&path).map_err(|error| unavailable("create", &path, &error))?;
        }
        let mut instance_bytes = [0u8; INSTANCE_BYTES];
        crypto::random_bytes(&mut instance_bytes).map_err(|error| unavailable("read", Path::new("/dev/urandom"), &error))?;
        let instance = crypto::hex(&instance_bytes);
        let hashes_path = root.join("segments").join(format!("{instance}{HASHES_SUFFIX}"));
        let segments_dir = root.join("segments");
        let directory = File::open(&segments_dir).map_err(|error| unavailable("open", &segments_dir, &error))?;
        let store = LogStore {
            root: root.to_path_buf(),
            segments_dir,
            index: RwLock::new(Index::new(config.log_index_entries_max)),
            active: RwLock::new(ActiveMap::default()),
            config,
            instance,
            segments: RwLock::new(Vec::new()),
            pack: Box::new(PackState {
                own_pool: RwLock::new(OwnPool::new(hashes_path)),
                peer_pools: Mutex::new(PeerPools::default()),
                block_cache: Mutex::new(BlockCache::default()),
                unsynced_packs: Mutex::new(Vec::new()),
            }),
            peers: Mutex::new(Peers {
                known: BTreeMap::new(),
                directory,
                directory_modified: None,
            }),
            writer: Mutex::new(None),
            appended_bytes: AtomicU64::new(0),
            synced: Mutex::new(0),
            refs: Mutex::new(()),
            sequence: AtomicU64::new(0),
            refreshes: AtomicU64::new(0),
        };
        store.refresh()?;
        Ok(store)
    }

    pub fn usage(&self) -> LogUsage {
        let index = self.index.read().expect("log index lock");
        let active = self.active.read().expect("log active lock").len() as u64;
        LogUsage {
            objects: index.entries() + active,
            index_bytes: index.bytes(),
            segments: self.segments.read().expect("log segments lock").len() as u64,
            refreshes: self.refreshes.load(Ordering::Relaxed),
        }
    }

    fn segment_path(&self, name: &str, suffix: &str) -> PathBuf {
        self.segments_dir.join(format!("{name}{suffix}"))
    }

    fn register(&self, segment: Segment) -> Result<u16, StoreError> {
        let mut segments = self.segments.write().expect("log segments lock");
        if segments.len() as u64 >= SEGMENTS_MAX {
            return Err(StoreError::Protocol {
                what: format!("log segments full at SEGMENTS_MAX {SEGMENTS_MAX}"),
            });
        }
        segments.push(segment);
        Ok((segments.len() - 1) as u16)
    }

    fn reserve_segment(&self) -> Result<u16, StoreError> {
        self.register(Segment::Reserved)
    }

    fn install_segment(&self, id: u16, segment: Segment) {
        self.segments.write().expect("log segments lock")[id as usize] = segment;
    }

    fn segment_entry(&self, segment: u16) -> Segment {
        self.segments.read().expect("log segments lock")[segment as usize].clone()
    }

    fn resolve_hash(&self, pack: &PackSegment, id: u32) -> Result<Hash, StoreError> {
        if pack.is_own {
            return self
                .pack
                .own_pool
                .read()
                .expect("log pool lock")
                .get(id)
                .ok_or_else(|| StoreError::Protocol {
                    what: format!("hash id {id} missing from own pool"),
                });
        }
        self.pack
            .peer_pools
            .lock()
            .expect("log peer pools lock")
            .hash(&self.segments_dir, &pack.owner_instance, id)
    }

    fn lookup(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        if let Some(bytes) = self.active.read().expect("log active lock").get(&(namespace, *key)) {
            return Ok(Some(bytes.to_vec()));
        }
        let mut candidates = Vec::new();
        self.index
            .read()
            .expect("log index lock")
            .find(tag(namespace, key), &mut candidates);
        for location in candidates {
            if let Some(body) = self.read_record(location, namespace, key)? {
                return Ok(Some(body));
            }
        }
        Ok(None)
    }

    fn read_record(&self, location: Location, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        match self.segment_entry(location.segment) {
            Segment::Log(file) => self.read_log_record(&file, location, namespace, key),
            Segment::Pack(pack) => self.read_pack_record(&pack, location, namespace, key),
            Segment::Reserved => Ok(None),
        }
    }

    fn read_log_record(&self, file: &File, location: Location, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        let header_bytes = RECORD_HEADER_BYTES as usize;
        let mut buffer = vec![0u8; header_bytes + location.length_hint as usize];
        file.read_exact_at(&mut buffer, location.offset)
            .map_err(|error| unavailable("read", &self.root, &error))?;
        let header = parse_header(&buffer);
        if header.namespace != Some(namespace) || header.key != *key {
            return Ok(None);
        }
        if location.length_hint < LENGTH_INLINE_MAX {
            if header.length != location.length_hint {
                return Err(StoreError::Corrupt { namespace, key: *key });
            }
            buffer.drain(..header_bytes);
            return Ok(Some(buffer));
        }
        let mut body = vec![0u8; header.length as usize];
        file.read_exact_at(&mut body, location.offset + RECORD_HEADER_BYTES)
            .map_err(|error| unavailable("read", &self.root, &error))?;
        Ok(Some(body))
    }

    fn read_pack_record(
        &self,
        pack: &PackSegment,
        location: Location,
        namespace: Namespace,
        key: &Hash,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let block_idx = location.offset as u32;
        let slot = location.length_hint as usize;
        let Some(&meta) = pack.blocks.get(block_idx as usize) else {
            return Err(StoreError::Corrupt { namespace, key: *key });
        };
        let cache_key = (location.segment, block_idx);
        if meta.kind == 0 {
            if namespace != Namespace::Blob {
                return Ok(None);
            }
            let cached = self.pack.block_cache.lock().expect("log cache lock").get_passthrough(cache_key);
            let header = match cached {
                Some(header) => header,
                None => {
                    let loaded = Arc::new(read_passthrough_header(&pack.file, meta, &self.root)?);
                    self.pack
                        .block_cache
                        .lock()
                        .expect("log cache lock")
                        .insert_passthrough(cache_key, Arc::clone(&loaded));
                    loaded
                }
            };
            let Some(&entry) = header.entries.get(slot) else {
                return Err(StoreError::Corrupt { namespace, key: *key });
            };
            if self.resolve_hash(pack, entry.key_id)? != *key {
                return Ok(None);
            }
            return reconstruct_passthrough_frame(&pack.file, &header, entry, &self.root).map(Some);
        }
        let cached = self.pack.block_cache.lock().expect("log cache lock").get_solid(cache_key);
        let decoded = match cached {
            Some(block) => block,
            None => {
                let loaded = if pack.is_own {
                    let pool = self.pack.own_pool.read().expect("log pool lock");
                    let hashes = pool.hashes();
                    Arc::new(decode_solid_block(&pack.file, meta, &self.root, |id| {
                        hashes.get(id as usize).copied().ok_or_else(|| StoreError::Protocol {
                            what: format!("hash id {id} missing from own pool"),
                        })
                    })?)
                } else {
                    let mut peer_pools = self.pack.peer_pools.lock().expect("log peer pools lock");
                    Arc::new(decode_solid_block(&pack.file, meta, &self.root, |id| {
                        peer_pools.hash(&self.segments_dir, &pack.owner_instance, id)
                    })?)
                };
                self.pack
                    .block_cache
                    .lock()
                    .expect("log cache lock")
                    .insert_solid(cache_key, Arc::clone(&loaded));
                loaded
            }
        };
        let Some(&entry) = decoded.records.get(slot) else {
            return Err(StoreError::Corrupt { namespace, key: *key });
        };
        if entry.namespace != namespace || self.resolve_hash(pack, entry.key_id)? != *key {
            return Ok(None);
        }
        let start = entry.start as usize;
        let end = start + entry.len as usize;
        Ok(Some(decoded.arena[start..end].to_vec()))
    }
}

impl LogStore {
    fn check_size(&self, bytes: &[u8]) -> Result<(), StoreError> {
        if bytes.len() as u64 > self.config.object_bytes_max {
            return Err(StoreError::Protocol {
                what: format!(
                    "object of {} bytes over object_bytes_max {}",
                    bytes.len(),
                    self.config.object_bytes_max
                ),
            });
        }
        Ok(())
    }

    fn put_batch(&self, objects: &[(Namespace, Hash, &[u8])]) -> Result<(), StoreError> {
        let mut found: Vec<Option<Vec<u8>>> = Vec::with_capacity(objects.len());
        for (namespace, key, _) in objects {
            found.push(self.lookup(*namespace, key)?);
        }
        let missing = found.iter().any(Option::is_none);
        if missing && self.config.canary != StoreCanary::LogSkipsPeerRefresh && self.refresh()? {
            for (slot, (namespace, key, _)) in found.iter_mut().zip(objects) {
                if slot.is_none() {
                    *slot = self.lookup(*namespace, key)?;
                }
            }
        }
        let mut fresh: Vec<(Namespace, Hash, &[u8])> = Vec::with_capacity(objects.len());
        let mut placed: HashMap<(Namespace, Hash), usize, KeyHashed> =
            HashMap::with_capacity_and_hasher(objects.len(), KeyHashed::default());
        for (existing, &(namespace, key, bytes)) in found.iter().zip(objects) {
            let matches = match existing {
                Some(existing) => existing[..] == bytes[..],
                None => match placed.get(&(namespace, key)) {
                    Some(&index) => fresh[index].2 == bytes,
                    None => {
                        placed.insert((namespace, key), fresh.len());
                        fresh.push((namespace, key, bytes));
                        true
                    }
                },
            };
            if !matches {
                self.append_many(&fresh)?;
                return Err(StoreError::Corrupt { namespace, key });
            }
        }
        self.append_many(&fresh)
    }
}

impl ObjectStore for LogStore {
    fn put(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) -> Result<(), StoreError> {
        self.check_size(bytes)?;
        if let Some(existing) = self.get(namespace, key)? {
            return match existing == bytes {
                true => Ok(()),
                false => Err(StoreError::Corrupt { namespace, key: *key }),
            };
        }
        self.append_many(&[(namespace, *key, bytes)])
    }
    fn put_many(&self, objects: &[(Namespace, Hash, &[u8])]) -> Result<(), StoreError> {
        let oversize = objects.iter().position(|(_, _, bytes)| self.check_size(bytes).is_err());
        let accepted = oversize.unwrap_or(objects.len());
        self.put_batch(&objects[..accepted])?;
        match oversize {
            Some(index) => self.check_size(objects[index].2),
            None => Ok(()),
        }
    }
    fn get(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        if let Some(found) = self.lookup(namespace, key)? {
            return Ok(Some(found));
        }
        if self.config.canary == StoreCanary::LogSkipsPeerRefresh {
            return Ok(None);
        }
        match self.refresh()? {
            true => self.lookup(namespace, key),
            false => Ok(None),
        }
    }
}

pub(crate) fn unavailable(operation: &str, path: &Path, error: &std::io::Error) -> StoreError {
    if matches!(error.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) {
        return StoreError::Timeout {
            what: format!("{operation} {}: {error}", path.display()),
        };
    }
    StoreError::Unavailable {
        what: format!("{operation} {}: {error}", path.display()),
    }
}
