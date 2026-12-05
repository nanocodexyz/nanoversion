const ROUND_CONSTANTS: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be,
    0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa,
    0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85,
    0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3,
    0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f,
    0x682e6ff3, 0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

const STATE_INITIAL: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

const BLOCK_BYTES: usize = 64;

#[derive(Clone)]
pub struct Sha256 {
    state: [u32; 8],
    block: [u8; BLOCK_BYTES],
    block_bytes: usize,
    bytes_total: u64,
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256 {
    pub fn new() -> Self {
        Self {
            state: STATE_INITIAL,
            block: [0; BLOCK_BYTES],
            block_bytes: 0,
            bytes_total: 0,
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        self.bytes_total += data.len() as u64;
        if self.block_bytes > 0 {
            let take = (BLOCK_BYTES - self.block_bytes).min(data.len());
            self.block[self.block_bytes..self.block_bytes + take].copy_from_slice(&data[..take]);
            self.block_bytes += take;
            data = &data[take..];
            if self.block_bytes < BLOCK_BYTES {
                return;
            }
            let block = self.block;
            compress_blocks(&mut self.state, &[block]);
            self.block_bytes = 0;
        }
        let (blocks, rest) = data.as_chunks::<BLOCK_BYTES>();
        compress_blocks(&mut self.state, blocks);
        self.block[..rest.len()].copy_from_slice(rest);
        self.block_bytes = rest.len();
    }

    pub fn finish(mut self) -> [u8; 32] {
        let bits_total = self.bytes_total.wrapping_mul(8);
        let mut padding = [0u8; BLOCK_BYTES * 2];
        padding[0] = 0x80;
        let padding_bytes = if self.block_bytes < 56 {
            56 - self.block_bytes
        } else {
            120 - self.block_bytes
        };
        let bytes_total = self.bytes_total;
        self.update(&padding[..padding_bytes]);
        self.update(&bits_total.to_be_bytes());
        assert_eq!(self.block_bytes, 0);
        assert_eq!(self.bytes_total, bytes_total + padding_bytes as u64 + 8);
        let mut out = [0u8; 32];
        for (index, word) in self.state.iter().enumerate() {
            out[index * 4..index * 4 + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    pub fn digest(data: &[u8]) -> [u8; 32] {
        let mut hasher = Self::new();
        hasher.update(data);
        hasher.finish()
    }
}

fn compress_blocks(state: &mut [u32; 8], blocks: &[[u8; BLOCK_BYTES]]) {
    #[cfg(target_arch = "x86_64")]
    if std::is_x86_feature_detected!("sha") && std::is_x86_feature_detected!("sse4.1") && std::is_x86_feature_detected!("ssse3") {
        unsafe { compress_sha_extensions(state, blocks) };
        return;
    }
    for block in blocks {
        compress(state, block);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sha,sse2,ssse3,sse4.1")]
unsafe fn compress_sha_extensions(state: &mut [u32; 8], blocks: &[[u8; BLOCK_BYTES]]) {
    use std::arch::x86_64::*;
    let mask = _mm_set_epi64x(0x0c0d_0e0f_0809_0a0b, 0x0405_0607_0001_0203);
    let (dcba, efgh) = unsafe {
        (
            _mm_loadu_si128(state.as_ptr() as *const __m128i),
            _mm_loadu_si128(state.as_ptr().add(4) as *const __m128i),
        )
    };
    let cdab = _mm_shuffle_epi32(dcba, 0xb1);
    let efgh = _mm_shuffle_epi32(efgh, 0x1b);
    let mut abef = _mm_alignr_epi8(cdab, efgh, 8);
    let mut cdgh = _mm_blend_epi16(efgh, cdab, 0xf0);
    for block in blocks {
        let (abef_saved, cdgh_saved) = (abef, cdgh);
        let mut words = [_mm_setzero_si128(); 4];
        for group in 0..16 {
            let slot = group % 4;
            words[slot] = if group < 4 {
                let loaded = unsafe { _mm_loadu_si128(block.as_ptr().add(group * 16) as *const __m128i) };
                _mm_shuffle_epi8(loaded, mask)
            } else {
                let first = _mm_sha256msg1_epu32(words[slot], words[(slot + 1) % 4]);
                let shifted = _mm_alignr_epi8(words[(slot + 3) % 4], words[(slot + 2) % 4], 4);
                _mm_sha256msg2_epu32(_mm_add_epi32(first, shifted), words[(slot + 3) % 4])
            };
            let constants = unsafe { _mm_loadu_si128(ROUND_CONSTANTS.as_ptr().add(group * 4) as *const __m128i) };
            let sum = _mm_add_epi32(words[slot], constants);
            cdgh = _mm_sha256rnds2_epu32(cdgh, abef, sum);
            abef = _mm_sha256rnds2_epu32(abef, cdgh, _mm_shuffle_epi32(sum, 0x0e));
        }
        abef = _mm_add_epi32(abef, abef_saved);
        cdgh = _mm_add_epi32(cdgh, cdgh_saved);
    }
    let feba = _mm_shuffle_epi32(abef, 0x1b);
    let dchg = _mm_shuffle_epi32(cdgh, 0xb1);
    let dcba = _mm_blend_epi16(feba, dchg, 0xf0);
    let hgef = _mm_alignr_epi8(dchg, feba, 8);
    unsafe {
        _mm_storeu_si128(state.as_mut_ptr() as *mut __m128i, dcba);
        _mm_storeu_si128(state.as_mut_ptr().add(4) as *mut __m128i, hgef);
    }
}

fn compress(state: &mut [u32; 8], block: &[u8; BLOCK_BYTES]) {
    let mut schedule = [0u32; 64];
    for index in 0..16 {
        schedule[index] = u32::from_be_bytes(block[index * 4..index * 4 + 4].try_into().expect("four bytes"));
    }
    for index in 16..64 {
        let s0 = schedule[index - 15].rotate_right(7) ^ schedule[index - 15].rotate_right(18) ^ (schedule[index - 15] >> 3);
        let s1 = schedule[index - 2].rotate_right(17) ^ schedule[index - 2].rotate_right(19) ^ (schedule[index - 2] >> 10);
        schedule[index] = schedule[index - 16]
            .wrapping_add(s0)
            .wrapping_add(schedule[index - 7])
            .wrapping_add(s1);
    }
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    for index in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let choose = (e & f) ^ (!e & g);
        let temp1 = h
            .wrapping_add(s1)
            .wrapping_add(choose)
            .wrapping_add(ROUND_CONSTANTS[index])
            .wrapping_add(schedule[index]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let majority = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = s0.wrapping_add(majority);
        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
    }
    for (slot, value) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
        *slot = slot.wrapping_add(value);
    }
}
