use crate::codec::DecodeError;
use crate::hash::Hash;
use crate::repo::Canary;
use crate::store::Namespace;

pub const RECORD_MAGIC: u32 = 0x6E76_7331;
pub const RECORD_HEADER_BYTES: usize = 4 + 4 + 2 + 32;
pub const RECORD_TRAILER_BYTES: usize = 4;

const fn crc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut index = 0;
    while index < 256 {
        let mut value = index as u32;
        let mut bit = 0;
        while bit < 8 {
            value = if value & 1 == 1 { 0xEDB8_8320 ^ (value >> 1) } else { value >> 1 };
            bit += 1;
        }
        table[index] = value;
        index += 1;
    }
    table
}

const CRC_TABLE: [u32; 256] = crc_table();

pub fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for byte in bytes {
        crc = CRC_TABLE[((crc ^ u32::from(*byte)) & 0xFF) as usize] ^ (crc >> 8);
    }
    !crc
}

pub fn namespace_tag(namespace: Namespace) -> [u8; 2] {
    match namespace {
        Namespace::Blob => [1, 0],
        Namespace::Changeset => [2, 0],
        Namespace::Tree => [3, 0],
        Namespace::Derived(kind) => [4, kind],
    }
}

pub fn namespace_from_tag(tag: [u8; 2]) -> Option<Namespace> {
    match tag {
        [1, 0] => Some(Namespace::Blob),
        [2, 0] => Some(Namespace::Changeset),
        [3, 0] => Some(Namespace::Tree),
        [4, kind] => Some(Namespace::Derived(kind)),
        _ => None,
    }
}

pub fn record_bytes(payload: usize) -> usize {
    RECORD_HEADER_BYTES + payload + RECORD_TRAILER_BYTES
}

pub fn encode_record(namespace: Namespace, key: &Hash, payload: &[u8]) -> Vec<u8> {
    let length = u32::try_from(payload.len()).expect("record payload fits u32");
    let mut record = Vec::with_capacity(record_bytes(payload.len()));
    record.extend_from_slice(&RECORD_MAGIC.to_le_bytes());
    record.extend_from_slice(&length.to_le_bytes());
    record.extend_from_slice(&namespace_tag(namespace));
    record.extend_from_slice(&key.0);
    record.extend_from_slice(payload);
    let crc = crc32(&record);
    record.extend_from_slice(&crc.to_le_bytes());
    record
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Record {
    pub namespace: Namespace,
    pub key: Hash,
    pub offset: u64,
    pub payload_offset: u64,
    pub payload_bytes: u32,
}

pub fn decode_record(bytes: &[u8], offset: usize, payload_bytes_max: u64, canary: Canary) -> Result<Record, DecodeError> {
    let header = bytes.get(offset..offset + RECORD_HEADER_BYTES).ok_or(DecodeError::Truncated {
        offset,
        bytes_wanted: RECORD_HEADER_BYTES,
    })?;
    if u32::from_le_bytes(header[0..4].try_into().expect("four")) != RECORD_MAGIC {
        return Err(DecodeError::Invalid { what: "record magic" });
    }
    let length = u32::from_le_bytes(header[4..8].try_into().expect("four"));
    if u64::from(length) > payload_bytes_max {
        return Err(DecodeError::Length {
            offset,
            length: u64::from(length),
            length_max: payload_bytes_max,
        });
    }
    let namespace = namespace_from_tag([header[8], header[9]]).ok_or(DecodeError::Tag {
        offset: offset + 8,
        tag: header[8],
    })?;
    let key = Hash(header[10..42].try_into().expect("32 bytes"));
    let end = offset + record_bytes(length as usize);
    let whole = bytes.get(offset..end).ok_or(DecodeError::Truncated {
        offset,
        bytes_wanted: end - offset,
    })?;
    let (body, trailer) = whole.split_at(whole.len() - RECORD_TRAILER_BYTES);
    let stored = u32::from_le_bytes(trailer.try_into().expect("four"));
    if crc32(body) != stored && canary != Canary::SegmentSkipsChecksum {
        return Err(DecodeError::Invalid { what: "record checksum" });
    }
    Ok(Record {
        namespace,
        key,
        offset: offset as u64,
        payload_offset: (offset + RECORD_HEADER_BYTES) as u64,
        payload_bytes: length,
    })
}

pub struct Scan {
    pub records: Vec<Record>,
    pub valid_bytes: u64,
}

pub fn scan(bytes: &[u8], payload_bytes_max: u64, canary: Canary) -> Scan {
    let mut records = Vec::new();
    let mut offset = 0usize;
    while offset < bytes.len() {
        match decode_record(bytes, offset, payload_bytes_max, canary) {
            Ok(record) => {
                offset += record_bytes(record.payload_bytes as usize);
                records.push(record);
            }
            Err(_) => break,
        }
    }
    Scan {
        records,
        valid_bytes: offset as u64,
    }
}
