use crate::Fallible;
use crate::api::{self, Api, Written};
use crate::lands::{self, LandPlan, LandRun};
use crate::layer::Layer;
use crate::measure;
use crate::plan::{Plan, RESERVED_FILES, Rng, Step, content, mix};
use crate::procs::{self, Process};
use crate::report::Table;
use nanoversion_core::{Config, Hash, Namespace, RefStore, Repo};
use nanoversion_protocol::{RemoteConfig, RemoteRepo};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

pub const TEAM_REFS: u64 = 64;
pub const READ_BLOBS: u64 = 1024;
pub const WORKERS_SPARE: u64 = 64;

pub const COLUMNS: [&str; 11] = [
    "servers",
    "agents",
    "workload",
    "operations",
    "operations/s",
    "p50",
    "p99",
    "contended",
    "conflicts",
    "server CPU per 1k operations",
    "largest server RSS",
];

pub struct FleetPlan<'a> {
    pub seed: u64,
    pub files: u64,
    pub history: u64,
    pub servers: &'a [u64],
    pub agents: &'a [u64],
    pub seconds: u64,
    pub binary: &'a Path,
    pub work: &'a Path,
}

pub struct Routed {
    lander: RemoteRepo,
    reader: RemoteRepo,
    ref_name: String,
}

fn refused<T: std::fmt::Debug>(error: T) -> String {
    format!("{error:?}")
}

fn connect(url: &str) -> Fallible<RemoteRepo> {
    RemoteRepo::connect(url, RemoteConfig::standard()).map_err(refused)
}

pub fn owner(ref_name: &str, servers: u64) -> u64 {
    assert!(servers > 0);
    let folded = ref_name.bytes().fold(0u64, |state, byte| mix(state, u64::from(byte)));
    folded % servers
}

impl Api for Routed {
    fn head(&self) -> Fallible<Option<Hash>> {
        self.reader.get_ref(&self.ref_name).map_err(refused)
    }
    fn write(&self, parent: Option<Hash>, step: &Step, land: bool) -> Fallible<Written> {
        api::remote_write(&self.lander, parent, step, land.then_some(self.ref_name.as_str()))
    }
    fn read(&self, at: &Hash, path: &str) -> Fallible<Vec<u8>> {
        Api::read(&self.reader, at, path)
    }
    fn rebase(&self, changeset: &Hash, onto: &Hash) -> Fallible<Hash> {
        Api::rebase(&self.lander, changeset, onto)
    }
}

pub fn build_repository(seed: u64, files: u64, history: u64, url: &str) -> Fallible<Hash> {
    let config = nanoversion_stores::Config {
        sync_writes: false,
        ..nanoversion_stores::Config::default()
    };
    let store = nanoversion_stores::open(url, &Default::default(), config).map_err(refused)?;
    let repo = Repo::new(Layer::new(store, true).map_err(refused)?, Config::standard());
    let synthetic = Plan {
        seed,
        files,
        history,
        marks: Vec::new(),
    };
    api::build(&repo, &synthetic, "fleet")?;
    let head = repo.store.get_ref(api::REF_MAIN).map_err(refused)?.ok_or("fleet: no main")?;
    for team in 0..TEAM_REFS {
        if !repo.store.compare_and_swap(&format!("team/{team}"), None, head).map_err(refused)? {
            return Err(format!("fleet: team/{team} exists"));
        }
    }
    Ok(head)
}

fn start(plan: &FleetPlan, url: &str, count: u64) -> Fallible<Vec<Process>> {
    let workers = 2 * plan.agents.iter().copied().max().unwrap_or(1) + WORKERS_SPARE;
    (0..count)
        .map(|index| {
            procs::nv_server(
                plan.binary,
                &format!("fleet{count}-{index}"),
                &["serve", "--store", url, "--workers", &workers.to_string()].map(str::to_string),
                plan.work,
            )
        })
        .collect()
}

fn cpu(servers: &[Process]) -> u64 {
    servers.iter().map(Process::cpu_ms).sum()
}

fn rss(servers: &[Process]) -> u64 {
    servers.iter().map(Process::rss_kb).max().unwrap_or(0) * 1024
}

fn land_row(plan: &FleetPlan, servers: &[Process], agents: u64, run_index: u64, team: bool) -> Fallible<Vec<String>> {
    let next = AtomicU64::new(0);
    let count = servers.len() as u64;
    let connect_agent = || {
        let index = next.fetch_add(1, Ordering::Relaxed);
        let ref_name = match team {
            true => format!("team/{}", index % TEAM_REFS),
            false => api::REF_MAIN.to_string(),
        };
        Ok(Routed {
            lander: connect(&servers[owner(&ref_name, count) as usize].url)?,
            reader: connect(&servers[(index % count) as usize].url)?,
            ref_name,
        })
    };
    let run: LandRun = lands::run(
        &connect_agent,
        &LandPlan {
            seed: plan.seed,
            files: plan.files,
            threads: agents,
            run: run_index,
            duration: Duration::from_secs(plan.seconds),
        },
        &|| cpu(servers),
    )?;
    let workload = match team {
        true => format!("land on {TEAM_REFS} refs, each routed to its owner"),
        false => "land on main, routed to its owner".to_string(),
    };
    Ok(vec![
        count.to_string(),
        agents.to_string(),
        workload,
        measure::count(run.lands),
        format!("{:.0}", run.per_second()),
        measure::ms(measure::percentile(&run.latencies_ms, 0.5)),
        measure::ms(measure::percentile(&run.latencies_ms, 0.99)),
        run.contended.to_string(),
        run.conflicts.to_string(),
        measure::ms(run.cpu_ms as f64 * 1000.0 / run.lands.max(1) as f64),
        measure::bytes(rss(servers)),
    ])
}

struct Targets {
    head: Hash,
    parent: Hash,
    other: Hash,
    blobs: Vec<Hash>,
}

fn targets(plan: &FleetPlan, remote: &RemoteRepo) -> Fallible<Targets> {
    let head = remote.get_ref(api::REF_MAIN).map_err(refused)?.ok_or("fleet: no main")?;
    let parent = remote
        .changeset(&head)
        .map_err(refused)?
        .parents
        .first()
        .copied()
        .ok_or("fleet: main has no parent")?;
    let other = remote.get_ref("team/0").map_err(refused)?.ok_or("fleet: no team/0")?;
    let blobs = (0..READ_BLOBS)
        .map(|index| {
            Hash::of(&content(
                plan.seed,
                RESERVED_FILES + mix(plan.seed, index) % (plan.files - RESERVED_FILES),
                0,
            ))
        })
        .collect();
    Ok(Targets {
        head,
        parent,
        other,
        blobs,
    })
}

fn read_loop(remote: &RemoteRepo, targets: &Targets, seed: u64, deadline: Instant) -> Fallible<[Vec<f64>; 3]> {
    let mut rng = Rng::new(seed);
    let mut latencies: [Vec<f64>; 3] = Default::default();
    let mut index = 0usize;
    while Instant::now() < deadline {
        let begin = Instant::now();
        match index % 3 {
            0 => {
                let blob = &targets.blobs[rng.below(READ_BLOBS) as usize];
                remote
                    .object(Namespace::Blob, blob)
                    .map_err(refused)?
                    .ok_or("fleet: blob missing")?;
            }
            1 => {
                remote.diff(&targets.parent, &targets.head).map_err(refused)?;
            }
            _ => {
                remote.merge_base(&targets.head, &targets.other).map_err(refused)?;
            }
        }
        latencies[index % 3].push(begin.elapsed().as_secs_f64() * 1000.0);
        index += 1;
    }
    Ok(latencies)
}

fn read_row(plan: &FleetPlan, servers: &[Process], agents: u64) -> Fallible<Vec<String>> {
    let count = servers.len() as u64;
    let targets = targets(plan, &connect(&servers[0].url)?)?;
    let cpu_before = cpu(servers);
    let start = Instant::now();
    let deadline = start + Duration::from_secs(plan.seconds);
    let results: Vec<Fallible<[Vec<f64>; 3]>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..agents)
            .map(|agent| {
                let targets = &targets;
                scope.spawn(move || {
                    let remote = connect(&servers[(agent % count) as usize].url)?;
                    read_loop(&remote, targets, mix(plan.seed, agent), deadline)
                })
            })
            .collect();
        handles.into_iter().map(|handle| handle.join().expect("reader thread")).collect()
    });
    let seconds = start.elapsed().as_secs_f64();
    let mut kinds: [Vec<f64>; 3] = Default::default();
    for result in results {
        for (kind, latencies) in kinds.iter_mut().zip(result?) {
            kind.extend(latencies);
        }
    }
    let operations: u64 = kinds.iter().map(|kind| kind.len() as u64).sum();
    let rates: Vec<String> = ["blob GET", "diff", "merge_base"]
        .iter()
        .zip(&kinds)
        .map(|(name, kind)| format!("{name} {:.0}/s", kind.len() as f64 / seconds))
        .collect();
    let all = measure::sorted(kinds.concat());
    Ok(vec![
        count.to_string(),
        agents.to_string(),
        format!("reads, round robin: {}", rates.join(", ")),
        measure::count(operations),
        format!("{:.0}", operations as f64 / seconds),
        measure::ms(measure::percentile(&all, 0.5)),
        measure::ms(measure::percentile(&all, 0.99)),
        "n/a".to_string(),
        "n/a".to_string(),
        measure::ms((cpu(servers) - cpu_before) as f64 * 1000.0 / operations.max(1) as f64),
        measure::bytes(rss(servers)),
    ])
}

pub fn run(plan: &FleetPlan) -> Fallible<Table> {
    let root = plan.work.join("fleet-repo");
    let _ = std::fs::remove_dir_all(&root);
    let url = format!("log:{}", root.display());
    build_repository(plan.seed, plan.files, plan.history, &url)?;
    let mut table = Table::new("11. Horizontal: N authoritative servers over one log store", &COLUMNS);
    let mut run_index: u64 = 100;
    for &count in plan.servers {
        let opened = Instant::now();
        let servers = start(plan, &url, count)?;
        eprintln!("fleet: {count} servers up in {:.1} s", opened.elapsed().as_secs_f64());
        for &agents in plan.agents {
            for team in [false, true] {
                run_index += 1;
                table.row(land_row(plan, &servers, agents, run_index, team)?);
            }
            table.row(read_row(plan, &servers, agents)?);
        }
    }
    table.note(format!(
        "{} files and {} changesets of history on one log: store; every server is a separate nv-server serve process over the same directory, with durable writes. Each agent is a thread in the bench process with its own connections: it lands through the server that owns its ref (hash of the ref name modulo the server count) and reads through server agent mod N. Agents and servers share this machine's cores, so aggregate throughput is bounded by them, not by the servers.",
        measure::count(plan.files),
        measure::count(plan.history)
    ));
    Ok(table)
}
