use crate::behind::{WriteBehind, Writers};
use nanoversion_core::cache::TreeCache;
use nanoversion_core::{
    Hash, HistoryJob, LandLog, LandOutcome, ObjectStore, Prepare, Prepared, RefStore, Refusal, Repo, StoreError, Touched,
};
use std::collections::BTreeMap;
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Copy)]
pub struct CombinerConfig {
    pub lanes_max: u64,
    pub mailbox_lands_max: u64,
    pub history_jobs_max: u64,
    pub writers_count: u64,
    pub writer_queue_puts_max: u64,
    pub history_tree_cache_entries_max: u64,
}

impl CombinerConfig {
    pub fn standard() -> CombinerConfig {
        CombinerConfig {
            lanes_max: 1024,
            mailbox_lands_max: 4096,
            history_jobs_max: 64,
            writers_count: 0,
            writer_queue_puts_max: 1 << 16,
            history_tree_cache_entries_max: 1 << 16,
        }
    }
}

pub type Landed = Box<dyn FnOnce(Result<LandOutcome, Refusal>) + Send>;

struct Job {
    reply: Landed,
    prepared: Prepared,
}

pub struct Combiner<S> {
    repo: Arc<Repo<S>>,
    lanes: Mutex<BTreeMap<String, SyncSender<Job>>>,
    writers: Mutex<Option<Arc<Writers>>>,
    config: CombinerConfig,
}

impl<S: ObjectStore + RefStore + 'static> Combiner<S> {
    pub fn new(repo: Arc<Repo<S>>, config: CombinerConfig) -> Combiner<S> {
        assert!(config.lanes_max > 0 && config.mailbox_lands_max > 0 && config.history_jobs_max > 0);
        assert!(config.writer_queue_puts_max > 0);
        Combiner {
            repo,
            lanes: Mutex::new(BTreeMap::new()),
            writers: Mutex::new(None),
            config,
        }
    }

    pub fn land(&self, ref_name: &str, changeset: &Hash) -> Result<LandOutcome, Refusal> {
        let (reply, answer) = sync_channel(1);
        self.land_then(
            ref_name,
            changeset,
            Box::new(move |result| {
                let _ = reply.send(result);
            }),
        );
        answer.recv().expect("a land lane answers every job it takes")
    }

    pub fn land_then(&self, ref_name: &str, changeset: &Hash, reply: Landed) {
        let prepared = match self.repo.land_prepare(ref_name, changeset) {
            Prepare::Done(result) => return reply(result),
            Prepare::Ready(prepared) => prepared,
        };
        let lane = match self.lane(ref_name) {
            Ok(lane) => lane,
            Err(refusal) => return reply(Err(refusal)),
        };
        match lane.try_send(Job { reply, prepared }) {
            Ok(()) => {}
            Err(TrySendError::Full(job)) => (job.reply)(Err(Refusal::Full {
                bound: "mailbox_lands_max",
                value: self.config.mailbox_lands_max,
            })),
            Err(TrySendError::Disconnected(_)) => panic!("land lane for {ref_name} exited"),
        }
    }

    fn lane(&self, ref_name: &str) -> Result<SyncSender<Job>, Refusal> {
        let mut lanes = self.lanes.lock().expect("combiner lanes lock");
        if let Some(lane) = lanes.get(ref_name) {
            return Ok(lane.clone());
        }
        if lanes.len() as u64 >= self.config.lanes_max {
            return Err(Refusal::Full {
                bound: "lanes_max",
                value: self.config.lanes_max,
            });
        }
        let writers = self.writers()?;
        let (sender, receiver) = sync_channel::<Job>(self.config.mailbox_lands_max as usize);
        let (history, jobs) = sync_channel::<HistoryJob>(self.config.history_jobs_max as usize);
        let config = self.repo.config.clone();
        let lane_repo = Repo::new(WriteBehind::new(Arc::clone(&self.repo), writers.as_deref()), config.clone());
        let history_repo = Repo::sharing_cache(
            WriteBehind::new(Arc::clone(&self.repo), writers.as_deref()),
            config,
            Arc::new(TreeCache::new(self.config.history_tree_cache_entries_max)),
        );
        let name = ref_name.to_string();
        let cache_entries_max = self.config.history_tree_cache_entries_max;
        spawn(format!("history {ref_name}"), move || {
            run_history(history_repo, &jobs, cache_entries_max)
        })?;
        spawn(format!("land {ref_name}"), move || run_lane(&lane_repo, &name, &receiver, &history))?;
        lanes.insert(ref_name.to_string(), sender.clone());
        Ok(sender)
    }

    fn writers(&self) -> Result<Option<Arc<Writers>>, Refusal> {
        if self.config.writers_count == 0 {
            return Ok(None);
        }
        let mut writers = self.writers.lock().expect("combiner writers lock");
        if writers.is_none() {
            let started = Writers::start(&self.repo, self.config.writers_count, self.config.writer_queue_puts_max)
                .map_err(|what| Refusal::Store(StoreError::Unavailable { what }))?;
            *writers = Some(Arc::new(started));
        }
        Ok(writers.clone())
    }
}

fn spawn(name: String, body: impl FnOnce() + Send + 'static) -> Result<(), Refusal> {
    std::thread::Builder::new().name(name).spawn(body).map(|_| ()).map_err(|error| {
        Refusal::Store(StoreError::Unavailable {
            what: format!("spawn land lane: {error}"),
        })
    })
}

fn run_history<S: ObjectStore + RefStore>(mut repo: Repo<S>, jobs: &Receiver<HistoryJob>, cache_entries_max: u64) {
    let mut next: Option<HistoryJob> = None;
    loop {
        let mut job = match next.take() {
            Some(job) => job,
            None => match jobs.recv() {
                Ok(job) => job,
                Err(_) => return,
            },
        };
        let mut touched = Touched::of(&job.changes.iter().map(|(change, _)| change.clone()).collect::<Vec<_>>());
        while let Ok(following) = jobs.try_recv() {
            let changes: Vec<_> = following.changes.iter().map(|(change, _)| change.clone()).collect();
            if following.head != job.top || touched.overlaps(&changes) {
                next = Some(following);
                break;
            }
            touched.extend(&Touched::of(&changes));
            job.top = following.top;
            job.changes.extend(following.changes);
        }
        if repo.derive_history(&job).is_err() {
            repo.tree_cache = Arc::new(TreeCache::new(cache_entries_max));
        }
    }
}

fn run_lane<S: ObjectStore + RefStore>(repo: &Repo<S>, ref_name: &str, receiver: &Receiver<Job>, history: &SyncSender<HistoryJob>) {
    let batch_max = repo.config.land_batch_max as usize;
    assert!(batch_max > 0);
    let mut log = LandLog::new();
    let mut waiting: Vec<(Landed, Prepared)> = Vec::new();
    loop {
        if waiting.is_empty() {
            match receiver.recv() {
                Ok(job) => waiting.push((job.reply, job.prepared)),
                Err(_) => return,
            }
        }
        while waiting.len() < batch_max {
            match receiver.try_recv() {
                Ok(job) => waiting.push((job.reply, job.prepared)),
                Err(_) => break,
            }
        }
        let round = repo.land_round(ref_name, std::mem::take(&mut waiting), &mut log);
        for (reply, result) in round.finished {
            reply(result);
        }
        if let Some(job) = round.history {
            history.send(job).expect("the history thread outlives its lane");
        }
        waiting = round.deferred;
    }
}
