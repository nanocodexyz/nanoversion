use crate::Fallible;
use crate::api::Api;
use crate::lands::land_random;
use crate::measure::{self, PeakSampler};
use crate::plan::{Rng, mix, top_directory};
use crate::procs::{self, Process, git, run};
use crate::report::Table;
use nanoversion_core::{Change, Namespace};
use nanoversion_protocol::{RemoteConfig, RemoteRepo};
use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::time::Instant;

pub struct Fetch {
    pub wall_ms: f64,
    pub files: u64,
    pub objects: u64,
    pub bytes: u64,
    pub server_cpu_ms: u64,
    pub client_cpu_ms: u64,
    pub peak_rss_kb: u64,
    pub upstream: String,
}

pub const COLUMNS: [&str; 10] = [
    "system",
    "checkout",
    "wall",
    "files",
    "objects to client",
    "bytes to client",
    "upstream traffic and CPU per tier",
    "server-side CPU",
    "client CPU",
    "server peak RSS",
];

impl Fetch {
    pub fn cells(&self, system: &str, checkout: &str) -> Vec<String> {
        vec![
            system.to_string(),
            checkout.to_string(),
            measure::ms(self.wall_ms),
            measure::count(self.files),
            measure::count(self.objects),
            measure::bytes(self.bytes),
            self.upstream.clone(),
            measure::ms(self.server_cpu_ms as f64),
            measure::ms(self.client_cpu_ms as f64),
            measure::bytes(self.peak_rss_kb * 1024),
        ]
    }
}

pub struct Tiers<'a> {
    pub server: &'a Process,
    pub cache: Process,
    pub daemon: Process,
}

impl Tiers<'_> {
    fn all(&self) -> [&Process; 3] {
        [self.server, &self.cache, &self.daemon]
    }
}

fn served(url: &str) -> Fallible<(u64, u64)> {
    let stats = procs::stats(url)?;
    Ok((
        stats.get("served_objects").copied().unwrap_or(0),
        stats.get("served_bytes").copied().unwrap_or(0),
    ))
}

fn cpu_total(processes: &[&Process]) -> u64 {
    processes.iter().map(|process| process.cpu_ms()).sum()
}

fn self_cpu() -> u64 {
    measure::cpu_ms("self").unwrap_or(0)
}

fn fresh(directory: &Path) -> Fallible<()> {
    if directory.exists() {
        std::fs::remove_dir_all(directory).map_err(|error| format!("remove {}: {error}", directory.display()))?;
    }
    Ok(())
}

fn parse_clone(text: &str) -> (u64, u64, u64) {
    let number_before = |marker: &str| -> u64 {
        text.split(marker)
            .next()
            .and_then(|head| head.split(|c: char| !c.is_ascii_digit()).rfind(|part| !part.is_empty()))
            .and_then(|digits| digits.parse().ok())
            .unwrap_or(0)
    };
    let bytes = text
        .rsplit_once('(')
        .and_then(|(_, rest)| rest.split(' ').next())
        .and_then(|digits| digits.parse().ok())
        .unwrap_or(0);
    (number_before(" files"), number_before(" objects"), bytes)
}

fn verify_clean_clone(nv: &Path, directory: &Path, expected_files: u64) -> Fallible<()> {
    let mut command = Command::new(nv);
    command.arg("status").current_dir(directory);
    let output = run(&mut command, "nv status after clone")?;
    let text = String::from_utf8_lossy(&output.stdout);
    if text.trim() != "clean" && !text.trim().is_empty() {
        return Err(format!("nv status after clone reported changes: {}", text.trim()));
    }
    let index_text = std::fs::read_to_string(directory.join(".nv/index")).map_err(|error| format!("read .nv/index: {error}"))?;
    let indexed = index_text.lines().filter(|line| !line.is_empty()).count() as u64;
    if indexed != expected_files {
        return Err(format!(".nv/index has {indexed} entries, expected {expected_files}"));
    }
    Ok(())
}

pub fn nv_clone(nv: &Path, tiers: &Tiers, objects_url: &str, directory: &Path, sparse: Option<&str>) -> Fallible<Fetch> {
    fresh(directory)?;
    let before: Vec<(u64, u64)> = [&tiers.server.url, &tiers.cache.url, &tiers.daemon.url]
        .iter()
        .map(|url| served(url))
        .collect::<Fallible<_>>()?;
    let cpu_before: Vec<u64> = tiers.all().iter().map(|process| process.cpu_ms()).collect();
    let client_before = self_cpu();
    let mut command = Command::new(nv);
    command
        .arg("clone")
        .arg(&tiers.server.url)
        .arg(directory)
        .arg("--objects")
        .arg(objects_url);
    if let Some(sparse) = sparse {
        command.arg("--sparse").arg(sparse);
    }
    let start = Instant::now();
    let output = run(&mut command, "nv clone")?;
    let wall_ms = start.elapsed().as_secs_f64() * 1000.0;
    let client_cpu_ms = self_cpu() - client_before;
    let cpu: Vec<u64> = tiers
        .all()
        .iter()
        .zip(&cpu_before)
        .map(|(process, before)| process.cpu_ms() - before)
        .collect();
    let server_cpu_ms = cpu.iter().sum();
    let after: Vec<(u64, u64)> = [&tiers.server.url, &tiers.cache.url, &tiers.daemon.url]
        .iter()
        .map(|url| served(url))
        .collect::<Fallible<_>>()?;
    let (files, objects, bytes) = parse_clone(&String::from_utf8_lossy(&output.stdout));
    verify_clean_clone(nv, directory, files)?;
    let delta = |index: usize| after[index].1 - before[index].1;
    let files_per_s = if wall_ms > 0.0 {
        (files as f64 / (wall_ms / 1000.0)).round() as u64
    } else {
        0
    };
    Ok(Fetch {
        wall_ms,
        files,
        objects,
        bytes,
        server_cpu_ms,
        client_cpu_ms,
        peak_rss_kb: tiers.all().iter().map(|process| process.peak_rss_kb()).max().unwrap_or(0),
        upstream: format!(
            "{} files/s; cache→daemon {}, server→cache {}; CPU serve {}, cache {}, daemon {}",
            measure::count(files_per_s),
            measure::bytes(delta(1)),
            measure::bytes(delta(0)),
            measure::ms(cpu[0] as f64),
            measure::ms(cpu[1] as f64),
            measure::ms(cpu[2] as f64)
        ),
    })
}

pub fn nv_ci_diff(tiers: &Tiers) -> Fallible<Fetch> {
    let server = RemoteRepo::connect(&tiers.server.url, RemoteConfig::standard()).map_err(|error| format!("{error:?}"))?;
    let objects = RemoteRepo::connect(&tiers.daemon.url, RemoteConfig::standard()).map_err(|error| format!("{error:?}"))?;
    let cpu_before = cpu_total(&tiers.all());
    let start = Instant::now();
    let head = server.head()?.ok_or("main has no changeset")?;
    let parent = server
        .changeset(&head)
        .map_err(|error| format!("{error:?}"))?
        .first_parent()
        .ok_or("head has no parent")?;
    let base = server
        .merge_base(&head, &parent)
        .map_err(|error| format!("{error:?}"))?
        .ok_or("no merge base")?;
    let changes = server.diff(&base, &head).map_err(|error| format!("{error:?}"))?;
    let wants: Vec<(Namespace, nanoversion_core::Hash)> = changes
        .iter()
        .filter_map(|change| match change {
            Change::Put { blob, .. } => Some((Namespace::Blob, *blob)),
            Change::Delete { .. } => None,
        })
        .collect();
    let blobs = objects.objects(&wants).map_err(|error| format!("{error:?}"))?;
    let wall_ms = start.elapsed().as_secs_f64() * 1000.0;
    let listing = nanoversion_protocol::wire::encode_changes(&changes).len() as u64;
    let blob_bytes: u64 = blobs.iter().map(|blob| blob.as_ref().map_or(0, |bytes| bytes.len() as u64)).sum();
    Ok(Fetch {
        wall_ms,
        files: changes.len() as u64,
        objects: 1 + blobs.len() as u64,
        bytes: listing + blob_bytes,
        server_cpu_ms: cpu_total(&tiers.all()) - cpu_before,
        client_cpu_ms: 0,
        peak_rss_kb: tiers.server.peak_rss_kb(),
        upstream: "merge base + diff API, blobs via daemon".to_string(),
    })
}

fn pack_bytes(clone: &Path) -> u64 {
    procs::directory_bytes(&clone.join(".git/objects/pack"), ".pack")
}

fn packed_objects(clone: &Path) -> u64 {
    let Ok(output) = run(git(clone).args(["count-objects", "-v"]), "git count-objects") else {
        return 0;
    };
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| line.strip_prefix("in-pack: ")?.trim().parse().ok())
        .unwrap_or(0)
}

pub fn git_fetch(daemon: &Process, clone: &Path, commands: &[Vec<String>], what: &str) -> Fallible<Fetch> {
    fresh(clone)?;
    let cpu_before = daemon.cpu_ms();
    let client_before = self_cpu();
    let sampler = PeakSampler::start(daemon.pid);
    let start = Instant::now();
    for arguments in commands {
        let directory = if arguments.first().is_some_and(|first| first == "clone") {
            Path::new(".")
        } else {
            clone
        };
        run(git(directory).args(arguments), what)?;
    }
    let wall_ms = start.elapsed().as_secs_f64() * 1000.0;
    procs::settle(daemon.pid);
    let peak_rss_kb = sampler.finish();
    let client_cpu_ms = self_cpu() - client_before;
    let server_cpu_ms = daemon.cpu_ms() - cpu_before;
    Ok(Fetch {
        wall_ms,
        files: procs::count_files(clone),
        objects: packed_objects(clone),
        bytes: pack_bytes(clone),
        server_cpu_ms,
        client_cpu_ms,
        peak_rss_kb,
        upstream: "none (no cache tier)".to_string(),
    })
}

pub fn git_commands(url: &str, clone: &Path, kind: &str, sparse: &str) -> Vec<Vec<String>> {
    let clone = clone.display().to_string();
    let strings = |list: &[&str]| list.iter().map(|text| text.to_string()).collect::<Vec<String>>();
    match kind {
        "full" => vec![strings(&["clone", "-q", url, &clone])],
        "sparse" => vec![
            strings(&["clone", "-q", "--filter=blob:none", "--sparse", url, &clone]),
            strings(&["sparse-checkout", "set", sparse]),
        ],
        _ => vec![
            strings(&["clone", "-q", "--filter=blob:none", "--no-checkout", "--depth", "2", url, &clone]),
            strings(&["diff", "HEAD~1", "HEAD"]),
        ],
    }
}

fn tier_counts(url: &str) -> Fallible<(u64, u64, u64)> {
    let stats: BTreeMap<String, u64> = procs::stats(url)?;
    let get = |key: &str| stats.get(key).copied().unwrap_or(0);
    Ok((get("hits"), get("misses"), get("coalesced")))
}

fn rate(hits: u64, misses: u64) -> String {
    if hits + misses == 0 {
        return "n/a".to_string();
    }
    format!("{:.2}%", hits as f64 * 100.0 / (hits + misses) as f64)
}

pub struct HitPlan<'a> {
    pub nv: &'a Path,
    pub server: &'a Process,
    pub cache: &'a Process,
    pub nodes: &'a [Process],
    pub rounds: u64,
    pub round_lands: u64,
    pub seed: u64,
    pub files: u64,
    pub work: &'a Path,
}

pub fn hit_rates(plan: &HitPlan) -> Fallible<Table> {
    assert!(plan.rounds >= 2 && !plan.nodes.is_empty());
    let api = RemoteRepo::connect(&plan.server.url, RemoteConfig::standard()).map_err(|error| format!("{error:?}"))?;
    let mut rng = Rng::new(mix(plan.seed, 0x417));
    let sparse = top_directory(0);
    let mut first: Option<Vec<(u64, u64, u64)>> = None;
    let mut wall = Vec::new();
    let snapshot = || -> Fallible<Vec<(u64, u64, u64)>> {
        let mut counts = vec![tier_counts(&plan.cache.url)?];
        for node in plan.nodes {
            counts.push(tier_counts(&node.url)?);
        }
        Ok(counts)
    };
    let start = snapshot()?;
    for round in 0..plan.rounds {
        for _ in 0..plan.round_lands {
            land_random(&api, &mut rng, plan.seed, plan.files, "ci round")?;
        }
        for (index, node) in plan.nodes.iter().enumerate() {
            let directory = plan.work.join(format!("node{index}"));
            fresh(&directory)?;
            let begin = Instant::now();
            run(
                Command::new(plan.nv)
                    .arg("clone")
                    .arg(&plan.server.url)
                    .arg(&directory)
                    .arg("--objects")
                    .arg(&node.url)
                    .arg("--sparse")
                    .arg(&sparse),
                "nv clone on a node",
            )?;
            if round > 0 {
                wall.push(begin.elapsed().as_secs_f64() * 1000.0);
            }
            fresh(&directory)?;
        }
        if round == 0 {
            first = Some(snapshot()?);
        }
    }
    let end = snapshot()?;
    let first = first.expect("first round ran");
    let sum = |counts: &[(u64, u64, u64)], from: &[(u64, u64, u64)], range: std::ops::Range<usize>| {
        range.fold((0, 0, 0), |total, index| {
            (
                total.0 + counts[index].0 - from[index].0,
                total.1 + counts[index].1 - from[index].1,
                total.2 + counts[index].2 - from[index].2,
            )
        })
    };
    let nodes = plan.nodes.len();
    let mut table = Table::new(
        "5b. Cache hit rate per tier",
        &[
            "tier",
            "instances",
            "hits (all rounds)",
            "misses",
            "hit rate (all rounds)",
            "hit rate after the cold round",
        ],
    );
    for (name, range, instances) in [("daemon (per node)", 1..nodes + 1, nodes), ("cache (regional)", 0..1, 1)] {
        let all = sum(&end, &start, range.clone());
        let steady = sum(&end, &first, range);
        table.row(vec![
            name.to_string(),
            instances.to_string(),
            measure::count(all.0 + all.2),
            measure::count(all.1),
            rate(all.0 + all.2, all.1),
            rate(steady.0 + steady.2, steady.1),
        ]);
    }
    let wall = measure::sorted(wall);
    table.note(format!(
        "{} nodes each run a CI sparse checkout of {sparse}/ at the head of main in each of {} rounds, with {} new lands before every round. Warm checkout p50 {}. Coalesced in-flight requests count as hits. A tier's hit rate after its cold round is 1 - new objects / requested objects, so it rises with the number of clients behind it.",
        nodes,
        plan.rounds,
        plan.round_lands,
        measure::ms(measure::percentile(&wall, 0.5))
    ));
    Ok(table)
}
