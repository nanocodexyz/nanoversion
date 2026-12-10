use crate::args::ParsedArgs;
use crate::error::{NvError, io, state};
use crate::json::JsonValue;
use crate::ops::{author, now_ms, print_diff, render_diff, resolve};
use crate::state::{CACHE_BYTES_MAX_DEFAULT, STATE_DIRECTORY, State, Tracked};
use crate::work::{LocalChange, LocalState, Work};
use nanoversion_core::lines::{is_text, lines as split_lines, matches as line_matches, tokens as line_tokens};
use nanoversion_core::{Change, Hash, Kind, LandOutcome, Namespace, Path, Refusal};
use std::collections::{BTreeMap, BTreeSet};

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

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResolveMode {
    Markers,
    Ours,
    Theirs,
}

impl ResolveMode {
    fn label(self) -> &'static str {
        match self {
            ResolveMode::Markers => "markers",
            ResolveMode::Ours => "ours",
            ResolveMode::Theirs => "theirs",
        }
    }
}

struct ResolvedPath {
    path: Path,
    action: &'static str,
    conflicts: u64,
}

fn base_map(base: &[u32], side: &[u32]) -> Vec<Option<usize>> {
    let mut map = vec![None; base.len()];
    for (b, s) in line_matches(base, side) {
        map[b] = Some(s);
    }
    map
}

fn merge3_with_markers(base: &[u8], ours: &[u8], theirs: &[u8]) -> (Vec<u8>, u64) {
    let base_lines = split_lines(base);
    let ours_lines = split_lines(ours);
    let theirs_lines = split_lines(theirs);
    let ids = line_tokens(&[&base_lines, &ours_lines, &theirs_lines]);
    let to_ours = base_map(&ids[0], &ids[1]);
    let to_theirs = base_map(&ids[0], &ids[2]);
    let mut out = Vec::with_capacity(ours.len() + theirs.len());
    let mut conflict_hunks = 0u64;
    let (mut i, mut j, mut k) = (0usize, 0usize, 0usize);
    loop {
        if i < ids[0].len() && to_ours[i] == Some(j) && to_theirs[i] == Some(k) {
            out.extend_from_slice(base_lines[i]);
            i += 1;
            j += 1;
            k += 1;
            continue;
        }
        let stable = (i..ids[0].len()).find_map(|index| match (to_ours[index], to_theirs[index]) {
            (Some(o), Some(t)) if o >= j && t >= k => Some((index, o, t)),
            _ => None,
        });
        let (next_i, next_j, next_k) = stable.unwrap_or((ids[0].len(), ids[1].len(), ids[2].len()));
        let chunk_base = &ids[0][i..next_i];
        let chunk_ours = &ids[1][j..next_j];
        let chunk_theirs = &ids[2][k..next_k];
        if chunk_ours == chunk_base {
            for line in &theirs_lines[k..next_k] {
                out.extend_from_slice(line);
            }
        } else if chunk_theirs == chunk_base || chunk_ours == chunk_theirs {
            for line in &ours_lines[j..next_j] {
                out.extend_from_slice(line);
            }
        } else {
            conflict_hunks += 1;
            out.extend_from_slice(b"<<<<<<< ours\n");
            for line in &ours_lines[j..next_j] {
                out.extend_from_slice(line);
            }
            if !out.ends_with(b"\n") {
                out.push(b'\n');
            }
            out.extend_from_slice(b"=======\n");
            for line in &theirs_lines[k..next_k] {
                out.extend_from_slice(line);
            }
            if !out.ends_with(b"\n") {
                out.push(b'\n');
            }
            out.extend_from_slice(b">>>>>>> theirs\n");
        }
        if stable.is_none() {
            return (out, conflict_hunks);
        }
        (i, j, k) = (next_i, next_j, next_k);
    }
}

fn read_disk_file(root: &std::path::Path, path: &Path) -> Result<Option<(Kind, Vec<u8>)>, NvError> {
    let full = root.join(path.as_str());
    let metadata = match std::fs::symlink_metadata(&full) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io(full.display().to_string())(error)),
    };
    if metadata.file_type().is_symlink() {
        let target = std::fs::read_link(&full).map_err(io(full.display().to_string()))?;
        return Ok(Some((Kind::Symlink, target.to_string_lossy().into_owned().into_bytes())));
    }
    let bytes = std::fs::read(&full).map_err(io(full.display().to_string()))?;
    #[cfg(unix)]
    let executable = {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    };
    #[cfg(not(unix))]
    let executable = false;
    let kind = if executable { Kind::Executable } else { Kind::File };
    Ok(Some((kind, bytes)))
}

fn changes_from_tree(work: &mut Work, target: Hash) -> Result<Vec<Change>, NvError> {
    let root_tree = work.server.root_tree(&target)?;
    let files = work.walk_trees(root_tree)?;
    Ok(files
        .into_iter()
        .map(|file| Change::Put {
            path: file.path,
            kind: file.kind,
            blob: file.blob,
            bytes: file.bytes,
        })
        .collect())
}

pub fn resolve_conflicts(paths: &[&str], args: &ParsedArgs) -> Result<(), NvError> {
    let ours = args.has("ours");
    let theirs = args.has("theirs");
    if ours && theirs {
        return Err(NvError::Usage("--ours and --theirs cannot be used together".to_string()));
    }
    let mode = if ours {
        ResolveMode::Ours
    } else if theirs {
        ResolveMode::Theirs
    } else {
        ResolveMode::Markers
    };
    let mut filter: BTreeSet<Path> = BTreeSet::new();
    for raw in paths {
        let cleaned = raw.trim_start_matches("./").trim_start_matches('/');
        let parsed = Path::new(cleaned).map_err(|error| NvError::Usage(format!("invalid path '{raw}': {error:?}")))?;
        filter.insert(parsed);
    }
    let mut work = Work::open()?;
    let ref_name = work.state.ref_name.clone();
    let upstream = work
        .server
        .get_ref(&ref_name)?
        .ok_or_else(|| state(format!("ref {ref_name} does not exist on server")))?;
    let previous_base = work.state.base;
    let old_head = work.state.head();
    let dropped_pending = work.state.pending.len();
    let mut resolved: Vec<ResolvedPath> = Vec::new();
    let mut synced_written = 0usize;
    let mut synced_removed = 0usize;
    if previous_base == Some(upstream) && work.state.pending.is_empty() {
        for path in &filter {
            match mode {
                ResolveMode::Ours | ResolveMode::Markers => {
                    resolved.push(ResolvedPath {
                        path: path.clone(),
                        action: "ours",
                        conflicts: 0,
                    });
                }
                ResolveMode::Theirs => {
                    if work.index.contains_key(path) {
                        work.restore_tracked(std::slice::from_ref(path))?;
                    } else {
                        work.remove_file(path)?;
                    }
                    resolved.push(ResolvedPath {
                        path: path.clone(),
                        action: "theirs",
                        conflicts: 0,
                    });
                }
            }
        }
        if !filter.is_empty() {
            work.save()?;
        }
        return print_resolve_result(&ref_name, previous_base, upstream, mode, 0, &resolved, 0, 0, args.json());
    }
    let dirty = work.scan()?;
    let mut ours_touched: BTreeSet<Path> = dirty.iter().map(|change| change.path.clone()).collect();
    if !work.state.pending.is_empty()
        && let Some(head) = old_head
    {
        let committed = match previous_base {
            Some(base) if base == head => Vec::new(),
            Some(base) => work.server.diff(&base, &head)?,
            None => changes_from_tree(&mut work, head)?,
        };
        for change in committed {
            if work.state.in_sparse(change.path().as_str()) {
                ours_touched.insert(change.path().clone());
            }
        }
    }
    let incoming: Vec<Change> = match previous_base {
        Some(base) if base == upstream => Vec::new(),
        Some(base) => work
            .server
            .diff(&base, &upstream)?
            .into_iter()
            .filter(|change| work.state.in_sparse(change.path().as_str()))
            .collect(),
        None => changes_from_tree(&mut work, upstream)?,
    };
    let head_to_upstream: Vec<Change> = match old_head {
        Some(head) if head == upstream => Vec::new(),
        head if head == previous_base => incoming.clone(),
        Some(head) => work
            .server
            .diff(&head, &upstream)?
            .into_iter()
            .filter(|change| work.state.in_sparse(change.path().as_str()))
            .collect(),
        None => incoming.clone(),
    };
    let mut non_conflicting: Vec<Change> = Vec::new();
    let mut conflicting: Vec<Change> = Vec::new();
    for change in incoming {
        if ours_touched.contains(change.path()) {
            conflicting.push(change);
        } else {
            non_conflicting.push(change);
        }
    }
    let non_conflicting_paths: BTreeSet<Path> = non_conflicting.iter().map(|change| change.path().clone()).collect();
    if !non_conflicting.is_empty() {
        let (written, removed) = work.apply(&non_conflicting)?;
        synced_written = written;
        synced_removed = removed;
    }
    for change in &head_to_upstream {
        if non_conflicting_paths.contains(change.path()) {
            continue;
        }
        match change {
            Change::Delete { path } => {
                work.index.remove(path);
            }
            Change::Put { path, kind, blob, bytes } => {
                work.index.insert(
                    path.clone(),
                    Tracked {
                        kind: *kind,
                        blob: *blob,
                        bytes: *bytes,
                        mtime_ns: 0,
                    },
                );
            }
        }
    }
    let selected: Vec<&Change> = conflicting
        .iter()
        .filter(|change| filter.is_empty() || filter.contains(change.path()))
        .collect();
    let mut theirs_blobs: BTreeMap<Hash, Vec<u8>> = BTreeMap::new();
    if mode != ResolveMode::Ours && !selected.is_empty() {
        let mut unique: BTreeSet<Hash> = BTreeSet::new();
        for change in &selected {
            if let Change::Put { blob, .. } = change {
                unique.insert(*blob);
            }
        }
        if !unique.is_empty() {
            let wants: Vec<(Namespace, Hash)> = unique.iter().map(|hash| (Namespace::Blob, *hash)).collect();
            let fetched = work.fetch(&wants, false)?;
            for ((_, hash), bytes) in wants.into_iter().zip(fetched) {
                theirs_blobs.insert(hash, bytes);
            }
        }
    }
    for change in selected {
        let path = change.path().clone();
        match mode {
            ResolveMode::Ours => {
                resolved.push(ResolvedPath {
                    path,
                    action: "ours",
                    conflicts: 0,
                });
            }
            ResolveMode::Theirs => {
                match change {
                    Change::Put { kind, blob, bytes, .. } => {
                        let content = theirs_blobs.get(blob).ok_or(Refusal::Missing { what: "blob", key: *blob })?;
                        let mtime_ns = work.write_file(&path, *kind, content)?;
                        work.index.insert(
                            path.clone(),
                            Tracked {
                                kind: *kind,
                                blob: *blob,
                                bytes: *bytes,
                                mtime_ns,
                            },
                        );
                    }
                    Change::Delete { .. } => {
                        work.remove_file(&path)?;
                        work.index.remove(&path);
                    }
                }
                resolved.push(ResolvedPath {
                    path,
                    action: "theirs",
                    conflicts: 0,
                });
            }
            ResolveMode::Markers => {
                let base_bytes = match previous_base {
                    Some(base) => work.server.read_file(&base, &path)?.unwrap_or_default(),
                    None => Vec::new(),
                };
                let ours_disk = read_disk_file(&work.root, &path)?;
                let theirs_info: Option<(Kind, &[u8])> = match change {
                    Change::Put { kind, blob, .. } => {
                        let content = theirs_blobs.get(blob).ok_or(Refusal::Missing { what: "blob", key: *blob })?;
                        Some((*kind, content.as_slice()))
                    }
                    Change::Delete { .. } => None,
                };
                let ours_bytes = ours_disk.as_ref().map_or(&[][..], |(_, bytes)| bytes.as_slice());
                let theirs_bytes = theirs_info.map_or(&[][..], |(_, bytes)| bytes);
                let kind = ours_disk
                    .as_ref()
                    .map(|(kind, _)| *kind)
                    .or_else(|| theirs_info.map(|(kind, _)| kind))
                    .unwrap_or(Kind::File);
                if kind != Kind::Symlink && is_text(&base_bytes) && is_text(ours_bytes) && is_text(theirs_bytes) {
                    let (merged, conflict_hunks) = merge3_with_markers(&base_bytes, ours_bytes, theirs_bytes);
                    work.write_file(&path, kind, &merged)?;
                    resolved.push(ResolvedPath {
                        path,
                        action: if conflict_hunks > 0 { "markers" } else { "merged" },
                        conflicts: conflict_hunks,
                    });
                } else {
                    resolved.push(ResolvedPath {
                        path,
                        action: "ours",
                        conflicts: 1,
                    });
                }
            }
        }
    }
    work.state.pending.clear();
    work.state.base = Some(upstream);
    work.save()?;
    print_resolve_result(
        &ref_name,
        previous_base,
        upstream,
        mode,
        dropped_pending,
        &resolved,
        synced_written,
        synced_removed,
        args.json(),
    )
}

#[allow(clippy::too_many_arguments)]
fn print_resolve_result(
    ref_name: &str,
    previous_base: Option<Hash>,
    upstream: Hash,
    mode: ResolveMode,
    dropped_pending: usize,
    resolved: &[ResolvedPath],
    synced_written: usize,
    synced_removed: usize,
    json: bool,
) -> Result<(), NvError> {
    if json {
        let items = resolved
            .iter()
            .map(|entry| {
                JsonValue::Object(vec![
                    ("path", JsonValue::Str(entry.path.as_str().to_string())),
                    ("action", JsonValue::Str(entry.action.to_string())),
                    ("conflicts", JsonValue::U64(entry.conflicts)),
                ])
            })
            .collect();
        let out = JsonValue::Object(vec![
            ("ref", JsonValue::Str(ref_name.to_string())),
            ("previous_base", JsonValue::opt_str(previous_base.map(|hash| hash.to_hex()))),
            ("base", JsonValue::Str(upstream.to_hex())),
            ("mode", JsonValue::Str(mode.label().to_string())),
            ("dropped_pending", JsonValue::U64(dropped_pending as u64)),
            ("resolved", JsonValue::Array(items)),
            ("synced_written", JsonValue::U64(synced_written as u64)),
            ("synced_removed", JsonValue::U64(synced_removed as u64)),
        ]);
        println!("{}", out.encode());
        return Ok(());
    }
    let mut marker_conflicts = 0u64;
    for entry in resolved {
        if entry.action == "markers" {
            marker_conflicts += entry.conflicts;
            println!("markers {} ({} conflict)", entry.path.as_str(), entry.conflicts);
        } else {
            println!("{:<7} {}", entry.action, entry.path.as_str());
        }
    }
    println!(
        "resolved {} path(s) on {ref_name} at {upstream} (mode {}, synced {} written, {} removed)",
        resolved.len(),
        mode.label(),
        synced_written,
        synced_removed
    );
    if marker_conflicts > 0 {
        println!("edit conflict markers and run `nv land -m ...`");
    }
    Ok(())
}
