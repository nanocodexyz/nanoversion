use crate::error::{NvError, io, state};
use nanoversion_core::{Hash, Kind, Namespace, Path};
use std::collections::BTreeMap;
use std::path::PathBuf;

pub const STATE_DIRECTORY: &str = ".nv";
pub const CACHE_BYTES_MAX_DEFAULT: u64 = 256 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct State {
    pub server: String,
    pub objects: String,
    pub ref_name: String,
    pub base: Option<Hash>,
    pub pending: Vec<Hash>,
    pub sparse: Vec<String>,
    pub cache_bytes_max: u64,
}

fn hash_text(text: &str) -> Result<Hash, NvError> {
    Hash::from_hex(text).map_err(|error| state(format!("bad hash {text:?} in state: {error:?}")))
}

impl State {
    pub fn head(&self) -> Option<Hash> {
        self.pending.last().copied().or(self.base)
    }

    pub fn in_sparse(&self, path: &str) -> bool {
        self.sparse.is_empty()
            || self
                .sparse
                .iter()
                .any(|directory| path == directory || path.starts_with(&format!("{directory}/")))
    }

    pub fn wants_directory(&self, path: &str) -> bool {
        path.is_empty() || self.in_sparse(path) || self.sparse.iter().any(|directory| directory.starts_with(&format!("{path}/")))
    }

    pub fn encode(&self) -> String {
        let mut out = format!("server {}\nobjects {}\nref {}\n", self.server, self.objects, self.ref_name);
        if let Some(base) = self.base {
            out.push_str(&format!("base {base}\n"));
        }
        for pending in &self.pending {
            out.push_str(&format!("pending {pending}\n"));
        }
        for directory in &self.sparse {
            out.push_str(&format!("sparse {directory}\n"));
        }
        out.push_str(&format!("cache-bytes-max {}\n", self.cache_bytes_max));
        out
    }

    pub fn decode(text: &str) -> Result<State, NvError> {
        let mut state_out = State {
            server: String::new(),
            objects: String::new(),
            ref_name: String::new(),
            base: None,
            pending: Vec::new(),
            sparse: Vec::new(),
            cache_bytes_max: CACHE_BYTES_MAX_DEFAULT,
        };
        for line in text.lines() {
            let (key, value) = line.split_once(' ').ok_or_else(|| state(format!("bad state line {line:?}")))?;
            match key {
                "server" => state_out.server = value.to_string(),
                "objects" => state_out.objects = value.to_string(),
                "ref" => state_out.ref_name = value.to_string(),
                "base" => state_out.base = Some(hash_text(value)?),
                "pending" => state_out.pending.push(hash_text(value)?),
                "sparse" => state_out.sparse.push(value.to_string()),
                "cache-bytes-max" => {
                    state_out.cache_bytes_max = value.parse().map_err(|_| state(format!("bad cache-bytes-max {value:?}")))?;
                }
                _ => return Err(state(format!("unknown state key {key:?}"))),
            }
        }
        if state_out.server.is_empty() || state_out.ref_name.is_empty() {
            return Err(state("state names no server or ref"));
        }
        Ok(state_out)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tracked {
    pub kind: Kind,
    pub blob: Hash,
    pub bytes: u64,
    pub mtime_ns: u128,
}

pub type Index = BTreeMap<Path, Tracked>;

fn kind_name(kind: Kind) -> &'static str {
    match kind {
        Kind::File => "file",
        Kind::Executable => "exec",
        Kind::Symlink => "link",
    }
}

pub fn kind_parse(text: &str) -> Option<Kind> {
    match text {
        "file" => Some(Kind::File),
        "exec" => Some(Kind::Executable),
        "link" => Some(Kind::Symlink),
        _ => None,
    }
}

const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

fn push_hex(out: &mut Vec<u8>, hash: &Hash) {
    for &byte in &hash.0 {
        out.push(HEX_DIGITS[(byte >> 4) as usize]);
        out.push(HEX_DIGITS[(byte & 0x0f) as usize]);
    }
}

fn push_u128(out: &mut Vec<u8>, mut value: u128) {
    let mut digits = [0u8; 40];
    let mut cursor = digits.len();
    loop {
        cursor -= 1;
        digits[cursor] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    out.extend_from_slice(&digits[cursor..]);
}

pub fn encode_index_entries<'a>(entries: impl ExactSizeIterator<Item = (&'a Path, &'a Tracked)>) -> Vec<u8> {
    let mut out = Vec::with_capacity(entries.len() * 112);
    for (path, tracked) in entries {
        assert!(!path.as_str().contains('\n'), "indexed paths have no newline");
        push_hex(&mut out, &tracked.blob);
        out.push(b' ');
        out.extend_from_slice(kind_name(tracked.kind).as_bytes());
        out.push(b' ');
        push_u128(&mut out, u128::from(tracked.bytes));
        out.push(b' ');
        push_u128(&mut out, tracked.mtime_ns);
        out.push(b' ');
        out.extend_from_slice(path.as_str().as_bytes());
        out.push(b'\n');
    }
    out
}

pub fn encode_index(index: &Index) -> Vec<u8> {
    encode_index_entries(index.iter())
}

pub fn decode_index(text: &str) -> Result<Index, NvError> {
    let mut index = Index::new();
    for line in text.lines() {
        let parts: Vec<&str> = line.splitn(5, ' ').collect();
        let [blob, kind, bytes, mtime_ns, path] = parts[..] else {
            return Err(state(format!("bad index line {line:?}")));
        };
        let tracked = Tracked {
            kind: kind_parse(kind).ok_or_else(|| state(format!("bad kind {kind:?}")))?,
            blob: hash_text(blob)?,
            bytes: bytes.parse().map_err(|_| state("bad index size"))?,
            mtime_ns: mtime_ns.parse().map_err(|_| state("bad index mtime"))?,
        };
        let path = Path::new(path).map_err(|error| state(format!("bad index path: {error:?}")))?;
        index.insert(path, tracked);
    }
    Ok(index)
}

pub struct ObjectCache {
    root: PathBuf,
    bytes_max: u64,
    bytes_used: Option<u64>,
}

impl ObjectCache {
    pub fn new(root: PathBuf, bytes_max: u64) -> ObjectCache {
        ObjectCache {
            root,
            bytes_max,
            bytes_used: None,
        }
    }

    fn path(&self, namespace: Namespace, key: &Hash) -> PathBuf {
        self.root.join(namespace.prefix()).join(key.to_hex())
    }

    pub fn get(&self, namespace: Namespace, key: &Hash) -> Option<Vec<u8>> {
        let path = self.path(namespace, key);
        let bytes = std::fs::read(&path).ok()?;
        if nanoversion_protocol::verify(namespace, key, &bytes).is_err() {
            let _ = std::fs::remove_file(&path);
            return None;
        }
        Some(bytes)
    }

    fn files(&self) -> Vec<(PathBuf, u64)> {
        let mut files = Vec::new();
        let Ok(directories) = std::fs::read_dir(&self.root) else {
            return files;
        };
        for directory in directories.flatten() {
            for file in std::fs::read_dir(directory.path()).into_iter().flatten().flatten() {
                let bytes = file.metadata().map_or(0, |metadata| metadata.len());
                files.push((file.path(), bytes));
            }
        }
        files.sort();
        files
    }

    pub fn put(&mut self, namespace: Namespace, key: &Hash, bytes: &[u8]) -> Result<(), NvError> {
        let bytes_new = bytes.len() as u64;
        if bytes_new > self.bytes_max {
            return Ok(());
        }
        let mut bytes_used = match self.bytes_used {
            Some(bytes_used) => bytes_used,
            None => self.files().iter().map(|(_, bytes)| bytes).sum(),
        };
        if bytes_used + bytes_new > self.bytes_max {
            for (path, file_bytes) in self.files() {
                if bytes_used + bytes_new <= self.bytes_max {
                    break;
                }
                std::fs::remove_file(&path).map_err(io(format!("evict {}", path.display())))?;
                bytes_used = bytes_used.saturating_sub(file_bytes);
            }
        }
        self.bytes_used = Some(bytes_used + bytes_new);
        let path = self.path(namespace, key);
        let directory = path.parent().expect("cache path has a namespace directory");
        std::fs::create_dir_all(directory).map_err(io(format!("create {}", directory.display())))?;
        let temporary = self.root.join(format!("tmp-{}", key.to_hex()));
        std::fs::write(&temporary, bytes).map_err(io("write cache object"))?;
        std::fs::rename(&temporary, &path).map_err(io("rename cache object"))
    }
}
