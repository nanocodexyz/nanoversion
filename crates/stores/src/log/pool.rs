use super::unavailable;
use nanoversion_core::{Hash, StoreError};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;

pub const HASHES_SUFFIX: &str = ".hashes";
const HASH_BYTES: usize = 32;
const TABLE_SLOTS_FIRST: usize = 1 << 14;
const EMPTY: u32 = u32::MAX;

#[inline(always)]
fn hash_slot(hash: &Hash, mask: usize) -> usize {
    (u64::from_le_bytes(hash.0[..8].try_into().expect("eight bytes")) as usize) & mask
}

pub struct OwnPool {
    path: PathBuf,
    file: Option<File>,
    hashes: Vec<Hash>,
    table: Vec<u32>,
    flushed: usize,
    dirty: bool,
}

impl OwnPool {
    pub fn new(path: PathBuf) -> OwnPool {
        OwnPool {
            path,
            file: None,
            hashes: Vec::new(),
            table: Vec::new(),
            flushed: 0,
            dirty: false,
        }
    }

    #[inline]
    pub fn get(&self, id: u32) -> Option<Hash> {
        self.hashes.get(id as usize).copied()
    }

    #[inline]
    pub fn hashes(&self) -> &[Hash] {
        &self.hashes
    }

    #[inline]
    pub fn find(&self, hash: &Hash) -> Option<u32> {
        if self.table.is_empty() {
            return None;
        }
        let mask = self.table.len() - 1;
        let mut slot = hash_slot(hash, mask);
        loop {
            let entry = self.table[slot];
            if entry == EMPTY {
                return None;
            }
            if self.hashes[entry as usize] == *hash {
                return Some(entry);
            }
            slot = (slot + 1) & mask;
        }
    }

    #[inline]
    pub fn find_bytes(&self, bytes: &[u8]) -> Option<u32> {
        if self.table.is_empty() || bytes.len() < HASH_BYTES {
            return None;
        }
        let mask = self.table.len() - 1;
        let prefix = u64::from_le_bytes(bytes[..8].try_into().expect("eight bytes"));
        let mut slot = (prefix as usize) & mask;
        loop {
            let entry = self.table[slot];
            if entry == EMPTY {
                return None;
            }
            if self.hashes[entry as usize].0 == bytes[..HASH_BYTES] {
                return Some(entry);
            }
            slot = (slot + 1) & mask;
        }
    }

    pub fn intern(&mut self, hash: Hash) -> u32 {
        if let Some(found) = self.find(&hash) {
            return found;
        }
        if self.table.is_empty() {
            self.table = vec![EMPTY; TABLE_SLOTS_FIRST];
        } else if (self.hashes.len() + 1) * 2 > self.table.len() {
            self.grow();
        }
        let id = u32::try_from(self.hashes.len()).expect("hash pool fits u32");
        self.hashes.push(hash);
        let mask = self.table.len() - 1;
        let mut slot = hash_slot(&hash, mask);
        while self.table[slot] != EMPTY {
            slot = (slot + 1) & mask;
        }
        self.table[slot] = id;
        id
    }

    fn grow(&mut self) {
        let next_len = self.table.len() * 2;
        let mask = next_len - 1;
        let mut table = vec![EMPTY; next_len];
        for (id, hash) in self.hashes.iter().enumerate() {
            let mut slot = hash_slot(hash, mask);
            while table[slot] != EMPTY {
                slot = (slot + 1) & mask;
            }
            table[slot] = id as u32;
        }
        self.table = table;
    }

    pub fn flush(&mut self) -> Result<(), StoreError> {
        if self.flushed == self.hashes.len() {
            return Ok(());
        }
        let file = match &mut self.file {
            Some(file) => file,
            None => {
                let opened = OpenOptions::new()
                    .read(true)
                    .append(true)
                    .create(true)
                    .open(&self.path)
                    .map_err(|error| unavailable("create", &self.path, &error))?;
                self.file.insert(opened)
            }
        };
        let count = self.hashes.len() - self.flushed;
        let mut batch = Vec::with_capacity(count * HASH_BYTES);
        for hash in &self.hashes[self.flushed..] {
            batch.extend_from_slice(&hash.0);
        }
        file.write_all(&batch).map_err(|error| unavailable("write", &self.path, &error))?;
        self.flushed = self.hashes.len();
        self.dirty = true;
        Ok(())
    }

    pub fn sync(&mut self) -> Result<(), StoreError> {
        if !self.dirty {
            return Ok(());
        }
        if let Some(file) = &self.file {
            file.sync_data().map_err(|error| unavailable("sync", &self.path, &error))?;
        }
        self.dirty = false;
        Ok(())
    }
}

pub struct PeerPool {
    path: PathBuf,
    file: File,
    hashes: Vec<Hash>,
}

impl PeerPool {
    fn open(path: PathBuf) -> Result<PeerPool, StoreError> {
        let file = File::open(&path).map_err(|error| unavailable("open", &path, &error))?;
        let mut pool = PeerPool {
            path,
            file,
            hashes: Vec::new(),
        };
        pool.sync()?;
        Ok(pool)
    }

    #[inline]
    pub fn hash(&mut self, id: u32) -> Result<Hash, StoreError> {
        if let Some(hash) = self.hashes.get(id as usize) {
            return Ok(*hash);
        }
        self.sync()?;
        self.hashes.get(id as usize).copied().ok_or_else(|| StoreError::Protocol {
            what: format!("hash id {id} missing from peer pool {}", self.path.display()),
        })
    }

    fn sync(&mut self) -> Result<(), StoreError> {
        let length = self.file.metadata().map_err(|error| unavailable("stat", &self.path, &error))?.len();
        let complete = (length as usize) / HASH_BYTES;
        if complete <= self.hashes.len() {
            return Ok(());
        }
        let start = self.hashes.len() * HASH_BYTES;
        let more = (complete - self.hashes.len()) * HASH_BYTES;
        let mut buffer = vec![0u8; more];
        self.file
            .read_exact_at(&mut buffer, start as u64)
            .map_err(|error| unavailable("read", &self.path, &error))?;
        self.hashes.reserve(complete - self.hashes.len());
        for chunk in buffer.as_chunks::<HASH_BYTES>().0 {
            self.hashes.push(Hash(*chunk));
        }
        Ok(())
    }
}

#[derive(Default)]
pub struct PeerPools {
    pools: BTreeMap<String, PeerPool>,
}

impl PeerPools {
    pub fn pool(&mut self, segments_dir: &std::path::Path, instance: &str) -> Result<&mut PeerPool, StoreError> {
        if !self.pools.contains_key(instance) {
            let path = segments_dir.join(format!("{instance}{HASHES_SUFFIX}"));
            let opened = PeerPool::open(path)?;
            self.pools.insert(instance.to_string(), opened);
        }
        Ok(self.pools.get_mut(instance).expect("pool just opened"))
    }

    pub fn hash(&mut self, segments_dir: &std::path::Path, instance: &str, id: u32) -> Result<Hash, StoreError> {
        self.pool(segments_dir, instance)?.hash(id)
    }

    pub fn sync_instance(&mut self, segments_dir: &std::path::Path, instance: &str) -> Result<(), StoreError> {
        if let Some(pool) = self.pools.get_mut(instance) {
            return pool.sync();
        }
        let path = segments_dir.join(format!("{instance}{HASHES_SUFFIX}"));
        let opened = PeerPool::open(path)?;
        self.pools.insert(instance.to_string(), opened);
        Ok(())
    }
}
