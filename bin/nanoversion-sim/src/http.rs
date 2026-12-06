use crate::prng::Prng;
use crate::sim::{Checked, Invariant, Violation};
use nanoversion_http::{Clock, Conn, Handler, HttpCanary, Limits, Request, Response, ServerConfig, Timed, Transport, serve_connection};
use std::collections::VecDeque;
use std::io::{self, ErrorKind, Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub const HTTP_CONNECTIONS_MAX: u64 = 40;
pub const HTTP_STEPS_PER_CONNECTION: u64 = 10;
pub const HTTP_HEAD_BYTES_MAX: u64 = 512;
pub const HTTP_HEADERS_MAX: u64 = 8;
pub const HTTP_BODY_BYTES_MAX: u64 = 2048;
pub const HTTP_VALID_REQUESTS_MAX: u64 = 5;
pub const HTTP_PIECE_DELAY_MS_MAX: u64 = 20;
pub const HTTP_REPLY_DELAY_MS_MAX: u64 = 40;
const STALL_MS: u64 = u64::MAX;

#[derive(Default)]
struct SimClock {
    now_ms: AtomicU64,
}

impl Clock for SimClock {
    fn now_ms(&self) -> u64 {
        self.now_ms.load(Ordering::Relaxed)
    }
}

impl SimClock {
    fn advance(&self, delta_ms: u64) {
        self.now_ms.fetch_add(delta_ms, Ordering::Relaxed);
    }
}

struct Script {
    pieces: VecDeque<(u64, Vec<u8>)>,
    clock: Arc<SimClock>,
    wait_ms: u64,
    consumed: Arc<AtomicU64>,
    out: Arc<Mutex<Vec<u8>>>,
}

impl Read for Script {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            let Some(front) = self.pieces.front_mut() else { return Ok(0) };
            if front.0 > self.wait_ms {
                self.clock.advance(self.wait_ms);
                if front.0 != STALL_MS {
                    front.0 -= self.wait_ms;
                }
                return Err(io::Error::new(ErrorKind::WouldBlock, "sim read timeout"));
            }
            self.clock.advance(front.0);
            front.0 = 0;
            if front.1.is_empty() {
                self.pieces.pop_front();
                continue;
            }
            let count = buf.len().min(front.1.len());
            buf[..count].copy_from_slice(&front.1[..count]);
            front.1.drain(..count);
            if front.1.is_empty() {
                self.pieces.pop_front();
            }
            self.consumed.fetch_add(count as u64, Ordering::Relaxed);
            return Ok(count);
        }
    }
}

impl Write for Script {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.out.lock().expect("sim out").extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Transport for Script {
    fn wait_read_ms(&mut self, wait_ms: u64) -> io::Result<()> {
        assert!(wait_ms > 0);
        self.wait_ms = wait_ms;
        Ok(())
    }
    fn wait_write_ms(&mut self, _wait_ms: u64) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Default)]
struct Recorder {
    seen: Mutex<Vec<String>>,
}

fn summary(method: &str, target: &str, body: &[u8]) -> String {
    let sum = body
        .iter()
        .fold(0u64, |sum, byte| sum.wrapping_mul(31).wrapping_add(u64::from(*byte)));
    format!("{method} {target} {} {sum}", body.len())
}

impl Handler for Recorder {
    fn admit(&self, request: &Request) -> Option<Response> {
        request.target.starts_with("/deny").then(|| Response::text(401, "denied"))
    }
    fn handle(&self, request: Request) -> Response {
        let line = summary(&request.method, &request.target, &request.body);
        self.seen.lock().expect("sim seen").push(line.clone());
        Response::text(200, &line)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Terminal {
    End,
    OversizeHead,
    TooManyHeaders,
    BodyTooLarge,
    ChunkedTooLarge,
    Malformed,
    SlowHead,
    SlowBody,
    Stall,
    Truncated,
    Deny,
}

const TERMINALS: [Terminal; 11] = [
    Terminal::End,
    Terminal::OversizeHead,
    Terminal::TooManyHeaders,
    Terminal::BodyTooLarge,
    Terminal::ChunkedTooLarge,
    Terminal::Malformed,
    Terminal::SlowHead,
    Terminal::SlowBody,
    Terminal::Stall,
    Terminal::Truncated,
    Terminal::Deny,
];

impl Terminal {
    fn status(self) -> Option<u16> {
        match self {
            Terminal::End | Terminal::Stall | Terminal::Truncated => None,
            Terminal::OversizeHead | Terminal::TooManyHeaders | Terminal::BodyTooLarge | Terminal::ChunkedTooLarge => Some(413),
            Terminal::Malformed => Some(400),
            Terminal::SlowHead | Terminal::SlowBody => Some(408),
            Terminal::Deny => Some(401),
        }
    }
}

fn config(rng: &mut Prng, canary: HttpCanary) -> ServerConfig {
    ServerConfig {
        limits: Limits {
            head_bytes_max: HTTP_HEAD_BYTES_MAX,
            headers_max: HTTP_HEADERS_MAX,
            body_bytes_max: HTTP_BODY_BYTES_MAX,
            canary,
        },
        workers_count: 1,
        threads_per_connection: false,
        connections_max: 1,
        accept_queue_max: 1,
        input_ahead_bytes_max: if rng.chance(300) {
            0
        } else {
            rng.between(1, 2 * HTTP_HEAD_BYTES_MAX)
        },
        connections_pending_max: 1,
        requests_per_connection_max: rng.between(2, 6),
        read_timeout_ms: 500,
        write_timeout_ms: 500,
        idle_timeout_ms: 1000,
        head_deadline_ms: 2000,
        body_grace_ms: 1000,
        body_bytes_per_s_min: 1000,
        response_grace_ms: 1000,
        response_bytes_per_s_min: 1000,
    }
}

fn split(rng: &mut Prng, bytes: Vec<u8>, pieces: &mut VecDeque<(u64, Vec<u8>)>) {
    let count = rng.between(1, 4) as usize;
    let mut rest = bytes;
    for index in 0..count {
        let take = if index + 1 == count {
            rest.len()
        } else {
            rng.index(rest.len() + 1)
        };
        let tail = rest.split_off(take);
        pieces.push_back((rng.below(HTTP_PIECE_DELAY_MS_MAX + 1), rest));
        rest = tail;
    }
}

fn trickle(bytes: &[u8], step_bytes: usize, delay_ms: u64, pieces: &mut VecDeque<(u64, Vec<u8>)>) {
    for chunk in bytes.chunks(step_bytes) {
        pieces.push_back((delay_ms, chunk.to_vec()));
    }
}

fn body(rng: &mut Prng, length: u64) -> Vec<u8> {
    (0..length).map(|_| b'a' + rng.below(26) as u8).collect()
}

fn chunked(rng: &mut Prng, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut rest = body;
    while !rest.is_empty() {
        let take = rng.between(1, rest.len() as u64) as usize;
        out.extend_from_slice(format!("{take:x}\r\n").as_bytes());
        out.extend_from_slice(&rest[..take]);
        out.extend_from_slice(b"\r\n");
        rest = &rest[take..];
    }
    out.extend_from_slice(b"0\r\n\r\n");
    out
}

struct Parsed {
    status: u16,
    body: Vec<u8>,
}

fn parse_responses(mut bytes: &[u8]) -> Result<Vec<Parsed>, String> {
    let mut responses = Vec::new();
    while !bytes.is_empty() {
        let end = bytes
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .ok_or("response head never ends")?;
        let head = std::str::from_utf8(&bytes[..end]).map_err(|_| "response head is not utf-8")?;
        let mut lines = head.split("\r\n");
        let start = lines.next().unwrap_or("");
        let status = start
            .strip_prefix("HTTP/1.1 ")
            .and_then(|rest| rest.get(..3))
            .and_then(|code| code.parse::<u16>().ok())
            .ok_or_else(|| format!("status line {start:?}"))?;
        let length = lines
            .filter_map(|line| line.split_once(": "))
            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
            .map_or(Ok(0), |(_, value)| value.parse::<usize>())
            .map_err(|_| "content-length")?;
        let body_end = end + 4 + length;
        if bytes.len() < body_end {
            return Err("response body cut short".to_string());
        }
        if status != 100 {
            responses.push(Parsed {
                status,
                body: bytes[end + 4..body_end].to_vec(),
            });
        }
        bytes = &bytes[body_end..];
    }
    Ok(responses)
}

pub fn run(seed: u64, steps: u64, canary: HttpCanary) -> Checked<u64> {
    let mut rng = Prng::new(seed ^ 0x4854_5450);
    let mut digest = 0u64;
    for connection in 0..(steps / HTTP_STEPS_PER_CONNECTION).clamp(1, HTTP_CONNECTIONS_MAX) {
        digest = digest.rotate_left(9) ^ one(&mut rng, canary, connection)?;
    }
    Ok(digest)
}

fn one(rng: &mut Prng, canary: HttpCanary, connection: u64) -> Checked<u64> {
    let config = config(rng, canary);
    let mut pieces = VecDeque::new();
    let mut expected: Vec<(u16, Option<String>)> = Vec::new();
    let mut handled: Vec<String> = Vec::new();
    let mut open = true;
    for index in 0..rng.below(HTTP_VALID_REQUESTS_MAX + 1) {
        let target = format!("/v1/thing/{connection}/{index}");
        let close = rng.chance(100);
        let connection_header = if close { "connection: close\r\n" } else { "" };
        let (method, payload, bytes) = if rng.chance(400) {
            let head = format!("GET {target} HTTP/1.1\r\nhost: sim\r\n{connection_header}\r\n");
            ("GET", Vec::new(), head.into_bytes())
        } else {
            let length = rng.below(HTTP_BODY_BYTES_MAX + 1);
            let payload = body(rng, length);
            let expect = if rng.chance(200) { "expect: 100-continue\r\n" } else { "" };
            let mut bytes = if rng.chance(500) {
                format!(
                    "POST {target} HTTP/1.1\r\nhost: sim\r\ncontent-length: {}\r\n{expect}{connection_header}\r\n",
                    payload.len()
                )
                .into_bytes()
            } else {
                format!("POST {target} HTTP/1.1\r\nhost: sim\r\ntransfer-encoding: chunked\r\n{expect}{connection_header}\r\n").into_bytes()
            };
            if bytes.windows(7).any(|window| window == b"chunked") {
                bytes.extend_from_slice(&chunked(rng, &payload));
            } else {
                bytes.extend_from_slice(&payload);
            }
            ("POST", payload, bytes)
        };
        split(rng, bytes, &mut pieces);
        if (expected.len() as u64) < config.requests_per_connection_max && open {
            let line = summary(method, &target, &payload);
            expected.push((200, Some(line.clone())));
            handled.push(line);
            if close || expected.len() as u64 == config.requests_per_connection_max {
                open = false;
            }
        }
    }
    let terminal = TERMINALS[rng.index(TERMINALS.len())];
    match terminal {
        Terminal::End => {}
        Terminal::OversizeHead => {
            let filler = "x".repeat(HTTP_HEAD_BYTES_MAX as usize);
            split(
                rng,
                format!("GET /big HTTP/1.1\r\nx-filler: {filler}\r\n\r\n").into_bytes(),
                &mut pieces,
            );
        }
        Terminal::TooManyHeaders => {
            let headers: String = (0..=HTTP_HEADERS_MAX).map(|index| format!("x-h{index}: v\r\n")).collect();
            split(rng, format!("GET /many HTTP/1.1\r\n{headers}\r\n").into_bytes(), &mut pieces);
        }
        Terminal::BodyTooLarge => {
            let length = HTTP_BODY_BYTES_MAX + 1 + rng.below(1 << 40);
            split(
                rng,
                format!("POST /huge HTTP/1.1\r\ncontent-length: {length}\r\n\r\n").into_bytes(),
                &mut pieces,
            );
        }
        Terminal::ChunkedTooLarge => {
            let length = HTTP_BODY_BYTES_MAX + 1 + rng.below(64);
            let payload = body(rng, length);
            let mut bytes = b"POST /chunks HTTP/1.1\r\ntransfer-encoding: chunked\r\n\r\n".to_vec();
            bytes.extend_from_slice(&chunked(rng, &payload));
            split(rng, bytes, &mut pieces);
        }
        Terminal::Malformed => {
            let malformed = [
                "GARBAGE\r\n\r\n",
                "get / HTTP/1.1\r\n\r\n",
                "GET / HTTP/1.0\r\n\r\n",
                "GET noslash HTTP/1.1\r\n\r\n",
                "GET / HTTP/1.1\r\nno colon here\r\n\r\n",
                "POST / HTTP/1.1\r\ncontent-length: -1\r\n\r\n",
                "POST / HTTP/1.1\r\ntransfer-encoding: gzip\r\n\r\n",
                "POST / HTTP/1.1\r\ntransfer-encoding: chunked\r\n\r\nzz\r\n",
            ];
            let pick = rng.index(malformed.len());
            split(rng, malformed[pick].as_bytes().to_vec(), &mut pieces);
        }
        Terminal::SlowHead => {
            let head = b"GET /slow/head/request/target/path HTTP/1.1\r\nhost: sim\r\n\r\n";
            trickle(head, 1, 100, &mut pieces);
        }
        Terminal::SlowBody => {
            pieces.push_back((0, b"POST /slow HTTP/1.1\r\ncontent-length: 1000\r\n\r\n".to_vec()));
            trickle(&body(rng, 1000), 10, 400, &mut pieces);
        }
        Terminal::Stall => pieces.push_back((STALL_MS, Vec::new())),
        Terminal::Truncated => {
            let payload = body(rng, 50);
            let mut bytes = b"POST /cut HTTP/1.1\r\ncontent-length: 100\r\n\r\n".to_vec();
            bytes.extend_from_slice(&payload);
            split(rng, bytes, &mut pieces);
        }
        Terminal::Deny => {
            let payload = body(rng, HTTP_BODY_BYTES_MAX);
            let head = format!("POST /deny HTTP/1.1\r\ncontent-length: {}\r\n\r\n", payload.len()).into_bytes();
            pieces.push_back((0, head));
            pieces.push_back((0, payload));
        }
    }
    if open && let Some(status) = terminal.status() {
        expected.push((status, None));
    }
    let total = pieces.iter().map(|(_, bytes)| bytes.len() as u64).sum::<u64>();
    let clock = Arc::new(SimClock::default());
    let consumed = Arc::new(AtomicU64::new(0));
    let out = Arc::new(Mutex::new(Vec::new()));
    let script = Script {
        pieces: pieces.clone(),
        clock: Arc::clone(&clock),
        wait_ms: config.read_timeout_ms,
        consumed: Arc::clone(&consumed),
        out: Arc::clone(&out),
    };
    let recorder = Recorder::default();
    let session = Timed::new(script, clock.clone(), config.read_timeout_ms, config.write_timeout_ms, canary);
    serve_connection(session, &recorder, &config);
    let out = out.lock().expect("sim out").clone();
    let seen = recorder.seen.lock().expect("sim seen").clone();
    let outcome = Outcome {
        out,
        seen,
        consumed: consumed.load(Ordering::Relaxed),
        held_ms: clock.now_ms(),
        pipelined: false,
    };
    let check = Expected {
        connection,
        terminal,
        expected: &expected,
        handled: &handled,
        open,
        total,
        config: &config,
    };
    let reply_delay_ms = if rng.chance(500) {
        0
    } else {
        rng.between(1, HTTP_REPLY_DELAY_MS_MAX)
    };
    let events = check.verify("event loop", &drive_conn(pieces, &config, reply_delay_ms))?;
    let threads = check.verify("thread per connection", &outcome)?;
    Ok(threads.rotate_left(17) ^ events)
}

struct Outcome {
    out: Vec<u8>,
    seen: Vec<String>,
    consumed: u64,
    held_ms: u64,
    pipelined: bool,
}

fn drive_conn(mut pieces: VecDeque<(u64, Vec<u8>)>, config: &ServerConfig, reply_delay_ms: u64) -> Outcome {
    let recorder = Recorder::default();
    let mut now_ms: u64 = 0;
    let mut conn = Conn::new(*config, now_ms);
    let mut out = Vec::new();
    let mut consumed: u64 = 0;
    let mut reply: Option<(u64, Response)> = None;
    let mut ended = false;
    loop {
        while reply.is_none()
            && let Some(request) = conn.next_request(&recorder, now_ms)
        {
            let response = recorder.handle(request);
            match reply_delay_ms {
                0 => conn.respond(response, now_ms),
                delay_ms => reply = Some((now_ms + delay_ms, response)),
            }
        }
        let pending = conn.output().len();
        out.extend_from_slice(conn.output());
        conn.wrote(pending, now_ms);
        if conn.finished() {
            break;
        }
        let reply_ms = reply.as_ref().map_or(u64::MAX, |(due_ms, _)| *due_ms);
        let deadline_ms = conn.deadline_ms().unwrap_or(u64::MAX);
        let arrive_ms = match pieces.front() {
            Some((delay_ms, _)) if conn.wants_input() => now_ms.saturating_add(*delay_ms),
            _ => u64::MAX,
        };
        if reply_ms <= deadline_ms.min(arrive_ms) && reply_ms != u64::MAX {
            now_ms = reply_ms;
            let (_, response) = reply.take().expect("reply due");
            conn.respond(response, now_ms);
            continue;
        }
        if pieces.is_empty() && conn.wants_input() && !ended {
            ended = true;
            conn.end_of_input(now_ms);
            continue;
        }
        assert!(
            deadline_ms != u64::MAX || arrive_ms != u64::MAX,
            "a sim connection always waits on something"
        );
        if deadline_ms <= arrive_ms {
            now_ms = now_ms.max(deadline_ms);
            conn.tick(now_ms);
            continue;
        }
        now_ms = arrive_ms;
        let (_, bytes) = pieces.pop_front().expect("front piece");
        consumed += bytes.len() as u64;
        conn.receive(&bytes, now_ms);
    }
    let seen = recorder.seen.lock().expect("sim seen").clone();
    Outcome {
        out,
        seen,
        consumed,
        held_ms: now_ms,
        pipelined: reply_delay_ms > 0 && config.input_ahead_bytes_max > 0,
    }
}

struct Expected<'a> {
    connection: u64,
    terminal: Terminal,
    expected: &'a [(u16, Option<String>)],
    handled: &'a [String],
    open: bool,
    total: u64,
    config: &'a ServerConfig,
}

impl Expected<'_> {
    fn verify(&self, server: &str, outcome: &Outcome) -> Checked<u64> {
        let (connection, terminal, expected, handled, open, total, config) = (
            self.connection,
            self.terminal,
            self.expected,
            self.handled,
            self.open,
            self.total,
            self.config,
        );
        let out = &outcome.out;
        let fail = |detail: String| Violation {
            invariant: Invariant::Http,
            step: connection,
            detail: format!("{server}: connection {connection} ending {terminal:?}: {detail}"),
            trace: String::new(),
        };
        let responses = parse_responses(out).map_err(|error| fail(format!("unparseable responses: {error}")))?;
        let statuses: Vec<u16> = responses.iter().map(|response| response.status).collect();
        let wanted: Vec<u16> = expected.iter().map(|(status, _)| *status).collect();
        if statuses != wanted {
            return Err(fail(format!("statuses {statuses:?}, wanted {wanted:?}")));
        }
        for (response, (_, line)) in responses.iter().zip(expected) {
            if let Some(line) = line
                && response.body != line.as_bytes()
            {
                return Err(fail(format!("response {:?} for {line}", String::from_utf8_lossy(&response.body))));
            }
        }
        if outcome.seen != handled {
            return Err(fail(format!(
                "handler saw {} requests, wanted {}",
                outcome.seen.len(),
                handled.len()
            )));
        }
        if open && terminal == Terminal::Deny && !outcome.pipelined && outcome.consumed > total - HTTP_BODY_BYTES_MAX {
            return Err(fail(format!(
                "a refused request's body was read: {} of {total} bytes",
                outcome.consumed
            )));
        }
        let allowed_ms = total * (HTTP_PIECE_DELAY_MS_MAX + 400) + config.idle_timeout_ms + config.head_deadline_ms + config.body_grace_ms;
        if outcome.held_ms > allowed_ms {
            return Err(fail(format!("held the connection {} ms, bound {allowed_ms}", outcome.held_ms)));
        }
        Ok(out
            .iter()
            .fold(outcome.held_ms, |sum, byte| sum.wrapping_mul(131).wrapping_add(u64::from(*byte))))
    }
}
