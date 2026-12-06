use nanoversion_core::generation::{Collector, Generations, ref_roots};
use nanoversion_core::{Canary, Config, FramedConfig, FramedStore, Repo};
use nanoversion_stores::AnyStore;
use std::time::{Duration, Instant};

pub const FRESHENED_MAX: usize = 1 << 24;
pub const VISITS_MAX: u64 = 1 << 32;

pub fn collect(generations: Generations<AnyStore>, framed: FramedConfig, every: Duration, passes: u64) {
    let quiet = FramedConfig {
        decoded_cache_bytes_max: 0,
        ..framed
    };
    let repo = match FramedStore::open(generations.copying(), quiet) {
        Ok(store) => Repo::new(store, Config::standard()),
        Err(error) => {
            eprintln!("nv-server collect: open: {error:?}");
            return;
        }
    };
    let mut collector = Collector::new(VISITS_MAX);
    let mut pass = |number: u64, mut roots: Vec<_>| -> bool {
        let started = Instant::now();
        match ref_roots(generations.young()) {
            Ok(refs) => roots.extend(refs),
            Err(error) => {
                eprintln!("nv-server collect: list refs: {error:?}");
                return false;
            }
        }
        match collector.pass(&repo, roots) {
            Ok(report) => {
                eprintln!(
                    "nv-server collect: pass {number}: {} roots, {} objects reached and kept in {:.2} s",
                    report.roots,
                    report.visited,
                    started.elapsed().as_secs_f64()
                );
                true
            }
            Err(refusal) => {
                eprintln!("nv-server collect: pass {number}: {refusal:?}");
                false
            }
        }
    };
    for number in 1..=passes {
        let roots = generations.take_freshened();
        if !pass(number, roots) {
            return;
        }
        std::thread::sleep(every);
    }
    let closing = generations.close();
    if !pass(passes + 1, closing) {
        eprintln!("nv-server collect: the final pass failed; the previous store stays in use, restart to retry");
        return;
    }
    generations.drop_old();
    eprintln!("nv-server collect: done; the previous store is no longer read and can be deleted");
}

pub fn generations(young: AnyStore, previous: Option<AnyStore>) -> Result<Generations<AnyStore>, String> {
    match previous {
        None => Ok(Generations::single(young)),
        Some(old) => Generations::open(young, old, FRESHENED_MAX, Canary::None).map_err(|error| format!("open generations: {error:?}")),
    }
}
