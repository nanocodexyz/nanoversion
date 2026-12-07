use crate::conn::Conn;
use crate::poll::{Poller, Readiness, accept_nonblocking, bind_reuseport, listen_backlog};
use crate::server::{Handler, Reply, ServerConfig, refuse};
use crate::timed::{Clock, SystemClock};
use crate::wire::{HttpError, Response, io_error};
use std::cell::RefCell;
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub const READ_CHUNK_BYTES: usize = 64 * 1024;
pub const TIMER_SWEEP_MS: u64 = 50;
pub const EVENTS_PER_WAIT_MAX: usize = 4096;
pub const ACCEPT_BATCH_MAX: usize = 256;
const TIMER_WHEEL_SLOTS: usize = 1024;
const TIMER_NONE: u32 = u32::MAX;
const BUCKET_NONE: u16 = u16::MAX;
const WAKE_TOKEN: u64 = u64::MAX;
const LISTEN_TOKEN: u64 = u64::MAX - 1;
const SIGINT: i32 = 2;
const SIGTERM: i32 = 15;
const SIGNAL_ERROR: usize = usize::MAX;
const ACCEPT_IDLE_MS: u64 = 2;

static STOP: AtomicBool = AtomicBool::new(false);

unsafe extern "C" {
    fn signal(signum: i32, handler: usize) -> usize;
}

extern "C" fn on_stop_signal(_signum: i32) {
    STOP.store(true, Ordering::Release);
}

pub fn stop_on_signals() -> Result<(), HttpError> {
    let handler = on_stop_signal as extern "C" fn(i32) as usize;
    for signum in [SIGINT, SIGTERM] {
        if unsafe { signal(signum, handler) } == SIGNAL_ERROR {
            return Err(io_error("install stop signal handler", std::io::Error::last_os_error()));
        }
    }
    Ok(())
}

#[derive(Default)]
struct Inbox {
    streams: Vec<TcpStream>,
    replies: Vec<(u64, Response)>,
}

struct Shared {
    id: u64,
    inbox: Mutex<Inbox>,
    waker: UnixStream,
    woken: AtomicBool,
}

struct InlineReplies {
    loop_id: u64,
    first: Option<(u64, Response)>,
    extra: Vec<(u64, Response)>,
}

thread_local! {
    static INLINE: RefCell<InlineReplies> = const {
        RefCell::new(InlineReplies {
            loop_id: u64::MAX,
            first: None,
            extra: Vec::new(),
        })
    };
}

impl Shared {
    fn deliver(&self, token: u64, response: Response) {
        let inline = INLINE.with(|inline| {
            let mut inline = inline.borrow_mut();
            if inline.loop_id != self.id {
                return Some(response);
            }
            if inline.first.is_none() {
                inline.first = Some((token, response));
            } else {
                inline.extra.push((token, response));
            }
            None
        });
        let Some(response) = inline else { return };
        self.inbox.lock().expect("event loop inbox").replies.push((token, response));
        self.wake();
    }

    fn adopt(&self, stream: TcpStream) {
        self.inbox.lock().expect("event loop inbox").streams.push(stream);
        self.wake();
    }

    fn wake(&self) {
        if !self.woken.swap(true, Ordering::AcqRel) {
            let _ = (&self.waker).write(&[1]);
        }
    }
}

struct Slot {
    stream: TcpStream,
    conn: Conn,
    deadline_ms: u64,
    timer_prev: u32,
    timer_next: u32,
    timer_bucket: u16,
    readable: bool,
    writable: bool,
    hangup: bool,
}

struct EventLoop<H> {
    shared: Arc<Shared>,
    handler: Arc<H>,
    config: Arc<ServerConfig>,
    clock: Arc<dyn Clock>,
    poller: Poller,
    wake_reader: UnixStream,
    listener: Option<TcpListener>,
    slots: Vec<Option<Slot>>,
    generations: Vec<u32>,
    free: Vec<u32>,
    wheel_heads: [u32; TIMER_WHEEL_SLOTS],
    wheel_tick: u64,
    active: Arc<AtomicU64>,
    buffer: Vec<u8>,
    spare: Vec<u8>,
}

fn token_of(index: u32, generation: u32) -> u64 {
    (u64::from(generation) << 32) | u64::from(index)
}

impl<H: Handler> EventLoop<H> {
    fn run(mut self) {
        INLINE.with(|inline| inline.borrow_mut().loop_id = self.shared.id);
        let mut events: Vec<Readiness> = Vec::with_capacity(EVENTS_PER_WAIT_MAX);
        let start_ms = self.clock.now_ms();
        self.wheel_tick = start_ms / TIMER_SWEEP_MS;
        let mut sweep_ms = (self.wheel_tick + 1) * TIMER_SWEEP_MS;
        loop {
            let now_ms = self.clock.now_ms();
            let wait_ms = sweep_ms.saturating_sub(now_ms);
            if let Err(error) = self.poller.wait(wait_ms, &mut events) {
                panic!("event loop wait: {error}");
            }
            if STOP.load(Ordering::Acquire) {
                return;
            }
            let now_ms = self.clock.now_ms();
            for event in &events {
                if event.token == WAKE_TOKEN {
                    self.woken(now_ms);
                    continue;
                }
                if event.token == LISTEN_TOKEN {
                    self.accept_ready(now_ms);
                    continue;
                }
                let index = (event.token & u64::from(u32::MAX)) as usize;
                let Some(slot) = self.live(event.token) else { continue };
                slot.readable |= event.readable;
                slot.writable |= event.writable;
                slot.hangup |= event.hangup;
                self.drive(index, now_ms);
            }
            if now_ms >= sweep_ms {
                self.sweep(now_ms);
                sweep_ms = (self.wheel_tick + 1) * TIMER_SWEEP_MS;
            }
        }
    }

    fn accept_ready(&mut self, now_ms: u64) {
        let Some(listener_fd) = self.listener.as_ref().map(AsRawFd::as_raw_fd) else {
            return;
        };
        for _ in 0..ACCEPT_BATCH_MAX {
            match accept_nonblocking(listener_fd) {
                Ok(Some(stream)) => {
                    let prev = self.active.fetch_add(1, Ordering::AcqRel);
                    if prev >= self.config.connections_max {
                        self.active.fetch_sub(1, Ordering::AcqRel);
                        refuse(stream, "connections_max", self.config.connections_max);
                        continue;
                    }
                    self.adopt(stream, now_ms);
                }
                Ok(None) => break,
                Err(_) => break,
            }
        }
    }

    fn live(&mut self, token: u64) -> Option<&mut Slot> {
        let index = (token & u64::from(u32::MAX)) as usize;
        let generation = (token >> 32) as u32;
        if self.generations.get(index) != Some(&generation) {
            return None;
        }
        self.slots[index].as_mut()
    }

    fn woken(&mut self, now_ms: u64) {
        self.shared.woken.store(false, Ordering::Release);
        let mut drain = [0u8; 256];
        while let Ok(count) = (&self.wake_reader).read(&mut drain) {
            if count == 0 {
                break;
            }
        }
        let inbox = std::mem::take(&mut *self.shared.inbox.lock().expect("event loop inbox"));
        for stream in inbox.streams {
            self.adopt(stream, now_ms);
        }
        for (token, response) in inbox.replies {
            self.reply(token, response, now_ms);
        }
    }

    fn adopt(&mut self, stream: TcpStream, now_ms: u64) {
        let index = match self.free.pop() {
            Some(index) => index,
            None => {
                assert!(self.slots.len() < u32::MAX as usize);
                self.slots.push(None);
                self.generations.push(0);
                (self.slots.len() - 1) as u32
            }
        };
        let token = token_of(index, self.generations[index as usize]);
        if self.poller.register(stream.as_raw_fd(), token).is_err() {
            self.free.push(index);
            let live = self.active.fetch_sub(1, Ordering::AcqRel) - 1;
            refuse(stream, "poller_registrations_max", live);
            return;
        }
        self.slots[index as usize] = Some(Slot {
            stream,
            conn: Conn::with_config(Arc::clone(&self.config), now_ms),
            deadline_ms: u64::MAX,
            timer_prev: TIMER_NONE,
            timer_next: TIMER_NONE,
            timer_bucket: BUCKET_NONE,
            readable: true,
            writable: true,
            hangup: false,
        });
        self.drive(index as usize, now_ms);
    }

    fn reply(&mut self, token: u64, response: Response, now_ms: u64) {
        let index = (token & u64::from(u32::MAX)) as usize;
        let Some(slot) = self.live(token) else { return };
        if !slot.conn.handling() {
            return;
        }
        slot.conn.respond(response, now_ms);
        self.drive(index, now_ms);
    }

    fn unlink_timer(&mut self, index: usize) {
        let (bucket, prev, next) = {
            let slot = self.slots[index].as_mut().expect("unlinked slot is live");
            let state = (slot.timer_bucket, slot.timer_prev, slot.timer_next);
            if state.0 == BUCKET_NONE {
                return;
            }
            slot.timer_bucket = BUCKET_NONE;
            slot.timer_prev = TIMER_NONE;
            slot.timer_next = TIMER_NONE;
            state
        };
        if prev == TIMER_NONE {
            self.wheel_heads[bucket as usize] = next;
        } else {
            self.slots[prev as usize].as_mut().expect("prev timer slot is live").timer_next = next;
        }
        if next != TIMER_NONE {
            self.slots[next as usize].as_mut().expect("next timer slot is live").timer_prev = prev;
        }
    }

    fn sync_timer(&mut self, index: usize) {
        let (new_deadline, old_bucket) = {
            let slot = self.slots[index].as_ref().expect("timed slot is live");
            (slot.conn.deadline_ms(), slot.timer_bucket)
        };
        let Some(deadline_ms) = new_deadline else {
            self.unlink_timer(index);
            self.slots[index].as_mut().expect("timed slot is live").deadline_ms = u64::MAX;
            return;
        };
        let tick = deadline_ms.div_ceil(TIMER_SWEEP_MS).max(self.wheel_tick + 1);
        let new_bucket = (tick as usize & (TIMER_WHEEL_SLOTS - 1)) as u16;
        if old_bucket == new_bucket {
            self.slots[index].as_mut().expect("timed slot is live").deadline_ms = deadline_ms;
            return;
        }
        self.unlink_timer(index);
        let old_head = self.wheel_heads[new_bucket as usize];
        self.wheel_heads[new_bucket as usize] = index as u32;
        {
            let slot = self.slots[index].as_mut().expect("timed slot is live");
            slot.timer_bucket = new_bucket;
            slot.timer_prev = TIMER_NONE;
            slot.timer_next = old_head;
            slot.deadline_ms = deadline_ms;
        }
        if old_head != TIMER_NONE {
            self.slots[old_head as usize].as_mut().expect("head timer slot is live").timer_prev = index as u32;
        }
    }

    fn close_slot(&mut self, index: usize) {
        self.unlink_timer(index);
        self.slots[index] = None;
        self.generations[index] = self.generations[index].wrapping_add(1);
        self.free.push(index as u32);
        self.active.fetch_sub(1, Ordering::AcqRel);
    }

    fn sweep(&mut self, now_ms: u64) {
        let target_tick = now_ms / TIMER_SWEEP_MS;
        if target_tick <= self.wheel_tick {
            return;
        }
        let steps = (target_tick - self.wheel_tick).min(TIMER_WHEEL_SLOTS as u64);
        let base_tick = self.wheel_tick;
        self.wheel_tick = target_tick;
        for step in 1..=steps {
            let bucket = ((base_tick + step) as usize) & (TIMER_WHEEL_SLOTS - 1);
            let mut cursor = self.wheel_heads[bucket];
            while cursor != TIMER_NONE {
                let index = cursor as usize;
                let (next, deadline_ms) = {
                    let slot = self.slots[index].as_ref().expect("wheel slot is live");
                    (slot.timer_next, slot.deadline_ms)
                };
                if deadline_ms <= now_ms {
                    self.slots[index].as_mut().expect("wheel slot is live").conn.tick(now_ms);
                    self.drive(index, now_ms);
                }
                cursor = next;
            }
        }
    }

    fn drive(&mut self, index: usize, now_ms: u64) {
        let token = token_of(index as u32, self.generations[index]);
        loop {
            let mut progressed = false;
            let slot = self.slots[index].as_mut().expect("driven slot is live");
            while slot.readable && slot.conn.wants_input() {
                match (&slot.stream).read(&mut self.buffer) {
                    Ok(0) => {
                        slot.conn.end_of_input(now_ms);
                        progressed = true;
                    }
                    Ok(count) => {
                        slot.conn.lend_output(&mut self.spare);
                        slot.conn.receive_fast(self.handler.as_ref(), &self.buffer[..count], now_ms);
                        slot.readable = slot.hangup || count == self.buffer.len();
                        progressed = true;
                    }
                    Err(error) if error.kind() == ErrorKind::WouldBlock => slot.readable = false,
                    Err(error) if error.kind() == ErrorKind::Interrupted => {}
                    Err(_) => {
                        slot.conn.abort();
                        break;
                    }
                }
            }
            slot.conn.lend_output(&mut self.spare);
            while let Some(request) = slot.conn.next_request(self.handler.as_ref(), now_ms) {
                progressed = true;
                let shared = Arc::clone(&self.shared);
                self.handler
                    .handle_async(request, Reply::new(move |response| shared.deliver(token, response)));
                INLINE.with(|inline| {
                    let mut inline = inline.borrow_mut();
                    if let Some((reply_token, response)) = inline.first.take() {
                        if reply_token == token && slot.conn.handling() {
                            slot.conn.respond(response, now_ms);
                        } else {
                            self.shared
                                .inbox
                                .lock()
                                .expect("event loop inbox")
                                .replies
                                .push((reply_token, response));
                            self.shared.wake();
                        }
                    }
                    if !inline.extra.is_empty() {
                        for (reply_token, response) in inline.extra.drain(..) {
                            if reply_token == token && slot.conn.handling() {
                                slot.conn.respond(response, now_ms);
                            } else {
                                self.shared
                                    .inbox
                                    .lock()
                                    .expect("event loop inbox")
                                    .replies
                                    .push((reply_token, response));
                                self.shared.wake();
                            }
                        }
                    }
                });
            }
            while slot.writable && !slot.conn.output().is_empty() {
                let pending = slot.conn.output().len();
                match (&slot.stream).write(slot.conn.output()) {
                    Ok(count) => {
                        slot.conn.wrote_into(count, now_ms, &mut self.spare);
                        slot.writable = count == pending;
                        progressed = true;
                    }
                    Err(error) if error.kind() == ErrorKind::WouldBlock => slot.writable = false,
                    Err(error) if error.kind() == ErrorKind::Interrupted => {}
                    Err(_) => {
                        slot.conn.abort();
                        break;
                    }
                }
            }
            if slot.conn.finished() {
                self.close_slot(index);
                return;
            }
            if !progressed {
                self.sync_timer(index);
                return;
            }
        }
    }
}

fn spawn_listeners(listener: TcpListener, config: &ServerConfig) -> Result<Vec<TcpListener>, TcpListener> {
    if !cfg!(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64"))) {
        return Err(listener);
    }
    let Ok(address) = listener.local_addr() else {
        return Err(listener);
    };
    if listener.set_nonblocking(true).is_err() {
        return Err(listener);
    }
    let mut listeners = Vec::with_capacity(config.workers_count as usize);
    listeners.push(listener);
    for _ in 1..config.workers_count {
        match bind_reuseport(address, config.accept_queue_max, true) {
            Ok(sibling) => listeners.push(sibling),
            Err(_) => {
                let primary = listeners.swap_remove(0);
                let _ = primary.set_nonblocking(false);
                return Err(primary);
            }
        }
    }
    Ok(listeners)
}

fn build_loop<H: Handler>(
    id: u64,
    config: Arc<ServerConfig>,
    handler: Arc<H>,
    clock: Arc<dyn Clock>,
    active: Arc<AtomicU64>,
    listener: Option<TcpListener>,
) -> Result<(Arc<Shared>, EventLoop<H>), HttpError> {
    let (waker, wake_reader) = UnixStream::pair().map_err(|error| io_error("event loop waker", error))?;
    waker.set_nonblocking(true).map_err(|error| io_error("event loop waker", error))?;
    wake_reader
        .set_nonblocking(true)
        .map_err(|error| io_error("event loop waker", error))?;
    let poller = Poller::new(EVENTS_PER_WAIT_MAX).map_err(|error| io_error("event loop poller", error))?;
    poller
        .register(wake_reader.as_raw_fd(), WAKE_TOKEN)
        .map_err(|error| io_error("event loop poller", error))?;
    if let Some(listener) = &listener {
        poller
            .register_listener(listener.as_raw_fd(), LISTEN_TOKEN)
            .map_err(|error| io_error("event loop listener", error))?;
    }
    let shared = Arc::new(Shared {
        id,
        inbox: Mutex::new(Inbox::default()),
        waker,
        woken: AtomicBool::new(false),
    });
    let event_loop = EventLoop {
        shared: Arc::clone(&shared),
        handler,
        config,
        clock,
        poller,
        wake_reader,
        listener,
        slots: Vec::new(),
        generations: Vec::new(),
        free: Vec::new(),
        wheel_heads: [TIMER_NONE; TIMER_WHEEL_SLOTS],
        wheel_tick: 0,
        active,
        buffer: vec![0u8; READ_CHUNK_BYTES],
        spare: Vec::new(),
    };
    Ok((shared, event_loop))
}

pub fn serve<H: Handler>(listener: TcpListener, config: ServerConfig, handler: Arc<H>) -> Result<(), HttpError> {
    config.check();
    listen_backlog(listener.as_raw_fd(), config.accept_queue_max).map_err(|error| io_error("listen backlog", error))?;
    let shared_config = Arc::new(config);
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let active = Arc::new(AtomicU64::new(0));
    match spawn_listeners(listener, &shared_config) {
        Ok(listeners) => {
            let mut primary = None;
            let mut threads = Vec::new();
            for (id, listener) in listeners.into_iter().enumerate() {
                let (_, event_loop) = build_loop(
                    id as u64,
                    Arc::clone(&shared_config),
                    Arc::clone(&handler),
                    Arc::clone(&clock),
                    Arc::clone(&active),
                    Some(listener),
                )?;
                if id == 0 {
                    primary = Some(event_loop);
                } else {
                    let thread = std::thread::Builder::new()
                        .name(format!("http-loop-{id}"))
                        .spawn(move || event_loop.run())
                        .map_err(|error| io_error("spawn event loop", error))?;
                    threads.push(thread);
                }
            }
            primary.expect("at least one event loop").run();
            for thread in threads {
                let _ = thread.join();
            }
            Ok(())
        }
        Err(listener) => {
            let mut loops: Vec<Arc<Shared>> = Vec::with_capacity(shared_config.workers_count as usize);
            let mut threads = Vec::with_capacity(shared_config.workers_count as usize);
            for id in 0..shared_config.workers_count {
                let (shared, event_loop) = build_loop(
                    id,
                    Arc::clone(&shared_config),
                    Arc::clone(&handler),
                    Arc::clone(&clock),
                    Arc::clone(&active),
                    None,
                )?;
                let thread = std::thread::Builder::new()
                    .name(format!("http-loop-{id}"))
                    .spawn(move || event_loop.run())
                    .map_err(|error| io_error("spawn event loop", error))?;
                threads.push(thread);
                loops.push(shared);
            }
            listener
                .set_nonblocking(true)
                .map_err(|error| io_error("listener nonblocking", error))?;
            let mut next: usize = 0;
            while !STOP.load(Ordering::Acquire) {
                let stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(ACCEPT_IDLE_MS));
                        continue;
                    }
                    Err(_) => continue,
                };
                let prev = active.fetch_add(1, Ordering::AcqRel);
                if prev >= shared_config.connections_max {
                    active.fetch_sub(1, Ordering::AcqRel);
                    refuse(stream, "connections_max", shared_config.connections_max);
                    continue;
                }
                if stream.set_nonblocking(true).is_err() || stream.set_nodelay(true).is_err() {
                    active.fetch_sub(1, Ordering::AcqRel);
                    continue;
                }
                loops[next % loops.len()].adopt(stream);
                next = next.wrapping_add(1);
            }
            for thread in threads {
                let _ = thread.join();
            }
            Ok(())
        }
    }
}
