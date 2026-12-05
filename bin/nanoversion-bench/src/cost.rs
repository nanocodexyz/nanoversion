use crate::Fallible;
use crate::api::{Api, Counting, Counts, Written};
use crate::measure;
use crate::plan::{Step, Synth};
use nanoversion_core::{Config, Hash, Repo};
use std::time::Instant;

pub const OP_STEP_FIRST: u64 = 1 << 40;
pub const PROGRESS_STEPS: u64 = 20_000;

pub struct CostRow {
    pub files: u64,
    pub depth: u64,
    pub build_seconds: f64,
    pub latencies_ms: Vec<f64>,
    pub counts: Counts,
    pub ops: u64,
}

impl CostRow {
    pub fn cells(&self) -> Vec<String> {
        let per = |value: u64| format!("{:.1}", value as f64 / self.ops as f64);
        vec![
            measure::count(self.files),
            measure::count(self.depth),
            format!("{:.1} s", self.build_seconds),
            measure::ms(measure::percentile(&self.latencies_ms, 0.5)),
            measure::ms(measure::percentile(&self.latencies_ms, 0.99)),
            per(self.counts.gets),
            per(self.counts.puts),
            measure::bytes(self.counts.bytes_got / self.ops),
            measure::bytes(self.counts.bytes_put / self.ops),
        ]
    }
}

pub const COLUMNS: [&str; 9] = [
    "files",
    "history depth",
    "build",
    "commit+land p50",
    "p99",
    "store gets/change",
    "puts/change",
    "bytes read/change",
    "bytes written/change",
];

fn land<A: Api>(api: &A, head: Option<Hash>, step: &Step) -> Fallible<Hash> {
    match api.write(head, step, true)? {
        Written::Landed { id, .. } => Ok(id),
        other => Err(format!("{}: {other:?}", step.message)),
    }
}

pub fn sweep(store: nanoversion_stores::AnyStore, seed: u64, files: u64, depths: &[u64], ops: u64) -> Fallible<Vec<CostRow>> {
    assert!(ops > 0);
    let repo = Repo::new(Counting::new(store), Config::standard());
    let mut synth = Synth::new(seed, files);
    let start = Instant::now();
    let mut head = None;
    for index in 0..synth.import_steps() {
        head = Some(land(&repo, head, &synth.import_step(index))?);
    }
    let mut depth: u64 = 0;
    let mut op_step = OP_STEP_FIRST;
    let mut targets = depths.to_vec();
    targets.sort_unstable();
    let mut out = Vec::new();
    for target in targets {
        while depth < target {
            head = Some(land(&repo, head, &synth.history_step(depth))?);
            depth += 1;
            if depth.is_multiple_of(PROGRESS_STEPS) {
                eprintln!(
                    "cost: {files} files, depth {depth}/{target} in {:.1} s",
                    start.elapsed().as_secs_f64()
                );
            }
        }
        let build_seconds = start.elapsed().as_secs_f64();
        let before = repo.store.counts();
        let mut latencies = Vec::with_capacity(ops as usize);
        for _ in 0..ops {
            let step = synth.history_step(op_step);
            op_step += 1;
            let begin = Instant::now();
            head = Some(land(&repo, head, &step)?);
            latencies.push(begin.elapsed().as_secs_f64() * 1000.0);
        }
        let counts = repo.store.counts().since(before);
        eprintln!("cost: {files} files at depth {target}: {:?}", counts);
        out.push(CostRow {
            files,
            depth: target,
            build_seconds,
            latencies_ms: measure::sorted(latencies),
            counts,
            ops,
        });
    }
    Ok(out)
}
