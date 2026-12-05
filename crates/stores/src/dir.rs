use crate::{Config, check_ref_name, crypto};
use nanoversion_core::{Hash, Namespace, ObjectStore, RefStore, StoreError};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

pub const FILE_NAME_BYTES_MAX: usize = 255;
const INSTANCE_BYTES: usize = 8;

pub struct DirStore {
    root: PathBuf,
    config: Config,
    instance: String,
    temp_counter: AtomicU64,
}

enum Placement {
    Create,
    Replace,
}

struct LockGuard {
    path: PathBuf,
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

impl DirStore {
    pub fn open(root: &Path, config: Config) -> Result<DirStore, StoreError> {
        for directory in ["tmp", "refs", "locks"] {
            let path = root.join(directory);
            fs::create_dir_all(&path).map_err(|error| unavailable("create", &path, &error))?;
        }
        let mut instance = [0u8; INSTANCE_BYTES];
        crypto::random_bytes(&mut instance).map_err(|error| unavailable("read", Path::new("/dev/urandom"), &error))?;
        Ok(DirStore {
            root: root.to_path_buf(),
            config,
            instance: crypto::hex(&instance),
            temp_counter: AtomicU64::new(0),
        })
    }

    fn object_path(&self, namespace: Namespace, key: &Hash) -> PathBuf {
        let hex = key.to_hex();
        self.root.join(namespace.prefix()).join(&hex[..2]).join(hex)
    }

    fn ref_file_name(&self, name: &str) -> Result<String, StoreError> {
        check_ref_name(name, &self.config)?;
        let escaped = escape(name);
        if escaped.len() > FILE_NAME_BYTES_MAX {
            return Err(StoreError::Protocol {
                what: format!(
                    "escaped ref name of {} bytes over FILE_NAME_BYTES_MAX {FILE_NAME_BYTES_MAX}",
                    escaped.len()
                ),
            });
        }
        Ok(escaped)
    }

    fn write_temp(&self, bytes: &[u8]) -> Result<PathBuf, StoreError> {
        let counter = self.temp_counter.fetch_add(1, Ordering::Relaxed);
        let path = self
            .root
            .join("tmp")
            .join(format!("{}-{}-{counter}", self.instance, std::process::id()));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map_err(|error| unavailable("create", &path, &error))?;
        file.write_all(bytes).map_err(|error| unavailable("write", &path, &error))?;
        file.sync_all().map_err(|error| unavailable("sync", &path, &error))?;
        Ok(path)
    }

    fn place(&self, bytes: &[u8], target: &Path, placement: Placement) -> Result<bool, StoreError> {
        let temp = self.write_temp(bytes)?;
        let parent = target.parent().expect("store paths have a parent");
        let mut attempt = place_once(&temp, target, &placement);
        if matches!(&attempt, Err(error) if error.kind() == ErrorKind::NotFound) {
            fs::create_dir_all(parent).map_err(|error| unavailable("create", parent, &error))?;
            attempt = place_once(&temp, target, &placement);
        }
        let placed = match attempt {
            Ok(()) => true,
            Err(error) if error.kind() == ErrorKind::AlreadyExists => false,
            Err(error) => {
                let _ = fs::remove_file(&temp);
                return Err(unavailable("place", target, &error));
            }
        };
        if matches!(placement, Placement::Create) {
            let _ = fs::remove_file(&temp);
        }
        sync_directory(parent)?;
        Ok(placed)
    }

    fn read_bounded(&self, path: &Path) -> Result<Option<Vec<u8>>, StoreError> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(unavailable("open", path, &error)),
        };
        let mut bytes = Vec::new();
        file.take(self.config.object_bytes_max + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| unavailable("read", path, &error))?;
        if bytes.len() as u64 > self.config.object_bytes_max {
            return Err(StoreError::Protocol {
                what: format!("{} over object_bytes_max {}", path.display(), self.config.object_bytes_max),
            });
        }
        Ok(Some(bytes))
    }

    fn lock(&self, file_name: &str) -> Result<LockGuard, StoreError> {
        let path = self.root.join("locks").join(file_name);
        let started = Instant::now();
        loop {
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(_) => return Ok(LockGuard { path }),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
                Err(error) => return Err(unavailable("lock", &path, &error)),
            }
            if started.elapsed() >= Duration::from_millis(self.config.ref_lock_wait_ms) {
                return Err(StoreError::Timeout {
                    what: format!("{} held past ref_lock_wait_ms {}", path.display(), self.config.ref_lock_wait_ms),
                });
            }
            std::thread::sleep(Duration::from_millis(self.config.ref_lock_poll_ms));
        }
    }

    fn read_ref_file(&self, file_name: &str) -> Result<Option<Hash>, StoreError> {
        let path = self.root.join("refs").join(file_name);
        let Some(bytes) = self.read_bounded(&path)? else {
            return Ok(None);
        };
        let text = std::str::from_utf8(&bytes).unwrap_or_default();
        let hash = Hash::from_hex(text.trim_end_matches('\n')).map_err(|_| StoreError::Protocol {
            what: format!("{} is not a hex hash", path.display()),
        })?;
        Ok(Some(hash))
    }
}

impl ObjectStore for DirStore {
    fn put(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) -> Result<(), StoreError> {
        let path = self.object_path(namespace, key);
        let existing = match self.read_bounded(&path)? {
            Some(existing) => Some(existing),
            None if self.place(bytes, &path, Placement::Create)? => return Ok(()),
            None => self.read_bounded(&path)?,
        };
        match existing {
            Some(existing) if existing == bytes => Ok(()),
            _ => Err(StoreError::Corrupt { namespace, key: *key }),
        }
    }
    fn get(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        self.read_bounded(&self.object_path(namespace, key))
    }
}

impl RefStore for DirStore {
    fn get_ref(&self, name: &str) -> Result<Option<Hash>, StoreError> {
        self.read_ref_file(&self.ref_file_name(name)?)
    }
    fn compare_and_swap(&self, name: &str, expected: Option<Hash>, new: Hash) -> Result<bool, StoreError> {
        let file_name = self.ref_file_name(name)?;
        let _guard = self.lock(&file_name)?;
        if self.read_ref_file(&file_name)? != expected {
            return Ok(false);
        }
        let path = self.root.join("refs").join(&file_name);
        let placed = self.place(format!("{}\n", new.to_hex()).as_bytes(), &path, Placement::Replace)?;
        assert!(placed, "rename replaces the ref file");
        Ok(true)
    }
    fn list_refs(&self, prefix: &str) -> Result<Vec<(String, Hash)>, StoreError> {
        let directory = self.root.join("refs");
        let entries = fs::read_dir(&directory).map_err(|error| unavailable("list", &directory, &error))?;
        let mut refs = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|error| unavailable("list", &directory, &error))?;
            let file_name = entry.file_name().to_string_lossy().into_owned();
            let name = unescape(&file_name).ok_or_else(|| StoreError::Protocol {
                what: format!("{} is not an escaped ref name", entry.path().display()),
            })?;
            if !name.starts_with(prefix) {
                continue;
            }
            if refs.len() as u64 >= self.config.refs_listed_max {
                return Err(StoreError::Protocol {
                    what: format!("refs under {prefix:?} over refs_listed_max {}", self.config.refs_listed_max),
                });
            }
            if let Some(hash) = self.read_ref_file(&file_name)? {
                refs.push((name, hash));
            }
        }
        refs.sort();
        Ok(refs)
    }
}

fn place_once(temp: &Path, target: &Path, placement: &Placement) -> std::io::Result<()> {
    match placement {
        Placement::Create => fs::hard_link(temp, target),
        Placement::Replace => fs::rename(temp, target),
    }
}

fn sync_directory(path: &Path) -> Result<(), StoreError> {
    let directory = File::open(path).map_err(|error| unavailable("open", path, &error))?;
    directory.sync_all().map_err(|error| unavailable("sync", path, &error))
}

fn unavailable(operation: &str, path: &Path, error: &std::io::Error) -> StoreError {
    if matches!(error.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) {
        return StoreError::Timeout {
            what: format!("{operation} {}: {error}", path.display()),
        };
    }
    StoreError::Unavailable {
        what: format!("{operation} {}: {error}", path.display()),
    }
}

pub(crate) fn escape(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_' {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

pub(crate) fn unescape(file_name: &str) -> Option<String> {
    let bytes = file_name.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let pair = std::str::from_utf8(bytes.get(index + 1..index + 3)?).ok()?;
            out.push(u8::from_str_radix(pair, 16).ok()?);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}
