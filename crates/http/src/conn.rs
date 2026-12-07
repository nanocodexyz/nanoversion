use crate::server::{Handler, ServerConfig, encode_response, error_response};
use crate::wire::{Framing, HeadParser, HttpCanary, HttpError, Request, Response, append_message, body_full, framing, line_text};
use std::sync::Arc;

pub const OUTPUT_AHEAD_BYTES_MAX: usize = 1024 * 1024;
const COMPACT_BYTES_MIN: usize = 4096;
const FAST_HEAD_BYTES_MAX: usize = 4096;
const FAST_REQUESTS_RESERVE_MAX: usize = 64;
const SPARE_OUTPUT_BYTES_MAX: usize = 256 * 1024;
const HASH_SEEDS: [u64; 4] = [
    0x243f_6a88_85a3_08d3,
    0x1319_8a2e_0370_7344,
    0xa409_3822_299f_31d0,
    0x082e_fa98_ec4e_6c89,
];
const HASH_MIX: u64 = 0x9e37_79b9_7f4a_7c15;
const HASH_FOLD: u64 = 0xff51_afd7_ed55_8ccd;

enum Chunked {
    Size { bytes_left: u64 },
    Data { remaining: u64 },
    Crlf,
    Trailer { bytes_left: u64 },
}

struct HeadState {
    start_ms: u64,
    parser: HeadParser,
    bytes_left: u64,
}

struct BodyState {
    request: Request,
    framing: Framing,
    chunked: Chunked,
    start_ms: u64,
    bytes: u64,
}

enum Phase {
    Idle { since_ms: u64 },
    Head(Box<HeadState>),
    Body(Box<BodyState>),
    Handling,
    Closing,
}

enum Parsed {
    Wait,
    Again,
    Ready(Request),
    Failed(HttpError),
}

pub struct Conn {
    config: Arc<ServerConfig>,
    input: Vec<u8>,
    consumed: usize,
    output: Vec<u8>,
    written: usize,
    phase: Phase,
    served: u64,
    close_after_response: bool,
    input_ended: bool,
    aborted: bool,
    last_read_ms: u64,
    write_start_ms: u64,
    write_bytes: u64,
    last_write_ms: u64,
}

impl Conn {
    pub fn new(config: ServerConfig, now_ms: u64) -> Conn {
        config.check();
        Conn::with_config(Arc::new(config), now_ms)
    }

    pub(crate) fn with_config(config: Arc<ServerConfig>, now_ms: u64) -> Conn {
        Conn {
            config,
            input: Vec::new(),
            consumed: 0,
            output: Vec::new(),
            written: 0,
            phase: Phase::Idle { since_ms: now_ms },
            served: 0,
            close_after_response: false,
            input_ended: false,
            aborted: false,
            last_read_ms: now_ms,
            write_start_ms: now_ms,
            write_bytes: 0,
            last_write_ms: now_ms,
        }
    }

    pub fn buffer_capacity_bytes(&self) -> usize {
        self.input.capacity() + self.output.capacity()
    }

    fn unparsed(&self) -> usize {
        self.input.len() - self.consumed
    }

    fn release_input_if_empty(&mut self) {
        if self.consumed == self.input.len() && self.input.capacity() > 0 {
            self.input = Vec::new();
            self.consumed = 0;
        }
    }

    fn drop_input(&mut self) {
        if self.input.capacity() > 0 {
            self.input = Vec::new();
        }
        self.consumed = 0;
    }

    pub fn wants_input(&self) -> bool {
        if self.aborted || self.input_ended {
            return false;
        }
        match self.phase {
            Phase::Closing => false,
            Phase::Head(_) | Phase::Body(_) => true,
            Phase::Idle { .. } => self.unparsed() == 0 || (self.unparsed() as u64) < self.config.input_ahead_bytes_max,
            Phase::Handling => (self.unparsed() as u64) < self.config.input_ahead_bytes_max,
        }
    }

    pub fn receive(&mut self, bytes: &[u8], now_ms: u64) {
        assert!(!self.input_ended, "bytes after the end of input");
        if self.aborted || matches!(self.phase, Phase::Closing) {
            return;
        }
        if self.consumed == self.input.len() {
            self.input.clear();
            self.consumed = 0;
        } else if self.consumed >= COMPACT_BYTES_MIN && self.consumed * 2 >= self.input.len() {
            self.input.drain(..self.consumed);
            self.consumed = 0;
        }
        self.input.extend_from_slice(bytes);
        self.last_read_ms = now_ms;
    }

    pub fn end_of_input(&mut self, now_ms: u64) {
        self.input_ended = true;
        self.last_read_ms = now_ms;
    }

    pub fn abort(&mut self) {
        self.aborted = true;
        self.drop_input();
        if self.output.capacity() > 0 {
            self.output = Vec::new();
        }
        self.written = 0;
    }

    pub fn output(&self) -> &[u8] {
        &self.output[self.written..]
    }

    pub fn wrote(&mut self, count: usize, now_ms: u64) {
        let mut spare = Vec::new();
        self.wrote_into(count, now_ms, &mut spare);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn lend_output(&mut self, spare: &mut Vec<u8>) {
        if self.output.capacity() == 0 && spare.capacity() > 0 {
            std::mem::swap(&mut self.output, spare);
        }
    }

    pub(crate) fn wrote_into(&mut self, count: usize, now_ms: u64, spare: &mut Vec<u8>) {
        assert!(count <= self.output.len() - self.written);
        self.written += count;
        self.write_bytes = self.write_bytes.saturating_add(count as u64);
        self.last_write_ms = now_ms;
        if self.written == self.output.len() {
            if self.output.capacity() > spare.capacity() && self.output.capacity() <= SPARE_OUTPUT_BYTES_MAX {
                self.output.clear();
                std::mem::swap(&mut self.output, spare);
            }
            if self.output.capacity() > 0 {
                self.output = Vec::new();
            }
            self.written = 0;
            if let Phase::Idle { since_ms } = &mut self.phase {
                *since_ms = now_ms;
            }
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn receive_fast<H: Handler + ?Sized>(&mut self, handler: &H, bytes: &[u8], now_ms: u64) {
        if self.aborted || self.input_ended || self.unparsed() != 0 || !matches!(self.phase, Phase::Idle { .. }) {
            self.receive(bytes, now_ms);
            return;
        }
        let mut offset = 0;
        while offset < bytes.len() && self.output.len() - self.written < OUTPUT_AHEAD_BYTES_MAX {
            match self.fast_get(handler, &bytes[offset..], now_ms) {
                Some(head_len) => offset += head_len,
                None => break,
            }
        }
        self.last_read_ms = now_ms;
        if offset < bytes.len() {
            self.receive(&bytes[offset..], now_ms);
        }
    }

    pub fn finished(&self) -> bool {
        self.aborted || (matches!(self.phase, Phase::Closing) && self.output().is_empty())
    }

    pub fn handling(&self) -> bool {
        matches!(self.phase, Phase::Handling)
    }

    pub fn next_request<H: Handler + ?Sized>(&mut self, handler: &H, now_ms: u64) -> Option<Request> {
        loop {
            if self.aborted {
                return None;
            }
            let parsed = match &self.phase {
                Phase::Handling | Phase::Closing => return None,
                Phase::Idle { .. } => {
                    if self.output.len() - self.written >= OUTPUT_AHEAD_BYTES_MAX {
                        return None;
                    }
                    if self.unparsed() == 0 {
                        self.release_input_if_empty();
                        if self.input_ended {
                            self.phase = Phase::Closing;
                        }
                        return None;
                    }
                    let input = std::mem::take(&mut self.input);
                    let fast = self.fast_get(handler, &input[self.consumed..], now_ms);
                    self.input = input;
                    if let Some(head_len) = fast {
                        self.consumed += head_len;
                    } else {
                        self.phase = Phase::Head(Box::new(HeadState {
                            start_ms: now_ms,
                            parser: HeadParser::default(),
                            bytes_left: self.config.limits.head_bytes_max,
                        }));
                    }
                    Parsed::Again
                }
                Phase::Head(_) => self.parse_head(handler, now_ms),
                Phase::Body(_) => self.parse_body(),
            };
            match parsed {
                Parsed::Again => {}
                Parsed::Wait => {
                    if self.input_ended {
                        self.phase = Phase::Closing;
                        self.drop_input();
                    }
                    return None;
                }
                Parsed::Failed(error) => {
                    self.fail(&error, now_ms);
                    return None;
                }
                Parsed::Ready(request) => {
                    self.served += 1;
                    let last = self.served == self.config.requests_per_connection_max;
                    self.close_after_response = last
                        || request
                            .header("connection")
                            .is_some_and(|value| value.eq_ignore_ascii_case("close"));
                    self.phase = Phase::Handling;
                    self.release_input_if_empty();
                    return Some(request);
                }
            }
        }
    }

    fn fast_get<H: Handler + ?Sized>(&mut self, handler: &H, available: &[u8], now_ms: u64) -> Option<usize> {
        if self.config.limits.canary != HttpCanary::None || self.served + 1 >= self.config.requests_per_connection_max {
            return None;
        }
        self.start_output(now_ms);
        if !available.starts_with(b"GET /") {
            return None;
        }
        let window = &available[..available.len().min(FAST_HEAD_BYTES_MAX)];
        let head_len = find_head_end(window)?;
        let head = &window[..head_len];
        let hash = head_hash(head);
        let blank = head_len - 4;
        let before = self.output.len();
        if handler.fast_memo(head, hash, &mut self.output) {
            return Some(self.fast_served(before, head_len, available.len()));
        }
        let line_end = head.iter().position(|byte| *byte == b'\r')?;
        let target = window[4..line_end].strip_suffix(b" HTTP/1.1")?;
        if target.is_empty() || target.contains(&b' ') {
            return None;
        }
        let headers = &window[line_end + 2..blank + 2];
        let mut rest = headers;
        let mut headers_count = 0u64;
        while !rest.is_empty() {
            let newline = rest.iter().position(|byte| *byte == b'\n')?;
            if newline == 0 || rest[newline - 1] != b'\r' {
                return None;
            }
            let colon = rest[..newline - 1].iter().position(|byte| *byte == b':')?;
            if colon == 0 || rest[..colon].iter().any(u8::is_ascii_whitespace) {
                return None;
            }
            headers_count += 1;
            if headers_count > self.config.limits.headers_max {
                return None;
            }
            rest = &rest[newline + 1..];
        }
        if !handler.fast_get(head, hash, target, headers, &mut self.output) {
            assert_eq!(self.output.len(), before);
            return None;
        }
        Some(self.fast_served(before, head_len, available.len()))
    }

    fn fast_served(&mut self, before: usize, head_len: usize, available: usize) -> usize {
        let produced = self.output.len() - before;
        self.served += 1;
        let more = ((available - head_len) / head_len).min(FAST_REQUESTS_RESERVE_MAX);
        if more > 0 {
            self.output.reserve(produced * more);
        }
        head_len
    }

    fn parse_head<H: Handler + ?Sized>(&mut self, handler: &H, now_ms: u64) -> Parsed {
        let limits = self.config.limits;
        let head = {
            let Phase::Head(state) = &mut self.phase else {
                unreachable!("parse_head outside a head");
            };
            loop {
                let available = &self.input[self.consumed..];
                let window = available.len().min(state.bytes_left as usize);
                let Some(end) = available[..window].iter().position(|byte| *byte == b'\n') else {
                    if available.len() as u64 >= state.bytes_left {
                        return Parsed::Failed(HttpError::Full {
                            bound: "head_bytes_max",
                            value: limits.head_bytes_max,
                        });
                    }
                    return Parsed::Wait;
                };
                state.bytes_left -= end as u64 + 1;
                let result = state.parser.line(&available[..=end], &limits);
                self.consumed += end + 1;
                match result {
                    Err(error) => return Parsed::Failed(error),
                    Ok(None) => {}
                    Ok(Some(head)) => break head,
                }
            }
        };
        let mut parts = head.start.split(' ');
        let (Some(method), Some(target), Some(version), None) = (parts.next(), parts.next(), parts.next(), parts.next()) else {
            return Parsed::Failed(HttpError::Malformed { what: "request line" });
        };
        if version != "HTTP/1.1" || !target.starts_with('/') || method.is_empty() || !method.bytes().all(|byte| byte.is_ascii_uppercase()) {
            return Parsed::Failed(HttpError::Malformed { what: "request line" });
        }
        let body_framing = match framing(&head.headers, false) {
            Ok(body_framing) => body_framing,
            Err(error) => return Parsed::Failed(error),
        };
        let request = Request {
            method: method.to_string(),
            target: target.to_string(),
            headers: head.headers,
            body: Vec::new(),
        };
        if let Some(response) = handler.admit(&request) {
            self.push_response(response, true, now_ms);
            self.phase = Phase::Closing;
            self.drop_input();
            return Parsed::Wait;
        }
        if request
            .header("expect")
            .is_some_and(|value| value.eq_ignore_ascii_case("100-continue"))
        {
            self.start_output(now_ms);
            append_message(&mut self.output, "HTTP/1.1 100 Continue", &[], None, &[], false);
        }
        let chunked = match body_framing {
            Framing::Empty => return Parsed::Ready(request),
            Framing::Length(length) if length > limits.body_bytes_max => return Parsed::Failed(body_full(&limits)),
            Framing::Length(length) => Chunked::Data { remaining: length },
            Framing::Chunked => Chunked::Size {
                bytes_left: limits.head_bytes_max,
            },
            Framing::UntilClose => unreachable!("requests never frame until close"),
        };
        self.phase = Phase::Body(Box::new(BodyState {
            request,
            framing: body_framing,
            chunked,
            start_ms: now_ms,
            bytes: 0,
        }));
        Parsed::Again
    }

    fn parse_body(&mut self) -> Parsed {
        let limits = self.config.limits;
        let Phase::Body(state) = &mut self.phase else {
            unreachable!("parse_body outside a body");
        };
        loop {
            let available = &self.input[self.consumed..];
            match &mut state.chunked {
                Chunked::Data { remaining } => {
                    let take = (*remaining).min(available.len() as u64) as usize;
                    state.request.body.extend_from_slice(&available[..take]);
                    self.consumed += take;
                    state.bytes += take as u64;
                    *remaining -= take as u64;
                    if *remaining > 0 {
                        return Parsed::Wait;
                    }
                    if state.framing != Framing::Chunked {
                        return Parsed::Ready(std::mem::replace(&mut state.request, empty_request()));
                    }
                    state.chunked = Chunked::Crlf;
                }
                Chunked::Crlf => {
                    if available.len() < 2 {
                        return Parsed::Wait;
                    }
                    if &available[..2] != b"\r\n" {
                        return Parsed::Failed(HttpError::Malformed { what: "chunk terminator" });
                    }
                    self.consumed += 2;
                    state.bytes += 2;
                    state.chunked = Chunked::Size {
                        bytes_left: limits.head_bytes_max,
                    };
                }
                Chunked::Size { bytes_left } | Chunked::Trailer { bytes_left } => {
                    let window = available.len().min(*bytes_left as usize);
                    let Some(end) = available[..window].iter().position(|byte| *byte == b'\n') else {
                        if available.len() as u64 >= *bytes_left {
                            return Parsed::Failed(HttpError::Full {
                                bound: "head_bytes_max",
                                value: limits.head_bytes_max,
                            });
                        }
                        return Parsed::Wait;
                    };
                    *bytes_left -= end as u64 + 1;
                    let left = *bytes_left;
                    let text = match line_text(&available[..=end]) {
                        Ok(text) => text.to_string(),
                        Err(error) => return Parsed::Failed(error),
                    };
                    self.consumed += end + 1;
                    state.bytes += end as u64 + 1;
                    if matches!(state.chunked, Chunked::Trailer { .. }) {
                        if text.is_empty() {
                            return Parsed::Ready(std::mem::replace(&mut state.request, empty_request()));
                        }
                        continue;
                    }
                    let size_text = text.split_once(';').map_or(text.as_str(), |(size, _)| size).trim();
                    let Ok(size) = u64::from_str_radix(size_text, 16) else {
                        return Parsed::Failed(HttpError::Malformed { what: "chunk size" });
                    };
                    if size == 0 {
                        state.chunked = Chunked::Trailer { bytes_left: left };
                        continue;
                    }
                    if state.request.body.len() as u64 + size > limits.body_bytes_max && limits.canary != HttpCanary::ChunkedSkipsBodyMax {
                        return Parsed::Failed(body_full(&limits));
                    }
                    state.chunked = Chunked::Data { remaining: size };
                }
            }
        }
    }

    pub fn respond(&mut self, response: Response, now_ms: u64) {
        assert!(self.handling(), "a response without a request");
        let close = self.close_after_response;
        self.push_response(response, close, now_ms);
        if self.config.limits.canary == HttpCanary::PipelineDropsBuffered {
            self.consumed = self.input.len();
        }
        self.phase = match close {
            true => {
                self.drop_input();
                Phase::Closing
            }
            false => {
                self.release_input_if_empty();
                Phase::Idle { since_ms: now_ms }
            }
        };
    }

    fn fail(&mut self, error: &HttpError, now_ms: u64) {
        if let Some(response) = error_response(error) {
            self.push_response(response, true, now_ms);
        }
        self.phase = Phase::Closing;
        self.drop_input();
    }

    fn start_output(&mut self, now_ms: u64) {
        if self.output.len() == self.written {
            self.write_start_ms = now_ms;
            self.write_bytes = 0;
            self.last_write_ms = now_ms;
        }
    }

    fn push_response(&mut self, response: Response, close: bool, now_ms: u64) {
        self.start_output(now_ms);
        encode_response(&mut self.output, response, close);
    }

    fn read_deadline(&self) -> Option<(u64, Option<&'static str>)> {
        if self.input_ended {
            return None;
        }
        let config = &self.config;
        let (gap_ms, pace) = match &self.phase {
            Phase::Idle { since_ms } if self.unparsed() == 0 && self.output().is_empty() => (
                since_ms.saturating_add(config.read_timeout_ms),
                (since_ms.saturating_add(config.idle_timeout_ms), "idle_timeout_ms"),
            ),
            Phase::Head(state) => (
                self.last_read_ms.saturating_add(config.read_timeout_ms),
                (state.start_ms.saturating_add(config.head_deadline_ms), "head_deadline_ms"),
            ),
            Phase::Body(state) => {
                let earned_ms = state
                    .bytes
                    .saturating_mul(1000)
                    .checked_div(config.body_bytes_per_s_min)
                    .unwrap_or(0);
                (
                    self.last_read_ms.saturating_add(config.read_timeout_ms),
                    (
                        state.start_ms.saturating_add(config.body_grace_ms).saturating_add(earned_ms),
                        "body_bytes_per_s_min",
                    ),
                )
            }
            _ => return None,
        };
        match config.limits.canary {
            HttpCanary::DeadlineIgnored => Some((gap_ms, None)),
            _ if pace.0 <= gap_ms => Some((pace.0, Some(pace.1))),
            _ => Some((gap_ms, None)),
        }
    }

    fn write_deadline(&self) -> Option<u64> {
        if self.output().is_empty() {
            return None;
        }
        let config = &self.config;
        let earned_ms = self
            .write_bytes
            .saturating_mul(1000)
            .checked_div(config.response_bytes_per_s_min)
            .unwrap_or(0);
        let pace_ms = self
            .write_start_ms
            .saturating_add(config.response_grace_ms)
            .saturating_add(earned_ms);
        let gap_ms = self.last_write_ms.saturating_add(config.write_timeout_ms);
        Some(match config.limits.canary {
            HttpCanary::DeadlineIgnored => gap_ms,
            _ => pace_ms.min(gap_ms),
        })
    }

    pub fn deadline_ms(&self) -> Option<u64> {
        if self.aborted {
            return None;
        }
        let read = self.read_deadline().map(|(deadline_ms, _)| deadline_ms);
        match (read, self.write_deadline()) {
            (Some(read), Some(write)) => Some(read.min(write)),
            (read, write) => read.or(write),
        }
    }

    pub fn tick(&mut self, now_ms: u64) {
        if self.write_deadline().is_some_and(|deadline_ms| deadline_ms <= now_ms) {
            self.abort();
            return;
        }
        let Some((deadline_ms, bound)) = self.read_deadline() else {
            return;
        };
        if deadline_ms > now_ms {
            return;
        }
        match bound {
            Some(bound) if bound != "idle_timeout_ms" => {
                let error = HttpError::Deadline {
                    bound,
                    value: self.config.bound_value(bound),
                };
                self.fail(&error, now_ms);
            }
            _ => {
                self.phase = Phase::Closing;
                self.drop_input();
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
fn newline_mask(lane: &[u8; 16]) -> u32 {
    use std::arch::x86_64::{__m128i, _mm_cmpeq_epi8, _mm_loadu_si128, _mm_movemask_epi8, _mm_set1_epi8};
    unsafe {
        let bytes = _mm_loadu_si128(lane.as_ptr().cast::<__m128i>());
        _mm_movemask_epi8(_mm_cmpeq_epi8(bytes, _mm_set1_epi8(b'\n' as i8))) as u32
    }
}

#[cfg(not(target_arch = "x86_64"))]
fn newline_mask(lane: &[u8; 16]) -> u32 {
    let mut mask = 0u32;
    for (index, byte) in lane.iter().enumerate() {
        mask |= u32::from(*byte == b'\n') << index;
    }
    mask
}

fn head_end_at(window: &[u8], end: usize) -> bool {
    end >= 3 && &window[end - 3..=end] == b"\r\n\r\n"
}

fn find_head_end(window: &[u8]) -> Option<usize> {
    let (lanes, remainder) = window.as_chunks::<16>();
    for (index, lane) in lanes.iter().enumerate() {
        let mut found = newline_mask(lane);
        while found != 0 {
            let end = index * 16 + found.trailing_zeros() as usize;
            if head_end_at(window, end) {
                return Some(end + 1);
            }
            found &= found - 1;
        }
    }
    let base = window.len() - remainder.len();
    for (offset, byte) in remainder.iter().enumerate() {
        if *byte == b'\n' && head_end_at(window, base + offset) {
            return Some(base + offset + 1);
        }
    }
    None
}

pub fn head_hash(bytes: &[u8]) -> u64 {
    let mut lanes = HASH_SEEDS;
    let (blocks, rest) = bytes.as_chunks::<32>();
    for block in blocks {
        let (words, _) = block.as_chunks::<8>();
        for (lane, word) in lanes.iter_mut().zip(words) {
            *lane = (*lane ^ u64::from_le_bytes(*word)).wrapping_mul(HASH_MIX).rotate_left(31);
        }
    }
    let mut state = lanes[0] ^ lanes[1].rotate_left(17) ^ lanes[2].rotate_left(29) ^ lanes[3].rotate_left(43);
    let (words, tail) = rest.as_chunks::<8>();
    for word in words {
        state = (state ^ u64::from_le_bytes(*word)).wrapping_mul(HASH_MIX).rotate_left(31);
    }
    let mut last = [0u8; 8];
    last[..tail.len()].copy_from_slice(tail);
    state = (state ^ u64::from_le_bytes(last)).wrapping_mul(HASH_MIX);
    state ^= bytes.len() as u64;
    state = (state ^ (state >> 33)).wrapping_mul(HASH_FOLD);
    state ^ (state >> 29)
}

fn empty_request() -> Request {
    Request {
        method: String::new(),
        target: String::new(),
        headers: Vec::new(),
        body: Vec::new(),
    }
}
