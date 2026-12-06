use crate::REFUSAL_HEADER;
use crate::wire::{Limits, read_namespace, write_namespace};
use nanoversion_core::codec::{DecodeError, Reader, Writer};
use nanoversion_core::model::PATH_BYTES_MAX;
use nanoversion_core::{Conflict, Path, Refusal, StoreError};
use nanoversion_http::Response;
use std::sync::Mutex;

pub const NAMES_INTERNED_MAX: usize = 1024;
pub const NAME_INTERNED_BYTES_MAX: u64 = 128;
const NAME_TABLE_FULL: &str = "name table full";

static INTERNED: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());

fn intern(text: &str) -> &'static str {
    let mut interned = INTERNED.lock().expect("intern lock");
    if let Some(found) = interned.iter().find(|name| **name == text) {
        return found;
    }
    if interned.len() >= NAMES_INTERNED_MAX {
        return NAME_TABLE_FULL;
    }
    let leaked: &'static str = Box::leak(text.to_string().into_boxed_str());
    interned.push(leaked);
    leaked
}

pub fn status_of(refusal: &Refusal) -> u16 {
    match refusal {
        Refusal::Store(_) => 503,
        Refusal::Missing { .. } => 404,
        Refusal::Corrupt { .. } => 500,
        Refusal::Invalid { .. } => 400,
        Refusal::Full { .. } => 413,
        Refusal::Conflict(_) => 409,
        Refusal::Contended { .. } => 429,
        Refusal::AlreadyPresent { .. } => 409,
        Refusal::Unauthenticated { .. } => 401,
        Refusal::Forbidden { .. } => 403,
    }
}

fn write_store_error(writer: &mut Writer, error: &StoreError) {
    match error {
        StoreError::Unavailable { what } => {
            writer.u8(1);
            writer.str(what);
        }
        StoreError::Timeout { what } => {
            writer.u8(2);
            writer.str(what);
        }
        StoreError::Corrupt { namespace, key } => {
            writer.u8(3);
            write_namespace(writer, *namespace);
            writer.hash(key);
        }
        StoreError::Protocol { what } => {
            writer.u8(4);
            writer.str(what);
        }
    }
}

fn read_store_error(reader: &mut Reader, limits: &Limits) -> Result<StoreError, DecodeError> {
    let offset = reader.offset();
    match reader.u8()? {
        1 => Ok(StoreError::Unavailable {
            what: reader.str(limits.text_bytes_max)?.to_string(),
        }),
        2 => Ok(StoreError::Timeout {
            what: reader.str(limits.text_bytes_max)?.to_string(),
        }),
        3 => Ok(StoreError::Corrupt {
            namespace: read_namespace(reader)?,
            key: reader.hash()?,
        }),
        4 => Ok(StoreError::Protocol {
            what: reader.str(limits.text_bytes_max)?.to_string(),
        }),
        tag => Err(DecodeError::Tag { offset, tag }),
    }
}

pub fn encode_refusal(refusal: &Refusal) -> Vec<u8> {
    let mut writer = Writer::with_capacity(128);
    match refusal {
        Refusal::Store(error) => {
            writer.u8(1);
            write_store_error(&mut writer, error);
        }
        Refusal::Missing { what, key } => {
            writer.u8(2);
            writer.str(what);
            writer.hash(key);
        }
        Refusal::Corrupt { what, key } => {
            writer.u8(3);
            writer.str(what);
            writer.hash(key);
        }
        Refusal::Invalid { what } => {
            writer.u8(4);
            writer.str(what);
        }
        Refusal::Full { bound, value } => {
            writer.u8(5);
            writer.str(bound);
            writer.u64(*value);
        }
        Refusal::Conflict(conflict) => {
            writer.u8(6);
            writer.u32(u32::try_from(conflict.paths.len()).expect("conflict paths fit u32"));
            for path in &conflict.paths {
                writer.str(path.as_str());
            }
        }
        Refusal::Contended { attempts } => {
            writer.u8(7);
            writer.u32(*attempts);
        }
        Refusal::AlreadyPresent { onto } => {
            writer.u8(8);
            writer.hash(onto);
        }
        Refusal::Unauthenticated { reason } => {
            writer.u8(9);
            writer.str(reason);
        }
        Refusal::Forbidden { reason } => {
            writer.u8(10);
            writer.str(reason);
        }
    }
    writer.buf
}

pub fn decode_refusal(bytes: &[u8], limits: &Limits) -> Result<Refusal, DecodeError> {
    let mut reader = Reader::new(bytes);
    let offset = reader.offset();
    let refusal = match reader.u8()? {
        1 => Refusal::Store(read_store_error(&mut reader, limits)?),
        2 => Refusal::Missing {
            what: intern(reader.str(NAME_INTERNED_BYTES_MAX)?),
            key: reader.hash()?,
        },
        3 => Refusal::Corrupt {
            what: intern(reader.str(NAME_INTERNED_BYTES_MAX)?),
            key: reader.hash()?,
        },
        4 => Refusal::Invalid {
            what: reader.str(limits.text_bytes_max)?.to_string(),
        },
        5 => Refusal::Full {
            bound: intern(reader.str(NAME_INTERNED_BYTES_MAX)?),
            value: reader.u64()?,
        },
        6 => {
            let entries = reader.count(limits.list_entries_max)?;
            let mut paths = Vec::with_capacity(entries);
            for _ in 0..entries {
                let path = Path::new(reader.str(PATH_BYTES_MAX as u64)?).map_err(|_| DecodeError::Invalid { what: "path" })?;
                paths.push(path);
            }
            Refusal::Conflict(Conflict { paths })
        }
        7 => Refusal::Contended { attempts: reader.u32()? },
        8 => Refusal::AlreadyPresent { onto: reader.hash()? },
        9 => Refusal::Unauthenticated {
            reason: intern(reader.str(NAME_INTERNED_BYTES_MAX)?),
        },
        10 => Refusal::Forbidden {
            reason: intern(reader.str(NAME_INTERNED_BYTES_MAX)?),
        },
        tag => return Err(DecodeError::Tag { offset, tag }),
    };
    reader.finish()?;
    Ok(refusal)
}

pub fn refusal_response(refusal: &Refusal) -> Response {
    let response = Response::new(status_of(refusal), encode_refusal(refusal))
        .with_header(REFUSAL_HEADER, "1")
        .with_header("content-type", crate::BINARY_TYPE);
    match refusal {
        Refusal::Unauthenticated { .. } => response.with_header("www-authenticate", "Bearer realm=\"nanoversion\""),
        _ => response,
    }
}
