use crate::error::{NvError, io, state};
use crate::state::{Index, ObjectCache, STATE_DIRECTORY, State, Tracked, decode_index, encode_index};
use nanoversion_core::{Change, EntryKind, Hash, Kind, Namespace, Path, Tree};
use nanoversion_protocol::{RemoteConfig, RemoteRepo};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::Metadata;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalState {
    Added,
    Modified,
    Deleted,
}

#[derive(Debug, Clone)]
pub struct LocalChange {
    pub path: Path,
    pub state: LocalState,
    pub current: Option<(Kind, Hash, u64, u128)>,
}

pub struct FileEntry {
    pub path: Path,
    pub kind: Kind,
    pub blob: Hash,
    pub bytes: u64,
}

pub struct Work {
    pub root: PathBuf,
    pub state: State,
    pub index: Index,
    pub server: RemoteRepo,
    pub objects: RemoteRepo,
    pub cache: ObjectCache,
    pub fetched_objects: u64,
    pub fetched_bytes: u64,
}

pub fn kind_of(metadata: &Metadata) -> Kind {
    if metadata.file_type().is_symlink() {
        Kind::Symlink
    } else if metadata.permissions().mode() & 0o111 != 0 {
        Kind::Executable
    } else {
        Kind::File
    }
}

pub fn mtime_ns(metadata: &Metadata) -> u128 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |duration| duration.as_nanos())
}

fn join(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_string()
    } else {
        format!("{prefix}/{name}")
    }
}

fn path_of(text: &str) -> Result<Path, NvError> {
    Path::new(text).map_err(|error| state(format!("path {text:?}: {error:?}")))
}

pub fn decode_tree(bytes: &[u8], entries_max: u64) -> Result<Tree, NvError> {
    Tree::decode(bytes, entries_max).ok_or_else(|| state("tree object does not decode"))
}

impl Work {
    pub fn create(root: PathBuf, state: State) -> Result<Work, NvError> {
        let server = RemoteRepo::connect(&state.server, RemoteConfig::standard())?;
        let objects = RemoteRepo::connect(&state.objects, RemoteConfig::standard())?;
        let cache = ObjectCache::new(root.join(STATE_DIRECTORY).join("objects"), state.cache_bytes_max);
        Ok(Work {
            root,
            state,
            index: Index::new(),
            server,
            objects,
            cache,
            fetched_objects: 0,
            fetched_bytes: 0,
        })
    }

    pub fn open() -> Result<Work, NvError> {
        let mut root = std::env::current_dir().map_err(io("current directory"))?;
        while !root.join(STATE_DIRECTORY).is_dir() {
            if !root.pop() {
                return Err(state("not inside an nv working copy (no .nv found)"));
            }
        }
        let directory = root.join(STATE_DIRECTORY);
        let state_text = std::fs::read_to_string(directory.join("state")).map_err(io("read .nv/state"))?;
        let index_text = std::fs::read_to_string(directory.join("index")).map_err(io("read .nv/index"))?;
        let mut work = Work::create(root, State::decode(&state_text)?)?;
        work.index = decode_index(&index_text)?;
        Ok(work)
    }

    pub fn save(&self) -> Result<(), NvError> {
        let directory = self.root.join(STATE_DIRECTORY);
        for (name, text) in [("index", encode_index(&self.index)), ("state", self.state.encode())] {
            let temporary = directory.join(format!("{name}.tmp"));
            std::fs::write(&temporary, text).map_err(io(format!("write .nv/{name}")))?;
            std::fs::rename(&temporary, directory.join(name)).map_err(io(format!("rename .nv/{name}")))?;
        }
        Ok(())
    }

    pub fn relative(&self, argument: &str) -> Result<Path, NvError> {
        let current = std::env::current_dir().map_err(io("current directory"))?;
        let inside = current
            .strip_prefix(&self.root)
            .map_err(|_| state("current directory outside the working copy"))?;
        let joined = inside.join(argument);
        let text = joined.to_str().ok_or_else(|| state("path is not utf-8"))?;
        let parts: Vec<&str> = text.split('/').filter(|part| !part.is_empty() && *part != ".").collect();
        path_of(&parts.join("/"))
    }

    pub fn fetch(&mut self, wants: &[(Namespace, Hash)], cached: bool) -> Result<Vec<Vec<u8>>, NvError> {
        let mut found: Vec<Option<Vec<u8>>> = wants.iter().map(|(namespace, key)| self.cache.get(*namespace, key)).collect();
        let missing: Vec<(Namespace, Hash)> = wants
            .iter()
            .zip(&found)
            .filter(|(_, hit)| hit.is_none())
            .map(|(want, _)| *want)
            .collect();
        let frames = self.objects.frames(&missing)?;
        let frame_bytes: usize = frames.iter().flatten().map(Vec::len).sum();
        self.fetched_bytes += frame_bytes as u64;
        let mut fetched = self.objects.unframer().decode_many(&self.objects, &missing, frames)?.into_iter();
        for (index, want) in wants.iter().enumerate() {
            if found[index].is_some() {
                continue;
            }
            let bytes = fetched
                .next()
                .expect("one answer per want")
                .ok_or(nanoversion_core::Refusal::Missing {
                    what: "object",
                    key: want.1,
                })?;
            self.fetched_objects += 1;
            if cached {
                self.cache.put(want.0, &want.1, &bytes)?;
            }
            found[index] = Some(bytes);
        }
        Ok(found.into_iter().map(|bytes| bytes.expect("every want found")).collect())
    }

    pub fn walk_trees(&mut self, root: Hash) -> Result<Vec<FileEntry>, NvError> {
        let entries_max = self.objects.limits().tree_entries_max;
        let mut files = Vec::new();
        let mut level: Vec<(String, Hash)> = vec![(String::new(), root)];
        while !level.is_empty() {
            let wants: Vec<(Namespace, Hash)> = level.iter().map(|(_, hash)| (Namespace::Tree, *hash)).collect();
            let trees = self.fetch(&wants, true)?;
            let mut next = Vec::new();
            for ((prefix, _), bytes) in level.iter().zip(trees) {
                for entry in decode_tree(&bytes, entries_max)?.entries {
                    let path = join(prefix, &entry.name);
                    match entry.kind {
                        EntryKind::Directory if self.state.wants_directory(&path) => next.push((path, entry.hash)),
                        EntryKind::Directory => {}
                        EntryKind::File(kind) if self.state.in_sparse(&path) => files.push(FileEntry {
                            path: path_of(&path)?,
                            kind,
                            blob: entry.hash,
                            bytes: entry.bytes,
                        }),
                        EntryKind::File(_) => {}
                    }
                }
            }
            level = next;
        }
        Ok(files)
    }

    pub fn write_files(&mut self, files: &[FileEntry]) -> Result<(), NvError> {
        let chunk = self.objects.limits().objects_wants_max.max(1) as usize;
        for group in files.chunks(chunk) {
            let unique: BTreeSet<Hash> = group.iter().map(|file| file.blob).collect();
            let wants: Vec<(Namespace, Hash)> = unique.iter().map(|hash| (Namespace::Blob, *hash)).collect();
            let blobs: BTreeMap<Hash, Vec<u8>> = unique.iter().copied().zip(self.fetch(&wants, false)?).collect();
            for file in group {
                let bytes = &blobs[&file.blob];
                if bytes.len() as u64 != file.bytes {
                    return Err(state(format!(
                        "{} is {} bytes in the tree but its blob holds {}",
                        file.path.as_str(),
                        file.bytes,
                        bytes.len()
                    )));
                }
                let mtime_ns = self.write_file(&file.path, file.kind, bytes)?;
                let tracked = Tracked {
                    kind: file.kind,
                    blob: file.blob,
                    bytes: bytes.len() as u64,
                    mtime_ns,
                };
                self.index.insert(file.path.clone(), tracked);
            }
        }
        Ok(())
    }

    fn write_file(&self, path: &Path, kind: Kind, bytes: &[u8]) -> Result<u128, NvError> {
        if path.as_str().contains('\n') {
            return Err(state(format!("path {:?} has a newline", path.as_str())));
        }
        let full = self.root.join(path.as_str());
        let parent = full.parent().expect("file has a parent directory");
        std::fs::create_dir_all(parent).map_err(io(format!("create {}", parent.display())))?;
        if let Ok(existing) = std::fs::symlink_metadata(&full) {
            if existing.is_dir() {
                std::fs::remove_dir(&full).map_err(io(format!("replace directory {}", full.display())))?;
            } else {
                std::fs::remove_file(&full).map_err(io(format!("replace {}", full.display())))?;
            }
        }
        if kind == Kind::Symlink {
            let target = std::str::from_utf8(bytes).map_err(|_| state(format!("symlink {} target is not utf-8", path.as_str())))?;
            std::os::unix::fs::symlink(target, &full).map_err(io(format!("symlink {}", full.display())))?;
        } else {
            let temporary = parent.join(format!(".nv-tmp-{}", Hash::of(path.as_str().as_bytes()).to_hex()));
            std::fs::write(&temporary, bytes).map_err(io(format!("write {}", temporary.display())))?;
            let mode = if kind == Kind::Executable { 0o755 } else { 0o644 };
            std::fs::set_permissions(&temporary, std::fs::Permissions::from_mode(mode)).map_err(io("set permissions"))?;
            std::fs::rename(&temporary, &full).map_err(io(format!("rename to {}", full.display())))?;
        }
        let metadata = std::fs::symlink_metadata(&full).map_err(io(format!("stat {}", full.display())))?;
        Ok(mtime_ns(&metadata))
    }

    fn remove_file(&mut self, path: &Path) -> Result<(), NvError> {
        let full = self.root.join(path.as_str());
        match std::fs::remove_file(&full) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(io(format!("remove {}", full.display()))(error)),
        }
        let mut parent = full.parent().map(PathBuf::from);
        while let Some(directory) = parent {
            if directory == self.root || std::fs::remove_dir(&directory).is_err() {
                break;
            }
            parent = directory.parent().map(PathBuf::from);
        }
        self.index.remove(path);
        Ok(())
    }

    pub fn apply(&mut self, changes: &[Change]) -> Result<(usize, usize), NvError> {
        let mut puts = Vec::new();
        let mut removed = 0;
        let selected: Vec<&Change> = changes
            .iter()
            .filter(|change| self.state.in_sparse(change.path().as_str()))
            .collect();
        for change in selected {
            match change {
                Change::Delete { path } => {
                    self.remove_file(path)?;
                    removed += 1;
                }
                Change::Put { path, kind, blob, bytes } => puts.push(FileEntry {
                    path: path.clone(),
                    kind: *kind,
                    blob: *blob,
                    bytes: *bytes,
                }),
            }
        }
        self.write_files(&puts)?;
        Ok((puts.len(), removed))
    }

    fn working_files(&self, directory: &std::path::Path, prefix: &str, out: &mut Vec<(Path, PathBuf, Metadata)>) -> Result<(), NvError> {
        let mut names: Vec<(String, PathBuf)> = Vec::new();
        for entry in std::fs::read_dir(directory).map_err(io(format!("read {}", directory.display())))? {
            let entry = entry.map_err(io("read directory entry"))?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|name| state(format!("file name {name:?} is not utf-8")))?;
            names.push((name, entry.path()));
        }
        names.sort();
        for (name, full) in names {
            if (prefix.is_empty() && name == STATE_DIRECTORY) || name.starts_with(".nv-tmp-") {
                continue;
            }
            let relative = join(prefix, &name);
            let metadata = std::fs::symlink_metadata(&full).map_err(io(format!("stat {}", full.display())))?;
            if metadata.is_dir() {
                if self.state.wants_directory(&relative) {
                    self.working_files(&full, &relative, out)?;
                }
            } else if self.state.in_sparse(&relative) {
                out.push((path_of(&relative)?, full, metadata));
            }
        }
        Ok(())
    }

    pub fn read_content(full: &std::path::Path, kind: Kind) -> Result<Vec<u8>, NvError> {
        if kind == Kind::Symlink {
            let target = std::fs::read_link(full).map_err(io(format!("read link {}", full.display())))?;
            let text = target.to_str().ok_or_else(|| state("symlink target is not utf-8"))?;
            return Ok(text.as_bytes().to_vec());
        }
        std::fs::read(full).map_err(io(format!("read {}", full.display())))
    }

    pub fn scan(&mut self) -> Result<Vec<LocalChange>, NvError> {
        let mut files = Vec::new();
        let root = self.root.clone();
        self.working_files(&root, "", &mut files)?;
        let mut changes = Vec::new();
        let mut seen = BTreeSet::new();
        let mut refreshed = false;
        for (path, full, metadata) in files {
            seen.insert(path.clone());
            let kind = kind_of(&metadata);
            let mtime = mtime_ns(&metadata);
            let tracked = self.index.get(&path).cloned();
            if let Some(tracked) = &tracked
                && tracked.kind == kind
                && tracked.bytes == metadata.len()
                && tracked.mtime_ns == mtime
            {
                continue;
            }
            let content = Work::read_content(&full, kind)?;
            let blob = Hash::of(&content);
            let current = Some((kind, blob, content.len() as u64, mtime));
            match tracked {
                Some(tracked) if tracked.kind == kind && tracked.blob == blob => {
                    self.index.insert(
                        path,
                        Tracked {
                            mtime_ns: mtime,
                            ..tracked
                        },
                    );
                    refreshed = true;
                }
                Some(_) => changes.push(LocalChange {
                    path,
                    state: LocalState::Modified,
                    current,
                }),
                None => changes.push(LocalChange {
                    path,
                    state: LocalState::Added,
                    current,
                }),
            }
        }
        for path in self.index.keys().filter(|path| !seen.contains(*path)) {
            changes.push(LocalChange {
                path: path.clone(),
                state: LocalState::Deleted,
                current: None,
            });
        }
        changes.sort_by(|a, b| a.path.cmp(&b.path));
        if refreshed {
            self.save()?;
        }
        Ok(changes)
    }
}
