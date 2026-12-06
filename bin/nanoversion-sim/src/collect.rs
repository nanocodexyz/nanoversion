use crate::prng::Prng;
use crate::sim::{Checked, Invariant, Violation};
use nanoversion_core::generation::{Collector, Generations, Key, ref_roots};
use nanoversion_core::{
    Canary, Change, Changeset, Config, EntryKind, FramedConfig, FramedStore, Hash, Kind, LandOutcome, MemoryStore, Path, Refusal, Repo,
};

pub const COLLECT_STEPS_MAX: u64 = 360;
pub const COLLECT_VISITS_MAX: u64 = 1 << 20;
pub const COLLECT_FRESHENED_MAX: usize = 1 << 20;
pub const COLLECT_MAIN: &str = "main";
pub const COLLECT_PATHS: [&str; 10] = [
    "a.txt",
    "src/b.txt",
    "src/c.rs",
    "src/deep/d.rs",
    "src/deep/e.rs",
    "src/deep/er/f.md",
    "docs/g.md",
    "docs/h.md",
    "docs/x/i.txt",
    "j.txt",
];

type Store = FramedStore<Generations<MemoryStore>>;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Era {
    Single,
    Open,
    Dropped,
}

struct Scenario {
    prng: Prng,
    canary: Canary,
    config: Config,
    framed: FramedConfig,
    era: Era,
    young: MemoryStore,
    generations: Generations<MemoryStore>,
    repo: Repo<Store>,
    collector: Collector,
    collector_repo: Option<Repo<Store>>,
    blobs: Vec<(Hash, u64)>,
    pending: Vec<Hash>,
    kept: Vec<(Hash, Hash)>,
    step: u64,
    digest: u64,
}

fn violation(step: u64, detail: String) -> Violation {
    Violation {
        invariant: Invariant::Collect,
        step,
        detail,
        trace: String::new(),
    }
}

fn open_generation(young: &MemoryStore, old: MemoryStore, canary: Canary) -> Generations<MemoryStore> {
    Generations::open(young.clone(), old, COLLECT_FRESHENED_MAX, canary).expect("open memory generations")
}

pub fn run(seed: u64, steps: u64, canary: Canary) -> Checked<u64> {
    let mut prng = Prng::new(seed ^ 0x0063_6F6C_6C65_6374);
    let framed = crate::sim::framed_config(&mut prng, Canary::None);
    let config = Config {
        canary: Canary::None,
        ..Config::standard()
    };
    let young = MemoryStore::new();
    let generations = open_generation(&young, MemoryStore::new(), canary);
    generations.close();
    generations.drop_old();
    let repo = Repo::new(
        FramedStore::open(generations.clone(), framed.clone()).expect("framed"),
        config.clone(),
    );
    let mut scenario = Scenario {
        prng,
        canary,
        config,
        framed,
        era: Era::Single,
        young,
        generations,
        repo,
        collector: Collector::new(COLLECT_VISITS_MAX),
        collector_repo: None,
        blobs: Vec::new(),
        pending: Vec::new(),
        kept: Vec::new(),
        step: 0,
        digest: 0,
    };
    let steps = steps.min(COLLECT_STEPS_MAX);
    let begin = scenario.prng.between(steps / 8, steps / 2);
    let close = scenario.prng.between(begin + 1, steps * 3 / 4);
    for step in 0..steps {
        scenario.step = step;
        if step == begin {
            scenario.begin();
        }
        if step == close {
            scenario.finish()?;
        }
        if scenario.era == Era::Open && scenario.prng.chance(80) {
            scenario.pass(Vec::new())?;
        }
        scenario.act()?;
    }
    scenario.verify()?;
    Ok(scenario.digest)
}

impl Scenario {
    fn fold(&mut self, hash: &Hash) {
        self.digest = self.digest.rotate_left(7) ^ u64::from_le_bytes(hash.0[..8].try_into().expect("eight bytes"));
    }

    fn begin(&mut self) {
        let old = std::mem::replace(&mut self.young, MemoryStore::new());
        self.generations = open_generation(&self.young, old, self.canary);
        self.repo = Repo::new(
            FramedStore::open(self.generations.clone(), self.framed.clone()).expect("framed"),
            self.config.clone(),
        );
        let quiet = FramedConfig {
            decoded_cache_bytes_max: 0,
            ..self.framed.clone()
        };
        self.collector = Collector::new(COLLECT_VISITS_MAX);
        self.collector_repo = Some(Repo::new(
            FramedStore::open(self.generations.copying(), quiet).expect("framed"),
            self.config.clone(),
        ));
        self.era = Era::Open;
    }

    fn pass(&mut self, extra: Vec<Key>) -> Checked<()> {
        let mut roots = ref_roots(self.generations.young()).expect("memory refs");
        roots.extend(self.generations.take_freshened());
        roots.extend(extra);
        let repo = self.collector_repo.as_ref().expect("collector in an open generation");
        self.collector
            .pass(repo, roots)
            .map_err(|refusal| violation(self.step, format!("collector pass: {refusal:?}")))?;
        Ok(())
    }

    fn finish(&mut self) -> Checked<()> {
        let closing = self.generations.close();
        self.pass(closing)?;
        self.generations.drop_old();
        self.collector_repo = None;
        self.era = Era::Dropped;
        Ok(())
    }

    fn missing_allowed(&self, refusal: &Refusal) -> bool {
        self.era == Era::Dropped && matches!(refusal, Refusal::Missing { .. })
    }

    fn act(&mut self) -> Checked<()> {
        match self.prng.below(100) {
            0..25 => self.upload(),
            25..60 => self.commit(),
            60..85 => self.land(),
            _ => self.read(),
        }
    }

    fn upload(&mut self) -> Checked<()> {
        let lines = self.prng.between(1, 40);
        let mut bytes = Vec::new();
        for _ in 0..lines {
            bytes.extend_from_slice(format!("line {} of step {}\n", self.prng.below(8), self.step).as_bytes());
        }
        let hash = self
            .repo
            .put_blob(&bytes)
            .map_err(|refusal| violation(self.step, format!("put_blob: {refusal:?}")))?;
        self.blobs.push((hash, bytes.len() as u64));
        Ok(())
    }

    fn head(&self) -> Option<Hash> {
        nanoversion_core::RefStore::get_ref(&self.repo.store, COLLECT_MAIN).expect("memory ref")
    }

    fn commit(&mut self) -> Checked<()> {
        if self.blobs.is_empty() {
            return self.upload();
        }
        let parent = match (self.head(), self.pending.is_empty() || self.prng.chance(500)) {
            (Some(head), true) => Some(head),
            _ if !self.pending.is_empty() => Some(self.pending[self.prng.index(self.pending.len())]),
            _ => None,
        };
        let mut changes: Vec<Change> = Vec::new();
        for _ in 0..self.prng.between(1, 3) {
            let path = Path::new(COLLECT_PATHS[self.prng.index(COLLECT_PATHS.len())]).expect("valid path");
            if changes.iter().any(|change| change.path() == &path) {
                continue;
            }
            let (blob, bytes) = self.blobs[self.prng.index(self.blobs.len())];
            changes.push(match self.prng.chance(150) {
                true => Change::Delete { path },
                false => Change::Put {
                    path,
                    kind: Kind::File,
                    blob,
                    bytes,
                },
            });
        }
        changes.sort_by(|left, right| left.path().cmp(right.path()));
        let changeset = Changeset {
            parents: parent.into_iter().collect(),
            author: "collect".to_string(),
            message: format!("step {}", self.step),
            time_ms: self.step,
            changes,
        };
        match self.repo.commit(changeset) {
            Ok(id) => {
                self.fold(&id);
                self.pending.push(id);
                self.keep(id)
            }
            Err(refusal) if self.missing_allowed(&refusal) || matches!(refusal, Refusal::Invalid { .. }) => Ok(()),
            Err(refusal) => Err(violation(self.step, format!("commit: {refusal:?}"))),
        }
    }

    fn keep(&mut self, id: Hash) -> Checked<()> {
        if self.era == Era::Single {
            return Ok(());
        }
        let root = self
            .repo
            .root_tree(&id)
            .map_err(|refusal| violation(self.step, format!("root_tree of new {id:?}: {refusal:?}")))?;
        self.kept.push((id, root));
        Ok(())
    }

    fn land(&mut self) -> Checked<()> {
        if self.pending.is_empty() {
            return self.commit();
        }
        let candidate = self.pending[self.prng.index(self.pending.len())];
        match self.repo.land(COLLECT_MAIN, &candidate) {
            Ok(LandOutcome::Landed { changeset, .. }) => {
                self.fold(&changeset);
                self.keep(changeset)
            }
            Err(Refusal::Conflict(_) | Refusal::AlreadyPresent { .. } | Refusal::Invalid { .. }) => Ok(()),
            Err(refusal) if self.missing_allowed(&refusal) => Ok(()),
            Err(refusal) => Err(violation(self.step, format!("land {candidate:?}: {refusal:?}"))),
        }
    }

    fn read(&mut self) -> Checked<()> {
        let Some(head) = self.head() else {
            return Ok(());
        };
        let path = Path::new(COLLECT_PATHS[self.prng.index(COLLECT_PATHS.len())]).expect("valid path");
        if let Err(refusal) = self.repo.read_file(&head, &path) {
            return Err(violation(
                self.step,
                format!("read {} at main {head:?}: {refusal:?}", path.as_str()),
            ));
        }
        if let Err(refusal) = self.repo.history(&head, &path, 4) {
            return Err(violation(
                self.step,
                format!("history of {} at main {head:?}: {refusal:?}", path.as_str()),
            ));
        }
        Ok(())
    }

    fn verify(&mut self) -> Checked<()> {
        let fresh = Repo::new(
            FramedStore::open(
                self.young.clone(),
                FramedConfig {
                    decoded_cache_bytes_max: 0,
                    ..self.framed.clone()
                },
            )
            .expect("framed"),
            self.config.clone(),
        );
        let mut checked = self.kept.clone();
        if let Some(head) = self.head() {
            let root = fresh
                .root_tree(&head)
                .map_err(|refusal| violation(self.step, format!("root of main: {refusal:?}")))?;
            checked.push((head, root));
        }
        for (id, root) in checked {
            let found = fresh
                .root_tree(&id)
                .map_err(|refusal| violation(self.step, format!("root_tree of {id:?}: {refusal:?}")))?;
            if found != root {
                return Err(violation(self.step, format!("root of {id:?} moved from {root:?} to {found:?}")));
            }
            let history = fresh
                .history_tree(&id)
                .map_err(|refusal| violation(self.step, format!("history tree of {id:?}: {refusal:?}")))?;
            fresh
                .ancestry(&id)
                .map_err(|refusal| violation(self.step, format!("ancestry of {id:?}: {refusal:?}")))?;
            for (top, content) in [(root, true), (history, false)] {
                let mut stack = vec![top];
                while let Some(hash) = stack.pop() {
                    let tree = fresh
                        .tree(&hash)
                        .map_err(|refusal| violation(self.step, format!("tree {hash:?} under {id:?}: {refusal:?}")))?;
                    for entry in tree.entries {
                        match entry.kind {
                            EntryKind::Directory => stack.push(entry.hash),
                            EntryKind::File(_) if content => {
                                fresh
                                    .get_blob(&entry.hash)
                                    .map_err(|refusal| violation(self.step, format!("blob under {id:?}: {refusal:?}")))?;
                            }
                            EntryKind::File(_) => {
                                fresh
                                    .changeset(&entry.hash)
                                    .map_err(|refusal| violation(self.step, format!("history entry under {id:?}: {refusal:?}")))?;
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }
}
