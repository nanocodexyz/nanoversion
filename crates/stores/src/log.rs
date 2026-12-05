mod refs;
mod scan;

use crate::dir::{FILE_NAME_BYTES_MAX, escape, unescape};
use crate::index::{Index, LENGTH_INLINE_MAX, Location, SEGMENT_OFFSET_BITS, SEGMENTS_MAX, namespace_code, namespace_from_code, tag};
use crate::{Config, StoreCanary, crypto};
use nanoversion_core::{Hash, Namespace, ObjectStore, StoreError};
use std::collections::BTreeMap;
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

pub struct LogStore {
    root: PathBuf,
    config: Config,
    instance: String,
    index: RwLock<Index>,
    segments: RwLock<Vec<Arc<File>>>,
    peers: Mutex<Peers>,
    writer: Mutex<Option<Writer>>,
    appended_bytes: AtomicU64,
    synced: Mutex<u64>,
    refs: Mutex<()>,
    sequence: AtomicU64,
    refreshes: AtomicU64,
}

#[derive(Default)]
struct Peers {
    known: BTreeMap<String, Peer>,
    directory_modified: Option<SystemTime>,
}

struct Peer {
    segment: u16,
    scanned_bytes: u64,
    sealed: bool,
}

struct Writer {
    segment: u16,
    name: String,
    file: Arc<File>,
    bytes: u64,
    entries: Vec<[u64; 2]>,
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

pub fn encode_record(namespace: Namespace, key: &Hash, bytes: &[u8]) -> Vec<u8> {
    let (code, kind) = namespace_code(namespace);
    let length = u32::try_from(bytes.len()).expect("object under 4 GiB");
    let mut record = Vec::with_capacity(bytes.len() + (RECORD_HEADER_BYTES + RECORD_TRAILER_BYTES) as usize);
    record.push(code);
    record.push(kind);
    record.extend_from_slice(&key.0);
    record.extend_from_slice(&length.to_le_bytes());
    record.extend_from_slice(bytes);
    let sum = checksum(&[&record]);
    record.extend_from_slice(&sum.to_le_bytes());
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
        let mut instance = [0u8; INSTANCE_BYTES];
        crypto::random_bytes(&mut instance).map_err(|error| unavailable("read", Path::new("/dev/urandom"), &error))?;
        let store = LogStore {
            root: root.to_path_buf(),
            index: RwLock::new(Index::new(config.log_index_entries_max)),
            config,
            instance: crypto::hex(&instance),
            segments: RwLock::new(Vec::new()),
            peers: Mutex::new(Peers::default()),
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
        LogUsage {
            objects: index.entries(),
            index_bytes: index.bytes(),
            segments: self.segments.read().expect("log segments lock").len() as u64,
            refreshes: self.refreshes.load(Ordering::Relaxed),
        }
    }

    fn segment_path(&self, name: &str, suffix: &str) -> PathBuf {
        self.root.join("segments").join(format!("{name}{suffix}"))
    }

    fn register(&self, file: File) -> Result<u16, StoreError> {
        let mut segments = self.segments.write().expect("log segments lock");
        if segments.len() as u64 >= SEGMENTS_MAX {
            return Err(StoreError::Protocol {
                what: format!("log segments full at SEGMENTS_MAX {SEGMENTS_MAX}"),
            });
        }
        segments.push(Arc::new(file));
        Ok((segments.len() - 1) as u16)
    }

    fn segment_file(&self, segment: u16) -> Arc<File> {
        Arc::clone(&self.segments.read().expect("log segments lock")[segment as usize])
    }

    fn lookup(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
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
        let file = self.segment_file(location.segment);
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
}

impl ObjectStore for LogStore {
    fn put(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) -> Result<(), StoreError> {
        if bytes.len() as u64 > self.config.object_bytes_max {
            return Err(StoreError::Protocol {
                what: format!(
                    "object of {} bytes over object_bytes_max {}",
                    bytes.len(),
                    self.config.object_bytes_max
                ),
            });
        }
        if let Some(existing) = self.get(namespace, key)? {
            return match existing == bytes {
                true => Ok(()),
                false => Err(StoreError::Corrupt { namespace, key: *key }),
            };
        }
        self.append(namespace, key, bytes)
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
