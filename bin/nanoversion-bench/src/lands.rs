use crate::Fallible;
use crate::api::{Api, Written};
use crate::measure::{self, percentile};
use crate::plan::{RESERVED_FILES, Rng, Step, TIME_BASE_MS, mix, path, rewrite_line};
use nanoversion_core::Hash;
use std::collections::BTreeSet;
use std::time::{Duration, Instant};

pub const AGENT_FILES_MAX: u64 = 3;
pub const SCION_LANDS_PER_DAY: f64 = 30_000.0;
pub const SECONDS_PER_DAY: f64 = 86_400.0;

#[derive(Default)]
struct Agent {
    latencies_ms: Vec<f64>,
    conflicts: u64,
    contended: u64,
    retries: u64,
    rebased: u64,
    refused: u64,
}

pub const BACKOFF_MS_MIN: u64 = 10;
pub const BACKOFF_MS_MAX: u64 = 1_000;

pub fn transient(error: &str) -> bool {
    ["status 503", "status 429", "Unavailable", "Timeout", "connect"]
        .iter()
        .any(|needle| error.contains(needle))
}

pub fn backoff(failures: u32) {
    let ms = (BACKOFF_MS_MIN << failures.min(7)).min(BACKOFF_MS_MAX);
    std::thread::sleep(Duration::from_millis(ms));
}

pub struct LandRun {
    pub threads: u64,
    pub seconds: f64,
    pub lands: u64,
    pub latencies_ms: Vec<f64>,
    pub conflicts: u64,
    pub contended: u64,
    pub retries: u64,
    pub rebased: u64,
    pub refused: u64,
    pub cpu_ms: u64,
}

impl LandRun {
    pub fn per_second(&self) -> f64 {
        self.lands as f64 / self.seconds
    }

    pub fn cells(&self, transport: &str, rss_kb: u64) -> Vec<String> {
        let per_day = self.per_second() * SECONDS_PER_DAY;
        let cpu_per_thousand = if self.lands == 0 {
            "n/a".to_string()
        } else {
            measure::ms(self.cpu_ms as f64 * 1000.0 / self.lands as f64)
        };
        vec![
            transport.to_string(),
            self.threads.to_string(),
            measure::count(self.lands),
            format!("{:.0}", self.per_second()),
            measure::ms(percentile(&self.latencies_ms, 0.5)),
            measure::ms(percentile(&self.latencies_ms, 0.99)),
            self.conflicts.to_string(),
            self.contended.to_string(),
            measure::count(self.retries),
            measure::count(per_day as u64),
            measure::ratio(per_day, SCION_LANDS_PER_DAY),
            cpu_per_thousand,
            measure::bytes(rss_kb * 1024),
        ]
    }
}

pub const COLUMNS: [&str; 13] = [
    "transport",
    "agents",
    "lands",
    "lands/s",
    "land p50",
    "land p99",
    "conflicts",
    "contended",
    "CAS retries",
    "lands/day",
    "vs Scion 30k/day",
    "CPU per 1k lands",
    "RSS",
];

pub struct LandPlan {
    pub seed: u64,
    pub files: u64,
    pub threads: u64,
    pub run: u64,
    pub duration: Duration,
}

fn agent_loop<A: Api>(api: A, plan: &LandPlan, agent: u64, start: Instant) -> Fallible<Agent> {
    let (seed, run) = (plan.seed, plan.run);
    let mut rng = Rng::new(mix(seed ^ 0xA6E7, agent | (run << 32)));
    let mut out = Agent::default();
    let mut failures: u32 = 0;
    let mut base = loop {
        match api.head() {
            Ok(head) => break head.ok_or("main has no changeset")?,
            Err(error) if transient(&error) => {
                out.refused += 1;
                if start.elapsed() >= plan.duration {
                    return Ok(out);
                }
                failures += 1;
                backoff(failures);
            }
            Err(error) => return Err(format!("agent {agent}: {error}")),
        }
    };
    let mut change: u64 = 0;
    while start.elapsed() < plan.duration {
        match agent_step(&api, plan, agent, &mut rng, &mut base, change, &mut out) {
            Ok(()) => failures = 0,
            Err(error) if transient(&error) => {
                out.refused += 1;
                failures += 1;
                backoff(failures);
            }
            Err(error) => return Err(format!("agent {agent}: {error}")),
        }
        change += 1;
    }
    Ok(out)
}

fn agent_step<A: Api>(api: &A, plan: &LandPlan, agent: u64, rng: &mut Rng, base: &mut Hash, change: u64, out: &mut Agent) -> Fallible<()> {
    let (seed, files, run) = (plan.seed, plan.files, plan.run);
    let next_base = api.head()?.ok_or("main has no changeset")?;
    let count = 1 + rng.below(AGENT_FILES_MAX);
    let mut chosen = BTreeSet::new();
    while (chosen.len() as u64) < count {
        chosen.insert(RESERVED_FILES + rng.below(files - RESERVED_FILES));
    }
    let mut edits = Vec::with_capacity(chosen.len());
    for file in chosen {
        let file_path = path(seed, file);
        let old = api.read(base, &file_path)?;
        edits.push((
            file_path,
            rewrite_line(&old, rng.next_u64(), &format!("// run {run} agent {agent} change {change}")),
        ));
    }
    edits.sort();
    let step = Step {
        message: format!("run {run} agent {agent} change {change}"),
        time_ms: TIME_BASE_MS + 2_000_000_000 + change,
        files: edits,
    };
    let begin = Instant::now();
    match api.write(Some(*base), &step, true)? {
        Written::Landed { attempts, rebased, .. } => {
            out.latencies_ms.push(begin.elapsed().as_secs_f64() * 1000.0);
            out.retries += u64::from(attempts.saturating_sub(1));
            out.rebased += u64::from(rebased);
        }
        Written::Conflict => out.conflicts += 1,
        Written::Contended => out.contended += 1,
        Written::Committed(id) => return Err(format!("land returned a bare commit {id}")),
    }
    *base = next_base;
    Ok(())
}

pub fn land_random(api: &dyn Api, rng: &mut Rng, seed: u64, files: u64, label: &str) -> Fallible<Written> {
    let head = api.head()?.ok_or("main has no changeset")?;
    let file = RESERVED_FILES + rng.below(files - RESERVED_FILES);
    let file_path = path(seed, file);
    let old = api.read(&head, &file_path)?;
    let tag = rng.next_u64();
    let step = Step {
        message: format!("{label} {tag}"),
        time_ms: TIME_BASE_MS + 3_000_000_000 + (tag >> 20),
        files: vec![(file_path, rewrite_line(&old, tag, &format!("// {label} {tag}")))],
    };
    api.write(Some(head), &step, true)
}

pub fn run<A: Api + Send, F: Fn() -> Fallible<A> + Sync>(connect: &F, plan: &LandPlan, cpu_ms: &dyn Fn() -> u64) -> Fallible<LandRun> {
    let threads = plan.threads;
    assert!(threads > 0);
    let cpu_before = cpu_ms();
    let start = Instant::now();
    let agents: Vec<Fallible<Agent>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..threads)
            .map(|agent| scope.spawn(move || agent_loop(connect()?, plan, agent, start)))
            .collect();
        handles.into_iter().map(|handle| handle.join().expect("agent thread")).collect()
    });
    let seconds = start.elapsed().as_secs_f64();
    let cpu = cpu_ms() - cpu_before;
    let mut latencies = Vec::new();
    let mut run = LandRun {
        threads,
        seconds,
        lands: 0,
        latencies_ms: Vec::new(),
        conflicts: 0,
        contended: 0,
        retries: 0,
        rebased: 0,
        refused: 0,
        cpu_ms: cpu,
    };
    for agent in agents {
        let agent = agent?;
        latencies.extend(agent.latencies_ms);
        run.conflicts += agent.conflicts;
        run.contended += agent.contended;
        run.retries += agent.retries;
        run.rebased += agent.rebased;
        run.refused += agent.refused;
    }
    run.lands = latencies.len() as u64;
    run.latencies_ms = measure::sorted(latencies);
    eprintln!(
        "lands: {threads} agents, {} lands in {seconds:.1} s, {} conflicts, {} retries, {} refused and retried",
        run.lands, run.conflicts, run.retries, run.refused
    );
    Ok(run)
}
