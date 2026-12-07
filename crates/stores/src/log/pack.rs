use super::pool::OwnPool;
use super::{checksum, unavailable};
use crate::StoreCanary;
use crate::index::{Location, namespace_code, namespace_from_code, tag};
use nanoversion_core::compress::{Context, compress, decompress};
use nanoversion_core::frame::{FRAME_MAGIC, read_varint, write_varint};
use nanoversion_core::{Canary, Hash, Namespace, StoreError};
use std::collections::HashMap;
use std::fs::File;
use std::hash::{BuildHasherDefault, Hasher};
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::Arc;

pub const PACK_SUFFIX: &str = ".pack";
pub const PACK_MAGIC: [u8; 4] = *b"nvp1";
pub const INDEX_MAGIC: [u8; 4] = *b"nvi2";
pub const PACK_TRIGGER_BYTES: u64 = 2 << 20;
pub const SOLID_BLOCK_TARGET_BYTES: usize = 256 * 1024;
pub const BLOCK_RECORDS_MAX: usize = 16_384;
pub const SOLID_CACHE_BLOCKS_MAX: usize = 1024;
pub const SOLID_CACHE_BYTES_MAX: u64 = 64 << 20;
pub const PASSTHROUGH_CACHE_BLOCKS_MAX: usize = 64;
const PACK_COMPRESS_CHAIN_STEPS: usize = 2;
const PACK_COMPRESS_UNFRAMED_CHAIN_STEPS: usize = 1;
const BLOCK_KIND_PASSTHROUGH: u8 = 0;
const BLOCK_KIND_SOLID: u8 = 1;
const FLAG_COMPRESSED: u8 = 1;
const FLAG_DICTIONARY: u8 = 2;
const FLAG_BASE: u8 = 4;
const HASH_BYTES: usize = 32;
const DICTIONARY_ID_BYTES: usize = 8;

pub struct PendingRecord {
    pub namespace: Namespace,
    pub key: Hash,
    pub payload: Arc<[u8]>,
}

#[derive(Debug, Clone, Copy)]
pub struct BlockMeta {
    pub offset: u64,
    pub bytes: u32,
    pub kind: u8,
    pub records: u32,
}

pub struct PackSegment {
    pub file: Arc<File>,
    pub owner_instance: String,
    pub is_own: bool,
    pub blocks: Vec<BlockMeta>,
}

pub struct PackedOutput {
    pub pack_bytes: Vec<u8>,
    pub index_bytes: Vec<u8>,
    pub blocks: Vec<BlockMeta>,
    pub locations: Vec<(u64, Location)>,
}

pub struct DecodedSolidBlock {
    pub records: Vec<SolidEntry>,
    raw: Vec<u8>,
}

#[derive(Clone, Copy)]
pub struct SolidEntry {
    pub namespace: Namespace,
    pub key_id: u32,
    pub start: u32,
    pub len: u32,
    pub subs: u32,
    pub sub_count: u32,
}

impl DecodedSolidBlock {
    fn weight(&self) -> u64 {
        (self.raw.capacity() + self.records.capacity() * std::mem::size_of::<SolidEntry>()) as u64
    }

    pub fn stripped(&self, entry: &SolidEntry) -> &[u8] {
        &self.raw[entry.start as usize..entry.start as usize + entry.len as usize]
    }

    pub fn restore_into(
        &self,
        entry: &SolidEntry,
        mut resolve_hash: impl FnMut(u32) -> Result<Hash, StoreError>,
        out: &mut Vec<u8>,
    ) -> Result<(), StoreError> {
        let stripped = self.stripped(entry);
        out.reserve(stripped.len() + entry.sub_count as usize * HASH_BYTES);
        let mut pos = entry.subs as usize;
        let mut cursor = 0usize;
        for _ in 0..entry.sub_count {
            let gap = read_varint(&self.raw, &mut pos).expect("decode validated the gap") as usize;
            let rel = zigzag_decode(read_varint(&self.raw, &mut pos).expect("decode validated the hash id"));
            let hash_id = u32::try_from(i64::from(entry.key_id) + rel).expect("decode validated the hash id");
            assert!(stripped.len() - cursor >= gap);
            out.extend_from_slice(&stripped[cursor..cursor + gap]);
            cursor += gap;
            out.extend_from_slice(&resolve_hash(hash_id)?.0);
        }
        out.extend_from_slice(&stripped[cursor..]);
        Ok(())
    }
}

pub struct PassthroughHeader {
    pub dict_id: [u8; DICTIONARY_ID_BYTES],
    pub data_offset: u64,
    pub entries: Vec<PassthroughEntry>,
}

#[derive(Clone, Copy)]
pub struct PassthroughEntry {
    pub key_id: u32,
    pub raw_len: u64,
    pub body_offset: u32,
    pub body_len: u32,
}

#[derive(Default)]
pub struct BlockKeyHasher(u64);

impl Hasher for BlockKeyHasher {
    #[inline]
    fn finish(&self) -> u64 {
        let mixed = (self.0 ^ (self.0 >> 31)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        mixed ^ (mixed >> 29)
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 = (self.0 << 8) | u64::from(*byte);
        }
    }

    #[inline]
    fn write_u64(&mut self, value: u64) {
        self.0 = value;
    }
}

const LRU_NIL: u32 = u32::MAX;

struct LruSlot<V> {
    key: u64,
    value: Option<V>,
    weight: u64,
    newer: u32,
    older: u32,
}

pub struct Lru<V> {
    slots: Vec<LruSlot<V>>,
    free: Vec<u32>,
    index: HashMap<u64, u32, BuildHasherDefault<BlockKeyHasher>>,
    newest: u32,
    oldest: u32,
    entries_max: usize,
    weight: u64,
    weight_max: u64,
}

impl<V: Clone> Lru<V> {
    pub fn new(entries_max: usize, weight_max: u64) -> Lru<V> {
        assert!(entries_max > 0 && entries_max < LRU_NIL as usize);
        assert!(weight_max > 0);
        Lru {
            slots: Vec::new(),
            free: Vec::new(),
            index: HashMap::with_capacity_and_hasher(entries_max, BuildHasherDefault::default()),
            newest: LRU_NIL,
            oldest: LRU_NIL,
            entries_max,
            weight: 0,
            weight_max,
        }
    }

    #[inline]
    fn unlink(&mut self, slot: u32) {
        let (newer, older) = (self.slots[slot as usize].newer, self.slots[slot as usize].older);
        match newer {
            LRU_NIL => self.newest = older,
            newer => self.slots[newer as usize].older = older,
        }
        match older {
            LRU_NIL => self.oldest = newer,
            older => self.slots[older as usize].newer = newer,
        }
    }

    #[inline]
    fn link_newest(&mut self, slot: u32) {
        self.slots[slot as usize].newer = LRU_NIL;
        self.slots[slot as usize].older = self.newest;
        match self.newest {
            LRU_NIL => self.oldest = slot,
            newest => self.slots[newest as usize].newer = slot,
        }
        self.newest = slot;
    }

    #[inline]
    pub fn get(&mut self, key: u64) -> Option<V> {
        let slot = *self.index.get(&key)?;
        if slot != self.newest {
            self.unlink(slot);
            self.link_newest(slot);
        }
        Some(self.slots[slot as usize].value.clone().expect("linked slot holds a value"))
    }

    fn remove_slot(&mut self, slot: u32) {
        self.unlink(slot);
        let entry = &mut self.slots[slot as usize];
        assert!(entry.value.take().is_some());
        assert!(self.weight >= entry.weight);
        self.weight -= entry.weight;
        let key = entry.key;
        assert_eq!(self.index.remove(&key), Some(slot));
        self.free.push(slot);
    }

    pub fn insert(&mut self, key: u64, value: V, weight: u64) {
        if let Some(&slot) = self.index.get(&key) {
            self.remove_slot(slot);
        }
        if weight > self.weight_max {
            return;
        }
        while self.index.len() >= self.entries_max || self.weight + weight > self.weight_max {
            assert_ne!(self.oldest, LRU_NIL);
            self.remove_slot(self.oldest);
        }
        let entry = LruSlot {
            key,
            value: Some(value),
            weight,
            newer: LRU_NIL,
            older: LRU_NIL,
        };
        let slot = match self.free.pop() {
            Some(slot) => {
                self.slots[slot as usize] = entry;
                slot
            }
            None => {
                self.slots.push(entry);
                (self.slots.len() - 1) as u32
            }
        };
        self.link_newest(slot);
        self.index.insert(key, slot);
        self.weight += weight;
        assert!(self.index.len() + self.free.len() == self.slots.len() && self.index.len() <= self.entries_max);
        assert!(self.weight <= self.weight_max);
    }
}

#[inline]
fn block_key(key: (u16, u32)) -> u64 {
    (u64::from(key.0) << 32) | u64::from(key.1)
}

pub struct BlockCache {
    solid: Lru<Arc<DecodedSolidBlock>>,
    passthrough: Lru<Arc<PassthroughHeader>>,
}

impl Default for BlockCache {
    fn default() -> Self {
        BlockCache {
            solid: Lru::new(SOLID_CACHE_BLOCKS_MAX, SOLID_CACHE_BYTES_MAX),
            passthrough: Lru::new(PASSTHROUGH_CACHE_BLOCKS_MAX, PASSTHROUGH_CACHE_BLOCKS_MAX as u64),
        }
    }
}

impl BlockCache {
    #[inline]
    pub fn get_solid(&mut self, key: (u16, u32)) -> Option<Arc<DecodedSolidBlock>> {
        self.solid.get(block_key(key))
    }

    pub fn insert_solid(&mut self, key: (u16, u32), value: Arc<DecodedSolidBlock>) {
        let weight = value.weight();
        self.solid.insert(block_key(key), value, weight);
    }

    #[inline]
    pub fn get_passthrough(&mut self, key: (u16, u32)) -> Option<Arc<PassthroughHeader>> {
        self.passthrough.get(block_key(key))
    }

    pub fn insert_passthrough(&mut self, key: (u16, u32), value: Arc<PassthroughHeader>) {
        self.passthrough.insert(block_key(key), value, 1);
    }
}

#[inline]
fn zigzag_encode(value: i64) -> u64 {
    ((value << 1) ^ (value >> 63)) as u64
}

#[inline]
fn zigzag_decode(value: u64) -> i64 {
    ((value >> 1) as i64) ^ -((value & 1) as i64)
}

fn write_namespace(out: &mut Vec<u8>, namespace: Namespace) {
    match namespace {
        Namespace::Blob => out.push(0),
        Namespace::Changeset => out.push(1),
        Namespace::Tree => out.push(2),
        Namespace::Derived(1) => out.push(3),
        Namespace::Derived(2) => out.push(4),
        Namespace::Derived(3) => out.push(5),
        Namespace::Derived(4) => out.push(6),
        other => {
            out.push(255);
            let (code, kind) = namespace_code(other);
            out.push(code);
            out.push(kind);
        }
    }
}

fn read_namespace(bytes: &[u8], offset: &mut usize) -> Option<Namespace> {
    let tag = *bytes.get(*offset)?;
    *offset += 1;
    match tag {
        0 => Some(Namespace::Blob),
        1 => Some(Namespace::Changeset),
        2 => Some(Namespace::Tree),
        3 => Some(Namespace::Derived(1)),
        4 => Some(Namespace::Derived(2)),
        5 => Some(Namespace::Derived(3)),
        6 => Some(Namespace::Derived(4)),
        255 => {
            let code = *bytes.get(*offset)?;
            let kind = *bytes.get(*offset + 1)?;
            *offset += 2;
            namespace_from_code(code, kind)
        }
        _ => None,
    }
}

struct PassthroughSlice<'a> {
    raw_len: u64,
    dict_id: [u8; DICTIONARY_ID_BYTES],
    body: &'a [u8],
}

fn parse_passthrough_blob(namespace: Namespace, payload: &[u8]) -> Option<PassthroughSlice<'_>> {
    if namespace != Namespace::Blob || payload.len() < 12 || payload[0] != FRAME_MAGIC || payload[1] != (FLAG_COMPRESSED | FLAG_DICTIONARY)
    {
        return None;
    }
    let mut offset = 2usize;
    let raw_len = read_varint(payload, &mut offset).ok()?;
    if payload.len() < offset + DICTIONARY_ID_BYTES {
        return None;
    }
    let dict_id: [u8; DICTIONARY_ID_BYTES] = payload[offset..offset + DICTIONARY_ID_BYTES].try_into().expect("eight bytes");
    let body = &payload[offset + DICTIONARY_ID_BYTES..];
    Some(PassthroughSlice { raw_len, dict_id, body })
}

fn read_u32_le(bytes: &[u8], offset: &mut usize) -> Option<u32> {
    if bytes.len() - *offset < 4 {
        return None;
    }
    let value = u32::from_le_bytes(bytes[*offset..*offset + 4].try_into().expect("four bytes"));
    *offset += 4;
    Some(value)
}

fn skip_str(bytes: &[u8], offset: &mut usize) -> Option<()> {
    let len = read_u32_le(bytes, offset)? as usize;
    if bytes.len() - *offset < len {
        return None;
    }
    *offset += len;
    Some(())
}

fn probe_at(payload: &[u8], at: usize, pool: &OwnPool, out: &mut Vec<(usize, u32)>) {
    if at + HASH_BYTES <= payload.len()
        && let Some(id) = pool.find_bytes(&payload[at..at + HASH_BYTES])
    {
        out.push((at, id));
    }
}

fn find_structured_hashes(namespace: Namespace, payload: &[u8], base: usize, end: usize, pool: &OwnPool, out: &mut Vec<(usize, u32)>) {
    let body = &payload[base..end];
    match namespace {
        Namespace::Derived(1 | 2) => {
            if body.len() == HASH_BYTES {
                probe_at(payload, base, pool, out);
            }
        }
        Namespace::Derived(3) => {
            if body.len() < 26 {
                return;
            }
            let mut offset = 24usize;
            let parents = body[offset] as usize;
            offset += 1;
            if body.len() < offset + parents * HASH_BYTES + 1 {
                return;
            }
            for _ in 0..parents {
                probe_at(payload, base + offset, pool, out);
                offset += HASH_BYTES;
            }
            let skips = body[offset] as usize;
            offset += 1;
            if body.len() != offset + skips * HASH_BYTES {
                return;
            }
            for _ in 0..skips {
                probe_at(payload, base + offset, pool, out);
                offset += HASH_BYTES;
            }
        }
        Namespace::Changeset => {
            let mut offset = 0usize;
            if body.first().copied() != Some(1) || body.len() < 2 {
                return;
            }
            offset += 1;
            let parents = body[offset] as usize;
            offset += 1;
            if body.len() < offset + parents * HASH_BYTES {
                return;
            }
            for _ in 0..parents {
                probe_at(payload, base + offset, pool, out);
                offset += HASH_BYTES;
            }
            if skip_str(body, &mut offset).is_none() || skip_str(body, &mut offset).is_none() {
                return;
            }
            if body.len() < offset + 8 {
                return;
            }
            offset += 8;
            let Some(changes) = read_u32_le(body, &mut offset) else {
                return;
            };
            for _ in 0..changes {
                let Some(&tag) = body.get(offset) else {
                    return;
                };
                offset += 1;
                if skip_str(body, &mut offset).is_none() {
                    return;
                }
                if tag != 0 {
                    if body.len() < offset + HASH_BYTES + 8 {
                        return;
                    }
                    probe_at(payload, base + offset, pool, out);
                    offset += HASH_BYTES + 8;
                }
            }
        }
        Namespace::Tree => {
            let mut offset = 0usize;
            if body.first().copied() != Some(1) {
                return;
            }
            offset += 1;
            let Some(count) = read_u32_le(body, &mut offset) else {
                return;
            };
            for _ in 0..count {
                if body.get(offset).is_none() {
                    return;
                }
                offset += 1;
                if skip_str(body, &mut offset).is_none() {
                    return;
                }
                if body.len() < offset + HASH_BYTES + 8 {
                    return;
                }
                probe_at(payload, base + offset, pool, out);
                offset += HASH_BYTES + 8;
            }
        }
        _ => {}
    }
}

fn find_delta_raw_hashes(payload: &[u8], stream_start: usize, pool: &OwnPool, out: &mut Vec<(usize, u32)>) {
    if payload.len() < stream_start + 3 {
        return;
    }
    let header_byte = payload[stream_start];
    if (header_byte >> 1) & 3 != 3 {
        return;
    }
    let mut offset = stream_start + 3;
    while offset < payload.len() {
        let Ok(literals) = read_varint(payload, &mut offset) else {
            return;
        };
        let Ok(literals) = usize::try_from(literals) else {
            return;
        };
        if payload.len() - offset < literals {
            return;
        }
        if literals >= HASH_BYTES {
            let lit_end = offset + literals;
            let mut pos = offset;
            while pos + HASH_BYTES <= lit_end {
                if let Some(id) = pool.find_bytes(&payload[pos..pos + HASH_BYTES]) {
                    out.push((pos, id));
                    pos += HASH_BYTES;
                } else {
                    pos += 1;
                }
            }
        }
        offset += literals;
        if offset >= payload.len() {
            break;
        }
        if read_varint(payload, &mut offset).is_err() {
            return;
        }
        if read_varint(payload, &mut offset).is_err() {
            return;
        }
    }
}

fn find_payload_hashes(namespace: Namespace, payload: &[u8], pool: &OwnPool, out: &mut Vec<(usize, u32)>) {
    out.clear();
    if payload.len() < HASH_BYTES {
        return;
    }
    if payload[0] == FRAME_MAGIC && payload.len() >= 3 {
        let flags = payload[1];
        if flags == 0 {
            let mut offset = 2usize;
            if let Ok(raw_len) = read_varint(payload, &mut offset)
                && offset + raw_len as usize == payload.len()
            {
                find_structured_hashes(namespace, payload, offset, payload.len(), pool, out);
            }
            return;
        }
        if flags & FLAG_COMPRESSED != 0 && flags & FLAG_BASE != 0 {
            let mut offset = 2usize;
            if read_varint(payload, &mut offset).is_err() {
                return;
            }
            if flags & FLAG_DICTIONARY != 0 {
                offset += DICTIONARY_ID_BYTES;
            }
            if offset + HASH_BYTES + 1 > payload.len() {
                return;
            }
            probe_at(payload, offset, pool, out);
            let stream_start = offset + HASH_BYTES + 1;
            if namespace == Namespace::Tree {
                find_delta_raw_hashes(payload, stream_start, pool, out);
            }
            return;
        }
        return;
    }
    find_structured_hashes(namespace, payload, 0, payload.len(), pool, out);
}

struct SolidScratch {
    ns_col: Vec<u8>,
    key_col: Vec<u8>,
    sub_col: Vec<u8>,
    len_col: Vec<u8>,
    data_col: Vec<u8>,
    subs: Vec<(usize, u32)>,
    raw: Vec<u8>,
}

impl SolidScratch {
    fn new() -> SolidScratch {
        SolidScratch {
            ns_col: Vec::with_capacity(2048),
            key_col: Vec::with_capacity(4096),
            sub_col: Vec::with_capacity(8192),
            len_col: Vec::with_capacity(4096),
            data_col: Vec::with_capacity(SOLID_BLOCK_TARGET_BYTES),
            subs: Vec::with_capacity(64),
            raw: Vec::with_capacity(SOLID_BLOCK_TARGET_BYTES + 8192),
        }
    }
}

fn encode_solid_block(records: &[(Namespace, u32, &[u8])], pool: &OwnPool, scratch: &mut SolidScratch, pack: &mut Vec<u8>) -> BlockMeta {
    scratch.ns_col.clear();
    scratch.key_col.clear();
    scratch.sub_col.clear();
    scratch.len_col.clear();
    scratch.data_col.clear();
    let mut prev_key_id = 0i64;
    let mut any_unframed = false;
    for &(namespace, key_id, payload) in records {
        if payload.first().copied() != Some(FRAME_MAGIC) {
            any_unframed = true;
        }
        write_namespace(&mut scratch.ns_col, namespace);
        write_varint(&mut scratch.key_col, zigzag_encode(i64::from(key_id) - prev_key_id));
        prev_key_id = i64::from(key_id);
        find_payload_hashes(namespace, payload, pool, &mut scratch.subs);
        write_varint(&mut scratch.sub_col, scratch.subs.len() as u64);
        if scratch.subs.is_empty() {
            write_varint(&mut scratch.len_col, payload.len() as u64);
            scratch.data_col.extend_from_slice(payload);
            continue;
        }
        let mut cursor = 0usize;
        for &(at, hash_id) in &scratch.subs {
            write_varint(&mut scratch.sub_col, (at - cursor) as u64);
            write_varint(&mut scratch.sub_col, zigzag_encode(i64::from(hash_id) - i64::from(key_id)));
            cursor = at + HASH_BYTES;
        }
        let stripped_len = payload.len() - scratch.subs.len() * HASH_BYTES;
        write_varint(&mut scratch.len_col, stripped_len as u64);
        cursor = 0;
        for &(at, _) in &scratch.subs {
            scratch.data_col.extend_from_slice(&payload[cursor..at]);
            cursor = at + HASH_BYTES;
        }
        scratch.data_col.extend_from_slice(&payload[cursor..]);
    }
    let raw = &mut scratch.raw;
    raw.clear();
    write_varint(raw, records.len() as u64);
    write_varint(raw, scratch.ns_col.len() as u64);
    write_varint(raw, scratch.key_col.len() as u64);
    write_varint(raw, scratch.sub_col.len() as u64);
    write_varint(raw, scratch.len_col.len() as u64);
    raw.extend_from_slice(&scratch.ns_col);
    raw.extend_from_slice(&scratch.key_col);
    raw.extend_from_slice(&scratch.sub_col);
    raw.extend_from_slice(&scratch.len_col);
    raw.extend_from_slice(&scratch.data_col);
    let chain_steps = if any_unframed {
        PACK_COMPRESS_UNFRAMED_CHAIN_STEPS
    } else {
        PACK_COMPRESS_CHAIN_STEPS
    };
    let compressed = if raw.len() >= 64 {
        let out = compress(
            raw,
            &Context {
                dictionary: None,
                base: &[],
                chain_steps,
                canary: Canary::None,
            },
        );
        if out.stream.len() < raw.len() { Some(out.stream) } else { None }
    } else {
        None
    };
    let (flag, stored): (u8, &[u8]) = match &compressed {
        Some(stream) => (1, stream.as_slice()),
        None => (0, raw.as_slice()),
    };
    let offset = pack.len() as u64;
    let start = pack.len();
    pack.push(BLOCK_KIND_SOLID);
    pack.push(flag);
    pack.extend_from_slice(&u32::try_from(raw.len()).expect("solid block fits u32").to_le_bytes());
    pack.extend_from_slice(&u32::try_from(stored.len()).expect("stored fits u32").to_le_bytes());
    pack.extend_from_slice(stored);
    let sum = checksum(&[&pack[start..]]);
    pack.extend_from_slice(&sum.to_le_bytes());
    let bytes = u32::try_from(pack.len() - start).expect("block fits u32");
    BlockMeta {
        offset,
        bytes,
        kind: BLOCK_KIND_SOLID,
        records: records.len() as u32,
    }
}

fn encode_passthrough_block(dict_id: [u8; DICTIONARY_ID_BYTES], records: &[(u32, u64, &[u8])], pack: &mut Vec<u8>) -> BlockMeta {
    let mut table = Vec::with_capacity(records.len() * 6);
    let mut prev_key_id = 0i64;
    for &(key_id, raw_len, body) in records {
        write_varint(&mut table, zigzag_encode(i64::from(key_id) - prev_key_id));
        prev_key_id = i64::from(key_id);
        write_varint(&mut table, raw_len);
        write_varint(&mut table, body.len() as u64);
    }
    let offset = pack.len() as u64;
    let start = pack.len();
    pack.push(BLOCK_KIND_PASSTHROUGH);
    pack.extend_from_slice(&dict_id);
    pack.extend_from_slice(&u32::try_from(records.len()).expect("count fits u32").to_le_bytes());
    pack.extend_from_slice(&u32::try_from(table.len()).expect("table fits u32").to_le_bytes());
    pack.extend_from_slice(&table);
    let header_sum = checksum(&[&pack[start..]]);
    pack.extend_from_slice(&header_sum.to_le_bytes());
    for &(_, _, body) in records {
        pack.extend_from_slice(body);
    }
    let bytes = u32::try_from(pack.len() - start).expect("block fits u32");
    BlockMeta {
        offset,
        bytes,
        kind: BLOCK_KIND_PASSTHROUGH,
        records: records.len() as u32,
    }
}

pub fn build_pack(pending: &[PendingRecord], segment: u16, pool: &mut OwnPool, canary: StoreCanary) -> PackedOutput {
    let mut key_ids = Vec::with_capacity(pending.len());
    for record in pending {
        key_ids.push(pool.intern(record.key));
    }
    let mut pack_bytes = Vec::with_capacity(pending.len() * 64 + 64);
    pack_bytes.extend_from_slice(&PACK_MAGIC);
    let mut blocks: Vec<BlockMeta> = Vec::new();
    let mut locations: Vec<(u64, Location)> = Vec::with_capacity(pending.len());
    let mut index_entries: Vec<(Namespace, u32)> = Vec::with_capacity(pending.len());
    let mut passthrough_dict: Option<[u8; DICTIONARY_ID_BYTES]> = None;
    let mut passthrough_batch: Vec<(u32, u64, &[u8])> = Vec::new();
    let mut passthrough_bytes = 0usize;
    let mut solid_all: Vec<(Namespace, u32, &[u8])> = Vec::new();
    let mut scratch = SolidScratch::new();

    let flush_passthrough = |dict: &mut Option<[u8; DICTIONARY_ID_BYTES]>,
                             batch: &mut Vec<(u32, u64, &[u8])>,
                             bytes: &mut usize,
                             blocks: &mut Vec<BlockMeta>,
                             pack: &mut Vec<u8>,
                             locations: &mut Vec<(u64, Location)>,
                             index_entries: &mut Vec<(Namespace, u32)>,
                             pool: &OwnPool| {
        let Some(dict_id) = dict.take() else {
            return;
        };
        if batch.is_empty() {
            return;
        }
        let block_idx = blocks.len() as u32;
        let meta = encode_passthrough_block(dict_id, batch, pack);
        blocks.push(meta);
        for (slot, &(key_id, _, _)) in batch.iter().enumerate() {
            let hash = pool.get(key_id).expect("interned key");
            locations.push((
                tag(Namespace::Blob, &hash),
                Location {
                    segment,
                    offset: u64::from(block_idx),
                    length_hint: slot as u64,
                },
            ));
            index_entries.push((Namespace::Blob, key_id));
        }
        batch.clear();
        *bytes = 0;
    };

    for (record, &key_id) in pending.iter().zip(&key_ids) {
        if let Some(pt) = parse_passthrough_blob(record.namespace, &record.payload) {
            if passthrough_dict.is_some_and(|d| d != pt.dict_id)
                || passthrough_batch.len() >= BLOCK_RECORDS_MAX
                || passthrough_bytes + pt.body.len() > SOLID_BLOCK_TARGET_BYTES * 4
            {
                flush_passthrough(
                    &mut passthrough_dict,
                    &mut passthrough_batch,
                    &mut passthrough_bytes,
                    &mut blocks,
                    &mut pack_bytes,
                    &mut locations,
                    &mut index_entries,
                    pool,
                );
            }
            passthrough_dict = Some(pt.dict_id);
            passthrough_bytes += pt.body.len();
            passthrough_batch.push((key_id, pt.raw_len, pt.body));
        } else {
            solid_all.push((record.namespace, key_id, &record.payload));
        }
    }
    flush_passthrough(
        &mut passthrough_dict,
        &mut passthrough_batch,
        &mut passthrough_bytes,
        &mut blocks,
        &mut pack_bytes,
        &mut locations,
        &mut index_entries,
        pool,
    );
    solid_all.sort_by_key(|(ns, _, _)| namespace_code(*ns));
    let mut start_idx = 0usize;
    while start_idx < solid_all.len() {
        let mut end_idx = start_idx;
        let mut approx_raw = 0usize;
        while end_idx < solid_all.len() && end_idx - start_idx < BLOCK_RECORDS_MAX {
            let (ns, _, payload) = solid_all[end_idx];
            let est = match ns {
                Namespace::Tree if payload.len() >= 40 => payload.len() / 3 + 12,
                Namespace::Derived(1 | 2) => 10,
                Namespace::Derived(3) => payload.len() / 8 + 32,
                Namespace::Changeset => payload.len() / 2 + 16,
                _ => payload.len(),
            };
            if end_idx > start_idx && approx_raw + est > SOLID_BLOCK_TARGET_BYTES {
                break;
            }
            approx_raw += est;
            end_idx += 1;
        }
        let batch = &solid_all[start_idx..end_idx];
        let block_idx = blocks.len() as u32;
        let meta = encode_solid_block(batch, pool, &mut scratch, &mut pack_bytes);
        blocks.push(meta);
        for (slot, &(namespace, key_id, _)) in batch.iter().enumerate() {
            let hash = pool.get(key_id).expect("interned key");
            locations.push((
                tag(namespace, &hash),
                Location {
                    segment,
                    offset: u64::from(block_idx),
                    length_hint: slot as u64,
                },
            ));
            index_entries.push((namespace, key_id));
        }
        start_idx = end_idx;
    }

    let kept = match canary {
        StoreCanary::LogSealDropsLastEntry => index_entries.len().saturating_sub(1),
        _ => index_entries.len(),
    };
    let index_bytes = encode_index(&blocks, &index_entries[..kept]);
    PackedOutput {
        pack_bytes,
        index_bytes,
        blocks,
        locations,
    }
}

fn encode_index(blocks: &[BlockMeta], entries: &[(Namespace, u32)]) -> Vec<u8> {
    let mut raw_entries = Vec::with_capacity(entries.len() * 3);
    let mut prev_key_id = 0i64;
    for &(namespace, key_id) in entries {
        write_namespace(&mut raw_entries, namespace);
        write_varint(&mut raw_entries, zigzag_encode(i64::from(key_id) - prev_key_id));
        prev_key_id = i64::from(key_id);
    }
    let compressed = if raw_entries.len() >= 64 {
        let out = compress(
            &raw_entries,
            &Context {
                dictionary: None,
                base: &[],
                chain_steps: PACK_COMPRESS_CHAIN_STEPS,
                canary: Canary::None,
            },
        );
        if out.stream.len() < raw_entries.len() {
            Some(out.stream)
        } else {
            None
        }
    } else {
        None
    };
    let (flag, stored): (u8, &[u8]) = match &compressed {
        Some(stream) => (1, stream.as_slice()),
        None => (0, raw_entries.as_slice()),
    };
    let mut out = Vec::with_capacity(4 + 4 + blocks.len() * 17 + 4 + 9 + stored.len() + 8);
    out.extend_from_slice(&INDEX_MAGIC);
    out.extend_from_slice(&u32::try_from(blocks.len()).expect("blocks fit u32").to_le_bytes());
    for block in blocks {
        out.extend_from_slice(&block.offset.to_le_bytes());
        out.extend_from_slice(&block.bytes.to_le_bytes());
        out.push(block.kind);
        out.extend_from_slice(&block.records.to_le_bytes());
    }
    out.extend_from_slice(&u32::try_from(entries.len()).expect("entries fit u32").to_le_bytes());
    out.push(flag);
    out.extend_from_slice(&u32::try_from(raw_entries.len()).expect("raw fits u32").to_le_bytes());
    out.extend_from_slice(&u32::try_from(stored.len()).expect("stored fits u32").to_le_bytes());
    out.extend_from_slice(stored);
    let sum = checksum(&[&out]);
    out.extend_from_slice(&sum.to_le_bytes());
    out
}

pub struct DecodedIndex {
    pub blocks: Vec<BlockMeta>,
    pub entries: Vec<(Namespace, u32, u32, u16)>,
}

pub fn decode_index(bytes: &[u8], path: &Path) -> Result<DecodedIndex, StoreError> {
    let corrupt = || StoreError::Protocol {
        what: format!("{} has a corrupt pack index", path.display()),
    };
    let (body, trailer) = bytes
        .split_at_checked(bytes.len().checked_sub(8).ok_or_else(corrupt)?)
        .ok_or_else(corrupt)?;
    if body.get(..4) != Some(&INDEX_MAGIC[..]) || checksum(&[body]) != u64::from_le_bytes(trailer.try_into().expect("8 trailer bytes")) {
        return Err(corrupt());
    }
    let mut offset = 4usize;
    let block_count = read_u32_le(body, &mut offset).ok_or_else(corrupt)? as usize;
    let mut blocks = Vec::with_capacity(block_count);
    for _ in 0..block_count {
        if body.len() - offset < 17 {
            return Err(corrupt());
        }
        let block_offset = u64::from_le_bytes(body[offset..offset + 8].try_into().expect("8 bytes"));
        let block_bytes = u32::from_le_bytes(body[offset + 8..offset + 12].try_into().expect("4 bytes"));
        let block_kind = body[offset + 12];
        let block_records = u32::from_le_bytes(body[offset + 13..offset + 17].try_into().expect("4 bytes"));
        offset += 17;
        blocks.push(BlockMeta {
            offset: block_offset,
            bytes: block_bytes,
            kind: block_kind,
            records: block_records,
        });
    }
    let entry_count = read_u32_le(body, &mut offset).ok_or_else(corrupt)? as usize;
    let flag = *body.get(offset).ok_or_else(corrupt)?;
    offset += 1;
    let raw_len = read_u32_le(body, &mut offset).ok_or_else(corrupt)? as usize;
    let stored_len = read_u32_le(body, &mut offset).ok_or_else(corrupt)? as usize;
    if body.len() - offset != stored_len {
        return Err(corrupt());
    }
    let stored = &body[offset..offset + stored_len];
    let decompressed;
    let raw: &[u8] = match flag {
        0 => {
            if stored.len() != raw_len {
                return Err(corrupt());
            }
            stored
        }
        1 => {
            decompressed = decompress(stored, None, &[], raw_len).map_err(|_| corrupt())?;
            &decompressed
        }
        _ => return Err(corrupt()),
    };
    let mut entries = Vec::with_capacity(entry_count);
    let mut pos = 0usize;
    let mut prev_key_id = 0i64;
    let mut block_idx = 0usize;
    let mut slot = 0u32;
    for _ in 0..entry_count {
        while block_idx < blocks.len() && slot >= blocks[block_idx].records {
            block_idx += 1;
            slot = 0;
        }
        if block_idx >= blocks.len() {
            return Err(corrupt());
        }
        let namespace = read_namespace(raw, &mut pos).ok_or_else(corrupt)?;
        let delta = zigzag_decode(read_varint(raw, &mut pos).map_err(|_| corrupt())?);
        let key_id_i64 = prev_key_id + delta;
        let key_id = u32::try_from(key_id_i64).map_err(|_| corrupt())?;
        prev_key_id = key_id_i64;
        entries.push((namespace, key_id, block_idx as u32, slot as u16));
        slot += 1;
    }
    if pos != raw.len() {
        return Err(corrupt());
    }
    Ok(DecodedIndex { blocks, entries })
}

pub fn read_passthrough_header(file: &File, meta: BlockMeta, path: &Path) -> Result<PassthroughHeader, StoreError> {
    let corrupt = || StoreError::Protocol {
        what: format!("{} has a corrupt passthrough block header", path.display()),
    };
    let mut prefix = [0u8; 1 + DICTIONARY_ID_BYTES + 4 + 4];
    file.read_exact_at(&mut prefix, meta.offset)
        .map_err(|error| unavailable("read", path, &error))?;
    if prefix[0] != BLOCK_KIND_PASSTHROUGH {
        return Err(corrupt());
    }
    let dict_id: [u8; DICTIONARY_ID_BYTES] = prefix[1..1 + DICTIONARY_ID_BYTES].try_into().expect("8 bytes");
    let count = u32::from_le_bytes(prefix[9..13].try_into().expect("4 bytes")) as usize;
    let table_len = u32::from_le_bytes(prefix[13..17].try_into().expect("4 bytes")) as usize;
    let header_len = prefix.len() + table_len;
    let mut header = vec![0u8; header_len + 8];
    file.read_exact_at(&mut header, meta.offset)
        .map_err(|error| unavailable("read", path, &error))?;
    let stored = u64::from_le_bytes(header[header_len..header_len + 8].try_into().expect("8 bytes"));
    if checksum(&[&header[..header_len]]) != stored {
        return Err(corrupt());
    }
    let table = &header[prefix.len()..header_len];
    let mut entries = Vec::with_capacity(count);
    let mut pos = 0usize;
    let mut prev_key_id = 0i64;
    let mut body_offset = 0u32;
    for _ in 0..count {
        let delta = zigzag_decode(read_varint(table, &mut pos).map_err(|_| corrupt())?);
        let key_id_i64 = prev_key_id + delta;
        let key_id = u32::try_from(key_id_i64).map_err(|_| corrupt())?;
        prev_key_id = key_id_i64;
        let raw_len = read_varint(table, &mut pos).map_err(|_| corrupt())?;
        let body_len = u32::try_from(read_varint(table, &mut pos).map_err(|_| corrupt())?).map_err(|_| corrupt())?;
        entries.push(PassthroughEntry {
            key_id,
            raw_len,
            body_offset,
            body_len,
        });
        body_offset = body_offset.checked_add(body_len).ok_or_else(corrupt)?;
    }
    if pos != table.len() {
        return Err(corrupt());
    }
    Ok(PassthroughHeader {
        dict_id,
        data_offset: meta.offset + (header_len + 8) as u64,
        entries,
    })
}

pub fn decode_solid_block(file: &File, meta: BlockMeta, path: &Path) -> Result<DecodedSolidBlock, StoreError> {
    let corrupt = || StoreError::Protocol {
        what: format!("{} has a corrupt solid block", path.display()),
    };
    let mut block = vec![0u8; meta.bytes as usize];
    file.read_exact_at(&mut block, meta.offset)
        .map_err(|error| unavailable("read", path, &error))?;
    if block.len() < 18 || block[0] != BLOCK_KIND_SOLID {
        return Err(corrupt());
    }
    let body_end = block.len() - 8;
    let stored_sum = u64::from_le_bytes(block[body_end..].try_into().expect("8 bytes"));
    if checksum(&[&block[..body_end]]) != stored_sum {
        return Err(corrupt());
    }
    let flag = block[1];
    let raw_len = u32::from_le_bytes(block[2..6].try_into().expect("4 bytes")) as usize;
    let stored_len = u32::from_le_bytes(block[6..10].try_into().expect("4 bytes")) as usize;
    if 10 + stored_len != body_end {
        return Err(corrupt());
    }
    let raw: Vec<u8> = match flag {
        0 => {
            if stored_len != raw_len {
                return Err(corrupt());
            }
            block.truncate(body_end);
            block.drain(..10);
            block
        }
        1 => decompress(&block[10..body_end], None, &[], raw_len).map_err(|_| corrupt())?,
        _ => return Err(corrupt()),
    };
    assert_eq!(raw.len(), raw_len);
    let mut pos = 0usize;
    let count = usize::try_from(read_varint(&raw, &mut pos).map_err(|_| corrupt())?).map_err(|_| corrupt())?;
    let ns_len = usize::try_from(read_varint(&raw, &mut pos).map_err(|_| corrupt())?).map_err(|_| corrupt())?;
    let key_len = usize::try_from(read_varint(&raw, &mut pos).map_err(|_| corrupt())?).map_err(|_| corrupt())?;
    let sub_len = usize::try_from(read_varint(&raw, &mut pos).map_err(|_| corrupt())?).map_err(|_| corrupt())?;
    let len_len = usize::try_from(read_varint(&raw, &mut pos).map_err(|_| corrupt())?).map_err(|_| corrupt())?;
    let take_slice = |cursor: &mut usize, n: usize| -> Result<&[u8], StoreError> {
        if raw.len() - *cursor < n {
            return Err(corrupt());
        }
        let out = &raw[*cursor..*cursor + n];
        *cursor += n;
        Ok(out)
    };
    let ns_col = take_slice(&mut pos, ns_len)?;
    let key_col = take_slice(&mut pos, key_len)?;
    let sub_base = pos;
    let sub_col = take_slice(&mut pos, sub_len)?;
    let len_col = take_slice(&mut pos, len_len)?;
    let data_base = pos;
    let data_col = &raw[pos..];
    let (mut ns_pos, mut key_pos, mut sub_pos, mut len_pos, mut data_pos) = (0usize, 0usize, 0usize, 0usize, 0usize);
    let mut records = Vec::with_capacity(count);
    let mut prev_key_id = 0i64;
    for _ in 0..count {
        let namespace = read_namespace(ns_col, &mut ns_pos).ok_or_else(corrupt)?;
        let delta = zigzag_decode(read_varint(key_col, &mut key_pos).map_err(|_| corrupt())?);
        let key_id_i64 = prev_key_id + delta;
        let key_id = u32::try_from(key_id_i64).map_err(|_| corrupt())?;
        prev_key_id = key_id_i64;
        let sub_count = u32::try_from(read_varint(sub_col, &mut sub_pos).map_err(|_| corrupt())?).map_err(|_| corrupt())?;
        let stripped_len = usize::try_from(read_varint(len_col, &mut len_pos).map_err(|_| corrupt())?).map_err(|_| corrupt())?;
        if data_col.len() - data_pos < stripped_len {
            return Err(corrupt());
        }
        let subs = sub_base + sub_pos;
        let mut covered = 0usize;
        for _ in 0..sub_count {
            let gap = usize::try_from(read_varint(sub_col, &mut sub_pos).map_err(|_| corrupt())?).map_err(|_| corrupt())?;
            let rel = zigzag_decode(read_varint(sub_col, &mut sub_pos).map_err(|_| corrupt())?);
            u32::try_from(i64::from(key_id) + rel).map_err(|_| corrupt())?;
            if stripped_len - covered < gap {
                return Err(corrupt());
            }
            covered += gap;
        }
        records.push(SolidEntry {
            namespace,
            key_id,
            start: u32::try_from(data_base + data_pos).expect("raw length fits u32"),
            len: u32::try_from(stripped_len).expect("raw length fits u32"),
            subs: u32::try_from(subs).expect("raw length fits u32"),
            sub_count,
        });
        data_pos += stripped_len;
    }
    if ns_pos != ns_col.len()
        || key_pos != key_col.len()
        || sub_pos != sub_col.len()
        || len_pos != len_col.len()
        || data_pos != data_col.len()
    {
        return Err(corrupt());
    }
    Ok(DecodedSolidBlock { records, raw })
}

pub fn reconstruct_passthrough_frame(
    file: &File,
    header: &PassthroughHeader,
    entry: PassthroughEntry,
    path: &Path,
) -> Result<Vec<u8>, StoreError> {
    let mut frame = Vec::with_capacity(2 + 10 + DICTIONARY_ID_BYTES + entry.body_len as usize);
    frame.push(FRAME_MAGIC);
    frame.push(FLAG_COMPRESSED | FLAG_DICTIONARY);
    write_varint(&mut frame, entry.raw_len);
    frame.extend_from_slice(&header.dict_id);
    let body_start = frame.len();
    frame.resize(body_start + entry.body_len as usize, 0);
    file.read_exact_at(&mut frame[body_start..], header.data_offset + u64::from(entry.body_offset))
        .map_err(|error| unavailable("read", path, &error))?;
    Ok(frame)
}
