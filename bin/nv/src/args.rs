use crate::error::NvError;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Default)]
pub struct ParsedArgs {
    pub positional: Vec<String>,
    pub values: BTreeMap<String, String>,
    pub multi: BTreeMap<String, Vec<String>>,
    pub switches: BTreeSet<String>,
}

const SWITCH_FLAGS: &[&str] = &[
    "json",
    "stat",
    "no-land",
    "no-push",
    "recursive",
    "create",
    "hard",
    "help",
    "ignore-case",
    "ours",
    "theirs",
];
const MULTI_FLAGS: &[&str] = &["put", "exec", "link", "delete"];
const VALUE_FLAGS: &[&str] = &[
    "sparse",
    "ref",
    "objects",
    "cache-bytes-max",
    "server",
    "limit",
    "rev",
    "parent",
    "from",
    "onto",
    "land",
    "m",
    "message",
];

fn normalize_flag(raw: &str) -> Option<&'static str> {
    match raw {
        "-r" | "--recursive" => Some("recursive"),
        "-c" | "--create" => Some("create"),
        "-m" | "--message" => Some("m"),
        "-h" | "--help" => Some("help"),
        "-i" | "--ignore-case" => Some("ignore-case"),
        _ => {
            let name = raw.strip_prefix("--")?;
            SWITCH_FLAGS
                .iter()
                .chain(MULTI_FLAGS.iter())
                .chain(VALUE_FLAGS.iter())
                .copied()
                .find(|known| *known == name)
        }
    }
}

fn is_switch(name: &str) -> bool {
    SWITCH_FLAGS.contains(&name)
}

fn is_multi(name: &str) -> bool {
    MULTI_FLAGS.contains(&name)
}

pub fn parse(args: &[String]) -> Result<ParsedArgs, NvError> {
    let mut parsed = ParsedArgs::default();
    let mut index = 0usize;
    let mut positional_only = false;
    while index < args.len() {
        let arg = &args[index];
        index += 1;
        if positional_only {
            parsed.positional.push(arg.clone());
            continue;
        }
        if arg == "--" {
            positional_only = true;
            continue;
        }
        if arg.starts_with('-') && arg.len() > 1 {
            let (flag_part, inline_value) = match arg.split_once('=') {
                Some((left, right)) => (left, Some(right.to_string())),
                None => (arg.as_str(), None),
            };
            let Some(name) = normalize_flag(flag_part) else {
                return Err(NvError::Usage(format!("unknown flag {flag_part:?}")));
            };
            if is_switch(name) {
                if inline_value.is_some() {
                    return Err(NvError::Usage(format!("--{name} does not take a value")));
                }
                parsed.switches.insert(name.to_string());
                continue;
            }
            let value = match inline_value {
                Some(value) => value,
                None => {
                    let next = args
                        .get(index)
                        .ok_or_else(|| NvError::Usage(format!("{flag_part} needs a value")))?;
                    index += 1;
                    next.clone()
                }
            };
            if is_multi(name) {
                parsed.multi.entry(name.to_string()).or_default().push(value);
            } else {
                parsed.values.insert(name.to_string(), value);
            }
        } else {
            parsed.positional.push(arg.clone());
        }
    }
    Ok(parsed)
}

impl ParsedArgs {
    pub fn has(&self, name: &str) -> bool {
        self.switches.contains(name)
    }

    pub fn json(&self) -> bool {
        self.has("json")
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.values.get(name).map(String::as_str)
    }

    pub fn require(&self, name: &str, usage: &str) -> Result<&str, NvError> {
        self.get(name)
            .ok_or_else(|| NvError::Usage(format!("-{name} is required\n{usage}")))
    }

    pub fn number(&self, name: &str, default: u64) -> Result<u64, NvError> {
        match self.get(name) {
            Some(text) => text
                .parse()
                .map_err(|_| NvError::Usage(format!("--{name} {text:?} is not a number"))),
            None => Ok(default),
        }
    }

    pub fn list(&self, name: &str) -> &[String] {
        self.multi.get(name).map_or(&[], Vec::as_slice)
    }
}
