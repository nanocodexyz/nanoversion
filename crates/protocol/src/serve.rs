use crate::combiner::{Combiner, CombinerConfig, Landed};
use crate::refusal::refusal_response;
use crate::remote::RemoteRepo;
use crate::source::serve_objects;
use crate::url::{percent_decode, query_param};
use crate::wire::{
    Limits, MergeRequest, WriteRequest, WriteResponse, decode_cas, encode_blame, encode_bool, encode_changes, encode_file, encode_hash,
    encode_hashes, encode_land, encode_option_hash, encode_refs,
};
use nanoversion_core::cache::TreeCache;
use nanoversion_core::codec::DecodeError;
use nanoversion_core::{Canary, Change, Changeset, Hash, LandOutcome, ObjectStore, Path, RefStore, Refusal, Repo};
use nanoversion_http::{Handler, Reply, Request, Response};
use std::collections::BTreeMap;
use std::sync::Arc;

pub struct RepoService<S> {
    pub repo: Arc<Repo<S>>,
    pub limits: Limits,
    pub combiner: Option<Combiner<S>>,
    pub peers: Option<Peers>,
}

pub trait Forward: Send + Sync {
    fn land_forwarded(&self, name: &str, changeset: &Hash) -> Result<LandOutcome, Refusal>;
}

impl Forward for RemoteRepo {
    fn land_forwarded(&self, name: &str, changeset: &Hash) -> Result<LandOutcome, Refusal> {
        RemoteRepo::land_forwarded(self, name, changeset)
    }
}

pub struct Peers {
    pub index: u64,
    pub remotes: Vec<Option<Box<dyn Forward>>>,
}

impl Peers {
    fn owner(&self, name: &str, canary: Canary) -> Option<&dyn Forward> {
        let servers = self.remotes.len() as u64;
        let owner = match canary {
            Canary::ForwardMisroutes => (ref_owner(name, servers) + 1) % servers,
            _ => ref_owner(name, servers),
        };
        self.remotes[owner as usize].as_deref()
    }
}

const REF_OWNER_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const REF_OWNER_PRIME: u64 = 0x0000_0100_0000_01b3;

pub fn ref_owner(name: &str, servers: u64) -> u64 {
    assert!(servers > 0);
    let folded = name.bytes().fold(REF_OWNER_OFFSET, |state, byte| {
        (state ^ u64::from(byte)).wrapping_mul(REF_OWNER_PRIME)
    });
    folded % servers
}

struct StagedWrite {
    candidate: Hash,
    changeset: Changeset,
    changeset_bytes: Vec<u8>,
    blobs: Vec<(Hash, Vec<u8>)>,
    land: String,
}

impl<S: ObjectStore + RefStore + 'static> Handler for RepoService<S> {
    fn handle(&self, request: Request) -> Response {
        self.answer(&request).with_header(crate::ID_HEADER, Hash::SCHEME)
    }

    fn handle_async(&self, request: Request, reply: Reply) {
        let reply = reply.map(|response| response.with_header(crate::ID_HEADER, Hash::SCHEME));
        let endpoint = split(&request).map(|(endpoint, _)| endpoint).unwrap_or_default();
        let lands = request.method == "POST" && matches!(endpoint, "land" | "write");
        let scheme_ok = request.header(crate::ID_HEADER).is_none_or(|scheme| scheme == Hash::SCHEME);
        if !lands || !scheme_ok {
            return reply.send(self.answer(&request));
        }
        let finish = move |result: Result<Vec<u8>, Refusal>| reply.send(respond(result));
        if endpoint == "write" {
            let decoded_req = match decoded(WriteRequest::decode(&request.body, &self.limits), "changes_max") {
                Ok(decoded_req) => decoded_req,
                Err(refusal) => return finish(Err(refusal)),
            };
            if let Some(combiner) = &self.combiner
                && let Some(name) = &decoded_req.land
                && self.owns_locally(name)
            {
                return match self.stage_write(decoded_req) {
                    Err(refusal) => finish(Err(refusal)),
                    Ok(staged) => {
                        let candidate = staged.candidate;
                        combiner.write_land_then(
                            &staged.land,
                            candidate,
                            staged.changeset,
                            staged.changeset_bytes,
                            staged.blobs,
                            Box::new(move |result| {
                                finish(result.map(|landed| {
                                    let changeset = match &landed {
                                        LandOutcome::Landed { changeset, .. } => *changeset,
                                    };
                                    WriteResponse {
                                        changeset,
                                        landed: Some(landed),
                                    }
                                    .encode()
                                }))
                            }),
                        );
                    }
                };
            }
            return match self.write_commit_request(decoded_req) {
                Err(refusal) => finish(Err(refusal)),
                Ok((changeset, None)) => finish(Ok(WriteResponse { changeset, landed: None }.encode())),
                Ok((changeset, Some(name))) => self.land_then(
                    &name,
                    &changeset,
                    false,
                    Box::new(move |result| {
                        finish(result.map(|landed| {
                            WriteResponse {
                                changeset,
                                landed: Some(landed),
                            }
                            .encode()
                        }))
                    }),
                ),
            };
        }
        match land_args(&request) {
            Err(refusal) => finish(Err(refusal)),
            Ok((name, changeset, forwarded)) => self.land_then(
                &name,
                &changeset,
                forwarded,
                Box::new(move |result| finish(result.map(|landed| encode_land(&landed)))),
            ),
        }
    }
}

fn respond(result: Result<Vec<u8>, Refusal>) -> Response {
    match result {
        Ok(body) => Response::new(200, body).with_header("content-type", crate::BINARY_TYPE),
        Err(refusal) => refusal_response(&refusal),
    }
}

fn land_args(request: &Request) -> Result<(String, Hash, bool), Refusal> {
    let (_, rest) = split(request)?;
    let (name, changeset) = rest.rsplit_once('/').ok_or_else(|| Refusal::Invalid {
        what: format!("land {rest:?}"),
    })?;
    let forwarded = query_param(request.query(), "forwarded").is_some();
    Ok((ref_arg(name)?, hash_arg(changeset)?, forwarded))
}

impl<S: ObjectStore + RefStore + 'static> RepoService<S> {
    fn answer(&self, request: &Request) -> Response {
        if let Some(scheme) = request.header(crate::ID_HEADER)
            && scheme != Hash::SCHEME
        {
            return refusal_response(&Refusal::Invalid {
                what: format!("object id scheme {scheme}, this server uses {}", Hash::SCHEME),
            });
        }
        let objects = match &self.combiner {
            Some(combiner) => serve_objects(&combiner.view(), request, &self.limits),
            None => serve_objects(&*self.repo, request, &self.limits),
        };
        if let Some(response) = objects {
            return response;
        }
        let result = if request.method == "POST" {
            self.route_post(request)
        } else if request.method == "GET" {
            self.route_get(request)
        } else {
            Err(Refusal::Invalid {
                what: format!("method {}", request.method),
            })
        };
        respond(result)
    }
}

pub fn ref_name_check(name: &str) -> Result<(), Refusal> {
    let valid = !name.is_empty()
        && name.len() <= crate::REF_NAME_BYTES_MAX
        && name.split('/').all(|part| !part.is_empty() && part != "." && part != "..")
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'/'));
    if !valid {
        return Err(Refusal::Invalid {
            what: format!("ref name {name:?}"),
        });
    }
    Ok(())
}

fn decoded<T>(result: Result<T, DecodeError>, bound: &'static str) -> Result<T, Refusal> {
    result.map_err(|error| match error {
        DecodeError::Length { length_max, .. } => Refusal::Full { bound, value: length_max },
        error => Refusal::Invalid {
            what: format!("decode: {error:?}"),
        },
    })
}

fn hash_arg(text: &str) -> Result<Hash, Refusal> {
    Hash::from_hex(text).map_err(|error| Refusal::Invalid {
        what: format!("hash {text:?}: {error:?}"),
    })
}

fn two_hashes(rest: &str) -> Result<(Hash, Hash), Refusal> {
    let (first, second) = rest.split_once('/').ok_or_else(|| Refusal::Invalid {
        what: format!("two hashes {rest:?}"),
    })?;
    Ok((hash_arg(first)?, hash_arg(second)?))
}

fn hash_and_path(rest: &str) -> Result<(Hash, Path), Refusal> {
    let (hash, path) = rest.split_once('/').ok_or_else(|| Refusal::Invalid {
        what: format!("hash and path {rest:?}"),
    })?;
    let text = percent_decode(path).ok_or_else(|| Refusal::Invalid {
        what: format!("path encoding {path:?}"),
    })?;
    let path = Path::new(&text).map_err(|error| Refusal::Invalid {
        what: format!("path {text:?}: {error:?}"),
    })?;
    Ok((hash_arg(hash)?, path))
}

fn ref_arg(text: &str) -> Result<String, Refusal> {
    let name = percent_decode(text).ok_or_else(|| Refusal::Invalid {
        what: format!("ref encoding {text:?}"),
    })?;
    ref_name_check(&name)?;
    Ok(name)
}

fn split(request: &Request) -> Result<(&str, &str), Refusal> {
    let path = request.path().strip_prefix("/v1/").ok_or_else(|| Refusal::Invalid {
        what: format!("path {}", request.path()),
    })?;
    Ok(path.split_once('/').unwrap_or((path, "")))
}

impl<S: ObjectStore + RefStore + 'static> RepoService<S> {
    pub fn new(mut repo: Repo<S>, limits: Limits) -> Self {
        if repo.config.land_tree_cache_entries_max > 0 {
            repo.tree_cache = Arc::new(TreeCache::new(repo.config.land_tree_cache_entries_max));
        }
        Self {
            repo: Arc::new(repo),
            limits,
            combiner: None,
            peers: None,
        }
    }

    pub fn with_peers(mut self, peers: Peers) -> Self {
        assert!((peers.index as usize) < peers.remotes.len());
        assert!(peers.remotes[peers.index as usize].is_none());
        if let Some(combiner) = &mut self.combiner {
            combiner.share_trees();
        }
        self.peers = Some(peers);
        self
    }

    pub fn with_combiner(mut self, mut config: CombinerConfig) -> Self {
        config.capture_trees &= self.peers.is_none();
        self.combiner = Some(Combiner::new(Arc::clone(&self.repo), config));
        self
    }

    fn root_tree_cached(&self, changeset: &Hash) -> Result<Hash, Refusal> {
        if let Some(combiner) = &self.combiner
            && let Some(root) = combiner.cached_root(changeset)
        {
            return Ok(root);
        }
        self.repo.root_tree(changeset)
    }

    fn read_file_cached(&self, changeset: &Hash, path: &Path) -> Result<Option<Vec<u8>>, Refusal> {
        if let Some(combiner) = &self.combiner {
            return combiner.read_file_cached(changeset, path);
        }
        self.repo.read_file(changeset, path)
    }

    fn owns_locally(&self, name: &str) -> bool {
        self.peers
            .as_ref()
            .is_none_or(|peers| peers.owner(name, self.repo.config.canary).is_none())
    }

    fn land_then(&self, name: &str, changeset: &Hash, forwarded: bool, reply: Landed) {
        if let Some(peers) = &self.peers
            && !forwarded
            && let Some(remote) = peers.owner(name, self.repo.config.canary)
        {
            return reply(remote.land_forwarded(name, changeset));
        }
        match &self.combiner {
            Some(combiner) => combiner.land_then(name, changeset, reply),
            None => reply(self.repo.land(name, changeset)),
        }
    }

    fn land(&self, name: &str, changeset: &Hash, forwarded: bool) -> Result<LandOutcome, Refusal> {
        if let Some(peers) = &self.peers
            && !forwarded
            && let Some(remote) = peers.owner(name, self.repo.config.canary)
        {
            return remote.land_forwarded(name, changeset);
        }
        match &self.combiner {
            Some(combiner) => combiner.land(name, changeset),
            None => self.repo.land(name, changeset),
        }
    }

    fn route_get(&self, request: &Request) -> Result<Vec<u8>, Refusal> {
        match &self.combiner {
            Some(combiner) => self.route_get_in(&combiner.view(), request),
            None => self.route_get_in(&self.repo, request),
        }
    }

    fn route_get_in<T: ObjectStore + RefStore>(&self, repo: &Repo<T>, request: &Request) -> Result<Vec<u8>, Refusal> {
        let (endpoint, rest) = split(request)?;
        match endpoint {
            "health" => Ok(b"ok".to_vec()),
            "changeset" => Ok(repo.changeset(&hash_arg(rest)?)?.encode()),
            "root-tree" => Ok(encode_hash(&self.root_tree_cached(&hash_arg(rest)?)?)),
            "diff" => {
                let (from, to) = two_hashes(rest)?;
                Ok(encode_changes(&repo.diff(&from, &to)?))
            }
            "merge-base" => {
                let (a, b) = two_hashes(rest)?;
                Ok(encode_option_hash(repo.merge_base(&a, &b)?.as_ref()))
            }
            "is-ancestor" => {
                let (a, b) = two_hashes(rest)?;
                Ok(encode_bool(repo.is_ancestor(&a, &b)?))
            }
            "ref" => Ok(encode_option_hash(repo.store.get_ref(&ref_arg(rest)?)?.as_ref())),
            "refs" => {
                let prefix = query_param(request.query(), "prefix").unwrap_or_default();
                let refs = repo.store.list_refs(&prefix)?;
                if refs.len() as u64 > self.limits.list_entries_max {
                    return Err(Refusal::Full {
                        bound: "list_entries_max",
                        value: self.limits.list_entries_max,
                    });
                }
                Ok(encode_refs(&refs))
            }
            "history" => {
                let (changeset, path) = hash_and_path(rest)?;
                let limit = match query_param(request.query(), "limit") {
                    Some(text) => text.parse::<u64>().map_err(|_| Refusal::Invalid {
                        what: format!("limit {text:?}"),
                    })?,
                    None => repo.config.history_entries_max,
                };
                Ok(encode_hashes(&repo.history(&changeset, &path, limit)?))
            }
            "blame" => {
                let (changeset, path) = hash_and_path(rest)?;
                Ok(encode_blame(&repo.blame(&changeset, &path)?))
            }
            "file" => {
                let (changeset, path) = hash_and_path(rest)?;
                Ok(encode_file(self.read_file_cached(&changeset, &path)?.as_deref()))
            }
            _ => Err(Refusal::Invalid {
                what: format!("no endpoint GET {}", request.path()),
            }),
        }
    }

    fn route_post(&self, request: &Request) -> Result<Vec<u8>, Refusal> {
        match &self.combiner {
            Some(combiner) => self.route_post_in(&combiner.view(), request),
            None => self.route_post_in(&self.repo, request),
        }
    }

    fn route_post_in<T: ObjectStore + RefStore>(&self, repo: &Repo<T>, request: &Request) -> Result<Vec<u8>, Refusal> {
        let (endpoint, rest) = split(request)?;
        let body = &request.body;
        match endpoint {
            "blob" => Ok(encode_hash(&repo.put_blob(body)?)),
            "commit" => {
                let changeset = decoded(Changeset::decode(body, &self.limits.changeset()), "changes_max")?;
                Ok(encode_hash(&repo.commit(changeset)?))
            }
            "rebase" => {
                let (changeset, onto) = two_hashes(rest)?;
                Ok(encode_hash(&repo.rebase(&changeset, &onto)?))
            }
            "merge" => {
                let merge = decoded(MergeRequest::decode(body, &self.limits), "text_bytes_max")?;
                Ok(encode_hash(&repo.merge(
                    &merge.ours,
                    &merge.theirs,
                    &merge.author,
                    &merge.message,
                    merge.time_ms,
                )?))
            }
            "land" => {
                let (name, changeset, forwarded) = land_args(request)?;
                Ok(encode_land(&self.land(&name, &changeset, forwarded)?))
            }
            "ref" => {
                let name = ref_arg(rest)?;
                let (expected, new) = decoded(decode_cas(body), "ref")?;
                Ok(encode_bool(repo.store.compare_and_swap(&name, expected, new)?))
            }
            "write" => self.write(body),
            _ => Err(Refusal::Invalid {
                what: format!("no endpoint POST {}", request.path()),
            }),
        }
    }

    fn write(&self, body: &[u8]) -> Result<Vec<u8>, Refusal> {
        let request = decoded(WriteRequest::decode(body, &self.limits), "changes_max")?;
        if let Some(combiner) = &self.combiner
            && let Some(name) = &request.land
            && self.owns_locally(name)
        {
            let staged = self.stage_write(request)?;
            let landed = combiner.write_land(
                &staged.land,
                staged.candidate,
                staged.changeset,
                staged.changeset_bytes,
                staged.blobs,
            )?;
            let changeset = match &landed {
                LandOutcome::Landed { changeset, .. } => *changeset,
            };
            return Ok(WriteResponse {
                changeset,
                landed: Some(landed),
            }
            .encode());
        }
        let (id, land) = self.write_commit_request(request)?;
        let landed = match &land {
            Some(name) => Some(self.land(name, &id, false)?),
            None => None,
        };
        Ok(WriteResponse { changeset: id, landed }.encode())
    }

    fn stage_write(&self, request: WriteRequest) -> Result<StagedWrite, Refusal> {
        let land = request.land.expect("staged write has land target");
        ref_name_check(&land)?;
        let mut changes: BTreeMap<Path, Change> = BTreeMap::new();
        let mut blobs: Vec<(Hash, Vec<u8>)> = Vec::with_capacity(request.edits.len());
        for edit in request.edits {
            let change = match edit.content {
                Some((kind, bytes)) => {
                    if bytes.len() as u64 > self.repo.config.blob_bytes_max {
                        return Err(Refusal::Full {
                            bound: "blob_bytes_max",
                            value: bytes.len() as u64,
                        });
                    }
                    let blob = Hash::of(&bytes);
                    let len = bytes.len() as u64;
                    blobs.push((blob, bytes));
                    Change::Put {
                        path: edit.path.clone(),
                        kind,
                        blob,
                        bytes: len,
                    }
                }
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
        self.repo.check_limits(&changeset)?;
        let changeset_bytes = changeset.encode();
        let candidate = Hash::of(&changeset_bytes);
        Ok(StagedWrite {
            candidate,
            changeset,
            changeset_bytes,
            blobs,
            land,
        })
    }

    fn write_commit_request(&self, request: WriteRequest) -> Result<(Hash, Option<String>), Refusal> {
        if let Some(name) = &request.land {
            ref_name_check(name)?;
        }
        let mut changes: BTreeMap<Path, Change> = BTreeMap::new();
        for edit in request.edits {
            let change = match edit.content {
                Some((kind, bytes)) => Change::Put {
                    path: edit.path.clone(),
                    kind,
                    blob: self.repo.put_blob(&bytes)?,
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
        let id = match (&request.land, &self.combiner) {
            (Some(_), Some(_)) => self.repo.commit_for_land(changeset)?,
            _ => self.repo.commit(changeset)?,
        };
        Ok((id, request.land))
    }
}
