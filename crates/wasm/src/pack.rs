use crate::overlay::NOT_PREFETCHED;
use nanoversion_core::{Canary, EntryKind, Hash, Namespace, ObjectStore, RefStore, Refusal, Repo, StoreError, Tree};
use nanoversion_http::Response;
use nanoversion_protocol::{BINARY_TYPE, refusal_response};
use std::collections::HashSet;
use std::hash::{BuildHasherDefault, Hasher};

pub const PACK_PREFIX: &str = "/v1/pack/";
pub const PACK_BYTES_MAX: u64 = 8 * 1024 * 1024;
pub const PACK_INLINE_BYTES_MAX: u64 = 1024 * 1024;
pub const PACK_BLOB_BYTES_MAX: u64 = 1024 * 1024;
pub const PACK_OBJECTS_MAX: usize = 65_536;
const PACK_HEADER_BYTES: usize = 4;
const PACK_RECORD_OVERHEAD_BYTES: u64 = 37;
const PACK_INITIAL_CAPACITY_BYTES: usize = 4096;
const TAG_BLOB: u8 = 1;
const TAG_TREE: u8 = 3;

#[derive(Default)]
struct HashPrefixHasher(u64);

impl Hasher for HashPrefixHasher {
    fn write(&mut self, bytes: &[u8]) {
        if bytes.len() >= 8 {
            self.0 = u64::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7]]);
        } else {
            let mut value = self.0;
            for byte in bytes {
                value = value.rotate_left(8) ^ u64::from(*byte);
            }
            self.0 = value;
        }
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

type HashSetFast = HashSet<Hash, BuildHasherDefault<HashPrefixHasher>>;

struct Packed {
    out: Vec<u8>,
    count: usize,
    bytes: u64,
    full: bool,
    unknown: bool,
    seen_trees: HashSetFast,
    seen_blobs: HashSetFast,
}

pub fn pack_target(path: &str) -> Option<(Namespace, Hash)> {
    let rest = path.strip_prefix(PACK_PREFIX)?;
    let (kind, hex) = rest.split_once('/')?;
    let namespace = match kind {
        "tree" => Namespace::Tree,
        "changeset" => Namespace::Changeset,
        _ => return None,
    };
    Some((namespace, Hash::from_hex(hex).ok()?))
}

pub fn pack<S: ObjectStore + RefStore>(repo: &Repo<S>, path: &str) -> Response {
    let Some((namespace, key)) = pack_target(path) else {
        return refusal_response(&Refusal::Invalid {
            what: format!("pack target {path}"),
        });
    };
    let root = match namespace {
        Namespace::Changeset => match repo.root_tree(&key) {
            Ok(root) => root,
            Err(refusal) => return refusal_response(&refusal),
        },
        _ => key,
    };
    let mut out = Vec::with_capacity(PACK_INITIAL_CAPACITY_BYTES);
    out.extend_from_slice(&0u32.to_le_bytes());
    let mut packed = Packed {
        out,
        count: 0,
        bytes: 0,
        full: false,
        unknown: false,
        seen_trees: HashSetFast::default(),
        seen_blobs: HashSetFast::default(),
    };
    if let Err(refusal) = emit_tree(repo, &root, &mut packed) {
        return refusal_response(&refusal);
    }
    assert!(packed.bytes <= PACK_BYTES_MAX && packed.count <= PACK_OBJECTS_MAX);
    let count = u32::try_from(packed.count).expect("pack records fit u32");
    packed.out[..PACK_HEADER_BYTES].copy_from_slice(&count.to_le_bytes());
    Response::new(200, packed.out).with_header("content-type", BINARY_TYPE)
}

fn frame<S: ObjectStore>(repo: &Repo<S>, namespace: Namespace, key: &Hash, packed: &mut Packed) -> Result<Option<Vec<u8>>, Refusal> {
    match repo.store.get_frame(namespace, key) {
        Ok(Some(frame)) => Ok(Some(frame)),
        Ok(None) => Err(Refusal::Store(StoreError::Corrupt { namespace, key: *key })),
        Err(StoreError::Unavailable { what }) if what == NOT_PREFETCHED => {
            packed.unknown = true;
            Ok(None)
        }
        Err(error) => Err(Refusal::Store(error)),
    }
}

fn push(packed: &mut Packed, tag: u8, hash: &Hash, frame: &[u8]) -> bool {
    let bytes = PACK_RECORD_OVERHEAD_BYTES + frame.len() as u64;
    if packed.full || packed.bytes + bytes > PACK_BYTES_MAX || packed.count >= PACK_OBJECTS_MAX {
        packed.full = true;
        return false;
    }
    packed.bytes += bytes;
    packed.count += 1;
    packed.out.reserve(bytes as usize);
    packed.out.push(tag);
    packed.out.extend_from_slice(&hash.0);
    let len = u32::try_from(frame.len()).expect("pack frame fits u32");
    packed.out.extend_from_slice(&len.to_le_bytes());
    packed.out.extend_from_slice(frame);
    true
}

fn emit_tree<S: ObjectStore + RefStore>(repo: &Repo<S>, tree: &Hash, packed: &mut Packed) -> Result<(), Refusal> {
    if packed.full || !packed.seen_trees.insert(*tree) {
        return Ok(());
    }
    let (raw, decoded) = match repo.store.get(Namespace::Tree, tree) {
        Ok(Some(bytes)) => {
            let decoded = Tree::decode(&bytes, repo.config.tree_entries_max).ok_or(Refusal::Store(StoreError::Corrupt {
                namespace: Namespace::Tree,
                key: *tree,
            }))?;
            (bytes, decoded)
        }
        Ok(None) => {
            return Err(Refusal::Store(StoreError::Corrupt {
                namespace: Namespace::Tree,
                key: *tree,
            }));
        }
        Err(StoreError::Unavailable { what }) if what == NOT_PREFETCHED => {
            packed.unknown = true;
            return Ok(());
        }
        Err(error) => return Err(Refusal::Store(error)),
    };
    if !packed.unknown && !push(packed, TAG_TREE, tree, &raw) {
        return Ok(());
    }
    let skips = repo.config.canary == Canary::PackSkipsBlob;
    let last_file = decoded.entries.iter().rposition(|entry| matches!(entry.kind, EntryKind::File(_)));
    for (position, entry) in decoded.entries.iter().enumerate() {
        if skips && Some(position) == last_file {
            continue;
        }
        match entry.kind {
            EntryKind::Directory if entry.bytes <= PACK_INLINE_BYTES_MAX => emit_tree(repo, &entry.hash, packed)?,
            EntryKind::Directory => {}
            EntryKind::File(_) if entry.bytes <= PACK_BLOB_BYTES_MAX => {
                if !packed.seen_blobs.insert(entry.hash) {
                    continue;
                }
                if let Some(blob) = frame(repo, Namespace::Blob, &entry.hash, packed)?
                    && !packed.unknown
                {
                    push(packed, TAG_BLOB, &entry.hash, &blob);
                }
            }
            EntryKind::File(_) => {}
        }
    }
    Ok(())
}
