use crate::check::Cost;
use crate::edit::Editor;
use crate::reference::{self, Files};
use crate::sim::{Checked, Invariant, MAIN, Pending, Sim, to_changes};
use nanoversion_core::{Change, Hash, Namespace, ObjectStore, Refusal};
use std::collections::BTreeMap;
use std::rc::Rc;

pub const PHASE_ATTEMPTS_MAX: u32 = 12;
pub const STALE_HEADS_MAX: usize = 40;
pub const RACE_WAITS_MAX: u32 = 16;
pub const STACK_LAYERS_MAX: u64 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Blobs,
    Commit,
    Rebase,
    Merge,
    Land,
    Resolve,
    Race,
    Queued,
}

pub struct Layer {
    pub files: Files,
    pub changes: Vec<Change>,
}

pub struct Work {
    pub author: String,
    pub message: String,
    pub time_ms: u64,
    pub base: Hash,
    pub ours: Files,
    pub layers: Vec<Layer>,
    pub committed: Vec<Hash>,
    pub changes: u64,
    pub depth: u64,
    pub blobs: Vec<Rc<Vec<u8>>>,
    pub missing_blob: Option<Hash>,
    pub phase: Phase,
    pub landing: Option<Hash>,
    pub merged_onto: Option<Hash>,
    pub attempts: u32,
    pub invalid: bool,
    pub merge: bool,
    pub rebase_first: bool,
    pub race: bool,
    pub lazy: bool,
    pub waits: u32,
}

pub struct Agent {
    pub name: String,
    pub work: Option<Work>,
}

impl Agent {
    pub fn new(index: u64) -> Agent {
        Agent {
            name: format!("agent{index}"),
            work: None,
        }
    }
}

fn layer_blobs(layers: &[Layer]) -> BTreeMap<Hash, Rc<Vec<u8>>> {
    let mut blobs = BTreeMap::new();
    for layer in layers {
        for change in &layer.changes {
            if let Change::Put { blob, path, .. } = change {
                blobs.insert(*blob, layer.files[path.as_str()].bytes.clone());
            }
        }
    }
    blobs
}

impl Sim {
    pub fn act(&mut self, agent: usize) -> Checked<()> {
        let work = self.agents[agent].work.take();
        let next = match work {
            None => self.start(agent)?,
            Some(work) => match work.phase {
                Phase::Blobs => self.put_blobs(work)?,
                Phase::Commit => self.commit(work)?,
                Phase::Rebase => self.rebase(work)?,
                Phase::Merge => self.merge(work)?,
                Phase::Land => self.land(work)?,
                Phase::Resolve => self.resolve(work)?,
                Phase::Race => self.race(work)?,
                Phase::Queued => Some(work),
            },
        };
        self.agents[agent].work = next;
        Ok(())
    }

    pub fn read_main(&mut self) -> Checked<Option<Hash>> {
        let (result, _) = self.op(|repo| nanoversion_core::RefStore::get_ref(&repo.store, MAIN));
        match result {
            Ok(Some(head)) if self.snapshots.contains_key(&head) => Ok(Some(head)),
            Ok(found) => Err(self.violation(Invariant::Forward, format!("main reads as {found:?}, not a landed head"))),
            Err(_) => Ok(None),
        }
    }

    fn pick_base(&mut self, head: Hash) -> Hash {
        if !self.prng.chance(200) {
            return head;
        }
        let low = self.heads.len().saturating_sub(STALE_HEADS_MAX);
        self.heads[low + self.prng.index(self.heads.len() - low)]
    }

    fn make_layers(&mut self, author: &str, base: &Hash, merge: bool) -> (Vec<Layer>, bool) {
        let layers_count = if merge { self.prng.between(2, STACK_LAYERS_MAX) } else { 1 };
        let break_shape = !merge && self.prng.chance(40);
        let replace = self.prng.chance(500);
        let mut files = self.snapshots[base].files.clone();
        let mut layers = Vec::new();
        let mut editor = Editor {
            prng: &mut self.prng,
            author,
            token: self.token,
            lines_made: 0,
        };
        for _ in 0..layers_count {
            let edits = if editor.prng.chance(60) {
                editor.prng.between(8, 24)
            } else {
                editor.prng.between(1, 4)
            };
            let before = files.clone();
            for _ in 0..edits {
                editor.apply(&mut files, &format!("agents/{author}"));
            }
            if !reference::shape_valid(&files) {
                files = before.clone();
            }
            if break_shape {
                editor.break_shape(&mut files, replace);
            }
            let changes = to_changes(&before, &files);
            if !changes.is_empty() {
                layers.push(Layer {
                    files: files.clone(),
                    changes,
                });
            }
        }
        let invalid = !reference::shape_valid(&files);
        (layers, invalid)
    }

    fn start(&mut self, agent: usize) -> Checked<Option<Work>> {
        let Some(head) = self.read_main()? else {
            return Ok(None);
        };
        let base = self.pick_base(head);
        self.token += 1;
        let author = self.agents[agent].name.clone();
        let merge = self.prng.chance(120);
        let (layers, invalid) = self.make_layers(&author, &base, merge);
        let Some(last) = layers.last() else {
            return Ok(None);
        };
        let ours = last.files.clone();
        let total = to_changes(&self.snapshots[&base].files, &ours);
        if total.is_empty() {
            return Ok(None);
        }
        let mut blobs = layer_blobs(&layers);
        let missing_blob = if !merge && !invalid && self.prng.chance(20) {
            self.choose_missing(&mut blobs)
        } else {
            None
        };
        let depth = total
            .iter()
            .map(|change| change.path().components().count() as u64)
            .max()
            .unwrap_or(1);
        let message = format!("{author} change {}", self.token);
        let lazy = !merge && self.prng.chance(self.batch_per_mille / 2);
        if !invalid && missing_blob.is_none() && !total.is_empty() {
            let pending = Pending {
                base,
                ours: ours.clone(),
                landed: None,
            };
            self.pending.insert(message.clone(), pending);
        }
        self.event(format!(
            "start '{message}' on {base:?}: {} layers, {} changes",
            layers.len(),
            total.len()
        ));
        Ok(Some(Work {
            author,
            message,
            time_ms: self.step * 1000,
            base,
            ours,
            layers,
            committed: Vec::new(),
            changes: total.len() as u64,
            depth,
            blobs: blobs.into_values().collect(),
            missing_blob,
            phase: Phase::Blobs,
            landing: None,
            merged_onto: None,
            attempts: 0,
            invalid,
            merge,
            rebase_first: !merge && !lazy && self.prng.chance(200),
            race: !merge && !lazy && self.prng.chance(100),
            lazy,
            waits: 0,
        }))
    }

    fn choose_missing(&self, blobs: &mut BTreeMap<Hash, Rc<Vec<u8>>>) -> Option<Hash> {
        let absent = blobs
            .keys()
            .copied()
            .find(|hash| self.repo.store.memory.get(Namespace::Blob, hash).expect("memory get").is_none())?;
        blobs.remove(&absent);
        Some(absent)
    }

    pub fn retry(&mut self, mut work: Work, what: &str) -> Checked<Option<Work>> {
        work.attempts += 1;
        self.event(format!("retry {what} of '{}' attempt {}", work.message, work.attempts));
        if work.attempts > PHASE_ATTEMPTS_MAX {
            self.abandon(work);
            return Ok(None);
        }
        Ok(Some(work))
    }

    pub fn abandon(&mut self, work: Work) {
        self.stats.abandoned += 1;
        if let Some(race) = self.repo.store.armed_race()
            && Some(race.to) == work.landing
        {
            self.repo.store.disarm_race();
        }
        if self.pending.get(&work.message).is_some_and(|pending| pending.landed.is_none()) {
            self.pending.remove(&work.message);
        }
        self.event(format!("abandon '{}'", work.message));
    }

    pub fn advance(mut work: Work, phase: Phase) -> Checked<Option<Work>> {
        work.phase = phase;
        work.attempts = 0;
        Ok(Some(work))
    }

    fn put_blobs(&mut self, mut work: Work) -> Checked<Option<Work>> {
        while let Some(bytes) = work.blobs.last().cloned() {
            let (result, counts) = self.op(|repo| repo.put_blob(&bytes));
            self.check_cost("put_blob", counts, Cost::blob())?;
            match result {
                Ok(hash) if hash == Hash::of(&bytes) => {
                    work.blobs.pop();
                }
                Ok(hash) => {
                    return Err(self.violation(Invariant::Addressing, format!("put_blob keyed {hash:?}, not the hash of its bytes")));
                }
                Err(Refusal::Store(_)) => return self.retry(work, "put_blob"),
                Err(other) => return Err(self.violation(Invariant::Model, format!("put_blob refused: {other:?}"))),
            }
        }
        Self::advance(work, Phase::Commit)
    }
}
