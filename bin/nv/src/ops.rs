use crate::args::ParsedArgs;
use crate::error::{NvError, io, io_at, state};
use crate::json::JsonValue;
use crate::remote;
use crate::state::{kind_name, kind_parse};
use crate::work::{Work, decode_tree};
use nanoversion_core::{Change, Changeset, EntryKind, Hash, Kind, LandOutcome, Namespace, Path, Refusal};
use nanoversion_protocol::{Edit, MergeRequest, RemoteRepo, WriteRequest};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};
use std::io::{Read, Write};

pub const LOG_LIMIT_DEFAULT: u64 = 50;
pub const GREP_MATCHES_MAX_DEFAULT: u64 = 10_000;
const GREP_BLOB_BATCH_MAX: usize = 64;

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_millis() as u64)
}

pub fn author() -> String {
    ["NV_AUTHOR", "USER"]
        .iter()
        .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
        .unwrap_or_else(|| "nv".to_string())
}

pub fn lines(bytes: &[u8]) -> Vec<&[u8]> {
    if bytes.is_empty() {
        return Vec::new();
    }
    bytes.strip_suffix(b"\n").unwrap_or(bytes).split(|byte| *byte == b'\n').collect()
}

pub fn print_diff(out: &mut impl Write, path: &str, old: &[u8], new: &[u8]) -> std::io::Result<()> {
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

pub fn render_diff(path: &str, old: &[u8], new: &[u8]) -> Result<Vec<u8>, NvError> {
    let mut buf = Vec::new();
    print_diff(&mut buf, path, old, new).map_err(io("format diff"))?;
    Ok(buf)
}

pub struct ServerContext {
    pub server_url: String,
    pub server: RemoteRepo,
    pub work: Option<Work>,
}

impl ServerContext {
    pub fn open(args: &ParsedArgs) -> Result<ServerContext, NvError> {
        if let Some(url) = args.get("server") {
            let server_url = url.trim_end_matches('/').to_string();
            let server = remote::connect(&server_url)?;
            return Ok(ServerContext {
                server_url,
                server,
                work: None,
            });
        }
        if let Some(url) = remote::server_from_env() {
            let server_url = url.trim_end_matches('/').to_string();
            let server = remote::connect(&server_url)?;
            return Ok(ServerContext {
                server_url,
                server,
                work: None,
            });
        }
        if let Some(work) = Work::try_open()? {
            let server_url = work.state.server.clone();
            let server = remote::connect(&server_url)?;
            return Ok(ServerContext {
                server_url,
                server,
                work: Some(work),
            });
        }
        Err(state("no --server, NV_SERVER, or .nv working copy found"))
    }

    pub fn resolve_path(&self, argument: &str) -> Result<Path, NvError> {
        match &self.work {
            Some(work) => work.relative(argument),
            None => clean_repo_path(argument),
        }
    }

    pub fn default_rev(&self) -> Result<Hash, NvError> {
        if let Some(work) = &self.work {
            return work.state.head().ok_or_else(|| state("empty working copy"));
        }
        self.server.get_ref("main")?.ok_or_else(|| state("no ref \"main\""))
    }
}

fn clean_repo_path(argument: &str) -> Result<Path, NvError> {
    let parts: Vec<&str> = argument.split('/').filter(|part| !part.is_empty() && *part != ".").collect();
    let joined = parts.join("/");
    Path::new(&joined).map_err(|error| state(format!("path {argument:?}: {error:?}")))
}

pub fn resolve(server: &RemoteRepo, revision: &str, work: Option<&Work>) -> Result<Hash, NvError> {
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

fn land_outcome_json(ref_name: &str, outcome: &LandOutcome) -> JsonValue {
    match outcome {
        LandOutcome::Landed {
            changeset,
            previous,
            rebased,
            attempts,
        } => JsonValue::Object(vec![
            ("ref", JsonValue::Str(ref_name.to_string())),
            ("changeset", JsonValue::Str(changeset.to_hex())),
            ("previous", JsonValue::opt_str(previous.map(|hash| hash.to_hex()))),
            ("rebased", JsonValue::Bool(*rebased)),
            ("attempts", JsonValue::U64(u64::from(*attempts))),
        ]),
    }
}

fn fetch_change_blobs(server: &RemoteRepo, changes: &[Change]) -> Result<BTreeMap<Hash, Vec<u8>>, NvError> {
    let unique: BTreeSet<Hash> = changes
        .iter()
        .filter_map(|change| match change {
            Change::Put { blob, .. } => Some(*blob),
            Change::Delete { .. } => None,
        })
        .collect();
    if unique.is_empty() {
        return Ok(BTreeMap::new());
    }
    let wants: Vec<(Namespace, Hash)> = unique.iter().map(|hash| (Namespace::Blob, *hash)).collect();
    let fetched = server.objects(&wants)?;
    let mut blobs = BTreeMap::new();
    for (hash, maybe_bytes) in unique.into_iter().zip(fetched) {
        let bytes = maybe_bytes.ok_or(Refusal::Missing { what: "blob", key: hash })?;
        blobs.insert(hash, bytes);
    }
    Ok(blobs)
}

fn change_json(change: &Change, diff_text: Option<String>) -> JsonValue {
    let mut fields = match change {
        Change::Put { path, kind, blob, bytes } => vec![
            ("op", JsonValue::Str("put".to_string())),
            ("path", JsonValue::Str(path.as_str().to_string())),
            ("kind", JsonValue::Str(kind_name(*kind).to_string())),
            ("blob", JsonValue::Str(blob.to_hex())),
            ("bytes", JsonValue::U64(*bytes)),
        ],
        Change::Delete { path } => vec![
            ("op", JsonValue::Str("delete".to_string())),
            ("path", JsonValue::Str(path.as_str().to_string())),
        ],
    };
    if let Some(diff) = diff_text {
        fields.push(("diff", JsonValue::Str(diff)));
    }
    JsonValue::Object(fields)
}

fn format_change_stat(change: &Change) -> String {
    match change {
        Change::Put { path, kind, bytes, .. } => format!("put     {} ({}, {bytes} bytes)", path.as_str(), kind_name(*kind)),
        Change::Delete { path } => format!("delete  {}", path.as_str()),
    }
}

fn emit_changes_diff(
    server: &RemoteRepo,
    from: Option<Hash>,
    changes: &[Change],
    stat_only: bool,
    as_json: bool,
) -> Result<Vec<JsonValue>, NvError> {
    if stat_only {
        if as_json {
            return Ok(changes.iter().map(|change| change_json(change, None)).collect());
        }
        for change in changes {
            println!("{}", format_change_stat(change));
        }
        return Ok(Vec::new());
    }
    let new_blobs = fetch_change_blobs(server, changes)?;
    if as_json {
        let mut items = Vec::with_capacity(changes.len());
        for change in changes {
            let old = match from {
                Some(from_id) => server.read_file(&from_id, change.path())?.unwrap_or_default(),
                None => Vec::new(),
            };
            let new = match change {
                Change::Put { blob, .. } => new_blobs[blob].as_slice(),
                Change::Delete { .. } => &[],
            };
            let diff_bytes = render_diff(change.path().as_str(), &old, new)?;
            let diff_text = String::from_utf8_lossy(&diff_bytes).into_owned();
            items.push(change_json(change, Some(diff_text)));
        }
        return Ok(items);
    }
    let mut out = std::io::stdout().lock();
    for change in changes {
        let old = match from {
            Some(from_id) => server.read_file(&from_id, change.path())?.unwrap_or_default(),
            None => Vec::new(),
        };
        let new = match change {
            Change::Put { blob, .. } => new_blobs[blob].as_slice(),
            Change::Delete { .. } => &[],
        };
        print_diff(&mut out, change.path().as_str(), &old, new).map_err(io("write diff"))?;
    }
    Ok(Vec::new())
}

pub fn diff_remote(from_rev: Option<&str>, to_rev: &str, args: &ParsedArgs) -> Result<(), NvError> {
    let ctx = ServerContext::open(args)?;
    let to_hash = resolve(&ctx.server, to_rev, ctx.work.as_ref())?;
    let (from_hash, changes) = match from_rev {
        Some(from_arg) => {
            let from_hash = resolve(&ctx.server, from_arg, ctx.work.as_ref())?;
            let changes = ctx.server.diff(&from_hash, &to_hash)?;
            (Some(from_hash), changes)
        }
        None => {
            let cs = ctx.server.changeset(&to_hash)?;
            match cs.first_parent() {
                Some(parent) => {
                    let changes = ctx.server.diff(&parent, &to_hash)?;
                    (Some(parent), changes)
                }
                None => (None, cs.changes),
            }
        }
    };
    let stat_only = args.has("stat");
    let items = emit_changes_diff(&ctx.server, from_hash, &changes, stat_only, args.json())?;
    if args.json() {
        let out = JsonValue::Object(vec![
            ("from", JsonValue::opt_str(from_hash.map(|hash| hash.to_hex()))),
            ("to", JsonValue::Str(to_hash.to_hex())),
            ("changes", JsonValue::Array(items)),
        ]);
        println!("{}", out.encode());
    }
    Ok(())
}

#[derive(Eq, PartialEq)]
struct LogNode {
    time_ms: u64,
    id: Hash,
    changeset: Changeset,
}

impl Ord for LogNode {
    fn cmp(&self, other: &Self) -> Ordering {
        self.time_ms.cmp(&other.time_ms).then_with(|| self.id.cmp(&other.id))
    }
}

impl PartialOrd for LogNode {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn walk_repo_history(server: &RemoteRepo, start: Hash, limit: u64) -> Result<Vec<(Hash, Changeset)>, NvError> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let mut visited: BTreeSet<Hash> = BTreeSet::new();
    let mut heap: BinaryHeap<LogNode> = BinaryHeap::new();
    let first = server.changeset(&start)?;
    visited.insert(start);
    heap.push(LogNode {
        time_ms: first.time_ms,
        id: start,
        changeset: first,
    });
    let mut entries = Vec::new();
    while let Some(node) = heap.pop() {
        let parents = node.changeset.parents.clone();
        entries.push((node.id, node.changeset));
        if entries.len() as u64 >= limit {
            break;
        }
        let unvisited: Vec<Hash> = parents.into_iter().filter(|parent| visited.insert(*parent)).collect();
        if unvisited.len() == 1 {
            let parent = unvisited[0];
            let cs = server.changeset(&parent)?;
            heap.push(LogNode {
                time_ms: cs.time_ms,
                id: parent,
                changeset: cs,
            });
        } else if unvisited.len() > 1 {
            let wants: Vec<(Namespace, Hash)> = unvisited.iter().map(|id| (Namespace::Changeset, *id)).collect();
            let fetched = server.objects(&wants)?;
            let limits = server.limits().changeset();
            for (id, maybe_bytes) in unvisited.into_iter().zip(fetched) {
                let bytes = maybe_bytes.ok_or(Refusal::Missing {
                    what: "changeset",
                    key: id,
                })?;
                let cs = Changeset::decode(&bytes, &limits).map_err(|error| state(format!("changeset {id}: {error:?}")))?;
                heap.push(LogNode {
                    time_ms: cs.time_ms,
                    id,
                    changeset: cs,
                });
            }
        }
    }
    Ok(entries)
}

pub fn log(path_arg: Option<&str>, args: &ParsedArgs) -> Result<(), NvError> {
    let mut ctx = ServerContext::open(args)?;
    let limit = args.number("limit", LOG_LIMIT_DEFAULT)?;
    let rev = match args.get("rev") {
        Some(rev_arg) => resolve(&ctx.server, rev_arg, ctx.work.as_ref())?,
        None => ctx.default_rev()?,
    };
    let entries: Vec<(Hash, Changeset)> = match path_arg {
        Some(arg) => {
            let path = ctx.resolve_path(arg)?;
            let ids = ctx.server.history(&rev, &path, limit)?;
            let wants: Vec<(Namespace, Hash)> = ids.iter().map(|id| (Namespace::Changeset, *id)).collect();
            let raw_list = match &mut ctx.work {
                Some(work) => work.fetch(&wants, true)?,
                None => {
                    let fetched = ctx.server.objects(&wants)?;
                    let mut out = Vec::with_capacity(fetched.len());
                    for (id, maybe_bytes) in ids.iter().zip(fetched) {
                        out.push(maybe_bytes.ok_or(Refusal::Missing {
                            what: "changeset",
                            key: *id,
                        })?);
                    }
                    out
                }
            };
            let limits = ctx.server.limits().changeset();
            let mut decoded = Vec::with_capacity(ids.len());
            for (id, bytes) in ids.into_iter().zip(raw_list) {
                let cs = Changeset::decode(&bytes, &limits).map_err(|error| state(format!("changeset {id}: {error:?}")))?;
                decoded.push((id, cs));
            }
            decoded
        }
        None => walk_repo_history(&ctx.server, rev, limit)?,
    };
    if args.json() {
        let items = entries
            .iter()
            .map(|(id, cs)| {
                JsonValue::Object(vec![
                    ("changeset", JsonValue::Str(id.to_hex())),
                    (
                        "parents",
                        JsonValue::Array(cs.parents.iter().map(|p| JsonValue::Str(p.to_hex())).collect()),
                    ),
                    ("author", JsonValue::Str(cs.author.clone())),
                    ("time_ms", JsonValue::U64(cs.time_ms)),
                    ("message", JsonValue::Str(cs.message.clone())),
                    ("changes_count", JsonValue::U64(cs.changes.len() as u64)),
                ])
            })
            .collect();
        println!("{}", JsonValue::Array(items).encode());
        return Ok(());
    }
    for (id, cs) in entries {
        let summary = cs.message.lines().next().unwrap_or("");
        println!("{}  {}  {}  {summary}", &id.to_hex()[..12], cs.time_ms, cs.author);
    }
    Ok(())
}

pub fn blame(argument: &str, args: &ParsedArgs) -> Result<(), NvError> {
    let ctx = ServerContext::open(args)?;
    let path = ctx.resolve_path(argument)?;
    let rev = match args.get("rev") {
        Some(rev_arg) => resolve(&ctx.server, rev_arg, ctx.work.as_ref())?,
        None => ctx.default_rev()?,
    };
    let content = ctx
        .server
        .read_file(&rev, &path)?
        .ok_or_else(|| state(format!("{} not in {rev}", path.as_str())))?;
    let ranges = ctx.server.blame(&rev, &path)?;
    let content_lines = lines(&content);
    if args.json() {
        let mut items = Vec::with_capacity(content_lines.len());
        for (number, line) in content_lines.iter().enumerate() {
            let number = number as u64;
            let owner = ranges
                .iter()
                .find(|(start, count, _)| *start <= number && number < start + count)
                .map(|(_, _, id)| id.to_hex());
            items.push(JsonValue::Object(vec![
                ("line", JsonValue::U64(number + 1)),
                ("changeset", JsonValue::opt_str(owner)),
                ("text", JsonValue::Str(String::from_utf8_lossy(line).into_owned())),
            ]));
        }
        let out = JsonValue::Object(vec![
            ("rev", JsonValue::Str(rev.to_hex())),
            ("path", JsonValue::Str(path.as_str().to_string())),
            ("lines", JsonValue::Array(items)),
        ]);
        println!("{}", out.encode());
        return Ok(());
    }
    let mut out = std::io::stdout().lock();
    for (number, line) in content_lines.iter().enumerate() {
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

pub fn cat(revision: &str, argument: &str, args: &ParsedArgs) -> Result<(), NvError> {
    let ctx = ServerContext::open(args)?;
    let path = ctx.resolve_path(argument)?;
    let id = resolve(&ctx.server, revision, ctx.work.as_ref())?;
    let content = ctx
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

fn read_flag_edits(args: &ParsedArgs, blob_bytes_max: u64) -> Result<Vec<Edit>, NvError> {
    let mut by_path: BTreeMap<Path, Edit> = BTreeMap::new();
    let mut used_stdin = false;
    let mut insert_edit = |path: Path, content: Option<(Kind, Vec<u8>)>| -> Result<(), NvError> {
        if let Some((_, bytes)) = &content
            && bytes.len() as u64 > blob_bytes_max
        {
            return Err(NvError::Full {
                bound: "blob_bytes_max",
                value: blob_bytes_max,
            });
        }
        if by_path.contains_key(&path) {
            return Err(NvError::Usage(format!("duplicate edit path {:?}", path.as_str())));
        }
        by_path.insert(path.clone(), Edit { path, content });
        Ok(())
    };
    for (flag_name, kind) in [("put", Kind::File), ("exec", Kind::Executable)] {
        for spec in args.list(flag_name) {
            let (raw_path, source) = spec
                .split_once('=')
                .ok_or_else(|| NvError::Usage(format!("--{flag_name} expects PATH=LOCAL, got {spec:?}")))?;
            let path = Path::new(raw_path).map_err(|error| NvError::Usage(format!("path {raw_path:?}: {error:?}")))?;
            let bytes = if source == "@-" {
                if used_stdin {
                    return Err(NvError::Usage("stdin (@-) can only be used once".to_string()));
                }
                used_stdin = true;
                let mut buf = Vec::new();
                std::io::stdin().read_to_end(&mut buf).map_err(io("read stdin"))?;
                buf
            } else {
                let local_path = std::path::Path::new(source);
                std::fs::read(local_path).map_err(io_at("read", local_path))?
            };
            insert_edit(path, Some((kind, bytes)))?;
        }
    }
    for spec in args.list("link") {
        let (raw_path, target) = spec
            .split_once('=')
            .ok_or_else(|| NvError::Usage(format!("--link expects PATH=TARGET, got {spec:?}")))?;
        let path = Path::new(raw_path).map_err(|error| NvError::Usage(format!("path {raw_path:?}: {error:?}")))?;
        insert_edit(path, Some((Kind::Symlink, target.as_bytes().to_vec())))?;
    }
    for raw_path in args.list("delete") {
        let path = Path::new(raw_path).map_err(|error| NvError::Usage(format!("path {raw_path:?}: {error:?}")))?;
        insert_edit(path, None)?;
    }
    Ok(by_path.into_values().collect())
}

pub fn write(args: &ParsedArgs, usage: &str) -> Result<(), NvError> {
    let ctx = ServerContext::open(args)?;
    let ref_name = args
        .get("ref")
        .map(str::to_string)
        .or_else(|| ctx.work.as_ref().map(|work| work.state.ref_name.clone()))
        .unwrap_or_else(|| "main".to_string());
    let parent = match args.get("parent") {
        Some(revision) => Some(resolve(&ctx.server, revision, ctx.work.as_ref())?),
        None => ctx.server.get_ref(&ref_name)?,
    };
    let has_flag_edits =
        !args.list("put").is_empty() || !args.list("exec").is_empty() || !args.list("link").is_empty() || !args.list("delete").is_empty();
    let edits = if has_flag_edits {
        read_flag_edits(args, ctx.server.limits().blob_bytes_max)?
    } else {
        let mut input = Vec::new();
        std::io::stdin().read_to_end(&mut input).map_err(io("read stdin"))?;
        read_edits(&input, ctx.server.limits().blob_bytes_max)?
    };
    let land_target = (!args.has("no-land")).then_some(ref_name.clone());
    let request = WriteRequest {
        parent,
        author: author(),
        message: args.require("m", usage)?.to_string(),
        time_ms: now_ms(),
        edits,
        land: land_target,
    };
    let response = ctx.server.write(&request)?;
    if args.json() {
        let landed_json = match &response.landed {
            Some(outcome) => land_outcome_json(&ref_name, outcome),
            None => JsonValue::Null,
        };
        let out = JsonValue::Object(vec![
            ("changeset", JsonValue::Str(response.changeset.to_hex())),
            ("landed", landed_json),
        ]);
        println!("{}", out.encode());
        return Ok(());
    }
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

struct LsItem {
    path: String,
    name: String,
    kind: &'static str,
    hash: Hash,
    bytes: u64,
    is_dir: bool,
}

fn entry_kind_label(kind: EntryKind) -> &'static str {
    match kind {
        EntryKind::Directory => "dir",
        EntryKind::File(kind) => kind_name(kind),
    }
}

fn fetch_objects_batched(server: &RemoteRepo, wants: &[(Namespace, Hash)]) -> Result<Vec<Option<Vec<u8>>>, NvError> {
    let chunk_size = server.limits().objects_wants_max.max(1) as usize;
    let mut out = Vec::with_capacity(wants.len());
    for chunk in wants.chunks(chunk_size) {
        out.extend(server.objects(chunk)?);
    }
    assert_eq!(out.len(), wants.len());
    Ok(out)
}

fn walk_tree_recursive(server: &RemoteRepo, root_hash: Hash, base_prefix: &str, entries_max: u64) -> Result<Vec<LsItem>, NvError> {
    let mut items = Vec::new();
    let mut level: Vec<(String, Hash)> = vec![(base_prefix.to_string(), root_hash)];
    while !level.is_empty() {
        let wants: Vec<(Namespace, Hash)> = level.iter().map(|(_, hash)| (Namespace::Tree, *hash)).collect();
        let fetched = fetch_objects_batched(server, &wants)?;
        let mut next = Vec::new();
        for ((prefix, hash), maybe_bytes) in level.into_iter().zip(fetched) {
            let bytes = maybe_bytes.ok_or(Refusal::Missing { what: "tree", key: hash })?;
            let tree = decode_tree(&bytes, entries_max)?;
            for entry in tree.entries {
                let full_path = if prefix.is_empty() {
                    entry.name.as_str().to_string()
                } else {
                    format!("{prefix}/{}", entry.name.as_str())
                };
                match entry.kind {
                    EntryKind::Directory => next.push((full_path, entry.hash)),
                    EntryKind::File(kind) => items.push(LsItem {
                        path: full_path,
                        name: entry.name.as_str().to_string(),
                        kind: kind_name(kind),
                        hash: entry.hash,
                        bytes: entry.bytes,
                        is_dir: false,
                    }),
                }
            }
        }
        level = next;
    }
    items.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(items)
}

pub fn ls(rev_arg: Option<&str>, path_arg: Option<&str>, args: &ParsedArgs) -> Result<(), NvError> {
    let ctx = ServerContext::open(args)?;
    let rev = match rev_arg {
        Some(rev_str) => resolve(&ctx.server, rev_str, ctx.work.as_ref())?,
        None => ctx.default_rev()?,
    };
    let cleaned = path_arg
        .unwrap_or("")
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect::<Vec<_>>();
    let normalized_path = cleaned.join("/");
    let entries_max = ctx.server.limits().tree_entries_max;
    let mut current_hash = ctx.server.root_tree(&rev)?;
    let mut single_file: Option<LsItem> = None;
    for (index, part) in cleaned.iter().enumerate() {
        let bytes = ctx.server.tree_bytes(&current_hash)?;
        let tree = decode_tree(&bytes, entries_max)?;
        let entry = tree
            .find(part)
            .ok_or_else(|| state(format!("{normalized_path} not found in {rev}")))?;
        match entry.kind {
            EntryKind::Directory => current_hash = entry.hash,
            EntryKind::File(kind) => {
                if index + 1 < cleaned.len() {
                    return Err(state(format!("{part} is not a directory in {rev}")));
                }
                single_file = Some(LsItem {
                    path: normalized_path.clone(),
                    name: entry.name.as_str().to_string(),
                    kind: kind_name(kind),
                    hash: entry.hash,
                    bytes: entry.bytes,
                    is_dir: false,
                });
            }
        }
    }
    let recursive = args.has("recursive");
    let items = if let Some(file_item) = single_file {
        vec![file_item]
    } else if recursive {
        walk_tree_recursive(&ctx.server, current_hash, &normalized_path, entries_max)?
    } else {
        let bytes = ctx.server.tree_bytes(&current_hash)?;
        let tree = decode_tree(&bytes, entries_max)?;
        tree.entries
            .into_iter()
            .map(|entry| {
                let full_path = if normalized_path.is_empty() {
                    entry.name.as_str().to_string()
                } else {
                    format!("{normalized_path}/{}", entry.name.as_str())
                };
                LsItem {
                    path: full_path,
                    name: entry.name.as_str().to_string(),
                    kind: entry_kind_label(entry.kind),
                    hash: entry.hash,
                    bytes: entry.bytes,
                    is_dir: entry.kind == EntryKind::Directory,
                }
            })
            .collect()
    };
    if args.json() {
        let json_entries = items
            .iter()
            .map(|item| {
                JsonValue::Object(vec![
                    ("path", JsonValue::Str(item.path.clone())),
                    ("name", JsonValue::Str(item.name.clone())),
                    ("kind", JsonValue::Str(item.kind.to_string())),
                    ("hash", JsonValue::Str(item.hash.to_hex())),
                    ("bytes", JsonValue::U64(item.bytes)),
                ])
            })
            .collect();
        let out = JsonValue::Object(vec![
            ("rev", JsonValue::Str(rev.to_hex())),
            ("path", JsonValue::Str(normalized_path)),
            ("entries", JsonValue::Array(json_entries)),
        ]);
        println!("{}", out.encode());
        return Ok(());
    }
    for item in items {
        let display = if recursive {
            item.path
        } else if item.is_dir {
            format!("{}/", item.name)
        } else {
            item.name
        };
        if item.is_dir {
            println!("{:<4}  {:>10}  {display}", item.kind, "-");
        } else {
            println!("{:<4}  {:>10}  {display}", item.kind, item.bytes);
        }
    }
    Ok(())
}

pub fn show(rev_arg: Option<&str>, args: &ParsedArgs) -> Result<(), NvError> {
    let ctx = ServerContext::open(args)?;
    let id = match rev_arg {
        Some(rev) => resolve(&ctx.server, rev, ctx.work.as_ref())?,
        None => ctx.default_rev()?,
    };
    let cs = ctx.server.changeset(&id)?;
    let stat_only = args.has("stat");
    if args.json() {
        let items = emit_changes_diff(&ctx.server, cs.first_parent(), &cs.changes, stat_only, true)?;
        let out = JsonValue::Object(vec![
            ("changeset", JsonValue::Str(id.to_hex())),
            (
                "parents",
                JsonValue::Array(cs.parents.iter().map(|p| JsonValue::Str(p.to_hex())).collect()),
            ),
            ("author", JsonValue::Str(cs.author)),
            ("time_ms", JsonValue::U64(cs.time_ms)),
            ("message", JsonValue::Str(cs.message)),
            ("changes", JsonValue::Array(items)),
        ]);
        println!("{}", out.encode());
        return Ok(());
    }
    println!("changeset {id}");
    if cs.parents.is_empty() {
        println!("parents   (root)");
    } else {
        let joined: Vec<String> = cs.parents.iter().map(Hash::to_hex).collect();
        println!("parents   {}", joined.join(" "));
    }
    println!("author    {}", cs.author);
    println!("time_ms   {}", cs.time_ms);
    println!();
    for line in cs.message.lines() {
        println!("    {line}");
    }
    println!();
    println!("{} changed paths:", cs.changes.len());
    for change in &cs.changes {
        println!("  {}", format_change_stat(change));
    }
    if !stat_only && !cs.changes.is_empty() {
        println!();
        let _ = emit_changes_diff(&ctx.server, cs.first_parent(), &cs.changes, false, false)?;
    }
    Ok(())
}

pub fn refs(prefix: &str, args: &ParsedArgs) -> Result<(), NvError> {
    let ctx = ServerContext::open(args)?;
    let mut list = ctx.server.list_refs(prefix)?;
    list.sort_by(|left, right| left.0.cmp(&right.0));
    if args.json() {
        let items = list
            .into_iter()
            .map(|(name, hash)| JsonValue::Object(vec![("name", JsonValue::Str(name)), ("changeset", JsonValue::Str(hash.to_hex()))]))
            .collect();
        println!("{}", JsonValue::Array(items).encode());
        return Ok(());
    }
    for (name, hash) in list {
        println!("{hash}  {name}");
    }
    Ok(())
}

pub fn cas(ref_name: &str, expected_arg: &str, new_arg: &str, args: &ParsedArgs) -> Result<(), NvError> {
    let ctx = ServerContext::open(args)?;
    let expected = if expected_arg == "none" {
        None
    } else {
        Some(resolve(&ctx.server, expected_arg, ctx.work.as_ref())?)
    };
    let new = resolve(&ctx.server, new_arg, ctx.work.as_ref())?;
    let swapped = ctx.server.compare_and_swap(ref_name, expected, new)?;
    if args.json() {
        let out = JsonValue::Object(vec![
            ("ref", JsonValue::Str(ref_name.to_string())),
            ("expected", JsonValue::opt_str(expected.map(|hash| hash.to_hex()))),
            ("new", JsonValue::Str(new.to_hex())),
            ("swapped", JsonValue::Bool(swapped)),
        ]);
        println!("{}", out.encode());
    } else if swapped {
        println!("swapped {ref_name} -> {new}");
    } else {
        println!("mismatch {ref_name}");
    }
    if swapped { Ok(()) } else { Err(NvError::Exit(1)) }
}

pub fn branch(name: Option<&str>, args: &ParsedArgs) -> Result<(), NvError> {
    let Some(name) = name else {
        return refs("", args);
    };
    let ctx = ServerContext::open(args)?;
    let target = match args.get("from") {
        Some(from_rev) => resolve(&ctx.server, from_rev, ctx.work.as_ref())?,
        None => ctx.default_rev()?,
    };
    let created = ctx.server.compare_and_swap(name, None, target)?;
    if !created {
        return Err(state(format!("ref {name:?} already exists")));
    }
    if args.json() {
        let out = JsonValue::Object(vec![
            ("name", JsonValue::Str(name.to_string())),
            ("changeset", JsonValue::Str(target.to_hex())),
            ("created", JsonValue::Bool(true)),
        ]);
        println!("{}", out.encode());
    } else {
        println!("created branch {name} at {target}");
    }
    Ok(())
}

pub fn merge_base(a_arg: &str, b_arg: &str, args: &ParsedArgs) -> Result<(), NvError> {
    let ctx = ServerContext::open(args)?;
    let a = resolve(&ctx.server, a_arg, ctx.work.as_ref())?;
    let b = resolve(&ctx.server, b_arg, ctx.work.as_ref())?;
    let base = ctx.server.merge_base(&a, &b)?;
    if args.json() {
        let out = JsonValue::Object(vec![
            ("a", JsonValue::Str(a.to_hex())),
            ("b", JsonValue::Str(b.to_hex())),
            ("merge_base", JsonValue::opt_str(base.map(|hash| hash.to_hex()))),
        ]);
        println!("{}", out.encode());
    } else if let Some(hash) = base {
        println!("{hash}");
    } else {
        println!("none");
    }
    if base.is_some() { Ok(()) } else { Err(NvError::Exit(1)) }
}

pub fn is_ancestor(ancestor_arg: &str, descendant_arg: &str, args: &ParsedArgs) -> Result<(), NvError> {
    let ctx = ServerContext::open(args)?;
    let ancestor = resolve(&ctx.server, ancestor_arg, ctx.work.as_ref())?;
    let descendant = resolve(&ctx.server, descendant_arg, ctx.work.as_ref())?;
    let result = ctx.server.is_ancestor(&ancestor, &descendant)?;
    if args.json() {
        let out = JsonValue::Object(vec![
            ("ancestor", JsonValue::Str(ancestor.to_hex())),
            ("descendant", JsonValue::Str(descendant.to_hex())),
            ("is_ancestor", JsonValue::Bool(result)),
        ]);
        println!("{}", out.encode());
    } else {
        println!("{result}");
    }
    if result { Ok(()) } else { Err(NvError::Exit(1)) }
}

pub fn rebase(change_arg: &str, onto_arg: &str, args: &ParsedArgs) -> Result<(), NvError> {
    let ctx = ServerContext::open(args)?;
    let change = resolve(&ctx.server, change_arg, ctx.work.as_ref())?;
    let onto = resolve(&ctx.server, onto_arg, ctx.work.as_ref())?;
    let rebased = ctx.server.rebase(&change, &onto)?;
    let landed = match args.get("land") {
        Some(land_ref) => Some((land_ref.to_string(), ctx.server.land(land_ref, &rebased)?)),
        None => None,
    };
    if args.json() {
        let landed_json = match &landed {
            Some((land_ref, outcome)) => land_outcome_json(land_ref, outcome),
            None => JsonValue::Null,
        };
        let out = JsonValue::Object(vec![
            ("change", JsonValue::Str(change.to_hex())),
            ("onto", JsonValue::Str(onto.to_hex())),
            ("changeset", JsonValue::Str(rebased.to_hex())),
            ("landed", landed_json),
        ]);
        println!("{}", out.encode());
        return Ok(());
    }
    println!("rebased {rebased}");
    if let Some((
        land_ref,
        LandOutcome::Landed {
            changeset,
            rebased: did_rebase,
            attempts,
            ..
        },
    )) = landed
    {
        println!("landed {changeset} on {land_ref} (rebased {did_rebase}, attempts {attempts})");
    }
    Ok(())
}

pub fn merge(base_arg: &str, head_arg: &str, args: &ParsedArgs, usage: &str) -> Result<(), NvError> {
    let ctx = ServerContext::open(args)?;
    let base = resolve(&ctx.server, base_arg, ctx.work.as_ref())?;
    let head = resolve(&ctx.server, head_arg, ctx.work.as_ref())?;
    let ours = match args.get("onto") {
        Some(onto_arg) => resolve(&ctx.server, onto_arg, ctx.work.as_ref())?,
        None => base,
    };
    let request = MergeRequest {
        ours,
        theirs: head,
        author: author(),
        message: args.require("m", usage)?.to_string(),
        time_ms: now_ms(),
    };
    let merged = ctx.server.merge(&request)?;
    let landed = match args.get("land") {
        Some(land_ref) => Some((land_ref.to_string(), ctx.server.land(land_ref, &merged)?)),
        None => None,
    };
    if args.json() {
        let landed_json = match &landed {
            Some((land_ref, outcome)) => land_outcome_json(land_ref, outcome),
            None => JsonValue::Null,
        };
        let out = JsonValue::Object(vec![
            ("ours", JsonValue::Str(ours.to_hex())),
            ("theirs", JsonValue::Str(head.to_hex())),
            ("changeset", JsonValue::Str(merged.to_hex())),
            ("landed", landed_json),
        ]);
        println!("{}", out.encode());
        return Ok(());
    }
    println!("merged {merged}");
    if let Some((
        land_ref,
        LandOutcome::Landed {
            changeset,
            rebased,
            attempts,
            ..
        },
    )) = landed
    {
        println!("landed {changeset} on {land_ref} (rebased {rebased}, attempts {attempts})");
    }
    Ok(())
}

pub fn info(args: &ParsedArgs) -> Result<(), NvError> {
    let ctx = ServerContext::open(args)?;
    let (healthy, health_text) = match ctx.server.call("GET", "/v1/health", &[]) {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes).trim().to_string();
            (true, if text.is_empty() { "ok".to_string() } else { text })
        }
        Err(error) => (false, format!("{error:?}")),
    };
    let remote_head = if healthy {
        match &ctx.work {
            Some(work) => ctx.server.get_ref(&work.state.ref_name).ok().flatten(),
            None => None,
        }
    } else {
        None
    };
    if args.json() {
        let mut fields = vec![
            ("server", JsonValue::Str(ctx.server_url)),
            ("healthy", JsonValue::Bool(healthy)),
            ("health", JsonValue::Str(health_text)),
        ];
        if let Some(work) = &ctx.work {
            fields.push(("root", JsonValue::Str(work.root.display().to_string())));
            fields.push(("objects", JsonValue::Str(work.state.objects.clone())));
            fields.push(("ref", JsonValue::Str(work.state.ref_name.clone())));
            fields.push(("base", JsonValue::opt_str(work.state.base.map(|hash| hash.to_hex()))));
            fields.push(("head", JsonValue::opt_str(work.state.head().map(|hash| hash.to_hex()))));
            fields.push(("remote_head", JsonValue::opt_str(remote_head.map(|hash| hash.to_hex()))));
            fields.push((
                "pending",
                JsonValue::Array(work.state.pending.iter().map(|hash| JsonValue::Str(hash.to_hex())).collect()),
            ));
            fields.push((
                "sparse",
                JsonValue::Array(work.state.sparse.iter().cloned().map(JsonValue::Str).collect()),
            ));
            fields.push(("cache_bytes_max", JsonValue::U64(work.state.cache_bytes_max)));
            fields.push(("tracked_files", JsonValue::U64(work.index.len() as u64)));
        }
        println!("{}", JsonValue::Object(fields).encode());
        return Ok(());
    }
    println!("server   {}", ctx.server_url);
    println!("health   {health_text}");
    if let Some(work) = &ctx.work {
        println!("root     {}", work.root.display());
        println!("objects  {}", work.state.objects);
        println!("ref      {}", work.state.ref_name);
        println!("base     {}", work.state.base.map_or("empty".to_string(), |hash| hash.to_hex()));
        println!("head     {}", work.state.head().map_or("empty".to_string(), |hash| hash.to_hex()));
        if let Some(remote) = remote_head {
            println!("remote   {remote}");
        }
        println!("pending  {}", work.state.pending.len());
        if work.state.sparse.is_empty() {
            println!("sparse   all");
        } else {
            println!("sparse   {}", work.state.sparse.join(","));
        }
        println!("tracked  {}", work.index.len());
    }
    Ok(())
}

struct GrepMatch {
    path: String,
    line: u64,
    text: String,
}

pub fn grep(pattern: &str, rev_arg: Option<&str>, path_arg: Option<&str>, args: &ParsedArgs) -> Result<(), NvError> {
    if pattern.is_empty() {
        return Err(NvError::Usage("grep pattern must not be empty".to_string()));
    }
    let ctx = ServerContext::open(args)?;
    let rev = match rev_arg {
        Some(rev_str) => resolve(&ctx.server, rev_str, ctx.work.as_ref())?,
        None => ctx.default_rev()?,
    };
    let ignore_case = args.has("ignore-case");
    let limit: u64 = match args.get("limit") {
        Some(value) => value
            .parse::<u64>()
            .map_err(|_| NvError::Usage(format!("--limit must be an integer, got {value}")))?,
        None => GREP_MATCHES_MAX_DEFAULT,
    };
    let cleaned = path_arg
        .unwrap_or("")
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect::<Vec<_>>();
    let normalized_path = cleaned.join("/");
    let entries_max = ctx.server.limits().tree_entries_max;
    let mut current_hash = ctx.server.root_tree(&rev)?;
    let mut single_file: Option<LsItem> = None;
    for (index, part) in cleaned.iter().enumerate() {
        let bytes = ctx.server.tree_bytes(&current_hash)?;
        let tree = decode_tree(&bytes, entries_max)?;
        let entry = tree
            .find(part)
            .ok_or_else(|| state(format!("{normalized_path} not found in {rev}")))?;
        match entry.kind {
            EntryKind::Directory => current_hash = entry.hash,
            EntryKind::File(kind) => {
                if index + 1 < cleaned.len() {
                    return Err(state(format!("{part} is not a directory in {rev}")));
                }
                single_file = Some(LsItem {
                    path: normalized_path.clone(),
                    name: entry.name.as_str().to_string(),
                    kind: kind_name(kind),
                    hash: entry.hash,
                    bytes: entry.bytes,
                    is_dir: false,
                });
            }
        }
    }
    let files: Vec<LsItem> = if let Some(file_item) = single_file {
        vec![file_item]
    } else {
        walk_tree_recursive(&ctx.server, current_hash, &normalized_path, entries_max)?
    }
    .into_iter()
    .filter(|item| item.kind != "link")
    .collect();
    let needle_lower = ignore_case.then(|| pattern.to_lowercase());
    let batch_size = (ctx.server.limits().objects_wants_max as usize).clamp(1, GREP_BLOB_BATCH_MAX);
    let mut found: Vec<GrepMatch> = Vec::new();
    let mut truncated = false;
    'chunks: for chunk in files.chunks(batch_size) {
        if found.len() as u64 >= limit {
            truncated = true;
            break;
        }
        let mut unique: BTreeSet<Hash> = BTreeSet::new();
        for item in chunk {
            unique.insert(item.hash);
        }
        let wants: Vec<(Namespace, Hash)> = unique.iter().map(|hash| (Namespace::Blob, *hash)).collect();
        let fetched = fetch_objects_batched(&ctx.server, &wants)?;
        let mut blobs: BTreeMap<Hash, Vec<u8>> = BTreeMap::new();
        for ((_, hash), maybe_bytes) in wants.into_iter().zip(fetched) {
            if let Some(bytes) = maybe_bytes {
                blobs.insert(hash, bytes);
            }
        }
        for item in chunk {
            let Some(bytes) = blobs.get(&item.hash) else {
                continue;
            };
            if !nanoversion_core::lines::is_text(bytes) {
                continue;
            }
            let Ok(text) = std::str::from_utf8(bytes) else {
                continue;
            };
            for (index, line) in text.lines().enumerate() {
                let matched = match &needle_lower {
                    Some(needle) => line.to_lowercase().contains(needle.as_str()),
                    None => line.contains(pattern),
                };
                if !matched {
                    continue;
                }
                if found.len() as u64 >= limit {
                    truncated = true;
                    break 'chunks;
                }
                found.push(GrepMatch {
                    path: item.path.clone(),
                    line: index as u64 + 1,
                    text: line.to_string(),
                });
            }
        }
    }
    if args.json() {
        let items = found
            .iter()
            .map(|entry| {
                JsonValue::Object(vec![
                    ("path", JsonValue::Str(entry.path.clone())),
                    ("line", JsonValue::U64(entry.line)),
                    ("text", JsonValue::Str(entry.text.clone())),
                ])
            })
            .collect();
        let out = JsonValue::Object(vec![
            ("rev", JsonValue::Str(rev.to_hex())),
            ("pattern", JsonValue::Str(pattern.to_string())),
            ("path", JsonValue::Str(normalized_path)),
            ("ignore_case", JsonValue::Bool(ignore_case)),
            ("truncated", JsonValue::Bool(truncated)),
            ("matches", JsonValue::Array(items)),
        ]);
        println!("{}", out.encode());
        return Ok(());
    }
    for entry in found {
        println!("{}:{}:{}", entry.path, entry.line, entry.text);
    }
    Ok(())
}

pub fn completions(shell: &str) -> Result<(), NvError> {
    let script = match shell {
        "bash" => BASH_COMPLETIONS,
        "zsh" => ZSH_COMPLETIONS,
        "fish" => FISH_COMPLETIONS,
        other => {
            return Err(NvError::Usage(format!("unsupported shell '{other}'; expected bash, zsh, or fish")));
        }
    };
    print!("{script}");
    Ok(())
}

const BASH_COMPLETIONS: &str = r#"_nv_completions() {
  local cur prev cmd
  COMPREPLY=()
  cur="${COMP_WORDS[COMP_CWORD]}"
  prev="${COMP_WORDS[COMP_CWORD-1]}"
  cmd="${COMP_WORDS[1]}"
  local commands="clone init status diff commit land sync switch reset resolve log blame cat ls grep show refs cas branch merge-base is-ancestor rebase merge info write completions help"
  if [[ ${COMP_CWORD} -eq 1 ]]; then
    COMPREPLY=( $(compgen -W "${commands} --version -V --help -h" -- "${cur}") )
    return 0
  fi
  case "${cmd}" in
    completions)
      COMPREPLY=( $(compgen -W "bash zsh fish --help -h" -- "${cur}") )
      ;;
    help)
      COMPREPLY=( $(compgen -W "${commands}" -- "${cur}") )
      ;;
    resolve)
      COMPREPLY=( $(compgen -W "--ours --theirs --json --help -h" -- "${cur}") )
      ;;
    grep)
      COMPREPLY=( $(compgen -W "-i --ignore-case --limit --server --json --help -h" -- "${cur}") )
      ;;
    ls)
      COMPREPLY=( $(compgen -W "-r --recursive --server --json --help -h" -- "${cur}") )
      ;;
    clone)
      COMPREPLY=( $(compgen -W "--sparse --ref --objects --cache-bytes-max --json --help -h" -- "${cur}") )
      ;;
    init)
      COMPREPLY=( $(compgen -W "--ref -m --message --no-push --json --help -h" -- "${cur}") )
      ;;
    diff|show)
      COMPREPLY=( $(compgen -W "--stat --server --json --help -h" -- "${cur}") )
      ;;
    commit)
      COMPREPLY=( $(compgen -W "-m --message --json --help -h" -- "${cur}") )
      ;;
    land)
      COMPREPLY=( $(compgen -W "--ref -m --message --json --help -h" -- "${cur}") )
      ;;
    switch)
      COMPREPLY=( $(compgen -W "-c --create --from --json --help -h" -- "${cur}") )
      ;;
    reset)
      COMPREPLY=( $(compgen -W "--hard --json --help -h" -- "${cur}") )
      ;;
    log)
      COMPREPLY=( $(compgen -W "--rev --limit --server --json --help -h" -- "${cur}") )
      ;;
    blame)
      COMPREPLY=( $(compgen -W "--rev --server --json --help -h" -- "${cur}") )
      ;;
    write)
      COMPREPLY=( $(compgen -W "--server --ref --parent --no-land --put --exec --link --delete -m --message --json --help -h" -- "${cur}") )
      ;;
    *)
      COMPREPLY=( $(compgen -W "--server --json --help -h" -- "${cur}") )
      ;;
  esac
}
complete -F _nv_completions nv
"#;

const ZSH_COMPLETIONS: &str = r#"#compdef nv

_nv() {
  local -a commands
  commands=(
    'clone:Clone a repository into a local working copy'
    'init:Initialize a working copy'
    'status:Show local working copy modifications'
    'diff:Show changes between working copy or revisions'
    'commit:Record working copy edits as a pending changeset'
    'land:Land changes onto a ref'
    'sync:Advance working copy to upstream head'
    'switch:Switch working copy to another ref'
    'reset:Drop pending commits or move working copy base'
    'resolve:Resolve working copy conflicts against upstream head'
    'log:Show changeset history'
    'blame:Show line-by-line changeset attribution'
    'cat:Print file contents at a revision'
    'ls:List tree entries at a revision'
    'grep:Search text files without a local checkout'
    'show:Show changeset metadata and diff'
    'refs:List refs on the server'
    'cas:Compare-and-swap a ref atomically'
    'branch:List or create refs'
    'merge-base:Find merge base of two revisions'
    'is-ancestor:Check ancestry between two revisions'
    'rebase:Rebase a changeset onto another revision'
    'merge:Merge changes on the server'
    'info:Show working copy and server info'
    'write:Write edits directly on the server'
    'completions:Print shell completion scripts'
    'help:Show help for a command'
  )
  if (( CURRENT == 2 )); then
    _describe 'command' commands
    return
  fi
  case "${words[2]}" in
    completions)
      _values 'shell' bash zsh fish
      ;;
    resolve)
      _arguments '--ours[Keep local content]' '--theirs[Accept upstream content]' '--json[Output JSON]' '(-h --help)'{-h,--help}'[Show help]' '*:path:_files'
      ;;
    grep)
      _arguments '(-i --ignore-case)'{-i,--ignore-case}'[Case-insensitive match]' '--limit[Maximum matches]:limit:' '--server[Server URL]:url:' '--json[Output JSON]' '(-h --help)'{-h,--help}'[Show help]'
      ;;
    ls)
      _arguments '(-r --recursive)'{-r,--recursive}'[List recursively]' '--server[Server URL]:url:' '--json[Output JSON]' '(-h --help)'{-h,--help}'[Show help]'
      ;;
    *)
      _arguments '--server[Server URL]:url:' '--json[Output JSON]' '(-h --help)'{-h,--help}'[Show help]'
      ;;
  esac
}

compdef _nv nv
"#;

const FISH_COMPLETIONS: &str = r#"complete -c nv -f -n "__fish_use_subcommand" -a clone -d "Clone a repository"
complete -c nv -f -n "__fish_use_subcommand" -a init -d "Initialize a working copy"
complete -c nv -f -n "__fish_use_subcommand" -a status -d "Show working copy status"
complete -c nv -f -n "__fish_use_subcommand" -a diff -d "Show unified diff"
complete -c nv -f -n "__fish_use_subcommand" -a commit -d "Record a pending changeset"
complete -c nv -f -n "__fish_use_subcommand" -a land -d "Land changes onto a ref"
complete -c nv -f -n "__fish_use_subcommand" -a sync -d "Advance working copy to upstream head"
complete -c nv -f -n "__fish_use_subcommand" -a switch -d "Switch working copy ref"
complete -c nv -f -n "__fish_use_subcommand" -a reset -d "Reset working copy base"
complete -c nv -f -n "__fish_use_subcommand" -a resolve -d "Resolve working copy conflicts"
complete -c nv -f -n "__fish_use_subcommand" -a log -d "Show changeset history"
complete -c nv -f -n "__fish_use_subcommand" -a blame -d "Show file blame"
complete -c nv -f -n "__fish_use_subcommand" -a cat -d "Print file contents"
complete -c nv -f -n "__fish_use_subcommand" -a ls -d "List tree entries"
complete -c nv -f -n "__fish_use_subcommand" -a grep -d "Search text files without a checkout"
complete -c nv -f -n "__fish_use_subcommand" -a show -d "Inspect a changeset"
complete -c nv -f -n "__fish_use_subcommand" -a refs -d "List refs"
complete -c nv -f -n "__fish_use_subcommand" -a cas -d "Compare-and-swap a ref"
complete -c nv -f -n "__fish_use_subcommand" -a branch -d "List or create refs"
complete -c nv -f -n "__fish_use_subcommand" -a merge-base -d "Find merge base"
complete -c nv -f -n "__fish_use_subcommand" -a is-ancestor -d "Check ancestry"
complete -c nv -f -n "__fish_use_subcommand" -a rebase -d "Rebase a changeset"
complete -c nv -f -n "__fish_use_subcommand" -a merge -d "Merge changesets"
complete -c nv -f -n "__fish_use_subcommand" -a info -d "Show working copy and server info"
complete -c nv -f -n "__fish_use_subcommand" -a write -d "Write edits directly on the server"
complete -c nv -f -n "__fish_use_subcommand" -a completions -d "Print shell completions"
complete -c nv -f -n "__fish_use_subcommand" -a help -d "Show help"
complete -c nv -f -n "__fish_seen_subcommand_from completions" -a "bash zsh fish"
complete -c nv -n "__fish_seen_subcommand_from resolve" -l ours -d "Keep local content"
complete -c nv -n "__fish_seen_subcommand_from resolve" -l theirs -d "Accept upstream content"
complete -c nv -n "__fish_seen_subcommand_from resolve" -l json -d "Output JSON"
complete -c nv -n "__fish_seen_subcommand_from grep" -s i -l ignore-case -d "Case-insensitive search"
complete -c nv -n "__fish_seen_subcommand_from grep" -l limit -d "Maximum matches"
complete -c nv -n "__fish_seen_subcommand_from grep" -l server -d "Server URL"
complete -c nv -n "__fish_seen_subcommand_from grep" -l json -d "Output JSON"
complete -c nv -l help -s h -d "Show help"
complete -c nv -l version -s V -d "Print version"
"#;
