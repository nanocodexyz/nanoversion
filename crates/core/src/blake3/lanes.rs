use super::{BLOCK_BYTES, CHUNK_BLOCKS, CHUNK_BYTES, CHUNK_END, CHUNK_START, IV, OUT_BYTES, PARENT, SCHEDULE};
#[cfg(target_arch = "x86_64")]
use std::sync::atomic::{AtomicU8, Ordering};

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

fn compress_one(cv: &mut [u32; 8], message: &[u32; 16], counter: u64, block_len: u32, flags: u32) {
    unsafe { compress::<u32>(cv, message, counter as u32, (counter >> 32) as u32, block_len, flags) }
}

fn words_of(block: &[u8; BLOCK_BYTES]) -> [u32; 16] {
    let mut words = [0u32; 16];
    for (word, quad) in words.iter_mut().zip(block.as_chunks::<4>().0) {
        *word = u32::from_le_bytes(*quad);
    }
    words
}

fn bytes_of(cv: &[u32; 8]) -> Cv {
    let mut out = [0u8; OUT_BYTES];
    for (quad, word) in out.as_chunks_mut::<4>().0.iter_mut().zip(cv) {
        *quad = word.to_le_bytes();
    }
    out
}

fn chunk_portable(input: &[u8], counter: u64, flags_last: u32) -> Cv {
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
            flags |= CHUNK_END | flags_last;
        }
        compress_one(&mut cv, &words_of(&block), counter, (end - start) as u32, flags);
    }
    bytes_of(&cv)
}

fn block_portable(block: &[u8; BLOCK_BYTES], counter: u64, flags: u32) -> Cv {
    let mut cv = IV;
    compress_one(&mut cv, &words_of(block), counter, BLOCK_BYTES as u32, flags);
    bytes_of(&cv)
}

#[cfg(target_arch = "x86_64")]
pub(super) mod level {
    use super::{AtomicU8, Ordering};

    pub const PORTABLE: u8 = 1;
    pub const SSE41: u8 = 2;
    pub const AVX2: u8 = 3;
    pub const AVX512: u8 = 4;

    static DETECTED: AtomicU8 = AtomicU8::new(0);
    #[cfg(test)]
    pub static FORCED: AtomicU8 = AtomicU8::new(u8::MAX);

    #[cold]
    fn detect() -> u8 {
        let sse41 = std::is_x86_feature_detected!("sse4.1") && std::is_x86_feature_detected!("ssse3");
        let avx2 = sse41 && std::is_x86_feature_detected!("avx2");
        let avx512 = avx2
            && std::is_x86_feature_detected!("avx512f")
            && std::is_x86_feature_detected!("avx512vl")
            && std::is_x86_feature_detected!("avx512bw");
        let level = if avx512 {
            AVX512
        } else if avx2 {
            AVX2
        } else if sse41 {
            SSE41
        } else {
            PORTABLE
        };
        DETECTED.store(level, Ordering::Relaxed);
        level
    }

    #[inline(always)]
    pub fn get() -> u8 {
        let mut level = DETECTED.load(Ordering::Relaxed);
        if level == 0 {
            level = detect();
        }
        #[cfg(test)]
        {
            level = level.min(FORCED.load(Ordering::Relaxed));
        }
        level
    }
}

/// Chaining value of one chunk of at most CHUNK_BYTES, with flags_last added to its final block.
#[cfg(target_arch = "x86_64")]
pub(super) fn chunk(input: &[u8], counter: u64, flags_last: u32) -> Cv {
    assert!(input.len() <= CHUNK_BYTES);
    let level = level::get();
    if level < level::SSE41 {
        return chunk_portable(input, counter, flags_last);
    }
    let leaf = row::Leaf {
        ptr: input.as_ptr(),
        len: input.len(),
        counter,
        start: CHUNK_START,
        end: CHUNK_END | flags_last,
    };
    let mut out = [[0u8; OUT_BYTES]; 1];
    unsafe { rows(&[leaf], out.as_mut_ptr(), level) };
    out[0]
}

#[cfg(not(target_arch = "x86_64"))]
pub(super) fn chunk(input: &[u8], counter: u64, flags_last: u32) -> Cv {
    chunk_portable(input, counter, flags_last)
}

/// Chaining value of one full block compressed from the IV, as for parent nodes.
#[cfg(target_arch = "x86_64")]
pub(super) fn block(input: &[u8; BLOCK_BYTES], counter: u64, flags: u32) -> Cv {
    let level = level::get();
    if level < level::SSE41 {
        return block_portable(input, counter, flags);
    }
    let leaf = row::Leaf {
        ptr: input.as_ptr(),
        len: BLOCK_BYTES,
        counter,
        start: 0,
        end: flags,
    };
    let mut out = [[0u8; OUT_BYTES]; 1];
    unsafe { rows(&[leaf], out.as_mut_ptr(), level) };
    out[0]
}

#[cfg(not(target_arch = "x86_64"))]
pub(super) fn block(input: &[u8; BLOCK_BYTES], counter: u64, flags: u32) -> Cv {
    block_portable(input, counter, flags)
}

/// Chaining values of every chunk of input, the last one possibly partial, none of them the root.
pub(super) fn chunk_cvs(input: &[u8], cvs: &mut [Cv]) {
    assert_eq!(cvs.len(), input.len().div_ceil(CHUNK_BYTES));
    let full = input.len() / CHUNK_BYTES;
    #[cfg(target_arch = "x86_64")]
    {
        let level = level::get();
        if level >= level::AVX512 {
            let mut done = 0;
            if full >= LANES_MAX {
                done = full / LANES_MAX * LANES_MAX;
                unsafe { x86::run_avx512(Job::Chunks(&input[..full * CHUNK_BYTES]), cvs.as_mut_ptr(), 0, done) };
            }
            while done < cvs.len() {
                let take = (cvs.len() - done).min(row::WIDTH_MAX);
                let leaves: [row::Leaf; row::WIDTH_MAX] = std::array::from_fn(|lane| {
                    let index = done + lane.min(take - 1);
                    let start = index * CHUNK_BYTES;
                    row::Leaf {
                        ptr: input[start..].as_ptr(),
                        len: (input.len() - start).min(CHUNK_BYTES),
                        counter: index as u64,
                        start: CHUNK_START,
                        end: CHUNK_END,
                    }
                });
                unsafe { row::leaves_avx512(&leaves[..take], cvs.as_mut_ptr().add(done)) };
                done += take;
            }
            return;
        }
    }
    chunks(&input[..full * CHUNK_BYTES], &mut cvs[..full]);
    if full < cvs.len() {
        cvs[full] = chunk(&input[full * CHUNK_BYTES..], full as u64, 0);
    }
}

/// Leaves through the row kernels: up to row::WIDTH_MAX at once with AVX-512, one at a time with SSE4.1.
#[cfg(target_arch = "x86_64")]
unsafe fn rows(leaves: &[row::Leaf], out: *mut Cv, level: u8) {
    unsafe {
        if level >= level::AVX512 {
            row::leaves_avx512(leaves, out);
        } else {
            for (index, leaf) in leaves.iter().enumerate() {
                row::leaves_sse41(std::slice::from_ref(leaf), out.add(index));
            }
        }
    }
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
            let mut h = [
                V::splat(IV[0]),
                V::splat(IV[1]),
                V::splat(IV[2]),
                V::splat(IV[3]),
                V::splat(IV[4]),
                V::splat(IV[5]),
                V::splat(IV[6]),
                V::splat(IV[7]),
            ];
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

fn blocks_of(len: usize) -> usize {
    len.div_ceil(BLOCK_BYTES).max(1)
}

#[inline(always)]
unsafe fn roots_lanes<V: Lanes>(inputs: &[&[u8]], order: &[u32], flags_last: u32, out: &mut [Cv]) {
    assert!(V::N <= LANES_MAX);
    assert!(!order.is_empty());
    let mut pads = [[0u8; BLOCK_BYTES]; LANES_MAX];
    let mut base = 0;
    while base < order.len() {
        let lanes = (order.len() - base).min(V::N);
        let item = |lane: usize| order[base + lane.min(lanes - 1)] as usize;
        let mut blocks = [0usize; LANES_MAX];
        let mut tail_bytes = [0u32; LANES_MAX];
        for lane in 0..V::N {
            let input = inputs[item(lane)];
            assert!(input.len() <= CHUNK_BYTES);
            blocks[lane] = blocks_of(input.len());
            let tail = &input[(blocks[lane] - 1) * BLOCK_BYTES..];
            pads[lane][..tail.len()].copy_from_slice(tail);
            pads[lane][tail.len()..].fill(0);
            tail_bytes[lane] = tail.len() as u32;
        }
        let blocks_max = blocks[..lanes].iter().copied().max().expect("one lane");
        unsafe {
            let zero = V::splat(0);
            let mut h = [
                V::splat(IV[0]),
                V::splat(IV[1]),
                V::splat(IV[2]),
                V::splat(IV[3]),
                V::splat(IV[4]),
                V::splat(IV[5]),
                V::splat(IV[6]),
                V::splat(IV[7]),
            ];
            for block in 0..blocks_max {
                let mut rows: Rows = [pads[0].as_ptr(); LANES_MAX];
                let mut lens = [0u32; LANES_MAX];
                let mut flags = [0u32; LANES_MAX];
                let mut ending = false;
                for lane in 0..V::N {
                    let start = if block == 0 { CHUNK_START } else { 0 };
                    if block + 1 < blocks[lane] {
                        rows[lane] = inputs[item(lane)].as_ptr().add(block * BLOCK_BYTES);
                        lens[lane] = BLOCK_BYTES as u32;
                        flags[lane] = start;
                    } else {
                        rows[lane] = pads[lane].as_ptr();
                        if block + 1 == blocks[lane] {
                            lens[lane] = tail_bytes[lane];
                            flags[lane] = start | CHUNK_END | flags_last;
                            ending |= lane < lanes;
                        }
                    }
                }
                let m = V::message(&rows);
                compress(&mut h, &m, zero, zero, V::load(&lens), V::load(&flags));
                if ending {
                    let mut stored = [[0u8; OUT_BYTES]; LANES_MAX];
                    V::store_cvs(&h, stored.as_mut_ptr(), lanes);
                    for lane in 0..lanes {
                        if blocks[lane] == block + 1 {
                            out[item(lane)] = stored[lane];
                        }
                    }
                }
            }
        }
        base += lanes;
    }
}

pub(super) fn roots(inputs: &[&[u8]], order: &mut [u32], flags_last: u32, out: &mut [Cv]) {
    assert_eq!(inputs.len(), out.len());
    order.sort_unstable_by_key(|&index| blocks_of(inputs[index as usize].len()));
    let mut done = 0;
    while done < order.len() {
        let take = roots_step(inputs, &order[done..], flags_last, out);
        assert!(take > 0);
        done += take;
    }
}

fn root_one(inputs: &[&[u8]], index: u32, flags_last: u32, out: &mut [Cv]) -> usize {
    out[index as usize] = chunk(inputs[index as usize], 0, flags_last);
    1
}

#[cfg(target_arch = "x86_64")]
fn roots_step(inputs: &[&[u8]], order: &[u32], flags_last: u32, out: &mut [Cv]) -> usize {
    let level = level::get();
    let rest = order.len();
    let take = |lanes: usize| rest.min(lanes);
    unsafe {
        if rest > 8 && level >= level::AVX512 {
            x86::roots_avx512(inputs, &order[..take(LANES_MAX)], flags_last, out);
            return take(LANES_MAX);
        }
        if rest > 4 && level >= level::AVX2 {
            x86::roots_avx2(inputs, &order[..take(8)], flags_last, out);
            return take(8);
        }
        if rest > 2 && level >= level::SSE41 {
            x86::roots_sse41(inputs, &order[..take(4)], flags_last, out);
            return take(4);
        }
    }
    root_one(inputs, order[0], flags_last, out)
}

#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
fn roots_step(inputs: &[&[u8]], order: &[u32], flags_last: u32, out: &mut [Cv]) -> usize {
    if order.len() > 2 {
        let take = order.len().min(4);
        unsafe { neon::roots_neon(inputs, &order[..take], flags_last, out) };
        return take;
    }
    root_one(inputs, order[0], flags_last, out)
}

#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
fn roots_step(inputs: &[&[u8]], order: &[u32], flags_last: u32, out: &mut [Cv]) -> usize {
    if order.len() > 2 {
        let take = order.len().min(4);
        unsafe { wasm::roots_simd128(inputs, &order[..take], flags_last, out) };
        return take;
    }
    root_one(inputs, order[0], flags_last, out)
}

#[cfg(not(any(
    target_arch = "x86_64",
    all(target_arch = "aarch64", target_endian = "little"),
    all(target_arch = "wasm32", target_feature = "simd128")
)))]
fn roots_step(inputs: &[&[u8]], order: &[u32], flags_last: u32, out: &mut [Cv]) -> usize {
    root_one(inputs, order[0], flags_last, out)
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
    let level = level::get();
    let mut done = 0;
    while done < count {
        let rest = count - done;
        let (lanes, backend): (usize, Backend) = if rest >= LANES_MAX && level >= level::AVX512 {
            (LANES_MAX, x86::run_avx512)
        } else if level >= level::AVX512 {
            (rest, run_rows)
        } else if rest > 4 && level >= level::AVX2 {
            (8, x86::run_avx2)
        } else if rest > 2 && level >= level::SSE41 {
            (4, x86::run_sse41)
        } else if level >= level::SSE41 {
            (rest, run_rows)
        } else {
            (1, run_portable)
        };
        let take = if rest >= lanes { rest / lanes * lanes } else { rest };
        unsafe { backend(job, cvs, done, take) };
        done += take;
    }
}

#[cfg(target_arch = "x86_64")]
unsafe fn run_rows(job: Job, cvs: *mut Cv, start: usize, count: usize) {
    let level = level::get();
    let mut item = start;
    while item < start + count {
        let take = (start + count - item).min(row::WIDTH_MAX);
        let leaves: [row::Leaf; row::WIDTH_MAX] = std::array::from_fn(|lane| {
            let index = item + lane.min(take - 1);
            match job {
                Job::Chunks(input) => row::Leaf {
                    ptr: input[index * CHUNK_BYTES..(index + 1) * CHUNK_BYTES].as_ptr(),
                    len: CHUNK_BYTES,
                    counter: index as u64,
                    start: CHUNK_START,
                    end: CHUNK_END,
                },
                Job::Parents => row::Leaf {
                    ptr: unsafe { cvs.add(2 * index) } as *const u8,
                    len: BLOCK_BYTES,
                    counter: 0,
                    start: 0,
                    end: PARENT,
                },
            }
        });
        unsafe { rows(&leaves[..take], cvs.add(item), level) };
        item += take;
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
    use super::{Cv, Job, Lanes, Rows, Words, roots_lanes, run};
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

    #[target_feature(enable = "sse2,ssse3,sse4.1")]
    pub(super) unsafe fn roots_sse41(inputs: &[&[u8]], order: &[u32], flags_last: u32, out: &mut [Cv]) {
        unsafe { roots_lanes::<Sse41>(inputs, order, flags_last, out) }
    }

    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn roots_avx2(inputs: &[&[u8]], order: &[u32], flags_last: u32, out: &mut [Cv]) {
        unsafe { roots_lanes::<Avx2>(inputs, order, flags_last, out) }
    }

    #[target_feature(enable = "avx512f")]
    pub(super) unsafe fn roots_avx512(inputs: &[&[u8]], order: &[u32], flags_last: u32, out: &mut [Cv]) {
        unsafe { roots_lanes::<Avx512>(inputs, order, flags_last, out) }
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

    /// One 32-byte load from each of eight rows, starting at row first, offset bytes in.
    #[inline(always)]
    unsafe fn load8(rows: &Rows, first: usize, offset: usize) -> [__m256i; 8] {
        let load = |lane: usize| unsafe { rows[first + lane].add(offset) as *const __m256i };
        unsafe {
            [
                _mm256_loadu_si256(load(0)),
                _mm256_loadu_si256(load(1)),
                _mm256_loadu_si256(load(2)),
                _mm256_loadu_si256(load(3)),
                _mm256_loadu_si256(load(4)),
                _mm256_loadu_si256(load(5)),
                _mm256_loadu_si256(load(6)),
                _mm256_loadu_si256(load(7)),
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
                    let load = |lane: usize| rows[lane].add(group * 16) as *const __m128i;
                    let loaded = [
                        _mm_loadu_si128(load(0)),
                        _mm_loadu_si128(load(1)),
                        _mm_loadu_si128(load(2)),
                        _mm_loadu_si128(load(3)),
                    ];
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
                    let loaded = load8(rows, 0, half * 32);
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
                let transposed = transpose8([h[0].0, h[1].0, h[2].0, h[3].0, h[4].0, h[5].0, h[6].0, h[7].0]);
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
                    let low = transpose8(load8(rows, 0, half * 32));
                    let high = transpose8(load8(rows, 8, half * 32));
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
                let low = transpose8([
                    _mm512_castsi512_si256(h[0].0),
                    _mm512_castsi512_si256(h[1].0),
                    _mm512_castsi512_si256(h[2].0),
                    _mm512_castsi512_si256(h[3].0),
                    _mm512_castsi512_si256(h[4].0),
                    _mm512_castsi512_si256(h[5].0),
                    _mm512_castsi512_si256(h[6].0),
                    _mm512_castsi512_si256(h[7].0),
                ]);
                let high = transpose8([
                    _mm512_extracti64x4_epi64::<1>(h[0].0),
                    _mm512_extracti64x4_epi64::<1>(h[1].0),
                    _mm512_extracti64x4_epi64::<1>(h[2].0),
                    _mm512_extracti64x4_epi64::<1>(h[3].0),
                    _mm512_extracti64x4_epi64::<1>(h[4].0),
                    _mm512_extracti64x4_epi64::<1>(h[5].0),
                    _mm512_extracti64x4_epi64::<1>(h[6].0),
                    _mm512_extracti64x4_epi64::<1>(h[7].0),
                ]);
                for lane in 0..lanes {
                    let vector = if lane < 8 { low[lane] } else { high[lane - 8] };
                    _mm256_storeu_si256(out.add(lane) as *mut __m256i, vector);
                }
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
pub(super) mod row {
    //! Row-wise compression: the 16 state words sit in four vectors of four words, so one message's rounds
    //! run as column and diagonal steps. A single message is latency bound, so wider vectors carry up to
    //! four independent messages (one per 128-bit lane) through the same instructions.
    use super::super::{BLOCK_BYTES, IV, SCHEDULE};
    use super::Cv;
    use std::arch::x86_64::*;

    pub(super) const WIDTH_MAX: usize = 4;

    /// The IV's two halves repeated in every 128-bit lane, little-endian like every chaining value here.
    static IV_ROWS: [[u32; 4 * WIDTH_MAX]; 2] = {
        let mut rows = [[0u32; 4 * WIDTH_MAX]; 2];
        let mut word = 0;
        while word < 4 * WIDTH_MAX {
            rows[0][word] = IV[word % 4];
            rows[1][word] = IV[4 + word % 4];
            word += 1;
        }
        rows
    };

    /// One compression chain: len bytes (at most one chunk, 0 for one empty block) at ptr, compressed
    /// from the IV with counter, start added to the first block's flags and end to the last block's.
    #[derive(Clone, Copy)]
    pub(super) struct Leaf {
        pub ptr: *const u8,
        pub len: usize,
        pub counter: u64,
        pub start: u32,
        pub end: u32,
    }

    pub(super) trait Wide: Copy {
        const W: usize;
        type Message: Copy;
        unsafe fn load(words: *const u32) -> Self;
        unsafe fn store(self, words: *mut u32);
        unsafe fn add(self, other: Self) -> Self;
        unsafe fn xor(self, other: Self) -> Self;
        unsafe fn rotate16(self) -> Self;
        unsafe fn rotate12(self) -> Self;
        unsafe fn rotate8(self) -> Self;
        unsafe fn rotate7(self) -> Self;
        unsafe fn diagonalize(rows: &mut [Self; 4]);
        unsafe fn undiagonalize(rows: &mut [Self; 4]);
        unsafe fn message(blocks: &[*const u8; WIDTH_MAX]) -> Self::Message;
        unsafe fn round_words<const R: usize>(message: &Self::Message) -> [Self; 4];

        /// Copies len < BLOCK_BYTES bytes into a zeroed pad.
        #[inline(always)]
        unsafe fn pad(source: *const u8, len: usize, pad: &mut [u8; BLOCK_BYTES]) {
            unsafe { std::ptr::copy_nonoverlapping(source, pad.as_mut_ptr(), len) }
        }
    }

    /// One masked load and one full-width store, so the block's later 64-byte load forwards from that store
    /// instead of stalling on a run of narrow memcpy stores.
    #[inline(always)]
    unsafe fn pad_masked(source: *const u8, len: usize, pad: &mut [u8; BLOCK_BYTES]) {
        unsafe {
            let bytes = _mm512_maskz_loadu_epi8((1u64 << len) - 1, source as *const i8);
            _mm512_storeu_si512(pad.as_mut_ptr() as *mut __m512i, bytes);
        }
    }

    #[derive(Clone, Copy)]
    pub(super) struct Sse41(__m128i);
    #[derive(Clone, Copy)]
    pub(super) struct Vl128(__m128i);
    #[derive(Clone, Copy)]
    pub(super) struct Vl256(__m256i);
    #[derive(Clone, Copy)]
    pub(super) struct Z512(__m512i);

    #[inline(always)]
    unsafe fn sse_rotate16(x: __m128i) -> __m128i {
        unsafe { _mm_shuffle_epi8(x, _mm_set_epi8(13, 12, 15, 14, 9, 8, 11, 10, 5, 4, 7, 6, 1, 0, 3, 2)) }
    }

    #[inline(always)]
    unsafe fn sse_rotate8(x: __m128i) -> __m128i {
        unsafe { _mm_shuffle_epi8(x, _mm_set_epi8(12, 15, 14, 13, 8, 11, 10, 9, 4, 7, 6, 5, 0, 3, 2, 1)) }
    }

    /// Each lane's message permuted for round R into [column x, column y, diagonal x, diagonal y].
    #[inline(always)]
    unsafe fn permuted<const R: usize>(message: __m512i) -> __m512i {
        const fn index<const R: usize>() -> [i32; 16] {
            let s = &SCHEDULE[R];
            let order = [0, 2, 4, 6, 1, 3, 5, 7, 8, 10, 12, 14, 9, 11, 13, 15];
            let mut out = [0i32; 16];
            let mut word = 0;
            while word < 16 {
                out[word] = s[order[word]] as i32;
                word += 1;
            }
            out
        }
        unsafe {
            _mm512_permutexvar_epi32(
                _mm512_loadu_si512(const { &index::<R>() } as *const [i32; 16] as *const __m512i),
                message,
            )
        }
    }

    impl Wide for Sse41 {
        const W: usize = 1;
        type Message = [u32; 16];
        #[inline(always)]
        unsafe fn load(words: *const u32) -> Self {
            unsafe { Sse41(_mm_loadu_si128(words as *const __m128i)) }
        }
        #[inline(always)]
        unsafe fn store(self, words: *mut u32) {
            unsafe { _mm_storeu_si128(words as *mut __m128i, self.0) }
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
            unsafe { Sse41(sse_rotate16(self.0)) }
        }
        #[inline(always)]
        unsafe fn rotate12(self) -> Self {
            unsafe { Sse41(_mm_or_si128(_mm_srli_epi32::<12>(self.0), _mm_slli_epi32::<20>(self.0))) }
        }
        #[inline(always)]
        unsafe fn rotate8(self) -> Self {
            unsafe { Sse41(sse_rotate8(self.0)) }
        }
        #[inline(always)]
        unsafe fn rotate7(self) -> Self {
            unsafe { Sse41(_mm_or_si128(_mm_srli_epi32::<7>(self.0), _mm_slli_epi32::<25>(self.0))) }
        }
        #[inline(always)]
        unsafe fn diagonalize(rows: &mut [Self; 4]) {
            unsafe {
                rows[1].0 = _mm_shuffle_epi32::<0x39>(rows[1].0);
                rows[2].0 = _mm_shuffle_epi32::<0x4e>(rows[2].0);
                rows[3].0 = _mm_shuffle_epi32::<0x93>(rows[3].0);
            }
        }
        #[inline(always)]
        unsafe fn undiagonalize(rows: &mut [Self; 4]) {
            unsafe {
                rows[1].0 = _mm_shuffle_epi32::<0x93>(rows[1].0);
                rows[2].0 = _mm_shuffle_epi32::<0x4e>(rows[2].0);
                rows[3].0 = _mm_shuffle_epi32::<0x39>(rows[3].0);
            }
        }
        #[inline(always)]
        unsafe fn message(blocks: &[*const u8; WIDTH_MAX]) -> [u32; 16] {
            let mut words = [0u32; 16];
            let block = unsafe { &*(blocks[0] as *const [u8; BLOCK_BYTES]) };
            for (word, quad) in words.iter_mut().zip(block.as_chunks::<4>().0) {
                *word = u32::from_le_bytes(*quad);
            }
            words
        }
        #[inline(always)]
        unsafe fn round_words<const R: usize>(m: &[u32; 16]) -> [Self; 4] {
            let s = &SCHEDULE[R];
            macro_rules! pick {
                ($a:expr, $b:expr, $c:expr, $d:expr) => {
                    unsafe {
                        Sse41(_mm_setr_epi32(
                            m[s[$a]] as i32,
                            m[s[$b]] as i32,
                            m[s[$c]] as i32,
                            m[s[$d]] as i32,
                        ))
                    }
                };
            }
            [pick!(0, 2, 4, 6), pick!(1, 3, 5, 7), pick!(8, 10, 12, 14), pick!(9, 11, 13, 15)]
        }
    }

    impl Wide for Vl128 {
        const W: usize = 1;
        type Message = __m512i;
        #[inline(always)]
        unsafe fn pad(source: *const u8, len: usize, pad: &mut [u8; BLOCK_BYTES]) {
            unsafe { pad_masked(source, len, pad) }
        }
        #[inline(always)]
        unsafe fn load(words: *const u32) -> Self {
            unsafe { Vl128(_mm_loadu_si128(words as *const __m128i)) }
        }
        #[inline(always)]
        unsafe fn store(self, words: *mut u32) {
            unsafe { _mm_storeu_si128(words as *mut __m128i, self.0) }
        }
        #[inline(always)]
        unsafe fn add(self, other: Self) -> Self {
            unsafe { Vl128(_mm_add_epi32(self.0, other.0)) }
        }
        #[inline(always)]
        unsafe fn xor(self, other: Self) -> Self {
            unsafe { Vl128(_mm_xor_si128(self.0, other.0)) }
        }
        #[inline(always)]
        unsafe fn rotate16(self) -> Self {
            unsafe { Vl128(_mm_ror_epi32::<16>(self.0)) }
        }
        #[inline(always)]
        unsafe fn rotate12(self) -> Self {
            unsafe { Vl128(_mm_ror_epi32::<12>(self.0)) }
        }
        #[inline(always)]
        unsafe fn rotate8(self) -> Self {
            unsafe { Vl128(_mm_ror_epi32::<8>(self.0)) }
        }
        #[inline(always)]
        unsafe fn rotate7(self) -> Self {
            unsafe { Vl128(_mm_ror_epi32::<7>(self.0)) }
        }
        #[inline(always)]
        unsafe fn diagonalize(rows: &mut [Self; 4]) {
            unsafe {
                rows[1].0 = _mm_shuffle_epi32::<0x39>(rows[1].0);
                rows[2].0 = _mm_shuffle_epi32::<0x4e>(rows[2].0);
                rows[3].0 = _mm_shuffle_epi32::<0x93>(rows[3].0);
            }
        }
        #[inline(always)]
        unsafe fn undiagonalize(rows: &mut [Self; 4]) {
            unsafe {
                rows[1].0 = _mm_shuffle_epi32::<0x93>(rows[1].0);
                rows[2].0 = _mm_shuffle_epi32::<0x4e>(rows[2].0);
                rows[3].0 = _mm_shuffle_epi32::<0x39>(rows[3].0);
            }
        }
        #[inline(always)]
        unsafe fn message(blocks: &[*const u8; WIDTH_MAX]) -> __m512i {
            unsafe { _mm512_loadu_si512(blocks[0] as *const __m512i) }
        }
        #[inline(always)]
        unsafe fn round_words<const R: usize>(message: &__m512i) -> [Self; 4] {
            unsafe {
                let words = permuted::<R>(*message);
                [
                    Vl128(_mm512_castsi512_si128(words)),
                    Vl128(_mm512_extracti32x4_epi32::<1>(words)),
                    Vl128(_mm512_extracti32x4_epi32::<2>(words)),
                    Vl128(_mm512_extracti32x4_epi32::<3>(words)),
                ]
            }
        }
    }

    impl Wide for Vl256 {
        const W: usize = 2;
        type Message = [__m512i; 2];
        #[inline(always)]
        unsafe fn pad(source: *const u8, len: usize, pad: &mut [u8; BLOCK_BYTES]) {
            unsafe { pad_masked(source, len, pad) }
        }
        #[inline(always)]
        unsafe fn load(words: *const u32) -> Self {
            unsafe { Vl256(_mm256_loadu_si256(words as *const __m256i)) }
        }
        #[inline(always)]
        unsafe fn store(self, words: *mut u32) {
            unsafe { _mm256_storeu_si256(words as *mut __m256i, self.0) }
        }
        #[inline(always)]
        unsafe fn add(self, other: Self) -> Self {
            unsafe { Vl256(_mm256_add_epi32(self.0, other.0)) }
        }
        #[inline(always)]
        unsafe fn xor(self, other: Self) -> Self {
            unsafe { Vl256(_mm256_xor_si256(self.0, other.0)) }
        }
        #[inline(always)]
        unsafe fn rotate16(self) -> Self {
            unsafe { Vl256(_mm256_ror_epi32::<16>(self.0)) }
        }
        #[inline(always)]
        unsafe fn rotate12(self) -> Self {
            unsafe { Vl256(_mm256_ror_epi32::<12>(self.0)) }
        }
        #[inline(always)]
        unsafe fn rotate8(self) -> Self {
            unsafe { Vl256(_mm256_ror_epi32::<8>(self.0)) }
        }
        #[inline(always)]
        unsafe fn rotate7(self) -> Self {
            unsafe { Vl256(_mm256_ror_epi32::<7>(self.0)) }
        }
        #[inline(always)]
        unsafe fn diagonalize(rows: &mut [Self; 4]) {
            unsafe {
                rows[1].0 = _mm256_shuffle_epi32::<0x39>(rows[1].0);
                rows[2].0 = _mm256_shuffle_epi32::<0x4e>(rows[2].0);
                rows[3].0 = _mm256_shuffle_epi32::<0x93>(rows[3].0);
            }
        }
        #[inline(always)]
        unsafe fn undiagonalize(rows: &mut [Self; 4]) {
            unsafe {
                rows[1].0 = _mm256_shuffle_epi32::<0x93>(rows[1].0);
                rows[2].0 = _mm256_shuffle_epi32::<0x4e>(rows[2].0);
                rows[3].0 = _mm256_shuffle_epi32::<0x39>(rows[3].0);
            }
        }
        #[inline(always)]
        unsafe fn message(blocks: &[*const u8; WIDTH_MAX]) -> [__m512i; 2] {
            unsafe {
                [
                    _mm512_loadu_si512(blocks[0] as *const __m512i),
                    _mm512_loadu_si512(blocks[1] as *const __m512i),
                ]
            }
        }
        #[inline(always)]
        unsafe fn round_words<const R: usize>(message: &[__m512i; 2]) -> [Self; 4] {
            unsafe {
                let a = permuted::<R>(message[0]);
                let b = permuted::<R>(message[1]);
                let columns = _mm512_shuffle_i32x4::<0b01_00_01_00>(a, b);
                let diagonals = _mm512_shuffle_i32x4::<0b11_10_11_10>(a, b);
                let columns = _mm512_shuffle_i32x4::<0b11_01_10_00>(columns, columns);
                let diagonals = _mm512_shuffle_i32x4::<0b11_01_10_00>(diagonals, diagonals);
                [
                    Vl256(_mm512_castsi512_si256(columns)),
                    Vl256(_mm512_extracti64x4_epi64::<1>(columns)),
                    Vl256(_mm512_castsi512_si256(diagonals)),
                    Vl256(_mm512_extracti64x4_epi64::<1>(diagonals)),
                ]
            }
        }
    }

    impl Wide for Z512 {
        const W: usize = 4;
        type Message = [__m512i; 4];
        #[inline(always)]
        unsafe fn pad(source: *const u8, len: usize, pad: &mut [u8; BLOCK_BYTES]) {
            unsafe { pad_masked(source, len, pad) }
        }
        #[inline(always)]
        unsafe fn load(words: *const u32) -> Self {
            unsafe { Z512(_mm512_loadu_si512(words as *const __m512i)) }
        }
        #[inline(always)]
        unsafe fn store(self, words: *mut u32) {
            unsafe { _mm512_storeu_si512(words as *mut __m512i, self.0) }
        }
        #[inline(always)]
        unsafe fn add(self, other: Self) -> Self {
            unsafe { Z512(_mm512_add_epi32(self.0, other.0)) }
        }
        #[inline(always)]
        unsafe fn xor(self, other: Self) -> Self {
            unsafe { Z512(_mm512_xor_si512(self.0, other.0)) }
        }
        #[inline(always)]
        unsafe fn rotate16(self) -> Self {
            unsafe { Z512(_mm512_ror_epi32::<16>(self.0)) }
        }
        #[inline(always)]
        unsafe fn rotate12(self) -> Self {
            unsafe { Z512(_mm512_ror_epi32::<12>(self.0)) }
        }
        #[inline(always)]
        unsafe fn rotate8(self) -> Self {
            unsafe { Z512(_mm512_ror_epi32::<8>(self.0)) }
        }
        #[inline(always)]
        unsafe fn rotate7(self) -> Self {
            unsafe { Z512(_mm512_ror_epi32::<7>(self.0)) }
        }
        #[inline(always)]
        unsafe fn diagonalize(rows: &mut [Self; 4]) {
            unsafe {
                rows[1].0 = _mm512_shuffle_epi32::<0x39>(rows[1].0);
                rows[2].0 = _mm512_shuffle_epi32::<0x4e>(rows[2].0);
                rows[3].0 = _mm512_shuffle_epi32::<0x93>(rows[3].0);
            }
        }
        #[inline(always)]
        unsafe fn undiagonalize(rows: &mut [Self; 4]) {
            unsafe {
                rows[1].0 = _mm512_shuffle_epi32::<0x93>(rows[1].0);
                rows[2].0 = _mm512_shuffle_epi32::<0x4e>(rows[2].0);
                rows[3].0 = _mm512_shuffle_epi32::<0x39>(rows[3].0);
            }
        }
        #[inline(always)]
        unsafe fn message(blocks: &[*const u8; WIDTH_MAX]) -> [__m512i; 4] {
            unsafe {
                [
                    _mm512_loadu_si512(blocks[0] as *const __m512i),
                    _mm512_loadu_si512(blocks[1] as *const __m512i),
                    _mm512_loadu_si512(blocks[2] as *const __m512i),
                    _mm512_loadu_si512(blocks[3] as *const __m512i),
                ]
            }
        }
        #[inline(always)]
        unsafe fn round_words<const R: usize>(message: &[__m512i; 4]) -> [Self; 4] {
            unsafe {
                let (a, b, c, d) = (
                    permuted::<R>(message[0]),
                    permuted::<R>(message[1]),
                    permuted::<R>(message[2]),
                    permuted::<R>(message[3]),
                );
                let columns_ab = _mm512_shuffle_i32x4::<0b01_00_01_00>(a, b);
                let diagonals_ab = _mm512_shuffle_i32x4::<0b11_10_11_10>(a, b);
                let columns_cd = _mm512_shuffle_i32x4::<0b01_00_01_00>(c, d);
                let diagonals_cd = _mm512_shuffle_i32x4::<0b11_10_11_10>(c, d);
                [
                    Z512(_mm512_shuffle_i32x4::<0b10_00_10_00>(columns_ab, columns_cd)),
                    Z512(_mm512_shuffle_i32x4::<0b11_01_11_01>(columns_ab, columns_cd)),
                    Z512(_mm512_shuffle_i32x4::<0b10_00_10_00>(diagonals_ab, diagonals_cd)),
                    Z512(_mm512_shuffle_i32x4::<0b11_01_11_01>(diagonals_ab, diagonals_cd)),
                ]
            }
        }
    }

    #[inline(always)]
    unsafe fn g<V: Wide>(rows: &mut [V; 4], x: V, y: V) {
        unsafe {
            let [mut a, mut b, mut c, mut d] = *rows;
            a = a.add(x).add(b);
            d = d.xor(a).rotate16();
            c = c.add(d);
            b = b.xor(c).rotate12();
            a = a.add(y).add(b);
            d = d.xor(a).rotate8();
            c = c.add(d);
            b = b.xor(c).rotate7();
            *rows = [a, b, c, d];
        }
    }

    #[inline(always)]
    unsafe fn round<V: Wide, const R: usize>(rows: &mut [V; 4], message: &V::Message) {
        unsafe {
            let [column_x, column_y, diagonal_x, diagonal_y] = V::round_words::<R>(message);
            g(rows, column_x, column_y);
            V::diagonalize(rows);
            g(rows, diagonal_x, diagonal_y);
            V::undiagonalize(rows);
        }
    }

    /// Runs every leaf's chain side by side, one leaf per 128-bit lane, and writes leaf i's chaining value to out[i].
    #[inline(always)]
    pub(super) unsafe fn leaves<V: Wide>(leaves: &[Leaf], out: *mut Cv) {
        assert!(!leaves.is_empty() && leaves.len() <= V::W);
        let lane = |index: usize| &leaves[index.min(leaves.len() - 1)];
        let blocks = |leaf: &Leaf| leaf.len.div_ceil(BLOCK_BYTES).max(1);
        let steps = leaves.iter().map(blocks).max().unwrap_or(1);
        let mut pads = [[0u8; BLOCK_BYTES]; WIDTH_MAX];
        for (index, pad) in pads.iter_mut().enumerate().take(V::W) {
            let leaf = lane(index);
            let tail = leaf.len - (blocks(leaf) - 1) * BLOCK_BYTES;
            if tail < BLOCK_BYTES {
                unsafe { V::pad(leaf.ptr.add(leaf.len - tail), tail, pad) };
            }
        }
        unsafe {
            let mut cv = [V::load(IV_ROWS[0].as_ptr()), V::load(IV_ROWS[1].as_ptr())];
            let iv_low = cv[0];
            for step in 0..steps {
                let mut message_blocks = [std::ptr::null(); WIDTH_MAX];
                let mut tail = [0u32; 4 * WIDTH_MAX];
                for index in 0..V::W {
                    let leaf = lane(index);
                    let count = blocks(leaf);
                    let block = step.min(count - 1);
                    let len = (leaf.len - block * BLOCK_BYTES).min(BLOCK_BYTES);
                    message_blocks[index] = if len == BLOCK_BYTES {
                        leaf.ptr.add(block * BLOCK_BYTES)
                    } else {
                        pads[index].as_ptr()
                    };
                    let mut flags = if block == 0 { leaf.start } else { 0 };
                    if block == count - 1 {
                        flags |= leaf.end;
                    }
                    tail[index * 4..index * 4 + 4].copy_from_slice(&[leaf.counter as u32, (leaf.counter >> 32) as u32, len as u32, flags]);
                }
                let message = V::message(&message_blocks);
                let mut rows = [cv[0], cv[1], iv_low, V::load(tail.as_ptr())];
                round::<V, 0>(&mut rows, &message);
                round::<V, 1>(&mut rows, &message);
                round::<V, 2>(&mut rows, &message);
                round::<V, 3>(&mut rows, &message);
                round::<V, 4>(&mut rows, &message);
                round::<V, 5>(&mut rows, &message);
                round::<V, 6>(&mut rows, &message);
                cv = [rows[0].xor(rows[2]), rows[1].xor(rows[3])];
                if leaves.iter().any(|leaf| blocks(leaf) == step + 1) {
                    let mut words = [[0u32; 4 * WIDTH_MAX]; 2];
                    cv[0].store(words[0].as_mut_ptr());
                    cv[1].store(words[1].as_mut_ptr());
                    for (index, leaf) in leaves.iter().enumerate() {
                        if blocks(leaf) == step + 1 {
                            let cv = out.add(index) as *mut u32;
                            std::ptr::copy_nonoverlapping(words[0].as_ptr().add(index * 4), cv, 4);
                            std::ptr::copy_nonoverlapping(words[1].as_ptr().add(index * 4), cv.add(4), 4);
                        }
                    }
                }
            }
        }
    }

    #[target_feature(enable = "sse2,ssse3,sse4.1")]
    pub(super) unsafe fn leaves_sse41(leaves: &[Leaf], out: *mut Cv) {
        unsafe { self::leaves::<Sse41>(leaves, out) }
    }

    /// Up to WIDTH_MAX leaves in the narrowest vectors that hold them.
    #[target_feature(enable = "avx512f,avx512vl,avx512bw")]
    pub(super) unsafe fn leaves_avx512(leaves: &[Leaf], out: *mut Cv) {
        unsafe {
            match leaves.len() {
                1 => self::leaves::<Vl128>(leaves, out),
                2 => self::leaves::<Vl256>(leaves, out),
                _ => self::leaves::<Z512>(leaves, out),
            }
        }
    }
}

#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
mod neon {
    use super::{Cv, Job, Lanes, Rows, Words, roots_lanes, run};
    use std::arch::aarch64::*;

    #[derive(Clone, Copy)]
    struct Neon(uint32x4_t);

    #[target_feature(enable = "neon")]
    pub(super) unsafe fn run_neon(job: Job, cvs: *mut Cv, start: usize, count: usize) {
        unsafe { run::<Neon>(job, cvs, start, count) }
    }

    #[target_feature(enable = "neon")]
    pub(super) unsafe fn roots_neon(inputs: &[&[u8]], order: &[u32], flags_last: u32, out: &mut [Cv]) {
        unsafe { roots_lanes::<Neon>(inputs, order, flags_last, out) }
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
    use super::{Cv, Job, Lanes, Rows, Words, roots_lanes, run};
    use std::arch::wasm32::*;

    #[derive(Clone, Copy)]
    struct Simd128(v128);

    pub(super) unsafe fn run_simd128(job: Job, cvs: *mut Cv, start: usize, count: usize) {
        unsafe { run::<Simd128>(job, cvs, start, count) }
    }

    pub(super) unsafe fn roots_simd128(inputs: &[&[u8]], order: &[u32], flags_last: u32, out: &mut [Cv]) {
        unsafe { roots_lanes::<Simd128>(inputs, order, flags_last, out) }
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
