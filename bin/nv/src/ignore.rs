use crate::error::{NvError, io_at};
use std::path::Path;

pub const IGNORE_FILE_BYTES_MAX: u64 = 1024 * 1024;

#[derive(Debug, Clone)]
struct Rule {
    base: String,
    pattern: String,
    negated: bool,
    dir_only: bool,
    anchored: bool,
}

#[derive(Debug, Default)]
pub struct IgnoreStack {
    rules: Vec<Rule>,
}

impl IgnoreStack {
    pub fn new() -> IgnoreStack {
        IgnoreStack { rules: Vec::new() }
    }

    pub fn checkpoint(&self) -> usize {
        self.rules.len()
    }

    pub fn restore(&mut self, checkpoint: usize) {
        assert!(checkpoint <= self.rules.len());
        self.rules.truncate(checkpoint);
    }

    pub fn push_directory(&mut self, directory: &Path, relative_base: &str) -> Result<(), NvError> {
        for filename in [".gitignore", ".nvignore"] {
            let file_path = directory.join(filename);
            let metadata = match std::fs::symlink_metadata(&file_path) {
                Ok(metadata) if metadata.is_file() => metadata,
                Ok(_) => continue,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(io_at("stat", &file_path)(error)),
            };
            if metadata.len() > IGNORE_FILE_BYTES_MAX {
                return Err(NvError::Full {
                    bound: "ignore_file_bytes_max",
                    value: IGNORE_FILE_BYTES_MAX,
                });
            }
            let bytes = std::fs::read(&file_path).map_err(io_at("read", &file_path))?;
            let text = String::from_utf8_lossy(&bytes);
            self.parse_rules(relative_base, &text);
        }
        Ok(())
    }

    fn parse_rules(&mut self, base: &str, text: &str) {
        for raw_line in text.lines() {
            let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
            let line = trim_trailing_unescaped_spaces(line);
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let (negated, rest) = if let Some(stripped) = line.strip_prefix('!') {
                (true, stripped)
            } else {
                (false, line)
            };
            let rest = if let Some(stripped) = rest.strip_prefix(r"\#") {
                format!("#{stripped}")
            } else if let Some(stripped) = rest.strip_prefix(r"\!") {
                format!("!{stripped}")
            } else {
                rest.to_string()
            };
            let (dir_only, rest) = if rest.ends_with('/') && !rest.ends_with(r"\/") {
                (true, rest[..rest.len() - 1].to_string())
            } else {
                (false, rest)
            };
            if rest.is_empty() {
                continue;
            }
            let (anchored, pattern) = if let Some(stripped) = rest.strip_prefix('/') {
                (true, stripped.to_string())
            } else if rest.contains('/') {
                (true, rest)
            } else {
                (false, rest)
            };
            if pattern.is_empty() {
                continue;
            }
            self.rules.push(Rule {
                base: base.to_string(),
                pattern,
                negated,
                dir_only,
                anchored,
            });
        }
    }

    pub fn is_ignored(&self, relative_path: &str, is_dir: bool) -> bool {
        let mut ignored = false;
        for rule in &self.rules {
            if rule_matches(rule, relative_path, is_dir) {
                ignored = !rule.negated;
            }
        }
        ignored
    }
}

fn trim_trailing_unescaped_spaces(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1] == b' ' {
        let mut backslashes = 0usize;
        let mut cursor = end - 1;
        while cursor > 0 && bytes[cursor - 1] == b'\\' {
            backslashes += 1;
            cursor -= 1;
        }
        if backslashes % 2 == 1 {
            break;
        }
        end -= 1;
    }
    &line[..end]
}

fn rule_matches(rule: &Rule, relative_path: &str, is_dir: bool) -> bool {
    if rule.dir_only && !is_dir {
        return false;
    }
    let sub_path = if rule.base.is_empty() {
        relative_path
    } else {
        let Some(rest) = relative_path.strip_prefix(&rule.base) else {
            return false;
        };
        let Some(rest) = rest.strip_prefix('/') else {
            return false;
        };
        rest
    };
    if rule.anchored {
        glob_path_match(&rule.pattern, sub_path)
    } else {
        let basename = sub_path.rsplit('/').next().unwrap_or(sub_path);
        glob_segment_match(&rule.pattern, basename)
    }
}

fn glob_path_match(pattern: &str, path: &str) -> bool {
    let pat_segs: Vec<&str> = pattern.split('/').collect();
    let txt_segs: Vec<&str> = path.split('/').collect();
    let p_len = pat_segs.len();
    let t_len = txt_segs.len();
    let mut dp = vec![vec![false; t_len + 1]; p_len + 1];
    dp[0][0] = true;
    for pi in 0..p_len {
        let pat = pat_segs[pi];
        let trailing_double_star = pat == "**" && pi + 1 == p_len && p_len > 1;
        if pat == "**" {
            for ti in 0..=t_len {
                if dp[pi][ti] {
                    if !trailing_double_star {
                        dp[pi + 1][ti] = true;
                    }
                    dp[pi + 1][(ti + 1)..=t_len].fill(true);
                }
            }
        } else {
            for ti in 0..t_len {
                if dp[pi][ti] && glob_segment_match(pat, txt_segs[ti]) {
                    dp[pi + 1][ti + 1] = true;
                }
            }
        }
    }
    dp[p_len][t_len]
}

fn glob_segment_match(pattern: &str, text: &str) -> bool {
    let pat: Vec<char> = pattern.chars().collect();
    let txt: Vec<char> = text.chars().collect();
    let mut p_idx = 0usize;
    let mut t_idx = 0usize;
    let mut star_p: Option<usize> = None;
    let mut star_t = 0usize;
    while t_idx < txt.len() {
        if p_idx < pat.len() {
            match pat[p_idx] {
                '*' => {
                    star_p = Some(p_idx);
                    star_t = t_idx;
                    p_idx += 1;
                    continue;
                }
                '?' => {
                    p_idx += 1;
                    t_idx += 1;
                    continue;
                }
                '\\' if p_idx + 1 < pat.len() => {
                    if pat[p_idx + 1] == txt[t_idx] {
                        p_idx += 2;
                        t_idx += 1;
                        continue;
                    }
                }
                '[' => {
                    if let Some((matched, next_p)) = match_class(&pat, p_idx + 1, txt[t_idx])
                        && matched
                    {
                        p_idx = next_p;
                        t_idx += 1;
                        continue;
                    }
                }
                ch if ch == txt[t_idx] => {
                    p_idx += 1;
                    t_idx += 1;
                    continue;
                }
                _ => {}
            }
        }
        if let Some(sp) = star_p {
            star_t += 1;
            t_idx = star_t;
            p_idx = sp + 1;
        } else {
            return false;
        }
    }
    while p_idx < pat.len() && pat[p_idx] == '*' {
        p_idx += 1;
    }
    p_idx == pat.len()
}

fn match_class(pat: &[char], mut idx: usize, ch: char) -> Option<(bool, usize)> {
    if idx >= pat.len() {
        return None;
    }
    let negated = pat[idx] == '!' || pat[idx] == '^';
    if negated {
        idx += 1;
    }
    let mut matched = false;
    let start = idx;
    while idx < pat.len() {
        if pat[idx] == ']' && idx > start {
            return Some((if negated { !matched } else { matched }, idx + 1));
        }
        let c = if pat[idx] == '\\' && idx + 1 < pat.len() {
            idx += 1;
            pat[idx]
        } else {
            pat[idx]
        };
        if idx + 2 < pat.len() && pat[idx + 1] == '-' && pat[idx + 2] != ']' {
            idx += 2;
            let end = if pat[idx] == '\\' && idx + 1 < pat.len() {
                idx += 1;
                pat[idx]
            } else {
                pat[idx]
            };
            if c <= ch && ch <= end {
                matched = true;
            }
        } else if c == ch {
            matched = true;
        }
        idx += 1;
    }
    None
}
