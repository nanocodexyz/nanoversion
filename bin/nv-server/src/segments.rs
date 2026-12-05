use crate::tier::{Cache, Usage};
use nanoversion_core::segment::{RECORD_HEADER_BYTES, encode_record, record_bytes, scan};
use nanoversion_core::{Canary, Hash, Namespace};
use std::collections::{BTreeMap, HashMap};
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

pub const SEGMENT_SUFFIX: &str = ".seg";

type Key = (Namespace, Hash);

#[derive(Clone, Copy)]
struct Location {
    segment: u64,
    offset: u64,
    bytes: u32,
}

struct Segment {
    file: Arc<File>,
    bytes: u64,
    keys: Vec<Key>,
    used: u64,
}

struct Segments {
    index: HashMap<Key, Location>,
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
            index: HashMap::new(),
            segments: BTreeMap::new(),
            active: None,
            bytes: 0,
            tick: 0,
            evictions: 0,
        };
        for id in segment_ids(&root)? {
            let path = segment_path(&root, id);
            let bytes = std::fs::read(&path).map_err(|error| format!("read {}: {error}", path.display()))?;
            let scanned = scan(&bytes, segment_bytes_max, Canary::None);
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
                .map_err(|error| format!("open {}: {error}", path.display()))?;
            if scanned.valid_bytes < bytes.len() as u64 {
                file.set_len(scanned.valid_bytes)
                    .map_err(|error| format!("truncate {}: {error}", path.display()))?;
            }
            let mut keys = Vec::with_capacity(scanned.records.len());
            for record in &scanned.records {
                let key = (record.namespace, record.key);
                let location = Location {
                    segment: id,
                    offset: record.offset,
                    bytes: record.payload_bytes,
                };
                state.index.insert(key, location);
                keys.push(key);
            }
            state.tick += 1;
            state.bytes += scanned.valid_bytes;
            let segment = Segment {
                file: Arc::new(file),
                bytes: scanned.valid_bytes,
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

    fn rotate(&self, state: &mut Segments) -> Result<(), String> {
        let id = state.segments.last_key_value().map_or(0, |(id, _)| id + 1);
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
