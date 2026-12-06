mod agents;
mod api;
mod checkout;
mod cost;
mod fanout;
mod fleet;
mod git;
mod hash;
mod lands;
mod layer;
mod measure;
mod plan;
mod procs;
mod rebase;
mod report;
mod scale;

use api::Counting;
use checkout::{Fetch, HitPlan, Tiers};
use nanoversion_core::{Config, Repo};
use nanoversion_protocol::{RemoteConfig, RemoteRepo};
use nanoversion_stores::address::Credentials;
use plan::Plan;
use procs::Process;
use report::Table;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

pub type Fallible<T> = Result<T, String>;

pub const TIER_BYTES_MAX: u64 = 8 << 30;
pub const SECTIONS: [&str; 9] = ["lands", "rebase", "cost", "checkout", "agents", "scale", "fleet", "fanout", "hash"];
pub const DEFAULT_SECTIONS: [&str; 5] = ["lands", "rebase", "cost", "checkout", "agents"];

const USAGE: &str =
    "usage: nanoversion-bench [--markdown] [--framed] [--sections lands,rebase,cost,checkout,agents,scale,fleet,fanout,hash]
  [--files 100000] [--history 10000] [--seed 1] [--work DIR]
  [--seconds 5] [--threads 1,8,32,128] [--server-workers 64]
  [--rebase-over 1,100,1000,10000] [--runs 5]
  [--depths 1000,10000,100000] [--sizes 10000,100000] [--cost-depth 1000] [--cost-ops 200]
  [--store memory|dir:PATH] [--server-store memory|dir:PATH] [--no-http] [--no-git] [--land-combiner on|off]
  [--nodes 8] [--rounds 12] [--round-lands 5] [--agents 8] [--agent-changes 10]
  [--scale-files 1000000] [--scale-history 100000] [--scale-store log:WORK/scale-repo] [--scale-hot 16]
  [--scale-threads 2] [--scale-checkpoints 1000,10000,100000] [--scale-ref-every 1000] [--scale-sparse t00/a0/b0]
  [--fleet-servers 1,2,4] [--fleet-agents 128,1024] [--fanout-daemons 32,100] [--fanout-rounds 4]
  [--fleet-store URL] [--fleet-urls URL,URL] [--fleet-build on|off|only] [--fleet-workloads hot,team,reads]
  [--fleet-start-at UNIX_MS] [--fleet-label NAME] [--fleet-route owner|any] [--fleet-server-args 'ARGS'] [--json]
  fleet against servers already running elsewhere: --fleet-urls, with NV_TOKEN when they require tokens;
  --json prints each fleet row as one JSON line on stdout as it is measured";

struct Options {
    markdown: bool,
    framed: bool,
    sections: Vec<String>,
    files: u64,
    history: u64,
    seed: u64,
    work: PathBuf,
    seconds: u64,
    threads: Vec<u64>,
    server_workers: u64,
    rebase_over: Vec<u64>,
    runs: u64,
    depths: Vec<u64>,
    sizes: Vec<u64>,
    cost_depth: u64,
    cost_ops: u64,
    store: String,
    server_store: String,
    land_combiner: bool,
    http: bool,
    git: bool,
    nodes: u64,
    rounds: u64,
    round_lands: u64,
    agents: u64,
    agent_changes: u64,
    scale_files: u64,
    scale_history: u64,
    scale_store: Option<String>,
    scale_hot: u64,
    scale_threads: u64,
    scale_checkpoints: Vec<u64>,
    scale_ref_every: u64,
    scale_sparse: String,
    fleet_servers: Vec<u64>,
    fleet_agents: Vec<u64>,
    fleet_store: Option<String>,
    fleet_urls: Vec<String>,
    fleet_build: fleet::Build,
    fleet_workloads: Vec<String>,
    fleet_start_at: Option<u64>,
    fleet_label: String,
    fleet_server_args: Vec<String>,
    fleet_route_any: bool,
    json: bool,
    fanout_daemons: Vec<u64>,
    fanout_rounds: u64,
}

impl Options {
    fn has(&self, section: &str) -> bool {
        self.sections.iter().any(|name| name == section)
    }
}

fn numbers(text: &str) -> Fallible<Vec<u64>> {
    text.split(',')
        .filter(|part| !part.is_empty())
        .map(|part| part.parse::<u64>().map_err(|_| format!("{part:?} is not a number")))
        .collect()
}

fn number(text: &str) -> Fallible<u64> {
    text.parse::<u64>().map_err(|_| format!("{text:?} is not a number"))
}

fn parse(args: &[String]) -> Fallible<Options> {
    let mut options = Options {
        markdown: false,
        framed: false,
        sections: DEFAULT_SECTIONS.iter().map(|name| name.to_string()).collect(),
        files: 100_000,
        history: 10_000,
        seed: 1,
        work: std::env::temp_dir().join("nanoversion-bench"),
        seconds: 5,
        threads: vec![1, 8, 32, 128],
        server_workers: 64,
        rebase_over: vec![1, 100, 1_000, 10_000],
        runs: 5,
        depths: vec![1_000, 10_000, 100_000],
        sizes: vec![10_000, 100_000],
        cost_depth: 1_000,
        cost_ops: 200,
        store: "memory".to_string(),
        server_store: "memory".to_string(),
        land_combiner: true,
        http: true,
        git: true,
        nodes: 8,
        rounds: 12,
        round_lands: 5,
        agents: 8,
        agent_changes: 10,
        scale_files: 1_000_000,
        scale_history: 100_000,
        scale_store: None,
        scale_hot: 16,
        scale_threads: 2,
        scale_checkpoints: vec![1_000, 10_000, 100_000],
        scale_ref_every: 1_000,
        scale_sparse: "t00/a0/b0".to_string(),
        fleet_servers: vec![1, 2, 4],
        fleet_agents: vec![128, 1024],
        fleet_store: None,
        fleet_urls: Vec::new(),
        fleet_build: fleet::Build::On,
        fleet_workloads: fleet::WORKLOADS.iter().map(|name| name.to_string()).collect(),
        fleet_start_at: None,
        fleet_label: String::new(),
        fleet_server_args: Vec::new(),
        fleet_route_any: false,
        json: false,
        fanout_daemons: vec![32, 100],
        fanout_rounds: 4,
    };
    let mut rest = args.iter();
    while let Some(flag) = rest.next() {
        match flag.as_str() {
            "--markdown" => options.markdown = true,
            "--json" => options.json = true,
            "--no-http" => options.http = false,
            "--no-git" => options.git = false,
            "--framed" => options.framed = true,
            "--help" | "-h" => return Err(USAGE.to_string()),
            _ => {
                let value = rest.next().ok_or_else(|| format!("{flag} needs a value\n{USAGE}"))?;
                match flag.as_str() {
                    "--sections" => {
                        options.sections = value.split(',').map(str::to_string).collect();
                        if let Some(unknown) = options.sections.iter().find(|name| !SECTIONS.contains(&name.as_str())) {
                            return Err(format!("unknown section {unknown}\n{USAGE}"));
                        }
                    }
                    "--files" => options.files = number(value)?,
                    "--history" => options.history = number(value)?,
                    "--seed" => options.seed = number(value)?,
                    "--work" => options.work = PathBuf::from(value),
                    "--seconds" => options.seconds = number(value)?,
                    "--threads" => options.threads = numbers(value)?,
                    "--server-workers" => options.server_workers = number(value)?,
                    "--rebase-over" => options.rebase_over = numbers(value)?,
                    "--runs" => options.runs = number(value)?,
                    "--depths" => options.depths = numbers(value)?,
                    "--sizes" => options.sizes = numbers(value)?,
                    "--cost-depth" => options.cost_depth = number(value)?,
                    "--cost-ops" => options.cost_ops = number(value)?,
                    "--store" => options.store = value.clone(),
                    "--server-store" => options.server_store = value.clone(),
                    "--land-combiner" => {
                        options.land_combiner = match value.as_str() {
                            "on" => true,
                            "off" => false,
                            _ => return Err(format!("--land-combiner takes on or off\n{USAGE}")),
                        }
                    }
                    "--nodes" => options.nodes = number(value)?,
                    "--rounds" => options.rounds = number(value)?,
                    "--round-lands" => options.round_lands = number(value)?,
                    "--agents" => options.agents = number(value)?,
                    "--agent-changes" => options.agent_changes = number(value)?,
                    "--scale-files" => options.scale_files = number(value)?,
                    "--scale-history" => options.scale_history = number(value)?,
                    "--scale-store" => options.scale_store = Some(value.clone()),
                    "--scale-hot" => options.scale_hot = number(value)?,
                    "--scale-threads" => options.scale_threads = number(value)?,
                    "--scale-checkpoints" => options.scale_checkpoints = numbers(value)?,
                    "--scale-ref-every" => options.scale_ref_every = number(value)?,
                    "--scale-sparse" => options.scale_sparse = value.clone(),
                    "--fleet-servers" => options.fleet_servers = numbers(value)?,
                    "--fleet-agents" => options.fleet_agents = numbers(value)?,
                    "--fleet-store" => options.fleet_store = Some(value.clone()),
                    "--fleet-urls" => options.fleet_urls = value.split(',').filter(|url| !url.is_empty()).map(str::to_string).collect(),
                    "--fleet-build" => {
                        options.fleet_build = match value.as_str() {
                            "on" => fleet::Build::On,
                            "off" => fleet::Build::Off,
                            "only" => fleet::Build::Only,
                            _ => {
                                return Err(format!(
                                    "--fleet-build takes on, off or only
{USAGE}"
                                ));
                            }
                        }
                    }
                    "--fleet-workloads" => {
                        options.fleet_workloads = value.split(',').filter(|name| !name.is_empty()).map(str::to_string).collect()
                    }
                    "--fleet-start-at" => options.fleet_start_at = Some(number(value)?),
                    "--fleet-label" => options.fleet_label = value.clone(),
                    "--fleet-route" => {
                        options.fleet_route_any = match value.as_str() {
                            "owner" => false,
                            "any" => true,
                            _ => {
                                return Err(format!(
                                    "--fleet-route takes owner or any
{USAGE}"
                                ));
                            }
                        }
                    }
                    "--fleet-server-args" => options.fleet_server_args = value.split_whitespace().map(str::to_string).collect(),
                    "--fanout-daemons" => options.fanout_daemons = numbers(value)?,
                    "--fanout-rounds" => options.fanout_rounds = number(value)?,
                    _ => return Err(format!("unknown flag {flag}\n{USAGE}")),
                }
            }
        }
    }
    if options.files < plan::FILES_MIN || options.runs == 0 || options.cost_ops == 0 || options.rounds < 2 || options.nodes == 0 {
        return Err(format!(
            "--files at least {}, --runs, --cost-ops and --nodes positive, --rounds at least 2",
            plan::FILES_MIN
        ));
    }
    if options.threads.contains(&0) || options.agents == 0 || options.agents > plan::TOP_DIRECTORIES {
        return Err(format!("--threads positive, --agents in 1..={}", plan::TOP_DIRECTORIES));
    }
    if options.fleet_servers.contains(&0)
        || options.fleet_agents.contains(&0)
        || options.fanout_daemons.contains(&0)
        || options.fanout_rounds < 2
    {
        return Err("--fleet-servers, --fleet-agents and --fanout-daemons positive, --fanout-rounds at least 2".to_string());
    }
    if options.scale_threads == 0 || options.scale_ref_every == 0 || options.scale_files < plan::FILES_MIN + options.scale_hot {
        return Err(format!(
            "--scale-threads and --scale-ref-every positive, --scale-files at least {} plus --scale-hot",
            plan::FILES_MIN
        ));
    }
    Ok(options)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(error) = run(&args) {
        eprintln!("nanoversion-bench: {error}");
        std::process::exit(1);
    }
}

fn credentials() -> Credentials {
    let environment = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    Credentials {
        access_key: environment("AWS_ACCESS_KEY_ID"),
        secret_key: environment("AWS_SECRET_ACCESS_KEY"),
        user: environment("PGUSER"),
        password: environment("PGPASSWORD"),
    }
}

fn open_store(url: &str) -> Fallible<nanoversion_stores::AnyStore> {
    nanoversion_stores::open(url, &credentials(), nanoversion_stores::Config::default()).map_err(|error| format!("open {url}: {error:?}"))
}

fn connect(url: &str) -> Fallible<RemoteRepo> {
    RemoteRepo::connect(url, RemoteConfig::standard()).map_err(|error| format!("connect {url}: {error:?}"))
}

fn head_commit() -> String {
    procs::run(
        procs::git(Path::new(".")).args(["rev-parse", "--short=12", "HEAD"]),
        "git rev-parse",
    )
    .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
    .unwrap_or_else(|_| "unknown".to_string())
}

struct Rebases {
    in_process: Option<Vec<(u64, rebase::Timing)>>,
    http: Option<Vec<(u64, rebase::Timing)>>,
    git: Option<Vec<(u64, rebase::GitTiming)>>,
    git_clone_seconds: f64,
}

fn rebase_table(rebases: &Rebases, options: &Options) -> Table {
    let mut table = Table::new(
        "3. Rebase of one 3-file change over unrelated landed changes",
        &[
            "upstream changes",
            "nanoversion in-process",
            "nanoversion over HTTP",
            "git rebase (full clone, worktree)",
            "git merge-tree + commit-tree (no worktree)",
            "Scion 2.7 s / nanoversion HTTP",
            "git rebase / nanoversion HTTP",
        ],
    );
    let find = |list: &Option<Vec<(u64, rebase::Timing)>>, count: u64| {
        list.as_ref()
            .and_then(|list| list.iter().find(|(at, _)| *at == count))
            .map(|(_, timing)| timing.median_ms)
    };
    for &count in &options.rebase_over {
        let local = find(&rebases.in_process, count);
        let http = find(&rebases.http, count);
        let git = rebases
            .git
            .as_ref()
            .and_then(|list| list.iter().find(|(at, _)| *at == count))
            .map(|(_, timing)| timing);
        let show = |value: Option<f64>| value.map_or("not run".to_string(), measure::ms);
        table.row(vec![
            measure::count(count),
            show(local),
            show(http),
            show(git.map(|timing| timing.rebase.median_ms)),
            show(git.map(|timing| timing.merge_tree.median_ms)),
            http.map_or("n/a".to_string(), |http| measure::ratio(rebase::SCION_REBASE_MS, http)),
            match (git, http) {
                (Some(git), Some(http)) => measure::ratio(git.rebase.median_ms, http),
                _ => "n/a".to_string(),
            },
        ]);
    }
    table.note(format!(
        "Median of {} runs each. nanoversion rebases on the server (Repo::rebase: three-way per changed path, then stores the new changeset and its derived trees); the client does not move. git rebase runs in a full clone with the change checked out, so it includes moving the worktree across the upstream changes; git merge-tree + commit-tree is git's closest worktree-free equivalent. Setting up the git clone took {:.1} s and is not counted.",
        options.runs, rebases.git_clone_seconds
    ));
    table
}

fn start_tiers<'a>(binary: &Path, server: &'a Process, work: &Path, name: &str) -> Fallible<Tiers<'a>> {
    let bytes_max = TIER_BYTES_MAX.to_string();
    let cache = procs::nv_server(
        binary,
        &format!("cache-{name}"),
        &["cache", "--upstream", &server.url, "--bytes-max", &bytes_max].map(str::to_string),
        work,
    )?;
    let directory = work.join(format!("daemon-{name}"));
    if directory.exists() {
        std::fs::remove_dir_all(&directory).map_err(|error| format!("remove {}: {error}", directory.display()))?;
    }
    let daemon = procs::nv_server(
        binary,
        &format!("daemon-{name}"),
        &[
            "daemon".to_string(),
            "--upstream".to_string(),
            cache.url.clone(),
            "--dir".to_string(),
            directory.display().to_string(),
            "--bytes-max".to_string(),
            bytes_max,
        ],
        work,
    )?;
    Ok(Tiers { server, cache, daemon })
}

fn scale_section(options: &Options, work: &Path) -> Fallible<Vec<Table>> {
    let store = options
        .scale_store
        .clone()
        .unwrap_or_else(|| format!("log:{}", work.join("scale-repo").display()));
    let layer = layer::Layer::new(open_store(&store)?, options.framed).map_err(|error| format!("framed store: {error:?}"))?;
    let repo = Repo::new(Counting::new(layer), Config::standard());
    let plan = scale::ScalePlan {
        seed: options.seed,
        files: options.scale_files,
        history: options.scale_history,
        hot: options.scale_hot,
        threads: options.scale_threads,
        checkpoints: options.scale_checkpoints.clone(),
        ops: options.cost_ops,
        ref_every: options.scale_ref_every,
        sparse: options.scale_sparse.clone(),
        directories: scale::store_directories(&store),
    };
    let built = scale::build(&repo, &plan)?;
    let usage = repo.store.inner.log_usage();
    let footprint = scale::Footprint {
        disk_bytes: plan.directories.iter().map(|path| scale::disk_bytes(path)).sum(),
        objects: usage.objects,
        index_bytes: usage.index_bytes,
        rss_kb: measure::rss_kb("self"),
        peak_rss_kb: measure::peak_rss_kb("self"),
    };
    let label = match options.framed {
        true => format!("FramedStore over {store}"),
        false => store,
    };
    Ok(scale::tables(&plan, &label, &built, &footprint))
}

fn combiner_label(on: bool) -> &'static str {
    if on { ", combiner" } else { "" }
}

fn next_run(runs: &mut u64) -> u64 {
    *runs += 1;
    *runs
}

fn run(args: &[String]) -> Fallible<()> {
    let options = parse(args)?;
    let started = Instant::now();
    let work = options.work.clone();
    std::fs::create_dir_all(&work).map_err(|error| format!("create {}: {error}", work.display()))?;
    let machine = measure::machine();
    eprintln!("nanoversion-bench on {machine}");
    let mut tables: BTreeMap<u8, Vec<Table>> = BTreeMap::new();
    let marks = if options.has("rebase") {
        options.rebase_over.clone()
    } else {
        Vec::new()
    };
    let plan = Plan {
        seed: options.seed,
        files: options.files,
        history: options.history,
        marks,
    };
    let mut build = Table::new(
        "1. Repository build",
        &[
            "system",
            "store",
            "files",
            "changesets on main",
            "build time",
            "changesets/s",
            "stored",
        ],
    );
    build.note(format!(
        "Synthetic monorepo, seed {}: {} files of about 2 KB of text in directories 4 to 6 deep, imported in changesets of {} files, then {} main-line changesets of 1 to 5 files{}.",
        options.seed,
        measure::count(options.files),
        measure::count(plan::IMPORT_BATCH_FILES),
        measure::count(options.history),
        if plan.upstream() > 0 {
            format!(", then {} more for the rebase section", measure::count(plan.upstream()))
        } else {
            String::new()
        }
    ));
    let main_steps = plan.main_steps();
    let mut rebases = Rebases {
        in_process: None,
        http: None,
        git: None,
        git_clone_seconds: 0.0,
    };
    let mut land_runs: u64 = 0;
    let mut land_table = Table::new(
        "2. Land throughput: agents committing on a stale base and landing on main",
        &lands::COLUMNS,
    );
    let mut resources = Table::new(
        "7. Server resources for the same work",
        &[
            "work",
            "nanoversion server-side CPU",
            "git server-side CPU",
            "git / nanoversion",
            "nanoversion server RSS",
            "git server peak RSS",
        ],
    );

    let git_needed = options.git && (options.has("rebase") || options.has("checkout") || options.has("agents"));
    let git_root = work.join("git");
    let bare = git_root.join("repo.git");
    if git_needed {
        std::fs::create_dir_all(&git_root).map_err(|error| format!("create {}: {error}", git_root.display()))?;
        let repo = git::build(&plan, &bare)?;
        build.row(vec![
            "git fast-import + repack".to_string(),
            "bare repo, one pack + bitmap".to_string(),
            measure::count(options.files),
            measure::count(main_steps),
            format!("{:.1} s + {:.1} s repack", repo.import_seconds, repo.repack_seconds),
            format!("{:.0}", main_steps as f64 / repo.import_seconds),
            format!("{} pack", measure::bytes(repo.pack_bytes)),
        ]);
        if options.has("rebase") {
            let clone = git_root.join("rebase-clone");
            rebases.git_clone_seconds = rebase::git_clone(&bare, &clone)?;
            rebases.git = Some(rebase::git_rebase(&clone, &options.rebase_over, options.runs)?);
            let _ = std::fs::remove_dir_all(&clone);
        }
    }

    if options.has("lands") || options.has("rebase") {
        let repo = Arc::new(Repo::new(Counting::new(open_store(&options.store)?), Config::standard()));
        let built = api::build(&*repo, &plan, "in-process")?;
        let counts = repo.store.counts();
        build.row(vec![
            "nanoversion in-process".to_string(),
            options.store.clone(),
            measure::count(options.files),
            measure::count(main_steps),
            format!("{:.1} s", built.seconds),
            format!("{:.0}", main_steps as f64 / built.seconds),
            format!("{} objects, {}", measure::count(counts.puts), measure::bytes(counts.bytes_put)),
        ]);
        if options.has("rebase") {
            rebases.in_process = Some(rebase::nanoversion(&*repo, &built, options.runs)?);
        }
        if options.has("lands") {
            let combined = api::Combined::new(Arc::clone(&repo));
            for &threads in &options.threads {
                let plan = lands::LandPlan {
                    seed: options.seed,
                    files: options.files,
                    threads,
                    run: next_run(&mut land_runs),
                    duration: Duration::from_secs(options.seconds),
                };
                let cpu = || measure::cpu_ms("self").unwrap_or(0);
                let run = if options.land_combiner {
                    lands::run(&|| Ok(&combined), &plan, &cpu)?
                } else {
                    lands::run(&|| Ok(&*repo), &plan, &cpu)?
                };
                let label = format!("in-process {}{}", options.store, combiner_label(options.land_combiner));
                land_table.row(run.cells(&label, measure::rss_kb("self")));
            }
        }
    }

    let http_needed = options.http && ["lands", "rebase", "checkout", "agents"].iter().any(|section| options.has(section));
    if http_needed {
        let server_binary = procs::sibling("nv-server")?;
        let nv_binary = procs::sibling("nv")?;
        let server = procs::nv_server(
            &server_binary,
            "serve",
            &[
                "serve".to_string(),
                "--store".to_string(),
                options.server_store.clone(),
                "--workers".to_string(),
                options.server_workers.to_string(),
                "--land-combiner".to_string(),
                if options.land_combiner { "on" } else { "off" }.to_string(),
            ],
            &work,
        )?;
        let remote = connect(&server.url)?;
        let cpu_before = server.cpu_ms();
        let built = api::build(&remote, &plan, "http")?;
        build.row(vec![
            "nanoversion over HTTP".to_string(),
            format!("nv-server serve --store {}", options.server_store),
            measure::count(options.files),
            measure::count(main_steps),
            format!("{:.1} s", built.seconds),
            format!("{:.0}", main_steps as f64 / built.seconds),
            format!(
                "server RSS {}, server CPU {}",
                measure::bytes(server.rss_kb() * 1024),
                measure::ms((server.cpu_ms() - cpu_before) as f64)
            ),
        ]);
        if options.has("rebase") {
            rebases.http = Some(rebase::nanoversion(&remote, &built, options.runs)?);
        }
        if options.has("lands") {
            for &threads in &options.threads {
                let run = lands::run(
                    &|| connect(&server.url),
                    &lands::LandPlan {
                        seed: options.seed,
                        files: options.files,
                        threads,
                        run: next_run(&mut land_runs),
                        duration: Duration::from_secs(options.seconds),
                    },
                    &|| server.cpu_ms(),
                )?;
                let label = format!("HTTP, {} workers{}", options.server_workers, combiner_label(options.land_combiner));
                land_table.row(run.cells(&label, server.peak_rss_kb()));
                if threads == 8 || options.threads.len() == 1 {
                    resources.row(vec![
                        format!("1,000 lands over HTTP ({threads} agents)"),
                        measure::ms(run.cpu_ms as f64 * 1000.0 / run.lands.max(1) as f64),
                        "n/a (see agent loop)".to_string(),
                        "n/a".to_string(),
                        measure::bytes(server.peak_rss_kb() * 1024),
                        "n/a".to_string(),
                    ]);
                }
            }
        }
        let git_daemon = if git_needed && (options.has("checkout") || options.has("agents")) {
            Some(procs::git_daemon(&git_root, &work)?)
        } else {
            None
        };
        let git_url = format!(
            "{}/repo.git",
            git_daemon.as_ref().map_or(String::new(), |daemon| daemon.url.clone())
        );
        let mut fetches: Vec<(String, String, Fetch)> = Vec::new();
        if options.has("checkout") {
            let sparse = plan::top_directory(0);
            {
                let tiers = start_tiers(&server_binary, &server, &work, "a")?;
                let clone = work.join("clone");
                for label in ["sparse, cold tiers", "sparse, warm daemon"] {
                    let fetch = checkout::nv_clone(&nv_binary, &tiers, &tiers.daemon.url, &clone, Some(&sparse))?;
                    fetches.push(("nanoversion".to_string(), format!("{label} ({sparse}/)"), fetch));
                }
            }
            let tiers = start_tiers(&server_binary, &server, &work, "b")?;
            let clone = work.join("clone");
            for label in ["full, cold tiers", "full, warm daemon"] {
                let fetch = checkout::nv_clone(&nv_binary, &tiers, &tiers.daemon.url, &clone, None)?;
                fetches.push(("nanoversion".to_string(), label.to_string(), fetch));
            }
            let _ = std::fs::remove_dir_all(&clone);
            fetches.push((
                "nanoversion".to_string(),
                "none: CI diff of head vs merge base via API".to_string(),
                checkout::nv_ci_diff(&tiers)?,
            ));
            if let Some(daemon) = &git_daemon {
                let clone = work.join("git-clone");
                for (kind, label) in [
                    ("full", "full (git clone)".to_string()),
                    ("sparse", format!("sparse (--filter=blob:none --sparse, {sparse}/)")),
                    (
                        "diff",
                        "none: --depth 2 --filter=blob:none --no-checkout + git diff HEAD~1".to_string(),
                    ),
                ] {
                    let commands = checkout::git_commands(&git_url, &clone, kind, &sparse);
                    fetches.push((
                        "git".to_string(),
                        label,
                        checkout::git_fetch(daemon, &clone, &commands, "git checkout")?,
                    ));
                }
                let _ = std::fs::remove_dir_all(&clone);
            }
            let mut table = Table::new(
                "5a. Checkout through server ← cache ← daemon (nanoversion) and git daemon (git)",
                &checkout::COLUMNS,
            );
            for (system, label, fetch) in &fetches {
                table.row(fetch.cells(system, label));
            }
            table.note("Bytes to client: object payload the daemon served (nanoversion) or pack bytes received (git, which compresses and deltas). Server-side CPU: utime+stime of nv-server serve, cache and daemon, or of git daemon and the upload-pack and pack-objects it reaped, from /proc. Client CPU: the nv or git process and its children. Wall includes writing files.".to_string());
            let hit_tiers = start_tiers(&server_binary, &server, &work, "hits")?;
            let nodes: Vec<Process> = (0..options.nodes)
                .map(|index| {
                    let directory = work.join(format!("node-daemon{index}"));
                    let _ = std::fs::remove_dir_all(&directory);
                    procs::nv_server(
                        &server_binary,
                        &format!("node{index}"),
                        &[
                            "daemon".to_string(),
                            "--upstream".to_string(),
                            hit_tiers.cache.url.clone(),
                            "--dir".to_string(),
                            directory.display().to_string(),
                            "--bytes-max".to_string(),
                            TIER_BYTES_MAX.to_string(),
                            "--workers".to_string(),
                            "8".to_string(),
                        ],
                        &work,
                    )
                })
                .collect::<Fallible<_>>()?;
            let hits = checkout::hit_rates(&HitPlan {
                nv: &nv_binary,
                server: &server,
                cache: &hit_tiers.cache,
                nodes: &nodes,
                rounds: options.rounds,
                round_lands: options.round_lands,
                seed: options.seed,
                files: options.files,
                work: &work,
            })?;
            tables.entry(5).or_default().push(table);
            tables.entry(5).or_default().push(hits);
            let find = |system: &str, prefix: &str| {
                fetches
                    .iter()
                    .find(|(name, label, _)| name == system && label.starts_with(prefix))
                    .map(|(_, _, fetch)| fetch)
            };
            for (work_label, nv_prefix, git_prefix) in [
                ("one full checkout (cold tiers)", "full, cold", "full"),
                ("one full checkout (warm daemon)", "full, warm", "full"),
                ("one sparse checkout (warm daemon)", "sparse, warm", "sparse"),
                ("one CI diff without a checkout", "none", "none"),
            ] {
                if let (Some(nv), git) = (find("nanoversion", nv_prefix), find("git", git_prefix)) {
                    resources.row(vec![
                        work_label.to_string(),
                        measure::ms(nv.server_cpu_ms as f64),
                        git.map_or("not run".to_string(), |git| measure::ms(git.server_cpu_ms as f64)),
                        git.map_or("n/a".to_string(), |git| {
                            measure::ratio(git.server_cpu_ms as f64, nv.server_cpu_ms as f64)
                        }),
                        format!(
                            "serve {}, cache {}, daemon {}",
                            measure::bytes(server.peak_rss_kb() * 1024),
                            measure::bytes(tiers.cache.peak_rss_kb() * 1024),
                            measure::bytes(tiers.daemon.peak_rss_kb() * 1024)
                        ),
                        git.map_or("n/a".to_string(), |git| measure::bytes(git.peak_rss_kb * 1024)),
                    ]);
                }
            }
        }
        if options.has("agents") {
            let tiers = start_tiers(&server_binary, &server, &work, "agents")?;
            let agent_work = work.join("agents");
            std::fs::create_dir_all(&agent_work).map_err(|error| format!("create {}: {error}", agent_work.display()))?;
            let servers = [tiers.server, &tiers.cache, &tiers.daemon];
            let nv_run = agents::run_agents(&agents::Setup {
                system: agents::System::Nanoversion,
                binary: &nv_binary,
                server_url: &server.url,
                objects_url: &tiers.daemon.url,
                work: &agent_work,
                agents: options.agents,
                changes: options.agent_changes,
                seed: options.seed,
                servers: &servers,
            })?;
            let mut table = Table::new("6. Agent source control time per change", &agents::COLUMNS);
            table.row(nv_run.cells("nanoversion (nv sync, edit, nv commit, nv land)"));
            let git_run = match &git_daemon {
                Some(daemon) => {
                    let git_binary = PathBuf::from("git");
                    let daemons = [daemon];
                    let run = agents::run_agents(&agents::Setup {
                        system: agents::System::Git,
                        binary: &git_binary,
                        server_url: &git_url,
                        objects_url: &git_url,
                        work: &agent_work,
                        agents: options.agents,
                        changes: options.agent_changes,
                        seed: options.seed,
                        servers: &daemons,
                    })?;
                    table.row(run.cells("git (pull --rebase, edit, commit, push + retry)"));
                    Some(run)
                }
                None => None,
            };
            let nv_p50 = measure::percentile(&nv_run.latencies_ms, 0.5);
            if let Some(git_run) = &git_run {
                let git_p50 = measure::percentile(&git_run.latencies_ms, 0.5);
                table.note(format!(
                    "git / nanoversion per change at p50: {}; Scion reports 34 min → 3.7 min ({}). Setup, not counted per change: {} nanoversion sparse clones in {}, {} git full clones in {}. Each agent edits files in its own top-level directory, so neither system sees content conflicts; git agents retry pushes rejected as non-fast-forward.",
                    measure::ratio(git_p50, nv_p50),
                    measure::ratio(agents::SCION_BEFORE_MINUTES, agents::SCION_AFTER_MINUTES),
                    options.agents,
                    measure::ms(nv_run.setup_ms),
                    options.agents,
                    measure::ms(git_run.setup_ms)
                ));
                let per_thousand = |run: &agents::AgentRun| run.server_cpu_ms as f64 * 1000.0 / run.changes.max(1) as f64;
                resources.row(vec![
                    format!("1,000 agent changes ({} agents, full loop)", options.agents),
                    measure::ms(per_thousand(&nv_run)),
                    measure::ms(per_thousand(git_run)),
                    measure::ratio(per_thousand(git_run), per_thousand(&nv_run)),
                    format!("serve {}", measure::bytes(server.peak_rss_kb() * 1024)),
                    "see checkout rows".to_string(),
                ]);
            }
            tables.entry(6).or_default().push(table);
        }
    }

    if options.has("cost") {
        let mut table = Table::new("4. Commit cost against history depth and repository size", &cost::COLUMNS);
        for row in cost::sweep(
            open_store(&options.store)?,
            options.seed,
            options.files,
            &options.depths,
            options.cost_ops,
        )? {
            table.row(row.cells());
        }
        for &size in &options.sizes {
            if size == options.files && options.depths.contains(&options.cost_depth) {
                continue;
            }
            for row in cost::sweep(
                open_store(&options.store)?,
                options.seed,
                size,
                &[options.cost_depth],
                options.cost_ops,
            )? {
                table.row(row.cells());
            }
        }
        table.note(format!(
            "{} commit+land operations of 1 to 5 edited files on the head of main per row, in-process over {} wrapped in a counting store. Gets and puts per change stay flat while history and size grow: cost follows the change, as Scion requires.",
            options.cost_ops, options.store
        ));
        tables.entry(4).or_default().push(table);
    }

    if options.has("scale") {
        tables.entry(8).or_default().extend(scale_section(&options, &work)?);
    }
    if options.has("fleet") {
        let binary = procs::sibling("nv-server")?;
        tables.entry(11).or_default().push(fleet::run(&fleet::FleetPlan {
            seed: options.seed,
            files: options.files,
            history: options.history,
            servers: &options.fleet_servers,
            agents: &options.fleet_agents,
            seconds: options.seconds,
            binary: &binary,
            work: &work,
            store: options.fleet_store.as_deref(),
            urls: &options.fleet_urls,
            build: options.fleet_build,
            workloads: &options.fleet_workloads,
            start_at_ms: options.fleet_start_at,
            json: options.json,
            label: &options.fleet_label,
            server_args: &options.fleet_server_args,
            route_any: options.fleet_route_any,
        })?);
    }
    if options.has("hash") {
        tables.entry(13).or_default().push(hash::run(options.seed));
    }
    if options.has("fanout") {
        let binary = procs::sibling("nv-server")?;
        tables.entry(12).or_default().push(fanout::run(&fanout::FanoutPlan {
            seed: options.seed,
            files: options.files,
            history: options.history,
            daemons: &options.fanout_daemons,
            rounds: options.fanout_rounds,
            round_lands: options.round_lands,
            binary: &binary,
            work: &work,
        })?);
    }
    if !build.rows.is_empty() {
        tables.entry(1).or_default().push(build);
    }
    if !land_table.rows.is_empty() {
        land_table.note(format!(
            "Each agent loops for {} s: read 1 to 3 random files at its previous base (always stale by at least its own last land), rewrite one line in each, then commit and land in one call; the server rebases onto main and compare-and-swaps. Lands/day extrapolates the measured rate over 86,400 s. CPU is the whole bench process in-process, and nv-server serve over HTTP.",
            options.seconds
        ));
        tables.entry(2).or_default().push(land_table);
    }
    if options.has("rebase") {
        tables.entry(3).or_default().push(rebase_table(&rebases, &options));
    }
    if !resources.rows.is_empty() {
        resources.note("git server peak RSS is sampled every 5 ms over git daemon's children. nanoversion's serve RSS includes the whole repository when the server runs over the memory store; over dir:, S3 or Postgres it holds none of it.".to_string());
        tables.entry(7).or_default().push(resources);
    }
    let command = format!("nanoversion-bench {}", args.join(" "));
    let mut out = String::new();
    if options.markdown {
        out.push_str(&format!(
            "Measured on commit {} with `{}` on {}, in {:.0} s.\n\n",
            head_commit(),
            command.trim(),
            machine,
            started.elapsed().as_secs_f64()
        ));
    } else {
        out.push_str(&format!("{}\nmachine: {machine}\ncommit: {}\n\n", command.trim(), head_commit()));
    }
    for table in tables.values().flatten() {
        out.push_str(&table.render(options.markdown));
    }
    print!("{out}");
    Ok(())
}
