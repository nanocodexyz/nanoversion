use super::pack::{PACK_SUFFIX, PACK_TRIGGER_BYTES, PackSegment, PendingRecord, build_pack, decode_index};
use super::{
    LogStore, Peer, RECORD_HEADER_BYTES, RECORD_TRAILER_BYTES, SCAN_CHUNK_BYTES, SEALED_SUFFIX, SEGMENT_SUFFIX, Segment, Writer,
    WriterMode, append_record, checksum, parse_header, unavailable,
};
use crate::StoreCanary;
use crate::index::{LENGTH_INLINE_MAX, Location, tag};
use nanoversion_core::frame::parse as parse_frame;
use nanoversion_core::{Hash, Namespace, StoreError};
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::FileExt;
use std::sync::Arc;
use std::sync::atomic::Ordering;

pub const INDEX_ENTRY_BYTES: u64 = 16;

fn record_bytes(payload: &[u8]) -> u64 {
    payload.len() as u64 + RECORD_HEADER_BYTES + RECORD_TRAILER_BYTES
}

fn owner_of(name: &str) -> &str {
    name.split('-').next().unwrap_or(name)
}

impl LogStore {
    pub(super) fn append_many(&self, records: &[(Namespace, Hash, &[u8])]) -> Result<(), StoreError> {
        let mut slot = self.writer.lock().expect("log writer lock");
        let mut next = 0;
        while next < records.len() {
            let first = records[next].2;
            let writer = self.writable(&mut slot, record_bytes(first), first)?;
            let limit = self.writer_limit(writer);
            let room = match writer.mode {
                WriterMode::Pack(_) => records.len(),
                WriterMode::Log { .. } => {
                    let free = self.index.read().expect("log index lock").free();
                    usize::try_from(free).unwrap_or(usize::MAX).saturating_add(1)
                }
            };
            let start = writer.bytes;
            let mut bytes = start;
            let mut end = next;
            writer.record_buf.clear();
            while end < records.len() && end - next < room {
                let (namespace, key, payload) = records[end];
                let length = record_bytes(payload);
                if end > next && bytes + length > limit {
                    break;
                }
                append_record(&mut writer.record_buf, namespace, &key, payload);
                bytes += length;
                end += 1;
                if bytes >= limit {
                    break;
                }
            }
            assert!(end > next);
            let written = (&*writer.file).write_all(&writer.record_buf);
            if writer.record_buf.capacity() > SCAN_CHUNK_BYTES as usize {
                writer.record_buf = Vec::with_capacity(4096);
            }
            if let Err(error) = written {
                let path = self.segment_path(&writer.name, SEGMENT_SUFFIX);
                if self.config.sync_writes {
                    let _ = writer.file.sync_data();
                }
                *slot = None;
                return Err(unavailable("append", &path, &error));
            }
            writer.bytes = bytes;
            self.appended_bytes.fetch_add(bytes - start, Ordering::Relaxed);
            let group = &records[next..end];
            match &mut writer.mode {
                WriterMode::Pack(pending) => {
                    let mut active = self.active.write().expect("log active lock");
                    for &(namespace, key, payload) in group {
                        let payload: Arc<[u8]> = Arc::from(payload);
                        pending.push(PendingRecord {
                            namespace,
                            key,
                            payload: Arc::clone(&payload),
                        });
                        active.insert((namespace, key), payload);
                    }
                }
                WriterMode::Log { segment, entries } => {
                    let mut index = self.index.write().expect("log index lock");
                    let mut offset = start;
                    for &(namespace, key, payload) in group {
                        let entry_tag = tag(namespace, &key);
                        let location = Location {
                            segment: *segment,
                            offset,
                            length_hint: (payload.len() as u64).min(LENGTH_INLINE_MAX),
                        };
                        index.insert(entry_tag, location)?;
                        entries.push((entry_tag, Location { segment: 0, ..location }.pack()));
                        offset += record_bytes(payload);
                    }
                }
            }
            if writer.bytes >= limit {
                let full = slot.take().expect("writer present");
                self.seal(full)?;
            }
            next = end;
        }
        Ok(())
    }

    fn writer_limit(&self, writer: &Writer) -> u64 {
        match writer.mode {
            WriterMode::Pack(_) => self.config.log_segment_bytes_max.min(PACK_TRIGGER_BYTES),
            WriterMode::Log { .. } => self.config.log_segment_bytes_max,
        }
    }

    fn writable<'a>(&self, slot: &'a mut Option<Writer>, record_bytes: u64, bytes: &[u8]) -> Result<&'a mut Writer, StoreError> {
        let must_rotate = slot
            .as_ref()
            .is_some_and(|writer| writer.bytes > 0 && writer.bytes + record_bytes > self.writer_limit(writer));
        if must_rotate {
            let full = slot.take().expect("writer present");
            self.seal(full)?;
        }
        if slot.is_none() {
            let want_pack = self.config.log_segment_bytes_max <= PACK_TRIGGER_BYTES || parse_frame(bytes).is_ok();
            *slot = Some(self.create_segment(want_pack)?);
        }
        Ok(slot.as_mut().expect("writer present"))
    }

    fn create_segment(&self, pack: bool) -> Result<Writer, StoreError> {
        let sequence = self.sequence.fetch_add(1, Ordering::Relaxed);
        let name = format!("{}-{sequence:06}", self.instance);
        let path = self.segment_path(&name, SEGMENT_SUFFIX);
        let file = OpenOptions::new()
            .read(true)
            .append(true)
            .create_new(true)
            .open(&path)
            .map_err(|error| unavailable("create", &path, &error))?;
        let file = Arc::new(file);
        let mode = if pack {
            WriterMode::Pack(Vec::new())
        } else {
            let segment = self.register(Segment::Log(Arc::clone(&file)))?;
            WriterMode::Log {
                segment,
                entries: Vec::new(),
            }
        };
        Ok(Writer {
            name,
            file,
            bytes: 0,
            mode,
            record_buf: Vec::with_capacity(4096),
        })
    }

    fn seal(&self, writer: Writer) -> Result<(), StoreError> {
        let log_path = self.segment_path(&writer.name, SEGMENT_SUFFIX);
        match writer.mode {
            WriterMode::Pack(pending) => {
                if pending.is_empty() {
                    return Ok(());
                }
                let segment = self.reserve_segment()?;
                let packed = {
                    let mut pool = self.pack.own_pool.write().expect("log pool lock");
                    let packed = build_pack(&pending, segment, &mut pool, self.config.canary);
                    pool.flush()?;
                    packed
                };
                let pack_tmp = self.root.join("tmp").join(format!("{}{PACK_SUFFIX}", writer.name));
                let pack_path = self.segment_path(&writer.name, PACK_SUFFIX);
                self.write_atomic(&pack_tmp, &pack_path, &packed.pack_bytes)?;
                let index_tmp = self.root.join("tmp").join(format!("{}{SEALED_SUFFIX}", writer.name));
                self.write_atomic(&index_tmp, &self.segment_path(&writer.name, SEALED_SUFFIX), &packed.index_bytes)?;
                let pack_file = Arc::new(File::open(&pack_path).map_err(|error| unavailable("open", &pack_path, &error))?);
                if self.config.sync_writes {
                    self.pack
                        .unsynced_packs
                        .lock()
                        .expect("log sync packs lock")
                        .push(Arc::clone(&pack_file));
                }
                let pack_segment = Arc::new(PackSegment {
                    file: pack_file,
                    owner_instance: self.instance.clone(),
                    is_own: true,
                    blocks: packed.blocks,
                });
                self.install_segment(segment, Segment::Pack(pack_segment));
                {
                    let mut index = self.index.write().expect("log index lock");
                    for (entry_tag, location) in packed.locations {
                        index.insert(entry_tag, location)?;
                    }
                }
                self.active.write().expect("log active lock").clear();
                drop(writer.file);
                let _ = fs::remove_file(&log_path);
                Ok(())
            }
            WriterMode::Log { entries, .. } => {
                if entries.is_empty() {
                    return Ok(());
                }
                if self.config.sync_writes {
                    writer.file.sync_data().map_err(|error| unavailable("sync", &log_path, &error))?;
                }
                let kept = match self.config.canary {
                    StoreCanary::LogSealDropsLastEntry => entries.len().saturating_sub(1),
                    _ => entries.len(),
                };
                let mut body = Vec::with_capacity(kept * INDEX_ENTRY_BYTES as usize + 8);
                for (entry_tag, packed) in &entries[..kept] {
                    body.extend_from_slice(&entry_tag.to_le_bytes());
                    body.extend_from_slice(&packed.to_le_bytes());
                }
                let sum = checksum(&[&body]);
                body.extend_from_slice(&sum.to_le_bytes());
                let temp = self.root.join("tmp").join(format!("{}{SEALED_SUFFIX}", writer.name));
                let target = self.segment_path(&writer.name, SEALED_SUFFIX);
                self.write_atomic(&temp, &target, &body)
            }
        }
    }

    fn write_atomic(&self, temp: &std::path::Path, target: &std::path::Path, bytes: &[u8]) -> Result<(), StoreError> {
        fs::write(temp, bytes).map_err(|error| unavailable("write", temp, &error))?;
        fs::rename(temp, target).map_err(|error| unavailable("rename", target, &error))
    }

    pub(super) fn sync_objects(&self) -> Result<(), StoreError> {
        {
            let mut slot = self.writer.lock().expect("log writer lock");
            if slot
                .as_ref()
                .is_some_and(|writer| matches!(writer.mode, WriterMode::Pack(_)) && writer.bytes >= 256 * 1024)
            {
                let full = slot.take().expect("writer present");
                self.seal(full)?;
            }
        }
        if !self.config.sync_writes {
            return Ok(());
        }
        let target = self.appended_bytes.load(Ordering::Acquire);
        let mut synced = self.synced.lock().expect("log sync lock");
        if *synced >= target {
            return Ok(());
        }
        self.pack.own_pool.write().expect("log pool lock").sync()?;
        let packs: Vec<Arc<File>> = {
            let mut list = self.pack.unsynced_packs.lock().expect("log sync packs lock");
            std::mem::take(&mut *list)
        };
        for pack_file in packs {
            pack_file.sync_data().map_err(|error| unavailable("sync", &self.root, &error))?;
        }
        let (file, name, appended) = {
            let slot = self.writer.lock().expect("log writer lock");
            let appended = self.appended_bytes.load(Ordering::Acquire);
            match slot.as_ref() {
                Some(writer) => (Some(Arc::clone(&writer.file)), writer.name.clone(), appended),
                None => (None, String::new(), appended),
            }
        };
        if let Some(file) = file {
            file.sync_data()
                .map_err(|error| unavailable("sync", &self.segment_path(&name, SEGMENT_SUFFIX), &error))?;
        }
        assert!(appended >= target);
        *synced = appended;
        Ok(())
    }

    pub(super) fn refresh(&self) -> Result<bool, StoreError> {
        self.refreshes.fetch_add(1, Ordering::Relaxed);
        let mut peers = self.peers.lock().expect("log peers lock");
        let modified = peers
            .directory
            .metadata()
            .and_then(|metadata| metadata.modified())
            .map_err(|error| unavailable("stat", &self.segments_dir, &error))?;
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
        let mut names = BTreeSet::new();
        for entry in entries {
            let entry = entry.map_err(|error| unavailable("list", &directory, &error))?;
            let file_name = entry.file_name().to_string_lossy().into_owned();
            let name = file_name
                .strip_suffix(SEGMENT_SUFFIX)
                .or_else(|| file_name.strip_suffix(SEALED_SUFFIX));
            let Some(name) = name else {
                continue;
            };
            if !name.starts_with(&self.instance) && !known.contains_key(name) {
                names.insert(name.to_string());
            }
        }
        Ok(names.into_iter().collect())
    }

    fn add_peer(&self, name: &str) -> Result<Peer, StoreError> {
        let sealed = self.segment_path(name, SEALED_SUFFIX);
        let pack_path = self.segment_path(name, PACK_SUFFIX);
        if sealed.exists() && pack_path.exists() {
            return self.add_pack_peer(name, &pack_path, &sealed);
        }
        let log_path = self.segment_path(name, SEGMENT_SUFFIX);
        let file = match File::open(&log_path) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return self.add_pack_peer(name, &pack_path, &sealed);
            }
            Err(error) => return Err(unavailable("open", &log_path, &error)),
        };
        let segment = self.register(Segment::Log(Arc::new(file)))?;
        let mut peer = Peer {
            segment,
            scanned_bytes: 0,
            sealed: false,
        };
        match fs::read(&sealed) {
            Ok(bytes) => {
                if bytes.get(..4) == Some(&super::pack::INDEX_MAGIC[..]) {
                    self.scan_peer(name, &mut peer)?;
                    peer.sealed = true;
                } else {
                    self.load_legacy_sealed(&mut peer, &bytes, &log_path)?;
                }
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                self.scan_peer(name, &mut peer)?;
            }
            Err(error) => return Err(unavailable("read", &sealed, &error)),
        }
        Ok(peer)
    }

    fn add_pack_peer(&self, name: &str, pack_path: &std::path::Path, sealed_path: &std::path::Path) -> Result<Peer, StoreError> {
        let index_bytes = fs::read(sealed_path).map_err(|error| unavailable("read", sealed_path, &error))?;
        let decoded = decode_index(&index_bytes, sealed_path)?;
        let owner = owner_of(name).to_string();
        let pack_file = File::open(pack_path).map_err(|error| unavailable("open", pack_path, &error))?;
        let length = pack_file.metadata().map_err(|error| unavailable("stat", pack_path, &error))?.len();
        let pack_segment = Arc::new(PackSegment {
            file: Arc::new(pack_file),
            owner_instance: owner.clone(),
            is_own: false,
            blocks: decoded.blocks,
        });
        let segment = self.register(Segment::Pack(pack_segment))?;
        let segments_dir = self.root.join("segments");
        {
            let mut peer_pools = self.pack.peer_pools.lock().expect("log peer pools lock");
            peer_pools.sync_instance(&segments_dir, &owner)?;
            let pool = peer_pools.pool(&segments_dir, &owner)?;
            let mut index = self.index.write().expect("log index lock");
            for (namespace, key_id, block_idx, slot) in decoded.entries {
                let hash = pool.hash(key_id)?;
                index.insert(
                    tag(namespace, &hash),
                    Location {
                        segment,
                        offset: u64::from(block_idx),
                        length_hint: u64::from(slot),
                    },
                )?;
            }
        }
        Ok(Peer {
            segment,
            scanned_bytes: length.max(1),
            sealed: true,
        })
    }

    fn load_legacy_sealed(&self, peer: &mut Peer, bytes: &[u8], path: &std::path::Path) -> Result<(), StoreError> {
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
            let entry_tag = u64::from_le_bytes(entry[..8].try_into().expect("8 tag bytes"));
            let packed = u64::from_le_bytes(entry[8..].try_into().expect("8 location bytes")) | (u64::from(peer.segment) << 48);
            index.insert(entry_tag, Location::unpack(packed))?;
        }
        let length = fs::metadata(path).map_err(|error| unavailable("stat", path, &error))?.len();
        peer.scanned_bytes = length;
        peer.sealed = true;
        Ok(())
    }

    fn scan_peer(&self, name: &str, peer: &mut Peer) -> Result<bool, StoreError> {
        let path = self.segment_path(name, SEGMENT_SUFFIX);
        let file = match self.segment_entry(peer.segment) {
            Segment::Log(file) => file,
            Segment::Pack(_) | Segment::Reserved => {
                peer.sealed = true;
                return Ok(false);
            }
        };
        let length = file.metadata().map_err(|error| unavailable("stat", &path, &error))?.len();
        if length == peer.scanned_bytes {
            peer.sealed = self.segment_path(name, SEALED_SUFFIX).exists();
            return Ok(false);
        }
        let before = peer.scanned_bytes;
        peer.scanned_bytes = self.scan(&file, peer.segment, before, length, &path)?;
        if peer.scanned_bytes == length && self.segment_path(name, SEALED_SUFFIX).exists() {
            peer.sealed = true;
        }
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
