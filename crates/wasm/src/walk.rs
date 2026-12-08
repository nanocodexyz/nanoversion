use crate::stack::Stacks;
use nanoversion_core::codec::{DecodeError, Reader};
use nanoversion_core::derived::DERIVED_ROOT_TREE;
use nanoversion_core::model::PATH_BYTES_MAX;
use nanoversion_core::repo::EntryKind;
use nanoversion_core::{Canary, Hash, ObjectStore, RefStore, Repo};
use nanoversion_http::Request;
use nanoversion_protocol::REF_NAME_BYTES_MAX;
use nanoversion_protocol::wire::Limits;
use std::collections::{BTreeMap, BTreeSet};

pub const WALK_TREES_MAX: usize = 16 * 1024;
pub const WALK_CHANGESETS_MAX: usize = 4 * 1024;
pub const WALK_CHAIN_ROUND_MIN: u32 = 3;

pub fn walk<S: ObjectStore + RefStore>(repo: &Repo<S>, calls: &[Request], limits: &Limits, round: u32, stacks: &Stacks) -> usize {
    let chain_max = if round >= WALK_CHAIN_ROUND_MIN { WALK_CHANGESETS_MAX } else { 1 };
    let skips_overlap = repo.config.canary == Canary::EdgeStackSkipsOverlap;
    let mut directories: BTreeMap<Hash, BTreeSet<&str>> = BTreeMap::new();
    for call in calls {
        if call.method != "POST" || call.path() != "/v1/write" {
            continue;
        }
        let Ok(Some((parent, name, written, paths))) = write_directories(&call.body, limits) else {
            continue;
        };
        let head = repo.store.get_ref(name).ok().flatten();
        let stacked = match (parent, head) {
            (Some(parent), Some(head)) => stacks.unchanged_since(name, &head, &parent, paths.iter().copied(), skips_overlap),
            _ => false,
        };
        for changeset in parent.filter(|_| !stacked).into_iter().chain(head) {
            directories.entry(changeset).or_default().extend(written.iter().copied());
        }
    }
    let mut hops = 0usize;
    let mut roots: BTreeMap<Hash, BTreeSet<String>> = BTreeMap::new();
    for (changeset, written) in &directories {
        let (used, found) = nearest_root(repo, changeset, chain_max.min(WALK_CHANGESETS_MAX - hops));
        hops += used;
        let Some((root, replayed)) = found else {
            continue;
        };
        let wanted = roots.entry(root).or_default();
        wanted.extend(written.iter().map(|directory| directory.to_string()));
        wanted.extend(replayed);
    }
    assert!(hops <= WALK_CHANGESETS_MAX);
    let mut loads = 0usize;
    for (root, written) in &roots {
        for directory in written {
            let mut parts = directory.split('/').filter(|part| !part.is_empty());
            let mut current = Some(*root);
            while let Some(hash) = current {
                if loads >= WALK_TREES_MAX {
                    return loads;
                }
                loads += 1;
                let Ok(tree) = repo.tree_shared(&hash) else {
                    break;
                };
                current = parts
                    .next()
                    .and_then(|part| tree.find(part))
                    .filter(|entry| entry.kind == EntryKind::Directory)
                    .map(|entry| entry.hash);
            }
        }
    }
    assert!(loads <= WALK_TREES_MAX);
    loads
}

fn nearest_root<S: ObjectStore + RefStore>(repo: &Repo<S>, changeset: &Hash, hops_max: usize) -> (usize, Option<(Hash, BTreeSet<String>)>) {
    let mut current = *changeset;
    let mut hops = 0usize;
    let mut replayed: BTreeSet<String> = BTreeSet::new();
    while hops < hops_max {
        hops += 1;
        match repo.get_derived(DERIVED_ROOT_TREE, &current) {
            Ok(Some(bytes)) => return (hops, <[u8; 32]>::try_from(bytes.as_slice()).ok().map(|root| (Hash(root), replayed))),
            Err(_) if hops == 1 => return (hops, None),
            _ => {}
        }
        if hops >= hops_max {
            return (hops, None);
        }
        let Ok(loaded) = repo.changeset(&current) else {
            return (hops, None);
        };
        for change in &loaded.changes {
            let path = change.path().as_str();
            replayed.insert(path.rsplit_once('/').map_or("", |(directory, _)| directory).to_string());
        }
        let Some(parent) = loaded.first_parent() else {
            return (hops, None);
        };
        current = parent;
    }
    (hops, None)
}

type Written<'a> = (Option<Hash>, &'a str, BTreeSet<&'a str>, Vec<&'a str>);

fn write_directories<'a>(body: &'a [u8], limits: &Limits) -> Result<Option<Written<'a>>, DecodeError> {
    let mut reader = Reader::new(body);
    let parent = match reader.u8()? {
        0 => None,
        _ => Some(reader.hash()?),
    };
    reader.str(limits.text_bytes_max)?;
    reader.str(limits.text_bytes_max)?;
    reader.u64()?;
    let entries = reader.count(limits.changes_max)?;
    let mut written = BTreeSet::new();
    let mut paths = Vec::with_capacity(entries);
    for _ in 0..entries {
        let path = reader.str(PATH_BYTES_MAX as u64)?;
        written.insert(path.rsplit_once('/').map_or("", |(directory, _)| directory));
        paths.push(path);
        if reader.u8()? != 0 {
            reader.bytes(limits.blob_bytes_max)?;
        }
    }
    let land = match reader.u8()? {
        0 => None,
        _ => Some(reader.str(REF_NAME_BYTES_MAX as u64)?),
    };
    Ok(land.map(|name| (parent, name, written, paths)))
}
