use crate::bits::{BitReader, BitWriter};
use crate::codec::DecodeError;

pub const CODE_BITS_MAX: u32 = 12;
pub const SYMBOLS_MAX: usize = 512;
const ZERO_RUN_BITS: u32 = 5;
const LENGTH_FIELD_BITS: u32 = 4;
const CODE_WORD_LENGTH_BITS: u32 = 8;

#[inline(always)]
pub fn word_parts(word: u32) -> (u32, u32) {
    let length = word & ((1 << CODE_WORD_LENGTH_BITS) - 1);
    assert!(length > 0, "symbol has a code");
    (word >> CODE_WORD_LENGTH_BITS, length)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Code {
    pub lengths: Vec<u8>,
    pub codes: Vec<u16>,
    pub words: Vec<u32>,
}

#[derive(Debug, Clone)]
pub struct Table {
    entries: Vec<u16>,
    bits: u32,
}

fn tree_lengths_into(frequencies: &[u64], lengths: &mut [u8]) {
    let mut leaves = [(0u64, 0u16); SYMBOLS_MAX];
    let mut count = 0usize;
    for (symbol, frequency) in frequencies.iter().enumerate() {
        lengths[symbol] = 0;
        if *frequency > 0 {
            leaves[count] = (*frequency, symbol as u16);
            count += 1;
        }
    }
    if count == 0 {
        return;
    }
    if count == 1 {
        lengths[leaves[0].1 as usize] = 1;
        return;
    }
    leaves[..count].sort_unstable();
    let total_nodes = count * 2 - 1;
    let mut weights = [0u64; SYMBOLS_MAX * 2];
    let mut parents = [0u16; SYMBOLS_MAX * 2];
    for index in 0..count {
        weights[index] = leaves[index].0;
    }
    let (mut leaf, mut internal) = (0usize, count);
    for created in count..total_nodes {
        let first = if leaf < count && (internal >= created || weights[leaf] <= weights[internal]) {
            let picked = leaf;
            leaf += 1;
            picked
        } else {
            let picked = internal;
            internal += 1;
            picked
        };
        let second = if leaf < count && (internal >= created || weights[leaf] <= weights[internal]) {
            let picked = leaf;
            leaf += 1;
            picked
        } else {
            let picked = internal;
            internal += 1;
            picked
        };
        weights[created] = weights[first] + weights[second];
        parents[first] = created as u16;
        parents[second] = created as u16;
    }
    let mut depths = [0u16; SYMBOLS_MAX * 2];
    for node in (0..total_nodes - 1).rev() {
        depths[node] = depths[parents[node] as usize] + 1;
    }
    for index in 0..count {
        lengths[leaves[index].1 as usize] = u8::try_from(depths[index]).unwrap_or(u8::MAX);
    }
}

pub fn code_lengths_into(frequencies: &[u64], bits_max: u32, lengths: &mut [u8]) {
    let symbols = frequencies.len();
    assert!(symbols <= SYMBOLS_MAX);
    assert_eq!(lengths.len(), symbols);
    assert!((1u64 << bits_max) as usize >= symbols);
    let mut scaled = [0u64; SYMBOLS_MAX];
    scaled[..symbols].copy_from_slice(frequencies);
    loop {
        tree_lengths_into(&scaled[..symbols], lengths);
        if lengths.iter().all(|length| u32::from(*length) <= bits_max) {
            return;
        }
        for frequency in scaled[..symbols].iter_mut().filter(|frequency| **frequency > 0) {
            *frequency = frequency.div_ceil(2);
        }
    }
}

pub fn code_lengths(frequencies: &[u64], bits_max: u32) -> Vec<u8> {
    let mut lengths = vec![0u8; frequencies.len()];
    code_lengths_into(frequencies, bits_max, &mut lengths);
    lengths
}

fn kraft_ok(lengths: &[u8], bits_max: u32) -> bool {
    let mut total = 0u64;
    for length in lengths.iter().filter(|length| **length > 0) {
        if u32::from(*length) > bits_max {
            return false;
        }
        total += 1u64 << (bits_max - u32::from(*length));
    }
    total <= 1u64 << bits_max
}

impl Code {
    pub fn from_lengths(lengths: Vec<u8>) -> Option<Code> {
        if !kraft_ok(&lengths, CODE_BITS_MAX) {
            return None;
        }
        let mut counts = [0u16; CODE_BITS_MAX as usize + 1];
        for length in lengths.iter().filter(|length| **length > 0) {
            counts[*length as usize] += 1;
        }
        let mut next = [0u16; CODE_BITS_MAX as usize + 1];
        let mut code = 0u16;
        for bits in 1..=CODE_BITS_MAX as usize {
            code = (code + counts[bits - 1]) << 1;
            next[bits] = code;
        }
        let mut codes = vec![0u16; lengths.len()];
        for (symbol, length) in lengths.iter().enumerate().filter(|(_, length)| **length > 0) {
            let code = next[*length as usize];
            next[*length as usize] += 1;
            codes[symbol] = code.reverse_bits() >> (16 - u32::from(*length));
        }
        let words = lengths
            .iter()
            .zip(&codes)
            .map(|(length, code)| {
                assert!(u32::from(*code) >> length == 0, "code fits its length");
                (u32::from(*code) << CODE_WORD_LENGTH_BITS) | u32::from(*length)
            })
            .collect();
        Some(Code { lengths, codes, words })
    }

    #[inline]
    pub fn cost_bits(&self, frequencies: &[u64]) -> Option<u64> {
        let mut total = 0u64;
        for (frequency, length) in frequencies.iter().zip(&self.lengths) {
            if *frequency > 0 && *length == 0 {
                return None;
            }
            total += frequency * u64::from(*length);
        }
        Some(total)
    }

    #[inline(always)]
    pub fn put(&self, writer: &mut BitWriter, symbol: usize) {
        let (code, length) = word_parts(self.words[symbol]);
        writer.bits(code, length);
    }

    pub fn table(&self) -> Table {
        let bits = self.lengths.iter().copied().max().unwrap_or(0).max(1) as u32;
        let mut entries = vec![0u16; 1 << bits];
        for (symbol, length) in self.lengths.iter().enumerate().filter(|(_, length)| **length > 0) {
            let step = 1usize << length;
            let mut index = self.codes[symbol] as usize;
            while index < entries.len() {
                entries[index] = ((symbol as u16) << 4) | u16::from(*length);
                index += step;
            }
        }
        Table { entries, bits }
    }
}

impl Table {
    #[inline(always)]
    pub fn symbol(&self, reader: &mut BitReader) -> Result<usize, DecodeError> {
        let entry = self.entries[reader.peek(self.bits) as usize];
        let length = u32::from(entry & 15);
        if length == 0 {
            return Err(DecodeError::Invalid { what: "huffman code" });
        }
        reader.consume(length)?;
        Ok(usize::from(entry >> 4))
    }
}

pub fn write_lengths(writer: &mut BitWriter, lengths: &[u8]) {
    let mut index = 0;
    while index < lengths.len() {
        let length = lengths[index];
        writer.bits(u32::from(length), LENGTH_FIELD_BITS);
        if length > 0 {
            index += 1;
            continue;
        }
        let run_max = 1usize << ZERO_RUN_BITS;
        let run = lengths[index..].iter().take(run_max).take_while(|length| **length == 0).count();
        writer.bits((run - 1) as u32, ZERO_RUN_BITS);
        index += run;
    }
}

pub fn lengths_cost_bits(lengths: &[u8]) -> u64 {
    let run_max = 1usize << ZERO_RUN_BITS;
    let (mut bits, mut index) = (0u64, 0usize);
    while index < lengths.len() {
        bits += u64::from(LENGTH_FIELD_BITS);
        if lengths[index] > 0 {
            index += 1;
            continue;
        }
        bits += u64::from(ZERO_RUN_BITS);
        index += lengths[index..].iter().take(run_max).take_while(|length| **length == 0).count();
    }
    bits
}

pub fn read_lengths(reader: &mut BitReader, symbols: usize) -> Result<Vec<u8>, DecodeError> {
    let mut lengths = Vec::with_capacity(symbols);
    while lengths.len() < symbols {
        let length = reader.bits(LENGTH_FIELD_BITS)? as u8;
        if length > 0 {
            lengths.push(length);
            continue;
        }
        let run = reader.bits(ZERO_RUN_BITS)? as usize + 1;
        if lengths.len() + run > symbols {
            return Err(DecodeError::Invalid { what: "code length run" });
        }
        lengths.resize(lengths.len() + run, 0);
    }
    Ok(lengths)
}
