use super::{FILE_NAME_BYTES_MAX, LogStore, REF_FILE_BYTES, checksum, escape, unavailable, unescape};

pub const REF_READ_ATTEMPTS: u64 = 8;
use crate::{StoreCanary, check_ref_name};
use nanoversion_core::{Hash, RefStore, StoreError};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::ErrorKind;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

impl LogStore {
    fn ref_path(&self, name: &str) -> Result<PathBuf, StoreError> {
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
        Ok(self.root.join("refs").join(escaped))
    }

    fn lock_ref(&self, file: &File, path: &Path, exclusive: bool) -> Result<(), StoreError> {
        let started = Instant::now();
        loop {
            let attempt = match exclusive {
                true => file.try_lock(),
                false => file.try_lock_shared(),
            };
            match attempt {
                Ok(()) => return Ok(()),
                Err(TryLockError::WouldBlock) => {}
                Err(TryLockError::Error(error)) => return Err(unavailable("lock", path, &error)),
            }
            if started.elapsed() >= Duration::from_millis(self.config.ref_lock_wait_ms) {
                return Err(StoreError::Timeout {
                    what: format!("{} held past ref_lock_wait_ms {}", path.display(), self.config.ref_lock_wait_ms),
                });
            }
            std::thread::sleep(Duration::from_millis(self.config.ref_lock_poll_ms));
        }
    }

    fn read_ref(&self, file: &File, path: &Path) -> Result<Option<Hash>, StoreError> {
        let mut bytes = [0u8; REF_FILE_BYTES as usize];
        let length = file.read_at(&mut bytes, 0).map_err(|error| unavailable("read", path, &error))?;
        if length == 0 {
            return Ok(None);
        }
        let stored = u64::from_le_bytes(bytes[32..].try_into().expect("8 checksum bytes"));
        if length as u64 != REF_FILE_BYTES || checksum(&[&bytes[..32]]) != stored {
            return Err(StoreError::Protocol {
                what: format!("{} is not a ref record", path.display()),
            });
        }
        Ok(Some(Hash(bytes[..32].try_into().expect("32 hash bytes"))))
    }

    fn read_ref_path(&self, path: &Path) -> Result<Option<Hash>, StoreError> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(unavailable("open", path, &error)),
        };
        for _ in 1..REF_READ_ATTEMPTS {
            if let Ok(found) = self.read_ref(&file, path) {
                return Ok(found);
            }
            std::thread::yield_now();
        }
        self.read_ref(&file, path)
    }
}

impl RefStore for LogStore {
    fn get_ref(&self, name: &str) -> Result<Option<Hash>, StoreError> {
        self.read_ref_path(&self.ref_path(name)?)
    }

    fn compare_and_swap(&self, name: &str, expected: Option<Hash>, new: Hash) -> Result<bool, StoreError> {
        let path = self.ref_path(name)?;
        self.sync_objects()?;
        let file = {
            let _local = self.refs.lock().expect("log refs lock");
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(&path)
                .map_err(|error| unavailable("open", &path, &error))?;
            self.lock_ref(&file, &path, true)?;
            if self.read_ref(&file, &path)? != expected && self.config.canary != StoreCanary::LogCasIgnoresExpected {
                return Ok(false);
            }
            let mut record = new.0.to_vec();
            record.extend_from_slice(&checksum(&[&new.0]).to_le_bytes());
            file.write_all_at(&record, 0).map_err(|error| unavailable("write", &path, &error))?;
            file.unlock().map_err(|error| unavailable("unlock", &path, &error))?;
            file
        };
        if self.config.sync_writes {
            file.sync_data().map_err(|error| unavailable("sync", &path, &error))?;
        }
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
            if let Some(hash) = self.read_ref_path(&entry.path())? {
                refs.push((name, hash));
            }
        }
        refs.sort();
        Ok(refs)
    }
}
