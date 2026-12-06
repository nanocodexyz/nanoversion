use crate::tls::{Roots, Stream};
use crate::wire::{Framing, HttpError, Limits, Response, append_message_slices, framing, header, io_error, read_body, read_head};
use std::io::{BufReader, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::Mutex;
use std::time::Duration;

#[derive(Debug, Clone, Copy)]
pub struct ClientConfig {
    pub limits: Limits,
    pub connect_timeout_ms: u64,
    pub read_timeout_ms: u64,
    pub write_timeout_ms: u64,
    pub idle_connections_max: u64,
}

impl ClientConfig {
    pub fn standard() -> ClientConfig {
        ClientConfig {
            limits: Limits::standard(),
            connect_timeout_ms: 5_000,
            read_timeout_ms: 60_000,
            write_timeout_ms: 60_000,
            idle_connections_max: 32,
        }
    }
}

pub struct Client {
    authority: String,
    direct_addr: Option<SocketAddr>,
    tls_host: Option<String>,
    proxy: Option<crate::proxy::Proxy>,
    base_path: String,
    config: ClientConfig,
    authorization: Option<String>,
    idle: Mutex<Vec<BufReader<Stream>>>,
}

struct Failure {
    error: HttpError,
    stale: bool,
}

impl Client {
    pub fn new(url: &str, config: ClientConfig) -> Result<Client, HttpError> {
        assert!(config.connect_timeout_ms > 0 && config.read_timeout_ms > 0 && config.write_timeout_ms > 0);
        let (rest, tls) = match (url.strip_prefix("http://"), url.strip_prefix("https://")) {
            (Some(rest), _) => (rest, false),
            (None, Some(rest)) => (rest, true),
            (None, None) => {
                return Err(HttpError::Address {
                    what: format!("only http:// and https:// urls: {url}"),
                });
            }
        };
        let (authority, base_path) = match rest.find('/') {
            Some(index) => (&rest[..index], rest[index..].trim_end_matches('/')),
            None => (rest, ""),
        };
        if authority.is_empty() {
            return Err(HttpError::Address {
                what: format!("no host: {url}"),
            });
        }
        let port_default = if tls { 443 } else { 80 };
        let (host, authority) = match authority.rsplit_once(':') {
            Some((host, port)) if !authority.ends_with(']') && !port.is_empty() => (host.to_string(), authority.to_string()),
            _ => (authority.to_string(), format!("{authority}:{port_default}")),
        };
        if tls && !crate::tls::available() {
            return Err(HttpError::Tls {
                what: format!("{url}: built without the tls feature"),
            });
        }
        let proxy = crate::proxy::from_environment(&host, tls)?;
        let dial = proxy.as_ref().map_or(authority.as_str(), |proxy| proxy.authority.as_str());
        let direct_addr = dial.parse::<SocketAddr>().ok();
        Ok(Client {
            authority,
            direct_addr,
            proxy,
            tls_host: tls.then_some(host),
            base_path: base_path.to_string(),
            config,
            authorization: None,
            idle: Mutex::new(Vec::new()),
        })
    }

    pub fn with_authorization(mut self, value: String) -> Client {
        assert!(!value.contains(['\r', '\n']), "authorization is one header line");
        self.authorization = Some(value);
        self
    }

    pub fn authority(&self) -> &str {
        &self.authority
    }

    pub fn base_path(&self) -> &str {
        &self.base_path
    }

    pub fn config(&self) -> &ClientConfig {
        &self.config
    }

    pub fn get(&self, target: &str) -> Result<Response, HttpError> {
        self.request_headers("GET", target, &[], &[])
    }

    pub fn post(&self, target: &str, body: &[u8]) -> Result<Response, HttpError> {
        self.request_headers("POST", target, &[], body)
    }

    pub fn request(&self, method: &str, target: &str, headers: &[(String, String)], body: &[u8]) -> Result<Response, HttpError> {
        let borrowed: Vec<(&str, &str)> = headers.iter().map(|(name, value)| (name.as_str(), value.as_str())).collect();
        self.request_headers(method, target, &borrowed, body)
    }

    pub fn request_headers(&self, method: &str, target: &str, headers: &[(&str, &str)], body: &[u8]) -> Result<Response, HttpError> {
        assert!(target.starts_with('/'), "target is absolute");
        let pooled = self.idle.lock().expect("client pool lock").pop();
        let reused = pooled.is_some();
        let mut connection = match pooled {
            Some(connection) => connection,
            None => self.connect()?,
        };
        let result = match self.exchange(&mut connection, method, target, headers, body) {
            Err(failure) if reused && failure.stale => {
                connection = self.connect()?;
                self.exchange(&mut connection, method, target, headers, body)
            }
            other => other,
        };
        match result {
            Ok((response, keep_alive)) => {
                if keep_alive {
                    self.release(connection);
                }
                Ok(response)
            }
            Err(failure) => Err(failure.error),
        }
    }

    fn release(&self, connection: BufReader<Stream>) {
        let mut idle = self.idle.lock().expect("client pool lock");
        if (idle.len() as u64) < self.config.idle_connections_max {
            idle.push(connection);
        }
    }

    fn connect_one(&self, address: &SocketAddr) -> Result<BufReader<Stream>, HttpError> {
        let mut stream = TcpStream::connect_timeout(address, Duration::from_millis(self.config.connect_timeout_ms))
            .map_err(|error| io_error("connect", error))?;
        let read = Some(Duration::from_millis(self.config.read_timeout_ms));
        let write = Some(Duration::from_millis(self.config.write_timeout_ms));
        stream.set_read_timeout(read).map_err(|error| io_error("set read timeout", error))?;
        stream
            .set_write_timeout(write)
            .map_err(|error| io_error("set write timeout", error))?;
        stream.set_nodelay(true).map_err(|error| io_error("set nodelay", error))?;
        if self.proxy.is_some() && self.tls_host.is_some() {
            crate::proxy::tunnel(&mut stream, &self.authority, &self.config.limits)?;
        }
        let stream = match &self.tls_host {
            Some(host) => crate::tls::connect(stream, host, &Roots::Default)?,
            None => Stream::Plain(stream),
        };
        Ok(BufReader::new(stream))
    }

    fn connect(&self) -> Result<BufReader<Stream>, HttpError> {
        if let Some(address) = &self.direct_addr {
            return self.connect_one(address);
        }
        let dial = self
            .proxy
            .as_ref()
            .map_or(self.authority.as_str(), |proxy| proxy.authority.as_str());
        let addresses = dial.to_socket_addrs().map_err(|error| HttpError::Address {
            what: format!("resolve {dial}: {error}"),
        })?;
        let mut last = HttpError::Address {
            what: format!("no address for {dial}"),
        };
        for address in addresses {
            match self.connect_one(&address) {
                Ok(stream) => return Ok(stream),
                Err(error) => last = error,
            }
        }
        Err(last)
    }

    fn exchange(
        &self,
        connection: &mut BufReader<Stream>,
        method: &str,
        target: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> Result<(Response, bool), Failure> {
        let limits = &self.config.limits;
        if body.len() as u64 > limits.body_bytes_max {
            return Err(Failure {
                error: HttpError::Full {
                    bound: "body_bytes_max",
                    value: limits.body_bytes_max,
                },
                stale: false,
            });
        }
        let mut all: Vec<(&str, &str)> = Vec::with_capacity(headers.len() + 2);
        if !headers.iter().any(|(name, _)| name.eq_ignore_ascii_case("host")) {
            all.push(("host", self.authority.as_str()));
        }
        if let Some(value) = &self.authorization
            && !headers.iter().any(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        {
            all.push(("authorization", value.as_str()));
        }
        all.extend_from_slice(headers);
        let start = match (&self.proxy, &self.tls_host) {
            (Some(_), None) => format!("{method} http://{}{}{target} HTTP/1.1", self.authority, self.base_path),
            _ => format!("{method} {}{target} HTTP/1.1", self.base_path),
        };
        let length_header = !body.is_empty() || method == "POST" || method == "PUT";
        let mut out = Vec::new();
        append_message_slices(&mut out, &start, &all, body, length_header);
        let writer = connection.get_mut();
        writer.write_all(&out).and_then(|()| writer.flush()).map_err(|error| Failure {
            error: io_error("write", error),
            stale: true,
        })?;
        self.read_response(connection, method == "HEAD")
    }

    fn read_response(&self, connection: &mut BufReader<Stream>, head_only: bool) -> Result<(Response, bool), Failure> {
        let limits = &self.config.limits;
        let mut first = true;
        loop {
            let head = match read_head(connection, limits) {
                Ok(Some(head)) => head,
                Ok(None) => {
                    return Err(Failure {
                        error: HttpError::Closed { what: "response head" },
                        stale: first,
                    });
                }
                Err(error) => {
                    let stale = first && matches!(error, HttpError::Closed { .. });
                    return Err(Failure { error, stale });
                }
            };
            first = false;
            let fail = |error| Failure { error, stale: false };
            let mut parts = head.start.splitn(3, ' ');
            let version = parts.next().unwrap_or("");
            let status = parts
                .next()
                .and_then(|status| status.parse::<u16>().ok())
                .ok_or(HttpError::Malformed { what: "status line" })
                .map_err(fail)?;
            if !version.starts_with("HTTP/1.") {
                return Err(fail(HttpError::Malformed { what: "http version" }));
            }
            if status == 100 {
                continue;
            }
            let no_body = head_only || status == 204 || status == 304 || (100..200).contains(&status);
            let body_framing = if no_body {
                Framing::Empty
            } else {
                framing(&head.headers, true).map_err(fail)?
            };
            let body = read_body(connection, body_framing, limits).map_err(fail)?;
            let close = header(&head.headers, "connection").is_some_and(|value| value.eq_ignore_ascii_case("close"));
            let keep_alive = !close && version == "HTTP/1.1" && body_framing != Framing::UntilClose;
            let response = Response {
                status,
                headers: head.headers,
                body,
            };
            return Ok((response, keep_alive));
        }
    }
}
