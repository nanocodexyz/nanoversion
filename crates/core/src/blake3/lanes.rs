use super::{BLOCK_BYTES, CHUNK_BLOCKS, CHUNK_BYTES, CHUNK_END, CHUNK_START, IV, OUT_BYTES, PARENT, SCHEDULE};

const LANES_MAX: usize = 16;

type Words = [u32; LANES_MAX];
type Rows = [*const u8; LANES_MAX];
type Cv = [u8; OUT_BYTES];
#[cfg(target_arch = "x86_64")]
type Backend = unsafe fn(Job, *mut Cv, usize, usize);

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

    #[inline(always)]
    unsafe fn message(rows: &Rows) -> [Self; 16] {
        let mut words = [[0u32; LANES_MAX]; 16];
        for (lane, row) in rows.iter().enumerate().take(Self::N) {
            let block = unsafe { &*(*row as *const [u8; BLOCK_BYTES]) };
            for (word, quad) in block.as_chunks::<4>().0.iter().enumerate() {
                words[word][lane] = u32::from_le_bytes(*quad);
            }
        }
        words.map(|lane_words| unsafe { Self::load(&lane_words) })
    }

    #[inline(always)]
    unsafe fn store_cvs(h: &[Self; 8], out: *mut Cv, lanes: usize) {
        let mut stored = [[0u32; LANES_MAX]; 8];
        for (vector, words) in h.iter().zip(stored.iter_mut()) {
            unsafe { vector.store(words) };
        }
        for lane in 0..lanes {
            let cv = unsafe { &mut *out.add(lane) };
            for (quad, words) in cv.as_chunks_mut::<4>().0.iter_mut().zip(stored.iter()) {
                *quad = words[lane].to_le_bytes();
            }
        }
    }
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
unsafe fn run<V: Lanes>(job: Job, cvs: *mut Cv, start: usize, count: usize) {
    assert!(V::N <= LANES_MAX);
    let (blocks, stride, origin) = match job {
        Job::Chunks(input) => (CHUNK_BLOCKS, CHUNK_BYTES, input.as_ptr()),
        Job::Parents => (1, BLOCK_BYTES, cvs as *const u8),
    };
    let mut base = start;
    while base < start + count {
        let lanes = (start + count - base).min(V::N);
        let item = |lane: usize| base + lane.min(lanes - 1);
        let mut low = [0u32; LANES_MAX];
        let mut high = [0u32; LANES_MAX];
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
                let mut rows: Rows = [origin; LANES_MAX];
                for (lane, row) in rows.iter_mut().enumerate().take(V::N) {
                    *row = origin.add(item(lane) * stride + block * BLOCK_BYTES);
                }
                let m = V::message(&rows);
                let flags = match job {
                    Job::Chunks(_) => (if block == 0 { CHUNK_START } else { 0 }) | (if block == blocks - 1 { CHUNK_END } else { 0 }),
                    Job::Parents => PARENT,
                };
                compress(&mut h, &m, counter_low, counter_high, V::splat(BLOCK_BYTES as u32), V::splat(flags));
            }
            V::store_cvs(&h, cvs.add(base), lanes);
        }
        base += lanes;
    }
}

pub(super) fn chunks(input: &[u8], cvs: &mut [Cv]) {
    assert_eq!(input.len(), cvs.len() * CHUNK_BYTES);
    dispatch(Job::Chunks(input), cvs.as_mut_ptr(), cvs.len());
}

pub(super) fn parents(cvs: &mut [Cv], pairs: usize) {
    assert!(pairs * 2 <= cvs.len());
    dispatch(Job::Parents, cvs.as_mut_ptr(), pairs);
}

#[cfg(target_arch = "x86_64")]
fn dispatch(job: Job, cvs: *mut Cv, count: usize) {
    let mut done = 0;
    while done < count {
        let rest = count - done;
        let (lanes, backend): (usize, Backend) = if rest > LANES_MAX / 2 && std::is_x86_feature_detected!("avx512f") {
            (16, x86::run_avx512)
        } else if rest > 4 && std::is_x86_feature_detected!("avx2") {
            (8, x86::run_avx2)
        } else if rest > 2 && std::is_x86_feature_detected!("sse4.1") {
            (4, x86::run_sse41)
        } else {
            (1, run_portable)
        };
        let take = if rest >= lanes { rest / lanes * lanes } else { rest };
        unsafe { backend(job, cvs, done, take) };
        done += take;
    }
}

unsafe fn run_portable(job: Job, cvs: *mut Cv, start: usize, count: usize) {
    unsafe { run::<u32>(job, cvs, start, count) }
}

#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
fn dispatch(job: Job, cvs: *mut Cv, count: usize) {
    if count > 2 {
        unsafe { neon::run_neon(job, cvs, 0, count) };
        return;
    }
    unsafe { run_portable(job, cvs, 0, count) };
}

#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
fn dispatch(job: Job, cvs: *mut Cv, count: usize) {
    if count > 2 {
        unsafe { wasm::run_simd128(job, cvs, 0, count) };
        return;
    }
    unsafe { run_portable(job, cvs, 0, count) };
}

#[cfg(not(any(
    target_arch = "x86_64",
    all(target_arch = "aarch64", target_endian = "little"),
    all(target_arch = "wasm32", target_feature = "simd128")
)))]
fn dispatch(job: Job, cvs: *mut Cv, count: usize) {
    unsafe { run_portable(job, cvs, 0, count) };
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
    use super::{Cv, Job, Lanes, Rows, Words, run};
    use std::arch::x86_64::*;

    #[derive(Clone, Copy)]
    struct Sse41(__m128i);
    #[derive(Clone, Copy)]
    struct Avx2(__m256i);
    #[derive(Clone, Copy)]
    struct Avx512(__m512i);

    #[target_feature(enable = "sse2,ssse3,sse4.1")]
    pub(super) unsafe fn run_sse41(job: Job, cvs: *mut Cv, start: usize, count: usize) {
        unsafe { run::<Sse41>(job, cvs, start, count) }
    }

    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn run_avx2(job: Job, cvs: *mut Cv, start: usize, count: usize) {
        unsafe { run::<Avx2>(job, cvs, start, count) }
    }

    #[target_feature(enable = "avx512f")]
    pub(super) unsafe fn run_avx512(job: Job, cvs: *mut Cv, start: usize, count: usize) {
        unsafe { run::<Avx512>(job, cvs, start, count) }
    }

    #[inline(always)]
    unsafe fn transpose4([r0, r1, r2, r3]: [__m128i; 4]) -> [__m128i; 4] {
        unsafe {
            let low01 = _mm_unpacklo_epi32(r0, r1);
            let low23 = _mm_unpacklo_epi32(r2, r3);
            let high01 = _mm_unpackhi_epi32(r0, r1);
            let high23 = _mm_unpackhi_epi32(r2, r3);
            [
                _mm_unpacklo_epi64(low01, low23),
                _mm_unpackhi_epi64(low01, low23),
                _mm_unpacklo_epi64(high01, high23),
                _mm_unpackhi_epi64(high01, high23),
            ]
        }
    }

    #[inline(always)]
    unsafe fn transpose8(r: [__m256i; 8]) -> [__m256i; 8] {
        unsafe {
            let a0 = _mm256_unpacklo_epi32(r[0], r[1]);
            let a1 = _mm256_unpackhi_epi32(r[0], r[1]);
            let a2 = _mm256_unpacklo_epi32(r[2], r[3]);
            let a3 = _mm256_unpackhi_epi32(r[2], r[3]);
            let a4 = _mm256_unpacklo_epi32(r[4], r[5]);
            let a5 = _mm256_unpackhi_epi32(r[4], r[5]);
            let a6 = _mm256_unpacklo_epi32(r[6], r[7]);
            let a7 = _mm256_unpackhi_epi32(r[6], r[7]);
            let b0 = _mm256_unpacklo_epi64(a0, a2);
            let b1 = _mm256_unpackhi_epi64(a0, a2);
            let b2 = _mm256_unpacklo_epi64(a1, a3);
            let b3 = _mm256_unpackhi_epi64(a1, a3);
            let b4 = _mm256_unpacklo_epi64(a4, a6);
            let b5 = _mm256_unpackhi_epi64(a4, a6);
            let b6 = _mm256_unpacklo_epi64(a5, a7);
            let b7 = _mm256_unpackhi_epi64(a5, a7);
            [
                _mm256_permute2x128_si256::<0x20>(b0, b4),
                _mm256_permute2x128_si256::<0x20>(b1, b5),
                _mm256_permute2x128_si256::<0x20>(b2, b6),
                _mm256_permute2x128_si256::<0x20>(b3, b7),
                _mm256_permute2x128_si256::<0x31>(b0, b4),
                _mm256_permute2x128_si256::<0x31>(b1, b5),
                _mm256_permute2x128_si256::<0x31>(b2, b6),
                _mm256_permute2x128_si256::<0x31>(b3, b7),
            ]
        }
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
        #[inline(always)]
        unsafe fn message(rows: &Rows) -> [Self; 16] {
            unsafe {
                let mut out = [Sse41(_mm_setzero_si128()); 16];
                for group in 0..4 {
                    let loaded = [0, 1, 2, 3].map(|lane| _mm_loadu_si128(rows[lane].add(group * 16) as *const __m128i));
                    for (word, vector) in transpose4(loaded).into_iter().enumerate() {
                        out[group * 4 + word] = Sse41(vector);
                    }
                }
                out
            }
        }
        #[inline(always)]
        unsafe fn store_cvs(h: &[Self; 8], out: *mut Cv, lanes: usize) {
            unsafe {
                let low = transpose4([h[0].0, h[1].0, h[2].0, h[3].0]);
                let high = transpose4([h[4].0, h[5].0, h[6].0, h[7].0]);
                for lane in 0..lanes {
                    let cv = out.add(lane) as *mut __m128i;
                    _mm_storeu_si128(cv, low[lane]);
                    _mm_storeu_si128(cv.add(1), high[lane]);
                }
            }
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
        #[inline(always)]
        unsafe fn message(rows: &Rows) -> [Self; 16] {
            unsafe {
                let mut out = [Avx2(_mm256_setzero_si256()); 16];
                for half in 0..2 {
                    let loaded = [0, 1, 2, 3, 4, 5, 6, 7].map(|lane| _mm256_loadu_si256(rows[lane].add(half * 32) as *const __m256i));
                    for (word, vector) in transpose8(loaded).into_iter().enumerate() {
                        out[half * 8 + word] = Avx2(vector);
                    }
                }
                out
            }
        }
        #[inline(always)]
        unsafe fn store_cvs(h: &[Self; 8], out: *mut Cv, lanes: usize) {
            unsafe {
                let transposed = transpose8(h.map(|vector| vector.0));
                for (lane, vector) in transposed.iter().enumerate().take(lanes) {
                    _mm256_storeu_si256(out.add(lane) as *mut __m256i, *vector);
                }
            }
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
        #[inline(always)]
        unsafe fn message(rows: &Rows) -> [Self; 16] {
            unsafe {
                let mut out = [Avx512(_mm512_setzero_si512()); 16];
                for half in 0..2 {
                    let low =
                        transpose8([0, 1, 2, 3, 4, 5, 6, 7].map(|lane| _mm256_loadu_si256(rows[lane].add(half * 32) as *const __m256i)));
                    let high = transpose8(
                        [8, 9, 10, 11, 12, 13, 14, 15].map(|lane| _mm256_loadu_si256(rows[lane].add(half * 32) as *const __m256i)),
                    );
                    for word in 0..8 {
                        out[half * 8 + word] = Avx512(_mm512_inserti64x4::<1>(_mm512_castsi256_si512(low[word]), high[word]));
                    }
                }
                out
            }
        }
        #[inline(always)]
        unsafe fn store_cvs(h: &[Self; 8], out: *mut Cv, lanes: usize) {
            unsafe {
                let low = transpose8(h.map(|vector| _mm512_castsi512_si256(vector.0)));
                let high = transpose8(h.map(|vector| _mm512_extracti64x4_epi64::<1>(vector.0)));
                for lane in 0..lanes {
                    let vector = if lane < 8 { low[lane] } else { high[lane - 8] };
                    _mm256_storeu_si256(out.add(lane) as *mut __m256i, vector);
                }
            }
        }
    }
}

#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
mod neon {
    use super::{Cv, Job, Lanes, Rows, Words, run};
    use std::arch::aarch64::*;

    #[derive(Clone, Copy)]
    struct Neon(uint32x4_t);

    #[target_feature(enable = "neon")]
    pub(super) unsafe fn run_neon(job: Job, cvs: *mut Cv, start: usize, count: usize) {
        unsafe { run::<Neon>(job, cvs, start, count) }
    }

    #[inline(always)]
    unsafe fn transpose4([r0, r1, r2, r3]: [uint32x4_t; 4]) -> [uint32x4_t; 4] {
        unsafe {
            let low01 = vreinterpretq_u64_u32(vzip1q_u32(r0, r1));
            let low23 = vreinterpretq_u64_u32(vzip1q_u32(r2, r3));
            let high01 = vreinterpretq_u64_u32(vzip2q_u32(r0, r1));
            let high23 = vreinterpretq_u64_u32(vzip2q_u32(r2, r3));
            [
                vreinterpretq_u32_u64(vzip1q_u64(low01, low23)),
                vreinterpretq_u32_u64(vzip2q_u64(low01, low23)),
                vreinterpretq_u32_u64(vzip1q_u64(high01, high23)),
                vreinterpretq_u32_u64(vzip2q_u64(high01, high23)),
            ]
        }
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
        #[inline(always)]
        unsafe fn message(rows: &Rows) -> [Self; 16] {
            unsafe {
                let mut out = [Neon(vdupq_n_u32(0)); 16];
                for group in 0..4 {
                    let loaded = [0, 1, 2, 3].map(|lane| vld1q_u32(rows[lane].add(group * 16) as *const u32));
                    for (word, vector) in transpose4(loaded).into_iter().enumerate() {
                        out[group * 4 + word] = Neon(vector);
                    }
                }
                out
            }
        }
        #[inline(always)]
        unsafe fn store_cvs(h: &[Self; 8], out: *mut Cv, lanes: usize) {
            unsafe {
                let low = transpose4([h[0].0, h[1].0, h[2].0, h[3].0]);
                let high = transpose4([h[4].0, h[5].0, h[6].0, h[7].0]);
                for lane in 0..lanes {
                    let cv = out.add(lane) as *mut u32;
                    vst1q_u32(cv, low[lane]);
                    vst1q_u32(cv.add(4), high[lane]);
                }
            }
        }
    }
}

#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
mod wasm {
    use super::{Cv, Job, Lanes, Rows, Words, run};
    use std::arch::wasm32::*;

    #[derive(Clone, Copy)]
    struct Simd128(v128);

    pub(super) unsafe fn run_simd128(job: Job, cvs: *mut Cv, start: usize, count: usize) {
        unsafe { run::<Simd128>(job, cvs, start, count) }
    }

    #[inline(always)]
    fn transpose4([r0, r1, r2, r3]: [v128; 4]) -> [v128; 4] {
        let low01 = i32x4_shuffle::<0, 4, 1, 5>(r0, r1);
        let low23 = i32x4_shuffle::<0, 4, 1, 5>(r2, r3);
        let high01 = i32x4_shuffle::<2, 6, 3, 7>(r0, r1);
        let high23 = i32x4_shuffle::<2, 6, 3, 7>(r2, r3);
        [
            i64x2_shuffle::<0, 2>(low01, low23),
            i64x2_shuffle::<1, 3>(low01, low23),
            i64x2_shuffle::<0, 2>(high01, high23),
            i64x2_shuffle::<1, 3>(high01, high23),
        ]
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
        #[inline(always)]
        unsafe fn message(rows: &Rows) -> [Self; 16] {
            let mut out = [Simd128(u32x4_splat(0)); 16];
            for group in 0..4 {
                let loaded = [0, 1, 2, 3].map(|lane| unsafe { v128_load(rows[lane].add(group * 16) as *const v128) });
                for (word, vector) in transpose4(loaded).into_iter().enumerate() {
                    out[group * 4 + word] = Simd128(vector);
                }
            }
            out
        }
        #[inline(always)]
        unsafe fn store_cvs(h: &[Self; 8], out: *mut Cv, lanes: usize) {
            let low = transpose4([h[0].0, h[1].0, h[2].0, h[3].0]);
            let high = transpose4([h[4].0, h[5].0, h[6].0, h[7].0]);
            for lane in 0..lanes {
                unsafe {
                    let cv = out.add(lane) as *mut v128;
                    v128_store(cv, low[lane]);
                    v128_store(cv.add(1), high[lane]);
                }
            }
        }
    }
}
