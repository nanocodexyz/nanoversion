use nanoversion_core::derived::{DERIVED_HISTORY_TREE, DERIVED_ROOT_TREE};
use nanoversion_core::{Canary, Hash, Namespace, ObjectStore, RefStore, Repo, StoreError};
use std::collections::{HashMap, VecDeque};
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::sync::{Arc, Condvar, Mutex};

struct Put {
    namespace: Namespace,
    key: Hash,
    bytes: Arc<[u8]>,
    base: Option<Hash>,
    batch: Arc<Batch>,
}

#[derive(Default)]
struct Pending {
    count: u64,
    error: Option<StoreError>,
    objects: HashMap<(Namespace, Hash), Arc<[u8]>, nanoversion_core::store::KeyHashed>,
}

#[derive(Default)]
struct Batch {
    pending: Mutex<Pending>,
    drained: Condvar,
}

impl Batch {
    fn finish(&self, namespace: Namespace, key: &Hash, result: Result<(), StoreError>) {
        let mut pending = self.pending.lock().expect("write-behind lock");
        assert!(pending.count > 0);
        pending.count -= 1;
        pending.objects.remove(&(namespace, *key));
        if let Err(error) = result
            && pending.error.is_none()
        {
            pending.error = Some(error);
        }
        if pending.count == 0 {
            self.drained.notify_all();
        }
    }

    fn drain(&self) -> Result<(), StoreError> {
        let mut pending = self.pending.lock().expect("write-behind lock");
        while pending.count > 0 {
            pending = self.drained.wait(pending).expect("write-behind lock");
        }
        match pending.error.take() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

type Held = Arc<Mutex<VecDeque<Put>>>;

#[derive(Clone)]
enum Queue {
    Threads(SyncSender<Put>),
    Held(Held),
}

pub struct Writers {
    queue: Queue,
}

impl Writers {
    pub fn start<S: ObjectStore + RefStore + 'static>(repo: &Arc<Repo<S>>, threads: u64, queue_puts_max: u64) -> Result<Writers, String> {
        assert!(threads > 0 && queue_puts_max > 0);
        let (sender, receiver) = sync_channel::<Put>(queue_puts_max as usize);
        let receiver = Arc::new(Mutex::new(receiver));
        for index in 0..threads {
            let repo = Arc::clone(repo);
            let receiver = Arc::clone(&receiver);
            std::thread::Builder::new()
                .name(format!("land writer {index}"))
                .spawn(move || write_loop(&repo.store, &receiver))
                .map_err(|error| format!("spawn land writer: {error}"))?;
        }
        Ok(Writers {
            queue: Queue::Threads(sender),
        })
    }

    pub fn held() -> Writers {
        Writers {
            queue: Queue::Held(Arc::new(Mutex::new(VecDeque::new()))),
        }
    }

    pub fn held_count(&self) -> u64 {
        match &self.queue {
            Queue::Threads(_) => 0,
            Queue::Held(held) => held.lock().expect("held puts lock").len() as u64,
        }
    }

    pub fn run_held<S: ObjectStore>(&self, store: &S, count_max: u64) -> u64 {
        let Queue::Held(held) = &self.queue else {
            return 0;
        };
        run_held(held, store, count_max)
    }
}

fn run_put<S: ObjectStore>(store: &S, put: Put) {
    let failed = put.batch.pending.lock().expect("write-behind lock").error.clone();
    if let Some(error) = failed {
        return put.batch.finish(put.namespace, &put.key, Err(error));
    }
    let result = match &put.base {
        Some(base) => store.put_delta(put.namespace, &put.key, &put.bytes, base),
        None => store.put(put.namespace, &put.key, &put.bytes),
    };
    put.batch.finish(put.namespace, &put.key, result);
}

fn run_held<S: ObjectStore>(held: &Held, store: &S, count_max: u64) -> u64 {
    let mut ran: u64 = 0;
    while ran < count_max {
        let Some(put) = held.lock().expect("held puts lock").pop_front() else {
            break;
        };
        run_put(store, put);
        ran += 1;
    }
    ran
}

fn write_loop<S: ObjectStore>(store: &S, receiver: &Mutex<Receiver<Put>>) {
    loop {
        let put = match receiver.lock().expect("land writer queue lock").recv() {
            Ok(put) => put,
            Err(_) => return,
        };
        run_put(store, put);
    }
}

pub struct WriteBehind<S> {
    repo: Arc<Repo<S>>,
    queue: Option<Queue>,
    batch: Arc<Batch>,
}

impl<S: ObjectStore + RefStore> WriteBehind<S> {
    pub fn new(repo: Arc<Repo<S>>, writers: Option<&Writers>) -> WriteBehind<S> {
        WriteBehind {
            repo,
            queue: writers.map(|writers| writers.queue.clone()),
            batch: Arc::new(Batch::default()),
        }
    }

    pub fn drain(&self) -> Result<(), StoreError> {
        if let Some(Queue::Held(held)) = &self.queue {
            run_held(held, &self.repo.store, u64::MAX);
        }
        self.batch.drain()
    }

    fn drain_before_publish(&self) -> Result<(), StoreError> {
        match self.repo.config.canary {
            Canary::WriteBehindSkipsDrain => Ok(()),
            _ => self.drain(),
        }
    }

    fn behind(&self, namespace: Namespace, key: &Hash, bytes: &[u8], base: Option<&Hash>) -> Result<(), StoreError> {
        let Some(queue) = &self.queue else {
            return match base {
                Some(base) => self.repo.store.put_delta(namespace, key, bytes, base),
                None => self.repo.store.put(namespace, key, bytes),
            };
        };
        let pointer = matches!(namespace, Namespace::Derived(kind) if kind == DERIVED_ROOT_TREE || kind == DERIVED_HISTORY_TREE);
        if pointer {
            self.drain_before_publish()?;
            return self.repo.store.put(namespace, key, bytes);
        }
        let bytes: Arc<[u8]> = Arc::from(bytes);
        {
            let mut pending = self.batch.pending.lock().expect("write-behind lock");
            if pending.objects.contains_key(&(namespace, *key)) {
                return Ok(());
            }
            pending.count += 1;
            pending.objects.insert((namespace, *key), Arc::clone(&bytes));
        }
        let put = Put {
            namespace,
            key: *key,
            bytes,
            base: base.copied(),
            batch: Arc::clone(&self.batch),
        };
        match queue {
            Queue::Threads(sender) => {
                if sender.send(put).is_err() {
                    panic!("land writers exited");
                }
            }
            Queue::Held(held) => held.lock().expect("held puts lock").push_back(put),
        }
        Ok(())
    }
}

impl<S: ObjectStore + RefStore> ObjectStore for WriteBehind<S> {
    fn put(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) -> Result<(), StoreError> {
        self.behind(namespace, key, bytes, None)
    }

    fn put_delta(&self, namespace: Namespace, key: &Hash, bytes: &[u8], base: &Hash) -> Result<(), StoreError> {
        self.behind(namespace, key, bytes, Some(base))
    }

    fn get(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        if self.queue.is_some()
            && let Some(found) = self
                .batch
                .pending
                .lock()
                .expect("write-behind lock")
                .objects
                .get(&(namespace, *key))
        {
            return Ok(Some(found.to_vec()));
        }
        self.repo.store.get(namespace, key)
    }

    fn get_frame(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        self.drain()?;
        self.repo.store.get_frame(namespace, key)
    }
}

impl<S: ObjectStore + RefStore> RefStore for WriteBehind<S> {
    fn get_ref(&self, name: &str) -> Result<Option<Hash>, StoreError> {
        self.repo.store.get_ref(name)
    }

    fn compare_and_swap(&self, name: &str, expected: Option<Hash>, new: Hash) -> Result<bool, StoreError> {
        self.drain_before_publish()?;
        self.repo.store.compare_and_swap(name, expected, new)
    }

    fn list_refs(&self, prefix: &str) -> Result<Vec<(String, Hash)>, StoreError> {
        self.repo.store.list_refs(prefix)
    }
}
