use crate::fault::{FaultRates, FaultStore};
use crate::prng::Prng;
use crate::sim::{Checked, Invariant, Sim};
use nanoversion_core::mirror::MIRROR_REF_PREFIX_SKIPPED;
use nanoversion_core::{Canary, Config, EntryKind, FramedStore, Hash, Kind, MemoryStore, MirrorConfig, Namespace, Path, RefStore, Repo};
use std::collections::BTreeMap;

pub const MIRROR_SEED_MIX: u64 = 0x6E76_6D69_7272_6F72;

type MirrorFiles = BTreeMap<String, (Kind, Hash, Vec<u8>)>;

pub fn destination(seed: u64, config: &Config) -> Repo<FaultStore> {
    let mut prng = Prng::new(seed ^ MIRROR_SEED_MIX);
    let framed = crate::sim::framed_config(&mut prng, Canary::None);
    let memory = FramedStore::open(MemoryStore::new(), framed).expect("open framed memory store");
    let config = Config {
        canary: Canary::None,
        ..config.clone()
    };
    Repo::new(FaultStore::new(memory, Prng::new(0), FaultRates::NONE), config)
}

pub fn config(seed: u64) -> MirrorConfig {
    let mut prng = Prng::new(seed ^ MIRROR_SEED_MIX ^ 1);
    MirrorConfig {
        derive: !prng.chance(300),
        ..MirrorConfig::standard()
    }
}

fn files(repo: &Repo<FaultStore>, head: &Hash) -> Result<MirrorFiles, String> {
    let root = repo.root_tree(head).map_err(|refusal| format!("root_tree: {refusal:?}"))?;
    let mut out = BTreeMap::new();
    let mut stack = vec![(String::new(), root)];
    while let Some((prefix, hash)) = stack.pop() {
        let tree = repo.tree(&hash).map_err(|refusal| format!("tree {hash:?}: {refusal:?}"))?;
        for entry in tree.entries {
            let name = match prefix.is_empty() {
                true => entry.name.to_string(),
                false => format!("{prefix}/{}", entry.name),
            };
            match entry.kind {
                EntryKind::Directory => stack.push((name, entry.hash)),
                EntryKind::File(kind) => {
                    let bytes = repo
                        .get_blob(&entry.hash)
                        .map_err(|refusal| format!("blob of '{name}': {refusal:?}"))?;
                    if bytes.len() as u64 != entry.bytes {
                        return Err(format!("blob of '{name}' has {} bytes, entry records {}", bytes.len(), entry.bytes));
                    }
                    out.insert(name, (kind, entry.hash, bytes));
                }
            }
        }
    }
    Ok(out)
}

impl Sim {
    pub fn check_mirror(&mut self) -> Checked<()> {
        let created = self
            .repo
            .store
            .keys()
            .iter()
            .filter(|(namespace, _)| *namespace == Namespace::Changeset)
            .count() as u64;
        let report = nanoversion_core::mirror(&self.repo, &self.mirror, &self.mirror_config)
            .map_err(|refusal| self.violation(Invariant::Mirror, format!("mirror: {refusal:?}")))?;
        self.mirrored_changesets += report.changesets;
        if self.mirrored_changesets > created {
            return Err(self.violation(
                Invariant::Mirror,
                format!(
                    "mirrors copied {} changesets in all, but the store holds only {created}",
                    self.mirrored_changesets
                ),
            ));
        }
        let source_refs = self.repo.store.list_refs("").expect("source refs");
        for (name, head) in source_refs.iter().filter(|(name, _)| !name.starts_with(MIRROR_REF_PREFIX_SKIPPED)) {
            let mirrored = self.mirror.store.get_ref(name).expect("mirror ref");
            if mirrored != Some(*head) {
                return Err(self.violation(Invariant::Mirror, format!("ref {name} is {head:?}, mirror has {mirrored:?}")));
            }
            self.mirror
                .root_tree(head)
                .map_err(|refusal| self.violation(Invariant::Mirror, format!("root_tree of ref {name} {head:?}: {refusal:?}")))?;
            self.mirror
                .ancestry(head)
                .map_err(|refusal| self.violation(Invariant::Mirror, format!("ancestry of ref {name} {head:?}: {refusal:?}")))?;
        }
        let head = self.head();
        let expected: MirrorFiles = self.snapshots[&head]
            .files
            .iter()
            .map(|(name, file)| (name.clone(), (file.kind, file.hash, file.bytes.as_ref().clone())))
            .collect();
        let mirrored =
            files(&self.mirror, &head).map_err(|what| self.violation(Invariant::Mirror, format!("mirror of {head:?}: {what}")))?;
        if mirrored != expected {
            return Err(self.violation(
                Invariant::Mirror,
                format!("mirror of {head:?} holds different files than the reference"),
            ));
        }
        let limit = self.heads.len() as u64 + 1;
        for name in expected.keys() {
            let path = Path::new(name).expect("valid path");
            let source_history = self
                .repo
                .history(&head, &path, limit)
                .map_err(|refusal| self.violation(Invariant::Mirror, format!("source history of '{name}': {refusal:?}")))?;
            let mirror_history = self
                .mirror
                .history(&head, &path, limit)
                .map_err(|refusal| self.violation(Invariant::Mirror, format!("mirror history of '{name}': {refusal:?}")))?;
            if mirror_history != source_history {
                return Err(self.violation(
                    Invariant::Mirror,
                    format!("mirror history of '{name}' at {head:?} differs from source"),
                ));
            }
            let source_blame = self
                .repo
                .blame(&head, &path)
                .map_err(|refusal| self.violation(Invariant::Mirror, format!("source blame of '{name}': {refusal:?}")))?;
            let mirror_blame = self
                .mirror
                .blame(&head, &path)
                .map_err(|refusal| self.violation(Invariant::Mirror, format!("mirror blame of '{name}': {refusal:?}")))?;
            if mirror_blame != source_blame {
                return Err(self.violation(
                    Invariant::Mirror,
                    format!("mirror blame of '{name}' at {head:?} differs from source"),
                ));
            }
        }
        let again = nanoversion_core::mirror(&self.repo, &self.mirror, &self.mirror_config)
            .map_err(|refusal| self.violation(Invariant::Mirror, format!("second mirror: {refusal:?}")))?;
        if again.changesets != 0 || again.blobs != 0 || again.refs_moved != 0 {
            return Err(self.violation(Invariant::Mirror, format!("idempotent mirror copied {again:?}")));
        }
        Ok(())
    }
}
