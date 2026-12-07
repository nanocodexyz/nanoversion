mod error;
mod remote;
mod state;
mod work;

use error::{NvError, io, state};
use nanoversion_core::{Change, Changeset, Hash, Kind, LandOutcome, Namespace, Path};
use nanoversion_protocol::{Edit, RemoteRepo, WriteRequest};
use state::{CACHE_BYTES_MAX_DEFAULT, STATE_DIRECTORY, State, Tracked, kind_parse};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{Read, Write};
use work::{LocalState, Work};

const USAGE: &str = "usage:
  nv clone URL DIR [--sparse dir1,dir2] [--ref main] [--objects TIER_URL]
  nv status | nv diff | nv commit -m MSG | nv land [--ref REF] | nv sync
  nv log PATH [--limit N] | nv blame PATH | nv cat REV PATH
  NV_TOKEN, or a 'URL TOKEN' line in ~/.config/nv/tokens (NV_TOKENS_FILE), authorizes requests
  nv write [--server URL] [--ref main] [--no-land] -m MSG < edits
    edits: 'put PATH LENGTH [file|exec|link]' newline, LENGTH bytes, newline; or 'delete PATH'";

const LOG_LIMIT_DEFAULT: u64 = 50;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(error) = run(&args) {
        eprintln!("nv: {error}");
        std::process::exit(match error {
            NvError::Usage(_) => 2,
            _ => 1,
        });
    }
}

fn run(args: &[String]) -> Result<(), NvError> {
    match args.first().map(String::as_str) {
        Some("--help" | "-h" | "help") => {
            println!("{USAGE}");
            return Ok(());
        }
        Some("--version" | "-V") => {
            println!("nv {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        _ => {}
    }
    let (positional, flags) = parse(args.get(1..).unwrap_or_default())?;
    let positional: Vec<&str> = positional.iter().map(String::as_str).collect();
    match (args.first().map(String::as_str), positional.as_slice()) {
        (Some("clone"), [url, directory]) => clone(url, directory, &flags),
        (Some("status"), []) => status(),
        (Some("diff"), []) => diff(),
        (Some("commit"), []) => commit(flag(&flags, "m")?),
        (Some("land"), []) => land(flags.get("ref").map(String::as_str)),
        (Some("sync"), []) => sync(),
        (Some("log"), [path]) => log(path, number(&flags, "limit", LOG_LIMIT_DEFAULT)?),
        (Some("blame"), [path]) => blame(path),
        (Some("cat"), [revision, path]) => cat(revision, path),
        (Some("write"), []) => write(&flags),
        _ => Err(NvError::Usage(USAGE.to_string())),
    }
}

fn parse(args: &[String]) -> Result<(Vec<String>, BTreeMap<String, String>), NvError> {
    let mut positional = Vec::new();
    let mut flags = BTreeMap::new();
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        if arg == "--no-land" {
            flags.insert("no-land".to_string(), String::new());
        } else if let Some(name) = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-').filter(|name| *name == "m")) {
            let value = rest.next().ok_or_else(|| NvError::Usage(format!("--{name} needs a value")))?;
            flags.insert(name.to_string(), value.clone());
        } else {
            positional.push(arg.clone());
        }
    }
    Ok((positional, flags))
}

fn flag<'a>(flags: &'a BTreeMap<String, String>, name: &str) -> Result<&'a str, NvError> {
    flags
        .get(name)
        .map(String::as_str)
        .ok_or_else(|| NvError::Usage(format!("-{name} is required\n{USAGE}")))
}

fn number(flags: &BTreeMap<String, String>, name: &str, default: u64) -> Result<u64, NvError> {
    match flags.get(name) {
        Some(text) => text
            .parse()
            .map_err(|_| NvError::Usage(format!("--{name} {text:?} is not a number"))),
        None => Ok(default),
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

fn author() -> String {
    ["NV_AUTHOR", "USER"]
        .iter()
        .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
        .unwrap_or_else(|| "nv".to_string())
}

fn clone(url: &str, directory: &str, flags: &BTreeMap<String, String>) -> Result<(), NvError> {
    let root = std::path::PathBuf::from(directory);
    if root.exists() && std::fs::read_dir(&root).map_err(io(directory))?.next().is_some() {
        return Err(state(format!("{directory} exists and is not empty")));
    }
    std::fs::create_dir_all(root.join(STATE_DIRECTORY)).map_err(io(format!("create {directory}")))?;
    let root = root.canonicalize().map_err(io(directory))?;
    let sparse: Vec<String> = flags.get("sparse").map_or(Vec::new(), |list| {
        list.split(',')
            .map(|part| part.trim_matches('/').to_string())
            .filter(|part| !part.is_empty())
            .collect()
    });
    let state = State {
        server: url.trim_end_matches('/').to_string(),
        objects: flags.get("objects").map_or(url, String::as_str).trim_end_matches('/').to_string(),
        ref_name: flags.get("ref").cloned().unwrap_or_else(|| "main".to_string()),
        base: None,
        pending: Vec::new(),
        sparse,
        cache_bytes_max: number(flags, "cache-bytes-max", CACHE_BYTES_MAX_DEFAULT)?,
    };
    let mut work = Work::create(root, state)?;
    work.state.base = work.server.get_ref(&work.state.ref_name)?;
    let files_count = match work.state.base {
        Some(base) => work.clone_head(base)?,
        None => {
            work.save()?;
            0
        }
    };
    let base = work.state.base.map_or("empty".to_string(), |base| base.to_hex());
    println!(
        "cloned {} at {base}: {files_count} files, fetched {} objects ({} bytes)",
        work.state.ref_name, work.fetched_objects, work.fetched_bytes
    );
    Ok(())
}

fn status() -> Result<(), NvError> {
    let mut work = Work::open()?;
    for change in work.scan()? {
        let letter = match change.state {
            LocalState::Added => 'A',
            LocalState::Modified => 'M',
            LocalState::Deleted => 'D',
        };
        println!("{letter} {}", change.path.as_str());
    }
    if !work.state.pending.is_empty() {
        println!("{} committed changesets not landed", work.state.pending.len());
    }
    Ok(())
}

fn lines(bytes: &[u8]) -> Vec<&[u8]> {
    if bytes.is_empty() {
        return Vec::new();
    }
    bytes.strip_suffix(b"\n").unwrap_or(bytes).split(|byte| *byte == b'\n').collect()
}

fn print_diff(out: &mut impl Write, path: &str, old: &[u8], new: &[u8]) -> std::io::Result<()> {
    writeln!(out, "--- a/{path}\n+++ b/{path}")?;
    let (old, new) = (lines(old), lines(new));
    let prefix = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let suffix = old[prefix..]
        .iter()
        .rev()
        .zip(new[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let removed = &old[prefix..old.len() - suffix];
    let added = &new[prefix..new.len() - suffix];
    writeln!(out, "@@ -{},{} +{},{} @@", prefix + 1, removed.len(), prefix + 1, added.len())?;
    for line in removed {
        out.write_all(b"-")?;
        out.write_all(line)?;
        out.write_all(b"\n")?;
    }
    for line in added {
        out.write_all(b"+")?;
        out.write_all(line)?;
        out.write_all(b"\n")?;
    }
    Ok(())
}

fn diff() -> Result<(), NvError> {
    let mut work = Work::open()?;
    let changes = work.scan()?;
    let mut out = std::io::stdout().lock();
    for change in changes {
        let old = match work.index.get(&change.path) {
            Some(tracked) => work.fetch(&[(Namespace::Blob, tracked.blob)], true)?.remove(0),
            None => Vec::new(),
        };
        let new = match change.current {
            Some((kind, ..)) => Work::read_content(&work.root.join(change.path.as_str()), kind)?,
            None => Vec::new(),
        };
        print_diff(&mut out, change.path.as_str(), &old, &new).map_err(io("write diff"))?;
    }
    Ok(())
}

fn commit(message: &str) -> Result<(), NvError> {
    let mut work = Work::open()?;
    let local = work.scan()?;
    if local.is_empty() {
        return Err(state("nothing to commit"));
    }
    let mut changes = Vec::with_capacity(local.len());
    let mut tracked = Vec::new();
    for change in &local {
        let Some((kind, _, _, mtime_ns)) = change.current else {
            changes.push(Change::Delete { path: change.path.clone() });
            continue;
        };
        let content = Work::read_content(&work.root.join(change.path.as_str()), kind)?;
        let blob = work.server.put_blob(&content)?;
        let bytes = content.len() as u64;
        changes.push(Change::Put {
            path: change.path.clone(),
            kind,
            blob,
            bytes,
        });
        tracked.push((
            change.path.clone(),
            Tracked {
                kind,
                blob,
                bytes,
                mtime_ns,
            },
        ));
    }
    let changeset = Changeset {
        parents: work.state.head().into_iter().collect(),
        author: author(),
        message: message.to_string(),
        time_ms: now_ms(),
        changes,
    };
    let id = work.server.commit(&changeset)?;
    for change in local.iter().filter(|change| change.current.is_none()) {
        work.index.remove(&change.path);
    }
    work.index.extend(tracked);
    work.state.pending.push(id);
    work.save()?;
    println!("{id}");
    Ok(())
}

fn conflicts(local: &[work::LocalChange], incoming: &[Change]) -> Vec<Path> {
    let incoming: BTreeSet<&Path> = incoming.iter().map(Change::path).collect();
    local
        .iter()
        .filter(|change| incoming.contains(&change.path))
        .map(|change| change.path.clone())
        .collect()
}

fn land(ref_name: Option<&str>) -> Result<(), NvError> {
    let mut work = Work::open()?;
    let ref_name = ref_name.unwrap_or(&work.state.ref_name).to_string();
    let head = work
        .state
        .head()
        .filter(|_| !work.state.pending.is_empty())
        .ok_or_else(|| state("nothing to land: commit first"))?;
    let local = work.scan()?;
    let mut tip = head;
    for pending in work.state.pending.clone() {
        match work.server.land(&ref_name, &pending) {
            Ok(LandOutcome::Landed {
                changeset,
                rebased,
                attempts,
                ..
            }) => {
                println!("landed {changeset} on {ref_name} (rebased {rebased}, attempts {attempts})");
                tip = changeset;
            }
            Err(nanoversion_core::Refusal::AlreadyPresent { onto }) => {
                println!("{pending} already present upstream at {onto}");
                tip = onto;
            }
            Err(refusal) => return Err(refusal.into()),
        }
    }
    work.state.pending.clear();
    work.state.base = Some(head);
    work.save()?;
    if ref_name != work.state.ref_name {
        return Ok(());
    }
    let incoming = work.server.diff(&head, &tip)?;
    let conflicted = conflicts(&local, &incoming);
    if !conflicted.is_empty() {
        return Err(NvError::Conflict { paths: conflicted });
    }
    let (written, removed) = work.apply(&incoming)?;
    work.state.base = Some(tip);
    work.save()?;
    println!(
        "working copy at {tip}: {written} written, {removed} removed, fetched {} objects",
        work.fetched_objects
    );
    Ok(())
}

fn sync() -> Result<(), NvError> {
    let mut work = Work::open()?;
    if !work.state.pending.is_empty() {
        return Err(state("committed changesets not landed: run nv land first"));
    }
    let target = work
        .server
        .get_ref(&work.state.ref_name)?
        .ok_or_else(|| state("ref has no changeset"))?;
    if work.state.base == Some(target) {
        println!("up to date at {target}");
        return Ok(());
    }
    let local = work.scan()?;
    let (written, removed) = match work.state.base {
        Some(base) => {
            let incoming = work.server.diff(&base, &target)?;
            let conflicted = conflicts(&local, &incoming);
            if !conflicted.is_empty() {
                return Err(NvError::Conflict { paths: conflicted });
            }
            work.apply(&incoming)?
        }
        None => {
            let root_tree = work.server.root_tree(&target)?;
            let files = work.walk_trees(root_tree)?;
            let paths: Vec<Change> = files.iter().map(|file| Change::Delete { path: file.path.clone() }).collect();
            let conflicted = conflicts(&local, &paths);
            if !conflicted.is_empty() {
                return Err(NvError::Conflict { paths: conflicted });
            }
            work.write_files(&files)?;
            (files.len(), 0)
        }
    };
    work.state.base = Some(target);
    work.save()?;
    println!(
        "synced to {target}: {written} written, {removed} removed, fetched {} objects",
        work.fetched_objects
    );
    Ok(())
}

fn log(argument: &str, limit: u64) -> Result<(), NvError> {
    let mut work = Work::open()?;
    let path = work.relative(argument)?;
    let head = work.state.head().ok_or_else(|| state("empty working copy"))?;
    let ids = work.server.history(&head, &path, limit)?;
    let wants: Vec<(Namespace, Hash)> = ids.iter().map(|id| (Namespace::Changeset, *id)).collect();
    let limits = work.objects.limits().changeset();
    for (id, bytes) in ids.iter().zip(work.fetch(&wants, true)?) {
        let changeset = Changeset::decode(&bytes, &limits).map_err(|error| state(format!("changeset {id}: {error:?}")))?;
        let summary = changeset.message.lines().next().unwrap_or("");
        println!("{}  {}  {}  {summary}", &id.to_hex()[..12], changeset.time_ms, changeset.author);
    }
    Ok(())
}

fn blame(argument: &str) -> Result<(), NvError> {
    let work = Work::open()?;
    let path = work.relative(argument)?;
    let head = work.state.head().ok_or_else(|| state("empty working copy"))?;
    let content = work
        .server
        .read_file(&head, &path)?
        .ok_or_else(|| state(format!("{} not in {head}", path.as_str())))?;
    let ranges = work.server.blame(&head, &path)?;
    let mut out = std::io::stdout().lock();
    for (number, line) in lines(&content).iter().enumerate() {
        let number = number as u64;
        let owner = ranges
            .iter()
            .find(|(start, count, _)| *start <= number && number < start + count)
            .map_or("?".repeat(12), |(_, _, id)| id.to_hex()[..12].to_string());
        write!(out, "{owner} {:>5} ", number + 1).map_err(io("write blame"))?;
        out.write_all(line).map_err(io("write blame"))?;
        out.write_all(b"\n").map_err(io("write blame"))?;
    }
    Ok(())
}

fn resolve(server: &RemoteRepo, revision: &str, work: Option<&Work>) -> Result<Hash, NvError> {
    if let Ok(hash) = Hash::from_hex(revision) {
        return Ok(hash);
    }
    if revision == "." {
        return work.and_then(|work| work.state.head()).ok_or_else(|| state("no working copy head"));
    }
    server
        .get_ref(revision)?
        .ok_or_else(|| state(format!("no ref or changeset {revision:?}")))
}

fn cat(revision: &str, argument: &str) -> Result<(), NvError> {
    let work = Work::open()?;
    let path = work.relative(argument)?;
    let id = resolve(&work.server, revision, Some(&work))?;
    let content = work
        .server
        .read_file(&id, &path)?
        .ok_or_else(|| state(format!("{} not in {id}", path.as_str())))?;
    std::io::stdout().lock().write_all(&content).map_err(io("write file"))
}

fn read_edits(input: &[u8], blob_bytes_max: u64) -> Result<Vec<Edit>, NvError> {
    let mut edits = Vec::new();
    let mut rest = input;
    while !rest.is_empty() {
        let end = rest.iter().position(|byte| *byte == b'\n').unwrap_or(rest.len());
        let line = std::str::from_utf8(&rest[..end]).map_err(|_| NvError::Usage("edit line is not utf-8".to_string()))?;
        rest = rest.get(end + 1..).unwrap_or_default();
        let words: Vec<&str> = line.split(' ').collect();
        let path = |text: &str| Path::new(text).map_err(|error| NvError::Usage(format!("path {text:?}: {error:?}")));
        match words.as_slice() {
            [] | [""] => continue,
            ["delete", name] => edits.push(Edit {
                path: path(name)?,
                content: None,
            }),
            ["put", name, length, kind @ ..] => {
                let length: u64 = length.parse().map_err(|_| NvError::Usage(format!("bad length {length:?}")))?;
                if length > blob_bytes_max {
                    return Err(NvError::Full {
                        bound: "blob_bytes_max",
                        value: blob_bytes_max,
                    });
                }
                let kind = match kind {
                    [] => Kind::File,
                    [name] => kind_parse(name).ok_or_else(|| NvError::Usage(format!("bad kind {name:?}")))?,
                    _ => return Err(NvError::Usage(format!("bad edit line {line:?}"))),
                };
                let bytes = rest
                    .get(..length as usize)
                    .ok_or_else(|| NvError::Usage("edit content truncated".to_string()))?;
                rest = &rest[length as usize..];
                rest = rest.strip_prefix(b"\n").unwrap_or(rest);
                edits.push(Edit {
                    path: path(name)?,
                    content: Some((kind, bytes.to_vec())),
                });
            }
            _ => return Err(NvError::Usage(format!("bad edit line {line:?}"))),
        }
    }
    Ok(edits)
}

fn write(flags: &BTreeMap<String, String>) -> Result<(), NvError> {
    let work = if flags.contains_key("server") { None } else { Some(Work::open()?) };
    let server_url = flags
        .get("server")
        .cloned()
        .or_else(|| work.as_ref().map(|work| work.state.server.clone()));
    let server = remote::connect(&server_url.expect("server from flag or working copy"))?;
    let ref_name = flags
        .get("ref")
        .cloned()
        .or_else(|| work.as_ref().map(|work| work.state.ref_name.clone()));
    let ref_name = ref_name.unwrap_or_else(|| "main".to_string());
    let parent = match flags.get("parent") {
        Some(revision) => Some(resolve(&server, revision, work.as_ref())?),
        None => server.get_ref(&ref_name)?,
    };
    let mut input = Vec::new();
    std::io::stdin().read_to_end(&mut input).map_err(io("read stdin"))?;
    let request = WriteRequest {
        parent,
        author: author(),
        message: flag(flags, "m")?.to_string(),
        time_ms: now_ms(),
        edits: read_edits(&input, server.limits().blob_bytes_max)?,
        land: (!flags.contains_key("no-land")).then_some(ref_name),
    };
    let response = server.write(&request)?;
    println!("committed {}", response.changeset);
    if let Some(LandOutcome::Landed {
        changeset,
        rebased,
        attempts,
        ..
    }) = response.landed
    {
        println!("landed {changeset} (rebased {rebased}, attempts {attempts})");
    }
    Ok(())
}
