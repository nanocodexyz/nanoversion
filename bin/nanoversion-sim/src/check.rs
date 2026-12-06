use crate::fault::{Counts, FaultRates, FaultStore};
use crate::prng::Prng;
use crate::sim::{Checked, Invariant, MAIN, Sim};
use nanoversion_core::{Change, EntryKind, FramedStore, Hash, MemoryStore, Namespace, ObjectStore, RefStore, Refusal, Repo};
use std::collections::{BTreeMap, BTreeSet};

pub const FULL_CHECK_STEPS: u64 = 128;
pub const HISTORY_CHECK_LIMIT: u64 = 8;
pub const ANCESTRY_SAMPLE_COMMITS: usize = 256;
pub const FRESH_HEADS_SAMPLED: usize = 4;
pub const FRESH_PATHS_SAMPLED: usize = 3;
pub const COST_FIXED_OPERATIONS: u64 = 32;
pub const COST_OPERATIONS_PER_CHANGE_LEVEL: u64 = 6;
pub const COST_OPERATIONS_PER_GENERATION: u64 = 4;
pub const BLOB_OPERATIONS_MAX: u64 = 1;

#[derive(Debug, Clone, Copy)]
pub struct Cost {
    pub changes: u64,
    pub depth: u64,
    pub attempts: u64,
    pub distance: u64,
    pub blobs: u64,
}

impl Cost {
    pub fn change(changes: u64, depth: u64, attempts: u64) -> Cost {
        Cost {
            changes,
            depth,
            attempts,
            distance: 0,
            blobs: 0,
        }
    }

    pub fn blob() -> Cost {
        Cost {
            blobs: 1,
            ..Cost::change(0, 0, 0)
        }
    }

    pub fn bound(&self, skip_levels: u64) -> u64 {
        let per_attempt = COST_FIXED_OPERATIONS + skip_levels + COST_OPERATIONS_PER_CHANGE_LEVEL * self.changes * (self.depth + 1);
        self.attempts * per_attempt + COST_OPERATIONS_PER_GENERATION * self.distance + BLOB_OPERATIONS_MAX * self.blobs
    }
}

impl Sim {
    pub fn check_cost(&mut self, what: &str, counts: Counts, cost: Cost) -> Checked<()> {
        let operations = counts.operations();
        let generation = self.generations[&self.head()];
        let bound = cost.bound(u64::from(u64::BITS - generation.leading_zeros()) + 1);
        self.stats.operations_max = self.stats.operations_max.max(operations);
        if operations > bound {
            return Err(self.violation(
                Invariant::Cost,
                format!("{what} used {operations} store operations, bound {bound} ({counts:?})"),
            ));
        }
        Ok(())
    }

    pub fn check_step(&mut self) -> Checked<()> {
        self.check_objects()?;
        if self.heads.len() >= 2 {
            let from = self.heads[self.prng.index(self.heads.len())];
            let to = self.heads[self.prng.index(self.heads.len())];
            self.check_diff(&from, &to, None)?;
        }
        self.check_ancestry()?;
        self.check_read()
    }

    fn check_read(&mut self) -> Checked<()> {
        let head = self.heads[self.prng.index(self.heads.len())];
        let files = &self.snapshots[&head].files;
        if files.is_empty() {
            return Ok(());
        }
        let name = files.keys().nth(self.prng.index(files.len())).expect("index in range").clone();
        let file = files[&name].clone();
        let path = crate::sim::path(&name);
        let bytes = self.expect(self.repo.read_file(&head, &path), Invariant::Model, "read_file")?;
        let entry = self.expect(self.repo.lookup(&head, &path), Invariant::Model, "lookup")?;
        let missing = crate::sim::path(&format!("{name}.missing"));
        let absent = self.expect(self.repo.read_file(&head, &missing), Invariant::Model, "read_file")?;
        let entry_matches = entry.is_some_and(|entry| entry.kind == EntryKind::File(file.kind) && entry.hash == file.hash);
        if bytes.as_deref() != Some(&file.bytes[..]) || !entry_matches || absent.is_some() {
            return Err(self.violation(
                Invariant::Model,
                format!("read_file/lookup of '{name}' at {head:?} disagrees with the reference"),
            ));
        }
        Ok(())
    }

    pub fn check_diff(&mut self, from: &Hash, to: &Hash, exact: Option<&[Change]>) -> Checked<()> {
        let changes = self.expect(self.repo.diff(from, to), Invariant::Diff, "diff")?;
        if let Some(exact) = exact
            && changes != exact
        {
            return Err(self.violation(Invariant::Diff, format!("diff({from:?}, {to:?}) is not the committed change list")));
        }
        let mut files: BTreeMap<String, (nanoversion_core::Kind, Hash)> = match self.snapshots.get(from) {
            Some(snapshot) => snapshot
                .files
                .iter()
                .map(|(name, file)| (name.clone(), (file.kind, file.hash)))
                .collect(),
            None => return Ok(()),
        };
        for pair in changes.windows(2) {
            if pair[0].path() >= pair[1].path() {
                return Err(self.violation(Invariant::Diff, format!("diff({from:?}, {to:?}) is not sorted and unique")));
            }
        }
        for change in &changes {
            let name = change.path().as_str().to_string();
            let applied = match change {
                Change::Put { kind, blob, .. } => files.insert(name.clone(), (*kind, *blob)) != Some((*kind, *blob)),
                Change::Delete { .. } => files.remove(&name).is_some(),
            };
            if !applied {
                return Err(self.violation(
                    Invariant::Diff,
                    format!("diff({from:?}, {to:?}) entry for '{name}' changes nothing"),
                ));
            }
        }
        let Some(target) = self.snapshots.get(to) else {
            return Ok(());
        };
        let expected: BTreeMap<String, (nanoversion_core::Kind, Hash)> = target
            .files
            .iter()
            .map(|(name, file)| (name.clone(), (file.kind, file.hash)))
            .collect();
        if files != expected {
            return Err(self.violation(
                Invariant::Diff,
                format!("diff({from:?}, {to:?}) applied to the source does not give the target"),
            ));
        }
        Ok(())
    }

    fn check_objects(&mut self) -> Checked<()> {
        let fresh = self.repo.store.log_range(self.objects_checked);
        self.objects_checked += fresh.len();
        for (namespace, key) in &fresh {
            self.check_object(&self.repo, *namespace, key)?;
        }
        self.check_frames(&fresh)
    }

    fn check_object(&self, repo: &Repo<FaultStore>, namespace: Namespace, key: &Hash) -> Checked<()> {
        let bytes = repo
            .store
            .memory
            .get(namespace, key)
            .expect("memory get")
            .expect("logged object exists");
        let addressed = matches!(namespace, Namespace::Blob | Namespace::Changeset | Namespace::Tree);
        if addressed && Hash::of(&bytes) != *key {
            return Err(self.violation(
                Invariant::Addressing,
                format!("{} object {key:?} is not keyed by its hash", namespace.prefix()),
            ));
        }
        if namespace == Namespace::Changeset {
            let changeset = self.expect(repo.changeset(key), Invariant::Addressing, "decode changeset")?;
            if changeset.encode() != bytes {
                return Err(self.violation(Invariant::Addressing, format!("changeset {key:?} does not round-trip")));
            }
        }
        if namespace == Namespace::Tree {
            self.check_tree(repo, key)?;
        }
        Ok(())
    }

    fn check_tree(&self, repo: &Repo<FaultStore>, key: &Hash) -> Checked<()> {
        let tree = self.expect(repo.tree(key), Invariant::Addressing, "decode tree")?;
        for pair in tree.entries.windows(2) {
            if pair[0].name >= pair[1].name {
                return Err(self.violation(
                    Invariant::Addressing,
                    format!("tree {key:?} entries not sorted: '{}' then '{}'", pair[0].name, pair[1].name),
                ));
            }
        }
        for entry in &tree.entries {
            if entry.name.is_empty() || entry.name.contains('/') || entry.name == "." || entry.name == ".." {
                return Err(self.violation(Invariant::Addressing, format!("tree {key:?} has entry name '{}'", entry.name)));
            }
            let namespace = if entry.kind == EntryKind::Directory {
                Namespace::Tree
            } else {
                Namespace::Blob
            };
            let child = repo.store.memory.get(namespace, &entry.hash).expect("memory get");
            let valid = match (&child, entry.kind) {
                (Some(_), EntryKind::Directory) => {
                    let subtree = self.expect(repo.tree(&entry.hash), Invariant::Addressing, "decode subtree")?;
                    let bytes: u64 = subtree.entries.iter().map(|child| child.bytes).sum();
                    !subtree.entries.is_empty() && bytes == entry.bytes
                }
                (Some(bytes), EntryKind::File(_)) => bytes.len() as u64 == entry.bytes,
                (None, EntryKind::File(_)) => repo
                    .store
                    .memory
                    .get(Namespace::Changeset, &entry.hash)
                    .expect("memory get")
                    .is_some(),
                (None, EntryKind::Directory) => false,
            };
            if !valid {
                return Err(self.violation(
                    Invariant::Addressing,
                    format!(
                        "tree {key:?} entry '{}' references a missing, empty or mis-sized object {:?} (faults so far {})",
                        entry.name, entry.hash, self.stats.faults
                    ),
                ));
            }
        }
        Ok(())
    }

    pub fn check_touched(&mut self, head: &Hash) -> Checked<()> {
        let touched: Vec<String> = self.snapshots[head].touched.iter().cloned().collect();
        for name in touched {
            self.check_blame_history(&self.repo, head, &name, HISTORY_CHECK_LIMIT)?;
        }
        Ok(())
    }

    pub fn model_history(&self, head: &Hash, name: &str, limit: u64) -> Vec<Hash> {
        let mut out = Vec::new();
        let mut cursor = Some(self.snapshots[head].index);
        while let Some(at) = cursor
            && (out.len() as u64) < limit
            && self.snapshots[&self.heads[at]].files.contains_key(name)
        {
            let Some(found) = (0..=at)
                .rev()
                .find(|index| self.snapshots[&self.heads[*index]].touched.contains(name))
            else {
                break;
            };
            out.push(self.heads[found]);
            cursor = found.checked_sub(1);
        }
        out
    }

    fn reference_ancestors(&self, start: &Hash) -> BTreeSet<Hash> {
        let mut seen = BTreeSet::new();
        let mut stack = vec![*start];
        while let Some(node) = stack.pop() {
            if seen.insert(node) {
                stack.extend(self.parents[&node].iter().copied());
            }
        }
        seen
    }

    fn check_ancestry(&mut self) -> Checked<()> {
        let recent = self.commits.len().saturating_sub(ANCESTRY_SAMPLE_COMMITS);
        let commit = self.commits[recent + self.prng.index(self.commits.len() - recent)];
        let head = self.heads[self.prng.index(self.heads.len())];
        let (commit_ancestors, head_ancestors) = (self.reference_ancestors(&commit), self.reference_ancestors(&head));
        for (ancestor, descendant, ancestors) in [(commit, head, &head_ancestors), (head, commit, &commit_ancestors)] {
            let actual = self.expect(self.repo.is_ancestor(&ancestor, &descendant), Invariant::Derived, "is_ancestor")?;
            if actual != ancestors.contains(&ancestor) {
                return Err(self.violation(Invariant::Derived, format!("is_ancestor({ancestor:?}, {descendant:?}) is {actual}")));
            }
        }
        let common: Vec<(u64, Hash)> = commit_ancestors
            .intersection(&head_ancestors)
            .map(|node| (self.generations[node], *node))
            .collect();
        let generation_max = common.iter().map(|(generation, _)| *generation).max();
        let best: Vec<Hash> = common
            .iter()
            .filter(|(generation, _)| Some(*generation) == generation_max)
            .map(|(_, node)| *node)
            .collect();
        if best.len() > 1 {
            return Ok(());
        }
        let actual = self.expect(self.repo.merge_base(&commit, &head), Invariant::Derived, "merge_base")?;
        if actual != best.first().copied() {
            return Err(self.violation(
                Invariant::Derived,
                format!("merge_base({commit:?}, {head:?}) is {actual:?}, reference {best:?}"),
            ));
        }
        Ok(())
    }

    pub fn check_blame_history(&self, repo: &Repo<FaultStore>, head: &Hash, name: &str, limit: u64) -> Checked<()> {
        let path = crate::sim::path(name);
        let prefix = format!("{name}/");
        let directory = self.snapshots[head]
            .files
            .range(prefix.clone()..)
            .next()
            .is_some_and(|(other, _)| other.starts_with(&prefix));
        let history = match repo.history(head, &path, limit) {
            Err(Refusal::Invalid { .. }) if directory => return Ok(()),
            result => self.expect(result, Invariant::BlameHistory, "history")?,
        };
        let expected = self.model_history(head, name, limit);
        if history != expected {
            return Err(self.violation(
                Invariant::BlameHistory,
                format!("history of '{name}' at {head:?} is {history:?}, reference {expected:?}"),
            ));
        }
        let Some(lines) = self.snapshots[head].blame.get(name) else {
            return Ok(());
        };
        let ranges = self.expect(repo.blame(head, &path), Invariant::BlameHistory, "blame")?;
        let mut blamed = Vec::with_capacity(lines.len());
        for (first, count, changeset) in ranges {
            if first != blamed.len() as u64 || count == 0 {
                return Err(self.violation(
                    Invariant::BlameHistory,
                    format!("blame of '{name}' at {head:?} has a gap or overlap at line {first}"),
                ));
            }
            blamed.extend(std::iter::repeat_n(changeset, count as usize));
        }
        if blamed != **lines {
            let line = blamed
                .iter()
                .zip(lines.iter())
                .position(|(got, want)| got != want)
                .unwrap_or(blamed.len().min(lines.len()));
            return Err(self.violation(
                Invariant::BlameHistory,
                format!(
                    "blame of '{name}' at {head:?} differs from the reference at line {line} of {}",
                    lines.len()
                ),
            ));
        }
        Ok(())
    }

    pub fn check_full(&mut self) -> Checked<()> {
        let head = self.head();
        let files = self.snapshots[&head].files.clone();
        self.compare_tree(&head, &files, crate::sim::Invariant::Model)?;
        let limit = self.heads.len() as u64 + 1;
        for name in files.keys() {
            self.check_blame_history(&self.repo, &head, name, limit)?;
        }
        self.check_fresh()?;
        self.check_mirror()
    }

    fn check_fresh(&mut self) -> Checked<()> {
        let memory = FramedStore::open(MemoryStore::new(), self.framed.clone()).expect("open framed memory store");
        for (namespace, key) in self.repo.store.keys() {
            if matches!(namespace, Namespace::Blob | Namespace::Changeset) {
                let bytes = self
                    .repo
                    .store
                    .memory
                    .get(namespace, &key)
                    .expect("memory get")
                    .expect("logged object");
                memory.put(namespace, &key, &bytes).expect("memory put");
            }
        }
        memory.compare_and_swap(MAIN, None, self.head()).expect("memory swap");
        let fresh = Repo::new(FaultStore::new(memory, Prng::new(0), FaultRates::NONE), self.config.clone());
        let mut sampled = vec![self.head()];
        for _ in 0..FRESH_HEADS_SAMPLED {
            sampled.push(self.heads[self.prng.index(self.heads.len())]);
        }
        for head in sampled {
            self.check_fresh_head(&fresh, &head)?;
        }
        for (namespace, key) in fresh.store.keys() {
            let ours = self.repo.store.memory.get(namespace, &key).expect("memory get");
            let theirs = fresh.store.memory.get(namespace, &key).expect("memory get");
            if ours.is_some() && ours != theirs {
                return Err(self.violation(
                    Invariant::Derived,
                    format!("{} object {key:?} differs between incremental and from-scratch", namespace.prefix()),
                ));
            }
        }
        Ok(())
    }

    fn check_fresh_head(&mut self, fresh: &Repo<FaultStore>, head: &Hash) -> Checked<()> {
        let incremental = (self.repo.root_tree(head), self.repo.generation(head));
        let scratch = (fresh.root_tree(head), fresh.generation(head));
        if incremental != scratch {
            return Err(self.violation(
                Invariant::Derived,
                format!("root tree and generation of {head:?}: incremental {incremental:?}, from scratch {scratch:?}"),
            ));
        }
        let files = &self.snapshots[head].files;
        let names: Vec<String> = (0..FRESH_PATHS_SAMPLED.min(files.len()))
            .map(|_| files.keys().nth(self.prng.index(files.len())).expect("index in range").clone())
            .collect();
        for name in names {
            let path = crate::sim::path(&name);
            let incremental = (self.repo.history(head, &path, HISTORY_CHECK_LIMIT), self.repo.blame(head, &path));
            let scratch = (fresh.history(head, &path, HISTORY_CHECK_LIMIT), fresh.blame(head, &path));
            if incremental != scratch {
                return Err(self.violation(
                    Invariant::Derived,
                    format!("history and blame of '{name}' at {head:?} differ between incremental and from scratch"),
                ));
            }
            self.check_blame_history(fresh, head, &name, HISTORY_CHECK_LIMIT)?;
        }
        Ok(())
    }
}
