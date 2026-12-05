use crate::agent::{Phase, Work};
use crate::check::{COST_FIXED_OPERATIONS, Cost};
use crate::sim::{Checked, Invariant, MAIN, Sim};
use nanoversion_core::Prepare;

impl Sim {
    fn land_cost(&self, work: &Work, before: &nanoversion_core::Hash) -> Cost {
        Cost {
            distance: self.generations[before] - self.generations[&work.base],
            ..Cost::change(work.changes, work.depth, 1)
        }
    }

    pub fn land_batched(&mut self, mut work: Work) -> Checked<Option<Work>> {
        let landing = work.landing.expect("committed before land");
        let before = self.head();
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
        let (round, counts) = self.op(|repo| repo.land_round(MAIN, items, &mut log));
        self.log = log;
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
        if let Some(job) = round.history
            && self.prng.chance(700)
        {
            let depth = job
                .changes
                .iter()
                .map(|(change, _)| change.path().components().count() as u64)
                .max()
                .unwrap_or(1);
            let (result, counts) = self.op(|repo| repo.derive_history(&job));
            self.event(format!("derive history of {:?}: {result:?}", job.top));
            self.check_cost("derive history", counts, Cost::change(job.changes.len() as u64, depth, 1))?;
        }
        Ok(())
    }
}
