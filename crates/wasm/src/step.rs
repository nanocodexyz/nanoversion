use crate::host::{Host, Lookup};
use crate::overlay::Overlay;
use crate::round::{ROUND_PATH, decode_calls, encode_responses, round};
use nanoversion_core::codec::DecodeError;
use nanoversion_core::{Canary, Change, Changeset, Config, Hash, Namespace, Refusal, Repo};
use nanoversion_http::{Handler, Request, Response};
use nanoversion_protocol::wire::{Limits, WriteRequest, decode_wants, encode_objects};
use nanoversion_protocol::{RepoService, refusal_response};

#[derive(Debug, Clone)]
pub struct StepConfig {
    pub repo: Config,
    pub limits: Limits,
    pub needs_max: u64,
    pub rounds_max: u32,
    pub round_rounds_max: u32,
}

impl StepConfig {
    pub fn standard() -> StepConfig {
        StepConfig {
            repo: Config::standard(),
            limits: Limits {
                objects_response_bytes_max: 32 * 1024 * 1024,
                ..Limits::standard()
            },
            needs_max: 1024,
            rounds_max: 64,
            round_rounds_max: 1024,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    pub round: u32,
    pub method: String,
    pub target: String,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Response(Response),
    Need(Vec<(Namespace, Hash)>),
}

pub fn step<H: Host>(host: H, config: &StepConfig, call: Call) -> Outcome {
    assert!(config.needs_max > 0 && config.rounds_max > 0 && config.round_rounds_max > 0);
    let (bound, rounds_max) = if call.target == ROUND_PATH {
        ("round_rounds_max", config.round_rounds_max)
    } else {
        ("rounds_max", config.rounds_max)
    };
    if call.round >= rounds_max {
        return Outcome::Response(refusal_response(&Refusal::Full {
            bound,
            value: u64::from(rounds_max),
        }));
    }
    let request = Request {
        method: call.method,
        target: call.target,
        headers: Vec::new(),
        body: call.body,
    };
    let service = RepoService::new(Repo::new(Overlay::new(host), config.repo.clone()), config.limits);
    let batch = match request.path() {
        "/v1/objects" => Some(false),
        "/v1/frames" => Some(true),
        _ => None,
    };
    let response = if request.method == "POST"
        && let Some(framed) = batch
    {
        objects(&service.repo.store, &request.body, config, call.round, framed)
    } else if request.method == "POST" && request.path() == ROUND_PATH {
        match decode_calls(&request.body, &config.limits) {
            Ok(calls) => {
                prefetch(&service.repo.store, calls.iter().flat_map(|call| hints(call, config)), config);
                if service.repo.store.needs_count() > 0 {
                    return Outcome::Need(service.repo.store.needs());
                }
                Response::new(200, encode_responses(&round(&service, calls))).with_header("content-type", nanoversion_protocol::BINARY_TYPE)
            }
            Err(error) => refusal_response(&Refusal::Invalid {
                what: format!("round calls: {error:?}"),
            }),
        }
    } else {
        prefetch(&service.repo.store, hints(&request, config), config);
        if service.repo.store.needs_count() > 0 {
            return Outcome::Need(service.repo.store.needs());
        }
        service.handle(request)
    };
    let store = &service.repo.store;
    let needs = store.needs();
    if !needs.is_empty() && config.repo.canary != Canary::StepAnswersOnMiss {
        return Outcome::Need(needs.into_iter().take(config.needs_max as usize).collect());
    }
    match store.publish() {
        Ok(_) => Outcome::Response(response),
        Err(error) => Outcome::Response(refusal_response(&Refusal::Store(error))),
    }
}

fn prefetch<H: Host>(store: &Overlay<H>, hints: impl Iterator<Item = (Namespace, Hash)>, config: &StepConfig) {
    for (namespace, key) in hints.take(config.needs_max as usize) {
        store.lookup(namespace, &key);
    }
}

fn changesets(text: &str) -> Vec<(Namespace, Hash)> {
    text.split('/')
        .filter_map(|part| Hash::from_hex(part).ok())
        .map(|key| (Namespace::Changeset, key))
        .collect()
}

fn hints(request: &Request, config: &StepConfig) -> std::vec::IntoIter<(Namespace, Hash)> {
    hints_of(request, config).into_iter()
}

fn hints_of(request: &Request, config: &StepConfig) -> Vec<(Namespace, Hash)> {
    let path = request.path().strip_prefix("/v1/").unwrap_or_default();
    let (endpoint, rest) = path.split_once('/').unwrap_or((path, ""));
    let first = rest.split('/').next().unwrap_or_default();
    match (request.method.as_str(), endpoint) {
        ("POST", "commit") => match Changeset::decode(&request.body, &config.limits.changeset()) {
            Ok(changeset) => changeset_hints(&changeset),
            Err(_) => Vec::new(),
        },
        ("POST", "write") => match WriteRequest::decode(&request.body, &config.limits) {
            Ok(write) => write.parent.map(|parent| (Namespace::Changeset, parent)).into_iter().collect(),
            Err(_) => Vec::new(),
        },
        ("POST", "land") => changesets(rest.rsplit('/').next().unwrap_or_default()),
        ("POST", "rebase") | ("GET", "diff" | "merge-base" | "is-ancestor") => changesets(rest),
        ("GET", "changeset" | "root-tree" | "history" | "blame" | "file") => changesets(first),
        _ => Vec::new(),
    }
}

fn changeset_hints(changeset: &Changeset) -> Vec<(Namespace, Hash)> {
    let parents = changeset.parents.iter().map(|parent| (Namespace::Changeset, *parent));
    let blobs = changeset.changes.iter().filter_map(|change| match change {
        Change::Put { blob, .. } => Some((Namespace::Blob, *blob)),
        Change::Delete { .. } => None,
    });
    parents.chain(blobs).collect()
}

fn objects<H: Host>(store: &Overlay<H>, body: &[u8], config: &StepConfig, round: u32, framed: bool) -> Response {
    let wants = match decode_wants(body, config.limits.objects_wants_max) {
        Ok(wants) => wants,
        Err(DecodeError::Length { length_max, .. }) => {
            return refusal_response(&Refusal::Full {
                bound: "objects_wants_max",
                value: length_max,
            });
        }
        Err(error) => {
            return refusal_response(&Refusal::Invalid {
                what: format!("wants {error:?}"),
            });
        }
    };
    let window = wants.len().min(config.needs_max as usize);
    let mut answered: Vec<Option<Vec<u8>>> = Vec::with_capacity(window);
    let mut bytes_total = 0u64;
    let mut first_unknown: Option<usize> = None;
    for (index, (namespace, key)) in wants.iter().enumerate() {
        if first_unknown.is_some() && index >= window {
            break;
        }
        let object = match store.lookup(*namespace, key) {
            Lookup::Found(bytes) if framed => Some(nanoversion_core::frame::raw(&bytes)),
            Lookup::Found(bytes) => Some(bytes),
            Lookup::Absent => None,
            Lookup::Unknown => {
                first_unknown.get_or_insert(index);
                continue;
            }
        };
        if first_unknown.is_some() {
            continue;
        }
        let bytes = 5 + object.as_ref().map_or(0, Vec::len) as u64;
        if !answered.is_empty() && bytes_total + bytes > config.limits.objects_response_bytes_max {
            break;
        }
        bytes_total += bytes;
        answered.push(object);
    }
    let complete = first_unknown.is_none_or(|index| index >= window) || (round > 0 && !answered.is_empty());
    if complete {
        store.forget_needs();
    }
    Response::new(200, encode_objects(&answered)).with_header("content-type", nanoversion_protocol::BINARY_TYPE)
}
