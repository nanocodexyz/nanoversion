use crate::bits::{BitReader, BitWriter};
use crate::codec::DecodeError;
use crate::dictionary::{DICTIONARY_ID_BYTES, Dictionary, TOKEN_CURSOR_START, TokenCursor, TokenTable};
use crate::frame::{read_varint, write_varint};
use crate::huffman::{CODE_BITS_MAX, Code, Table, code_lengths, lengths_cost_bits, read_lengths, word_parts, write_lengths};
use crate::lz::{MATCH_BYTES_MIN, Matcher, Prefix, Sequence, delta_parse_into, with_scratch};
use crate::repo::Canary;

pub const BLOCK_BYTES_MAX: usize = 1 << 17;
const BLOCK_BYTES_BITS: u32 = 17;
const BLOCK_HEADER_BITS: u64 = 3 + BLOCK_BYTES_BITS as u64;
pub const BUCKET_DIRECT: usize = 16;
pub const LENGTH_SYMBOLS: usize = 40;
pub const LITERAL_LENGTH_SYMBOLS: usize = 256 + LENGTH_SYMBOLS;
pub const DISTANCE_SYMBOLS: usize = 48;
const BLOCK_STORED: u32 = 0;
const BLOCK_INLINE: u32 = 1;
const BLOCK_SHARED: u32 = 2;
const BLOCK_SPECIAL: u32 = 3;
const SHARED_SET_BITS: u64 = 1;
pub const SHARED_ONLY_BYTES_MAX: usize = 16 * 1024;
pub const DELTA_LITERALS_MAX: usize = 1024;
pub const DELTA_RAW_FAST_BYTES_MAX: usize = 128;
const TOKEN_FAST_RATIO: usize = 4;

#[derive(Debug, Clone)]
pub struct Tables {
    pub literal_lengths: Code,
    pub distances: Code,
}

#[derive(Debug, Clone)]
pub struct DecodeTables {
    pub literal_lengths: Table,
    pub distances: Table,
}

impl Tables {
    pub fn decode_tables(&self) -> DecodeTables {
        DecodeTables {
            literal_lengths: self.literal_lengths.table(),
            distances: self.distances.table(),
        }
    }
}

#[inline]
pub fn bucket(value: u32) -> (usize, u32, u32) {
    if (value as usize) < BUCKET_DIRECT {
        return (value as usize, 0, 0);
    }
    let top = 31 - value.leading_zeros();
    let half = (value >> (top - 1)) & 1;
    let extra_bits = top - 1;
    (
        BUCKET_DIRECT + (top as usize - 4) * 2 + half as usize,
        extra_bits,
        value & ((1 << extra_bits) - 1),
    )
}

#[inline]
fn unbucket(symbol: usize, reader: &mut BitReader) -> Result<u32, DecodeError> {
    if symbol < BUCKET_DIRECT {
        return Ok(symbol as u32);
    }
    let top = 4 + (symbol - BUCKET_DIRECT) as u32 / 2;
    let half = (symbol - BUCKET_DIRECT) as u32 & 1;
    let extra = reader.bits(top - 1)?;
    Ok((1 << top) | (half << (top - 1)) | extra)
}

#[inline]
fn zigzag_encode(value: i64) -> u64 {
    ((value << 1) ^ (value >> 63)) as u64
}

#[inline]
fn zigzag_decode(value: u64) -> i64 {
    ((value >> 1) as i64) ^ -((value & 1) as i64)
}

#[inline]
fn varint_bytes(mut value: u64) -> usize {
    let mut count = 1usize;
    while value >= 0x80 {
        value >>= 7;
        count += 1;
    }
    count
}

pub struct Frequencies {
    pub literal_lengths: [u64; LITERAL_LENGTH_SYMBOLS],
    pub distances: [u64; DISTANCE_SYMBOLS],
    pub extra_bits: u64,
}

pub fn frequencies(local: &[u8], start: usize, sequences: &[Sequence], into: &mut Frequencies) {
    let mut cursor = start;
    for sequence in sequences {
        for byte in &local[cursor..cursor + sequence.literals as usize] {
            into.literal_lengths[*byte as usize] += 1;
        }
        cursor += sequence.literals as usize + sequence.length as usize;
        if sequence.length == 0 {
            continue;
        }
        let (length_symbol, length_bits, _) = bucket(sequence.length - MATCH_BYTES_MIN as u32);
        let (distance_symbol, distance_bits, _) = bucket(sequence.distance - 1);
        into.literal_lengths[256 + length_symbol] += 1;
        into.distances[distance_symbol] += 1;
        into.extra_bits += u64::from(length_bits + distance_bits);
    }
}

impl Frequencies {
    pub fn new() -> Frequencies {
        Frequencies {
            literal_lengths: [0; LITERAL_LENGTH_SYMBOLS],
            distances: [0; DISTANCE_SYMBOLS],
            extra_bits: 0,
        }
    }
}

impl Default for Frequencies {
    fn default() -> Self {
        Frequencies::new()
    }
}

fn emit(writer: &mut BitWriter, local: &[u8], start: usize, sequences: &[Sequence], tables: &Tables) {
    let literal_lengths: &[u32; LITERAL_LENGTH_SYMBOLS] = tables.literal_lengths.words[..]
        .try_into()
        .expect("literal length code covers its alphabet");
    let distances: &[u32; DISTANCE_SYMBOLS] = tables.distances.words[..].try_into().expect("distance code covers its alphabet");
    writer.sink(|sink| {
        let mut cursor = start;
        for sequence in sequences {
            for byte in &local[cursor..cursor + sequence.literals as usize] {
                let (code, length) = word_parts(literal_lengths[*byte as usize]);
                sink.bits(code, length);
            }
            cursor += sequence.literals as usize + sequence.length as usize;
            if sequence.length == 0 {
                continue;
            }
            let (length_symbol, length_bits, length_extra) = bucket(sequence.length - MATCH_BYTES_MIN as u32);
            let (code, length) = word_parts(literal_lengths[256 + length_symbol]);
            sink.bits(code | (length_extra << length), length + length_bits);
            let (distance_symbol, distance_bits, distance_extra) = bucket(sequence.distance - 1);
            let (code, length) = word_parts(distances[distance_symbol]);
            sink.bits(code | (distance_extra << length), length + distance_bits);
        }
    });
}

fn delta_raw_bytes(base_len: usize, sequences: &[Sequence]) -> usize {
    let mut bytes = 3usize;
    for sequence in sequences {
        let literals = sequence.literals as usize;
        bytes += varint_bytes(literals as u64) + literals;
        if sequence.length > 0 {
            bytes += varint_bytes(u64::from(sequence.length) - MATCH_BYTES_MIN as u64);
            bytes += varint_bytes(zigzag_encode(i64::from(sequence.distance) - base_len as i64));
        }
    }
    bytes
}

fn write_delta_raw(writer: &mut BitWriter, input: &[u8], base_len: usize, sequences: &[Sequence], last: bool) {
    writer.bits(u32::from(last), 1);
    writer.bits(BLOCK_SPECIAL, 2);
    writer.bits((input.len() - 1) as u32, BLOCK_BYTES_BITS);
    let out = writer.align_out();
    let mut cursor = 0usize;
    for sequence in sequences {
        let literals = sequence.literals as usize;
        write_varint(out, literals as u64);
        out.extend_from_slice(&input[cursor..cursor + literals]);
        cursor += literals;
        if sequence.length > 0 {
            write_varint(out, u64::from(sequence.length) - MATCH_BYTES_MIN as u64);
            write_varint(out, zigzag_encode(i64::from(sequence.distance) - base_len as i64));
            cursor += sequence.length as usize;
        }
    }
    assert_eq!(cursor, input.len());
}

fn decode_delta_raw(reader: &mut BitReader, local: &mut Vec<u8>, base_len: usize, end: usize) -> Result<(), DecodeError> {
    let (bytes, mut offset) = reader.aligned_slice();
    while local.len() < end {
        let literals = usize::try_from(read_varint(bytes, &mut offset)?).map_err(|_| DecodeError::Invalid { what: "delta literals" })?;
        if literals > end - local.len() {
            return Err(DecodeError::Invalid {
                what: "delta literals past block end",
            });
        }
        if bytes.len() - offset < literals {
            return Err(DecodeError::Truncated {
                offset,
                bytes_wanted: literals,
            });
        }
        local.extend_from_slice(&bytes[offset..offset + literals]);
        offset += literals;
        if local.len() == end {
            break;
        }
        let length_extra = usize::try_from(read_varint(bytes, &mut offset)?).map_err(|_| DecodeError::Invalid { what: "delta length" })?;
        let Some(length) = length_extra.checked_add(MATCH_BYTES_MIN) else {
            return Err(DecodeError::Invalid { what: "delta length" });
        };
        let delta = zigzag_decode(read_varint(bytes, &mut offset)?);
        let distance = base_len as i64 + delta;
        if distance <= 0 || length > end - local.len() {
            return Err(DecodeError::Invalid { what: "delta match" });
        }
        copy_match(local, distance as usize, length, &[])?;
    }
    reader.set_position(offset);
    Ok(())
}

pub struct Context<'a> {
    pub dictionary: Option<&'a Dictionary>,
    pub base: &'a [u8],
    pub chain_steps: usize,
    pub canary: Canary,
}

pub struct Compressed {
    pub stream: Vec<u8>,
    pub uses_dictionary: bool,
}

enum Choice {
    Stored,
    Inline(Tables),
    Shared(usize),
}

fn shared_best(counted: &Frequencies, shared: &[Tables]) -> Option<(u64, usize)> {
    let mut best: Option<(u64, usize)> = None;
    for (set, tables) in shared.iter().enumerate() {
        let literal = tables.literal_lengths.cost_bits(&counted.literal_lengths);
        let distance = tables.distances.cost_bits(&counted.distances);
        if let (Some(literal), Some(distance)) = (literal, distance) {
            let cost = BLOCK_HEADER_BITS + SHARED_SET_BITS + literal + distance + counted.extra_bits;
            if best.is_none_or(|(best_cost, _)| cost < best_cost) {
                best = Some((cost, set));
            }
        }
    }
    best
}

fn choose(local: &[u8], start: usize, end: usize, sequences: &[Sequence], shared: &[Tables]) -> Choice {
    let mut counted = Frequencies::new();
    frequencies(local, start, sequences, &mut counted);
    let stored = BLOCK_HEADER_BITS + 7 + (end - start) as u64 * 8;
    let shared = shared_best(&counted, shared);
    if let Some((cost, set)) = shared
        && end - start <= SHARED_ONLY_BYTES_MAX
    {
        return if cost < stored { Choice::Shared(set) } else { Choice::Stored };
    }
    let literal_lengths = Code::from_lengths(code_lengths(&counted.literal_lengths, CODE_BITS_MAX)).expect("built lengths are valid");
    let distances = Code::from_lengths(code_lengths(&counted.distances, CODE_BITS_MAX)).expect("built lengths are valid");
    let inline = BLOCK_HEADER_BITS
        + lengths_cost_bits(&literal_lengths.lengths)
        + lengths_cost_bits(&distances.lengths)
        + literal_lengths
            .cost_bits(&counted.literal_lengths)
            .expect("own code covers its symbols")
        + distances.cost_bits(&counted.distances).expect("own code covers its symbols")
        + counted.extra_bits;
    if let Some((cost, set)) = shared
        && cost <= inline
        && cost < stored
    {
        return Choice::Shared(set);
    }
    if inline < stored {
        return Choice::Inline(Tables {
            literal_lengths,
            distances,
        });
    }
    Choice::Stored
}

fn write_block(
    writer: &mut BitWriter,
    local: &[u8],
    start: usize,
    end: usize,
    sequences: &[Sequence],
    shared: &[Tables],
    last: bool,
) -> bool {
    let choice = choose(local, start, end, sequences, shared);
    let kind = match choice {
        Choice::Stored => BLOCK_STORED,
        Choice::Inline(_) => BLOCK_INLINE,
        Choice::Shared(_) => BLOCK_SHARED,
    };
    writer.bits(u32::from(last), 1);
    writer.bits(kind, 2);
    writer.bits((end - start - 1) as u32, BLOCK_BYTES_BITS);
    let reaches_prefix = sequences.iter().scan(start, |cursor, sequence| {
        *cursor += sequence.literals as usize;
        let reaches = sequence.length > 0 && sequence.distance as usize > *cursor;
        *cursor += sequence.length as usize;
        Some(reaches)
    });
    match &choice {
        Choice::Stored => {
            writer.bytes(&local[start..end]);
            false
        }
        Choice::Inline(tables) => {
            write_lengths(writer, &tables.literal_lengths.lengths);
            write_lengths(writer, &tables.distances.lengths);
            emit(writer, local, start, sequences, tables);
            reaches_prefix.into_iter().any(|reaches| reaches)
        }
        Choice::Shared(set) => {
            writer.bits(*set as u32, SHARED_SET_BITS as u32);
            emit(writer, local, start, sequences, &shared[*set]);
            true
        }
    }
}

fn plant(sequences: &mut [Sequence], canary: Canary) {
    if canary == Canary::LzDistanceOffByOne {
        sequences
            .iter_mut()
            .filter(|sequence| sequence.distance > 1)
            .for_each(|sequence| sequence.distance -= 1);
    }
}

fn compress_delta_fast(input: &[u8], base_len: usize, sequences: &[Sequence], shared: &[Tables]) -> Compressed {
    let raw_bytes = delta_raw_bytes(base_len, sequences);
    if raw_bytes <= DELTA_RAW_FAST_BYTES_MAX {
        let mut writer = BitWriter::new(Vec::with_capacity(raw_bytes));
        write_delta_raw(&mut writer, input, base_len, sequences, true);
        return Compressed {
            stream: writer.finish(),
            uses_dictionary: false,
        };
    }
    let mut counted = Frequencies::new();
    frequencies(input, 0, sequences, &mut counted);
    let raw_bits = raw_bytes as u64 * 8;
    let shared_hit = shared_best(&counted, shared).filter(|(cost, _)| *cost + (DICTIONARY_ID_BYTES as u64 * 8) < raw_bits);
    if let Some((_, set)) = shared_hit {
        let mut writer = BitWriter::new(Vec::with_capacity(raw_bytes));
        writer.bits(1, 1);
        writer.bits(BLOCK_SHARED, 2);
        writer.bits((input.len() - 1) as u32, BLOCK_BYTES_BITS);
        writer.bits(set as u32, SHARED_SET_BITS as u32);
        emit(&mut writer, input, 0, sequences, &shared[set]);
        return Compressed {
            stream: writer.finish(),
            uses_dictionary: true,
        };
    }
    let mut writer = BitWriter::new(Vec::with_capacity(raw_bytes));
    write_delta_raw(&mut writer, input, base_len, sequences, true);
    Compressed {
        stream: writer.finish(),
        uses_dictionary: false,
    }
}

pub fn compress(input: &[u8], context: &Context) -> Compressed {
    assert!(!input.is_empty(), "empty objects are framed raw");
    let shared: &[Tables] = context.dictionary.map_or(&[], |dictionary| &dictionary.tables);
    if !context.base.is_empty() && input.len() <= BLOCK_BYTES_MAX {
        let fast = with_scratch(|scratch| {
            if !delta_parse_into(context.base, input, DELTA_LITERALS_MAX, &mut scratch.sequences) {
                return None;
            }
            plant(&mut scratch.sequences, context.canary);
            Some(compress_delta_fast(input, context.base.len(), &scratch.sequences, shared))
        });
        if let Some(compressed) = fast {
            return compressed;
        }
    }
    let mut token_candidate: Option<(&TokenTable, TokenCursor, BitWriter)> = None;
    if context.base.is_empty()
        && input.len() <= BLOCK_BYTES_MAX
        && context.canary == Canary::None
        && let Some(dictionary) = context.dictionary
        && let Some(token_table) = &dictionary.token_table
    {
        let fast_bytes_max = input.len() / TOKEN_FAST_RATIO;
        let mut writer = BitWriter::new(Vec::with_capacity(fast_bytes_max + 16));
        writer.bits(1, 1);
        writer.bits(BLOCK_SPECIAL, 2);
        writer.bits((input.len() - 1) as u32, BLOCK_BYTES_BITS);
        let mut cursor = TOKEN_CURSOR_START;
        if token_table.encode_into(input, &mut cursor, &mut writer, fast_bytes_max) {
            let stream = writer.finish();
            if stream.len() <= fast_bytes_max {
                return Compressed {
                    stream,
                    uses_dictionary: true,
                };
            }
            writer = BitWriter::new(stream);
        }
        token_candidate = Some((token_table, cursor, writer));
    }
    let lz = with_scratch(|scratch| {
        scratch.local.clear();
        scratch.local.reserve(context.base.len() + input.len());
        scratch.local.extend_from_slice(context.base);
        scratch.local.extend_from_slice(input);
        let local_len = scratch.local.len();
        scratch.chains.reset(local_len);
        for position in 0..context.base.len() {
            scratch.chains.insert(&scratch.local, position);
        }
        let mut writer = BitWriter::new(Vec::with_capacity(input.len() / 2 + 16));
        let mut uses_dictionary = false;
        let mut start = context.base.len();
        let prefix = context.dictionary.map(|dictionary| Prefix {
            bytes: &dictionary.content,
            chains: &dictionary.chains,
        });
        loop {
            let end = (start + BLOCK_BYTES_MAX).min(local_len);
            {
                let mut matcher = Matcher {
                    local: &scratch.local,
                    chains: &mut scratch.chains,
                    prefix: prefix.as_ref().map(|p| Prefix {
                        bytes: p.bytes,
                        chains: p.chains,
                    }),
                    chain_steps: context.chain_steps,
                };
                matcher.parse_into(start, end, &mut scratch.sequences);
            }
            plant(&mut scratch.sequences, context.canary);
            let last = end == local_len;
            uses_dictionary |= write_block(&mut writer, &scratch.local, start, end, &scratch.sequences, shared, last);
            start = end;
            if last {
                break;
            }
        }
        Compressed {
            stream: writer.finish(),
            uses_dictionary,
        }
    });
    if let Some((token_table, mut cursor, mut writer)) = token_candidate {
        let lz_cost = lz.stream.len() + if lz.uses_dictionary { DICTIONARY_ID_BYTES } else { 0 };
        if let Some(token_bytes_max) = lz_cost.checked_sub(DICTIONARY_ID_BYTES)
            && token_table.encode_into(input, &mut cursor, &mut writer, token_bytes_max)
        {
            let stream = writer.finish();
            if stream.len() <= token_bytes_max {
                return Compressed {
                    stream,
                    uses_dictionary: true,
                };
            }
        }
    }
    lz
}

fn copy_match(local: &mut Vec<u8>, distance: usize, length: usize, prefix: &[u8]) -> Result<(), DecodeError> {
    if distance <= local.len() {
        let start = local.len() - distance;
        if distance >= length {
            local.extend_from_within(start..start + length);
        } else {
            for index in 0..length {
                let byte = local[start + index];
                local.push(byte);
            }
        }
        return Ok(());
    }
    let back = distance - local.len();
    if back > prefix.len() || length > back {
        return Err(DecodeError::Invalid { what: "match distance" });
    }
    let start = prefix.len() - back;
    local.extend_from_slice(&prefix[start..start + length]);
    Ok(())
}

fn decode_symbols(
    reader: &mut BitReader,
    tables: &DecodeTables,
    local: &mut Vec<u8>,
    end: usize,
    prefix: &[u8],
) -> Result<(), DecodeError> {
    while local.len() < end {
        let symbol = tables.literal_lengths.symbol(reader)?;
        if symbol < 256 {
            local.push(symbol as u8);
            continue;
        }
        let length_symbol = symbol - 256;
        if length_symbol >= LENGTH_SYMBOLS {
            return Err(DecodeError::Invalid { what: "length symbol" });
        }
        let length = unbucket(length_symbol, reader)? as usize + MATCH_BYTES_MIN;
        let distance_symbol = tables.distances.symbol(reader)?;
        if distance_symbol >= DISTANCE_SYMBOLS {
            return Err(DecodeError::Invalid { what: "distance symbol" });
        }
        let distance = unbucket(distance_symbol, reader)? as usize + 1;
        if length > end - local.len() {
            return Err(DecodeError::Invalid {
                what: "match past block end",
            });
        }
        copy_match(local, distance, length, prefix)?;
    }
    Ok(())
}

fn inline_tables(reader: &mut BitReader) -> Result<DecodeTables, DecodeError> {
    let literal_lengths =
        Code::from_lengths(read_lengths(reader, LITERAL_LENGTH_SYMBOLS)?).ok_or(DecodeError::Invalid { what: "code lengths" })?;
    let distances = Code::from_lengths(read_lengths(reader, DISTANCE_SYMBOLS)?).ok_or(DecodeError::Invalid { what: "code lengths" })?;
    Ok(Tables {
        literal_lengths,
        distances,
    }
    .decode_tables())
}

pub fn decompress(stream: &[u8], dictionary: Option<&Dictionary>, base: &[u8], raw_bytes: usize) -> Result<Vec<u8>, DecodeError> {
    let target = base.len() + raw_bytes;
    let mut local = Vec::with_capacity(target);
    local.extend_from_slice(base);
    let prefix: &[u8] = dictionary.map_or(&[], |dictionary| &dictionary.content);
    let mut reader = BitReader::new(stream);
    loop {
        let last = reader.bits(1)? == 1;
        let offset = local.len();
        let kind = reader.bits(2)?;
        let block = reader.bits(BLOCK_BYTES_BITS)? as usize + 1;
        if block > target - local.len() {
            return Err(DecodeError::Length {
                offset,
                length: (local.len() + block - base.len()) as u64,
                length_max: raw_bytes as u64,
            });
        }
        let end = local.len() + block;
        match kind {
            BLOCK_STORED => local.extend_from_slice(reader.bytes(block)?),
            BLOCK_INLINE => {
                let tables = inline_tables(&mut reader)?;
                decode_symbols(&mut reader, &tables, &mut local, end, prefix)?;
            }
            BLOCK_SHARED => {
                let sets = &dictionary
                    .ok_or(DecodeError::Invalid {
                        what: "shared tables without a dictionary",
                    })?
                    .decode;
                let set = reader.bits(SHARED_SET_BITS as u32)? as usize;
                let tables = sets.get(set).ok_or(DecodeError::Invalid { what: "shared table set" })?;
                decode_symbols(&mut reader, tables, &mut local, end, prefix)?;
            }
            BLOCK_SPECIAL => {
                if base.is_empty() {
                    let token_table = dictionary
                        .and_then(|dictionary| dictionary.token_table.as_ref())
                        .ok_or(DecodeError::Invalid {
                            what: "token block without token dictionary",
                        })?;
                    token_table.decode_into(&mut reader, &mut local, end)?;
                } else {
                    decode_delta_raw(&mut reader, &mut local, base.len(), end)?;
                }
            }
            tag => return Err(DecodeError::Tag { offset, tag: tag as u8 }),
        }
        if last {
            break;
        }
    }
    if local.len() != target {
        return Err(DecodeError::Invalid {
            what: "stream shorter than its frame",
        });
    }
    reader.finish()?;
    if base.is_empty() {
        return Ok(local);
    }
    local.drain(..base.len());
    Ok(local)
}
