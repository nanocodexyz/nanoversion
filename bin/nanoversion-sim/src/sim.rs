use crate::edit::Editor;
use crate::fault::{Counts, FaultRates, FaultStore, Race};
use crate::prng::Prng;
use crate::reference::{self, File, Files};
use nanoversion_core::{
    Canary, Change, Changeset, Config, FramedConfig, FramedStore, Hash, Kind, LandLog, LandOutcome, MemoryStore, ObjectStore, Path,
    Prepared, RefStore, Refusal, Repo,
};
use nanoversion_protocol::{WriteBehind, Writers};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

pub const MAIN: &str = "main";
pub const AGENTS_MIN: u64 = 2;
pub const AGENTS_MAX: u64 = 32;
pub const ROOT_HOT_LINES_GROUPS: u64 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Invariant {
    Forward,
    Model,
    Derived,
    Addressing,
    BlameHistory,
    Cost,
    Diff,
    Determinism,
    StoreObjects,
    StoreRecovery,
    StoreRefs,
    Frame,
    Edge,
    Auth,
    Mirror,
    Collect,
    Http,
    Behind,
    Peers,
}

#[derive(Debug)]
pub struct Violation {
    pub invariant: Invariant,
    pub step: u64,
    pub detail: String,
    pub trace: String,
}

pub const TRACE_EVENTS_MAX: usize = 200;

pub type Checked<T> = Result<T, Violation>;

pub struct Snapshot {
    pub files: Files,
    pub blame: BTreeMap<String, Rc<Vec<Hash>>>,
    pub touched: BTreeSet<String>,
    pub index: usize,
}

pub struct Pending {
    pub base: Hash,
    pub ours: Files,
    pub landed: Option<Hash>,
}

pub enum Claim {
    Landed {
        message: String,
        changeset: Hash,
        previous: Option<Hash>,
    },
    Conflict {
        message: String,
        mains: Vec<Hash>,
    },
    AlreadyPresent {
        message: String,
        mains: Vec<Hash>,
    },
}

#[derive(Debug, Default, Clone)]
pub struct Stats {
    pub steps: u64,
    pub commits: u64,
    pub lands: u64,
    pub conflicts: u64,
    pub rebases: u64,
    pub merges: u64,
    pub invalid: u64,
    pub missing: u64,
    pub already_present: u64,
    pub unknown_lands: u64,
    pub races: u64,
    pub contended: u64,
    pub abandoned: u64,
    pub faults: u64,
    pub landed_faults: u64,
    pub operations_max: u64,
    pub edge_lands: u64,
    pub rounds: u64,
    pub batched: u64,
    pub stacked_max: u64,
}

impl Stats {
    pub fn add(&mut self, other: &Stats) {
        self.steps += other.steps;
        self.commits += other.commits;
        self.lands += other.lands;
        self.conflicts += other.conflicts;
        self.rebases += other.rebases;
        self.merges += other.merges;
        self.invalid += other.invalid;
        self.missing += other.missing;
        self.already_present += other.already_present;
        self.unknown_lands += other.unknown_lands;
        self.races += other.races;
        self.contended += other.contended;
        self.abandoned += other.abandoned;
        self.faults += other.faults;
        self.landed_faults += other.landed_faults;
        self.operations_max = self.operations_max.max(other.operations_max);
        self.edge_lands += other.edge_lands;
        self.rounds += other.rounds;
        self.batched += other.batched;
        self.stacked_max = self.stacked_max.max(other.stacked_max);
    }
}

pub struct Sim {
    pub steps: u64,
    pub prng: Prng,
    pub config: Config,
    pub framed: FramedConfig,
    pub repo: std::sync::Arc<Repo<FaultStore>>,
    pub lane: Repo<WriteBehind<FaultStore>>,
    pub writers: Option<Writers>,
    pub edge: std::sync::Arc<crate::edge::Edge>,
    pub agents: Vec<crate::agent::Agent>,
    pub heads: Vec<Hash>,
    pub snapshots: BTreeMap<Hash, Snapshot>,
    pub pending: BTreeMap<String, Pending>,
    pub generations: BTreeMap<Hash, u64>,
    pub parents: BTreeMap<Hash, Vec<Hash>>,
    pub commits: Vec<Hash>,
    pub claims: Vec<Claim>,
    pub fired: Vec<Race>,
    pub token: u64,
    pub step: u64,
    pub events: Vec<u8>,
    pub objects_checked: usize,
    pub stats: Stats,
    pub queue: Vec<(String, Prepared)>,
    pub log: LandLog,
    pub batch_per_mille: u64,
    pub flush_per_mille: u64,
    pub mirror: Repo<FaultStore>,
    pub mirror_config: nanoversion_core::MirrorConfig,
    pub mirrored_changesets: u64,
}

pub fn file(kind: Kind, bytes: Vec<u8>) -> File {
    File {
        kind,
        hash: Hash::of(&bytes),
        bytes: Rc::new(bytes),
    }
}

pub fn path(text: &str) -> Path {
    Path::new(text).expect("simulated paths are valid")
}

pub fn to_changes(from: &Files, to: &Files) -> Vec<Change> {
    reference::changed_paths(from, to)
        .iter()
        .map(|name| match to.get(name) {
            Some(file) => Change::Put {
                path: path(name),
                kind: file.kind,
                blob: file.hash,
                bytes: file.bytes.len() as u64,
            },
            None => Change::Delete { path: path(name) },
        })
        .collect()
}

fn config(prng: &mut Prng, canary: Canary) -> Config {
    let land_attempts_max = [1, 2, 3, 8][prng.index(4)];
    let land_batch_max = [1, 2, 4, 64][prng.index(4)];
    let land_log_heads_max = [1, 2, 64][prng.index(3)];
    let land_walk_changesets_max = [0, 1, 64][prng.index(3)];
    let land_overlay_objects_max = [0, 1 << 16][prng.index(2)];
    let land_tree_cache_entries_max = [0, 8, 1 << 14][prng.index(3)];
    Config {
        author_bytes_max: 256,
        message_bytes_max: 1024,
        changes_max: 4096,
        blob_bytes_max: 1 << 20,
        tree_entries_max: 4096,
        land_attempts_max,
        land_batch_max,
        land_log_heads_max,
        land_walk_changesets_max,
        land_overlay_objects_max,
        land_tree_cache_entries_max,
        merge_lines_max: 1 << 20,
        history_entries_max: 1 << 20,
        canary,
    }
}

pub fn framed_config(prng: &mut Prng, canary: Canary) -> FramedConfig {
    let train_sample_bytes = if prng.chance(200) { 0 } else { prng.between(1024, 32 * 1024) };
    FramedConfig {
        object_bytes_max: 4 << 20,
        chain_steps: prng.between(1, 16) as usize,
        delta_depth_max: prng.between(1, 4) as u8,
        delta_base_bytes_max: [64, 4096, 1 << 20][prng.index(3)],
        decoded_cache_bytes_max: [0, 4096, 1 << 20][prng.index(3)],
        train_sample_bytes,
        dictionary_content_bytes_max: prng.between(256, 8192) as usize,
        compress: !prng.chance(100),
        compress_bytes_min: [0, 64, 128][prng.index(3)],
        canary: if canary == Canary::LzDistanceOffByOne {
            Canary::None
        } else {
            canary
        },
    }
}

fn rates(prng: &mut Prng) -> FaultRates {
    if prng.chance(150) {
        return FaultRates::NONE;
    }
    FaultRates {
        get_per_mille: prng.between(0, 20),
        put_per_mille: prng.between(0, 20),
        cas_per_mille: prng.between(0, 120),
        landed_per_mille: prng.between(200, 800),
        consecutive_max: 3,
    }
}

impl Sim {
    pub fn new(seed: u64, steps: u64, canary: Canary) -> Sim {
        let mut prng = Prng::new(seed);
        let config = config(&mut prng, canary);
        let rates = rates(&mut prng);
        let framed = framed_config(&mut prng, canary);
        let memory = FramedStore::open(MemoryStore::new(), framed.clone()).expect("open framed memory store");
        let store = FaultStore::new(memory, prng.fork(), rates);
        let agents_count = prng.between(AGENTS_MIN, AGENTS_MAX);
        let agents = (0..agents_count).map(crate::agent::Agent::new).collect();
        let mirror = crate::mirror::destination(seed, &config);
        let batch_per_mille = [0, 300, 900, 1000][prng.index(4)];
        let flush_per_mille = prng.between(50, 600);
        let repo = std::sync::Arc::new(Repo::new(store, config.clone()));
        let writers = prng.chance(500).then(Writers::held);
        let lane = Repo::new(WriteBehind::new(std::sync::Arc::clone(&repo), writers.as_ref()), config.clone());
        Sim {
            steps,
            prng,
            repo,
            lane,
            writers,
            edge: std::sync::Arc::new(crate::edge::Edge::new(seed, config.clone())),
            config,
            framed,
            agents,
            heads: Vec::new(),
            snapshots: BTreeMap::new(),
            pending: BTreeMap::new(),
            generations: BTreeMap::new(),
            parents: BTreeMap::new(),
            commits: Vec::new(),
            claims: Vec::new(),
            fired: Vec::new(),
            token: 0,
            step: 0,
            events: Vec::new(),
            objects_checked: 0,
            stats: Stats::default(),
            queue: Vec::new(),
            log: LandLog::new(),
            batch_per_mille,
            flush_per_mille,
            mirror,
            mirror_config: crate::mirror::config(seed),
            mirrored_changesets: 0,
        }
    }

    pub fn violation(&self, invariant: Invariant, detail: String) -> Violation {
        let text = String::from_utf8_lossy(&self.events);
        let lines: Vec<&str> = text.lines().collect();
        let trace = lines[lines.len().saturating_sub(TRACE_EVENTS_MAX)..].join(
            "
",
        );
        Violation {
            invariant,
            step: self.step,
            detail,
            trace,
        }
    }

    pub fn expect<T>(&self, result: Result<T, Refusal>, invariant: Invariant, what: &str) -> Checked<T> {
        result.map_err(|refusal| self.violation(invariant, format!("{what}: {refusal:?}")))
    }

    pub fn event(&mut self, text: String) {
        self.events.extend_from_slice(format!("{} {}\n", self.step, text).as_bytes());
    }

    pub fn op<T>(&mut self, run: impl FnOnce(&Repo<FaultStore>) -> T) -> (T, Counts) {
        let before = self.repo.store.counts();
        self.repo.store.set_enabled(true);
        let result = run(&self.repo);
        self.repo.store.set_enabled(false);
        let counts = self.repo.store.counts().since(&before);
        self.fired.extend(self.repo.store.take_fired());
        self.stats.faults += counts.faults;
        self.stats.landed_faults += counts.landed_faults;
        (result, counts)
    }

    pub fn op_lane<T>(&mut self, run: impl FnOnce(&Repo<WriteBehind<FaultStore>>) -> T) -> (T, Counts) {
        let before = self.repo.store.counts();
        self.repo.store.set_enabled(true);
        let result = run(&self.lane);
        self.repo.store.set_enabled(false);
        let counts = self.repo.store.counts().since(&before);
        self.fired.extend(self.repo.store.take_fired());
        self.stats.faults += counts.faults;
        self.stats.landed_faults += counts.landed_faults;
        (result, counts)
    }

    pub fn head(&self) -> Hash {
        *self.heads.last().expect("main has a head after setup")
    }

    pub fn run(&mut self) -> Checked<(Hash, Stats)> {
        self.setup()?;
        for step in 1..=self.steps {
            self.step = step;
            let agent = self.prng.index(self.agents.len());
            self.act(agent)?;
            self.observe()?;
            if !self.queue.is_empty() && self.prng.chance(self.flush_per_mille) {
                self.flush()?;
                self.observe()?;
            }
            self.check_step()?;
            if step % crate::check::FULL_CHECK_STEPS == 0 {
                self.check_full()?;
            }
        }
        self.check_full()?;
        self.stats.steps = self.steps;
        Ok((self.digest(), self.stats.clone()))
    }

    fn root_files(&mut self) -> Files {
        let mut files = Files::new();
        let mut editor = Editor {
            prng: &mut self.prng,
            author: "root",
            token: 0,
            lines_made: 0,
        };
        for hot in 0..crate::edit::HOT_FILES {
            let mut bytes = Vec::new();
            for _ in 0..ROOT_HOT_LINES_GROUPS {
                bytes.extend(editor.new_text());
            }
            files.insert(format!("hot/h{hot}.txt"), file(Kind::File, bytes));
        }
        files.insert("README.md".to_string(), file(Kind::File, editor.new_text()));
        files.insert("src/run.sh".to_string(), file(Kind::Executable, editor.new_text()));
        files.insert("bin/b0.dat".to_string(), file(Kind::File, editor.binary()));
        files.insert("links/l0".to_string(), file(Kind::Symlink, b"../README.md".to_vec()));
        files
    }

    fn setup(&mut self) -> Checked<()> {
        let files = self.root_files();
        for file in files.values() {
            let hash = self.expect(self.repo.put_blob(&file.bytes), Invariant::Model, "put root blob")?;
            if hash != file.hash {
                return Err(self.violation(Invariant::Addressing, format!("put_blob returned {hash:?}")));
            }
        }
        let changeset = Changeset {
            parents: Vec::new(),
            author: "root".to_string(),
            message: "root".to_string(),
            time_ms: 0,
            changes: to_changes(&Files::new(), &files),
        };
        let root = self.expect(self.repo.commit(changeset.clone()), Invariant::Model, "commit root")?;
        if root != changeset.id() {
            return Err(self.violation(Invariant::Addressing, "root id is not the hash of its encoding".to_string()));
        }
        let outcome = self.expect(self.repo.land(MAIN, &root), Invariant::Model, "land root")?;
        let LandOutcome::Landed { changeset, previous, .. } = outcome;
        if changeset != root || previous.is_some() {
            return Err(self.violation(Invariant::Forward, format!("root landed as {changeset:?} over {previous:?}")));
        }
        let generation = self.expect(self.repo.generation(&root), Invariant::Derived, "root generation")?;
        self.generations.insert(root, generation);
        self.record_commit(root, Vec::new());
        self.record_head(root, None, files)?;
        self.token = 1;
        Ok(())
    }

    pub fn record_head(&mut self, changeset: Hash, parent: Option<Hash>, files: Files) -> Checked<()> {
        let empty = Files::new();
        let parent_snapshot = parent.map(|parent| &self.snapshots[&parent]);
        let parent_files = parent_snapshot.map(|snapshot| &snapshot.files).unwrap_or(&empty);
        let touched: BTreeSet<String> = reference::changed_paths(parent_files, &files).into_iter().collect();
        let mut blame = parent_snapshot.map(|snapshot| snapshot.blame.clone()).unwrap_or_default();
        for name in &touched {
            blame.remove(name);
            let Some(file) = files.get(name) else {
                continue;
            };
            if file.kind == Kind::Symlink || !reference::is_text(&file.bytes) {
                continue;
            }
            let previous = parent_snapshot.and_then(|snapshot| {
                let lines = snapshot.blame.get(name)?;
                Some((&snapshot.files[name].bytes[..], &lines[..]))
            });
            blame.insert(name.clone(), Rc::new(reference::blame_step(previous, &file.bytes, changeset)));
        }
        for name in files.keys() {
            if !touched.contains(name)
                && let Some(lines) = parent_snapshot.and_then(|snapshot| snapshot.blame.get(name))
            {
                blame.insert(name.clone(), lines.clone());
            }
        }
        let index = self.heads.len();
        self.heads.push(changeset);
        self.snapshots.insert(
            changeset,
            Snapshot {
                files,
                blame,
                touched,
                index,
            },
        );
        Ok(())
    }

    pub fn expected_after(&self, base: &Hash, ours: &Files, mains: &[Hash]) -> Option<Files> {
        let theirs = mains.last().expect("at least one main head");
        if base == theirs {
            return Some(ours.clone());
        }
        reference::rebase(&self.snapshots[base].files, ours, &self.snapshots[theirs].files)
    }

    fn chain_since(&self, head: Hash, last: Hash) -> Checked<Vec<Hash>> {
        let mut chain = Vec::new();
        let mut cursor = head;
        while cursor != last {
            let changeset = self.expect(self.repo.changeset(&cursor), Invariant::Forward, "read new main changeset")?;
            chain.push(cursor);
            cursor = match changeset.first_parent() {
                Some(parent) if chain.len() <= self.agents.len() + 2 => parent,
                _ => {
                    return Err(self.violation(
                        Invariant::Forward,
                        format!("main moved to {head:?}, which does not descend from {last:?} by first parents"),
                    ));
                }
            };
        }
        chain.reverse();
        Ok(chain)
    }

    pub fn observe(&mut self) -> Checked<()> {
        let head = self.repo.store.memory.get_ref(MAIN).expect("memory store ref");
        let last = self.head();
        let Some(head) = head else {
            return Err(self.violation(Invariant::Forward, "main was deleted".to_string()));
        };
        if head != last {
            let chain = self.chain_since(head, last)?;
            let mut mains = vec![last];
            for changeset in chain {
                self.land_one(changeset, &mains)?;
                mains.push(changeset);
            }
        }
        for race in std::mem::take(&mut self.fired) {
            if !self.snapshots.contains_key(&race.to) {
                return Err(self.violation(
                    Invariant::Forward,
                    format!(
                        "{:?} was on main after {:?} and is no longer an ancestor of main",
                        race.to, race.from
                    ),
                ));
            }
        }
        let claims = std::mem::take(&mut self.claims);
        for claim in claims {
            self.verify_claim(claim)?;
        }
        Ok(())
    }

    fn land_one(&mut self, changeset: Hash, mains: &[Hash]) -> Checked<()> {
        let previous = *mains.last().expect("previous head");
        let read = self.expect(self.repo.changeset(&changeset), Invariant::Forward, "read landed changeset")?;
        let ancestor = self.expect(self.repo.is_ancestor(&previous, &changeset), Invariant::Forward, "is_ancestor")?;
        let generation = self.expect(self.repo.generation(&changeset), Invariant::Forward, "generation")?;
        let previous_generation = self.expect(self.repo.generation(&previous), Invariant::Forward, "generation")?;
        if !ancestor || generation <= previous_generation {
            return Err(self.violation(
                Invariant::Forward,
                format!("main moved {previous:?} -> {changeset:?}: ancestor {ancestor}, generation {previous_generation} -> {generation}"),
            ));
        }
        self.check_generation(&changeset, &read.parents, generation)?;
        self.record_commit(changeset, read.parents.clone());
        let Some(pending) = self.pending.get(&read.message) else {
            return Err(self.violation(
                Invariant::Model,
                format!("unknown changeset {changeset:?} '{}' landed", read.message),
            ));
        };
        if let Some(earlier) = pending.landed {
            return Err(self.violation(
                Invariant::Model,
                format!("'{}' landed twice: {earlier:?} and {changeset:?}", read.message),
            ));
        }
        let Some(expected) = self.expected_after(&pending.base, &pending.ours, mains) else {
            return Err(self.violation(
                Invariant::Model,
                format!(
                    "{changeset:?} '{}' landed but the reference says its edits conflict with main",
                    read.message
                ),
            ));
        };
        self.compare_tree(&changeset, &expected, Invariant::Model)?;
        self.pending.get_mut(&read.message).expect("pending").landed = Some(changeset);
        self.record_head(changeset, Some(previous), expected)?;
        self.stats.lands += 1;
        self.event(format!("landed {changeset:?} '{}'", read.message));
        self.check_touched(&changeset)
    }

    pub fn check_generation(&mut self, changeset: &Hash, parents: &[Hash], generation: u64) -> Checked<()> {
        let mut expected = 0;
        for parent in parents {
            let Some(parent_generation) = self.generations.get(parent) else {
                return Err(self.violation(Invariant::Derived, format!("parent {parent:?} of {changeset:?} has no generation")));
            };
            expected = expected.max(parent_generation + 1);
        }
        if parents.is_empty() || generation != expected {
            return Err(self.violation(
                Invariant::Derived,
                format!("generation of {changeset:?} is {generation}, expected {expected}"),
            ));
        }
        self.generations.insert(*changeset, generation);
        Ok(())
    }

    fn verify_claim(&mut self, claim: Claim) -> Checked<()> {
        match claim {
            Claim::Landed {
                message,
                changeset,
                previous,
            } => {
                let landed = self.pending.get(&message).and_then(|pending| pending.landed);
                let index = self.snapshots.get(&changeset).map(|snapshot| snapshot.index);
                let actual_previous = index.and_then(|index| index.checked_sub(1)).map(|index| self.heads[index]);
                if landed != Some(changeset) || actual_previous != previous {
                    return Err(self.violation(
                        Invariant::Model,
                        format!(
                            "land of '{message}' claimed {changeset:?} over {previous:?}; main shows {landed:?} over {actual_previous:?}"
                        ),
                    ));
                }
                self.pending.remove(&message);
                Ok(())
            }
            Claim::Conflict { message, mains } => {
                let pending = self.pending.remove(&message).expect("conflicted change is pending");
                if let Some(landed) = pending.landed {
                    return Err(self.violation(
                        Invariant::Model,
                        format!("'{message}' reported a conflict but landed as {landed:?}"),
                    ));
                }
                if self.expected_after(&pending.base, &pending.ours, &mains).is_some() {
                    return Err(self.violation(
                        Invariant::Model,
                        format!("land of '{message}' refused with a conflict the reference merges cleanly"),
                    ));
                }
                self.stats.conflicts += 1;
                Ok(())
            }
            Claim::AlreadyPresent { message, mains } => {
                let pending = self.pending.remove(&message).expect("already present change is pending");
                let head = mains.last().expect("main heads");
                let expected = self.expected_after(&pending.base, &pending.ours, &mains);
                if pending.landed.is_some() || expected.as_ref() != Some(&self.snapshots[head].files) {
                    return Err(self.violation(
                        Invariant::Model,
                        format!("land of '{message}' reported already present in {head:?}; the reference disagrees"),
                    ));
                }
                self.stats.already_present += 1;
                Ok(())
            }
        }
    }

    pub fn tree_files(&self, changeset: &Hash, invariant: Invariant) -> Checked<BTreeMap<String, (Kind, Hash, u64)>> {
        let root = self.expect(self.repo.root_tree(changeset), invariant, "root_tree")?;
        let mut out = BTreeMap::new();
        let mut stack = vec![(String::new(), root)];
        while let Some((prefix, hash)) = stack.pop() {
            let tree = self.expect(self.repo.tree(&hash), invariant, "tree")?;
            for entry in tree.entries {
                let name = if prefix.is_empty() {
                    entry.name.to_string()
                } else {
                    format!("{prefix}/{}", entry.name)
                };
                match entry.kind {
                    nanoversion_core::EntryKind::Directory => stack.push((name, entry.hash)),
                    nanoversion_core::EntryKind::File(kind) => {
                        out.insert(name, (kind, entry.hash, entry.bytes));
                    }
                }
            }
        }
        Ok(out)
    }

    pub fn compare_tree(&self, changeset: &Hash, expected: &Files, invariant: Invariant) -> Checked<()> {
        let actual = self.tree_files(changeset, invariant)?;
        let mut names: BTreeSet<&String> = actual.keys().collect();
        names.extend(expected.keys());
        for name in names {
            let want = expected.get(name).map(|file| (file.kind, file.hash, file.bytes.len() as u64));
            let got = actual.get(name).copied();
            if want != got {
                return Err(self.violation(
                    invariant,
                    format!("{changeset:?} at '{name}': repository has {got:?}, reference has {want:?}"),
                ));
            }
        }
        Ok(())
    }

    fn digest(&self) -> Hash {
        let mut bytes = self.events.clone();
        for (namespace, key) in self.repo.store.keys() {
            bytes.extend_from_slice(namespace.prefix().as_bytes());
            bytes.extend_from_slice(&key.0);
            let object = self
                .repo
                .store
                .memory
                .get(namespace, &key)
                .expect("memory get")
                .expect("logged object exists");
            bytes.extend_from_slice(&Hash::of(&object).0);
        }
        for (name, hash) in self.repo.store.memory.list_refs("").expect("memory refs") {
            bytes.extend_from_slice(name.as_bytes());
            bytes.extend_from_slice(&hash.0);
        }
        Hash::of(&bytes)
    }
}
