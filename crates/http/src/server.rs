use crate::timed::{Clock, SystemClock, Timed, Transport};
use crate::wire::{HttpError, Limits, Request, Response, append_message, framing, io_error, read_body, read_head, write_message};

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::mpsc::{TrySendError, sync_channel};
use std::sync::{Arc, Mutex};

pub trait Handler: Send + Sync + 'static {
    fn admit(&self, request: &Request) -> Option<Response> {
        let _ = request;
        None
    }
    fn fast_memo(&self, head: &[u8], hash: u64, out: &mut Vec<u8>) -> bool {
        let _ = (head, hash, out);
        false
    }
    fn fast_get(&self, head: &[u8], hash: u64, target: &[u8], headers: &[u8], out: &mut Vec<u8>) -> bool {
        let _ = (head, hash, target, headers, out);
        false
    }
    fn handle(&self, request: Request) -> Response;
    fn handle_async(&self, request: Request, reply: Reply) {
        reply.send(self.handle(request));
    }
}

type Send1 = Box<dyn FnOnce(Response) + Send>;

pub struct Reply {
    send: Option<Send1>,
}

impl Reply {
    pub fn new(send: impl FnOnce(Response) + Send + 'static) -> Reply {
        Reply {
            send: Some(Box::new(send)),
        }
    }

    pub fn send(mut self, response: Response) {
        let send = self.send.take().expect("a reply is sent once");
        send(response);
    }

    pub fn map(mut self, wrap: impl FnOnce(Response) -> Response + Send + 'static) -> Reply {
        let send = self.send.take().expect("a reply is sent once");
        Reply::new(move |response| send(wrap(response)))
    }
}

impl Drop for Reply {
    fn drop(&mut self) {
        if let Some(send) = self.send.take() {
            send(Response::text(500, "the handler dropped its reply"));
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ServerConfig {
    pub limits: Limits,
    pub workers_count: u64,
    pub threads_per_connection: bool,
    pub connections_max: u64,
    pub input_ahead_bytes_max: u64,
    pub accept_queue_max: u64,
    pub connections_pending_max: u64,
    pub requests_per_connection_max: u64,
    pub read_timeout_ms: u64,
    pub write_timeout_ms: u64,
    pub idle_timeout_ms: u64,
    pub head_deadline_ms: u64,
    pub body_grace_ms: u64,
    pub body_bytes_per_s_min: u64,
    pub response_grace_ms: u64,
    pub response_bytes_per_s_min: u64,
}

impl ServerConfig {
    pub fn standard() -> ServerConfig {
        ServerConfig {
            limits: Limits::standard(),
            workers_count: 64,
            threads_per_connection: false,
            connections_max: 1 << 20,
            input_ahead_bytes_max: 64 * 1024,
            accept_queue_max: 65_535,
            connections_pending_max: 65_536,
            requests_per_connection_max: 10_000_000,
            read_timeout_ms: 10_000,
            write_timeout_ms: 10_000,
            idle_timeout_ms: 15_000,
            head_deadline_ms: 10_000,
            body_grace_ms: 10_000,
            body_bytes_per_s_min: 256 * 1024,
            response_grace_ms: 10_000,
            response_bytes_per_s_min: 256 * 1024,
        }
    }

    pub fn check(&self) {
        assert!(self.workers_count > 0 && self.connections_pending_max > 0 && self.requests_per_connection_max > 0);
        assert!(self.connections_max > 0 && self.accept_queue_max > 0);
        assert!(self.read_timeout_ms > 0 && self.write_timeout_ms > 0);
        assert!(self.idle_timeout_ms > 0 && self.head_deadline_ms > 0 && self.body_grace_ms > 0 && self.response_grace_ms > 0);
    }

    pub(crate) fn bound_value(&self, bound: &'static str) -> u64 {
        match bound {
            "idle_timeout_ms" => self.idle_timeout_ms,
            "head_deadline_ms" => self.head_deadline_ms,
            "body_bytes_per_s_min" => self.body_bytes_per_s_min,
            "response_bytes_per_s_min" => self.response_bytes_per_s_min,
            _ => 0,
        }
    }
}

pub trait Session: Read + Write {
    fn pace_read(&mut self, bound: &'static str, grace_ms: u64, bytes_per_s_min: u64);
    fn pace_write(&mut self, bound: &'static str, grace_ms: u64, bytes_per_s_min: u64);
    fn expired(&self) -> Option<&'static str>;
}

impl<T: Transport> Session for Timed<T> {
    fn pace_read(&mut self, bound: &'static str, grace_ms: u64, bytes_per_s_min: u64) {
        Timed::pace_read(self, bound, grace_ms, bytes_per_s_min);
    }
    fn pace_write(&mut self, bound: &'static str, grace_ms: u64, bytes_per_s_min: u64) {
        Timed::pace_write(self, bound, grace_ms, bytes_per_s_min);
    }
    fn expired(&self) -> Option<&'static str> {
        Timed::expired(self)
    }
}

pub struct Server {
    listener: TcpListener,
    config: ServerConfig,
}

#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
fn bind_listener(address: &str, config: &ServerConfig) -> Result<TcpListener, HttpError> {
    use std::net::ToSocketAddrs;
    if !config.threads_per_connection {
        let addresses = address.to_socket_addrs().map_err(|error| HttpError::Address {
            what: format!("bind {address}: {error}"),
        })?;
        let mut last = None;
        for addr in addresses {
            match crate::poll::bind_reuseport(addr, config.accept_queue_max, false) {
                Ok(listener) => return Ok(listener),
                Err(error) => last = Some(error),
            }
        }
        if let Some(error) = last {
            return Err(HttpError::Address {
                what: format!("bind {address}: {error}"),
            });
        }
    }
    TcpListener::bind(address).map_err(|error| HttpError::Address {
        what: format!("bind {address}: {error}"),
    })
}

#[cfg(not(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64"))))]
fn bind_listener(address: &str, _config: &ServerConfig) -> Result<TcpListener, HttpError> {
    TcpListener::bind(address).map_err(|error| HttpError::Address {
        what: format!("bind {address}: {error}"),
    })
}

impl Server {
    pub fn bind(address: &str, config: ServerConfig) -> Result<Server, HttpError> {
        config.check();
        let listener = bind_listener(address, &config)?;
        Ok(Server { listener, config })
    }

    pub fn local_addr(&self) -> Result<SocketAddr, HttpError> {
        self.listener.local_addr().map_err(|error| io_error("local addr", error))
    }

    pub fn serve<H: Handler>(self, handler: Arc<H>) -> Result<(), HttpError> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if !self.config.threads_per_connection {
            return crate::event::serve(self.listener, self.config, handler);
        }
        self.serve_with(handler, |stream, clock, config| {
            Some(Timed::new(
                stream,
                clock,
                config.read_timeout_ms,
                config.write_timeout_ms,
                config.limits.canary,
            ))
        })
    }

    #[cfg(feature = "tls")]
    pub fn serve_tls<H: Handler>(self, handler: Arc<H>, tls: Arc<rustls::ServerConfig>) -> Result<(), HttpError> {
        self.serve_with(handler, move |stream, clock, config| {
            let timed = Timed::new(stream, clock, config.read_timeout_ms, config.write_timeout_ms, config.limits.canary);
            let connection = rustls::ServerConnection::new(Arc::clone(&tls)).ok()?;
            Some(TlsSession(crate::tls::stream::StreamOwned::new(connection, timed)))
        })
    }

    pub fn serve_with<H, S, F>(self, handler: Arc<H>, open: F) -> Result<(), HttpError>
    where
        H: Handler,
        S: Session,
        F: Fn(TcpStream, Arc<dyn Clock>, &ServerConfig) -> Option<S> + Send + Sync + 'static,
    {
        let (sender, receiver) = sync_channel::<TcpStream>(self.config.connections_pending_max as usize);
        let receiver = Arc::new(Mutex::new(receiver));
        let open = Arc::new(open);
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        for index in 0..self.config.workers_count {
            let receiver = Arc::clone(&receiver);
            let handler = Arc::clone(&handler);
            let open = Arc::clone(&open);
            let clock = Arc::clone(&clock);
            let config = self.config;
            std::thread::Builder::new()
                .name(format!("http-worker-{index}"))
                .spawn(move || {
                    loop {
                        let stream = receiver.lock().expect("worker queue lock").recv();
                        let Ok(stream) = stream else { return };
                        if stream.set_nodelay(true).is_err() {
                            continue;
                        }
                        if let Some(session) = open(stream, Arc::clone(&clock), &config) {
                            serve_connection(session, handler.as_ref(), &config);
                        }
                    }
                })
                .map_err(|error| io_error("spawn worker", error))?;
        }
        for stream in self.listener.incoming() {
            let Ok(stream) = stream else { continue };
            match sender.try_send(stream) {
                Ok(()) => {}
                Err(TrySendError::Full(stream)) => refuse(stream, "connections_pending_max", self.config.connections_pending_max),
                Err(TrySendError::Disconnected(_)) => panic!("every worker exited"),
            }
        }
        Ok(())
    }
}

pub(crate) fn refuse(mut stream: TcpStream, bound: &'static str, value: u64) {
    if stream.set_nonblocking(true).is_err() {
        return;
    }
    let body = format!("full {bound} {value}");
    let headers = vec![("connection".to_string(), "close".to_string())];
    let _ = write_message(&mut stream, "HTTP/1.1 503 Service Unavailable", &headers, body.as_bytes(), true);
}

pub fn serve_connection<S: Session, H: Handler>(session: S, handler: &H, config: &ServerConfig) {
    let mut reader = BufReader::new(session);
    for served in 0..config.requests_per_connection_max {
        let request = match read_request(&mut reader, config, handler) {
            Ok(Incoming::Request(request)) => request,
            Ok(Incoming::Refused(response)) => {
                let _ = respond(&mut reader, config, response, true);
                return;
            }
            Ok(Incoming::Closed) => return,
            Err(error) => {
                let error = match reader.get_ref().expired() {
                    Some(bound) => HttpError::Deadline {
                        bound,
                        value: config.bound_value(bound),
                    },
                    None => error,
                };
                if let Some(response) = error_response(&error) {
                    let _ = respond(&mut reader, config, response, true);
                }
                return;
            }
        };
        let last = served + 1 == config.requests_per_connection_max;
        let close = last
            || request
                .header("connection")
                .is_some_and(|value| value.eq_ignore_ascii_case("close"));
        let response = handler.handle(request);
        if respond(&mut reader, config, response, close).is_err() || close {
            return;
        }
    }
}

fn respond<S: Session>(reader: &mut BufReader<S>, config: &ServerConfig, response: Response, close: bool) -> Result<(), HttpError> {
    let mut out = Vec::with_capacity(256 + response.body.len());
    encode_response(&mut out, response, close);
    let session = reader.get_mut();
    session.pace_write(
        "response_bytes_per_s_min",
        config.response_grace_ms,
        config.response_bytes_per_s_min,
    );
    session.write_all(&out).map_err(|error| io_error("write", error))?;
    session.flush().map_err(|error| io_error("flush", error))
}

pub(crate) fn encode_response(out: &mut Vec<u8>, response: Response, close: bool) {
    append_response(out, &response, close);
}

fn append_response(out: &mut Vec<u8>, response: &Response, close: bool) {
    let extra = close.then_some(("connection", "close"));
    let start = format!("HTTP/1.1 {} {}", response.status, reason(response.status));
    append_message(out, &start, &response.headers, extra, &response.body, true);
}

pub fn encode_wire(response: &Response, close: bool) -> Vec<u8> {
    let mut out = Vec::new();
    append_response(&mut out, response, close);
    out
}

enum Incoming {
    Request(Request),
    Refused(Response),
    Closed,
}

fn read_request<S: Session, H: Handler>(reader: &mut BufReader<S>, config: &ServerConfig, handler: &H) -> Result<Incoming, HttpError> {
    let limits = &config.limits;
    reader.get_mut().pace_read("idle_timeout_ms", config.idle_timeout_ms, 0);
    match reader.fill_buf() {
        Ok([]) => return Ok(Incoming::Closed),
        Ok(_) => {}
        Err(error) => return Err(io_error("wait for request", error)),
    }
    reader.get_mut().pace_read("head_deadline_ms", config.head_deadline_ms, 0);
    let Some(head) = read_head(reader, limits)? else {
        return Ok(Incoming::Closed);
    };
    let mut parts = head.start.split(' ');
    let (Some(method), Some(target), Some(version), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return Err(HttpError::Malformed { what: "request line" });
    };
    if version != "HTTP/1.1" || !target.starts_with('/') || method.is_empty() || !method.bytes().all(|byte| byte.is_ascii_uppercase()) {
        return Err(HttpError::Malformed { what: "request line" });
    }
    let body_framing = framing(&head.headers, false)?;
    let mut request = Request {
        method: method.to_string(),
        target: target.to_string(),
        headers: head.headers,
        body: Vec::new(),
    };
    if let Some(response) = handler.admit(&request) {
        return Ok(Incoming::Refused(response));
    }
    reader
        .get_mut()
        .pace_read("body_bytes_per_s_min", config.body_grace_ms, config.body_bytes_per_s_min);
    if request
        .header("expect")
        .is_some_and(|value| value.eq_ignore_ascii_case("100-continue"))
    {
        write_message(reader.get_mut(), "HTTP/1.1 100 Continue", &[], &[], false)?;
    }
    request.body = read_body(reader, body_framing, limits)?;
    Ok(Incoming::Request(request))
}

pub(crate) fn error_response(error: &HttpError) -> Option<Response> {
    match error {
        HttpError::Full { bound, value } => Some(Response::text(413, &format!("full {bound} {value}"))),
        HttpError::Malformed { what } => Some(Response::text(400, &format!("malformed {what}"))),
        HttpError::Deadline { bound, value } if *bound != "idle_timeout_ms" => {
            Some(Response::text(408, &format!("deadline {bound} {value}")))
        }
        _ => None,
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        100 => "Continue",
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        412 => "Precondition Failed",
        413 => "Content Too Large",
        422 => "Unprocessable Content",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

#[cfg(feature = "tls")]
struct TlsSession(crate::tls::stream::StreamOwned<rustls::ServerConnection, Timed<TcpStream>>);

#[cfg(feature = "tls")]
impl Read for TlsSession {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(buf)
    }
}

#[cfg(feature = "tls")]
impl Write for TlsSession {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

#[cfg(feature = "tls")]
impl Session for TlsSession {
    fn pace_read(&mut self, bound: &'static str, grace_ms: u64, bytes_per_s_min: u64) {
        self.0.sock.pace_read(bound, grace_ms, bytes_per_s_min);
    }
    fn pace_write(&mut self, bound: &'static str, grace_ms: u64, bytes_per_s_min: u64) {
        self.0.sock.pace_write(bound, grace_ms, bytes_per_s_min);
    }
    fn expired(&self) -> Option<&'static str> {
        self.0.sock.expired()
    }
}
