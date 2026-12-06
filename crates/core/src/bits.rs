use crate::codec::DecodeError;

pub const BITS_PER_WRITE_MAX: u32 = 32;

pub struct BitWriter {
    pub out: Vec<u8>,
    buffer: u64,
    count: u32,
}

impl BitWriter {
    pub fn new(out: Vec<u8>) -> BitWriter {
        BitWriter { out, buffer: 0, count: 0 }
    }

    #[inline(always)]
    pub fn bits(&mut self, value: u32, count: u32) {
        assert!(count <= BITS_PER_WRITE_MAX);
        assert!(count == 32 || value >> count == 0, "value fits its bit count");
        self.buffer |= u64::from(value) << self.count;
        self.count += count;
        if self.count >= 32 {
            self.out.extend_from_slice(&(self.buffer as u32).to_le_bytes());
            self.buffer >>= 32;
            self.count -= 32;
        }
    }

    #[inline]
    pub fn align(&mut self) {
        while self.count > 0 {
            self.out.push(self.buffer as u8);
            self.buffer >>= 8;
            self.count = self.count.saturating_sub(8);
        }
        self.buffer = 0;
    }

    #[inline]
    pub fn align_out(&mut self) -> &mut Vec<u8> {
        self.align();
        &mut self.out
    }

    pub fn bytes(&mut self, bytes: &[u8]) {
        self.align();
        self.out.extend_from_slice(bytes);
    }

    pub fn finish(mut self) -> Vec<u8> {
        self.align();
        self.out
    }
}

pub struct BitReader<'a> {
    bytes: &'a [u8],
    position: usize,
    buffer: u64,
    count: u32,
}

impl<'a> BitReader<'a> {
    pub fn new(bytes: &'a [u8]) -> BitReader<'a> {
        BitReader {
            bytes,
            position: 0,
            buffer: 0,
            count: 0,
        }
    }

    #[inline]
    fn refill(&mut self) {
        if self.position + 8 <= self.bytes.len() {
            let word = u64::from_le_bytes(self.bytes[self.position..self.position + 8].try_into().expect("eight bytes"));
            self.buffer |= word << self.count;
            self.position += ((63 - self.count) / 8) as usize;
            self.count |= 56;
            return;
        }
        while self.count <= 56 && self.position < self.bytes.len() {
            self.buffer |= u64::from(self.bytes[self.position]) << self.count;
            self.position += 1;
            self.count += 8;
        }
    }

    #[inline(always)]
    pub fn peek(&mut self, count: u32) -> u32 {
        assert!(count <= BITS_PER_WRITE_MAX);
        if self.count < count {
            self.refill();
        }
        (self.buffer & ((1u64 << count) - 1)) as u32
    }

    #[inline(always)]
    pub fn consume(&mut self, count: u32) -> Result<(), DecodeError> {
        if count > self.count {
            return Err(DecodeError::Truncated {
                offset: self.position,
                bytes_wanted: count.div_ceil(8) as usize,
            });
        }
        self.buffer >>= count;
        self.count -= count;
        Ok(())
    }

    #[inline]
    pub fn bits(&mut self, count: u32) -> Result<u32, DecodeError> {
        let value = self.peek(count);
        self.consume(count)?;
        Ok(value)
    }

    #[inline]
    pub fn align(&mut self) {
        let partial = self.count % 8;
        self.buffer >>= partial;
        self.count -= partial;
    }

    #[inline]
    fn unread(&mut self) {
        assert_eq!(self.count % 8, 0);
        self.position -= (self.count / 8) as usize;
        self.buffer = 0;
        self.count = 0;
    }

    #[inline]
    pub fn aligned_slice(&mut self) -> (&'a [u8], usize) {
        self.align();
        self.unread();
        (self.bytes, self.position)
    }

    #[inline]
    pub fn set_position(&mut self, position: usize) {
        assert!(position <= self.bytes.len());
        assert_eq!(self.count, 0);
        self.position = position;
    }

    pub fn bytes(&mut self, length: usize) -> Result<&'a [u8], DecodeError> {
        self.align();
        self.unread();
        if self.bytes.len() - self.position < length {
            return Err(DecodeError::Truncated {
                offset: self.position,
                bytes_wanted: length,
            });
        }
        let out = &self.bytes[self.position..self.position + length];
        self.position += length;
        Ok(out)
    }

    pub fn finish(mut self) -> Result<(), DecodeError> {
        self.align();
        self.unread();
        let bytes = self.bytes.len() - self.position;
        if bytes != 0 {
            return Err(DecodeError::Trailing { bytes });
        }
        Ok(())
    }
}
