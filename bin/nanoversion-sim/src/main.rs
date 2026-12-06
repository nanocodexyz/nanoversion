mod agent;
mod auth;
mod batch;
mod check;
mod collect;
mod edge;
mod edit;
mod fault;
mod frames;
mod http;
mod mirror;
mod peers;
mod phases;
mod prng;
mod reference;
mod sim;
mod stores;

use nanoversion_core::Canary;
use nanoversion_http::HttpCanary;
use nanoversion_stores::StoreCanary;
use sim::{Invariant, Sim, Stats, Violation};
use std::process::{Command, ExitCode, Stdio};
use std::sync::Mutex;

pub const STEPS_DEFAULT: u64 = 1000;
pub const CANARY_SEEDS_MAX: u64 = 64;
pub const CANARY_STEPS: u64 = 1000;

static REPLAY: Mutex<String> = Mutex::new(String::new());

struct Options {
    seeds: (u64, u64),
    steps: u64,
    canary: Canary,
    store_canary: StoreCanary,
    http_canary: HttpCanary,
    canaries: bool,
    verbose: bool,
}

fn caught_by(canary: Canary) -> Invariant {
    match canary {
        Canary::None => unreachable!("no planted bug"),
        Canary::TreeSkipsDelete
        | Canary::RebaseDropsTheirs
        | Canary::CombinerDropsCandidate
        | Canary::CombinerSkipsRebase
        | Canary::CombinerMisreportsPrevious => Invariant::Model,
        Canary::CommitSkipsBlobCheck | Canary::TreeKeepsEmptyDirectory => Invariant::Addressing,
        Canary::LandSkipsCas => Invariant::Forward,
        Canary::BlameOffByOne => Invariant::BlameHistory,
        Canary::SkipListWrongJump | Canary::GenerationIgnoresSecondParent | Canary::LazyTreeSkipsChange => Invariant::Derived,
        Canary::LandReplaysHistory | Canary::CombinerReplaysStack => Invariant::Cost,
        Canary::DiffIgnoresKind => Invariant::Diff,
        Canary::LzDistanceOffByOne | Canary::FrameSkipsBytesMax | Canary::SegmentSkipsChecksum | Canary::DeltaDepthUnbounded => {
            Invariant::Frame
        }
        Canary::StepAnswersOnMiss | Canary::PackSkipsBlob => Invariant::Edge,
        Canary::EdgeStackSkipsOverlap => Invariant::Model,
        Canary::TokenSkipsMac | Canary::TokenIgnoresExpiry | Canary::TokenIgnoresScope => Invariant::Auth,
        Canary::MirrorFollowsFirstParentOnly => Invariant::Mirror,
        Canary::GenerationSkipsFreshen => Invariant::Collect,
        Canary::WriteBehindSkipsDrain => Invariant::Behind,
        Canary::ForwardMisroutes => Invariant::Peers,
    }
}

fn store_caught_by(canary: StoreCanary) -> Invariant {
    match canary {
        StoreCanary::None => unreachable!("no planted bug"),
        StoreCanary::LogSkipsPeerRefresh | StoreCanary::ShardsRouteGetsBySecondByte => Invariant::StoreObjects,
        StoreCanary::LogSealDropsLastEntry => Invariant::StoreRecovery,
        StoreCanary::LogCasIgnoresExpected => Invariant::StoreRefs,
    }
}

fn http_caught_by(canary: HttpCanary) -> Invariant {
    match canary {
        HttpCanary::None => unreachable!("no planted bug"),
        HttpCanary::ChunkedSkipsBodyMax | HttpCanary::DeadlineIgnored | HttpCanary::PipelineDropsBuffered => Invariant::Http,
    }
}

fn parse_number(text: &str) -> Result<u64, String> {
    text.parse::<u64>().map_err(|_| format!("not a number: {text}"))
}

fn parse(arguments: &[String]) -> Result<Options, String> {
    let mut options = Options {
        seeds: (0, 1),
        steps: STEPS_DEFAULT,
        canary: Canary::None,
        store_canary: StoreCanary::None,
        http_canary: HttpCanary::None,
        canaries: false,
        verbose: false,
    };
    let mut index = 0;
    while index < arguments.len() {
        let value = arguments.get(index + 1).cloned().unwrap_or_default();
        match arguments[index].as_str() {
            "--seed" => {
                let seed = parse_number(&value)?;
                options.seeds = (seed, seed + 1);
                index += 1;
            }
            "--seeds" => {
                let (low, high) = value.split_once("..").ok_or("--seeds takes A..B")?;
                options.seeds = (parse_number(low)?, parse_number(high)?);
                index += 1;
            }
            "--steps" => {
                options.steps = parse_number(&value)?;
                index += 1;
            }
            "--canary" => {
                options.canary = Canary::from_name(&value).ok_or_else(|| format!("unknown canary {value}"))?;
                index += 1;
            }
            "--store-canary" => {
                options.store_canary = StoreCanary::from_name(&value).ok_or_else(|| format!("unknown store canary {value}"))?;
                index += 1;
            }
            "--http-canary" => {
                options.http_canary = HttpCanary::from_name(&value).ok_or_else(|| format!("unknown http canary {value}"))?;
                index += 1;
            }
            "--canaries" => options.canaries = true,
            "--verbose" => options.verbose = true,
            other => return Err(format!("unknown argument {other}")),
        }
        index += 1;
    }
    if options.seeds.0 >= options.seeds.1 {
        return Err("--seeds A..B needs A < B".to_string());
    }
    Ok(options)
}

fn replay(seed: u64, steps: u64, canary: Canary, store_canary: StoreCanary, http_canary: HttpCanary) -> String {
    let canary = if canary == Canary::None {
        String::new()
    } else {
        format!(" --canary {}", canary.name())
    };
    let store_canary = if store_canary == StoreCanary::None {
        String::new()
    } else {
        format!(" --store-canary {}", store_canary.name())
    };
    let http_canary = if http_canary == HttpCanary::None {
        String::new()
    } else {
        format!(" --http-canary {}", http_canary.name())
    };
    format!("cargo run --release -p nanoversion-sim -- --seed {seed} --steps {steps}{canary}{store_canary}{http_canary}")
}

fn twice<T: PartialEq + std::fmt::Debug>(steps: u64, run: &dyn Fn() -> Result<T, Violation>) -> Result<T, Violation> {
    let first = run()?;
    let second = run()?;
    if first != second {
        return Err(Violation {
            invariant: Invariant::Determinism,
            step: steps,
            detail: format!("two runs of the seed ended with digests {first:?} and {second:?}"),
            trace: String::new(),
        });
    }
    Ok(first)
}

fn run_seed(seed: u64, steps: u64, canary: Canary, store_canary: StoreCanary, http_canary: HttpCanary) -> Result<Stats, Violation> {
    *REPLAY.lock().expect("replay lock") = replay(seed, steps, canary, store_canary, http_canary);
    twice(steps, &|| stores::run(seed, steps, store_canary))?;
    twice(steps, &|| collect::run(seed, steps, canary))?;
    if store_canary != StoreCanary::None {
        return Ok(Stats::default());
    }
    twice(steps, &|| http::run(seed, steps, http_canary))?;
    if http_canary != HttpCanary::None {
        return Ok(Stats::default());
    }
    twice(steps, &|| auth::run(seed, steps, canary))?;
    twice(steps, &|| peers::run(seed, steps, canary))?;
    let stats = std::cell::RefCell::new(Stats::default());
    twice(steps, &|| {
        let (digest, run_stats) = Sim::new(seed, steps, canary).run()?;
        *stats.borrow_mut() = run_stats;
        Ok(digest)
    })?;
    Ok(stats.into_inner())
}

fn run_seeds(options: &Options) -> ExitCode {
    let mut total = Stats::default();
    for seed in options.seeds.0..options.seeds.1 {
        match run_seed(seed, options.steps, options.canary, options.store_canary, options.http_canary) {
            Ok(stats) => {
                if options.verbose {
                    println!("seed {seed}: {stats:?}");
                }
                total.add(&stats);
            }
            Err(violation) => {
                println!(
                    "violation invariant={:?} seed={seed} step={} canary={} store-canary={}: {}",
                    violation.invariant,
                    violation.step,
                    options.canary.name(),
                    options.store_canary.name(),
                    violation.detail
                );
                println!(
                    "replay: {}",
                    replay(seed, options.steps, options.canary, options.store_canary, options.http_canary)
                );
                if options.verbose {
                    println!("{}", violation.trace);
                }
                return ExitCode::FAILURE;
            }
        }
    }
    println!(
        "seeds {}..{} steps {}: ok {total:?}",
        options.seeds.0, options.seeds.1, options.steps
    );
    ExitCode::SUCCESS
}

fn run_canaries() -> ExitCode {
    let executable = std::env::current_exe().expect("current executable");
    let planted: Vec<(&str, &str, Invariant)> = Canary::PLANTED
        .iter()
        .map(|canary| ("--canary", canary.name(), caught_by(*canary)))
        .chain(
            StoreCanary::PLANTED
                .iter()
                .map(|canary| ("--store-canary", canary.name(), store_caught_by(*canary))),
        )
        .chain(
            HttpCanary::PLANTED
                .iter()
                .map(|canary| ("--http-canary", canary.name(), http_caught_by(*canary))),
        )
        .collect();
    let children: Vec<_> = planted
        .iter()
        .map(|(flag, name, _)| {
            Command::new(&executable)
                .args([*flag, *name])
                .args(["--seeds", &format!("0..{CANARY_SEEDS_MAX}"), "--steps", &CANARY_STEPS.to_string()])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn canary run")
        })
        .collect();
    let mut survived = 0;
    for ((_, name, invariant), child) in planted.iter().zip(children) {
        let output = child.wait_with_output().expect("canary run output");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let caught = !output.status.success() && stdout.contains(&format!("violation invariant={invariant:?} "));
        let line = stdout.lines().find(|line| line.starts_with("violation")).unwrap_or("no violation");
        if caught {
            println!("canary {name} caught by {invariant:?}: {line}");
        } else {
            survived += 1;
            println!("canary {name} SURVIVED (wanted {invariant:?}): {line}");
            print!("{}", String::from_utf8_lossy(&output.stderr));
        }
    }
    println!("canaries: {} caught, {survived} survived", planted.len() - survived);
    if survived == 0 { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}

fn main() -> ExitCode {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        println!("violation invariant=Panic: {info}");
        if let Ok(replay) = REPLAY.lock() {
            println!("replay: {replay}");
        }
        default_hook(info);
    }));
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let options = match parse(&arguments) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("nanoversion-sim: {error}");
            eprintln!(
                "usage: nanoversion-sim [--seed N | --seeds A..B] [--steps M] [--canary NAME | --store-canary NAME | --canaries] [--verbose]"
            );
            return ExitCode::FAILURE;
        }
    };
    if options.canaries {
        return run_canaries();
    }
    run_seeds(&options)
}
