use crate::cache::{ObjectCache, TreeCache};
use crate::derived::{AncestryMap, DERIVED_HISTORY_TREE, DERIVED_ROOT_TREE};
use crate::hash::Hash;
use crate::model::{Change, Changeset, Path};
use crate::repo::{Canary, LandOutcome, Refusal, Repo};
#[cfg(not(target_arch = "wasm32"))]
use crate::repo::{Entry, EntryKind, Tree};
use crate::store::{Namespace, ObjectStore, RefStore, StoreError};
use crate::tree::{Edit, Flavor, Trees};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

const PATH_KEY_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const PATH_KEY_PRIME: u64 = 0x0000_0100_0000_01b3;

#[derive(Default)]
struct U64Hasher(u64);

impl Hasher for U64Hasher {
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(PATH_KEY_PRIME);
        }
    }
    fn write_u64(&mut self, value: u64) {
        self.0 = value;
    }
    fn finish(&self) -> u64 {
        self.0
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct U64Hashed;

impl BuildHasher for U64Hashed {
    type Hasher = U64Hasher;
    fn build_hasher(&self) -> U64Hasher {
        U64Hasher(0)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Touched {
    files: HashSet<u64, U64Hashed>,
    directories: HashSet<u64, U64Hashed>,
}

fn path_key_step(state: u64, byte: u8) -> u64 {
    (state ^ u64::from(byte)).wrapping_mul(PATH_KEY_PRIME)
}

impl Touched {
    pub fn of(changes: &[Change]) -> Touched {
        let mut touched = Touched::default();
        for change in changes {
            touched.insert(change.path());
        }
        touched
    }

    pub fn insert(&mut self, path: &Path) {
        let mut state = PATH_KEY_OFFSET;
        for byte in path.as_str().bytes() {
            if byte == b'/' {
                self.directories.insert(state);
            }
            state = path_key_step(state, byte);
        }
        self.files.insert(state);
    }

    pub fn insert_all(&mut self, changes: &[Change]) {
        for change in changes {
            self.insert(change.path());
        }
    }

    pub fn extend(&mut self, other: &Touched) {
        self.files.extend(other.files.iter().copied());
        self.directories.extend(other.directories.iter().copied());
    }

    pub fn overlaps(&self, changes: &[Change]) -> bool {
        changes.iter().any(|change| {
            let mut state = PATH_KEY_OFFSET;
            for byte in change.path().as_str().bytes() {
                if byte == b'/' && self.files.contains(&state) {
                    return true;
                }
                state = path_key_step(state, byte);
            }
            self.files.contains(&state) || self.directories.contains(&state)
        })
    }
}

#[derive(Debug, Clone)]
pub struct Prepared {
    pub candidate: Hash,
    pub loaded: Changeset,
    pub onto: Option<Hash>,
    pub changes: Vec<Change>,
    pub attempts: u32,
    pub store_error: Option<StoreError>,
}

#[derive(Debug)]
pub enum Prepare {
    Ready(Prepared),
    Done(Result<LandOutcome, Refusal>),
}

#[derive(Default, Clone)]
pub struct LandSnapshot {
    pub trusted: bool,
    pub heads: Vec<(Hash, Arc<Touched>)>,
}

pub fn fast_prepare(snapshot: &LandSnapshot, candidate: Hash, loaded: &Changeset, canary: Canary) -> Option<Prepared> {
    if !snapshot.trusted || loaded.parents.len() > 1 {
        return None;
    }
    match snapshot.head() {
        None => {
            if loaded.first_parent().is_some() {
                return None;
            }
            Some(Prepared {
                candidate,
                changes: loaded.changes.clone(),
                loaded: loaded.clone(),
                onto: None,
                attempts: 0,
                store_error: None,
            })
        }
        Some(head) => {
            if head == candidate {
                return None;
            }
            let base = loaded.first_parent()?;
            let ok = base == head
                || (canary == Canary::CombinerSkipsRebase && snapshot.knows(&base))
                || snapshot.unchanged_since(&base, &loaded.changes);
            if !ok {
                return None;
            }
            Some(Prepared {
                candidate,
                changes: loaded.changes.clone(),
                loaded: loaded.clone(),
                onto: Some(head),
                attempts: 0,
                store_error: None,
            })
        }
    }
}

impl LandSnapshot {
    pub fn head(&self) -> Option<Hash> {
        self.heads.last().map(|(head, _)| *head)
    }

    pub fn knows(&self, head: &Hash) -> bool {
        self.heads.iter().rev().any(|(known, _)| known == head)
    }

    pub fn unchanged_since(&self, from: &Hash, changes: &[Change]) -> bool {
        let Some(position) = self.heads.iter().rposition(|(head, _)| head == from) else {
            return false;
        };
        !self.heads[position + 1..].iter().any(|(_, touched)| touched.overlaps(changes))
    }
}

const LIVE_TREE_SHARDS: usize = 64;
#[cfg(not(target_arch = "wasm32"))]
const REWRITE_EDITS_PER_WORKER: usize = 64;
#[cfg(not(target_arch = "wasm32"))]
const REWRITE_WORKERS_MAX: usize = 32;

#[cfg(not(target_arch = "wasm32"))]
fn rewrite_workers(edits: usize) -> usize {
    static AVAILABLE: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let available = *AVAILABLE.get_or_init(|| std::thread::available_parallelism().map_or(1, |count| count.get()));
    (edits / REWRITE_EDITS_PER_WORKER).min(available).min(REWRITE_WORKERS_MAX)
}

struct Held<V> {
    value: V,
    holders: Vec<(u64, u64)>,
}

impl<V> Held<V> {
    fn new(value: V, lane: u64, seq: u64) -> Held<V> {
        Held {
            value,
            holders: vec![(lane, seq)],
        }
    }

    fn hold(&mut self, lane: u64, seq: u64) {
        match self.holders.iter_mut().find(|(holder, _)| *holder == lane) {
            Some(found) => found.1 = found.1.max(seq),
            None => self.holders.push((lane, seq)),
        }
    }

    fn release(&mut self, lane: u64, seq: u64) -> bool {
        self.holders.retain(|&(holder, held)| holder != lane || held > seq);
        self.holders.is_empty()
    }
}

#[derive(Default)]
struct LiveTreeShard {
    trees: HashMap<Hash, Held<Arc<[u8]>>, crate::store::KeyHashed>,
    roots: HashMap<Hash, Held<Hash>, crate::store::KeyHashed>,
}

#[derive(Default)]
struct LaneHeld {
    trees: VecDeque<(u64, Hash)>,
    roots: VecDeque<(u64, Hash)>,
}

pub struct LiveTrees {
    shards: Vec<RwLock<LiveTreeShard>>,
    lanes: Mutex<BTreeMap<u64, LaneHeld>>,
    lane_next: AtomicU64,
}

impl Default for LiveTrees {
    fn default() -> LiveTrees {
        LiveTrees::new()
    }
}

impl LiveTrees {
    pub fn new() -> LiveTrees {
        LiveTrees {
            shards: (0..LIVE_TREE_SHARDS).map(|_| RwLock::new(LiveTreeShard::default())).collect(),
            lanes: Mutex::new(BTreeMap::new()),
            lane_next: AtomicU64::new(1),
        }
    }

    pub fn lane(&self) -> u64 {
        self.lane_next.fetch_add(1, Ordering::Relaxed)
    }

    fn shard_index(key: &Hash) -> usize {
        usize::from(key.0[0]) & (LIVE_TREE_SHARDS - 1)
    }

    fn shard(&self, key: &Hash) -> &RwLock<LiveTreeShard> {
        &self.shards[LiveTrees::shard_index(key)]
    }

    pub fn capture(&self, lane: u64, seq: u64, mut trees: Vec<(Hash, Arc<[u8]>)>, root: (Hash, Hash)) {
        trees.sort_unstable_by_key(|(key, _)| LiveTrees::shard_index(key));
        let keys: Vec<Hash> = trees.iter().map(|(key, _)| *key).collect();
        for group in trees.chunk_by(|a, b| LiveTrees::shard_index(&a.0) == LiveTrees::shard_index(&b.0)) {
            let mut shard = self.shard(&group[0].0).write().expect("live trees lock");
            for (key, bytes) in group {
                match shard.trees.get_mut(key) {
                    Some(held) => held.hold(lane, seq),
                    None => {
                        shard.trees.insert(*key, Held::new(Arc::clone(bytes), lane, seq));
                    }
                }
            }
        }
        self.track(lane, seq, keys, Some(root));
    }

    pub fn track(&self, lane: u64, seq: u64, keys: Vec<Hash>, root: Option<(Hash, Hash)>) {
        if let Some((changeset, tree)) = root {
            let mut shard = self.shard(&changeset).write().expect("live trees lock");
            match shard.roots.get_mut(&changeset) {
                Some(held) => {
                    held.value = tree;
                    held.hold(lane, seq);
                }
                None => {
                    shard.roots.insert(changeset, Held::new(tree, lane, seq));
                }
            }
        }
        let mut lanes = self.lanes.lock().expect("live trees lanes lock");
        let held = lanes.entry(lane).or_default();
        assert!(held.trees.back().is_none_or(|(last, _)| *last <= seq));
        held.trees.extend(keys.into_iter().map(|key| (seq, key)));
        if let Some((changeset, _)) = root {
            held.roots.push_back((seq, changeset));
        }
    }

    pub fn evict_through(&self, lane: u64, seq: u64) {
        let (trees, roots) = {
            let mut lanes = self.lanes.lock().expect("live trees lanes lock");
            let Some(held) = lanes.get_mut(&lane) else {
                return;
            };
            let trees_count = held.trees.iter().take_while(|(held_seq, _)| *held_seq <= seq).count();
            let roots_count = held.roots.iter().take_while(|(held_seq, _)| *held_seq <= seq).count();
            let trees: Vec<Hash> = held.trees.drain(..trees_count).map(|(_, key)| key).collect();
            let roots: Vec<Hash> = held.roots.drain(..roots_count).map(|(_, key)| key).collect();
            (trees, roots)
        };
        let mut by_shard: Vec<(usize, bool, Hash)> = Vec::with_capacity(trees.len() + roots.len());
        by_shard.extend(trees.into_iter().map(|key| (LiveTrees::shard_index(&key), true, key)));
        by_shard.extend(roots.into_iter().map(|key| (LiveTrees::shard_index(&key), false, key)));
        by_shard.sort_unstable_by_key(|(index, _, _)| *index);
        for group in by_shard.chunk_by(|a, b| a.0 == b.0) {
            let mut shard = self.shards[group[0].0].write().expect("live trees lock");
            for (_, tree, key) in group {
                if *tree {
                    if shard.trees.get_mut(key).is_some_and(|held| held.release(lane, seq)) {
                        shard.trees.remove(key);
                    }
                } else if shard.roots.get_mut(key).is_some_and(|held| held.release(lane, seq)) {
                    shard.roots.remove(key);
                }
            }
        }
    }

    pub fn get(&self, key: &Hash) -> Option<Vec<u8>> {
        let shard = self.shard(key).read().expect("live trees lock");
        shard.trees.get(key).map(|held| held.value.to_vec())
    }

    pub fn get_shared(&self, key: &Hash) -> Option<Arc<[u8]>> {
        let shard = self.shard(key).read().expect("live trees lock");
        shard.trees.get(key).map(|held| Arc::clone(&held.value))
    }

    pub fn get_root(&self, changeset: &Hash) -> Option<Hash> {
        let shard = self.shard(changeset).read().expect("live trees lock");
        shard.roots.get(changeset).map(|held| held.value)
    }

    pub fn len(&self) -> (u64, u64) {
        let mut trees = 0u64;
        let mut roots = 0u64;
        for lock in &self.shards {
            let shard = lock.read().expect("live trees lock");
            trees += shard.trees.len() as u64;
            roots += shard.roots.len() as u64;
        }
        (trees, roots)
    }
}

#[derive(Default)]
pub struct LandLog {
    heads: VecDeque<(Hash, Arc<Touched>)>,
    trees: Option<Arc<TreeCache>>,
    live_trees: Option<Arc<LiveTrees>>,
    objects: Option<ObjectCache>,
    ancestry: AncestryMap,
    trusted: bool,
    defer_trees: bool,
    capture_trees: bool,
    live_lane: u64,
    live_seq: u64,
    root: Option<(Hash, Hash)>,
}

impl LandLog {
    pub fn new() -> LandLog {
        LandLog::default()
    }

    pub fn last(&self) -> Option<Hash> {
        self.heads.back().map(|(head, _)| *head)
    }

    pub fn trusted(&self) -> bool {
        self.trusted
    }

    pub fn set_tree_cache(&mut self, cache: Arc<TreeCache>) {
        self.trees = Some(cache);
    }

    pub fn set_defer_trees(&mut self, defer: bool, live_trees: Arc<LiveTrees>, lane: u64) {
        self.defer_trees = defer;
        self.live_trees = Some(live_trees);
        self.live_lane = lane;
    }

    pub fn set_capture_trees(&mut self, capture: bool) {
        self.capture_trees = capture;
    }

    pub fn live_seq(&self) -> u64 {
        self.live_seq
    }

    pub fn snapshot(&self) -> LandSnapshot {
        LandSnapshot {
            trusted: self.trusted,
            heads: self.heads.iter().cloned().collect(),
        }
    }

    fn reset(&mut self, head: Option<Hash>) {
        self.trusted = false;
        self.heads.clear();
        if let Some(head) = head {
            self.heads.push_back((head, Arc::new(Touched::default())));
        }
    }

    fn push(&mut self, head: Hash, touched: Touched, heads_max: u64) {
        assert!(heads_max > 0);
        while self.heads.len() as u64 >= heads_max {
            self.heads.pop_front();
        }
        self.heads.push_back((head, Arc::new(touched)));
    }

    fn knows(&self, head: &Hash) -> bool {
        self.heads.iter().rev().any(|(known, _)| known == head)
    }

    pub fn since(&self, from: &Hash) -> Option<Touched> {
        let position = self.heads.iter().position(|(head, _)| head == from)?;
        let mut touched = Touched::default();
        for (_, step) in self.heads.iter().skip(position + 1) {
            touched.extend(step);
        }
        Some(touched)
    }

    fn unchanged_since(&self, from: &Hash, changes: &[Change]) -> Option<bool> {
        let position = self.heads.iter().rposition(|(head, _)| head == from)?;
        Some(!self.heads.iter().skip(position + 1).any(|(_, step)| step.overlaps(changes)))
    }
}

pub struct Round<T> {
    pub finished: Vec<(T, Result<LandOutcome, Refusal>)>,
    pub deferred: Vec<(T, Prepared)>,
    pub history: Option<HistoryJob>,
}

#[derive(Debug, Clone)]
pub struct HistoryJob {
    pub head: Hash,
    pub top: Hash,
    pub root: Hash,
    pub changes: Vec<(Change, Hash)>,
}

struct Stacked<T> {
    order: usize,
    tag: T,
    prepared: Prepared,
    id: Hash,
}

struct Pending<T> {
    finished: Vec<(T, Result<LandOutcome, Refusal>)>,
    deferred: Vec<(usize, T, Prepared)>,
    history: Option<HistoryJob>,
    held: Vec<(usize, T, Prepared, Result<LandOutcome, Refusal>)>,
    trusted: bool,
}

enum Valid {
    Ready(Prepared),
    Retry(Prepared),
    Done(Result<LandOutcome, Refusal>, Prepared),
}

fn landed(changeset: Hash, previous: Option<Hash>, rebased: bool, attempts: u32) -> LandOutcome {
    LandOutcome::Landed {
        changeset,
        previous,
        rebased,
        attempts,
    }
}

pub struct Overlay<'a, S> {
    inner: &'a S,
    objects: &'a ObjectCache,
}

impl<'a, S> Overlay<'a, S> {
    pub fn new(inner: &'a S, objects: &'a ObjectCache) -> Overlay<'a, S> {
        Overlay { inner, objects }
    }

    fn remember(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) {
        if namespace != Namespace::Tree {
            self.objects.insert((namespace, *key), Arc::from(bytes));
        }
    }

    fn known(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) -> bool {
        let Some(found) = self.objects.get(&(namespace, *key)) else {
            return false;
        };
        assert_eq!(&found[..], bytes, "immutable object rewritten with different bytes");
        true
    }
}

impl<S: ObjectStore> ObjectStore for Overlay<'_, S> {
    fn put(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) -> Result<(), StoreError> {
        if self.known(namespace, key, bytes) {
            return Ok(());
        }
        self.inner.put(namespace, key, bytes)?;
        self.remember(namespace, key, bytes);
        Ok(())
    }

    fn put_many(&self, objects: &[(Namespace, Hash, &[u8])]) -> Result<(), StoreError> {
        let missing: Vec<(Namespace, Hash, &[u8])> = objects
            .iter()
            .copied()
            .filter(|(namespace, key, bytes)| !self.known(*namespace, key, bytes))
            .collect();
        if missing.is_empty() {
            return Ok(());
        }
        self.inner.put_many(&missing)?;
        for (namespace, key, bytes) in missing {
            self.remember(namespace, &key, bytes);
        }
        Ok(())
    }

    fn put_delta(&self, namespace: Namespace, key: &Hash, bytes: &[u8], base: &Hash) -> Result<(), StoreError> {
        if self.known(namespace, key, bytes) {
            return Ok(());
        }
        self.inner.put_delta(namespace, key, bytes, base)?;
        self.remember(namespace, key, bytes);
        Ok(())
    }

    fn get(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        if let Some(found) = self.objects.get(&(namespace, *key)) {
            return Ok(Some(found.to_vec()));
        }
        let found = self.inner.get(namespace, key)?;
        if let Some(bytes) = &found {
            self.remember(namespace, key, bytes);
        }
        Ok(found)
    }
}

impl<S: RefStore> RefStore for Overlay<'_, S> {
    fn get_ref(&self, name: &str) -> Result<Option<Hash>, StoreError> {
        self.inner.get_ref(name)
    }
    fn compare_and_swap(&self, name: &str, expected: Option<Hash>, new: Hash) -> Result<bool, StoreError> {
        self.inner.compare_and_swap(name, expected, new)
    }
    fn list_refs(&self, prefix: &str) -> Result<Vec<(String, Hash)>, StoreError> {
        self.inner.list_refs(prefix)
    }
}

struct Capture<'a, S> {
    inner: &'a S,
    live: &'a LiveTrees,
    trees: Mutex<HashMap<Hash, Arc<[u8]>, crate::store::KeyHashed>>,
}

impl<S: ObjectStore> ObjectStore for Capture<'_, S> {
    fn put(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) -> Result<(), StoreError> {
        if namespace != Namespace::Tree {
            return self.inner.put(namespace, key, bytes);
        }
        let mut trees = self.trees.lock().expect("captured trees lock");
        trees.entry(*key).or_insert_with(|| Arc::from(bytes));
        Ok(())
    }

    fn put_delta(&self, namespace: Namespace, key: &Hash, bytes: &[u8], _base: &Hash) -> Result<(), StoreError> {
        self.put(namespace, key, bytes)
    }

    fn get(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        if namespace == Namespace::Tree {
            if let Some(bytes) = self.trees.lock().expect("captured trees lock").get(key) {
                return Ok(Some(bytes.to_vec()));
            }
            if let Some(bytes) = self.live.get(key) {
                return Ok(Some(bytes));
            }
        }
        self.inner.get(namespace, key)
    }
}

impl<S: RefStore> RefStore for Capture<'_, S> {
    fn get_ref(&self, name: &str) -> Result<Option<Hash>, StoreError> {
        self.inner.get_ref(name)
    }
    fn compare_and_swap(&self, name: &str, expected: Option<Hash>, new: Hash) -> Result<bool, StoreError> {
        self.inner.compare_and_swap(name, expected, new)
    }
    fn list_refs(&self, prefix: &str) -> Result<Vec<(String, Hash)>, StoreError> {
        self.inner.list_refs(prefix)
    }
}

pub type LiveTree = (Hash, Arc<[u8]>, Option<Hash>);

impl<S: ObjectStore + RefStore> Repo<S> {
    pub fn live_unpersisted(&self, live: &LiveTrees, root: &Hash, previous: Option<Hash>) -> Result<Option<Vec<LiveTree>>, Refusal> {
        let mut found: Vec<LiveTree> = Vec::new();
        let mut seen: HashSet<Hash, crate::store::KeyHashed> = HashSet::default();
        let mut stack: Vec<(Hash, Option<Hash>)> = vec![(*root, previous)];
        while let Some((hash, base)) = stack.pop() {
            if base == Some(hash) || !seen.insert(hash) {
                continue;
            }
            let Some(bytes) = live.get_shared(&hash) else {
                if self.store.get(Namespace::Tree, &hash)?.is_none() {
                    return Ok(None);
                }
                continue;
            };
            let tree =
                crate::repo::Tree::decode(&bytes, self.config.tree_entries_max).ok_or(Refusal::Corrupt { what: "tree", key: hash })?;
            let base_tree = match base {
                Some(base) => Some(match live.get_shared(&base) {
                    Some(bytes) => Arc::new(
                        crate::repo::Tree::decode(&bytes, self.config.tree_entries_max)
                            .ok_or(Refusal::Corrupt { what: "tree", key: base })?,
                    ),
                    None => self.tree_shared(&base)?,
                }),
                None => None,
            };
            for entry in &tree.entries {
                if entry.kind != crate::repo::EntryKind::Directory {
                    continue;
                }
                let old = base_tree.as_ref().and_then(|base_tree| {
                    base_tree
                        .entries
                        .binary_search_by(|old| old.name.as_str().cmp(entry.name.as_str()))
                        .ok()
                        .map(|index| &base_tree.entries[index])
                        .filter(|old| old.kind == crate::repo::EntryKind::Directory)
                        .map(|old| old.hash)
                });
                stack.push((entry.hash, old));
            }
            found.push((hash, bytes, base));
        }
        Ok(Some(found))
    }

    pub fn land_prepare(&self, ref_name: &str, candidate: &Hash) -> Prepare {
        let loaded = match self.changeset(candidate) {
            Ok(loaded) => loaded,
            Err(refusal) => return Prepare::Done(Err(refusal)),
        };
        if loaded.parents.len() > 1 {
            return Prepare::Done(self.land(ref_name, candidate));
        }
        match self.store.get_ref(ref_name) {
            Ok(head) => self.prepare_against(*candidate, loaded, head, &mut Trees::default(), 1),
            Err(error) => Prepare::Done(Err(Refusal::Store(error))),
        }
    }

    fn prepare_against(&self, candidate: Hash, loaded: Changeset, head: Option<Hash>, trees: &mut Trees, attempts: u32) -> Prepare {
        let ready = |onto: Option<Hash>, changes: Vec<Change>, loaded: Changeset| {
            Prepare::Ready(Prepared {
                candidate,
                loaded,
                onto,
                changes,
                attempts: attempts - 1,
                store_error: None,
            })
        };
        let Some(head) = head else {
            let changes = loaded.changes.clone();
            return ready(None, changes, loaded);
        };
        if head == candidate {
            return Prepare::Done(Ok(landed(candidate, Some(head), false, attempts)));
        }
        if loaded.first_parent() == Some(head) {
            let changes = loaded.changes.clone();
            return ready(Some(head), changes, loaded);
        }
        match self.rebased_changes(&loaded, &head, trees) {
            Ok(changes) => ready(Some(head), changes, loaded),
            Err(Refusal::AlreadyPresent { onto }) => match self.is_ancestor(&candidate, &onto) {
                Ok(true) => Prepare::Done(Ok(landed(candidate, Some(onto), false, attempts))),
                Ok(false) => Prepare::Done(Err(Refusal::AlreadyPresent { onto })),
                Err(refusal) => Prepare::Done(Err(refusal)),
            },
            Err(refusal) => Prepare::Done(Err(refusal)),
        }
    }

    pub fn land_round<T>(&self, ref_name: &str, items: Vec<(T, Prepared)>, log: &mut LandLog) -> Round<T> {
        assert!(items.len() as u64 <= self.config.land_batch_max);
        log.live_seq += 1;
        let trees = Arc::clone(
            log.trees
                .get_or_insert_with(|| Arc::new(TreeCache::new(self.config.land_tree_cache_entries_max))),
        );
        let objects = log
            .objects
            .take()
            .unwrap_or_else(|| ObjectCache::new(self.config.land_overlay_objects_max));
        let scoped = Repo::sharing_cache(Overlay::new(&self.store, &objects), self.config.clone(), trees);
        let mut pending = Pending {
            finished: Vec::new(),
            deferred: Vec::new(),
            history: None,
            held: Vec::new(),
            trusted: false,
        };
        scoped.round(ref_name, items, log, &mut pending);
        drop(scoped);
        let failed = pending.finished.iter().any(|(_, result)| matches!(result, Err(Refusal::Store(_))))
            || pending.deferred.iter().any(|(_, _, prepared)| prepared.store_error.is_some());
        match failed {
            true => {
                log.trees = None;
                log.ancestry.clear();
                for (_, _, prepared) in &mut pending.deferred {
                    prepared.onto = None;
                }
            }
            false => log.objects = Some(objects),
        }
        pending.deferred.sort_by_key(|(order, _, _)| *order);
        Round {
            finished: pending.finished,
            deferred: pending.deferred.into_iter().map(|(_, tag, prepared)| (tag, prepared)).collect(),
            history: pending.history,
        }
    }

    fn round<T>(&self, ref_name: &str, items: Vec<(T, Prepared)>, log: &mut LandLog, pending: &mut Pending<T>) {
        pending.trusted = log.trusted && items.iter().all(|(_, prepared)| prepared.onto.is_none_or(|onto| log.knows(&onto)));
        let published = self.round_on(ref_name, items, log, pending);
        for (order, tag, prepared, result) in std::mem::take(&mut pending.held) {
            match published {
                true => pending.finished.push((tag, result)),
                false => pending.deferred.push((order, tag, prepared)),
            }
        }
    }

    fn refuse<T>(&self, pending: &mut Pending<T>, order: usize, tag: T, prepared: Prepared, result: Result<LandOutcome, Refusal>) {
        match pending.trusted {
            true => pending.held.push((order, tag, prepared, result)),
            false => pending.finished.push((tag, result)),
        }
    }

    fn round_on<T>(&self, ref_name: &str, items: Vec<(T, Prepared)>, log: &mut LandLog, pending: &mut Pending<T>) -> bool {
        let trusted = pending.trusted;
        let head = match trusted {
            true => log.last(),
            false => match self.store.get_ref(ref_name) {
                Ok(head) => head,
                Err(error) => {
                    for (order, (tag, prepared)) in items.into_iter().enumerate() {
                        self.retry_later(pending, order, tag, prepared, Some(error.clone()));
                    }
                    return false;
                }
            },
        };
        log.trusted = false;
        self.log_sync(log, head);
        let mut known = std::mem::take(&mut log.ancestry);
        if known.len() as u64 > self.config.land_overlay_objects_max {
            known.clear();
        }
        let (stack, touched) = self.stack_items(head, items, log, &mut known, pending);
        log.ancestry = known;
        if stack.is_empty() {
            return false;
        }
        let (stack, history) = match self.stack_trees(head, &stack, log) {
            Ok(history) => (stack, history),
            Err(Refusal::Store(error)) => {
                for stacked in stack {
                    self.retry_later(pending, stacked.order, stacked.tag, stacked.prepared, Some(error.clone()));
                }
                return false;
            }
            Err(_) => (self.stack_eagerly(head, stack, pending), None),
        };
        if stack.is_empty() || !self.publish(ref_name, head, stack, touched, log, pending) {
            return false;
        }
        log.trusted = true;
        log.root = history.as_ref().map(|job| (job.top, job.root));
        pending.history = history;
        true
    }

    fn retry_later<T>(&self, pending: &mut Pending<T>, order: usize, tag: T, mut prepared: Prepared, error: Option<StoreError>) {
        prepared.attempts += 1;
        prepared.store_error = error;
        if prepared.attempts < self.config.land_attempts_max {
            pending.deferred.push((order, tag, prepared));
            return;
        }
        let refusal = match prepared.store_error {
            Some(error) => Refusal::Store(error),
            None => Refusal::Contended {
                attempts: prepared.attempts,
            },
        };
        pending.finished.push((tag, Err(refusal)));
    }

    fn log_sync(&self, log: &mut LandLog, head: Option<Hash>) {
        let (Some(head), Some(last)) = (head, log.last()) else {
            log.reset(head);
            return;
        };
        if head == last {
            return;
        }
        let mut walked: Vec<(Hash, Touched)> = Vec::new();
        let mut cursor = head;
        while cursor != last {
            let parent = match self.changeset(&cursor) {
                Ok(loaded) if (walked.len() as u64) < self.config.land_walk_changesets_max => {
                    walked.push((cursor, Touched::of(&loaded.changes)));
                    loaded.first_parent()
                }
                _ => None,
            };
            let Some(parent) = parent else {
                log.reset(Some(head));
                return;
            };
            cursor = parent;
        }
        for (id, touched) in walked.into_iter().rev() {
            log.push(id, touched, self.config.land_log_heads_max);
        }
    }

    fn stack_items<T>(
        &self,
        head: Option<Hash>,
        items: Vec<(T, Prepared)>,
        log: &LandLog,
        known: &mut AncestryMap,
        pending: &mut Pending<T>,
    ) -> (Vec<Stacked<T>>, Touched) {
        let skips = self.config.canary == Canary::CombinerSkipsRebase;
        let mut stack: Vec<Stacked<T>> = Vec::with_capacity(items.len());
        let mut batch = Touched::default();
        let mut trees = Trees::default();
        let mut since: BTreeMap<Hash, Option<Touched>> = BTreeMap::new();
        let mut encoded: Vec<(Hash, Vec<u8>)> = Vec::with_capacity(items.len());
        for (order, (tag, item)) in items.into_iter().enumerate() {
            if head.is_none() && !stack.is_empty() {
                pending.deferred.push((order, tag, item));
                continue;
            }
            let item = match self.valid_on(head, item, log, &mut since, &mut trees) {
                Valid::Ready(item) => item,
                Valid::Retry(item) => {
                    let error = item.store_error.clone();
                    self.retry_later(pending, order, tag, item, error);
                    continue;
                }
                Valid::Done(result, item) => {
                    self.refuse(pending, order, tag, item, result);
                    continue;
                }
            };
            if batch.overlaps(&item.loaded.changes) && !skips {
                pending.deferred.push((order, tag, item));
                continue;
            }
            batch.insert_all(&item.changes);
            match self.stack_one_encoded(head, &stack, &item, known) {
                Ok((id, bytes)) => {
                    encoded.push((id, bytes));
                    stack.push(Stacked {
                        order,
                        tag,
                        prepared: item,
                        id,
                    });
                }
                Err(Refusal::Store(error)) => self.retry_later(pending, order, tag, item, Some(error)),
                Err(refusal) => self.refuse(pending, order, tag, item, Err(refusal)),
            }
        }
        if !encoded.is_empty() {
            let refs: Vec<(Namespace, Hash, &[u8])> = encoded
                .iter()
                .map(|(id, bytes)| (Namespace::Changeset, *id, bytes.as_slice()))
                .collect();
            if let Err(error) = self.store.put_many(&refs) {
                for stacked in stack.drain(..) {
                    self.retry_later(pending, stacked.order, stacked.tag, stacked.prepared, Some(error.clone()));
                }
            }
        }
        (stack, batch)
    }

    fn valid_on(
        &self,
        head: Option<Hash>,
        mut item: Prepared,
        log: &LandLog,
        since: &mut BTreeMap<Hash, Option<Touched>>,
        trees: &mut Trees,
    ) -> Valid {
        if item.onto == head {
            return Valid::Ready(item);
        }
        let skips = self.config.canary == Canary::CombinerSkipsRebase;
        let _ = since;
        let reusable = match (item.onto, head) {
            (Some(from), Some(_)) => match log.unchanged_since(&from, &item.loaded.changes) {
                Some(unchanged) => skips || unchanged,
                None => false,
            },
            _ => false,
        };
        if reusable {
            item.onto = head;
            return Valid::Ready(item);
        }
        let attempts = item.attempts + 1;
        match self.prepare_against(item.candidate, item.loaded.clone(), head, trees, attempts) {
            Prepare::Ready(mut prepared) => {
                prepared.attempts = item.attempts;
                prepared.store_error = item.store_error;
                Valid::Ready(prepared)
            }
            Prepare::Done(Err(Refusal::Store(error))) => {
                item.store_error = Some(error);
                Valid::Retry(item)
            }
            Prepare::Done(result) => Valid::Done(result, item),
        }
    }

    fn stack_one_encoded<T>(
        &self,
        head: Option<Hash>,
        stack: &[Stacked<T>],
        item: &Prepared,
        known: &mut AncestryMap,
    ) -> Result<(Hash, Vec<u8>), Refusal> {
        let _ = known;
        let mut onto = stack.last().map(|stacked| stacked.id).or(head);
        if stack.is_empty() && (head.is_none() || (item.loaded.first_parent() == onto && item.changes == item.loaded.changes)) {
            return Ok((item.candidate, item.loaded.encode()));
        }
        if self.config.canary == Canary::CombinerDropsCandidate && stack.len() >= 2 {
            onto = Some(stack[stack.len() - 2].id);
        }
        let changeset = Changeset {
            parents: onto.into_iter().collect(),
            author: item.loaded.author.clone(),
            message: item.loaded.message.clone(),
            time_ms: item.loaded.time_ms,
            changes: item.changes.clone(),
        };
        self.check_limits(&changeset)?;
        let bytes = changeset.encode();
        let id = Hash::of(&bytes);
        Ok((id, bytes))
    }

    fn stack_trees<T>(&self, head: Option<Hash>, stack: &[Stacked<T>], log: &LandLog) -> Result<Option<HistoryJob>, Refusal> {
        let top = stack.last().expect("stack is not empty").id;
        if self.config.canary == Canary::CombinerReplaysStack {
            for stacked in stack {
                self.files_from_scratch(&stacked.id)?;
            }
        }
        let alone = stack.len() == 1 && top == stack[0].prepared.candidate;
        if alone && self.derived_hash(DERIVED_ROOT_TREE, &top)?.is_some() {
            return Ok(None);
        }
        let Some(head) = head else {
            self.root_tree(&top)?;
            self.history_tree(&top)?;
            return Ok(None);
        };
        let root = match log.root {
            Some((top, root)) if top == head => root,
            _ => self.root_tree(&head)?,
        };
        let edits: Vec<Edit> = stack
            .iter()
            .flat_map(|stacked| {
                stacked.prepared.changes.iter().map(move |change| Edit {
                    parts: change.path().components().collect(),
                    change,
                    changeset: Some(stacked.id),
                })
            })
            .collect();
        let root = if log.defer_trees
            && log.capture_trees
            && self.config.canary == Canary::None
            && let Some(live) = &log.live_trees
        {
            let capture = Repo::sharing_cache(
                Capture {
                    inner: &self.store,
                    live,
                    trees: Mutex::new(HashMap::default()),
                },
                self.config.clone(),
                Arc::clone(&self.tree_cache),
            );
            let root = capture.rewrite_root_parallel(&root, &edits)?;
            let trees = capture.store.trees.into_inner().expect("captured trees lock").into_iter().collect();
            live.capture(log.live_lane, log.live_seq, trees, (top, root));
            root
        } else if log.defer_trees
            && self.config.canary == Canary::None
            && let Some(live) = &log.live_trees
        {
            let root = self.rewrite_root_parallel(&root, &edits)?;
            live.track(log.live_lane, log.live_seq, Vec::new(), Some((top, root)));
            root
        } else {
            let root = self.rewrite_root_parallel(&root, &edits)?;
            self.put_derived_hash(DERIVED_ROOT_TREE, &top, &root)?;
            root
        };
        let changes = stack
            .iter()
            .flat_map(|stacked| stacked.prepared.changes.iter().map(|change| (change.clone(), stacked.id)))
            .collect();
        Ok(Some(HistoryJob { head, top, root, changes }))
    }

    fn rewrite_root_parallel(&self, base: &Hash, edits: &[Edit]) -> Result<Hash, Refusal> {
        #[cfg(target_arch = "wasm32")]
        {
            self.rewrite_root_edits(base, edits, Flavor::Content)
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let workers = rewrite_workers(edits.len());
            if workers < 2
                || edits
                    .iter()
                    .any(|edit| edit.parts.len() < 2 || matches!(edit.change, Change::Delete { .. }))
            {
                return self.rewrite_root_edits(base, edits, Flavor::Content);
            }
            let base_tree = self.tree_shared(base)?;
            let mut groups: BTreeMap<&str, Vec<Edit>> = BTreeMap::new();
            for edit in edits {
                groups.entry(edit.parts[0]).or_default().push(Edit {
                    parts: edit.parts[1..].to_vec(),
                    change: edit.change,
                    changeset: edit.changeset,
                });
            }
            if groups.len() < 2 {
                return self.rewrite_root_edits(base, edits, Flavor::Content);
            }
            let mut targets: Vec<(usize, Hash, Vec<Edit>)> = Vec::with_capacity(groups.len());
            for (name, sub_edits) in groups {
                let Ok(index) = base_tree.entries.binary_search_by(|entry| entry.name.as_str().cmp(name)) else {
                    return self.rewrite_root_edits(base, edits, Flavor::Content);
                };
                let entry = &base_tree.entries[index];
                if entry.kind != EntryKind::Directory {
                    return self.rewrite_root_edits(base, edits, Flavor::Content);
                }
                targets.push((index, entry.hash, sub_edits));
            }
            let workers = workers.min(targets.len());
            assert!(workers >= 2);
            let chunk_size = targets.len().div_ceil(workers);
            let rewrite = |chunk: &[(usize, Hash, Vec<Edit>)]| -> Result<Vec<(usize, Hash, u64)>, Refusal> {
                let mut out = Vec::with_capacity(chunk.len());
                for (index, child_hash, sub_edits) in chunk {
                    let new_hash = self.rewrite_root_edits(child_hash, sub_edits, Flavor::Content)?;
                    let new_tree = self.tree_shared(&new_hash)?;
                    out.push((*index, new_hash, new_tree.bytes_total()));
                }
                Ok(out)
            };
            let updated: Result<Vec<(usize, Hash, u64)>, Refusal> = std::thread::scope(|scope| {
                let mut chunks = targets.chunks(chunk_size);
                let inline = chunks.next().expect("at least one subtree chunk");
                let handles: Vec<_> = chunks.map(|chunk| scope.spawn(move || rewrite(chunk))).collect();
                let mut all = rewrite(inline)?;
                for handle in handles {
                    all.extend(handle.join().expect("subtree rewrite thread")?);
                }
                Ok(all)
            });
            let updated = updated?;
            let mut entries: Vec<Entry> = base_tree.entries.clone();
            for (index, hash, bytes) in updated {
                entries[index].hash = hash;
                entries[index].bytes = bytes;
            }
            let new_root = Tree { entries };
            let bytes = new_root.encode();
            let hash = Hash::of(&bytes);
            if hash != *base {
                self.store.put_delta(Namespace::Tree, &hash, &bytes, base)?;
            }
            self.tree_cache.insert(hash, Arc::new(new_root));
            Ok(hash)
        }
    }

    pub fn persist_trees(&self, job: &HistoryJob, base_root: Option<Hash>) -> Result<Hash, Refusal> {
        if let Some(existing) = self.derived_hash(DERIVED_ROOT_TREE, &job.top)? {
            return Ok(existing);
        }
        let base = match base_root {
            Some(root) => root,
            None => self.root_tree(&job.head)?,
        };
        let edits: Vec<Edit> = job
            .changes
            .iter()
            .map(|(change, changeset)| Edit {
                parts: change.path().components().collect(),
                change,
                changeset: Some(*changeset),
            })
            .collect();
        let root = self.rewrite_root_parallel(&base, &edits)?;
        self.put_derived_hash(DERIVED_ROOT_TREE, &job.top, &root)?;
        Ok(root)
    }

    pub fn publish_root(&self, job: &HistoryJob) -> Result<(), Refusal> {
        if self.derived_hash(DERIVED_ROOT_TREE, &job.top)?.is_some() {
            return Ok(());
        }
        self.put_derived_hash(DERIVED_ROOT_TREE, &job.top, &job.root)
    }

    pub fn derive_history(&self, job: &HistoryJob) -> Result<(), Refusal> {
        if self.derived_hash(DERIVED_HISTORY_TREE, &job.top)?.is_some() {
            return Ok(());
        }
        let base = self.history_tree(&job.head)?;
        let edits: Vec<Edit> = job
            .changes
            .iter()
            .map(|(change, changeset)| Edit {
                parts: change.path().components().collect(),
                change,
                changeset: Some(*changeset),
            })
            .collect();
        let history = self.rewrite_root_edits(&base, &edits, Flavor::History { changeset: job.top })?;
        self.put_derived_hash(DERIVED_HISTORY_TREE, &job.top, &history)
    }

    fn stack_eagerly<T>(&self, head: Option<Hash>, stack: Vec<Stacked<T>>, pending: &mut Pending<T>) -> Vec<Stacked<T>> {
        let mut rebuilt: Vec<Stacked<T>> = Vec::new();
        for stacked in stack {
            let onto = rebuilt.last().map(|previous| previous.id).or(head);
            let id = if rebuilt.is_empty() && stacked.id == stacked.prepared.candidate {
                self.root_tree(&stacked.id)
                    .and_then(|_| self.history_tree(&stacked.id))
                    .map(|_| stacked.id)
            } else {
                self.store_changeset(&Changeset {
                    parents: onto.into_iter().collect(),
                    author: stacked.prepared.loaded.author.clone(),
                    message: stacked.prepared.loaded.message.clone(),
                    time_ms: stacked.prepared.loaded.time_ms,
                    changes: stacked.prepared.changes.clone(),
                })
            };
            match id {
                Ok(id) => rebuilt.push(Stacked { id, ..stacked }),
                Err(Refusal::Store(error)) => self.retry_later(pending, stacked.order, stacked.tag, stacked.prepared, Some(error)),
                Err(refusal) => self.refuse(pending, stacked.order, stacked.tag, stacked.prepared, Err(refusal)),
            }
        }
        rebuilt
    }

    fn publish<T>(
        &self,
        ref_name: &str,
        head: Option<Hash>,
        stack: Vec<Stacked<T>>,
        touched: Touched,
        log: &mut LandLog,
        pending: &mut Pending<T>,
    ) -> bool {
        let trusted = pending.trusted;
        let top = stack.last().expect("stack is not empty").id;
        let (swapped, error) = match self.store.compare_and_swap(ref_name, head, top) {
            Ok(swapped) => (swapped, None),
            Err(error) => (false, Some(error)),
        };
        let on_main = match swapped {
            true => true,
            false => match self.landed_anyway(ref_name, &top) {
                Ok(found) => found,
                Err(Refusal::Store(failed)) => {
                    for stacked in stack {
                        pending.finished.push((stacked.tag, Err(Refusal::Store(failed.clone()))));
                    }
                    return false;
                }
                Err(_) => {
                    for stacked in stack {
                        self.retry_later(pending, stacked.order, stacked.tag, stacked.prepared, error.clone());
                    }
                    return false;
                }
            },
        };
        if !on_main {
            for stacked in stack {
                match (trusted, &error) {
                    (true, None) => pending.deferred.push((stacked.order, stacked.tag, stacked.prepared)),
                    _ => self.retry_later(pending, stacked.order, stacked.tag, stacked.prepared, error.clone()),
                }
            }
            return false;
        }
        if log.last() != head {
            log.reset(head);
        }
        log.push(top, touched, self.config.land_log_heads_max);
        let mut previous = head;
        for stacked in stack {
            let reported = match self.config.canary {
                Canary::CombinerMisreportsPrevious => head,
                _ => previous,
            };
            let rebased = stacked.id != stacked.prepared.candidate;
            let outcome = landed(stacked.id, reported, rebased, stacked.prepared.attempts + 1);
            pending.finished.push((stacked.tag, Ok(outcome)));
            previous = Some(stacked.id);
        }
        true
    }
}
