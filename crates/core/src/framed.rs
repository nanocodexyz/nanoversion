use crate::dictionary::{DICTIONARY_CONTENT_BYTES_MAX, Dictionary, DictionaryId, train};
use crate::frame::{Base, Encoding, Header, decode, encode, parse, raw};
use crate::hash::Hash;
use crate::repo::Canary;
use crate::store::{Namespace, ObjectStore, RefStore, StoreError};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex, RwLock};

pub const DERIVED_DICTIONARY: u8 = 200;
pub const DICTIONARY_REF: &str = "nv/dictionary";
pub const DICTIONARIES_MAX: usize = 64;
pub const DECODED_SHARDS_COUNT: usize = 16;
pub const DELTA_HOPS_MAX: u8 = u8::MAX;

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
            delta_depth_max: 16,
            delta_base_bytes_max: 1024 * 1024,
            decoded_cache_bytes_max: 64 * 1024 * 1024,
            train_sample_bytes: 2 * 1024 * 1024,
            dictionary_content_bytes_max: DICTIONARY_CONTENT_BYTES_MAX,
            compress: true,
            compress_bytes_min: 128,
            canary: Canary::None,
        }
    }
}

type Key = (Namespace, Hash);
type Decoded = (Arc<[u8]>, u8);

#[derive(Default)]
struct DecodedShard {
    objects: HashMap<Key, Decoded>,
    order: VecDeque<Key>,
    bytes: u64,
}

pub const SAMPLE_CLASSES_COUNT: usize = 3;
pub const TRAIN_CLASSES_REQUIRED: usize = 2;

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
    samples: Mutex<Samples>,
    decoded: Vec<Mutex<DecodedShard>>,
}

fn corrupt(namespace: Namespace, key: &Hash) -> impl Fn(crate::codec::DecodeError) -> StoreError + '_ {
    move |_| StoreError::Corrupt { namespace, key: *key }
}

impl<S: ObjectStore + RefStore> FramedStore<S> {
    pub fn open(inner: S, config: FramedConfig) -> Result<FramedStore<S>, StoreError> {
        assert!(config.dictionary_content_bytes_max <= DICTIONARY_CONTENT_BYTES_MAX);
        let store = FramedStore {
            inner,
            samples: Mutex::new(Samples {
                done: config.train_sample_bytes == 0,
                ..Samples::default()
            }),
            config,
            current: RwLock::new(None),
            known: RwLock::new(BTreeMap::new()),
            decoded: (0..DECODED_SHARDS_COUNT).map(|_| Mutex::new(DecodedShard::default())).collect(),
        };
        if let Some(hash) = store.inner.get_ref(DICTIONARY_REF)? {
            let dictionary = store.dictionary(&Dictionary::id_of(&hash))?;
            *store.current.write().expect("dictionary lock") = Some(dictionary);
            store.samples.lock().expect("samples lock").done = true;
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
        let mut samples = self.samples.lock().expect("samples lock");
        if samples.done {
            return Ok(());
        }
        let class_bytes_max = self.config.train_sample_bytes / SAMPLE_CLASSES_COUNT as u64;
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
        drop(samples);
        let views: Vec<(usize, &[u8])> = objects.iter().map(|(set, bytes)| (*set, bytes.as_slice())).collect();
        self.put_dictionary(&train(&views, self.config.dictionary_content_bytes_max))?;
        Ok(())
    }
}

impl<S: ObjectStore + RefStore> FramedStore<S> {
    fn shard(&self, key: &Hash) -> &Mutex<DecodedShard> {
        &self.decoded[key.0[1] as usize % DECODED_SHARDS_COUNT]
    }

    fn cached(&self, namespace: Namespace, key: &Hash) -> Option<Decoded> {
        let shard = self.shard(key).lock().expect("decoded lock");
        shard.objects.get(&(namespace, *key)).cloned()
    }

    fn remember(&self, namespace: Namespace, key: &Hash, bytes: Arc<[u8]>, depth: u8) {
        let shard_bytes_max = self.config.decoded_cache_bytes_max / DECODED_SHARDS_COUNT as u64;
        if bytes.len() as u64 > shard_bytes_max {
            return;
        }
        let mut shard = self.shard(key).lock().expect("decoded lock");
        if shard.objects.contains_key(&(namespace, *key)) {
            return;
        }
        while shard.bytes + bytes.len() as u64 > shard_bytes_max {
            let oldest = shard.order.pop_front().expect("bytes in use means an entry");
            let (evicted, _) = shard.objects.remove(&oldest).expect("order and objects agree");
            shard.bytes -= evicted.len() as u64;
        }
        shard.bytes += bytes.len() as u64;
        shard.order.push_back((namespace, *key));
        shard.objects.insert((namespace, *key), (bytes, depth));
        assert_eq!(shard.order.len(), shard.objects.len());
    }

    fn materialize(&self, namespace: Namespace, key: &Hash, frame: &[u8], hops: u8) -> Result<(Vec<u8>, u8), StoreError> {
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
        Ok((bytes, header.base.map_or(0, |base| base.depth)))
    }

    fn resolve(&self, namespace: Namespace, key: &Hash, hops: u8) -> Result<Decoded, StoreError> {
        if let Some(found) = self.cached(namespace, key) {
            return Ok(found);
        }
        let frame = self
            .inner
            .get(namespace, key)?
            .ok_or(StoreError::Corrupt { namespace, key: *key })?;
        let (bytes, depth) = self.materialize(namespace, key, &frame, hops)?;
        let bytes: Arc<[u8]> = Arc::from(bytes);
        self.remember(namespace, key, Arc::clone(&bytes), depth);
        Ok((bytes, depth))
    }

    fn encoding<'a>(&self, dictionary: Option<&'a Dictionary>, base: Option<(Base, &'a [u8])>) -> Encoding<'a> {
        Encoding {
            dictionary,
            base,
            chain_steps: self.config.chain_steps,
            canary: self.config.canary,
        }
    }

    fn put_frame(&self, namespace: Namespace, key: &Hash, bytes: &[u8], frame: &[u8]) -> Result<(), StoreError> {
        match self.inner.put(namespace, key, frame) {
            Err(StoreError::Corrupt { .. }) => {}
            other => return other,
        }
        let existing = self
            .inner
            .get(namespace, key)?
            .ok_or(StoreError::Corrupt { namespace, key: *key })?;
        let (decoded, _) = self.materialize(namespace, key, &existing, 0)?;
        if decoded == bytes {
            return Ok(());
        }
        let addressed = matches!(namespace, Namespace::Blob | Namespace::Tree | Namespace::Changeset);
        assert!(
            !addressed || Hash::of(&decoded) != *key,
            "immutable object rewritten with different bytes"
        );
        Err(StoreError::Corrupt { namespace, key: *key })
    }

    fn delta_base(&self, namespace: Namespace, base: &Hash) -> Result<Option<Decoded>, StoreError> {
        if let Some(found) = self.cached(namespace, base) {
            return Ok(Some(found));
        }
        let Some(frame) = self.inner.get(namespace, base)? else {
            return Ok(None);
        };
        let (bytes, depth) = self.materialize(namespace, base, &frame, 0)?;
        Ok(Some((Arc::from(bytes), depth)))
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
        if namespace != Namespace::Derived(DERIVED_DICTIONARY) {
            self.sample(namespace, bytes)?;
        }
        let frame = match self.compressible(namespace, bytes) {
            true => encode(bytes, &self.encoding(self.current_dictionary().as_deref(), None)),
            false => raw(bytes),
        };
        self.put_frame(namespace, key, bytes, &frame)?;
        self.remember(namespace, key, Arc::from(bytes), 0);
        Ok(())
    }

    fn put_delta(&self, namespace: Namespace, key: &Hash, bytes: &[u8], base: &Hash) -> Result<(), StoreError> {
        if !self.compressible(namespace, bytes) {
            return self.put(namespace, key, bytes);
        }
        let Some((base_bytes, base_depth)) = self.delta_base(namespace, base)? else {
            return self.put(namespace, key, bytes);
        };
        if !self.depth_allowed(base_depth) || base_bytes.len() as u64 > self.config.delta_base_bytes_max || base_depth == u8::MAX {
            return self.put(namespace, key, bytes);
        }
        self.sample(namespace, bytes)?;
        let dictionary = self.current_dictionary();
        let depth = base_depth + 1;
        let delta = Base { key: *base, depth };
        let frame = encode(bytes, &self.encoding(dictionary.as_deref(), Some((delta, &base_bytes))));
        if frame.len() * 2 > bytes.len() {
            return self.put(namespace, key, bytes);
        }
        self.put_frame(namespace, key, bytes, &frame)?;
        self.remember(namespace, key, Arc::from(bytes), depth);
        Ok(())
    }

    fn get(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        if let Some((bytes, _)) = self.cached(namespace, key) {
            return Ok(Some(bytes.to_vec()));
        }
        let Some(frame) = self.inner.get(namespace, key)? else {
            return Ok(None);
        };
        let (bytes, depth) = self.materialize(namespace, key, &frame, 0)?;
        if namespace == Namespace::Tree {
            self.remember(namespace, key, Arc::from(&bytes[..]), depth);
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
