use crate::overlay::NOT_PREFETCHED;
use nanoversion_core::codec::Writer;
use nanoversion_core::{Canary, EntryKind, Hash, Namespace, ObjectStore, RefStore, Refusal, Repo, StoreError, Tree};
use nanoversion_http::Response;
use nanoversion_protocol::{BINARY_TYPE, refusal_response};

pub const PACK_PREFIX: &str = "/v1/pack/";
pub const PACK_BYTES_MAX: u64 = 8 * 1024 * 1024;
pub const PACK_INLINE_BYTES_MAX: u64 = 1024 * 1024;
pub const PACK_BLOB_BYTES_MAX: u64 = 1024 * 1024;
pub const PACK_OBJECTS_MAX: usize = 65_536;
const TAG_BLOB: u8 = 1;
const TAG_TREE: u8 = 3;

struct Packed {
    records: Vec<(u8, Hash, Vec<u8>)>,
    bytes: u64,
    full: bool,
    unknown: bool,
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
    let mut packed = Packed {
        records: Vec::new(),
        bytes: 0,
        full: false,
        unknown: false,
    };
    if let Err(refusal) = emit_tree(repo, &root, &mut packed) {
        return refusal_response(&refusal);
    }
    assert!(packed.bytes <= PACK_BYTES_MAX && packed.records.len() <= PACK_OBJECTS_MAX);
    let mut writer = Writer::with_capacity(4 + packed.bytes as usize + packed.records.len() * 37);
    writer.u32(u32::try_from(packed.records.len()).expect("pack records fit u32"));
    for (tag, hash, frame) in &packed.records {
        writer.u8(*tag);
        writer.hash(hash);
        writer.bytes(frame);
    }
    Response::new(200, writer.buf).with_header("content-type", BINARY_TYPE)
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

fn push(packed: &mut Packed, tag: u8, hash: Hash, frame: Vec<u8>) -> bool {
    let bytes = 37 + frame.len() as u64;
    if packed.full || packed.bytes + bytes > PACK_BYTES_MAX || packed.records.len() >= PACK_OBJECTS_MAX {
        packed.full = true;
        return false;
    }
    packed.bytes += bytes;
    packed.records.push((tag, hash, frame));
    true
}

fn emit_tree<S: ObjectStore + RefStore>(repo: &Repo<S>, tree: &Hash, packed: &mut Packed) -> Result<(), Refusal> {
    if packed.full {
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
    if !packed.unknown && !push(packed, TAG_TREE, *tree, raw) {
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
                if let Some(blob) = frame(repo, Namespace::Blob, &entry.hash, packed)?
                    && !packed.unknown
                {
                    push(packed, TAG_BLOB, entry.hash, blob);
                }
            }
            EntryKind::File(_) => {}
        }
    }
    Ok(())
}
