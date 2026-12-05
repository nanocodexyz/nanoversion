use crate::hash::Hash;
use crate::model::{Change, Changeset, Kind, Path};
use crate::store::{ObjectStore, RefStore, StoreError};

#[derive(Debug, Clone)]
pub struct Config {
    pub author_bytes_max: u64,
    pub message_bytes_max: u64,
    pub changes_max: u64,
    pub blob_bytes_max: u64,
    pub tree_entries_max: u64,
    pub land_attempts_max: u32,
    pub merge_lines_max: u64,
    pub history_entries_max: u64,
    pub canary: Canary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Canary {
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum EntryKind {
    Directory,
    File(Kind),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub kind: EntryKind,
    pub hash: Hash,
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tree {
    pub entries: Vec<Entry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    pub paths: Vec<Path>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    Store(StoreError),
    Missing { what: &'static str, key: Hash },
    Corrupt { what: &'static str, key: Hash },
    Invalid { what: String },
    Full { bound: &'static str, value: u64 },
    Conflict(Conflict),
    Contended { attempts: u32 },
}

impl From<StoreError> for Refusal {
    fn from(error: StoreError) -> Self {
        Refusal::Store(error)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LandOutcome {
    Landed {
        changeset: Hash,
        previous: Option<Hash>,
        rebased: bool,
        attempts: u32,
    },
}

pub struct Repo<S> {
    pub store: S,
    pub config: Config,
}

impl<S: ObjectStore + RefStore> Repo<S> {
    pub fn new(store: S, config: Config) -> Self {
        Self { store, config }
    }
    pub fn put_blob(&self, _bytes: &[u8]) -> Result<Hash, Refusal> {
        unimplemented!("core ops agent")
    }
    pub fn get_blob(&self, _hash: &Hash) -> Result<Vec<u8>, Refusal> {
        unimplemented!("core ops agent")
    }
    pub fn changeset(&self, _id: &Hash) -> Result<Changeset, Refusal> {
        unimplemented!("core ops agent")
    }
    pub fn commit(&self, _changeset: Changeset) -> Result<Hash, Refusal> {
        unimplemented!("core ops agent")
    }
    pub fn root_tree(&self, _changeset: &Hash) -> Result<Hash, Refusal> {
        unimplemented!("core ops agent")
    }
    pub fn tree(&self, _hash: &Hash) -> Result<Tree, Refusal> {
        unimplemented!("core ops agent")
    }
    pub fn lookup(&self, _changeset: &Hash, _path: &Path) -> Result<Option<Entry>, Refusal> {
        unimplemented!("core ops agent")
    }
    pub fn read_file(&self, _changeset: &Hash, _path: &Path) -> Result<Option<Vec<u8>>, Refusal> {
        unimplemented!("core ops agent")
    }
    pub fn diff(&self, _from: &Hash, _to: &Hash) -> Result<Vec<Change>, Refusal> {
        unimplemented!("core ops agent")
    }
    pub fn generation(&self, _changeset: &Hash) -> Result<u64, Refusal> {
        unimplemented!("core ops agent")
    }
    pub fn is_ancestor(&self, _ancestor: &Hash, _descendant: &Hash) -> Result<bool, Refusal> {
        unimplemented!("core ops agent")
    }
    pub fn merge_base(&self, _a: &Hash, _b: &Hash) -> Result<Option<Hash>, Refusal> {
        unimplemented!("core ops agent")
    }
    pub fn rebase(&self, _changeset: &Hash, _onto: &Hash) -> Result<Hash, Refusal> {
        unimplemented!("core ops agent")
    }
    pub fn merge(&self, _ours: &Hash, _theirs: &Hash, _author: &str, _message: &str, _time_ms: u64) -> Result<Hash, Refusal> {
        unimplemented!("core ops agent")
    }
    pub fn land(&self, _ref_name: &str, _changeset: &Hash) -> Result<LandOutcome, Refusal> {
        unimplemented!("core ops agent")
    }
    pub fn history(&self, _changeset: &Hash, _path: &Path, _limit: u64) -> Result<Vec<Hash>, Refusal> {
        unimplemented!("core ops agent")
    }
    pub fn blame(&self, _changeset: &Hash, _path: &Path) -> Result<Vec<(u64, u64, Hash)>, Refusal> {
        unimplemented!("core ops agent")
    }
}
