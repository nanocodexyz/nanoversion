use crate::host::{Host, Lookup};
use nanoversion_core::derived::{DERIVED_ANCESTRY, DERIVED_HISTORY_TREE, DERIVED_ROOT_TREE};
use nanoversion_core::{Hash, Namespace, ObjectStore, RefStore, StoreError};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

pub const NOT_PREFETCHED: &str = "object not prefetched";
pub const DERIVED_KEYED_BY_CHANGESET: [u8; 3] = [DERIVED_ROOT_TREE, DERIVED_HISTORY_TREE, DERIVED_ANCESTRY];

#[derive(Debug, Clone, Copy)]
struct Staged {
    expected: Option<Hash>,
    new: Hash,
}

pub type Needs = Arc<Mutex<BTreeSet<(Namespace, Hash)>>>;

pub struct Overlay<H> {
    pub host: H,
    needs: Needs,
    staged: Mutex<BTreeMap<String, Staged>>,
}

impl<H: Host> Overlay<H> {
    pub fn new(host: H) -> Overlay<H> {
        Overlay::with_needs(host, Arc::new(Mutex::new(BTreeSet::new())))
    }

    pub fn with_needs(host: H, needs: Needs) -> Overlay<H> {
        Overlay {
            host,
            needs,
            staged: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn begin(&self) {
        self.needs.lock().expect("needs lock").clear();
        self.staged.lock().expect("staged lock").clear();
    }

    pub fn lookup(&self, namespace: Namespace, key: &Hash) -> Lookup {
        let found = self.host.object_get(namespace, key);
        if found != Lookup::Unknown {
            return found;
        }
        if let Namespace::Derived(kind) = namespace
            && DERIVED_KEYED_BY_CHANGESET.contains(&kind)
            && self.host.object_fresh(Namespace::Changeset, key)
        {
            return Lookup::Absent;
        }
        self.needs.lock().expect("needs lock").insert((namespace, *key));
        Lookup::Unknown
    }

    pub fn needs(&self) -> Vec<(Namespace, Hash)> {
        self.needs.lock().expect("needs lock").iter().copied().collect()
    }

    pub fn needs_count(&self) -> usize {
        self.needs.lock().expect("needs lock").len()
    }

    pub fn forget_needs(&self) {
        self.needs.lock().expect("needs lock").clear();
    }

    pub fn publish(&self) -> Result<u64, StoreError> {
        let staged = std::mem::take(&mut *self.staged.lock().expect("staged lock"));
        for (name, swap) in &staged {
            if !self.host.ref_cas(name, swap.expected, swap.new)? {
                return Err(StoreError::Unavailable {
                    what: format!("host moved ref {name} during a step"),
                });
            }
        }
        Ok(staged.len() as u64)
    }
}

impl<H: Host> ObjectStore for Overlay<H> {
    fn put(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) -> Result<(), StoreError> {
        self.host.object_put(namespace, key, bytes)
    }
    fn get(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        match self.lookup(namespace, key) {
            Lookup::Found(bytes) => Ok(Some(bytes)),
            Lookup::Absent => Ok(None),
            Lookup::Unknown => Err(StoreError::Unavailable {
                what: NOT_PREFETCHED.to_string(),
            }),
        }
    }
}

impl<H: Host> RefStore for Overlay<H> {
    fn get_ref(&self, name: &str) -> Result<Option<Hash>, StoreError> {
        if let Some(swap) = self.staged.lock().expect("staged lock").get(name) {
            return Ok(Some(swap.new));
        }
        self.host.ref_get(name)
    }
    fn compare_and_swap(&self, name: &str, expected: Option<Hash>, new: Hash) -> Result<bool, StoreError> {
        let current = self.get_ref(name)?;
        if current != expected {
            return Ok(false);
        }
        let mut staged = self.staged.lock().expect("staged lock");
        let original = staged.get(name).map_or(current, |swap| swap.expected);
        staged.insert(name.to_string(), Staged { expected: original, new });
        Ok(true)
    }
    fn list_refs(&self, prefix: &str) -> Result<Vec<(String, Hash)>, StoreError> {
        let mut refs: BTreeMap<String, Hash> = self.host.ref_list(prefix)?.into_iter().collect();
        for (name, swap) in self.staged.lock().expect("staged lock").iter() {
            if name.starts_with(prefix) {
                refs.insert(name.clone(), swap.new);
            }
        }
        Ok(refs.into_iter().collect())
    }
}
