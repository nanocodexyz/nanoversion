use crate::report::Table;
use nanoversion_core::Hash;
use nanoversion_core::sha256::Sha256;
use std::hint::black_box;
use std::time::Instant;

pub const SIZES_BYTES: [usize; 10] = [
    64,
    1 << 10,
    2 << 10,
    3 << 10,
    4 << 10,
    16 << 10,
    64 << 10,
    1 << 20,
    16 << 20,
    64 << 20,
];
const TRIAL_BYTES: usize = 32 << 20;
const TRIALS: u32 = 15;

fn best_rate(input: &[u8], digest: impl Fn(&[u8]) -> u8) -> f64 {
    assert!(!input.is_empty());
    let iterations = (TRIAL_BYTES / input.len()).max(1);
    let mut best_seconds = f64::MAX;
    for _ in 0..TRIALS {
        let started = Instant::now();
        for _ in 0..iterations {
            black_box(digest(black_box(input)));
        }
        best_seconds = best_seconds.min(started.elapsed().as_secs_f64());
    }
    (input.len() * iterations) as f64 / best_seconds
}

fn rate(bytes_per_second: f64) -> String {
    format!("{:.2} GB/s", bytes_per_second / 1e9)
}

pub fn run(seed: u64) -> Table {
    let mut table = Table::new(
        "Content hash throughput",
        &["object size", "object ids (BLAKE3)", "SHA-256", "BLAKE3 / SHA-256"],
    );
    let mut state = seed | 1;
    let input: Vec<u8> = (0..SIZES_BYTES[SIZES_BYTES.len() - 1])
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state as u8
        })
        .collect();
    for size in SIZES_BYTES {
        let object = &input[..size];
        let ids = best_rate(object, |bytes| Hash::of(bytes).0[0]);
        let sha = best_rate(object, |bytes| Sha256::digest(bytes)[0]);
        table.row(vec![
            crate::measure::bytes(size as u64),
            rate(ids),
            rate(sha),
            format!("{:.1}x", ids / sha),
        ]);
    }
    table.note(format!(
        "One thread, best of {TRIALS} trials of at least {} MiB per cell. Object ids take the SIMD path detected at run time (AVX-512, AVX2 or SSE4.1 on x86_64, NEON on aarch64); SHA-256 uses the x86 SHA extensions when the CPU has them.",
        TRIAL_BYTES >> 20
    ));
    table
}
