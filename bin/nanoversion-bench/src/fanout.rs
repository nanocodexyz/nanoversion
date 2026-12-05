use crate::Fallible;
use crate::api::REF_MAIN;
use crate::fleet;
use crate::lands::land_random;
use crate::measure;
use crate::plan::{Rng, mix, top_directory};
use crate::procs::{self, Process};
use crate::report::Table;
use nanoversion_core::{EntryKind, Hash, Namespace, Tree};
use nanoversion_protocol::{RemoteConfig, RemoteRepo};
use std::path::Path;
use std::time::Instant;

pub const TREE_ENTRIES_MAX: u64 = 1 << 20;
pub const DAEMON_WORKERS: u64 = 4;
pub const DAEMON_BYTES_MAX: u64 = 1 << 30;
pub const CACHE_BYTES_MAX: u64 = 8 << 30;

pub struct FanoutPlan<'a> {
    pub seed: u64,
    pub files: u64,
    pub history: u64,
    pub daemons: &'a [u64],
    pub rounds: u64,
    pub round_lands: u64,
    pub binary: &'a Path,
    pub work: &'a Path,
}

fn refused<T: std::fmt::Debug>(error: T) -> String {
    format!("{error:?}")
}

fn connect(url: &str) -> Fallible<RemoteRepo> {
    RemoteRepo::connect(url, RemoteConfig::standard()).map_err(refused)
}

fn trees(objects: &RemoteRepo, hashes: &[Hash]) -> Fallible<Vec<Tree>> {
    let wants: Vec<(Namespace, Hash)> = hashes.iter().map(|hash| (Namespace::Tree, *hash)).collect();
    objects
        .objects(&wants)
        .map_err(refused)?
        .into_iter()
        .map(|found| {
            let bytes = found.ok_or("fanout: tree missing")?;
            Tree::decode(&bytes, TREE_ENTRIES_MAX).ok_or_else(|| "fanout: tree does not decode".to_string())
        })
        .collect()
}

fn fetch_sparse(server: &RemoteRepo, objects: &RemoteRepo, head: &Hash, directory: &str) -> Fallible<u64> {
    let mut level = vec![server.root_tree(head).map_err(refused)?];
    for name in directory.split('/') {
        let tree = trees(objects, &level)?.pop().ok_or("fanout: no tree")?;
        let entry = tree.find(name).ok_or_else(|| format!("fanout: {directory} missing"))?;
        level = vec![entry.hash];
    }
    let mut blobs = Vec::new();
    let mut fetched = 0u64;
    while !level.is_empty() {
        let mut next = Vec::new();
        for tree in trees(objects, &level)? {
            for entry in tree.entries {
                match entry.kind {
                    EntryKind::Directory => next.push(entry.hash),
                    EntryKind::File(_) => blobs.push((Namespace::Blob, entry.hash)),
                }
            }
        }
        fetched += level.len() as u64;
        level = next;
    }
    let found = objects.objects(&blobs).map_err(refused)?;
    if found.iter().any(Option::is_none) {
        return Err("fanout: blob missing".to_string());
    }
    Ok(fetched + found.len() as u64)
}

#[derive(Clone, Copy, Default)]
struct Tally {
    hits: u64,
    misses: u64,
    upstream_bytes: u64,
}

fn tally(processes: &[&Process]) -> Fallible<Tally> {
    let mut total = Tally::default();
    for process in processes {
        let stats = procs::stats(&process.url)?;
        let value = |name: &str| stats.get(name).copied().unwrap_or(0);
        total.hits += value("hits") + value("coalesced");
        total.misses += value("misses");
        total.upstream_bytes += value("upstream_bytes");
    }
    Ok(total)
}

fn since(after: Tally, before: Tally) -> Tally {
    Tally {
        hits: after.hits - before.hits,
        misses: after.misses - before.misses,
        upstream_bytes: after.upstream_bytes - before.upstream_bytes,
    }
}

fn rate(tally: Tally) -> String {
    let total = tally.hits + tally.misses;
    match total {
        0 => "n/a".to_string(),
        _ => format!("{:.2}%", tally.hits as f64 * 100.0 / total as f64),
    }
}

fn start_daemons(plan: &FanoutPlan, cache: &Process, count: u64) -> Fallible<Vec<Process>> {
    (0..count)
        .map(|index| {
            let directory = plan.work.join(format!("fanout-daemon{index}"));
            let _ = std::fs::remove_dir_all(&directory);
            procs::nv_server(
                plan.binary,
                &format!("fanout-daemon{index}"),
                &[
                    "daemon".to_string(),
                    "--upstream".to_string(),
                    cache.url.clone(),
                    "--dir".to_string(),
                    directory.display().to_string(),
                    "--bytes-max".to_string(),
                    DAEMON_BYTES_MAX.to_string(),
                    "--workers".to_string(),
                    DAEMON_WORKERS.to_string(),
                ],
                plan.work,
            )
        })
        .collect()
}

pub const COLUMNS: [&str; 8] = [
    "daemons behind one cache",
    "tier",
    "requests (all rounds)",
    "misses",
    "hit rate (all rounds)",
    "hit rate after the cold round",
    "bytes from upstream",
    "node sparse fetch p50 (warm rounds)",
];

fn round(server: &Process, daemons: &[Process], directory: &str) -> Fallible<Vec<f64>> {
    let head = connect(&server.url)?.get_ref(REF_MAIN).map_err(refused)?.ok_or("fanout: no main")?;
    let results: Vec<Fallible<f64>> = std::thread::scope(|scope| {
        let handles: Vec<_> = daemons
            .iter()
            .map(|daemon| {
                scope.spawn(move || {
                    let begin = Instant::now();
                    fetch_sparse(&connect(&server.url)?, &connect(&daemon.url)?, &head, directory)?;
                    Ok(begin.elapsed().as_secs_f64() * 1000.0)
                })
            })
            .collect();
        handles.into_iter().map(|handle| handle.join().expect("node thread")).collect()
    });
    results.into_iter().collect()
}

fn rows(plan: &FanoutPlan, server: &Process, count: u64, table: &mut Table) -> Fallible<()> {
    let cache = procs::nv_server(
        plan.binary,
        &format!("fanout-cache{count}"),
        &["cache", "--upstream", &server.url, "--bytes-max", &CACHE_BYTES_MAX.to_string()].map(str::to_string),
        plan.work,
    )?;
    let daemons = start_daemons(plan, &cache, count)?;
    let daemon_refs: Vec<&Process> = daemons.iter().collect();
    let directory = top_directory(0);
    let api = connect(&server.url)?;
    let mut rng = Rng::new(mix(plan.seed, 0xFA17 + count));
    let started = [tally(&daemon_refs)?, tally(&[&cache])?];
    let served_before = procs::stats(&server.url)?.get("served_objects").copied().unwrap_or(0);
    let mut cold = started;
    let mut warm = Vec::new();
    for index in 0..plan.rounds {
        for _ in 0..plan.round_lands {
            land_random(&api, &mut rng, plan.seed, plan.files, "fanout round")?;
        }
        let walls = round(server, &daemons, &directory)?;
        if index == 0 {
            cold = [tally(&daemon_refs)?, tally(&[&cache])?];
        } else {
            warm.extend(walls);
        }
        eprintln!("fanout: {count} daemons, round {index} done");
    }
    let ended = [tally(&daemon_refs)?, tally(&[&cache])?];
    let warm = measure::sorted(warm);
    for (slot, name) in [
        (0, format!("daemon (one per node, {count})")),
        (1, "cache (regional, 1)".to_string()),
    ] {
        let all = since(ended[slot], started[slot]);
        let steady = since(ended[slot], cold[slot]);
        table.row(vec![
            count.to_string(),
            name,
            measure::count(all.hits + all.misses),
            measure::count(all.misses),
            rate(all),
            rate(steady),
            measure::bytes(all.upstream_bytes),
            measure::ms(measure::percentile(&warm, 0.5)),
        ]);
    }
    let served = procs::stats(&server.url)?.get("served_objects").copied().unwrap_or(0) - served_before;
    table.row(vec![
        count.to_string(),
        "authoritative server".to_string(),
        measure::count(served),
        "n/a".to_string(),
        "n/a".to_string(),
        "n/a".to_string(),
        "n/a".to_string(),
        measure::ms(measure::percentile(&warm, 0.5)),
    ]);
    Ok(())
}

pub fn run(plan: &FanoutPlan) -> Fallible<Table> {
    let root = plan.work.join("fanout-repo");
    let _ = std::fs::remove_dir_all(&root);
    let url = format!("log:{}", root.display());
    fleet::build_repository(plan.seed, plan.files, plan.history, &url)?;
    let server = procs::nv_server(
        plan.binary,
        "fanout-serve",
        &["serve", "--store", &url].map(str::to_string),
        plan.work,
    )?;
    let mut table = Table::new("12. Tier fan-out: 1 server ← 1 regional cache ← N node daemons", &COLUMNS);
    for &count in plan.daemons {
        rows(plan, &server, count, &mut table)?;
    }
    table.note(format!(
        "Each node is a daemon process (nv-server daemon, {DAEMON_WORKERS} workers, on-disk cache) and one thread that fetches the sparse checkout of {}/ at the head of main through it: the trees from the root down, then every blob, in batched object requests. {} rounds with {} new lands on main before each. Coalesced in-flight requests count as hits. The cache misses once per new object and hits for every other node that asks for it, so its hit rate after the cold round is about 1 - 1/nodes; the server serves each object once per cache.",
        top_directory(0),
        plan.rounds,
        plan.round_lands
    ));
    Ok(table)
}
