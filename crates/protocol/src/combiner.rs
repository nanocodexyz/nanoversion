use crate::behind::{WriteBehind, Writers};
use nanoversion_core::combine::{LandSnapshot, LiveTrees, fast_prepare};
use nanoversion_core::derived::DERIVED_ROOT_TREE;
use nanoversion_core::{
    Changeset, Hash, HistoryJob, LandLog, LandOutcome, Namespace, ObjectStore, Prepare, Prepared, RefStore, Refusal, Repo, StoreError,
};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

const TREE_PERSIST_COALESCE_MS: u64 = 5000;

#[derive(Debug, Clone, Copy)]
pub struct CombinerConfig {
    pub lanes_max: u64,
    pub mailbox_lands_max: u64,
    pub history_jobs_max: u64,
    pub writers_count: u64,
    pub writer_queue_puts_max: u64,
    pub history_tree_cache_entries_max: u64,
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

#[derive(Default)]
struct TreeQueue {
    state: Mutex<TreeQueueState>,
    ready: Condvar,
}

#[derive(Default)]
struct TreeQueueState {
    pending: Option<HistoryJob>,
    closed: bool,
}

impl TreeQueue {
    fn push(&self, job: HistoryJob) {
        let mut state = self.state.lock().expect("tree queue lock");
        match &mut state.pending {
            Some(existing) if existing.top == job.head => {
                existing.top = job.top;
                existing.root = job.root;
                existing.changes.extend(job.changes);
            }
            slot => *slot = Some(job),
        }
        self.ready.notify_one();
    }

    fn take(&self) -> Option<HistoryJob> {
        let mut state = self.state.lock().expect("tree queue lock");
        loop {
            if state.pending.is_some() {
                if !state.closed {
                    let deadline = Instant::now() + Duration::from_millis(TREE_PERSIST_COALESCE_MS);
                    while !state.closed {
                        let now = Instant::now();
                        if now >= deadline {
                            break;
                        }
                        state = self.ready.wait_timeout(state, deadline - now).expect("tree queue lock").0;
                    }
                }
                return state.pending.take();
            }
            if state.closed {
                return None;
            }
            state = self.ready.wait(state).expect("tree queue lock");
        }
    }

    fn close(&self) {
        let mut state = self.state.lock().expect("tree queue lock");
        state.closed = true;
        self.ready.notify_all();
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

struct RootView<'a, S> {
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

pub struct Combiner<S> {
    pub stats: Arc<LaneStats>,
    repo: Arc<Repo<S>>,
    lanes: Mutex<BTreeMap<String, LaneHandle>>,
    writers: Mutex<Option<Arc<Writers>>>,
    live_trees: Arc<LiveTrees>,
    config: CombinerConfig,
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
            live_trees: Arc::new(LiveTrees::new()),
            config,
        }
    }

    fn prepare_with_roots(&self, ref_name: &str, changeset: &Hash) -> Prepare {
        let view = Repo::sharing_cache(
            RootView {
                inner: &self.repo.store,
                live_trees: &self.live_trees,
            },
            self.repo.config.clone(),
            Arc::clone(&self.repo.tree_cache),
        );
        view.land_prepare(ref_name, changeset)
    }

    pub fn read_file_cached(&self, changeset: &Hash, path: &nanoversion_core::Path) -> Result<Option<Vec<u8>>, Refusal> {
        let view = Repo::sharing_cache(
            RootView {
                inner: &self.repo.store,
                live_trees: &self.live_trees,
            },
            self.repo.config.clone(),
            Arc::clone(&self.repo.tree_cache),
        );
        view.read_file(changeset, path)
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
        let config = self.repo.config.clone();
        let defer_trees = self.config.writers_count > 0 && self.repo.config.land_tree_cache_entries_max > 0;
        let lane_repo = Repo::sharing_cache(
            WriteBehind::new(Arc::clone(&self.repo), writers.as_deref()).with_deferred_trees(Arc::clone(&self.live_trees)),
            config.clone(),
            Arc::clone(&self.repo.tree_cache),
        );
        let tree_queue = if defer_trees {
            let queue = Arc::new(TreeQueue::default());
            let bg_queue = Arc::clone(&queue);
            let bg_writers = Writers::start(&self.repo, 1, self.config.writer_queue_puts_max)
                .map_err(|what| Refusal::Store(StoreError::Unavailable { what }))?;
            let bg_repo = Repo::sharing_cache(
                WriteBehind::new(Arc::clone(&self.repo), Some(&bg_writers)),
                config,
                Arc::clone(&self.repo.tree_cache),
            );
            let bg_live = Arc::clone(&self.live_trees);
            spawn(format!("trees {ref_name}"), move || {
                let _keep = bg_writers;
                run_trees(&bg_repo, &bg_queue, &bg_live);
            })?;
            Some(queue)
        } else {
            None
        };
        let name = ref_name.to_string();
        let stats = Arc::clone(&self.stats);
        let lane_snapshot = Arc::clone(&snapshot);
        let deferred = tree_queue.map(|queue| DeferredTrees {
            live_trees: Arc::clone(&self.live_trees),
            queue,
        });
        spawn(format!("land {ref_name}"), move || {
            run_lane(&lane_repo, &name, &receiver, &stats, &lane_snapshot, deferred)
        })?;
        let handle = LaneHandle { sender, snapshot };
        lanes.insert(ref_name.to_string(), handle.clone());
        Ok(handle)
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

fn spawn(name: String, body: impl FnOnce() + Send + 'static) -> Result<(), Refusal> {
    std::thread::Builder::new().name(name).spawn(body).map(|_| ()).map_err(|error| {
        Refusal::Store(StoreError::Unavailable {
            what: format!("spawn land lane: {error}"),
        })
    })
}

fn run_trees<S: ObjectStore + RefStore>(repo: &Repo<WriteBehind<S>>, queue: &TreeQueue, live_trees: &LiveTrees) {
    let mut persisted: Option<(Hash, Hash)> = None;
    while let Some(job) = queue.take() {
        let base_root = match persisted {
            Some((top, root)) if top == job.head => Some(root),
            _ => None,
        };
        if let Ok(root) = repo.persist_trees(&job, base_root)
            && repo.store.drain().is_ok()
        {
            persisted = Some((job.top, root));
            live_trees.rotate();
        }
    }
}

struct DeferredTrees {
    live_trees: Arc<LiveTrees>,
    queue: Arc<TreeQueue>,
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
        log.set_defer_trees(true, Arc::clone(&deferred.live_trees));
    }
    let mut waiting: Vec<((Landed, Staged), Prepared)> = Vec::new();
    loop {
        if waiting.is_empty() {
            match receiver.recv() {
                Ok(job) => waiting.push(((job.reply, job.staged), job.prepared)),
                Err(_) => {
                    if let Some(deferred) = &deferred {
                        deferred.queue.close();
                    }
                    return;
                }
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
            deferred.queue.push(job);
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
