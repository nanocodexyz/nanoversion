use crate::Fallible;
use crate::plan::{Event, Plan, Step};
use crate::procs::{git, run};
use std::io::Write;
use std::path::Path;
use std::process::Stdio;
use std::time::Instant;

fn commit(out: &mut dyn Write, reference: &str, mark: u64, from: Option<u64>, step: &Step) -> std::io::Result<()> {
    let seconds = step.time_ms / 1000;
    write!(
        out,
        "commit {reference}\nmark :{mark}\ncommitter bench <bench@example.com> {seconds} +0000\ndata {}\n{}\n",
        step.message.len(),
        step.message
    )?;
    if let Some(from) = from {
        writeln!(out, "from :{from}")?;
    }
    for (path, bytes) in &step.files {
        write!(out, "M 100644 inline {path}\ndata {}\n", bytes.len())?;
        out.write_all(bytes)?;
        out.write_all(b"\n")?;
    }
    out.write_all(b"\n")
}

fn stream(plan: &Plan, out: &mut dyn Write) -> Fallible<()> {
    let mut mark: u64 = 0;
    let mut main: Option<u64> = None;
    let io = |error: std::io::Error| format!("fast-import stream: {error}");
    plan.run(&mut |event| {
        match event {
            Event::Main(step) => {
                mark += 1;
                commit(out, "refs/heads/main", mark, None, &step).map_err(io)?;
                main = Some(mark);
            }
            Event::Change(step) => {
                let base = main.ok_or("change before main")?;
                mark += 1;
                commit(out, "refs/heads/change", mark, Some(base), &step).map_err(io)?;
                write!(out, "reset refs/tags/base\nfrom :{base}\n\n").map_err(io)?;
            }
            Event::Upstream(count) => {
                let at = main.ok_or("upstream before main")?;
                write!(out, "reset refs/tags/up{count}\nfrom :{at}\n\n").map_err(io)?;
            }
        }
        Ok(())
    })
}

pub struct GitRepo {
    pub import_seconds: f64,
    pub repack_seconds: f64,
    pub pack_bytes: u64,
}

pub fn build(plan: &Plan, bare: &Path) -> Fallible<GitRepo> {
    if bare.exists() {
        std::fs::remove_dir_all(bare).map_err(|error| format!("remove {}: {error}", bare.display()))?;
    }
    run(
        git(Path::new(".")).args(["init", "-q", "--bare", "-b", "main"]).arg(bare),
        "git init",
    )?;
    let start = Instant::now();
    let mut child = git(bare)
        .args(["fast-import", "--quiet", "--done"])
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|error| format!("git fast-import: {error}"))?;
    {
        let stdin = child.stdin.take().ok_or("fast-import stdin")?;
        let mut writer = std::io::BufWriter::with_capacity(1 << 20, stdin);
        stream(plan, &mut writer)?;
        writer.write_all(b"done\n").map_err(|error| format!("fast-import done: {error}"))?;
        writer.flush().map_err(|error| format!("fast-import flush: {error}"))?;
    }
    let status = child.wait().map_err(|error| format!("git fast-import: {error}"))?;
    if !status.success() {
        return Err(format!("git fast-import: {status}"));
    }
    let import_seconds = start.elapsed().as_secs_f64();
    let start = Instant::now();
    for (key, value) in [
        ("uploadpack.allowFilter", "true"),
        ("uploadpack.allowAnySHA1InWant", "true"),
        ("receive.denyNonFastForwards", "false"),
        ("repack.writeBitmaps", "true"),
    ] {
        run(git(bare).args(["config", key, value]), "git config")?;
    }
    run(git(bare).args(["repack", "-adq", "--write-bitmap-index"]), "git repack")?;
    let repack_seconds = start.elapsed().as_secs_f64();
    let pack_bytes = crate::procs::directory_bytes(&bare.join("objects/pack"), ".pack");
    eprintln!("git: imported in {import_seconds:.1} s, repacked in {repack_seconds:.1} s, pack {pack_bytes} bytes");
    Ok(GitRepo {
        import_seconds,
        repack_seconds,
        pack_bytes,
    })
}
