use crate::hash::Hash;
use crate::repo::Tree;
use crate::store::{KeyHashed, Namespace};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

struct Generations<K, V> {
    young: HashMap<K, V, KeyHashed>,
    old: HashMap<K, V, KeyHashed>,
}

pub struct Cache<K, V> {
    generations: Mutex<Generations<K, V>>,
    generation_entries_max: usize,
}

pub type TreeCache = Cache<Hash, Arc<Tree>>;
pub type ObjectCache = Cache<(Namespace, Hash), Arc<[u8]>>;

impl<K: Eq + std::hash::Hash + Copy, V: Clone> Cache<K, V> {
    pub fn new(entries_max: u64) -> Cache<K, V> {
        Cache {
            generations: Mutex::new(Generations {
                young: HashMap::default(),
                old: HashMap::default(),
            }),
            generation_entries_max: (entries_max / 2) as usize,
        }
    }

    pub fn get(&self, key: &K) -> Option<V> {
        if self.generation_entries_max == 0 {
            return None;
        }
        let mut generations = self.generations.lock().expect("cache lock");
        if let Some(found) = generations.young.get(key) {
            return Some(found.clone());
        }
        let found = generations.old.remove(key)?;
        self.admit(&mut generations, *key, found.clone());
        Some(found)
    }

    pub fn insert(&self, key: K, value: V) {
        if self.generation_entries_max == 0 {
            return;
        }
        let mut generations = self.generations.lock().expect("cache lock");
        self.admit(&mut generations, key, value);
    }

    fn admit(&self, generations: &mut Generations<K, V>, key: K, value: V) {
        if generations.young.len() >= self.generation_entries_max {
            generations.old = std::mem::take(&mut generations.young);
        }
        generations.young.insert(key, value);
    }
}
