mod tier;

use nanoversion_core::{Canary, Config, Hash, Namespace, Refusal, Repo, StoreError};
use nanoversion_http::{Handler, Request, Response, Server, ServerConfig};
use nanoversion_protocol::{Limits, ObjectSource, RemoteConfig, RemoteRepo, RepoService, refusal_response, serve_objects};
use nanoversion_stores::address::Credentials;
use std::collections::BTreeMap;
use std::sync::Arc;
use tier::{Cache, Counters, DiskCache, MemoryCache, Tier};

const USAGE: &str = "usage:
  nv-server serve --listen ADDR --store memory|dir:PATH|s3://HOST/BUCKET|postgres://HOST/DB [--workers N]
  nv-server cache --listen ADDR --upstream URL --bytes-max N [--workers N]
  nv-server daemon --listen ADDR --upstream URL --dir PATH --bytes-max N [--workers N]";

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

fn repo_config() -> Config {
    Config {
        author_bytes_max: 1024,
        message_bytes_max: 64 * 1024,
        changes_max: 100_000,
        blob_bytes_max: 128 * 1024 * 1024,
        tree_entries_max: 1_000_000,
        land_attempts_max: 64,
        merge_lines_max: 1_000_000,
        history_entries_max: 10_000,
        canary: Canary::None,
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
    let store = nanoversion_stores::open(required(&flags, "store")?, &credentials, nanoversion_stores::Config::default())
        .map_err(|error| format!("open store: {error:?}"))?;
    let limits = Limits::standard();
    let handler = ServeHandler {
        service: RepoService::new(Repo::new(store, repo_config()), limits),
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
    if on_disk {
        let cache = DiskCache::open(required(&flags, "dir")?.into(), bytes_max)?;
        let handler = TierHandler {
            tier: Tier::new(cache, upstream),
            limits,
        };
        listen(&flags, "daemon", handler)
    } else {
        let handler = TierHandler {
            tier: Tier::new(MemoryCache::new(bytes_max), upstream),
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

impl<O: ObjectSource> ObjectSource for Counted<'_, O> {
    fn get(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        let found = self.inner.get(namespace, key)?;
        if let Some(bytes) = &found {
            Counters::add(&self.counters.served_objects, 1);
            Counters::add(&self.counters.served_bytes, bytes.len() as u64);
        }
        Ok(found)
    }
}

struct ServeHandler<S> {
    service: RepoService<S>,
    counters: Counters,
    limits: Limits,
}

impl<S: nanoversion_core::ObjectStore + nanoversion_core::RefStore + 'static> Handler for ServeHandler<S> {
    fn handle(&self, request: Request) -> Response {
        if request.method == "GET" && request.path() == "/v1/stats" {
            return stats_response(self.counters.lines());
        }
        let counted = Counted {
            inner: &self.service.repo,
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
