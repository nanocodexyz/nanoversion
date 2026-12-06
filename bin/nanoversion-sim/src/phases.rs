use crate::agent::{Phase, RACE_WAITS_MAX, Work};
use crate::check::Cost;
use crate::fault::Race;
use crate::reference::Files;
use crate::sim::{Checked, Claim, Invariant, MAIN, Sim};
use nanoversion_core::{Change, Changeset, Hash, LandOutcome, Namespace, ObjectStore, Refusal};

impl Sim {
    pub fn record_commit(&mut self, id: Hash, parents: Vec<Hash>) {
        if self.parents.insert(id, parents).is_none() {
            self.commits.push(id);
        }
    }

    fn check_committed(&mut self, id: &Hash, changeset: &Changeset, files: &Files, exact: Option<&[Change]>) -> Checked<()> {
        let generation = self.expect(self.repo.generation(id), Invariant::Derived, "generation")?;
        self.check_generation(id, &changeset.parents, generation)?;
        self.compare_tree(id, files, Invariant::Model)?;
        if let Some(exact) = exact {
            let parent = changeset.first_parent().expect("committed changesets have a parent");
            self.check_diff(&parent, id, Some(exact))?;
        }
        self.record_commit(*id, changeset.parents.clone());
        Ok(())
    }

    pub fn commit(&mut self, mut work: Work) -> Checked<Option<Work>> {
        if let Some(missing) = work.missing_blob
            && self.repo.store.memory.get(Namespace::Blob, &missing).expect("memory get").is_some()
        {
            self.event(format!("skip '{}': its missing blob was uploaded by another agent", work.message));
            return Ok(None);
        }
        let index = work.committed.len();
        let parent = work.committed.last().copied().unwrap_or(work.base);
        let message = if work.layers.len() > 1 {
            format!("{} part {index}", work.message)
        } else {
            work.message.clone()
        };
        let changeset = Changeset {
            parents: vec![parent],
            author: work.author.clone(),
            message,
            time_ms: work.time_ms,
            changes: work.layers[index].changes.clone(),
        };
        let lazy = work.lazy;
        let (result, counts) = self.op(|repo| match lazy {
            true => repo.commit_for_land(changeset.clone()),
            false => repo.commit(changeset.clone()),
        });
        self.event(format!("commit '{}': {result:?}", changeset.message));
        let id = match result {
            Ok(id) => id,
            Err(Refusal::Invalid { .. }) if work.invalid => {
                self.stats.invalid += 1;
                return Ok(None);
            }
            Err(Refusal::Missing { what: "blob", key }) if Some(key) == work.missing_blob => {
                self.stats.missing += 1;
                return Ok(None);
            }
            Err(Refusal::Store(_)) => return self.retry(work, "commit"),
            Err(other) => return Err(self.violation(Invariant::Model, format!("commit of '{}' refused: {other:?}", changeset.message))),
        };
        if work.invalid && !lazy {
            return Err(self.violation(Invariant::Model, format!("commit {id:?} accepted a file/directory replacement")));
        }
        if let Some(missing) = work.missing_blob {
            return Err(self.violation(
                Invariant::Addressing,
                format!("commit {id:?} accepted a put of blob {missing:?}, which does not exist"),
            ));
        }
        if id != changeset.id() {
            return Err(self.violation(
                Invariant::Addressing,
                format!("commit returned {id:?}, not the hash of its encoding"),
            ));
        }
        let layer = &work.layers[index];
        let depth = layer
            .changes
            .iter()
            .map(|change| change.path().components().count() as u64)
            .max()
            .unwrap_or(1);
        self.check_cost("commit", counts, Cost::change(layer.changes.len() as u64, depth, 1))?;
        let (files, changes) = (layer.files.clone(), layer.changes.clone());
        if lazy {
            let generation = self.expect(self.repo.generation(&id), Invariant::Derived, "generation")?;
            self.check_generation(&id, &changeset.parents, generation)?;
            self.record_commit(id, changeset.parents.clone());
        } else {
            self.check_committed(&id, &changeset, &files, Some(&changes))?;
        }
        self.stats.commits += 1;
        work.committed.push(id);
        work.attempts = 0;
        if work.committed.len() < work.layers.len() {
            return Ok(Some(work));
        }
        work.landing = Some(id);
        self.after_stack(work, id)
    }

    fn after_stack(&mut self, work: Work, tip: Hash) -> Checked<Option<Work>> {
        if work.merge {
            return Self::advance(work, Phase::Merge);
        }
        if work.race && self.repo.store.armed_race().is_none() && work.base == self.head() {
            self.repo.store.arm_race(Race { from: work.base, to: tip });
            return Self::advance(work, Phase::Race);
        }
        let phase = if work.rebase_first { Phase::Rebase } else { Phase::Land };
        Self::advance(work, phase)
    }

    pub fn rebase(&mut self, mut work: Work) -> Checked<Option<Work>> {
        let Some(head) = self.read_main()? else {
            return self.retry(work, "read main");
        };
        if head == work.base {
            return Self::advance(work, Phase::Land);
        }
        let landing = work.landing.expect("committed before rebase");
        let (result, counts) = self.op(|repo| repo.rebase(&landing, &head));
        self.event(format!("rebase '{}' onto {head:?}: {result:?}", work.message));
        let expected = self.expected_after(&work.base, &work.ours, &[head]);
        let rebased = match result {
            Ok(rebased) => rebased,
            Err(Refusal::Conflict(conflict)) => {
                if expected.is_some() || conflict.paths.is_empty() {
                    return Err(self.violation(
                        Invariant::Model,
                        format!(
                            "rebase of '{}' conflicted on {:?}; the reference merges cleanly",
                            work.message, conflict.paths
                        ),
                    ));
                }
                self.stats.conflicts += 1;
                self.pending.remove(&work.message);
                return Ok(None);
            }
            Err(Refusal::AlreadyPresent { onto }) if onto == head && expected.as_ref() == Some(&self.snapshots[&head].files) => {
                self.stats.already_present += 1;
                self.pending.remove(&work.message);
                return Ok(None);
            }
            Err(Refusal::Store(_)) => return self.retry(work, "rebase"),
            Err(other) => return Err(self.violation(Invariant::Model, format!("rebase of '{}' refused: {other:?}", work.message))),
        };
        let Some(expected) = expected else {
            return Err(self.violation(
                Invariant::Model,
                format!("rebase of '{}' merged edits the reference says conflict", work.message),
            ));
        };
        self.check_cost("rebase", counts, Cost::change(work.changes, work.depth, 1))?;
        let changeset = self.expect(self.repo.changeset(&rebased), Invariant::Model, "read rebased")?;
        if changeset.first_parent() != Some(head) || changeset.message != work.message {
            return Err(self.violation(Invariant::Model, format!("rebased {rebased:?} has parents {:?}", changeset.parents)));
        }
        self.check_committed(&rebased, &changeset, &expected, None)?;
        self.stats.rebases += 1;
        let pending = self.pending.get_mut(&work.message).expect("rebased change is pending");
        pending.base = head;
        pending.ours = expected.clone();
        work.base = head;
        work.ours = expected;
        work.landing = Some(rebased);
        Self::advance(work, Phase::Land)
    }

    pub fn merge(&mut self, mut work: Work) -> Checked<Option<Work>> {
        let Some(head) = self.read_main()? else {
            return self.retry(work, "read main");
        };
        let tip = *work.committed.last().expect("stack committed before merge");
        let (result, counts) = self.op(|repo| repo.merge(&head, &tip, &work.author, &work.message, work.time_ms));
        self.event(format!("merge '{}' into {head:?}: {result:?}", work.message));
        let expected = self.expected_after(&work.base, &work.ours, &[head]);
        let merged = match result {
            Ok(merged) => merged,
            Err(Refusal::Conflict(_)) if expected.is_none() => {
                self.stats.conflicts += 1;
                self.pending.remove(&work.message);
                return Ok(None);
            }
            Err(Refusal::Store(_)) => return self.retry(work, "merge"),
            Err(other) => return Err(self.violation(Invariant::Model, format!("merge of '{}' refused: {other:?}", work.message))),
        };
        let Some(expected) = expected else {
            return Err(self.violation(
                Invariant::Model,
                format!("merge of '{}' merged edits the reference says conflict", work.message),
            ));
        };
        let distance = self.generations[&head] - self.generations[&work.base];
        let cost = Cost {
            distance,
            ..Cost::change(work.changes, work.depth, 1)
        };
        self.check_cost("merge", counts, cost)?;
        let changeset = self.expect(self.repo.changeset(&merged), Invariant::Model, "read merge")?;
        if changeset.parents != [head, tip] {
            return Err(self.violation(Invariant::Model, format!("merge {merged:?} has parents {:?}", changeset.parents)));
        }
        let base = self.expect(self.repo.merge_base(&head, &tip), Invariant::Derived, "merge_base")?;
        if base != Some(work.base) {
            return Err(self.violation(
                Invariant::Derived,
                format!("merge_base({head:?}, {tip:?}) is {base:?}, expected {:?}", work.base),
            ));
        }
        self.check_committed(&merged, &changeset, &expected, None)?;
        self.stats.merges += 1;
        work.landing = Some(merged);
        work.merged_onto = Some(head);
        Self::advance(work, Phase::Land)
    }

    pub fn land(&mut self, work: Work) -> Checked<Option<Work>> {
        if work.lazy || (!work.merge && self.prng.chance(self.batch_per_mille)) {
            return self.land_batched(work);
        }
        let landing = work.landing.expect("committed before land");
        let before = self.head();
        let (result, counts) = if self.edge.chosen() {
            self.stats.edge_lands += 1;
            let edge = std::sync::Arc::clone(&self.edge);
            let (answered, counts) = self.op(|repo| edge.land(&repo.store, MAIN, &landing));
            self.event(format!("land '{}' through the edge step machine", work.message));
            let result = answered.map_err(|detail| self.violation(Invariant::Edge, detail))?;
            if let Ok(LandOutcome::Landed { changeset, .. }) = &result {
                let checked = self.edge.check_pack(&self.repo.store, changeset);
                checked.map_err(|detail| self.violation(Invariant::Edge, detail))?;
            }
            (result, counts)
        } else {
            self.op(|repo| repo.land(MAIN, &landing))
        };
        self.event(format!("land '{}': {result:?}", work.message));
        let mut mains = vec![before];
        mains.extend(self.fired.iter().map(|race| race.to));
        let attempts = (mains.len() as u64).max(counts.swaps).max(counts.ref_gets.div_ceil(2));
        let cost = Cost {
            distance: self.generations[&before] - self.generations[&work.base],
            ..Cost::change(work.changes, work.depth, attempts)
        };
        self.check_cost("land", counts, cost)?;
        self.land_result(work, result, mains)
    }

    pub fn land_result(&mut self, work: Work, result: Result<LandOutcome, Refusal>, mains: Vec<Hash>) -> Checked<Option<Work>> {
        let before = mains[0];
        let message = work.message.clone();
        if work.invalid {
            match result {
                Err(Refusal::Invalid { .. } | Refusal::Conflict(_)) => {
                    self.stats.invalid += 1;
                    return Ok(None);
                }
                Ok(_) | Err(Refusal::AlreadyPresent { .. }) => {
                    return Err(self.violation(Invariant::Model, format!("land of invalid '{message}' gave {result:?}")));
                }
                _ => {}
            }
        }
        match result {
            Ok(LandOutcome::Landed { changeset, previous, .. }) => {
                self.claims.push(Claim::Landed {
                    message,
                    changeset,
                    previous,
                });
                Ok(None)
            }
            Err(Refusal::Conflict(_)) if !work.merge => {
                self.claims.push(Claim::Conflict { message, mains });
                Ok(None)
            }
            Err(Refusal::AlreadyPresent { .. }) if !work.merge => {
                self.claims.push(Claim::AlreadyPresent { message, mains });
                Ok(None)
            }
            Err(Refusal::Contended { attempts }) => {
                if self.fired.is_empty() || attempts != self.config.land_attempts_max {
                    return Err(self.violation(Invariant::Model, format!("land contended after {attempts} attempts without a race")));
                }
                self.stats.contended += 1;
                self.retry(work, "land")
            }
            Err(Refusal::Invalid { .. }) if work.merge && (work.merged_onto != Some(before) || !self.fired.is_empty()) => {
                Self::advance(work, Phase::Merge)
            }
            Err(Refusal::Store(_)) => {
                self.stats.unknown_lands += 1;
                Self::advance(work, Phase::Resolve)
            }
            Err(other) => Err(self.violation(Invariant::Model, format!("land of '{message}' refused: {other:?}"))),
        }
    }

    pub fn resolve(&mut self, work: Work) -> Checked<Option<Work>> {
        let (message, base, limit) = (work.message.clone(), work.base, self.heads.len() + 1);
        let (result, _) = self.op(|repo| -> Result<Option<Hash>, Refusal> {
            let mut cursor = nanoversion_core::RefStore::get_ref(&repo.store, MAIN)?;
            for _ in 0..limit {
                let Some(current) = cursor.filter(|current| *current != base) else {
                    return Ok(None);
                };
                let changeset = repo.changeset(&current)?;
                if changeset.message == message {
                    return Ok(Some(current));
                }
                cursor = changeset.first_parent();
            }
            Ok(None)
        });
        let Ok(found) = result else {
            return self.retry(work, "resolve");
        };
        let landed = self.pending.get(&work.message).and_then(|pending| pending.landed);
        self.event(format!("resolve '{}': {found:?}", work.message));
        if found != landed {
            return Err(self.violation(
                Invariant::Model,
                format!("resolving '{}' found {found:?}; main shows {landed:?}", work.message),
            ));
        }
        if found.is_some() {
            self.pending.remove(&work.message);
            return Ok(None);
        }
        let phase = if work.merge { Phase::Merge } else { Phase::Land };
        Self::advance(work, phase)
    }

    pub fn race(&mut self, mut work: Work) -> Checked<Option<Work>> {
        if self.pending.get(&work.message).is_some_and(|pending| pending.landed.is_some()) {
            self.stats.races += 1;
            self.pending.remove(&work.message);
            return Ok(None);
        }
        let ours = self.repo.store.armed_race().filter(|race| Some(race.to) == work.landing);
        if ours.is_some_and(|race| race.from == self.head()) && work.waits < RACE_WAITS_MAX {
            work.waits += 1;
            return Ok(Some(work));
        }
        if ours.is_some() {
            self.repo.store.disarm_race();
        }
        Self::advance(work, Phase::Land)
    }
}
