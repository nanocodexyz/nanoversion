use crate::codec::{Reader, Writer};
use crate::hash::Hash;
use crate::model::{Change, Kind, PATH_COMPONENT_BYTES_MAX, Path};
use crate::name::Name;
use crate::repo::{Canary, Entry, EntryKind, Refusal, Repo, Tree};
use crate::store::{Namespace, ObjectStore, RefStore};
use std::collections::BTreeMap;
use std::sync::Arc;

pub const TREE_VERSION: u8 = 1;
const DIRECTORY_TAG: u8 = 0;

impl Tree {
    pub fn empty() -> Tree {
        Tree { entries: Vec::new() }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut writer = Writer::with_capacity(8 + self.entries.len() * 64);
        writer.u8(TREE_VERSION);
        writer.u32(u32::try_from(self.entries.len()).expect("tree entries fit u32"));
        for pair in self.entries.windows(2) {
            assert!(pair[0].name < pair[1].name, "tree entries sorted by name and unique");
        }
        for entry in &self.entries {
            writer.u8(match entry.kind {
                EntryKind::Directory => DIRECTORY_TAG,
                EntryKind::File(kind) => kind.tag(),
            });
            writer.str(&entry.name);
            writer.hash(&entry.hash);
            writer.u64(entry.bytes);
        }
        writer.buf
    }

    pub fn hash(&self) -> Hash {
        Hash::of(&self.encode())
    }

    pub fn decode(bytes: &[u8], entries_max: u64) -> Option<Tree> {
        let mut reader = Reader::new(bytes);
        if reader.u8().ok()? != TREE_VERSION {
            return None;
        }
        let count = reader.count(entries_max).ok()?;
        let mut entries: Vec<Entry> = Vec::with_capacity(count);
        for _ in 0..count {
            let tag = reader.u8().ok()?;
            let kind = if tag == DIRECTORY_TAG {
                EntryKind::Directory
            } else {
                EntryKind::File(Kind::from_tag(tag)?)
            };
            let name = reader.str(PATH_COMPONENT_BYTES_MAX as u64).ok()?;
            if name.contains('/') || Path::check(name).is_err() {
                return None;
            }
            let hash = reader.hash().ok()?;
            let bytes = reader.u64().ok()?;
            if let Some(last) = entries.last()
                && last.name.as_str() >= name
            {
                return None;
            }
            entries.push(Entry {
                name: Name::new(name),
                kind,
                hash,
                bytes,
            });
        }
        reader.finish().ok()?;
        Some(Tree { entries })
    }

    pub fn find(&self, name: &str) -> Option<&Entry> {
        self.entries
            .binary_search_by(|entry| entry.name.as_str().cmp(name))
            .ok()
            .map(|index| &self.entries[index])
    }

    pub fn bytes_total(&self) -> u64 {
        self.entries
            .iter()
            .fold(0u64, |total, entry| total.checked_add(entry.bytes).expect("tree bytes fit u64"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Slot {
    Absent,
    Present(Entry),
    UnderFile { depth: usize, entry: Entry },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flavor {
    Content,
    History { changeset: Hash },
}

pub struct Edit<'a> {
    pub parts: Vec<&'a str>,
    pub change: &'a Change,
    pub changeset: Option<Hash>,
}

impl<'a> Edit<'a> {
    pub fn all(changes: &'a [Change]) -> Vec<Edit<'a>> {
        changes
            .iter()
            .map(|change| Edit {
                parts: change.path().components().collect(),
                change,
                changeset: None,
            })
            .collect()
    }
}

#[derive(Default)]
pub struct Trees {
    loaded: BTreeMap<Hash, Arc<Tree>>,
}

impl Trees {
    pub fn load<S: ObjectStore + RefStore>(&mut self, repo: &Repo<S>, hash: &Hash) -> Result<&Tree, Refusal> {
        if !self.loaded.contains_key(hash) {
            let tree = repo.tree_shared(hash)?;
            self.loaded.insert(*hash, tree);
        }
        Ok(self.loaded.get(hash).expect("tree loaded"))
    }
}

impl<S: ObjectStore + RefStore> Repo<S> {
    pub fn tree(&self, hash: &Hash) -> Result<Tree, Refusal> {
        match self.tree_cache.get(hash) {
            Some(found) => Ok(Tree::clone(&found)),
            None => self.tree_read(hash),
        }
    }

    pub fn tree_shared(&self, hash: &Hash) -> Result<Arc<Tree>, Refusal> {
        if let Some(found) = self.tree_cache.get(hash) {
            return Ok(found);
        }
        let tree = Arc::new(self.tree_read(hash)?);
        self.tree_cache.insert(*hash, Arc::clone(&tree));
        Ok(tree)
    }

    fn tree_read(&self, hash: &Hash) -> Result<Tree, Refusal> {
        let bytes = self
            .store
            .get(Namespace::Tree, hash)?
            .ok_or(Refusal::Missing { what: "tree", key: *hash })?;
        if Hash::of(&bytes) != *hash {
            return Err(Refusal::Corrupt { what: "tree", key: *hash });
        }
        Tree::decode(&bytes, self.config.tree_entries_max).ok_or(Refusal::Corrupt { what: "tree", key: *hash })
    }

    pub fn put_tree(&self, tree: &Tree) -> Result<Hash, Refusal> {
        if tree.entries.len() as u64 > self.config.tree_entries_max {
            return Err(Refusal::Full {
                bound: "tree_entries_max",
                value: tree.entries.len() as u64,
            });
        }
        let bytes = tree.encode();
        let hash = Hash::of(&bytes);
        self.store.put(Namespace::Tree, &hash, &bytes)?;
        Ok(hash)
    }

    fn put_tree_unless(&self, tree: Tree, base: Option<&Hash>) -> Result<Hash, Refusal> {
        let bytes = tree.encode();
        let hash = Hash::of(&bytes);
        match base {
            Some(base) if *base == hash => {}
            Some(base) => self.store.put_delta(Namespace::Tree, &hash, &bytes, base)?,
            None => self.store.put(Namespace::Tree, &hash, &bytes)?,
        }
        self.tree_cache.insert(hash, Arc::new(tree));
        Ok(hash)
    }

    pub fn empty_tree(&self) -> Result<Hash, Refusal> {
        self.put_tree(&Tree::empty())
    }

    pub fn slot(&self, root: &Hash, path: &Path, trees: &mut Trees) -> Result<Slot, Refusal> {
        let parts: Vec<&str> = path.components().collect();
        let mut current = *root;
        for (index, part) in parts.iter().enumerate() {
            let tree = trees.load(self, &current)?;
            let Some(entry) = tree.find(part) else {
                return Ok(Slot::Absent);
            };
            if index + 1 == parts.len() {
                return Ok(Slot::Present(entry.clone()));
            }
            match entry.kind {
                EntryKind::Directory => current = entry.hash,
                EntryKind::File(_) => {
                    return Ok(Slot::UnderFile {
                        depth: index,
                        entry: entry.clone(),
                    });
                }
            }
        }
        unreachable!("paths have at least one component")
    }

    pub fn rewrite_root(&self, base: &Hash, changes: &[Change], flavor: Flavor) -> Result<Hash, Refusal> {
        self.rewrite_root_edits(base, &Edit::all(changes), flavor)
    }

    pub fn rewrite_root_edits(&self, base: &Hash, edits: &[Edit], flavor: Flavor) -> Result<Hash, Refusal> {
        let refs: Vec<&Edit> = edits.iter().collect();
        let tree = self.rewrite_directory(Some(base), &refs, 0, flavor)?;
        self.put_tree_unless(tree, Some(base))
    }

    fn rewrite_directory(&self, base: Option<&Hash>, edits: &[&Edit], depth: usize, flavor: Flavor) -> Result<Tree, Refusal> {
        let base_tree = match base {
            Some(hash) => self.tree_shared(hash)?,
            None => Arc::new(Tree::empty()),
        };
        let mut groups: BTreeMap<&str, Vec<&Edit>> = BTreeMap::new();
        for edit in edits {
            groups.entry(edit.parts[depth]).or_default().push(edit);
        }
        let mut entries: Vec<Entry> = Vec::with_capacity(base_tree.entries.len() + groups.len());
        let mut existing = base_tree.entries.iter().cloned().peekable();
        for (name, group) in groups {
            while let Some(entry) = existing.next_if(|entry| entry.name.as_str() < name) {
                entries.push(entry);
            }
            let current = existing.next_if(|entry| entry.name == name);
            if let Some(entry) = self.rewrite_entry(name, current, &group, depth, flavor)? {
                entries.push(entry);
            }
        }
        entries.extend(existing);
        if entries.len() as u64 > self.config.tree_entries_max {
            return Err(Refusal::Full {
                bound: "tree_entries_max",
                value: entries.len() as u64,
            });
        }
        Ok(Tree { entries })
    }

    fn rewrite_entry(
        &self,
        name: &str,
        current: Option<Entry>,
        group: &[&Edit],
        depth: usize,
        flavor: Flavor,
    ) -> Result<Option<Entry>, Refusal> {
        let leaf_edit = group.iter().find(|edit| edit.parts.len() == depth + 1);
        let leaf = leaf_edit.map(|edit| edit.change);
        let deeper: Vec<&Edit> = group.iter().copied().filter(|edit| edit.parts.len() > depth + 1).collect();
        let invalid = |what: &str| Refusal::Invalid {
            what: format!("{what}: {}", group[0].change.path().as_str()),
        };
        let current_is_directory = current.as_ref().map(|entry| entry.kind == EntryKind::Directory);
        match leaf {
            Some(Change::Put { kind, blob, bytes, .. }) => {
                if (current_is_directory == Some(true) || !deeper.is_empty()) && !self.empties(current.as_ref(), &deeper, depth, flavor)? {
                    return Err(invalid("put over a directory that stays non-empty"));
                }
                let hash = match flavor {
                    Flavor::Content => *blob,
                    Flavor::History { changeset } => leaf_edit.and_then(|edit| edit.changeset).unwrap_or(changeset),
                };
                Ok(Some(Entry {
                    name: Name::new(name),
                    kind: EntryKind::File(*kind),
                    hash,
                    bytes: *bytes,
                }))
            }
            Some(Change::Delete { .. }) => {
                if current_is_directory != Some(false) {
                    return Err(invalid("delete of a path that is not a file"));
                }
                if !deeper.is_empty() {
                    return self.rewrite_subdirectory(name, None, &deeper, depth, flavor);
                }
                if self.config.canary == Canary::TreeSkipsDelete {
                    return Ok(current);
                }
                Ok(None)
            }
            None => match current {
                None => self.rewrite_subdirectory(name, None, &deeper, depth, flavor),
                Some(entry) if entry.kind == EntryKind::Directory => {
                    self.rewrite_subdirectory(name, Some(&entry.hash), &deeper, depth, flavor)
                }
                Some(_) => Err(invalid("path under a file")),
            },
        }
    }

    fn empties(&self, current: Option<&Entry>, deeper: &[&Edit], depth: usize, flavor: Flavor) -> Result<bool, Refusal> {
        let Some(entry) = current.filter(|entry| entry.kind == EntryKind::Directory) else {
            return Ok(false);
        };
        if deeper.is_empty() {
            return Ok(false);
        }
        Ok(self
            .rewrite_subdirectory(&entry.name, Some(&entry.hash), deeper, depth, flavor)?
            .is_none())
    }

    fn rewrite_subdirectory(
        &self,
        name: &str,
        base: Option<&Hash>,
        edits: &[&Edit],
        depth: usize,
        flavor: Flavor,
    ) -> Result<Option<Entry>, Refusal> {
        assert!(!edits.is_empty());
        let tree = self.rewrite_directory(base, edits, depth + 1, flavor)?;
        if tree.entries.is_empty() && self.config.canary != Canary::TreeKeepsEmptyDirectory {
            return Ok(None);
        }
        let bytes = tree.bytes_total();
        let hash = self.put_tree_unless(tree, base)?;
        Ok(Some(Entry {
            name: Name::new(name),
            kind: EntryKind::Directory,
            hash,
            bytes,
        }))
    }
}
