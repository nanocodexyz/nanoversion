use crate::prng::Prng;
use crate::sim::{Checked, Invariant, Violation};
use nanoversion_core::{
    Canary, Config, Hash, Kind, LandOutcome, MemoryStore, Namespace, ObjectStore, Path, RefStore, Refusal, Repo, StoreError,
};
use nanoversion_http::{Handler, Request};
use nanoversion_protocol::wire::decode_land;
use nanoversion_protocol::{
    Edit, Forward, Limits, Peers, REFUSAL_HEADER, RepoService, WriteRequest, decode_refusal, percent_encode, ref_owner,
};
use std::sync::{Arc, Mutex, OnceLock, Weak};

pub const PEERS_SERVERS_MIN: u64 = 2;
pub const PEERS_SERVERS_MAX: u64 = 5;
pub const PEERS_STEPS_MAX: u64 = 200;
pub const PEERS_STALE_PER_MILLE: u64 = 300;
pub const PEERS_LAND_ONLY_PER_MILLE: u64 = 300;
const REFS: [&str; 5] = ["main", "team/0", "team/1", "team/2", "deploy/prd"];
const PATHS: [&str; 4] = ["a.txt", "dir/b.txt", "dir/sub/c.txt", "d.txt"];

type Swaps = Arc<Mutex<Vec<(u64, String)>>>;

struct Seat {
    index: u64,
    shared: Arc<MemoryStore>,
    swaps: Swaps,
}

impl ObjectStore for Seat {
    fn put(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) -> Result<(), StoreError> {
        self.shared.put(namespace, key, bytes)
    }
    fn get(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        self.shared.get(namespace, key)
    }
}

impl RefStore for Seat {
    fn get_ref(&self, name: &str) -> Result<Option<Hash>, StoreError> {
        self.shared.get_ref(name)
    }
    fn compare_and_swap(&self, name: &str, expected: Option<Hash>, new: Hash) -> Result<bool, StoreError> {
        let swapped = self.shared.compare_and_swap(name, expected, new)?;
        if swapped {
            self.swaps.lock().expect("sim swaps").push((self.index, name.to_string()));
        }
        Ok(swapped)
    }
    fn list_refs(&self, prefix: &str) -> Result<Vec<(String, Hash)>, StoreError> {
        self.shared.list_refs(prefix)
    }
}

type Servers = Arc<OnceLock<Vec<Weak<RepoService<Seat>>>>>;

struct Link {
    servers: Servers,
    to: usize,
    hops: Arc<Mutex<u64>>,
}

impl Forward for Link {
    fn land_forwarded(&self, name: &str, changeset: &Hash) -> Result<LandOutcome, Refusal> {
        *self.hops.lock().expect("sim hops") += 1;
        let server = self.servers.get().expect("servers linked")[self.to]
            .upgrade()
            .expect("peer server alive");
        let request = Request {
            method: "POST".to_string(),
            target: format!("/v1/land/{}/{}?forwarded=1", percent_encode(name, true), changeset.to_hex()),
            headers: Vec::new(),
            body: Vec::new(),
        };
        let response = server.handle(request);
        if response.header(REFUSAL_HEADER).is_some() {
            return Err(decode_refusal(&response.body, &Limits::standard()).expect("peer refusal decodes"));
        }
        Ok(decode_land(&response.body).expect("peer land decodes"))
    }
}

fn violation(step: u64, detail: String) -> Violation {
    Violation {
        invariant: Invariant::Peers,
        step,
        detail,
        trace: String::new(),
    }
}

pub fn run(seed: u64, steps: u64, canary: Canary) -> Checked<u64> {
    let mut rng = Prng::new(seed ^ 0x5045_4552);
    let count = rng.between(PEERS_SERVERS_MIN, PEERS_SERVERS_MAX);
    let shared = Arc::new(MemoryStore::new());
    let swaps: Swaps = Arc::new(Mutex::new(Vec::new()));
    let hops = Arc::new(Mutex::new(0u64));
    let linked: Servers = Arc::new(OnceLock::new());
    let config = Config {
        canary,
        ..Config::standard()
    };
    let servers: Vec<Arc<RepoService<Seat>>> = (0..count)
        .map(|index| {
            let seat = Seat {
                index,
                shared: Arc::clone(&shared),
                swaps: Arc::clone(&swaps),
            };
            let remotes = (0..count)
                .map(|to| {
                    (to != index).then(|| {
                        Box::new(Link {
                            servers: Arc::clone(&linked),
                            to: to as usize,
                            hops: Arc::clone(&hops),
                        }) as Box<dyn Forward>
                    })
                })
                .collect();
            let service = RepoService::new(Repo::new(seat, config.clone()), Limits::standard()).with_peers(Peers { index, remotes });
            Arc::new(service)
        })
        .collect();
    assert!(linked.set(servers.iter().map(Arc::downgrade).collect()).is_ok());
    let mut heads: Vec<Vec<Hash>> = vec![Vec::new(); REFS.len()];
    let mut digest: u64 = 0;
    for step in 0..steps.min(PEERS_STEPS_MAX) {
        let at = rng.index(servers.len());
        let which = rng.index(REFS.len());
        let name = REFS[which];
        let parent = match heads[which].len() {
            0 => None,
            length if rng.chance(PEERS_STALE_PER_MILLE) => Some(heads[which][rng.index(length)]),
            length => Some(heads[which][length - 1]),
        };
        let path = Path::new(PATHS[rng.index(PATHS.len())]).expect("sim path");
        let bytes = format!("{name} {step} {}\n", rng.below(4)).into_bytes();
        let write = WriteRequest {
            parent,
            author: "sim".to_string(),
            message: format!("peers {step}"),
            time_ms: step,
            edits: vec![Edit {
                path,
                content: Some((Kind::File, bytes)),
            }],
            land: (!rng.chance(PEERS_LAND_ONLY_PER_MILLE)).then(|| name.to_string()),
        };
        let landing = write.land.is_some();
        let before_hops = *hops.lock().expect("sim hops");
        let response = servers[at].handle(Request {
            method: "POST".to_string(),
            target: "/v1/write".to_string(),
            headers: Vec::new(),
            body: write.encode(),
        });
        let after_hops = *hops.lock().expect("sim hops");
        let forwarded = after_hops - before_hops;
        let owner = ref_owner(name, count);
        let expected_hops = u64::from(landing && owner != at as u64);
        if forwarded != expected_hops {
            return Err(violation(
                step,
                format!("write to server {at} of {name} (owner {owner}) took {forwarded} hops, wanted {expected_hops}"),
            ));
        }
        for (server, swapped) in swaps.lock().expect("sim swaps").drain(..) {
            let wanted = ref_owner(&swapped, count);
            if server != wanted {
                return Err(violation(
                    step,
                    format!("server {server} moved {swapped}, which server {wanted} owns, of {count}"),
                ));
            }
        }
        let head = shared.get_ref(name).expect("memory ref");
        if response.status == 200 && landing {
            let landed = nanoversion_protocol::WriteResponse::decode(&response.body)
                .expect("write response decodes")
                .landed;
            let Some(LandOutcome::Landed { changeset, .. }) = landed else {
                return Err(violation(step, format!("write to {name} answered 200 without a land: {landed:?}")));
            };
            let on_ref = match head {
                Some(head) => servers[at].repo.is_ancestor(&changeset, &head).expect("is_ancestor"),
                None => false,
            };
            if !on_ref {
                return Err(violation(
                    step,
                    format!("land of {changeset:?} on {name} is not on the ref {head:?}"),
                ));
            }
        }
        if let Some(head) = head
            && heads[which].last() != Some(&head)
        {
            heads[which].push(head);
        }
        digest = digest.rotate_left(7) ^ u64::from(response.status) ^ (forwarded << 16);
    }
    Ok(digest)
}
