mod lanes;

pub const OUT_BYTES: usize = 32;
pub const BLOCK_BYTES: usize = 64;
pub const CHUNK_BYTES: usize = 1024;
const CHUNK_BLOCKS: usize = CHUNK_BYTES / BLOCK_BYTES;
const CVS_STACK_MAX: usize = 64;
const ROUNDS: usize = 7;

const IV: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

const CHUNK_START: u32 = 1;
const CHUNK_END: u32 = 2;
const PARENT: u32 = 4;
const ROOT: u32 = 8;

const PERMUTATION: [usize; 16] = [2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8];
const SCHEDULE: [[usize; 16]; ROUNDS] = schedule();

const fn schedule() -> [[usize; 16]; ROUNDS] {
    let mut out = [[0; 16]; ROUNDS];
    let mut word = 0;
    while word < 16 {
        out[0][word] = word;
        word += 1;
    }
    let mut round = 1;
    while round < ROUNDS {
        let mut word = 0;
        while word < 16 {
            out[round][word] = out[round - 1][PERMUTATION[word]];
            word += 1;
        }
        round += 1;
    }
    out
}

pub fn hash(input: &[u8]) -> [u8; OUT_BYTES] {
    if input.len() <= CHUNK_BYTES {
        return bytes_of(&chunk(input, 0, ROOT));
    }
    let chunks_total = input.len().div_ceil(CHUNK_BYTES);
    let chunks_full = input.len() / CHUNK_BYTES;
    let mut stack = [[0u32; 8]; CVS_STACK_MAX];
    let mut heap = Vec::new();
    let cvs: &mut [[u32; 8]] = if chunks_total <= CVS_STACK_MAX {
        &mut stack[..chunks_total]
    } else {
        heap.resize(chunks_total, [0u32; 8]);
        &mut heap
    };
    lanes::chunks(&input[..chunks_full * CHUNK_BYTES], &mut cvs[..chunks_full]);
    if chunks_full < chunks_total {
        cvs[chunks_full] = chunk(&input[chunks_full * CHUNK_BYTES..], chunks_full as u64, 0);
    }
    let mut count = chunks_total;
    while count > 2 {
        let pairs = count / 2;
        lanes::parents(cvs, pairs);
        if count % 2 == 1 {
            cvs[pairs] = cvs[count - 1];
        }
        count = pairs + count % 2;
    }
    assert_eq!(count, 2);
    bytes_of(&parent(&cvs[0], &cvs[1], ROOT))
}

fn chunk(input: &[u8], counter: u64, flags_root: u32) -> [u32; 8] {
    assert!(input.len() <= CHUNK_BYTES);
    let blocks = input.len().div_ceil(BLOCK_BYTES).max(1);
    let mut cv = IV;
    for index in 0..blocks {
        let start = index * BLOCK_BYTES;
        let end = (start + BLOCK_BYTES).min(input.len());
        let mut block = [0u8; BLOCK_BYTES];
        block[..end - start].copy_from_slice(&input[start..end]);
        let mut flags = if index == 0 { CHUNK_START } else { 0 };
        if index == blocks - 1 {
            flags |= CHUNK_END | flags_root;
        }
        lanes::compress_one(&mut cv, &words_of(&block), counter, (end - start) as u32, flags);
    }
    cv
}

fn parent(left: &[u32; 8], right: &[u32; 8], flags_root: u32) -> [u32; 8] {
    let mut message = [0u32; 16];
    message[..8].copy_from_slice(left);
    message[8..].copy_from_slice(right);
    let mut cv = IV;
    lanes::compress_one(&mut cv, &message, 0, BLOCK_BYTES as u32, PARENT | flags_root);
    cv
}

fn words_of(block: &[u8; BLOCK_BYTES]) -> [u32; 16] {
    let mut words = [0u32; 16];
    for (word, quad) in words.iter_mut().zip(block.as_chunks::<4>().0) {
        *word = u32::from_le_bytes(*quad);
    }
    words
}

fn bytes_of(cv: &[u32; 8]) -> [u8; OUT_BYTES] {
    let mut out = [0u8; OUT_BYTES];
    for (quad, word) in out.as_chunks_mut::<4>().0.iter_mut().zip(cv) {
        *quad = word.to_le_bytes();
    }
    out
}
