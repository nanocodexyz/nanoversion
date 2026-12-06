use crate::Fallible;
use crate::plan::{Event, Plan, Step};
use nanoversion_core::{Change, Changeset, Hash, Kind, LandOutcome, Namespace, ObjectStore, Path, RefStore, Refusal, Repo, StoreError};
use nanoversion_protocol::{Combiner, CombinerConfig, Edit, RemoteRepo, WriteRequest};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

pub const REF_MAIN: &str = "main";
pub const AUTHOR: &str = "bench";
pub const PROGRESS_STEPS: u64 = 5_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Written {
    Landed { id: Hash, attempts: u32, rebased: bool },
    Committed(Hash),
    Conflict,
    Contended,
}

pub trait Api: Sync {
    fn head(&self) -> Fallible<Option<Hash>>;
    fn write(&self, parent: Option<Hash>, step: &Step, land: bool) -> Fallible<Written>;
    fn read(&self, at: &Hash, path: &str) -> Fallible<Vec<u8>>;
    fn rebase(&self, changeset: &Hash, onto: &Hash) -> Fallible<Hash>;
}

impl<T: Api + ?Sized> Api for &T {
    fn head(&self) -> Fallible<Option<Hash>> {
        (**self).head()
    }
    fn write(&self, parent: Option<Hash>, step: &Step, land: bool) -> Fallible<Written> {
        (**self).write(parent, step, land)
    }
    fn read(&self, at: &Hash, path: &str) -> Fallible<Vec<u8>> {
        (**self).read(at, path)
    }
    fn rebase(&self, changeset: &Hash, onto: &Hash) -> Fallible<Hash> {
        (**self).rebase(changeset, onto)
    }
}

fn refused(refusal: Refusal) -> String {
    format!("{refusal:?}")
}

fn path_of(text: &str) -> Fallible<Path> {
    Path::new(text).map_err(|error| format!("path {text}: {error:?}"))
}

fn written(result: Result<LandOutcome, Refusal>) -> Fallible<Written> {
    match result {
        Ok(LandOutcome::Landed {
            changeset,
            attempts,
            rebased,
            ..
        }) => Ok(Written::Landed {
            id: changeset,
            attempts,
            rebased,
        }),
        Err(Refusal::Conflict(_) | Refusal::AlreadyPresent { .. }) => Ok(Written::Conflict),
        Err(Refusal::Contended { .. }) => Ok(Written::Contended),
        Err(refusal) => Err(refused(refusal)),
    }
}

#[derive(Default)]
pub struct Counting<S> {
    pub inner: S,
    pub gets: AtomicU64,
    pub puts: AtomicU64,
    pub bytes_got: AtomicU64,
    pub bytes_put: AtomicU64,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Counts {
    pub gets: u64,
    pub puts: u64,
    pub bytes_got: u64,
    pub bytes_put: u64,
}

impl Counts {
    pub fn since(self, before: Counts) -> Counts {
        Counts {
            gets: self.gets - before.gets,
            puts: self.puts - before.puts,
            bytes_got: self.bytes_got - before.bytes_got,
            bytes_put: self.bytes_put - before.bytes_put,
        }
    }
}

impl<S> Counting<S> {
    pub fn new(inner: S) -> Counting<S> {
        Counting {
            inner,
            gets: AtomicU64::new(0),
            puts: AtomicU64::new(0),
            bytes_got: AtomicU64::new(0),
            bytes_put: AtomicU64::new(0),
        }
    }

    pub fn counts(&self) -> Counts {
        Counts {
            gets: self.gets.load(Ordering::Relaxed),
            puts: self.puts.load(Ordering::Relaxed),
            bytes_got: self.bytes_got.load(Ordering::Relaxed),
            bytes_put: self.bytes_put.load(Ordering::Relaxed),
        }
    }
}

impl<S: ObjectStore> ObjectStore for Counting<S> {
    fn put(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) -> Result<(), StoreError> {
        self.puts.fetch_add(1, Ordering::Relaxed);
        self.bytes_put.fetch_add(bytes.len() as u64, Ordering::Relaxed);
        self.inner.put(namespace, key, bytes)
    }
    fn get(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        self.gets.fetch_add(1, Ordering::Relaxed);
        let found = self.inner.get(namespace, key)?;
        if let Some(bytes) = &found {
            self.bytes_got.fetch_add(bytes.len() as u64, Ordering::Relaxed);
        }
        Ok(found)
    }
    fn put_delta(&self, namespace: Namespace, key: &Hash, bytes: &[u8], base: &Hash) -> Result<(), StoreError> {
        self.puts.fetch_add(1, Ordering::Relaxed);
        self.bytes_put.fetch_add(bytes.len() as u64, Ordering::Relaxed);
        self.inner.put_delta(namespace, key, bytes, base)
    }
    fn get_frame(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        self.gets.fetch_add(1, Ordering::Relaxed);
        let found = self.inner.get_frame(namespace, key)?;
        if let Some(bytes) = &found {
            self.bytes_got.fetch_add(bytes.len() as u64, Ordering::Relaxed);
        }
        Ok(found)
    }
}

impl<S: RefStore> RefStore for Counting<S> {
    fn get_ref(&self, name: &str) -> Result<Option<Hash>, StoreError> {
        self.inner.get_ref(name)
    }
    fn compare_and_swap(&self, name: &str, expected: Option<Hash>, new: Hash) -> Result<bool, StoreError> {
        self.inner.compare_and_swap(name, expected, new)
    }
    fn list_refs(&self, prefix: &str) -> Result<Vec<(String, Hash)>, StoreError> {
        self.inner.list_refs(prefix)
    }
}

fn commit_step<S: ObjectStore + RefStore>(repo: &Repo<S>, parent: Option<Hash>, step: &Step, lazy: bool) -> Fallible<Hash> {
    let mut changes = Vec::with_capacity(step.files.len());
    for (path, bytes) in &step.files {
        let blob = repo.put_blob(bytes).map_err(refused)?;
        changes.push(Change::Put {
            path: path_of(path)?,
            kind: Kind::File,
            blob,
            bytes: bytes.len() as u64,
        });
    }
    let changeset = Changeset {
        parents: parent.into_iter().collect(),
        author: AUTHOR.to_string(),
        message: step.message.clone(),
        time_ms: step.time_ms,
        changes,
    };
    match lazy {
        true => repo.commit_for_land(changeset).map_err(refused),
        false => repo.commit(changeset).map_err(refused),
    }
}

pub struct Combined<S> {
    pub repo: Arc<Repo<S>>,
    pub combiner: Combiner<S>,
}

impl<S: ObjectStore + RefStore + 'static> Combined<S> {
    pub fn new(repo: Arc<Repo<S>>) -> Combined<S> {
        let combiner = Combiner::new(Arc::clone(&repo), CombinerConfig::standard());
        Combined { repo, combiner }
    }
}

impl<S: ObjectStore + RefStore + 'static> Api for Combined<S> {
    fn head(&self) -> Fallible<Option<Hash>> {
        self.repo.head()
    }
    fn write(&self, parent: Option<Hash>, step: &Step, land: bool) -> Fallible<Written> {
        let id = commit_step(&self.repo, parent, step, land)?;
        if !land {
            return Ok(Written::Committed(id));
        }
        written(self.combiner.land(REF_MAIN, &id))
    }
    fn read(&self, at: &Hash, path: &str) -> Fallible<Vec<u8>> {
        self.repo.read(at, path)
    }
    fn rebase(&self, changeset: &Hash, onto: &Hash) -> Fallible<Hash> {
        Api::rebase(&*self.repo, changeset, onto)
    }
}

impl<S: ObjectStore + RefStore> Api for Repo<S> {
    fn head(&self) -> Fallible<Option<Hash>> {
        self.store.get_ref(REF_MAIN).map_err(|error| format!("{error:?}"))
    }

    fn write(&self, parent: Option<Hash>, step: &Step, land: bool) -> Fallible<Written> {
        let id = commit_step(self, parent, step, false)?;
        if !land {
            return Ok(Written::Committed(id));
        }
        written(self.land(REF_MAIN, &id))
    }

    fn read(&self, at: &Hash, path: &str) -> Fallible<Vec<u8>> {
        self.read_file(at, &path_of(path)?)
            .map_err(refused)?
            .ok_or_else(|| format!("{path} missing at {at}"))
    }

    fn rebase(&self, changeset: &Hash, onto: &Hash) -> Fallible<Hash> {
        Repo::rebase(self, changeset, onto).map_err(refused)
    }
}

pub fn remote_write(remote: &RemoteRepo, parent: Option<Hash>, step: &Step, land: Option<&str>) -> Fallible<Written> {
    let mut edits = Vec::with_capacity(step.files.len());
    for (path, bytes) in &step.files {
        edits.push(Edit {
            path: path_of(path)?,
            content: Some((Kind::File, bytes.clone())),
        });
    }
    let request = WriteRequest {
        parent,
        author: AUTHOR.to_string(),
        message: step.message.clone(),
        time_ms: step.time_ms,
        edits,
        land: land.map(str::to_string),
    };
    match RemoteRepo::write(remote, &request) {
        Ok(response) => match response.landed {
            None => Ok(Written::Committed(response.changeset)),
            Some(outcome) => written(Ok(outcome)),
        },
        Err(refusal) => written(Err(refusal)),
    }
}

impl Api for RemoteRepo {
    fn head(&self) -> Fallible<Option<Hash>> {
        self.get_ref(REF_MAIN).map_err(refused)
    }

    fn write(&self, parent: Option<Hash>, step: &Step, land: bool) -> Fallible<Written> {
        remote_write(self, parent, step, land.then_some(REF_MAIN))
    }

    fn read(&self, at: &Hash, path: &str) -> Fallible<Vec<u8>> {
        self.read_file(at, &path_of(path)?)
            .map_err(refused)?
            .ok_or_else(|| format!("{path} missing at {at}"))
    }

    fn rebase(&self, changeset: &Hash, onto: &Hash) -> Fallible<Hash> {
        RemoteRepo::rebase(self, changeset, onto).map_err(refused)
    }
}

#[derive(Debug, Clone)]
pub struct Built {
    pub change: Option<Hash>,
    pub marks: Vec<(u64, Hash)>,
    pub seconds: f64,
}

pub fn build(api: &dyn Api, plan: &Plan, label: &str) -> Fallible<Built> {
    let start = Instant::now();
    let total = plan.main_steps();
    let mut head: Option<Hash> = api.head()?;
    if head.is_some() {
        return Err(format!("{label}: main already exists"));
    }
    let mut change = None;
    let mut marks = Vec::new();
    let mut landed: u64 = 0;
    plan.run(&mut |event| {
        match event {
            Event::Main(step) => match api.write(head, &step, true)? {
                Written::Landed { id, .. } => {
                    head = Some(id);
                    landed += 1;
                    if landed.is_multiple_of(PROGRESS_STEPS) {
                        eprintln!("{label}: {landed}/{total} changesets in {:.1} s", start.elapsed().as_secs_f64());
                    }
                }
                other => return Err(format!("{label}: build step {} did not land: {other:?}", step.message)),
            },
            Event::Change(step) => match api.write(head, &step, false)? {
                Written::Committed(id) => change = Some(id),
                other => return Err(format!("{label}: change commit: {other:?}")),
            },
            Event::Upstream(count) => marks.push((count, head.expect("upstream after the base"))),
        }
        Ok(())
    })?;
    let seconds = start.elapsed().as_secs_f64();
    eprintln!("{label}: built {landed} changesets in {seconds:.1} s");
    if head.is_none() {
        return Err(format!("{label}: empty plan"));
    }
    Ok(Built { change, marks, seconds })
}
