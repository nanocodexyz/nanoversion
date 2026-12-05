use crate::prng::Prng;
use crate::sim::{Checked, Invariant, Violation};
use nanoversion_core::{Hash, Namespace, ObjectStore, RefStore, StoreError};
use nanoversion_stores::address::Credentials;
use nanoversion_stores::{AnyStore, Config, StoreCanary};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const STORE_HANDLES: usize = 3;
pub const STORE_REFS: u64 = 3;
pub const STORE_OBJECT_BYTES_MAX: u64 = 700;
pub const STORE_SEGMENT_BYTES_MAX: u64 = 4096;
pub const STORE_STEPS_MAX: u64 = 400;
pub const STORE_RECHECK_MAX: usize = 256;

type Key = (Namespace, Hash);

struct Scenario {
    root: PathBuf,
    config: Config,
    handles: Vec<AnyStore>,
    objects: BTreeMap<Key, Vec<u8>>,
    refs: BTreeMap<String, Hash>,
    rng: Prng,
    step: u64,
    digest: u64,
}

fn violation(invariant: Invariant, step: u64, detail: String) -> Violation {
    Violation {
        invariant,
        step,
        detail,
        trace: String::new(),
    }
}

fn url(root: &Path) -> String {
    format!("shards:log:{}|log:{}", root.join("a").display(), root.join("b").display())
}

pub fn run(seed: u64, steps: u64, canary: StoreCanary) -> Checked<u64> {
    let root = std::env::temp_dir().join(format!("nanoversion-sim-stores-{}-{seed}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let config = Config {
        object_bytes_max: STORE_OBJECT_BYTES_MAX,
        log_segment_bytes_max: STORE_SEGMENT_BYTES_MAX,
        sync_writes: false,
        canary,
        ..Config::default()
    };
    let result = Scenario::open(root.clone(), config, seed).and_then(|mut scenario| {
        for _ in 0..steps.min(STORE_STEPS_MAX) {
            scenario.step()?;
        }
        Ok(scenario.digest)
    });
    let _ = std::fs::remove_dir_all(&root);
    result
}

impl Scenario {
    fn open(root: PathBuf, config: Config, seed: u64) -> Checked<Scenario> {
        let mut scenario = Scenario {
            root,
            config,
            handles: Vec::new(),
            objects: BTreeMap::new(),
            refs: BTreeMap::new(),
            rng: Prng::new(seed ^ 0x5354_4f52_4553),
            step: 0,
            digest: 0,
        };
        for _ in 0..STORE_HANDLES {
            let handle = scenario.open_handle()?;
            scenario.handles.push(handle);
        }
        Ok(scenario)
    }

    fn open_handle(&self) -> Checked<AnyStore> {
        nanoversion_stores::open(&url(&self.root), &Credentials::default(), self.config.clone())
            .map_err(|error| violation(Invariant::StoreObjects, self.step, format!("open: {error:?}")))
    }

    fn fold(&mut self, value: u64) {
        self.digest = (self.digest ^ value).wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(17);
    }

    fn failed(&self, error: StoreError) -> Violation {
        violation(Invariant::StoreObjects, self.step, format!("store error {error:?}"))
    }

    fn step(&mut self) -> Checked<()> {
        self.step += 1;
        let handle = self.rng.index(STORE_HANDLES);
        let roll = self.rng.below(100);
        self.fold(roll << 8 | handle as u64);
        match roll {
            0..30 => self.put_new(handle),
            30..40 => self.put_again(handle, false),
            40..45 => self.put_again(handle, true),
            45..75 => self.get_known(handle),
            75..80 => self.get_absent(handle),
            80..92 => self.swap(handle),
            92..96 => self.read_refs(handle),
            _ => self.reopen(handle),
        }
    }

    fn random_bytes(&mut self) -> Vec<u8> {
        let length = self.rng.below(STORE_OBJECT_BYTES_MAX + 1) as usize;
        (0..length).map(|_| self.rng.below(256) as u8).collect()
    }

    fn put_new(&mut self, handle: usize) -> Checked<()> {
        let bytes = self.random_bytes();
        let namespace = match self.rng.below(4) {
            0 => Namespace::Blob,
            1 => Namespace::Tree,
            2 => Namespace::Changeset,
            _ => Namespace::Derived(1 + self.rng.below(4) as u8),
        };
        let key = Hash::of(&[bytes.as_slice(), &self.step.to_le_bytes()].concat());
        self.handles[handle]
            .put(namespace, &key, &bytes)
            .map_err(|error| self.failed(error))?;
        self.objects.insert((namespace, key), bytes);
        Ok(())
    }

    fn known(&mut self) -> Option<(Key, Vec<u8>)> {
        if self.objects.is_empty() {
            return None;
        }
        let pick = self.rng.index(self.objects.len());
        self.objects.iter().nth(pick).map(|(key, bytes)| (*key, bytes.clone()))
    }

    fn put_again(&mut self, handle: usize, different: bool) -> Checked<()> {
        let Some(((namespace, key), mut bytes)) = self.known() else {
            return Ok(());
        };
        match bytes.first_mut() {
            Some(first) if different => *first ^= 0x5A,
            None if different => bytes.push(0x5A),
            _ => {}
        }
        match (self.handles[handle].put(namespace, &key, &bytes), different) {
            (Ok(()), false) | (Err(StoreError::Corrupt { .. }), true) => Ok(()),
            (outcome, _) => Err(violation(
                Invariant::StoreObjects,
                self.step,
                format!("put {namespace:?} {key} again (different bytes: {different}) on handle {handle}: {outcome:?}"),
            )),
        }
    }

    fn expect_object(&self, handle: usize, key: Key, bytes: &[u8], invariant: Invariant) -> Checked<()> {
        let found = self.handles[handle].get(key.0, &key.1).map_err(|error| self.failed(error))?;
        if found.as_deref() != Some(bytes) {
            return Err(violation(
                invariant,
                self.step,
                format!(
                    "handle {handle} reads {:?} {} as {:?} bytes, wanted {}",
                    key.0,
                    key.1,
                    found.map(|found| found.len()),
                    bytes.len()
                ),
            ));
        }
        Ok(())
    }

    fn get_known(&mut self, handle: usize) -> Checked<()> {
        let Some((key, bytes)) = self.known() else {
            return Ok(());
        };
        self.fold(bytes.len() as u64);
        self.expect_object(handle, key, &bytes, Invariant::StoreObjects)
    }

    fn get_absent(&mut self, handle: usize) -> Checked<()> {
        let key = Hash::of(&self.rng.next_u64().to_le_bytes());
        match self.handles[handle].get(Namespace::Blob, &key) {
            Ok(None) => Ok(()),
            outcome => Err(violation(
                Invariant::StoreObjects,
                self.step,
                format!("absent {key} read as {outcome:?}"),
            )),
        }
    }

    fn ref_name(&mut self) -> String {
        format!("refs/{}", self.rng.below(STORE_REFS))
    }

    fn swap(&mut self, handle: usize) -> Checked<()> {
        let name = self.ref_name();
        let current = self.refs.get(&name).copied();
        let expected = match self.rng.chance(700) {
            true => current,
            false => Some(Hash::of(&self.rng.next_u64().to_le_bytes())),
        };
        let new = Hash::of(&self.rng.next_u64().to_le_bytes());
        let swapped = self.handles[handle]
            .compare_and_swap(&name, expected, new)
            .map_err(|error| self.failed(error))?;
        self.fold(u64::from(swapped));
        if swapped != (expected == current) {
            return Err(violation(
                Invariant::StoreRefs,
                self.step,
                format!("compare_and_swap {name} expecting {expected:?} over {current:?} returned {swapped}"),
            ));
        }
        if swapped {
            self.refs.insert(name, new);
        }
        Ok(())
    }

    fn read_refs(&mut self, handle: usize) -> Checked<()> {
        let name = self.ref_name();
        let found = self.handles[handle].get_ref(&name).map_err(|error| self.failed(error))?;
        let listed = self.handles[handle].list_refs("refs/").map_err(|error| self.failed(error))?;
        let model: Vec<(String, Hash)> = self.refs.iter().map(|(name, hash)| (name.clone(), *hash)).collect();
        if found != self.refs.get(&name).copied() || listed != model {
            return Err(violation(
                Invariant::StoreRefs,
                self.step,
                format!(
                    "handle {handle} reads {name} as {found:?} and lists {} refs, model has {}",
                    listed.len(),
                    model.len()
                ),
            ));
        }
        Ok(())
    }

    fn reopen(&mut self, handle: usize) -> Checked<()> {
        self.handles[handle] = self.open_handle()?;
        let checks: Vec<(Key, Vec<u8>)> = self
            .objects
            .iter()
            .rev()
            .take(STORE_RECHECK_MAX)
            .map(|(key, bytes)| (*key, bytes.clone()))
            .collect();
        for (key, bytes) in checks {
            self.expect_object(handle, key, &bytes, Invariant::StoreRecovery)?;
        }
        Ok(())
    }
}
