use crate::Fallible;
use std::collections::BTreeSet;
use std::fmt::Write;

pub const FILES_PER_DIRECTORY: u64 = 25;
pub const TOP_DIRECTORIES: u64 = 16;
pub const RESERVED_FILES: u64 = 3;
pub const FILES_MIN: u64 = 64;
pub const IMPORT_BATCH_FILES: u64 = 10_000;
pub const DEEP_LEAVES_FIRST: u64 = 8_192;
pub const TIME_BASE_MS: u64 = 1_700_000_000_000;
const HISTORY_SALT: u64 = 0x4849_5354_4f52_5900;
const WORDS: [&str; 64] = [
    "let", "fn", "value", "self", "return", "match", "Some", "None", "Ok", "Err", "impl", "struct", "pub", "use", "mod", "for", "in",
    "while", "loop", "if", "else", "mut", "ref", "where", "type", "const", "static", "trait", "enum", "as", "break", "continue", "index",
    "count", "bytes", "path", "tree", "hash", "store", "commit", "land", "rebase", "merge", "parent", "change", "entry", "result",
    "config", "limit", "error", "buffer", "reader", "writer", "server", "client", "request", "response", "cache", "object", "blob",
    "batch", "queue", "worker", "thread",
];

pub fn mix(a: u64, b: u64) -> u64 {
    let mut z = a ^ b.wrapping_mul(0x9E37_79B9_7F4A_7C15).rotate_left(29);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

pub struct Rng {
    state: u64,
}

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng { state: mix(seed, 0x5EED) }
    }

    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        mix(self.state, 0)
    }

    pub fn below(&mut self, bound: u64) -> u64 {
        assert!(bound > 0);
        self.next_u64() % bound
    }
}

pub fn top_directory(index: u64) -> String {
    format!("t{:02}", index % TOP_DIRECTORIES)
}

pub fn path(seed: u64, file: u64) -> String {
    let leaf = file / FILES_PER_DIRECTORY;
    let mut path = format!(
        "{}/a{}/b{}/c{}",
        top_directory(leaf),
        (leaf / 16) % 8,
        (leaf / 128) % 8,
        (leaf / 1024) % 8
    );
    if leaf >= DEEP_LEAVES_FIRST {
        write!(path, "/d{}", leaf / DEEP_LEAVES_FIRST).expect("write to string");
    }
    let extra = mix(seed ^ 0xD1, leaf) % 3;
    for level in 0..extra {
        write!(path, "/e{}", mix(seed ^ 0xE0, leaf * 4 + level) % 4).expect("write to string");
    }
    write!(path, "/f{file}.rs").expect("write to string");
    path
}

fn push_line(rng: &mut Rng, out: &mut Vec<u8>) {
    let indent = rng.below(4) * 4;
    out.extend(std::iter::repeat_n(b' ', indent as usize));
    let words = 5 + rng.below(6);
    for index in 0..words {
        if index > 0 {
            out.push(b' ');
        }
        out.extend_from_slice(WORDS[rng.below(WORDS.len() as u64) as usize].as_bytes());
    }
    out.push(b'\n');
}

pub fn content(seed: u64, file: u64, version: u32) -> Vec<u8> {
    let mut rng = Rng::new(mix(seed, file));
    let count = 32 + rng.below(16);
    let mut lines: Vec<Vec<u8>> = (0..count)
        .map(|_| {
            let mut line = Vec::with_capacity(64);
            push_line(&mut rng, &mut line);
            line
        })
        .collect();
    for edit in 1..=u64::from(version) {
        let mut edit_rng = Rng::new(mix(mix(seed, file), edit));
        let at = edit_rng.below(count) as usize;
        let mut line = format!("// edit {edit} ").into_bytes();
        push_line(&mut edit_rng, &mut line);
        lines[at] = line;
    }
    lines.concat()
}

pub fn rewrite_line(old: &[u8], pick: u64, text: &str) -> Vec<u8> {
    let lines: Vec<&[u8]> = old.split_inclusive(|byte| *byte == b'\n').collect();
    assert!(!lines.is_empty(), "synthetic files have lines");
    let at = (pick % lines.len() as u64) as usize;
    let mut out = Vec::with_capacity(old.len() + text.len() + 1);
    for (index, line) in lines.iter().enumerate() {
        if index == at {
            out.extend_from_slice(text.as_bytes());
            out.push(b'\n');
        } else {
            out.extend_from_slice(line);
        }
    }
    out
}

#[derive(Debug, Clone)]
pub struct Step {
    pub message: String,
    pub time_ms: u64,
    pub files: Vec<(String, Vec<u8>)>,
}

pub struct Synth {
    pub seed: u64,
    pub files: u64,
    versions: Vec<u32>,
}

impl Synth {
    pub fn new(seed: u64, files: u64) -> Synth {
        assert!(files >= FILES_MIN, "at least {FILES_MIN} files");
        Synth {
            seed,
            files,
            versions: vec![0; files as usize],
        }
    }

    pub fn import_steps(&self) -> u64 {
        self.files.div_ceil(IMPORT_BATCH_FILES)
    }

    pub fn import_step(&self, index: u64) -> Step {
        let start = index * IMPORT_BATCH_FILES;
        let end = (start + IMPORT_BATCH_FILES).min(self.files);
        assert!(start < end);
        let mut files: Vec<(String, Vec<u8>)> = (start..end)
            .map(|file| (path(self.seed, file), content(self.seed, file, 0)))
            .collect();
        files.sort();
        Step {
            message: format!("import files {start}..{end}"),
            time_ms: TIME_BASE_MS + index,
            files,
        }
    }

    pub fn history_step(&mut self, step: u64) -> Step {
        let mut rng = Rng::new(mix(self.seed ^ HISTORY_SALT, step));
        let count = 1 + rng.below(5);
        let mut chosen = BTreeSet::new();
        while (chosen.len() as u64) < count {
            chosen.insert(RESERVED_FILES + rng.below(self.files - RESERVED_FILES));
        }
        let chosen: Vec<u64> = chosen.into_iter().collect();
        self.edit(
            &chosen,
            format!("step {step}: edit {count} files"),
            TIME_BASE_MS + 1_000_000 + step * 1000,
        )
    }

    pub fn change_step(&mut self) -> Step {
        let reserved: Vec<u64> = (0..RESERVED_FILES).collect();
        self.edit(
            &reserved,
            "change: edit the three reserved files".to_string(),
            TIME_BASE_MS + 999_999,
        )
    }

    fn edit(&mut self, files: &[u64], message: String, time_ms: u64) -> Step {
        let mut out: Vec<(String, Vec<u8>)> = files
            .iter()
            .map(|&file| {
                self.versions[file as usize] += 1;
                (path(self.seed, file), content(self.seed, file, self.versions[file as usize]))
            })
            .collect();
        out.sort();
        Step {
            message,
            time_ms,
            files: out,
        }
    }
}

pub enum Event {
    Main(Step),
    Change(Step),
    Upstream(u64),
}

#[derive(Debug, Clone)]
pub struct Plan {
    pub seed: u64,
    pub files: u64,
    pub history: u64,
    pub marks: Vec<u64>,
}

impl Plan {
    pub fn upstream(&self) -> u64 {
        self.marks.iter().copied().max().unwrap_or(0)
    }

    pub fn main_steps(&self) -> u64 {
        self.files.div_ceil(IMPORT_BATCH_FILES) + self.history + self.upstream()
    }

    pub fn run(&self, visit: &mut dyn FnMut(Event) -> Fallible<()>) -> Fallible<()> {
        let mut synth = Synth::new(self.seed, self.files);
        for index in 0..synth.import_steps() {
            visit(Event::Main(synth.import_step(index)))?;
        }
        for step in 0..self.history {
            visit(Event::Main(synth.history_step(step)))?;
        }
        if self.marks.is_empty() {
            return Ok(());
        }
        visit(Event::Change(synth.change_step()))?;
        for upstream in 1..=self.upstream() {
            visit(Event::Main(synth.history_step(self.history + upstream - 1)))?;
            if self.marks.contains(&upstream) {
                visit(Event::Upstream(upstream))?;
            }
        }
        Ok(())
    }
}
