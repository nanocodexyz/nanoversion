use crate::bits::{BitReader, BitWriter};
use crate::codec::DecodeError;

pub const CODE_BITS_MAX: u32 = 12;
pub const SYMBOLS_MAX: usize = 512;
const ZERO_RUN_BITS: u32 = 5;
const LENGTH_FIELD_BITS: u32 = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Code {
    pub lengths: Vec<u8>,
    pub codes: Vec<u16>,
}

#[derive(Debug, Clone)]
pub struct Table {
    entries: Vec<u16>,
    bits: u32,
}

fn tree_lengths(frequencies: &[u64]) -> Vec<u8> {
    let mut leaves: Vec<(u64, usize)> = frequencies
        .iter()
        .enumerate()
        .filter(|(_, frequency)| **frequency > 0)
        .map(|(symbol, frequency)| (*frequency, symbol))
        .collect();
    leaves.sort_unstable();
    let mut lengths = vec![0u8; frequencies.len()];
    if leaves.is_empty() {
        return lengths;
    }
    if leaves.len() == 1 {
        lengths[leaves[0].1] = 1;
        return lengths;
    }
    let count = leaves.len();
    let mut weights: Vec<u64> = leaves.iter().map(|(frequency, _)| *frequency).collect();
    let mut parents = vec![0usize; count.saturating_mul(2).saturating_sub(1)];
    let (mut leaf, mut internal) = (0usize, count);
    for created in count..count * 2 - 1 {
        let mut pick = || {
            let take_leaf = leaf < count && (internal >= created || weights[leaf] <= weights[internal]);
            if take_leaf {
                leaf += 1;
                leaf - 1
            } else {
                internal += 1;
                internal - 1
            }
        };
        let (first, second) = (pick(), pick());
        weights.push(weights[first] + weights[second]);
        parents[first] = created;
        parents[second] = created;
    }
    let mut depths = vec![0u32; count * 2 - 1];
    for node in (0..count * 2 - 2).rev() {
        depths[node] = depths[parents[node]] + 1;
    }
    for (index, (_, symbol)) in leaves.iter().enumerate() {
        lengths[*symbol] = u8::try_from(depths[index]).unwrap_or(u8::MAX);
    }
    lengths
}

pub fn code_lengths(frequencies: &[u64], bits_max: u32) -> Vec<u8> {
    assert!(frequencies.len() <= SYMBOLS_MAX);
    assert!((1u64 << bits_max) as usize >= frequencies.len());
    let mut scaled = frequencies.to_vec();
    loop {
        let lengths = tree_lengths(&scaled);
        if lengths.iter().all(|length| u32::from(*length) <= bits_max) {
            return lengths;
        }
        for frequency in scaled.iter_mut().filter(|frequency| **frequency > 0) {
            *frequency = frequency.div_ceil(2);
        }
    }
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
        Some(Code { lengths, codes })
    }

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

    #[inline]
    pub fn put(&self, writer: &mut BitWriter, symbol: usize) {
        let length = u32::from(self.lengths[symbol]);
        assert!(length > 0, "symbol has a code");
        writer.bits(u32::from(self.codes[symbol]), length);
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
    #[inline]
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
