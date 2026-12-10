use crate::host::Host;
use crate::overlay::{NOT_PREFETCHED, Needs, Overlay};
use crate::pack::{PACK_PREFIX, pack, pack_target};
use crate::round::{ROUND_PATH, decode_calls, encode_responses, round};
use crate::shared::Shared;
use crate::stack::Stacks;
use crate::walk::walk;
use crate::write::{COMMIT_PATH, commit_for_land, encode_committed};
use nanoversion_core::blame::blame_key;
use nanoversion_core::cache::TreeCache;
use nanoversion_core::codec::DecodeError;
use nanoversion_core::derived::{Ancestry, DERIVED_ANCESTRY, DERIVED_BLAME, DERIVED_HISTORY_TREE, DERIVED_ROOT_TREE};
use nanoversion_core::dictionary::{DICTIONARY_CONTENT_BYTES_MAX, Dictionary, train};
use nanoversion_core::frame::{decode, parse};
use nanoversion_core::framed::{DERIVED_DICTIONARY, DICTIONARY_REF};
use nanoversion_core::{
    Canary, Change, Changeset, Config, EntryKind, FramedConfig, FramedStore, Hash, Namespace, ObjectStore, Path, RefStore, Refusal, Repo,
    StoreError,
};
use nanoversion_http::{Handler, Request, Response};
use nanoversion_protocol::wire::{Limits, WriteRequest, decode_wants, encode_objects};
use nanoversion_protocol::{BINARY_TYPE, RepoService, percent_decode, query_param, refusal_response};
use std::collections::{BTreeSet, VecDeque};
use std::sync::{Arc, Mutex};

pub const TRAIN_PATH: &str = "/v1/edge/train";
pub const TRAIN_BYTES_PATH: &str = "/v1/edge/train-bytes";
pub const ADOPT_PATH: &str = "/v1/edge/adopt";
pub const COMMITTED_HEADER: &str = "x-nv-committed";
pub const EDGE_DECODED_CACHE_BYTES_MAX: u64 = 4 * 1024 * 1024;
pub const EDGE_REPOS_MAX: usize = 2;
pub const EDGE_TREE_CACHE_ENTRIES_MAX: u64 = 4096;
pub const TRAIN_SAMPLES_MAX: u64 = 4096;
const READ_CHAIN_CHANGESETS_MAX: usize = 256;
const READ_TREE_DIRS_MAX: usize = 512;
const READ_HISTORY_HOPS_MAX: usize = 256;

type Store<H> = FramedStore<Overlay<Arc<H>>>;
type Trees = Arc<Mutex<Arc<TreeCache>>>;
type Opened<H> = (Arc<Store<H>>, Arc<Mutex<Stacks>>, Trees);

#[derive(Debug, Clone)]
pub struct StepConfig {
    pub repo: Config,
    pub limits: Limits,
    pub framed: FramedConfig,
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
            framed: FramedConfig {
                decoded_cache_bytes_max: EDGE_DECODED_CACHE_BYTES_MAX,
                train_sample_bytes: 0,
                ..FramedConfig::standard()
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

pub struct Edge<H: Host> {
    pub config: StepConfig,
    host: Arc<H>,
    needs: Needs,
    stores: Mutex<Vec<(String, Opened<H>)>>,
    selected: Mutex<String>,
}

pub fn step<H: Host>(host: H, config: &StepConfig, call: Call) -> Outcome {
    Edge::new(host, config.clone()).step(call)
}

impl<H: Host> Edge<H> {
    pub fn new(host: H, config: StepConfig) -> Edge<H> {
        assert!(config.needs_max > 0 && config.rounds_max > 0 && config.round_rounds_max > 0);
        assert_eq!(config.framed.train_sample_bytes, 0, "an edge step trains only when asked");
        Edge {
            config,
            host: Arc::new(host),
            needs: Arc::new(Mutex::new(BTreeSet::new())),
            stores: Mutex::new(Vec::new()),
            selected: Mutex::new(String::new()),
        }
    }

    pub fn select(&self, repo: &str) {
        let mut selected = self.selected.lock().expect("edge selected lock");
        if *selected != repo {
            *selected = repo.to_string();
        }
    }

    pub fn reset(&self) {
        self.stores.lock().expect("edge stores lock").clear();
    }

    fn open(&self) -> Result<Opened<H>, StoreError> {
        let repo = self.selected.lock().expect("edge selected lock").clone();
        let mut stores = self.stores.lock().expect("edge stores lock");
        if let Some(position) = stores.iter().position(|(name, _)| *name == repo) {
            let entry = stores.remove(position);
            let store = Arc::clone(&entry.1.0);
            let stacks = Arc::clone(&entry.1.1);
            let trees = Arc::clone(&entry.1.2);
            stores.push(entry);
            drop(stores);
            store.inner.begin();
            if store.current_dictionary().is_none() {
                adopt_dictionary(&store)?;
            }
            return Ok((store, stacks, trees));
        }
        self.needs.lock().expect("needs lock").clear();
        let overlay = Overlay::with_needs(Arc::clone(&self.host), Arc::clone(&self.needs));
        let store = Arc::new(FramedStore::open(overlay, self.config.framed.clone())?);
        if stores.len() >= EDGE_REPOS_MAX {
            stores.remove(0);
        }
        let stacks = Arc::new(Mutex::new(Stacks::default()));
        let trees: Trees = Arc::new(Mutex::new(fresh_trees()));
        stores.push((repo, (Arc::clone(&store), Arc::clone(&stacks), Arc::clone(&trees))));
        assert!(stores.len() <= EDGE_REPOS_MAX);
        Ok((store, stacks, trees))
    }

    pub fn step(&self, call: Call) -> Outcome {
        let config = &self.config;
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
        let (store, stacks, trees) = match self.open() {
            Ok(opened) => opened,
            Err(error) => {
                let needs: Vec<(Namespace, Hash)> = self.needs.lock().expect("needs lock").iter().copied().collect();
                return match needs.is_empty() {
                    true => Outcome::Response(refusal_response(&Refusal::Store(error))),
                    false => Outcome::Need(needs),
                };
            }
        };
        let request = Request {
            method: call.method,
            target: call.target,
            headers: Vec::new(),
            body: call.body,
        };
        let tree_cache = Arc::clone(&trees.lock().expect("edge trees lock"));
        let service = RepoService::new(
            Repo::sharing_cache(Shared(Arc::clone(&store)), config.repo.clone(), tree_cache),
            config.limits,
        );
        let overlay = &store.inner;
        let mut moved = Vec::new();
        let batch = match request.path() {
            "/v1/objects" => Some(false),
            "/v1/frames" => Some(true),
            _ => None,
        };
        let response = if request.method == "POST"
            && let Some(framed) = batch
        {
            objects(&store, &request.body, config, call.round, framed)
        } else if request.method == "POST" && request.path() == ROUND_PATH {
            match decode_calls(&request.body, &config.limits) {
                Ok(calls) => {
                    prefetch(overlay, calls.iter().flat_map(|call| hints(call, config)), config);
                    let held = stacks.lock().expect("edge stacks lock");
                    walk(&service.repo, &calls, &config.limits, call.round, &held);
                    if overlay.needs_count() > 0 {
                        return Outcome::Need(overlay.needs());
                    }
                    let answered = round(&service, calls, &held, &mut moved);
                    Response::new(200, encode_responses(&answered)).with_header("content-type", BINARY_TYPE)
                }
                Err(error) => refusal_response(&Refusal::Invalid {
                    what: format!("round calls: {error:?}"),
                }),
            }
        } else if request.method == "POST" && request.path() == TRAIN_PATH {
            train_dictionary(&store, &request.body, config, true)
        } else if request.method == "POST" && request.path() == TRAIN_BYTES_PATH {
            train_dictionary(&store, &request.body, config, false)
        } else if request.method == "POST" && request.path() == ADOPT_PATH {
            match store.put_dictionary(&request.body) {
                Ok(dictionary) => Response::new(200, dictionary.hash.0.to_vec()).with_header("content-type", BINARY_TYPE),
                Err(error) => refusal_response(&Refusal::Store(error)),
            }
        } else if request.method == "GET" && request.path().starts_with(PACK_PREFIX) {
            if let Some((namespace, key)) = pack_target(request.path()) {
                if namespace == Namespace::Changeset {
                    let _ = prefetch_derived_tree_chain(&service.repo, overlay, key, DERIVED_ROOT_TREE, None, config);
                } else {
                    overlay.lookup(namespace, &key);
                }
            }
            if overlay.needs_count() > 0 {
                return Outcome::Need(needs_capped(overlay, config));
            }
            pack(&service.repo, request.path())
        } else {
            if request.method == "GET" {
                prefetch_read(&service.repo, overlay, &request, config);
            } else {
                prefetch(overlay, hints(&request, config), config);
            }
            if overlay.needs_count() > 0 {
                return Outcome::Need(needs_capped(overlay, config));
            }
            if request.method == "POST" && request.path() == COMMIT_PATH {
                if WriteRequest::land_ref(&request.body, &config.limits).is_ok_and(|land| land.is_some()) {
                    match commit_for_land(&service, &request.body) {
                        Ok((id, name)) => Response::new(200, encode_committed(&id, &name))
                            .with_header("content-type", BINARY_TYPE)
                            .with_header(COMMITTED_HEADER, "1"),
                        Err(refusal) => refusal_response(&refusal),
                    }
                } else {
                    service.handle(Request {
                        method: request.method,
                        target: "/v1/write".to_string(),
                        headers: Vec::new(),
                        body: request.body,
                    })
                }
            } else {
                service.handle(request)
            }
        };
        let needs = overlay.needs();
        if !needs.is_empty() && config.repo.canary != Canary::StepAnswersOnMiss {
            *trees.lock().expect("edge trees lock") = fresh_trees();
            return Outcome::Need(needs.into_iter().take(config.needs_max as usize).collect());
        }
        match overlay.publish() {
            Ok(_) => {
                let mut stacks = stacks.lock().expect("edge stacks lock");
                for one in moved {
                    stacks.advance(one);
                }
                Outcome::Response(response)
            }
            Err(error) => {
                stacks.lock().expect("edge stacks lock").clear();
                *trees.lock().expect("edge trees lock") = fresh_trees();
                Outcome::Response(refusal_response(&Refusal::Store(error)))
            }
        }
    }
}

fn adopt_dictionary<H: Host>(store: &Store<H>) -> Result<(), StoreError> {
    let Some(hash) = store.inner.get_ref(DICTIONARY_REF)? else {
        return Ok(());
    };
    let namespace = Namespace::Derived(DERIVED_DICTIONARY);
    let key = Dictionary::key(&Dictionary::id_of(&hash));
    let corrupt = |_| StoreError::Corrupt { namespace, key };
    let frame = store.inner.get(namespace, &key)?.ok_or(StoreError::Corrupt { namespace, key })?;
    let header = parse(&frame).map_err(corrupt)?;
    let bytes = decode(&frame, &header, None, None, store.config.object_bytes_max, store.config.canary).map_err(corrupt)?;
    store.put_dictionary(&bytes)?;
    Ok(())
}

fn train_dictionary<H: Host>(store: &Store<H>, body: &[u8], config: &StepConfig, put: bool) -> Response {
    if let Some(current) = store.current_dictionary() {
        let body = if put { current.hash.0.to_vec() } else { Vec::new() };
        return Response::new(200, body).with_header("content-type", BINARY_TYPE);
    }
    let wants = match decode_wants(body, TRAIN_SAMPLES_MAX) {
        Ok(wants) => wants,
        Err(error) => {
            return refusal_response(&Refusal::Invalid {
                what: format!("train samples {error:?}"),
            });
        }
    };
    let mut samples: Vec<(usize, Vec<u8>)> = Vec::with_capacity(wants.len());
    for (namespace, key) in &wants {
        if let Ok(Some(bytes)) = store.get(*namespace, key) {
            samples.push((usize::from(*namespace != Namespace::Blob), bytes));
        }
    }
    if store.inner.needs_count() > 0 {
        return Response::new(200, Vec::new());
    }
    let views: Vec<(usize, &[u8])> = samples.iter().map(|(set, bytes)| (*set, bytes.as_slice())).collect();
    let content_bytes_max = config.framed.dictionary_content_bytes_max.min(DICTIONARY_CONTENT_BYTES_MAX);
    let trained = train(&views, content_bytes_max);
    if !put {
        return Response::new(200, trained).with_header("content-type", BINARY_TYPE);
    }
    match store.put_dictionary(&trained) {
        Ok(dictionary) => Response::new(200, dictionary.hash.0.to_vec()).with_header("content-type", BINARY_TYPE),
        Err(error) => refusal_response(&Refusal::Store(error)),
    }
}

fn needs_capped<H: Host>(overlay: &Overlay<H>, config: &StepConfig) -> Vec<(Namespace, Hash)> {
    let mut needs = overlay.needs();
    needs.truncate(config.needs_max as usize);
    needs
}

fn needs_full<H: Host>(overlay: &Overlay<H>, config: &StepConfig) -> bool {
    overlay.needs_count() >= config.needs_max as usize
}

fn prefetch<H: Host>(store: &Overlay<H>, hints: impl Iterator<Item = (Namespace, Hash)>, config: &StepConfig) {
    for (namespace, key) in hints.take(config.needs_max as usize) {
        store.lookup(namespace, &key);
    }
}

fn parse_hash_and_path(rest: &str) -> Option<(Hash, Path)> {
    let (hash_text, raw_path) = rest.split_once('/')?;
    let hash = Hash::from_hex(hash_text).ok()?;
    let decoded = percent_decode(raw_path)?;
    let path = Path::new(&decoded).ok()?;
    Some((hash, path))
}

fn parse_two_hashes(rest: &str) -> Option<(Hash, Hash)> {
    let (first, second) = rest.split_once('/')?;
    Some((Hash::from_hex(first).ok()?, Hash::from_hex(second).ok()?))
}

fn decode_derived_hash(bytes: &[u8]) -> Option<Hash> {
    let array: [u8; 32] = bytes.try_into().ok()?;
    Some(Hash(array))
}

fn parent_dir(path: &str) -> Option<&str> {
    path.rsplit_once('/').map(|(dir, _)| dir)
}

fn prefetch_path_in_tree<S: ObjectStore + RefStore, H: Host>(
    repo: &Repo<S>,
    overlay: &Overlay<Arc<H>>,
    root: Hash,
    path: &Path,
    need_blob: bool,
    config: &StepConfig,
) -> Option<Hash> {
    let mut segments = path.as_str().split('/').peekable();
    let mut current = root;
    while let Some(segment) = segments.next() {
        if needs_full(overlay, config) {
            return None;
        }
        let Ok(tree) = repo.tree(&current) else {
            return None;
        };
        let entry = tree.entries.iter().find(|entry| entry.name.as_str() == segment)?;
        if segments.peek().is_some() {
            if entry.kind != EntryKind::Directory {
                return None;
            }
            current = entry.hash;
        } else {
            if need_blob && matches!(entry.kind, EntryKind::File(_)) && !needs_full(overlay, config) {
                let _ = repo.get_blob(&entry.hash);
            }
            return Some(entry.hash);
        }
    }
    None
}

fn prefetch_dirs_in_tree<S: ObjectStore + RefStore, H: Host>(
    repo: &Repo<S>,
    overlay: &Overlay<Arc<H>>,
    root: Hash,
    dirs: &BTreeSet<String>,
    config: &StepConfig,
) {
    if needs_full(overlay, config) {
        return;
    }
    let Ok(root_tree) = repo.tree(&root) else {
        return;
    };
    let mut visited: BTreeSet<Hash> = BTreeSet::new();
    visited.insert(root);
    for dir in dirs.iter().take(READ_TREE_DIRS_MAX) {
        if needs_full(overlay, config) {
            break;
        }
        if dir.is_empty() {
            continue;
        }
        let mut current = root_tree.clone();
        for segment in dir.split('/') {
            if needs_full(overlay, config) {
                break;
            }
            let Some(entry) = current
                .entries
                .iter()
                .find(|entry| entry.kind == EntryKind::Directory && entry.name.as_str() == segment)
            else {
                break;
            };
            let next_hash = entry.hash;
            let Ok(next_tree) = repo.tree(&next_hash) else {
                break;
            };
            visited.insert(next_hash);
            current = next_tree;
        }
    }
}

fn prefetch_derived_tree_chain<S: ObjectStore + RefStore, H: Host>(
    repo: &Repo<S>,
    overlay: &Overlay<Arc<H>>,
    start: Hash,
    kind: u8,
    blame_path: Option<&Path>,
    config: &StepConfig,
) -> Option<Hash> {
    if needs_full(overlay, config) {
        return None;
    }
    if let Ok(Some(bytes)) = repo.get_derived(kind, &start) {
        return decode_derived_hash(&bytes);
    }
    let mut current = start;
    let mut touched_dirs: BTreeSet<String> = BTreeSet::new();
    let mut collect_blame = blame_path.is_some();
    for step in 0..READ_CHAIN_CHANGESETS_MAX {
        if needs_full(overlay, config) {
            break;
        }
        if step > 0
            && let Ok(Some(bytes)) = repo.get_derived(kind, &current)
        {
            if let Some(base_root) = decode_derived_hash(&bytes) {
                prefetch_dirs_in_tree(repo, overlay, base_root, &touched_dirs, config);
            }
            break;
        }
        let Ok(loaded) = repo.changeset(&current) else {
            break;
        };
        for change in &loaded.changes {
            if touched_dirs.len() < READ_TREE_DIRS_MAX
                && let Some(dir) = parent_dir(change.path().as_str())
            {
                touched_dirs.insert(dir.to_string());
            }
            if collect_blame
                && let Some(target) = blame_path
                && change.path() == target
            {
                match change {
                    Change::Put { blob, .. } => {
                        if !needs_full(overlay, config) {
                            let key = blame_key(&current, target);
                            let has_blame = matches!(repo.get_derived(DERIVED_BLAME, &key), Ok(Some(_)));
                            if !needs_full(overlay, config) {
                                let _ = repo.get_blob(blob);
                            }
                            if has_blame {
                                collect_blame = false;
                            }
                        }
                    }
                    Change::Delete { .. } => {
                        collect_blame = false;
                    }
                }
            }
        }
        let Some(parent) = loaded.first_parent() else {
            break;
        };
        current = parent;
    }
    None
}

fn prefetch_ancestry_chain<S: ObjectStore + RefStore, H: Host>(
    repo: &Repo<S>,
    overlay: &Overlay<Arc<H>>,
    start: Hash,
    config: &StepConfig,
) {
    let mut queue: VecDeque<Hash> = VecDeque::new();
    let mut seen: BTreeSet<Hash> = BTreeSet::new();
    queue.push_back(start);
    let mut steps = 0usize;
    while steps < READ_CHAIN_CHANGESETS_MAX && !needs_full(overlay, config) {
        let Some(current) = queue.pop_front() else {
            break;
        };
        if !seen.insert(current) {
            continue;
        }
        steps += 1;
        if matches!(repo.get_derived(DERIVED_ANCESTRY, &current), Ok(Some(_))) {
            continue;
        }
        let Ok(loaded) = repo.changeset(&current) else {
            continue;
        };
        for parent in loaded.parents {
            queue.push_back(parent);
        }
    }
}

fn prefetch_history_walk<S: ObjectStore + RefStore, H: Host>(
    repo: &Repo<S>,
    overlay: &Overlay<Arc<H>>,
    start: Hash,
    path: &Path,
    limit: usize,
    with_blame: bool,
    config: &StepConfig,
) {
    let mut cursor = start;
    let max_hops = limit.min(READ_HISTORY_HOPS_MAX);
    for _ in 0..max_hops {
        if needs_full(overlay, config) {
            break;
        }
        let hist_root = match repo.get_derived(DERIVED_HISTORY_TREE, &cursor) {
            Ok(Some(bytes)) => match decode_derived_hash(&bytes) {
                Some(hash) => hash,
                None => break,
            },
            Ok(None) => {
                let _ = prefetch_derived_tree_chain(
                    repo,
                    overlay,
                    cursor,
                    DERIVED_HISTORY_TREE,
                    if with_blame { Some(path) } else { None },
                    config,
                );
                break;
            }
            Err(_) => break,
        };
        let Some(last) = prefetch_path_in_tree(repo, overlay, hist_root, path, false, config) else {
            break;
        };
        if with_blame {
            let key = blame_key(&last, path);
            let has_blame = matches!(repo.get_derived(DERIVED_BLAME, &key), Ok(Some(_)));
            if let Some(root) = prefetch_derived_tree_chain(repo, overlay, last, DERIVED_ROOT_TREE, None, config) {
                let _ = prefetch_path_in_tree(repo, overlay, root, path, true, config);
            }
            if has_blame {
                break;
            }
        }
        match repo.get_derived(DERIVED_ANCESTRY, &last) {
            Ok(Some(bytes)) => match Ancestry::decode(&bytes).and_then(|ancestry| ancestry.first_parent()) {
                Some(parent) => cursor = parent,
                None => break,
            },
            Ok(None) => {
                prefetch_ancestry_chain(repo, overlay, last, config);
                break;
            }
            Err(_) => break,
        }
    }
}

fn prefetch_read<S: ObjectStore + RefStore, H: Host>(repo: &Repo<S>, overlay: &Overlay<Arc<H>>, request: &Request, config: &StepConfig) {
    let path = request.path().strip_prefix("/v1/").unwrap_or_default();
    let (endpoint, rest) = path.split_once('/').unwrap_or((path, ""));
    let first = rest.split('/').next().unwrap_or_default();
    match endpoint {
        "changeset" => prefetch(overlay, changesets(first).into_iter(), config),
        "root-tree" => {
            if let Ok(cs) = Hash::from_hex(first) {
                let _ = prefetch_derived_tree_chain(repo, overlay, cs, DERIVED_ROOT_TREE, None, config);
            }
        }
        "file" => {
            if let Some((cs, file_path)) = parse_hash_and_path(rest)
                && let Some(root) = prefetch_derived_tree_chain(repo, overlay, cs, DERIVED_ROOT_TREE, None, config)
            {
                let _ = prefetch_path_in_tree(repo, overlay, root, &file_path, true, config);
            }
        }
        "diff" => {
            if let Some((from, to)) = parse_two_hashes(rest) {
                let from_root = prefetch_derived_tree_chain(repo, overlay, from, DERIVED_ROOT_TREE, None, config);
                let to_root = prefetch_derived_tree_chain(repo, overlay, to, DERIVED_ROOT_TREE, None, config);
                if let Some(root) = from_root {
                    let _ = repo.tree(&root);
                }
                if let Some(root) = to_root {
                    let _ = repo.tree(&root);
                }
            }
        }
        "merge-base" | "is-ancestor" => {
            if let Some((a, b)) = parse_two_hashes(rest) {
                prefetch_ancestry_chain(repo, overlay, a, config);
                prefetch_ancestry_chain(repo, overlay, b, config);
            }
        }
        "history" => {
            if let Some((cs, file_path)) = parse_hash_and_path(rest) {
                let limit = query_param(request.query(), "limit")
                    .and_then(|text| text.parse::<usize>().ok())
                    .unwrap_or(config.repo.history_entries_max as usize);
                let hist_root = prefetch_derived_tree_chain(repo, overlay, cs, DERIVED_HISTORY_TREE, None, config);
                prefetch_ancestry_chain(repo, overlay, cs, config);
                if hist_root.is_some() {
                    prefetch_history_walk(repo, overlay, cs, &file_path, limit, false, config);
                }
            }
        }
        "blame" => {
            if let Some((cs, file_path)) = parse_hash_and_path(rest) {
                let _ = repo.get_derived(DERIVED_BLAME, &blame_key(&cs, &file_path));
                let hist_root = prefetch_derived_tree_chain(repo, overlay, cs, DERIVED_HISTORY_TREE, Some(&file_path), config);
                prefetch_ancestry_chain(repo, overlay, cs, config);
                let root = prefetch_derived_tree_chain(repo, overlay, cs, DERIVED_ROOT_TREE, None, config);
                if let Some(root_hash) = root {
                    let _ = prefetch_path_in_tree(repo, overlay, root_hash, &file_path, true, config);
                }
                if hist_root.is_some() {
                    prefetch_history_walk(repo, overlay, cs, &file_path, READ_HISTORY_HOPS_MAX, true, config);
                }
            }
        }
        _ => prefetch(overlay, hints(request, config), config),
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
        ("POST", "write" | "edge") => match request.body.first() {
            Some(1) if request.body.len() >= 33 => {
                let mut hash = [0u8; 32];
                hash.copy_from_slice(&request.body[1..33]);
                vec![(Namespace::Changeset, Hash(hash))]
            }
            _ => Vec::new(),
        },
        ("POST", "land") => changesets(rest.rsplit('/').next().unwrap_or_default()),
        ("POST", "rebase") => changesets(rest),
        ("GET", "diff") => changesets(rest)
            .into_iter()
            .flat_map(|(_, key)| [(Namespace::Derived(DERIVED_ROOT_TREE), key), (Namespace::Changeset, key)])
            .collect(),
        ("GET", "merge-base" | "is-ancestor") => changesets(rest)
            .into_iter()
            .flat_map(|(_, key)| [(Namespace::Derived(DERIVED_ANCESTRY), key), (Namespace::Changeset, key)])
            .collect(),
        ("GET", "root-tree" | "file") => changesets(first)
            .into_iter()
            .flat_map(|(_, key)| [(Namespace::Derived(DERIVED_ROOT_TREE), key), (Namespace::Changeset, key)])
            .collect(),
        ("GET", "history") => changesets(first)
            .into_iter()
            .flat_map(|(_, key)| {
                [
                    (Namespace::Derived(DERIVED_HISTORY_TREE), key),
                    (Namespace::Derived(DERIVED_ANCESTRY), key),
                    (Namespace::Changeset, key),
                ]
            })
            .collect(),
        ("GET", "blame") => match parse_hash_and_path(rest) {
            Some((key, file_path)) => vec![
                (Namespace::Derived(DERIVED_BLAME), blame_key(&key, &file_path)),
                (Namespace::Derived(DERIVED_HISTORY_TREE), key),
                (Namespace::Derived(DERIVED_ANCESTRY), key),
                (Namespace::Derived(DERIVED_ROOT_TREE), key),
                (Namespace::Changeset, key),
            ],
            None => changesets(first),
        },
        ("GET", "changeset") => changesets(first),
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

fn objects<H: Host>(store: &Store<H>, body: &[u8], config: &StepConfig, round: u32, framed: bool) -> Response {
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
        let found = match framed {
            true => store.get_frame(*namespace, key),
            false => store.get(*namespace, key),
        };
        let object = match found {
            Ok(object) => object,
            Err(StoreError::Unavailable { what }) if what == NOT_PREFETCHED => {
                first_unknown.get_or_insert(index);
                continue;
            }
            Err(error) => return refusal_response(&Refusal::Store(error)),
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
        store.inner.forget_needs();
    }
    Response::new(200, encode_objects(&answered)).with_header("content-type", BINARY_TYPE)
}

fn fresh_trees() -> Arc<TreeCache> {
    Arc::new(TreeCache::new(EDGE_TREE_CACHE_ENTRIES_MAX))
}
