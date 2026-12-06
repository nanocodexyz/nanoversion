use crate::wire::HttpCanary;
use std::io::{self, ErrorKind, Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

pub const WAIT_SLACK_DIVISOR: u64 = 8;

pub trait Clock: Send + Sync {
    fn now_ms(&self) -> u64;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        static START: OnceLock<Instant> = OnceLock::new();
        START.get_or_init(Instant::now).elapsed().as_millis() as u64
    }
}

pub trait Transport: Read + Write + Send {
    fn wait_read_ms(&mut self, wait_ms: u64) -> io::Result<()>;
    fn wait_write_ms(&mut self, wait_ms: u64) -> io::Result<()>;
}

impl Transport for TcpStream {
    fn wait_read_ms(&mut self, wait_ms: u64) -> io::Result<()> {
        self.set_read_timeout(Some(Duration::from_millis(wait_ms.max(1))))
    }
    fn wait_write_ms(&mut self, wait_ms: u64) -> io::Result<()> {
        self.set_write_timeout(Some(Duration::from_millis(wait_ms.max(1))))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pace {
    pub bound: &'static str,
    pub start_ms: u64,
    pub grace_ms: u64,
    pub bytes_per_s_min: u64,
}

impl Pace {
    fn deadline_ms(&self, bytes: u64) -> u64 {
        let earned_ms = bytes.saturating_mul(1000).checked_div(self.bytes_per_s_min).unwrap_or(0);
        self.start_ms.saturating_add(self.grace_ms).saturating_add(earned_ms)
    }
}

struct Side {
    wait_max_ms: u64,
    wait_set_ms: u64,
    pace: Option<Pace>,
    bytes: u64,
}

impl Side {
    fn new(wait_max_ms: u64) -> Side {
        assert!(wait_max_ms > 0);
        Side {
            wait_max_ms,
            wait_set_ms: 0,
            pace: None,
            bytes: 0,
        }
    }
}

pub struct Timed<T> {
    inner: T,
    clock: Arc<dyn Clock>,
    read: Side,
    write: Side,
    expired: Option<&'static str>,
    canary: HttpCanary,
}

impl<T: Transport> Timed<T> {
    pub fn new(inner: T, clock: Arc<dyn Clock>, read_wait_max_ms: u64, write_wait_max_ms: u64, canary: HttpCanary) -> Timed<T> {
        Timed {
            inner,
            clock,
            read: Side::new(read_wait_max_ms),
            write: Side::new(write_wait_max_ms),
            expired: None,
            canary,
        }
    }

    pub fn now_ms(&self) -> u64 {
        self.clock.now_ms()
    }

    pub fn pace_read(&mut self, bound: &'static str, grace_ms: u64, bytes_per_s_min: u64) {
        self.read.pace = Some(Pace {
            bound,
            start_ms: self.clock.now_ms(),
            grace_ms,
            bytes_per_s_min,
        });
        self.read.bytes = 0;
    }

    pub fn pace_write(&mut self, bound: &'static str, grace_ms: u64, bytes_per_s_min: u64) {
        self.write.pace = Some(Pace {
            bound,
            start_ms: self.clock.now_ms(),
            grace_ms,
            bytes_per_s_min,
        });
        self.write.bytes = 0;
    }

    pub fn expired(&self) -> Option<&'static str> {
        self.expired
    }

    pub fn inner(&self) -> &T {
        &self.inner
    }

    pub fn inner_mut(&mut self) -> &mut T {
        &mut self.inner
    }

    fn wait_ms(&mut self, reading: bool) -> io::Result<u64> {
        let now_ms = self.clock.now_ms();
        let skips = self.canary == HttpCanary::DeadlineIgnored;
        let side = if reading { &mut self.read } else { &mut self.write };
        let Some(pace) = side.pace.filter(|_| !skips) else {
            return Ok(side.wait_max_ms);
        };
        let deadline_ms = pace.deadline_ms(side.bytes);
        if now_ms >= deadline_ms {
            self.expired = Some(pace.bound);
            return Err(io::Error::new(ErrorKind::TimedOut, pace.bound));
        }
        Ok(side.wait_max_ms.min(deadline_ms - now_ms))
    }

    fn after(&mut self, reading: bool, result: io::Result<usize>) -> io::Result<usize> {
        match result {
            Ok(count) => {
                let side = if reading { &mut self.read } else { &mut self.write };
                side.bytes = side.bytes.saturating_add(count as u64);
                Ok(count)
            }
            Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                let _ = self.wait_ms(reading);
                Err(error)
            }
            Err(error) => Err(error),
        }
    }
}

fn reprogram(wait_set_ms: u64, wait_ms: u64) -> bool {
    wait_set_ms == 0 || wait_set_ms > wait_ms.saturating_add(wait_ms / WAIT_SLACK_DIVISOR) || wait_ms > wait_set_ms.saturating_mul(2)
}

impl<T: Transport> Read for Timed<T> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let wait_ms = self.wait_ms(true)?;
        if reprogram(self.read.wait_set_ms, wait_ms) {
            self.inner.wait_read_ms(wait_ms)?;
            self.read.wait_set_ms = wait_ms;
        }
        let result = self.inner.read(buf);
        self.after(true, result)
    }
}

impl<T: Transport> Write for Timed<T> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let wait_ms = self.wait_ms(false)?;
        if reprogram(self.write.wait_set_ms, wait_ms) {
            self.inner.wait_write_ms(wait_ms)?;
            self.write.wait_set_ms = wait_ms;
        }
        let result = self.inner.write(buf);
        self.after(false, result)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}
