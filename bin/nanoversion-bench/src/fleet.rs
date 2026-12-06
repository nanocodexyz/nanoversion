use crate::Fallible;
use crate::api::{self, Api, Written};
use crate::lands::{self, LandPlan, LandRun};
use crate::layer::Layer;
use crate::measure;
use crate::plan::{Plan, RESERVED_FILES, Rng, Step, content, mix};
use crate::procs::{self, Process};
use crate::report::Table;
use nanoversion_core::{Config, Hash, Namespace, RefStore, Repo};
use nanoversion_protocol::{RemoteConfig, RemoteRepo, WriteBehind, Writers};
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

pub const ROW_GAP_S: u64 = 10;
pub const BUILD_WRITERS: u64 = 64;
pub const BUILD_QUEUE_PUTS_MAX: u64 = 1 << 16;
pub const WORKLOADS: [&str; 3] = ["hot", "team", "reads"];

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Build {
    On,
    Off,
    Only,
}

pub struct FleetPlan<'a> {
    pub seed: u64,
    pub files: u64,
    pub history: u64,
    pub servers: &'a [u64],
    pub agents: &'a [u64],
    pub seconds: u64,
    pub binary: &'a Path,
    pub work: &'a Path,
    pub store: Option<&'a str>,
    pub urls: &'a [String],
    pub build: Build,
    pub workloads: &'a [String],
    pub start_at_ms: Option<u64>,
    pub json: bool,
    pub label: &'a str,
    pub server_args: &'a [String],
    pub route_any: bool,
}

pub struct Fleet {
    pub urls: Vec<String>,
    local: Vec<Process>,
}

impl Fleet {
    fn count(&self) -> u64 {
        self.urls.len() as u64
    }

    fn cpu_ms(&self) -> u64 {
        match self.local.is_empty() {
            false => self.local.iter().map(Process::cpu_ms).sum(),
            true => self
                .urls
                .iter()
                .map(|url| {
                    procs::stats(url)
                        .ok()
                        .and_then(|stats| stats.get("process_cpu_ms").copied())
                        .unwrap_or(0)
                })
                .sum(),
        }
    }

    fn rss_bytes(&self) -> u64 {
        let kb = match self.local.is_empty() {
            false => self.local.iter().map(Process::rss_kb).max().unwrap_or(0),
            true => self
                .urls
                .iter()
                .map(|url| {
                    procs::stats(url)
                        .ok()
                        .and_then(|stats| stats.get("process_rss_kb").copied())
                        .unwrap_or(0)
                })
                .max()
                .unwrap_or(0),
        };
        kb * 1024
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}

fn wait_for_slot(plan: &FleetPlan, slot: u64) {
    let Some(start) = plan.start_at_ms else {
        return;
    };
    let at = start + slot * (plan.seconds + ROW_GAP_S) * 1000;
    let now = now_ms();
    if at > now {
        std::thread::sleep(Duration::from_millis(at - now));
    }
}

fn json_line(plan: &FleetPlan, fields: &[(&str, String)]) {
    if !plan.json {
        return;
    }
    let mut out = format!("{{\"section\":\"fleet\",\"label\":{}", quoted(plan.label));
    for (name, value) in fields {
        out.push_str(&format!(",\"{name}\":{value}"));
    }
    out.push('}');
    println!("{out}");
}

fn quoted(text: &str) -> String {
    format!("\"{}\"", text.replace('"', "'"))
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
    let remote = RemoteRepo::connect(url, RemoteConfig::standard()).map_err(refused)?;
    Ok(match std::env::var("NV_TOKEN") {
        Ok(token) if !token.is_empty() => remote.with_token(&token),
        _ => remote,
    })
}

pub fn owner(ref_name: &str, servers: u64) -> u64 {
    nanoversion_protocol::ref_owner(ref_name, servers)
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
    let credentials = nanoversion_stores::address::Credentials {
        access_key: std::env::var("AWS_ACCESS_KEY_ID").ok(),
        secret_key: std::env::var("AWS_SECRET_ACCESS_KEY").ok(),
        user: std::env::var("PGUSER").ok(),
        password: std::env::var("PGPASSWORD").ok(),
    };
    let store = nanoversion_stores::open(url, &credentials, config).map_err(refused)?;
    let direct = std::sync::Arc::new(Repo::new(Layer::new(store, true).map_err(refused)?, Config::standard()));
    let writers = Writers::start(&direct, BUILD_WRITERS, BUILD_QUEUE_PUTS_MAX)?;
    let repo = Repo::new(WriteBehind::new(std::sync::Arc::clone(&direct), Some(&writers)), Config::standard());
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

fn start(plan: &FleetPlan, url: &str, count: u64) -> Fallible<Fleet> {
    let workers = 2 * plan.agents.iter().copied().max().unwrap_or(1) + WORKERS_SPARE;
    let local = (0..count)
        .map(|index| {
            let mut args: Vec<String> = ["serve", "--store", url, "--workers", &workers.to_string()]
                .map(str::to_string)
                .to_vec();
            args.extend(plan.server_args.iter().cloned());
            procs::nv_server(plan.binary, &format!("fleet{count}-{index}"), &args, plan.work)
        })
        .collect::<Fallible<Vec<Process>>>()?;
    Ok(Fleet {
        urls: local.iter().map(|process| process.url.clone()).collect(),
        local,
    })
}

fn land_row(plan: &FleetPlan, fleet: &Fleet, agents: u64, run_index: u64, team: bool) -> Fallible<Vec<String>> {
    let next = AtomicU64::new(0);
    let count = fleet.count();
    let servers = &fleet.urls;
    let connect_agent = || {
        let index = next.fetch_add(1, Ordering::Relaxed);
        let ref_name = match team {
            true => format!("team/{}", index % TEAM_REFS),
            false => api::REF_MAIN.to_string(),
        };
        Ok(Routed {
            lander: connect(
                &servers[if plan.route_any {
                    (index % count) as usize
                } else {
                    owner(&ref_name, count) as usize
                }],
            )?,
            reader: connect(&servers[(index % count) as usize])?,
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
        &|| fleet.cpu_ms(),
    )?;
    let workload = match team {
        true if plan.route_any => format!("land on {TEAM_REFS} refs, through any server"),
        false if plan.route_any => "land on main, through any server".to_string(),
        true => format!("land on {TEAM_REFS} refs, each routed to its owner"),
        false => "land on main, routed to its owner".to_string(),
    };
    json_line(
        plan,
        &[
            ("servers", count.to_string()),
            ("agents", agents.to_string()),
            ("workload", quoted(if team { "team" } else { "hot" })),
            ("operations", run.lands.to_string()),
            ("seconds", format!("{:.3}", run.seconds)),
            ("ops_per_s", format!("{:.1}", run.per_second())),
            ("p50_ms", format!("{:.3}", measure::percentile(&run.latencies_ms, 0.5))),
            ("p99_ms", format!("{:.3}", measure::percentile(&run.latencies_ms, 0.99))),
            ("contended", run.contended.to_string()),
            ("conflicts", run.conflicts.to_string()),
            ("refused", run.refused.to_string()),
            ("server_cpu_ms", run.cpu_ms.to_string()),
            ("largest_rss_bytes", fleet.rss_bytes().to_string()),
        ],
    );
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
        measure::bytes(fleet.rss_bytes()),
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

fn read_one(remote: &RemoteRepo, targets: &Targets, rng: &mut Rng, index: usize) -> Fallible<()> {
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
    Ok(())
}

fn read_loop(remote: &RemoteRepo, targets: &Targets, seed: u64, deadline: Instant) -> Fallible<([Vec<f64>; 3], u64)> {
    let mut rng = Rng::new(seed);
    let mut latencies: [Vec<f64>; 3] = Default::default();
    let mut index = 0usize;
    let mut refusals: u64 = 0;
    let mut failures: u32 = 0;
    while Instant::now() < deadline {
        let begin = Instant::now();
        match read_one(remote, targets, &mut rng, index) {
            Ok(()) => {
                failures = 0;
                latencies[index % 3].push(begin.elapsed().as_secs_f64() * 1000.0);
            }
            Err(error) if lands::transient(&error) => {
                refusals += 1;
                failures += 1;
                lands::backoff(failures);
            }
            Err(error) => return Err(error),
        }
        index += 1;
    }
    Ok((latencies, refusals))
}

fn read_row(plan: &FleetPlan, fleet: &Fleet, agents: u64) -> Fallible<Vec<String>> {
    let count = fleet.count();
    let servers = &fleet.urls;
    let targets = targets(plan, &connect(&servers[0])?)?;
    let cpu_before = fleet.cpu_ms();
    let start = Instant::now();
    let deadline = start + Duration::from_secs(plan.seconds);
    let results: Vec<Fallible<([Vec<f64>; 3], u64)>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..agents)
            .map(|agent| {
                let targets = &targets;
                scope.spawn(move || {
                    let remote = connect(&servers[(agent % count) as usize])?;
                    read_loop(&remote, targets, mix(plan.seed, agent), deadline)
                })
            })
            .collect();
        handles.into_iter().map(|handle| handle.join().expect("reader thread")).collect()
    });
    let seconds = start.elapsed().as_secs_f64();
    let mut kinds: [Vec<f64>; 3] = Default::default();
    let mut refusals: u64 = 0;
    for result in results {
        let (found, refused_count) = result?;
        refusals += refused_count;
        for (kind, latencies) in kinds.iter_mut().zip(found) {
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
    let cpu_ms = fleet.cpu_ms() - cpu_before;
    json_line(
        plan,
        &[
            ("servers", count.to_string()),
            ("agents", agents.to_string()),
            ("workload", quoted("reads")),
            ("operations", operations.to_string()),
            ("seconds", format!("{seconds:.3}")),
            ("ops_per_s", format!("{:.1}", operations as f64 / seconds)),
            ("p50_ms", format!("{:.3}", measure::percentile(&all, 0.5))),
            ("p99_ms", format!("{:.3}", measure::percentile(&all, 0.99))),
            ("contended", "0".to_string()),
            ("conflicts", "0".to_string()),
            ("refused", refusals.to_string()),
            ("server_cpu_ms", cpu_ms.to_string()),
            ("largest_rss_bytes", fleet.rss_bytes().to_string()),
        ],
    );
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
        measure::ms(cpu_ms as f64 * 1000.0 / operations.max(1) as f64),
        measure::bytes(fleet.rss_bytes()),
    ])
}

fn rows(plan: &FleetPlan, fleet: &Fleet, table: &mut Table, run_index: &mut u64, slot: &mut u64) -> Fallible<()> {
    for &agents in plan.agents {
        for workload in plan.workloads {
            *run_index += 1;
            wait_for_slot(plan, *slot);
            *slot += 1;
            let row = match workload.as_str() {
                "hot" => land_row(plan, fleet, agents, *run_index, false)?,
                "team" => land_row(plan, fleet, agents, *run_index, true)?,
                "reads" => read_row(plan, fleet, agents)?,
                other => return Err(format!("fleet workload {other:?} is not one of {WORKLOADS:?}")),
            };
            table.row(row);
        }
    }
    Ok(())
}

pub fn run(plan: &FleetPlan) -> Fallible<Table> {
    let url = match plan.store {
        Some(url) => url.to_string(),
        None => {
            let root = plan.work.join("fleet-repo");
            let _ = std::fs::remove_dir_all(&root);
            format!("log:{}", root.display())
        }
    };
    let mut table = Table::new("11. Horizontal: N authoritative servers over one store", &COLUMNS);
    if plan.build != Build::Off {
        let begin = Instant::now();
        build_repository(plan.seed, plan.files, plan.history, &url)?;
        eprintln!("fleet: built the repository in {:.1} s", begin.elapsed().as_secs_f64());
        json_line(plan, &[("built_seconds", format!("{:.1}", begin.elapsed().as_secs_f64()))]);
    }
    if plan.build == Build::Only {
        return Ok(table);
    }
    let mut run_index: u64 = match plan.store.is_some() || !plan.urls.is_empty() {
        true => {
            let label = nanoversion_protocol::ref_owner(plan.label, 1 << 10);
            (plan.start_at_ms.unwrap_or_else(now_ms) / 1000 % (1 << 12)) << 20 | label << 10
        }
        false => 100,
    };
    let mut slot: u64 = 0;
    if !plan.urls.is_empty() {
        let fleet = Fleet {
            urls: plan.urls.to_vec(),
            local: Vec::new(),
        };
        rows(plan, &fleet, &mut table, &mut run_index, &mut slot)?;
    } else {
        for &count in plan.servers {
            let opened = Instant::now();
            let fleet = start(plan, &url, count)?;
            eprintln!("fleet: {count} servers up in {:.1} s", opened.elapsed().as_secs_f64());
            rows(plan, &fleet, &mut table, &mut run_index, &mut slot)?;
        }
    }
    let store = match plan.store {
        Some(_) => "the store given by --fleet-store",
        None => "one durable log: store on this machine",
    };
    table.note(format!(
        "{} files and {} changesets of history on {store}. Each agent is a thread in the bench process with its own connections: it lands through the server that owns its ref (hash of the ref name modulo the server count) and reads through server agent mod N. Server CPU comes from each server's /v1/stats. When agents and servers share a machine, aggregate throughput is bounded by its cores, not by the servers.",
        measure::count(plan.files),
        measure::count(plan.history)
    ));
    Ok(table)
}
