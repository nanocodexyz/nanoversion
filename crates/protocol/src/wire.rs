use nanoversion_core::codec::{DecodeError, Reader, Writer};
use nanoversion_core::model::{ChangesetLimits, PATH_BYTES_MAX};
use nanoversion_core::{Change, Hash, Kind, LandOutcome, Namespace, Path};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub list_entries_max: u64,
    pub text_bytes_max: u64,
    pub blob_bytes_max: u64,
    pub changes_max: u64,
    pub tree_entries_max: u64,
    pub objects_wants_max: u64,
    pub objects_response_bytes_max: u64,
}

impl Limits {
    pub fn standard() -> Limits {
        Limits {
            list_entries_max: 1_000_000,
            text_bytes_max: 1024 * 1024,
            blob_bytes_max: 128 * 1024 * 1024,
            changes_max: 1_000_000,
            tree_entries_max: 1_000_000,
            objects_wants_max: 4096,
            objects_response_bytes_max: 64 * 1024 * 1024,
        }
    }
    pub fn changeset(&self) -> ChangesetLimits {
        ChangesetLimits {
            author_bytes_max: self.text_bytes_max,
            message_bytes_max: self.text_bytes_max,
            changes_max: self.changes_max,
        }
    }
}

pub fn namespace_name(namespace: Namespace) -> String {
    namespace.prefix()
}

pub fn namespace_parse(text: &str) -> Option<Namespace> {
    let namespace = match text {
        "blob" => Namespace::Blob,
        "changeset" => Namespace::Changeset,
        "tree" => Namespace::Tree,
        _ => Namespace::Derived(text.strip_prefix("derived-")?.parse::<u8>().ok()?),
    };
    (namespace.prefix() == text).then_some(namespace)
}

pub fn write_namespace(writer: &mut Writer, namespace: Namespace) {
    match namespace {
        Namespace::Blob => writer.u8(1),
        Namespace::Changeset => writer.u8(2),
        Namespace::Tree => writer.u8(3),
        Namespace::Derived(kind) => {
            writer.u8(4);
            writer.u8(kind);
        }
    }
}

pub fn read_namespace(reader: &mut Reader) -> Result<Namespace, DecodeError> {
    let offset = reader.offset();
    match reader.u8()? {
        1 => Ok(Namespace::Blob),
        2 => Ok(Namespace::Changeset),
        3 => Ok(Namespace::Tree),
        4 => Ok(Namespace::Derived(reader.u8()?)),
        tag => Err(DecodeError::Tag { offset, tag }),
    }
}

fn read_path(reader: &mut Reader) -> Result<Path, DecodeError> {
    Path::new(reader.str(PATH_BYTES_MAX as u64)?).map_err(|_| DecodeError::Invalid { what: "path" })
}

pub fn write_change(writer: &mut Writer, change: &Change) {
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

pub fn read_change(reader: &mut Reader) -> Result<Change, DecodeError> {
    let offset = reader.offset();
    let tag = reader.u8()?;
    let path = read_path(reader)?;
    if tag == 0 {
        return Ok(Change::Delete { path });
    }
    let kind = Kind::from_tag(tag).ok_or(DecodeError::Tag { offset, tag })?;
    let blob = reader.hash()?;
    let bytes = reader.u64()?;
    Ok(Change::Put { path, kind, blob, bytes })
}

fn count(length: usize) -> u32 {
    u32::try_from(length).expect("list length fits u32")
}

pub fn encode_changes(changes: &[Change]) -> Vec<u8> {
    let mut writer = Writer::with_capacity(4 + changes.len() * 96);
    writer.u32(count(changes.len()));
    for change in changes {
        write_change(&mut writer, change);
    }
    writer.buf
}

pub fn decode_changes(bytes: &[u8], entries_max: u64) -> Result<Vec<Change>, DecodeError> {
    let mut reader = Reader::new(bytes);
    let entries = reader.count(entries_max)?;
    let mut changes = Vec::with_capacity(entries);
    for _ in 0..entries {
        changes.push(read_change(&mut reader)?);
    }
    reader.finish()?;
    Ok(changes)
}

pub fn encode_hash(hash: &Hash) -> Vec<u8> {
    hash.0.to_vec()
}

pub fn decode_hash(bytes: &[u8]) -> Result<Hash, DecodeError> {
    let mut reader = Reader::new(bytes);
    let hash = reader.hash()?;
    reader.finish()?;
    Ok(hash)
}

fn write_option_hash(writer: &mut Writer, hash: Option<&Hash>) {
    match hash {
        Some(hash) => {
            writer.u8(1);
            writer.hash(hash);
        }
        None => writer.u8(0),
    }
}

fn read_option_hash(reader: &mut Reader) -> Result<Option<Hash>, DecodeError> {
    let offset = reader.offset();
    match reader.u8()? {
        0 => Ok(None),
        1 => Ok(Some(reader.hash()?)),
        tag => Err(DecodeError::Tag { offset, tag }),
    }
}

pub fn encode_option_hash(hash: Option<&Hash>) -> Vec<u8> {
    let mut writer = Writer::with_capacity(33);
    write_option_hash(&mut writer, hash);
    writer.buf
}

pub fn decode_option_hash(bytes: &[u8]) -> Result<Option<Hash>, DecodeError> {
    let mut reader = Reader::new(bytes);
    let hash = read_option_hash(&mut reader)?;
    reader.finish()?;
    Ok(hash)
}

pub fn encode_bool(value: bool) -> Vec<u8> {
    vec![u8::from(value)]
}

pub fn decode_bool(bytes: &[u8]) -> Result<bool, DecodeError> {
    match bytes {
        [0] => Ok(false),
        [1] => Ok(true),
        _ => Err(DecodeError::Invalid { what: "bool" }),
    }
}

pub fn encode_hashes(hashes: &[Hash]) -> Vec<u8> {
    let mut writer = Writer::with_capacity(4 + hashes.len() * 32);
    writer.u32(count(hashes.len()));
    for hash in hashes {
        writer.hash(hash);
    }
    writer.buf
}

pub fn decode_hashes(bytes: &[u8], entries_max: u64) -> Result<Vec<Hash>, DecodeError> {
    let mut reader = Reader::new(bytes);
    let entries = reader.count(entries_max)?;
    let mut hashes = Vec::with_capacity(entries);
    for _ in 0..entries {
        hashes.push(reader.hash()?);
    }
    reader.finish()?;
    Ok(hashes)
}

pub fn encode_refs(refs: &[(String, Hash)]) -> Vec<u8> {
    let mut writer = Writer::with_capacity(4 + refs.len() * 64);
    writer.u32(count(refs.len()));
    for (name, hash) in refs {
        writer.str(name);
        writer.hash(hash);
    }
    writer.buf
}

pub fn decode_refs(bytes: &[u8], limits: &Limits) -> Result<Vec<(String, Hash)>, DecodeError> {
    let mut reader = Reader::new(bytes);
    let entries = reader.count(limits.list_entries_max)?;
    let mut refs = Vec::with_capacity(entries);
    for _ in 0..entries {
        let name = reader.str(crate::REF_NAME_BYTES_MAX as u64)?.to_string();
        refs.push((name, reader.hash()?));
    }
    reader.finish()?;
    Ok(refs)
}

pub fn encode_blame(ranges: &[(u64, u64, Hash)]) -> Vec<u8> {
    let mut writer = Writer::with_capacity(4 + ranges.len() * 48);
    writer.u32(count(ranges.len()));
    for (start, end, hash) in ranges {
        writer.u64(*start);
        writer.u64(*end);
        writer.hash(hash);
    }
    writer.buf
}

pub fn decode_blame(bytes: &[u8], entries_max: u64) -> Result<Vec<(u64, u64, Hash)>, DecodeError> {
    let mut reader = Reader::new(bytes);
    let entries = reader.count(entries_max)?;
    let mut ranges = Vec::with_capacity(entries);
    for _ in 0..entries {
        ranges.push((reader.u64()?, reader.u64()?, reader.hash()?));
    }
    reader.finish()?;
    Ok(ranges)
}

pub fn write_land(writer: &mut Writer, outcome: &LandOutcome) {
    match outcome {
        LandOutcome::Landed {
            changeset,
            previous,
            rebased,
            attempts,
        } => {
            writer.u8(1);
            writer.hash(changeset);
            write_option_hash(writer, previous.as_ref());
            writer.u8(u8::from(*rebased));
            writer.u32(*attempts);
        }
    }
}

pub fn read_land(reader: &mut Reader) -> Result<LandOutcome, DecodeError> {
    let offset = reader.offset();
    match reader.u8()? {
        1 => Ok(LandOutcome::Landed {
            changeset: reader.hash()?,
            previous: read_option_hash(reader)?,
            rebased: reader.u8()? == 1,
            attempts: reader.u32()?,
        }),
        tag => Err(DecodeError::Tag { offset, tag }),
    }
}

pub fn encode_land(outcome: &LandOutcome) -> Vec<u8> {
    let mut writer = Writer::with_capacity(80);
    write_land(&mut writer, outcome);
    writer.buf
}

pub fn decode_land(bytes: &[u8]) -> Result<LandOutcome, DecodeError> {
    let mut reader = Reader::new(bytes);
    let outcome = read_land(&mut reader)?;
    reader.finish()?;
    Ok(outcome)
}

pub fn encode_cas(expected: Option<&Hash>, new: &Hash) -> Vec<u8> {
    let mut writer = Writer::with_capacity(66);
    write_option_hash(&mut writer, expected);
    writer.hash(new);
    writer.buf
}

pub fn decode_cas(bytes: &[u8]) -> Result<(Option<Hash>, Hash), DecodeError> {
    let mut reader = Reader::new(bytes);
    let expected = read_option_hash(&mut reader)?;
    let new = reader.hash()?;
    reader.finish()?;
    Ok((expected, new))
}

pub fn encode_file(content: Option<&[u8]>) -> Vec<u8> {
    match content {
        Some(bytes) => {
            let mut out = Vec::with_capacity(1 + bytes.len());
            out.push(1);
            out.extend_from_slice(bytes);
            out
        }
        None => vec![0],
    }
}

pub fn decode_file(bytes: &[u8]) -> Result<Option<Vec<u8>>, DecodeError> {
    match bytes.split_first() {
        Some((0, [])) => Ok(None),
        Some((1, rest)) => Ok(Some(rest.to_vec())),
        _ => Err(DecodeError::Invalid { what: "file" }),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergeRequest {
    pub ours: Hash,
    pub theirs: Hash,
    pub author: String,
    pub message: String,
    pub time_ms: u64,
}

impl MergeRequest {
    pub fn encode(&self) -> Vec<u8> {
        let mut writer = Writer::with_capacity(96 + self.author.len() + self.message.len());
        writer.hash(&self.ours);
        writer.hash(&self.theirs);
        writer.str(&self.author);
        writer.str(&self.message);
        writer.u64(self.time_ms);
        writer.buf
    }
    pub fn decode(bytes: &[u8], limits: &Limits) -> Result<MergeRequest, DecodeError> {
        let mut reader = Reader::new(bytes);
        let request = MergeRequest {
            ours: reader.hash()?,
            theirs: reader.hash()?,
            author: reader.str(limits.text_bytes_max)?.to_string(),
            message: reader.str(limits.text_bytes_max)?.to_string(),
            time_ms: reader.u64()?,
        };
        reader.finish()?;
        Ok(request)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edit {
    pub path: Path,
    pub content: Option<(Kind, Vec<u8>)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteRequest {
    pub parent: Option<Hash>,
    pub author: String,
    pub message: String,
    pub time_ms: u64,
    pub edits: Vec<Edit>,
    pub land: Option<String>,
}

impl WriteRequest {
    pub fn encode(&self) -> Vec<u8> {
        let content_bytes: usize = self
            .edits
            .iter()
            .map(|edit| edit.content.as_ref().map_or(0, |(_, bytes)| bytes.len()))
            .sum();
        let mut writer = Writer::with_capacity(128 + content_bytes + self.edits.len() * 64);
        write_option_hash(&mut writer, self.parent.as_ref());
        writer.str(&self.author);
        writer.str(&self.message);
        writer.u64(self.time_ms);
        writer.u32(count(self.edits.len()));
        for edit in &self.edits {
            writer.str(edit.path.as_str());
            match &edit.content {
                Some((kind, bytes)) => {
                    writer.u8(kind.tag());
                    writer.bytes(bytes);
                }
                None => writer.u8(0),
            }
        }
        match &self.land {
            Some(name) => {
                writer.u8(1);
                writer.str(name);
            }
            None => writer.u8(0),
        }
        writer.buf
    }

    pub fn land_ref(bytes: &[u8], limits: &Limits) -> Result<Option<String>, DecodeError> {
        let mut reader = Reader::new(bytes);
        read_option_hash(&mut reader)?;
        reader.str(limits.text_bytes_max)?;
        reader.str(limits.text_bytes_max)?;
        reader.u64()?;
        let entries = reader.count(limits.changes_max)?;
        for _ in 0..entries {
            read_path(&mut reader)?;
            let offset = reader.offset();
            match reader.u8()? {
                0 => {}
                tag => {
                    Kind::from_tag(tag).ok_or(DecodeError::Tag { offset, tag })?;
                    reader.bytes(limits.blob_bytes_max)?;
                }
            }
        }
        let land = match reader.u8()? {
            0 => None,
            _ => Some(reader.str(crate::REF_NAME_BYTES_MAX as u64)?.to_string()),
        };
        reader.finish()?;
        Ok(land)
    }

    pub fn decode(bytes: &[u8], limits: &Limits) -> Result<WriteRequest, DecodeError> {
        let mut reader = Reader::new(bytes);
        let parent = read_option_hash(&mut reader)?;
        let author = reader.str(limits.text_bytes_max)?.to_string();
        let message = reader.str(limits.text_bytes_max)?.to_string();
        let time_ms = reader.u64()?;
        let entries = reader.count(limits.changes_max)?;
        let mut edits = Vec::with_capacity(entries);
        for _ in 0..entries {
            let path = read_path(&mut reader)?;
            let offset = reader.offset();
            let content = match reader.u8()? {
                0 => None,
                tag => {
                    let kind = Kind::from_tag(tag).ok_or(DecodeError::Tag { offset, tag })?;
                    Some((kind, reader.bytes(limits.blob_bytes_max)?.to_vec()))
                }
            };
            edits.push(Edit { path, content });
        }
        let land = match reader.u8()? {
            0 => None,
            _ => Some(reader.str(crate::REF_NAME_BYTES_MAX as u64)?.to_string()),
        };
        reader.finish()?;
        Ok(WriteRequest {
            parent,
            author,
            message,
            time_ms,
            edits,
            land,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteResponse {
    pub changeset: Hash,
    pub landed: Option<LandOutcome>,
}

impl WriteResponse {
    pub fn encode(&self) -> Vec<u8> {
        let mut writer = Writer::with_capacity(128);
        writer.hash(&self.changeset);
        match &self.landed {
            Some(outcome) => {
                writer.u8(1);
                write_land(&mut writer, outcome);
            }
            None => writer.u8(0),
        }
        writer.buf
    }
    pub fn decode(bytes: &[u8]) -> Result<WriteResponse, DecodeError> {
        let mut reader = Reader::new(bytes);
        let changeset = reader.hash()?;
        let landed = match reader.u8()? {
            0 => None,
            _ => Some(read_land(&mut reader)?),
        };
        reader.finish()?;
        Ok(WriteResponse { changeset, landed })
    }
}

pub fn encode_wants(wants: &[(Namespace, Hash)]) -> Vec<u8> {
    let mut writer = Writer::with_capacity(4 + wants.len() * 34);
    writer.u32(count(wants.len()));
    for (namespace, hash) in wants {
        write_namespace(&mut writer, *namespace);
        writer.hash(hash);
    }
    writer.buf
}

pub fn decode_wants(bytes: &[u8], wants_max: u64) -> Result<Vec<(Namespace, Hash)>, DecodeError> {
    let mut reader = Reader::new(bytes);
    let entries = reader.count(wants_max)?;
    let mut wants = Vec::with_capacity(entries);
    for _ in 0..entries {
        let namespace = read_namespace(&mut reader)?;
        wants.push((namespace, reader.hash()?));
    }
    reader.finish()?;
    Ok(wants)
}

pub fn encode_objects(found: &[Option<Vec<u8>>]) -> Vec<u8> {
    let bytes: usize = found.iter().map(|object| 5 + object.as_ref().map_or(0, Vec::len)).sum();
    let mut writer = Writer::with_capacity(4 + bytes);
    writer.u32(count(found.len()));
    for object in found {
        match object {
            Some(bytes) => {
                writer.u8(1);
                writer.bytes(bytes);
            }
            None => writer.u8(0),
        }
    }
    writer.buf
}

pub fn decode_objects(bytes: &[u8], limits: &Limits) -> Result<Vec<Option<Vec<u8>>>, DecodeError> {
    let mut reader = Reader::new(bytes);
    let entries = reader.count(limits.objects_wants_max)?;
    let mut found = Vec::with_capacity(entries);
    for _ in 0..entries {
        let offset = reader.offset();
        found.push(match reader.u8()? {
            0 => None,
            1 => Some(reader.bytes(limits.objects_response_bytes_max.max(limits.blob_bytes_max))?.to_vec()),
            tag => return Err(DecodeError::Tag { offset, tag }),
        });
    }
    reader.finish()?;
    Ok(found)
}
