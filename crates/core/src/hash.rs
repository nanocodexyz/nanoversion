use crate::blake3;
use crate::repo::Refusal;
use crate::store::{Namespace, ObjectStore, RefStore};
use std::fmt;

pub const RESERVED_REF_PREFIX: &str = "nv/";

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Hash(pub [u8; 32]);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HashParseError {
    Length { chars: usize },
    Digit { index: usize },
}

impl Hash {
    pub const ZERO: Hash = Hash([0; 32]);
    pub const SCHEME: &'static str = "blake3";

    pub fn of(bytes: &[u8]) -> Hash {
        Hash(blake3::hash(bytes))
    }

    pub fn of_many(inputs: &[&[u8]]) -> Vec<Hash> {
        let mut out = vec![[0u8; 32]; inputs.len()];
        blake3::hash_many(inputs, &mut out);
        out.into_iter().map(Hash).collect()
    }

    pub fn to_hex(&self) -> String {
        const DIGITS: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(64);
        for byte in self.0 {
            out.push(DIGITS[(byte >> 4) as usize] as char);
            out.push(DIGITS[(byte & 0xf) as usize] as char);
        }
        out
    }

    pub fn from_hex(text: &str) -> Result<Hash, HashParseError> {
        let bytes = text.as_bytes();
        if bytes.len() != 64 {
            return Err(HashParseError::Length { chars: bytes.len() });
        }
        let mut out = [0u8; 32];
        for (index, pair) in bytes.as_chunks::<2>().0.iter().enumerate() {
            let high = hex_digit(pair[0]).ok_or(HashParseError::Digit { index: index * 2 })?;
            let low = hex_digit(pair[1]).ok_or(HashParseError::Digit { index: index * 2 + 1 })?;
            out[index] = (high << 4) | low;
        }
        Ok(Hash(out))
    }
}

pub fn check_scheme<S: ObjectStore + RefStore>(store: &S) -> Result<(), Refusal> {
    let refs = store.list_refs("")?;
    let Some((name, id)) = refs.iter().find(|(name, _)| !name.starts_with(RESERVED_REF_PREFIX)) else {
        return Ok(());
    };
    let Some(bytes) = store.get(Namespace::Changeset, id)? else {
        return Ok(());
    };
    if Hash::of(&bytes) != *id {
        return Err(Refusal::Invalid {
            what: format!(
                "ref {name} names changeset {id} but its bytes do not hash to it with {}: the store was written with another object id scheme",
                Hash::SCHEME
            ),
        });
    }
    Ok(())
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

impl fmt::Debug for Hash {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.to_hex()[..12])
    }
}

impl fmt::Display for Hash {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.to_hex())
    }
}
