use crate::Fallible;
use crate::measure;
use nanoversion_http::{Client, ClientConfig};
use std::collections::BTreeMap;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

pub const START_WAIT_MS: u64 = 300_000;
pub const START_POLL_MS: u64 = 20;
pub const SETTLE_WAIT_MS: u64 = 5_000;
pub const STOP_WAIT_MS: u64 = 120_000;
pub const STOP_POLL_MS: u64 = 5;
const SIGTERM: i32 = 15;

unsafe extern "C" {
    fn kill(pid: i32, signum: i32) -> i32;
}

fn ps_field(pid: u32, field: &str) -> Option<String> {
    let output = Command::new("ps")
        .args(["-o", field, "-p"])
        .arg(pid.to_string())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (output.status.success() && !text.is_empty()).then_some(text)
}

fn ps_cpu_ms(pid: u32) -> Option<u64> {
    let text = ps_field(pid, "time=")?;
    let (clock, seconds) = text.rsplit_once(':').unwrap_or(("", &text));
    let seconds: f64 = seconds.parse().ok()?;
    let mut minutes = 0u64;
    for part in clock.split(':').filter(|part| !part.is_empty()) {
        minutes = minutes * 60 + part.parse::<u64>().ok()?;
    }
    Some(minutes * 60_000 + (seconds * 1000.0).round() as u64)
}

pub struct Process {
    child: Child,
    pub pid: u32,
    pub url: String,
}

impl Process {
    pub fn cpu_ms(&self) -> u64 {
        measure::cpu_ms(&self.pid.to_string())
            .ok()
            .or_else(|| ps_cpu_ms(self.pid))
            .unwrap_or(0)
    }

    pub fn rss_kb(&self) -> u64 {
        match measure::rss_kb(&self.pid.to_string()) {
            0 => ps_field(self.pid, "rss=").and_then(|text| text.parse().ok()).unwrap_or(0),
            kb => kb,
        }
    }

    pub fn peak_rss_kb(&self) -> u64 {
        measure::peak_rss_kb(&self.pid.to_string())
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        assert!(self.pid > 0 && self.pid <= i32::MAX as u32);
        if let Ok(None) = self.child.try_wait() {
            unsafe { kill(self.pid as i32, SIGTERM) };
            let deadline = Instant::now() + Duration::from_millis(STOP_WAIT_MS);
            while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(STOP_POLL_MS));
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

pub fn free_port() -> Fallible<u16> {
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|error| format!("bind a free port: {error}"))?;
    Ok(listener.local_addr().map_err(|error| format!("local addr: {error}"))?.port())
}

fn wait_until(name: &str, ready: &dyn Fn() -> bool) -> Fallible<()> {
    let start = Instant::now();
    while start.elapsed() < Duration::from_millis(START_WAIT_MS) {
        if ready() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(START_POLL_MS));
    }
    Err(format!("{name} did not come up within {START_WAIT_MS} ms"))
}

fn spawn(name: &str, command: &mut Command, log: &Path) -> Fallible<Child> {
    let log = std::fs::File::create(log).map_err(|error| format!("create {}: {error}", log.display()))?;
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log)
        .spawn()
        .map_err(|error| format!("spawn {name}: {error}"))
}

pub fn nv_server(binary: &Path, name: &str, args: &[String], work: &Path) -> Fallible<Process> {
    nv_server_at(binary, name, args, work, free_port()?)
}

pub fn nv_server_at(binary: &Path, name: &str, args: &[String], work: &Path, port: u16) -> Fallible<Process> {
    let url = format!("http://127.0.0.1:{port}");
    let mut command = Command::new(binary);
    command.args(args).arg("--listen").arg(format!("127.0.0.1:{port}"));
    let child = spawn(name, &mut command, &work.join(format!("{name}.log")))?;
    let process = Process {
        pid: child.id(),
        child,
        url: url.clone(),
    };
    let client = Client::new(&url, ClientConfig::standard()).map_err(|error| format!("{error:?}"))?;
    wait_until(name, &|| client.get("/v1/health").is_ok_and(|response| response.status == 200))?;
    Ok(process)
}

pub fn stats(url: &str) -> Fallible<BTreeMap<String, u64>> {
    let mut client = Client::new(url, ClientConfig::standard()).map_err(|error| format!("{error:?}"))?;
    if let Ok(token) = std::env::var("NV_TOKEN")
        && !token.is_empty()
    {
        client = client.with_authorization(format!("Bearer {token}"));
    }
    let response = client.get("/v1/stats").map_err(|error| format!("stats {url}: {error:?}"))?;
    let text = String::from_utf8_lossy(&response.body).to_string();
    Ok(text
        .lines()
        .filter_map(|line| {
            let (key, value) = line.split_once(' ')?;
            Some((key.to_string(), value.trim().parse::<u64>().ok()?))
        })
        .collect())
}

pub fn git_daemon(root: &Path, work: &Path) -> Fallible<Process> {
    let port = free_port()?;
    let exec_path = run(Command::new("git").arg("--exec-path"), "git --exec-path")?;
    let exec_path = PathBuf::from(String::from_utf8_lossy(&exec_path.stdout).trim());
    let mut command = Command::new(exec_path.join("git-daemon"));
    command
        .arg("--reuseaddr")
        .arg("--export-all")
        .arg("--enable=receive-pack")
        .arg("--listen=127.0.0.1")
        .arg(format!("--port={port}"))
        .arg(format!("--base-path={}", root.display()))
        .arg(root);
    let child = spawn("git-daemon", &mut command, &work.join("git-daemon.log"))?;
    let process = Process {
        pid: child.id(),
        child,
        url: format!("git://127.0.0.1:{port}"),
    };
    wait_until("git daemon", &|| TcpStream::connect(("127.0.0.1", port)).is_ok())?;
    Ok(process)
}

pub fn run(command: &mut Command, what: &str) -> Fallible<Output> {
    let output = command.output().map_err(|error| format!("{what}: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "{what}: {}\n{}{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(output)
}

pub fn git(directory: &Path) -> Command {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(directory)
        .args(["-c", "user.name=bench", "-c", "user.email=bench@example.com", "-c", "gc.auto=0"])
        .args(["-c", "advice.detachedHead=false", "-c", "core.fsync=none"])
        .env("GIT_TERMINAL_PROMPT", "0");
    command
}

pub fn sibling(name: &str) -> Fallible<PathBuf> {
    let exe = std::env::current_exe().map_err(|error| format!("current exe: {error}"))?;
    let path = exe.parent().ok_or("exe has no directory")?.join(name);
    if !path.exists() {
        return Err(format!("{} not built: cargo build --release -p {name}", path.display()));
    }
    Ok(path)
}

pub fn settle(root: u32) {
    let start = Instant::now();
    while measure::has_descendants(u64::from(root)) && start.elapsed() < Duration::from_millis(SETTLE_WAIT_MS) {
        std::thread::sleep(Duration::from_millis(START_POLL_MS));
    }
}

pub fn count_files(directory: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return 0;
    };
    let mut total = 0;
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name == ".git" || name == ".nv" {
            continue;
        }
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => total += count_files(&entry.path()),
            Ok(_) => total += 1,
            Err(_) => {}
        }
    }
    total
}

pub fn directory_bytes(path: &Path, suffix: &str) -> u64 {
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(suffix))
        .filter_map(|entry| entry.metadata().ok())
        .map(|metadata| metadata.len())
        .sum()
}
