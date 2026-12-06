use crate::agent::{Phase, Work};
use crate::check::{COST_FIXED_OPERATIONS, Cost};
use crate::sim::{Checked, Invariant, MAIN, Sim};
use nanoversion_core::combine::fast_prepare;
use nanoversion_core::derived::DERIVED_ROOT_TREE;
use nanoversion_core::{Hash, Namespace, ObjectStore, Prepare, RefStore};
use nanoversion_protocol::Writers;

impl Sim {
    fn check_behind(&mut self) -> Checked<()> {
        let memory = &self.repo.store.memory;
        let head = memory.get_ref(MAIN).expect("memory ref").expect("main has a head");
        let held = self.writers.as_ref().map_or(0, Writers::held_count);
        let durable = memory.get(Namespace::Changeset, &head).expect("memory get").is_some();
        let root = match memory.get(Namespace::Derived(DERIVED_ROOT_TREE), &head).expect("memory get") {
            None => true,
            Some(bytes) => {
                let tree = Hash(bytes.try_into().expect("a root pointer is a hash"));
                memory.get(Namespace::Tree, &tree).expect("memory get").is_some()
            }
        };
        if !durable || !root {
            return Err(self.violation(
                Invariant::Behind,
                format!("main names {head:?} with {held} puts still behind: changeset stored {durable}, root tree stored {root}"),
            ));
        }
        Ok(())
    }

    fn land_cost(&self, work: &Work, before: &nanoversion_core::Hash) -> Cost {
        Cost {
            distance: self.generations[before] - self.generations[&work.base],
            ..Cost::change(work.changes, work.depth, 1)
        }
    }

    pub fn land_batched(&mut self, mut work: Work) -> Checked<Option<Work>> {
        let landing = work.landing.expect("committed before land");
        let before = self.head();
        if self.log.trusted() && self.prng.chance(500) {
            let snapshot = self.log.snapshot();
            let (loaded, counts) = self.op(|repo| repo.changeset(&landing));
            if let Ok(loaded) = loaded
                && let Some(prepared) = fast_prepare(&snapshot, landing, &loaded, self.config.canary)
            {
                self.event(format!("fast-prepare '{}' onto {:?}", work.message, prepared.onto));
                self.check_cost("fast-prepare", counts, Cost::change(1, 1, 1))?;
                let bytes = loaded.encode();
                let staged = [(Namespace::Changeset, landing, bytes.as_slice())];
                let _ = self.op_lane(|lane| lane.store.put_many(&staged));
                self.queue.push((work.message.clone(), prepared));
                work.phase = Phase::Queued;
                work.attempts = 0;
                return Ok(Some(work));
            }
        }
        let (prepared, counts) = self.op(|repo| repo.land_prepare(MAIN, &landing));
        self.event(format!("prepare '{}': {prepared:?}", work.message));
        self.check_cost("prepare", counts, self.land_cost(&work, &before))?;
        match prepared {
            Prepare::Ready(prepared) => {
                if prepared.candidate != landing {
                    return Err(self.violation(Invariant::Model, format!("prepared {:?} for {landing:?}", prepared.candidate)));
                }
                self.queue.push((work.message.clone(), prepared));
                work.phase = Phase::Queued;
                work.attempts = 0;
                Ok(Some(work))
            }
            Prepare::Done(result) => {
                let mut mains = vec![before];
                mains.extend(self.fired.iter().map(|race| race.to));
                self.land_result(work, result, mains)
            }
        }
    }

    fn queued_agent(&self, message: &str) -> usize {
        self.agents
            .iter()
            .position(|agent| {
                agent
                    .work
                    .as_ref()
                    .is_some_and(|work| work.message == message && work.phase == Phase::Queued)
            })
            .expect("a queued land belongs to a waiting agent")
    }

    pub fn flush(&mut self) -> Checked<()> {
        let take = self.queue.len().min(self.config.land_batch_max as usize);
        let items: Vec<_> = self.queue.drain(..take).collect();
        let before = self.head();
        let mut bound = COST_FIXED_OPERATIONS + self.config.land_walk_changesets_max;
        let generation = self.generations[&before];
        let skip_levels = u64::from(u64::BITS - generation.leading_zeros()) + 1;
        for (message, _) in &items {
            let agent = self.queued_agent(message);
            let work = self.agents[agent].work.as_ref().expect("queued work");
            bound += self.land_cost(work, &before).bound(skip_levels);
        }
        let mut log = std::mem::take(&mut self.log);
        let (round, counts) = self.op_lane(|lane| lane.land_round(MAIN, items, &mut log));
        self.log = log;
        self.check_behind()?;
        self.stats.operations_max = self.stats.operations_max.max(counts.operations());
        if counts.operations() > bound {
            return Err(self.violation(
                Invariant::Cost,
                format!(
                    "land round used {} store operations, bound {bound} ({counts:?})",
                    counts.operations()
                ),
            ));
        }
        self.event(format!(
            "round: {} finished, {} deferred",
            round.finished.len(),
            round.deferred.len()
        ));
        let stacked = round.finished.iter().filter(|(_, result)| result.is_ok()).count() as u64;
        self.stats.rounds += 1;
        self.stats.batched += stacked;
        self.stats.stacked_max = self.stats.stacked_max.max(stacked);
        for (message, result) in round.finished {
            let agent = self.queued_agent(&message);
            let work = self.agents[agent].work.take().expect("queued work");
            self.event(format!("batched land '{message}': {result:?}"));
            let next = self.land_result(work, result, vec![before])?;
            self.agents[agent].work = next;
        }
        self.queue.splice(0..0, round.deferred);
        if let Some(job) = &round.history
            && self.prng.chance(900)
        {
            let (result, counts) = self.op_lane(|lane| lane.publish_root(job));
            self.event(format!("publish root of {:?}: {result:?}", job.top));
            self.check_cost("publish root", counts, Cost::change(1, 1, 1))?;
            self.check_behind()?;
        }
        if let Some(job) = round.history
            && self.prng.chance(700)
        {
            let depth = job
                .changes
                .iter()
                .map(|(change, _)| change.path().components().count() as u64)
                .max()
                .unwrap_or(1);
            let (result, counts) = self.op_lane(|lane| lane.derive_history(&job));
            self.check_behind()?;
            self.event(format!("derive history of {:?}: {result:?}", job.top));
            self.check_cost("derive history", counts, Cost::change(job.changes.len() as u64, depth, 1))?;
        }
        Ok(())
    }
}
