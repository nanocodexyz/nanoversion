use nanoversion_core::combine::LiveTrees;
use nanoversion_core::derived::DERIVED_ROOT_TREE;
use nanoversion_core::store::{KeyHashed, enter_put_batch, has_put_staged};
use nanoversion_core::{Canary, Hash, Namespace, ObjectStore, RefStore, Repo, StoreError};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::JoinHandle;

const WRITER_STACK_BYTES: usize = 256 << 10;
const CHUNK_ITEMS_MAX: usize = 192;
const BUFFER_FLUSH_THRESHOLD: usize = 256;
const INLINE_PUTS_MAX: usize = 64;

type ObjectMap = HashMap<(Namespace, Hash), Arc<[u8]>, KeyHashed>;
type StagedItem = (Namespace, Hash, Arc<[u8]>, Option<Hash>);

pub struct Writers {
    queue: Queue,
    threads: Vec<JoinHandle<()>>,
}

struct WorkQueue {
    items: Mutex<WorkState>,
    ready: Condvar,
    space: Condvar,
    max: usize,
}

struct WorkState {
    chunks: VecDeque<WorkChunk>,
    queued_items: usize,
    closed: bool,
}

struct WorkChunk {
    items: Vec<StagedItem>,
    batch: Arc<Batch>,
}

#[derive(Clone)]
enum Queue {
    Threads(Arc<WorkQueue>),
    Held(Arc<Mutex<VecDeque<Put>>>),
}

struct Put {
    namespace: Namespace,
    key: Hash,
    bytes: Arc<[u8]>,
    batch: Arc<Batch>,
}

#[derive(Default)]
struct Batch {
    inflight: AtomicU64,
    failed: AtomicBool,
    error: Mutex<Option<StoreError>>,
    drained_lock: Mutex<()>,
    drained: Condvar,
    objects: RwLock<ObjectMap>,
}

impl Batch {
    fn stage_many(&self, objects: &[StagedItem]) {
        self.inflight.fetch_add(objects.len() as u64, Ordering::AcqRel);
        let mut map = self.objects.write().expect("write-behind objects lock");
        map.reserve(objects.len());
        for (namespace, key, bytes, _) in objects {
            map.insert((*namespace, *key), Arc::clone(bytes));
        }
    }

    fn finish_many(&self, count: u64, result: Result<(), StoreError>) {
        if let Err(error) = result {
            let mut slot = self.error.lock().expect("write-behind error lock");
            if slot.is_none() {
                *slot = Some(error);
            }
            self.failed.store(true, Ordering::Release);
        }
        if self.inflight.fetch_sub(count, Ordering::AcqRel) == count {
            let _guard = self.drained_lock.lock().expect("write-behind drain lock");
            self.drained.notify_all();
        }
    }

    fn get(&self, namespace: Namespace, key: &Hash) -> Option<Vec<u8>> {
        if self.inflight.load(Ordering::Acquire) == 0 {
            return None;
        }
        self.objects
            .read()
            .expect("write-behind objects lock")
            .get(&(namespace, *key))
            .map(|bytes| bytes.to_vec())
    }

    fn drain(&self) -> Result<(), StoreError> {
        if self.inflight.load(Ordering::Acquire) > 0 {
            let mut guard = self.drained_lock.lock().expect("write-behind drain lock");
            while self.inflight.load(Ordering::Acquire) > 0 {
                guard = self.drained.wait(guard).expect("write-behind drain lock");
            }
        }
        self.objects.write().expect("write-behind objects lock").clear();
        let error = if self.failed.swap(false, Ordering::AcqRel) {
            self.error.lock().expect("write-behind error lock").take()
        } else {
            None
        };
        match error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

impl WorkQueue {
    fn push_chunks(&self, batch: &Arc<Batch>, items: Vec<StagedItem>) {
        if items.is_empty() {
            return;
        }
        let target_chunks = if items.len() <= 128 {
            1
        } else {
            items.len().div_ceil(CHUNK_ITEMS_MAX).clamp(2, 12)
        };
        let chunks: Vec<WorkChunk> = if target_chunks == 1 {
            vec![WorkChunk {
                items,
                batch: Arc::clone(batch),
            }]
        } else {
            let mut buckets: Vec<Vec<StagedItem>> = (0..target_chunks)
                .map(|_| Vec::with_capacity(items.len() / target_chunks + 16))
                .collect();
            for item in items {
                let bucket = (usize::from(item.1.0[0]) * target_chunks) >> 8;
                buckets[bucket].push(item);
            }
            buckets
                .into_iter()
                .filter(|bucket| !bucket.is_empty())
                .map(|bucket| WorkChunk {
                    items: bucket,
                    batch: Arc::clone(batch),
                })
                .collect()
        };
        let mut state = self.items.lock().expect("land writer queue lock");
        while state.queued_items >= self.max && !state.closed {
            state = self.space.wait(state).expect("land writer queue lock");
        }
        if state.closed {
            return;
        }
        let wake = chunks.len();
        for chunk in chunks {
            state.queued_items += chunk.items.len();
            state.chunks.push_back(chunk);
        }
        if wake == 1 {
            self.ready.notify_one();
        } else {
            for _ in 0..wake {
                self.ready.notify_one();
            }
        }
    }

    fn pop(&self) -> Option<WorkChunk> {
        let mut state = self.items.lock().expect("land writer queue lock");
        loop {
            if let Some(chunk) = state.chunks.pop_front() {
                let was_full = state.queued_items >= self.max;
                state.queued_items -= chunk.items.len();
                if was_full && state.queued_items < self.max {
                    self.space.notify_all();
                }
                return Some(chunk);
            }
            if state.closed {
                return None;
            }
            state = self.ready.wait(state).expect("land writer queue lock");
        }
    }

    fn close(&self) {
        let mut state = self.items.lock().expect("land writer queue lock");
        state.closed = true;
        self.ready.notify_all();
        self.space.notify_all();
    }
}

impl Writers {
    pub fn start<S: ObjectStore + RefStore + 'static>(repo: &Arc<Repo<S>>, count: u64, queue_max: u64) -> Result<Writers, String> {
        assert!(count > 0 && queue_max > 0);
        let queue = Arc::new(WorkQueue {
            items: Mutex::new(WorkState {
                chunks: VecDeque::with_capacity(256),
                queued_items: 0,
                closed: false,
            }),
            ready: Condvar::new(),
            space: Condvar::new(),
            max: queue_max as usize,
        });
        let mut threads = Vec::with_capacity(count as usize);
        for index in 0..count {
            let repo = Arc::clone(repo);
            let queue = Arc::clone(&queue);
            let thread = std::thread::Builder::new()
                .name(format!("land writer {index}"))
                .stack_size(WRITER_STACK_BYTES)
                .spawn(move || write_loop(&repo.store, &queue))
                .map_err(|error| format!("spawn land writer: {error}"))?;
            threads.push(thread);
        }
        Ok(Writers {
            queue: Queue::Threads(queue),
            threads,
        })
    }

    pub fn held() -> Writers {
        Writers {
            queue: Queue::Held(Arc::new(Mutex::new(VecDeque::new()))),
            threads: Vec::new(),
        }
    }

    pub fn held_count(&self) -> usize {
        match &self.queue {
            Queue::Threads(_) => 0,
            Queue::Held(held) => held.lock().expect("held puts lock").len(),
        }
    }

    pub fn run_one<S: ObjectStore>(&self, store: &S) -> bool {
        let put = match &self.queue {
            Queue::Threads(_) => return false,
            Queue::Held(held) => held.lock().expect("held puts lock").pop_front(),
        };
        let Some(put) = put else {
            return false;
        };
        run_put(store, put);
        true
    }

    pub fn run_all<S: ObjectStore>(&self, store: &S) {
        while self.run_one(store) {}
    }
}

impl Drop for Writers {
    fn drop(&mut self) {
        if let Queue::Threads(queue) = &self.queue {
            queue.close();
        }
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}

fn write_loop<S: ObjectStore>(store: &S, queue: &WorkQueue) {
    while let Some(chunk) = queue.pop() {
        run_chunk(store, chunk);
    }
}

fn run_chunk<S: ObjectStore>(store: &S, chunk: WorkChunk) {
    let count = chunk.items.len() as u64;
    if count == 0 {
        return;
    }
    if chunk.batch.failed.load(Ordering::Acquire) {
        let error = chunk.batch.error.lock().expect("write-behind error lock").clone();
        if let Some(error) = error {
            chunk.batch.finish_many(count, Err(error));
            return;
        }
    }
    let last_index = chunk.items.len() - 1;
    let mut result = Ok(());
    if last_index > 0 {
        let guard = enter_put_batch();
        for item in &chunk.items[..last_index] {
            if let Err(error) = write_item(store, item) {
                result = Err(error);
                break;
            }
        }
        drop(guard);
    }
    if result.is_ok() {
        result = write_item(store, &chunk.items[last_index]);
    }
    if result.is_ok() && has_put_staged() {
        result = store.put_many(&[]);
    }
    chunk.batch.finish_many(count, result);
}

fn write_item<S: ObjectStore>(store: &S, (namespace, key, bytes, base): &StagedItem) -> Result<(), StoreError> {
    match base {
        Some(base) => store.put_delta(*namespace, key, bytes, base),
        None => store.put(*namespace, key, bytes),
    }
}

fn run_put<S: ObjectStore>(store: &S, put: Put) {
    let result = if put.batch.failed.load(Ordering::Acquire) {
        let error = put.batch.error.lock().expect("write-behind error lock").clone();
        match error {
            Some(error) => Err(error),
            None => store.put(put.namespace, &put.key, &put.bytes),
        }
    } else {
        store.put(put.namespace, &put.key, &put.bytes)
    };
    put.batch.finish_many(1, result);
}

pub struct WriteBehind<S> {
    repo: Arc<Repo<S>>,
    queue: Option<Queue>,
    batch: Arc<Batch>,
    buffered: Mutex<Vec<StagedItem>>,
    live_trees: Option<Arc<LiveTrees>>,
}

impl<S> WriteBehind<S> {
    pub fn new(repo: Arc<Repo<S>>, writers: Option<&Writers>) -> WriteBehind<S> {
        WriteBehind {
            repo,
            queue: writers.map(|writers| writers.queue.clone()),
            batch: Arc::new(Batch::default()),
            buffered: Mutex::new(Vec::with_capacity(BUFFER_FLUSH_THRESHOLD)),
            live_trees: None,
        }
    }

    pub fn with_deferred_trees(mut self, live_trees: Arc<LiveTrees>) -> WriteBehind<S> {
        self.live_trees = Some(live_trees);
        self
    }

    fn flush_buffer(&self) {
        let Some(Queue::Threads(queue)) = &self.queue else {
            return;
        };
        let pending = {
            let mut buffered = self.buffered.lock().expect("write-behind buffer lock");
            if buffered.is_empty() {
                return;
            }
            self.batch.stage_many(&buffered);
            std::mem::take(&mut *buffered)
        };
        queue.push_chunks(&self.batch, pending);
    }

    fn buffer(&self, item: StagedItem) {
        let should_flush = {
            let mut buffered = self.buffered.lock().expect("write-behind buffer lock");
            buffered.push(item);
            buffered.len() >= BUFFER_FLUSH_THRESHOLD
        };
        if should_flush {
            self.flush_buffer();
        }
    }

    pub fn drain(&self) -> Result<(), StoreError> {
        self.flush_buffer();
        match &self.queue {
            Some(Queue::Threads(_)) => self.batch.drain(),
            Some(Queue::Held(held)) => {
                assert!(
                    held.lock().expect("held puts lock").is_empty(),
                    "held puts must be run before drain"
                );
                self.batch.drain()
            }
            None => Ok(()),
        }
    }

    fn drain_before_publish(&self) -> Result<(), StoreError> {
        if self.repo.config.canary == Canary::WriteBehindSkipsDrain {
            return Ok(());
        }
        if let Some(Queue::Held(held)) = &self.queue
            && !held.lock().expect("held puts lock").is_empty()
        {
            return Err(StoreError::Unavailable {
                what: "write-behind queue has held puts".to_string(),
            });
        }
        self.drain()
    }
}

impl<S: ObjectStore + RefStore> ObjectStore for WriteBehind<S> {
    fn put(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) -> Result<(), StoreError> {
        if matches!(namespace, Namespace::Derived(DERIVED_ROOT_TREE)) {
            self.drain_before_publish()?;
            return self.repo.store.put(namespace, key, bytes);
        }
        match &self.queue {
            None => self.repo.store.put(namespace, key, bytes),
            Some(Queue::Threads(_)) => {
                self.buffer((namespace, *key, Arc::from(bytes), None));
                Ok(())
            }
            Some(Queue::Held(held)) => {
                let item = [(namespace, *key, Arc::from(bytes), None)];
                self.batch.stage_many(&item);
                let (namespace, key, bytes, _) = item.into_iter().next().expect("one item");
                held.lock().expect("held puts lock").push_back(Put {
                    namespace,
                    key,
                    bytes,
                    batch: Arc::clone(&self.batch),
                });
                Ok(())
            }
        }
    }

    fn put_many(&self, objects: &[(Namespace, Hash, &[u8])]) -> Result<(), StoreError> {
        if objects.is_empty() {
            return Ok(());
        }
        if objects
            .iter()
            .any(|(namespace, _, _)| matches!(namespace, Namespace::Derived(DERIVED_ROOT_TREE)))
        {
            let (roots, others): (Vec<_>, Vec<_>) = objects
                .iter()
                .copied()
                .partition(|(namespace, _, _)| matches!(namespace, Namespace::Derived(DERIVED_ROOT_TREE)));
            self.put_many(&others)?;
            self.drain_before_publish()?;
            return self.repo.store.put_many(&roots);
        }
        match &self.queue {
            None => self.repo.store.put_many(objects),
            Some(Queue::Threads(_)) => {
                let should_flush = {
                    let mut buffered = self.buffered.lock().expect("write-behind buffer lock");
                    buffered.extend(
                        objects
                            .iter()
                            .map(|(namespace, key, bytes)| (*namespace, *key, Arc::from(*bytes), None)),
                    );
                    buffered.len() >= BUFFER_FLUSH_THRESHOLD
                };
                if should_flush {
                    self.flush_buffer();
                }
                Ok(())
            }
            Some(Queue::Held(held)) => {
                let staged: Vec<StagedItem> = objects
                    .iter()
                    .map(|(namespace, key, bytes)| (*namespace, *key, Arc::from(*bytes), None))
                    .collect();
                self.batch.stage_many(&staged);
                let mut guard = held.lock().expect("held puts lock");
                for (namespace, key, bytes, _) in staged {
                    guard.push_back(Put {
                        namespace,
                        key,
                        bytes,
                        batch: Arc::clone(&self.batch),
                    });
                }
                Ok(())
            }
        }
    }

    fn get(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        if namespace == Namespace::Derived(DERIVED_ROOT_TREE)
            && let Some(live_trees) = &self.live_trees
            && let Some(root) = live_trees.get_root(key)
        {
            return Ok(Some(root.0.to_vec()));
        }
        if namespace == Namespace::Tree
            && let Some(live_trees) = &self.live_trees
            && let Some(bytes) = live_trees.get(key)
        {
            return Ok(Some(bytes));
        }
        {
            let buffered = self.buffered.lock().expect("write-behind buffer lock");
            for (ns, k, bytes, _) in buffered.iter().rev() {
                if *ns == namespace && k == key {
                    return Ok(Some(bytes.to_vec()));
                }
            }
        }
        if let Some(bytes) = self.batch.get(namespace, key) {
            return Ok(Some(bytes));
        }
        self.repo.store.get(namespace, key)
    }

    fn put_delta(&self, namespace: Namespace, key: &Hash, bytes: &[u8], base: &Hash) -> Result<(), StoreError> {
        match &self.queue {
            Some(Queue::Threads(_)) if !matches!(namespace, Namespace::Derived(DERIVED_ROOT_TREE)) => {
                self.buffer((namespace, *key, Arc::from(bytes), Some(*base)));
                Ok(())
            }
            Some(_) => self.put(namespace, key, bytes),
            None => self.repo.store.put_delta(namespace, key, bytes, base),
        }
    }

    fn get_frame(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        self.repo.store.get_frame(namespace, key)
    }
}

impl<S: ObjectStore + RefStore> RefStore for WriteBehind<S> {
    fn get_ref(&self, name: &str) -> Result<Option<Hash>, StoreError> {
        self.repo.store.get_ref(name)
    }

    fn compare_and_swap(&self, name: &str, expected: Option<Hash>, new: Hash) -> Result<bool, StoreError> {
        if !matches!(self.queue, Some(Queue::Threads(_))) || self.repo.config.canary == Canary::WriteBehindSkipsDrain {
            self.drain_before_publish()?;
            return self.repo.store.compare_and_swap(name, expected, new);
        }
        let inline: Vec<StagedItem> = {
            let buffered = self.buffered.lock().expect("write-behind buffer lock");
            match buffered.len() <= INLINE_PUTS_MAX {
                true => buffered.clone(),
                false => Vec::new(),
            }
        };
        if inline.is_empty() {
            self.drain()?;
            return self.repo.store.compare_and_swap(name, expected, new);
        }
        self.batch.drain()?;
        let swapped = {
            let _batch = enter_put_batch();
            for item in &inline {
                write_item(&self.repo.store, item)?;
            }
            self.repo.store.compare_and_swap(name, expected, new)?
        };
        let mut buffered = self.buffered.lock().expect("write-behind buffer lock");
        let written = buffered.len() >= inline.len()
            && buffered
                .iter()
                .zip(&inline)
                .all(|(left, right)| left.0 == right.0 && left.1 == right.1);
        if written {
            buffered.drain(..inline.len());
        }
        Ok(swapped)
    }

    fn list_refs(&self, prefix: &str) -> Result<Vec<(String, Hash)>, StoreError> {
        self.repo.store.list_refs(prefix)
    }
}
