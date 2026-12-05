use nanoversion_core::{Hash, HistoryJob, LandLog, LandOutcome, ObjectStore, Prepare, Prepared, RefStore, Refusal, Repo, StoreError};
use std::collections::BTreeMap;
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Copy)]
pub struct CombinerConfig {
    pub lanes_max: u64,
    pub mailbox_lands_max: u64,
    pub history_jobs_max: u64,
}

impl CombinerConfig {
    pub fn standard() -> CombinerConfig {
        CombinerConfig {
            lanes_max: 1024,
            mailbox_lands_max: 4096,
            history_jobs_max: 64,
        }
    }
}

type Reply = SyncSender<Result<LandOutcome, Refusal>>;

struct Job {
    reply: Reply,
    prepared: Prepared,
}

pub struct Combiner<S> {
    repo: Arc<Repo<S>>,
    lanes: Mutex<BTreeMap<String, SyncSender<Job>>>,
    config: CombinerConfig,
}

impl<S: ObjectStore + RefStore + 'static> Combiner<S> {
    pub fn new(repo: Arc<Repo<S>>, config: CombinerConfig) -> Combiner<S> {
        assert!(config.lanes_max > 0 && config.mailbox_lands_max > 0 && config.history_jobs_max > 0);
        Combiner {
            repo,
            lanes: Mutex::new(BTreeMap::new()),
            config,
        }
    }

    pub fn land(&self, ref_name: &str, changeset: &Hash) -> Result<LandOutcome, Refusal> {
        let prepared = match self.repo.land_prepare(ref_name, changeset) {
            Prepare::Done(result) => return result,
            Prepare::Ready(prepared) => prepared,
        };
        let lane = self.lane(ref_name)?;
        let (reply, answer) = sync_channel(1);
        match lane.try_send(Job { reply, prepared }) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                return Err(Refusal::Full {
                    bound: "mailbox_lands_max",
                    value: self.config.mailbox_lands_max,
                });
            }
            Err(TrySendError::Disconnected(_)) => panic!("land lane for {ref_name} exited"),
        }
        answer.recv().expect("a land lane answers every job it takes")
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
        let (sender, receiver) = sync_channel::<Job>(self.config.mailbox_lands_max as usize);
        let (history, jobs) = sync_channel::<HistoryJob>(self.config.history_jobs_max as usize);
        let repo = Arc::clone(&self.repo);
        let name = ref_name.to_string();
        spawn(format!("history {ref_name}"), {
            let repo = Arc::clone(&self.repo);
            move || run_history(&repo, &jobs)
        })?;
        spawn(format!("land {ref_name}"), move || run_lane(&repo, &name, &receiver, &history))?;
        lanes.insert(ref_name.to_string(), sender.clone());
        Ok(sender)
    }
}

fn spawn(name: String, body: impl FnOnce() + Send + 'static) -> Result<(), Refusal> {
    std::thread::Builder::new().name(name).spawn(body).map(|_| ()).map_err(|error| {
        Refusal::Store(StoreError::Unavailable {
            what: format!("spawn land lane: {error}"),
        })
    })
}

fn run_history<S: ObjectStore + RefStore>(repo: &Repo<S>, jobs: &Receiver<HistoryJob>) {
    while let Ok(job) = jobs.recv() {
        let _ = repo.derive_history(&job);
    }
}

fn run_lane<S: ObjectStore + RefStore>(repo: &Repo<S>, ref_name: &str, receiver: &Receiver<Job>, history: &SyncSender<HistoryJob>) {
    let batch_max = repo.config.land_batch_max as usize;
    assert!(batch_max > 0);
    let mut log = LandLog::new();
    let mut waiting: Vec<(Reply, Prepared)> = Vec::new();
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
            let _ = reply.send(result);
        }
        if let Some(job) = round.history {
            history.send(job).expect("the history thread outlives its lane");
        }
        waiting = round.deferred;
    }
}
