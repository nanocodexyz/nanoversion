use nanoversion_core::{Hash, Kind};
use std::collections::BTreeMap;
use std::rc::Rc;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct File {
    pub kind: Kind,
    pub hash: Hash,
    pub bytes: Rc<Vec<u8>>,
}

pub type Files = BTreeMap<String, File>;

pub fn is_text(bytes: &[u8]) -> bool {
    !bytes.contains(&0) && std::str::from_utf8(bytes).is_ok()
}

pub fn lines(bytes: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut start = 0;
    for (index, byte) in bytes.iter().enumerate() {
        if *byte == b'\n' {
            out.push(&bytes[start..=index]);
            start = index + 1;
        }
    }
    if start < bytes.len() {
        out.push(&bytes[start..]);
    }
    out
}

pub fn matching(base: &[&[u8]], other: &[&[u8]]) -> Vec<Option<usize>> {
    let width = other.len() + 1;
    let mut table = vec![0u32; (base.len() + 1) * width];
    for left in (0..base.len()).rev() {
        for right in (0..other.len()).rev() {
            table[left * width + right] = if base[left] == other[right] {
                table[(left + 1) * width + right + 1] + 1
            } else {
                table[(left + 1) * width + right].max(table[left * width + right + 1])
            };
        }
    }
    let mut out = vec![None; base.len()];
    let (mut left, mut right) = (0, 0);
    while left < base.len() && right < other.len() {
        if base[left] == other[right] {
            out[left] = Some(right);
            left += 1;
            right += 1;
        } else if table[(left + 1) * width + right] >= table[left * width + right + 1] {
            left += 1;
        } else {
            right += 1;
        }
    }
    out
}

fn resolve<'a>(base: &[&'a [u8]], ours: &[&'a [u8]], theirs: &[&'a [u8]]) -> Option<Vec<&'a [u8]>> {
    if ours == base {
        return Some(theirs.to_vec());
    }
    if theirs == base || ours == theirs {
        return Some(ours.to_vec());
    }
    None
}

pub fn diff3(base: &[u8], ours: &[u8], theirs: &[u8]) -> Option<Vec<u8>> {
    let (base, ours, theirs) = (lines(base), lines(ours), lines(theirs));
    let to_ours = matching(&base, &ours);
    let to_theirs = matching(&base, &theirs);
    let (mut at_base, mut at_ours, mut at_theirs) = (0, 0, 0);
    let mut out = Vec::new();
    loop {
        if at_base == base.len() && at_ours == ours.len() && at_theirs == theirs.len() {
            return Some(out);
        }
        if at_base < base.len() && to_ours[at_base] == Some(at_ours) && to_theirs[at_base] == Some(at_theirs) {
            out.extend_from_slice(base[at_base]);
            at_base += 1;
            at_ours += 1;
            at_theirs += 1;
            continue;
        }
        let stable = (at_base..base.len()).find(|index| to_ours[*index].is_some() && to_theirs[*index].is_some());
        let (end_base, end_ours, end_theirs) = match stable {
            Some(index) => (index, to_ours[index].expect("matched"), to_theirs[index].expect("matched")),
            None => (base.len(), ours.len(), theirs.len()),
        };
        assert!(end_base > at_base || end_ours > at_ours || end_theirs > at_theirs);
        let chunk = resolve(&base[at_base..end_base], &ours[at_ours..end_ours], &theirs[at_theirs..end_theirs])?;
        for line in chunk {
            out.extend_from_slice(line);
        }
        at_base = end_base;
        at_ours = end_ours;
        at_theirs = end_theirs;
    }
}

fn merge_value<T: PartialEq + Clone>(base: &T, ours: &T, theirs: &T) -> Option<T> {
    if ours == base {
        return Some(theirs.clone());
    }
    if theirs == base || ours == theirs {
        return Some(ours.clone());
    }
    None
}

#[derive(Debug, PartialEq, Eq)]
enum Slot<'a> {
    Absent,
    File(&'a File),
    Directory(Vec<(&'a String, &'a File)>),
    UnderFile(&'a str, &'a File),
}

enum Resolution {
    Keep,
    Set(Option<File>),
    Conflict,
}

fn slot<'a>(files: &'a Files, path: &'a str) -> Slot<'a> {
    if let Some(file) = files.get(path) {
        return Slot::File(file);
    }
    for (index, byte) in path.bytes().enumerate() {
        if byte == b'/'
            && let Some(file) = files.get(&path[..index])
        {
            return Slot::UnderFile(&path[..index], file);
        }
    }
    let prefix = format!("{path}/");
    let inside: Vec<(&String, &File)> = files
        .range(prefix.clone()..)
        .take_while(|(name, _)| name.starts_with(&prefix))
        .collect();
    if inside.is_empty() { Slot::Absent } else { Slot::Directory(inside) }
}

fn resolve_path(base: &Files, ours: &Files, theirs: &Files, path: &str) -> Resolution {
    let (base_slot, theirs_slot) = (slot(base, path), slot(theirs, path));
    let proposal = ours.get(path);
    let proposal_slot = proposal.map_or(Slot::Absent, Slot::File);
    if theirs_slot == base_slot {
        return Resolution::Set(proposal.cloned());
    }
    let theirs_lacks_file = matches!(theirs_slot, Slot::UnderFile(..) | Slot::Directory(_));
    if proposal_slot == theirs_slot || (proposal.is_none() && theirs_lacks_file) {
        return Resolution::Keep;
    }
    match (base_slot, proposal, theirs_slot) {
        (Slot::File(base), Some(ours), Slot::File(theirs)) => match merge_contents(base, ours, theirs) {
            Some(file) => Resolution::Set(Some(file)),
            None => Resolution::Conflict,
        },
        _ => Resolution::Conflict,
    }
}

fn merge_contents(base: &File, ours: &File, theirs: &File) -> Option<File> {
    let text = [base, ours, theirs]
        .iter()
        .all(|file| file.kind != Kind::Symlink && is_text(&file.bytes));
    if !text {
        return None;
    }
    let kind = merge_value(&base.kind, &ours.kind, &theirs.kind)?;
    let bytes = diff3(&base.bytes, &ours.bytes, &theirs.bytes)?;
    Some(File {
        kind,
        hash: Hash::of(&bytes),
        bytes: Rc::new(bytes),
    })
}

pub fn changed_paths(from: &Files, to: &Files) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (path, file) in from {
        if to.get(path) != Some(file) {
            out.push(path.clone());
        }
    }
    for path in to.keys() {
        if !from.contains_key(path) {
            out.push(path.clone());
        }
    }
    out.sort();
    out
}

pub fn shape_valid(files: &Files) -> bool {
    for path in files.keys() {
        for (index, byte) in path.bytes().enumerate() {
            if byte == b'/' && files.contains_key(&path[..index]) {
                return false;
            }
        }
    }
    true
}

pub fn rebase(base: &Files, ours: &Files, theirs: &Files) -> Option<Files> {
    let mut result = theirs.clone();
    for path in changed_paths(base, ours) {
        match resolve_path(base, ours, theirs, &path) {
            Resolution::Keep => {}
            Resolution::Set(Some(file)) => {
                result.insert(path, file);
            }
            Resolution::Set(None) => {
                result.remove(&path);
            }
            Resolution::Conflict => return None,
        }
    }
    if !shape_valid(&result) {
        return None;
    }
    Some(result)
}

pub fn blame_step(parent: Option<(&[u8], &[Hash])>, bytes: &[u8], changeset: Hash) -> Vec<Hash> {
    let new_lines = lines(bytes);
    let Some((parent_bytes, parent_blame)) = parent else {
        return vec![changeset; new_lines.len()];
    };
    let parent_lines = lines(parent_bytes);
    assert_eq!(parent_lines.len(), parent_blame.len());
    let to_new = matching(&parent_lines, &new_lines);
    let mut out = vec![changeset; new_lines.len()];
    for (index, matched) in to_new.iter().enumerate() {
        if let Some(position) = matched {
            out[*position] = parent_blame[index];
        }
    }
    out
}
