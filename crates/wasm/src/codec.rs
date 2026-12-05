use crate::step::{Call, Outcome};
use nanoversion_core::Namespace;
use nanoversion_core::codec::{DecodeError, Reader, Writer};
use nanoversion_http::Response;
use nanoversion_protocol::wire::Limits;

pub const CALL_METHOD_BYTES_MAX: u64 = 16;
pub const CALL_TARGET_BYTES_MAX: u64 = 64 * 1024;
pub const RESPONSE_HEADERS_MAX: u64 = 64;
pub const HEADER_BYTES_MAX: u64 = 8 * 1024;
pub const NEEDS_DECODED_MAX: u64 = 1 << 20;
const NAMESPACE_DERIVED_BASE: u32 = 256;

pub fn namespace_code(namespace: Namespace) -> u32 {
    match namespace {
        Namespace::Blob => 1,
        Namespace::Changeset => 2,
        Namespace::Tree => 3,
        Namespace::Derived(kind) => NAMESPACE_DERIVED_BASE + u32::from(kind),
    }
}

pub fn namespace_of(code: u32) -> Option<Namespace> {
    match code {
        1 => Some(Namespace::Blob),
        2 => Some(Namespace::Changeset),
        3 => Some(Namespace::Tree),
        code => u8::try_from(code.checked_sub(NAMESPACE_DERIVED_BASE)?).ok().map(Namespace::Derived),
    }
}

pub fn encode_call(call: &Call) -> Vec<u8> {
    let mut writer = Writer::with_capacity(16 + call.target.len() + call.body.len());
    writer.u32(call.round);
    writer.u8(u8::from(call.probe));
    writer.str(&call.method);
    writer.str(&call.target);
    writer.bytes(&call.body);
    writer.buf
}

pub fn decode_call(bytes: &[u8], limits: &Limits) -> Result<Call, DecodeError> {
    let mut reader = Reader::new(bytes);
    let call = Call {
        round: reader.u32()?,
        probe: match reader.u8()? {
            0 => false,
            1 => true,
            _ => return Err(DecodeError::Invalid { what: "probe" }),
        },
        method: reader.str(CALL_METHOD_BYTES_MAX)?.to_string(),
        target: reader.str(CALL_TARGET_BYTES_MAX)?.to_string(),
        body: reader.bytes(limits.blob_bytes_max.max(limits.text_bytes_max))?.to_vec(),
    };
    reader.finish()?;
    Ok(call)
}

pub fn encode_outcome(outcome: &Outcome) -> Vec<u8> {
    match outcome {
        Outcome::Response(response) => {
            let mut writer = Writer::with_capacity(16 + response.body.len());
            writer.u8(0);
            writer.u32(u32::from(response.status));
            writer.u32(u32::try_from(response.headers.len()).expect("headers fit u32"));
            for (name, value) in &response.headers {
                writer.str(name);
                writer.str(value);
            }
            writer.bytes(&response.body);
            writer.buf
        }
        Outcome::Need(needs) => {
            let mut writer = Writer::with_capacity(8 + needs.len() * 36);
            writer.u8(1);
            writer.u32(u32::try_from(needs.len()).expect("needs fit u32"));
            for (namespace, key) in needs {
                writer.u32(namespace_code(*namespace));
                writer.hash(key);
            }
            writer.buf
        }
    }
}

pub fn decode_outcome(bytes: &[u8], limits: &Limits) -> Result<Outcome, DecodeError> {
    let mut reader = Reader::new(bytes);
    let offset = reader.offset();
    let outcome = match reader.u8()? {
        0 => {
            let status = u16::try_from(reader.u32()?).map_err(|_| DecodeError::Invalid { what: "status" })?;
            let mut response = Response::new(status, Vec::new());
            for _ in 0..reader.count(RESPONSE_HEADERS_MAX)? {
                let name = reader.str(HEADER_BYTES_MAX)?.to_string();
                let value = reader.str(HEADER_BYTES_MAX)?.to_string();
                response.headers.push((name, value));
            }
            response.body = reader.bytes(limits.objects_response_bytes_max.max(limits.blob_bytes_max))?.to_vec();
            Outcome::Response(response)
        }
        1 => {
            let entries = reader.count(NEEDS_DECODED_MAX)?;
            let mut needs = Vec::with_capacity(entries);
            for _ in 0..entries {
                let namespace = namespace_of(reader.u32()?).ok_or(DecodeError::Invalid { what: "namespace" })?;
                needs.push((namespace, reader.hash()?));
            }
            Outcome::Need(needs)
        }
        tag => return Err(DecodeError::Tag { offset, tag }),
    };
    reader.finish()?;
    Ok(outcome)
}
