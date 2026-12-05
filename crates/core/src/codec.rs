use crate::hash::Hash;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeError {
    Truncated { offset: usize, bytes_wanted: usize },
    Version { found: u8, expected: u8 },
    Tag { offset: usize, tag: u8 },
    Utf8 { offset: usize },
    Length { offset: usize, length: u64, length_max: u64 },
    Trailing { bytes: usize },
    Invalid { what: &'static str },
}

#[derive(Default)]
pub struct Writer {
    pub buf: Vec<u8>,
}

impl Writer {
    pub fn with_capacity(bytes: usize) -> Self {
        Self {
            buf: Vec::with_capacity(bytes),
        }
    }
    pub fn u8(&mut self, value: u8) {
        self.buf.push(value);
    }
    pub fn u32(&mut self, value: u32) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }
    pub fn u64(&mut self, value: u64) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }
    pub fn hash(&mut self, value: &Hash) {
        self.buf.extend_from_slice(&value.0);
    }
    pub fn bytes(&mut self, value: &[u8]) {
        let length = u32::try_from(value.len()).expect("encoded field fits u32");
        self.u32(length);
        self.buf.extend_from_slice(value);
    }
    pub fn str(&mut self, value: &str) {
        self.bytes(value.as_bytes());
    }
}

pub struct Reader<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> Reader<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, offset: 0 }
    }
    pub fn offset(&self) -> usize {
        self.offset
    }
    fn take(&mut self, bytes_wanted: usize) -> Result<&'a [u8], DecodeError> {
        if self.bytes.len() - self.offset < bytes_wanted {
            return Err(DecodeError::Truncated {
                offset: self.offset,
                bytes_wanted,
            });
        }
        let out = &self.bytes[self.offset..self.offset + bytes_wanted];
        self.offset += bytes_wanted;
        Ok(out)
    }
    pub fn u8(&mut self) -> Result<u8, DecodeError> {
        Ok(self.take(1)?[0])
    }
    pub fn u32(&mut self) -> Result<u32, DecodeError> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().expect("four bytes")))
    }
    pub fn u64(&mut self) -> Result<u64, DecodeError> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().expect("eight bytes")))
    }
    pub fn hash(&mut self) -> Result<Hash, DecodeError> {
        Ok(Hash(self.take(32)?.try_into().expect("32 bytes")))
    }
    pub fn bytes(&mut self, length_max: u64) -> Result<&'a [u8], DecodeError> {
        let offset = self.offset;
        let length = self.u32()? as u64;
        if length > length_max {
            return Err(DecodeError::Length {
                offset,
                length,
                length_max,
            });
        }
        self.take(length as usize)
    }
    pub fn str(&mut self, length_max: u64) -> Result<&'a str, DecodeError> {
        let offset = self.offset;
        let bytes = self.bytes(length_max)?;
        std::str::from_utf8(bytes).map_err(|_| DecodeError::Utf8 { offset })
    }
    pub fn count(&mut self, count_max: u64) -> Result<usize, DecodeError> {
        let offset = self.offset;
        let count = self.u32()? as u64;
        if count > count_max {
            return Err(DecodeError::Length {
                offset,
                length: count,
                length_max: count_max,
            });
        }
        Ok(count as usize)
    }
    pub fn finish(self) -> Result<(), DecodeError> {
        let bytes = self.bytes.len() - self.offset;
        if bytes != 0 {
            return Err(DecodeError::Trailing { bytes });
        }
        Ok(())
    }
}
