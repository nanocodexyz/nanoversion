use crate::Config;
use crate::address::{Endpoint, PostgresAddress, Tls};
use crate::crypto;
use crate::scram::{MECHANISM, ScramClient, ScramError};
use std::collections::BTreeSet;
use std::io::{BufReader, ErrorKind, Read, Write};
use std::net::TcpStream;
use std::os::unix::net::UnixStream;
use std::time::Duration;

pub const PROTOCOL_VERSION: i32 = 196_608;
pub const OID_TEXT: i32 = 25;
pub const OID_BYTEA: i32 = 17;
pub const OID_INT8: i32 = 20;
pub const OID_BYTEA_ARRAY: i32 = 1001;
pub const OID_TEXT_ARRAY: i32 = 1009;
pub const FORMAT_BINARY: i16 = 1;
const SCRAM_NONCE_BYTES: usize = 18;
const HEADER_BYTES: usize = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PostgresError {
    Io { kind: ErrorKind, what: String },
    Server { severity: String, code: String, message: String },
    Protocol { what: String },
    Unsupported { what: String },
    Authentication { what: String },
}

pub enum Param<'a> {
    Text(&'a str),
    Bytes(&'a [u8]),
    Int8(i64),
    TextArray(&'a [&'a str]),
    BytesArray(&'a [&'a [u8]]),
}

pub type Row = Vec<Option<Vec<u8>>>;

pub struct Outcome {
    pub rows: Vec<Row>,
    pub affected: u64,
}

pub struct Step<'a> {
    pub name: &'static str,
    pub sql: &'a str,
    pub params: &'a [Param<'a>],
    pub rows_max: u64,
}

enum Stream {
    Tcp(TcpStream),
    Tls(Box<nanoversion_http::tls::Stream>),
    Unix(UnixStream),
}

impl Read for Stream {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Stream::Tcp(stream) => stream.read(buffer),
            Stream::Tls(stream) => stream.read(buffer),
            Stream::Unix(stream) => stream.read(buffer),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        match self {
            Stream::Tcp(stream) => stream.write(buffer),
            Stream::Tls(stream) => stream.write(buffer),
            Stream::Unix(stream) => stream.write(buffer),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Stream::Tcp(stream) => stream.flush(),
            Stream::Tls(stream) => stream.flush(),
            Stream::Unix(stream) => stream.flush(),
        }
    }
}

pub struct Connection {
    stream: BufReader<Stream>,
    message_bytes_max: u64,
    prepared: BTreeSet<&'static str>,
    pub broken: bool,
}

fn io(what: &str, error: std::io::Error) -> PostgresError {
    PostgresError::Io {
        kind: error.kind(),
        what: format!("{what}: {error}"),
    }
}

fn protocol(what: impl Into<String>) -> PostgresError {
    PostgresError::Protocol { what: what.into() }
}

fn message(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_BYTES + body.len());
    out.push(tag);
    out.extend_from_slice(&length_prefix(body.len()));
    out.extend_from_slice(body);
    out
}

fn length_prefix(body_bytes: usize) -> [u8; 4] {
    i32::try_from(body_bytes + 4).expect("postgres message fits i32").to_be_bytes()
}

const SSL_REQUEST_CODE: i32 = 80_877_103;
const SSL_REQUEST_BYTES: i32 = 8;

fn upgrade(mut stream: TcpStream, host: &str, roots: Option<&str>) -> Result<Stream, PostgresError> {
    let mut request = SSL_REQUEST_BYTES.to_be_bytes().to_vec();
    request.extend_from_slice(&SSL_REQUEST_CODE.to_be_bytes());
    stream.write_all(&request).map_err(|error| io("ssl request", error))?;
    let mut answer = [0u8; 1];
    stream.read_exact(&mut answer).map_err(|error| io("ssl request", error))?;
    if answer[0] != b'S' {
        return Err(PostgresError::Unsupported {
            what: format!("server {host} refused tls (answered {:?})", answer[0] as char),
        });
    }
    let roots = match roots {
        Some(path) => nanoversion_http::tls::Roots::Only(path.to_string()),
        None => nanoversion_http::tls::Roots::Default,
    };
    let tls = nanoversion_http::tls::connect(stream, host, &roots).map_err(|error| PostgresError::Authentication {
        what: format!("tls: {error:?}"),
    })?;
    Ok(Stream::Tls(Box::new(tls)))
}

fn connect_stream(endpoint: &Endpoint, tls: &Tls, timeout: Duration) -> Result<Stream, PostgresError> {
    match endpoint {
        Endpoint::Tcp { host, port } => {
            let stream = TcpStream::connect((host.as_str(), *port)).map_err(|error| io("connect", error))?;
            stream.set_nodelay(true).map_err(|error| io("nodelay", error))?;
            stream.set_read_timeout(Some(timeout)).map_err(|error| io("timeout", error))?;
            stream.set_write_timeout(Some(timeout)).map_err(|error| io("timeout", error))?;
            match tls {
                Tls::Disable => Ok(Stream::Tcp(stream)),
                Tls::Verify { roots } => upgrade(stream, host, roots.as_deref()),
            }
        }
        Endpoint::Unix { socket } => {
            let stream = UnixStream::connect(socket).map_err(|error| io("connect", error))?;
            stream.set_read_timeout(Some(timeout)).map_err(|error| io("timeout", error))?;
            stream.set_write_timeout(Some(timeout)).map_err(|error| io("timeout", error))?;
            Ok(Stream::Unix(stream))
        }
    }
}

impl Connection {
    pub fn connect(address: &PostgresAddress, config: &Config) -> Result<Connection, PostgresError> {
        assert!(config.io_timeout_ms > 0, "io_timeout_ms must be positive");
        let stream = connect_stream(&address.endpoint, &address.tls, Duration::from_millis(config.io_timeout_ms))?;
        let mut connection = Connection {
            stream: BufReader::new(stream),
            message_bytes_max: config.message_bytes_max,
            prepared: BTreeSet::new(),
            broken: false,
        };
        let mut body = PROTOCOL_VERSION.to_be_bytes().to_vec();
        for (key, value) in [
            ("user", address.user.as_str()),
            ("database", &address.database),
            ("client_encoding", "UTF8"),
        ] {
            body.extend_from_slice(key.as_bytes());
            body.push(0);
            body.extend_from_slice(value.as_bytes());
            body.push(0);
        }
        body.push(0);
        let mut startup = length_prefix(body.len()).to_vec();
        startup.extend_from_slice(&body);
        connection.send(&startup)?;
        connection.authenticate(address.password.as_deref(), config.scram_iterations_max)?;
        connection.wait_ready()?;
        Ok(connection)
    }

    fn send(&mut self, bytes: &[u8]) -> Result<(), PostgresError> {
        let result = self.stream.get_mut().write_all(bytes);
        result.map_err(|error| {
            self.broken = true;
            io("write", error)
        })
    }

    fn receive(&mut self) -> Result<(u8, Vec<u8>), PostgresError> {
        let result = self.receive_unchecked();
        if result.is_err() {
            self.broken = true;
        }
        result
    }

    fn receive_unchecked(&mut self) -> Result<(u8, Vec<u8>), PostgresError> {
        let mut header = [0u8; HEADER_BYTES];
        self.stream.read_exact(&mut header).map_err(|error| io("read", error))?;
        let length = i32::from_be_bytes(header[1..].try_into().expect("four bytes"));
        if length < 4 {
            return Err(protocol(format!("message length {length} under 4")));
        }
        let body_bytes = length as u64 - 4;
        if body_bytes > self.message_bytes_max {
            return Err(protocol(format!(
                "message of {body_bytes} bytes over message_bytes_max {}",
                self.message_bytes_max
            )));
        }
        let mut body = vec![0u8; body_bytes as usize];
        self.stream.read_exact(&mut body).map_err(|error| io("read", error))?;
        Ok((header[0], body))
    }

    fn authenticate(&mut self, password: Option<&str>, iterations_max: u32) -> Result<(), PostgresError> {
        loop {
            let (tag, body) = self.receive()?;
            match tag {
                b'R' => {}
                b'E' => return Err(server_error(&body)),
                b'N' => continue,
                _ => return Err(protocol(format!("unexpected message {:?} during authentication", tag as char))),
            }
            let code = read_i32(&body, 0)?;
            match code {
                0 => return Ok(()),
                3 => {
                    let password = password.ok_or_else(|| authentication("server asked for a password and none was given"))?;
                    let mut body = password.as_bytes().to_vec();
                    body.push(0);
                    self.send(&message(b'p', &body))?;
                }
                5 => {
                    return Err(PostgresError::Unsupported {
                        what: "md5 authentication".to_string(),
                    });
                }
                10 => {
                    let password = password.ok_or_else(|| authentication("server asked for a password and none was given"))?;
                    self.scram(&body[4..], password, iterations_max)?;
                }
                _ => {
                    return Err(PostgresError::Unsupported {
                        what: format!("authentication method {code}"),
                    });
                }
            }
        }
    }

    fn scram(&mut self, mechanisms: &[u8], password: &str, iterations_max: u32) -> Result<(), PostgresError> {
        let offered = mechanisms.split(|byte| *byte == 0).any(|name| name == MECHANISM.as_bytes());
        if !offered {
            return Err(PostgresError::Unsupported {
                what: "sasl without SCRAM-SHA-256".to_string(),
            });
        }
        let mut nonce = [0u8; SCRAM_NONCE_BYTES];
        crypto::random_bytes(&mut nonce).map_err(|error| io("read /dev/urandom", error))?;
        let client = ScramClient::new(&nonce);
        let first = client.client_first();
        let mut body = MECHANISM.as_bytes().to_vec();
        body.push(0);
        body.extend_from_slice(&i32::try_from(first.len()).expect("scram message fits i32").to_be_bytes());
        body.extend_from_slice(first.as_bytes());
        self.send(&message(b'p', &body))?;
        let server_first = self.sasl_step(11)?;
        let last = client
            .client_final(password.as_bytes(), &server_first, iterations_max)
            .map_err(scram_error)?;
        self.send(&message(b'p', last.message.as_bytes()))?;
        let server_final = self.sasl_step(12)?;
        last.verify(&server_final).map_err(scram_error)
    }

    fn sasl_step(&mut self, code_expected: i32) -> Result<String, PostgresError> {
        let (tag, body) = self.receive()?;
        if tag == b'E' {
            return Err(server_error(&body));
        }
        if tag != b'R' || read_i32(&body, 0)? != code_expected {
            return Err(protocol(format!("expected sasl step {code_expected}")));
        }
        String::from_utf8(body[4..].to_vec()).map_err(|_| protocol("sasl message is not utf-8"))
    }

    fn wait_ready(&mut self) -> Result<(), PostgresError> {
        let mut failure = None;
        loop {
            let (tag, body) = self.receive()?;
            match tag {
                b'Z' => return failure.map_or(Ok(()), Err),
                b'E' => failure = failure.or(Some(server_error(&body))),
                _ => {}
            }
        }
    }

    pub fn simple(&mut self, sql: &str) -> Result<(), PostgresError> {
        let mut body = sql.as_bytes().to_vec();
        body.push(0);
        self.send(&message(b'Q', &body))?;
        self.wait_ready()
    }

    pub fn query(&mut self, sql: &str, params: &[Param], rows_max: u64) -> Result<Outcome, PostgresError> {
        let result = self.query_unchecked("", sql, params, rows_max, true);
        if matches!(&result, Err(error) if !matches!(error, PostgresError::Server { .. })) {
            self.broken = true;
        }
        result
    }

    pub fn query_prepared(&mut self, name: &'static str, sql: &str, params: &[Param], rows_max: u64) -> Result<Outcome, PostgresError> {
        assert!(!name.is_empty(), "prepared statement name must not be empty");
        let needs_parse = !self.prepared.contains(name);
        let result = self.query_unchecked(name, sql, params, rows_max, needs_parse);
        if matches!(&result, Err(error) if !matches!(error, PostgresError::Server { .. })) {
            self.broken = true;
        }
        result
    }

    pub fn pipeline(&mut self, steps: &[Step]) -> Result<Vec<Outcome>, PostgresError> {
        assert!(!steps.is_empty(), "a pipeline has at least one step");
        let result = self.pipeline_unchecked(steps);
        if matches!(&result, Err(error) if !matches!(error, PostgresError::Server { .. })) {
            self.broken = true;
        }
        result
    }

    fn pipeline_unchecked(&mut self, steps: &[Step]) -> Result<Vec<Outcome>, PostgresError> {
        let mut parsing: Vec<&'static str> = Vec::with_capacity(steps.len());
        let mut request = Vec::with_capacity(256);
        for step in steps {
            assert!(!step.name.is_empty(), "prepared statement name must not be empty");
            if !self.prepared.contains(step.name) && !parsing.contains(&step.name) {
                push_parse_message(&mut request, step.name, step.sql, step.params);
                parsing.push(step.name);
            }
            push_bind_message(&mut request, step.name, step.params);
            request.extend_from_slice(&message(b'E', &[0, 0, 0, 0, 0]));
        }
        request.extend_from_slice(&message(b'S', &[]));
        self.send(&request)?;
        let mut outcomes: Vec<Outcome> = steps
            .iter()
            .map(|_| Outcome {
                rows: Vec::new(),
                affected: 0,
            })
            .collect();
        let mut index = 0usize;
        let mut parsed = 0usize;
        let mut failure = None;
        loop {
            let (tag, body) = self.receive()?;
            match tag {
                b'1' => {
                    if let Some(name) = parsing.get(parsed) {
                        self.prepared.insert(name);
                    }
                    parsed += 1;
                }
                b'D' if failure.is_none() => {
                    let Some(outcome) = outcomes.get_mut(index) else {
                        failure = Some(protocol("row after the last pipeline step"));
                        continue;
                    };
                    if outcome.rows.len() as u64 >= steps[index].rows_max {
                        failure = Some(protocol(format!("rows over rows_max {}", steps[index].rows_max)));
                        continue;
                    }
                    outcome.rows.push(parse_row(&body)?);
                }
                b'C' => {
                    if let Some(outcome) = outcomes.get_mut(index) {
                        outcome.affected = parse_affected(&body)?;
                    }
                    index += 1;
                }
                b'E' => failure = failure.or(Some(server_error(&body))),
                b'Z' => {
                    if failure.is_none() && index != steps.len() {
                        failure = Some(protocol(format!("pipeline completed {index} of {} steps", steps.len())));
                    }
                    return failure.map_or(Ok(outcomes), Err);
                }
                _ => {}
            }
        }
    }

    fn query_unchecked(
        &mut self,
        name: &'static str,
        sql: &str,
        params: &[Param],
        rows_max: u64,
        parse: bool,
    ) -> Result<Outcome, PostgresError> {
        let capacity: usize = 128
            + params
                .iter()
                .map(|param| match param {
                    Param::Text(text) => text.len() + 4,
                    Param::Bytes(bytes) => bytes.len() + 4,
                    Param::Int8(_) => 12,
                    Param::TextArray(items) => 24 + items.iter().map(|item| item.len() + 4).sum::<usize>(),
                    Param::BytesArray(items) => 24 + items.iter().map(|item| item.len() + 4).sum::<usize>(),
                })
                .sum::<usize>();
        let mut request = Vec::with_capacity(capacity);
        if parse {
            push_parse_message(&mut request, name, sql, params);
        }
        push_bind_message(&mut request, name, params);
        request.extend_from_slice(&message(b'E', &[0, 0, 0, 0, 0]));
        request.extend_from_slice(&message(b'S', &[]));
        self.send(&request)?;
        let mut outcome = Outcome {
            rows: Vec::new(),
            affected: 0,
        };
        let mut failure = None;
        let mut parsed = false;
        loop {
            let (tag, body) = self.receive()?;
            match tag {
                b'1' => parsed = true,
                b'D' if failure.is_none() => {
                    if outcome.rows.len() as u64 >= rows_max {
                        failure = Some(protocol(format!("rows over rows_max {rows_max}")));
                        continue;
                    }
                    outcome.rows.push(parse_row(&body)?);
                }
                b'C' => outcome.affected = parse_affected(&body)?,
                b'E' => failure = failure.or(Some(server_error(&body))),
                b'Z' => {
                    if parsed && !name.is_empty() && failure.is_none() {
                        self.prepared.insert(name);
                    }
                    return failure.map_or(Ok(outcome), Err);
                }
                _ => {}
            }
        }
    }
}

fn push_framed(out: &mut Vec<u8>, tag: u8, write_body: impl FnOnce(&mut Vec<u8>)) {
    out.push(tag);
    let length_offset = out.len();
    out.extend_from_slice(&[0u8; 4]);
    let body_start = out.len();
    write_body(out);
    let body_bytes = out.len() - body_start;
    out[length_offset..length_offset + 4].copy_from_slice(&length_prefix(body_bytes));
}

fn push_parse_message(out: &mut Vec<u8>, name: &str, sql: &str, params: &[Param]) {
    push_framed(out, b'P', |body| {
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        body.extend_from_slice(sql.as_bytes());
        body.push(0);
        body.extend_from_slice(&i16::try_from(params.len()).expect("params fit i16").to_be_bytes());
        for param in params {
            let oid = match param {
                Param::Text(_) => OID_TEXT,
                Param::Bytes(_) => OID_BYTEA,
                Param::Int8(_) => OID_INT8,
                Param::TextArray(_) => OID_TEXT_ARRAY,
                Param::BytesArray(_) => OID_BYTEA_ARRAY,
            };
            body.extend_from_slice(&oid.to_be_bytes());
        }
    });
}

fn push_array_param(
    body: &mut Vec<u8>,
    element_oid: i32,
    count: usize,
    total_element_bytes: usize,
    write_elements: impl FnOnce(&mut Vec<u8>),
) {
    if count == 0 {
        body.extend_from_slice(&12i32.to_be_bytes());
        body.extend_from_slice(&0i32.to_be_bytes());
        body.extend_from_slice(&0i32.to_be_bytes());
        body.extend_from_slice(&element_oid.to_be_bytes());
        return;
    }
    let payload_bytes = 20 + count * 4 + total_element_bytes;
    body.extend_from_slice(&i32::try_from(payload_bytes).expect("array param fits i32").to_be_bytes());
    body.extend_from_slice(&1i32.to_be_bytes());
    body.extend_from_slice(&0i32.to_be_bytes());
    body.extend_from_slice(&element_oid.to_be_bytes());
    body.extend_from_slice(&i32::try_from(count).expect("array count fits i32").to_be_bytes());
    body.extend_from_slice(&1i32.to_be_bytes());
    write_elements(body);
}

fn push_bind_message(out: &mut Vec<u8>, name: &str, params: &[Param]) {
    push_framed(out, b'B', |body| {
        body.push(0);
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        body.extend_from_slice(&1i16.to_be_bytes());
        body.extend_from_slice(&FORMAT_BINARY.to_be_bytes());
        body.extend_from_slice(&i16::try_from(params.len()).expect("params fit i16").to_be_bytes());
        for param in params {
            match param {
                Param::Text(text) => {
                    let bytes = text.as_bytes();
                    body.extend_from_slice(&i32::try_from(bytes.len()).expect("param fits i32").to_be_bytes());
                    body.extend_from_slice(bytes);
                }
                Param::Bytes(bytes) => {
                    body.extend_from_slice(&i32::try_from(bytes.len()).expect("param fits i32").to_be_bytes());
                    body.extend_from_slice(bytes);
                }
                Param::Int8(value) => {
                    body.extend_from_slice(&8i32.to_be_bytes());
                    body.extend_from_slice(&value.to_be_bytes());
                }
                Param::TextArray(items) => {
                    let total: usize = items.iter().map(|item| item.len()).sum();
                    push_array_param(body, OID_TEXT, items.len(), total, |body| {
                        for item in *items {
                            let bytes = item.as_bytes();
                            body.extend_from_slice(&i32::try_from(bytes.len()).expect("elem fits i32").to_be_bytes());
                            body.extend_from_slice(bytes);
                        }
                    });
                }
                Param::BytesArray(items) => {
                    let total: usize = items.iter().map(|item| item.len()).sum();
                    push_array_param(body, OID_BYTEA, items.len(), total, |body| {
                        for bytes in *items {
                            body.extend_from_slice(&i32::try_from(bytes.len()).expect("elem fits i32").to_be_bytes());
                            body.extend_from_slice(bytes);
                        }
                    });
                }
            }
        }
        body.extend_from_slice(&1i16.to_be_bytes());
        body.extend_from_slice(&FORMAT_BINARY.to_be_bytes());
    });
}

fn read_i32(body: &[u8], offset: usize) -> Result<i32, PostgresError> {
    let bytes = body.get(offset..offset + 4).ok_or_else(|| protocol("truncated int32"))?;
    Ok(i32::from_be_bytes(bytes.try_into().expect("four bytes")))
}

fn parse_row(body: &[u8]) -> Result<Row, PostgresError> {
    let count = body.get(..2).ok_or_else(|| protocol("truncated data row"))?;
    let count = i16::from_be_bytes(count.try_into().expect("two bytes"));
    let mut offset = 2;
    let mut row = Vec::with_capacity(count.max(0) as usize);
    for _ in 0..count {
        let length = read_i32(body, offset)?;
        offset += 4;
        if length < 0 {
            row.push(None);
            continue;
        }
        let value = body
            .get(offset..offset + length as usize)
            .ok_or_else(|| protocol("truncated column"))?;
        row.push(Some(value.to_vec()));
        offset += length as usize;
    }
    Ok(row)
}

fn parse_affected(body: &[u8]) -> Result<u64, PostgresError> {
    let tag = std::str::from_utf8(body).map_err(|_| protocol("command tag is not utf-8"))?;
    let tag = tag.trim_end_matches('\0');
    match tag.rsplit(' ').next().map(str::parse::<u64>) {
        Some(Ok(rows)) => Ok(rows),
        _ => Ok(0),
    }
}

fn server_error(body: &[u8]) -> PostgresError {
    let mut severity = String::new();
    let mut code = String::new();
    let mut text = String::new();
    for field in body.split(|byte| *byte == 0).filter(|field| !field.is_empty()) {
        let value = String::from_utf8_lossy(&field[1..]).into_owned();
        match field[0] {
            b'S' => severity = value,
            b'C' => code = value,
            b'M' => text = value,
            _ => {}
        }
    }
    PostgresError::Server {
        severity,
        code,
        message: text,
    }
}

fn authentication(what: &str) -> PostgresError {
    PostgresError::Authentication { what: what.to_string() }
}

fn scram_error(error: ScramError) -> PostgresError {
    match error {
        ScramError::Iterations {
            iterations,
            iterations_max,
        } => PostgresError::Protocol {
            what: format!("scram iterations {iterations} over scram_iterations_max {iterations_max}"),
        },
        other => PostgresError::Authentication {
            what: format!("scram: {other:?}"),
        },
    }
}
