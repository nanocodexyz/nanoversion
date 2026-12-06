use crate::step::Call;
use nanoversion_auth::Keyring;
use nanoversion_core::codec::{DecodeError, Reader};
use nanoversion_core::{Canary, Refusal, StoreError};
use nanoversion_http::{Request, Response};
use nanoversion_protocol::wire::Limits;
use nanoversion_protocol::{Auth, authorize_request, refusal_response};

pub const AUTH_KEYS_BYTES_MAX: u64 = 4096;
pub const AUTH_REPO_BYTES_MAX: u64 = 255;
pub const AUTHORIZATION_BYTES_MAX: u64 = 2048;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EdgeAuth {
    pub keys: String,
    pub repo: String,
    pub now_s: u64,
    pub authorization: Option<String>,
}

pub fn authorize_call(edge: &EdgeAuth, call: Call, limits: &Limits, canary: Canary) -> Result<Call, Response> {
    let keyring = Keyring::parse(&edge.keys).map_err(|error| {
        refusal_response(&Refusal::Store(StoreError::Unavailable {
            what: format!("edge auth keys: {error:?}"),
        }))
    })?;
    let auth = Auth {
        keyring,
        repo: edge.repo.clone(),
        canary,
    };
    let request = Request {
        method: call.method,
        target: call.target,
        headers: edge
            .authorization
            .iter()
            .map(|value| ("authorization".to_string(), value.clone()))
            .collect(),
        body: call.body,
    };
    if let Err(refusal) = authorize_request(&auth, &request, limits, edge.now_s) {
        return Err(refusal_response(&refusal));
    }
    Ok(Call {
        round: call.round,
        method: request.method,
        target: request.target,
        body: request.body,
    })
}

pub fn decode_edge_auth(reader: &mut Reader) -> Result<EdgeAuth, DecodeError> {
    let keys = reader.str(AUTH_KEYS_BYTES_MAX)?.to_string();
    let repo = reader.str(AUTH_REPO_BYTES_MAX)?.to_string();
    let now_s = reader.u64()?;
    let authorization = reader.str(AUTHORIZATION_BYTES_MAX)?;
    Ok(EdgeAuth {
        keys,
        repo,
        now_s,
        authorization: (!authorization.is_empty()).then(|| authorization.to_string()),
    })
}
