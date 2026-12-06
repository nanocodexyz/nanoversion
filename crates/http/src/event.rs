use crate::conn::Conn;
use crate::poll::{Poller, Readiness, listen_backlog};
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
pub const EVENTS_PER_WAIT_MAX: usize = 1024;
const WAKE_TOKEN: u64 = u64::MAX;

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

thread_local! {
    static INLINE: RefCell<(u64, Vec<(u64, Response)>)> = const { RefCell::new((u64::MAX, Vec::new())) };
}

impl Shared {
    fn deliver(&self, token: u64, response: Response) {
        let inline = INLINE.with(|inline| {
            let mut inline = inline.borrow_mut();
            if inline.0 != self.id {
                return Some(response);
            }
            inline.1.push((token, response));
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
    readable: bool,
    writable: bool,
}

struct EventLoop<H> {
    shared: Arc<Shared>,
    handler: Arc<H>,
    config: ServerConfig,
    clock: Arc<dyn Clock>,
    poller: Poller,
    wake_reader: UnixStream,
    slots: Vec<Option<Slot>>,
    generations: Vec<u32>,
    free: Vec<u32>,
    active: Arc<AtomicU64>,
    buffer: Vec<u8>,
}

fn token_of(index: u32, generation: u32) -> u64 {
    (u64::from(generation) << 32) | u64::from(index)
}

impl<H: Handler> EventLoop<H> {
    fn run(mut self) {
        INLINE.with(|inline| inline.borrow_mut().0 = self.shared.id);
        let mut events: Vec<Readiness> = Vec::with_capacity(EVENTS_PER_WAIT_MAX);
        let mut sweep_ms = self.clock.now_ms() + TIMER_SWEEP_MS;
        loop {
            let now_ms = self.clock.now_ms();
            let wait_ms = sweep_ms.saturating_sub(now_ms);
            if let Err(error) = self.poller.wait(wait_ms, &mut events) {
                panic!("event loop wait: {error}");
            }
            let now_ms = self.clock.now_ms();
            for event in &events {
                if event.token == WAKE_TOKEN {
                    self.woken(now_ms);
                    continue;
                }
                let index = (event.token & u64::from(u32::MAX)) as usize;
                let Some(slot) = self.live(event.token) else { continue };
                slot.readable |= event.readable;
                slot.writable |= event.writable;
                self.drive(index, now_ms);
            }
            if now_ms >= sweep_ms {
                self.sweep(now_ms);
                sweep_ms = now_ms + TIMER_SWEEP_MS;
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
            conn: Conn::new(self.config, now_ms),
            readable: true,
            writable: true,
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

    fn sweep(&mut self, now_ms: u64) {
        for index in 0..self.slots.len() {
            let Some(slot) = self.slots[index].as_mut() else { continue };
            if slot.conn.deadline_ms().is_some_and(|deadline_ms| deadline_ms <= now_ms) {
                slot.conn.tick(now_ms);
                self.drive(index, now_ms);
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
                        slot.conn.receive(&self.buffer[..count], now_ms);
                        slot.readable = count == self.buffer.len();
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
            while let Some(request) = slot.conn.next_request(self.handler.as_ref(), now_ms) {
                progressed = true;
                let shared = Arc::clone(&self.shared);
                self.handler
                    .handle_async(request, Reply::new(move |response| shared.deliver(token, response)));
                let inline = INLINE.with(|inline| std::mem::take(&mut inline.borrow_mut().1));
                for (reply_token, response) in inline {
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
            while slot.writable && !slot.conn.output().is_empty() {
                let pending = slot.conn.output().len();
                match (&slot.stream).write(slot.conn.output()) {
                    Ok(count) => {
                        slot.conn.wrote(count, now_ms);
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
                self.slots[index] = None;
                self.generations[index] = self.generations[index].wrapping_add(1);
                self.free.push(index as u32);
                self.active.fetch_sub(1, Ordering::AcqRel);
                return;
            }
            if !progressed {
                return;
            }
        }
    }
}

pub fn serve<H: Handler>(listener: TcpListener, config: ServerConfig, handler: Arc<H>) -> Result<(), HttpError> {
    config.check();
    listen_backlog(listener.as_raw_fd(), config.accept_queue_max).map_err(|error| io_error("listen backlog", error))?;
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let active = Arc::new(AtomicU64::new(0));
    let mut loops: Vec<Arc<Shared>> = Vec::new();
    for id in 0..config.workers_count {
        let (waker, wake_reader) = UnixStream::pair().map_err(|error| io_error("event loop waker", error))?;
        waker.set_nonblocking(true).map_err(|error| io_error("event loop waker", error))?;
        wake_reader
            .set_nonblocking(true)
            .map_err(|error| io_error("event loop waker", error))?;
        let poller = Poller::new(EVENTS_PER_WAIT_MAX).map_err(|error| io_error("event loop poller", error))?;
        poller
            .register(wake_reader.as_raw_fd(), WAKE_TOKEN)
            .map_err(|error| io_error("event loop poller", error))?;
        let shared = Arc::new(Shared {
            id,
            inbox: Mutex::new(Inbox::default()),
            waker,
            woken: AtomicBool::new(false),
        });
        let event_loop = EventLoop {
            shared: Arc::clone(&shared),
            handler: Arc::clone(&handler),
            config,
            clock: Arc::clone(&clock),
            poller,
            wake_reader,
            slots: Vec::new(),
            generations: Vec::new(),
            free: Vec::new(),
            active: Arc::clone(&active),
            buffer: vec![0u8; READ_CHUNK_BYTES],
        };
        std::thread::Builder::new()
            .name(format!("http-loop-{id}"))
            .spawn(move || event_loop.run())
            .map_err(|error| io_error("spawn event loop", error))?;
        loops.push(shared);
    }
    let mut next: usize = 0;
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        if active.load(Ordering::Acquire) >= config.connections_max {
            refuse(stream, "connections_max", config.connections_max);
            continue;
        }
        if stream.set_nonblocking(true).is_err() || stream.set_nodelay(true).is_err() {
            continue;
        }
        active.fetch_add(1, Ordering::AcqRel);
        loops[next % loops.len()].adopt(stream);
        next = next.wrapping_add(1);
    }
    Ok(())
}
