use crate::Fallible;
use crate::measure;
use crate::plan::{Rng, mix, rewrite_line, top_directory};
use crate::procs::{Process, git, run};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

pub const READS_PER_CHANGE: u64 = 3;
pub const PUSH_ATTEMPTS_MAX: u64 = 30;
pub const SCION_BEFORE_MINUTES: f64 = 34.0;
pub const SCION_AFTER_MINUTES: f64 = 3.7;

#[derive(Default)]
struct Phases {
    total: Vec<f64>,
    sync: f64,
    edit: f64,
    commit: f64,
    land: f64,
    retries: u64,
    gave_up: u64,
}

pub struct AgentRun {
    pub agents: u64,
    pub changes: u64,
    pub setup_ms: f64,
    pub wall_ms: f64,
    pub latencies_ms: Vec<f64>,
    pub sync_ms: f64,
    pub edit_ms: f64,
    pub commit_ms: f64,
    pub land_ms: f64,
    pub retries: u64,
    pub gave_up: u64,
    pub server_cpu_ms: u64,
}

pub const COLUMNS: [&str; 13] = [
    "system",
    "agents",
    "changes",
    "per change p50",
    "p99",
    "sync / pull",
    "read+edit",
    "commit",
    "land / push",
    "push retries",
    "gave up",
    "changes/s",
    "server CPU per change",
];

impl AgentRun {
    pub fn cells(&self, system: &str) -> Vec<String> {
        let changes = self.changes.max(1) as f64;
        vec![
            system.to_string(),
            self.agents.to_string(),
            measure::count(self.changes),
            measure::ms(measure::percentile(&self.latencies_ms, 0.5)),
            measure::ms(measure::percentile(&self.latencies_ms, 0.99)),
            measure::ms(self.sync_ms / changes),
            measure::ms(self.edit_ms / changes),
            measure::ms(self.commit_ms / changes),
            measure::ms(self.land_ms / changes),
            measure::count(self.retries),
            measure::count(self.gave_up),
            format!("{:.1}", self.changes as f64 * 1000.0 / self.wall_ms),
            measure::ms(self.server_cpu_ms as f64 / changes),
        ]
    }
}

fn files_under(directory: &Path, out: &mut Vec<PathBuf>) -> Fallible<()> {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(directory)
        .map_err(|error| format!("read {}: {error}", directory.display()))?
        .flatten()
        .map(|entry| entry.path())
        .collect();
    entries.sort();
    for entry in entries {
        if entry.is_dir() {
            files_under(&entry, out)?;
        } else {
            out.push(entry);
        }
    }
    Ok(())
}

fn elapsed_ms(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1000.0
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum System {
    Nanoversion,
    Git,
}

pub struct Setup<'a> {
    pub system: System,
    pub binary: &'a Path,
    pub server_url: &'a str,
    pub objects_url: &'a str,
    pub work: &'a Path,
    pub agents: u64,
    pub changes: u64,
    pub seed: u64,
    pub servers: &'a [&'a Process],
}

fn clone(setup: &Setup, agent: u64) -> Fallible<PathBuf> {
    let directory = setup.work.join(format!("agent{agent}"));
    if directory.exists() {
        std::fs::remove_dir_all(&directory).map_err(|error| format!("remove {}: {error}", directory.display()))?;
    }
    match setup.system {
        System::Nanoversion => {
            run(
                Command::new(setup.binary)
                    .arg("clone")
                    .arg(setup.server_url)
                    .arg(&directory)
                    .arg("--objects")
                    .arg(setup.objects_url)
                    .arg("--sparse")
                    .arg(top_directory(agent)),
                "nv clone for an agent",
            )?;
        }
        System::Git => {
            run(
                git(Path::new(".")).arg("clone").arg("-q").arg(setup.server_url).arg(&directory),
                "git clone for an agent",
            )?;
            run(git(&directory).args(["config", "pull.rebase", "true"]), "git config")?;
        }
    }
    Ok(directory)
}

fn nv(setup: &Setup, directory: &Path, agent: u64) -> Command {
    let mut command = Command::new(setup.binary);
    command.current_dir(directory).env("NV_AUTHOR", format!("agent{agent}"));
    command
}

fn one_change(
    setup: &Setup,
    directory: &Path,
    agent: u64,
    change: u64,
    area: &[PathBuf],
    rng: &mut Rng,
    phases: &mut Phases,
) -> Fallible<()> {
    let start = Instant::now();
    match setup.system {
        System::Nanoversion => run(nv(setup, directory, agent).arg("sync"), "nv sync").map(|_| ())?,
        System::Git => run(git(directory).args(["pull", "-q", "--rebase", "origin", "main"]), "git pull").map(|_| ())?,
    }
    let synced = Instant::now();
    let mut target = PathBuf::new();
    let mut old = Vec::new();
    for read in 0..READS_PER_CHANGE {
        let file = &area[rng.below(area.len() as u64) as usize];
        let bytes = std::fs::read(file).map_err(|error| format!("read {}: {error}", file.display()))?;
        if read == 0 {
            target = file.clone();
            old = bytes;
        }
    }
    let new = rewrite_line(&old, rng.next_u64(), &format!("// agent {agent} change {change}"));
    std::fs::write(&target, new).map_err(|error| format!("write {}: {error}", target.display()))?;
    let edited = Instant::now();
    let message = format!("agent {agent} change {change}");
    match setup.system {
        System::Nanoversion => run(nv(setup, directory, agent).args(["commit", "-m", &message]), "nv commit").map(|_| ())?,
        System::Git => run(git(directory).args(["commit", "-qam", &message]), "git commit").map(|_| ())?,
    }
    let committed = Instant::now();
    match setup.system {
        System::Nanoversion => run(nv(setup, directory, agent).arg("land"), "nv land").map(|_| ())?,
        System::Git => {
            let mut attempts = 0;
            loop {
                attempts += 1;
                let Err(error) = run(git(directory).args(["push", "-q", "origin", "HEAD:main"]), "git push") else {
                    break;
                };
                if !error.contains("[rejected]") && !error.contains("failed to update ref") {
                    return Err(error);
                }
                if attempts >= PUSH_ATTEMPTS_MAX {
                    phases.gave_up += 1;
                    run(git(directory).args(["fetch", "-q", "origin", "main"]), "git fetch after giving up")?;
                    run(
                        git(directory).args(["reset", "-q", "--hard", "FETCH_HEAD"]),
                        "git reset after giving up",
                    )?;
                    return Ok(());
                }
                phases.retries += 1;
                run(
                    git(directory).args(["pull", "-q", "--rebase", "origin", "main"]),
                    "git pull after a rejected push",
                )?;
            }
        }
    }
    let landed = Instant::now();
    let between = |from: Instant, to: Instant| to.duration_since(from).as_secs_f64() * 1000.0;
    phases.sync += between(start, synced);
    phases.edit += between(synced, edited);
    phases.commit += between(edited, committed);
    phases.land += between(committed, landed);
    phases.total.push(between(start, landed));
    Ok(())
}

fn agent(setup: &Setup, directory: &Path, agent: u64) -> Fallible<Phases> {
    let mut area = Vec::new();
    files_under(&directory.join(top_directory(agent)), &mut area)?;
    if area.is_empty() {
        return Err(format!("agent {agent} has no files in {}", top_directory(agent)));
    }
    let mut rng = Rng::new(mix(setup.seed ^ 0xA9E, agent));
    let mut phases = Phases::default();
    for change in 0..setup.changes {
        one_change(setup, directory, agent, change, &area, &mut rng, &mut phases)?;
    }
    Ok(phases)
}

pub fn run_agents(setup: &Setup) -> Fallible<AgentRun> {
    let start = Instant::now();
    let directories: Vec<Fallible<PathBuf>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..setup.agents).map(|index| scope.spawn(move || clone(setup, index))).collect();
        handles.into_iter().map(|handle| handle.join().expect("clone thread")).collect()
    });
    let directories: Vec<PathBuf> = directories.into_iter().collect::<Fallible<_>>()?;
    let setup_ms = elapsed_ms(start);
    let cpu_before: u64 = setup.servers.iter().map(|process| process.cpu_ms()).sum();
    let start = Instant::now();
    let results: Vec<Fallible<Phases>> = std::thread::scope(|scope| {
        let handles: Vec<_> = directories
            .iter()
            .enumerate()
            .map(|(index, directory)| scope.spawn(move || agent(setup, directory, index as u64)))
            .collect();
        handles.into_iter().map(|handle| handle.join().expect("agent thread")).collect()
    });
    let wall_ms = elapsed_ms(start);
    for server in setup.servers {
        crate::procs::settle(server.pid);
    }
    let server_cpu_ms = setup.servers.iter().map(|process| process.cpu_ms()).sum::<u64>() - cpu_before;
    let mut out = AgentRun {
        agents: setup.agents,
        changes: 0,
        setup_ms,
        wall_ms,
        latencies_ms: Vec::new(),
        sync_ms: 0.0,
        edit_ms: 0.0,
        commit_ms: 0.0,
        land_ms: 0.0,
        retries: 0,
        gave_up: 0,
        server_cpu_ms,
    };
    let mut latencies = Vec::new();
    for phases in results {
        let phases = phases?;
        latencies.extend(phases.total);
        out.sync_ms += phases.sync;
        out.edit_ms += phases.edit;
        out.commit_ms += phases.commit;
        out.land_ms += phases.land;
        out.retries += phases.retries;
        out.gave_up += phases.gave_up;
    }
    out.changes = latencies.len() as u64;
    out.latencies_ms = measure::sorted(latencies);
    for directory in directories {
        let _ = std::fs::remove_dir_all(directory);
    }
    Ok(out)
}
