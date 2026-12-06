use crate::hash::Hash;
use crate::repo::Tree;
use crate::store::{KeyHashed, Namespace};
use std::collections::HashMap;
use std::hash::BuildHasher;
use std::sync::{Arc, RwLock};

pub const CACHE_SHARDS_MAX: usize = 256;

struct Generations<K, V> {
    young: HashMap<K, V, KeyHashed>,
    old: HashMap<K, V, KeyHashed>,
}

#[repr(align(128))]
struct Shard<K, V> {
    generations: RwLock<Generations<K, V>>,
}

pub struct Cache<K, V> {
    shards: Vec<Shard<K, V>>,
    shard_mask: usize,
    shard_generation_entries_max: usize,
}

pub type TreeCache = Cache<Hash, Arc<Tree>>;
pub type ObjectCache = Cache<(Namespace, Hash), Arc<[u8]>>;

impl<K: Eq + std::hash::Hash + Copy, V: Clone> Cache<K, V> {
    pub fn new(entries_max: u64) -> Cache<K, V> {
        let generation_entries_max = entries_max / 2;
        if generation_entries_max == 0 {
            return Cache {
                shards: Vec::new(),
                shard_mask: 0,
                shard_generation_entries_max: 0,
            };
        }
        let mut shards_count = 1usize;
        while shards_count < CACHE_SHARDS_MAX && (shards_count as u64) * 2 <= generation_entries_max {
            shards_count *= 2;
        }
        assert!(shards_count.is_power_of_two() && shards_count <= CACHE_SHARDS_MAX);
        let shard_generation_entries_max = (generation_entries_max / shards_count as u64).max(1) as usize;
        let shards = (0..shards_count)
            .map(|_| Shard {
                generations: RwLock::new(Generations {
                    young: HashMap::default(),
                    old: HashMap::default(),
                }),
            })
            .collect();
        Cache {
            shards,
            shard_mask: shards_count - 1,
            shard_generation_entries_max,
        }
    }

    fn shard(&self, key: &K) -> &Shard<K, V> {
        let hash = KeyHashed::default().hash_one(key);
        &self.shards[((hash >> 32) as usize) & self.shard_mask]
    }

    pub fn get(&self, key: &K) -> Option<V> {
        if self.shard_generation_entries_max == 0 {
            return None;
        }
        let shard = self.shard(key);
        let generations = shard.generations.read().expect("cache lock");
        if let Some(found) = generations.young.get(key) {
            return Some(found.clone());
        }
        let found = generations.old.get(key)?.clone();
        drop(generations);
        if let Ok(mut writable) = shard.generations.try_write()
            && let Some(promoted) = writable.old.remove(key)
        {
            self.admit(&mut writable, *key, promoted);
        }
        Some(found)
    }

    pub fn insert(&self, key: K, value: V) {
        if self.shard_generation_entries_max == 0 {
            return;
        }
        let shard = self.shard(&key);
        if shard.generations.read().expect("cache lock").young.contains_key(&key) {
            return;
        }
        let mut generations = shard.generations.write().expect("cache lock");
        self.admit(&mut generations, key, value);
    }

    fn admit(&self, generations: &mut Generations<K, V>, key: K, value: V) {
        if generations.young.contains_key(&key) {
            return;
        }
        if generations.young.len() >= self.shard_generation_entries_max {
            generations.old = std::mem::take(&mut generations.young);
        }
        generations.young.insert(key, value);
    }
}
