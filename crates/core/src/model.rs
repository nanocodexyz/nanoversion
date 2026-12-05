use crate::codec::{DecodeError, Reader, Writer};
use crate::hash::Hash;

pub const PATH_BYTES_MAX: usize = 4096;
pub const PATH_COMPONENT_BYTES_MAX: usize = 255;
pub const PARENTS_MAX: usize = 2;
pub const CHANGESET_VERSION: u8 = 1;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Path(String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathError {
    Empty,
    Bytes { bytes: usize },
    ComponentEmpty { index: usize },
    ComponentBytes { index: usize, bytes: usize },
    ComponentDot { index: usize },
    Nul,
}

impl Path {
    pub fn new(text: &str) -> Result<Path, PathError> {
        Path::check(text)?;
        Ok(Path(text.to_string()))
    }

    pub fn check(text: &str) -> Result<(), PathError> {
        if text.is_empty() {
            return Err(PathError::Empty);
        }
        if text.len() > PATH_BYTES_MAX {
            return Err(PathError::Bytes { bytes: text.len() });
        }
        if text.as_bytes().contains(&0) {
            return Err(PathError::Nul);
        }
        for (index, component) in text.split('/').enumerate() {
            if component.is_empty() {
                return Err(PathError::ComponentEmpty { index });
            }
            if component.len() > PATH_COMPONENT_BYTES_MAX {
                return Err(PathError::ComponentBytes {
                    index,
                    bytes: component.len(),
                });
            }
            if component == "." || component == ".." {
                return Err(PathError::ComponentDot { index });
            }
        }
        Ok(())
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
    pub fn components(&self) -> impl Iterator<Item = &str> {
        self.0.split('/')
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Kind {
    File,
    Executable,
    Symlink,
}

impl Kind {
    pub fn tag(self) -> u8 {
        match self {
            Kind::File => 1,
            Kind::Executable => 2,
            Kind::Symlink => 3,
        }
    }
    pub fn from_tag(tag: u8) -> Option<Kind> {
        match tag {
            1 => Some(Kind::File),
            2 => Some(Kind::Executable),
            3 => Some(Kind::Symlink),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Put { path: Path, kind: Kind, blob: Hash, bytes: u64 },
    Delete { path: Path },
}

impl Change {
    pub fn path(&self) -> &Path {
        match self {
            Change::Put { path, .. } => path,
            Change::Delete { path } => path,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Changeset {
    pub parents: Vec<Hash>,
    pub author: String,
    pub message: String,
    pub time_ms: u64,
    pub changes: Vec<Change>,
}

pub struct ChangesetLimits {
    pub author_bytes_max: u64,
    pub message_bytes_max: u64,
    pub changes_max: u64,
}

impl Changeset {
    pub fn first_parent(&self) -> Option<Hash> {
        self.parents.first().copied()
    }

    pub fn assert_canonical(&self) {
        assert!(self.parents.len() <= PARENTS_MAX);
        for pair in self.changes.windows(2) {
            assert!(pair[0].path() < pair[1].path(), "changes sorted by path and unique");
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        self.assert_canonical();
        let mut writer = Writer::with_capacity(64 + self.changes.len() * 96);
        writer.u8(CHANGESET_VERSION);
        writer.u8(self.parents.len() as u8);
        for parent in &self.parents {
            writer.hash(parent);
        }
        writer.str(&self.author);
        writer.str(&self.message);
        writer.u64(self.time_ms);
        writer.u32(u32::try_from(self.changes.len()).expect("changes fit u32"));
        for change in &self.changes {
            match change {
                Change::Put { path, kind, blob, bytes } => {
                    writer.u8(kind.tag());
                    writer.str(path.as_str());
                    writer.hash(blob);
                    writer.u64(*bytes);
                }
                Change::Delete { path } => {
                    writer.u8(0);
                    writer.str(path.as_str());
                }
            }
        }
        writer.buf
    }

    pub fn id(&self) -> Hash {
        Hash::of(&self.encode())
    }

    pub fn decode(bytes: &[u8], limits: &ChangesetLimits) -> Result<Changeset, DecodeError> {
        let mut reader = Reader::new(bytes);
        let version = reader.u8()?;
        if version != CHANGESET_VERSION {
            return Err(DecodeError::Version {
                found: version,
                expected: CHANGESET_VERSION,
            });
        }
        let parents_count = reader.u8()? as usize;
        if parents_count > PARENTS_MAX {
            return Err(DecodeError::Invalid { what: "parents_count" });
        }
        let mut parents = Vec::with_capacity(parents_count);
        for _ in 0..parents_count {
            parents.push(reader.hash()?);
        }
        let author = reader.str(limits.author_bytes_max)?.to_string();
        let message = reader.str(limits.message_bytes_max)?.to_string();
        let time_ms = reader.u64()?;
        let changes_count = reader.count(limits.changes_max)?;
        let mut changes: Vec<Change> = Vec::with_capacity(changes_count);
        for _ in 0..changes_count {
            let offset = reader.offset();
            let tag = reader.u8()?;
            let path = Path::new(reader.str(PATH_BYTES_MAX as u64)?).map_err(|_| DecodeError::Invalid { what: "path" })?;
            let change = if tag == 0 {
                Change::Delete { path }
            } else {
                let kind = Kind::from_tag(tag).ok_or(DecodeError::Tag { offset, tag })?;
                let blob = reader.hash()?;
                let bytes = reader.u64()?;
                Change::Put { path, kind, blob, bytes }
            };
            if let Some(last) = changes.last()
                && last.path() >= change.path()
            {
                return Err(DecodeError::Invalid {
                    what: "changes not sorted and unique",
                });
            }
            changes.push(change);
        }
        reader.finish()?;
        Ok(Changeset {
            parents,
            author,
            message,
            time_ms,
            changes,
        })
    }
}
