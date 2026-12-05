mod segments;
mod tier;

use nanoversion_core::{Config, FramedConfig, FramedStore, Hash, Namespace, Refusal, Repo, StoreError};
use nanoversion_http::{Handler, Request, Response, Server, ServerConfig};
use nanoversion_protocol::{CombinerConfig, Limits, ObjectSource, RemoteConfig, RemoteRepo, RepoService, refusal_response, serve_objects};
use nanoversion_stores::AnyStore;
use nanoversion_stores::address::Credentials;
use segments::SegmentCache;
use std::collections::BTreeMap;
use std::sync::Arc;
use tier::{Cache, Counters, MemoryCache, Tier};

const USAGE: &str = "usage:
  nv-server serve --listen ADDR --store memory|dir:PATH|log:PATH|shards:URL|URL|s3://HOST/BUCKET|postgres://HOST/DB
    [--workers N] [--sync-writes 1|0] [--log-index-entries-max N] [--land-combiner on|off] [--land-mailbox N]
  nv-server cache --listen ADDR --upstream URL --bytes-max N [--workers N]
  nv-server daemon --listen ADDR --upstream URL --dir PATH --bytes-max N [--segment-bytes-max N] [--workers N]
  serve also takes [--compress on|off]; cache and daemon take [--verify on|off] (default on for cache, off for daemon)";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("serve") => serve(&args[1..]),
        Some("cache") => tier(&args[1..], false),
        Some("daemon") => tier(&args[1..], true),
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

fn server_config(flags: &BTreeMap<String, String>) -> Result<ServerConfig, String> {
    let mut config = ServerConfig::standard();
    config.workers_count = number(flags, "workers", config.workers_count)?;
    if config.workers_count == 0 {
        return Err("--workers must be at least 1".to_string());
    }
    Ok(config)
}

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

fn listen<H: Handler>(flags: &BTreeMap<String, String>, role: &str, handler: H) -> Result<(), String> {
    let server = Server::bind(required(flags, "listen")?, server_config(flags)?).map_err(|error| format!("{error:?}"))?;
    let address = server.local_addr().map_err(|error| format!("{error:?}"))?;
    eprintln!("nv-server {role} listening on http://{address}");
    server.serve(Arc::new(handler)).map_err(|error| format!("{error:?}"))
}

fn serve(args: &[String]) -> Result<(), String> {
    let flags = parse_flags(args)?;
    let credentials = Credentials {
        access_key: environment("AWS_ACCESS_KEY_ID"),
        secret_key: environment("AWS_SECRET_ACCESS_KEY"),
        user: environment("PGUSER"),
        password: environment("PGPASSWORD"),
    };
    let defaults = nanoversion_stores::Config::default();
    let config = nanoversion_stores::Config {
        sync_writes: number(&flags, "sync-writes", u64::from(defaults.sync_writes))? != 0,
        log_index_entries_max: number(&flags, "log-index-entries-max", defaults.log_index_entries_max)?,
        ..defaults
    };
    if config.log_index_entries_max == 0 {
        return Err("--log-index-entries-max must be at least 1".to_string());
    }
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
    let store = FramedStore::open(store, framed).map_err(|error| format!("open framed store: {error:?}"))?;
    let limits = Limits::standard();
    let mut service = RepoService::new(Repo::new(store, Config::standard()), limits);
    let mut combiner = CombinerConfig::standard();
    combiner.mailbox_lands_max = number(&flags, "land-mailbox", combiner.mailbox_lands_max)?;
    if combiner.mailbox_lands_max == 0 {
        return Err("--land-mailbox must be at least 1".to_string());
    }
    match flags.get("land-combiner").map(String::as_str) {
        None | Some("on") => service = service.with_combiner(combiner),
        Some("off") => {}
        Some(other) => return Err(format!("--land-combiner {other:?} is not on or off")),
    }
    let handler = ServeHandler {
        service,
        counters: Counters::default(),
        limits,
    };
    listen(&flags, "serve", handler)
}

fn tier(args: &[String], on_disk: bool) -> Result<(), String> {
    let flags = parse_flags(args)?;
    let bytes_max = number(&flags, "bytes-max", 0)?;
    if bytes_max == 0 {
        return Err(format!("--bytes-max is required and positive\n{USAGE}"));
    }
    let upstream = RemoteRepo::connect(required(&flags, "upstream")?, RemoteConfig::standard()).map_err(|error| format!("{error:?}"))?;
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
        listen(&flags, "daemon", handler)
    } else {
        let handler = TierHandler {
            tier: Tier::new(MemoryCache::new(bytes_max), upstream, verify),
            limits,
        };
        listen(&flags, "cache", handler)
    }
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
    service: RepoService<FramedStore<AnyStore>>,
    counters: Counters,
    limits: Limits,
}

impl Handler for ServeHandler {
    fn handle(&self, request: Request) -> Response {
        if request.method == "GET" && request.path() == "/v1/stats" {
            let usage = self.service.repo.store.inner.log_usage();
            return stats_response(format!(
                "{}store_objects {}
store_index_bytes {}
store_segments {}
store_refreshes {}
",
                self.counters.lines(),
                usage.objects,
                usage.index_bytes,
                usage.segments,
                usage.refreshes
            ));
        }
        let counted = Counted {
            inner: &*self.service.repo,
            counters: &self.counters,
        };
        if let Some(response) = serve_objects(&counted, &request, &self.limits) {
            return response;
        }
        self.service.handle(request)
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
