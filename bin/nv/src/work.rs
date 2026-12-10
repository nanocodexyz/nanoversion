use crate::error::{NvError, io, io_at, state};
use crate::ignore::IgnoreStack;
use crate::state::{Index, ObjectCache, STATE_DIRECTORY, State, Tracked, decode_index, encode_index, encode_index_entries};
use nanoversion_core::dictionary::{Dictionary, DictionaryId};
use nanoversion_core::frame::{decode as decode_frame_body, parse as parse_frame};
use nanoversion_core::framed::{DERIVED_DICTIONARY, DICTIONARIES_MAX};
use nanoversion_core::{Canary, Change, Changeset, EntryKind, Hash, Kind, Namespace, Path, Refusal, StoreError, Tree};
use nanoversion_protocol::{RemoteRepo, verify, wire_header};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{Metadata, OpenOptions};
use std::hash::{BuildHasherDefault, Hasher};
use std::io::Write;
use std::ops::{Bound, Range};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::sync_channel;
use std::sync::{Arc, Mutex, RwLock};

const FETCH_WORKERS_MAX: usize = 16;
const WRITE_WORKERS_MAX: usize = 16;
const TREE_PARALLEL_MIN: usize = 128;
const TREE_BATCH_SIZE: usize = 512;
const BLOB_CHUNK_TARGET: usize = 1024;
const PACK_TAG_BLOB: u8 = 1;
const PACK_TAG_TREE: u8 = 3;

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

type FastHashMap<V> = HashMap<Hash, V, BuildHasherDefault<HashPrefixHasher>>;
type PackFetchSlot = Vec<Result<(Hash, Option<Vec<u8>>), NvError>>;
type BlobFetchSlot = Result<Vec<(Hash, Vec<u8>)>, NvError>;
type TreeWalkSlot = Result<(Vec<(String, Hash)>, Vec<FileEntry>), NvError>;
type TrackedChunkSlot = Result<Vec<(usize, Vec<Tracked>)>, NvError>;
type DecodedChunk = (usize, Range<usize>, Vec<u8>, Vec<Option<Range<usize>>>);

struct FrameDecoder {
    dictionaries: RwLock<BTreeMap<DictionaryId, Arc<Dictionary>>>,
    bytes_max: u64,
}

impl FrameDecoder {
    fn new(bytes_max: u64) -> FrameDecoder {
        FrameDecoder {
            dictionaries: RwLock::new(BTreeMap::new()),
            bytes_max,
        }
    }

    fn dictionary(
        &self,
        source: &RemoteRepo,
        id: DictionaryId,
        local: &mut Option<(DictionaryId, Arc<Dictionary>)>,
    ) -> Result<Arc<Dictionary>, StoreError> {
        if let Some((cached_id, dictionary)) = local
            && *cached_id == id
        {
            return Ok(Arc::clone(dictionary));
        }
        if let Some(dictionary) = self.dictionaries.read().expect("dictionaries lock").get(&id).cloned() {
            *local = Some((id, Arc::clone(&dictionary)));
            return Ok(dictionary);
        }
        let namespace = Namespace::Derived(DERIVED_DICTIONARY);
        let key = Dictionary::key(&id);
        let mut frames = source.frames(&[(namespace, key)])?;
        let frame = frames.pop().flatten().ok_or(StoreError::Corrupt { namespace, key })?;
        let header = wire_header(namespace, &key, &frame)?;
        let bytes = decode_frame_body(&frame, &header, None, None, self.bytes_max, Canary::None)
            .map_err(|_| StoreError::Corrupt { namespace, key })?;
        verify(namespace, &key, &bytes)?;
        let dictionary = Arc::new(Dictionary::decode(&bytes).map_err(|_| StoreError::Corrupt { namespace, key })?);
        let mut guard = self.dictionaries.write().expect("dictionaries lock");
        if guard.len() >= DICTIONARIES_MAX {
            return Err(StoreError::Protocol {
                what: format!("DICTIONARIES_MAX {DICTIONARIES_MAX} reached"),
            });
        }
        guard.insert(dictionary.id(), Arc::clone(&dictionary));
        *local = Some((id, Arc::clone(&dictionary)));
        Ok(dictionary)
    }

    fn decode<'a>(
        &self,
        source: &RemoteRepo,
        namespace: Namespace,
        key: &Hash,
        frame: &'a [u8],
        local: &mut Option<(DictionaryId, Arc<Dictionary>)>,
    ) -> Result<Cow<'a, [u8]>, StoreError> {
        let header = parse_frame(frame).map_err(|_| StoreError::Corrupt { namespace, key: *key })?;
        if header.base.is_some() {
            return Err(StoreError::Corrupt { namespace, key: *key });
        }
        if !header.compressed {
            if header.raw_bytes > self.bytes_max {
                return Err(StoreError::Corrupt { namespace, key: *key });
            }
            let body = &frame[header.body..];
            if body.len() as u64 != header.raw_bytes {
                return Err(StoreError::Corrupt { namespace, key: *key });
            }
            verify(namespace, key, body)?;
            return Ok(Cow::Borrowed(body));
        }
        let dictionary = match header.dictionary {
            Some(id) => Some(self.dictionary(source, id, local)?),
            None => None,
        };
        let bytes = decode_frame_body(frame, &header, dictionary.as_deref(), None, self.bytes_max, Canary::None)
            .map_err(|_| StoreError::Corrupt { namespace, key: *key })?;
        verify(namespace, key, &bytes)?;
        Ok(Cow::Owned(bytes))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalState {
    Added,
    Modified,
    Deleted,
}

#[derive(Debug, Clone)]
pub struct LocalChange {
    pub path: Path,
    pub state: LocalState,
    pub current: Option<(Kind, Hash, u64, u128)>,
}

pub struct FileEntry {
    pub path: Path,
    pub kind: Kind,
    pub blob: Hash,
    pub bytes: u64,
}

pub struct Work {
    pub root: PathBuf,
    pub state: State,
    pub index: Index,
    pub server: RemoteRepo,
    pub objects: RemoteRepo,
    pub cache: ObjectCache,
    pub fetched_objects: u64,
    pub fetched_bytes: u64,
}

pub fn kind_of(metadata: &Metadata) -> Kind {
    if metadata.file_type().is_symlink() {
        Kind::Symlink
    } else if metadata.permissions().mode() & 0o111 != 0 {
        Kind::Executable
    } else {
        Kind::File
    }
}

pub fn mtime_ns(metadata: &Metadata) -> u128 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_nanos())
}

fn fetch_workers() -> usize {
    std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(4)
        .clamp(1, FETCH_WORKERS_MAX)
}

fn write_workers() -> usize {
    std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(4)
        .clamp(1, WRITE_WORKERS_MAX)
}

fn join(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_string()
    } else {
        let mut out = String::with_capacity(prefix.len() + 1 + name.len());
        out.push_str(prefix);
        out.push('/');
        out.push_str(name);
        out
    }
}

fn parent_of(path: &str) -> &str {
    path.rfind('/').map_or("", |pos| &path[..pos])
}

fn root_prefix_string(root: &std::path::Path) -> Option<String> {
    let text = root.to_str()?;
    let mut out = String::with_capacity(text.len() + 64);
    out.push_str(text);
    if !out.ends_with('/') {
        out.push('/');
    }
    Some(out)
}

fn make_parent(full: &std::path::Path) -> Result<(), NvError> {
    let parent = full.parent().ok_or_else(|| state(format!("{} has no parent", full.display())))?;
    std::fs::create_dir_all(parent).map_err(io_at("create", parent))
}

fn write_file_fresh(full: &std::path::Path, path: &Path, kind: Kind, bytes: &[u8]) -> Result<u128, NvError> {
    if path.as_str().contains('\n') {
        return Err(state(format!("path {:?} has a newline", path.as_str())));
    }
    match kind {
        Kind::Symlink => {
            let target = std::str::from_utf8(bytes).map_err(|_| state(format!("symlink {} is not utf-8", path.as_str())))?;
            match std::os::unix::fs::symlink(target, full) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    make_parent(full)?;
                    std::os::unix::fs::symlink(target, full).map_err(io_at("symlink", full))?;
                }
                other => other.map_err(io_at("symlink", full))?,
            }
            let metadata = std::fs::symlink_metadata(full).map_err(io_at("stat", full))?;
            Ok(mtime_ns(&metadata))
        }
        Kind::File | Kind::Executable => {
            let mode = match kind {
                Kind::Executable => 0o755,
                Kind::File => 0o644,
                Kind::Symlink => unreachable!(),
            };
            let mut options = OpenOptions::new();
            options.write(true).create_new(true).mode(mode);
            let mut file = match options.open(full) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    make_parent(full)?;
                    options.open(full).map_err(io_at("create", full))?
                }
                other => other.map_err(io_at("create", full))?,
            };
            file.write_all(bytes).map_err(io_at("write", full))?;
            let metadata = file.metadata().map_err(io_at("stat", full))?;
            Ok(mtime_ns(&metadata))
        }
    }
}

fn partition_files(files: &[FileEntry], target: usize) -> Vec<Range<usize>> {
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < files.len() {
        let mut end = (start + target).min(files.len());
        if end < files.len() {
            let boundary_parent = parent_of(files[end - 1].path.as_str());
            let mut look = end;
            let limit = (end + target / 2).min(files.len());
            while look < limit && parent_of(files[look].path.as_str()) == boundary_parent {
                look += 1;
            }
            if look < limit {
                end = look;
            }
        }
        chunks.push(start..end);
        start = end;
    }
    chunks
}

struct PackRecord {
    tag: u8,
    hash: Hash,
    range: Range<usize>,
}

fn parse_pack(bytes: &[u8]) -> Result<Vec<PackRecord>, NvError> {
    if bytes.len() < 4 {
        return Err(state("pack truncated at header"));
    }
    let count = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    let mut records = Vec::with_capacity(count);
    let mut offset = 4usize;
    for _ in 0..count {
        if offset + 37 > bytes.len() {
            return Err(state("pack truncated at record header"));
        }
        let tag = bytes[offset];
        let hash = Hash(bytes[offset + 1..offset + 33].try_into().expect("hash bytes"));
        let length = u32::from_le_bytes([bytes[offset + 33], bytes[offset + 34], bytes[offset + 35], bytes[offset + 36]]) as usize;
        let body_start = offset + 37;
        let body_end = body_start.checked_add(length).ok_or_else(|| state("pack record overflow"))?;
        if body_end > bytes.len() {
            return Err(state("pack truncated at record body"));
        }
        if tag == PACK_TAG_TREE && Hash::of(&bytes[body_start..body_end]) != hash {
            return Err(NvError::Refused(Refusal::Corrupt { what: "tree", key: hash }));
        }
        records.push(PackRecord {
            tag,
            hash,
            range: body_start..body_end,
        });
        offset = body_end;
    }
    if offset != bytes.len() {
        return Err(state("pack has trailing bytes"));
    }
    Ok(records)
}

fn pack_get(repo: &RemoteRepo, target: &str) -> Result<Option<Vec<u8>>, NvError> {
    match repo.call("GET", target, &[]) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(Refusal::Invalid { .. } | Refusal::Missing { .. } | Refusal::Store(StoreError::Protocol { .. })) => Ok(None),
        Err(refusal) => Err(NvError::Refused(refusal)),
    }
}

fn path_of(text: &str) -> Result<Path, NvError> {
    Path::new(text).map_err(|error| state(format!("path {text:?}: {error:?}")))
}

pub fn decode_tree(bytes: &[u8], entries_max: u64) -> Result<Tree, NvError> {
    Tree::decode(bytes, entries_max).ok_or_else(|| state("tree object does not decode"))
}

impl Work {
    pub fn create(root: PathBuf, state: State) -> Result<Work, NvError> {
        let server = crate::remote::connect(&state.server)?;
        let objects = crate::remote::connect(&state.objects)?;
        let cache = ObjectCache::new(root.join(STATE_DIRECTORY).join("objects"), state.cache_bytes_max);
        Ok(Work {
            root,
            state,
            index: Index::new(),
            server,
            objects,
            cache,
            fetched_objects: 0,
            fetched_bytes: 0,
        })
    }

    pub fn try_open() -> Result<Option<Work>, NvError> {
        let mut root = std::env::current_dir().map_err(io("current directory"))?;
        while !root.join(STATE_DIRECTORY).is_dir() {
            if !root.pop() {
                return Ok(None);
            }
        }
        let directory = root.join(STATE_DIRECTORY);
        let state_text = std::fs::read_to_string(directory.join("state")).map_err(io("read .nv/state"))?;
        let index_text = std::fs::read_to_string(directory.join("index")).map_err(io("read .nv/index"))?;
        let mut work = Work::create(root, State::decode(&state_text)?)?;
        work.index = decode_index(&index_text)?;
        Ok(Some(work))
    }

    pub fn open() -> Result<Work, NvError> {
        Work::try_open()?.ok_or_else(|| state("not inside an nv working copy (no .nv found)"))
    }

    pub fn save(&self) -> Result<(), NvError> {
        let directory = self.root.join(STATE_DIRECTORY);
        let index_bytes = encode_index(&self.index);
        let state_text = self.state.encode();
        for (name, bytes) in [("index", index_bytes.as_slice()), ("state", state_text.as_bytes())] {
            let temporary = directory.join(format!("{name}.tmp"));
            std::fs::write(&temporary, bytes).map_err(io(format!("write .nv/{name}")))?;
            std::fs::rename(&temporary, directory.join(name)).map_err(io(format!("rename .nv/{name}")))?;
        }
        Ok(())
    }

    fn save_fresh_sorted(&self, files: &[FileEntry], tracked: &[Tracked]) -> Result<(), NvError> {
        assert_eq!(files.len(), tracked.len());
        let directory = self.root.join(STATE_DIRECTORY);
        let index_bytes = encode_index_entries(files.iter().zip(tracked).map(|(file, entry)| (&file.path, entry)));
        std::fs::write(directory.join("index"), &index_bytes).map_err(io("write .nv/index"))?;
        std::fs::write(directory.join("state"), self.state.encode()).map_err(io("write .nv/state"))?;
        Ok(())
    }

    pub fn clone_head(&mut self, base: Hash) -> Result<usize, NvError> {
        if self.state.sparse.is_empty()
            && self.state.objects == self.state.server
            && let Some(pack_bytes) = pack_get(&self.objects, &format!("/v1/pack/changeset/{}", base.to_hex()))?
        {
            return self.clone_from_pack(pack_bytes);
        }
        let root_tree = self.server.root_tree(&base)?;
        let decoder = FrameDecoder::new(self.objects.limits().blob_bytes_max);
        let fetchers = fetch_workers();
        let writers = write_workers();
        let mut files = self.walk_trees_fresh(root_tree, &decoder, fetchers)?;
        files.sort_unstable_by(|left, right| left.path.cmp(&right.path));
        let tracked = self.clone_files_pipelined(&files, &decoder, fetchers, writers)?;
        let count = files.len();
        self.save_fresh_sorted(&files, &tracked)?;
        Ok(count)
    }

    fn clone_from_pack(&mut self, initial_pack: Vec<u8>) -> Result<usize, NvError> {
        let entries_max = self.objects.limits().tree_entries_max;
        let decoder = FrameDecoder::new(self.objects.limits().blob_bytes_max);
        let workers = fetch_workers();
        let mut packs: Vec<Vec<u8>> = Vec::new();
        let mut trees: FastHashMap<(usize, Range<usize>)> = FastHashMap::default();
        let mut blobs: FastHashMap<(usize, Range<usize>)> = FastHashMap::default();
        let mut fetched_bytes = initial_pack.len() as u64;
        let initial_records = parse_pack(&initial_pack)?;
        let root_tree = match initial_records.first() {
            Some(record) if record.tag == PACK_TAG_TREE => record.hash,
            _ => return Err(state("pack does not start with root tree")),
        };
        packs.push(initial_pack);
        for record in initial_records {
            match record.tag {
                PACK_TAG_TREE => {
                    trees.entry(record.hash).or_insert((0, record.range));
                }
                PACK_TAG_BLOB => {
                    blobs.entry(record.hash).or_insert((0, record.range));
                }
                _ => {}
            }
        }
        let mut files = Vec::new();
        let mut level: Vec<(String, Hash)> = vec![(String::new(), root_tree)];
        while !level.is_empty() {
            let missing_trees: Vec<Hash> = level
                .iter()
                .map(|(_, hash)| *hash)
                .filter(|hash| !trees.contains_key(hash))
                .collect::<BTreeSet<Hash>>()
                .into_iter()
                .collect();
            if !missing_trees.is_empty() {
                let next_idx = AtomicUsize::new(0);
                let threads = workers.min(missing_trees.len());
                let mut results: Vec<PackFetchSlot> = (0..threads).map(|_| Vec::new()).collect();
                let objects = &self.objects;
                std::thread::scope(|scope| {
                    for slot in &mut results {
                        let next_idx = &next_idx;
                        let missing_trees = &missing_trees;
                        scope.spawn(move || {
                            loop {
                                let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                                if idx >= missing_trees.len() {
                                    break;
                                }
                                let hash = missing_trees[idx];
                                let target = format!("/v1/pack/tree/{}", hash.to_hex());
                                slot.push(pack_get(objects, &target).map(|got| (hash, got)));
                            }
                        });
                    }
                });
                let mut fallback = Vec::new();
                for batch in results {
                    for item in batch {
                        let (hash, maybe_pack) = item?;
                        if let Some(pack_bytes) = maybe_pack {
                            fetched_bytes += pack_bytes.len() as u64;
                            let records = parse_pack(&pack_bytes)?;
                            let pack_id = packs.len();
                            packs.push(pack_bytes);
                            for record in records {
                                match record.tag {
                                    PACK_TAG_TREE => {
                                        trees.entry(record.hash).or_insert((pack_id, record.range));
                                    }
                                    PACK_TAG_BLOB => {
                                        blobs.entry(record.hash).or_insert((pack_id, record.range));
                                    }
                                    _ => {}
                                }
                            }
                        } else {
                            fallback.push(hash);
                        }
                    }
                }
                let still_missing: Vec<(Namespace, Hash)> = fallback
                    .into_iter()
                    .filter(|hash| !trees.contains_key(hash))
                    .map(|hash| (Namespace::Tree, hash))
                    .collect();
                if !still_missing.is_empty() {
                    let frames = self.objects.frames(&still_missing)?;
                    let mut local_dict = None;
                    for ((namespace, hash), frame) in still_missing.iter().zip(frames) {
                        let frame = frame.ok_or(Refusal::Missing { what: "tree", key: *hash })?;
                        fetched_bytes += frame.len() as u64;
                        let raw = decoder
                            .decode(&self.objects, *namespace, hash, &frame, &mut local_dict)?
                            .into_owned();
                        let len = raw.len();
                        let pack_id = packs.len();
                        packs.push(raw);
                        trees.entry(*hash).or_insert((pack_id, 0..len));
                    }
                }
            }
            let mut next = Vec::new();
            for (prefix, hash) in &level {
                let (pack_id, range) = trees.get(hash).ok_or(Refusal::Missing { what: "tree", key: *hash })?;
                let bytes = &packs[*pack_id][range.clone()];
                for entry in decode_tree(bytes, entries_max)?.entries {
                    let path = join(prefix, &entry.name);
                    match entry.kind {
                        EntryKind::Directory => next.push((path, entry.hash)),
                        EntryKind::File(kind) => files.push(FileEntry {
                            path: path_of(&path)?,
                            kind,
                            blob: entry.hash,
                            bytes: entry.bytes,
                        }),
                    }
                }
            }
            level = next;
        }
        files.sort_unstable_by(|left, right| left.path.cmp(&right.path));
        let missing_blobs: Vec<Hash> = files
            .iter()
            .map(|file| file.blob)
            .filter(|hash| !blobs.contains_key(hash))
            .collect::<BTreeSet<Hash>>()
            .into_iter()
            .collect();
        let mut extra_blobs: FastHashMap<Vec<u8>> = FastHashMap::default();
        if !missing_blobs.is_empty() {
            let chunk_size = (self.objects.limits().objects_wants_max as usize).clamp(1, BLOB_CHUNK_TARGET);
            let chunks: Vec<&[Hash]> = missing_blobs.chunks(chunk_size).collect();
            let next_chunk = AtomicUsize::new(0);
            let bytes_counter = AtomicU64::new(0);
            let threads = workers.min(chunks.len());
            let mut outputs: Vec<BlobFetchSlot> = (0..threads).map(|_| Ok(Vec::new())).collect();
            let objects = &self.objects;
            let decoder_ref = &decoder;
            std::thread::scope(|scope| {
                for slot in &mut outputs {
                    let next_chunk = &next_chunk;
                    let bytes_counter = &bytes_counter;
                    let chunks = &chunks;
                    scope.spawn(move || {
                        let mut local_dict = None;
                        let mut found = Vec::new();
                        loop {
                            let idx = next_chunk.fetch_add(1, Ordering::Relaxed);
                            if idx >= chunks.len() {
                                break;
                            }
                            let wants: Vec<(Namespace, Hash)> = chunks[idx].iter().map(|hash| (Namespace::Blob, *hash)).collect();
                            let frames = match objects.frames(&wants) {
                                Ok(frames) => frames,
                                Err(error) => {
                                    *slot = Err(NvError::Refused(Refusal::Store(error)));
                                    return;
                                }
                            };
                            let mut chunk_bytes = 0u64;
                            for ((namespace, hash), frame) in wants.iter().zip(frames) {
                                let Some(frame) = frame else {
                                    *slot = Err(NvError::Refused(Refusal::Missing { what: "blob", key: *hash }));
                                    return;
                                };
                                chunk_bytes += frame.len() as u64;
                                match decoder_ref.decode(objects, *namespace, hash, &frame, &mut local_dict) {
                                    Ok(raw) => found.push((*hash, raw.into_owned())),
                                    Err(error) => {
                                        *slot = Err(NvError::Refused(Refusal::Store(error)));
                                        return;
                                    }
                                }
                            }
                            bytes_counter.fetch_add(chunk_bytes, Ordering::Relaxed);
                        }
                        *slot = Ok(found);
                    });
                }
            });
            for output in outputs {
                for (hash, raw) in output? {
                    extra_blobs.insert(hash, raw);
                }
            }
            fetched_bytes += bytes_counter.load(Ordering::Relaxed);
        }
        let chunks = partition_files(&files, BLOB_CHUNK_TARGET);
        let next_chunk = AtomicUsize::new(0);
        let failed = AtomicBool::new(false);
        let threads = workers.min(chunks.len().max(1));
        let mut outputs: Vec<TrackedChunkSlot> = (0..threads).map(|_| Ok(Vec::new())).collect();
        let objects = &self.objects;
        let decoder_ref = &decoder;
        let root = &self.root;
        let root_prefix = root_prefix_string(root);
        let root_prefix_ref = &root_prefix;
        let packs_ref = &packs;
        let blobs_ref = &blobs;
        let extra_ref = &extra_blobs;
        let files_ref = &files;
        std::thread::scope(|scope| {
            for slot in &mut outputs {
                let next_chunk = &next_chunk;
                let failed = &failed;
                let chunks = &chunks;
                scope.spawn(move || {
                    let mut local_dict = None;
                    let mut buf = root_prefix_ref.clone();
                    let base_len = buf.as_ref().map_or(0, String::len);
                    let mut tracked_entries = Vec::new();
                    loop {
                        if failed.load(Ordering::Relaxed) {
                            break;
                        }
                        let idx = next_chunk.fetch_add(1, Ordering::Relaxed);
                        if idx >= chunks.len() {
                            break;
                        }
                        let group = &files_ref[chunks[idx].clone()];
                        let mut chunk_tracked = Vec::with_capacity(group.len());
                        for file in group {
                            let bytes: Cow<'_, [u8]> = if let Some((pack_id, range)) = blobs_ref.get(&file.blob) {
                                let frame = &packs_ref[*pack_id][range.clone()];
                                match decoder_ref.decode(objects, Namespace::Blob, &file.blob, frame, &mut local_dict) {
                                    Ok(raw) => raw,
                                    Err(error) => {
                                        failed.store(true, Ordering::Relaxed);
                                        *slot = Err(NvError::Refused(Refusal::Store(error)));
                                        return;
                                    }
                                }
                            } else if let Some(raw) = extra_ref.get(&file.blob) {
                                Cow::Borrowed(raw.as_slice())
                            } else {
                                failed.store(true, Ordering::Relaxed);
                                *slot = Err(NvError::Refused(Refusal::Missing {
                                    what: "blob",
                                    key: file.blob,
                                }));
                                return;
                            };
                            if bytes.len() as u64 != file.bytes {
                                failed.store(true, Ordering::Relaxed);
                                *slot = Err(state(format!(
                                    "{} is {} bytes in the tree but its blob holds {}",
                                    file.path.as_str(),
                                    file.bytes,
                                    bytes.len()
                                )));
                                return;
                            }
                            let res = if let Some(buf) = &mut buf {
                                buf.truncate(base_len);
                                buf.push_str(file.path.as_str());
                                write_file_fresh(std::path::Path::new(buf.as_str()), &file.path, file.kind, &bytes)
                            } else {
                                write_file_fresh(&root.join(file.path.as_str()), &file.path, file.kind, &bytes)
                            };
                            let mtime_ns = match res {
                                Ok(mtime) => mtime,
                                Err(error) => {
                                    failed.store(true, Ordering::Relaxed);
                                    *slot = Err(error);
                                    return;
                                }
                            };
                            chunk_tracked.push(Tracked {
                                kind: file.kind,
                                blob: file.blob,
                                bytes: bytes.len() as u64,
                                mtime_ns,
                            });
                        }
                        tracked_entries.push((idx, chunk_tracked));
                    }
                    *slot = Ok(tracked_entries);
                });
            }
        });
        let mut ordered: Vec<(usize, Vec<Tracked>)> = Vec::with_capacity(chunks.len());
        for output in outputs {
            ordered.extend(output?);
        }
        ordered.sort_unstable_by_key(|(idx, _)| *idx);
        let mut tracked = Vec::with_capacity(files.len());
        for (_, chunk_tracked) in ordered {
            tracked.extend(chunk_tracked);
        }
        self.fetched_objects += (trees.len() + blobs.len() + extra_blobs.len()) as u64;
        self.fetched_bytes += fetched_bytes;
        let count = files.len();
        self.save_fresh_sorted(&files, &tracked)?;
        Ok(count)
    }

    fn walk_trees_fresh(&mut self, root: Hash, decoder: &FrameDecoder, workers: usize) -> Result<Vec<FileEntry>, NvError> {
        let entries_max = self.objects.limits().tree_entries_max;
        let mut files = Vec::new();
        let mut level: Vec<(String, Hash)> = vec![(String::new(), root)];
        while !level.is_empty() {
            if level.len() < TREE_PARALLEL_MIN || workers <= 1 {
                let wants: Vec<(Namespace, Hash)> = level.iter().map(|(_, hash)| (Namespace::Tree, *hash)).collect();
                let frames = self.objects.frames(&wants)?;
                let mut local_dict = None;
                let mut next = Vec::new();
                for ((prefix, hash), frame) in level.iter().zip(frames) {
                    let frame = frame.ok_or(Refusal::Missing { what: "tree", key: *hash })?;
                    self.fetched_bytes += frame.len() as u64;
                    self.fetched_objects += 1;
                    let bytes = decoder.decode(&self.objects, Namespace::Tree, hash, &frame, &mut local_dict)?;
                    for entry in decode_tree(&bytes, entries_max)?.entries {
                        let path = join(prefix, &entry.name);
                        match entry.kind {
                            EntryKind::Directory if self.state.wants_directory(&path) => next.push((path, entry.hash)),
                            EntryKind::Directory => {}
                            EntryKind::File(kind) if self.state.in_sparse(&path) => files.push(FileEntry {
                                path: path_of(&path)?,
                                kind,
                                blob: entry.hash,
                                bytes: entry.bytes,
                            }),
                            EntryKind::File(_) => {}
                        }
                    }
                }
                level = next;
                continue;
            }
            let chunk_size = (self.objects.limits().objects_wants_max as usize).clamp(1, TREE_BATCH_SIZE);
            let chunks: Vec<&[(String, Hash)]> = level.chunks(chunk_size).collect();
            let next_chunk = AtomicUsize::new(0);
            let failed = AtomicBool::new(false);
            let fetched_objects = AtomicU64::new(0);
            let fetched_bytes = AtomicU64::new(0);
            let threads = workers.min(chunks.len());
            let mut results: Vec<TreeWalkSlot> = (0..threads).map(|_| Ok((Vec::new(), Vec::new()))).collect();
            let objects = &self.objects;
            let state_ref = &self.state;
            std::thread::scope(|scope| {
                for slot in &mut results {
                    let next_chunk = &next_chunk;
                    let failed = &failed;
                    let fetched_objects = &fetched_objects;
                    let fetched_bytes = &fetched_bytes;
                    let chunks = &chunks;
                    scope.spawn(move || {
                        let mut local_dict = None;
                        let mut local_next = Vec::new();
                        let mut local_files = Vec::new();
                        loop {
                            if failed.load(Ordering::Relaxed) {
                                break;
                            }
                            let idx = next_chunk.fetch_add(1, Ordering::Relaxed);
                            if idx >= chunks.len() {
                                break;
                            }
                            let batch = chunks[idx];
                            let wants: Vec<(Namespace, Hash)> = batch.iter().map(|(_, hash)| (Namespace::Tree, *hash)).collect();
                            let frames = match objects.frames(&wants) {
                                Ok(frames) => frames,
                                Err(error) => {
                                    failed.store(true, Ordering::Relaxed);
                                    *slot = Err(NvError::Refused(Refusal::Store(error)));
                                    return;
                                }
                            };
                            let mut chunk_bytes = 0u64;
                            for ((prefix, hash), frame) in batch.iter().zip(frames) {
                                let Some(frame) = frame else {
                                    failed.store(true, Ordering::Relaxed);
                                    *slot = Err(NvError::Refused(Refusal::Missing { what: "tree", key: *hash }));
                                    return;
                                };
                                chunk_bytes += frame.len() as u64;
                                let bytes = match decoder.decode(objects, Namespace::Tree, hash, &frame, &mut local_dict) {
                                    Ok(bytes) => bytes,
                                    Err(error) => {
                                        failed.store(true, Ordering::Relaxed);
                                        *slot = Err(NvError::Refused(Refusal::Store(error)));
                                        return;
                                    }
                                };
                                let tree = match decode_tree(&bytes, entries_max) {
                                    Ok(tree) => tree,
                                    Err(error) => {
                                        failed.store(true, Ordering::Relaxed);
                                        *slot = Err(error);
                                        return;
                                    }
                                };
                                for entry in tree.entries {
                                    let path = join(prefix, &entry.name);
                                    match entry.kind {
                                        EntryKind::Directory if state_ref.wants_directory(&path) => local_next.push((path, entry.hash)),
                                        EntryKind::Directory => {}
                                        EntryKind::File(kind) if state_ref.in_sparse(&path) => match path_of(&path) {
                                            Ok(parsed) => local_files.push(FileEntry {
                                                path: parsed,
                                                kind,
                                                blob: entry.hash,
                                                bytes: entry.bytes,
                                            }),
                                            Err(error) => {
                                                failed.store(true, Ordering::Relaxed);
                                                *slot = Err(error);
                                                return;
                                            }
                                        },
                                        EntryKind::File(_) => {}
                                    }
                                }
                            }
                            fetched_objects.fetch_add(batch.len() as u64, Ordering::Relaxed);
                            fetched_bytes.fetch_add(chunk_bytes, Ordering::Relaxed);
                        }
                        *slot = Ok((local_next, local_files));
                    });
                }
            });
            self.fetched_objects += fetched_objects.load(Ordering::Relaxed);
            self.fetched_bytes += fetched_bytes.load(Ordering::Relaxed);
            let mut next = Vec::new();
            for result in results {
                let (part_next, part_files) = result?;
                next.extend(part_next);
                files.extend(part_files);
            }
            level = next;
        }
        Ok(files)
    }

    fn clone_files_pipelined(
        &mut self,
        files: &[FileEntry],
        decoder: &FrameDecoder,
        fetchers: usize,
        writers: usize,
    ) -> Result<Vec<Tracked>, NvError> {
        if files.is_empty() {
            return Ok(Vec::new());
        }
        let mut counts: FastHashMap<u32> = HashMap::with_capacity_and_hasher(files.len(), BuildHasherDefault::default());
        let mut shared_hashes = Vec::new();
        for file in files {
            let count = counts.entry(file.blob).or_insert(0);
            *count += 1;
            if *count == 2 {
                shared_hashes.push(file.blob);
            }
        }
        let mut shared_blobs: FastHashMap<Vec<u8>> = FastHashMap::default();
        if !shared_hashes.is_empty() {
            let batch_max = (self.objects.limits().objects_wants_max as usize).clamp(1, BLOB_CHUNK_TARGET);
            let batches: Vec<&[Hash]> = shared_hashes.chunks(batch_max).collect();
            let next_batch = AtomicUsize::new(0);
            let fetched_objects = AtomicU64::new(0);
            let fetched_bytes = AtomicU64::new(0);
            let threads = fetchers.min(batches.len());
            let mut outputs: Vec<BlobFetchSlot> = (0..threads).map(|_| Ok(Vec::new())).collect();
            let objects = &self.objects;
            std::thread::scope(|scope| {
                for slot in &mut outputs {
                    let next_batch = &next_batch;
                    let fetched_objects = &fetched_objects;
                    let fetched_bytes = &fetched_bytes;
                    let batches = &batches;
                    scope.spawn(move || {
                        let mut local_dict = None;
                        let mut found = Vec::new();
                        loop {
                            let idx = next_batch.fetch_add(1, Ordering::Relaxed);
                            if idx >= batches.len() {
                                break;
                            }
                            let wants: Vec<(Namespace, Hash)> = batches[idx].iter().map(|hash| (Namespace::Blob, *hash)).collect();
                            let frames = match objects.frames(&wants) {
                                Ok(frames) => frames,
                                Err(error) => {
                                    *slot = Err(NvError::Refused(Refusal::Store(error)));
                                    return;
                                }
                            };
                            let mut chunk_bytes = 0u64;
                            for ((namespace, hash), frame) in wants.iter().zip(frames) {
                                let Some(frame) = frame else {
                                    *slot = Err(NvError::Refused(Refusal::Missing { what: "blob", key: *hash }));
                                    return;
                                };
                                chunk_bytes += frame.len() as u64;
                                match decoder.decode(objects, *namespace, hash, &frame, &mut local_dict) {
                                    Ok(raw) => found.push((*hash, raw.into_owned())),
                                    Err(error) => {
                                        *slot = Err(NvError::Refused(Refusal::Store(error)));
                                        return;
                                    }
                                }
                            }
                            fetched_objects.fetch_add(wants.len() as u64, Ordering::Relaxed);
                            fetched_bytes.fetch_add(chunk_bytes, Ordering::Relaxed);
                        }
                        *slot = Ok(found);
                    });
                }
            });
            self.fetched_objects += fetched_objects.load(Ordering::Relaxed);
            self.fetched_bytes += fetched_bytes.load(Ordering::Relaxed);
            for output in outputs {
                for (hash, bytes) in output? {
                    shared_blobs.insert(hash, bytes);
                }
            }
        }
        let target = (self.objects.limits().objects_wants_max as usize).clamp(1, BLOB_CHUNK_TARGET);
        let chunks = partition_files(files, target);
        let next_chunk = AtomicUsize::new(0);
        let failed = AtomicBool::new(false);
        let fetched_objects = AtomicU64::new(0);
        let fetched_bytes = AtomicU64::new(0);
        let fetcher_threads = fetchers.min(chunks.len());
        let writer_threads = writers.min(chunks.len());
        let (tx, rx) = sync_channel::<DecodedChunk>(fetcher_threads * 2);
        let rx = Mutex::new(rx);
        let mut fetch_errors: Vec<Option<NvError>> = (0..fetcher_threads).map(|_| None).collect();
        let mut write_outputs: Vec<TrackedChunkSlot> = (0..writer_threads).map(|_| Ok(Vec::new())).collect();
        let objects = &self.objects;
        let root = &self.root;
        let root_prefix = root_prefix_string(root);
        let root_prefix_ref = &root_prefix;
        let shared_ref = &shared_blobs;
        std::thread::scope(|scope| {
            for slot in &mut fetch_errors {
                let tx = tx.clone();
                let next_chunk = &next_chunk;
                let failed = &failed;
                let fetched_objects = &fetched_objects;
                let fetched_bytes = &fetched_bytes;
                let chunks = &chunks;
                scope.spawn(move || {
                    let mut local_dict = None;
                    let mut wants: Vec<(Namespace, Hash)> = Vec::with_capacity(target);
                    loop {
                        if failed.load(Ordering::Relaxed) {
                            break;
                        }
                        let idx = next_chunk.fetch_add(1, Ordering::Relaxed);
                        if idx >= chunks.len() {
                            break;
                        }
                        let range = chunks[idx].clone();
                        let group = &files[range.clone()];
                        wants.clear();
                        for file in group {
                            if !shared_ref.contains_key(&file.blob) {
                                wants.push((Namespace::Blob, file.blob));
                            }
                        }
                        let frames = if wants.is_empty() {
                            Vec::new()
                        } else {
                            match objects.frames(&wants) {
                                Ok(frames) => frames,
                                Err(error) => {
                                    failed.store(true, Ordering::Relaxed);
                                    *slot = Some(NvError::Refused(Refusal::Store(error)));
                                    return;
                                }
                            }
                        };
                        let mut data: Vec<u8> = Vec::new();
                        let mut spans: Vec<Option<Range<usize>>> = Vec::with_capacity(group.len());
                        let mut chunk_bytes = 0u64;
                        let mut frame_cursor = 0usize;
                        for file in group {
                            if shared_ref.contains_key(&file.blob) {
                                spans.push(None);
                                continue;
                            }
                            let Some(frame) = &frames[frame_cursor] else {
                                failed.store(true, Ordering::Relaxed);
                                *slot = Some(NvError::Refused(Refusal::Missing {
                                    what: "blob",
                                    key: file.blob,
                                }));
                                return;
                            };
                            frame_cursor += 1;
                            chunk_bytes += frame.len() as u64;
                            let bytes = match decoder.decode(objects, Namespace::Blob, &file.blob, frame, &mut local_dict) {
                                Ok(raw) => raw,
                                Err(error) => {
                                    failed.store(true, Ordering::Relaxed);
                                    *slot = Some(NvError::Refused(Refusal::Store(error)));
                                    return;
                                }
                            };
                            if bytes.len() as u64 != file.bytes {
                                failed.store(true, Ordering::Relaxed);
                                *slot = Some(state(format!(
                                    "{} is {} bytes in the tree but its blob holds {}",
                                    file.path.as_str(),
                                    file.bytes,
                                    bytes.len()
                                )));
                                return;
                            }
                            let start = data.len();
                            data.extend_from_slice(&bytes);
                            spans.push(Some(start..data.len()));
                        }
                        fetched_objects.fetch_add(wants.len() as u64, Ordering::Relaxed);
                        fetched_bytes.fetch_add(chunk_bytes, Ordering::Relaxed);
                        if tx.send((idx, range, data, spans)).is_err() {
                            break;
                        }
                    }
                });
            }
            drop(tx);
            for slot in &mut write_outputs {
                let rx = &rx;
                let failed = &failed;
                scope.spawn(move || {
                    let mut buf = root_prefix_ref.clone();
                    let base_len = buf.as_ref().map_or(0, String::len);
                    let mut tracked_entries = Vec::new();
                    loop {
                        if failed.load(Ordering::Relaxed) {
                            break;
                        }
                        let received = {
                            let guard = rx.lock().expect("chunk receiver lock");
                            guard.recv()
                        };
                        let Ok((chunk_idx, range, data, spans)) = received else {
                            break;
                        };
                        let group = &files[range];
                        let mut chunk_tracked = Vec::with_capacity(group.len());
                        for (file, span) in group.iter().zip(spans) {
                            let bytes: &[u8] = match span {
                                Some(span) => &data[span],
                                None => match shared_ref.get(&file.blob) {
                                    Some(shared) => {
                                        if shared.len() as u64 != file.bytes {
                                            failed.store(true, Ordering::Relaxed);
                                            *slot = Err(state(format!(
                                                "{} is {} bytes in the tree but its blob holds {}",
                                                file.path.as_str(),
                                                file.bytes,
                                                shared.len()
                                            )));
                                            return;
                                        }
                                        shared.as_slice()
                                    }
                                    None => {
                                        failed.store(true, Ordering::Relaxed);
                                        *slot = Err(NvError::Refused(Refusal::Missing {
                                            what: "blob",
                                            key: file.blob,
                                        }));
                                        return;
                                    }
                                },
                            };
                            let res = if let Some(buf) = &mut buf {
                                buf.truncate(base_len);
                                buf.push_str(file.path.as_str());
                                write_file_fresh(std::path::Path::new(buf.as_str()), &file.path, file.kind, bytes)
                            } else {
                                write_file_fresh(&root.join(file.path.as_str()), &file.path, file.kind, bytes)
                            };
                            let mtime_ns = match res {
                                Ok(mtime) => mtime,
                                Err(error) => {
                                    failed.store(true, Ordering::Relaxed);
                                    *slot = Err(error);
                                    return;
                                }
                            };
                            chunk_tracked.push(Tracked {
                                kind: file.kind,
                                blob: file.blob,
                                bytes: bytes.len() as u64,
                                mtime_ns,
                            });
                        }
                        tracked_entries.push((chunk_idx, chunk_tracked));
                    }
                    *slot = Ok(tracked_entries);
                });
            }
        });
        if let Some(error) = fetch_errors.into_iter().flatten().next() {
            return Err(error);
        }
        self.fetched_objects += fetched_objects.load(Ordering::Relaxed);
        self.fetched_bytes += fetched_bytes.load(Ordering::Relaxed);
        let mut ordered: Vec<(usize, Vec<Tracked>)> = Vec::with_capacity(chunks.len());
        for output in write_outputs {
            ordered.extend(output?);
        }
        ordered.sort_unstable_by_key(|(idx, _)| *idx);
        let mut tracked = Vec::with_capacity(files.len());
        for (_, chunk_tracked) in ordered {
            tracked.extend(chunk_tracked);
        }
        Ok(tracked)
    }

    pub fn relative(&self, argument: &str) -> Result<Path, NvError> {
        let current = std::env::current_dir().map_err(io("current directory"))?;
        let inside = current
            .strip_prefix(&self.root)
            .map_err(|_| state("current directory outside the working copy"))?;
        let joined = inside.join(argument);
        let text = joined.to_str().ok_or_else(|| state("path is not utf-8"))?;
        let parts: Vec<&str> = text.split('/').filter(|part| !part.is_empty() && *part != ".").collect();
        path_of(&parts.join("/"))
    }

    pub fn fetch(&mut self, wants: &[(Namespace, Hash)], cached: bool) -> Result<Vec<Vec<u8>>, NvError> {
        let mut found: Vec<Option<Vec<u8>>> = wants.iter().map(|(namespace, key)| self.cache.get(*namespace, key)).collect();
        let missing: Vec<(Namespace, Hash)> = wants
            .iter()
            .zip(&found)
            .filter(|(_, hit)| hit.is_none())
            .map(|(want, _)| *want)
            .collect();
        let frames = self.objects.frames(&missing)?;
        let frame_bytes: usize = frames.iter().flatten().map(Vec::len).sum();
        self.fetched_bytes += frame_bytes as u64;
        let mut fetched = self.objects.unframer().decode_many(&self.objects, &missing, frames)?.into_iter();
        for (index, want) in wants.iter().enumerate() {
            if found[index].is_some() {
                continue;
            }
            let bytes = fetched
                .next()
                .expect("one answer per want")
                .ok_or(nanoversion_core::Refusal::Missing {
                    what: "object",
                    key: want.1,
                })?;
            self.fetched_objects += 1;
            if cached {
                self.cache.put(want.0, &want.1, &bytes)?;
            }
            found[index] = Some(bytes);
        }
        Ok(found.into_iter().map(|bytes| bytes.expect("every want found")).collect())
    }

    pub fn walk_trees(&mut self, root: Hash) -> Result<Vec<FileEntry>, NvError> {
        let entries_max = self.objects.limits().tree_entries_max;
        let mut files = Vec::new();
        let mut level: Vec<(String, Hash)> = vec![(String::new(), root)];
        while !level.is_empty() {
            let wants: Vec<(Namespace, Hash)> = level.iter().map(|(_, hash)| (Namespace::Tree, *hash)).collect();
            let trees = self.fetch(&wants, true)?;
            let mut next = Vec::new();
            for ((prefix, _), bytes) in level.iter().zip(trees) {
                for entry in decode_tree(&bytes, entries_max)?.entries {
                    let path = join(prefix, &entry.name);
                    match entry.kind {
                        EntryKind::Directory if self.state.wants_directory(&path) => next.push((path, entry.hash)),
                        EntryKind::Directory => {}
                        EntryKind::File(kind) if self.state.in_sparse(&path) => files.push(FileEntry {
                            path: path_of(&path)?,
                            kind,
                            blob: entry.hash,
                            bytes: entry.bytes,
                        }),
                        EntryKind::File(_) => {}
                    }
                }
            }
            level = next;
        }
        Ok(files)
    }

    pub fn write_files(&mut self, files: &[FileEntry]) -> Result<(), NvError> {
        let chunk = self.objects.limits().objects_wants_max.max(1) as usize;
        for group in files.chunks(chunk) {
            let unique: BTreeSet<Hash> = group.iter().map(|file| file.blob).collect();
            let wants: Vec<(Namespace, Hash)> = unique.iter().map(|hash| (Namespace::Blob, *hash)).collect();
            let blobs: BTreeMap<Hash, Vec<u8>> = unique.iter().copied().zip(self.fetch(&wants, false)?).collect();
            for file in group {
                let bytes = &blobs[&file.blob];
                if bytes.len() as u64 != file.bytes {
                    return Err(state(format!(
                        "{} is {} bytes in the tree but its blob holds {}",
                        file.path.as_str(),
                        file.bytes,
                        bytes.len()
                    )));
                }
                let mtime_ns = self.write_file(&file.path, file.kind, bytes)?;
                let tracked = Tracked {
                    kind: file.kind,
                    blob: file.blob,
                    bytes: bytes.len() as u64,
                    mtime_ns,
                };
                self.index.insert(file.path.clone(), tracked);
            }
        }
        Ok(())
    }

    pub fn write_file(&self, path: &Path, kind: Kind, bytes: &[u8]) -> Result<u128, NvError> {
        if path.as_str().contains('\n') {
            return Err(state(format!("path {:?} has a newline", path.as_str())));
        }
        let full = self.root.join(path.as_str());
        let parent = full.parent().expect("file has a parent directory");
        std::fs::create_dir_all(parent).map_err(io_at("create", parent))?;
        if let Ok(existing) = std::fs::symlink_metadata(&full) {
            if existing.is_dir() {
                std::fs::remove_dir(&full).map_err(io_at("replace directory", &full))?;
            } else {
                std::fs::remove_file(&full).map_err(io_at("replace", &full))?;
            }
        }
        if kind == Kind::Symlink {
            let target = std::str::from_utf8(bytes).map_err(|_| state(format!("symlink {} target is not utf-8", path.as_str())))?;
            std::os::unix::fs::symlink(target, &full).map_err(io_at("symlink", &full))?;
        } else {
            let temporary = parent.join(format!(".nv-tmp-{}", Hash::of(path.as_str().as_bytes()).to_hex()));
            std::fs::write(&temporary, bytes).map_err(io_at("write", &temporary))?;
            let mode = if kind == Kind::Executable { 0o755 } else { 0o644 };
            std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(mode)).map_err(io("set permissions"))?;
            std::fs::rename(&temporary, &full).map_err(io_at("rename to", &full))?;
        }
        let metadata = std::fs::symlink_metadata(&full).map_err(io_at("stat", &full))?;
        Ok(mtime_ns(&metadata))
    }

    pub fn remove_file(&mut self, path: &Path) -> Result<(), NvError> {
        let full = self.root.join(path.as_str());
        match std::fs::remove_file(&full) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(io_at("remove", &full)(error)),
        }
        let mut parent = full.parent().map(PathBuf::from);
        while let Some(directory) = parent {
            if directory == self.root || std::fs::remove_dir(&directory).is_err() {
                break;
            }
            parent = directory.parent().map(PathBuf::from);
        }
        self.index.remove(path);
        Ok(())
    }

    pub fn apply(&mut self, changes: &[Change]) -> Result<(usize, usize), NvError> {
        let mut puts = Vec::new();
        let mut removed = 0;
        let selected: Vec<&Change> = changes
            .iter()
            .filter(|change| self.state.in_sparse(change.path().as_str()))
            .collect();
        for change in selected {
            match change {
                Change::Delete { path } => {
                    self.remove_file(path)?;
                    removed += 1;
                }
                Change::Put { path, kind, blob, bytes } => puts.push(FileEntry {
                    path: path.clone(),
                    kind: *kind,
                    blob: *blob,
                    bytes: *bytes,
                }),
            }
        }
        self.write_files(&puts)?;
        Ok((puts.len(), removed))
    }

    pub fn has_tracked_under(&self, prefix: &str) -> bool {
        let Ok(bound) = Path::new(prefix) else {
            return false;
        };
        let prefix_slash = format!("{prefix}/");
        for key in self.index.range((Bound::Excluded(bound), Bound::Unbounded)).map(|(key, _)| key) {
            if key.as_str().starts_with(&prefix_slash) {
                return true;
            }
            if !key.as_str().starts_with(prefix) {
                break;
            }
        }
        false
    }

    pub fn restore_tracked(&mut self, paths: &[Path]) -> Result<usize, NvError> {
        let mut files = Vec::new();
        for path in paths {
            if let Some(tracked) = self.index.get(path) {
                files.push(FileEntry {
                    path: path.clone(),
                    kind: tracked.kind,
                    blob: tracked.blob,
                    bytes: tracked.bytes,
                });
            }
        }
        let count = files.len();
        self.write_files(&files)?;
        Ok(count)
    }

    pub fn commit_local(&mut self, local: &[LocalChange], author: String, message: &str, time_ms: u64) -> Result<Hash, NvError> {
        let mut changes = Vec::with_capacity(local.len());
        let mut tracked = Vec::new();
        for change in local {
            let Some((kind, _, _, mtime_ns)) = change.current else {
                changes.push(Change::Delete { path: change.path.clone() });
                continue;
            };
            let content = Work::read_content(&self.root.join(change.path.as_str()), kind)?;
            let blob = self.server.put_blob(&content)?;
            let bytes = content.len() as u64;
            changes.push(Change::Put {
                path: change.path.clone(),
                kind,
                blob,
                bytes,
            });
            tracked.push((
                change.path.clone(),
                Tracked {
                    kind,
                    blob,
                    bytes,
                    mtime_ns,
                },
            ));
        }
        let changeset = Changeset {
            parents: self.state.head().into_iter().collect(),
            author,
            message: message.to_string(),
            time_ms,
            changes,
        };
        let id = self.server.commit(&changeset)?;
        for change in local.iter().filter(|change| change.current.is_none()) {
            self.index.remove(&change.path);
        }
        self.index.extend(tracked);
        self.state.pending.push(id);
        self.save()?;
        Ok(id)
    }

    fn working_files(
        &self,
        directory: &std::path::Path,
        prefix: &str,
        ignore: &mut IgnoreStack,
        ancestor_ignored: bool,
        out: &mut Vec<(Path, PathBuf, Metadata)>,
    ) -> Result<(), NvError> {
        let checkpoint = ignore.checkpoint();
        if !ancestor_ignored {
            ignore.push_directory(directory, prefix)?;
        }
        let mut names: Vec<(String, PathBuf)> = Vec::new();
        for entry in std::fs::read_dir(directory).map_err(io_at("read", directory))? {
            let entry = entry.map_err(io("read directory entry"))?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|name| state(format!("file name {name:?} is not utf-8")))?;
            names.push((name, entry.path()));
        }
        names.sort();
        for (name, full) in names {
            if (prefix.is_empty() && name == STATE_DIRECTORY) || name == ".git" || name.starts_with(".nv-tmp-") {
                continue;
            }
            let relative = join(prefix, &name);
            let metadata = std::fs::symlink_metadata(&full).map_err(io_at("stat", &full))?;
            if metadata.is_dir() {
                if !self.state.wants_directory(&relative) {
                    continue;
                }
                let dir_ignored = ancestor_ignored || ignore.is_ignored(&relative, true);
                if dir_ignored && !self.has_tracked_under(&relative) {
                    continue;
                }
                self.working_files(&full, &relative, ignore, dir_ignored, out)?;
            } else if self.state.in_sparse(&relative) {
                let path = path_of(&relative)?;
                let tracked = self.index.contains_key(&path);
                if !tracked && (ancestor_ignored || ignore.is_ignored(&relative, false)) {
                    continue;
                }
                out.push((path, full, metadata));
            }
        }
        ignore.restore(checkpoint);
        Ok(())
    }

    pub fn read_content(full: &std::path::Path, kind: Kind) -> Result<Vec<u8>, NvError> {
        if kind == Kind::Symlink {
            let target = std::fs::read_link(full).map_err(io_at("read link", full))?;
            let text = target.to_str().ok_or_else(|| state("symlink target is not utf-8"))?;
            return Ok(text.as_bytes().to_vec());
        }
        std::fs::read(full).map_err(io_at("read", full))
    }

    pub fn scan(&mut self) -> Result<Vec<LocalChange>, NvError> {
        let mut files = Vec::new();
        let mut ignore = IgnoreStack::new();
        let root = self.root.clone();
        self.working_files(&root, "", &mut ignore, false, &mut files)?;
        let mut changes = Vec::new();
        let mut seen = BTreeSet::new();
        let mut refreshed = false;
        for (path, full, metadata) in files {
            seen.insert(path.clone());
            let kind = kind_of(&metadata);
            let mtime = mtime_ns(&metadata);
            let tracked = self.index.get(&path).cloned();
            if let Some(tracked) = &tracked
                && tracked.kind == kind
                && tracked.bytes == metadata.len()
                && tracked.mtime_ns == mtime
            {
                continue;
            }
            let content = Work::read_content(&full, kind)?;
            let blob = Hash::of(&content);
            let current = Some((kind, blob, content.len() as u64, mtime));
            match tracked {
                Some(tracked) if tracked.kind == kind && tracked.blob == blob => {
                    self.index.insert(
                        path,
                        Tracked {
                            mtime_ns: mtime,
                            ..tracked
                        },
                    );
                    refreshed = true;
                }
                Some(_) => changes.push(LocalChange {
                    path,
                    state: LocalState::Modified,
                    current,
                }),
                None => changes.push(LocalChange {
                    path,
                    state: LocalState::Added,
                    current,
                }),
            }
        }
        for path in self.index.keys().filter(|path| !seen.contains(*path)) {
            changes.push(LocalChange {
                path: path.clone(),
                state: LocalState::Deleted,
                current: None,
            });
        }
        changes.sort_by(|a, b| a.path.cmp(&b.path));
        if refreshed {
            self.save()?;
        }
        Ok(changes)
    }
}
