use crate::wire::{HttpError, Limits, io_error};
use std::io::{Read, Write};
use std::net::TcpStream;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proxy {
    pub authority: String,
}

fn environment(names: [&str; 2]) -> Option<String> {
    names
        .iter()
        .find_map(|name| std::env::var(name).ok().filter(|value| !value.is_empty()))
}

fn bypassed(host: &str, no_proxy: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
    no_proxy.split(',').map(str::trim).filter(|entry| !entry.is_empty()).any(|entry| {
        let entry = entry.trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
        entry == "*"
            || host == entry.trim_start_matches('.')
            || (entry.starts_with('.') && host.ends_with(&entry))
            || host.ends_with(&format!(".{entry}"))
    })
}

pub fn from_environment(host: &str, tls: bool) -> Result<Option<Proxy>, HttpError> {
    let names = if tls {
        ["HTTPS_PROXY", "https_proxy"]
    } else {
        ["HTTP_PROXY", "http_proxy"]
    };
    let Some(url) = environment(names) else { return Ok(None) };
    if environment(["NO_PROXY", "no_proxy"]).is_some_and(|no_proxy| bypassed(host, &no_proxy)) {
        return Ok(None);
    }
    let rest = url.strip_prefix("http://").ok_or_else(|| HttpError::Address {
        what: "proxy url must be http://".to_string(),
    })?;
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err(HttpError::Address {
            what: "proxy url needs a host and no credentials".to_string(),
        });
    }
    let authority = if authority.rsplit_once(':').is_some_and(|(_, port)| !port.contains(']')) {
        authority.to_string()
    } else {
        format!("{authority}:80")
    };
    Ok(Some(Proxy { authority }))
}

pub fn tunnel(stream: &mut TcpStream, authority: &str, limits: &Limits) -> Result<(), HttpError> {
    let request = format!("CONNECT {authority} HTTP/1.1\r\nhost: {authority}\r\n\r\n");
    stream
        .write_all(request.as_bytes())
        .map_err(|error| io_error("proxy connect", error))?;
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() as u64 >= limits.head_bytes_max {
            return Err(HttpError::Full {
                bound: "head_bytes_max",
                value: limits.head_bytes_max,
            });
        }
        if stream.read(&mut byte).map_err(|error| io_error("proxy connect", error))? == 0 {
            return Err(HttpError::Closed { what: "proxy connect" });
        }
        head.push(byte[0]);
    }
    let status = head.get(9..12).and_then(|code| std::str::from_utf8(code).ok());
    if !head.starts_with(b"HTTP/1.") || status != Some("200") {
        let line = String::from_utf8_lossy(&head[..head.iter().position(|byte| *byte == b'\r').unwrap_or(0)]).into_owned();
        return Err(HttpError::Address {
            what: format!("proxy refused CONNECT {authority}: {line}"),
        });
    }
    Ok(())
}
