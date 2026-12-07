use crate::bits::{BitReader, BitWriter};
use crate::codec::{DecodeError, Reader, Writer};
use crate::compress::{DISTANCE_SYMBOLS, DecodeTables, Frequencies, LITERAL_LENGTH_SYMBOLS, Tables, frequencies};
use crate::hash::Hash;
use crate::huffman::{CODE_BITS_MAX, Code, Table, code_lengths};
use crate::lz::{Chains, Matcher, Prefix, Sequence};
use std::collections::{BTreeMap, BinaryHeap, HashMap};

pub const DICTIONARY_MAGIC_V1: [u8; 4] = *b"nvd1";
pub const DICTIONARY_MAGIC: [u8; 4] = *b"nvd2";
pub const DICTIONARY_CONTENT_BYTES_MAX: usize = 1 << 16;
pub const DICTIONARY_ID_BYTES: usize = 8;
pub const TRAIN_SAMPLE_BYTES_MAX: usize = 4 << 20;
pub const TRAIN_CHAIN_STEPS: usize = 16;
pub const TABLE_SETS_COUNT: usize = 2;
pub const TOKENS_MAX: usize = 255;
pub const TOKEN_BYTES_MIN: usize = 2;
pub const TOKEN_BYTES_MAX: usize = 32;
const TOKEN_BUCKETS_COUNT: usize = 1024;
const TOKEN_WORDS: usize = TOKEN_BYTES_MAX / 8;
const TOKEN_COUNT_MIN: u64 = 4;
const GRAM_BYTES: usize = 8;
const SEGMENT_BYTES: usize = 64;
const SEGMENT_STRIDE_BYTES: usize = 16;

pub type DictionaryId = [u8; DICTIONARY_ID_BYTES];

#[derive(Debug, Clone)]
struct TokenEntry {
    words: [u64; TOKEN_WORDS],
    masks: [u64; TOKEN_WORDS],
    id: u16,
    len: u8,
    ends_newline: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct TokenCursor {
    pub position: usize,
    pub at_line_start: bool,
}

pub const TOKEN_CURSOR_START: TokenCursor = TokenCursor {
    position: 0,
    at_line_start: true,
};

#[derive(Debug, Clone)]
pub struct TokenTable {
    pub tokens: Vec<Vec<u8>>,
    pub code: Code,
    pub line_start_code: Code,
    pub decode: Table,
    pub line_start_decode: Table,
    ends_newline: Vec<bool>,
    buckets: Vec<(u16, u16)>,
    entries: Vec<TokenEntry>,
}

#[inline(always)]
fn pair_bucket(pair: u16) -> usize {
    (usize::from(pair).wrapping_mul(40_503) >> 6) & (TOKEN_BUCKETS_COUNT - 1)
}

fn token_words(bytes: &[u8; TOKEN_BYTES_MAX]) -> [u64; TOKEN_WORDS] {
    let (words, rest) = bytes.as_chunks::<8>();
    assert!(rest.is_empty() && words.len() == TOKEN_WORDS);
    std::array::from_fn(|index| u64::from_le_bytes(words[index]))
}

#[inline(always)]
fn token_window(input: &[u8], position: usize) -> [u64; TOKEN_WORDS] {
    let rest = &input[position..];
    match rest.first_chunk::<TOKEN_BYTES_MAX>() {
        Some(window) => token_words(window),
        None => {
            let mut padded = [0u8; TOKEN_BYTES_MAX];
            padded[..rest.len()].copy_from_slice(rest);
            token_words(&padded)
        }
    }
}

#[inline(always)]
fn match_token<'a>(buckets: &[(u16, u16)], entries: &'a [TokenEntry], input: &[u8], position: usize) -> Option<&'a TokenEntry> {
    let pair = u16::from_le_bytes([input[position], input[position + 1]]);
    let (start, end) = buckets[pair_bucket(pair)];
    if start == end {
        return None;
    }
    let window = token_window(input, position);
    let remaining = input.len() - position;
    entries[start as usize..end as usize].iter().find(|entry| {
        let difference = (0..TOKEN_WORDS).fold(0, |acc, index| acc | ((window[index] ^ entry.words[index]) & entry.masks[index]));
        difference == 0 && entry.len as usize <= remaining
    })
}

fn build_matcher(tokens: &[Vec<u8>]) -> (Vec<(u16, u16)>, Vec<TokenEntry>) {
    let mut grouped: Vec<Vec<TokenEntry>> = vec![Vec::new(); TOKEN_BUCKETS_COUNT];
    for (id, token) in tokens.iter().enumerate() {
        assert!(token.len() >= TOKEN_BYTES_MIN && token.len() <= TOKEN_BYTES_MAX);
        let pair = u16::from_le_bytes([token[0], token[1]]);
        let mut bytes = [0u8; TOKEN_BYTES_MAX];
        bytes[..token.len()].copy_from_slice(token);
        let mut mask_bytes = [0u8; TOKEN_BYTES_MAX];
        mask_bytes[..token.len()].fill(0xFF);
        grouped[pair_bucket(pair)].push(TokenEntry {
            words: token_words(&bytes),
            masks: token_words(&mask_bytes),
            id: id as u16,
            len: token.len() as u8,
            ends_newline: token.last().copied() == Some(b'\n'),
        });
    }
    let mut buckets = Vec::with_capacity(TOKEN_BUCKETS_COUNT);
    let mut entries = Vec::with_capacity(tokens.len());
    for mut bucket in grouped {
        bucket.sort_unstable_by(|left, right| right.len.cmp(&left.len).then_with(|| left.id.cmp(&right.id)));
        let start = entries.len() as u16;
        entries.extend(bucket);
        let end = entries.len() as u16;
        buckets.push((start, end));
    }
    (buckets, entries)
}

impl TokenTable {
    pub fn new(tokens: Vec<Vec<u8>>, code: Code, line_start_code: Code) -> TokenTable {
        assert!(tokens.len() <= TOKENS_MAX);
        assert_eq!(code.lengths.len(), 257 + tokens.len());
        assert_eq!(line_start_code.lengths.len(), 257 + tokens.len());
        let (buckets, entries) = build_matcher(&tokens);
        let ends_newline = tokens.iter().map(|token| token.last().copied() == Some(b'\n')).collect();
        let decode = code.table();
        let line_start_decode = line_start_code.table();
        TokenTable {
            tokens,
            code,
            line_start_code,
            decode,
            line_start_decode,
            ends_newline,
            buckets,
            entries,
        }
    }

    #[inline(always)]
    fn put_literal(&self, active: &Code, writer: &mut BitWriter, byte: u8) {
        if active.lengths[byte as usize] > 0 {
            active.put(writer, byte as usize);
        } else {
            active.put(writer, 256 + self.tokens.len());
            writer.bits(u32::from(byte), 8);
        }
    }

    #[inline]
    pub fn encode_into(&self, input: &[u8], cursor: &mut TokenCursor, writer: &mut BitWriter, stream_bytes_max: usize) -> bool {
        assert!(cursor.position <= input.len());
        let len = input.len();
        let mut position = cursor.position;
        let mut at_line_start = cursor.at_line_start;
        while position + 1 < len {
            if writer.out.len() > stream_bytes_max {
                cursor.position = position;
                cursor.at_line_start = at_line_start;
                return false;
            }
            let active = if at_line_start { &self.line_start_code } else { &self.code };
            match match_token(&self.buckets, &self.entries, input, position) {
                Some(entry) => {
                    active.put(writer, 256 + entry.id as usize);
                    position += entry.len as usize;
                    at_line_start = entry.ends_newline;
                }
                None => {
                    let byte = input[position];
                    self.put_literal(active, writer, byte);
                    at_line_start = byte == b'\n';
                    position += 1;
                }
            }
        }
        if position < len {
            let active = if at_line_start { &self.line_start_code } else { &self.code };
            self.put_literal(active, writer, input[position]);
        }
        cursor.position = len;
        cursor.at_line_start = false;
        true
    }

    pub fn decode_into(&self, reader: &mut BitReader, out: &mut Vec<u8>, end: usize) -> Result<(), DecodeError> {
        let escape = 256 + self.tokens.len();
        let mut at_line_start = true;
        while out.len() < end {
            let table = if at_line_start { &self.line_start_decode } else { &self.decode };
            let symbol = table.symbol(reader)?;
            if symbol < 256 {
                let byte = symbol as u8;
                out.push(byte);
                at_line_start = byte == b'\n';
                continue;
            }
            if symbol == escape {
                let byte = reader.bits(8)? as u8;
                out.push(byte);
                at_line_start = byte == b'\n';
                continue;
            }
            let index = symbol - 256;
            let Some(token) = self.tokens.get(index) else {
                return Err(DecodeError::Invalid { what: "token symbol" });
            };
            if token.len() > end - out.len() {
                return Err(DecodeError::Invalid {
                    what: "token past block end",
                });
            }
            out.extend_from_slice(token);
            at_line_start = self.ends_newline[index];
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct Dictionary {
    pub hash: Hash,
    pub content: Vec<u8>,
    pub chains: Chains,
    pub tables: Vec<Tables>,
    pub decode: Vec<DecodeTables>,
    pub token_table: Option<TokenTable>,
}

fn nibbles(lengths: &[u8], writer: &mut Writer) {
    for pair in lengths.chunks(2) {
        writer.u8(pair[0] | (pair.get(1).copied().unwrap_or(0) << 4));
    }
}

fn read_nibbles(reader: &mut Reader, count: usize) -> Result<Vec<u8>, DecodeError> {
    let mut lengths = Vec::with_capacity(count + 1);
    while lengths.len() < count {
        let byte = reader.u8()?;
        lengths.push(byte & 15);
        lengths.push(byte >> 4);
    }
    if lengths.len() > count && lengths.pop() != Some(0) {
        return Err(DecodeError::Invalid {
            what: "dictionary padding",
        });
    }
    Ok(lengths)
}

fn read_token_code(reader: &mut Reader, token_count: usize) -> Result<Code, DecodeError> {
    let lengths = read_nibbles(reader, 257 + token_count)?;
    let escape_ok = lengths[256 + token_count] > 0;
    let tokens_ok = lengths[256..256 + token_count].iter().all(|length| *length > 0);
    let bounds_ok = lengths.iter().all(|length| u32::from(*length) <= CODE_BITS_MAX);
    if !escape_ok || !tokens_ok || !bounds_ok {
        return Err(DecodeError::Invalid {
            what: "dictionary token code lengths",
        });
    }
    Code::from_lengths(lengths).ok_or(DecodeError::Invalid {
        what: "dictionary token code",
    })
}

impl Dictionary {
    pub fn id(&self) -> DictionaryId {
        Dictionary::id_of(&self.hash)
    }

    pub fn id_of(hash: &Hash) -> DictionaryId {
        hash.0[..DICTIONARY_ID_BYTES].try_into().expect("id bytes")
    }

    pub fn key(id: &DictionaryId) -> Hash {
        let mut key = [0u8; 32];
        key[..DICTIONARY_ID_BYTES].copy_from_slice(id);
        Hash(key)
    }

    pub fn encode(content: &[u8], tables: &[Tables]) -> Vec<u8> {
        Dictionary::encode_with_tokens(content, tables, &[], None)
    }

    pub fn encode_with_tokens(content: &[u8], tables: &[Tables], tokens: &[Vec<u8>], token_codes: Option<(&Code, &Code)>) -> Vec<u8> {
        assert!(content.len() <= DICTIONARY_CONTENT_BYTES_MAX);
        assert_eq!(tables.len(), TABLE_SETS_COUNT);
        assert!(tokens.len() <= TOKENS_MAX);
        assert_eq!(!tokens.is_empty(), token_codes.is_some());
        let mut writer = Writer::with_capacity(content.len() + 1024 + tokens.len() * 16);
        writer.buf.extend_from_slice(&DICTIONARY_MAGIC);
        writer.bytes(content);
        for set in tables {
            nibbles(&set.literal_lengths.lengths, &mut writer);
            nibbles(&set.distances.lengths, &mut writer);
        }
        writer.u32(tokens.len() as u32);
        for token in tokens {
            assert!(token.len() >= TOKEN_BYTES_MIN && token.len() <= TOKEN_BYTES_MAX);
            writer.bytes(token);
        }
        if let Some((code, line_start_code)) = token_codes {
            assert_eq!(code.lengths.len(), 257 + tokens.len());
            assert_eq!(line_start_code.lengths.len(), 257 + tokens.len());
            nibbles(&code.lengths, &mut writer);
            nibbles(&line_start_code.lengths, &mut writer);
        }
        writer.buf
    }

    pub fn decode(bytes: &[u8]) -> Result<Dictionary, DecodeError> {
        let magic = bytes.get(..4);
        let version = match magic {
            Some(m) if m == DICTIONARY_MAGIC_V1 => 1,
            Some(m) if m == DICTIONARY_MAGIC => 2,
            _ => return Err(DecodeError::Invalid { what: "dictionary magic" }),
        };
        let mut reader = Reader::new(&bytes[4..]);
        let content = reader.bytes(DICTIONARY_CONTENT_BYTES_MAX as u64)?.to_vec();
        let mut tables = Vec::with_capacity(TABLE_SETS_COUNT);
        for _ in 0..TABLE_SETS_COUNT {
            tables.push(read_tables(&mut reader)?);
        }
        let token_table = if version == 2 {
            let count = reader.count(TOKENS_MAX as u64)?;
            let mut tokens = Vec::with_capacity(count);
            for _ in 0..count {
                let token = reader.bytes(TOKEN_BYTES_MAX as u64)?.to_vec();
                if token.len() < TOKEN_BYTES_MIN {
                    return Err(DecodeError::Invalid {
                        what: "dictionary token length",
                    });
                }
                tokens.push(token);
            }
            if tokens.is_empty() {
                None
            } else {
                let code = read_token_code(&mut reader, tokens.len())?;
                let line_start_code = read_token_code(&mut reader, tokens.len())?;
                Some(TokenTable::new(tokens, code, line_start_code))
            }
        } else {
            None
        };
        reader.finish()?;
        Ok(Dictionary {
            hash: Hash::of(bytes),
            chains: Chains::index(&content),
            decode: tables.iter().map(Tables::decode_tables).collect(),
            content,
            tables,
            token_table,
        })
    }
}

fn read_tables(reader: &mut Reader) -> Result<Tables, DecodeError> {
    let literal = read_nibbles(reader, LITERAL_LENGTH_SYMBOLS)?;
    let distance = read_nibbles(reader, DISTANCE_SYMBOLS)?;
    let complete = |lengths: &Vec<u8>| lengths.iter().all(|length| *length > 0 && u32::from(*length) <= CODE_BITS_MAX);
    if !complete(&literal) || !complete(&distance) {
        return Err(DecodeError::Invalid {
            what: "dictionary code lengths",
        });
    }
    let invalid = DecodeError::Invalid { what: "dictionary code" };
    Ok(Tables {
        literal_lengths: Code::from_lengths(literal).ok_or(invalid.clone())?,
        distances: Code::from_lengths(distance).ok_or(invalid)?,
    })
}

fn gram(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + GRAM_BYTES].try_into().expect("gram bytes"))
}

fn segment_grams(bytes: &[u8], start: usize) -> impl Iterator<Item = u64> + '_ {
    (start..start + SEGMENT_BYTES - GRAM_BYTES + 1).map(move |at| gram(bytes, at))
}

#[derive(Default)]
struct GramHasher {
    state: u64,
}

impl std::hash::Hasher for GramHasher {
    fn finish(&self) -> u64 {
        self.state
    }
    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.state = (self.state.rotate_left(8) ^ u64::from(*byte)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
    }
    fn write_u64(&mut self, value: u64) {
        self.state = (value ^ (value >> 29)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
}

type Counts = HashMap<u64, u32, std::hash::BuildHasherDefault<GramHasher>>;

fn score(grams: impl Iterator<Item = u64>, counts: &Counts) -> u64 {
    grams
        .map(|gram| counts.get(&gram).copied().unwrap_or(0))
        .filter(|count| *count > 1)
        .map(u64::from)
        .sum()
}

fn select_content(samples: &[&[u8]], content_bytes_max: usize) -> Vec<u8> {
    let mut counts = Counts::default();
    let mut candidates: Vec<(usize, usize)> = Vec::new();
    for (index, sample) in samples.iter().enumerate() {
        if sample.len() < SEGMENT_BYTES {
            continue;
        }
        let mut seen: Vec<u64> = (0..=sample.len() - GRAM_BYTES).map(|at| gram(sample, at)).collect();
        seen.sort_unstable();
        seen.dedup();
        for gram in seen {
            *counts.entry(gram).or_insert(0) += 1;
        }
        candidates.extend(
            (0..=sample.len() - SEGMENT_BYTES)
                .step_by(SEGMENT_STRIDE_BYTES)
                .map(|start| (index, start)),
        );
    }
    let mut heap: BinaryHeap<(u64, std::cmp::Reverse<usize>)> = candidates
        .iter()
        .enumerate()
        .map(|(position, (index, start))| (score(segment_grams(samples[*index], *start), &counts), std::cmp::Reverse(position)))
        .collect();
    let mut chosen: Vec<&[u8]> = Vec::new();
    let mut chosen_bytes = 0;
    while let Some((stale, std::cmp::Reverse(position))) = heap.pop() {
        if stale == 0 || chosen_bytes + SEGMENT_BYTES > content_bytes_max {
            break;
        }
        let (index, start) = candidates[position];
        let fresh = score(segment_grams(samples[index], start), &counts);
        if fresh == 0 {
            continue;
        }
        if heap.peek().is_some_and(|(next, _)| fresh < *next) {
            heap.push((fresh, std::cmp::Reverse(position)));
            continue;
        }
        for gram in segment_grams(samples[index], start) {
            counts.insert(gram, 0);
        }
        chosen.push(&samples[index][start..start + SEGMENT_BYTES]);
        chosen_bytes += SEGMENT_BYTES;
    }
    chosen.iter().rev().flat_map(|segment| segment.iter().copied()).collect()
}

fn is_word_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn is_delimiter(byte: u8) -> bool {
    matches!(
        byte,
        b' ' | b'\n' | b'.' | b'(' | b')' | b',' | b';' | b':' | b'/' | b'=' | b'{' | b'}' | b'[' | b']' | b'<' | b'>' | b'"' | b'\''
    )
}

fn select_tokens(samples: &[&[u8]]) -> Vec<Vec<u8>> {
    let mut counts: BTreeMap<&[u8], u64> = BTreeMap::new();
    for sample in samples {
        let len = sample.len();
        let mut i = 0usize;
        while i < len {
            let byte = sample[i];
            if byte == b' ' || byte == b'\t' {
                let start = i;
                while i < len && sample[i] == byte && i - start < TOKEN_BYTES_MAX {
                    i += 1;
                }
                if i - start >= TOKEN_BYTES_MIN {
                    *counts.entry(&sample[start..i]).or_insert(0) += 1;
                }
                continue;
            }
            if is_word_byte(byte) {
                let start = i;
                while i < len && is_word_byte(sample[i]) && i - start < TOKEN_BYTES_MAX - 1 {
                    i += 1;
                }
                if i < len && is_delimiter(sample[i]) {
                    i += 1;
                }
                if i - start >= TOKEN_BYTES_MIN {
                    *counts.entry(&sample[start..i]).or_insert(0) += 1;
                }
                continue;
            }
            if byte.is_ascii_graphic() {
                let start = i;
                while i < len && sample[i].is_ascii_graphic() && !is_word_byte(sample[i]) && i - start < 8 {
                    i += 1;
                }
                if i < len && sample[i] == b' ' && i - start < TOKEN_BYTES_MAX {
                    i += 1;
                }
                if i - start >= TOKEN_BYTES_MIN {
                    *counts.entry(&sample[start..i]).or_insert(0) += 1;
                }
                continue;
            }
            i += 1;
        }
    }
    let mut ranked: Vec<(u64, &[u8])> = counts
        .into_iter()
        .filter(|(_, count)| *count >= TOKEN_COUNT_MIN)
        .map(|(token, count)| (count * (token.len() as u64 - 1), token))
        .collect();
    ranked.sort_unstable_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(right.1)));
    ranked.truncate(TOKENS_MAX);
    ranked.into_iter().map(|(_, token)| token.to_vec()).collect()
}

fn train_token_codes(samples: &[&[u8]], tokens: &[Vec<u8>]) -> (Code, Code) {
    let (buckets, entries) = build_matcher(tokens);
    let mut counts = vec![0u64; 257 + tokens.len()];
    let mut line_counts = vec![0u64; 257 + tokens.len()];
    for count in &mut counts[256..] {
        *count = 1;
    }
    for count in &mut line_counts[256..] {
        *count = 1;
    }
    for sample in samples {
        let len = sample.len();
        let mut position = 0usize;
        let mut at_line_start = true;
        while position + 1 < len {
            let target = if at_line_start { &mut line_counts } else { &mut counts };
            match match_token(&buckets, &entries, sample, position) {
                Some(entry) => {
                    target[256 + entry.id as usize] += 1;
                    position += entry.len as usize;
                    at_line_start = entry.ends_newline;
                }
                None => {
                    let byte = sample[position];
                    target[byte as usize] += 1;
                    at_line_start = byte == b'\n';
                    position += 1;
                }
            }
        }
        if position < len {
            let target = if at_line_start { &mut line_counts } else { &mut counts };
            target[sample[position] as usize] += 1;
        }
    }
    let code = Code::from_lengths(code_lengths(&counts, CODE_BITS_MAX)).expect("built token lengths are valid");
    let line_start_code = Code::from_lengths(code_lengths(&line_counts, CODE_BITS_MAX)).expect("built token lengths are valid");
    (code, line_start_code)
}

pub fn train(samples: &[(usize, &[u8])], content_bytes_max: usize) -> Vec<u8> {
    assert!(content_bytes_max <= DICTIONARY_CONTENT_BYTES_MAX);
    let mut budget = TRAIN_SAMPLE_BYTES_MAX;
    let samples: Vec<(usize, &[u8])> = samples
        .iter()
        .copied()
        .take_while(|(_, sample)| {
            let fits = sample.len() <= budget;
            budget = budget.saturating_sub(sample.len());
            fits
        })
        .collect();
    let views: Vec<&[u8]> = samples.iter().map(|(_, sample)| *sample).collect();
    let content = select_content(&views, content_bytes_max);
    let chains = Chains::index(&content);
    let mut counted: Vec<Frequencies> = (0..TABLE_SETS_COUNT).map(|_| Frequencies::new()).collect();
    let mut local_chains = Chains::new(1);
    let mut sequences: Vec<Sequence> = Vec::new();
    for (set, sample) in samples.iter().filter(|(_, sample)| !sample.is_empty()) {
        assert!(*set < TABLE_SETS_COUNT);
        local_chains.reset(sample.len());
        let mut matcher = Matcher {
            local: sample,
            chains: &mut local_chains,
            prefix: Some(Prefix {
                bytes: &content,
                chains: &chains,
            }),
            chain_steps: TRAIN_CHAIN_STEPS,
        };
        matcher.parse_into(0, sample.len(), &mut sequences);
        frequencies(sample, 0, &sequences, &mut counted[*set]);
    }
    let smooth = |counts: &[u64]| -> Code {
        let plus_one: Vec<u64> = counts.iter().map(|count| count + 1).collect();
        Code::from_lengths(code_lengths(&plus_one, CODE_BITS_MAX)).expect("built lengths are valid")
    };
    let tables: Vec<Tables> = counted
        .iter()
        .map(|set| Tables {
            literal_lengths: smooth(&set.literal_lengths),
            distances: smooth(&set.distances),
        })
        .collect();
    let blob_views: Vec<&[u8]> = samples
        .iter()
        .filter(|(set, sample)| *set == 0 && !sample.is_empty())
        .map(|(_, sample)| *sample)
        .collect();
    let token_samples = if blob_views.is_empty() { &views[..] } else { &blob_views[..] };
    let tokens = select_tokens(token_samples);
    let token_codes = (!tokens.is_empty()).then(|| train_token_codes(token_samples, &tokens));
    Dictionary::encode_with_tokens(&content, &tables, &tokens, token_codes.as_ref().map(|(main, line)| (main, line)))
}
