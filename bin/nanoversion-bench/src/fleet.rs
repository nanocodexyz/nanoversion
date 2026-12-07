use crate::Fallible;
use crate::api;
use crate::lands::{AGENT_FILES_MAX, BACKOFF_MS_MAX, BACKOFF_MS_MIN};
use crate::layer::Layer;
use crate::measure;
use crate::plan::{Plan, RESERVED_FILES, Rng, TIME_BASE_MS, content, mix, path, rewrite_line};
use crate::procs::{self, Process};
use crate::report::Table;
use nanoversion_core::{Config, Hash, Kind, LandOutcome, Path as NvPath, RefStore, Refusal, Repo, StoreError};
use nanoversion_http::{Client, ClientConfig, Poller, connect_nonblocking, take_socket_error};
use nanoversion_protocol::{
    Edit, Limits, RemoteConfig, RemoteRepo, WriteBehind, WriteRequest, WriteResponse, Writers, decode_refusal, percent_encode, wire,
};
use std::collections::{BTreeSet, VecDeque};
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

pub const TEAM_REFS: u64 = 64;
pub const READ_BLOBS: u64 = 1024;
pub const ROW_GAP_S: u64 = 10;
pub const BUILD_WRITERS: u64 = 64;
pub const BUILD_QUEUE_PUTS_MAX: u64 = 1 << 16;
pub const WORKLOADS: [&str; 3] = ["hot", "team", "reads"];

const SERVER_EVENT_LOOPS_MIN: u64 = 2;
const SERVER_EVENT_LOOPS_MAX: u64 = 32;
const SERVER_WORKERS_LOCAL_MIN: u64 = 16;
const SERVER_WORKERS_LOCAL_MAX: u64 = 64;
const SERVER_WORKERS_REMOTE_MIN: u64 = 32;
const SERVER_WORKERS_REMOTE_MAX: u64 = 128;
const CONNS_IDLE_TIMEOUT_MS: u64 = 600_000;
const DRIVER_THREADS_MAX: u64 = 64;
const DRIVER_THREADS_LOCAL_MAX: u64 = 48;
const READ_PIPELINE_DEPTH_DEFAULT: usize = 16;
const READ_PIPELINE_DEPTH_MAX: usize = 64;
const READ_LATENCY_SAMPLE_MASK: u64 = 15;
const POLLER_EVENTS_MAX: usize = 4096;
const POLL_WAIT_MS: u64 = 5;
const READ_SCRATCH_BYTES: usize = 64 * 1024;
const READ_IN_BYTES_MIN: usize = 16 * 1024;
const CONNECT_WINDOW_PER_DRIVER: usize = 256;
const SOURCE_IP_CONNS_MAX: u64 = 20_000;
const DRAIN_GRACE_MS: u64 = 500;
const CONNS_SETTLE_MS: u64 = 200;
const CONNS_PROGRESS_STEP: u64 = 50_000;
const CONNS_RETRIES_MAX: u32 = 5;
const CONNS_PROBE_THREADS: u64 = 8;
const SERVER_STOP_WAIT_MS: u64 = 120_000;
const SERVER_STOP_POLL_MS: u64 = 5;
const SIGTERM: i32 = 15;

unsafe extern "C" {
    fn kill(pid: i32, signum: i32) -> i32;
}

fn has_exited(pid: u32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat.rsplit_once(')').and_then(|(_, rest)| rest.trim_start().chars().next()) == Some('Z'),
        Err(_) => true,
    }
}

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

impl Drop for Fleet {
    fn drop(&mut self) {
        for process in &self.local {
            assert!(process.pid > 0 && process.pid <= i32::MAX as u32);
            unsafe { kill(process.pid as i32, SIGTERM) };
        }
        let deadline = Instant::now() + Duration::from_millis(SERVER_STOP_WAIT_MS);
        for process in &self.local {
            while !has_exited(process.pid) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(SERVER_STOP_POLL_MS));
            }
        }
    }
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

    fn total_rss_bytes(&self) -> u64 {
        let kb: u64 = match self.local.is_empty() {
            false => self.local.iter().map(Process::rss_kb).sum(),
            true => self
                .urls
                .iter()
                .map(|url| {
                    procs::stats(url)
                        .ok()
                        .and_then(|stats| stats.get("process_rss_kb").copied())
                        .unwrap_or(0)
                })
                .sum(),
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

fn auth_header() -> Option<String> {
    std::env::var("NV_TOKEN")
        .ok()
        .filter(|token| !token.is_empty())
        .map(|token| format!("Bearer {token}"))
}

pub fn owner(ref_name: &str, servers: u64) -> u64 {
    nanoversion_protocol::ref_owner(ref_name, servers)
}

fn env_team_refs() -> Fallible<u64> {
    match std::env::var("NV_FLEET_REFS") {
        Ok(text) if !text.is_empty() => {
            let count = text.parse::<u64>().map_err(|_| format!("NV_FLEET_REFS {text:?} is not a number"))?;
            if count == 0 {
                return Err("NV_FLEET_REFS must be positive".to_string());
            }
            Ok(count)
        }
        _ => Ok(TEAM_REFS),
    }
}

#[derive(Clone, Copy)]
enum WorkloadKind {
    Hot,
    Team(u64),
    Reads,
    Conns(Option<u64>),
}

fn parse_workload(spec: &str, default_team_refs: u64) -> Fallible<WorkloadKind> {
    if spec == "hot" {
        return Ok(WorkloadKind::Hot);
    }
    if spec == "team" {
        return Ok(WorkloadKind::Team(default_team_refs));
    }
    if let Some(rest) = spec.strip_prefix("team:") {
        let count = rest
            .parse::<u64>()
            .map_err(|_| format!("fleet workload {spec:?} needs a positive ref count"))?;
        if count == 0 {
            return Err(format!("fleet workload {spec:?} needs a positive ref count"));
        }
        return Ok(WorkloadKind::Team(count));
    }
    if spec == "reads" {
        return Ok(WorkloadKind::Reads);
    }
    if spec == "conns" {
        return Ok(WorkloadKind::Conns(None));
    }
    if let Some(rest) = spec.strip_prefix("conns:") {
        let count = rest
            .parse::<u64>()
            .map_err(|_| format!("fleet workload {spec:?} needs a positive connection count"))?;
        if count == 0 {
            return Err(format!("fleet workload {spec:?} needs a positive connection count"));
        }
        return Ok(WorkloadKind::Conns(Some(count)));
    }
    Err(format!("fleet workload {spec:?} is not one of hot, team[:N], reads, conns[:N]"))
}

fn max_team_refs(plan: &FleetPlan) -> Fallible<u64> {
    let mut max_refs = env_team_refs()?;
    for workload in plan.workloads {
        if let WorkloadKind::Team(count) = parse_workload(workload, max_refs)? {
            max_refs = max_refs.max(count);
        }
    }
    Ok(max_refs)
}

pub fn build_repository(seed: u64, files: u64, history: u64, url: &str) -> Fallible<Hash> {
    build_repository_refs(seed, files, history, url, env_team_refs()?)
}

fn build_repository_refs(seed: u64, files: u64, history: u64, url: &str, team_refs: u64) -> Fallible<Hash> {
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
    let direct = Arc::new(Repo::new(Layer::new(store, true).map_err(refused)?, Config::standard()));
    let writers = Writers::start(&direct, BUILD_WRITERS, BUILD_QUEUE_PUTS_MAX)?;
    let repo = Repo::new(WriteBehind::new(Arc::clone(&direct), Some(&writers)), Config::standard());
    let synthetic = Plan {
        seed,
        files,
        history,
        marks: Vec::new(),
    };
    api::build(&repo, &synthetic, "fleet")?;
    let head = repo.store.get_ref(api::REF_MAIN).map_err(refused)?.ok_or("fleet: no main")?;
    for team in 0..team_refs {
        if !repo.store.compare_and_swap(&format!("team/{team}"), None, head).map_err(refused)? {
            return Err(format!("fleet: team/{team} exists"));
        }
    }
    Ok(head)
}

fn ensure_team_refs(url: &str, team_refs: u64) -> Fallible<()> {
    let remote = connect(url)?;
    let last = format!("team/{}", team_refs - 1);
    if remote.get_ref(&last).map_err(refused)?.is_some() {
        return Ok(());
    }
    let head = remote.get_ref(api::REF_MAIN).map_err(refused)?.ok_or("fleet: no main")?;
    for team in 0..team_refs {
        let name = format!("team/{team}");
        let _ = remote.compare_and_swap(&name, None, head).map_err(refused)?;
    }
    Ok(())
}

fn allocate_ports(count: u64) -> Fallible<Vec<u16>> {
    let mut ports = Vec::with_capacity(count as usize);
    let mut seen = BTreeSet::new();
    while (ports.len() as u64) < count {
        let port = procs::free_port()?;
        if seen.insert(port) {
            ports.push(port);
        }
    }
    Ok(ports)
}

fn start(plan: &FleetPlan, url: &str, count: u64) -> Fallible<Fleet> {
    let cores = std::thread::available_parallelism().map_or(1, |count| count.get() as u64);
    let per_server = (cores / count.max(1)).max(1);
    let event_loops = per_server.clamp(SERVER_EVENT_LOOPS_MIN, SERVER_EVENT_LOOPS_MAX);
    let remote = url.starts_with("postgres://")
        || url.starts_with("s3://")
        || url.starts_with("shards:")
        || url.starts_with("http://")
        || url.starts_with("https://");
    let workers = match remote {
        true => (per_server * 4).clamp(SERVER_WORKERS_REMOTE_MIN, SERVER_WORKERS_REMOTE_MAX),
        false => (per_server * 2).clamp(SERVER_WORKERS_LOCAL_MIN, SERVER_WORKERS_LOCAL_MAX),
    };
    let ports = allocate_ports(count)?;
    let peers_list = ports
        .iter()
        .map(|port| format!("http://127.0.0.1:{port}"))
        .collect::<Vec<_>>()
        .join(",");
    let has_conns = plan.workloads.iter().any(|w| w == "conns" || w.starts_with("conns:"));
    let mut conns_max = plan.agents.iter().copied().max().unwrap_or(1);
    for workload in plan.workloads {
        if let Some(rest) = workload.strip_prefix("conns:")
            && let Ok(n) = rest.parse::<u64>()
        {
            conns_max = conns_max.max(n);
        }
    }
    let local = ports
        .iter()
        .enumerate()
        .map(|(index, &port)| {
            let mut args: Vec<String> = vec![
                "serve".to_string(),
                "--store".to_string(),
                url.to_string(),
                "--event-loops".to_string(),
                event_loops.to_string(),
                "--workers".to_string(),
                workers.to_string(),
            ];
            if count > 1 {
                args.push("--peers".to_string());
                args.push(peers_list.clone());
                args.push("--peer-index".to_string());
                args.push(index.to_string());
            }
            if has_conns {
                args.push("--idle-timeout-ms".to_string());
                args.push(CONNS_IDLE_TIMEOUT_MS.to_string());
                if conns_max > (1 << 20) - 4096 {
                    args.push("--connections-max".to_string());
                    args.push((conns_max + 4096).to_string());
                }
            }
            args.extend(plan.server_args.iter().cloned());
            procs::nv_server_at(plan.binary, &format!("fleet{count}-{index}"), &args, plan.work, port)
        })
        .collect::<Fallible<Vec<Process>>>()?;
    Ok(Fleet {
        urls: local.iter().map(|process| process.url.clone()).collect(),
        local,
    })
}

#[derive(Clone)]
struct Endpoint {
    addr: SocketAddr,
    authority: String,
    base_path: String,
}

fn parse_endpoint(url: &str) -> Fallible<Endpoint> {
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| format!("fleet event client requires http:// URL, got {url}"))?;
    let (authority, base_path) = match rest.find('/') {
        Some(index) => (&rest[..index], rest[index..].trim_end_matches('/')),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return Err(format!("empty host in {url}"));
    }
    let authority = match authority.rsplit_once(':') {
        Some((_, port)) if !authority.ends_with(']') && !port.is_empty() => authority.to_string(),
        _ => format!("{authority}:80"),
    };
    let addrs: Vec<SocketAddr> = authority
        .to_socket_addrs()
        .map_err(|error| format!("resolve {authority}: {error}"))?
        .collect();
    let addr = addrs
        .iter()
        .copied()
        .find(SocketAddr::is_ipv4)
        .or_else(|| addrs.first().copied())
        .ok_or_else(|| format!("no socket address for {authority}"))?;
    Ok(Endpoint {
        addr,
        authority,
        base_path: base_path.to_string(),
    })
}

fn parse_endpoints(urls: &[String]) -> Fallible<Vec<Endpoint>> {
    urls.iter().map(|url| parse_endpoint(url)).collect()
}

fn loopback_source(endpoint: &Endpoint, ordinal: u64) -> Option<SocketAddr> {
    if !endpoint.addr.ip().is_loopback() {
        return None;
    }
    let bucket = ordinal / SOURCE_IP_CONNS_MAX;
    if bucket == 0 {
        return None;
    }
    let octet3 = 1 + ((bucket / 250) % 250) as u8;
    let octet4 = 1 + (bucket % 250) as u8;
    Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, octet3, octet4)), 0))
}

fn loopback_source_always(endpoint: &Endpoint, ordinal: u64) -> Option<SocketAddr> {
    if !endpoint.addr.ip().is_loopback() {
        return None;
    }
    let bucket = ordinal / SOURCE_IP_CONNS_MAX;
    let octet3 = 1 + ((bucket / 250) % 250) as u8;
    let octet4 = 1 + (bucket % 250) as u8;
    Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, octet3, octet4)), 0))
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|window| window == b"\r\n\r\n")
}

struct ParsedHead {
    status: u16,
    has_refusal: bool,
    keep_alive: bool,
    head_end: usize,
    body_len: usize,
}

fn parse_head(buf: &[u8]) -> Result<Option<ParsedHead>, String> {
    let Some(pos) = find_header_end(buf) else {
        return Ok(None);
    };
    let head = std::str::from_utf8(&buf[..pos]).map_err(|_| "non-utf8 response head".to_string())?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().ok_or_else(|| "empty response head".to_string())?;
    let mut parts = status_line.splitn(3, ' ');
    let version = parts.next().unwrap_or("");
    let status = parts
        .next()
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| format!("bad status line {status_line:?}"))?;
    if !version.starts_with("HTTP/1.") {
        return Err(format!("bad http version {version:?}"));
    }
    let mut keep_alive = version == "HTTP/1.1";
    let mut has_refusal = false;
    let mut body_len: usize = 0;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else { continue };
        let name = name.trim();
        let value = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            body_len = value.parse::<usize>().map_err(|_| format!("bad content-length {value:?}"))?;
        } else if name.eq_ignore_ascii_case("connection") {
            if value.eq_ignore_ascii_case("close") {
                keep_alive = false;
            }
        } else if name.eq_ignore_ascii_case(nanoversion_protocol::REFUSAL_HEADER) {
            has_refusal = true;
        }
    }
    Ok(Some(ParsedHead {
        status,
        has_refusal,
        keep_alive,
        head_end: pos + 4,
        body_len,
    }))
}

#[derive(Clone, Copy)]
enum ConnState {
    Connecting,
    Idle,
    Writing,
    ReadingHead,
    ReadingBody {
        status: u16,
        has_refusal: bool,
        keep_alive: bool,
        head_end: usize,
        body_len: usize,
    },
    Closed,
}

enum ConnEvent {
    None,
    Connected,
    Response {
        status: u16,
        has_refusal: bool,
        keep_alive: bool,
        body_start: usize,
        body_len: usize,
    },
    Failed,
}

struct AsyncConn {
    stream: TcpStream,
    state: ConnState,
    readable: bool,
    writable: bool,
    out_buf: Vec<u8>,
    out_pos: usize,
    in_buf: Vec<u8>,
    pending_request: bool,
}

impl AsyncConn {
    fn open(endpoint: &Endpoint, local: Option<SocketAddr>, poller: &Poller, token: u64) -> Result<AsyncConn, String> {
        let stream = connect_nonblocking(endpoint.addr, local).map_err(|error| format!("connect: {error}"))?;
        poller
            .register(stream.as_raw_fd(), token)
            .map_err(|error| format!("poller register: {error}"))?;
        Ok(AsyncConn {
            stream,
            state: ConnState::Connecting,
            readable: false,
            writable: false,
            out_buf: Vec::with_capacity(512),
            out_pos: 0,
            in_buf: Vec::with_capacity(512),
            pending_request: false,
        })
    }

    fn queue_request(&mut self, method: &str, target: &str, endpoint: &Endpoint, auth: Option<&str>, body: &[u8]) {
        self.out_buf.clear();
        self.out_pos = 0;
        self.in_buf.clear();
        let _ = write!(
            &mut self.out_buf,
            "{method} {}{target} HTTP/1.1\r\nhost: {}\r\n{}: {}\r\n",
            endpoint.base_path,
            endpoint.authority,
            nanoversion_protocol::ID_HEADER,
            Hash::SCHEME,
        );
        if let Some(auth) = auth {
            let _ = write!(&mut self.out_buf, "authorization: {auth}\r\n");
        }
        if !body.is_empty() || method == "POST" || method == "PUT" {
            let _ = write!(&mut self.out_buf, "content-length: {}\r\n", body.len());
        }
        self.out_buf.extend_from_slice(b"\r\n");
        self.out_buf.extend_from_slice(body);
        match self.state {
            ConnState::Idle => self.state = ConnState::Writing,
            ConnState::Connecting => self.pending_request = true,
            _ => panic!("queue_request on busy connection"),
        }
    }

    fn drive(&mut self, scratch: &mut [u8]) -> ConnEvent {
        loop {
            match self.state {
                ConnState::Connecting => {
                    if !self.writable && !self.readable {
                        return ConnEvent::None;
                    }
                    if let Err(error) = take_socket_error(self.stream.as_raw_fd()) {
                        self.state = ConnState::Closed;
                        let _ = error;
                        return ConnEvent::Failed;
                    }
                    self.writable = true;
                    if self.pending_request {
                        self.pending_request = false;
                        self.state = ConnState::Writing;
                    } else {
                        self.state = ConnState::Idle;
                        return ConnEvent::Connected;
                    }
                }
                ConnState::Writing => {
                    while self.writable && self.out_pos < self.out_buf.len() {
                        match (&self.stream).write(&self.out_buf[self.out_pos..]) {
                            Ok(0) => {
                                self.state = ConnState::Closed;
                                return ConnEvent::Failed;
                            }
                            Ok(count) => self.out_pos += count,
                            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                                self.writable = false;
                                break;
                            }
                            Err(error) if error.kind() == ErrorKind::Interrupted => {}
                            Err(error) => {
                                self.state = ConnState::Closed;
                                let _ = error;
                                return ConnEvent::Failed;
                            }
                        }
                    }
                    if self.out_pos == self.out_buf.len() {
                        self.state = ConnState::ReadingHead;
                        self.readable = true;
                    } else {
                        return ConnEvent::None;
                    }
                }
                ConnState::ReadingHead | ConnState::ReadingBody { .. } => {
                    let mut eof = false;
                    while self.readable {
                        match (&self.stream).read(scratch) {
                            Ok(0) => {
                                eof = true;
                                self.readable = false;
                                break;
                            }
                            Ok(count) => self.in_buf.extend_from_slice(&scratch[..count]),
                            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                                self.readable = false;
                                break;
                            }
                            Err(error) if error.kind() == ErrorKind::Interrupted => {}
                            Err(error) => {
                                self.state = ConnState::Closed;
                                let _ = error;
                                return ConnEvent::Failed;
                            }
                        }
                    }
                    if matches!(self.state, ConnState::ReadingHead) {
                        match parse_head(&self.in_buf) {
                            Ok(Some(head)) => {
                                self.state = ConnState::ReadingBody {
                                    status: head.status,
                                    has_refusal: head.has_refusal,
                                    keep_alive: head.keep_alive,
                                    head_end: head.head_end,
                                    body_len: head.body_len,
                                };
                            }
                            Ok(None) => {
                                if eof {
                                    self.state = ConnState::Closed;
                                    return ConnEvent::Failed;
                                }
                                return ConnEvent::None;
                            }
                            Err(error) => {
                                self.state = ConnState::Closed;
                                let _ = error;
                                return ConnEvent::Failed;
                            }
                        }
                    }
                    if let ConnState::ReadingBody {
                        status,
                        has_refusal,
                        keep_alive,
                        head_end,
                        body_len,
                    } = self.state
                    {
                        if self.in_buf.len() >= head_end + body_len {
                            let alive = keep_alive && !eof;
                            self.state = match alive {
                                true => ConnState::Idle,
                                false => ConnState::Closed,
                            };
                            return ConnEvent::Response {
                                status,
                                has_refusal,
                                keep_alive: alive,
                                body_start: head_end,
                                body_len,
                            };
                        }
                        if eof {
                            self.state = ConnState::Closed;
                            return ConnEvent::Failed;
                        }
                    }
                    return ConnEvent::None;
                }
                ConnState::Idle | ConnState::Closed => return ConnEvent::None,
            }
        }
    }

    fn unregister(self, poller: &Poller) -> TcpStream {
        let _ = poller.unregister(self.stream.as_raw_fd());
        self.stream
    }
}

fn driver_count(agents: u64, local_servers: bool) -> u64 {
    let cores = std::thread::available_parallelism().map_or(1, |count| count.get() as u64);
    let cap = match local_servers {
        true => (cores / 2).clamp(1, DRIVER_THREADS_LOCAL_MAX),
        false => cores.clamp(1, DRIVER_THREADS_MAX),
    };
    cap.min(agents.max(1))
}

fn backoff_duration(failures: u32) -> Duration {
    let ms = (BACKOFF_MS_MIN << failures.min(7)).min(BACKOFF_MS_MAX);
    Duration::from_millis(ms)
}

enum LandStep {
    InitHead,
    FetchNextHead,
    ReadFile {
        paths: Vec<String>,
        edits: Vec<(String, Vec<u8>)>,
        index: usize,
    },
    WriteLand {
        begin: Instant,
    },
    Backoff {
        until: Instant,
    },
    Done,
}

struct LandAgent {
    global_id: u64,
    ref_name: String,
    ref_target: String,
    lander_idx: usize,
    reader_idx: usize,
    lander_conn: Option<AsyncConn>,
    reader_conn: Option<AsyncConn>,
    lander_gen: u32,
    reader_gen: u32,
    rng: Rng,
    base: Option<Hash>,
    next_base: Option<Hash>,
    change: u64,
    step: LandStep,
    failures: u32,
}

#[derive(Default)]
struct LandDriverStats {
    latencies_ms: Vec<f64>,
    conflicts: u64,
    contended: u64,
    retries: u64,
    rebased: u64,
    refused: u64,
}

fn land_token(agent_idx: usize, is_reader: bool, generation: u32) -> u64 {
    ((u64::from(generation) & 0x7FFF_FFFF) << 33) | ((agent_idx as u64) << 1) | u64::from(is_reader)
}

fn decode_land_token(token: u64) -> (usize, bool, u32) {
    let is_reader = (token & 1) != 0;
    let agent_idx = ((token >> 1) & 0xFFFF_FFFF) as usize;
    let generation = (token >> 33) as u32;
    (agent_idx, is_reader, generation)
}

struct LandDriverCtx<'a> {
    endpoints: &'a [Endpoint],
    auth: Option<&'a str>,
    limits: Limits,
    seed: u64,
    files: u64,
    run_index: u64,
    deadline: Instant,
}

impl LandAgent {
    fn uses_shared_conn(&self) -> bool {
        self.lander_idx == self.reader_idx
    }

    fn close_conn(&mut self, is_reader: bool, poller: &Poller) {
        if is_reader && !self.uses_shared_conn() {
            if let Some(conn) = self.reader_conn.take() {
                drop(conn.unregister(poller));
            }
            self.reader_gen = self.reader_gen.wrapping_add(1);
        } else {
            if let Some(conn) = self.lander_conn.take() {
                drop(conn.unregister(poller));
            }
            self.lander_gen = self.lander_gen.wrapping_add(1);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn send_on(
        &mut self,
        local_idx: usize,
        use_reader: bool,
        method: &str,
        target: &str,
        body: &[u8],
        ctx: &LandDriverCtx<'_>,
        poller: &Poller,
        scratch: &mut [u8],
        stats: &mut LandDriverStats,
    ) -> Fallible<()> {
        let on_reader = use_reader && !self.uses_shared_conn();
        let endpoint = &ctx.endpoints[if on_reader { self.reader_idx } else { self.lander_idx }];
        let ordinal = self.global_id / ctx.endpoints.len().max(1) as u64;
        let local = loopback_source(endpoint, ordinal);
        let conn_slot = if on_reader { &mut self.reader_conn } else { &mut self.lander_conn };
        let generation = if on_reader { self.reader_gen } else { self.lander_gen };
        if conn_slot.is_none() {
            let token = land_token(local_idx, on_reader, generation);
            match AsyncConn::open(endpoint, local, poller, token) {
                Ok(conn) => *conn_slot = Some(conn),
                Err(_) => {
                    self.enter_backoff(stats);
                    return Ok(());
                }
            }
        }
        let conn = conn_slot.as_mut().expect("opened connection");
        conn.queue_request(method, target, endpoint, ctx.auth, body);
        let event = conn.drive(scratch);
        self.handle_event(local_idx, on_reader, event, ctx, poller, scratch, stats)
    }

    fn enter_backoff(&mut self, stats: &mut LandDriverStats) {
        stats.refused += 1;
        self.failures = self.failures.saturating_add(1);
        self.step = LandStep::Backoff {
            until: Instant::now() + backoff_duration(self.failures),
        };
    }

    fn start_step(
        &mut self,
        local_idx: usize,
        ctx: &LandDriverCtx<'_>,
        poller: &Poller,
        scratch: &mut [u8],
        stats: &mut LandDriverStats,
    ) -> Fallible<()> {
        if Instant::now() >= ctx.deadline {
            self.step = LandStep::Done;
            return Ok(());
        }
        let target = self.ref_target.clone();
        if self.base.is_none() {
            self.step = LandStep::InitHead;
        } else {
            self.step = LandStep::FetchNextHead;
        }
        self.send_on(local_idx, true, "GET", &target, &[], ctx, poller, scratch, stats)
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_event(
        &mut self,
        local_idx: usize,
        on_reader: bool,
        event: ConnEvent,
        ctx: &LandDriverCtx<'_>,
        poller: &Poller,
        scratch: &mut [u8],
        stats: &mut LandDriverStats,
    ) -> Fallible<()> {
        match event {
            ConnEvent::None | ConnEvent::Connected => Ok(()),
            ConnEvent::Failed => {
                self.close_conn(on_reader, poller);
                if Instant::now() >= ctx.deadline {
                    self.step = LandStep::Done;
                    return Ok(());
                }
                self.enter_backoff(stats);
                Ok(())
            }
            ConnEvent::Response {
                status,
                has_refusal,
                keep_alive,
                body_start,
                body_len,
            } => {
                let body = {
                    let conn = if on_reader {
                        self.reader_conn.as_ref().expect("reader conn")
                    } else {
                        self.lander_conn.as_ref().expect("lander conn")
                    };
                    conn.in_buf[body_start..body_start + body_len].to_vec()
                };
                if !keep_alive {
                    self.close_conn(on_reader, poller);
                }
                self.handle_response(local_idx, status, has_refusal, &body, ctx, poller, scratch, stats)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_response(
        &mut self,
        local_idx: usize,
        status: u16,
        has_refusal: bool,
        body: &[u8],
        ctx: &LandDriverCtx<'_>,
        poller: &Poller,
        scratch: &mut [u8],
        stats: &mut LandDriverStats,
    ) -> Fallible<()> {
        if status == 503 || status == 429 {
            if has_refusal
                && let Ok(Refusal::Contended { .. }) = decode_refusal(body, &ctx.limits)
                && matches!(self.step, LandStep::WriteLand { .. })
            {
                stats.contended += 1;
                self.failures = 0;
                if let Some(next_base) = self.next_base.take() {
                    self.base = Some(next_base);
                }
                self.change += 1;
                return self.start_step(local_idx, ctx, poller, scratch, stats);
            }
            if Instant::now() >= ctx.deadline {
                self.step = LandStep::Done;
                return Ok(());
            }
            self.enter_backoff(stats);
            return Ok(());
        }
        if status != 200 {
            if has_refusal {
                let refusal = decode_refusal(body, &ctx.limits).map_err(|error| format!("decode refusal: {error:?}"))?;
                match refusal {
                    Refusal::Conflict(_) | Refusal::AlreadyPresent { .. } if matches!(self.step, LandStep::WriteLand { .. }) => {
                        stats.conflicts += 1;
                        self.failures = 0;
                        if let Some(next_base) = self.next_base.take() {
                            self.base = Some(next_base);
                        }
                        self.change += 1;
                        return self.start_step(local_idx, ctx, poller, scratch, stats);
                    }
                    Refusal::Contended { .. } if matches!(self.step, LandStep::WriteLand { .. }) => {
                        stats.contended += 1;
                        self.failures = 0;
                        if let Some(next_base) = self.next_base.take() {
                            self.base = Some(next_base);
                        }
                        self.change += 1;
                        return self.start_step(local_idx, ctx, poller, scratch, stats);
                    }
                    Refusal::Store(StoreError::Unavailable { .. } | StoreError::Timeout { .. })
                    | Refusal::Full {
                        bound: "mailbox_lands_max" | "worker_queue_requests_max",
                        ..
                    } => {
                        if Instant::now() >= ctx.deadline {
                            self.step = LandStep::Done;
                            return Ok(());
                        }
                        self.enter_backoff(stats);
                        return Ok(());
                    }
                    other => return Err(format!("agent {}: {other:?}", self.global_id)),
                }
            }
            return Err(format!("agent {}: unexpected status {status}", self.global_id));
        }
        let step = std::mem::replace(&mut self.step, LandStep::Done);
        match step {
            LandStep::InitHead => {
                let head = wire::decode_option_hash(body)
                    .map_err(|error| format!("decode ref: {error:?}"))?
                    .ok_or_else(|| format!("ref {} has no changeset", self.ref_name))?;
                self.base = Some(head);
                self.failures = 0;
                self.start_step(local_idx, ctx, poller, scratch, stats)
            }
            LandStep::FetchNextHead => {
                let next_base = wire::decode_option_hash(body)
                    .map_err(|error| format!("decode ref: {error:?}"))?
                    .ok_or_else(|| format!("ref {} has no changeset", self.ref_name))?;
                self.next_base = Some(next_base);
                let count = 1 + self.rng.below(AGENT_FILES_MAX);
                let mut chosen = BTreeSet::new();
                while (chosen.len() as u64) < count {
                    chosen.insert(RESERVED_FILES + self.rng.below(ctx.files - RESERVED_FILES));
                }
                let paths: Vec<String> = chosen.into_iter().map(|file| path(ctx.seed, file)).collect();
                let first_target = format!(
                    "/v1/file/{}/{}",
                    self.base.expect("base hash").to_hex(),
                    percent_encode(&paths[0], true)
                );
                self.step = LandStep::ReadFile {
                    paths,
                    edits: Vec::with_capacity(count as usize),
                    index: 0,
                };
                self.send_on(local_idx, true, "GET", &first_target, &[], ctx, poller, scratch, stats)
            }
            LandStep::ReadFile { paths, mut edits, index } => {
                let old = wire::decode_file(body)
                    .map_err(|error| format!("decode file: {error:?}"))?
                    .ok_or_else(|| format!("{} missing at base", paths[index]))?;
                let tag = format!("// run {} agent {} change {}", ctx.run_index, self.global_id, self.change);
                let updated = rewrite_line(&old, self.rng.next_u64(), &tag);
                edits.push((paths[index].clone(), updated));
                let next_index = index + 1;
                if next_index < paths.len() {
                    let target = format!(
                        "/v1/file/{}/{}",
                        self.base.expect("base hash").to_hex(),
                        percent_encode(&paths[next_index], true)
                    );
                    self.step = LandStep::ReadFile {
                        paths,
                        edits,
                        index: next_index,
                    };
                    return self.send_on(local_idx, true, "GET", &target, &[], ctx, poller, scratch, stats);
                }
                edits.sort();
                let mut req_edits = Vec::with_capacity(edits.len());
                for (file_path, bytes) in edits {
                    let nv_path = NvPath::new(&file_path).map_err(|error| format!("path {file_path}: {error:?}"))?;
                    req_edits.push(Edit {
                        path: nv_path,
                        content: Some((Kind::File, bytes)),
                    });
                }
                let write_req = WriteRequest {
                    parent: self.base,
                    author: api::AUTHOR.to_string(),
                    message: format!("run {} agent {} change {}", ctx.run_index, self.global_id, self.change),
                    time_ms: TIME_BASE_MS + 2_000_000_000 + self.change,
                    edits: req_edits,
                    land: Some(self.ref_name.clone()),
                };
                let encoded = write_req.encode();
                self.step = LandStep::WriteLand { begin: Instant::now() };
                self.send_on(local_idx, false, "POST", "/v1/write", &encoded, ctx, poller, scratch, stats)
            }
            LandStep::WriteLand { begin } => {
                let response = WriteResponse::decode(body).map_err(|error| format!("decode write: {error:?}"))?;
                match response.landed {
                    Some(LandOutcome::Landed { attempts, rebased, .. }) => {
                        stats.latencies_ms.push(begin.elapsed().as_secs_f64() * 1000.0);
                        stats.retries += u64::from(attempts.saturating_sub(1));
                        stats.rebased += u64::from(rebased);
                    }
                    None => return Err(format!("land returned bare commit {}", response.changeset)),
                }
                self.failures = 0;
                if let Some(next_base) = self.next_base.take() {
                    self.base = Some(next_base);
                }
                self.change += 1;
                self.start_step(local_idx, ctx, poller, scratch, stats)
            }
            LandStep::Backoff { .. } | LandStep::Done => Ok(()),
        }
    }
}

fn run_land_driver(
    driver_id: u64,
    drivers: u64,
    agents_total: u64,
    team_refs: Option<u64>,
    route_any: bool,
    ctx: &LandDriverCtx<'_>,
) -> Fallible<LandDriverStats> {
    let mut poller = Poller::new(POLLER_EVENTS_MAX).map_err(|error| format!("poller: {error}"))?;
    let mut events = Vec::with_capacity(POLLER_EVENTS_MAX);
    let mut scratch = vec![0u8; READ_SCRATCH_BYTES];
    let mut stats = LandDriverStats::default();
    let count = ctx.endpoints.len() as u64;
    let mut agents: Vec<LandAgent> = Vec::new();
    let mut id = driver_id;
    while id < agents_total {
        let ref_name = match team_refs {
            Some(refs) => format!("team/{}", id % refs),
            None => api::REF_MAIN.to_string(),
        };
        let ref_target = format!("/v1/ref/{}", percent_encode(&ref_name, true));
        let lander_idx = if route_any {
            (id % count) as usize
        } else {
            owner(&ref_name, count) as usize
        };
        let reader_idx = (id % count) as usize;
        agents.push(LandAgent {
            global_id: id,
            ref_name,
            ref_target,
            lander_idx,
            reader_idx,
            lander_conn: None,
            reader_conn: None,
            lander_gen: 0,
            reader_gen: 0,
            rng: Rng::new(mix(ctx.seed ^ 0xA6E7, id | (ctx.run_index << 32))),
            base: None,
            next_base: None,
            change: 0,
            step: LandStep::InitHead,
            failures: 0,
        });
        id += drivers;
    }
    let mut next_launch: usize = 0;
    let hard_deadline = ctx.deadline + Duration::from_millis(DRAIN_GRACE_MS);
    loop {
        let now = Instant::now();
        if now >= hard_deadline {
            break;
        }
        let mut launched = 0usize;
        while next_launch < agents.len() && launched < CONNECT_WINDOW_PER_DRIVER && now < ctx.deadline {
            let idx = next_launch;
            next_launch += 1;
            launched += 1;
            agents[idx].start_step(idx, ctx, &poller, &mut scratch, &mut stats)?;
        }
        let mut active = 0usize;
        for (idx, agent) in agents.iter_mut().enumerate().take(next_launch) {
            match agent.step {
                LandStep::Done => {}
                LandStep::Backoff { until } => {
                    if now >= ctx.deadline {
                        agent.step = LandStep::Done;
                    } else if now >= until {
                        active += 1;
                        agent.start_step(idx, ctx, &poller, &mut scratch, &mut stats)?;
                    } else {
                        active += 1;
                    }
                }
                _ => active += 1,
            }
        }
        if next_launch == agents.len() && active == 0 {
            break;
        }
        poller
            .wait(POLL_WAIT_MS, &mut events)
            .map_err(|error| format!("poller wait: {error}"))?;
        for readiness in &events {
            let (idx, is_reader, generation) = decode_land_token(readiness.token);
            let Some(agent) = agents.get_mut(idx) else { continue };
            let expected_gen = if is_reader { agent.reader_gen } else { agent.lander_gen };
            if expected_gen != generation {
                continue;
            }
            let conn = if is_reader {
                agent.reader_conn.as_mut()
            } else {
                agent.lander_conn.as_mut()
            };
            let Some(conn) = conn else { continue };
            conn.readable |= readiness.readable;
            conn.writable |= readiness.writable;
            let event = conn.drive(&mut scratch);
            agent.handle_event(idx, is_reader, event, ctx, &poller, &mut scratch, &mut stats)?;
        }
    }
    Ok(stats)
}

fn land_row(plan: &FleetPlan, fleet: &Fleet, agents: u64, run_index: u64, team_refs: Option<u64>) -> Fallible<Vec<String>> {
    if let Some(refs) = team_refs {
        ensure_team_refs(&fleet.urls[0], refs)?;
    }
    let endpoints = parse_endpoints(&fleet.urls)?;
    let auth = auth_header();
    let count = fleet.count();
    let drivers = driver_count(agents, !fleet.local.is_empty());
    let cpu_before = fleet.cpu_ms();
    let start = Instant::now();
    let deadline = start + Duration::from_secs(plan.seconds);
    let ctx = LandDriverCtx {
        endpoints: &endpoints,
        auth: auth.as_deref(),
        limits: Limits::standard(),
        seed: plan.seed,
        files: plan.files,
        run_index,
        deadline,
    };
    let results: Vec<Fallible<LandDriverStats>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..drivers)
            .map(|driver_id| {
                let ctx = &ctx;
                scope.spawn(move || run_land_driver(driver_id, drivers, agents, team_refs, plan.route_any, ctx))
            })
            .collect();
        handles.into_iter().map(|handle| handle.join().expect("land driver")).collect()
    });
    let seconds = start.elapsed().as_secs_f64();
    let cpu_ms = fleet.cpu_ms().saturating_sub(cpu_before);
    let mut latencies_ms = Vec::new();
    let mut conflicts: u64 = 0;
    let mut contended: u64 = 0;
    let mut retries: u64 = 0;
    let mut refused_count: u64 = 0;
    for result in results {
        let part = result?;
        latencies_ms.extend(part.latencies_ms);
        conflicts += part.conflicts;
        contended += part.contended;
        retries += part.retries;
        refused_count += part.refused;
    }
    let lands = latencies_ms.len() as u64;
    let latencies_ms = measure::sorted(latencies_ms);
    let per_second = lands as f64 / seconds;
    eprintln!(
        "fleet lands: {agents} agents ({drivers} drivers), {lands} lands in {seconds:.1} s ({per_second:.0}/s), {conflicts} conflicts, {contended} contended, {retries} retries, {refused_count} refused"
    );
    let (workload, workload_tag) = match team_refs {
        Some(refs) if plan.route_any => (format!("land on {refs} refs, through any server"), format!("team:{refs}")),
        Some(refs) => (format!("land on {refs} refs, each routed to its owner"), format!("team:{refs}")),
        None if plan.route_any => ("land on main, through any server".to_string(), "hot".to_string()),
        None => ("land on main, routed to its owner".to_string(), "hot".to_string()),
    };
    let tag = if team_refs == Some(TEAM_REFS) { "team" } else { &workload_tag };
    json_line(
        plan,
        &[
            ("servers", count.to_string()),
            ("agents", agents.to_string()),
            ("workload", quoted(tag)),
            ("operations", lands.to_string()),
            ("seconds", format!("{seconds:.3}")),
            ("ops_per_s", format!("{per_second:.1}")),
            ("p50_ms", format!("{:.3}", measure::percentile(&latencies_ms, 0.5))),
            ("p99_ms", format!("{:.3}", measure::percentile(&latencies_ms, 0.99))),
            ("contended", contended.to_string()),
            ("conflicts", conflicts.to_string()),
            ("refused", refused_count.to_string()),
            ("server_cpu_ms", cpu_ms.to_string()),
            ("largest_rss_bytes", fleet.rss_bytes().to_string()),
        ],
    );
    Ok(vec![
        count.to_string(),
        agents.to_string(),
        workload,
        measure::count(lands),
        format!("{per_second:.0}"),
        measure::ms(measure::percentile(&latencies_ms, 0.5)),
        measure::ms(measure::percentile(&latencies_ms, 0.99)),
        contended.to_string(),
        conflicts.to_string(),
        measure::ms(cpu_ms as f64 * 1000.0 / lands.max(1) as f64),
        measure::bytes(fleet.rss_bytes()),
    ])
}

struct ReadTargets {
    blob_targets: Vec<String>,
    diff_target: String,
    merge_base_target: String,
}

struct PreparedEndpointTargets {
    blobs: Vec<Vec<u8>>,
    diff: Vec<u8>,
    merge_base: Vec<u8>,
}

fn format_get_request(endpoint: &Endpoint, target: &str, auth: Option<&str>) -> Vec<u8> {
    let mut out = Vec::with_capacity(256);
    let _ = write!(
        &mut out,
        "GET {}{target} HTTP/1.1\r\nhost: {}\r\n{}: {}\r\n",
        endpoint.base_path,
        endpoint.authority,
        nanoversion_protocol::ID_HEADER,
        Hash::SCHEME,
    );
    if let Some(auth) = auth {
        let _ = write!(&mut out, "authorization: {auth}\r\n");
    }
    out.extend_from_slice(b"\r\n");
    out
}

fn prepare_read_targets(endpoints: &[Endpoint], targets: &ReadTargets, auth: Option<&str>) -> Vec<PreparedEndpointTargets> {
    endpoints
        .iter()
        .map(|endpoint| PreparedEndpointTargets {
            blobs: targets
                .blob_targets
                .iter()
                .map(|target| format_get_request(endpoint, target, auth))
                .collect(),
            diff: format_get_request(endpoint, &targets.diff_target, auth),
            merge_base: format_get_request(endpoint, &targets.merge_base_target, auth),
        })
        .collect()
}

fn read_pipeline_depth() -> usize {
    match std::env::var("NV_READ_PIPELINE") {
        Ok(text) if !text.is_empty() => text
            .parse::<usize>()
            .ok()
            .filter(|&depth| depth > 0)
            .map_or(READ_PIPELINE_DEPTH_DEFAULT, |depth| depth.min(READ_PIPELINE_DEPTH_MAX)),
        _ => READ_PIPELINE_DEPTH_DEFAULT,
    }
}

fn targets(plan: &FleetPlan, remote: &RemoteRepo) -> Fallible<ReadTargets> {
    let head = remote.get_ref(api::REF_MAIN).map_err(refused)?.ok_or("fleet: no main")?;
    let parent = remote
        .changeset(&head)
        .map_err(refused)?
        .parents
        .first()
        .copied()
        .ok_or("fleet: main has no parent")?;
    let other = remote.get_ref("team/0").map_err(refused)?.ok_or("fleet: no team/0")?;
    let blob_targets = (0..READ_BLOBS)
        .map(|index| {
            let hash = Hash::of(&content(
                plan.seed,
                RESERVED_FILES + mix(plan.seed, index) % (plan.files - RESERVED_FILES),
                0,
            ));
            format!("/v1/frame/blob/{}", hash.to_hex())
        })
        .collect();
    Ok(ReadTargets {
        blob_targets,
        diff_target: format!("/v1/diff/{}/{}", parent.to_hex(), head.to_hex()),
        merge_base_target: format!("/v1/merge-base/{}/{}", head.to_hex(), other.to_hex()),
    })
}

fn find_header_end_fast(buf: &[u8]) -> Option<usize> {
    let mut offset = 0usize;
    while offset + 3 < buf.len() {
        let rel = buf[offset..].iter().position(|&byte| byte == b'\r')?;
        let pos = offset + rel;
        if pos + 3 < buf.len() && buf[pos + 1] == b'\n' && buf[pos + 2] == b'\r' && buf[pos + 3] == b'\n' {
            return Some(pos);
        }
        offset = pos + 1;
    }
    None
}

fn parse_ascii_usize(bytes: &[u8]) -> Option<usize> {
    let mut start = 0usize;
    let mut end = bytes.len();
    while start < end && bytes[start].is_ascii_whitespace() {
        start += 1;
    }
    while end > start && bytes[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    if start == end {
        return None;
    }
    let mut value = 0usize;
    for &byte in &bytes[start..end] {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value.checked_mul(10)?.checked_add((byte - b'0') as usize)?;
    }
    Some(value)
}

fn trim_ascii(bytes: &[u8]) -> &[u8] {
    let mut start = 0usize;
    let mut end = bytes.len();
    while start < end && bytes[start].is_ascii_whitespace() {
        start += 1;
    }
    while end > start && bytes[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    &bytes[start..end]
}

fn parse_read_head(buf: &[u8]) -> Result<Option<(u16, bool, usize, usize)>, String> {
    let Some(pos) = find_header_end_fast(buf) else {
        return Ok(None);
    };
    let head = &buf[..pos];
    let first_end = head.iter().position(|&byte| byte == b'\r').unwrap_or(head.len());
    let status_line = &head[..first_end];
    if status_line.len() < 12 || !status_line.starts_with(b"HTTP/1.") || status_line[8] != b' ' {
        return Err("bad status line".to_string());
    }
    let d0 = status_line[9];
    let d1 = status_line[10];
    let d2 = status_line[11];
    if !(d0.is_ascii_digit() && d1.is_ascii_digit() && d2.is_ascii_digit()) {
        return Err("bad status code".to_string());
    }
    let status = u16::from(d0 - b'0') * 100 + u16::from(d1 - b'0') * 10 + u16::from(d2 - b'0');
    let mut keep_alive = status_line[7] == b'1';
    let mut body_len = 0usize;
    let mut cursor = if first_end + 2 <= head.len() { first_end + 2 } else { head.len() };
    while cursor < head.len() {
        let rest = &head[cursor..];
        let line_end = rest.iter().position(|&byte| byte == b'\r').unwrap_or(rest.len());
        let line = &rest[..line_end];
        if line.len() > 15 && line[..15].eq_ignore_ascii_case(b"content-length:") {
            body_len = parse_ascii_usize(&line[15..]).ok_or_else(|| "bad content-length".to_string())?;
        } else if line.len() > 11
            && line[..11].eq_ignore_ascii_case(b"connection:")
            && trim_ascii(&line[11..]).eq_ignore_ascii_case(b"close")
        {
            keep_alive = false;
        }
        cursor += line_end + 2;
    }
    Ok(Some((status, keep_alive, pos + 4, body_len)))
}

struct ReadConn {
    stream: TcpStream,
    connected: bool,
    readable: bool,
    writable: bool,
    hangup: bool,
    out_buf: Vec<u8>,
    out_pos: usize,
    in_buf: Vec<u8>,
    in_pos: usize,
    in_end: usize,
    in_flight: VecDeque<(u8, Instant)>,
    pending_head: Option<(u16, bool, usize, usize)>,
}

impl ReadConn {
    fn open(
        endpoint: &Endpoint,
        local: Option<SocketAddr>,
        poller: &Poller,
        token: u64,
        pipeline_depth: usize,
    ) -> Result<ReadConn, String> {
        let stream = connect_nonblocking(endpoint.addr, local).map_err(|error| format!("connect: {error}"))?;
        poller
            .register(stream.as_raw_fd(), token)
            .map_err(|error| format!("poller register: {error}"))?;
        Ok(ReadConn {
            stream,
            connected: false,
            readable: false,
            writable: false,
            hangup: false,
            out_buf: Vec::with_capacity(pipeline_depth * 192),
            out_pos: 0,
            in_buf: vec![0u8; (pipeline_depth * 1024).max(READ_IN_BYTES_MIN)],
            in_pos: 0,
            in_end: 0,
            in_flight: VecDeque::with_capacity(pipeline_depth),
            pending_head: None,
        })
    }

    fn flush_write(&mut self) -> Result<(), ()> {
        while self.writable && self.out_pos < self.out_buf.len() {
            match (&self.stream).write(&self.out_buf[self.out_pos..]) {
                Ok(0) => return Err(()),
                Ok(count) => self.out_pos += count,
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    self.writable = false;
                    break;
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(_) => return Err(()),
            }
        }
        if self.out_pos == self.out_buf.len() {
            self.out_buf.clear();
            self.out_pos = 0;
        } else if self.out_pos >= 8192 && self.out_pos * 2 >= self.out_buf.len() {
            let remaining = self.out_buf.len() - self.out_pos;
            self.out_buf.copy_within(self.out_pos.., 0);
            self.out_buf.truncate(remaining);
            self.out_pos = 0;
        }
        Ok(())
    }

    fn make_room(&mut self) {
        if self.in_pos > 0 {
            self.in_buf.copy_within(self.in_pos..self.in_end, 0);
            self.in_end -= self.in_pos;
            self.in_pos = 0;
        }
        if self.in_end == self.in_buf.len() {
            let grown = self.in_buf.len() * 2;
            self.in_buf.resize(grown, 0);
        }
    }

    fn read_more(&mut self) -> Result<bool, ()> {
        while self.readable {
            if self.in_end == self.in_buf.len() {
                self.make_room();
            }
            let room = self.in_buf.len() - self.in_end;
            match (&self.stream).read(&mut self.in_buf[self.in_end..]) {
                Ok(0) => {
                    self.readable = false;
                    return Ok(true);
                }
                Ok(count) => {
                    self.in_end += count;
                    if count < room && !self.hangup {
                        self.readable = false;
                    }
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    self.readable = false;
                    break;
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(_) => return Err(()),
            }
        }
        Ok(false)
    }

    fn next_response(&mut self) -> Result<Option<(u16, bool)>, String> {
        if self.pending_head.is_none() {
            let avail = &self.in_buf[self.in_pos..self.in_end];
            if avail.is_empty() {
                return Ok(None);
            }
            self.pending_head = parse_read_head(avail)?;
        }
        if let Some((status, keep_alive, head_end, body_len)) = self.pending_head {
            let need = head_end + body_len;
            if self.in_end - self.in_pos < need {
                return Ok(None);
            }
            self.in_pos += need;
            self.pending_head = None;
            if self.in_pos == self.in_end {
                self.in_pos = 0;
                self.in_end = 0;
            }
            return Ok(Some((status, keep_alive)));
        }
        Ok(None)
    }

    fn unregister(self, poller: &Poller) -> TcpStream {
        let _ = poller.unregister(self.stream.as_raw_fd());
        self.stream
    }
}

#[derive(Default)]
struct ReadDriverStats {
    counts: [u64; 3],
    latencies_ms: Vec<f64>,
    total: u64,
    refusals: u64,
}

struct ReadAgent {
    global_id: u64,
    server_idx: usize,
    conn: Option<ReadConn>,
    generation: u32,
    rng: Rng,
    index: usize,
    backoff_until: Option<Instant>,
    failures: u32,
    done: bool,
}

fn read_token(agent_idx: usize, generation: u32) -> u64 {
    (u64::from(generation) << 32) | (agent_idx as u64)
}

fn decode_read_token(token: u64) -> (usize, u32) {
    ((token & 0xFFFF_FFFF) as usize, (token >> 32) as u32)
}

impl ReadAgent {
    fn close_conn(&mut self, poller: &Poller) {
        if let Some(conn) = self.conn.take() {
            drop(conn.unregister(poller));
        }
        self.generation = self.generation.wrapping_add(1);
    }

    fn enter_backoff(&mut self, now: Instant, stats: &mut ReadDriverStats) {
        stats.refusals += 1;
        self.failures = self.failures.saturating_add(1);
        self.backoff_until = Some(now + backoff_duration(self.failures));
    }

    #[allow(clippy::too_many_arguments)]
    fn drive(
        &mut self,
        local_idx: usize,
        endpoints: &[Endpoint],
        prepared: &[PreparedEndpointTargets],
        pipeline_depth: usize,
        now: Instant,
        deadline: Instant,
        poller: &Poller,
        stats: &mut ReadDriverStats,
    ) -> Fallible<()> {
        if self.done {
            return Ok(());
        }
        if self.conn.is_none() {
            if now >= deadline {
                self.done = true;
                return Ok(());
            }
            self.backoff_until = None;
            let endpoint = &endpoints[self.server_idx];
            let ordinal = self.global_id / endpoints.len().max(1) as u64;
            let local = loopback_source(endpoint, ordinal);
            let token = read_token(local_idx, self.generation);
            match ReadConn::open(endpoint, local, poller, token, pipeline_depth) {
                Ok(conn) => self.conn = Some(conn),
                Err(_) => {
                    self.enter_backoff(now, stats);
                    return Ok(());
                }
            }
        }
        let target_set = &prepared[self.server_idx];
        loop {
            let Some(conn) = self.conn.as_mut() else {
                return Ok(());
            };
            if !conn.connected {
                if !conn.writable && !conn.readable {
                    return Ok(());
                }
                if take_socket_error(conn.stream.as_raw_fd()).is_err() {
                    self.close_conn(poller);
                    if now >= deadline {
                        self.done = true;
                        return Ok(());
                    }
                    self.enter_backoff(now, stats);
                    return Ok(());
                }
                conn.connected = true;
                conn.writable = true;
            }
            while now < deadline && conn.in_flight.len() < pipeline_depth {
                let kind = (self.index % 3) as u8;
                let bytes = match kind {
                    0 => target_set.blobs[self.rng.below(READ_BLOBS) as usize].as_slice(),
                    1 => target_set.diff.as_slice(),
                    _ => target_set.merge_base.as_slice(),
                };
                conn.out_buf.extend_from_slice(bytes);
                conn.in_flight.push_back((kind, now));
                self.index += 1;
            }
            if conn.out_pos < conn.out_buf.len() && conn.writable && conn.flush_write().is_err() {
                self.close_conn(poller);
                if now >= deadline {
                    self.done = true;
                    return Ok(());
                }
                self.enter_backoff(now, stats);
                return Ok(());
            }
            let eof = match conn.read_more() {
                Ok(eof) => eof,
                Err(()) => {
                    self.close_conn(poller);
                    if now >= deadline {
                        self.done = true;
                        return Ok(());
                    }
                    self.enter_backoff(now, stats);
                    return Ok(());
                }
            };
            let mut got_any = false;
            let mut close_now = false;
            let mut backed_off = false;
            while let Some((status, keep_alive)) = conn.next_response()? {
                got_any = true;
                let Some((kind, sent_at)) = conn.in_flight.pop_front() else {
                    return Err(format!("read agent {}: unexpected pipelined response", self.global_id));
                };
                if !keep_alive {
                    close_now = true;
                }
                if status == 503 || status == 429 {
                    close_now = true;
                    backed_off = true;
                    break;
                }
                if status != 200 {
                    return Err(format!("read agent {}: unexpected status {status}", self.global_id));
                }
                stats.counts[kind as usize] += 1;
                stats.total += 1;
                if (stats.total & READ_LATENCY_SAMPLE_MASK) == 0 {
                    stats
                        .latencies_ms
                        .push(now.saturating_duration_since(sent_at).as_secs_f64() * 1000.0);
                }
                self.failures = 0;
                if close_now {
                    break;
                }
            }
            let empty_in_flight = conn.in_flight.is_empty();
            if close_now || eof {
                self.close_conn(poller);
                if now >= deadline {
                    self.done = true;
                    return Ok(());
                }
                if backed_off || eof {
                    self.enter_backoff(now, stats);
                    return Ok(());
                }
                continue;
            }
            if now >= deadline && empty_in_flight {
                self.done = true;
                return Ok(());
            }
            if !got_any {
                return Ok(());
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_read_driver(
    driver_id: u64,
    drivers: u64,
    agents_total: u64,
    seed: u64,
    endpoints: &[Endpoint],
    prepared: &[PreparedEndpointTargets],
    pipeline_depth: usize,
    deadline: Instant,
) -> Fallible<ReadDriverStats> {
    let mut poller = Poller::new(POLLER_EVENTS_MAX).map_err(|error| format!("poller: {error}"))?;
    let mut events = Vec::with_capacity(POLLER_EVENTS_MAX);
    let mut stats = ReadDriverStats::default();
    let count = endpoints.len() as u64;
    let mut agents = Vec::new();
    let mut id = driver_id;
    while id < agents_total {
        agents.push(ReadAgent {
            global_id: id,
            server_idx: (id % count) as usize,
            conn: None,
            generation: 0,
            rng: Rng::new(mix(seed, id)),
            index: 0,
            backoff_until: None,
            failures: 0,
            done: false,
        });
        id += drivers;
    }
    let mut next_launch: usize = 0;
    let hard_deadline = deadline + Duration::from_millis(DRAIN_GRACE_MS);
    loop {
        let now = Instant::now();
        if now >= hard_deadline {
            break;
        }
        let mut launched = 0usize;
        while next_launch < agents.len() && launched < CONNECT_WINDOW_PER_DRIVER && now < deadline {
            let idx = next_launch;
            next_launch += 1;
            launched += 1;
            agents[idx].drive(idx, endpoints, prepared, pipeline_depth, now, deadline, &poller, &mut stats)?;
        }
        let mut active = 0usize;
        for (idx, agent) in agents.iter_mut().enumerate().take(next_launch) {
            if agent.done {
                continue;
            }
            if let Some(until) = agent.backoff_until {
                if now >= deadline {
                    agent.done = true;
                    continue;
                }
                if now >= until {
                    agent.drive(idx, endpoints, prepared, pipeline_depth, now, deadline, &poller, &mut stats)?;
                }
            }
            if !agent.done {
                active += 1;
            }
        }
        if next_launch == agents.len() && active == 0 {
            break;
        }
        poller
            .wait(POLL_WAIT_MS, &mut events)
            .map_err(|error| format!("poller wait: {error}"))?;
        let mut event_now = Instant::now();
        for (event_idx, readiness) in events.iter().enumerate() {
            if (event_idx & 63) == 63 {
                event_now = Instant::now();
            }
            let (idx, generation) = decode_read_token(readiness.token);
            let Some(agent) = agents.get_mut(idx) else { continue };
            if agent.generation != generation {
                continue;
            }
            let Some(conn) = agent.conn.as_mut() else { continue };
            conn.readable |= readiness.readable;
            conn.writable |= readiness.writable;
            conn.hangup |= readiness.hangup;
            agent.drive(idx, endpoints, prepared, pipeline_depth, event_now, deadline, &poller, &mut stats)?;
        }
    }
    Ok(stats)
}

fn read_row(plan: &FleetPlan, fleet: &Fleet, agents: u64) -> Fallible<Vec<String>> {
    let count = fleet.count();
    let endpoints = parse_endpoints(&fleet.urls)?;
    let auth = auth_header();
    let targets = targets(plan, &connect(&fleet.urls[0])?)?;
    let prepared = prepare_read_targets(&endpoints, &targets, auth.as_deref());
    let pipeline_depth = read_pipeline_depth();
    let drivers = driver_count(agents, !fleet.local.is_empty());
    let cpu_before = fleet.cpu_ms();
    let start = Instant::now();
    let deadline = start + Duration::from_secs(plan.seconds);
    let results: Vec<Fallible<ReadDriverStats>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..drivers)
            .map(|driver_id| {
                let endpoints = &endpoints;
                let prepared = &prepared;
                scope.spawn(move || run_read_driver(driver_id, drivers, agents, plan.seed, endpoints, prepared, pipeline_depth, deadline))
            })
            .collect();
        handles.into_iter().map(|handle| handle.join().expect("reader driver")).collect()
    });
    let seconds = start.elapsed().as_secs_f64();
    let mut counts: [u64; 3] = [0; 3];
    let mut all = Vec::new();
    let mut refusals: u64 = 0;
    for result in results {
        let part = result?;
        refusals += part.refusals;
        for (dst, src) in counts.iter_mut().zip(part.counts) {
            *dst += src;
        }
        all.extend(part.latencies_ms);
    }
    let operations: u64 = counts.iter().sum();
    let rates: Vec<String> = ["blob GET", "diff", "merge_base"]
        .iter()
        .zip(counts)
        .map(|(name, kind)| format!("{name} {:.0}/s", kind as f64 / seconds))
        .collect();
    let all = measure::sorted(all);
    let cpu_ms = fleet.cpu_ms().saturating_sub(cpu_before);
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

struct ConnSlot {
    conn: AsyncConn,
    global_id: u64,
    attempts: u32,
}

fn conns_token(slot_idx: usize, generation: u32) -> u64 {
    (u64::from(generation) << 32) | (slot_idx as u64)
}

fn decode_conns_token(token: u64) -> (usize, u32) {
    ((token & 0xFFFF_FFFF) as usize, (token >> 32) as u32)
}

#[allow(clippy::too_many_arguments)]
fn run_conns_driver(
    driver_id: u64,
    drivers: u64,
    target_conns: u64,
    endpoints: &[Endpoint],
    auth: Option<&str>,
    established: &AtomicU64,
    failed: &AtomicU64,
    ready: &Barrier,
    release: &AtomicBool,
    start: Instant,
) -> Fallible<u64> {
    let mut poller = Poller::new(POLLER_EVENTS_MAX).map_err(|error| format!("poller: {error}"))?;
    let mut events = Vec::with_capacity(POLLER_EVENTS_MAX);
    let mut scratch = vec![0u8; 4096];
    let share = (target_conns / drivers + u64::from(driver_id < target_conns % drivers)) as usize;
    let mut held: Vec<TcpStream> = Vec::with_capacity(share);
    let mut slots: Vec<Option<ConnSlot>> = (0..CONNECT_WINDOW_PER_DRIVER).map(|_| None).collect();
    let mut gens: Vec<u32> = vec![0; CONNECT_WINDOW_PER_DRIVER];
    let mut free_slots: Vec<usize> = (0..CONNECT_WINDOW_PER_DRIVER).rev().collect();
    let mut retry_queue: Vec<(u64, u32)> = Vec::new();
    let mut next_id = driver_id;
    let mut in_flight: usize = 0;

    loop {
        while let Some(slot_idx) = free_slots.pop() {
            let next_job = if let Some(job) = retry_queue.pop() {
                Some(job)
            } else if next_id < target_conns {
                let id = next_id;
                next_id += drivers;
                Some((id, 0))
            } else {
                None
            };
            let Some((global_id, attempts)) = next_job else {
                free_slots.push(slot_idx);
                break;
            };
            let server_idx = (global_id % endpoints.len() as u64) as usize;
            let endpoint = &endpoints[server_idx];
            let ordinal = (global_id / endpoints.len() as u64).wrapping_add(u64::from(attempts) * SOURCE_IP_CONNS_MAX);
            let local = loopback_source_always(endpoint, ordinal);
            gens[slot_idx] = gens[slot_idx].wrapping_add(1);
            let token = conns_token(slot_idx, gens[slot_idx]);
            match AsyncConn::open(endpoint, local, &poller, token) {
                Ok(mut conn) => {
                    conn.queue_request("GET", "/v1/health", endpoint, auth, &[]);
                    match conn.drive(&mut scratch) {
                        ConnEvent::Response {
                            status: 200,
                            keep_alive: true,
                            ..
                        } => {
                            held.push(conn.unregister(&poller));
                            let total = established.fetch_add(1, Ordering::Relaxed) + 1;
                            if total.is_multiple_of(CONNS_PROGRESS_STEP) {
                                eprintln!("fleet conns: {total}/{target_conns} open in {:.1} s", start.elapsed().as_secs_f64());
                            }
                            free_slots.push(slot_idx);
                        }
                        ConnEvent::Failed | ConnEvent::Response { .. } => {
                            drop(conn.unregister(&poller));
                            if attempts < CONNS_RETRIES_MAX {
                                retry_queue.push((global_id, attempts + 1));
                            } else {
                                failed.fetch_add(1, Ordering::Relaxed);
                            }
                            free_slots.push(slot_idx);
                        }
                        ConnEvent::None | ConnEvent::Connected => {
                            slots[slot_idx] = Some(ConnSlot { conn, global_id, attempts });
                            in_flight += 1;
                        }
                    }
                }
                Err(_) => {
                    if attempts < CONNS_RETRIES_MAX {
                        retry_queue.push((global_id, attempts + 1));
                    } else {
                        failed.fetch_add(1, Ordering::Relaxed);
                    }
                    free_slots.push(slot_idx);
                }
            }
        }
        if in_flight == 0 && next_id >= target_conns && retry_queue.is_empty() {
            break;
        }
        poller
            .wait(POLL_WAIT_MS, &mut events)
            .map_err(|error| format!("poller wait: {error}"))?;
        for readiness in &events {
            let (slot_idx, generation) = decode_conns_token(readiness.token);
            if gens.get(slot_idx) != Some(&generation) {
                continue;
            }
            let Some(slot) = slots[slot_idx].as_mut() else { continue };
            slot.conn.readable |= readiness.readable;
            slot.conn.writable |= readiness.writable;
            let event = slot.conn.drive(&mut scratch);
            match event {
                ConnEvent::None | ConnEvent::Connected => {}
                ConnEvent::Response {
                    status: 200,
                    keep_alive: true,
                    ..
                } => {
                    let slot = slots[slot_idx].take().expect("active slot");
                    in_flight -= 1;
                    held.push(slot.conn.unregister(&poller));
                    let total = established.fetch_add(1, Ordering::Relaxed) + 1;
                    if total.is_multiple_of(CONNS_PROGRESS_STEP) {
                        eprintln!("fleet conns: {total}/{target_conns} open in {:.1} s", start.elapsed().as_secs_f64());
                    }
                    free_slots.push(slot_idx);
                }
                ConnEvent::Failed | ConnEvent::Response { .. } => {
                    let slot = slots[slot_idx].take().expect("active slot");
                    in_flight -= 1;
                    drop(slot.conn.unregister(&poller));
                    if slot.attempts < CONNS_RETRIES_MAX {
                        retry_queue.push((slot.global_id, slot.attempts + 1));
                    } else {
                        failed.fetch_add(1, Ordering::Relaxed);
                    }
                    free_slots.push(slot_idx);
                }
            }
        }
    }

    ready.wait();
    while !release.load(Ordering::Acquire) {
        std::thread::sleep(Duration::from_millis(20));
    }
    let count = held.len() as u64;
    drop(held);
    Ok(count)
}

fn probe_health(urls: &[String], seconds: u64) -> Fallible<(Vec<f64>, u64, f64)> {
    let start = Instant::now();
    let deadline = start + Duration::from_secs(seconds.max(1));
    let threads = CONNS_PROBE_THREADS.min(urls.len().max(1) as u64 * 8);
    let results: Vec<Fallible<(Vec<f64>, u64)>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..threads)
            .map(|index| {
                let url = &urls[(index % urls.len() as u64) as usize];
                scope.spawn(move || {
                    let client = Client::new(url, ClientConfig::standard()).map_err(refused)?;
                    let mut latencies = Vec::new();
                    let mut failures: u64 = 0;
                    while Instant::now() < deadline {
                        let begin = Instant::now();
                        match client.get("/v1/health") {
                            Ok(response) if response.status == 200 => {
                                latencies.push(begin.elapsed().as_secs_f64() * 1000.0);
                            }
                            _ => failures += 1,
                        }
                    }
                    Ok((latencies, failures))
                })
            })
            .collect();
        handles.into_iter().map(|handle| handle.join().expect("probe thread")).collect()
    });
    let elapsed = start.elapsed().as_secs_f64();
    let mut all = Vec::new();
    let mut failures: u64 = 0;
    for result in results {
        let (latencies, failed) = result?;
        all.extend(latencies);
        failures += failed;
    }
    Ok((measure::sorted(all), failures, elapsed))
}

fn conns_row(plan: &FleetPlan, fleet: &Fleet, target_conns: u64) -> Fallible<Vec<String>> {
    let endpoints = parse_endpoints(&fleet.urls)?;
    let auth = auth_header();
    let count = fleet.count();
    let drivers = driver_count(target_conns, !fleet.local.is_empty());
    let rss_before = fleet.total_rss_bytes();
    let cpu_before = fleet.cpu_ms();
    let establish_start = Instant::now();
    let established = AtomicU64::new(0);
    let failed = AtomicU64::new(0);
    let ready = Barrier::new(drivers as usize + 1);
    let release = AtomicBool::new(false);

    let (probe_latencies, probe_failures, probe_seconds, establish_seconds, rss_after, cpu_ms, largest_rss, held_total) =
        std::thread::scope(|scope| -> Fallible<_> {
            let handles: Vec<_> = (0..drivers)
                .map(|driver_id| {
                    let endpoints = &endpoints;
                    let auth = auth.as_deref();
                    let established = &established;
                    let failed = &failed;
                    let ready = &ready;
                    let release = &release;
                    scope.spawn(move || {
                        run_conns_driver(
                            driver_id,
                            drivers,
                            target_conns,
                            endpoints,
                            auth,
                            established,
                            failed,
                            ready,
                            release,
                            establish_start,
                        )
                    })
                })
                .collect();

            ready.wait();
            let establish_seconds = establish_start.elapsed().as_secs_f64();
            std::thread::sleep(Duration::from_millis(CONNS_SETTLE_MS));
            let rss_after = fleet.total_rss_bytes();
            let largest_rss = fleet.rss_bytes();
            let probe_result = probe_health(&fleet.urls, plan.seconds);
            let cpu_ms = fleet.cpu_ms().saturating_sub(cpu_before);
            release.store(true, Ordering::Release);

            let mut held_total: u64 = 0;
            for handle in handles {
                held_total += handle.join().expect("conns driver")?;
            }
            let (probe_latencies, probe_failures, probe_seconds) = probe_result?;
            Ok((
                probe_latencies,
                probe_failures,
                probe_seconds,
                establish_seconds,
                rss_after,
                cpu_ms,
                largest_rss,
                held_total,
            ))
        })?;

    let failed_total = failed.load(Ordering::Relaxed);
    let rss_delta = rss_after.saturating_sub(rss_before);
    let bytes_per_conn = rss_delta as f64 / held_total.max(1) as f64;
    let ops = probe_latencies.len() as u64;
    let ops_per_s = ops as f64 / probe_seconds;
    let p50 = measure::percentile(&probe_latencies, 0.5);
    let p99 = measure::percentile(&probe_latencies, 0.99);
    eprintln!(
        "fleet conns: {held_total}/{target_conns} open ({failed_total} failed) in {establish_seconds:.1} s, RSS {} -> {} ({bytes_per_conn:.0} B/conn), live probes {ops_per_s:.0}/s p50={p50:.2} ms p99={p99:.2} ms ({probe_failures} failed)",
        measure::bytes(rss_before),
        measure::bytes(rss_after),
    );
    json_line(
        plan,
        &[
            ("servers", count.to_string()),
            ("agents", target_conns.to_string()),
            ("workload", quoted("conns")),
            ("connections", held_total.to_string()),
            ("failed", failed_total.to_string()),
            ("establish_seconds", format!("{establish_seconds:.3}")),
            ("rss_before_bytes", rss_before.to_string()),
            ("rss_after_bytes", rss_after.to_string()),
            ("rss_delta_bytes", rss_delta.to_string()),
            ("bytes_per_conn", format!("{bytes_per_conn:.1}")),
            ("operations", ops.to_string()),
            ("seconds", format!("{probe_seconds:.3}")),
            ("ops_per_s", format!("{ops_per_s:.1}")),
            ("p50_ms", format!("{p50:.3}")),
            ("p99_ms", format!("{p99:.3}")),
            ("contended", "0".to_string()),
            ("conflicts", "0".to_string()),
            ("refused", probe_failures.to_string()),
            ("server_cpu_ms", cpu_ms.to_string()),
            ("largest_rss_bytes", largest_rss.to_string()),
        ],
    );
    Ok(vec![
        count.to_string(),
        target_conns.to_string(),
        format!(
            "conns: {} open ({bytes_per_conn:.0} B/conn), live probes",
            measure::count(held_total)
        ),
        measure::count(ops),
        format!("{ops_per_s:.0}"),
        measure::ms(p50),
        measure::ms(p99),
        "n/a".to_string(),
        "n/a".to_string(),
        measure::ms(cpu_ms as f64 * 1000.0 / ops.max(1) as f64),
        measure::bytes(largest_rss),
    ])
}

fn rows(plan: &FleetPlan, fleet: &Fleet, table: &mut Table, run_index: &mut u64, slot: &mut u64) -> Fallible<()> {
    let default_team_refs = env_team_refs()?;
    for &agents in plan.agents {
        for workload in plan.workloads {
            *run_index += 1;
            wait_for_slot(plan, *slot);
            *slot += 1;
            let row = match parse_workload(workload, default_team_refs)? {
                WorkloadKind::Hot => land_row(plan, fleet, agents, *run_index, None)?,
                WorkloadKind::Team(refs) => land_row(plan, fleet, agents, *run_index, Some(refs))?,
                WorkloadKind::Reads => read_row(plan, fleet, agents)?,
                WorkloadKind::Conns(override_count) => conns_row(plan, fleet, override_count.unwrap_or(agents))?,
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
    let team_refs = max_team_refs(plan)?;
    if plan.build != Build::Off {
        let begin = Instant::now();
        build_repository_refs(plan.seed, plan.files, plan.history, &url, team_refs)?;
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
        "{} files and {} changesets of history on {store}. Agents run over an event-driven Poller client engine: each agent holds its own keep-alive connections, lands through the server that owns its ref (hash of the ref name modulo the server count) and reads through server agent mod N. Server CPU comes from each server's /v1/stats. When agents and servers share a machine, aggregate throughput is bounded by its cores, not by the servers.",
        measure::count(plan.files),
        measure::count(plan.history)
    ));
    Ok(table)
}
