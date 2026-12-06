use nanoversion_core::codec::{DecodeError, Writer};
use nanoversion_core::{Change, Changeset, Hash, ObjectStore, Path, RefStore, Refusal};
use nanoversion_protocol::wire::WriteRequest;
use nanoversion_protocol::{RepoService, ref_name_check};
use std::collections::BTreeMap;

pub const COMMIT_PATH: &str = "/v1/edge/commit";

pub fn commit_for_land<S: ObjectStore + RefStore + 'static>(service: &RepoService<S>, body: &[u8]) -> Result<(Hash, String), Refusal> {
    let request = WriteRequest::decode(body, &service.limits).map_err(|error| match error {
        DecodeError::Length { length_max, .. } => Refusal::Full {
            bound: "changes_max",
            value: length_max,
        },
        error => Refusal::Invalid {
            what: format!("write {error:?}"),
        },
    })?;
    let Some(name) = request.land else {
        return Err(Refusal::Invalid {
            what: "an edge commit names the ref it lands on".to_string(),
        });
    };
    ref_name_check(&name)?;
    let mut changes: BTreeMap<Path, Change> = BTreeMap::new();
    for edit in request.edits {
        let change = match edit.content {
            Some((kind, bytes)) => Change::Put {
                path: edit.path.clone(),
                kind,
                blob: service.repo.put_blob(&bytes)?,
                bytes: bytes.len() as u64,
            },
            None => Change::Delete { path: edit.path.clone() },
        };
        if changes.insert(edit.path, change).is_some() {
            return Err(Refusal::Invalid {
                what: "write names a path twice".to_string(),
            });
        }
    }
    let changeset = Changeset {
        parents: request.parent.into_iter().collect(),
        author: request.author,
        message: request.message,
        time_ms: request.time_ms,
        changes: changes.into_values().collect(),
    };
    Ok((service.repo.commit_for_land(changeset)?, name))
}

pub fn encode_committed(id: &Hash, name: &str) -> Vec<u8> {
    let mut writer = Writer::with_capacity(40 + name.len());
    writer.hash(id);
    writer.str(name);
    writer.buf
}
