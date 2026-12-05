use crate::codec::{Reader, Writer};
use crate::derived::DERIVED_BLAME;
use crate::hash::Hash;
use crate::lines::{check_lines, lines, matches, tokens};
use crate::model::Path;
use crate::repo::{Canary, EntryKind, Refusal, Repo};
use crate::store::{ObjectStore, RefStore};
use crate::tree::{Slot, Trees};

pub type Blame = Vec<(u64, u64, Hash)>;

impl<S: ObjectStore + RefStore> Repo<S> {
    pub fn history(&self, changeset: &Hash, path: &Path, limit: u64) -> Result<Vec<Hash>, Refusal> {
        if limit > self.config.history_entries_max {
            return Err(Refusal::Full {
                bound: "history_entries_max",
                value: limit,
            });
        }
        let mut trees = Trees::default();
        let mut out: Vec<Hash> = Vec::new();
        let mut current = Some(*changeset);
        while let Some(at) = current
            && (out.len() as u64) < limit
        {
            let found = if out.is_empty() {
                self.last_change(&at, path, &mut trees)?
            } else {
                self.earlier_change(&at, path, &mut trees)?
            };
            let Some(last) = found else {
                break;
            };
            out.push(last);
            current = self.ancestry(&last)?.first_parent();
        }
        Ok(out)
    }

    pub fn last_change(&self, changeset: &Hash, path: &Path, trees: &mut Trees) -> Result<Option<Hash>, Refusal> {
        let root = self.history_tree(changeset)?;
        match self.slot(&root, path, trees)? {
            Slot::Present(entry) if entry.kind == EntryKind::Directory => Err(Refusal::Invalid {
                what: format!("history of a directory: {}", path.as_str()),
            }),
            Slot::Present(entry) => Ok(Some(entry.hash)),
            Slot::Absent | Slot::UnderFile { .. } => Ok(None),
        }
    }

    fn earlier_change(&self, changeset: &Hash, path: &Path, trees: &mut Trees) -> Result<Option<Hash>, Refusal> {
        let root = self.history_tree(changeset)?;
        match self.slot(&root, path, trees)? {
            Slot::Present(entry) if entry.kind != EntryKind::Directory => Ok(Some(entry.hash)),
            _ => Ok(None),
        }
    }

    pub fn blame(&self, changeset: &Hash, path: &Path) -> Result<Blame, Refusal> {
        let mut trees = Trees::default();
        let Some(last) = self.last_change(changeset, path, &mut trees)? else {
            return Err(Refusal::Invalid {
                what: format!("blame of a missing file: {}", path.as_str()),
            });
        };
        let mut chain: Vec<Hash> = Vec::new();
        let mut current = last;
        let mut previous: Option<(Hash, Blame)> = None;
        loop {
            if let Some(found) = self.blame_stored(&current, path)? {
                previous = Some((current, found));
                break;
            }
            chain.push(current);
            if chain.len() as u64 > self.config.history_entries_max {
                return Err(Refusal::Full {
                    bound: "history_entries_max",
                    value: chain.len() as u64,
                });
            }
            let Some(parent) = self.ancestry(&current)?.first_parent() else {
                break;
            };
            match self.earlier_change(&parent, path, &mut trees)? {
                Some(earlier) => current = earlier,
                None => break,
            }
        }
        let mut previous = match previous {
            Some((_, found)) if chain.is_empty() => return Ok(found),
            Some((at, found)) => Some((self.file_bytes(&at, path)?, found)),
            None => None,
        };
        for at in chain.iter().rev() {
            let bytes = self.file_bytes(at, path)?;
            let computed = self.blame_step(at, &bytes, previous.as_ref())?;
            self.put_derived(DERIVED_BLAME, &blame_key(at, path), &encode_blame(&computed))?;
            previous = Some((bytes, computed));
        }
        Ok(previous.expect("blame computed").1)
    }

    fn file_bytes(&self, changeset: &Hash, path: &Path) -> Result<Vec<u8>, Refusal> {
        self.read_file(changeset, path)?.ok_or(Refusal::Missing {
            what: "file at its last change",
            key: *changeset,
        })
    }

    fn blame_stored(&self, changeset: &Hash, path: &Path) -> Result<Option<Blame>, Refusal> {
        let key = blame_key(changeset, path);
        match self.get_derived(DERIVED_BLAME, &key)? {
            None => Ok(None),
            Some(bytes) => decode_blame(&bytes, self.config.merge_lines_max)
                .map(Some)
                .ok_or(Refusal::Corrupt { what: "blame", key }),
        }
    }

    fn blame_step(&self, at: &Hash, bytes: &[u8], previous: Option<&(Vec<u8>, Blame)>) -> Result<Blame, Refusal> {
        let new_lines = lines(bytes);
        let mut owners: Vec<Hash> = vec![*at; new_lines.len()];
        if let Some((old_bytes, old_blame)) = previous {
            let old_lines = lines(old_bytes);
            check_lines(old_lines.len() + new_lines.len(), self.config.merge_lines_max)?;
            let mut old_owners: Vec<Hash> = Vec::with_capacity(old_lines.len());
            for (_, count, owner) in old_blame {
                old_owners.extend(std::iter::repeat_n(*owner, *count as usize));
            }
            assert_eq!(old_owners.len(), old_lines.len(), "blame covers every line");
            let ids = tokens(&[&old_lines, &new_lines]);
            for (old_index, new_index) in matches(&ids[0], &ids[1]) {
                let source = if self.config.canary == Canary::BlameOffByOne {
                    old_index.saturating_sub(1)
                } else {
                    old_index
                };
                owners[new_index] = old_owners[source];
            }
        } else {
            check_lines(new_lines.len(), self.config.merge_lines_max)?;
        }
        let mut out: Blame = Vec::new();
        for (index, owner) in owners.iter().enumerate() {
            match out.last_mut() {
                Some((_, count, last)) if last == owner => *count += 1,
                _ => out.push((index as u64, 1, *owner)),
            }
        }
        Ok(out)
    }
}

pub fn blame_key(changeset: &Hash, path: &Path) -> Hash {
    let mut bytes = Vec::with_capacity(32 + path.as_str().len());
    bytes.extend_from_slice(&changeset.0);
    bytes.extend_from_slice(path.as_str().as_bytes());
    Hash::of(&bytes)
}

pub fn encode_blame(blame: &Blame) -> Vec<u8> {
    let mut writer = Writer::with_capacity(4 + blame.len() * 48);
    writer.u32(u32::try_from(blame.len()).expect("blame runs fit u32"));
    for (start, count, owner) in blame {
        writer.u64(*start);
        writer.u64(*count);
        writer.hash(owner);
    }
    writer.buf
}

pub fn decode_blame(bytes: &[u8], runs_max: u64) -> Option<Blame> {
    let mut reader = Reader::new(bytes);
    let count = reader.count(runs_max).ok()?;
    let mut out: Blame = Vec::with_capacity(count);
    let mut next: u64 = 0;
    for _ in 0..count {
        let start = reader.u64().ok()?;
        let lines = reader.u64().ok()?;
        let owner = reader.hash().ok()?;
        if start != next || lines == 0 {
            return None;
        }
        next = start.checked_add(lines)?;
        out.push((start, lines, owner));
    }
    reader.finish().ok()?;
    Some(out)
}
