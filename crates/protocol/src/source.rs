use crate::refusal::refusal_response;
use crate::wire::{Limits, decode_wants, encode_objects, namespace_parse};
use nanoversion_core::codec::DecodeError;
use nanoversion_core::dictionary::Dictionary;
use nanoversion_core::framed::DERIVED_DICTIONARY;
use nanoversion_core::{Hash, Namespace, ObjectStore, RefStore, Refusal, Repo, StoreError};
use nanoversion_http::{Request, Response};

pub trait ObjectSource: Send + Sync {
    fn get(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError>;
    fn get_many(&self, wants: &[(Namespace, Hash)]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        wants.iter().map(|(namespace, key)| self.get(*namespace, key)).collect()
    }
    fn get_frames(&self, wants: &[(Namespace, Hash)]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        let found = self.get_many(wants)?;
        Ok(found
            .into_iter()
            .map(|bytes| bytes.map(|bytes| nanoversion_core::frame::raw(&bytes)))
            .collect())
    }
}

impl<S: ObjectStore + RefStore> ObjectSource for Repo<S> {
    fn get(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        self.store.get(namespace, key)
    }
    fn get_frames(&self, wants: &[(Namespace, Hash)]) -> Result<Vec<Option<Vec<u8>>>, StoreError> {
        wants.iter().map(|(namespace, key)| self.store.get_frame(*namespace, key)).collect()
    }
}

pub fn verify(namespace: Namespace, key: &Hash, bytes: &[u8]) -> Result<(), StoreError> {
    let addressed = matches!(namespace, Namespace::Blob | Namespace::Tree | Namespace::Changeset);
    let dictionary = namespace == Namespace::Derived(DERIVED_DICTIONARY);
    if (addressed && Hash::of(bytes) != *key) || (dictionary && Dictionary::key(&Dictionary::id_of(&Hash::of(bytes))) != *key) {
        return Err(StoreError::Corrupt { namespace, key: *key });
    }
    Ok(())
}

pub fn serve_objects<O: ObjectSource + ?Sized>(source: &O, request: &Request, limits: &Limits) -> Option<Response> {
    let path = request.path();
    let result = if request.method == "GET"
        && let Some(rest) = path.strip_prefix("/v1/object/")
    {
        object_get(source, rest, false)
    } else if request.method == "GET"
        && let Some(rest) = path.strip_prefix("/v1/frame/")
    {
        object_get(source, rest, true)
    } else if request.method == "POST" && path == "/v1/objects" {
        objects_post(source, &request.body, limits, false)
    } else if request.method == "POST" && path == "/v1/frames" {
        objects_post(source, &request.body, limits, true)
    } else {
        return None;
    };
    Some(result.unwrap_or_else(|refusal| refusal_response(&refusal)))
}

fn object_get<O: ObjectSource + ?Sized>(source: &O, rest: &str, framed: bool) -> Result<Response, Refusal> {
    let (namespace, hex) = rest.split_once('/').ok_or_else(|| Refusal::Invalid {
        what: format!("object path {rest}"),
    })?;
    let namespace = namespace_parse(namespace).ok_or_else(|| Refusal::Invalid {
        what: format!("namespace {namespace}"),
    })?;
    let key = Hash::from_hex(hex).map_err(|error| Refusal::Invalid {
        what: format!("object hash {error:?}"),
    })?;
    let found = match framed {
        true => source.get_frames(&[(namespace, key)])?.pop().expect("one answer per want"),
        false => source.get(namespace, &key)?,
    };
    match found {
        Some(bytes) => Ok(Response::new(200, bytes)
            .with_header("content-type", crate::BINARY_TYPE)
            .with_header("cache-control", "public, max-age=31536000, immutable")),
        None => Err(Refusal::Missing { what: "object", key }),
    }
}

fn objects_post<O: ObjectSource + ?Sized>(source: &O, body: &[u8], limits: &Limits, framed: bool) -> Result<Response, Refusal> {
    let wants = decode_wants(body, limits.objects_wants_max).map_err(|error| match error {
        DecodeError::Length { length_max, .. } => Refusal::Full {
            bound: "objects_wants_max",
            value: length_max,
        },
        error => Refusal::Invalid {
            what: format!("wants {error:?}"),
        },
    })?;
    let found = match framed {
        true => source.get_frames(&wants)?,
        false => source.get_many(&wants)?,
    };
    assert_eq!(found.len(), wants.len(), "one answer per want");
    let mut answered = Vec::with_capacity(found.len());
    let mut bytes_total = 0u64;
    for object in found {
        let bytes = 5 + object.as_ref().map_or(0, Vec::len) as u64;
        if !answered.is_empty() && bytes_total + bytes > limits.objects_response_bytes_max {
            break;
        }
        bytes_total += bytes;
        answered.push(object);
    }
    Ok(Response::new(200, encode_objects(&answered)).with_header("content-type", crate::BINARY_TYPE))
}
