use crate::prng::Prng;
use crate::sim::{Checked, Invariant, Violation};
use nanoversion_auth::{Claims, Keyring, Scope, hex_encode};
use nanoversion_core::{Canary, Change, Changeset, Config, Hash, Kind, MemoryStore, Path, RefStore, Repo};
use nanoversion_http::{Handler, Request, Response};
use nanoversion_protocol::wire::encode_cas;
use nanoversion_protocol::{Auth, Edit, Gate, Limits, RepoService, WriteRequest, percent_encode};
use nanoversion_wasm::{Call, EdgeAuth, authorize_call};

pub const AUTH_STEPS_MAX: u64 = 300;
pub const AUTH_NOW_S: u64 = 1_800_000_000;
pub const AUTH_EXPIRY_SPREAD_S: u64 = 120;
pub const AUTH_FORGED_PER_MILLE: u64 = 150;
pub const AUTH_MISSING_PER_MILLE: u64 = 50;
pub const AUTH_GARBAGE_PER_MILLE: u64 = 50;
const REPO: &str = "default";
const REPOS: [&str; 3] = ["default", "other", "*"];
const REFS: [&str; 3] = ["main", "agents/a1", "deploy/prd"];
const PREFIXES: [&str; 4] = ["", "agents/", "deploy/", "main"];
const KEY_IDS: [&str; 3] = ["k2", "k1", "k0"];
const VERIFIED_KEYS: usize = 2;
const SCOPES: [Scope; 3] = [Scope::Read, Scope::Land, Scope::Admin];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind2 {
    Land,
    Write,
    Swap,
    Read,
}

struct Token {
    header: Option<String>,
    claims: Option<Claims>,
    authentic: bool,
}

struct Scenario {
    rng: Prng,
    minting: Keyring,
    keys_text: String,
    gate: Gate<RepoService<MemoryStore>>,
    canary: Canary,
    step: u64,
    digest: u64,
}

fn now_s() -> u64 {
    AUTH_NOW_S
}

fn violation(step: u64, detail: String) -> Violation {
    Violation {
        invariant: Invariant::Auth,
        step,
        detail,
        trace: String::new(),
    }
}

pub fn run(seed: u64, steps: u64, canary: Canary) -> Checked<u64> {
    let mut rng = Prng::new(seed ^ 0x4155_5448);
    let entries: Vec<String> = KEY_IDS
        .iter()
        .map(|id| {
            let secret: Vec<u8> = (0..32).map(|_| rng.below(256) as u8).collect();
            format!("{id}:{}", hex_encode(&secret))
        })
        .collect();
    let minting = Keyring::parse(&entries.join(",")).expect("minting keyring");
    let keys_text = entries[..VERIFIED_KEYS].join("\n");
    let verifying = Keyring::parse(&keys_text).expect("verifying keyring");
    let limits = Limits::standard();
    let service = RepoService::new(Repo::new(MemoryStore::new(), Config::standard()), limits);
    let auth = Auth {
        keyring: verifying,
        repo: REPO.to_string(),
        canary,
    };
    let mut gate = Gate::new(service, Some(auth), limits);
    gate.clock = now_s;
    let mut scenario = Scenario {
        rng,
        minting,
        keys_text,
        gate,
        canary,
        step: 0,
        digest: 0,
    };
    for _ in 0..steps.min(AUTH_STEPS_MAX) {
        scenario.step()?;
        scenario.step += 1;
    }
    Ok(scenario.digest)
}

impl Scenario {
    fn claims(&mut self) -> Claims {
        let expires_s = AUTH_NOW_S - AUTH_EXPIRY_SPREAD_S + self.rng.below(2 * AUTH_EXPIRY_SPREAD_S + 1);
        Claims {
            key_id: KEY_IDS[self.rng.index(KEY_IDS.len())].to_string(),
            repo: REPOS[self.rng.index(REPOS.len())].to_string(),
            scope: SCOPES[self.rng.index(SCOPES.len())],
            refs_prefix: PREFIXES[self.rng.index(PREFIXES.len())].to_string(),
            expires_s,
            subject: format!("agent-{}", self.rng.below(8)),
        }
    }

    fn token(&mut self) -> Token {
        if self.rng.chance(AUTH_MISSING_PER_MILLE) {
            return Token {
                header: None,
                claims: None,
                authentic: false,
            };
        }
        if self.rng.chance(AUTH_GARBAGE_PER_MILLE) {
            let garbage = [
                "Bearer ",
                "Bearer nv1.",
                "Basic abc",
                "Bearer nv1.AAAA.AAAA",
                "Bearer nv1..",
                "Bearer nv1.@@.@@",
            ];
            return Token {
                header: Some(garbage[self.rng.index(garbage.len())].to_string()),
                claims: None,
                authentic: false,
            };
        }
        let claims = self.claims();
        let token = self.minting.mint(&claims);
        if self.rng.chance(AUTH_FORGED_PER_MILLE) {
            let mut wanted = claims.clone();
            wanted.scope = Scope::Admin;
            wanted.repo = "*".to_string();
            wanted.refs_prefix = String::new();
            wanted.expires_s = AUTH_NOW_S + AUTH_EXPIRY_SPREAD_S;
            let escalated = self.minting.mint(&wanted);
            let (payload, _) = escalated.rsplit_once('.').expect("token has a mac");
            let (_, mac) = token.rsplit_once('.').expect("token has a mac");
            let forged = format!("{payload}.{mac}");
            let authentic = forged == escalated;
            return Token {
                header: Some(format!("Bearer {forged}")),
                claims: Some(wanted),
                authentic,
            };
        }
        Token {
            header: Some(format!("Bearer {token}")),
            claims: Some(claims),
            authentic: true,
        }
    }

    fn allowed(token: &Token, kind: Kind2, ref_name: &str) -> (bool, bool) {
        let Some(claims) = token.claims.as_ref().filter(|_| token.authentic) else {
            return (false, false);
        };
        let verified = KEY_IDS[..VERIFIED_KEYS].contains(&claims.key_id.as_str()) && AUTH_NOW_S < claims.expires_s;
        if !verified {
            return (false, false);
        }
        let need = match kind {
            Kind2::Read => Scope::Read,
            Kind2::Land | Kind2::Write => Scope::Land,
            Kind2::Swap => Scope::Admin,
        };
        let repo = claims.repo == REPO || claims.repo == "*";
        let prefix = need == Scope::Read || ref_name.starts_with(claims.refs_prefix.as_str());
        (true, repo && claims.scope >= need && prefix)
    }

    fn request(&mut self, kind: Kind2, ref_name: &str, head: Option<Hash>) -> Request {
        let path = Path::new(&format!("f/{}", self.step)).expect("sim path");
        let bytes = format!("step {}\n", self.step).into_bytes();
        let repo = &self.gate.inner.repo;
        let encoded_ref = percent_encode(ref_name, true);
        match kind {
            Kind2::Land | Kind2::Swap => {
                let blob = repo.put_blob(&bytes).expect("sim blob");
                let changeset = Changeset {
                    parents: head.into_iter().collect(),
                    author: "sim".to_string(),
                    message: format!("auth step {}", self.step),
                    time_ms: self.step,
                    changes: vec![Change::Put {
                        path,
                        kind: Kind::File,
                        blob,
                        bytes: bytes.len() as u64,
                    }],
                };
                let id = repo.commit(changeset).expect("sim commit");
                if kind == Kind2::Land {
                    post(&format!("/v1/land/{encoded_ref}/{}", id.to_hex()), Vec::new())
                } else {
                    post(&format!("/v1/ref/{encoded_ref}"), encode_cas(head.as_ref(), &id))
                }
            }
            Kind2::Write => {
                let request = WriteRequest {
                    parent: head,
                    author: "sim".to_string(),
                    message: format!("auth write {}", self.step),
                    time_ms: self.step,
                    edits: vec![Edit {
                        path,
                        content: Some((Kind::File, bytes)),
                    }],
                    land: Some(ref_name.to_string()),
                };
                post("/v1/write", request.encode())
            }
            Kind2::Read => Request {
                method: "GET".to_string(),
                target: format!("/v1/ref/{encoded_ref}"),
                headers: Vec::new(),
                body: Vec::new(),
            },
        }
    }

    fn send(&self, request: Request) -> Response {
        let head = Request {
            body: Vec::new(),
            ..request.clone()
        };
        match self.gate.admit(&head) {
            Some(response) => response,
            None => self.gate.handle(request),
        }
    }

    fn step(&mut self) -> Checked<()> {
        let kinds = [Kind2::Land, Kind2::Write, Kind2::Swap, Kind2::Read];
        let kind = kinds[self.rng.index(kinds.len())];
        let ref_name = REFS[self.rng.index(REFS.len())];
        let store = &self.gate.inner.repo.store;
        let before = store.get_ref(ref_name).expect("sim ref");
        let token = self.token();
        let mut request = self.request(kind, ref_name, before);
        if let Some(header) = &token.header {
            request.headers.push(("authorization".to_string(), header.clone()));
        }
        let edge = EdgeAuth {
            keys: self.keys_text.clone(),
            repo: REPO.to_string(),
            now_s: AUTH_NOW_S,
            authorization: token.header.clone(),
        };
        let call = Call {
            round: 0,
            method: request.method.clone(),
            target: request.target.clone(),
            body: request.body.clone(),
        };
        let edge_status = match authorize_call(&edge, call, &self.gate.limits, self.canary) {
            Ok(_) => None,
            Err(response) => Some(response.status),
        };
        let response = self.send(request);
        let after = self.gate.inner.repo.store.get_ref(ref_name).expect("sim ref");
        let (authenticated, allowed) = Scenario::allowed(&token, kind, ref_name);
        let denied = matches!(response.status, 401 | 403);
        self.digest = self.digest.rotate_left(7) ^ u64::from(response.status) ^ (self.step << 16);
        let what = format!("{kind:?} {ref_name} with {:?}: status {}", token.claims, response.status);
        if after != before && !allowed {
            return Err(violation(self.step, format!("ref moved without a token that allows it: {what}")));
        }
        if allowed && denied {
            return Err(violation(self.step, format!("a token that allows it was refused: {what}")));
        }
        if !allowed && !denied {
            return Err(violation(
                self.step,
                format!("a token that does not allow it was not refused: {what}"),
            ));
        }
        if denied && (response.status == 403) != authenticated {
            return Err(violation(self.step, format!("refusal names the wrong failure: {what}")));
        }
        if edge_status.is_some() != denied || edge_status.is_some_and(|status| status != response.status) {
            return Err(violation(
                self.step,
                format!("edge authorized differently ({edge_status:?}): {what}"),
            ));
        }
        Ok(())
    }
}

fn post(target: &str, body: Vec<u8>) -> Request {
    Request {
        method: "POST".to_string(),
        target: target.to_string(),
        headers: Vec::new(),
        body,
    }
}
