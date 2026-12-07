use nanoversion_core::codec::{DecodeError, Reader};
use nanoversion_core::derived::DERIVED_ROOT_TREE;
use nanoversion_core::model::PATH_BYTES_MAX;
use nanoversion_core::repo::EntryKind;
use nanoversion_core::{Hash, ObjectStore, RefStore, Repo};
use nanoversion_http::Request;
use nanoversion_protocol::REF_NAME_BYTES_MAX;
use nanoversion_protocol::wire::Limits;
use std::collections::{BTreeMap, BTreeSet};

pub const WALK_TREES_MAX: usize = 16 * 1024;

pub fn walk<S: ObjectStore + RefStore>(repo: &Repo<S>, calls: &[Request], limits: &Limits) -> usize {
    let mut directories: BTreeMap<Hash, BTreeSet<&str>> = BTreeMap::new();
    for call in calls {
        if call.method != "POST" || call.path() != "/v1/write" {
            continue;
        }
        let Ok(Some((parent, name, written))) = write_directories(&call.body, limits) else {
            continue;
        };
        let head = repo.store.get_ref(name).ok().flatten();
        for changeset in parent.into_iter().chain(head) {
            directories.entry(changeset).or_default().extend(written.iter().copied());
        }
    }
    let mut loads = 0usize;
    for (changeset, written) in &directories {
        let Ok(Some(bytes)) = repo.get_derived(DERIVED_ROOT_TREE, changeset) else {
            continue;
        };
        let Ok(root) = <[u8; 32]>::try_from(bytes.as_slice()) else {
            continue;
        };
        for directory in written {
            let mut parts = directory.split('/').filter(|part| !part.is_empty());
            let mut current = Some(Hash(root));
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

type Written<'a> = (Option<Hash>, &'a str, BTreeSet<&'a str>);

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
    for _ in 0..entries {
        let path = reader.str(PATH_BYTES_MAX as u64)?;
        written.insert(path.rsplit_once('/').map_or("", |(directory, _)| directory));
        if reader.u8()? != 0 {
            reader.bytes(limits.blob_bytes_max)?;
        }
    }
    let land = match reader.u8()? {
        0 => None,
        _ => Some(reader.str(REF_NAME_BYTES_MAX as u64)?),
    };
    Ok(land.map(|name| (parent, name, written)))
}
