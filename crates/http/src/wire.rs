use std::io::{BufRead, ErrorKind, Read, Write};

pub const BODY_RESERVE_BYTES_MAX: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpCanary {
    None,
    ChunkedSkipsBodyMax,
    DeadlineIgnored,
    PipelineDropsBuffered,
}

impl HttpCanary {
    pub const PLANTED: [HttpCanary; 3] = [
        HttpCanary::ChunkedSkipsBodyMax,
        HttpCanary::DeadlineIgnored,
        HttpCanary::PipelineDropsBuffered,
    ];

    pub fn name(self) -> &'static str {
        match self {
            HttpCanary::None => "none",
            HttpCanary::ChunkedSkipsBodyMax => "chunked-skips-body-max",
            HttpCanary::DeadlineIgnored => "deadline-ignored",
            HttpCanary::PipelineDropsBuffered => "pipeline-drops-buffered",
        }
    }

    pub fn from_name(name: &str) -> Option<HttpCanary> {
        std::iter::once(HttpCanary::None)
            .chain(HttpCanary::PLANTED)
            .find(|canary| canary.name() == name)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub head_bytes_max: u64,
    pub headers_max: u64,
    pub body_bytes_max: u64,
    pub canary: HttpCanary,
}

impl Limits {
    pub fn standard() -> Limits {
        Limits {
            head_bytes_max: 64 * 1024,
            headers_max: 128,
            body_bytes_max: 256 * 1024 * 1024,
            canary: HttpCanary::None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HttpError {
    Io { what: &'static str, kind: ErrorKind },
    Timeout { what: &'static str },
    Closed { what: &'static str },
    Malformed { what: &'static str },
    Full { bound: &'static str, value: u64 },
    Deadline { bound: &'static str, value: u64 },
    Address { what: String },
    Tls { what: String },
}

pub fn io_error(what: &'static str, error: std::io::Error) -> HttpError {
    match error.kind() {
        ErrorKind::WouldBlock | ErrorKind::TimedOut => HttpError::Timeout { what },
        ErrorKind::UnexpectedEof | ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted | ErrorKind::BrokenPipe => {
            HttpError::Closed { what }
        }
        kind => HttpError::Io { what, kind },
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub method: String,
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        header(&self.headers, name)
    }
    pub fn path(&self) -> &str {
        self.target.split_once('?').map_or(self.target.as_str(), |(path, _)| path)
    }
    pub fn query(&self) -> Option<&str> {
        self.target.split_once('?').map(|(_, query)| query)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn new(status: u16, body: Vec<u8>) -> Response {
        Response {
            status,
            headers: Vec::new(),
            body,
        }
    }
    pub fn text(status: u16, body: &str) -> Response {
        Response::new(status, body.as_bytes().to_vec()).with_header("content-type", "text/plain")
    }
    pub fn with_header(mut self, name: &str, value: &str) -> Response {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }
    pub fn header(&self, name: &str) -> Option<&str> {
        header(&self.headers, name)
    }
}

pub fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

pub struct Head {
    pub start: String,
    pub headers: Vec<(String, String)>,
}

fn read_line<R: BufRead>(reader: &mut R, bytes_left: &mut u64, line: &mut Vec<u8>, limits: &Limits) -> Result<usize, HttpError> {
    line.clear();
    let read = reader
        .by_ref()
        .take(*bytes_left)
        .read_until(b'\n', line)
        .map_err(|error| io_error("read head", error))?;
    *bytes_left -= read as u64;
    if read > 0 && line.last() != Some(&b'\n') {
        if *bytes_left == 0 {
            return Err(HttpError::Full {
                bound: "head_bytes_max",
                value: limits.head_bytes_max,
            });
        }
        return Err(HttpError::Closed { what: "head" });
    }
    Ok(read)
}

pub(crate) fn line_text(line: &[u8]) -> Result<&str, HttpError> {
    let trimmed = line.strip_suffix(b"\n").unwrap_or(line);
    let trimmed = trimmed.strip_suffix(b"\r").unwrap_or(trimmed);
    std::str::from_utf8(trimmed).map_err(|_| HttpError::Malformed { what: "head utf8" })
}

#[derive(Default)]
pub struct HeadParser {
    start: Option<String>,
    headers: Vec<(String, String)>,
}

impl HeadParser {
    pub fn line(&mut self, line: &[u8], limits: &Limits) -> Result<Option<Head>, HttpError> {
        let text = line_text(line)?;
        let Some(start) = &self.start else {
            self.start = Some(text.to_string());
            return Ok(None);
        };
        if text.is_empty() {
            return Ok(Some(Head {
                start: start.clone(),
                headers: std::mem::take(&mut self.headers),
            }));
        }
        if self.headers.len() as u64 >= limits.headers_max {
            return Err(HttpError::Full {
                bound: "headers_max",
                value: limits.headers_max,
            });
        }
        let (name, value) = text.split_once(':').ok_or(HttpError::Malformed { what: "header" })?;
        if name.is_empty() || name.bytes().any(|byte| byte.is_ascii_whitespace()) {
            return Err(HttpError::Malformed { what: "header name" });
        }
        self.headers.push((name.to_string(), value.trim().to_string()));
        Ok(None)
    }
}

pub fn read_head<R: BufRead>(reader: &mut R, limits: &Limits) -> Result<Option<Head>, HttpError> {
    let mut bytes_left = limits.head_bytes_max;
    let mut line = Vec::new();
    if read_line(reader, &mut bytes_left, &mut line, limits)? == 0 {
        return Ok(None);
    }
    let mut parser = HeadParser::default();
    loop {
        if let Some(head) = parser.line(&line, limits)? {
            return Ok(Some(head));
        }
        if read_line(reader, &mut bytes_left, &mut line, limits)? == 0 {
            return Err(HttpError::Closed { what: "head" });
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Framing {
    Empty,
    Length(u64),
    Chunked,
    UntilClose,
}

pub fn framing(headers: &[(String, String)], until_close_allowed: bool) -> Result<Framing, HttpError> {
    if let Some(encoding) = header(headers, "transfer-encoding") {
        if encoding.eq_ignore_ascii_case("chunked") {
            return Ok(Framing::Chunked);
        }
        return Err(HttpError::Malformed { what: "transfer-encoding" });
    }
    if let Some(length) = header(headers, "content-length") {
        let length = length.parse::<u64>().map_err(|_| HttpError::Malformed { what: "content-length" })?;
        return Ok(Framing::Length(length));
    }
    if until_close_allowed {
        return Ok(Framing::UntilClose);
    }
    Ok(Framing::Empty)
}

pub(crate) fn body_full(limits: &Limits) -> HttpError {
    HttpError::Full {
        bound: "body_bytes_max",
        value: limits.body_bytes_max,
    }
}

pub fn read_body<R: BufRead>(reader: &mut R, framing: Framing, limits: &Limits) -> Result<Vec<u8>, HttpError> {
    match framing {
        Framing::Empty => Ok(Vec::new()),
        Framing::Length(length) => {
            if length > limits.body_bytes_max {
                return Err(body_full(limits));
            }
            let mut body = Vec::with_capacity(length.min(BODY_RESERVE_BYTES_MAX) as usize);
            read_exactly(reader, length, &mut body, "read body")?;
            Ok(body)
        }
        Framing::Chunked => read_chunked(reader, limits),
        Framing::UntilClose => {
            let mut body = Vec::new();
            reader
                .by_ref()
                .take(limits.body_bytes_max + 1)
                .read_to_end(&mut body)
                .map_err(|error| io_error("read body", error))?;
            if body.len() as u64 > limits.body_bytes_max {
                return Err(body_full(limits));
            }
            Ok(body)
        }
    }
}

fn read_exactly<R: BufRead>(reader: &mut R, length: u64, body: &mut Vec<u8>, what: &'static str) -> Result<(), HttpError> {
    let start = body.len() as u64;
    reader
        .by_ref()
        .take(length)
        .read_to_end(body)
        .map_err(|error| io_error(what, error))?;
    if body.len() as u64 - start != length {
        return Err(HttpError::Closed { what });
    }
    Ok(())
}

fn read_chunked<R: BufRead>(reader: &mut R, limits: &Limits) -> Result<Vec<u8>, HttpError> {
    let mut body = Vec::new();
    let mut line = Vec::new();
    loop {
        let mut bytes_left = limits.head_bytes_max;
        if read_line(reader, &mut bytes_left, &mut line, limits)? == 0 {
            return Err(HttpError::Closed { what: "chunk size" });
        }
        let text = line_text(&line)?;
        let size_text = text.split_once(';').map_or(text, |(size, _)| size).trim();
        let size = u64::from_str_radix(size_text, 16).map_err(|_| HttpError::Malformed { what: "chunk size" })?;
        if size == 0 {
            loop {
                if read_line(reader, &mut bytes_left, &mut line, limits)? == 0 {
                    return Err(HttpError::Closed { what: "chunk trailer" });
                }
                if line_text(&line)?.is_empty() {
                    return Ok(body);
                }
            }
        }
        if body.len() as u64 + size > limits.body_bytes_max && limits.canary != HttpCanary::ChunkedSkipsBodyMax {
            return Err(body_full(limits));
        }
        read_exactly(reader, size, &mut body, "read chunk")?;
        let mut crlf = [0u8; 2];
        reader.read_exact(&mut crlf).map_err(|error| io_error("read chunk", error))?;
        if &crlf != b"\r\n" {
            return Err(HttpError::Malformed { what: "chunk terminator" });
        }
    }
}

pub(crate) fn append_message_slices(out: &mut Vec<u8>, start: &str, headers: &[(&str, &str)], body: &[u8], length_header: bool) {
    let extra = start.len() + 64 + headers.iter().map(|(name, value)| name.len() + value.len() + 4).sum::<usize>() + body.len();
    out.reserve(extra);
    out.extend_from_slice(start.as_bytes());
    out.extend_from_slice(b"\r\n");
    let mut has_length = false;
    for (name, value) in headers {
        assert!(!name.contains(['\r', '\n', ':']), "header name is one token");
        assert!(!value.contains(['\r', '\n']), "header value is one line");
        if name.eq_ignore_ascii_case("content-length") {
            has_length = true;
        }
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(value.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    if length_header && !has_length {
        out.extend_from_slice(b"content-length: ");
        let mut digits = [0u8; 20];
        let text = format_u64(body.len() as u64, &mut digits);
        out.extend_from_slice(text);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(body);
}

pub(crate) fn append_message(
    out: &mut Vec<u8>,
    start: &str,
    headers: &[(String, String)],
    extra_header: Option<(&str, &str)>,
    body: &[u8],
    length_header: bool,
) {
    let extra = start.len()
        + 64
        + headers.iter().map(|(name, value)| name.len() + value.len() + 4).sum::<usize>()
        + extra_header.map_or(0, |(name, value)| name.len() + value.len() + 4)
        + body.len();
    out.reserve(extra);
    out.extend_from_slice(start.as_bytes());
    out.extend_from_slice(b"\r\n");
    let mut has_length = false;
    for (name, value) in headers {
        assert!(!name.contains(['\r', '\n', ':']), "header name is one token");
        assert!(!value.contains(['\r', '\n']), "header value is one line");
        if name.eq_ignore_ascii_case("content-length") {
            has_length = true;
        }
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(value.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    if let Some((name, value)) = extra_header {
        assert!(!name.contains(['\r', '\n', ':']), "header name is one token");
        assert!(!value.contains(['\r', '\n']), "header value is one line");
        if name.eq_ignore_ascii_case("content-length") {
            has_length = true;
        }
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(value.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    if length_header && !has_length {
        out.extend_from_slice(b"content-length: ");
        let mut digits = [0u8; 20];
        let text = format_u64(body.len() as u64, &mut digits);
        out.extend_from_slice(text);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(body);
}

fn format_u64(mut value: u64, buffer: &mut [u8; 20]) -> &[u8] {
    if value == 0 {
        buffer[19] = b'0';
        return &buffer[19..];
    }
    let mut index = 20;
    while value > 0 {
        index -= 1;
        buffer[index] = b'0' + (value % 10) as u8;
        value /= 10;
    }
    &buffer[index..]
}

pub fn write_message<W: Write>(
    writer: &mut W,
    start: &str,
    headers: &[(String, String)],
    body: &[u8],
    length_header: bool,
) -> Result<(), HttpError> {
    let mut out = Vec::new();
    append_message(&mut out, start, headers, None, body, length_header);
    writer.write_all(&out).map_err(|error| io_error("write", error))?;
    writer.flush().map_err(|error| io_error("flush", error))
}
