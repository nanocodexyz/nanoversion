use crate::keyhash::HashKeyed;
use nanoversion_core::{Hash, Namespace, StoreError};
use nanoversion_protocol::{ObjectSource, RemoteRepo, wire_header};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

type Key = (Namespace, Hash);
type Fetched = Result<Option<Vec<u8>>, StoreError>;

#[derive(Default)]
pub struct Counters {
    pub hits: AtomicU64,
    pub misses: AtomicU64,
    pub coalesced: AtomicU64,
    pub served_objects: AtomicU64,
    pub served_bytes: AtomicU64,
    pub upstream_objects: AtomicU64,
    pub upstream_bytes: AtomicU64,
}

impl Counters {
    pub fn add(counter: &AtomicU64, value: u64) {
        counter.fetch_add(value, Ordering::Relaxed);
    }
    pub fn lines(&self) -> String {
        let read = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        format!(
            "hits {}\nmisses {}\ncoalesced {}\nserved_objects {}\nserved_bytes {}\nupstream_objects {}\nupstream_bytes {}\n",
            read(&self.hits),
            read(&self.misses),
            read(&self.coalesced),
            read(&self.served_objects),
            read(&self.served_bytes),
            read(&self.upstream_objects),
            read(&self.upstream_bytes)
        )
    }
}

pub struct Usage {
    pub objects: u64,
    pub bytes: u64,
    pub bytes_max: u64,
    pub evictions: u64,
}

pub trait Cache: Send + Sync {
    fn lookup(&self, namespace: Namespace, key: &Hash) -> Option<Vec<u8>>;
    fn insert(&self, namespace: Namespace, key: &Hash, bytes: &[u8]);
    fn usage(&self) -> Usage;

    /// One answer per key, in order. Caches that guard their state with one lock override this to take it once per
    /// batch instead of once per object.
    fn lookup_many(&self, keys: &[Key]) -> Vec<Option<Vec<u8>>> {
        keys.iter().map(|(namespace, key)| self.lookup(*namespace, key)).collect()
    }

    /// Same effect as inserting each item in order.
    fn insert_many(&self, items: &[(Key, &[u8])]) {
        for ((namespace, key), bytes) in items {
            self.insert(*namespace, key, bytes);
        }
    }
}

struct Lru<V> {
    entries: HashMap<Key, (u64, u64, V), HashKeyed>,
    order: BTreeMap<u64, Key>,
    tick: u64,
    bytes: u64,
    bytes_max: u64,
    evictions: u64,
}

impl<V: Clone> Lru<V> {
    fn new(bytes_max: u64) -> Self {
        Lru {
            entries: HashMap::default(),
            order: BTreeMap::new(),
            tick: 0,
            bytes: 0,
            bytes_max,
            evictions: 0,
        }
    }

    fn touch(&mut self, key: &Key) -> Option<V> {
        self.tick += 1;
        let tick = self.tick;
        let (_, last, value) = self.entries.get_mut(key)?;
        self.order.remove(last);
        *last = tick;
        self.order.insert(tick, *key);
        Some(value.clone())
    }

    fn admit(&mut self, key: Key, bytes: u64, value: V) -> Vec<Key> {
        let mut evicted = Vec::new();
        if bytes > self.bytes_max || self.entries.contains_key(&key) {
            return evicted;
        }
        while self.bytes + bytes > self.bytes_max {
            let (_, oldest) = self.order.pop_first().expect("bytes in use means an entry to evict");
            let (oldest_bytes, _, _) = self.entries.remove(&oldest).expect("order and entries agree");
            self.bytes -= oldest_bytes;
            self.evictions += 1;
            evicted.push(oldest);
        }
        self.tick += 1;
        self.order.insert(self.tick, key);
        self.entries.insert(key, (bytes, self.tick, value));
        self.bytes += bytes;
        assert!(self.bytes <= self.bytes_max);
        assert_eq!(self.order.len(), self.entries.len());
        evicted
    }

    fn usage(&self) -> Usage {
        Usage {
            objects: self.entries.len() as u64,
            bytes: self.bytes,
            bytes_max: self.bytes_max,
            evictions: self.evictions,
        }
    }
}

pub struct MemoryCache {
    lru: Mutex<Lru<Arc<[u8]>>>,
}

impl MemoryCache {
    pub fn new(bytes_max: u64) -> Self {
        MemoryCache {
            lru: Mutex::new(Lru::new(bytes_max)),
        }
    }
}

impl Cache for MemoryCache {
    fn lookup(&self, namespace: Namespace, key: &Hash) -> Option<Vec<u8>> {
        let bytes = self.lru.lock().expect("cache lock").touch(&(namespace, *key))?;
        Some(bytes.to_vec())
    }
    fn insert(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) {
        let _ = self
            .lru
            .lock()
            .expect("cache lock")
            .admit((namespace, *key), bytes.len() as u64, Arc::from(bytes));
    }
    fn usage(&self) -> Usage {
        self.lru.lock().expect("cache lock").usage()
    }

    fn lookup_many(&self, keys: &[Key]) -> Vec<Option<Vec<u8>>> {
        // Touch every entry under one lock hold, then copy the bytes out with the lock released.
        let held: Vec<Option<Arc<[u8]>>> = {
            let mut lru = self.lru.lock().expect("cache lock");
            keys.iter().map(|key| lru.touch(key)).collect()
        };
        held.into_iter().map(|bytes| bytes.map(|bytes| bytes.to_vec())).collect()
    }

    fn insert_many(&self, items: &[(Key, &[u8])]) {
        // Copy into shared buffers before taking the lock so it is held only for the index updates.
        let copies: Vec<(Key, Arc<[u8]>)> = items.iter().map(|(key, bytes)| (*key, Arc::from(*bytes))).collect();
        let mut lru = self.lru.lock().expect("cache lock");
        for (key, bytes) in copies {
            let _ = lru.admit(key, bytes.len() as u64, bytes);
        }
    }
}

struct Flight {
    done: Mutex<Option<Fetched>>,
    ready: Condvar,
}

impl Flight {
    fn wait(&self) -> Fetched {
        let mut done = self.done.lock().expect("flight lock");
        while done.is_none() {
            done = self.ready.wait(done).expect("flight lock");
        }
        done.clone().expect("flight finished")
    }
}

pub struct Tier<C> {
    pub cache: C,
    pub upstream: RemoteRepo,
    pub counters: Counters,
    pub verify: bool,
    flights: Mutex<HashMap<Key, Arc<Flight>, HashKeyed>>,
}

impl<C: Cache> Tier<C> {
    pub fn new(cache: C, upstream: RemoteRepo, verify: bool) -> Self {
        Tier {
            cache,
            upstream,
            counters: Counters::default(),
            verify,
            flights: Mutex::new(HashMap::default()),
        }
    }

    fn checked(&self, key: Key, frame: &[u8]) -> Result<(), StoreError> {
        wire_header(key.0, &key.1, frame)?;
        if self.verify {
            self.upstream.unframer().decode(&self.upstream, key.0, &key.1, frame)?;
        }
        Ok(())
    }

    pub fn stats(&self) -> String {
        let usage = self.cache.usage();
        format!(
            "{}cached_objects {}\ncached_bytes {}\nbytes_max {}\nevictions {}\n",
            self.counters.lines(),
            usage.objects,
            usage.bytes,
            usage.bytes_max,
            usage.evictions
        )
    }

    /// Claim every key under one hold of the flights lock. A key already in flight (including one claimed earlier in
    /// this same batch) joins that flight instead of leading it.
    fn claim_many(&self, keys: &[Key]) -> Vec<(Arc<Flight>, bool)> {
        let mut flights = self.flights.lock().expect("flights lock");
        keys.iter()
            .map(|key| {
                if let Some(flight) = flights.get(key) {
                    return (Arc::clone(flight), false);
                }
                let flight = Arc::new(Flight {
                    done: Mutex::new(None),
                    ready: Condvar::new(),
                });
                flights.insert(*key, Arc::clone(&flight));
                (flight, true)
            })
            .collect()
    }

    /// Take the keys out of the flights table in one lock hold. Nobody can join a removed flight, so afterwards a
    /// flight whose Arc is shared has waiters and an unshared one has none.
    fn release(&self, keys: &[Key]) {
        let mut flights = self.flights.lock().expect("flights lock");
        for key in keys {
            flights.remove(key);
        }
    }

    fn served(&self, found: &[Option<Vec<u8>>]) {
        let objects = found.iter().flatten().count() as u64;
        let bytes: u64 = found.iter().flatten().map(|bytes| bytes.len() as u64).sum();
        Counters::add(&self.counters.served_objects, objects);
        Counters::add(&self.counters.served_bytes, bytes);
    }
}

impl<C: Cache> Tier<C> {
    fn fetch(
        &self,
        led: &[(usize, Arc<Flight>)],
        wants: &[(Namespace, Hash)],
        answers: &mut [Option<Option<Vec<u8>>>],
    ) -> Result<(), StoreError> {
        Counters::add(&self.counters.misses, led.len() as u64);
        let batch: Vec<Key> = led.iter().map(|(index, _)| wants[*index]).collect();
        let fetched = self.upstream.frames(&batch).and_then(|frames| {
            for (key, frame) in batch.iter().zip(&frames) {
                if let Some(frame) = frame {
                    self.checked(*key, frame)?;
                }
            }
            Ok(frames)
        });
        match fetched {
            Ok(frames) => {
                // Cache the whole batch first, then leave the flights table, so a caller that no longer finds a
                // flight finds the objects in the cache.
                let found: Vec<(Key, &[u8])> = batch
                    .iter()
                    .zip(&frames)
                    .filter_map(|(key, frame)| frame.as_deref().map(|frame| (*key, frame)))
                    .collect();
                Counters::add(&self.counters.upstream_objects, found.len() as u64);
                Counters::add(
                    &self.counters.upstream_bytes,
                    found.iter().map(|(_, frame)| frame.len() as u64).sum(),
                );
                self.cache.insert_many(&found);
                drop(found);
                self.release(&batch);
                for ((index, flight), frame) in led.iter().zip(frames) {
                    if Arc::strong_count(flight) > 1 {
                        *flight.done.lock().expect("flight lock") = Some(Ok(frame.clone()));
                        flight.ready.notify_all();
                    }
                    answers[*index] = Some(frame);
                }
                Ok(())
            }
            Err(error) => {
                self.release(&batch);
                for (_, flight) in led {
                    *flight.done.lock().expect("flight lock") = Some(Err(error.clone()));
                    flight.ready.notify_all();
                }
                Err(error)
            }
        }
    }
}

impl<C: Cache> ObjectSource for Tier<C> {
    fn get(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        let found = self.get_many(&[(namespace, *key)])?;
        Ok(found.into_iter().next().expect("one answer per want"))
    }

    fn get_many(&self, wants: &[(Namespace, Hash)]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        let frames = self.get_frames(wants)?;
        self.upstream.unframer().decode_many(&self.upstream, wants, frames)
    }

    fn get_frames(&self, wants: &[(Namespace, Hash)]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        let mut answers: Vec<Option<Option<Vec<u8>>>> = self.cache.lookup_many(wants).into_iter().map(|frame| frame.map(Some)).collect();
        let hits = answers.iter().filter(|answer| answer.is_some()).count();
        Counters::add(&self.counters.hits, hits as u64);
        if hits < wants.len() {
            let missing: Vec<usize> = (0..wants.len()).filter(|index| answers[*index].is_none()).collect();
            let keys: Vec<Key> = missing.iter().map(|index| wants[*index]).collect();
            let mut led = Vec::new();
            let mut waiting = Vec::new();
            for (index, (flight, leader)) in missing.into_iter().zip(self.claim_many(&keys)) {
                match leader {
                    true => led.push((index, flight)),
                    false => waiting.push((index, flight)),
                }
            }
            Counters::add(&self.counters.coalesced, waiting.len() as u64);
            if !led.is_empty() {
                self.fetch(&led, wants, &mut answers)?;
            }
            for (index, flight) in waiting {
                answers[index] = Some(flight.wait()?);
            }
        }
        let answers: Vec<Option<Vec<u8>>> = answers.into_iter().map(|answer| answer.expect("every want answered")).collect();
        self.served(&answers);
        Ok(answers)
    }
}
