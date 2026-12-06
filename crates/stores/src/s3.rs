use crate::address::S3Address;
use crate::crypto::{hex, sha256};
use crate::sigv4::{self, Signer};
use crate::{Config, check_ref_name};
use nanoversion_core::{Hash, Namespace, ObjectStore, RefStore, StoreError};
use nanoversion_http::{Client, ClientConfig, HttpError, Limits, Response};
use std::time::{SystemTime, UNIX_EPOCH};

pub const SERVICE: &str = "s3";
pub const LIST_PAGE_KEYS_MAX: u64 = 1000;
pub const PUT_CONFLICT_ATTEMPTS_MAX: u32 = 3;
const HEAD_BYTES_MAX: u64 = 64 * 1024;
const HEADERS_MAX: u64 = 128;

pub struct S3Store {
    client: Client,
    address: S3Address,
    host: String,
    config: Config,
}

#[derive(Default)]
struct Conditions {
    if_match: Option<String>,
    if_none_match: bool,
}

impl S3Store {
    pub fn open(address: S3Address, config: Config) -> Result<S3Store, StoreError> {
        let host = if address.host.contains(':') {
            format!("[{}]:{}", address.host, address.port)
        } else {
            format!("{}:{}", address.host, address.port)
        };
        let client_config = ClientConfig {
            limits: Limits {
                head_bytes_max: HEAD_BYTES_MAX,
                headers_max: HEADERS_MAX,
                body_bytes_max: config.message_bytes_max,
                ..Limits::standard()
            },
            connect_timeout_ms: config.io_timeout_ms,
            read_timeout_ms: config.io_timeout_ms,
            write_timeout_ms: config.io_timeout_ms,
            idle_connections_max: u64::from(config.pool_connections_max),
        };
        let scheme = if address.tls { "https" } else { "http" };
        let client = Client::new(&format!("{scheme}://{host}"), client_config).map_err(http_error)?;
        let store = S3Store {
            client,
            address,
            host,
            config,
        };
        let response = store.send("HEAD", "", &[], Conditions::default(), &[])?;
        if response.status != 200 {
            return Err(failure("HEAD", &store.address.bucket, &response));
        }
        Ok(store)
    }

    fn key(&self, parts: &[&str]) -> String {
        let mut key = self.address.prefix.clone();
        for part in parts {
            if !key.is_empty() {
                key.push('/');
            }
            key.push_str(part);
        }
        key
    }

    fn ref_key(&self, name: &str) -> Result<String, StoreError> {
        check_ref_name(name, &self.config)?;
        let segments_valid = name
            .split('/')
            .all(|segment| !segment.is_empty() && segment != "." && segment != "..");
        if !segments_valid {
            return Err(StoreError::Protocol {
                what: format!("ref name {name:?} has an empty, . or .. segment"),
            });
        }
        Ok(self.key(&["refs", name]))
    }

    fn send(
        &self,
        method: &str,
        key: &str,
        query: &[(String, String)],
        conditions: Conditions,
        body: &[u8],
    ) -> Result<Response, StoreError> {
        let path = if key.is_empty() {
            format!("/{}", sigv4::encode(&self.address.bucket, false))
        } else {
            format!("/{}/{}", sigv4::encode(&self.address.bucket, false), sigv4::encode(key, true))
        };
        let unix_seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or(0);
        let amz_date = sigv4::amz_date(unix_seconds);
        let payload_hash = hex(&sha256(body));
        let mut headers = vec![
            ("host".to_string(), self.host.clone()),
            ("x-amz-content-sha256".to_string(), payload_hash.clone()),
            ("x-amz-date".to_string(), amz_date.clone()),
        ];
        if let Some(etag) = conditions.if_match {
            headers.push(("if-match".to_string(), etag));
        }
        if conditions.if_none_match {
            headers.push(("if-none-match".to_string(), "*".to_string()));
        }
        let signer = Signer {
            access_key: &self.address.access_key,
            secret_key: &self.address.secret_key,
            region: &self.address.region,
            service: SERVICE,
        };
        let request = sigv4::Request {
            method,
            path: &path,
            query,
            headers: &headers,
            payload_hash: &payload_hash,
        };
        let authorization = signer.authorization(&amz_date, &request);
        headers.push(("authorization".to_string(), authorization));
        let target = if query.is_empty() {
            path
        } else {
            format!("{path}?{}", sigv4::query_string(query))
        };
        self.client.request(method, &target, &headers, body).map_err(http_error)
    }

    fn read(&self, key: &str) -> Result<Option<Response>, StoreError> {
        let response = self.send("GET", key, &[], Conditions::default(), &[])?;
        match response.status {
            200 => {}
            404 if error_code(&response.body) == "NoSuchKey" => return Ok(None),
            _ => return Err(failure("GET", key, &response)),
        }
        if response.body.len() as u64 > self.config.object_bytes_max {
            return Err(StoreError::Protocol {
                what: format!(
                    "s3 {key} of {} bytes over object_bytes_max {}",
                    response.body.len(),
                    self.config.object_bytes_max
                ),
            });
        }
        Ok(Some(response))
    }

    fn read_ref(&self, key: &str) -> Result<Option<(Hash, String)>, StoreError> {
        let Some(response) = self.read(key)? else {
            return Ok(None);
        };
        let hash: [u8; 32] = response.body.as_slice().try_into().map_err(|_| StoreError::Protocol {
            what: format!("s3 ref {key} is {} bytes, not 32", response.body.len()),
        })?;
        let etag = response.header("etag").unwrap_or_default().to_string();
        Ok(Some((Hash(hash), etag)))
    }

    fn list_keys(&self, prefix: &str) -> Result<Vec<String>, StoreError> {
        let mut keys = Vec::new();
        let mut token: Option<String> = None;
        loop {
            let mut query = vec![
                ("list-type".to_string(), "2".to_string()),
                ("max-keys".to_string(), LIST_PAGE_KEYS_MAX.to_string()),
                ("prefix".to_string(), prefix.to_string()),
            ];
            if let Some(token) = token.take() {
                query.push(("continuation-token".to_string(), token));
            }
            let response = self.send("GET", "", &query, Conditions::default(), &[])?;
            if response.status != 200 {
                return Err(failure("LIST", prefix, &response));
            }
            let body = String::from_utf8(response.body).map_err(|_| protocol("s3 list response is not utf-8"))?;
            let page = xml_values(&body, "Key")?;
            if keys.len() as u64 + page.len() as u64 > self.config.refs_listed_max {
                return Err(StoreError::Protocol {
                    what: format!("refs under {prefix:?} over refs_listed_max {}", self.config.refs_listed_max),
                });
            }
            let progressed = !page.is_empty();
            keys.extend(page);
            let truncated = xml_values(&body, "IsTruncated")?.first().is_some_and(|value| value == "true");
            if !truncated {
                return Ok(keys);
            }
            token = xml_values(&body, "NextContinuationToken")?.into_iter().next();
            if !progressed || token.is_none() {
                return Err(protocol("s3 list page truncated without progress"));
            }
        }
    }
}

impl ObjectStore for S3Store {
    fn put(&self, namespace: Namespace, key: &Hash, bytes: &[u8]) -> Result<(), StoreError> {
        let object = self.key(&[&namespace.prefix(), &key.to_hex()]);
        for _ in 0..PUT_CONFLICT_ATTEMPTS_MAX {
            let conditions = Conditions {
                if_match: None,
                if_none_match: true,
            };
            let response = self.send("PUT", &object, &[], conditions, bytes)?;
            match response.status {
                200 => return Ok(()),
                412 | 409 => {}
                _ => return Err(failure("PUT", &object, &response)),
            }
            match self.read(&object)? {
                Some(existing) if existing.body == bytes => return Ok(()),
                Some(_) => return Err(StoreError::Corrupt { namespace, key: *key }),
                None => {}
            }
        }
        Err(StoreError::Unavailable {
            what: format!("s3 PUT {object} conflicted PUT_CONFLICT_ATTEMPTS_MAX {PUT_CONFLICT_ATTEMPTS_MAX} times"),
        })
    }
    fn get(&self, namespace: Namespace, key: &Hash) -> Result<Option<Vec<u8>>, StoreError> {
        let object = self.key(&[&namespace.prefix(), &key.to_hex()]);
        Ok(self.read(&object)?.map(|response| response.body))
    }
}

impl RefStore for S3Store {
    fn get_ref(&self, name: &str) -> Result<Option<Hash>, StoreError> {
        Ok(self.read_ref(&self.ref_key(name)?)?.map(|(hash, _)| hash))
    }
    fn compare_and_swap(&self, name: &str, expected: Option<Hash>, new: Hash) -> Result<bool, StoreError> {
        let key = self.ref_key(name)?;
        let conditions = match expected {
            None => Conditions {
                if_match: None,
                if_none_match: true,
            },
            Some(expected) => match self.read_ref(&key)? {
                Some((current, etag)) if current == expected && !etag.is_empty() => Conditions {
                    if_match: Some(etag),
                    if_none_match: false,
                },
                _ => return Ok(false),
            },
        };
        let response = self.send("PUT", &key, &[], conditions, &new.0)?;
        match response.status {
            200 => Ok(true),
            412 | 409 => Ok(false),
            404 if expected.is_some() => Ok(false),
            _ => Err(failure("PUT", &key, &response)),
        }
    }
    fn list_refs(&self, prefix: &str) -> Result<Vec<(String, Hash)>, StoreError> {
        let base = self.key(&["refs", ""]);
        let mut refs = Vec::new();
        for key in self.list_keys(&format!("{base}{prefix}"))? {
            let name = key
                .strip_prefix(&base)
                .ok_or_else(|| protocol("s3 listed a key outside the refs prefix"))?;
            if let Some((hash, _)) = self.read_ref(&key)? {
                refs.push((name.to_string(), hash));
            }
        }
        refs.sort();
        Ok(refs)
    }
}

fn xml_values(body: &str, tag: &str) -> Result<Vec<String>, StoreError> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let mut values = Vec::new();
    let mut rest = body;
    while let Some(start) = rest.find(&open) {
        let after = &rest[start + open.len()..];
        let end = after.find(&close).ok_or_else(|| protocol("s3 xml element not closed"))?;
        values.push(xml_unescape(&after[..end])?);
        rest = &after[end + close.len()..];
    }
    Ok(values)
}

fn xml_unescape(text: &str) -> Result<String, StoreError> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        let end = rest[start..].find(';').ok_or_else(|| protocol("s3 xml entity not closed"))? + start;
        let entity = &rest[start + 1..end];
        let decoded = match entity {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            _ => {
                let code = match entity.strip_prefix("#x") {
                    Some(digits) => u32::from_str_radix(digits, 16).ok(),
                    None => entity.strip_prefix('#').and_then(|digits| digits.parse().ok()),
                };
                code.and_then(char::from_u32).ok_or_else(|| protocol("s3 xml entity unknown"))?
            }
        };
        out.push(decoded);
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

fn error_code(body: &[u8]) -> String {
    let text = String::from_utf8_lossy(body);
    xml_values(&text, "Code")
        .ok()
        .and_then(|codes| codes.into_iter().next())
        .unwrap_or_default()
}

fn failure(operation: &str, key: &str, response: &Response) -> StoreError {
    let what = format!("s3 {operation} {key}: {} {}", response.status, error_code(&response.body));
    if response.status >= 500 {
        return StoreError::Unavailable { what };
    }
    StoreError::Protocol { what }
}

fn protocol(what: &str) -> StoreError {
    StoreError::Protocol { what: what.to_string() }
}

fn http_error(error: HttpError) -> StoreError {
    match error {
        HttpError::Timeout { what } => StoreError::Timeout {
            what: format!("s3 {what}"),
        },
        HttpError::Full { bound, value } => StoreError::Protocol {
            what: format!("s3 response over {bound} {value}"),
        },
        HttpError::Malformed { what } => StoreError::Protocol {
            what: format!("s3 malformed {what}"),
        },
        other => StoreError::Unavailable {
            what: format!("s3 {other:?}"),
        },
    }
}
