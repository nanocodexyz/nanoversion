use std::cell::RefCell;

pub const MATCH_BYTES_MIN: usize = 4;
pub const MATCH_BYTES_MAX: usize = (1 << 16) + 3;
pub const WINDOW_BYTES: usize = 1 << 20;
const HASH_BITS_MIN: u32 = 8;
const HASH_BITS_MAX: u32 = 16;
const NONE: u32 = u32::MAX;
const HASH_MULTIPLIER: u32 = 2_654_435_761;
pub const MISS_STEP_SHIFT: u32 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sequence {
    pub literals: u32,
    pub length: u32,
    pub distance: u32,
}

#[derive(Debug, Clone)]
pub struct Chains {
    heads: Vec<u32>,
    links: Vec<u32>,
    mask: usize,
    bits: u32,
}

#[inline(always)]
fn word(bytes: &[u8], position: usize) -> u32 {
    u32::from_le_bytes(bytes[position..position + 4].try_into().expect("four bytes"))
}

impl Chains {
    pub fn new(bytes: usize) -> Chains {
        let bits = (usize::BITS - bytes.max(1).leading_zeros() + 1).clamp(HASH_BITS_MIN, HASH_BITS_MAX);
        let links = bytes.max(1).next_power_of_two().min(WINDOW_BYTES);
        Chains {
            heads: vec![NONE; 1 << bits],
            links: vec![NONE; links],
            mask: links - 1,
            bits,
        }
    }

    pub fn reset(&mut self, bytes: usize) {
        let bits = (usize::BITS - bytes.max(1).leading_zeros() + 1).clamp(HASH_BITS_MIN, HASH_BITS_MAX);
        let heads_len = 1usize << bits;
        self.heads.resize(heads_len, NONE);
        self.heads[..heads_len].fill(NONE);
        let links_len = bytes.max(1).next_power_of_two().min(WINDOW_BYTES);
        if self.links.len() < links_len {
            self.links.resize(links_len, NONE);
        }
        self.mask = links_len - 1;
        self.bits = bits;
    }

    pub fn index(bytes: &[u8]) -> Chains {
        let mut chains = Chains::new(bytes.len());
        for position in 0..bytes.len().saturating_sub(3) {
            chains.insert(bytes, position);
        }
        chains
    }

    #[inline(always)]
    fn slot(&self, bytes: &[u8], position: usize) -> usize {
        (word(bytes, position).wrapping_mul(HASH_MULTIPLIER) >> (32 - self.bits)) as usize
    }

    #[inline(always)]
    pub fn insert(&mut self, bytes: &[u8], position: usize) {
        if position + 4 > bytes.len() {
            return;
        }
        let slot = self.slot(bytes, position);
        self.links[position & self.mask] = self.heads[slot];
        self.heads[slot] = u32::try_from(position).expect("positions fit u32");
    }

    #[inline(always)]
    fn first(&self, bytes: &[u8], probe: &[u8], position: usize) -> u32 {
        if position + 4 > probe.len() || bytes.len() < 4 {
            return NONE;
        }
        self.heads[(word(probe, position).wrapping_mul(HASH_MULTIPLIER) >> (32 - self.bits)) as usize]
    }

    #[inline(always)]
    fn next(&self, candidate: u32) -> u32 {
        self.links[candidate as usize & self.mask]
    }
}

pub struct Scratch {
    pub local: Vec<u8>,
    pub chains: Chains,
    pub sequences: Vec<Sequence>,
}

impl Scratch {
    fn new() -> Scratch {
        Scratch {
            local: Vec::new(),
            chains: Chains::new(1),
            sequences: Vec::new(),
        }
    }
}

thread_local! {
    static SCRATCH: RefCell<Scratch> = RefCell::new(Scratch::new());
}

pub fn with_scratch<R>(run: impl FnOnce(&mut Scratch) -> R) -> R {
    SCRATCH.with(|cell| run(&mut cell.borrow_mut()))
}

#[inline]
pub fn common_length(left: &[u8], left_start: usize, right: &[u8], right_start: usize, limit: usize) -> usize {
    let limit = limit.min(left.len() - left_start).min(right.len() - right_start);
    let mut length = 0;
    while length + 8 <= limit {
        let a = u64::from_le_bytes(left[left_start + length..left_start + length + 8].try_into().expect("eight"));
        let b = u64::from_le_bytes(right[right_start + length..right_start + length + 8].try_into().expect("eight"));
        let difference = a ^ b;
        if difference != 0 {
            return length + (difference.trailing_zeros() / 8) as usize;
        }
        length += 8;
    }
    while length < limit && left[left_start + length] == right[right_start + length] {
        length += 1;
    }
    length
}

pub struct Prefix<'a> {
    pub bytes: &'a [u8],
    pub chains: &'a Chains,
}

pub struct Matcher<'a, 'c> {
    pub local: &'a [u8],
    pub chains: &'c mut Chains,
    pub prefix: Option<Prefix<'a>>,
    pub chain_steps: usize,
}

impl Matcher<'_, '_> {
    #[inline]
    fn local_best(&self, position: usize, limit: usize, best: &mut (usize, usize)) {
        let mut candidate = self.chains.first(self.local, self.local, position);
        let mut steps = 0;
        while candidate != NONE && steps < self.chain_steps {
            let start = candidate as usize;
            if start >= position || position - start > WINDOW_BYTES {
                return;
            }
            if self.local.get(start + best.0) == self.local.get(position + best.0) {
                let length = common_length(self.local, start, self.local, position, limit);
                if length > best.0 {
                    *best = (length, position - start);
                    if length == limit {
                        return;
                    }
                }
            }
            let next = self.chains.next(candidate);
            if next >= candidate {
                return;
            }
            candidate = next;
            steps += 1;
        }
    }

    #[inline]
    fn prefix_best(&self, position: usize, limit: usize, best: &mut (usize, usize)) {
        let Some(prefix) = &self.prefix else {
            return;
        };
        let mut candidate = prefix.chains.first(prefix.bytes, self.local, position);
        let mut steps = 0;
        while candidate != NONE && steps < self.chain_steps {
            let start = candidate as usize;
            let distance = position + prefix.bytes.len() - start;
            if distance > WINDOW_BYTES {
                return;
            }
            if prefix.bytes.get(start + best.0) == self.local.get(position + best.0) {
                let length = common_length(prefix.bytes, start, self.local, position, limit);
                if length > best.0 {
                    *best = (length, distance);
                    if length == limit {
                        return;
                    }
                }
            }
            let next = prefix.chains.next(candidate);
            if next >= candidate {
                return;
            }
            candidate = next;
            steps += 1;
        }
    }

    pub fn parse_into(&mut self, start: usize, end: usize, sequences: &mut Vec<Sequence>) {
        assert!(start <= end && end <= self.local.len());
        sequences.clear();
        let mut literals = 0u32;
        let mut misses = 0u32;
        let mut position = start;
        while position < end {
            let limit = (end - position).min(MATCH_BYTES_MAX);
            let mut best = (0usize, 0usize);
            if limit >= MATCH_BYTES_MIN {
                self.local_best(position, limit, &mut best);
                if best.0 < limit {
                    self.prefix_best(position, limit, &mut best);
                }
            }
            if best.0 >= MATCH_BYTES_MIN {
                sequences.push(Sequence {
                    literals,
                    length: best.0 as u32,
                    distance: best.1 as u32,
                });
                literals = 0;
                for covered in position..position + best.0 {
                    self.chains.insert(self.local, covered);
                }
                position += best.0;
                misses = 0;
                continue;
            }
            self.chains.insert(self.local, position);
            let step = (1 + (misses >> MISS_STEP_SHIFT) as usize).min(end - position);
            misses += 1;
            literals += step as u32;
            position += step;
        }
        if literals > 0 {
            sequences.push(Sequence {
                literals,
                length: 0,
                distance: 0,
            });
        }
    }

    pub fn parse(&mut self, start: usize, end: usize) -> Vec<Sequence> {
        let mut sequences = Vec::with_capacity((end - start) / 16 + 1);
        self.parse_into(start, end, &mut sequences);
        sequences
    }
}

pub const DELTA_GAP_BYTES_MAX: usize = 64;
pub const DELTA_RESYNC_BYTES: usize = 8;

fn push_match(sequences: &mut Vec<Sequence>, literals: &mut u32, mut length: usize, distance: usize) {
    assert!(length >= MATCH_BYTES_MIN);
    assert!(distance <= WINDOW_BYTES);
    while length > 0 {
        let take = match length > MATCH_BYTES_MAX {
            true => (length - MATCH_BYTES_MIN).min(MATCH_BYTES_MAX),
            false => length,
        };
        sequences.push(Sequence {
            literals: *literals,
            length: take as u32,
            distance: distance as u32,
        });
        *literals = 0;
        length -= take;
    }
}

#[inline]
fn resync_word(bytes: &[u8], at: usize) -> u64 {
    const { assert!(DELTA_RESYNC_BYTES == 8) };
    u64::from_le_bytes(bytes[at..at + DELTA_RESYNC_BYTES].try_into().expect("eight"))
}

pub fn common_suffix(left: &[u8], right: &[u8], limit: usize) -> usize {
    let limit = limit.min(left.len()).min(right.len());
    let mut length = 0;
    while length + 8 <= limit {
        let a = u64::from_le_bytes(left[left.len() - length - 8..left.len() - length].try_into().expect("eight"));
        let b = u64::from_le_bytes(right[right.len() - length - 8..right.len() - length].try_into().expect("eight"));
        let difference = a ^ b;
        if difference != 0 {
            return length + (difference.leading_zeros() / 8) as usize;
        }
        length += 8;
    }
    while length < limit && left[left.len() - length - 1] == right[right.len() - length - 1] {
        length += 1;
    }
    length
}

pub fn delta_parse_into(base: &[u8], input: &[u8], literals_max: usize, sequences: &mut Vec<Sequence>) -> bool {
    sequences.clear();
    if base.is_empty() || input.is_empty() || base.len() + input.len() > WINDOW_BYTES {
        return false;
    }
    let shared = base.len().min(input.len());
    let prefix = common_length(input, 0, base, 0, shared);
    let prefix_match = if prefix >= MATCH_BYTES_MIN { prefix } else { 0 };
    let fast_suffix = common_suffix(&input[prefix_match..], base, input.len() - prefix_match);
    let fast_suffix_match = if fast_suffix >= MATCH_BYTES_MIN { fast_suffix } else { 0 };
    let fast_gap = input.len() - prefix_match - fast_suffix_match;
    if fast_gap <= DELTA_GAP_BYTES_MAX * 2 && fast_gap <= literals_max {
        let mut literals = 0u32;
        if prefix_match > 0 {
            push_match(sequences, &mut literals, prefix_match, base.len());
        }
        literals += fast_gap as u32;
        if fast_suffix_match > 0 {
            push_match(sequences, &mut literals, fast_suffix_match, input.len());
        }
        if literals > 0 {
            sequences.push(Sequence {
                literals,
                length: 0,
                distance: 0,
            });
        }
        return true;
    }
    let mut literals = 0u32;
    let mut position = 0;
    if prefix_match > 0 {
        push_match(sequences, &mut literals, prefix_match, base.len());
        position = prefix_match;
    }
    loop {
        let search_end = (position + DELTA_GAP_BYTES_MAX).min(shared.saturating_sub(DELTA_RESYNC_BYTES));
        let resync = (position + 1..=search_end).find(|&at| resync_word(input, at) == resync_word(base, at));
        let Some(resync) = resync else {
            break;
        };
        literals += (resync - position) as u32;
        position = resync;
        if literals as usize > literals_max {
            return false;
        }
        let run = common_length(input, position, base, position, shared - position);
        if run >= MATCH_BYTES_MIN {
            push_match(sequences, &mut literals, run, base.len());
            position += run;
        }
    }
    let suffix = match common_suffix(&input[position..], base, input.len() - position) {
        length if length >= MATCH_BYTES_MIN => length,
        _ => 0,
    };
    literals += (input.len() - position - suffix) as u32;
    if literals as usize > literals_max {
        return false;
    }
    if suffix > 0 {
        push_match(sequences, &mut literals, suffix, input.len());
    }
    if literals > 0 {
        sequences.push(Sequence {
            literals,
            length: 0,
            distance: 0,
        });
    }
    true
}

pub fn delta_parse(base: &[u8], input: &[u8], literals_max: usize) -> Option<Vec<Sequence>> {
    let mut sequences = Vec::new();
    match delta_parse_into(base, input, literals_max, &mut sequences) {
        true => Some(sequences),
        false => None,
    }
}
