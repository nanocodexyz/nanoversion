use crate::fault::FaultStore;
use crate::prng::Prng;
use nanoversion_core::Canary;
use nanoversion_core::codec::DecodeError;
use nanoversion_core::frame::{decode, parse};
use nanoversion_core::{Config, EntryKind, Hash, LandOutcome, Namespace, ObjectStore, RefStore, Refusal, Repo, StoreError, Tree};
use nanoversion_http::Request;
use nanoversion_protocol::wire::{decode_hash, decode_land, decode_refs};
use nanoversion_protocol::{decode_refusal, percent_encode};
use nanoversion_wasm::{
    Call, DERIVED_KEYED_BY_CHANGESET, Edge as Instance, Host, Lookup, Outcome, PACK_BLOB_BYTES_MAX, PACK_INLINE_BYTES_MAX, PACK_PREFIX,
    ROUND_PATH, Shared, StepConfig, decode_call, decode_outcome, decode_responses, encode_call, encode_calls, encode_outcome,
};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

pub const EDGE_LAND_PER_MILLE: u64 = 250;
pub const EDGE_CACHE_CLEAR_PER_MILLE: u64 = 100;
pub const EDGE_ROUND_PER_MILLE: u64 = 500;
pub const EDGE_INSTANCE_RESET_PER_MILLE: u64 = 50;
pub const EDGE_PACK_PER_MILLE: u64 = 250;
const PACK_TAG_BLOB: u8 = 1;
const PACK_TAG_TREE: u8 = 3;
pub const EDGE_CACHE_OBJECTS_MAX: usize = 4096;
const EDGE_SEED_MIX: u64 = 0xed6e_0000_0000_0001;

#[derive(Default)]
struct HostState {
    cache: BTreeMap<(Namespace, Hash), Vec<u8>>,
    absent: BTreeSet<(Namespace, Hash)>,
    fresh: BTreeSet<(Namespace, Hash)>,
    unknowns: BTreeSet<(Namespace, Hash)>,
}

impl HostState {
    fn excused(&self, namespace: Namespace, key: &Hash) -> bool {
        matches!(namespace, Namespace::Derived(kind) if DERIVED_KEYED_BY_CHANGESET.contains(&kind))
            && self.fresh.contains(&(Namespace::Changeset, *key))
    }
}

struct EdgeHost {
    store: Arc<Mutex<Option<FaultStore>>>,
    state: Arc<Mutex<HostState>>,
}

impl EdgeHost {
    fn lock(&self) -> std::sync::MutexGuard<'_, HostState> {
        self.state.lock().expect("edge host lock")
    }

    fn store(&self) -> FaultStore {
        self.store
            .lock()
            .expect("edge store lock")
            .clone()
            .expect("a step runs with a store")
    }
}

impl Host for EdgeHost {
    fn object_get(&self, namespace: Namespace, key: &Hash) -> Lookup {
        let mut state = self.lock();
        if let Some(bytes) = state.cache.get(&(namespace, *key)) {
            return Lookup::Found(bytes.clone());
        }
        if state.absent.contains(&(namespace, *key)) {
            return Lookup::Absent;
        }
        state.unknowns.insert((namespace, *key));
        Lookup::Unknown
    }
    fn object_put(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) -> Result<(), StoreError> {
        if let Some(existing) = self.lock().cache.get(&(namespace, *key)) {
            if existing != bytes {
                return Err(StoreError::Corrupt { namespace, key: *key });
            }
            return Ok(());
        }
        let store = self.store();
        store.put(namespace, key, &unframe(&store, namespace, key, bytes))?;
        let mut state = self.lock();
        state.absent.remove(&(namespace, *key));
        state.fresh.insert((namespace, *key));
        state.cache.insert((namespace, *key), bytes.to_vec());
        Ok(())
    }
    fn object_fresh(&self, namespace: Namespace, key: &Hash) -> bool {
        self.lock().fresh.contains(&(namespace, *key))
    }
    fn ref_get(&self, name: &str) -> Result<Option<Hash>, StoreError> {
        self.store().get_ref(name)
    }
    fn ref_cas(&self, name: &str, expected: Option<Hash>, new: Hash) -> Result<bool, StoreError> {
        self.store().compare_and_swap(name, expected, new)
    }
    fn ref_list(&self, prefix: &str) -> Result<Vec<(String, Hash)>, StoreError> {
        self.store().list_refs(prefix)
    }
}

pub struct Edge {
    prng: Mutex<Prng>,
    config: StepConfig,
    state: Arc<Mutex<HostState>>,
    store: Arc<Mutex<Option<FaultStore>>>,
    instance: Instance<EdgeHost>,
}

pub type EdgeLand = Result<Result<LandOutcome, Refusal>, String>;

impl Edge {
    pub fn new(seed: u64, config: Config) -> Edge {
        let config = StepConfig {
            repo: config,
            ..StepConfig::standard()
        };
        let state = Arc::new(Mutex::new(HostState::default()));
        let store = Arc::new(Mutex::new(None));
        let host = EdgeHost {
            store: Arc::clone(&store),
            state: Arc::clone(&state),
        };
        Edge {
            prng: Mutex::new(Prng::new(seed ^ EDGE_SEED_MIX)),
            instance: Instance::new(host, config.clone()),
            config,
            state,
            store,
        }
    }

    fn chance(&self, per_mille: u64) -> bool {
        self.prng.lock().expect("edge prng lock").chance(per_mille)
    }

    pub fn chosen(&self) -> bool {
        self.chance(EDGE_LAND_PER_MILLE)
    }

    pub fn land(&self, store: &FaultStore, ref_name: &str, changeset: &Hash) -> EdgeLand {
        let clear = self.chance(EDGE_CACHE_CLEAR_PER_MILLE);
        {
            let mut state = self.state.lock().expect("edge host lock");
            if clear || state.cache.len() > EDGE_CACHE_OBJECTS_MAX {
                state.cache.clear();
            }
            if self.chance(EDGE_INSTANCE_RESET_PER_MILLE) {
                self.instance.reset();
            }
            state.absent.clear();
            state.fresh.clear();
        }
        let land = Request {
            method: "POST".to_string(),
            target: format!("/v1/land/{}/{}", percent_encode(ref_name, true), changeset.to_hex()),
            headers: Vec::new(),
            body: Vec::new(),
        };
        if self.chance(EDGE_ROUND_PER_MILLE) {
            return self.drive_round(store, land);
        }
        Ok(self
            .drive(store, "POST", &land.target, Vec::new())?
            .and_then(|body| decode_land(&body).map_err(protocol_of)))
    }

    pub fn check_pack(&self, store: &FaultStore, changeset: &Hash) -> Result<(), String> {
        if !self.chance(EDGE_PACK_PER_MILLE) {
            return Ok(());
        }
        let repo = Repo::new(Shared(Arc::clone(&store.memory)), self.config.repo.clone());
        let expected_root = repo.root_tree(changeset).ok();
        let root_target = format!("/v1/root-tree/{}", changeset.to_hex());
        if let Ok(body) = self.drive(store, "GET", &root_target, Vec::new())? {
            let got = decode_hash(&body).map_err(|error| format!("root-tree of {changeset:?}: {error:?}"))?;
            if let Some(expected) = expected_root
                && got != expected
            {
                return Err(format!("edge root-tree of {changeset:?} returned {got:?}, expected {expected:?}"));
            }
        }
        let target = format!("{PACK_PREFIX}changeset/{}", changeset.to_hex());
        let Some(subtrees) = self.verify_pack(store, &repo, &target, expected_root)? else {
            return Ok(());
        };
        if let Some(subtree) = subtrees.first().copied().or(expected_root) {
            let tree_target = format!("{PACK_PREFIX}tree/{}", subtree.to_hex());
            let _ = self.verify_pack(store, &repo, &tree_target, Some(subtree))?;
        }
        if let Ok(body) = self.drive(store, "GET", "/v1/refs", Vec::new())? {
            let listed = decode_refs(&body, &self.config.limits).map_err(|error| format!("edge refs: {error:?}"))?;
            if let Ok(Some(main_head)) = store.memory.get_ref("main")
                && !listed.iter().any(|(name, head)| name == "main" && *head == main_head)
            {
                return Err(format!("edge /v1/refs omits main at {main_head:?}"));
            }
        }
        Ok(())
    }

    fn verify_pack(
        &self,
        store: &FaultStore,
        repo: &Repo<Shared<nanoversion_core::FramedStore<nanoversion_core::MemoryStore>>>,
        target: &str,
        expected_root: Option<Hash>,
    ) -> Result<Option<Vec<Hash>>, String> {
        let Ok(body) = self.drive(store, "GET", target, Vec::new())? else {
            return Ok(None);
        };
        let records = parse_pack(&body).map_err(|error| format!("pack {target}: {error}"))?;
        let Some((PACK_TAG_TREE, root, _)) = records.first() else {
            return Err(format!("pack {target} does not start with a tree"));
        };
        if let Some(expected) = expected_root
            && expected != *root
        {
            return Err(format!("pack {target} starts at tree {root:?}, expected {expected:?}"));
        }
        let mut held: BTreeMap<(u8, Hash), Vec<u8>> = BTreeMap::new();
        for (tag, hash, bytes) in &records {
            let raw = match *tag {
                PACK_TAG_TREE => bytes.clone(),
                PACK_TAG_BLOB => decode_frame(store, Namespace::Blob, hash, bytes)?,
                other => return Err(format!("pack record tag {other}")),
            };
            if Hash::of(&raw) != *hash {
                return Err(format!("pack record {tag} {hash:?} holds other bytes"));
            }
            held.insert((*tag, *hash), raw);
        }
        let mut trees = vec![*root];
        let mut subtrees = Vec::new();
        while let Some(tree) = trees.pop() {
            let bytes = held
                .get(&(PACK_TAG_TREE, tree))
                .ok_or_else(|| format!("pack {target} lacks inline tree {tree:?}"))?;
            let decoded =
                Tree::decode(bytes, self.config.repo.tree_entries_max).ok_or_else(|| format!("pack tree {tree:?} does not decode"))?;
            for entry in decoded.entries {
                match entry.kind {
                    EntryKind::Directory => {
                        subtrees.push(entry.hash);
                        if entry.bytes <= PACK_INLINE_BYTES_MAX {
                            trees.push(entry.hash);
                        }
                    }
                    EntryKind::File(_) if entry.bytes <= PACK_BLOB_BYTES_MAX => {
                        let Some(raw) = held.get(&(PACK_TAG_BLOB, entry.hash)) else {
                            return Err(format!("pack {target} lacks blob {:?} of '{}'", entry.hash, entry.name.as_str()));
                        };
                        if raw.len() as u64 != entry.bytes {
                            return Err(format!(
                                "pack {target} blob {:?} has {} bytes, entry records {}",
                                entry.hash,
                                raw.len(),
                                entry.bytes
                            ));
                        }
                        if let Ok(expected) = repo.get_blob(&entry.hash)
                            && raw != &expected
                        {
                            return Err(format!("pack {target} blob {:?} differs from store", entry.hash));
                        }
                    }
                    EntryKind::File(_) => {}
                }
            }
        }
        Ok(Some(subtrees))
    }

    fn drive_round(&self, store: &FaultStore, land: Request) -> EdgeLand {
        let answered = self.drive(store, "POST", ROUND_PATH, encode_calls(&[land]))?;
        let body = match answered {
            Err(refusal) => return Ok(Err(refusal)),
            Ok(body) => body,
        };
        let mut responses = decode_responses(&body, &self.config.limits).map_err(|error| format!("round responses: {error:?}"))?;
        if responses.len() != 1 {
            return Err(format!("round of one land answered {} times", responses.len()));
        }
        let response = responses.remove(0);
        Ok(answer(&response.body, response.status, &self.config).and_then(|body| decode_land(&body).map_err(protocol_of)))
    }

    fn drive(&self, store: &FaultStore, method: &str, target: &str, body: Vec<u8>) -> Result<Result<Vec<u8>, Refusal>, String> {
        for round in 0..=self.config.rounds_max.max(self.config.round_rounds_max) {
            let call = Call {
                round,
                method: method.to_string(),
                target: target.to_string(),
                body: body.clone(),
            };
            let call = decode_call(&encode_call(&call), &self.config.limits).map_err(|error| format!("call codec: {error:?}"))?;
            self.state.lock().expect("edge host lock").unknowns.clear();
            *self.store.lock().expect("edge store lock") = Some(store.clone());
            let encoded = encode_outcome(&self.instance.step(call));
            let outcome = decode_outcome(&encoded, &self.config.limits).map_err(|error| format!("outcome codec: {error:?}"))?;
            let needs = match outcome {
                Outcome::Response(response) => {
                    self.answered_from_given(response.status)?;
                    return Ok(answer(&response.body, response.status, &self.config));
                }
                Outcome::Need(needs) => needs,
            };
            if needs.is_empty() {
                return Err(format!("round {round} needs nothing yet does not answer"));
            }
            for (namespace, key) in needs {
                let found = match store.get(namespace, &key).and_then(|found| match found {
                    Some(_) => store.memory.inner.get(namespace, &key),
                    None => Ok(None),
                }) {
                    Ok(found) => found,
                    Err(error) => return Ok(Err(Refusal::Store(error))),
                };
                let mut state = self.state.lock().expect("edge host lock");
                match found {
                    Some(bytes) => state.cache.insert((namespace, key), bytes),
                    None => state.absent.insert((namespace, key)).then_some(Vec::new()),
                };
            }
        }
        Err(format!("no answer within rounds_max {}", self.config.rounds_max))
    }

    fn answered_from_given(&self, status: u16) -> Result<(), String> {
        let state = self.state.lock().expect("edge host lock");
        let unexcused: Vec<_> = state
            .unknowns
            .iter()
            .filter(|(namespace, key)| !state.excused(*namespace, key))
            .collect();
        if let Some((namespace, key)) = unexcused.first() {
            return Err(format!(
                "step answered {status} after reading {} objects it was never given, first {namespace:?} {key:?}",
                unexcused.len()
            ));
        }
        Ok(())
    }
}

fn unframe(store: &FaultStore, namespace: Namespace, key: &Hash, frame: &[u8]) -> Vec<u8> {
    let header = parse(frame).expect("the edge writes frames that parse");
    let dictionary = header
        .dictionary
        .map(|id| store.memory.dictionary(&id).expect("the edge frames against a stored dictionary"));
    let base = header.base.map(|base| {
        store
            .memory
            .get(namespace, &base.key)
            .expect("delta base readable")
            .expect("the edge deltas against a stored base")
    });
    let bytes =
        decode(frame, &header, dictionary.as_deref(), base.as_deref(), u64::MAX, Canary::None).expect("the edge writes frames that decode");
    let addressed = matches!(namespace, Namespace::Blob | Namespace::Tree | Namespace::Changeset);
    assert!(
        !addressed || Hash::of(&bytes) == *key,
        "the edge framed {namespace:?} {key:?} over other bytes"
    );
    bytes
}

fn parse_pack(body: &[u8]) -> Result<Vec<(u8, Hash, Vec<u8>)>, String> {
    let mut reader = nanoversion_core::codec::Reader::new(body);
    let count = reader.count(u64::from(u32::MAX)).map_err(|error| format!("{error:?}"))?;
    let mut records = Vec::with_capacity(count.min(4096));
    for _ in 0..count {
        let tag = reader.u8().map_err(|error| format!("{error:?}"))?;
        let hash = reader.hash().map_err(|error| format!("{error:?}"))?;
        let bytes = reader.bytes(u64::MAX).map_err(|error| format!("{error:?}"))?.to_vec();
        records.push((tag, hash, bytes));
    }
    reader.finish().map_err(|error| format!("{error:?}"))?;
    Ok(records)
}

fn decode_frame(store: &FaultStore, namespace: Namespace, key: &Hash, frame: &[u8]) -> Result<Vec<u8>, String> {
    let header = parse(frame).map_err(|error| format!("pack frame {key:?}: {error:?}"))?;
    let dictionary = match header.dictionary {
        Some(id) => Some(
            store
                .memory
                .dictionary(&id)
                .map_err(|error| format!("pack frame {key:?} dictionary: {error:?}"))?,
        ),
        None => None,
    };
    if header.base.is_some() {
        return Err(format!("pack frame {key:?} is a delta"));
    }
    decode(frame, &header, dictionary.as_deref(), None, u64::MAX, Canary::None)
        .map_err(|error| format!("pack frame {namespace:?} {key:?}: {error:?}"))
}

fn protocol_of(error: DecodeError) -> Refusal {
    Refusal::Store(StoreError::Protocol {
        what: format!("edge answer: {error:?}"),
    })
}

fn answer(body: &[u8], status: u16, config: &StepConfig) -> Result<Vec<u8>, Refusal> {
    if status == 200 {
        return Ok(body.to_vec());
    }
    Err(decode_refusal(body, &config.limits).unwrap_or_else(protocol_of))
}
