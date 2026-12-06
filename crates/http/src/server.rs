use crate::wire::{HttpError, Limits, Request, Response, framing, io_error, read_body, read_head, write_message};
use std::io::{BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::mpsc::{Receiver, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub trait Handler: Send + Sync + 'static {
    fn admit(&self, request: &Request) -> Option<Response> {
        let _ = request;
        None
    }
    fn handle(&self, request: Request) -> Response;
}

#[derive(Debug, Clone, Copy)]
pub struct ServerConfig {
    pub limits: Limits,
    pub workers_count: u64,
    pub connections_pending_max: u64,
    pub requests_per_connection_max: u64,
    pub read_timeout_ms: u64,
    pub write_timeout_ms: u64,
}

impl ServerConfig {
    pub fn standard() -> ServerConfig {
        ServerConfig {
            limits: Limits::standard(),
            workers_count: 64,
            connections_pending_max: 1024,
            requests_per_connection_max: 100_000,
            read_timeout_ms: 30_000,
            write_timeout_ms: 60_000,
        }
    }
}

pub struct Server {
    listener: TcpListener,
    config: ServerConfig,
}

impl Server {
    pub fn bind(address: &str, config: ServerConfig) -> Result<Server, HttpError> {
        assert!(config.workers_count > 0 && config.connections_pending_max > 0 && config.requests_per_connection_max > 0);
        let listener = TcpListener::bind(address).map_err(|error| HttpError::Address {
            what: format!("bind {address}: {error}"),
        })?;
        Ok(Server { listener, config })
    }

    pub fn local_addr(&self) -> Result<SocketAddr, HttpError> {
        self.listener.local_addr().map_err(|error| io_error("local addr", error))
    }

    pub fn serve<H: Handler>(self, handler: Arc<H>) -> Result<(), HttpError> {
        let (sender, receiver) = sync_channel::<TcpStream>(self.config.connections_pending_max as usize);
        let receiver = Arc::new(Mutex::new(receiver));
        for index in 0..self.config.workers_count {
            let receiver = Arc::clone(&receiver);
            let handler = Arc::clone(&handler);
            let config = self.config;
            std::thread::Builder::new()
                .name(format!("http-worker-{index}"))
                .spawn(move || worker(&receiver, handler.as_ref(), &config))
                .map_err(|error| io_error("spawn worker", error))?;
        }
        for stream in self.listener.incoming() {
            let Ok(stream) = stream else { continue };
            match sender.try_send(stream) {
                Ok(()) => {}
                Err(TrySendError::Full(stream)) => refuse(stream, &self.config),
                Err(TrySendError::Disconnected(_)) => panic!("every worker exited"),
            }
        }
        Ok(())
    }
}

fn refuse(mut stream: TcpStream, config: &ServerConfig) {
    let _ = stream.set_write_timeout(Some(Duration::from_millis(config.write_timeout_ms)));
    let body = format!("full connections_pending_max {}", config.connections_pending_max);
    let headers = vec![("connection".to_string(), "close".to_string())];
    let _ = write_message(&mut stream, "HTTP/1.1 503 Service Unavailable", &headers, body.as_bytes(), true);
    let _ = stream.flush();
}

fn worker<H: Handler>(receiver: &Mutex<Receiver<TcpStream>>, handler: &H, config: &ServerConfig) {
    loop {
        let stream = receiver.lock().expect("worker queue lock").recv();
        let Ok(stream) = stream else { return };
        connection(stream, handler, config);
    }
}

fn connection<H: Handler>(stream: TcpStream, handler: &H, config: &ServerConfig) {
    let read = Some(Duration::from_millis(config.read_timeout_ms));
    let write = Some(Duration::from_millis(config.write_timeout_ms));
    if stream.set_read_timeout(read).is_err() || stream.set_write_timeout(write).is_err() || stream.set_nodelay(true).is_err() {
        return;
    }
    let mut reader = BufReader::new(stream);
    for served in 0..config.requests_per_connection_max {
        let request = match read_request(&mut reader, &config.limits, handler) {
            Ok(Read::Request(request)) => request,
            Ok(Read::Refused(response)) => {
                let _ = respond(&mut reader, response, true);
                return;
            }
            Ok(Read::Closed) => return,
            Err(error) => {
                if let Some(response) = error_response(&error) {
                    let _ = respond(&mut reader, response, true);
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
        if respond(&mut reader, response, close).is_err() || close {
            return;
        }
    }
}

fn respond(reader: &mut BufReader<TcpStream>, mut response: Response, close: bool) -> Result<(), HttpError> {
    if close {
        response.headers.push(("connection".to_string(), "close".to_string()));
    }
    let start = format!("HTTP/1.1 {} {}", response.status, reason(response.status));
    write_message(reader.get_mut(), &start, &response.headers, &response.body, true)
}

enum Read {
    Request(Request),
    Refused(Response),
    Closed,
}

fn read_request<H: Handler>(reader: &mut BufReader<TcpStream>, limits: &Limits, handler: &H) -> Result<Read, HttpError> {
    let Some(head) = read_head(reader, limits)? else {
        return Ok(Read::Closed);
    };
    let mut parts = head.start.split(' ');
    let (Some(method), Some(target), Some(version), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
        return Err(HttpError::Malformed { what: "request line" });
    };
    if version != "HTTP/1.1" || !target.starts_with('/') || method.is_empty() {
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
        return Ok(Read::Refused(response));
    }
    if request
        .header("expect")
        .is_some_and(|value| value.eq_ignore_ascii_case("100-continue"))
    {
        write_message(reader.get_mut(), "HTTP/1.1 100 Continue", &[], &[], false)?;
    }
    request.body = read_body(reader, body_framing, limits)?;
    Ok(Read::Request(request))
}

fn error_response(error: &HttpError) -> Option<Response> {
    match error {
        HttpError::Full { bound, value } => Some(Response::text(413, &format!("full {bound} {value}"))),
        HttpError::Malformed { what } => Some(Response::text(400, &format!("malformed {what}"))),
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
        408 => "Request Timeout",
        429 => "Too Many Requests",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        412 => "Precondition Failed",
        413 => "Content Too Large",
        422 => "Unprocessable Content",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Status",
    }
}
