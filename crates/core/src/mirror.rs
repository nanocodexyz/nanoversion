use crate::derived::DERIVED_ROOT_TREE;
use crate::hash::Hash;
use crate::model::{Change, Changeset};
use crate::repo::{Canary, Refusal, Repo};
use crate::store::{Namespace, ObjectStore, RefStore, enter_put_batch};
use crate::tree::{Slot, Trees};
use std::collections::{BTreeMap, BTreeSet};

pub const MIRROR_REF_PREFIX_SKIPPED: &str = "nv/";
pub const MIRROR_DERIVE_BATCH_CHANGESETS_MAX: usize = 512;

#[derive(Debug, Clone)]
pub struct MirrorConfig {
    pub changesets_max: u64,
    pub derive: bool,
    pub ref_attempts_max: u32,
}

impl MirrorConfig {
    pub fn standard() -> MirrorConfig {
        MirrorConfig {
            changesets_max: 1 << 22,
            derive: true,
            ref_attempts_max: 16,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MirrorReport {
    pub refs: u64,
    pub refs_moved: u64,
    pub changesets: u64,
    pub blobs: u64,
    pub blob_deltas: u64,
    pub blob_bytes: u64,
}

pub fn mirror<S, D>(source: &Repo<S>, destination: &Repo<D>, config: &MirrorConfig) -> Result<MirrorReport, Refusal>
where
    S: ObjectStore + RefStore,
    D: ObjectStore + RefStore,
{
    let refs: Vec<(String, Hash)> = source
        .store
        .list_refs("")?
        .into_iter()
        .filter(|(name, _)| !name.starts_with(MIRROR_REF_PREFIX_SKIPPED))
        .collect();
    let heads: Vec<Hash> = refs.iter().map(|(_, head)| *head).collect();
    let missing = missing_changesets(source, destination, &heads, config)?;
    let mut report = MirrorReport {
        refs: refs.len() as u64,
        ..MirrorReport::default()
    };
    {
        let _batch = enter_put_batch();
        let mut pending: Vec<Hash> = Vec::with_capacity(MIRROR_DERIVE_BATCH_CHANGESETS_MAX);
        for (id, changeset) in topological(missing, source.config.canary) {
            copy_changeset(source, destination, &id, &changeset, config, &mut pending, &mut report)?;
        }
        derive_pending(destination, &mut pending)?;
    }
    destination.store.put_many(&[])?;
    for (name, head) in &refs {
        report.refs_moved += u64::from(move_ref(destination, name, *head, config)?);
    }
    Ok(report)
}

fn missing_changesets<S, D>(
    source: &Repo<S>,
    destination: &Repo<D>,
    heads: &[Hash],
    config: &MirrorConfig,
) -> Result<BTreeMap<Hash, Changeset>, Refusal>
where
    S: ObjectStore + RefStore,
    D: ObjectStore + RefStore,
{
    let mut missing: BTreeMap<Hash, Changeset> = BTreeMap::new();
    let mut present: BTreeSet<Hash> = BTreeSet::new();
    let mut stack: Vec<Hash> = heads.to_vec();
    while let Some(id) = stack.pop() {
        if missing.contains_key(&id) || present.contains(&id) {
            continue;
        }
        if destination.store.get(Namespace::Changeset, &id)?.is_some() {
            present.insert(id);
            continue;
        }
        if missing.len() as u64 >= config.changesets_max {
            return Err(Refusal::Full {
                bound: "mirror changesets_max",
                value: missing.len() as u64,
            });
        }
        let changeset = source.changeset(&id)?;
        let followed = match source.config.canary {
            Canary::MirrorFollowsFirstParentOnly => changeset.parents.len().min(1),
            _ => changeset.parents.len(),
        };
        stack.extend(changeset.parents[..followed].iter().rev());
        missing.insert(id, changeset);
    }
    Ok(missing)
}

fn topological(mut missing: BTreeMap<Hash, Changeset>, canary: Canary) -> Vec<(Hash, Changeset)> {
    let roots: Vec<Hash> = missing.keys().copied().collect();
    let mut order: Vec<(Hash, Changeset)> = Vec::with_capacity(missing.len());
    let mut expanded: BTreeSet<Hash> = BTreeSet::new();
    for root in roots {
        let mut stack: Vec<Hash> = vec![root];
        while let Some(&top) = stack.last() {
            let Some(changeset) = missing.get(&top) else {
                stack.pop();
                continue;
            };
            if expanded.insert(top) {
                let followed = match canary {
                    Canary::MirrorFollowsFirstParentOnly => changeset.parents.len().min(1),
                    _ => changeset.parents.len(),
                };
                let pending: Vec<Hash> = changeset.parents[..followed]
                    .iter()
                    .rev()
                    .filter(|parent| missing.contains_key(parent))
                    .copied()
                    .collect();
                stack.extend(pending);
                continue;
            }
            stack.pop();
            let changeset = missing.remove(&top).expect("expanded changeset is missing");
            order.push((top, changeset));
        }
    }
    assert!(missing.is_empty());
    order
}

fn derive_pending<D>(destination: &Repo<D>, pending: &mut Vec<Hash>) -> Result<(), Refusal>
where
    D: ObjectStore + RefStore,
{
    for id in pending.iter().rev() {
        destination.root_tree(id)?;
        destination.history_tree(id)?;
        destination.ancestry(id)?;
    }
    pending.clear();
    Ok(())
}

fn base_root<S, D>(source: &Repo<S>, destination: &Repo<D>, parent: &Hash, pending: &mut Vec<Hash>) -> Result<Option<(Hash, bool)>, Refusal>
where
    S: ObjectStore + RefStore,
    D: ObjectStore + RefStore,
{
    let deferred = pending.contains(parent);
    if !deferred && let Some(root) = destination.derived_hash(DERIVED_ROOT_TREE, parent)? {
        return Ok(Some((root, true)));
    }
    if let Some(root) = source.derived_hash(DERIVED_ROOT_TREE, parent)? {
        return Ok(Some((root, false)));
    }
    if !deferred {
        return Ok(None);
    }
    derive_pending(destination, pending)?;
    Ok(destination.derived_hash(DERIVED_ROOT_TREE, parent)?.map(|root| (root, true)))
}

fn copy_changeset<S, D>(
    source: &Repo<S>,
    destination: &Repo<D>,
    id: &Hash,
    changeset: &Changeset,
    config: &MirrorConfig,
    pending: &mut Vec<Hash>,
    report: &mut MirrorReport,
) -> Result<(), Refusal>
where
    S: ObjectStore + RefStore,
    D: ObjectStore + RefStore,
{
    let base_root = match changeset.first_parent() {
        Some(parent) => base_root(source, destination, &parent, pending)?,
        None => None,
    };
    let mut destination_trees = Trees::default();
    let mut source_trees = Trees::default();
    for change in &changeset.changes {
        let Change::Put { path, blob, .. } = change else {
            continue;
        };
        let bytes = source.get_blob(blob)?;
        let base = match base_root {
            Some((root, true)) => destination.slot(&root, path, &mut destination_trees)?,
            Some((root, false)) => source.slot(&root, path, &mut source_trees)?,
            None => Slot::Absent,
        };
        report.blobs += 1;
        report.blob_bytes += bytes.len() as u64;
        match base {
            Slot::Present(entry) if entry.hash != *blob && matches!(entry.kind, crate::repo::EntryKind::File(_)) => {
                report.blob_deltas += 1;
                destination.store.put_delta(Namespace::Blob, blob, &bytes, &entry.hash)?;
            }
            _ => destination.store.put(Namespace::Blob, blob, &bytes)?,
        }
    }
    let bytes = changeset.encode();
    assert_eq!(Hash::of(&bytes), *id);
    destination.store.put(Namespace::Changeset, id, &bytes)?;
    if config.derive {
        pending.push(*id);
        if pending.len() >= MIRROR_DERIVE_BATCH_CHANGESETS_MAX {
            derive_pending(destination, pending)?;
        }
    }
    report.changesets += 1;
    Ok(())
}

fn move_ref<D: ObjectStore + RefStore>(destination: &Repo<D>, name: &str, head: Hash, config: &MirrorConfig) -> Result<bool, Refusal> {
    for _ in 0..config.ref_attempts_max {
        let current = destination.store.get_ref(name)?;
        if current == Some(head) {
            return Ok(false);
        }
        if destination.store.compare_and_swap(name, current, head)? {
            return Ok(true);
        }
    }
    Err(Refusal::Contended {
        attempts: config.ref_attempts_max,
    })
}
