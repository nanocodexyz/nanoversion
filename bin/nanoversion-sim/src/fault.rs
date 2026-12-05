use crate::prng::Prng;
use nanoversion_core::{FramedStore, Hash, MemoryStore, Namespace, ObjectStore, RefStore, StoreError};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Copy)]
pub struct FaultRates {
    pub get_per_mille: u64,
    pub put_per_mille: u64,
    pub cas_per_mille: u64,
    pub landed_per_mille: u64,
    pub consecutive_max: u32,
}

impl FaultRates {
    pub const NONE: FaultRates = FaultRates {
        get_per_mille: 0,
        put_per_mille: 0,
        cas_per_mille: 0,
        landed_per_mille: 0,
        consecutive_max: 0,
    };
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub gets: u64,
    pub puts: u64,
    pub ref_gets: u64,
    pub swaps: u64,
    pub faults: u64,
    pub landed_faults: u64,
}

impl Counts {
    pub fn operations(&self) -> u64 {
        self.gets + self.puts + self.ref_gets + self.swaps
    }
    pub fn since(&self, earlier: &Counts) -> Counts {
        Counts {
            gets: self.gets - earlier.gets,
            puts: self.puts - earlier.puts,
            ref_gets: self.ref_gets - earlier.ref_gets,
            swaps: self.swaps - earlier.swaps,
            faults: self.faults - earlier.faults,
            landed_faults: self.landed_faults - earlier.landed_faults,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Race {
    pub from: Hash,
    pub to: Hash,
}

struct FaultState {
    prng: Prng,
    rates: FaultRates,
    enabled: bool,
    consecutive: u32,
    counts: Counts,
    keys: BTreeSet<(Namespace, Hash)>,
    log: Vec<(Namespace, Hash)>,
    race: Option<Race>,
    fired: Vec<Race>,
}

enum Fault {
    Clean,
    Before(StoreError),
    After(StoreError),
}

#[derive(Clone)]
pub struct FaultStore {
    pub memory: Arc<FramedStore<MemoryStore>>,
    state: Arc<Mutex<FaultState>>,
}

impl FaultStore {
    pub fn new(memory: FramedStore<MemoryStore>, prng: Prng, rates: FaultRates) -> FaultStore {
        assert!(rates.get_per_mille <= 1000 && rates.put_per_mille <= 1000 && rates.cas_per_mille <= 1000);
        let state = FaultState {
            prng,
            rates,
            enabled: false,
            consecutive: 0,
            counts: Counts::default(),
            keys: BTreeSet::new(),
            log: Vec::new(),
            race: None,
            fired: Vec::new(),
        };
        FaultStore {
            memory: Arc::new(memory),
            state: Arc::new(Mutex::new(state)),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, FaultState> {
        self.state.lock().expect("fault store lock")
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.lock().enabled = enabled;
    }

    pub fn counts(&self) -> Counts {
        self.lock().counts
    }

    pub fn log_range(&self, start: usize) -> Vec<(Namespace, Hash)> {
        self.lock().log[start..].to_vec()
    }

    pub fn keys(&self) -> Vec<(Namespace, Hash)> {
        self.lock().keys.iter().copied().collect()
    }

    pub fn arm_race(&self, race: Race) {
        let mut state = self.lock();
        assert!(state.race.is_none());
        state.race = Some(race);
    }

    pub fn disarm_race(&self) -> Option<Race> {
        self.lock().race.take()
    }

    pub fn armed_race(&self) -> Option<Race> {
        self.lock().race
    }

    pub fn take_fired(&self) -> Vec<Race> {
        std::mem::take(&mut self.lock().fired)
    }

    fn decide(&self, rate_per_mille: u64, what: &str, may_land: bool) -> Fault {
        let mut state = self.lock();
        if !state.enabled || state.consecutive >= state.rates.consecutive_max || !state.prng.chance(rate_per_mille) {
            state.consecutive = 0;
            return Fault::Clean;
        }
        state.consecutive += 1;
        state.counts.faults += 1;
        let landed_per_mille = state.rates.landed_per_mille;
        if may_land && state.prng.chance(500) {
            let what = format!("simulated timeout on {what}");
            if state.prng.chance(landed_per_mille) {
                state.counts.landed_faults += 1;
                return Fault::After(StoreError::Timeout { what });
            }
            return Fault::Before(StoreError::Timeout { what });
        }
        if state.prng.chance(500) {
            return Fault::Before(StoreError::Timeout {
                what: format!("simulated timeout on {what}"),
            });
        }
        Fault::Before(StoreError::Unavailable {
            what: format!("simulated outage on {what}"),
        })
    }

    fn record(&self, namespace: Namespace, key: &Hash) {
        let mut state = self.lock();
        if state.keys.insert((namespace, *key)) {
            state.log.push((namespace, *key));
        }
    }

    fn fire_race(&self, name: &str, expected: Option<Hash>) {
        let race = {
            let mut state = self.lock();
            match state.race {
                Some(race) if state.enabled && name == "main" && expected == Some(race.from) => {
                    state.race = None;
                    race
                }
                _ => return,
            }
        };
        let swapped = self
            .memory
            .compare_and_swap(name, Some(race.from), race.to)
            .expect("memory store swap");
        assert!(swapped, "race fires only on the head it was armed for");
        self.lock().fired.push(race);
    }
}

impl FaultStore {
    fn faulty_put(&self, namespace: Namespace, key: &Hash, write: impl Fn() -> Result<(), StoreError>) -> Result<(), StoreError> {
        let rate_per_mille = self.lock().rates.put_per_mille;
        self.lock().counts.puts += 1;
        match self.decide(rate_per_mille, "put", true) {
            Fault::Before(error) => Err(error),
            Fault::After(error) => {
                write()?;
                self.record(namespace, key);
                Err(error)
            }
            Fault::Clean => {
                write()?;
                self.record(namespace, key);
                Ok(())
            }
        }
    }
}

impl ObjectStore for FaultStore {
    fn put(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) -> Result<(), StoreError> {
        self.faulty_put(namespace, key, || self.memory.put(namespace, key, bytes))
    }

    fn put_delta(&self, namespace: Namespace, key: &Hash, bytes: &[u8], base: &Hash) -> Result<(), StoreError> {
        self.faulty_put(namespace, key, || self.memory.put_delta(namespace, key, bytes, base))
    }

    fn get(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        let rate_per_mille = self.lock().rates.get_per_mille;
        self.lock().counts.gets += 1;
        match self.decide(rate_per_mille, "get", false) {
            Fault::Before(error) | Fault::After(error) => Err(error),
            Fault::Clean => self.memory.get(namespace, key),
        }
    }
}

impl RefStore for FaultStore {
    fn get_ref(&self, name: &str) -> Result<Option<Hash>, StoreError> {
        let rate_per_mille = self.lock().rates.get_per_mille;
        self.lock().counts.ref_gets += 1;
        match self.decide(rate_per_mille, "get_ref", false) {
            Fault::Before(error) | Fault::After(error) => Err(error),
            Fault::Clean => self.memory.get_ref(name),
        }
    }

    fn compare_and_swap(&self, name: &str, expected: Option<Hash>, new: Hash) -> Result<bool, StoreError> {
        let rate_per_mille = self.lock().rates.cas_per_mille;
        self.lock().counts.swaps += 1;
        self.fire_race(name, expected);
        match self.decide(rate_per_mille, "compare_and_swap", true) {
            Fault::Before(error) => Err(error),
            Fault::After(error) => {
                self.memory.compare_and_swap(name, expected, new)?;
                Err(error)
            }
            Fault::Clean => self.memory.compare_and_swap(name, expected, new),
        }
    }

    fn list_refs(&self, prefix: &str) -> Result<Vec<(String, Hash)>, StoreError> {
        let rate_per_mille = self.lock().rates.get_per_mille;
        self.lock().counts.ref_gets += 1;
        match self.decide(rate_per_mille, "list_refs", false) {
            Fault::Before(error) | Fault::After(error) => Err(error),
            Fault::Clean => self.memory.list_refs(prefix),
        }
    }
}
