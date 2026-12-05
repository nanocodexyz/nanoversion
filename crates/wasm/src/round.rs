use crate::host::Host;
use crate::overlay::Overlay;
use nanoversion_core::codec::{DecodeError, Reader, Writer};
use nanoversion_core::{Hash, LandLog, LandOutcome, Prepare, Prepared, Refusal, Repo};
use nanoversion_http::{Handler, Request, Response};
use nanoversion_protocol::wire::{Limits, WriteRequest, WriteResponse, encode_land};
use nanoversion_protocol::{BINARY_TYPE, RepoService, percent_decode, ref_name_check, refusal_response};
use std::collections::BTreeMap;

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
    let mut writer = Writer::with_capacity(64 * responses.len());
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

pub fn round<H: Host>(service: &RepoService<Overlay<H>>, calls: Vec<Request>) -> Vec<Response> {
    let mut responses: Vec<Option<Response>> = vec![None; calls.len()];
    let mut lands: BTreeMap<String, Vec<Candidate>> = BTreeMap::new();
    for (index, call) in calls.into_iter().enumerate() {
        match classify(service, call) {
            Classified::Answered(response) => responses[index] = Some(response),
            Classified::Land(name, id, write) => lands.entry(name).or_default().push((index, id, write)),
        }
    }
    for (name, candidates) in lands {
        if service.repo.store.needs_count() > 0 {
            break;
        }
        for ((index, id, write), result) in land_all(&service.repo, &name, candidates) {
            responses[index] = Some(land_response(id, write, result));
        }
    }
    let unanswered = || {
        refusal_response(&Refusal::Invalid {
            what: "round stopped for objects it needs".to_string(),
        })
    };
    responses.into_iter().map(|response| response.unwrap_or_else(unanswered)).collect()
}

fn classify<H: Host>(service: &RepoService<Overlay<H>>, call: Request) -> Classified {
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

fn classify_write<H: Host>(service: &RepoService<Overlay<H>>, call: Request) -> Classified {
    let Ok(mut write) = WriteRequest::decode(&call.body, &service.limits) else {
        return Classified::Answered(service.handle(call));
    };
    let Some(name) = write.land.take() else {
        return Classified::Answered(service.handle(call));
    };
    if let Err(refusal) = ref_name_check(&name) {
        return Classified::Answered(refusal_response(&refusal));
    }
    let committed = service.handle(Request {
        method: call.method,
        target: call.target,
        headers: Vec::new(),
        body: write.encode(),
    });
    if committed.status != 200 {
        return Classified::Answered(committed);
    }
    let written = WriteResponse::decode(&committed.body).expect("the service decodes its own write response");
    assert!(written.landed.is_none(), "a write without a ref does not land");
    Classified::Land(name, written.changeset, true)
}

fn land_target(path: &str) -> Option<(String, Hash)> {
    let (name, hex) = path.strip_prefix("/v1/land/")?.rsplit_once('/')?;
    let name = percent_decode(name)?;
    ref_name_check(&name).ok()?;
    Some((name, Hash::from_hex(hex).ok()?))
}

fn land_all<H: Host>(repo: &Repo<Overlay<H>>, name: &str, candidates: Vec<Candidate>) -> Vec<Landed> {
    let mut done: Vec<Landed> = Vec::new();
    let mut ready: Vec<(Candidate, Prepared)> = Vec::new();
    for candidate in candidates {
        match repo.land_prepare(name, &candidate.1) {
            Prepare::Ready(prepared) => ready.push((candidate, prepared)),
            Prepare::Done(result) => done.push((candidate, result)),
        }
    }
    let mut log = LandLog::new();
    let rounds_max = ready.len() * (repo.config.land_attempts_max as usize + 1);
    for _ in 0..rounds_max {
        if ready.is_empty() || repo.store.needs_count() > 0 {
            break;
        }
        let rest = ready.split_off(ready.len().min(repo.config.land_batch_max as usize));
        let round = repo.land_round(name, ready, &mut log);
        if let Some(job) = &round.history {
            let _ = repo.derive_history(job);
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
