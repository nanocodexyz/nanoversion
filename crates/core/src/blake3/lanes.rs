use super::{BLOCK_BYTES, CHUNK_BLOCKS, CHUNK_BYTES, CHUNK_END, CHUNK_START, IV, PARENT, SCHEDULE};

const LANES_MAX: usize = 16;

type Words = [u32; LANES_MAX];

trait Lanes: Copy {
    const N: usize;
    unsafe fn splat(word: u32) -> Self;
    unsafe fn load(words: &Words) -> Self;
    unsafe fn store(self, words: &mut Words);
    unsafe fn add(self, other: Self) -> Self;
    unsafe fn xor(self, other: Self) -> Self;
    unsafe fn rotate16(self) -> Self;
    unsafe fn rotate12(self) -> Self;
    unsafe fn rotate8(self) -> Self;
    unsafe fn rotate7(self) -> Self;
}

#[derive(Clone, Copy)]
enum Job<'a> {
    Chunks(&'a [u8]),
    Parents,
}

#[inline(always)]
unsafe fn g<V: Lanes>(v: &mut [V; 16], [a, b, c, d]: [usize; 4], x: V, y: V) {
    unsafe {
        v[a] = v[a].add(v[b]).add(x);
        v[d] = v[d].xor(v[a]).rotate16();
        v[c] = v[c].add(v[d]);
        v[b] = v[b].xor(v[c]).rotate12();
        v[a] = v[a].add(v[b]).add(y);
        v[d] = v[d].xor(v[a]).rotate8();
        v[c] = v[c].add(v[d]);
        v[b] = v[b].xor(v[c]).rotate7();
    }
}

#[inline(always)]
unsafe fn round<V: Lanes, const R: usize>(v: &mut [V; 16], m: &[V; 16]) {
    let s = &SCHEDULE[R];
    unsafe {
        g(v, [0, 4, 8, 12], m[s[0]], m[s[1]]);
        g(v, [1, 5, 9, 13], m[s[2]], m[s[3]]);
        g(v, [2, 6, 10, 14], m[s[4]], m[s[5]]);
        g(v, [3, 7, 11, 15], m[s[6]], m[s[7]]);
        g(v, [0, 5, 10, 15], m[s[8]], m[s[9]]);
        g(v, [1, 6, 11, 12], m[s[10]], m[s[11]]);
        g(v, [2, 7, 8, 13], m[s[12]], m[s[13]]);
        g(v, [3, 4, 9, 14], m[s[14]], m[s[15]]);
    }
}

#[inline(always)]
unsafe fn compress<V: Lanes>(h: &mut [V; 8], m: &[V; 16], counter_low: V, counter_high: V, block_len: V, flags: V) {
    unsafe {
        let mut v = [
            h[0],
            h[1],
            h[2],
            h[3],
            h[4],
            h[5],
            h[6],
            h[7],
            V::splat(IV[0]),
            V::splat(IV[1]),
            V::splat(IV[2]),
            V::splat(IV[3]),
            counter_low,
            counter_high,
            block_len,
            flags,
        ];
        round::<V, 0>(&mut v, m);
        round::<V, 1>(&mut v, m);
        round::<V, 2>(&mut v, m);
        round::<V, 3>(&mut v, m);
        round::<V, 4>(&mut v, m);
        round::<V, 5>(&mut v, m);
        round::<V, 6>(&mut v, m);
        for (index, word) in h.iter_mut().enumerate() {
            *word = v[index].xor(v[index + 8]);
        }
    }
}

pub(super) fn compress_one(cv: &mut [u32; 8], message: &[u32; 16], counter: u64, block_len: u32, flags: u32) {
    unsafe { compress::<u32>(cv, message, counter as u32, (counter >> 32) as u32, block_len, flags) }
}

#[inline(always)]
unsafe fn run<V: Lanes>(job: Job, cvs: &mut [[u32; 8]], start: usize, count: usize) {
    assert!(V::N <= LANES_MAX);
    let mut base = start;
    while base < start + count {
        let lanes = (start + count - base).min(V::N);
        let item = |lane: usize| base + lane.min(lanes - 1);
        let (blocks, mut low, mut high) = (
            if let Job::Chunks(_) = job { CHUNK_BLOCKS } else { 1 },
            [0u32; LANES_MAX],
            [0u32; LANES_MAX],
        );
        if let Job::Chunks(_) = job {
            for lane in 0..V::N {
                low[lane] = item(lane) as u32;
                high[lane] = (item(lane) as u64 >> 32) as u32;
            }
        }
        unsafe {
            let (counter_low, counter_high) = (V::load(&low), V::load(&high));
            let mut h = [IV[0], IV[1], IV[2], IV[3], IV[4], IV[5], IV[6], IV[7]].map(|word| V::splat(word));
            for block in 0..blocks {
                let mut words = [[0u32; LANES_MAX]; 16];
                for lane in 0..V::N {
                    match job {
                        Job::Chunks(input) => {
                            let offset = item(lane) * CHUNK_BYTES + block * BLOCK_BYTES;
                            let quads = input[offset..offset + BLOCK_BYTES].as_chunks::<4>().0;
                            for (word, quad) in quads.iter().enumerate() {
                                words[word][lane] = u32::from_le_bytes(*quad);
                            }
                        }
                        Job::Parents => {
                            for word in 0..8 {
                                words[word][lane] = cvs[item(lane) * 2][word];
                                words[word + 8][lane] = cvs[item(lane) * 2 + 1][word];
                            }
                        }
                    }
                }
                let m = words.map(|lane_words| V::load(&lane_words));
                let flags = match job {
                    Job::Chunks(_) => (if block == 0 { CHUNK_START } else { 0 }) | (if block == blocks - 1 { CHUNK_END } else { 0 }),
                    Job::Parents => PARENT,
                };
                compress(&mut h, &m, counter_low, counter_high, V::splat(BLOCK_BYTES as u32), V::splat(flags));
            }
            let mut stored = [[0u32; LANES_MAX]; 8];
            for (vector, words) in h.iter().zip(stored.iter_mut()) {
                vector.store(words);
            }
            for lane in 0..lanes {
                for word in 0..8 {
                    cvs[base + lane][word] = stored[word][lane];
                }
            }
        }
        base += lanes;
    }
}

pub(super) fn chunks(input: &[u8], cvs: &mut [[u32; 8]]) {
    assert_eq!(input.len(), cvs.len() * CHUNK_BYTES);
    dispatch(Job::Chunks(input), cvs, cvs.len());
}

pub(super) fn parents(cvs: &mut [[u32; 8]], pairs: usize) {
    assert!(pairs * 2 <= cvs.len());
    dispatch(Job::Parents, cvs, pairs);
}

#[cfg(target_arch = "x86_64")]
fn dispatch(job: Job, cvs: &mut [[u32; 8]], count: usize) {
    let mut done = 0;
    if count >= 16 && std::is_x86_feature_detected!("avx512f") {
        let take = count / 16 * 16;
        unsafe { x86::run_avx512(job, cvs, 0, take) };
        done = take;
    }
    if count - done >= 8 && std::is_x86_feature_detected!("avx2") {
        let take = (count - done) / 8 * 8;
        unsafe { x86::run_avx2(job, cvs, done, take) };
        done += take;
    }
    if count - done >= 2 && std::is_x86_feature_detected!("sse4.1") {
        unsafe { x86::run_sse41(job, cvs, done, count - done) };
        done = count;
    }
    unsafe { run::<u32>(job, cvs, done, count - done) };
}

#[cfg(target_arch = "aarch64")]
fn dispatch(job: Job, cvs: &mut [[u32; 8]], count: usize) {
    if count >= 2 {
        unsafe { neon::run_neon(job, cvs, 0, count) };
        return;
    }
    unsafe { run::<u32>(job, cvs, 0, count) };
}

#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
fn dispatch(job: Job, cvs: &mut [[u32; 8]], count: usize) {
    if count >= 2 {
        unsafe { wasm::run_simd128(job, cvs, 0, count) };
        return;
    }
    unsafe { run::<u32>(job, cvs, 0, count) };
}

#[cfg(not(any(
    target_arch = "x86_64",
    target_arch = "aarch64",
    all(target_arch = "wasm32", target_feature = "simd128")
)))]
fn dispatch(job: Job, cvs: &mut [[u32; 8]], count: usize) {
    unsafe { run::<u32>(job, cvs, 0, count) };
}

impl Lanes for u32 {
    const N: usize = 1;
    #[inline(always)]
    unsafe fn splat(word: u32) -> Self {
        word
    }
    #[inline(always)]
    unsafe fn load(words: &Words) -> Self {
        words[0]
    }
    #[inline(always)]
    unsafe fn store(self, words: &mut Words) {
        words[0] = self;
    }
    #[inline(always)]
    unsafe fn add(self, other: Self) -> Self {
        self.wrapping_add(other)
    }
    #[inline(always)]
    unsafe fn xor(self, other: Self) -> Self {
        self ^ other
    }
    #[inline(always)]
    unsafe fn rotate16(self) -> Self {
        self.rotate_right(16)
    }
    #[inline(always)]
    unsafe fn rotate12(self) -> Self {
        self.rotate_right(12)
    }
    #[inline(always)]
    unsafe fn rotate8(self) -> Self {
        self.rotate_right(8)
    }
    #[inline(always)]
    unsafe fn rotate7(self) -> Self {
        self.rotate_right(7)
    }
}

#[cfg(target_arch = "x86_64")]
mod x86 {
    use super::{Job, Lanes, Words, run};
    use std::arch::x86_64::*;

    #[derive(Clone, Copy)]
    struct Sse41(__m128i);
    #[derive(Clone, Copy)]
    struct Avx2(__m256i);
    #[derive(Clone, Copy)]
    struct Avx512(__m512i);

    #[target_feature(enable = "sse2,ssse3,sse4.1")]
    pub(super) unsafe fn run_sse41(job: Job, cvs: &mut [[u32; 8]], start: usize, count: usize) {
        unsafe { run::<Sse41>(job, cvs, start, count) }
    }

    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn run_avx2(job: Job, cvs: &mut [[u32; 8]], start: usize, count: usize) {
        unsafe { run::<Avx2>(job, cvs, start, count) }
    }

    #[target_feature(enable = "avx512f")]
    pub(super) unsafe fn run_avx512(job: Job, cvs: &mut [[u32; 8]], start: usize, count: usize) {
        unsafe { run::<Avx512>(job, cvs, start, count) }
    }

    impl Lanes for Sse41 {
        const N: usize = 4;
        #[inline(always)]
        unsafe fn splat(word: u32) -> Self {
            unsafe { Sse41(_mm_set1_epi32(word as i32)) }
        }
        #[inline(always)]
        unsafe fn load(words: &Words) -> Self {
            unsafe { Sse41(_mm_loadu_si128(words.as_ptr() as *const __m128i)) }
        }
        #[inline(always)]
        unsafe fn store(self, words: &mut Words) {
            unsafe { _mm_storeu_si128(words.as_mut_ptr() as *mut __m128i, self.0) }
        }
        #[inline(always)]
        unsafe fn add(self, other: Self) -> Self {
            unsafe { Sse41(_mm_add_epi32(self.0, other.0)) }
        }
        #[inline(always)]
        unsafe fn xor(self, other: Self) -> Self {
            unsafe { Sse41(_mm_xor_si128(self.0, other.0)) }
        }
        #[inline(always)]
        unsafe fn rotate16(self) -> Self {
            unsafe {
                Sse41(_mm_shuffle_epi8(
                    self.0,
                    _mm_set_epi8(13, 12, 15, 14, 9, 8, 11, 10, 5, 4, 7, 6, 1, 0, 3, 2),
                ))
            }
        }
        #[inline(always)]
        unsafe fn rotate12(self) -> Self {
            unsafe { Sse41(_mm_or_si128(_mm_srli_epi32::<12>(self.0), _mm_slli_epi32::<20>(self.0))) }
        }
        #[inline(always)]
        unsafe fn rotate8(self) -> Self {
            unsafe {
                Sse41(_mm_shuffle_epi8(
                    self.0,
                    _mm_set_epi8(12, 15, 14, 13, 8, 11, 10, 9, 4, 7, 6, 5, 0, 3, 2, 1),
                ))
            }
        }
        #[inline(always)]
        unsafe fn rotate7(self) -> Self {
            unsafe { Sse41(_mm_or_si128(_mm_srli_epi32::<7>(self.0), _mm_slli_epi32::<25>(self.0))) }
        }
    }

    impl Lanes for Avx2 {
        const N: usize = 8;
        #[inline(always)]
        unsafe fn splat(word: u32) -> Self {
            unsafe { Avx2(_mm256_set1_epi32(word as i32)) }
        }
        #[inline(always)]
        unsafe fn load(words: &Words) -> Self {
            unsafe { Avx2(_mm256_loadu_si256(words.as_ptr() as *const __m256i)) }
        }
        #[inline(always)]
        unsafe fn store(self, words: &mut Words) {
            unsafe { _mm256_storeu_si256(words.as_mut_ptr() as *mut __m256i, self.0) }
        }
        #[inline(always)]
        unsafe fn add(self, other: Self) -> Self {
            unsafe { Avx2(_mm256_add_epi32(self.0, other.0)) }
        }
        #[inline(always)]
        unsafe fn xor(self, other: Self) -> Self {
            unsafe { Avx2(_mm256_xor_si256(self.0, other.0)) }
        }
        #[inline(always)]
        unsafe fn rotate16(self) -> Self {
            unsafe {
                Avx2(_mm256_shuffle_epi8(
                    self.0,
                    _mm256_set_epi8(
                        13, 12, 15, 14, 9, 8, 11, 10, 5, 4, 7, 6, 1, 0, 3, 2, 13, 12, 15, 14, 9, 8, 11, 10, 5, 4, 7, 6, 1, 0, 3, 2,
                    ),
                ))
            }
        }
        #[inline(always)]
        unsafe fn rotate12(self) -> Self {
            unsafe { Avx2(_mm256_or_si256(_mm256_srli_epi32::<12>(self.0), _mm256_slli_epi32::<20>(self.0))) }
        }
        #[inline(always)]
        unsafe fn rotate8(self) -> Self {
            unsafe {
                Avx2(_mm256_shuffle_epi8(
                    self.0,
                    _mm256_set_epi8(
                        12, 15, 14, 13, 8, 11, 10, 9, 4, 7, 6, 5, 0, 3, 2, 1, 12, 15, 14, 13, 8, 11, 10, 9, 4, 7, 6, 5, 0, 3, 2, 1,
                    ),
                ))
            }
        }
        #[inline(always)]
        unsafe fn rotate7(self) -> Self {
            unsafe { Avx2(_mm256_or_si256(_mm256_srli_epi32::<7>(self.0), _mm256_slli_epi32::<25>(self.0))) }
        }
    }

    impl Lanes for Avx512 {
        const N: usize = 16;
        #[inline(always)]
        unsafe fn splat(word: u32) -> Self {
            unsafe { Avx512(_mm512_set1_epi32(word as i32)) }
        }
        #[inline(always)]
        unsafe fn load(words: &Words) -> Self {
            unsafe { Avx512(_mm512_loadu_si512(words.as_ptr() as *const __m512i)) }
        }
        #[inline(always)]
        unsafe fn store(self, words: &mut Words) {
            unsafe { _mm512_storeu_si512(words.as_mut_ptr() as *mut __m512i, self.0) }
        }
        #[inline(always)]
        unsafe fn add(self, other: Self) -> Self {
            unsafe { Avx512(_mm512_add_epi32(self.0, other.0)) }
        }
        #[inline(always)]
        unsafe fn xor(self, other: Self) -> Self {
            unsafe { Avx512(_mm512_xor_si512(self.0, other.0)) }
        }
        #[inline(always)]
        unsafe fn rotate16(self) -> Self {
            unsafe { Avx512(_mm512_ror_epi32::<16>(self.0)) }
        }
        #[inline(always)]
        unsafe fn rotate12(self) -> Self {
            unsafe { Avx512(_mm512_ror_epi32::<12>(self.0)) }
        }
        #[inline(always)]
        unsafe fn rotate8(self) -> Self {
            unsafe { Avx512(_mm512_ror_epi32::<8>(self.0)) }
        }
        #[inline(always)]
        unsafe fn rotate7(self) -> Self {
            unsafe { Avx512(_mm512_ror_epi32::<7>(self.0)) }
        }
    }
}

#[cfg(target_arch = "aarch64")]
mod neon {
    use super::{Job, Lanes, Words, run};
    use std::arch::aarch64::*;

    #[derive(Clone, Copy)]
    struct Neon(uint32x4_t);

    #[target_feature(enable = "neon")]
    pub(super) unsafe fn run_neon(job: Job, cvs: &mut [[u32; 8]], start: usize, count: usize) {
        unsafe { run::<Neon>(job, cvs, start, count) }
    }

    impl Lanes for Neon {
        const N: usize = 4;
        #[inline(always)]
        unsafe fn splat(word: u32) -> Self {
            unsafe { Neon(vdupq_n_u32(word)) }
        }
        #[inline(always)]
        unsafe fn load(words: &Words) -> Self {
            unsafe { Neon(vld1q_u32(words.as_ptr())) }
        }
        #[inline(always)]
        unsafe fn store(self, words: &mut Words) {
            unsafe { vst1q_u32(words.as_mut_ptr(), self.0) }
        }
        #[inline(always)]
        unsafe fn add(self, other: Self) -> Self {
            unsafe { Neon(vaddq_u32(self.0, other.0)) }
        }
        #[inline(always)]
        unsafe fn xor(self, other: Self) -> Self {
            unsafe { Neon(veorq_u32(self.0, other.0)) }
        }
        #[inline(always)]
        unsafe fn rotate16(self) -> Self {
            unsafe { Neon(vreinterpretq_u32_u16(vrev32q_u16(vreinterpretq_u16_u32(self.0)))) }
        }
        #[inline(always)]
        unsafe fn rotate12(self) -> Self {
            unsafe { Neon(vsriq_n_u32::<12>(vshlq_n_u32::<20>(self.0), self.0)) }
        }
        #[inline(always)]
        unsafe fn rotate8(self) -> Self {
            unsafe { Neon(vsriq_n_u32::<8>(vshlq_n_u32::<24>(self.0), self.0)) }
        }
        #[inline(always)]
        unsafe fn rotate7(self) -> Self {
            unsafe { Neon(vsriq_n_u32::<7>(vshlq_n_u32::<25>(self.0), self.0)) }
        }
    }
}

#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
mod wasm {
    use super::{Job, Lanes, Words, run};
    use std::arch::wasm32::*;

    #[derive(Clone, Copy)]
    struct Simd128(v128);

    pub(super) unsafe fn run_simd128(job: Job, cvs: &mut [[u32; 8]], start: usize, count: usize) {
        unsafe { run::<Simd128>(job, cvs, start, count) }
    }

    impl Lanes for Simd128 {
        const N: usize = 4;
        #[inline(always)]
        unsafe fn splat(word: u32) -> Self {
            Simd128(u32x4_splat(word))
        }
        #[inline(always)]
        unsafe fn load(words: &Words) -> Self {
            unsafe { Simd128(v128_load(words.as_ptr() as *const v128)) }
        }
        #[inline(always)]
        unsafe fn store(self, words: &mut Words) {
            unsafe { v128_store(words.as_mut_ptr() as *mut v128, self.0) }
        }
        #[inline(always)]
        unsafe fn add(self, other: Self) -> Self {
            Simd128(u32x4_add(self.0, other.0))
        }
        #[inline(always)]
        unsafe fn xor(self, other: Self) -> Self {
            Simd128(v128_xor(self.0, other.0))
        }
        #[inline(always)]
        unsafe fn rotate16(self) -> Self {
            Simd128(i8x16_shuffle::<2, 3, 0, 1, 6, 7, 4, 5, 10, 11, 8, 9, 14, 15, 12, 13>(
                self.0, self.0,
            ))
        }
        #[inline(always)]
        unsafe fn rotate12(self) -> Self {
            Simd128(v128_or(u32x4_shr(self.0, 12), u32x4_shl(self.0, 20)))
        }
        #[inline(always)]
        unsafe fn rotate8(self) -> Self {
            Simd128(i8x16_shuffle::<1, 2, 3, 0, 5, 6, 7, 4, 9, 10, 11, 8, 13, 14, 15, 12>(
                self.0, self.0,
            ))
        }
        #[inline(always)]
        unsafe fn rotate7(self) -> Self {
            Simd128(v128_or(u32x4_shr(self.0, 7), u32x4_shl(self.0, 25)))
        }
    }
}
