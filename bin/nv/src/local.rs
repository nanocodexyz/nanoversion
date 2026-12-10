use crate::args::ParsedArgs;
use crate::error::{NvError, io, state};
use crate::json::JsonValue;
use crate::ops::{author, now_ms, print_diff, render_diff, resolve};
use crate::state::{CACHE_BYTES_MAX_DEFAULT, STATE_DIRECTORY, State, Tracked};
use crate::work::{LocalChange, LocalState, Work};
use nanoversion_core::{Change, Hash, LandOutcome, Namespace, Path, Refusal};
use std::collections::BTreeSet;

fn conflicts(local: &[LocalChange], incoming: &[Change]) -> Vec<Path> {
    let incoming: BTreeSet<&Path> = incoming.iter().map(Change::path).collect();
    local
        .iter()
        .filter(|change| incoming.contains(&change.path))
        .map(|change| change.path.clone())
        .collect()
}

pub fn clone(url: &str, directory: &str, args: &ParsedArgs) -> Result<(), NvError> {
    let root = std::path::PathBuf::from(directory);
    if root.exists() && std::fs::read_dir(&root).map_err(io(directory))?.next().is_some() {
        return Err(state(format!("{directory} exists and is not empty")));
    }
    std::fs::create_dir_all(root.join(STATE_DIRECTORY)).map_err(io(format!("create {directory}")))?;
    let root = root.canonicalize().map_err(io(directory))?;
    let sparse: Vec<String> = args.get("sparse").map_or(Vec::new(), |list| {
        list.split(',')
            .map(|part| part.trim_matches('/').to_string())
            .filter(|part| !part.is_empty())
            .collect()
    });
    let state_cfg = State {
        server: url.trim_end_matches('/').to_string(),
        objects: args.get("objects").unwrap_or(url).trim_end_matches('/').to_string(),
        ref_name: args.get("ref").unwrap_or("main").to_string(),
        base: None,
        pending: Vec::new(),
        sparse,
        cache_bytes_max: args.number("cache-bytes-max", CACHE_BYTES_MAX_DEFAULT)?,
    };
    let mut work = Work::create(root, state_cfg)?;
    work.state.base = work.server.get_ref(&work.state.ref_name)?;
    let files_count = match work.state.base {
        Some(base) => work.clone_head(base)?,
        None => {
            work.save()?;
            0
        }
    };
    if args.json() {
        let out = JsonValue::Object(vec![
            ("server", JsonValue::Str(work.state.server.clone())),
            ("objects", JsonValue::Str(work.state.objects.clone())),
            ("ref", JsonValue::Str(work.state.ref_name.clone())),
            ("base", JsonValue::opt_str(work.state.base.map(|hash| hash.to_hex()))),
            ("files", JsonValue::U64(files_count as u64)),
            ("fetched_objects", JsonValue::U64(work.fetched_objects)),
            ("fetched_bytes", JsonValue::U64(work.fetched_bytes)),
            (
                "sparse",
                JsonValue::Array(work.state.sparse.iter().cloned().map(JsonValue::Str).collect()),
            ),
        ]);
        println!("{}", out.encode());
    } else {
        let base = work.state.base.map_or("empty".to_string(), |base| base.to_hex());
        println!(
            "cloned {} at {base}: {files_count} files, fetched {} objects ({} bytes)",
            work.state.ref_name, work.fetched_objects, work.fetched_bytes
        );
    }
    Ok(())
}

pub fn init(url: &str, directory: &str, args: &ParsedArgs) -> Result<(), NvError> {
    let root = std::path::PathBuf::from(directory);
    if root.join(STATE_DIRECTORY).exists() {
        return Err(state(format!("{directory} is already an nv working copy")));
    }
    std::fs::create_dir_all(root.join(STATE_DIRECTORY)).map_err(io(format!("create {directory}")))?;
    let root = root.canonicalize().map_err(io(directory))?;
    let ref_name = args.get("ref").unwrap_or("main").to_string();
    let server_url = url.trim_end_matches('/').to_string();
    let state_cfg = State {
        server: server_url.clone(),
        objects: args.get("objects").unwrap_or(url).trim_end_matches('/').to_string(),
        ref_name: ref_name.clone(),
        base: None,
        pending: Vec::new(),
        sparse: Vec::new(),
        cache_bytes_max: args.number("cache-bytes-max", CACHE_BYTES_MAX_DEFAULT)?,
    };
    let mut work = Work::create(root.clone(), state_cfg)?;
    work.state.base = work.server.get_ref(&work.state.ref_name)?;
    work.save()?;
    let mut committed: Option<Hash> = None;
    let mut landed: Option<Hash> = None;
    let mut files_count: usize = 0;
    if !args.has("no-push") {
        let local = work.scan()?;
        if !local.is_empty() {
            files_count = local.len();
            let message = args.get("m").unwrap_or("initial commit");
            let id = work.commit_local(&local, author(), message, now_ms())?;
            committed = Some(id);
            let tip = match work.server.land(&ref_name, &id) {
                Ok(LandOutcome::Landed { changeset, .. }) => changeset,
                Err(Refusal::AlreadyPresent { onto }) => onto,
                Err(Refusal::Conflict(conflict)) => {
                    return Err(NvError::LandConflict {
                        ref_name,
                        paths: conflict.paths,
                    });
                }
                Err(refusal) => return Err(refusal.into()),
            };
            landed = Some(tip);
            work.state.pending.clear();
            if id != tip {
                let incoming = work.server.diff(&id, &tip)?;
                work.apply(&incoming)?;
            }
            work.state.base = Some(tip);
            work.save()?;
        }
    }
    if args.json() {
        let out = JsonValue::Object(vec![
            ("directory", JsonValue::Str(root.display().to_string())),
            ("server", JsonValue::Str(server_url)),
            ("ref", JsonValue::Str(ref_name)),
            ("base", JsonValue::opt_str(work.state.base.map(|hash| hash.to_hex()))),
            ("committed", JsonValue::opt_str(committed.map(|hash| hash.to_hex()))),
            ("landed", JsonValue::opt_str(landed.map(|hash| hash.to_hex()))),
            ("files", JsonValue::U64(files_count as u64)),
        ]);
        println!("{}", out.encode());
    } else if let Some(tip) = landed {
        println!("initialized {ref_name} at {tip}: {files_count} files");
    } else {
        let base = work.state.base.map_or("empty".to_string(), |hash| hash.to_hex());
        println!("initialized {ref_name} at {base}");
    }
    Ok(())
}

fn local_state_letter(state_kind: LocalState) -> &'static str {
    match state_kind {
        LocalState::Added => "A",
        LocalState::Modified => "M",
        LocalState::Deleted => "D",
    }
}

pub fn status(args: &ParsedArgs) -> Result<(), NvError> {
    let mut work = Work::open()?;
    let changes = work.scan()?;
    if args.json() {
        let items = changes
            .iter()
            .map(|change| {
                JsonValue::Object(vec![
                    ("status", JsonValue::Str(local_state_letter(change.state).to_string())),
                    ("path", JsonValue::Str(change.path.as_str().to_string())),
                ])
            })
            .collect();
        let pending = work.state.pending.iter().map(|hash| JsonValue::Str(hash.to_hex())).collect();
        let out = JsonValue::Object(vec![
            ("ref", JsonValue::Str(work.state.ref_name.clone())),
            ("base", JsonValue::opt_str(work.state.base.map(|hash| hash.to_hex()))),
            ("head", JsonValue::opt_str(work.state.head().map(|hash| hash.to_hex()))),
            ("pending", JsonValue::Array(pending)),
            ("changes", JsonValue::Array(items)),
        ]);
        println!("{}", out.encode());
        return Ok(());
    }
    for change in changes {
        println!("{} {}", local_state_letter(change.state), change.path.as_str());
    }
    if !work.state.pending.is_empty() {
        println!("{} committed changesets not landed", work.state.pending.len());
    }
    Ok(())
}

pub fn diff_local(args: &ParsedArgs) -> Result<(), NvError> {
    let mut work = Work::open()?;
    let changes = work.scan()?;
    let stat_only = args.has("stat");
    if args.json() {
        let mut items = Vec::with_capacity(changes.len());
        for change in changes {
            let mut fields = vec![
                ("status", JsonValue::Str(local_state_letter(change.state).to_string())),
                ("path", JsonValue::Str(change.path.as_str().to_string())),
            ];
            if !stat_only {
                let old = match work.index.get(&change.path) {
                    Some(tracked) => work.fetch(&[(Namespace::Blob, tracked.blob)], true)?.remove(0),
                    None => Vec::new(),
                };
                let new = match change.current {
                    Some((kind, ..)) => Work::read_content(&work.root.join(change.path.as_str()), kind)?,
                    None => Vec::new(),
                };
                let diff_bytes = render_diff(change.path.as_str(), &old, &new)?;
                fields.push(("diff", JsonValue::Str(String::from_utf8_lossy(&diff_bytes).into_owned())));
            }
            items.push(JsonValue::Object(fields));
        }
        let out = JsonValue::Object(vec![("changes", JsonValue::Array(items))]);
        println!("{}", out.encode());
        return Ok(());
    }
    if stat_only {
        for change in changes {
            println!("{} {}", local_state_letter(change.state), change.path.as_str());
        }
        return Ok(());
    }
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

pub fn commit(message: &str, args: &ParsedArgs) -> Result<(), NvError> {
    let mut work = Work::open()?;
    let local = work.scan()?;
    if local.is_empty() {
        return Err(state("nothing to commit"));
    }
    let parents: Vec<Hash> = work.state.head().into_iter().collect();
    let author_name = author();
    let timestamp = now_ms();
    let changes_count = local.len() as u64;
    let id = work.commit_local(&local, author_name.clone(), message, timestamp)?;
    if args.json() {
        let out = JsonValue::Object(vec![
            ("changeset", JsonValue::Str(id.to_hex())),
            (
                "parents",
                JsonValue::Array(parents.iter().map(|hash| JsonValue::Str(hash.to_hex())).collect()),
            ),
            ("author", JsonValue::Str(author_name)),
            ("message", JsonValue::Str(message.to_string())),
            ("time_ms", JsonValue::U64(timestamp)),
            ("changes", JsonValue::U64(changes_count)),
        ]);
        println!("{}", out.encode());
    } else {
        println!("{id}");
    }
    Ok(())
}

pub fn land(args: &ParsedArgs) -> Result<(), NvError> {
    let mut work = Work::open()?;
    let ref_name = args.get("ref").unwrap_or(&work.state.ref_name).to_string();
    let mut local = work.scan()?;
    let mut committed: Option<Hash> = None;
    if let Some(message) = args.get("m") {
        if !local.is_empty() {
            let id = work.commit_local(&local, author(), message, now_ms())?;
            committed = Some(id);
            if !args.json() {
                println!("committed {id}");
            }
            local = Vec::new();
        } else if work.state.pending.is_empty() {
            return Err(state("nothing to commit or land"));
        }
    }
    let head = work
        .state
        .head()
        .filter(|_| !work.state.pending.is_empty())
        .ok_or_else(|| state("nothing to land: commit first"))?;
    let mut tip = head;
    let mut landed_entries = Vec::new();
    for pending in work.state.pending.clone() {
        match work.server.land(&ref_name, &pending) {
            Ok(LandOutcome::Landed {
                changeset,
                rebased,
                attempts,
                ..
            }) => {
                if !args.json() {
                    println!("landed {changeset} on {ref_name} (rebased {rebased}, attempts {attempts})");
                }
                landed_entries.push(JsonValue::Object(vec![
                    ("changeset", JsonValue::Str(changeset.to_hex())),
                    ("rebased", JsonValue::Bool(rebased)),
                    ("attempts", JsonValue::U64(u64::from(attempts))),
                    ("already_present", JsonValue::Bool(false)),
                ]));
                tip = changeset;
            }
            Err(Refusal::AlreadyPresent { onto }) => {
                if !args.json() {
                    println!("{pending} already present upstream at {onto}");
                }
                landed_entries.push(JsonValue::Object(vec![
                    ("changeset", JsonValue::Str(onto.to_hex())),
                    ("rebased", JsonValue::Bool(false)),
                    ("attempts", JsonValue::U64(0)),
                    ("already_present", JsonValue::Bool(true)),
                ]));
                tip = onto;
            }
            Err(Refusal::Conflict(conflict)) => {
                return Err(NvError::LandConflict {
                    ref_name,
                    paths: conflict.paths,
                });
            }
            Err(refusal) => return Err(refusal.into()),
        }
    }
    work.state.pending.clear();
    work.state.base = Some(head);
    work.save()?;
    let mut written = 0usize;
    let mut removed = 0usize;
    if ref_name == work.state.ref_name {
        let incoming = work.server.diff(&head, &tip)?;
        let conflicted = conflicts(&local, &incoming);
        if !conflicted.is_empty() {
            return Err(NvError::Conflict { paths: conflicted });
        }
        (written, removed) = work.apply(&incoming)?;
        work.state.base = Some(tip);
        work.save()?;
    }
    if args.json() {
        let out = JsonValue::Object(vec![
            ("ref", JsonValue::Str(ref_name)),
            ("committed", JsonValue::opt_str(committed.map(|hash| hash.to_hex()))),
            ("landed", JsonValue::Array(landed_entries)),
            ("tip", JsonValue::Str(tip.to_hex())),
            ("written", JsonValue::U64(written as u64)),
            ("removed", JsonValue::U64(removed as u64)),
            ("fetched_objects", JsonValue::U64(work.fetched_objects)),
        ]);
        println!("{}", out.encode());
    } else if ref_name == work.state.ref_name {
        println!(
            "working copy at {tip}: {written} written, {removed} removed, fetched {} objects",
            work.fetched_objects
        );
    }
    Ok(())
}

pub fn sync(args: &ParsedArgs) -> Result<(), NvError> {
    let mut work = Work::open()?;
    if !work.state.pending.is_empty() {
        return Err(state("committed changesets not landed: run nv land first"));
    }
    let target = work
        .server
        .get_ref(&work.state.ref_name)?
        .ok_or_else(|| state("ref has no changeset"))?;
    if work.state.base == Some(target) {
        if args.json() {
            let out = JsonValue::Object(vec![
                ("ref", JsonValue::Str(work.state.ref_name.clone())),
                ("base", JsonValue::Str(target.to_hex())),
                ("up_to_date", JsonValue::Bool(true)),
                ("written", JsonValue::U64(0)),
                ("removed", JsonValue::U64(0)),
                ("fetched_objects", JsonValue::U64(0)),
            ]);
            println!("{}", out.encode());
        } else {
            println!("up to date at {target}");
        }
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
    if args.json() {
        let out = JsonValue::Object(vec![
            ("ref", JsonValue::Str(work.state.ref_name.clone())),
            ("base", JsonValue::Str(target.to_hex())),
            ("up_to_date", JsonValue::Bool(false)),
            ("written", JsonValue::U64(written as u64)),
            ("removed", JsonValue::U64(removed as u64)),
            ("fetched_objects", JsonValue::U64(work.fetched_objects)),
        ]);
        println!("{}", out.encode());
    } else {
        println!(
            "synced to {target}: {written} written, {removed} removed, fetched {} objects",
            work.fetched_objects
        );
    }
    Ok(())
}

pub fn switch(ref_name: &str, args: &ParsedArgs) -> Result<(), NvError> {
    let mut work = Work::open()?;
    if !work.state.pending.is_empty() {
        return Err(state("committed changesets not landed: land or reset before switching"));
    }
    let local = work.scan()?;
    let previous_ref = work.state.ref_name.clone();
    let created = args.has("create");
    let target = if created {
        let from_hash = match args.get("from") {
            Some(rev) => resolve(&work.server, rev, Some(&work))?,
            None => work.state.base.ok_or_else(|| state("empty working copy: pass --from REV"))?,
        };
        if !work.server.compare_and_swap(ref_name, None, from_hash)? {
            return Err(state(format!("ref {ref_name:?} already exists")));
        }
        from_hash
    } else {
        work.server
            .get_ref(ref_name)?
            .ok_or_else(|| state(format!("no ref {ref_name:?}")))?
    };
    let (written, removed) = match work.state.base {
        Some(old_base) if old_base == target => (0, 0),
        Some(old_base) => {
            let incoming = work.server.diff(&old_base, &target)?;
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
    work.state.ref_name = ref_name.to_string();
    work.state.base = Some(target);
    work.save()?;
    if args.json() {
        let out = JsonValue::Object(vec![
            ("ref", JsonValue::Str(work.state.ref_name.clone())),
            ("previous_ref", JsonValue::Str(previous_ref)),
            ("base", JsonValue::Str(target.to_hex())),
            ("created", JsonValue::Bool(created)),
            ("written", JsonValue::U64(written as u64)),
            ("removed", JsonValue::U64(removed as u64)),
            ("fetched_objects", JsonValue::U64(work.fetched_objects)),
        ]);
        println!("{}", out.encode());
    } else {
        println!(
            "switched to {ref_name} at {target}: {written} written, {removed} removed, fetched {} objects",
            work.fetched_objects
        );
    }
    Ok(())
}

pub fn reset(rev: Option<&str>, args: &ParsedArgs) -> Result<(), NvError> {
    let mut work = Work::open()?;
    let target = match rev {
        Some(rev) => Some(resolve(&work.server, rev, Some(&work))?),
        None => work.state.base,
    };
    let old_head = work.state.head();
    let dropped_pending = work.state.pending.len();
    let hard = args.has("hard");
    let mut written = 0usize;
    let mut removed = 0usize;
    if hard {
        let local = work.scan()?;
        match (old_head, target) {
            (Some(old), Some(tgt)) => {
                let delta = if old == tgt { Vec::new() } else { work.server.diff(&old, &tgt)? };
                let applied_paths: BTreeSet<Path> = delta.iter().map(|change| change.path().clone()).collect();
                let (applied_w, applied_r) = work.apply(&delta)?;
                written += applied_w;
                removed += applied_r;
                let restore_paths: Vec<Path> = local
                    .iter()
                    .filter(|change| change.state != LocalState::Added)
                    .map(|change| change.path.clone())
                    .filter(|path| !applied_paths.contains(path) && work.index.contains_key(path))
                    .collect();
                written += work.restore_tracked(&restore_paths)?;
            }
            (None, Some(tgt)) => {
                let root_tree = work.server.root_tree(&tgt)?;
                let files = work.walk_trees(root_tree)?;
                work.write_files(&files)?;
                written = files.len();
            }
            (_, None) => {
                let paths: Vec<Path> = work.index.keys().cloned().collect();
                removed = paths.len();
                for path in paths {
                    work.remove_file(&path)?;
                }
            }
        }
    } else {
        match (old_head, target) {
            (Some(old), Some(tgt)) if old != tgt => {
                let delta = work.server.diff(&old, &tgt)?;
                for change in delta {
                    if !work.state.in_sparse(change.path().as_str()) {
                        continue;
                    }
                    match change {
                        Change::Delete { path } => {
                            work.index.remove(&path);
                        }
                        Change::Put { path, kind, blob, bytes } => {
                            work.index.insert(
                                path,
                                Tracked {
                                    kind,
                                    blob,
                                    bytes,
                                    mtime_ns: 0,
                                },
                            );
                        }
                    }
                }
            }
            (Some(_), None) => {
                work.index.clear();
            }
            (None, Some(tgt)) => {
                let root_tree = work.server.root_tree(&tgt)?;
                let files = work.walk_trees(root_tree)?;
                for file in files {
                    work.index.insert(
                        file.path,
                        Tracked {
                            kind: file.kind,
                            blob: file.blob,
                            bytes: file.bytes,
                            mtime_ns: 0,
                        },
                    );
                }
            }
            _ => {}
        }
    }
    work.state.pending.clear();
    work.state.base = target;
    work.save()?;
    if args.json() {
        let out = JsonValue::Object(vec![
            ("base", JsonValue::opt_str(target.map(|hash| hash.to_hex()))),
            ("hard", JsonValue::Bool(hard)),
            ("dropped_pending", JsonValue::U64(dropped_pending as u64)),
            ("written", JsonValue::U64(written as u64)),
            ("removed", JsonValue::U64(removed as u64)),
        ]);
        println!("{}", out.encode());
    } else {
        let base_str = target.map_or("empty".to_string(), |hash| hash.to_hex());
        if hard {
            println!("reset --hard to {base_str}: dropped {dropped_pending} pending commits, {written} written, {removed} removed");
        } else {
            println!("reset to {base_str}: dropped {dropped_pending} pending commits");
        }
    }
    Ok(())
}
