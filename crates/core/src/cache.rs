use crate::hash::Hash;
use crate::repo::Tree;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Generations {
    young: HashMap<Hash, Arc<Tree>>,
    old: HashMap<Hash, Arc<Tree>>,
}

pub struct TreeCache {
    generations: Mutex<Generations>,
    generation_entries_max: usize,
}

impl TreeCache {
    pub fn new(entries_max: u64) -> TreeCache {
        TreeCache {
            generations: Mutex::new(Generations::default()),
            generation_entries_max: (entries_max / 2) as usize,
        }
    }

    pub fn get(&self, hash: &Hash) -> Option<Arc<Tree>> {
        if self.generation_entries_max == 0 {
            return None;
        }
        let mut generations = self.generations.lock().expect("tree cache lock");
        if let Some(found) = generations.young.get(hash) {
            return Some(Arc::clone(found));
        }
        let found = generations.old.remove(hash)?;
        self.admit(&mut generations, *hash, Arc::clone(&found));
        Some(found)
    }

    pub fn insert(&self, hash: Hash, tree: Arc<Tree>) {
        if self.generation_entries_max == 0 {
            return;
        }
        let mut generations = self.generations.lock().expect("tree cache lock");
        self.admit(&mut generations, hash, tree);
    }

    fn admit(&self, generations: &mut Generations, hash: Hash, tree: Arc<Tree>) {
        if generations.young.len() >= self.generation_entries_max {
            generations.old = std::mem::take(&mut generations.young);
        }
        generations.young.insert(hash, tree);
    }
}
