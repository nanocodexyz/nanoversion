use nanoversion_http::{Handler, Reply, Request, Response};
use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

pub const WORKER_SHARDS_MAX: u64 = 16;
pub const WORKER_QUEUE_REQUESTS_MIN: u64 = 65_536;
pub const WORKER_SHARD_QUEUE_MIN: u64 = 4096;
const SHARD_INITIAL_CAPACITY: usize = 256;

thread_local! {
    static SHARD_CURSOR: Cell<usize> = const { Cell::new(usize::MAX) };
}

struct ShardState {
    queue: VecDeque<(Request, Reply)>,
    closed: bool,
}

struct Shard {
    state: Mutex<ShardState>,
    wake: Condvar,
    queue_max: usize,
}

pub struct WorkerPool {
    shards: Vec<Arc<Shard>>,
    threads: Vec<JoinHandle<()>>,
    seed: AtomicUsize,
    queue_requests_max: u64,
}

impl WorkerPool {
    pub fn new<H: Handler>(handler: Arc<H>, workers_count: u64, queue_requests_max: u64) -> Result<WorkerPool, String> {
        assert!(workers_count > 0);
        assert!(queue_requests_max > 0);
        let shards_count = workers_count.min(WORKER_SHARDS_MAX) as usize;
        let total_max = queue_requests_max.max(WORKER_QUEUE_REQUESTS_MIN);
        let per_shard_max = total_max.div_ceil(shards_count as u64).max(WORKER_SHARD_QUEUE_MIN) as usize;
        let effective_queue_max = per_shard_max as u64 * shards_count as u64;
        let mut shards = Vec::with_capacity(shards_count);
        let mut threads = Vec::with_capacity(workers_count as usize);
        for shard_index in 0..shards_count {
            let shard = Arc::new(Shard {
                state: Mutex::new(ShardState {
                    queue: VecDeque::with_capacity(per_shard_max.min(SHARD_INITIAL_CAPACITY)),
                    closed: false,
                }),
                wake: Condvar::new(),
                queue_max: per_shard_max,
            });
            let base = workers_count / shards_count as u64;
            let extra = u64::from((shard_index as u64) < (workers_count % shards_count as u64));
            let shard_workers = base + extra;
            for worker_index in 0..shard_workers {
                let shard = Arc::clone(&shard);
                let handler = Arc::clone(&handler);
                let thread = std::thread::Builder::new()
                    .name(format!("nv-worker-{shard_index}-{worker_index}"))
                    .spawn(move || run_worker(&shard, handler.as_ref()))
                    .map_err(|error| format!("spawn worker {shard_index}-{worker_index}: {error}"))?;
                threads.push(thread);
            }
            shards.push(shard);
        }
        Ok(WorkerPool {
            shards,
            threads,
            seed: AtomicUsize::new(0),
            queue_requests_max: effective_queue_max,
        })
    }

    pub fn try_submit(&self, request: Request, reply: Reply) -> Result<(), (Request, Reply)> {
        let count = self.shards.len();
        let start = SHARD_CURSOR.with(|cursor| {
            let mut value = cursor.get();
            if value == usize::MAX {
                value = self.seed.fetch_add(1, Ordering::Relaxed);
            }
            cursor.set(value.wrapping_add(1));
            value % count
        });
        let mut pending = Some((request, reply));
        for offset in 0..count {
            let shard = &self.shards[(start + offset) % count];
            let mut state = shard.state.lock().expect("worker shard lock");
            if state.queue.len() < shard.queue_max {
                state.queue.push_back(pending.take().expect("pending request"));
                drop(state);
                shard.wake.notify_one();
                return Ok(());
            }
        }
        Err(pending.expect("pending request"))
    }

    pub fn queue_requests_max(&self) -> u64 {
        self.queue_requests_max
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        for shard in &self.shards {
            let mut state = shard.state.lock().expect("worker shard lock");
            state.closed = true;
            let abandoned = std::mem::take(&mut state.queue);
            drop(state);
            drop(abandoned);
            shard.wake.notify_all();
        }
        for thread in std::mem::take(&mut self.threads) {
            let _ = thread.join();
        }
    }
}

fn run_worker<H: Handler>(shard: &Shard, handler: &H) {
    loop {
        let mut state = shard.state.lock().expect("worker shard lock");
        let item = loop {
            if let Some(item) = state.queue.pop_front() {
                break item;
            }
            if state.closed {
                return;
            }
            state = shard.wake.wait(state).expect("worker shard wait");
        };
        drop(state);
        handler.handle_async(item.0, item.1);
    }
}

pub struct Pooled<H> {
    inner: Arc<H>,
    pool: WorkerPool,
}

impl<H: Handler> Pooled<H> {
    pub fn new(handler: H, workers_count: u64, queue_requests_max: u64) -> Result<Pooled<H>, String> {
        let inner = Arc::new(handler);
        let pool = WorkerPool::new(Arc::clone(&inner), workers_count, queue_requests_max)?;
        Ok(Pooled { inner, pool })
    }
}

impl<H: Handler> Handler for Pooled<H> {
    fn admit(&self, request: &Request) -> Option<Response> {
        self.inner.admit(request)
    }

    fn handle(&self, request: Request) -> Response {
        self.inner.handle(request)
    }

    fn handle_async(&self, request: Request, reply: Reply) {
        if request.method == "GET" && request.path() == "/v1/health" {
            return self.inner.handle_async(request, reply);
        }
        if let Err((_, reply)) = self.pool.try_submit(request, reply) {
            reply.send(Response::text(
                503,
                &format!("full worker_queue_requests_max {}", self.pool.queue_requests_max()),
            ));
        }
    }
}
