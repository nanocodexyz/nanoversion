mod collect;
mod keyhash;
mod mirror;
mod pool;
mod readcache;
mod segments;
mod tier;

use nanoversion_auth::{Claims, Keyring, Scope, hex_encode};
use nanoversion_core::generation::Generations;
use nanoversion_core::{Canary, Config, FramedConfig, FramedStore, Hash, Namespace, Refusal, Repo, StoreError};
use nanoversion_http::{Handler, Reply, Request, Response, Server, ServerConfig};
use nanoversion_protocol::{
    Auth, CombinerConfig, Forward, Gate, Limits, ObjectSource, Peers, RemoteConfig, RemoteRepo, RepoService, refusal_response,
    serve_objects,
};
use nanoversion_stores::address::Credentials;
use nanoversion_stores::{AnyStore, Cached};
use pool::{Pooled, WORKER_QUEUE_REQUESTS_MIN};
use readcache::{FastGet, READ_CACHE_BYTES_DEFAULT, ReadCache, ReadCached};
use segments::SegmentCache;
use std::collections::BTreeMap;
use std::sync::Arc;
use tier::{Cache, Counters, MemoryCache, Tier};

const USAGE: &str = "usage:
  nv-server serve --listen ADDR --store memory|dir:PATH|log:PATH|shards:URL|URL|s3://HOST/BUCKET|postgres://HOST/DB
    [--event-loops N] [--workers N] [--server-mode events|threads] [--connections-max N] [--connections-pending N] [--idle-timeout-ms N] [--sync-writes 1|0] [--log-index-entries-max N] [--land-combiner on|off] [--land-mailbox N] [--land-writers N]
    [--peers URL,URL,... (--peer-index I | --advertise URL): every serve process lists all of them in one order; a land for a ref
     another one owns (FNV-1a of the ref name mod N) is forwarded to it, with NV_PEER_TOKEN] [--pool-connections N] [--store-cache-bytes N (default 1 GiB over postgres, s3 and shards, else 0)] [--read-cache-bytes N (default 64 MiB)]
  nv-server cache --listen ADDR --upstream URL --bytes-max N [--event-loops N] [--workers N] [--idle-timeout-ms N]
  nv-server daemon --listen ADDR --upstream URL --dir PATH --bytes-max N [--segment-bytes-max N] [--event-loops N] [--workers N] [--idle-timeout-ms N]
  nv-server keygen [--id ID]
  nv-server token --scope read|land|admin [--repo NAME] [--ttl-s N] [--refs PREFIX] [--subject S] [--key-id ID]
  serve also takes [--compress on|off]; cache and daemon take [--verify on|off] (default on for cache, off for daemon)
  serve, cache and daemon take [--repo NAME] [--auth on|off]: with keys in NV_AUTH_KEYS or --auth-keys FILE
    ('id:hex' entries, the first signs, all verify) every request but /v1/health needs a token of the right scope;
    without keys (the default) a server is open to everyone; cache and daemon send NV_TOKEN upstream
  serve, cache and daemon take [--tls-cert PEM --tls-key PEM] to answer https
  nv-server mirror --from URL --to URL [--from-format framed|raw] [--to-format framed|raw] [--derive on|off]
    [--compress on|off] [--chain-steps N] [--delta-depth-max N] [--every SECONDS] [--changesets-max N]
  mirror copies every ref and what it reaches from one store to another, once or every SECONDS
  serve takes [--previous-store URL [--collect-every SECONDS] [--collect-passes N]] to collect garbage: it serves the
    new --store, copies on read what it needs from the previous one, moves what the refs reach, then stops reading it";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--help" | "-h" | "help") => {
            println!("{USAGE}");
            return;
        }
        Some("--version" | "-V") => {
            println!("nv-server {}", env!("CARGO_PKG_VERSION"));
            return;
        }
        _ => {}
    }
    let result = match args.first().map(String::as_str) {
        Some("serve") => serve(&args[1..]),
        Some("cache") => tier(&args[1..], false),
        Some("daemon") => tier(&args[1..], true),
        Some("keygen") => keygen(&args[1..]),
        Some("token") => token(&args[1..]),
        Some("mirror") => mirror::run(&args[1..]),
        _ => Err(USAGE.to_string()),
    };
    if let Err(error) = result {
        eprintln!("nv-server: {error}");
        std::process::exit(2);
    }
}

fn parse_flags(args: &[String]) -> Result<BTreeMap<String, String>, String> {
    let mut flags = BTreeMap::new();
    let mut rest = args.iter();
    while let Some(flag) = rest.next() {
        let name = flag
            .strip_prefix("--")
            .ok_or_else(|| format!("unexpected argument {flag}\n{USAGE}"))?;
        let value = rest.next().ok_or_else(|| format!("--{name} needs a value"))?;
        flags.insert(name.to_string(), value.clone());
    }
    Ok(flags)
}

fn required<'a>(flags: &'a BTreeMap<String, String>, name: &str) -> Result<&'a str, String> {
    flags
        .get(name)
        .map(String::as_str)
        .ok_or_else(|| format!("--{name} is required\n{USAGE}"))
}

fn number(flags: &BTreeMap<String, String>, name: &str, default: u64) -> Result<u64, String> {
    match flags.get(name) {
        Some(text) => text.parse::<u64>().map_err(|_| format!("--{name} {text:?} is not a number")),
        None => Ok(default),
    }
}

const EVENT_LOOPS_MIN: u64 = 1;
const EVENT_LOOPS_MAX: u64 = 32;
const WORKERS_LOCAL_MIN: u64 = 16;
const WORKERS_LOCAL_MAX: u64 = 128;
const WORKERS_REMOTE_MIN: u64 = 64;
const WORKERS_REMOTE_MAX: u64 = 256;

fn default_event_loops(cores: u64) -> u64 {
    cores.clamp(EVENT_LOOPS_MIN, EVENT_LOOPS_MAX)
}

fn default_workers(cores: u64, remote: bool) -> u64 {
    match remote {
        true => (cores * 4).clamp(WORKERS_REMOTE_MIN, WORKERS_REMOTE_MAX),
        false => cores.clamp(WORKERS_LOCAL_MIN, WORKERS_LOCAL_MAX),
    }
}

fn server_config(flags: &BTreeMap<String, String>, remote: bool) -> Result<(ServerConfig, u64), String> {
    let cores = std::thread::available_parallelism().map_or(1, |count| count.get() as u64);
    let mut config = ServerConfig::standard();
    let event_loops = number(flags, "event-loops", default_event_loops(cores))?;
    let workers_count = number(flags, "workers", default_workers(cores, remote))?;
    config.connections_pending_max = number(flags, "connections-pending", config.connections_pending_max)?;
    config.connections_max = number(flags, "connections-max", config.connections_max)?;
    config.idle_timeout_ms = number(flags, "idle-timeout-ms", config.idle_timeout_ms)?;
    config.threads_per_connection = match flags.get("server-mode").map(String::as_str) {
        None | Some("events") => false,
        Some("threads") => true,
        Some(other) => return Err(format!("--server-mode {other:?} is not events or threads")),
    };
    if config.connections_max == 0 {
        return Err("--connections-max must be at least 1".to_string());
    }
    if config.connections_pending_max == 0 {
        return Err("--connections-pending must be at least 1".to_string());
    }
    if config.idle_timeout_ms == 0 {
        return Err("--idle-timeout-ms must be at least 1".to_string());
    }
    if event_loops == 0 {
        return Err("--event-loops must be at least 1".to_string());
    }
    if workers_count == 0 {
        return Err("--workers must be at least 1".to_string());
    }
    let tls = flags.contains_key("tls-cert") || flags.contains_key("tls-key");
    config.workers_count = match config.threads_per_connection || tls {
        true => workers_count,
        false => event_loops,
    };
    Ok((config, workers_count))
}

const LAND_WRITERS_REMOTE: u64 = 64;
const LAND_MAILBOX_DEFAULT: u64 = 16_384;
const STORE_CACHE_BYTES_DEFAULT: u64 = 1 << 30;
const SEGMENT_BYTES_MAX_DEFAULT: u64 = 64 * 1024 * 1024;

fn switch(flags: &BTreeMap<String, String>, name: &str, default: bool) -> Result<bool, String> {
    match flags.get(name).map(String::as_str) {
        None => Ok(default),
        Some("on") => Ok(true),
        Some("off") => Ok(false),
        Some(text) => Err(format!("--{name} {text:?} is not on or off")),
    }
}

fn environment(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

pub const REPO_DEFAULT: &str = "default";
pub const TOKEN_TTL_S_DEFAULT: u64 = 3600;
pub const KEY_SECRET_BYTES: usize = 32;

fn keyring(flags: &BTreeMap<String, String>) -> Result<Option<Keyring>, String> {
    let text = match flags.get("auth-keys") {
        Some(path) => Some(std::fs::read_to_string(path).map_err(|error| format!("read --auth-keys {path}: {error}"))?),
        None => environment("NV_AUTH_KEYS"),
    };
    text.map(|text| Keyring::parse(&text).map_err(|error| format!("auth keys: {error:?}")))
        .transpose()
}

fn auth(flags: &BTreeMap<String, String>) -> Result<Option<Auth>, String> {
    if !switch(flags, "auth", true)? {
        return Ok(None);
    }
    Ok(keyring(flags)?.map(|keyring| Auth {
        keyring,
        repo: flags.get("repo").cloned().unwrap_or_else(|| REPO_DEFAULT.to_string()),
        canary: Canary::None,
    }))
}

fn listen<H: Handler>(
    flags: &BTreeMap<String, String>,
    role: &str,
    handler: H,
    remote: bool,
    read_cache: Option<Arc<ReadCache>>,
    queue_requests_min: u64,
) -> Result<(), String> {
    let (config, workers_count) = server_config(flags, remote)?;
    let server = Server::bind(required(flags, "listen")?, config).map_err(|error| format!("{error:?}"))?;
    let address = server.local_addr().map_err(|error| format!("{error:?}"))?;
    let auth = auth(flags)?;
    let fast_cache = read_cache.clone().filter(|_| auth.is_none());
    let mode = match &auth {
        Some(auth) => format!(
            "tokens for repository {} with keys {:?}",
            auth.repo,
            auth.keyring.ids().collect::<Vec<_>>()
        ),
        None => "no auth".to_string(),
    };
    match (flags.get("tls-cert"), flags.get("tls-key")) {
        (None, None) if !config.threads_per_connection => {
            let pooled = Pooled::new(handler, workers_count, config.connections_pending_max.max(queue_requests_min))?;
            let cached = ReadCached::new(pooled, read_cache);
            let gate = Arc::new(FastGet::new(Gate::new(cached, auth, Limits::standard()), fast_cache));
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            nanoversion_http::stop_on_signals().map_err(|error| format!("{error:?}"))?;
            eprintln!(
                "nv-server {role} listening on http://{address} ({mode}, {} loops, {workers_count} workers)",
                config.workers_count
            );
            let served = server.serve(gate).map_err(|error| format!("{error:?}"));
            eprintln!("nv-server {role} stopped");
            served
        }
        (None, None) => {
            let cached = ReadCached::new(handler, read_cache);
            let gate = Arc::new(Gate::new(cached, auth, Limits::standard()));
            eprintln!("nv-server {role} listening on http://{address} ({mode}, {workers_count} threads)");
            server.serve(gate).map_err(|error| format!("{error:?}"))
        }
        (Some(certificate), Some(key)) => {
            let cached = ReadCached::new(handler, read_cache);
            let gate = Arc::new(Gate::new(cached, auth, Limits::standard()));
            serve_tls(server, gate, certificate, key, role, &address, &mode)
        }
        _ => Err("--tls-cert and --tls-key go together".to_string()),
    }
}

#[cfg(feature = "tls")]
fn serve_tls<H: Handler>(
    server: Server,
    handler: Arc<H>,
    certificate: &str,
    key: &str,
    role: &str,
    address: &std::net::SocketAddr,
    mode: &str,
) -> Result<(), String> {
    let config = nanoversion_http::tls::server_config(certificate, key).map_err(|error| format!("{error:?}"))?;
    eprintln!("nv-server {role} listening on https://{address} ({mode})");
    server.serve_tls(handler, config).map_err(|error| format!("{error:?}"))
}

#[cfg(not(feature = "tls"))]
fn serve_tls<H: Handler>(
    _server: Server,
    _handler: Arc<H>,
    _certificate: &str,
    _key: &str,
    _role: &str,
    _address: &std::net::SocketAddr,
    _mode: &str,
) -> Result<(), String> {
    Err("--tls-cert needs nv-server built with the tls feature".to_string())
}

fn keygen(args: &[String]) -> Result<(), String> {
    let flags = parse_flags(args)?;
    let id = flags.get("id").map_or("k1", String::as_str);
    let mut secret = [0u8; KEY_SECRET_BYTES];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut file| std::io::Read::read_exact(&mut file, &mut secret))
        .map_err(|error| format!("read /dev/urandom: {error}"))?;
    let entry = format!("{id}:{}", hex_encode(&secret));
    Keyring::parse(&entry).map_err(|error| format!("key: {error:?}"))?;
    println!("{entry}");
    Ok(())
}

fn token(args: &[String]) -> Result<(), String> {
    let flags = parse_flags(args)?;
    let keyring = keyring(&flags)?.ok_or("token needs keys in NV_AUTH_KEYS or --auth-keys FILE")?;
    let scope_name = required(&flags, "scope")?;
    let scope = Scope::from_name(scope_name).ok_or_else(|| format!("--scope {scope_name:?} is not read, land or admin"))?;
    let ttl_s = number(&flags, "ttl-s", TOKEN_TTL_S_DEFAULT)?;
    if ttl_s == 0 {
        return Err("--ttl-s must be positive".to_string());
    }
    let key_id = flags.get("key-id").cloned().unwrap_or_else(|| keyring.signing().id.clone());
    if !keyring.ids().any(|id| id == key_id) {
        return Err(format!("--key-id {key_id:?} is not in the keyring"));
    }
    let claims = Claims {
        key_id,
        repo: flags.get("repo").cloned().unwrap_or_else(|| REPO_DEFAULT.to_string()),
        scope,
        refs_prefix: flags.get("refs").cloned().unwrap_or_default(),
        expires_s: nanoversion_protocol::system_now_s().saturating_add(ttl_s),
        subject: flags.get("subject").cloned().unwrap_or_default(),
    };
    let bounded = !claims.repo.is_empty()
        && claims.repo.len() <= nanoversion_auth::REPO_BYTES_MAX
        && claims.refs_prefix.len() <= nanoversion_auth::REFS_PREFIX_BYTES_MAX
        && claims.subject.len() <= nanoversion_auth::SUBJECT_BYTES_MAX;
    if !bounded {
        return Err("--repo, --refs or --subject is empty or too long".to_string());
    }
    println!("{}", keyring.mint(&claims));
    Ok(())
}

fn credentials() -> Credentials {
    Credentials {
        access_key: environment("AWS_ACCESS_KEY_ID"),
        secret_key: environment("AWS_SECRET_ACCESS_KEY"),
        user: environment("PGUSER"),
        password: environment("PGPASSWORD"),
    }
}

fn serve(args: &[String]) -> Result<(), String> {
    let flags = parse_flags(args)?;
    let credentials = credentials();
    let defaults = nanoversion_stores::Config::default();
    let config = nanoversion_stores::Config {
        sync_writes: number(&flags, "sync-writes", u64::from(defaults.sync_writes))? != 0,
        log_index_entries_max: number(&flags, "log-index-entries-max", defaults.log_index_entries_max)?,
        pool_connections_max: u32::try_from(number(&flags, "pool-connections", u64::from(defaults.pool_connections_max))?)
            .map_err(|_| "--pool-connections fits u32".to_string())?,
        ..defaults
    };
    if config.pool_connections_max == 0 {
        return Err("--pool-connections must be at least 1".to_string());
    }
    if config.log_index_entries_max == 0 {
        return Err("--log-index-entries-max must be at least 1".to_string());
    }
    let previous = match flags.get("previous-store") {
        Some(url) => {
            Some(nanoversion_stores::open(url, &credentials, config.clone()).map_err(|error| format!("open previous store: {error:?}"))?)
        }
        None => None,
    };
    let collecting = previous.is_some();
    let store =
        nanoversion_stores::open(required(&flags, "store")?, &credentials, config).map_err(|error| format!("open store: {error:?}"))?;
    let usage = store.log_usage();
    eprintln!(
        "nv-server serve: store holds {} indexed objects in {} segments, index {} bytes",
        usage.objects, usage.segments, usage.index_bytes
    );
    let mut framed = FramedConfig::standard();
    framed.compress = switch(&flags, "compress", true)?;
    if !framed.compress {
        framed.train_sample_bytes = 0;
    }
    let remote = matches!(store, AnyStore::Postgres(_) | AnyStore::S3(_) | AnyStore::Sharded(_));
    let cache_bytes = number(&flags, "store-cache-bytes", if remote { STORE_CACHE_BYTES_DEFAULT } else { 0 })?;
    let generations = collect::generations(store, previous)?;
    if collecting {
        let every = std::time::Duration::from_secs(number(&flags, "collect-every", 10)?);
        let passes = number(&flags, "collect-passes", 2)?;
        let (handle, framed) = (generations.clone(), framed.clone());
        std::thread::spawn(move || collect::collect(handle, framed, every, passes));
    }
    let store =
        FramedStore::open(Cached::new(generations, cache_bytes), framed).map_err(|error| format!("open framed store: {error:?}"))?;
    nanoversion_core::hash::check_scheme(&store).map_err(|refusal| format!("open store: {refusal:?}"))?;
    let limits = Limits::standard();
    let mut service = RepoService::new(Repo::new(store, Config::standard()), limits);
    let mut combiner = CombinerConfig::standard();
    combiner.mailbox_lands_max = number(&flags, "land-mailbox", LAND_MAILBOX_DEFAULT)?;
    if combiner.mailbox_lands_max == 0 {
        return Err("--land-mailbox must be at least 1".to_string());
    }
    let cores = std::thread::available_parallelism().map_or(1, |count| count.get() as u64);
    combiner.writers_count = number(&flags, "land-writers", if remote { LAND_WRITERS_REMOTE } else { cores })?;
    match flags.get("land-combiner").map(String::as_str) {
        None | Some("on") => service = service.with_combiner(combiner),
        Some("off") => {}
        Some(other) => return Err(format!("--land-combiner {other:?} is not on or off")),
    }
    if let Some(list) = flags.get("peers") {
        service = service.with_peers(peers(list, &flags)?);
    }
    let read_cache_bytes = number(&flags, "read-cache-bytes", READ_CACHE_BYTES_DEFAULT)?;
    let read_cache = (read_cache_bytes > 0).then(|| Arc::new(ReadCache::new(read_cache_bytes)));
    let handler = ServeHandler {
        service,
        counters: Counters::default(),
        limits,
        read_cache: read_cache.clone(),
    };
    let queue_requests_min = combiner.mailbox_lands_max.saturating_mul(2).max(WORKER_QUEUE_REQUESTS_MIN);
    listen(&flags, "serve", handler, remote, read_cache, queue_requests_min)
}

const PEER_IDLE_CONNECTIONS_MAX: u64 = 1024;

fn normalize_url(url: &str) -> &str {
    url.trim_end_matches('/')
}

fn peer_index(urls: &[&str], flags: &BTreeMap<String, String>) -> Result<u64, String> {
    if urls.is_empty() {
        return Err("--peers must list at least one URL".to_string());
    }
    let explicit = match flags.get("peer-index") {
        Some(text) => Some(text.parse::<u64>().map_err(|_| format!("--peer-index {text:?} is not a number"))?),
        None => None,
    };
    let advertised = match flags.get("advertise") {
        Some(url) => {
            let target = normalize_url(url);
            let mut matches = urls
                .iter()
                .enumerate()
                .filter_map(|(position, candidate)| (normalize_url(candidate) == target).then_some(position as u64));
            let found = matches
                .next()
                .ok_or_else(|| format!("--advertise {url:?} did not match any entry in --peers"))?;
            if matches.next().is_some() {
                return Err(format!("--advertise {url:?} matched multiple entries in --peers"));
            }
            Some(found)
        }
        None => None,
    };
    let index = match (explicit, advertised) {
        (Some(explicit), Some(advertised)) if explicit != advertised => {
            return Err(format!("--peer-index {explicit} disagrees with --advertise index {advertised}"));
        }
        (Some(explicit), _) => explicit,
        (None, Some(advertised)) => advertised,
        (None, None) => return Err(format!("--peer-index or --advertise is required with {} --peers", urls.len())),
    };
    if index as usize >= urls.len() {
        return Err(format!("--peer-index {index} must be below the {} --peers", urls.len()));
    }
    Ok(index)
}

fn peers(list: &str, flags: &BTreeMap<String, String>) -> Result<Peers, String> {
    let urls: Vec<&str> = list.split(',').filter(|url| !url.is_empty()).collect();
    let index = peer_index(&urls, flags)?;
    let mut config = RemoteConfig::standard();
    config.http.idle_connections_max = PEER_IDLE_CONNECTIONS_MAX;
    let token = environment("NV_PEER_TOKEN");
    let remotes = urls
        .iter()
        .enumerate()
        .map(|(position, url)| {
            if position as u64 == index {
                return Ok(None);
            }
            let remote = RemoteRepo::connect(url, config).map_err(|error| format!("peer {url}: {error:?}"))?;
            let remote = match &token {
                Some(token) => remote.with_token(token),
                None => remote,
            };
            Ok(Some(Box::new(remote) as Box<dyn Forward>))
        })
        .collect::<Result<Vec<Option<Box<dyn Forward>>>, String>>()?;
    Ok(Peers { index, remotes })
}

fn tier(args: &[String], on_disk: bool) -> Result<(), String> {
    let flags = parse_flags(args)?;
    let bytes_max = number(&flags, "bytes-max", 0)?;
    if bytes_max == 0 {
        return Err(format!("--bytes-max is required and positive\n{USAGE}"));
    }
    let mut upstream =
        RemoteRepo::connect(required(&flags, "upstream")?, RemoteConfig::standard()).map_err(|error| format!("{error:?}"))?;
    if let Some(token) = environment("NV_TOKEN") {
        upstream = upstream.with_token(&token);
    }
    let limits = Limits::standard();
    let verify = switch(&flags, "verify", !on_disk)?;
    if on_disk {
        let segment_bytes_max = number(&flags, "segment-bytes-max", SEGMENT_BYTES_MAX_DEFAULT)?;
        if segment_bytes_max == 0 {
            return Err("--segment-bytes-max must be positive".to_string());
        }
        let cache = SegmentCache::open(required(&flags, "dir")?.into(), bytes_max, segment_bytes_max)?;
        let handler = TierHandler {
            tier: Tier::new(cache, upstream, verify),
            limits,
        };
        listen(&flags, "daemon", handler, true, None, WORKER_QUEUE_REQUESTS_MIN)
    } else {
        let handler = TierHandler {
            tier: Tier::new(MemoryCache::new(bytes_max), upstream, verify),
            limits,
        };
        listen(&flags, "cache", handler, true, None, WORKER_QUEUE_REQUESTS_MIN)
    }
}

const CLOCK_TICKS_PER_SECOND: u64 = 100;

fn process_cpu_ms() -> u64 {
    let Ok(text) = std::fs::read_to_string("/proc/self/stat") else {
        return 0;
    };
    let Some((_, rest)) = text.rsplit_once(')') else {
        return 0;
    };
    let fields: Vec<u64> = rest
        .split_whitespace()
        .skip(11)
        .take(2)
        .filter_map(|field| field.parse().ok())
        .collect();
    fields.iter().sum::<u64>() * 1000 / CLOCK_TICKS_PER_SECOND
}

fn process_rss_kb() -> u64 {
    let Ok(text) = std::fs::read_to_string("/proc/self/status") else {
        return 0;
    };
    text.lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))
        .and_then(|value| value.split_whitespace().next()?.parse().ok())
        .unwrap_or(0)
}

fn stats_response(text: String) -> Response {
    Response::text(200, &text)
}

struct Counted<'a, O> {
    inner: &'a O,
    counters: &'a Counters,
}

impl<O: ObjectSource> Counted<'_, O> {
    fn count(&self, found: &[Option<Vec<u8>>]) {
        for bytes in found.iter().flatten() {
            Counters::add(&self.counters.served_objects, 1);
            Counters::add(&self.counters.served_bytes, bytes.len() as u64);
        }
    }
}

impl<O: ObjectSource> ObjectSource for Counted<'_, O> {
    fn get(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        let found = self.inner.get(namespace, key)?;
        self.count(std::slice::from_ref(&found));
        Ok(found)
    }
    fn get_frames(&self, wants: &[(Namespace, Hash)]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        let found = self.inner.get_frames(wants)?;
        self.count(&found);
        Ok(found)
    }
}

struct ServeHandler {
    service: RepoService<FramedStore<Cached<Generations<AnyStore>>>>,
    counters: Counters,
    limits: Limits,
    read_cache: Option<Arc<ReadCache>>,
}

impl Handler for ServeHandler {
    fn handle(&self, request: Request) -> Response {
        if request.method == "GET" && request.path() == "/v1/stats" {
            let usage = self.service.repo.store.inner.inner.young().log_usage();
            let lanes = self
                .service
                .combiner
                .as_ref()
                .map(|combiner| combiner.stats.lines())
                .unwrap_or_default();
            let read_cache = self
                .read_cache
                .as_ref()
                .map(|cache| {
                    let stats = cache.stats();
                    format!(
                        "read_cache_objects {}\nread_cache_bytes {}\nread_cache_bytes_max {}\nread_cache_evictions {}\nread_cache_coalesced {}\n",
                        stats.objects, stats.bytes, stats.bytes_max, stats.evictions, stats.coalesced
                    )
                })
                .unwrap_or_default();
            return stats_response(format!(
                "{}{lanes}{read_cache}store_objects {}
store_index_bytes {}
store_segments {}
store_refreshes {}
process_cpu_ms {}
process_rss_kb {}
",
                self.counters.lines(),
                usage.objects,
                usage.index_bytes,
                usage.segments,
                usage.refreshes,
                process_cpu_ms(),
                process_rss_kb()
            ));
        }
        let objects = match &self.service.combiner {
            Some(combiner) => {
                let view = combiner.view();
                let counted = Counted {
                    inner: &view,
                    counters: &self.counters,
                };
                serve_objects(&counted, &request, &self.limits)
            }
            None => {
                let counted = Counted {
                    inner: &*self.service.repo,
                    counters: &self.counters,
                };
                serve_objects(&counted, &request, &self.limits)
            }
        };
        if let Some(response) = objects {
            return response;
        }
        self.service.handle(request)
    }

    fn handle_async(&self, request: Request, reply: Reply) {
        if request.method == "GET" && request.path() == "/v1/health" {
            return reply.send(
                Response::new(200, b"ok".to_vec())
                    .with_header("content-type", nanoversion_protocol::BINARY_TYPE)
                    .with_header(nanoversion_protocol::ID_HEADER, Hash::SCHEME),
            );
        }
        let lands = request.method == "POST" && (request.path().starts_with("/v1/land/") || request.path() == "/v1/write");
        match lands {
            true => self.service.handle_async(request, reply),
            false => reply.send(self.handle(request)),
        }
    }
}

struct TierHandler<C> {
    tier: Tier<C>,
    limits: Limits,
}

impl<C: Cache + 'static> Handler for TierHandler<C> {
    fn handle(&self, request: Request) -> Response {
        if request.method == "GET" && request.path() == "/v1/stats" {
            return stats_response(self.tier.stats());
        }
        if request.method == "GET" && request.path() == "/v1/health" {
            return Response::new(200, b"ok".to_vec());
        }
        serve_objects(&self.tier, &request, &self.limits).unwrap_or_else(|| {
            refusal_response(&Refusal::Invalid {
                what: format!("a tier serves only object endpoints, not {} {}", request.method, request.path()),
            })
        })
    }
}
