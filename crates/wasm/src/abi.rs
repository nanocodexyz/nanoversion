use crate::auth::{authorize_call, decode_edge_auth};
use crate::codec::{decode_call, encode_outcome, namespace_code};
use crate::host::{Host, Lookup};
use crate::step::{Edge, Outcome, StepConfig};
use nanoversion_core::codec::Reader;
use nanoversion_core::{Canary, Hash, Namespace, Refusal, StoreError};
use nanoversion_protocol::refusal_response;
use nanoversion_protocol::wire::decode_refs;
use std::sync::OnceLock;

#[link(wasm_import_module = "nv")]
unsafe extern "C" {
    fn object_get(namespace: u32, key: *const u8) -> i64;
    fn object_take(out: *mut u8);
    fn object_put(namespace: u32, key: *const u8, bytes: *const u8, bytes_len: u32) -> i32;
    fn object_fresh(namespace: u32, key: *const u8) -> i32;
    fn ref_get(name: *const u8, name_len: u32, out: *mut u8) -> i32;
    fn ref_cas(name: *const u8, name_len: u32, expected: *const u8, new: *const u8) -> i32;
    fn ref_list(prefix: *const u8, prefix_len: u32) -> i64;
    fn ref_take(out: *mut u8);
}

const HOST_UNKNOWN: i64 = -1;
const HOST_ABSENT: i64 = -2;

struct Imports;

static EDGE: OnceLock<Edge<Imports>> = OnceLock::new();

fn edge() -> &'static Edge<Imports> {
    EDGE.get_or_init(|| Edge::new(Imports, StepConfig::standard()))
}

fn no_refs() -> StoreError {
    StoreError::Unavailable {
        what: "refs live in the repository's Durable Object".to_string(),
    }
}

fn length_of(text: &str) -> u32 {
    u32::try_from(text.len()).expect("name fits u32")
}

impl Host for Imports {
    fn object_get(&self, namespace: Namespace, key: &Hash) -> Lookup {
        let length = unsafe { object_get(namespace_code(namespace), key.0.as_ptr()) };
        match length {
            HOST_UNKNOWN => Lookup::Unknown,
            HOST_ABSENT => Lookup::Absent,
            length => {
                let mut bytes = vec![0u8; usize::try_from(length).expect("host object length")];
                unsafe { object_take(bytes.as_mut_ptr()) };
                Lookup::Found(bytes)
            }
        }
    }
    fn object_put(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) -> Result<(), StoreError> {
        let length = u32::try_from(bytes.len()).expect("object fits u32");
        match unsafe { object_put(namespace_code(namespace), key.0.as_ptr(), bytes.as_ptr(), length) } {
            0 => Ok(()),
            _ => Err(StoreError::Corrupt { namespace, key: *key }),
        }
    }
    fn object_fresh(&self, namespace: Namespace, key: &Hash) -> bool {
        unsafe { object_fresh(namespace_code(namespace), key.0.as_ptr()) == 1 }
    }
    fn ref_get(&self, name: &str) -> Result<Option<Hash>, StoreError> {
        let mut out = [0u8; 32];
        match unsafe { ref_get(name.as_ptr(), length_of(name), out.as_mut_ptr()) } {
            1 => Ok(Some(Hash(out))),
            0 => Ok(None),
            _ => Err(no_refs()),
        }
    }
    fn ref_cas(&self, name: &str, expected: Option<Hash>, new: Hash) -> Result<bool, StoreError> {
        let expected_pointer = expected.as_ref().map_or(std::ptr::null(), |hash| hash.0.as_ptr());
        match unsafe { ref_cas(name.as_ptr(), length_of(name), expected_pointer, new.0.as_ptr()) } {
            1 => Ok(true),
            0 => Ok(false),
            _ => Err(no_refs()),
        }
    }
    fn ref_list(&self, prefix: &str) -> Result<Vec<(String, Hash)>, StoreError> {
        let length = unsafe { ref_list(prefix.as_ptr(), length_of(prefix)) };
        let Ok(length) = usize::try_from(length) else {
            return Err(no_refs());
        };
        let mut bytes = vec![0u8; length];
        unsafe { ref_take(bytes.as_mut_ptr()) };
        decode_refs(&bytes, &StepConfig::standard().limits).map_err(|error| StoreError::Protocol {
            what: format!("host refs: {error:?}"),
        })
    }
}

fn framed(bytes: Vec<u8>) -> *mut u8 {
    let mut out = Vec::with_capacity(4 + bytes.len());
    out.extend_from_slice(&u32::try_from(bytes.len()).expect("outcome fits u32").to_le_bytes());
    out.extend_from_slice(&bytes);
    Box::into_raw(out.into_boxed_slice()) as *mut u8
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_alloc(bytes: u32) -> *mut u8 {
    Box::into_raw(vec![0u8; bytes as usize].into_boxed_slice()) as *mut u8
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_free(pointer: *mut u8, bytes: u32) {
    drop(unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(pointer, bytes as usize)) });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_step(pointer: *const u8, bytes: u32) -> *mut u8 {
    let input = unsafe { std::slice::from_raw_parts(pointer, bytes as usize) };
    let edge = edge();
    let outcome = match decode_call(input, &edge.config.limits) {
        Ok(call) => edge.step(call),
        Err(error) => Outcome::Response(refusal_response(&Refusal::Invalid {
            what: format!("call: {error:?}"),
        })),
    };
    framed(encode_outcome(&outcome))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_select(pointer: *const u8, bytes: u32) {
    let input = unsafe { std::slice::from_raw_parts(pointer, bytes as usize) };
    edge().select(&String::from_utf8_lossy(input));
}

#[unsafe(no_mangle)]
pub extern "C" fn nv_reset() {
    edge().reset();
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_unavailable(pointer: *const u8, bytes: u32) -> *mut u8 {
    let input = unsafe { std::slice::from_raw_parts(pointer, bytes as usize) };
    let error = StoreError::Unavailable {
        what: String::from_utf8_lossy(input).into_owned(),
    };
    framed(encode_outcome(&Outcome::Response(refusal_response(&Refusal::Store(error)))))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_authorize(pointer: *const u8, bytes: u32) -> *mut u8 {
    let input = unsafe { std::slice::from_raw_parts(pointer, bytes as usize) };
    let config = StepConfig::standard();
    let mut reader = Reader::new(input);
    let decoded = decode_edge_auth(&mut reader).and_then(|edge| {
        let call = decode_call(&input[reader.offset()..], &config.limits)?;
        Ok((edge, call))
    });
    let refused = match decoded {
        Ok((edge, call)) => authorize_call(&edge, call, &config.limits, Canary::None).err(),
        Err(error) => Some(refusal_response(&Refusal::Invalid {
            what: format!("authorize: {error:?}"),
        })),
    };
    match refused {
        None => framed(Vec::new()),
        Some(response) => framed(encode_outcome(&Outcome::Response(response))),
    }
}
