use nanoversion_core::Hash;
use nanoversion_http::{Handler, Reply, Request, Response, encode_wire};
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

pub const READ_CACHE_BYTES_DEFAULT: u64 = 64 * 1024 * 1024;
const SHARDS_COUNT: usize = 256;
const L1_SETS_COUNT: usize = 2048;
const L1_BYTES_MAX: u64 = 8 * 1024 * 1024;
const L1_ENTRY_BYTES_MAX: u64 = 128 * 1024;
const MEMO_SETS_COUNT: usize = 4096;
const MEMO_BYTES_MAX: u64 = 8 * 1024 * 1024;
const MEMO_HEAD_BYTES_MAX: usize = 1024;
const INFLIGHT_WAITERS_MAX: usize = 4096;
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
const HASH_MIX: u64 = 0x517c_c1b7_2722_0a95;

static NEXT_CACHE_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
struct FnvHasher {
    state: u64,
}

impl Hasher for FnvHasher {
    fn finish(&self) -> u64 {
        self.state
    }

    fn write(&mut self, bytes: &[u8]) {
        let mut state = if self.state == 0 { FNV_OFFSET } else { self.state };
        for &byte in bytes {
            state = (state ^ u64::from(byte)).wrapping_mul(FNV_PRIME);
        }
        self.state = state;
    }
}

fn fast_hash_64(bytes: &[u8]) -> u64 {
    let mut state = FNV_OFFSET ^ (bytes.len() as u64).wrapping_mul(HASH_MIX);
    let (chunks, remainder) = bytes.as_chunks::<8>();
    for &chunk in chunks {
        let word = u64::from_le_bytes(chunk);
        state = (state.rotate_left(5) ^ word).wrapping_mul(HASH_MIX);
    }
    for &byte in remainder {
        state = (state ^ u64::from(byte)).wrapping_mul(FNV_PRIME);
    }
    state ^ (state >> 33)
}

type FnvMap<K, V> = HashMap<K, V, BuildHasherDefault<FnvHasher>>;

struct CachedResponse {
    key: Arc<str>,
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    wire: Box<[u8]>,
    bytes: u64,
}

impl CachedResponse {
    fn to_response(&self) -> Response {
        Response {
            status: self.status,
            headers: self.headers.clone(),
            body: self.body.clone(),
        }
    }
}

struct ShardInner {
    entries: FnvMap<Arc<str>, Arc<CachedResponse>>,
    order: VecDeque<Arc<str>>,
    bytes: u64,
    evictions: u64,
}

impl ShardInner {
    fn new() -> ShardInner {
        ShardInner {
            entries: FnvMap::default(),
            order: VecDeque::new(),
            bytes: 0,
            evictions: 0,
        }
    }

    fn insert_locked(&mut self, key_arc: Arc<str>, response: &Response, shard_bytes_max: u64) {
        if response.status != 200 || self.entries.contains_key(key_arc.as_ref()) {
            return;
        }
        let headers_bytes: u64 = response.headers.iter().map(|(name, value)| (name.len() + value.len()) as u64).sum();
        let wire = encode_wire(response, false).into_boxed_slice();
        let bytes = key_arc.len() as u64 + headers_bytes + response.body.len() as u64 + wire.len() as u64;
        if bytes == 0 || bytes > shard_bytes_max {
            return;
        }
        while self.bytes.saturating_add(bytes) > shard_bytes_max {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            let removed = self.entries.remove(&oldest).expect("read cache order and entries agree");
            self.bytes -= removed.bytes;
            self.evictions += 1;
        }
        let entry = Arc::new(CachedResponse {
            key: Arc::clone(&key_arc),
            status: response.status,
            headers: response.headers.clone(),
            body: response.body.clone(),
            wire,
            bytes,
        });
        self.order.push_back(Arc::clone(&key_arc));
        self.entries.insert(key_arc, entry);
        self.bytes += bytes;
        assert!(self.bytes <= shard_bytes_max);
        assert_eq!(self.order.len(), self.entries.len());
    }
}

struct InflightInner {
    waiters: FnvMap<Arc<str>, Vec<Reply>>,
    coalesced: u64,
}

impl InflightInner {
    fn new() -> InflightInner {
        InflightInner {
            waiters: FnvMap::default(),
            coalesced: 0,
        }
    }
}

#[repr(align(64))]
struct CacheShard {
    lock: RwLock<ShardInner>,
    inflight: Mutex<InflightInner>,
}

struct L1Set {
    ways: [Option<Arc<CachedResponse>>; 2],
    next_way: u8,
}

struct L1Cache {
    cache_id: u64,
    sets: Vec<L1Set>,
    bytes: u64,
}

impl L1Cache {
    const fn empty() -> L1Cache {
        L1Cache {
            cache_id: 0,
            sets: Vec::new(),
            bytes: 0,
        }
    }

    fn lookup(&self, cache_id: u64, hash: u64, key: &str) -> Option<Response> {
        if self.cache_id != cache_id || self.sets.is_empty() {
            return None;
        }
        let set = &self.sets[(hash as usize) & (L1_SETS_COUNT - 1)];
        for entry in set.ways.iter().flatten() {
            if entry.key.as_ref() == key {
                return Some(entry.to_response());
            }
        }
        None
    }

    fn find(&self, cache_id: u64, hash: u64, key: &str) -> Option<Arc<CachedResponse>> {
        if self.cache_id != cache_id || self.sets.is_empty() {
            return None;
        }
        let set = &self.sets[(hash as usize) & (L1_SETS_COUNT - 1)];
        set.ways.iter().flatten().find(|entry| entry.key.as_ref() == key).map(Arc::clone)
    }

    fn insert(&mut self, cache_id: u64, hash: u64, entry: Arc<CachedResponse>) {
        if entry.bytes > L1_ENTRY_BYTES_MAX {
            return;
        }
        if self.cache_id != cache_id || self.sets.is_empty() {
            self.sets.clear();
            self.sets.reserve(L1_SETS_COUNT);
            for _ in 0..L1_SETS_COUNT {
                self.sets.push(L1Set {
                    ways: [None, None],
                    next_way: 0,
                });
            }
            self.cache_id = cache_id;
            self.bytes = 0;
        }
        let index = (hash as usize) & (L1_SETS_COUNT - 1);
        let set = &mut self.sets[index];
        for existing in set.ways.iter().flatten() {
            if existing.key.as_ref() == entry.key.as_ref() {
                return;
            }
        }
        let way = usize::from(set.next_way & 1);
        set.next_way ^= 1;
        if let Some(evicted) = set.ways[way].take() {
            self.bytes = self.bytes.saturating_sub(evicted.bytes);
        }
        if self.bytes.saturating_add(entry.bytes) > L1_BYTES_MAX {
            for slot in &mut self.sets {
                slot.ways[0] = None;
                slot.ways[1] = None;
                slot.next_way = 0;
            }
            self.bytes = 0;
        }
        self.bytes += entry.bytes;
        self.sets[index].ways[way] = Some(entry);
    }
}

struct MemoWay {
    hash: u64,
    head: Box<[u8]>,
    entry: Arc<CachedResponse>,
}

struct HeadMemo {
    cache_id: u64,
    sets: Vec<[Option<MemoWay>; 2]>,
    next_way: Vec<u8>,
    bytes: u64,
}

impl HeadMemo {
    const fn empty() -> HeadMemo {
        HeadMemo {
            cache_id: 0,
            sets: Vec::new(),
            next_way: Vec::new(),
            bytes: 0,
        }
    }

    fn append(&self, cache_id: u64, hash: u64, head: &[u8], out: &mut Vec<u8>) -> bool {
        if self.cache_id != cache_id || self.sets.is_empty() {
            return false;
        }
        let set = &self.sets[(hash as usize) & (MEMO_SETS_COUNT - 1)];
        for way in set.iter().flatten() {
            if way.hash == hash && way.head.as_ref() == head {
                out.extend_from_slice(&way.entry.wire);
                return true;
            }
        }
        false
    }

    fn insert(&mut self, cache_id: u64, hash: u64, head: &[u8], entry: Arc<CachedResponse>) {
        if entry.bytes > L1_ENTRY_BYTES_MAX || head.len() > MEMO_HEAD_BYTES_MAX {
            return;
        }
        let cost = entry.bytes + head.len() as u64;
        if self.cache_id != cache_id || self.sets.is_empty() || self.bytes.saturating_add(cost) > MEMO_BYTES_MAX {
            self.sets.clear();
            self.sets.resize_with(MEMO_SETS_COUNT, || [None, None]);
            self.next_way.clear();
            self.next_way.resize(MEMO_SETS_COUNT, 0);
            self.cache_id = cache_id;
            self.bytes = 0;
        }
        let index = (hash as usize) & (MEMO_SETS_COUNT - 1);
        let way = usize::from(self.next_way[index] & 1);
        self.next_way[index] ^= 1;
        if let Some(evicted) = self.sets[index][way].take() {
            self.bytes = self.bytes.saturating_sub(evicted.entry.bytes + evicted.head.len() as u64);
        }
        self.bytes += cost;
        self.sets[index][way] = Some(MemoWay {
            hash,
            head: Box::from(head),
            entry,
        });
    }
}

thread_local! {
    static THREAD_L1: RefCell<L1Cache> = const { RefCell::new(L1Cache::empty()) };
    static THREAD_MEMO: RefCell<HeadMemo> = const { RefCell::new(HeadMemo::empty()) };
}

pub struct ReadCacheStats {
    pub objects: u64,
    pub bytes: u64,
    pub bytes_max: u64,
    pub evictions: u64,
    pub coalesced: u64,
}

enum LookupOrClaim {
    Hit(Response, Reply),
    Coalesced,
    Miss { shard_index: usize, key: Arc<str>, reply: Reply },
}

struct InflightGuard {
    cache: Arc<ReadCache>,
    shard_index: usize,
    key: Arc<str>,
    finished: bool,
}

impl InflightGuard {
    fn finish(mut self, response: &Response) {
        self.finished = true;
        let shard = &self.cache.shards[self.shard_index];
        let waiters = {
            let mut inflight = shard.inflight.lock().expect("read cache inflight lock");
            {
                let mut entries = shard.lock.write().expect("read cache shard lock");
                entries.insert_locked(Arc::clone(&self.key), response, self.cache.shard_bytes_max);
            }
            inflight.waiters.remove(self.key.as_ref()).unwrap_or_default()
        };
        for waiter in waiters {
            waiter.send(Response {
                status: response.status,
                headers: response.headers.clone(),
                body: response.body.clone(),
            });
        }
    }
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let waiters = {
            let mut inflight = self.cache.shards[self.shard_index]
                .inflight
                .lock()
                .expect("read cache inflight lock");
            inflight.waiters.remove(self.key.as_ref()).unwrap_or_default()
        };
        for waiter in waiters {
            waiter.send(Response::text(503, "read cache miss aborted"));
        }
    }
}

pub struct ReadCache {
    id: u64,
    shards: Box<[CacheShard]>,
    bytes_max: u64,
    shard_bytes_max: u64,
}

impl ReadCache {
    pub fn new(bytes_max: u64) -> ReadCache {
        let mut shards = Vec::with_capacity(SHARDS_COUNT);
        for _ in 0..SHARDS_COUNT {
            shards.push(CacheShard {
                lock: RwLock::new(ShardInner::new()),
                inflight: Mutex::new(InflightInner::new()),
            });
        }
        let shard_bytes_max = if bytes_max == 0 {
            0
        } else {
            bytes_max.div_ceil(SHARDS_COUNT as u64).max(1)
        };
        ReadCache {
            id: NEXT_CACHE_ID.fetch_add(1, Ordering::Relaxed),
            shards: shards.into_boxed_slice(),
            bytes_max,
            shard_bytes_max,
        }
    }

    pub fn get(&self, key: &str) -> Option<Response> {
        if self.bytes_max == 0 {
            return None;
        }
        let hash = fast_hash_64(key.as_bytes());
        if let Some(response) = THREAD_L1.with(|l1| l1.borrow().lookup(self.id, hash, key)) {
            return Some(response);
        }
        let shard_index = ((hash >> 11) as usize) & (SHARDS_COUNT - 1);
        let entry = {
            let shard = self.shards[shard_index].lock.read().expect("read cache shard lock");
            shard.entries.get(key).map(Arc::clone)
        }?;
        let response = entry.to_response();
        THREAD_L1.with(|l1| l1.borrow_mut().insert(self.id, hash, entry));
        Some(response)
    }

    fn find_entry(&self, key: &str) -> Option<Arc<CachedResponse>> {
        if self.bytes_max == 0 {
            return None;
        }
        let hash = fast_hash_64(key.as_bytes());
        if let Some(entry) = THREAD_L1.with(|l1| l1.borrow().find(self.id, hash, key)) {
            return Some(entry);
        }
        let shard_index = ((hash >> 11) as usize) & (SHARDS_COUNT - 1);
        let entry = {
            let shard = self.shards[shard_index].lock.read().expect("read cache shard lock");
            shard.entries.get(key).map(Arc::clone)
        }?;
        THREAD_L1.with(|l1| l1.borrow_mut().insert(self.id, hash, Arc::clone(&entry)));
        Some(entry)
    }

    fn append_memo(&self, head: &[u8], out: &mut Vec<u8>) -> bool {
        let hash = fast_hash_64(head);
        THREAD_MEMO.with(|memo| memo.borrow().append(self.id, hash, head, out))
    }

    fn remember_head(&self, head: &[u8], entry: Arc<CachedResponse>) {
        let hash = fast_hash_64(head);
        THREAD_MEMO.with(|memo| memo.borrow_mut().insert(self.id, hash, head, entry));
    }

    fn lookup_or_claim(&self, key: &str, reply: Reply) -> LookupOrClaim {
        let hash = fast_hash_64(key.as_bytes());
        if let Some(response) = THREAD_L1.with(|l1| l1.borrow().lookup(self.id, hash, key)) {
            return LookupOrClaim::Hit(response, reply);
        }
        let shard_index = ((hash >> 11) as usize) & (SHARDS_COUNT - 1);
        let shard = &self.shards[shard_index];
        let hit = {
            let entries = shard.lock.read().expect("read cache shard lock");
            entries.entries.get(key).map(Arc::clone)
        };
        if let Some(entry) = hit {
            let response = entry.to_response();
            THREAD_L1.with(|l1| l1.borrow_mut().insert(self.id, hash, entry));
            return LookupOrClaim::Hit(response, reply);
        }
        let mut inflight = shard.inflight.lock().expect("read cache inflight lock");
        let hit = {
            let entries = shard.lock.read().expect("read cache shard lock");
            entries.entries.get(key).map(Arc::clone)
        };
        if let Some(entry) = hit {
            drop(inflight);
            let response = entry.to_response();
            THREAD_L1.with(|l1| l1.borrow_mut().insert(self.id, hash, entry));
            return LookupOrClaim::Hit(response, reply);
        }
        if let Some(waiters) = inflight.waiters.get_mut(key)
            && waiters.len() < INFLIGHT_WAITERS_MAX
        {
            waiters.push(reply);
            inflight.coalesced += 1;
            return LookupOrClaim::Coalesced;
        }
        let key_arc: Arc<str> = Arc::from(key);
        inflight.waiters.entry(Arc::clone(&key_arc)).or_default();
        LookupOrClaim::Miss {
            shard_index,
            key: key_arc,
            reply,
        }
    }

    pub fn insert(&self, key: String, response: &Response) {
        if self.bytes_max == 0 || response.status != 200 {
            return;
        }
        let hash = fast_hash_64(key.as_bytes());
        let shard_index = ((hash >> 11) as usize) & (SHARDS_COUNT - 1);
        let mut shard = self.shards[shard_index].lock.write().expect("read cache shard lock");
        shard.insert_locked(Arc::from(key), response, self.shard_bytes_max);
    }

    pub fn stats(&self) -> ReadCacheStats {
        let mut objects = 0u64;
        let mut bytes = 0u64;
        let mut evictions = 0u64;
        let mut coalesced = 0u64;
        for shard in self.shards.iter() {
            let inner = shard.lock.read().expect("read cache shard lock");
            objects += inner.entries.len() as u64;
            bytes += inner.bytes;
            evictions += inner.evictions;
            drop(inner);
            let inflight = shard.inflight.lock().expect("read cache inflight lock");
            coalesced += inflight.coalesced;
        }
        ReadCacheStats {
            objects,
            bytes,
            bytes_max: self.bytes_max,
            evictions,
            coalesced,
        }
    }
}

pub fn is_immutable_path(path: &str) -> bool {
    path.starts_with("/v1/frame/")
        || path.starts_with("/v1/diff/")
        || path.starts_with("/v1/merge-base/")
        || path.starts_with("/v1/object/")
        || path.starts_with("/v1/root-tree/")
        || path.starts_with("/v1/pack/changeset/")
        || path.starts_with("/v1/pack/tree/")
        || path.starts_with("/v1/changeset/")
        || path.starts_with("/v1/is-ancestor/")
        || path.starts_with("/v1/file/")
        || path.starts_with("/v1/history/")
        || path.starts_with("/v1/blame/")
}

pub fn cache_key(request: &Request) -> Option<Cow<'_, str>> {
    if request.method != "GET" {
        return None;
    }
    if !is_immutable_path(&request.target) {
        return None;
    }
    let mut accept_encoding: Option<&str> = None;
    for (name, value) in &request.headers {
        if name.eq_ignore_ascii_case(nanoversion_protocol::ID_HEADER) {
            if value != Hash::SCHEME {
                return None;
            }
        } else if name.eq_ignore_ascii_case("range")
            || name.eq_ignore_ascii_case("if-none-match")
            || name.eq_ignore_ascii_case("if-modified-since")
        {
            return None;
        } else if name.eq_ignore_ascii_case("accept-encoding") && !value.is_empty() {
            accept_encoding = Some(value.as_str());
        }
    }
    match accept_encoding {
        None => Some(Cow::Borrowed(&request.target)),
        Some(encoding) => Some(Cow::Owned(format!("{}\n{encoding}", request.target))),
    }
}

fn plain_headers(headers: &[u8]) -> bool {
    let mut rest = headers;
    while let Some(newline) = rest.iter().position(|byte| *byte == b'\n') {
        let line = &rest[..newline.saturating_sub(1)];
        rest = &rest[newline + 1..];
        let Some(colon) = line.iter().position(|byte| *byte == b':') else {
            return false;
        };
        let name = &line[..colon];
        let value = line[colon + 1..].trim_ascii();
        let refused = match name.len() {
            5 => name.eq_ignore_ascii_case(b"range"),
            6 => name.eq_ignore_ascii_case(b"expect"),
            7 => {
                if name.eq_ignore_ascii_case(b"x-nv-id") {
                    if value != Hash::SCHEME.as_bytes() {
                        return false;
                    }
                    false
                } else {
                    name.eq_ignore_ascii_case(b"upgrade")
                }
            }
            10 => name.eq_ignore_ascii_case(b"connection"),
            13 => name.eq_ignore_ascii_case(b"if-none-match"),
            14 => name.eq_ignore_ascii_case(b"content-length"),
            15 => name.eq_ignore_ascii_case(b"accept-encoding") && !value.is_empty(),
            17 => name.eq_ignore_ascii_case(b"if-modified-since") || name.eq_ignore_ascii_case(b"transfer-encoding"),
            _ => false,
        };
        if refused {
            return false;
        }
    }
    true
}

pub struct FastGet<H> {
    inner: H,
    cache: Option<Arc<ReadCache>>,
}

impl<H> FastGet<H> {
    pub fn new(inner: H, cache: Option<Arc<ReadCache>>) -> FastGet<H> {
        FastGet { inner, cache }
    }
}

impl<H: Handler> Handler for FastGet<H> {
    fn admit(&self, request: &Request) -> Option<Response> {
        self.inner.admit(request)
    }

    fn fast_memo(&self, head: &[u8], out: &mut Vec<u8>) -> bool {
        match &self.cache {
            Some(cache) => cache.append_memo(head, out),
            None => false,
        }
    }

    fn fast_get(&self, head: &[u8], target: &[u8], headers: &[u8], out: &mut Vec<u8>) -> bool {
        let Some(cache) = &self.cache else {
            return false;
        };
        let Ok(path) = std::str::from_utf8(target) else {
            return false;
        };
        if !is_immutable_path(path) || !plain_headers(headers) {
            return false;
        }
        let Some(entry) = cache.find_entry(path) else {
            return false;
        };
        out.extend_from_slice(&entry.wire);
        cache.remember_head(head, entry);
        true
    }

    fn handle(&self, request: Request) -> Response {
        self.inner.handle(request)
    }

    fn handle_async(&self, request: Request, reply: Reply) {
        self.inner.handle_async(request, reply)
    }
}

pub struct ReadCached<H> {
    inner: H,
    cache: Option<Arc<ReadCache>>,
}

impl<H> ReadCached<H> {
    pub fn new(inner: H, cache: Option<Arc<ReadCache>>) -> ReadCached<H> {
        ReadCached { inner, cache }
    }
}

impl<H: Handler> Handler for ReadCached<H> {
    fn admit(&self, request: &Request) -> Option<Response> {
        self.inner.admit(request)
    }

    fn handle(&self, request: Request) -> Response {
        if let Some(cache) = &self.cache
            && let Some(key) = cache_key(&request)
        {
            if let Some(response) = cache.get(&key) {
                return response;
            }
            let owned = key.into_owned();
            let response = self.inner.handle(request);
            if response.status == 200 {
                cache.insert(owned, &response);
            }
            return response;
        }
        self.inner.handle(request)
    }

    fn handle_async(&self, request: Request, reply: Reply) {
        if let Some(cache) = &self.cache
            && let Some(key) = cache_key(&request)
        {
            match cache.lookup_or_claim(&key, reply) {
                LookupOrClaim::Hit(response, reply) => return reply.send(response),
                LookupOrClaim::Coalesced => return,
                LookupOrClaim::Miss { shard_index, key, reply } => {
                    let guard = InflightGuard {
                        cache: Arc::clone(cache),
                        shard_index,
                        key,
                        finished: false,
                    };
                    let reply = reply.map(move |response| {
                        guard.finish(&response);
                        response
                    });
                    return self.inner.handle_async(request, reply);
                }
            }
        }
        self.inner.handle_async(request, reply);
    }
}
