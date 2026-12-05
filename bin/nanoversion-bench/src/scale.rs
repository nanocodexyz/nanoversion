use crate::Fallible;
use crate::api::{Counting, Counts};
use crate::measure;
use crate::plan::{IMPORT_BATCH_FILES, RESERVED_FILES, Rng, TIME_BASE_MS, content, mix, path, rewrite_line};
use crate::report::Table;
use nanoversion_core::{Change, Changeset, Hash, Kind, LandOutcome, Path, RefStore, Refusal, Repo};
use std::collections::BTreeSet;
use std::time::Instant;

pub const REF_MAIN: &str = "main";
pub const AUTHOR: &str = "scale";
pub const HOT_ONE_IN: u64 = 8;
pub const STEP_FILES_MAX: u64 = 5;
pub const PROGRESS_STEPS: u64 = 50_000;
pub const OP_STEP_FIRST: u64 = 1 << 40;
const SCALE_SALT: u64 = 0x5343_414c_4500_0000;

pub type ScaleRepo = Repo<Counting<crate::layer::Layer>>;

pub struct ScalePlan {
    pub seed: u64,
    pub files: u64,
    pub history: u64,
    pub hot: u64,
    pub threads: u64,
    pub checkpoints: Vec<u64>,
    pub ops: u64,
    pub ref_every: u64,
    pub sparse: String,
    pub directories: Vec<std::path::PathBuf>,
}

pub struct ScaleSynth {
    seed: u64,
    files: u64,
    hot: Vec<Vec<u8>>,
    versions: Vec<u32>,
}

impl ScaleSynth {
    pub fn new(seed: u64, files: u64, hot: u64) -> ScaleSynth {
        assert!(files > RESERVED_FILES + hot);
        ScaleSynth {
            seed,
            files,
            hot: (0..hot).map(|index| content(seed, RESERVED_FILES + index, 0)).collect(),
            versions: vec![0; files as usize],
        }
    }

    pub fn hot_path(&self, index: u64) -> String {
        path(self.seed, RESERVED_FILES + index % self.hot.len().max(1) as u64)
    }

    pub fn step(&mut self, step: u64) -> Vec<(String, Vec<u8>)> {
        let mut rng = Rng::new(mix(self.seed ^ SCALE_SALT, step));
        let count = 1 + rng.below(STEP_FILES_MAX);
        let hot = self.hot.len() as u64;
        let mut chosen = BTreeSet::new();
        while (chosen.len() as u64) < count {
            let file = match hot > 0 && rng.below(HOT_ONE_IN) == 0 {
                true => RESERVED_FILES + rng.below(hot),
                false => RESERVED_FILES + hot + rng.below(self.files - RESERVED_FILES - hot),
            };
            chosen.insert(file);
        }
        let mut out: Vec<(String, Vec<u8>)> = chosen
            .into_iter()
            .map(|file| {
                let index = (file - RESERVED_FILES) as usize;
                let bytes = if index < self.hot.len() {
                    let next = rewrite_line(&self.hot[index], rng.next_u64(), &format!("// step {step} hot {index}"));
                    self.hot[index] = next.clone();
                    next
                } else {
                    self.versions[file as usize] += 1;
                    content(self.seed, file, self.versions[file as usize])
                };
                (path(self.seed, file), bytes)
            })
            .collect();
        out.sort();
        out
    }
}

fn refused(refusal: Refusal) -> String {
    format!("{refusal:?}")
}

fn put_change(repo: &ScaleRepo, file_path: &str, bytes: &[u8]) -> Fallible<Change> {
    Ok(Change::Put {
        path: Path::new(file_path).map_err(|error| format!("path {file_path}: {error:?}"))?,
        kind: Kind::File,
        blob: repo.put_blob(bytes).map_err(refused)?,
        bytes: bytes.len() as u64,
    })
}

fn import_changes(repo: &ScaleRepo, seed: u64, start: u64, end: u64, threads: u64) -> Fallible<Vec<Change>> {
    let span = (end - start).div_ceil(threads);
    let parts: Vec<Fallible<Vec<(String, Change)>>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..threads)
            .map(|thread| {
                let low = (start + thread * span).min(end);
                let high = (low + span).min(end);
                scope.spawn(move || {
                    (low..high)
                        .map(|file| {
                            let file_path = path(seed, file);
                            let change = put_change(repo, &file_path, &content(seed, file, 0))?;
                            Ok((file_path, change))
                        })
                        .collect()
                })
            })
            .collect();
        handles.into_iter().map(|handle| handle.join().expect("import thread")).collect()
    });
    let mut all = Vec::with_capacity((end - start) as usize);
    for part in parts {
        all.extend(part?);
    }
    all.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(all.into_iter().map(|(_, change)| change).collect())
}

pub fn commit(repo: &ScaleRepo, head: Option<Hash>, message: String, time_ms: u64, changes: Vec<Change>) -> Fallible<Hash> {
    repo.commit(Changeset {
        parents: head.into_iter().collect(),
        author: AUTHOR.to_string(),
        message,
        time_ms,
        changes,
    })
    .map_err(refused)
}

fn step_changes(repo: &ScaleRepo, edits: &[(String, Vec<u8>)]) -> Fallible<Vec<Change>> {
    edits.iter().map(|(file_path, bytes)| put_change(repo, file_path, bytes)).collect()
}

pub fn move_main(repo: &ScaleRepo, expected: Option<Hash>, head: Hash) -> Fallible<()> {
    match repo.store.compare_and_swap(REF_MAIN, expected, head) {
        Ok(true) => Ok(()),
        Ok(false) => Err("main moved under the scale build".to_string()),
        Err(error) => Err(format!("{error:?}")),
    }
}

pub struct CostAt {
    pub depth: u64,
    pub changesets: u64,
    pub latencies_ms: Vec<f64>,
    pub counts: Counts,
    pub ops: u64,
}

fn measure_cost(
    repo: &ScaleRepo,
    synth: &mut ScaleSynth,
    plan: &ScalePlan,
    head: Hash,
    depth: u64,
    op_step: &mut u64,
) -> Fallible<(Hash, CostAt)> {
    let before = repo.store.counts();
    let mut latencies = Vec::with_capacity(plan.ops as usize);
    let mut head = head;
    for _ in 0..plan.ops {
        let edits = synth.step(*op_step);
        let begin = Instant::now();
        let changes = step_changes(repo, &edits)?;
        let id = commit(repo, Some(head), format!("op {op_step}"), TIME_BASE_MS + *op_step, changes)?;
        match repo.land(REF_MAIN, &id).map_err(refused)? {
            LandOutcome::Landed { changeset, .. } => head = changeset,
        }
        latencies.push(begin.elapsed().as_secs_f64() * 1000.0);
        *op_step += 1;
    }
    let counts = repo.store.counts().since(before);
    Ok((
        head,
        CostAt {
            depth,
            changesets: 0,
            latencies_ms: measure::sorted(latencies),
            counts,
            ops: plan.ops,
        },
    ))
}

pub struct Built {
    pub changesets: u64,
    pub import_seconds: f64,
    pub history_seconds: f64,
    pub costs: Vec<CostAt>,
    pub queries: Vec<(u64, Vec<Query>)>,
}

fn import(repo: &ScaleRepo, plan: &ScalePlan) -> Fallible<(Hash, Hash, u64)> {
    let start = Instant::now();
    let batches = plan.files.div_ceil(IMPORT_BATCH_FILES);
    let mut head = None;
    let mut first = None;
    for batch in 0..batches {
        let low = batch * IMPORT_BATCH_FILES;
        let high = (low + IMPORT_BATCH_FILES).min(plan.files);
        let changes = import_changes(repo, plan.seed, low, high, plan.threads)?;
        let id = commit(repo, head, format!("import files {low}..{high}"), TIME_BASE_MS + batch, changes)?;
        first.get_or_insert(id);
        head = Some(id);
        if (batch + 1).is_multiple_of(100) {
            eprintln!("scale: imported {high} files in {:.1} s", start.elapsed().as_secs_f64());
        }
        if (batch + 1) == batches {
            eprintln!(
                "scale: import of {} files done in {:.1} s",
                plan.files,
                start.elapsed().as_secs_f64()
            );
        }
    }
    let head = head.ok_or("scale: no files to import")?;
    move_main(repo, None, head)?;
    Ok((first.expect("an import happened"), head, batches))
}

pub fn build(repo: &ScaleRepo, plan: &ScalePlan) -> Fallible<Built> {
    if repo.store.get_ref(REF_MAIN).map_err(|error| format!("{error:?}"))?.is_some() {
        return Err("scale: the store already has main; point --scale-store at an empty directory".to_string());
    }
    let started = Instant::now();
    let (first, mut head, mut changesets) = import(repo, plan)?;
    let import_seconds = started.elapsed().as_secs_f64();
    let mut synth = ScaleSynth::new(plan.seed, plan.files, plan.hot);
    let mut moved = head;
    let mut costs = Vec::new();
    let mut queried = Vec::new();
    let mut op_step = OP_STEP_FIRST;
    for step in 0..plan.history {
        let edits = synth.step(step);
        let changes = step_changes(repo, &edits)?;
        head = commit(
            repo,
            Some(head),
            format!("step {step}"),
            TIME_BASE_MS + 1_000_000 + step * 1000,
            changes,
        )?;
        changesets += 1;
        let depth = step + 1;
        let checkpoint = plan.checkpoints.contains(&depth);
        if checkpoint || depth.is_multiple_of(plan.ref_every) {
            move_main(repo, Some(moved), head)?;
            moved = head;
        }
        if checkpoint {
            let (landed, mut cost) = measure_cost(repo, &mut synth, plan, head, depth, &mut op_step)?;
            cost.changesets = changesets;
            eprintln!(
                "scale: depth {depth}: commit+land p50 {} p99 {}, {:?}",
                measure::ms(measure::percentile(&cost.latencies_ms, 0.5)),
                measure::ms(measure::percentile(&cost.latencies_ms, 0.99)),
                cost.counts
            );
            changesets += plan.ops;
            head = landed;
            moved = landed;
            costs.push(cost);
            let disk: u64 = plan.directories.iter().map(|directory| disk_bytes(directory)).sum();
            eprintln!(
                "scale: queries at depth {depth}, {changesets} changesets, {} on disk, {:?}",
                measure::bytes(disk),
                repo.store.inner.log_usage()
            );
            queried.push((depth, queries(repo, first, head, &synth, &plan.sparse)?));
        }
        if depth.is_multiple_of(PROGRESS_STEPS) {
            eprintln!(
                "scale: {depth}/{} changesets of history in {:.1} s",
                plan.history,
                started.elapsed().as_secs_f64() - import_seconds
            );
        }
    }
    if moved != head {
        move_main(repo, Some(moved), head)?;
    }
    Ok(Built {
        changesets,
        import_seconds,
        history_seconds: started.elapsed().as_secs_f64() - import_seconds,
        costs,
        queries: queried,
    })
}

pub const QUERY_RUNS: usize = 5;

pub struct Query {
    pub name: String,
    pub first_ms: f64,
    pub repeat_ms: f64,
    pub gets: u64,
    pub result: String,
}

fn query<T>(repo: &ScaleRepo, name: &str, run: &dyn Fn() -> Fallible<T>, describe: &dyn Fn(&T) -> String) -> Fallible<Query> {
    let before = repo.store.counts();
    let begin = Instant::now();
    let value = run()?;
    let first_ms = begin.elapsed().as_secs_f64() * 1000.0;
    let gets = repo.store.counts().since(before).gets;
    let mut repeats = Vec::with_capacity(QUERY_RUNS);
    for _ in 0..QUERY_RUNS {
        let begin = Instant::now();
        run()?;
        repeats.push(begin.elapsed().as_secs_f64() * 1000.0);
    }
    let repeats = measure::sorted(repeats);
    let query = Query {
        name: name.to_string(),
        first_ms,
        repeat_ms: measure::percentile(&repeats, 0.5),
        gets,
        result: describe(&value),
    };
    eprintln!(
        "scale: {name}: first {first_ms:.3} ms, repeat {:.3} ms, {gets} gets, {}",
        query.repeat_ms, query.result
    );
    Ok(query)
}

fn path_of(text: &str) -> Fallible<Path> {
    Path::new(text).map_err(|error| format!("path {text}: {error:?}"))
}

fn walk(repo: &ScaleRepo, tree: &Hash, files: &mut u64, bytes: &mut u64) -> Fallible<()> {
    for entry in repo.tree(tree).map_err(refused)?.entries {
        match entry.kind {
            nanoversion_core::EntryKind::Directory => walk(repo, &entry.hash, files, bytes)?,
            nanoversion_core::EntryKind::File(_) => {
                *files += 1;
                *bytes += repo.get_blob(&entry.hash).map_err(refused)?.len() as u64;
            }
        }
    }
    Ok(())
}

pub fn sparse(repo: &ScaleRepo, head: &Hash, directory: &str) -> Fallible<(u64, u64)> {
    let entry = repo
        .lookup(head, &path_of(directory)?)
        .map_err(refused)?
        .ok_or_else(|| format!("{directory} missing at head"))?;
    let (mut files, mut bytes) = (0, 0);
    walk(repo, &entry.hash, &mut files, &mut bytes)?;
    Ok((files, bytes))
}

fn side_commit(repo: &ScaleRepo, parent: Hash, name: &str, time_ms: u64) -> Fallible<Hash> {
    let change = put_change(repo, &format!("side/{name}.txt"), format!("{name}\n").as_bytes())?;
    commit(repo, Some(parent), format!("side change {name}"), time_ms, vec![change])
}

pub fn queries(repo: &ScaleRepo, first: Hash, head: Hash, synth: &ScaleSynth, sparse_directory: &str) -> Fallible<Vec<Query>> {
    let hot_text = synth.hot_path(0);
    let hot = path_of(&hot_text)?;
    let parent = repo.ancestry(&head).map_err(refused)?.first_parent().ok_or("head has no parent")?;
    let side = side_commit(repo, first, "branch", TIME_BASE_MS + 5)?;
    let ci = side_commit(repo, parent, "ci", TIME_BASE_MS + 6)?;
    let cold = path_of(&path(synth.seed, synth.files - 1))?;
    let history_max = repo.config.history_entries_max;
    Ok(vec![
        query(
            repo,
            "is_ancestor(first import, head)",
            &|| repo.is_ancestor(&first, &head).map_err(refused),
            &|found| format!("{found}"),
        )?,
        query(
            repo,
            "merge_base(head, a branch off the first import)",
            &|| match repo.merge_base(&head, &side).map_err(refused)? {
                Some(base) if base == first => Ok(base),
                other => Err(format!("merge base {other:?}, wanted the first import")),
            },
            &|_| "the first import".to_string(),
        )?,
        query(
            repo,
            &format!("history of a hot file ({hot_text})"),
            &|| repo.history(&head, &hot, history_max).map_err(refused),
            &|list| format!("{} changes", measure::count(list.len() as u64)),
        )?,
        query(
            repo,
            "blame of the same hot file",
            &|| repo.blame(&head, &hot).map_err(refused),
            &|ranges| format!("{} ranges", ranges.len()),
        )?,
        query(
            repo,
            &format!("sparse read of {sparse_directory}/ (trees and blobs)"),
            &|| sparse(repo, &head, sparse_directory),
            &|(files, bytes)| format!("{} files, {}", measure::count(*files), measure::bytes(*bytes)),
        )?,
        query(
            repo,
            "CI diff: merge_base(head, CI change), then diff",
            &|| {
                let base = repo.merge_base(&head, &ci).map_err(refused)?.ok_or("CI change has no merge base")?;
                repo.diff(&base, &ci).map_err(refused)
            },
            &|changes| format!("{} changed path", changes.len()),
        )?,
        query(
            repo,
            "read one file at head",
            &|| repo.read_file(&head, &cold).map_err(refused),
            &|bytes| measure::bytes(bytes.as_ref().map_or(0, |bytes| bytes.len() as u64)),
        )?,
    ])
}

pub struct Footprint {
    pub disk_bytes: u64,
    pub objects: u64,
    pub index_bytes: u64,
    pub rss_kb: u64,
    pub peak_rss_kb: u64,
}

pub fn store_directories(url: &str) -> Vec<std::path::PathBuf> {
    url.trim_start_matches("shards:")
        .split(nanoversion_stores::sharded::SHARD_SEPARATOR)
        .filter_map(|part| part.strip_prefix("log:").or_else(|| part.strip_prefix("dir:")))
        .map(std::path::PathBuf::from)
        .collect()
}

pub fn disk_bytes(path: &std::path::Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0;
    for entry in entries.flatten() {
        let Ok(metadata) = entry.metadata() else { continue };
        total += match metadata.is_dir() {
            true => disk_bytes(&entry.path()),
            false => metadata.len(),
        };
    }
    total
}

pub fn tables(plan: &ScalePlan, store: &str, built: &Built, footprint: &Footprint) -> Vec<Table> {
    let mut build = Table::new(
        "8. Scale: building a large repository through Repo::commit",
        &[
            "files",
            "changesets",
            "import",
            "import files/s",
            "history",
            "history changesets/s",
            "objects",
            "on disk",
            "index in memory",
            "process RSS (peak)",
        ],
    );
    build.row(vec![
        measure::count(plan.files),
        measure::count(built.changesets),
        format!("{:.1} s", built.import_seconds),
        format!("{:.0}", plan.files as f64 / built.import_seconds),
        format!("{:.1} s", built.history_seconds),
        format!("{:.0}", plan.history as f64 / built.history_seconds),
        measure::count(footprint.objects),
        measure::bytes(footprint.disk_bytes),
        measure::bytes(footprint.index_bytes),
        format!(
            "{} ({})",
            measure::bytes(footprint.rss_kb * 1024),
            measure::bytes(footprint.peak_rss_kb * 1024)
        ),
    ]);
    build.note(format!(
        "Store {store}, seed {}: {} files of about 2 KB imported {} per changeset with blobs put from {} threads, then {} changesets of 1 to {STEP_FILES_MAX} files each, one in {HOT_ONE_IN} picking one of {} hot files. Every changeset goes through Repo::commit (validation, blob checks, content and history trees, ancestry); main moves by compare-and-swap every {} changesets.",
        plan.seed,
        measure::count(plan.files),
        measure::count(IMPORT_BATCH_FILES),
        plan.threads,
        measure::count(plan.history),
        plan.hot,
        measure::count(plan.ref_every)
    ));
    let mut cost = Table::new(
        "9. Scale: commit+land cost as history grows",
        &[
            "files",
            "history depth",
            "changesets in repo",
            "commit+land p50",
            "p99",
            "store gets/change",
            "puts/change",
            "bytes read/change",
            "bytes written/change",
        ],
    );
    for at in &built.costs {
        let per = |value: u64| format!("{:.1}", value as f64 / at.ops as f64);
        cost.row(vec![
            measure::count(plan.files),
            measure::count(at.depth),
            measure::count(at.changesets),
            measure::ms(measure::percentile(&at.latencies_ms, 0.5)),
            measure::ms(measure::percentile(&at.latencies_ms, 0.99)),
            per(at.counts.gets),
            per(at.counts.puts),
            measure::bytes(at.counts.bytes_got / at.ops),
            measure::bytes(at.counts.bytes_put / at.ops),
        ]);
    }
    cost.note(format!(
        "{} commit+land operations per row on the head of main, in-process over {store} with durable writes (each land fsyncs the segment and the ref).",
        plan.ops
    ));
    vec![build, cost, query_table(store, built)]
}

fn query_table(store: &str, built: &Built) -> Table {
    let mut table = Table::new(
        "10. Scale: queries over the whole history at each checkpoint",
        &[
            "history depth",
            "query",
            "first run",
            "repeat (median of 5)",
            "store gets (first run)",
            "result",
        ],
    );
    for (depth, queries) in &built.queries {
        for query in queries {
            table.row(vec![
                measure::count(*depth),
                query.name.clone(),
                measure::ms(query.first_ms),
                measure::ms(query.repeat_ms),
                measure::count(query.gets),
                query.result.clone(),
            ]);
        }
    }
    table.note(format!(
        "In-process over {store}, right after the commit+land row at the same depth, on the head of main."
    ));
    table
}
