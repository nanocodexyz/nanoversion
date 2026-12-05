use crate::codec::DecodeError;
use crate::compress::{Context, compress, decompress};
use crate::dictionary::{DICTIONARY_ID_BYTES, Dictionary, DictionaryId};
use crate::hash::Hash;
use crate::repo::Canary;

pub const FRAME_MAGIC: u8 = 0xF7;
pub const FRAME_HEADER_BYTES_MAX: usize = 2 + VARINT_BYTES_MAX + DICTIONARY_ID_BYTES + 33;
const VARINT_BYTES_MAX: usize = 10;
const FLAG_COMPRESSED: u8 = 1;
const FLAG_DICTIONARY: u8 = 2;
const FLAG_BASE: u8 = 4;
const FLAGS_KNOWN: u8 = FLAG_COMPRESSED | FLAG_DICTIONARY | FLAG_BASE;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Base {
    pub key: Hash,
    pub depth: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub raw_bytes: u64,
    pub compressed: bool,
    pub dictionary: Option<DictionaryId>,
    pub base: Option<Base>,
    pub body: usize,
}

pub struct Encoding<'a> {
    pub dictionary: Option<&'a Dictionary>,
    pub base: Option<(Base, &'a [u8])>,
    pub chain_steps: usize,
    pub canary: Canary,
}

pub fn write_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

pub fn read_varint(bytes: &[u8], offset: &mut usize) -> Result<u64, DecodeError> {
    let mut value = 0u64;
    for index in 0..VARINT_BYTES_MAX {
        let byte = *bytes.get(*offset).ok_or(DecodeError::Truncated {
            offset: *offset,
            bytes_wanted: 1,
        })?;
        *offset += 1;
        let bits = u64::from(byte & 0x7F);
        if index == VARINT_BYTES_MAX - 1 && bits > 1 {
            return Err(DecodeError::Invalid { what: "varint overflow" });
        }
        value |= bits << (7 * index);
        if byte & 0x80 == 0 {
            return Ok(value);
        }
    }
    Err(DecodeError::Invalid { what: "varint too long" })
}

fn take<'a>(bytes: &'a [u8], offset: &mut usize, length: usize) -> Result<&'a [u8], DecodeError> {
    if bytes.len() - *offset < length {
        return Err(DecodeError::Truncated {
            offset: *offset,
            bytes_wanted: length,
        });
    }
    *offset += length;
    Ok(&bytes[*offset - length..*offset])
}

pub fn parse(frame: &[u8]) -> Result<Header, DecodeError> {
    if frame.first() != Some(&FRAME_MAGIC) {
        return Err(DecodeError::Invalid { what: "frame magic" });
    }
    let mut offset = 2;
    let flags = *frame.get(1).ok_or(DecodeError::Truncated {
        offset: 1,
        bytes_wanted: 1,
    })?;
    if flags & !FLAGS_KNOWN != 0 || (flags & FLAG_COMPRESSED == 0 && flags != 0) {
        return Err(DecodeError::Tag { offset: 1, tag: flags });
    }
    let raw_bytes = read_varint(frame, &mut offset)?;
    let dictionary = match flags & FLAG_DICTIONARY {
        0 => None,
        _ => Some(take(frame, &mut offset, DICTIONARY_ID_BYTES)?.try_into().expect("id bytes")),
    };
    let base = match flags & FLAG_BASE {
        0 => None,
        _ => {
            let key = Hash(take(frame, &mut offset, 32)?.try_into().expect("32 bytes"));
            let depth = take(frame, &mut offset, 1)?[0];
            Some(Base { key, depth })
        }
    };
    Ok(Header {
        raw_bytes,
        compressed: flags & FLAG_COMPRESSED != 0,
        dictionary,
        base,
        body: offset,
    })
}

pub fn raw(bytes: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(bytes.len() + 2 + VARINT_BYTES_MAX);
    frame.push(FRAME_MAGIC);
    frame.push(0);
    write_varint(&mut frame, bytes.len() as u64);
    frame.extend_from_slice(bytes);
    frame
}

pub fn encode(bytes: &[u8], encoding: &Encoding) -> Vec<u8> {
    if bytes.is_empty() {
        return raw(bytes);
    }
    let compressed = compress(
        bytes,
        &Context {
            dictionary: encoding.dictionary,
            base: encoding.base.map_or(&[], |(_, base)| base),
            chain_steps: encoding.chain_steps,
            canary: encoding.canary,
        },
    );
    let dictionary = encoding.dictionary.filter(|_| compressed.uses_dictionary);
    let header_bytes = 2 + VARINT_BYTES_MAX + dictionary.map_or(0, |_| DICTIONARY_ID_BYTES) + encoding.base.map_or(0, |_| 33);
    if compressed.stream.len() + header_bytes >= bytes.len() + 2 + VARINT_BYTES_MAX {
        return raw(bytes);
    }
    let mut frame = Vec::with_capacity(header_bytes + compressed.stream.len());
    let flags = FLAG_COMPRESSED | dictionary.map_or(0, |_| FLAG_DICTIONARY) | encoding.base.map_or(0, |_| FLAG_BASE);
    frame.push(FRAME_MAGIC);
    frame.push(flags);
    write_varint(&mut frame, bytes.len() as u64);
    if let Some(dictionary) = dictionary {
        frame.extend_from_slice(&dictionary.id());
    }
    if let Some((base, _)) = encoding.base {
        frame.extend_from_slice(&base.key.0);
        frame.push(base.depth);
    }
    frame.extend_from_slice(&compressed.stream);
    frame
}

pub fn decode(
    frame: &[u8],
    header: &Header,
    dictionary: Option<&Dictionary>,
    base: Option<&[u8]>,
    bytes_max: u64,
    canary: Canary,
) -> Result<Vec<u8>, DecodeError> {
    if header.raw_bytes > bytes_max && canary != Canary::FrameSkipsBytesMax {
        return Err(DecodeError::Length {
            offset: 2,
            length: header.raw_bytes,
            length_max: bytes_max,
        });
    }
    let body = &frame[header.body..];
    if !header.compressed {
        if body.len() as u64 != header.raw_bytes {
            return Err(DecodeError::Invalid { what: "raw frame length" });
        }
        return Ok(body.to_vec());
    }
    if header.dictionary.is_some() != dictionary.is_some() || header.base.is_some() != base.is_some() {
        return Err(DecodeError::Invalid { what: "frame context" });
    }
    if let (Some(id), Some(dictionary)) = (header.dictionary, dictionary) {
        assert_eq!(id, dictionary.id(), "caller resolves the frame's dictionary");
    }
    let raw_bytes = usize::try_from(header.raw_bytes).map_err(|_| DecodeError::Invalid { what: "frame size" })?;
    decompress(body, dictionary, base.unwrap_or(&[]), raw_bytes)
}
