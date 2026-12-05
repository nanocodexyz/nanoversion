use crate::Fallible;
use crate::api::{Api, Built};
use crate::measure;
use crate::procs::{git, run};
use std::path::Path;
use std::time::Instant;

pub const SCION_REBASE_MS: f64 = 2_700.0;

pub struct Timing {
    pub median_ms: f64,
}

fn timed(runs: u64, mut once: impl FnMut() -> Fallible<()>) -> Fallible<Timing> {
    assert!(runs > 0);
    let mut samples = Vec::with_capacity(runs as usize);
    for _ in 0..runs {
        let start = Instant::now();
        once()?;
        samples.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    let samples = measure::sorted(samples);
    Ok(Timing {
        median_ms: measure::percentile(&samples, 0.5),
    })
}

pub fn nanoversion(api: &dyn Api, built: &Built, runs: u64) -> Fallible<Vec<(u64, Timing)>> {
    let change = built.change.ok_or("no change committed")?;
    let mut out = Vec::new();
    for (count, head) in &built.marks {
        let timing = timed(runs, || api.rebase(&change, head).map(|_| ()))?;
        out.push((*count, timing));
    }
    Ok(out)
}

pub struct GitTiming {
    pub rebase: Timing,
    pub merge_tree: Timing,
}

pub fn git_clone(bare: &Path, clone: &Path) -> Fallible<f64> {
    if clone.exists() {
        std::fs::remove_dir_all(clone).map_err(|error| format!("remove {}: {error}", clone.display()))?;
    }
    let start = Instant::now();
    run(
        git(Path::new(".")).args(["clone", "-q", "--no-local"]).arg(bare).arg(clone),
        "git clone for rebase",
    )?;
    Ok(start.elapsed().as_secs_f64())
}

pub fn git_rebase(clone: &Path, marks: &[u64], runs: u64) -> Fallible<Vec<(u64, GitTiming)>> {
    let mut out = Vec::new();
    for count in marks {
        let upstream = format!("up{count}");
        let mut samples = Vec::new();
        for _ in 0..runs {
            run(
                git(clone).args(["checkout", "-q", "-f", "-B", "work", "origin/change"]),
                "git checkout change",
            )?;
            let start = Instant::now();
            run(git(clone).args(["rebase", "-q", &upstream]), "git rebase")?;
            samples.push(start.elapsed().as_secs_f64() * 1000.0);
        }
        let samples = measure::sorted(samples);
        let rebase = Timing {
            median_ms: measure::percentile(&samples, 0.5),
        };
        let merge_tree = timed(runs, || {
            let output = run(
                git(clone).args(["merge-tree", "--write-tree", "--merge-base=base", &upstream, "origin/change"]),
                "git merge-tree",
            )?;
            let tree = String::from_utf8_lossy(&output.stdout)
                .lines()
                .next()
                .unwrap_or_default()
                .to_string();
            run(
                git(clone).args(["commit-tree", &tree, "-p", &upstream, "-m", "change"]),
                "git commit-tree",
            )?;
            Ok(())
        })?;
        out.push((*count, GitTiming { rebase, merge_tree }));
    }
    Ok(out)
}
