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
        return lanes::chunk(input, 0, ROOT);
    }
    let chunks_total = input.len().div_ceil(CHUNK_BYTES);
    let mut stack = [[0u8; OUT_BYTES]; CVS_STACK_MAX];
    let mut heap = Vec::new();
    let cvs: &mut [[u8; OUT_BYTES]] = if chunks_total <= CVS_STACK_MAX {
        &mut stack[..chunks_total]
    } else {
        heap.resize(chunks_total, [0u8; OUT_BYTES]);
        &mut heap
    };
    lanes::chunk_cvs(input, cvs);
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
    let mut message = [0u8; BLOCK_BYTES];
    message[..OUT_BYTES].copy_from_slice(&cvs[0]);
    message[OUT_BYTES..].copy_from_slice(&cvs[1]);
    lanes::block(&message, 0, PARENT | ROOT)
}

pub fn hash_many(inputs: &[&[u8]], out: &mut [[u8; OUT_BYTES]]) {
    assert_eq!(inputs.len(), out.len());
    assert!(inputs.len() <= u32::MAX as usize);
    let mut order = Vec::with_capacity(inputs.len());
    for (index, input) in inputs.iter().enumerate() {
        match input.len() <= CHUNK_BYTES {
            true => order.push(index as u32),
            false => out[index] = hash(input),
        }
    }
    lanes::roots(inputs, &mut order, ROOT, out);
}

#[cfg(test)]
mod tests {
    use super::{BLOCK_BYTES, CHUNK_BYTES, CHUNK_END, CHUNK_START, IV, OUT_BYTES, PARENT, PERMUTATION, ROOT, hash};

    fn g(v: &mut [u32; 16], [a, b, c, d]: [usize; 4], x: u32, y: u32) {
        v[a] = v[a].wrapping_add(v[b]).wrapping_add(x);
        v[d] = (v[d] ^ v[a]).rotate_right(16);
        v[c] = v[c].wrapping_add(v[d]);
        v[b] = (v[b] ^ v[c]).rotate_right(12);
        v[a] = v[a].wrapping_add(v[b]).wrapping_add(y);
        v[d] = (v[d] ^ v[a]).rotate_right(8);
        v[c] = v[c].wrapping_add(v[d]);
        v[b] = (v[b] ^ v[c]).rotate_right(7);
    }

    fn compress(cv: &[u32; 8], block: &[u8], counter: u64, flags: u32) -> [u32; 8] {
        let mut padded = [0u8; BLOCK_BYTES];
        padded[..block.len()].copy_from_slice(block);
        let mut m = [0u32; 16];
        for (word, quad) in m.iter_mut().zip(padded.chunks(4)) {
            *word = u32::from_le_bytes(quad.try_into().unwrap());
        }
        let mut v = [
            cv[0],
            cv[1],
            cv[2],
            cv[3],
            cv[4],
            cv[5],
            cv[6],
            cv[7],
            IV[0],
            IV[1],
            IV[2],
            IV[3],
            counter as u32,
            (counter >> 32) as u32,
            block.len() as u32,
            flags,
        ];
        for _ in 0..7 {
            g(&mut v, [0, 4, 8, 12], m[0], m[1]);
            g(&mut v, [1, 5, 9, 13], m[2], m[3]);
            g(&mut v, [2, 6, 10, 14], m[4], m[5]);
            g(&mut v, [3, 7, 11, 15], m[6], m[7]);
            g(&mut v, [0, 5, 10, 15], m[8], m[9]);
            g(&mut v, [1, 6, 11, 12], m[10], m[11]);
            g(&mut v, [2, 7, 8, 13], m[12], m[13]);
            g(&mut v, [3, 4, 9, 14], m[14], m[15]);
            m = PERMUTATION.map(|index| m[index]);
        }
        std::array::from_fn(|index| v[index] ^ v[index + 8])
    }

    fn parent(left: &[u32; 8], right: &[u32; 8], flags: u32) -> [u32; 8] {
        let mut block = [0u8; BLOCK_BYTES];
        for (quad, word) in block.chunks_mut(4).zip(left.iter().chain(right)) {
            quad.copy_from_slice(&word.to_le_bytes());
        }
        compress(&IV, &block, 0, PARENT | flags)
    }

    /// One compression at a time with the specification's lazily merged chaining value stack.
    fn reference(input: &[u8]) -> [u8; OUT_BYTES] {
        let chunks: Vec<&[u8]> = if input.is_empty() {
            vec![input]
        } else {
            input.chunks(CHUNK_BYTES).collect()
        };
        let mut stack: Vec<[u32; 8]> = Vec::new();
        let mut root = IV;
        for (index, chunk) in chunks.iter().enumerate() {
            let last = index + 1 == chunks.len();
            let blocks: Vec<&[u8]> = if chunk.is_empty() {
                vec![chunk]
            } else {
                chunk.chunks(BLOCK_BYTES).collect()
            };
            let mut cv = IV;
            for (number, block) in blocks.iter().enumerate() {
                let mut flags = if number == 0 { CHUNK_START } else { 0 };
                if number + 1 == blocks.len() {
                    flags |= CHUNK_END;
                    if chunks.len() == 1 {
                        flags |= ROOT;
                    }
                }
                cv = compress(&cv, block, index as u64, flags);
            }
            if !last {
                let mut total = index as u64 + 1;
                while total & 1 == 0 {
                    cv = parent(&stack.pop().unwrap(), &cv, 0);
                    total >>= 1;
                }
                stack.push(cv);
                continue;
            }
            root = cv;
            while let Some(left) = stack.pop() {
                root = parent(&left, &root, if stack.is_empty() { ROOT } else { 0 });
            }
        }
        let mut out = [0u8; OUT_BYTES];
        for (quad, word) in out.chunks_mut(4).zip(root) {
            quad.copy_from_slice(&word.to_le_bytes());
        }
        out
    }

    fn sizes() -> Vec<usize> {
        let mut sizes: Vec<usize> = (0..=3 * CHUNK_BYTES + 2 * BLOCK_BYTES).collect();
        for chunks in 1..=40 {
            for delta in [-65isize, -64, -63, -1, 0, 1, 63, 64, 65] {
                sizes.push((chunks * CHUNK_BYTES as isize + delta) as usize);
            }
        }
        sizes.extend([100_000, 1 << 20, (1 << 20) + 1, 1_000_003]);
        sizes.sort_unstable();
        sizes.dedup();
        sizes
    }

    fn data(bytes: usize) -> Vec<u8> {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        (0..bytes)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                (state >> 24) as u8
            })
            .collect()
    }

    #[test]
    fn matches_known_vectors() {
        let hex = |out: [u8; OUT_BYTES]| out.iter().map(|byte| format!("{byte:02x}")).collect::<String>();
        assert_eq!(hex(hash(b"")), "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262");
        assert_eq!(
            hex(reference(b"")),
            "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"
        );
        assert_eq!(
            hex(hash(b"abc")),
            "6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85"
        );
    }

    #[test]
    fn every_backend_matches_reference_on_every_size() {
        let sizes = sizes();
        let max = *sizes.last().unwrap();
        let buffer = data(max + 8);
        let offsets = |size: usize| {
            if size <= 2 * CHUNK_BYTES {
                vec![size % 7, 0, 3]
            } else {
                vec![size % 7]
            }
        };
        let expected: Vec<Vec<[u8; OUT_BYTES]>> = sizes
            .iter()
            .map(|&size| {
                offsets(size)
                    .into_iter()
                    .map(|offset| reference(&buffer[offset..offset + size]))
                    .collect()
            })
            .collect();
        #[cfg(target_arch = "x86_64")]
        let levels = {
            use super::lanes::level;
            (level::PORTABLE..=level::get()).collect::<Vec<u8>>()
        };
        #[cfg(not(target_arch = "x86_64"))]
        let levels = vec![0u8];
        assert!(!levels.is_empty());
        for level in levels {
            #[cfg(target_arch = "x86_64")]
            super::lanes::level::FORCED.store(level, std::sync::atomic::Ordering::Relaxed);
            for (&size, wants) in sizes.iter().zip(&expected) {
                for (offset, want) in offsets(size).into_iter().zip(wants) {
                    assert_eq!(
                        hash(&buffer[offset..offset + size]),
                        *want,
                        "level {level} size {size} offset {offset}"
                    );
                }
            }
        }
        #[cfg(target_arch = "x86_64")]
        super::lanes::level::FORCED.store(u8::MAX, std::sync::atomic::Ordering::Relaxed);
    }
}
