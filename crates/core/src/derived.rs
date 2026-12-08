use crate::codec::{Reader, Writer};
use crate::hash::Hash;
use crate::model::{Changeset, PARENTS_MAX, Path};
use crate::repo::{Canary, Entry, EntryKind, Refusal, Repo};
use crate::store::{Namespace, ObjectStore, RefStore};
use crate::tree::{Flavor, Slot, Trees};

pub const DERIVED_ROOT_TREE: u8 = 1;
pub const DERIVED_HISTORY_TREE: u8 = 2;
pub const DERIVED_ANCESTRY: u8 = 3;
pub const DERIVED_BLAME: u8 = 4;
pub const DERIVE_CHANGESETS_MAX: u64 = 1 << 22;
pub const SKIPS_MAX: usize = 64;

pub type AncestryMap = std::collections::HashMap<Hash, Ancestry, crate::store::KeyHashed>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ancestry {
    pub generation: u64,
    pub depth: u64,
    pub merges: u64,
    pub parents: Vec<Hash>,
    pub skips: Vec<Hash>,
}

impl Ancestry {
    pub fn encode(&self) -> Vec<u8> {
        assert!(self.parents.len() <= PARENTS_MAX);
        assert!(self.skips.len() <= SKIPS_MAX);
        assert_eq!(self.parents.first(), self.skips.first());
        let mut writer = Writer::with_capacity(32 + (self.parents.len() + self.skips.len()) * 32);
        writer.u64(self.generation);
        writer.u64(self.depth);
        writer.u64(self.merges);
        writer.u8(self.parents.len() as u8);
        for parent in &self.parents {
            writer.hash(parent);
        }
        writer.u8(self.skips.len() as u8);
        for skip in &self.skips {
            writer.hash(skip);
        }
        writer.buf
    }

    pub fn decode(bytes: &[u8]) -> Option<Ancestry> {
        let mut reader = Reader::new(bytes);
        let generation = reader.u64().ok()?;
        let depth = reader.u64().ok()?;
        let merges = reader.u64().ok()?;
        let parents_count = reader.u8().ok()? as usize;
        if parents_count > PARENTS_MAX {
            return None;
        }
        let parents = (0..parents_count).map(|_| reader.hash().ok()).collect::<Option<Vec<Hash>>>()?;
        let skips_count = reader.u8().ok()? as usize;
        if skips_count > SKIPS_MAX {
            return None;
        }
        let skips = (0..skips_count).map(|_| reader.hash().ok()).collect::<Option<Vec<Hash>>>()?;
        reader.finish().ok()?;
        if parents.first() != skips.first() {
            return None;
        }
        Some(Ancestry {
            generation,
            depth,
            merges,
            parents,
            skips,
        })
    }

    pub fn first_parent(&self) -> Option<Hash> {
        self.parents.first().copied()
    }

    pub fn is_merge(&self) -> bool {
        self.parents.len() == 2
    }
}

impl<S: ObjectStore + RefStore> Repo<S> {
    pub fn get_derived(&self, kind: u8, key: &Hash) -> Result<Option<Vec<u8>>, Refusal> {
        Ok(self.store.get(Namespace::Derived(kind), key)?)
    }

    pub fn put_derived(&self, kind: u8, key: &Hash, bytes: &[u8]) -> Result<(), Refusal> {
        Ok(self.store.put(Namespace::Derived(kind), key, bytes)?)
    }

    pub(crate) fn derived_hash(&self, kind: u8, key: &Hash) -> Result<Option<Hash>, Refusal> {
        match self.get_derived(kind, key)? {
            None => Ok(None),
            Some(bytes) => {
                let array: [u8; 32] = bytes.try_into().map_err(|_| Refusal::Corrupt {
                    what: "derived hash",
                    key: *key,
                })?;
                Ok(Some(Hash(array)))
            }
        }
    }

    pub(crate) fn put_derived_hash(&self, kind: u8, key: &Hash, value: &Hash) -> Result<(), Refusal> {
        self.put_derived(kind, key, &value.0)
    }

    pub fn root_tree(&self, changeset: &Hash) -> Result<Hash, Refusal> {
        self.derived_tree(changeset, DERIVED_ROOT_TREE)
    }

    pub fn history_tree(&self, changeset: &Hash) -> Result<Hash, Refusal> {
        self.derived_tree(changeset, DERIVED_HISTORY_TREE)
    }

    fn derived_tree(&self, changeset: &Hash, kind: u8) -> Result<Hash, Refusal> {
        if let Some(hash) = self.derived_hash(kind, changeset)? {
            return Ok(hash);
        }
        let mut pending: Vec<(Hash, Changeset)> = Vec::new();
        let mut current = *changeset;
        let base = loop {
            if pending.len() as u64 >= DERIVE_CHANGESETS_MAX {
                return Err(Refusal::Full {
                    bound: "DERIVE_CHANGESETS_MAX",
                    value: pending.len() as u64,
                });
            }
            let loaded = self.changeset(&current)?;
            let parent = loaded.first_parent();
            pending.push((current, loaded));
            match parent {
                None => break self.empty_tree()?,
                Some(parent) => match self.derived_hash(kind, &parent)? {
                    Some(hash) => break hash,
                    None => current = parent,
                },
            }
        };
        self.derive_pending(changeset, kind, base, &pending)
    }

    pub fn root_tree_near(
        &self,
        changeset: &Hash,
        near: impl Fn(&Hash) -> Option<Hash>,
        steps_max: usize,
    ) -> Result<Option<Hash>, Refusal> {
        let mut pending: Vec<(Hash, Changeset)> = Vec::new();
        let mut current = *changeset;
        let base = loop {
            if let Some(root) = near(&current) {
                break root;
            }
            if pending.len() >= steps_max {
                return Ok(None);
            }
            let loaded = self.changeset(&current)?;
            let parent = loaded.first_parent();
            pending.push((current, loaded));
            match parent {
                None => break self.empty_tree()?,
                Some(parent) => current = parent,
            }
        };
        self.derive_pending(changeset, DERIVED_ROOT_TREE, base, &pending).map(Some)
    }

    fn derive_pending(&self, changeset: &Hash, kind: u8, mut base: Hash, pending: &[(Hash, Changeset)]) -> Result<Hash, Refusal> {
        let skipped = (self.config.canary == Canary::LazyTreeSkipsChange && pending.len() > 1).then_some(*changeset);
        for (id, loaded) in pending.iter().rev() {
            let flavor = if kind == DERIVED_ROOT_TREE {
                Flavor::Content
            } else {
                Flavor::History { changeset: *id }
            };
            if skipped != Some(*id) {
                base = self.rewrite_root(&base, &loaded.changes, flavor)?;
            }
            self.put_derived_hash(kind, id, &base)?;
        }
        Ok(base)
    }

    pub fn lookup(&self, changeset: &Hash, path: &Path) -> Result<Option<Entry>, Refusal> {
        self.lookup_in(&self.root_tree(changeset)?, path)
    }

    fn lookup_in(&self, root: &Hash, path: &Path) -> Result<Option<Entry>, Refusal> {
        match self.slot(root, path, &mut Trees::default())? {
            Slot::Present(entry) => Ok(Some(entry)),
            Slot::Absent | Slot::UnderFile { .. } => Ok(None),
        }
    }

    pub fn read_file(&self, changeset: &Hash, path: &Path) -> Result<Option<Vec<u8>>, Refusal> {
        self.read_file_in(&self.root_tree(changeset)?, path)
    }

    pub fn read_file_in(&self, root: &Hash, path: &Path) -> Result<Option<Vec<u8>>, Refusal> {
        match self.lookup_in(root, path)? {
            Some(Entry {
                kind: EntryKind::File(_),
                hash,
                ..
            }) => Ok(Some(self.get_blob(&hash)?)),
            _ => Ok(None),
        }
    }

    pub fn generation(&self, changeset: &Hash) -> Result<u64, Refusal> {
        Ok(self.ancestry(changeset)?.generation)
    }

    pub fn ancestry(&self, changeset: &Hash) -> Result<Ancestry, Refusal> {
        if let Some(found) = self.ancestry_stored(changeset)? {
            return Ok(found);
        }
        let mut known = AncestryMap::default();
        let mut stack: Vec<Hash> = vec![*changeset];
        let mut visits: u64 = 0;
        while let Some(&top) = stack.last() {
            if known.contains_key(&top) {
                stack.pop();
                continue;
            }
            visits += 1;
            if visits > DERIVE_CHANGESETS_MAX {
                return Err(Refusal::Full {
                    bound: "DERIVE_CHANGESETS_MAX",
                    value: visits,
                });
            }
            let parents = self.changeset(&top)?.parents;
            let mut missing: Vec<Hash> = Vec::new();
            for parent in &parents {
                if known.contains_key(parent) {
                    continue;
                }
                match self.ancestry_stored(parent)? {
                    Some(found) => {
                        known.insert(*parent, found);
                    }
                    None => missing.push(*parent),
                }
            }
            if missing.is_empty() {
                let computed = self.ancestry_compute(parents, &mut known)?;
                self.put_derived(DERIVED_ANCESTRY, &top, &computed.encode())?;
                known.insert(top, computed);
                stack.pop();
            } else {
                stack.extend(missing);
            }
        }
        Ok(known.remove(changeset).expect("ancestry derived"))
    }

    pub(crate) fn ancestry_stored(&self, changeset: &Hash) -> Result<Option<Ancestry>, Refusal> {
        match self.get_derived(DERIVED_ANCESTRY, changeset)? {
            None => Ok(None),
            Some(bytes) => Ancestry::decode(&bytes).map(Some).ok_or(Refusal::Corrupt {
                what: "ancestry",
                key: *changeset,
            }),
        }
    }

    pub(crate) fn ancestry_known(&self, changeset: &Hash, known: &mut AncestryMap) -> Result<Ancestry, Refusal> {
        self.ancestry_ref(changeset, known).cloned()
    }

    fn ancestry_ref<'a>(&self, changeset: &Hash, known: &'a mut AncestryMap) -> Result<&'a Ancestry, Refusal> {
        if !known.contains_key(changeset) {
            let found = self.ancestry(changeset)?;
            known.insert(*changeset, found);
        }
        Ok(known.get(changeset).expect("ancestry known"))
    }

    pub(crate) fn ancestry_compute(&self, parents: Vec<Hash>, known: &mut AncestryMap) -> Result<Ancestry, Refusal> {
        let Some(&first) = parents.first() else {
            return Ok(Ancestry {
                generation: 1,
                depth: 0,
                merges: 0,
                parents,
                skips: Vec::new(),
            });
        };
        let mut generation = self.ancestry_ref(&first, known)?.generation;
        if self.config.canary != Canary::GenerationIgnoresSecondParent {
            for parent in &parents[1..] {
                generation = generation.max(self.ancestry_ref(parent, known)?.generation);
            }
        }
        let mut skips = Vec::with_capacity(SKIPS_MAX);
        skips.push(first);
        let mut previous = first;
        while skips.len() < SKIPS_MAX {
            let level = skips.len();
            let wrong = self.config.canary == Canary::SkipListWrongJump && level >= 2;
            let record = self.ancestry_ref(&previous, known)?;
            let next = if wrong {
                record.skips.get(level).or(record.skips.get(level - 1))
            } else {
                record.skips.get(level - 1)
            };
            let Some(&next) = next else {
                break;
            };
            skips.push(next);
            previous = next;
        }
        Ok(Ancestry {
            generation: generation + 1,
            depth: known[&first].depth + 1,
            merges: known[&first].merges + u64::from(parents.len() == 2),
            parents,
            skips,
        })
    }
}
