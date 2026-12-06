use crate::derived::{Ancestry, DERIVED_ANCESTRY, DERIVED_HISTORY_TREE, DERIVED_ROOT_TREE};
use crate::dictionary::Dictionary;
use crate::framed::{DELTA_HOPS_MAX, DERIVED_DICTIONARY, DICTIONARY_REF};
use crate::hash::Hash;
use crate::model::{Change, Changeset};
use crate::repo::{Canary, EntryKind, Refusal, Repo, Tree};
use crate::store::{Namespace, ObjectStore, RefStore, StoreError};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, RwLock};

pub type Key = (Namespace, Hash);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Open,
    Closing,
    Dropped,
}

struct State {
    phase: Phase,
    freshened: Vec<Key>,
}

struct Inner<S> {
    young: S,
    old: RwLock<Option<S>>,
    state: Mutex<State>,
    freshened_max: usize,
    canary: Canary,
}

pub struct Generations<S> {
    inner: Arc<Inner<S>>,
    copying: bool,
}

impl<S> Clone for Generations<S> {
    fn clone(&self) -> Self {
        Generations {
            inner: Arc::clone(&self.inner),
            copying: self.copying,
        }
    }
}

fn delta_base(frame: &[u8]) -> Option<Hash> {
    crate::frame::parse(frame).ok()?.base.map(|base| base.key)
}

impl<S: ObjectStore + RefStore> Generations<S> {
    pub fn open(young: S, old: S, freshened_max: usize, canary: Canary) -> Result<Generations<S>, StoreError> {
        for (name, hash) in old.list_refs("")? {
            if young.get_ref(&name)?.is_none() {
                young.compare_and_swap(&name, None, hash)?;
            }
        }
        Ok(Generations {
            inner: Arc::new(Inner {
                young,
                old: RwLock::new(Some(old)),
                state: Mutex::new(State {
                    phase: Phase::Open,
                    freshened: Vec::new(),
                }),
                freshened_max,
                canary,
            }),
            copying: false,
        })
    }

    pub fn single(young: S) -> Generations<S> {
        Generations {
            inner: Arc::new(Inner {
                young,
                old: RwLock::new(None),
                state: Mutex::new(State {
                    phase: Phase::Dropped,
                    freshened: Vec::new(),
                }),
                freshened_max: 0,
                canary: Canary::None,
            }),
            copying: false,
        }
    }

    pub fn copying(&self) -> Generations<S> {
        Generations {
            inner: Arc::clone(&self.inner),
            copying: true,
        }
    }

    pub fn young(&self) -> &S {
        &self.inner.young
    }

    pub fn phase(&self) -> Phase {
        self.inner.state.lock().expect("generations lock").phase
    }

    pub fn take_freshened(&self) -> Vec<Key> {
        std::mem::take(&mut self.inner.state.lock().expect("generations lock").freshened)
    }

    pub fn close(&self) -> Vec<Key> {
        {
            let mut state = self.inner.state.lock().expect("generations lock");
            assert_eq!(state.phase, Phase::Open, "close an open generation once");
            state.phase = Phase::Closing;
        }
        drop(self.inner.old.write().expect("generations old lock"));
        std::mem::take(&mut self.inner.state.lock().expect("generations lock").freshened)
    }

    pub fn drop_old(&self) {
        let mut state = self.inner.state.lock().expect("generations lock");
        assert_eq!(state.phase, Phase::Closing, "drop the old generation after the final pass");
        state.phase = Phase::Dropped;
        *self.inner.old.write().expect("generations old lock") = None;
    }

    fn copy(&self, namespace: Namespace, key: &Hash, record: bool) -> Result<Option<Vec<u8>>, StoreError> {
        let old = self.inner.old.read().expect("generations old lock");
        let Some(old) = old.as_ref() else {
            return Ok(None);
        };
        let mut chain: Vec<(Hash, Vec<u8>)> = Vec::new();
        let mut cursor = *key;
        let absent = loop {
            if chain.len() > DELTA_HOPS_MAX as usize {
                return Err(StoreError::Corrupt { namespace, key: *key });
            }
            let Some(frame) = old.get(namespace, &cursor)? else {
                break chain.is_empty();
            };
            let base = delta_base(&frame);
            chain.push((cursor, frame));
            match base {
                Some(base) => {
                    if self.inner.young.get(namespace, &base)?.is_some() {
                        break false;
                    }
                    cursor = base;
                }
                None => break false,
            }
        };
        if absent {
            return Ok(None);
        }
        for (hash, frame) in chain.iter().rev() {
            self.inner.young.put(namespace, hash, frame)?;
        }
        if record {
            let mut state = self.inner.state.lock().expect("generations lock");
            if state.freshened.len() >= self.inner.freshened_max {
                return Err(StoreError::Protocol {
                    what: format!("generations freshened_max {} reached", self.inner.freshened_max),
                });
            }
            state.freshened.push((namespace, *key));
        }
        Ok(chain.into_iter().next().map(|(_, frame)| frame))
    }
}

impl<S: ObjectStore + RefStore> ObjectStore for Generations<S> {
    fn put(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) -> Result<(), StoreError> {
        self.inner.young.put(namespace, key, bytes)
    }
    fn put_many(&self, objects: &[(Namespace, Hash, &[u8])]) -> Result<(), StoreError> {
        self.inner.young.put_many(objects)
    }
    fn get(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        if let Some(found) = self.inner.young.get(namespace, key)? {
            return Ok(Some(found));
        }
        if self.copying {
            return self.copy(namespace, key, false);
        }
        match self.phase() {
            Phase::Open if self.inner.canary == Canary::GenerationSkipsFreshen => {
                let old = self.inner.old.read().expect("generations old lock");
                match old.as_ref() {
                    Some(old) => old.get(namespace, key),
                    None => Ok(None),
                }
            }
            Phase::Open => self.copy(namespace, key, true),
            Phase::Closing | Phase::Dropped => Ok(None),
        }
    }
}

impl<S: ObjectStore + RefStore> RefStore for Generations<S> {
    fn get_ref(&self, name: &str) -> Result<Option<Hash>, StoreError> {
        self.inner.young.get_ref(name)
    }
    fn compare_and_swap(&self, name: &str, expected: Option<Hash>, new: Hash) -> Result<bool, StoreError> {
        self.inner.young.compare_and_swap(name, expected, new)
    }
    fn list_refs(&self, prefix: &str) -> Result<Vec<(String, Hash)>, StoreError> {
        self.inner.young.list_refs(prefix)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PassReport {
    pub roots: u64,
    pub visited: u64,
    pub present: u64,
}

pub struct Collector {
    visited: BTreeSet<Key>,
    pub visits_max: u64,
}

pub fn ref_roots<S: RefStore>(store: &S) -> Result<Vec<Key>, StoreError> {
    Ok(store
        .list_refs("")?
        .into_iter()
        .map(|(name, hash)| match name == DICTIONARY_REF {
            true => (Namespace::Derived(DERIVED_DICTIONARY), Dictionary::key(&Dictionary::id_of(&hash))),
            false => (Namespace::Changeset, hash),
        })
        .collect())
}

impl Collector {
    pub fn new(visits_max: u64) -> Collector {
        Collector {
            visited: BTreeSet::new(),
            visits_max,
        }
    }

    pub fn pass<S: ObjectStore + RefStore>(&mut self, repo: &Repo<S>, roots: Vec<Key>) -> Result<PassReport, Refusal> {
        let mut report = PassReport {
            roots: roots.len() as u64,
            ..PassReport::default()
        };
        let mut stack = roots;
        while let Some((namespace, key)) = stack.pop() {
            if self.visited.contains(&(namespace, key)) {
                continue;
            }
            if self.visited.len() as u64 >= self.visits_max {
                return Err(Refusal::Full {
                    bound: "collector visits_max",
                    value: self.visited.len() as u64,
                });
            }
            let Some(bytes) = repo.store.get(namespace, &key)? else {
                continue;
            };
            self.visited.insert((namespace, key));
            report.visited += 1;
            report.present += 1;
            let corrupt = |what: &'static str| Refusal::Corrupt { what, key };
            match namespace {
                Namespace::Changeset => {
                    let changeset = Changeset::decode(&bytes, &repo.config.changeset_limits()).map_err(|_| corrupt("changeset"))?;
                    stack.extend(changeset.parents.iter().map(|parent| (Namespace::Changeset, *parent)));
                    for change in &changeset.changes {
                        if let Change::Put { blob, .. } = change {
                            stack.push((Namespace::Blob, *blob));
                        }
                    }
                    for kind in [DERIVED_ROOT_TREE, DERIVED_HISTORY_TREE, DERIVED_ANCESTRY] {
                        stack.push((Namespace::Derived(kind), key));
                    }
                }
                Namespace::Tree => {
                    let tree = Tree::decode(&bytes, repo.config.tree_entries_max).ok_or_else(|| corrupt("tree"))?;
                    for entry in &tree.entries {
                        match entry.kind {
                            EntryKind::Directory => stack.push((Namespace::Tree, entry.hash)),
                            EntryKind::File(_) => {
                                stack.push((Namespace::Blob, entry.hash));
                                stack.push((Namespace::Changeset, entry.hash));
                            }
                        }
                    }
                }
                Namespace::Derived(DERIVED_ROOT_TREE) | Namespace::Derived(DERIVED_HISTORY_TREE) => {
                    let hash: [u8; 32] = bytes.try_into().map_err(|_| corrupt("derived tree"))?;
                    stack.push((Namespace::Tree, Hash(hash)));
                }
                Namespace::Derived(DERIVED_ANCESTRY) => {
                    let ancestry = Ancestry::decode(&bytes).ok_or_else(|| corrupt("ancestry"))?;
                    stack.extend(
                        ancestry
                            .parents
                            .iter()
                            .chain(&ancestry.skips)
                            .map(|hash| (Namespace::Changeset, *hash)),
                    );
                }
                Namespace::Blob | Namespace::Derived(_) => {}
            }
        }
        Ok(report)
    }
}
