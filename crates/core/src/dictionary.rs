use crate::codec::{DecodeError, Reader, Writer};
use crate::compress::{DISTANCE_SYMBOLS, DecodeTables, Frequencies, LITERAL_LENGTH_SYMBOLS, Tables, frequencies};
use crate::hash::Hash;
use crate::huffman::{CODE_BITS_MAX, Code, code_lengths};
use crate::lz::{Chains, Matcher, Prefix};
use std::collections::{BinaryHeap, HashMap};

pub const DICTIONARY_MAGIC: [u8; 4] = *b"nvd1";
pub const DICTIONARY_CONTENT_BYTES_MAX: usize = 1 << 16;
pub const DICTIONARY_ID_BYTES: usize = 8;
pub const TRAIN_SAMPLE_BYTES_MAX: usize = 4 << 20;
pub const TRAIN_CHAIN_STEPS: usize = 16;
pub const TABLE_SETS_COUNT: usize = 2;
const GRAM_BYTES: usize = 8;
const SEGMENT_BYTES: usize = 64;
const SEGMENT_STRIDE_BYTES: usize = 16;

pub type DictionaryId = [u8; DICTIONARY_ID_BYTES];

#[derive(Debug, Clone)]
pub struct Dictionary {
    pub hash: Hash,
    pub content: Vec<u8>,
    pub chains: Chains,
    pub tables: Vec<Tables>,
    pub decode: Vec<DecodeTables>,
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
        assert!(content.len() <= DICTIONARY_CONTENT_BYTES_MAX);
        assert_eq!(tables.len(), TABLE_SETS_COUNT);
        let mut writer = Writer::with_capacity(content.len() + 512);
        writer.buf.extend_from_slice(&DICTIONARY_MAGIC);
        writer.bytes(content);
        for set in tables {
            nibbles(&set.literal_lengths.lengths, &mut writer);
            nibbles(&set.distances.lengths, &mut writer);
        }
        writer.buf
    }

    pub fn decode(bytes: &[u8]) -> Result<Dictionary, DecodeError> {
        if bytes.get(..4) != Some(&DICTIONARY_MAGIC[..]) {
            return Err(DecodeError::Invalid { what: "dictionary magic" });
        }
        let mut reader = Reader::new(&bytes[4..]);
        let content = reader.bytes(DICTIONARY_CONTENT_BYTES_MAX as u64)?.to_vec();
        let mut tables = Vec::with_capacity(TABLE_SETS_COUNT);
        for _ in 0..TABLE_SETS_COUNT {
            tables.push(read_tables(&mut reader)?);
        }
        reader.finish()?;
        Ok(Dictionary {
            hash: Hash::of(bytes),
            chains: Chains::index(&content),
            decode: tables.iter().map(Tables::decode_tables).collect(),
            content,
            tables,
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
    for (set, sample) in samples.iter().filter(|(_, sample)| !sample.is_empty()) {
        assert!(*set < TABLE_SETS_COUNT);
        let mut matcher = Matcher {
            local: sample,
            chains: Chains::new(sample.len()),
            prefix: Some(Prefix {
                bytes: &content,
                chains: &chains,
            }),
            chain_steps: TRAIN_CHAIN_STEPS,
        };
        let sequences = matcher.parse(0, sample.len());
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
    Dictionary::encode(&content, &tables)
}
