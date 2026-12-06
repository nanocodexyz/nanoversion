use crate::hash::Hash;
use crate::lines::{Merged, is_text, merge3};
use crate::model::{Change, Changeset, Kind, Path};
use crate::repo::{Conflict, Entry, EntryKind, Refusal, Repo};
use crate::store::{ObjectStore, RefStore};
use crate::tree::{Slot, Trees};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Proposer {
    Ours,
    Theirs,
}

struct Sides<'a> {
    base: &'a Hash,
    parent: &'a Hash,
    proposer: Proposer,
}

impl<S: ObjectStore + RefStore> Repo<S> {
    pub fn rebase(&self, changeset: &Hash, onto: &Hash) -> Result<Hash, Refusal> {
        let loaded = self.changeset(changeset)?;
        if loaded.parents.len() > 1 {
            return Err(Refusal::Invalid {
                what: format!("rebase of a merge changeset {changeset}"),
            });
        }
        if loaded.first_parent() == Some(*onto) {
            return Ok(*changeset);
        }
        let changes = self.rebased_changes(&loaded, onto, &mut Trees::default())?;
        let rebased = Changeset {
            parents: vec![*onto],
            author: loaded.author,
            message: loaded.message,
            time_ms: loaded.time_ms,
            changes,
        };
        self.store_changeset(&rebased)
    }

    pub(crate) fn rebased_changes(&self, loaded: &Changeset, onto: &Hash, trees: &mut Trees) -> Result<Vec<Change>, Refusal> {
        let base = match loaded.first_parent() {
            Some(parent) => self.root_tree(&parent)?,
            None => self.empty_tree()?,
        };
        let parent = self.root_tree(onto)?;
        let sides = Sides {
            base: &base,
            parent: &parent,
            proposer: Proposer::Ours,
        };
        let changes = self.resolve(&sides, &loaded.changes, trees)?;
        if changes.is_empty() && !loaded.changes.is_empty() {
            return Err(Refusal::AlreadyPresent { onto: *onto });
        }
        Ok(changes)
    }

    pub fn merge(&self, ours: &Hash, theirs: &Hash, author: &str, message: &str, time_ms: u64) -> Result<Hash, Refusal> {
        let base = match self.merge_base(ours, theirs)? {
            Some(base) => self.root_tree(&base)?,
            None => self.empty_tree()?,
        };
        let parent = self.root_tree(ours)?;
        let proposed = self.diff_trees(&base, &self.root_tree(theirs)?)?;
        let sides = Sides {
            base: &base,
            parent: &parent,
            proposer: Proposer::Theirs,
        };
        let changes = self.resolve(&sides, &proposed, &mut Trees::default())?;
        let merged = Changeset {
            parents: vec![*ours, *theirs],
            author: author.to_string(),
            message: message.to_string(),
            time_ms,
            changes,
        };
        self.check_limits(&merged)?;
        self.store_changeset(&merged)
    }

    fn resolve(&self, sides: &Sides, proposed: &[Change], trees: &mut Trees) -> Result<Vec<Change>, Refusal> {
        let mut changes: Vec<Change> = Vec::with_capacity(proposed.len());
        let mut conflicts: Vec<Path> = Vec::new();
        for change in proposed {
            let path = change.path();
            let base = self.slot(sides.base, path, trees)?;
            let parent = self.slot(sides.parent, path, trees)?;
            let proposal = match change {
                Change::Put { path, kind, blob, bytes } => Slot::Present(Entry {
                    name: crate::name::Name::new(path.components().last().expect("path has a component")),
                    kind: EntryKind::File(*kind),
                    hash: *blob,
                    bytes: *bytes,
                }),
                Change::Delete { .. } => Slot::Absent,
            };
            if parent == base {
                changes.push(change.clone());
            } else if proposal == parent || proposal == base || (proposal == Slot::Absent && holds_no_file(&parent)) {
                continue;
            } else {
                match self.merge_file(sides.proposer, &base, &parent, &proposal)? {
                    Some((kind, merged)) => {
                        let bytes = merged.len() as u64;
                        let blob = self.put_blob(&merged)?;
                        if matches!(&parent, Slot::Present(entry) if entry.kind == EntryKind::File(kind) && entry.hash == blob) {
                            continue;
                        }
                        changes.push(Change::Put {
                            path: path.clone(),
                            kind,
                            blob,
                            bytes,
                        });
                    }
                    None => conflicts.push(path.clone()),
                }
            }
        }
        if !conflicts.is_empty() {
            return Err(Refusal::Conflict(Conflict { paths: conflicts }));
        }
        Ok(changes)
    }

    fn merge_file(&self, proposer: Proposer, base: &Slot, parent: &Slot, proposal: &Slot) -> Result<Option<(Kind, Vec<u8>)>, Refusal> {
        let (Some((base_kind, base_hash)), Some((parent_kind, parent_hash)), Some((proposal_kind, proposal_hash))) =
            (mergeable(base), mergeable(parent), mergeable(proposal))
        else {
            return Ok(None);
        };
        let kind = if parent_kind == base_kind {
            proposal_kind
        } else if proposal_kind == base_kind || proposal_kind == parent_kind {
            parent_kind
        } else {
            return Ok(None);
        };
        let base_bytes = self.get_blob(&base_hash)?;
        let parent_bytes = self.get_blob(&parent_hash)?;
        let proposal_bytes = self.get_blob(&proposal_hash)?;
        if !is_text(&base_bytes) || !is_text(&parent_bytes) || !is_text(&proposal_bytes) {
            return Ok(None);
        }
        let (ours, theirs) = match proposer {
            Proposer::Ours => (&proposal_bytes, &parent_bytes),
            Proposer::Theirs => (&parent_bytes, &proposal_bytes),
        };
        match merge3(&base_bytes, ours, theirs, self.config.merge_lines_max, self.config.canary)? {
            Merged::Clean(bytes) => Ok(Some((kind, bytes))),
            Merged::Conflict => Ok(None),
        }
    }
}

fn holds_no_file(slot: &Slot) -> bool {
    match slot {
        Slot::UnderFile { .. } => true,
        Slot::Present(entry) => entry.kind == EntryKind::Directory,
        Slot::Absent => false,
    }
}

fn mergeable(slot: &Slot) -> Option<(Kind, Hash)> {
    match slot {
        Slot::Present(Entry {
            kind: EntryKind::File(kind @ (Kind::File | Kind::Executable)),
            hash,
            ..
        }) => Some((*kind, *hash)),
        _ => None,
    }
}
