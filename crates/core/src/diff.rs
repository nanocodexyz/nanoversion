use crate::hash::Hash;
use crate::model::{Change, Path};
use crate::repo::{Canary, Entry, EntryKind, Refusal, Repo, Tree};
use crate::store::{ObjectStore, RefStore};
use std::cmp::Ordering;

pub const DIFF_CHANGES_MAX: u64 = 1 << 20;

impl<S: ObjectStore + RefStore> Repo<S> {
    pub fn diff(&self, from: &Hash, to: &Hash) -> Result<Vec<Change>, Refusal> {
        let from_root = self.root_tree(from)?;
        let to_root = self.root_tree(to)?;
        self.diff_trees(&from_root, &to_root)
    }

    pub fn diff_trees(&self, from: &Hash, to: &Hash) -> Result<Vec<Change>, Refusal> {
        let mut out: Vec<Change> = Vec::new();
        self.diff_directory("", Some(from), Some(to), &mut out)?;
        out.sort_by(|left, right| left.path().cmp(right.path()));
        Ok(out)
    }

    fn diff_directory(&self, prefix: &str, from: Option<&Hash>, to: Option<&Hash>, out: &mut Vec<Change>) -> Result<(), Refusal> {
        if from == to {
            return Ok(());
        }
        let from_tree = match from {
            Some(hash) => self.tree(hash)?,
            None => Tree::empty(),
        };
        let to_tree = match to {
            Some(hash) => self.tree(hash)?,
            None => Tree::empty(),
        };
        let mut left = from_tree.entries.iter().peekable();
        let mut right = to_tree.entries.iter().peekable();
        loop {
            let order = match (left.peek(), right.peek()) {
                (None, None) => return Ok(()),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (Some(old), Some(new)) => old.name.cmp(&new.name),
            };
            match order {
                Ordering::Less => self.diff_entry(prefix, left.next(), None, out)?,
                Ordering::Greater => self.diff_entry(prefix, None, right.next(), out)?,
                Ordering::Equal => self.diff_entry(prefix, left.next(), right.next(), out)?,
            }
        }
    }

    fn diff_entry(&self, prefix: &str, old: Option<&Entry>, new: Option<&Entry>, out: &mut Vec<Change>) -> Result<(), Refusal> {
        if old == new {
            return Ok(());
        }
        if self.config.canary == Canary::DiffIgnoresKind && old.zip(new).is_some_and(|(old, new)| old.hash == new.hash) {
            return Ok(());
        }
        let name = old.or(new).map(|entry| entry.name.as_str()).expect("an entry on one side");
        let joined = if prefix.is_empty() {
            name.to_string()
        } else {
            format!("{prefix}/{name}")
        };
        let directory = |entry: Option<&Entry>| entry.filter(|entry| entry.kind == EntryKind::Directory).map(|entry| entry.hash);
        let old_directory = directory(old);
        let new_directory = directory(new);
        if old_directory.is_some() || new_directory.is_some() {
            self.diff_directory(&joined, old_directory.as_ref(), new_directory.as_ref(), out)?;
        }
        let path = || {
            Path::new(&joined).map_err(|_| Refusal::Invalid {
                what: format!("tree path: {joined}"),
            })
        };
        let new_file = new.filter(|entry| entry.kind != EntryKind::Directory);
        let old_file = old.filter(|entry| entry.kind != EntryKind::Directory);
        let change = match (old_file, new_file) {
            (_, Some(entry)) => {
                let EntryKind::File(kind) = entry.kind else {
                    unreachable!("files only")
                };
                Some(Change::Put {
                    path: path()?,
                    kind,
                    blob: entry.hash,
                    bytes: entry.bytes,
                })
            }
            (Some(_), None) => Some(Change::Delete { path: path()? }),
            (None, None) => None,
        };
        if let Some(change) = change {
            if out.len() as u64 >= DIFF_CHANGES_MAX {
                return Err(Refusal::Full {
                    bound: "DIFF_CHANGES_MAX",
                    value: out.len() as u64 + 1,
                });
            }
            out.push(change);
        }
        Ok(())
    }
}
