mod agent;
mod check;
mod edit;
mod fault;
mod phases;
mod prng;
mod reference;
mod sim;

use nanoversion_core::Canary;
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
    canaries: bool,
    verbose: bool,
}

fn caught_by(canary: Canary) -> Invariant {
    match canary {
        Canary::None => unreachable!("no planted bug"),
        Canary::TreeSkipsDelete | Canary::RebaseDropsTheirs => Invariant::Model,
        Canary::CommitSkipsBlobCheck | Canary::TreeKeepsEmptyDirectory => Invariant::Addressing,
        Canary::LandSkipsCas => Invariant::Forward,
        Canary::BlameOffByOne => Invariant::BlameHistory,
        Canary::SkipListWrongJump | Canary::GenerationIgnoresSecondParent | Canary::LazyTreeSkipsChange => Invariant::Derived,
        Canary::LandReplaysHistory => Invariant::Cost,
        Canary::DiffIgnoresKind => Invariant::Diff,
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

fn replay(seed: u64, steps: u64, canary: Canary) -> String {
    let canary = if canary == Canary::None {
        String::new()
    } else {
        format!(" --canary {}", canary.name())
    };
    format!("cargo run --release -p nanoversion-sim -- --seed {seed} --steps {steps}{canary}")
}

fn run_seed(seed: u64, steps: u64, canary: Canary) -> Result<Stats, Violation> {
    *REPLAY.lock().expect("replay lock") = replay(seed, steps, canary);
    let (first, stats) = Sim::new(seed, steps, canary).run()?;
    let (second, _) = Sim::new(seed, steps, canary).run()?;
    if first != second {
        return Err(Violation {
            invariant: Invariant::Determinism,
            step: steps,
            detail: format!("two runs of the seed ended with digests {first:?} and {second:?}"),
            trace: String::new(),
        });
    }
    Ok(stats)
}

fn run_seeds(options: &Options) -> ExitCode {
    let mut total = Stats::default();
    for seed in options.seeds.0..options.seeds.1 {
        match run_seed(seed, options.steps, options.canary) {
            Ok(stats) => {
                if options.verbose {
                    println!("seed {seed}: {stats:?}");
                }
                total.add(&stats);
            }
            Err(violation) => {
                println!(
                    "violation invariant={:?} seed={seed} step={} canary={}: {}",
                    violation.invariant,
                    violation.step,
                    options.canary.name(),
                    violation.detail
                );
                println!("replay: {}", replay(seed, options.steps, options.canary));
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
    let children: Vec<_> = Canary::PLANTED
        .iter()
        .map(|canary| {
            let child = Command::new(&executable)
                .args(["--canary", canary.name()])
                .args(["--seeds", &format!("0..{CANARY_SEEDS_MAX}"), "--steps", &CANARY_STEPS.to_string()])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn canary run");
            (*canary, child)
        })
        .collect();
    let mut survived = 0;
    for (canary, child) in children {
        let invariant = caught_by(canary);
        let output = child.wait_with_output().expect("canary run output");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let caught = !output.status.success() && stdout.contains(&format!("violation invariant={invariant:?} "));
        let line = stdout.lines().find(|line| line.starts_with("violation")).unwrap_or("no violation");
        if caught {
            println!("canary {} caught by {invariant:?}: {line}", canary.name());
        } else {
            survived += 1;
            println!("canary {} SURVIVED (wanted {invariant:?}): {line}", canary.name());
            print!("{}", String::from_utf8_lossy(&output.stderr));
        }
    }
    println!("canaries: {} caught, {survived} survived", Canary::PLANTED.len() - survived);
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
            eprintln!("usage: nanoversion-sim [--seed N | --seeds A..B] [--steps M] [--canary NAME | --canaries] [--verbose]");
            return ExitCode::FAILURE;
        }
    };
    if options.canaries {
        return run_canaries();
    }
    run_seeds(&options)
}
