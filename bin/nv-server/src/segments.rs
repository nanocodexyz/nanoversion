use crate::keyhash::HashKeyed;
use crate::tier::{Cache, Usage};
use nanoversion_core::segment::{
    RECORD_HEADER_BYTES, RECORD_MAGIC, crc32, encode_record, namespace_from_tag, namespace_tag, record_bytes, scan,
};
use nanoversion_core::{Canary, Hash, Namespace};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub const SEGMENT_SUFFIX: &str = ".seg";
pub const INDEX_SUFFIX: &str = ".idx";
pub const INDEX_TEMPORARY_SUFFIX: &str = ".idx.tmp";
const INDEX_MAGIC: u32 = 0x6E76_6931;
const INDEX_HEADER_BYTES: usize = 4 + 8 + 8;
const INDEX_ENTRY_BYTES: usize = 2 + 32 + 4;
const INDEX_TRAILER_BYTES: usize = 4;
pub const READ_GAP_BYTES_MAX: u64 = 64 * 1024;
pub const READ_RUN_BYTES_MAX: u64 = 4 * 1024 * 1024;

type Key = (Namespace, Hash);

#[derive(Clone, Copy)]
struct Location {
    segment: u64,
    offset: u64,
    bytes: u32,
}

impl Location {
    fn end(&self) -> u64 {
        self.offset + record_bytes(self.bytes as usize) as u64
    }
}

fn encode_into(encoded: &mut Vec<u8>, namespace: Namespace, key: &Hash, payload: &[u8]) {
    let length = u32::try_from(payload.len()).expect("record payload fits u32");
    let start = encoded.len();
    encoded.extend_from_slice(&RECORD_MAGIC.to_le_bytes());
    encoded.extend_from_slice(&length.to_le_bytes());
    encoded.extend_from_slice(&namespace_tag(namespace));
    encoded.extend_from_slice(&key.0);
    encoded.extend_from_slice(payload);
    let crc = crc32(&encoded[start..]);
    encoded.extend_from_slice(&crc.to_le_bytes());
    assert_eq!(encoded.len() - start, record_bytes(payload.len()));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IndexError {
    Truncated,
    Checksum,
    Magic,
    Stale,
    Length,
    Tag,
    Layout,
}

fn encode_index(segment_bytes: u64, entries: &[(Key, Location)]) -> Vec<u8> {
    let mut encoded = Vec::with_capacity(INDEX_HEADER_BYTES + entries.len() * INDEX_ENTRY_BYTES + INDEX_TRAILER_BYTES);
    encoded.extend_from_slice(&INDEX_MAGIC.to_le_bytes());
    encoded.extend_from_slice(&segment_bytes.to_le_bytes());
    encoded.extend_from_slice(&(entries.len() as u64).to_le_bytes());
    let mut expected_offset = 0u64;
    for ((namespace, key), location) in entries {
        assert_eq!(location.offset, expected_offset);
        expected_offset = location.end();
        encoded.extend_from_slice(&namespace_tag(*namespace));
        encoded.extend_from_slice(&key.0);
        encoded.extend_from_slice(&location.bytes.to_le_bytes());
    }
    let crc = crc32(&encoded);
    encoded.extend_from_slice(&crc.to_le_bytes());
    assert_eq!(expected_offset, segment_bytes);
    assert_eq!(
        encoded.len(),
        INDEX_HEADER_BYTES + entries.len() * INDEX_ENTRY_BYTES + INDEX_TRAILER_BYTES
    );
    encoded
}

fn decode_index(bytes: &[u8], id: u64, segment_bytes: u64, payload_bytes_max: u64) -> Result<Vec<(Key, Location)>, IndexError> {
    if bytes.len() < INDEX_HEADER_BYTES + INDEX_TRAILER_BYTES {
        return Err(IndexError::Truncated);
    }
    let (body, trailer) = bytes.split_at(bytes.len() - INDEX_TRAILER_BYTES);
    if crc32(body) != u32::from_le_bytes(trailer.try_into().expect("four")) {
        return Err(IndexError::Checksum);
    }
    if u32::from_le_bytes(body[0..4].try_into().expect("four")) != INDEX_MAGIC {
        return Err(IndexError::Magic);
    }
    if u64::from_le_bytes(body[4..12].try_into().expect("eight")) != segment_bytes {
        return Err(IndexError::Stale);
    }
    let count = u64::from_le_bytes(body[12..20].try_into().expect("eight"));
    let (chunks, remainder) = body[INDEX_HEADER_BYTES..].as_chunks::<INDEX_ENTRY_BYTES>();
    if !remainder.is_empty() || chunks.len() as u64 != count {
        return Err(IndexError::Length);
    }
    let mut entries = Vec::with_capacity(chunks.len());
    let mut expected_offset = 0u64;
    for chunk in chunks {
        let namespace = namespace_from_tag([chunk[0], chunk[1]]).ok_or(IndexError::Tag)?;
        let key = Hash(chunk[2..34].try_into().expect("32 bytes"));
        let payload_bytes = u32::from_le_bytes(chunk[34..38].try_into().expect("four"));
        if u64::from(payload_bytes) > payload_bytes_max {
            return Err(IndexError::Layout);
        }
        let location = Location {
            segment: id,
            offset: expected_offset,
            bytes: payload_bytes,
        };
        expected_offset = location.end();
        if expected_offset > segment_bytes {
            return Err(IndexError::Layout);
        }
        entries.push(((namespace, key), location));
    }
    if expected_offset != segment_bytes {
        return Err(IndexError::Layout);
    }
    Ok(entries)
}

fn write_index(root: &std::path::Path, id: u64, segment_bytes: u64, entries: &[(Key, Location)]) -> Result<(), String> {
    let encoded = encode_index(segment_bytes, entries);
    let temporary = root.join(format!("{id:016}{INDEX_TEMPORARY_SUFFIX}"));
    let path = index_path(root, id);
    std::fs::write(&temporary, &encoded).map_err(|error| format!("write {}: {error}", temporary.display()))?;
    std::fs::rename(&temporary, &path).map_err(|error| format!("rename {}: {error}", path.display()))
}

fn read_payload(file: &File, location: &Location) -> Option<Vec<u8>> {
    let mut frame = vec![0u8; location.bytes as usize];
    file.read_exact_at(&mut frame, location.offset + RECORD_HEADER_BYTES as u64).ok()?;
    Some(frame)
}

struct Segment {
    file: Arc<File>,
    bytes: u64,
    keys: Vec<Key>,
    used: u64,
}

struct Segments {
    index: HashMap<Key, Location, HashKeyed>,
    segments: BTreeMap<u64, Segment>,
    active: Option<(u64, File)>,
    bytes: u64,
    tick: u64,
    evictions: u64,
}

pub struct SegmentCache {
    root: PathBuf,
    bytes_max: u64,
    segment_bytes_max: u64,
    state: Mutex<Segments>,
}

fn segment_path(root: &std::path::Path, id: u64) -> PathBuf {
    root.join(format!("{id:016}{SEGMENT_SUFFIX}"))
}

fn index_path(root: &std::path::Path, id: u64) -> PathBuf {
    root.join(format!("{id:016}{INDEX_SUFFIX}"))
}

fn segment_ids(root: &std::path::Path) -> Result<Vec<u64>, String> {
    let mut ids = Vec::new();
    for entry in std::fs::read_dir(root).map_err(|error| format!("read {}: {error}", root.display()))? {
        let entry = entry.map_err(|error| format!("read dir: {error}"))?;
        let name = entry.file_name();
        let Some(stem) = name.to_str().and_then(|name| name.strip_suffix(SEGMENT_SUFFIX)) else {
            continue;
        };
        if let Ok(id) = stem.parse::<u64>() {
            ids.push(id);
        }
    }
    ids.sort_unstable();
    Ok(ids)
}

impl SegmentCache {
    pub fn open(root: PathBuf, bytes_max: u64, segment_bytes_max: u64) -> Result<SegmentCache, String> {
        assert!(segment_bytes_max > 0 && bytes_max > 0);
        std::fs::create_dir_all(&root).map_err(|error| format!("create {}: {error}", root.display()))?;
        let mut state = Segments {
            index: HashMap::default(),
            segments: BTreeMap::new(),
            active: None,
            bytes: 0,
            tick: 0,
            evictions: 0,
        };
        for id in segment_ids(&root)? {
            let path = segment_path(&root, id);
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
                .map_err(|error| format!("open {}: {error}", path.display()))?;
            let file_bytes = file.metadata().map_err(|error| format!("stat {}: {error}", path.display()))?.len();
            let indexed = std::fs::read(index_path(&root, id))
                .ok()
                .and_then(|bytes| decode_index(&bytes, id, file_bytes, segment_bytes_max).ok());
            let (entries, valid_bytes) = match indexed {
                Some(entries) => (entries, file_bytes),
                None => {
                    let bytes = std::fs::read(&path).map_err(|error| format!("read {}: {error}", path.display()))?;
                    let scanned = scan(&bytes, segment_bytes_max, Canary::None);
                    if scanned.valid_bytes < bytes.len() as u64 {
                        file.set_len(scanned.valid_bytes)
                            .map_err(|error| format!("truncate {}: {error}", path.display()))?;
                    }
                    let entries: Vec<(Key, Location)> = scanned
                        .records
                        .iter()
                        .map(|record| {
                            let location = Location {
                                segment: id,
                                offset: record.offset,
                                bytes: record.payload_bytes,
                            };
                            ((record.namespace, record.key), location)
                        })
                        .collect();
                    if let Err(error) = write_index(&root, id, scanned.valid_bytes, &entries) {
                        eprintln!("nv-server daemon: {error}");
                    }
                    (entries, scanned.valid_bytes)
                }
            };
            state.index.reserve(entries.len());
            let mut keys = Vec::with_capacity(entries.len());
            for (key, location) in entries {
                state.index.insert(key, location);
                keys.push(key);
            }
            state.tick += 1;
            state.bytes += valid_bytes;
            let segment = Segment {
                file: Arc::new(file),
                bytes: valid_bytes,
                keys,
                used: state.tick,
            };
            state.segments.insert(id, segment);
        }
        let cache = SegmentCache {
            root,
            bytes_max,
            segment_bytes_max,
            state: Mutex::new(state),
        };
        cache.evict(&mut cache.state.lock().expect("segments lock"));
        Ok(cache)
    }

    fn seal(&self, state: &Segments, id: u64) {
        let segment = state.segments.get(&id).expect("sealed segment is indexed");
        let entries: Option<Vec<(Key, Location)>> = segment
            .keys
            .iter()
            .map(|key| {
                let location = *state.index.get(key)?;
                (location.segment == id).then_some((*key, location))
            })
            .collect();
        let Some(entries) = entries else {
            return;
        };
        if let Err(error) = write_index(&self.root, id, segment.bytes, &entries) {
            eprintln!("nv-server daemon: {error}");
        }
    }

    fn rotate(&self, state: &mut Segments) -> Result<(), String> {
        if let Some((sealed, _)) = state.active.take() {
            self.seal(state, sealed);
        }
        let id = state.segments.last_key_value().map_or(0, |(id, _)| id + 1);
        let _ = std::fs::remove_file(index_path(&self.root, id));
        let path = segment_path(&self.root, id);
        let writer = OpenOptions::new()
            .create_new(true)
            .append(true)
            .open(&path)
            .map_err(|error| format!("create {}: {error}", path.display()))?;
        let reader = File::open(&path).map_err(|error| format!("open {}: {error}", path.display()))?;
        state.tick += 1;
        let segment = Segment {
            file: Arc::new(reader),
            bytes: 0,
            keys: Vec::new(),
            used: state.tick,
        };
        state.segments.insert(id, segment);
        state.active = Some((id, writer));
        Ok(())
    }

    fn evict(&self, state: &mut Segments) {
        while state.bytes > self.bytes_max {
            let active = state.active.as_ref().map(|(id, _)| *id);
            let victim = state
                .segments
                .iter()
                .filter(|(id, _)| Some(**id) != active)
                .min_by_key(|(id, segment)| (segment.used, **id))
                .map(|(id, _)| *id);
            let Some(victim) = victim else {
                return;
            };
            let segment = state.segments.remove(&victim).expect("victim exists");
            for key in &segment.keys {
                if state.index.get(key).is_some_and(|location| location.segment == victim) {
                    state.index.remove(key);
                }
            }
            state.bytes -= segment.bytes;
            state.evictions += 1;
            let _ = std::fs::remove_file(index_path(&self.root, victim));
            let _ = std::fs::remove_file(segment_path(&self.root, victim));
        }
    }

    fn append(&self, state: &mut Segments, namespace: Namespace, key: &Hash, frame: &[u8]) -> Result<(), String> {
        let record = encode_record(namespace, key, frame);
        let full = state.segments.get(&state.active.as_ref().map_or(u64::MAX, |(id, _)| *id));
        if full.is_none_or(|segment| segment.bytes + record.len() as u64 > self.segment_bytes_max) {
            self.rotate(state)?;
        }
        let (id, writer) = state.active.as_mut().expect("rotated to an active segment");
        let id = *id;
        writer.write_all(&record).map_err(|error| format!("append segment {id}: {error}"))?;
        let segment = state.segments.get_mut(&id).expect("active segment is indexed");
        let location = Location {
            segment: id,
            offset: segment.bytes,
            bytes: u32::try_from(frame.len()).expect("record fits a segment"),
        };
        segment.bytes += record.len() as u64;
        segment.keys.push((namespace, *key));
        state.bytes += record.len() as u64;
        state.index.insert((namespace, *key), location);
        Ok(())
    }
}

impl SegmentCache {
    fn active_bytes(&self, state: &Segments) -> Option<u64> {
        let (id, _) = state.active.as_ref()?;
        Some(state.segments.get(id).expect("active segment is indexed").bytes)
    }

    fn flush(&self, state: &mut Segments, bytes: &[u8], staged: &mut Vec<(Key, Location)>) -> Result<(), String> {
        if staged.is_empty() {
            assert!(bytes.is_empty());
            return Ok(());
        }
        let (id, writer) = state.active.as_mut().expect("staged records have an active segment");
        let id = *id;
        writer.write_all(bytes).map_err(|error| format!("append segment {id}: {error}"))?;
        let segment = state.segments.get_mut(&id).expect("active segment is indexed");
        for (key, location) in staged.iter() {
            assert_eq!(location.segment, id);
            assert_eq!(location.offset, segment.bytes);
            segment.bytes = location.end();
            segment.keys.push(*key);
        }
        state.bytes += bytes.len() as u64;
        for (key, location) in staged.drain(..) {
            state.index.insert(key, location);
        }
        Ok(())
    }

    fn append_many(&self, state: &mut Segments, encoded: &[u8], spans: &[(Key, usize, u32)]) -> Result<(), String> {
        let mut staged: Vec<(Key, Location)> = Vec::new();
        let mut seen: HashSet<Key, HashKeyed> = HashSet::with_capacity_and_hasher(spans.len(), HashKeyed::default());
        let mut run_start = 0usize;
        let mut run_end = 0usize;
        for &(key, start, bytes) in spans {
            let end = start + record_bytes(bytes as usize);
            if state.index.contains_key(&key) || !seen.insert(key) {
                self.flush(state, &encoded[run_start..run_end], &mut staged)?;
                run_start = end;
                run_end = end;
                continue;
            }
            let pending = (run_end - run_start) as u64;
            let fits = self
                .active_bytes(state)
                .is_some_and(|used| used + pending + (end - start) as u64 <= self.segment_bytes_max);
            if !fits {
                self.flush(state, &encoded[run_start..run_end], &mut staged)?;
                run_start = start;
                run_end = start;
                self.rotate(state)?;
            }
            assert_eq!(run_end, start);
            let used = self.active_bytes(state).expect("an active segment");
            let id = state.active.as_ref().expect("an active segment").0;
            staged.push((
                key,
                Location {
                    segment: id,
                    offset: used + (run_end - run_start) as u64,
                    bytes,
                },
            ));
            run_end = end;
        }
        self.flush(state, &encoded[run_start..run_end], &mut staged)
    }
}

impl Cache for SegmentCache {
    fn lookup(&self, namespace: Namespace, key: &Hash) -> Option<Vec<u8>> {
        let (location, file) = {
            let mut state = self.state.lock().expect("segments lock");
            let location = *state.index.get(&(namespace, *key))?;
            state.tick += 1;
            let tick = state.tick;
            let segment = state.segments.get_mut(&location.segment).expect("indexed segment exists");
            segment.used = tick;
            (location, Arc::clone(&segment.file))
        };
        let mut frame = vec![0u8; location.bytes as usize];
        file.read_exact_at(&mut frame, location.offset + RECORD_HEADER_BYTES as u64).ok()?;
        Some(frame)
    }

    fn insert(&self, namespace: Namespace, key: &Hash, frame: &[u8]) {
        if record_bytes(frame.len()) as u64 > self.segment_bytes_max {
            return;
        }
        let mut state = self.state.lock().expect("segments lock");
        if state.index.contains_key(&(namespace, *key)) {
            return;
        }
        if let Err(error) = self.append(&mut state, namespace, key, frame) {
            eprintln!("nv-server daemon: {error}");
            state.active = None;
            return;
        }
        self.evict(&mut state);
    }

    fn lookup_many(&self, keys: &[Key]) -> Vec<Option<Vec<u8>>> {
        let mut hits: Vec<(usize, Location)> = Vec::with_capacity(keys.len());
        let mut files: BTreeMap<u64, Arc<File>> = BTreeMap::new();
        {
            let mut state = self.state.lock().expect("segments lock");
            let state = &mut *state;
            hits.extend(
                keys.iter()
                    .enumerate()
                    .filter_map(|(index, key)| state.index.get(key).map(|location| (index, *location))),
            );
            if !hits.is_empty() {
                state.tick += 1;
            }
            let tick = state.tick;
            for (_, location) in &hits {
                if files.contains_key(&location.segment) {
                    continue;
                }
                let segment = state.segments.get_mut(&location.segment).expect("indexed segment exists");
                segment.used = tick;
                files.insert(location.segment, Arc::clone(&segment.file));
            }
        }
        let mut answers: Vec<Option<Vec<u8>>> = vec![None; keys.len()];
        hits.sort_unstable_by_key(|(index, location)| (location.segment, location.offset, *index));
        let mut run: Vec<u8> = Vec::new();
        let mut first = 0;
        while first < hits.len() {
            let head = hits[first].1;
            let mut end = head.end();
            let mut last = first + 1;
            while let Some((_, next)) = hits.get(last) {
                let joins = next.segment == head.segment
                    && next.offset <= end + READ_GAP_BYTES_MAX
                    && next.end().max(end) - head.offset <= READ_RUN_BYTES_MAX;
                if !joins {
                    break;
                }
                end = end.max(next.end());
                last += 1;
            }
            let file = files.get(&head.segment).expect("hit segment has a file");
            let group = &hits[first..last];
            if group.len() == 1 {
                answers[group[0].0] = read_payload(file, &head);
            } else {
                run.clear();
                run.resize((end - head.offset) as usize, 0);
                let read = file.read_exact_at(&mut run, head.offset).is_ok();
                for (index, location) in group {
                    answers[*index] = match read {
                        true => {
                            let from = (location.offset - head.offset) as usize + RECORD_HEADER_BYTES;
                            Some(run[from..from + location.bytes as usize].to_vec())
                        }
                        false => read_payload(file, location),
                    };
                }
            }
            first = last;
        }
        answers
    }

    fn insert_many(&self, items: &[(Key, &[u8])]) {
        let mut encoded: Vec<u8> = Vec::with_capacity(items.iter().map(|(_, frame)| record_bytes(frame.len())).sum());
        let mut spans: Vec<(Key, usize, u32)> = Vec::with_capacity(items.len());
        for ((namespace, key), frame) in items {
            if record_bytes(frame.len()) as u64 > self.segment_bytes_max {
                continue;
            }
            let start = encoded.len();
            encode_into(&mut encoded, *namespace, key, frame);
            spans.push((
                (*namespace, *key),
                start,
                u32::try_from(frame.len()).expect("record fits a segment"),
            ));
        }
        if spans.is_empty() {
            return;
        }
        let mut state = self.state.lock().expect("segments lock");
        if let Err(error) = self.append_many(&mut state, &encoded, &spans) {
            eprintln!("nv-server daemon: {error}");
            state.active = None;
        }
        self.evict(&mut state);
    }

    fn usage(&self) -> Usage {
        let state = self.state.lock().expect("segments lock");
        Usage {
            objects: state.index.len() as u64,
            bytes: state.bytes,
            bytes_max: self.bytes_max,
            evictions: state.evictions,
        }
    }
}
