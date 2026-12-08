use crate::host::Host;
use crate::shared::{EdgeService, EdgeStore, Shared};
use crate::stack::{Keys, Moved, Stacks};
use crate::write::commit_for_land;
use nanoversion_core::codec::{DecodeError, Reader, Writer};
use nanoversion_core::{Canary, Hash, LandLog, LandOutcome, Prepare, Prepared, RefStore, Refusal, Repo};
use nanoversion_http::{Handler, Request, Response};
use nanoversion_protocol::wire::{Limits, WriteRequest, WriteResponse, encode_land};
use nanoversion_protocol::{BINARY_TYPE, percent_decode, ref_name_check, refusal_response};
use std::collections::BTreeMap;
use std::sync::Arc;

pub const ROUND_PATH: &str = "/v1/edge/round";
pub const ROUND_CALLS_MAX: u64 = 1024;
pub const ROUND_HEADERS_MAX: u64 = 64;
pub const ROUND_HEADER_BYTES_MAX: u64 = 8 * 1024;
const METHOD_BYTES_MAX: u64 = 16;
const TARGET_BYTES_MAX: u64 = 64 * 1024;

type Candidate = (usize, Hash, bool);
type Landed = (Candidate, Result<LandOutcome, Refusal>);

enum Classified {
    Answered(Response),
    Land(String, Hash, bool),
}

pub fn encode_calls(calls: &[Request]) -> Vec<u8> {
    let mut writer = Writer::with_capacity(64 * calls.len());
    writer.u32(u32::try_from(calls.len()).expect("calls fit u32"));
    for call in calls {
        writer.str(&call.method);
        writer.str(&call.target);
        writer.bytes(&call.body);
    }
    writer.buf
}

pub fn decode_calls(bytes: &[u8], limits: &Limits) -> Result<Vec<Request>, DecodeError> {
    let mut reader = Reader::new(bytes);
    let count = reader.count(ROUND_CALLS_MAX)?;
    let mut calls = Vec::with_capacity(count);
    for _ in 0..count {
        calls.push(Request {
            method: reader.str(METHOD_BYTES_MAX)?.to_string(),
            target: reader.str(TARGET_BYTES_MAX)?.to_string(),
            headers: Vec::new(),
            body: reader.bytes(limits.blob_bytes_max.max(limits.text_bytes_max))?.to_vec(),
        });
    }
    reader.finish()?;
    Ok(calls)
}

pub fn encode_responses(responses: &[Response]) -> Vec<u8> {
    let mut bytes = 4;
    for response in responses {
        bytes += 12 + response.body.len();
        for (name, value) in &response.headers {
            bytes += 8 + name.len() + value.len();
        }
    }
    let mut writer = Writer::with_capacity(bytes);
    writer.u32(u32::try_from(responses.len()).expect("responses fit u32"));
    for response in responses {
        writer.u32(u32::from(response.status));
        writer.u32(u32::try_from(response.headers.len()).expect("headers fit u32"));
        for (name, value) in &response.headers {
            writer.str(name);
            writer.str(value);
        }
        writer.bytes(&response.body);
    }
    assert_eq!(writer.buf.len(), bytes);
    writer.buf
}

pub fn decode_responses(bytes: &[u8], limits: &Limits) -> Result<Vec<Response>, DecodeError> {
    let mut reader = Reader::new(bytes);
    let count = reader.count(ROUND_CALLS_MAX)?;
    let mut responses = Vec::with_capacity(count);
    for _ in 0..count {
        let status = u16::try_from(reader.u32()?).map_err(|_| DecodeError::Invalid { what: "status" })?;
        let mut response = Response::new(status, Vec::new());
        for _ in 0..reader.count(ROUND_HEADERS_MAX)? {
            let name = reader.str(ROUND_HEADER_BYTES_MAX)?.to_string();
            let value = reader.str(ROUND_HEADER_BYTES_MAX)?.to_string();
            response.headers.push((name, value));
        }
        response.body = reader.bytes(limits.objects_response_bytes_max.max(limits.blob_bytes_max))?.to_vec();
        responses.push(response);
    }
    reader.finish()?;
    Ok(responses)
}

pub fn round<H: Host>(service: &EdgeService<H>, calls: Vec<Request>, stacks: &Stacks, moved: &mut Vec<Moved>) -> Vec<Response> {
    let mut responses: Vec<Option<Response>> = vec![None; calls.len()];
    let mut lands: BTreeMap<String, Vec<Candidate>> = BTreeMap::new();
    for (index, call) in calls.into_iter().enumerate() {
        match classify(service, call) {
            Classified::Answered(response) => responses[index] = Some(response),
            Classified::Land(name, id, write) => lands.entry(name).or_default().push((index, id, write)),
        }
    }
    for (name, candidates) in lands {
        if service.repo.store.0.inner.needs_count() > 0 {
            break;
        }
        let before = match stacks.knows(&name) {
            true => service.repo.store.get_ref(&name).ok().flatten(),
            false => None,
        };
        let mut landed: Vec<(Option<Hash>, Hash, Keys)> = Vec::new();
        for ((index, id, write), result) in land_all(&service.repo, &name, before, candidates, stacks, &mut landed) {
            responses[index] = Some(land_response(id, write, result));
        }
        if let Ok(after) = service.repo.store.get_ref(&name) {
            if let Some(head) = after {
                let _ = service.repo.root_tree(&head);
            }
            moved.push(Moved {
                name,
                before,
                after,
                landed,
            });
        }
    }
    let unanswered = || {
        refusal_response(&Refusal::Invalid {
            what: "round stopped for objects it needs".to_string(),
        })
    };
    responses.into_iter().map(|response| response.unwrap_or_else(unanswered)).collect()
}

fn classify<H: Host>(service: &EdgeService<H>, call: Request) -> Classified {
    if call.method != "POST" {
        return Classified::Answered(service.handle(call));
    }
    if call.path() == "/v1/write" {
        return classify_write(service, call);
    }
    match land_target(call.path()) {
        Some((name, id)) => Classified::Land(name, id, false),
        None => Classified::Answered(service.handle(call)),
    }
}

fn classify_write<H: Host>(service: &EdgeService<H>, call: Request) -> Classified {
    if WriteRequest::land_ref(&call.body, &service.limits).is_ok_and(|land| land.is_none()) {
        return Classified::Answered(service.handle(call));
    }
    match commit_for_land(service, &call.body) {
        Ok((id, name)) => Classified::Land(name, id, true),
        Err(refusal) => Classified::Answered(refusal_response(&refusal)),
    }
}

fn land_target(path: &str) -> Option<(String, Hash)> {
    let (name, hex) = path.strip_prefix("/v1/land/")?.rsplit_once('/')?;
    let name = percent_decode(name)?;
    ref_name_check(&name).ok()?;
    Some((name, Hash::from_hex(hex).ok()?))
}

fn land_all<H: Host>(
    repo: &Repo<Shared<EdgeStore<H>>>,
    name: &str,
    head: Option<Hash>,
    candidates: Vec<Candidate>,
    stacks: &Stacks,
    landed: &mut Vec<(Option<Hash>, Hash, Keys)>,
) -> Vec<Landed> {
    let mut done: Vec<Landed> = Vec::new();
    let mut ready: Vec<(Candidate, Prepared)> = Vec::new();
    let mut proposed: BTreeMap<usize, Keys> = BTreeMap::new();
    for candidate in candidates {
        let prepared = match unchanged_prepare(repo, name, head, &candidate.1, stacks) {
            Some(prepared) => Prepare::Ready(prepared),
            None => repo.land_prepare(name, &candidate.1),
        };
        match prepared {
            Prepare::Ready(prepared) => {
                proposed.insert(candidate.0, Keys::of(&prepared.loaded.changes));
                ready.push((candidate, prepared));
            }
            Prepare::Done(result) => done.push((candidate, result)),
        }
    }
    let mut log = LandLog::new();
    log.set_tree_cache(Arc::clone(&repo.tree_cache));
    let rounds_max = ready.len() * (repo.config.land_attempts_max as usize + 1);
    for _ in 0..rounds_max {
        if ready.is_empty() || repo.store.0.inner.needs_count() > 0 {
            break;
        }
        let rest = ready.split_off(ready.len().min(repo.config.land_batch_max as usize));
        let round = repo.land_round(name, ready, &mut log);
        for ((index, _, _), result) in &round.finished {
            if let (Ok(LandOutcome::Landed { changeset, previous, .. }), Some(touched)) = (result, proposed.get(index)) {
                landed.push((*previous, *changeset, touched.clone()));
            }
        }
        done.extend(round.finished);
        ready = round.deferred;
        ready.extend(rest);
    }
    let attempts = u32::try_from(rounds_max).unwrap_or(u32::MAX);
    done.extend(
        ready
            .into_iter()
            .map(|(candidate, _)| (candidate, Err(Refusal::Contended { attempts }))),
    );
    done
}

fn unchanged_prepare<H: Host>(
    repo: &Repo<Shared<EdgeStore<H>>>,
    name: &str,
    head: Option<Hash>,
    candidate: &Hash,
    stacks: &Stacks,
) -> Option<Prepared> {
    let head = head?;
    if head == *candidate {
        return None;
    }
    let loaded = repo.changeset(candidate).ok()?;
    let base = match loaded.parents.as_slice() {
        [base] => *base,
        _ => return None,
    };
    let skips_overlap = repo.config.canary == Canary::EdgeStackSkipsOverlap;
    if !stacks.unchanged_since(
        name,
        &head,
        &base,
        loaded.changes.iter().map(|change| change.path().as_str()),
        skips_overlap,
    ) {
        return None;
    }
    Some(Prepared {
        candidate: *candidate,
        changes: loaded.changes.clone(),
        loaded,
        onto: Some(head),
        attempts: 0,
        store_error: None,
    })
}

fn land_response(id: Hash, write: bool, result: Result<LandOutcome, Refusal>) -> Response {
    let body = match result {
        Ok(outcome) if write => WriteResponse {
            changeset: id,
            landed: Some(outcome),
        }
        .encode(),
        Ok(outcome) => encode_land(&outcome),
        Err(refusal) => return refusal_response(&refusal),
    };
    Response::new(200, body).with_header("content-type", BINARY_TYPE)
}
