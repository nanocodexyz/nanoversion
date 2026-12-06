use crate::refusal::decode_refusal;
use crate::source::{ObjectSource, verify};
use crate::unframe::{FrameSource, Unframer, wire_header};
use crate::url::percent_encode;
use crate::wire::{
    Limits, MergeRequest, WriteRequest, WriteResponse, decode_blame, decode_bool, decode_changes, decode_file, decode_hash, decode_hashes,
    decode_land, decode_objects, decode_option_hash, decode_refs, encode_cas, encode_wants, namespace_name,
};
use nanoversion_core::codec::DecodeError;
use nanoversion_core::{Change, Changeset, Hash, LandOutcome, Namespace, Path, Refusal, StoreError};
use nanoversion_http::{Client, ClientConfig, HttpError};

#[derive(Debug, Clone, Copy)]
pub struct RemoteConfig {
    pub http: ClientConfig,
    pub limits: Limits,
}

impl RemoteConfig {
    pub fn standard() -> RemoteConfig {
        RemoteConfig {
            http: ClientConfig::standard(),
            limits: Limits::standard(),
        }
    }
}

pub struct RemoteRepo {
    client: Client,
    limits: Limits,
    unframer: Unframer,
}

fn transport(error: HttpError) -> Refusal {
    match error {
        HttpError::Timeout { what } => Refusal::Store(StoreError::Timeout { what: what.to_string() }),
        HttpError::Full { bound, value } => Refusal::Full { bound, value },
        HttpError::Malformed { what } => Refusal::Store(StoreError::Protocol { what: what.to_string() }),
        error => Refusal::Store(StoreError::Unavailable {
            what: format!("{error:?}"),
        }),
    }
}

fn protocol(what: &str) -> impl Fn(DecodeError) -> Refusal + '_ {
    move |error| {
        Refusal::Store(StoreError::Protocol {
            what: format!("{what}: {error:?}"),
        })
    }
}

fn store_error(refusal: Refusal) -> StoreError {
    match refusal {
        Refusal::Store(error) => error,
        refusal => StoreError::Protocol {
            what: format!("{refusal:?}"),
        },
    }
}

fn path_segment(path: &Path) -> String {
    percent_encode(path.as_str(), true)
}

impl RemoteRepo {
    pub fn connect(url: &str, config: RemoteConfig) -> Result<RemoteRepo, Refusal> {
        let client = Client::new(url, config.http).map_err(transport)?;
        Ok(RemoteRepo {
            client,
            unframer: Unframer::new(config.limits.blob_bytes_max),
            limits: config.limits,
        })
    }

    pub fn with_token(mut self, token: &str) -> RemoteRepo {
        self.client = self.client.with_authorization(format!("{}{token}", nanoversion_auth::BEARER));
        self
    }

    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    pub fn call(&self, method: &str, target: &str, body: &[u8]) -> Result<Vec<u8>, Refusal> {
        let scheme = [(crate::ID_HEADER.to_string(), Hash::SCHEME.to_string())];
        let response = self.client.request(method, target, &scheme, body).map_err(transport)?;
        if let Some(theirs) = response.header(crate::ID_HEADER)
            && theirs != Hash::SCHEME
        {
            return Err(Refusal::Invalid {
                what: format!("object id scheme {theirs}, this client uses {}", Hash::SCHEME),
            });
        }
        if response.status == 200 {
            return Ok(response.body);
        }
        if response.header(crate::REFUSAL_HEADER).is_some() {
            return Err(decode_refusal(&response.body, &self.limits).map_err(protocol("refusal"))?);
        }
        Err(Refusal::Store(StoreError::Protocol {
            what: format!("status {} for {method} {target}", response.status),
        }))
    }

    pub fn object(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        let target = format!("/v1/frame/{}/{}", namespace_name(namespace), key.to_hex());
        match self.call("GET", &target, &[]) {
            Ok(frame) => Ok(Some(self.unframer.decode(self, namespace, key, &frame)?)),
            Err(Refusal::Missing { .. }) => Ok(None),
            Err(refusal) => Err(store_error(refusal)),
        }
    }

    pub fn objects(&self, wants: &[(Namespace, Hash)]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        let frames = self.frames(wants)?;
        self.unframer.decode_many(self, wants, frames)
    }

    pub fn frames(&self, wants: &[(Namespace, Hash)]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        assert!(self.limits.objects_wants_max > 0);
        let mut found: Vec<Option<Vec<u8>>> = Vec::with_capacity(wants.len());
        while found.len() < wants.len() {
            let batch_end = (found.len() + self.limits.objects_wants_max as usize).min(wants.len());
            let batch = &wants[found.len()..batch_end];
            let bytes = self.call("POST", "/v1/frames", &encode_wants(batch)).map_err(store_error)?;
            let answered = decode_objects(&bytes, &self.limits).map_err(|error| StoreError::Protocol {
                what: format!("frames: {error:?}"),
            })?;
            if answered.is_empty() || answered.len() > batch.len() {
                return Err(StoreError::Protocol {
                    what: format!("frames answered {} of {}", answered.len(), batch.len()),
                });
            }
            for (frame, (namespace, key)) in answered.into_iter().zip(batch) {
                if let Some(frame) = &frame {
                    wire_header(*namespace, key, frame)?;
                }
                found.push(frame);
            }
        }
        Ok(found)
    }

    pub fn unframer(&self) -> &Unframer {
        &self.unframer
    }

    pub fn put_blob(&self, bytes: &[u8]) -> Result<Hash, Refusal> {
        let key = decode_hash(&self.call("POST", "/v1/blob", bytes)?).map_err(protocol("blob"))?;
        if key != Hash::of(bytes) {
            return Err(Refusal::Corrupt { what: "blob", key });
        }
        Ok(key)
    }

    pub fn get_blob(&self, key: &Hash) -> Result<Vec<u8>, Refusal> {
        self.object(Namespace::Blob, key)?
            .ok_or(Refusal::Missing { what: "blob", key: *key })
    }

    pub fn changeset(&self, id: &Hash) -> Result<Changeset, Refusal> {
        let bytes = self.call("GET", &format!("/v1/changeset/{}", id.to_hex()), &[])?;
        verify(Namespace::Changeset, id, &bytes)?;
        Changeset::decode(&bytes, &self.limits.changeset()).map_err(protocol("changeset"))
    }

    pub fn commit(&self, changeset: &Changeset) -> Result<Hash, Refusal> {
        let encoded = changeset.encode();
        let id = decode_hash(&self.call("POST", "/v1/commit", &encoded)?).map_err(protocol("commit"))?;
        if id != Hash::of(&encoded) {
            return Err(Refusal::Corrupt {
                what: "commit id",
                key: id,
            });
        }
        Ok(id)
    }

    pub fn root_tree(&self, changeset: &Hash) -> Result<Hash, Refusal> {
        decode_hash(&self.call("GET", &format!("/v1/root-tree/{}", changeset.to_hex()), &[])?).map_err(protocol("root tree"))
    }

    pub fn tree_bytes(&self, key: &Hash) -> Result<Vec<u8>, Refusal> {
        self.object(Namespace::Tree, key)?
            .ok_or(Refusal::Missing { what: "tree", key: *key })
    }

    pub fn read_file(&self, changeset: &Hash, path: &Path) -> Result<Option<Vec<u8>>, Refusal> {
        let target = format!("/v1/file/{}/{}", changeset.to_hex(), path_segment(path));
        decode_file(&self.call("GET", &target, &[])?).map_err(protocol("file"))
    }

    pub fn diff(&self, from: &Hash, to: &Hash) -> Result<Vec<Change>, Refusal> {
        let target = format!("/v1/diff/{}/{}", from.to_hex(), to.to_hex());
        decode_changes(&self.call("GET", &target, &[])?, self.limits.list_entries_max).map_err(protocol("diff"))
    }

    pub fn is_ancestor(&self, ancestor: &Hash, descendant: &Hash) -> Result<bool, Refusal> {
        let target = format!("/v1/is-ancestor/{}/{}", ancestor.to_hex(), descendant.to_hex());
        decode_bool(&self.call("GET", &target, &[])?).map_err(protocol("is ancestor"))
    }

    pub fn merge_base(&self, a: &Hash, b: &Hash) -> Result<Option<Hash>, Refusal> {
        let target = format!("/v1/merge-base/{}/{}", a.to_hex(), b.to_hex());
        decode_option_hash(&self.call("GET", &target, &[])?).map_err(protocol("merge base"))
    }

    pub fn rebase(&self, changeset: &Hash, onto: &Hash) -> Result<Hash, Refusal> {
        let target = format!("/v1/rebase/{}/{}", changeset.to_hex(), onto.to_hex());
        decode_hash(&self.call("POST", &target, &[])?).map_err(protocol("rebase"))
    }

    pub fn merge(&self, request: &MergeRequest) -> Result<Hash, Refusal> {
        decode_hash(&self.call("POST", "/v1/merge", &request.encode())?).map_err(protocol("merge"))
    }

    pub fn land(&self, ref_name: &str, changeset: &Hash) -> Result<LandOutcome, Refusal> {
        let target = format!("/v1/land/{}/{}", percent_encode(ref_name, true), changeset.to_hex());
        decode_land(&self.call("POST", &target, &[])?).map_err(protocol("land"))
    }

    pub fn land_forwarded(&self, ref_name: &str, changeset: &Hash) -> Result<LandOutcome, Refusal> {
        let target = format!("/v1/land/{}/{}?forwarded=1", percent_encode(ref_name, true), changeset.to_hex());
        decode_land(&self.call("POST", &target, &[])?).map_err(protocol("land"))
    }

    pub fn get_ref(&self, name: &str) -> Result<Option<Hash>, Refusal> {
        let target = format!("/v1/ref/{}", percent_encode(name, true));
        decode_option_hash(&self.call("GET", &target, &[])?).map_err(protocol("ref"))
    }

    pub fn compare_and_swap(&self, name: &str, expected: Option<Hash>, new: Hash) -> Result<bool, Refusal> {
        let target = format!("/v1/ref/{}", percent_encode(name, true));
        decode_bool(&self.call("POST", &target, &encode_cas(expected.as_ref(), &new))?).map_err(protocol("ref cas"))
    }

    pub fn list_refs(&self, prefix: &str) -> Result<Vec<(String, Hash)>, Refusal> {
        let target = format!("/v1/refs?prefix={}", percent_encode(prefix, false));
        decode_refs(&self.call("GET", &target, &[])?, &self.limits).map_err(protocol("refs"))
    }

    pub fn history(&self, changeset: &Hash, path: &Path, limit: u64) -> Result<Vec<Hash>, Refusal> {
        let target = format!("/v1/history/{}/{}?limit={limit}", changeset.to_hex(), path_segment(path));
        decode_hashes(&self.call("GET", &target, &[])?, self.limits.list_entries_max).map_err(protocol("history"))
    }

    pub fn blame(&self, changeset: &Hash, path: &Path) -> Result<Vec<(u64, u64, Hash)>, Refusal> {
        let target = format!("/v1/blame/{}/{}", changeset.to_hex(), path_segment(path));
        decode_blame(&self.call("GET", &target, &[])?, self.limits.list_entries_max).map_err(protocol("blame"))
    }

    pub fn write(&self, request: &WriteRequest) -> Result<WriteResponse, Refusal> {
        WriteResponse::decode(&self.call("POST", "/v1/write", &request.encode())?).map_err(protocol("write"))
    }
}

impl ObjectSource for RemoteRepo {
    fn get(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        self.object(namespace, key)
    }
    fn get_many(&self, wants: &[(Namespace, Hash)]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        self.objects(wants)
    }
    fn get_frames(&self, wants: &[(Namespace, Hash)]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        self.frames(wants)
    }
}

impl FrameSource for RemoteRepo {
    fn frames(&self, wants: &[(Namespace, Hash)]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        RemoteRepo::frames(self, wants)
    }
}
