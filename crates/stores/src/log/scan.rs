use super::{
    LogStore, Peer, RECORD_HEADER_BYTES, RECORD_TRAILER_BYTES, SCAN_CHUNK_BYTES, SEALED_SUFFIX, SEGMENT_SUFFIX, Writer, checksum,
    encode_record, parse_header, unavailable,
};
use crate::StoreCanary;
use crate::index::{LENGTH_INLINE_MAX, Location, tag};
use nanoversion_core::{Hash, Namespace, StoreError};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::sync::atomic::Ordering;

pub const INDEX_ENTRY_BYTES: u64 = 16;

impl LogStore {
    pub(super) fn append(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) -> Result<(), StoreError> {
        let record = encode_record(namespace, key, bytes);
        let mut slot = self.writer.lock().expect("log writer lock");
        let writer = self.writable(&mut slot, record.len() as u64)?;
        let location = Location {
            segment: writer.segment,
            offset: writer.bytes,
            length_hint: bytes.len() as u64,
        };
        let path = self.segment_path(&writer.name, SEGMENT_SUFFIX);
        if let Err(error) = (&*writer.file).write_all(&record) {
            if self.config.sync_writes {
                let _ = writer.file.sync_data();
            }
            *slot = None;
            return Err(unavailable("append", &path, &error));
        }
        writer.bytes += record.len() as u64;
        self.appended_bytes.fetch_add(record.len() as u64, Ordering::Relaxed);
        let tag = tag(namespace, key);
        writer.entries.push([tag, location.pack()]);
        self.index.write().expect("log index lock").insert(tag, location)
    }

    fn writable<'a>(&self, slot: &'a mut Option<Writer>, record_bytes: u64) -> Result<&'a mut Writer, StoreError> {
        if slot
            .as_ref()
            .is_some_and(|writer| writer.bytes + record_bytes > self.config.log_segment_bytes_max)
        {
            let full = slot.take().expect("writer present");
            self.seal(full)?;
        }
        if slot.is_none() {
            *slot = Some(self.create_segment()?);
        }
        Ok(slot.as_mut().expect("writer present"))
    }

    fn create_segment(&self) -> Result<Writer, StoreError> {
        let sequence = self.sequence.fetch_add(1, Ordering::Relaxed);
        let name = format!("{}-{sequence:06}", self.instance);
        let path = self.segment_path(&name, SEGMENT_SUFFIX);
        let file = OpenOptions::new()
            .read(true)
            .append(true)
            .create_new(true)
            .open(&path)
            .map_err(|error| unavailable("create", &path, &error))?;
        let reader = file.try_clone().map_err(|error| unavailable("clone", &path, &error))?;
        let segment = self.register(reader)?;
        Ok(Writer {
            segment,
            name,
            file: Arc::new(file),
            bytes: 0,
            entries: Vec::new(),
        })
    }

    fn seal(&self, writer: Writer) -> Result<(), StoreError> {
        let path = self.segment_path(&writer.name, SEGMENT_SUFFIX);
        if self.config.sync_writes {
            writer.file.sync_data().map_err(|error| unavailable("sync", &path, &error))?;
        }
        let mut bytes = Vec::with_capacity(writer.entries.len() * INDEX_ENTRY_BYTES as usize + 8);
        let kept = match self.config.canary {
            StoreCanary::LogSealDropsLastEntry => writer.entries.len().saturating_sub(1),
            _ => writer.entries.len(),
        };
        for [tag, packed] in &writer.entries[..kept] {
            bytes.extend_from_slice(&tag.to_le_bytes());
            bytes.extend_from_slice(&(packed & ((1 << 48) - 1)).to_le_bytes());
        }
        let sum = checksum(&[&bytes]);
        bytes.extend_from_slice(&sum.to_le_bytes());
        let temp = self.root.join("tmp").join(format!("{}{SEALED_SUFFIX}", writer.name));
        fs::write(&temp, &bytes).map_err(|error| unavailable("write", &temp, &error))?;
        let target = self.segment_path(&writer.name, SEALED_SUFFIX);
        fs::rename(&temp, &target).map_err(|error| unavailable("rename", &target, &error))
    }

    pub(super) fn sync_objects(&self) -> Result<(), StoreError> {
        if !self.config.sync_writes {
            return Ok(());
        }
        let target = self.appended_bytes.load(Ordering::Acquire);
        let mut synced = self.synced.lock().expect("log sync lock");
        if *synced >= target {
            return Ok(());
        }
        let (file, name, appended) = {
            let slot = self.writer.lock().expect("log writer lock");
            let appended = self.appended_bytes.load(Ordering::Acquire);
            match slot.as_ref() {
                Some(writer) => (Arc::clone(&writer.file), writer.name.clone(), appended),
                None => {
                    *synced = appended;
                    return Ok(());
                }
            }
        };
        file.sync_data()
            .map_err(|error| unavailable("sync", &self.segment_path(&name, SEGMENT_SUFFIX), &error))?;
        assert!(appended >= target);
        *synced = appended;
        Ok(())
    }

    pub(super) fn refresh(&self) -> Result<bool, StoreError> {
        self.refreshes.fetch_add(1, Ordering::Relaxed);
        let mut peers = self.peers.lock().expect("log peers lock");
        let directory = self.root.join("segments");
        let modified = fs::metadata(&directory)
            .and_then(|metadata| metadata.modified())
            .map_err(|error| unavailable("stat", &directory, &error))?;
        let mut found = false;
        if peers.directory_modified != Some(modified) {
            peers.directory_modified = Some(modified);
            for name in self.peer_names(&peers.known)? {
                let peer = self.add_peer(&name)?;
                found |= peer.scanned_bytes > 0;
                peers.known.insert(name, peer);
            }
        }
        for (name, peer) in peers.known.iter_mut().filter(|(_, peer)| !peer.sealed) {
            found |= self.scan_peer(name, peer)?;
        }
        Ok(found)
    }

    fn peer_names(&self, known: &std::collections::BTreeMap<String, Peer>) -> Result<Vec<String>, StoreError> {
        let directory = self.root.join("segments");
        let entries = fs::read_dir(&directory).map_err(|error| unavailable("list", &directory, &error))?;
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|error| unavailable("list", &directory, &error))?;
            let file_name = entry.file_name().to_string_lossy().into_owned();
            let Some(name) = file_name.strip_suffix(SEGMENT_SUFFIX) else {
                continue;
            };
            if !name.starts_with(&self.instance) && !known.contains_key(name) {
                names.push(name.to_string());
            }
        }
        names.sort();
        Ok(names)
    }

    fn add_peer(&self, name: &str) -> Result<Peer, StoreError> {
        let path = self.segment_path(name, SEGMENT_SUFFIX);
        let file = File::open(&path).map_err(|error| unavailable("open", &path, &error))?;
        let segment = self.register(file)?;
        let mut peer = Peer {
            segment,
            scanned_bytes: 0,
            sealed: false,
        };
        let sealed = self.segment_path(name, SEALED_SUFFIX);
        match fs::read(&sealed) {
            Ok(bytes) => self.load_sealed(&mut peer, &bytes, &path)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                self.scan_peer(name, &mut peer)?;
            }
            Err(error) => return Err(unavailable("read", &sealed, &error)),
        }
        Ok(peer)
    }

    fn load_sealed(&self, peer: &mut Peer, bytes: &[u8], path: &std::path::Path) -> Result<(), StoreError> {
        let corrupt = || StoreError::Protocol {
            what: format!("{} has a corrupt sealed index", path.display()),
        };
        let (entries, trailer) = bytes
            .split_at_checked(bytes.len().checked_sub(8).ok_or_else(corrupt)?)
            .ok_or_else(corrupt)?;
        if !(entries.len() as u64).is_multiple_of(INDEX_ENTRY_BYTES)
            || checksum(&[entries]) != u64::from_le_bytes(trailer.try_into().expect("8 trailer bytes"))
        {
            return Err(corrupt());
        }
        let mut index = self.index.write().expect("log index lock");
        for entry in entries.as_chunks::<{ INDEX_ENTRY_BYTES as usize }>().0 {
            let tag = u64::from_le_bytes(entry[..8].try_into().expect("8 tag bytes"));
            let packed = u64::from_le_bytes(entry[8..].try_into().expect("8 location bytes")) | (u64::from(peer.segment) << 48);
            index.insert(tag, Location::unpack(packed))?;
        }
        let length = fs::metadata(path).map_err(|error| unavailable("stat", path, &error))?.len();
        peer.scanned_bytes = length;
        peer.sealed = true;
        Ok(())
    }

    fn scan_peer(&self, name: &str, peer: &mut Peer) -> Result<bool, StoreError> {
        let path = self.segment_path(name, SEGMENT_SUFFIX);
        let file = self.segment_file(peer.segment);
        let length = file.metadata().map_err(|error| unavailable("stat", &path, &error))?.len();
        if length == peer.scanned_bytes {
            peer.sealed = self.segment_path(name, SEALED_SUFFIX).exists();
            return Ok(false);
        }
        let before = peer.scanned_bytes;
        peer.scanned_bytes = self.scan(&file, peer.segment, before, length, &path)?;
        Ok(peer.scanned_bytes > before)
    }

    fn scan(&self, file: &File, segment: u16, from: u64, to: u64, path: &std::path::Path) -> Result<u64, StoreError> {
        let mut offset = from;
        let mut chunk = Vec::new();
        let mut chunk_start = from;
        while offset + RECORD_HEADER_BYTES <= to {
            let header_end = (offset + RECORD_HEADER_BYTES - chunk_start) as usize;
            if offset < chunk_start || header_end > chunk.len() {
                chunk_start = offset;
                chunk = vec![0u8; SCAN_CHUNK_BYTES.min(to - offset) as usize];
                file.read_exact_at(&mut chunk, offset)
                    .map_err(|error| unavailable("read", path, &error))?;
            }
            let start = (offset - chunk_start) as usize;
            let header = parse_header(&chunk[start..]);
            let total = RECORD_HEADER_BYTES + header.length + RECORD_TRAILER_BYTES;
            if offset + total > to {
                break;
            }
            let mut record = vec![0u8; total as usize];
            if start + total as usize <= chunk.len() {
                record.copy_from_slice(&chunk[start..start + total as usize]);
            } else {
                file.read_exact_at(&mut record, offset)
                    .map_err(|error| unavailable("read", path, &error))?;
            }
            let body_end = record.len() - RECORD_TRAILER_BYTES as usize;
            let stored = u64::from_le_bytes(record[body_end..].try_into().expect("8 checksum bytes"));
            let Some(namespace) = header.namespace.filter(|_| checksum(&[&record[..body_end]]) == stored) else {
                break;
            };
            let location = Location {
                segment,
                offset,
                length_hint: header.length.min(LENGTH_INLINE_MAX),
            };
            self.index
                .write()
                .expect("log index lock")
                .insert(tag(namespace, &header.key), location)?;
            offset += total;
        }
        Ok(offset)
    }
}
