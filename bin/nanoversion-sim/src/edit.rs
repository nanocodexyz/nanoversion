use crate::prng::Prng;
use crate::reference::{self, File, Files};
use crate::sim::file;
use nanoversion_core::Kind;

pub const HOT_FILES: u64 = 3;
pub const TEXT_LINES_MAX: usize = 48;
pub const BINARY_BYTES_MAX: u64 = 256;

pub struct Editor<'a> {
    pub prng: &'a mut Prng,
    pub author: &'a str,
    pub token: u64,
    pub lines_made: u64,
}

impl Editor<'_> {
    fn line(&mut self) -> Vec<u8> {
        self.lines_made += 1;
        let accent = if self.prng.chance(100) {
            " \u{fc}n\u{ef}c\u{f6}d\u{e9}"
        } else {
            ""
        };
        format!("{} {}.{}{}\n", self.author, self.token, self.lines_made, accent).into_bytes()
    }

    pub fn new_text(&mut self) -> Vec<u8> {
        let count = self.prng.between(1, 12);
        let mut out = Vec::new();
        for _ in 0..count {
            out.extend(self.line());
        }
        out
    }

    pub fn edit_text(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut lines: Vec<Vec<u8>> = reference::lines(bytes).iter().map(|line| line.to_vec()).collect();
        let choice = if lines.len() > TEXT_LINES_MAX { 1 } else { self.prng.below(8) };
        if lines.is_empty() || choice <= 2 {
            let position = self.prng.index(lines.len() + 1);
            let count = self.prng.between(1, 3);
            for offset in 0..count as usize {
                let line = self.line();
                lines.insert(position + offset, line);
            }
        } else if choice <= 4 {
            let position = self.prng.index(lines.len());
            let count = (self.prng.between(1, 2) as usize).min(lines.len() - position);
            lines.drain(position..position + count);
        } else if choice <= 6 {
            let position = self.prng.index(lines.len());
            lines[position] = self.line();
        } else {
            let last = lines.last_mut().expect("lines not empty");
            if last.last() == Some(&b'\n') {
                last.pop();
            } else {
                last.push(b'\n');
            }
        }
        lines.concat()
    }

    pub fn binary(&mut self) -> Vec<u8> {
        let length = self.prng.between(1, BINARY_BYTES_MAX);
        let mut out: Vec<u8> = (0..length).map(|_| self.prng.below(256) as u8).collect();
        out[0] = 0;
        out
    }

    fn edit_or_create(&mut self, files: &mut Files, path: String, kind: Kind) {
        let bytes = match files.get(&path) {
            Some(file) if file.kind != Kind::Symlink && reference::is_text(&file.bytes) => self.edit_text(&file.bytes),
            _ => self.new_text(),
        };
        let kind = files
            .get(&path)
            .filter(|file| file.kind != Kind::Symlink)
            .map(|file| file.kind)
            .unwrap_or(kind);
        files.insert(path, file(kind, bytes));
    }

    fn pick(&mut self, files: &Files, filter: impl Fn(&File) -> bool) -> Option<String> {
        let candidates: Vec<&String> = files.iter().filter(|(_, file)| filter(file)).map(|(path, _)| path).collect();
        if candidates.is_empty() {
            return None;
        }
        Some(candidates[self.prng.index(candidates.len())].clone())
    }

    pub fn apply(&mut self, files: &mut Files, own: &str) {
        let text = |file: &File| file.kind != Kind::Symlink && reference::is_text(&file.bytes);
        match self.prng.below(100) {
            0..=34 => {
                let path = format!("hot/h{}.txt", self.prng.below(HOT_FILES));
                self.edit_or_create(files, path, Kind::File);
            }
            35..=54 => {
                let path = format!("{own}/n{}.txt", self.prng.below(4));
                self.edit_or_create(files, path, Kind::File);
            }
            55..=62 => {
                let (first, second, third) = (self.prng.below(3), self.prng.below(3), self.prng.below(3));
                let path = format!("deep/d{first}/d{second}/d{third}/f{}x{}.txt", self.token, self.lines_made);
                let bytes = self.new_text();
                files.insert(path, file(Kind::File, bytes));
            }
            63..=70 => {
                if files.len() > 6
                    && let Some(path) = self.pick(files, |_| true)
                {
                    files.remove(&path);
                }
            }
            71..=76 => {
                if let Some(path) = self.pick(files, text) {
                    let file = files.get_mut(&path).expect("picked");
                    file.kind = if file.kind == Kind::File { Kind::Executable } else { Kind::File };
                }
            }
            77..=82 => {
                let path = format!("links/l{}", self.prng.below(4));
                let target = format!("../hot/h{}.txt.{}", self.prng.below(HOT_FILES), self.token);
                files.insert(path, file(Kind::Symlink, target.into_bytes()));
            }
            83..=88 => {
                let path = format!("bin/b{}.dat", self.prng.below(4));
                let bytes = self.binary();
                files.insert(path, file(Kind::File, bytes));
            }
            _ => {
                if let Some(path) = self.pick(files, text) {
                    self.edit_or_create(files, path, Kind::File);
                }
            }
        }
    }

    pub fn break_shape(&mut self, files: &mut Files, replace: bool) {
        let Some(path) = self.pick(files, |_| true) else {
            return;
        };
        if replace {
            let directory = path.rfind('/').map(|slash| path[..slash].to_string());
            let prefix = directory.as_ref().map(|directory| format!("{directory}/"));
            files.retain(|name, _| *name != path && prefix.as_ref().is_none_or(|prefix| !name.starts_with(prefix.as_str())));
        }
        let file = file(Kind::File, self.new_text());
        match path.rfind('/') {
            Some(slash) if self.prng.chance(500) => {
                files.insert(path[..slash].to_string(), file);
            }
            _ => {
                files.insert(format!("{path}/x{}.txt", self.token), file);
            }
        }
    }
}
