use crate::refusal::refusal_response;
use crate::url::percent_decode;
use crate::wire::{Limits, WriteRequest};
use nanoversion_auth::{Claims, Denial, Keyring, Scope, authorize, bearer, scope_for};
use nanoversion_core::{Canary, Refusal};
use nanoversion_http::{Handler, Reply, Request, Response};

#[derive(Debug, Clone)]
pub struct Auth {
    pub keyring: Keyring,
    pub repo: String,
    pub canary: Canary,
}

pub fn denied(denial: Denial) -> Refusal {
    if denial.authenticated() {
        Refusal::Forbidden { reason: denial.reason() }
    } else {
        Refusal::Unauthenticated { reason: denial.reason() }
    }
}

pub fn system_now_s() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

fn endpoint(path: &str) -> (&str, &str) {
    match path.strip_prefix("/v1/") {
        Some(rest) => rest.split_once('/').unwrap_or((rest, "")),
        None => ("", ""),
    }
}

fn ref_text(text: &str) -> Result<String, Refusal> {
    percent_decode(text).ok_or_else(|| Refusal::Invalid {
        what: format!("ref encoding {text:?}"),
    })
}

enum Body {
    Read,
    Unread,
}

fn ref_of(request: &Request, body: Body, limits: &Limits) -> Result<Option<String>, Refusal> {
    let (name, rest) = endpoint(request.path());
    match (request.method.as_str(), name) {
        ("POST", "land") => {
            let (name, _) = rest.rsplit_once('/').ok_or_else(|| Refusal::Invalid {
                what: format!("land {rest:?}"),
            })?;
            Ok(Some(ref_text(name)?))
        }
        ("POST", "ref") => Ok(Some(ref_text(rest)?)),
        ("POST", "write") => match body {
            Body::Unread => Ok(None),
            Body::Read => WriteRequest::land_ref(&request.body, limits).map_err(|error| Refusal::Invalid {
                what: format!("decode: {error:?}"),
            }),
        },
        _ => Ok(None),
    }
}

pub fn required_scope(request: &Request) -> Option<Scope> {
    scope_for(&request.method, endpoint(request.path()).0)
}

fn check(auth: &Auth, request: &Request, body: Body, limits: &Limits, now_s: u64) -> Result<Option<Claims>, Refusal> {
    let Some(scope) = required_scope(request) else {
        return Ok(None);
    };
    let token = bearer(request.header("authorization")).map_err(denied)?;
    let claims = auth.keyring.verify(token, now_s, auth.canary).map_err(denied)?;
    let ref_name = if scope >= Scope::Land {
        ref_of(request, body, limits)?
    } else {
        None
    };
    authorize(&claims, &auth.repo, scope, ref_name.as_deref(), auth.canary).map_err(denied)?;
    Ok(Some(claims))
}

pub fn authorize_request(auth: &Auth, request: &Request, limits: &Limits, now_s: u64) -> Result<Option<Claims>, Refusal> {
    check(auth, request, Body::Read, limits, now_s)
}

pub fn admit_head(auth: &Auth, request: &Request, limits: &Limits, now_s: u64) -> Result<Option<Claims>, Refusal> {
    check(auth, request, Body::Unread, limits, now_s)
}

pub struct Gate<H> {
    pub inner: H,
    pub auth: Option<Auth>,
    pub limits: Limits,
    pub clock: fn() -> u64,
}

impl<H: Handler> Gate<H> {
    pub fn new(inner: H, auth: Option<Auth>, limits: Limits) -> Gate<H> {
        Gate {
            inner,
            auth,
            limits,
            clock: system_now_s,
        }
    }
}

impl<H: Handler> Handler for Gate<H> {
    fn admit(&self, request: &Request) -> Option<Response> {
        if let Some(auth) = &self.auth
            && let Err(refusal) = admit_head(auth, request, &self.limits, (self.clock)())
        {
            return Some(refusal_response(&refusal));
        }
        self.inner.admit(request)
    }

    fn handle(&self, request: Request) -> Response {
        if let Some(auth) = &self.auth
            && let Err(refusal) = authorize_request(auth, &request, &self.limits, (self.clock)())
        {
            return refusal_response(&refusal);
        }
        self.inner.handle(request)
    }

    fn handle_async(&self, request: Request, reply: Reply) {
        if let Some(auth) = &self.auth
            && let Err(refusal) = authorize_request(auth, &request, &self.limits, (self.clock)())
        {
            return reply.send(refusal_response(&refusal));
        }
        self.inner.handle_async(request, reply)
    }
}
