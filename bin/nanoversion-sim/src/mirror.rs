use crate::fault::{FaultRates, FaultStore};
use crate::prng::Prng;
use crate::sim::{Checked, Invariant, Sim};
use nanoversion_core::mirror::MIRROR_REF_PREFIX_SKIPPED;
use nanoversion_core::{Canary, Config, EntryKind, FramedStore, Hash, Kind, MemoryStore, MirrorConfig, Namespace, RefStore, Repo};
use std::collections::BTreeMap;

pub const MIRROR_SEED_MIX: u64 = 0x6E76_6D69_7272_6F72;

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

fn files(repo: &Repo<FaultStore>, head: &Hash) -> Result<BTreeMap<String, (Kind, Hash, u64)>, String> {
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
                    repo.get_blob(&entry.hash)
                        .map_err(|refusal| format!("blob of '{name}': {refusal:?}"))?;
                    out.insert(name, (kind, entry.hash, entry.bytes));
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
        }
        let head = self.head();
        let expected: BTreeMap<String, (Kind, Hash, u64)> = self.snapshots[&head]
            .files
            .iter()
            .map(|(name, file)| (name.clone(), (file.kind, file.hash, file.bytes.len() as u64)))
            .collect();
        let mirrored =
            files(&self.mirror, &head).map_err(|what| self.violation(Invariant::Mirror, format!("mirror of {head:?}: {what}")))?;
        if mirrored != expected {
            return Err(self.violation(
                Invariant::Mirror,
                format!("mirror of {head:?} holds different files than the reference"),
            ));
        }
        self.mirror
            .ancestry(&head)
            .map_err(|refusal| self.violation(Invariant::Mirror, format!("ancestry of {head:?} in the mirror: {refusal:?}")))?;
        Ok(())
    }
}
