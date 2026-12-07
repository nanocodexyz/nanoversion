use crate::compress::DELTA_LITERALS_MAX;
use crate::dictionary::{DICTIONARY_CONTENT_BYTES_MAX, Dictionary, DictionaryId, train};
use crate::frame::{Base, Encoding, Header, decode, encode, parse, raw};
use crate::hash::Hash;
use crate::repo::Canary;
use crate::store::{KeyHashed, Namespace, ObjectStore, RefStore, StoreError};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

pub const DERIVED_DICTIONARY: u8 = 200;
pub const DICTIONARY_REF: &str = "nv/dictionary";
pub const DICTIONARIES_MAX: usize = 64;
pub const DECODED_SHARDS_COUNT: usize = 16;
pub const DELTA_HOPS_MAX: u8 = u8::MAX;
const BLOB_HINTS_SHARD_BITS: u32 = 4;
const BLOB_HINTS_SHARDS_COUNT: usize = 1 << BLOB_HINTS_SHARD_BITS;
const BLOB_HINTS_BUCKETS_FIRST: usize = 16;
const BLOB_HINTS_BUCKETS_PER_SHARD_MAX: usize = match cfg!(target_arch = "wasm32") {
    true => 512,
    false => 8192,
};
const BLOB_HINT_WAYS_COUNT: usize = 4;
const HINT_BASE_STORE_READS: bool = !cfg!(target_arch = "wasm32");
const EMPTY_HINT: Hash = Hash([0; 32]);
const BLOB_HINT_BYTES_MIN: usize = 256;
const BLOB_ANCHOR_BYTES: usize = 64;
const BLOB_SANITY_BYTES: usize = 32;
const FLAG_BASE: u8 = 4;
const STAGE_BYTES_MAX: u64 = 16 * 1024 * 1024;
const STAGE_OBJECTS_MAX: usize = 4096;
const ANCESTOR_BITS: usize = match cfg!(target_arch = "wasm32") {
    true => 1 << 22,
    false => 1 << 25,
};
const ANCESTOR_FILL_INVERSE: usize = 8;

#[derive(Debug, Clone)]
pub struct FramedConfig {
    pub object_bytes_max: u64,
    pub chain_steps: usize,
    pub delta_depth_max: u8,
    pub delta_base_bytes_max: u64,
    pub decoded_cache_bytes_max: u64,
    pub train_sample_bytes: u64,
    pub dictionary_content_bytes_max: usize,
    pub compress: bool,
    pub compress_bytes_min: u64,
    pub canary: Canary,
}

impl FramedConfig {
    pub fn standard() -> FramedConfig {
        FramedConfig {
            object_bytes_max: 128 * 1024 * 1024,
            chain_steps: 4,
            delta_depth_max: 128,
            delta_base_bytes_max: 1024 * 1024,
            decoded_cache_bytes_max: 64 * 1024 * 1024,
            train_sample_bytes: 512 * 1024,
            dictionary_content_bytes_max: DICTIONARY_CONTENT_BYTES_MAX,
            compress: true,
            compress_bytes_min: 128,
            canary: Canary::None,
        }
    }
}

type Key = (Namespace, Hash);
type Decoded = (Arc<[u8]>, Lineage);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Lineage {
    depth: u8,
    epoch: u64,
}

impl Lineage {
    const ROOT: Lineage = Lineage { depth: 0, epoch: 0 };

    fn valid_in(&self, epoch: u64) -> bool {
        self.depth == 0 || self.epoch == epoch
    }

    fn above(&self, depth: u8, epoch: u64) -> Lineage {
        let epoch = match self.valid_in(epoch) {
            true => epoch,
            false => u64::MAX,
        };
        Lineage { depth, epoch }
    }
}

struct Ancestors {
    words: Vec<u64>,
    set: usize,
}

impl Ancestors {
    fn new() -> Ancestors {
        Ancestors {
            words: vec![0; ANCESTOR_BITS / 64],
            set: 0,
        }
    }

    fn marks(key: &Hash) -> [(usize, u64); 4] {
        [4, 8, 12, 16].map(|offset| {
            let bit = u32::from_le_bytes(key.0[offset..offset + 4].try_into().expect("four bytes")) as usize % ANCESTOR_BITS;
            (bit / 64, 1u64 << (bit % 64))
        })
    }

    fn mark(&mut self, key: &Hash) {
        for (word, mask) in Ancestors::marks(key) {
            if self.words[word] & mask == 0 {
                self.words[word] |= mask;
                self.set += 1;
            }
        }
    }

    fn has(&self, key: &Hash) -> bool {
        Ancestors::marks(key).iter().all(|(word, mask)| self.words[*word] & mask != 0)
    }

    fn full(&self) -> bool {
        self.set * ANCESTOR_FILL_INVERSE > ANCESTOR_BITS
    }
}

enum DecodedBytes {
    Cached(Arc<[u8]>),
    Owned(Vec<u8>),
}

impl DecodedBytes {
    fn as_slice(&self) -> &[u8] {
        match self {
            DecodedBytes::Cached(bytes) => bytes,
            DecodedBytes::Owned(bytes) => bytes,
        }
    }
}

#[derive(Default)]
struct DecodedShard {
    objects: HashMap<Key, (Decoded, u64), KeyHashed>,
    trees: VecDeque<(Key, u64)>,
    others: VecDeque<(Key, u64)>,
    next: u64,
    bytes: u64,
}

impl DecodedShard {
    fn evict_oldest(&mut self, inserting_tree: bool) -> bool {
        let trees_front = self.trees.front().map(|entry| entry.1);
        let others_front = self.others.front().map(|entry| entry.1);
        let from_trees = match (trees_front, others_front) {
            (None, None) => return false,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (Some(tree), Some(other)) => inserting_tree && tree < other,
        };
        let (key, seq) = match from_trees {
            true => self.trees.pop_front(),
            false => self.others.pop_front(),
        }
        .expect("front entry");
        if self.objects.get(&key).is_some_and(|entry| entry.1 == seq) {
            let (evicted, _) = self.objects.remove(&key).expect("live entry");
            self.bytes -= evicted.0.len() as u64;
        }
        true
    }

    fn compact(&mut self) {
        if self.trees.len() + self.others.len() > self.objects.len() * 2 + 64 {
            let objects = &self.objects;
            let live = |entry: &(Key, u64)| objects.get(&entry.0).is_some_and(|found| found.1 == entry.1);
            self.trees.retain(live);
            self.others.retain(live);
        }
    }
}

struct Staged {
    namespace: Namespace,
    key: Hash,
    bytes: Arc<[u8]>,
    frame: Vec<u8>,
    lineage: Lineage,
}

struct Stage {
    batch: bool,
    bytes: u64,
    items: Vec<Staged>,
    placed: HashMap<Key, usize, KeyHashed>,
}

impl Stage {
    fn direct() -> Stage {
        Stage {
            batch: false,
            bytes: 0,
            items: Vec::new(),
            placed: HashMap::default(),
        }
    }

    fn batched(count: usize) -> Stage {
        Stage {
            batch: true,
            bytes: 0,
            items: Vec::with_capacity(count),
            placed: HashMap::with_capacity_and_hasher(count, KeyHashed::default()),
        }
    }
}

#[derive(Clone, Copy)]
struct HintBucket {
    tags: [u32; BLOB_HINT_WAYS_COUNT],
    keys: [Hash; BLOB_HINT_WAYS_COUNT],
    next: u8,
}

impl Default for HintBucket {
    fn default() -> HintBucket {
        HintBucket {
            tags: [0; BLOB_HINT_WAYS_COUNT],
            keys: [EMPTY_HINT; BLOB_HINT_WAYS_COUNT],
            next: 0,
        }
    }
}

impl HintBucket {
    fn place(&mut self, tag: u32, key: Hash) -> bool {
        for (stored, found) in self.tags.iter().zip(self.keys.iter_mut()) {
            if *stored == tag && *found != EMPTY_HINT {
                *found = key;
                return false;
            }
        }
        let slot = usize::from(self.next) % BLOB_HINT_WAYS_COUNT;
        let filled = self.keys[slot] == EMPTY_HINT;
        self.tags[slot] = tag;
        self.keys[slot] = key;
        self.next = self.next.wrapping_add(1);
        filled
    }
}

#[derive(Default)]
struct HintShard {
    buckets: Vec<HintBucket>,
    filled: usize,
}

impl HintShard {
    fn lookup(&self, anchor: u64) -> Option<Hash> {
        if self.buckets.is_empty() {
            return None;
        }
        let tag = hint_tag(anchor);
        let bucket = &self.buckets[tag as usize & (self.buckets.len() - 1)];
        for (stored, key) in bucket.tags.iter().zip(&bucket.keys) {
            if *stored == tag && *key != EMPTY_HINT {
                return Some(*key);
            }
        }
        None
    }

    fn insert(&mut self, anchor: u64, key: Hash) {
        assert_ne!(key, EMPTY_HINT);
        if self.buckets.is_empty() {
            self.buckets = vec![HintBucket::default(); BLOB_HINTS_BUCKETS_FIRST];
        }
        let slots = self.buckets.len() * BLOB_HINT_WAYS_COUNT;
        if self.filled * 2 >= slots && self.buckets.len() < BLOB_HINTS_BUCKETS_PER_SHARD_MAX {
            self.grow();
        }
        let tag = hint_tag(anchor);
        let mask = self.buckets.len() - 1;
        if self.buckets[tag as usize & mask].place(tag, key) {
            self.filled += 1;
        }
        assert!(self.filled <= self.buckets.len() * BLOB_HINT_WAYS_COUNT);
    }

    fn grow(&mut self) {
        let doubled = vec![HintBucket::default(); self.buckets.len() * 2];
        let old = std::mem::replace(&mut self.buckets, doubled);
        assert!(self.buckets.len().is_power_of_two() && self.buckets.len() <= BLOB_HINTS_BUCKETS_PER_SHARD_MAX);
        let mask = self.buckets.len() - 1;
        self.filled = 0;
        for bucket in &old {
            for way in 0..BLOB_HINT_WAYS_COUNT {
                let slot = (usize::from(bucket.next) + way) % BLOB_HINT_WAYS_COUNT;
                let (tag, key) = (bucket.tags[slot], bucket.keys[slot]);
                if key != EMPTY_HINT && self.buckets[tag as usize & mask].place(tag, key) {
                    self.filled += 1;
                }
            }
        }
    }
}

fn hint_tag(anchor: u64) -> u32 {
    (anchor >> BLOB_HINTS_SHARD_BITS) as u32
}

fn anchor_hash(bytes: &[u8]) -> u64 {
    let mut state = 0x6E76_616E_6368_6F72u64;
    for chunk in bytes.as_chunks::<8>().0 {
        let word = u64::from_le_bytes(*chunk);
        state = (state ^ word).wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(29);
    }
    match state ^ (state >> 33) {
        0 => 1,
        value => value,
    }
}

pub const SAMPLE_CLASSES_COUNT: usize = 3;
pub const TRAIN_CLASSES_REQUIRED: usize = 1;

#[derive(Default)]
struct Samples {
    objects: Vec<(usize, Vec<u8>)>,
    bytes: [u64; SAMPLE_CLASSES_COUNT],
    done: bool,
}

fn sample_class(namespace: Namespace) -> usize {
    match namespace {
        Namespace::Blob => 0,
        Namespace::Tree => 1,
        Namespace::Changeset | Namespace::Derived(_) => 2,
    }
}

pub struct FramedStore<S> {
    pub inner: S,
    pub config: FramedConfig,
    current: RwLock<Option<Arc<Dictionary>>>,
    known: RwLock<BTreeMap<DictionaryId, Arc<Dictionary>>>,
    trained: AtomicBool,
    samples: Mutex<Samples>,
    decoded: Vec<Mutex<DecodedShard>>,
    blob_hints: Vec<Mutex<HintShard>>,
    ancestors: Mutex<Ancestors>,
    epoch: AtomicU64,
}

fn addressed(namespace: Namespace) -> bool {
    matches!(namespace, Namespace::Blob | Namespace::Tree | Namespace::Changeset)
}

fn corrupt(namespace: Namespace, key: &Hash) -> impl Fn(crate::codec::DecodeError) -> StoreError + '_ {
    move |_| StoreError::Corrupt { namespace, key: *key }
}

impl<S: ObjectStore + RefStore> FramedStore<S> {
    pub fn open(inner: S, config: FramedConfig) -> Result<FramedStore<S>, StoreError> {
        assert!(config.dictionary_content_bytes_max <= DICTIONARY_CONTENT_BYTES_MAX);
        let done = config.train_sample_bytes == 0;
        let store = FramedStore {
            inner,
            trained: AtomicBool::new(done),
            samples: Mutex::new(Samples {
                done,
                ..Samples::default()
            }),
            config,
            current: RwLock::new(None),
            known: RwLock::new(BTreeMap::new()),
            decoded: (0..DECODED_SHARDS_COUNT).map(|_| Mutex::new(DecodedShard::default())).collect(),
            blob_hints: (0..BLOB_HINTS_SHARDS_COUNT).map(|_| Mutex::new(HintShard::default())).collect(),
            ancestors: Mutex::new(Ancestors::new()),
            epoch: AtomicU64::new(0),
        };
        if let Some(hash) = store.inner.get_ref(DICTIONARY_REF)? {
            let dictionary = store.dictionary(&Dictionary::id_of(&hash))?;
            *store.current.write().expect("dictionary lock") = Some(dictionary);
            store.samples.lock().expect("samples lock").done = true;
            store.trained.store(true, Ordering::Release);
        }
        Ok(store)
    }

    pub fn current_dictionary(&self) -> Option<Arc<Dictionary>> {
        self.current.read().expect("dictionary lock").clone()
    }

    pub fn dictionary(&self, id: &DictionaryId) -> Result<Arc<Dictionary>, StoreError> {
        if let Some(found) = self.known.read().expect("dictionaries lock").get(id) {
            return Ok(Arc::clone(found));
        }
        let namespace = Namespace::Derived(DERIVED_DICTIONARY);
        let key = Dictionary::key(id);
        let frame = self.inner.get(namespace, &key)?.ok_or(StoreError::Corrupt { namespace, key })?;
        let header = parse(&frame).map_err(corrupt(namespace, &key))?;
        if header.compressed {
            return Err(StoreError::Corrupt { namespace, key });
        }
        let bytes =
            decode(&frame, &header, None, None, self.config.object_bytes_max, self.config.canary).map_err(corrupt(namespace, &key))?;
        let dictionary = Dictionary::decode(&bytes).map_err(corrupt(namespace, &key))?;
        if dictionary.id() != *id {
            return Err(StoreError::Corrupt { namespace, key });
        }
        let mut known = self.known.write().expect("dictionaries lock");
        if known.len() >= DICTIONARIES_MAX {
            return Err(StoreError::Protocol {
                what: format!("DICTIONARIES_MAX {DICTIONARIES_MAX} reached"),
            });
        }
        let dictionary = Arc::new(dictionary);
        known.insert(*id, Arc::clone(&dictionary));
        Ok(dictionary)
    }

    pub fn put_dictionary(&self, bytes: &[u8]) -> Result<Arc<Dictionary>, StoreError> {
        let hash = Hash::of(bytes);
        let namespace = Namespace::Derived(DERIVED_DICTIONARY);
        let key = Dictionary::key(&Dictionary::id_of(&hash));
        Dictionary::decode(bytes).map_err(corrupt(namespace, &key))?;
        self.inner.put(namespace, &key, &raw(bytes))?;
        let winner = match self.inner.compare_and_swap(DICTIONARY_REF, None, hash)? {
            true => hash,
            false => self.inner.get_ref(DICTIONARY_REF)?.unwrap_or(hash),
        };
        let dictionary = self.dictionary(&Dictionary::id_of(&winner))?;
        *self.current.write().expect("dictionary lock") = Some(Arc::clone(&dictionary));
        Ok(dictionary)
    }

    fn sample(&self, namespace: Namespace, bytes: &[u8]) -> Result<(), StoreError> {
        if self.trained.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut samples = self.samples.lock().expect("samples lock");
        if samples.done {
            return Ok(());
        }
        let class_bytes_max = (self.config.train_sample_bytes / SAMPLE_CLASSES_COUNT as u64).max(1);
        let class = sample_class(namespace);
        if samples.bytes[class] < class_bytes_max {
            samples.objects.push((class.min(1), bytes.to_vec()));
            samples.bytes[class] += bytes.len() as u64;
        }
        if samples.bytes.iter().filter(|bytes| **bytes >= class_bytes_max).count() < TRAIN_CLASSES_REQUIRED {
            return Ok(());
        }
        samples.done = true;
        let objects = std::mem::take(&mut samples.objects);
        let views: Vec<(usize, &[u8])> = objects.iter().map(|(set, bytes)| (*set, bytes.as_slice())).collect();
        let trained_bytes = train(&views, self.config.dictionary_content_bytes_max);
        let result = self.put_dictionary(&trained_bytes);
        self.trained.store(true, Ordering::Release);
        result?;
        Ok(())
    }
}

impl<S: ObjectStore + RefStore> FramedStore<S> {
    fn shard(&self, key: &Hash) -> (&Mutex<DecodedShard>, u64) {
        let index = key.0[1] as usize % DECODED_SHARDS_COUNT;
        (
            &self.decoded[index],
            self.config.decoded_cache_bytes_max / DECODED_SHARDS_COUNT as u64,
        )
    }

    fn cached(&self, namespace: Namespace, key: &Hash) -> Option<Decoded> {
        let (mutex, _) = self.shard(key);
        let shard = mutex.lock().expect("decoded lock");
        shard.objects.get(&(namespace, *key)).map(|entry| entry.0.clone())
    }

    fn remember(&self, namespace: Namespace, key: &Hash, bytes: Arc<[u8]>, lineage: Lineage) {
        let (mutex, shard_bytes_max) = self.shard(key);
        if bytes.len() as u64 > shard_bytes_max {
            return;
        }
        let mut shard = mutex.lock().expect("decoded lock");
        let epoch = self.epoch.load(Ordering::Acquire);
        if let Some((cached, _)) = shard.objects.get(&(namespace, *key)) {
            if cached.1.valid_in(epoch) || !lineage.valid_in(epoch) {
                return;
            }
            let (stale, _) = shard.objects.remove(&(namespace, *key)).expect("live entry");
            shard.bytes -= stale.0.len() as u64;
        }
        let tree = namespace == Namespace::Tree;
        while shard.bytes + bytes.len() as u64 > shard_bytes_max {
            if !shard.evict_oldest(tree) {
                break;
            }
        }
        if shard.bytes + bytes.len() as u64 > shard_bytes_max {
            return;
        }
        shard.bytes += bytes.len() as u64;
        let seq = shard.next;
        shard.next += 1;
        match tree {
            true => shard.trees.push_back(((namespace, *key), seq)),
            false => shard.others.push_back(((namespace, *key), seq)),
        }
        shard.objects.insert((namespace, *key), ((bytes, lineage), seq));
    }

    fn take_cached_if_pressured(&self, namespace: Namespace, key: &Hash) -> Option<Decoded> {
        let (mutex, shard_bytes_max) = self.shard(key);
        let mut guard = mutex.lock().expect("decoded lock");
        let shard = &mut *guard;
        if shard_bytes_max < 256 * 1024 || shard.bytes * 2 <= shard_bytes_max {
            return shard.objects.get(&(namespace, *key)).map(|entry| entry.0.clone());
        }
        let (found, _) = shard.objects.remove(&(namespace, *key))?;
        shard.bytes -= found.0.len() as u64;
        shard.compact();
        Some(found)
    }

    fn hint_lookup(&self, anchor: u64) -> Option<Hash> {
        self.blob_hints[(anchor as usize) & (BLOB_HINTS_SHARDS_COUNT - 1)]
            .lock()
            .expect("blob hints lock")
            .lookup(anchor)
    }

    fn hint_insert(&self, anchor: u64, key: Hash) {
        self.blob_hints[(anchor as usize) & (BLOB_HINTS_SHARDS_COUNT - 1)]
            .lock()
            .expect("blob hints lock")
            .insert(anchor, key);
    }

    fn materialize(&self, namespace: Namespace, key: &Hash, frame: &[u8], hops: u8) -> Result<(Vec<u8>, Lineage), StoreError> {
        let header: Header = parse(frame).map_err(corrupt(namespace, key))?;
        let dictionary = match &header.dictionary {
            Some(id) => Some(self.dictionary(id)?),
            None => None,
        };
        let base = match &header.base {
            Some(base) if hops < DELTA_HOPS_MAX && base.depth > 0 => Some(self.resolve(namespace, &base.key, hops + 1)?),
            Some(_) => return Err(StoreError::Corrupt { namespace, key: *key }),
            None => None,
        };
        let bytes = decode(
            frame,
            &header,
            dictionary.as_deref(),
            base.as_ref().map(|(bytes, _)| &bytes[..]),
            self.config.object_bytes_max,
            self.config.canary,
        )
        .map_err(corrupt(namespace, key))?;
        let lineage = match (&header.base, &base) {
            (Some(header_base), Some((_, base_lineage))) => self.descend(base_lineage, &header_base.key, header_base.depth),
            _ => Lineage::ROOT,
        };
        Ok((bytes, lineage))
    }

    fn resolve(&self, namespace: Namespace, key: &Hash, hops: u8) -> Result<Decoded, StoreError> {
        if let Some(found) = self.cached(namespace, key) {
            return Ok(found);
        }
        let frame = self
            .inner
            .get(namespace, key)?
            .ok_or(StoreError::Corrupt { namespace, key: *key })?;
        let (bytes, lineage) = self.materialize(namespace, key, &frame, hops)?;
        let bytes: Arc<[u8]> = Arc::from(bytes);
        self.remember(namespace, key, Arc::clone(&bytes), lineage);
        Ok((bytes, lineage))
    }

    fn encoding<'a>(&self, dictionary: Option<&'a Dictionary>, base: Option<(Base, &'a [u8])>) -> Encoding<'a> {
        Encoding {
            dictionary,
            base,
            chain_steps: self.config.chain_steps,
            canary: self.config.canary,
        }
    }

    fn put_frame(&self, namespace: Namespace, key: &Hash, bytes: &[u8], frame: &[u8], lineage: Lineage) -> Result<Lineage, StoreError> {
        match self.inner.put(namespace, key, frame) {
            Err(StoreError::Corrupt { .. }) => {}
            other => return other.map(|()| lineage),
        }
        let existing = self
            .inner
            .get(namespace, key)?
            .ok_or(StoreError::Corrupt { namespace, key: *key })?;
        let (decoded, stored_lineage) = self.materialize(namespace, key, &existing, 0)?;
        if decoded == bytes {
            return Ok(stored_lineage);
        }
        assert!(
            !addressed(namespace) || Hash::of(&decoded) != *key,
            "immutable object rewritten with different bytes"
        );
        Err(StoreError::Corrupt { namespace, key: *key })
    }

    fn store_frame(
        &self,
        namespace: Namespace,
        key: &Hash,
        bytes: &[u8],
        frame: Vec<u8>,
        lineage: Lineage,
        stage: &mut Stage,
    ) -> Result<(), StoreError> {
        if !stage.batch {
            let stored_lineage = self.put_frame(namespace, key, bytes, &frame, lineage)?;
            self.remember(namespace, key, Arc::from(bytes), stored_lineage);
            return Ok(());
        }
        stage.bytes += (bytes.len() + frame.len()) as u64;
        stage.placed.insert((namespace, *key), stage.items.len());
        stage.items.push(Staged {
            namespace,
            key: *key,
            bytes: Arc::from(bytes),
            frame,
            lineage,
        });
        Ok(())
    }

    fn flush(&self, stage: Stage) -> Result<(), StoreError> {
        let frames: Vec<(Namespace, Hash, &[u8])> = stage.items.iter().map(|item| (item.namespace, item.key, &item.frame[..])).collect();
        match self.inner.put_many(&frames) {
            Ok(()) => {}
            Err(StoreError::Corrupt { .. }) => return self.settle(stage.items),
            Err(error) => return Err(error),
        }
        for item in stage.items {
            self.remember(item.namespace, &item.key, item.bytes, item.lineage);
        }
        Ok(())
    }

    fn settle(&self, items: Vec<Staged>) -> Result<(), StoreError> {
        let mut diverged: HashSet<Key, KeyHashed> = HashSet::default();
        for item in items {
            let base = parse(&item.frame).ok().and_then(|header| header.base).map(|base| base.key);
            if let Some(base) = base
                && diverged.contains(&(item.namespace, base))
            {
                if self.rebase(&item, &base)? != item.lineage {
                    diverged.insert((item.namespace, item.key));
                }
                continue;
            }
            match self.inner.put(item.namespace, &item.key, &item.frame) {
                Ok(()) => self.remember(item.namespace, &item.key, item.bytes, item.lineage),
                Err(StoreError::Corrupt { .. }) => {
                    let stored_lineage = self.put_frame(item.namespace, &item.key, &item.bytes, &item.frame, item.lineage)?;
                    if stored_lineage != item.lineage {
                        diverged.insert((item.namespace, item.key));
                    }
                    self.remember(item.namespace, &item.key, item.bytes, stored_lineage);
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    fn rebase(&self, item: &Staged, base: &Hash) -> Result<Lineage, StoreError> {
        let namespace = item.namespace;
        let found = self.delta_base(namespace, base, false, &Stage::direct())?;
        let (frame, lineage) = match found {
            Some((base_bytes, base_lineage, _))
                if self.depth_allowed(base_lineage.depth)
                    && base_lineage.depth < u8::MAX
                    && *base != item.key
                    && self.deltable(&base_lineage, &item.key) =>
            {
                let lineage = self.descend(&base_lineage, base, base_lineage.depth + 1);
                let delta = Base {
                    key: *base,
                    depth: lineage.depth,
                };
                (
                    encode(&item.bytes, &self.encoding(None, Some((delta, base_bytes.as_slice())))),
                    lineage,
                )
            }
            _ => (
                encode(&item.bytes, &self.encoding(self.current_dictionary().as_deref(), None)),
                Lineage::ROOT,
            ),
        };
        let stored_lineage = self.put_frame(namespace, &item.key, &item.bytes, &frame, lineage)?;
        self.remember(namespace, &item.key, Arc::clone(&item.bytes), stored_lineage);
        Ok(stored_lineage)
    }

    fn put_staged(&self, namespace: Namespace, key: &Hash, bytes: &[u8], stage: &mut Stage) -> Result<(), StoreError> {
        if namespace != Namespace::Derived(DERIVED_DICTIONARY) {
            self.sample(namespace, bytes)?;
        }
        self.encode_staged(namespace, key, bytes, stage)
    }

    fn encode_staged(&self, namespace: Namespace, key: &Hash, bytes: &[u8], stage: &mut Stage) -> Result<(), StoreError> {
        if let Some(&index) = stage.placed.get(&(namespace, *key))
            && stage.items[index].bytes[..] == bytes[..]
        {
            if namespace == Namespace::Blob && self.compressible(namespace, bytes) && self.hintable(bytes) {
                self.hint_blob(key, bytes);
            }
            return Ok(());
        }
        if self.settled(namespace, key, bytes) {
            if namespace == Namespace::Blob && self.compressible(namespace, bytes) && self.hintable(bytes) {
                self.hint_blob(key, bytes);
            }
            return Ok(());
        }
        if namespace == Namespace::Blob && self.compressible(namespace, bytes) && self.try_blob_delta(key, bytes, stage)? {
            return Ok(());
        }
        let compress_full = self.compressible(namespace, bytes) && matches!(namespace, Namespace::Blob);
        let frame = match compress_full {
            true => encode(bytes, &self.encoding(self.current_dictionary().as_deref(), None)),
            false => raw(bytes),
        };
        self.store_frame(namespace, key, bytes, frame, Lineage::ROOT, stage)
    }

    fn delta_base(
        &self,
        namespace: Namespace,
        base: &Hash,
        evict: bool,
        stage: &Stage,
    ) -> Result<Option<(DecodedBytes, Lineage, bool)>, StoreError> {
        if let Some(&index) = stage.placed.get(&(namespace, *base)) {
            let item = &stage.items[index];
            return Ok(Some((DecodedBytes::Cached(Arc::clone(&item.bytes)), item.lineage, true)));
        }
        let cached = match evict {
            true => self.take_cached_if_pressured(namespace, base),
            false => self.cached(namespace, base),
        };
        if let Some((bytes, lineage)) = cached {
            return Ok(Some((DecodedBytes::Cached(bytes), lineage, true)));
        }
        let Some(frame) = self.inner.get(namespace, base)? else {
            return Ok(None);
        };
        let (bytes, lineage) = self.materialize(namespace, base, &frame, 0)?;
        Ok(Some((DecodedBytes::Owned(bytes), lineage, false)))
    }

    fn hint_base(&self, base: &Hash, stage: &Stage) -> Result<Option<(DecodedBytes, Lineage)>, StoreError> {
        if HINT_BASE_STORE_READS {
            return Ok(self
                .delta_base(Namespace::Blob, base, false, stage)?
                .map(|(bytes, lineage, _)| (bytes, lineage)));
        }
        if let Some(&index) = stage.placed.get(&(Namespace::Blob, *base)) {
            let item = &stage.items[index];
            return Ok(Some((DecodedBytes::Cached(Arc::clone(&item.bytes)), item.lineage)));
        }
        Ok(self
            .cached(Namespace::Blob, base)
            .map(|(bytes, lineage)| (DecodedBytes::Cached(bytes), lineage)))
    }

    fn try_blob_delta(&self, key: &Hash, bytes: &[u8], stage: &mut Stage) -> Result<bool, StoreError> {
        if !self.hintable(bytes) {
            return Ok(false);
        }
        let head = anchor_hash(&bytes[..BLOB_ANCHOR_BYTES]);
        let tail = anchor_hash(&bytes[bytes.len() - BLOB_ANCHOR_BYTES..]);
        let candidate = self
            .hint_lookup(head)
            .filter(|base| base != key)
            .or_else(|| self.hint_lookup(tail).filter(|base| base != key));
        let mut stored = false;
        if let Some(base) = candidate
            && let Some((base_bytes, base_lineage)) = self.hint_base(&base, stage)?
            && self.depth_allowed(base_lineage.depth)
            && self.deltable(&base_lineage, key)
            && base_bytes.as_slice().len() as u64 <= self.config.delta_base_bytes_max
            && base_lineage.depth < u8::MAX
            && bytes.len().abs_diff(base_bytes.as_slice().len()) <= DELTA_LITERALS_MAX
            && base_bytes.as_slice().len() >= BLOB_SANITY_BYTES
            && (bytes[..BLOB_SANITY_BYTES] == base_bytes.as_slice()[..BLOB_SANITY_BYTES]
                || bytes[bytes.len() - BLOB_SANITY_BYTES..] == base_bytes.as_slice()[base_bytes.as_slice().len() - BLOB_SANITY_BYTES..])
        {
            let lineage = self.descend(&base_lineage, &base, base_lineage.depth + 1);
            let delta = Base {
                key: base,
                depth: lineage.depth,
            };
            let frame = encode(bytes, &self.encoding(None, Some((delta, base_bytes.as_slice()))));
            if frame.get(1).is_some_and(|flags| flags & FLAG_BASE != 0) && frame.len() * 4 <= bytes.len() {
                self.store_frame(Namespace::Blob, key, bytes, frame, lineage, stage)?;
                stored = true;
            }
        }
        self.hint_insert(head, *key);
        self.hint_insert(tail, *key);
        Ok(stored)
    }

    fn deltable(&self, base_lineage: &Lineage, key: &Hash) -> bool {
        base_lineage.valid_in(self.epoch.load(Ordering::Acquire)) && !self.ancestors.lock().expect("ancestors lock").has(key)
    }

    fn descend(&self, base_lineage: &Lineage, base: &Hash, depth: u8) -> Lineage {
        let epoch = self.epoch.load(Ordering::Acquire);
        let full = {
            let mut ancestors = self.ancestors.lock().expect("ancestors lock");
            ancestors.mark(base);
            ancestors.full()
        };
        if full {
            self.forget_ancestors();
        }
        base_lineage.above(depth, epoch)
    }

    fn forget_ancestors(&self) {
        let mut ancestors = self.ancestors.lock().expect("ancestors lock");
        if !ancestors.full() {
            return;
        }
        self.epoch.fetch_add(1, Ordering::AcqRel);
        ancestors.words.fill(0);
        ancestors.set = 0;
    }

    fn settled(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) -> bool {
        addressed(namespace) && self.cached(namespace, key).is_some_and(|(cached, _)| cached[..] == bytes[..])
    }

    fn hintable(&self, bytes: &[u8]) -> bool {
        bytes.len() >= BLOB_HINT_BYTES_MIN && bytes.len() as u64 <= self.config.delta_base_bytes_max
    }

    fn hint_blob(&self, key: &Hash, bytes: &[u8]) {
        self.hint_insert(anchor_hash(&bytes[..BLOB_ANCHOR_BYTES]), *key);
        self.hint_insert(anchor_hash(&bytes[bytes.len() - BLOB_ANCHOR_BYTES..]), *key);
    }

    pub fn compressible(&self, namespace: Namespace, bytes: &[u8]) -> bool {
        self.config.compress && !matches!(namespace, Namespace::Derived(_)) && bytes.len() as u64 >= self.config.compress_bytes_min
    }

    pub fn depth_allowed(&self, depth: u8) -> bool {
        depth < self.config.delta_depth_max || self.config.canary == Canary::DeltaDepthUnbounded
    }
}

impl<S: ObjectStore + RefStore> ObjectStore for FramedStore<S> {
    fn put(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) -> Result<(), StoreError> {
        self.put_staged(namespace, key, bytes, &mut Stage::direct())
    }

    fn put_many(&self, objects: &[(Namespace, Hash, &[u8])]) -> Result<(), StoreError> {
        if objects.is_empty() {
            return self.inner.put_many(&[]);
        }
        if objects.len() < 2 {
            for (namespace, key, bytes) in objects {
                self.put(*namespace, key, bytes)?;
            }
            return Ok(());
        }
        let mut stage = Stage::batched(objects.len().min(STAGE_OBJECTS_MAX));
        let mut failure = Ok(());
        for (namespace, key, bytes) in objects {
            failure = self.put_staged(*namespace, key, bytes, &mut stage);
            if failure.is_err() {
                break;
            }
            if stage.bytes >= STAGE_BYTES_MAX || stage.items.len() >= STAGE_OBJECTS_MAX {
                self.flush(std::mem::replace(&mut stage, Stage::batched(STAGE_OBJECTS_MAX)))?;
            }
        }
        self.flush(stage)?;
        failure
    }

    fn put_delta(&self, namespace: Namespace, key: &Hash, bytes: &[u8], base: &Hash) -> Result<(), StoreError> {
        if !self.compressible(namespace, bytes) || base == key || self.settled(namespace, key, bytes) {
            return self.put(namespace, key, bytes);
        }
        let evict = namespace == Namespace::Tree && base != key;
        let Some((base_bytes, base_lineage, _)) = self.delta_base(namespace, base, evict, &Stage::direct())? else {
            return self.put(namespace, key, bytes);
        };
        if !self.depth_allowed(base_lineage.depth)
            || base_bytes.as_slice().len() as u64 > self.config.delta_base_bytes_max
            || base_lineage.depth == u8::MAX
            || !self.deltable(&base_lineage, key)
        {
            return self.put(namespace, key, bytes);
        }
        self.sample(namespace, bytes)?;
        let dictionary = if namespace == Namespace::Tree {
            None
        } else {
            self.current_dictionary()
        };
        let lineage = self.descend(&base_lineage, base, base_lineage.depth + 1);
        let delta = Base {
            key: *base,
            depth: lineage.depth,
        };
        let frame = encode(bytes, &self.encoding(dictionary.as_deref(), Some((delta, base_bytes.as_slice()))));
        let keep = match namespace {
            Namespace::Tree => frame.get(1).is_some_and(|flags| flags & FLAG_BASE != 0) && frame.len() < bytes.len(),
            _ => frame.get(1).is_some_and(|flags| flags & FLAG_BASE != 0) && frame.len() * 2 <= bytes.len(),
        };
        if !keep {
            return self.put(namespace, key, bytes);
        }
        let stored_lineage = self.put_frame(namespace, key, bytes, &frame, lineage)?;
        self.remember(namespace, key, Arc::from(bytes), stored_lineage);
        Ok(())
    }

    fn get(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        if let Some((bytes, _)) = self.cached(namespace, key) {
            return Ok(Some(bytes.to_vec()));
        }
        let Some(frame) = self.inner.get(namespace, key)? else {
            return Ok(None);
        };
        let (bytes, lineage) = self.materialize(namespace, key, &frame, 0)?;
        if namespace == Namespace::Tree {
            self.remember(namespace, key, Arc::from(&bytes[..]), lineage);
        }
        Ok(Some(bytes))
    }

    fn get_frame(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        let Some(frame) = self.inner.get(namespace, key)? else {
            return Ok(None);
        };
        let header = parse(&frame).map_err(corrupt(namespace, key))?;
        if header.base.is_none() {
            return Ok(Some(frame));
        }
        let (bytes, _) = self.materialize(namespace, key, &frame, 0)?;
        let dictionary = self.current_dictionary();
        Ok(Some(encode(&bytes, &self.encoding(dictionary.as_deref(), None))))
    }
}

impl<S: ObjectStore + RefStore> RefStore for FramedStore<S> {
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
