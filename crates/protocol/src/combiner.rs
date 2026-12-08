use crate::behind::{WriteBehind, Writers};
use nanoversion_core::combine::{LandSnapshot, LiveTrees, fast_prepare};
use nanoversion_core::derived::DERIVED_ROOT_TREE;
use nanoversion_core::store::KeyHashed;
use nanoversion_core::store::enter_put_batch;
use nanoversion_core::{
    Changeset, Hash, LandLog, LandOutcome, Namespace, ObjectStore, Prepare, Prepared, RefStore, Refusal, Repo, StoreError,
};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const TREE_PERSIST_WAIT_MS_MAX: u64 = 5000;
const TREE_CHECKPOINT_WAIT_MS_MAX: u64 = 1000;
const TREE_PERSIST_WAIT_RATIO: u32 = 4;
const TREE_CHECKPOINT_ROOTS_MAX: usize = 4;
const READ_TREE_SHARDS: usize = 64;
const READ_TREE_GENERATION_BYTES_MAX: u64 = 256 << 20;
const READ_ROOT_CHANGESETS_MAX: usize = 64;

#[derive(Debug, Clone, Copy)]
pub struct CombinerConfig {
    pub lanes_max: u64,
    pub mailbox_lands_max: u64,
    pub history_jobs_max: u64,
    pub writers_count: u64,
    pub writer_queue_puts_max: u64,
    pub history_tree_cache_entries_max: u64,
    pub capture_trees: bool,
}

impl CombinerConfig {
    pub fn standard() -> CombinerConfig {
        CombinerConfig {
            lanes_max: 1024,
            mailbox_lands_max: 4096,
            history_jobs_max: 64,
            writers_count: 0,
            writer_queue_puts_max: 1 << 16,
            history_tree_cache_entries_max: 1 << 16,
            capture_trees: true,
        }
    }
}

pub type Landed = Box<dyn FnOnce(Result<LandOutcome, Refusal>) + Send>;

type Staged = Vec<(Namespace, Hash, Vec<u8>)>;

struct Job {
    reply: Landed,
    prepared: Prepared,
    staged: Staged,
}

#[derive(Clone)]
struct LaneHandle {
    sender: SyncSender<Job>,
    snapshot: Arc<RwLock<Arc<LandSnapshot>>>,
}

type LaneRoots = (Vec<(Hash, Hash)>, u64);

#[derive(Default)]
struct TreeQueue {
    state: Mutex<TreeQueueState>,
    ready: Condvar,
    idle: Condvar,
}

#[derive(Default)]
struct TreeQueueState {
    lanes: BTreeMap<u64, LaneRoots>,
    busy: bool,
    urgent: u64,
    closed: bool,
}

impl TreeQueue {
    fn push(&self, lane: u64, top: Hash, root: Hash, seq: u64) {
        let mut state = self.state.lock().expect("tree queue lock");
        let (roots, held) = state.lanes.entry(lane).or_default();
        assert!(*held < seq);
        roots.push((top, root));
        *held = seq;
        self.ready.notify_one();
    }

    fn take(&self, wait: Duration) -> Option<BTreeMap<u64, LaneRoots>> {
        let mut state = self.state.lock().expect("tree queue lock");
        state.busy = false;
        self.idle.notify_all();
        loop {
            if !state.lanes.is_empty() {
                let deadline = Instant::now() + wait;
                while !state.closed && state.urgent == 0 {
                    let now = Instant::now();
                    if now >= deadline {
                        break;
                    }
                    state = self.ready.wait_timeout(state, deadline - now).expect("tree queue lock").0;
                }
                state.busy = true;
                return Some(std::mem::take(&mut state.lanes));
            }
            if state.closed {
                return None;
            }
            state = self.ready.wait(state).expect("tree queue lock");
        }
    }

    fn restore(&self, failed: BTreeMap<u64, LaneRoots>) {
        let mut state = self.state.lock().expect("tree queue lock");
        for (lane, (mut roots, seq)) in failed {
            let (pending, held) = state.lanes.entry(lane).or_default();
            roots.append(pending);
            *pending = roots;
            *held = (*held).max(seq);
        }
    }

    fn flush(&self) {
        let mut state = self.state.lock().expect("tree queue lock");
        state.urgent += 1;
        self.ready.notify_all();
        while !state.closed && (state.busy || !state.lanes.is_empty()) {
            state = self.idle.wait(state).expect("tree queue lock");
        }
        state.urgent -= 1;
    }

    fn close(&self) {
        let mut state = self.state.lock().expect("tree queue lock");
        state.closed = true;
        self.ready.notify_all();
        self.idle.notify_all();
    }
}

#[derive(Default)]
pub struct LaneStats {
    rounds: AtomicU64,
    lands: AtomicU64,
    landed: AtomicU64,
    round_us: AtomicU64,
}

impl LaneStats {
    pub fn lines(&self) -> String {
        let read = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        format!(
            "lane_rounds {}\nlane_lands {}\nlane_landed {}\nlane_round_us {}\n",
            read(&self.rounds),
            read(&self.lands),
            read(&self.landed),
            read(&self.round_us)
        )
    }
}

pub struct RootView<'a, S> {
    inner: &'a S,
    live_trees: &'a LiveTrees,
}

impl<S: ObjectStore> ObjectStore for RootView<'_, S> {
    fn put(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) -> Result<(), StoreError> {
        self.inner.put(namespace, key, bytes)
    }

    fn put_many(&self, objects: &[(Namespace, Hash, &[u8])]) -> Result<(), StoreError> {
        self.inner.put_many(objects)
    }

    fn get(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        if namespace == Namespace::Derived(DERIVED_ROOT_TREE)
            && let Some(root) = self.live_trees.get_root(key)
        {
            return Ok(Some(root.0.to_vec()));
        }
        if namespace == Namespace::Tree
            && let Some(bytes) = self.live_trees.get(key)
        {
            return Ok(Some(bytes));
        }
        self.inner.get(namespace, key)
    }

    fn put_delta(&self, namespace: Namespace, key: &Hash, bytes: &[u8], base: &Hash) -> Result<(), StoreError> {
        self.inner.put_delta(namespace, key, bytes, base)
    }

    fn get_frame(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        if namespace == Namespace::Tree
            && let Some(bytes) = self.live_trees.get(key)
        {
            return Ok(Some(nanoversion_core::frame::raw(&bytes)));
        }
        self.inner.get_frame(namespace, key)
    }
}

impl<S: RefStore> RefStore for RootView<'_, S> {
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

type ReadShard = RwLock<HashMap<Hash, Arc<[u8]>, KeyHashed>>;
type ReadRoots = RwLock<HashMap<Hash, ReadRoot, KeyHashed>>;
type ReadGenerations = (Arc<ReadGeneration>, Arc<ReadGeneration>);

struct ReadGeneration {
    number: u64,
    shards: Vec<ReadShard>,
    bytes: AtomicU64,
}

impl ReadGeneration {
    fn new(number: u64) -> ReadGeneration {
        ReadGeneration {
            number,
            shards: (0..READ_TREE_SHARDS).map(|_| RwLock::new(HashMap::default())).collect(),
            bytes: AtomicU64::new(0),
        }
    }

    fn shard(&self, key: &Hash) -> &ReadShard {
        &self.shards[usize::from(key.0[0]) & (READ_TREE_SHARDS - 1)]
    }

    fn get(&self, key: &Hash) -> Option<Arc<[u8]>> {
        self.shard(key).read().expect("read trees lock").get(key).cloned()
    }

    fn insert(&self, key: &Hash, bytes: &[u8]) -> u64 {
        let mut shard = self.shard(key).write().expect("read trees lock");
        if shard.contains_key(key) {
            return self.bytes.load(Ordering::Relaxed);
        }
        shard.insert(*key, Arc::from(bytes));
        self.bytes.fetch_add(bytes.len() as u64, Ordering::Relaxed) + bytes.len() as u64
    }
}

#[derive(Clone, Copy)]
struct ReadRoot {
    root: Hash,
    anchor: u64,
    made: u64,
}

struct ReadTrees {
    generations: RwLock<ReadGenerations>,
    derive: Mutex<()>,
    roots: Vec<ReadRoots>,
    bytes_max: u64,
}

impl ReadTrees {
    fn new(bytes_max: u64) -> ReadTrees {
        assert!(bytes_max > 0);
        ReadTrees {
            generations: RwLock::new((Arc::new(ReadGeneration::new(1)), Arc::new(ReadGeneration::new(0)))),
            derive: Mutex::new(()),
            roots: (0..READ_TREE_SHARDS).map(|_| RwLock::new(HashMap::default())).collect(),
            bytes_max,
        }
    }

    fn roots_shard(&self, changeset: &Hash) -> &ReadRoots {
        &self.roots[usize::from(changeset.0[0]) & (READ_TREE_SHARDS - 1)]
    }

    fn snapshot(&self) -> ReadGenerations {
        let generations = self.generations.read().expect("read generations lock");
        (Arc::clone(&generations.0), Arc::clone(&generations.1))
    }

    fn rotate(&self, full: u64) {
        {
            let mut generations = self.generations.write().expect("read generations lock");
            if generations.0.number != full {
                return;
            }
            let next = Arc::new(ReadGeneration::new(full + 1));
            generations.1 = std::mem::replace(&mut generations.0, next);
        }
        for shard in &self.roots {
            shard.write().expect("read roots lock").retain(|_, found| found.anchor >= full);
        }
    }

    fn root(&self, changeset: &Hash, current: u64) -> Option<ReadRoot> {
        let found = *self.roots_shard(changeset).read().expect("read roots lock").get(changeset)?;
        (found.anchor + 1 >= current && found.made <= current).then_some(found)
    }

    fn put_root(&self, changeset: &Hash, found: ReadRoot) {
        assert!(found.anchor <= found.made);
        self.roots_shard(changeset)
            .write()
            .expect("read roots lock")
            .insert(*changeset, found);
    }
}

pub struct ReadView<'a, S> {
    inner: &'a S,
    live_trees: &'a LiveTrees,
    read_trees: &'a ReadTrees,
    current: Arc<ReadGeneration>,
    previous: Arc<ReadGeneration>,
    anchor: AtomicU64,
    volatile: AtomicBool,
}

impl<S> ReadView<'_, S> {
    fn tree(&self, key: &Hash) -> Option<Arc<[u8]>> {
        self.current
            .get(key)
            .or_else(|| self.previous.get(key))
            .or_else(|| self.live_trees.get_shared(key))
    }

    fn put_tree(&self, key: &Hash, bytes: &[u8]) {
        if self.current.insert(key, bytes) > self.read_trees.bytes_max {
            self.read_trees.rotate(self.current.number);
        }
    }

    fn memory_root(&self, changeset: &Hash) -> Option<Hash> {
        if let Some(found) = self.read_trees.root(changeset, self.current.number) {
            self.anchor.fetch_min(found.anchor, Ordering::Relaxed);
            return Some(found.root);
        }
        let root = self.live_trees.get_root(changeset)?;
        self.volatile.store(true, Ordering::Relaxed);
        Some(root)
    }

    fn put_root(&self, changeset: &Hash, bytes: &[u8]) -> bool {
        let Ok(array) = <[u8; 32]>::try_from(bytes) else {
            return false;
        };
        if !self.volatile.load(Ordering::Relaxed) {
            let made = self.current.number;
            let anchor = self.anchor.load(Ordering::Relaxed).min(made);
            self.read_trees.put_root(
                changeset,
                ReadRoot {
                    root: Hash(array),
                    anchor,
                    made,
                },
            );
        }
        true
    }
}

impl<S: ObjectStore> ObjectStore for ReadView<'_, S> {
    fn put(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) -> Result<(), StoreError> {
        match namespace {
            Namespace::Tree => {
                self.put_tree(key, bytes);
                Ok(())
            }
            Namespace::Derived(DERIVED_ROOT_TREE) if self.put_root(key, bytes) => Ok(()),
            _ => self.inner.put(namespace, key, bytes),
        }
    }

    fn get(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        if namespace == Namespace::Derived(DERIVED_ROOT_TREE) {
            if let Some(root) = self.memory_root(key) {
                return Ok(Some(root.0.to_vec()));
            }
            let found = self.inner.get(namespace, key)?;
            if let Some(bytes) = &found {
                self.put_root(key, bytes);
            }
            return Ok(found);
        }
        if namespace == Namespace::Tree
            && let Some(bytes) = self.tree(key)
        {
            return Ok(Some(bytes.to_vec()));
        }
        self.inner.get(namespace, key)
    }

    fn put_delta(&self, namespace: Namespace, key: &Hash, bytes: &[u8], base: &Hash) -> Result<(), StoreError> {
        if namespace == Namespace::Tree {
            self.put_tree(key, bytes);
            return Ok(());
        }
        self.inner.put_delta(namespace, key, bytes, base)
    }

    fn get_frame(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        if namespace == Namespace::Tree
            && let Some(bytes) = self.tree(key)
        {
            return Ok(Some(nanoversion_core::frame::raw(&bytes)));
        }
        self.inner.get_frame(namespace, key)
    }
}

impl<S: RefStore> RefStore for ReadView<'_, S> {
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

pub struct Combiner<S> {
    pub stats: Arc<LaneStats>,
    repo: Arc<Repo<S>>,
    lanes: Mutex<BTreeMap<String, LaneHandle>>,
    writers: Mutex<Option<Arc<Writers>>>,
    tree_queue: Arc<TreeQueue>,
    tree_thread: Mutex<Option<JoinHandle<()>>>,
    lane_threads: Mutex<Vec<JoinHandle<()>>>,
    live_trees: Arc<LiveTrees>,
    read_trees: ReadTrees,
    config: CombinerConfig,
}

impl<S> Drop for Combiner<S> {
    fn drop(&mut self) {
        self.lanes.lock().expect("combiner lanes lock").clear();
        for thread in std::mem::take(&mut *self.lane_threads.lock().expect("combiner threads lock")) {
            let _ = thread.join();
        }
        self.tree_queue.close();
        if let Some(thread) = self.tree_thread.lock().expect("combiner tree thread lock").take() {
            let _ = thread.join();
        }
    }
}

impl<S: ObjectStore + RefStore + 'static> Combiner<S> {
    pub fn new(repo: Arc<Repo<S>>, config: CombinerConfig) -> Combiner<S> {
        assert!(config.lanes_max > 0 && config.mailbox_lands_max > 0 && config.history_jobs_max > 0);
        assert!(config.writer_queue_puts_max > 0);
        Combiner {
            stats: Arc::new(LaneStats::default()),
            repo,
            lanes: Mutex::new(BTreeMap::new()),
            writers: Mutex::new(None),
            tree_queue: Arc::new(TreeQueue::default()),
            tree_thread: Mutex::new(None),
            lane_threads: Mutex::new(Vec::new()),
            live_trees: Arc::new(LiveTrees::new()),
            read_trees: ReadTrees::new(READ_TREE_GENERATION_BYTES_MAX),
            config,
        }
    }

    pub fn view(&self) -> Repo<RootView<'_, S>> {
        Repo::sharing_cache(
            RootView {
                inner: &self.repo.store,
                live_trees: &self.live_trees,
            },
            self.repo.config.clone(),
            Arc::clone(&self.repo.tree_cache),
        )
    }

    fn prepare_with_roots(&self, ref_name: &str, changeset: &Hash) -> Prepare {
        self.view().land_prepare(ref_name, changeset)
    }

    fn read_view(&self) -> Repo<ReadView<'_, S>> {
        let (current, previous) = self.read_trees.snapshot();
        let anchor = AtomicU64::new(current.number);
        Repo::sharing_cache(
            ReadView {
                inner: &self.repo.store,
                live_trees: &self.live_trees,
                read_trees: &self.read_trees,
                current,
                previous,
                anchor,
                volatile: AtomicBool::new(false),
            },
            self.repo.config.clone(),
            Arc::clone(&self.repo.tree_cache),
        )
    }

    pub fn read_file_cached(&self, changeset: &Hash, path: &nanoversion_core::Path) -> Result<Option<Vec<u8>>, Refusal> {
        let view = self.read_view();
        if let Some(root) = view.root_tree_near(changeset, |key| view.store.memory_root(key), READ_ROOT_CHANGESETS_MAX)? {
            return view.read_file_in(&root, path);
        }
        drop(view);
        let _derive = self.read_trees.derive.lock().expect("read derive lock");
        let view = self.read_view();
        let root = match view.root_tree_near(changeset, |key| view.store.memory_root(key), READ_ROOT_CHANGESETS_MAX)? {
            Some(root) => root,
            None => view.root_tree(changeset)?,
        };
        view.read_file_in(&root, path)
    }

    pub fn live_trees_count(&self) -> (u64, u64) {
        self.live_trees.len()
    }

    pub fn drain_trees(&self) {
        if self.tree_thread.lock().expect("combiner tree thread lock").is_some() {
            self.tree_queue.flush();
        }
    }

    pub fn cached_root(&self, changeset: &Hash) -> Option<Hash> {
        self.live_trees.get_root(changeset)
    }

    pub fn land(&self, ref_name: &str, changeset: &Hash) -> Result<LandOutcome, Refusal> {
        let (reply, answer) = sync_channel(1);
        self.land_then(
            ref_name,
            changeset,
            Box::new(move |result| {
                let _ = reply.send(result);
            }),
        );
        answer.recv().expect("a land lane answers every job it takes")
    }

    pub fn land_then(&self, ref_name: &str, changeset: &Hash, reply: Landed) {
        let lane = match self.lane(ref_name) {
            Ok(lane) => lane,
            Err(refusal) => return reply(Err(refusal)),
        };
        let snap = Arc::clone(&*lane.snapshot.read().expect("lane snapshot lock"));
        let prepared = if snap.trusted {
            match self.repo.changeset(changeset) {
                Ok(loaded) => {
                    let hit = fast_prepare(&snap, *changeset, &loaded, self.repo.config.canary);
                    match hit {
                        Some(prepared) => prepared,
                        None => match self.prepare_with_roots(ref_name, changeset) {
                            Prepare::Done(result) => return reply(result),
                            Prepare::Ready(prepared) => prepared,
                        },
                    }
                }
                Err(refusal) => return reply(Err(refusal)),
            }
        } else {
            match self.prepare_with_roots(ref_name, changeset) {
                Prepare::Done(result) => return reply(result),
                Prepare::Ready(prepared) => prepared,
            }
        };
        self.enqueue(
            ref_name,
            &lane.sender,
            Job {
                reply,
                prepared,
                staged: Vec::new(),
            },
        );
    }

    pub fn write_land(
        &self,
        ref_name: &str,
        candidate: Hash,
        changeset: Changeset,
        changeset_bytes: Vec<u8>,
        blobs: Vec<(Hash, Vec<u8>)>,
    ) -> Result<LandOutcome, Refusal> {
        let (reply, answer) = sync_channel(1);
        self.write_land_then(
            ref_name,
            candidate,
            changeset,
            changeset_bytes,
            blobs,
            Box::new(move |result| {
                let _ = reply.send(result);
            }),
        );
        answer.recv().expect("a land lane answers every job it takes")
    }

    pub fn write_land_then(
        &self,
        ref_name: &str,
        candidate: Hash,
        changeset: Changeset,
        changeset_bytes: Vec<u8>,
        blobs: Vec<(Hash, Vec<u8>)>,
        reply: Landed,
    ) {
        let lane = match self.lane(ref_name) {
            Ok(lane) => lane,
            Err(refusal) => return reply(Err(refusal)),
        };
        let snap = Arc::clone(&*lane.snapshot.read().expect("lane snapshot lock"));
        let fast = fast_prepare(&snap, candidate, &changeset, self.repo.config.canary);
        if let Some(prepared) = fast {
            let mut staged = Vec::with_capacity(blobs.len());
            for (hash, bytes) in blobs {
                staged.push((Namespace::Blob, hash, bytes));
            }
            return self.enqueue(ref_name, &lane.sender, Job { reply, prepared, staged });
        }
        for parent in &changeset.parents {
            match self.repo.store.get(Namespace::Changeset, parent) {
                Ok(Some(_)) => {}
                Ok(None) => {
                    return reply(Err(Refusal::Missing {
                        what: "changeset",
                        key: *parent,
                    }));
                }
                Err(error) => return reply(Err(Refusal::Store(error))),
            }
        }
        let mut refs: Vec<(Namespace, Hash, &[u8])> = Vec::with_capacity(blobs.len() + 1);
        for (hash, bytes) in &blobs {
            refs.push((Namespace::Blob, *hash, bytes.as_slice()));
        }
        refs.push((Namespace::Changeset, candidate, changeset_bytes.as_slice()));
        if let Err(error) = self.repo.store.put_many(&refs) {
            return reply(Err(Refusal::Store(error)));
        }
        let prepared = match self.prepare_with_roots(ref_name, &candidate) {
            Prepare::Done(result) => return reply(result),
            Prepare::Ready(prepared) => prepared,
        };
        self.enqueue(
            ref_name,
            &lane.sender,
            Job {
                reply,
                prepared,
                staged: Vec::new(),
            },
        );
    }

    fn enqueue(&self, ref_name: &str, sender: &SyncSender<Job>, job: Job) {
        match sender.try_send(job) {
            Ok(()) => {}
            Err(TrySendError::Full(job)) => (job.reply)(Err(Refusal::Full {
                bound: "mailbox_lands_max",
                value: self.config.mailbox_lands_max,
            })),
            Err(TrySendError::Disconnected(_)) => panic!("land lane for {ref_name} exited"),
        }
    }

    fn lane(&self, ref_name: &str) -> Result<LaneHandle, Refusal> {
        let mut lanes = self.lanes.lock().expect("combiner lanes lock");
        if let Some(lane) = lanes.get(ref_name) {
            return Ok(lane.clone());
        }
        if lanes.len() as u64 >= self.config.lanes_max {
            return Err(Refusal::Full {
                bound: "lanes_max",
                value: self.config.lanes_max,
            });
        }
        let writers = self.writers()?;
        let (sender, receiver) = sync_channel::<Job>(self.config.mailbox_lands_max as usize);
        let snapshot = Arc::new(RwLock::new(Arc::new(LandSnapshot::default())));
        let defer_trees = self.config.writers_count > 0 && self.repo.config.land_tree_cache_entries_max > 0;
        let lane_repo = Repo::sharing_cache(
            WriteBehind::new(Arc::clone(&self.repo), writers.as_deref()).with_deferred_trees(Arc::clone(&self.live_trees)),
            self.repo.config.clone(),
            Arc::clone(&self.repo.tree_cache),
        );
        let deferred = if defer_trees {
            self.start_tree_thread()?;
            Some(DeferredTrees {
                live_trees: Arc::clone(&self.live_trees),
                queue: Arc::clone(&self.tree_queue),
                lane: self.live_trees.lane(),
                capture: self.config.capture_trees,
            })
        } else {
            None
        };
        let name = ref_name.to_string();
        let stats = Arc::clone(&self.stats);
        let lane_snapshot = Arc::clone(&snapshot);
        let lane = spawn(format!("land {ref_name}"), move || {
            run_lane(&lane_repo, &name, &receiver, &stats, &lane_snapshot, deferred)
        })?;
        self.lane_threads.lock().expect("combiner threads lock").push(lane);
        let handle = LaneHandle { sender, snapshot };
        lanes.insert(ref_name.to_string(), handle.clone());
        Ok(handle)
    }

    fn start_tree_thread(&self) -> Result<(), Refusal> {
        let mut thread = self.tree_thread.lock().expect("combiner tree thread lock");
        if thread.is_some() {
            return Ok(());
        }
        let repo = Arc::clone(&self.repo);
        let queue = Arc::clone(&self.tree_queue);
        let live_trees = Arc::clone(&self.live_trees);
        let capture = self.config.capture_trees;
        *thread = Some(spawn("trees".to_string(), move || run_trees(&repo, &queue, &live_trees, capture))?);
        Ok(())
    }

    fn writers(&self) -> Result<Option<Arc<Writers>>, Refusal> {
        if self.config.writers_count == 0 {
            return Ok(None);
        }
        let mut writers = self.writers.lock().expect("combiner writers lock");
        if writers.is_none() {
            let started = Writers::start(&self.repo, self.config.writers_count, self.config.writer_queue_puts_max)
                .map_err(|what| Refusal::Store(StoreError::Unavailable { what }))?;
            *writers = Some(Arc::new(started));
        }
        Ok(writers.clone())
    }
}

fn spawn(name: String, body: impl FnOnce() + Send + 'static) -> Result<JoinHandle<()>, Refusal> {
    std::thread::Builder::new().name(name).spawn(body).map_err(|error| {
        Refusal::Store(StoreError::Unavailable {
            what: format!("spawn land lane: {error}"),
        })
    })
}

fn run_trees<S: ObjectStore + RefStore>(repo: &Repo<S>, queue: &TreeQueue, live_trees: &LiveTrees, capture: bool) {
    let mut wait = Duration::ZERO;
    let wait_max = Duration::from_millis(if capture {
        TREE_CHECKPOINT_WAIT_MS_MAX
    } else {
        TREE_PERSIST_WAIT_MS_MAX
    });
    let mut persisted: BTreeMap<u64, (Option<Hash>, u64)> = BTreeMap::new();
    while let Some(lanes) = queue.take(wait) {
        let started = Instant::now();
        if capture {
            match checkpoint(repo, live_trees, &lanes, &persisted) {
                Ok(done) => {
                    for (lane, root, seq) in done {
                        let kept = root.or(persisted.get(&lane).and_then(|(root, _)| *root));
                        if let Some((_, previous_seq)) = persisted.insert(lane, (kept, seq)) {
                            live_trees.evict_through(lane, previous_seq);
                        }
                    }
                }
                Err(_) => queue.restore(lanes),
            }
        } else {
            let roots: Vec<(Namespace, Hash, &[u8])> = lanes
                .values()
                .flat_map(|(roots, _)| {
                    roots
                        .iter()
                        .map(|(top, root)| (Namespace::Derived(DERIVED_ROOT_TREE), *top, &root.0[..]))
                })
                .collect();
            match repo.store.put_many(&roots) {
                Ok(()) => {
                    for (lane, (_, seq)) in &lanes {
                        live_trees.evict_through(*lane, *seq);
                    }
                }
                Err(_) => {
                    drop(roots);
                    queue.restore(lanes);
                }
            }
        }
        wait = started.elapsed().saturating_mul(TREE_PERSIST_WAIT_RATIO).min(wait_max);
    }
}

type Checkpointed = Vec<(u64, Option<Hash>, u64)>;

fn checkpoint<S: ObjectStore + RefStore>(
    repo: &Repo<S>,
    live_trees: &LiveTrees,
    lanes: &BTreeMap<u64, LaneRoots>,
    persisted: &BTreeMap<u64, (Option<Hash>, u64)>,
) -> Result<Checkpointed, Refusal> {
    let mut trees = Vec::new();
    let mut roots: Vec<(Namespace, Hash, [u8; 32])> = Vec::new();
    let mut done: Checkpointed = Vec::with_capacity(lanes.len());
    for (lane, (tops, seq)) in lanes {
        if tops.is_empty() {
            continue;
        }
        let stride = tops.len().div_ceil(TREE_CHECKPOINT_ROOTS_MAX);
        let mut previous = persisted.get(lane).and_then(|(root, _)| *root);
        let mut advanced = None;
        for &(top, root) in tops.iter().rev().step_by(stride).collect::<Vec<_>>().iter().rev() {
            if let Some(found) = repo.live_unpersisted(live_trees, root, previous)? {
                trees.extend(found);
                roots.push((Namespace::Derived(DERIVED_ROOT_TREE), *top, root.0));
                previous = Some(*root);
                advanced = Some(*root);
            }
        }
        done.push((*lane, advanced, *seq));
    }
    {
        let _batch = enter_put_batch();
        for (key, bytes, base) in &trees {
            match base {
                Some(base) if base != key => repo.store.put_delta(Namespace::Tree, key, bytes, base)?,
                _ => repo.store.put(Namespace::Tree, key, bytes)?,
            }
        }
    }
    let pointers: Vec<(Namespace, Hash, &[u8])> = roots.iter().map(|(namespace, top, root)| (*namespace, *top, &root[..])).collect();
    repo.store.put_many(&pointers)?;
    Ok(done)
}

struct DeferredTrees {
    live_trees: Arc<LiveTrees>,
    queue: Arc<TreeQueue>,
    lane: u64,
    capture: bool,
}

fn run_lane<S: ObjectStore + RefStore>(
    repo: &Repo<WriteBehind<S>>,
    ref_name: &str,
    receiver: &Receiver<Job>,
    stats: &LaneStats,
    snapshot: &RwLock<Arc<LandSnapshot>>,
    deferred: Option<DeferredTrees>,
) {
    let batch_max = repo.config.land_batch_max as usize;
    assert!(batch_max > 0);
    let mut log = LandLog::new();
    if repo.config.land_tree_cache_entries_max > 0 {
        log.set_tree_cache(Arc::clone(&repo.tree_cache));
    }
    if let Some(deferred) = &deferred {
        log.set_defer_trees(true, Arc::clone(&deferred.live_trees), deferred.lane);
        log.set_capture_trees(deferred.capture);
    }
    let mut waiting: Vec<((Landed, Staged), Prepared)> = Vec::new();
    loop {
        if waiting.is_empty() {
            match receiver.recv() {
                Ok(job) => waiting.push(((job.reply, job.staged), job.prepared)),
                Err(_) => return,
            }
        }
        while waiting.len() < batch_max {
            match receiver.try_recv() {
                Ok(job) => waiting.push(((job.reply, job.staged), job.prepared)),
                Err(_) => break,
            }
        }
        let started = Instant::now();
        let lands = waiting.len() as u64;
        let staged_count: usize = waiting.iter().map(|((_, staged), _)| staged.len()).sum();
        if staged_count > 0 {
            let mut refs: Vec<(Namespace, Hash, &[u8])> = Vec::with_capacity(staged_count);
            for ((_, staged), _) in &waiting {
                for (namespace, key, bytes) in staged {
                    refs.push((*namespace, *key, bytes.as_slice()));
                }
            }
            if let Err(error) = repo.store.put_many(&refs) {
                for ((reply, _), _) in waiting.drain(..) {
                    reply(Err(Refusal::Store(error.clone())));
                }
                continue;
            }
        }
        let round = repo.land_round(ref_name, std::mem::take(&mut waiting), &mut log);
        let landed = round.finished.iter().filter(|(_, result)| result.is_ok()).count() as u64;
        let store_failed = round.finished.iter().any(|(_, result)| matches!(result, Err(Refusal::Store(_))))
            || round.deferred.iter().any(|(_, prepared)| prepared.store_error.is_some());
        if staged_count > 0 && landed == 0 && !round.finished.is_empty() {
            let _ = repo.store.drain();
        }
        if let Some(job) = round.history
            && let Some(deferred) = &deferred
        {
            deferred.queue.push(deferred.lane, job.top, job.root, log.live_seq());
        }
        let next_snapshot = Arc::new(log.snapshot());
        *snapshot.write().expect("lane snapshot lock") = next_snapshot;
        stats.rounds.fetch_add(1, Ordering::Relaxed);
        stats.lands.fetch_add(lands, Ordering::Relaxed);
        stats.landed.fetch_add(landed, Ordering::Relaxed);
        stats.round_us.fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
        for ((reply, _), result) in round.finished {
            reply(result);
        }
        waiting = round.deferred;
        if !store_failed && landed > 0 {
            for ((_, staged), _) in &mut waiting {
                staged.clear();
            }
        }
    }
}
