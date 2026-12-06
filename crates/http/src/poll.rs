use std::io;
use std::os::fd::RawFd;

#[derive(Debug, Clone, Copy)]
pub struct Readiness {
    pub token: u64,
    pub readable: bool,
    pub writable: bool,
}

#[cfg(target_os = "linux")]
mod sys {
    use super::Readiness;
    use std::io;
    use std::os::fd::RawFd;

    #[repr(C)]
    #[cfg_attr(target_arch = "x86_64", repr(packed))]
    #[derive(Clone, Copy)]
    struct EpollEvent {
        events: u32,
        data: u64,
    }

    unsafe extern "C" {
        fn epoll_create1(flags: i32) -> i32;
        fn epoll_ctl(epfd: i32, op: i32, fd: i32, event: *mut EpollEvent) -> i32;
        fn epoll_wait(epfd: i32, events: *mut EpollEvent, maxevents: i32, timeout: i32) -> i32;
        fn close(fd: i32) -> i32;
    }

    const EPOLL_CLOEXEC: i32 = 0o2_000_000;
    const EPOLL_CTL_ADD: i32 = 1;
    const EPOLLIN: u32 = 0x001;
    const EPOLLOUT: u32 = 0x004;
    const EPOLLERR: u32 = 0x008;
    const EPOLLHUP: u32 = 0x010;
    const EPOLLRDHUP: u32 = 0x2000;
    const EPOLLET: u32 = 1 << 31;

    pub struct Poller {
        fd: i32,
        events: Vec<EpollEvent>,
    }

    impl Poller {
        pub fn new(events_max: usize) -> io::Result<Poller> {
            assert!(events_max > 0 && events_max <= i32::MAX as usize);
            let fd = unsafe { epoll_create1(EPOLL_CLOEXEC) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Poller {
                fd,
                events: vec![EpollEvent { events: 0, data: 0 }; events_max],
            })
        }

        pub fn register(&self, fd: RawFd, token: u64) -> io::Result<()> {
            let mut event = EpollEvent {
                events: EPOLLIN | EPOLLOUT | EPOLLRDHUP | EPOLLET,
                data: token,
            };
            if unsafe { epoll_ctl(self.fd, EPOLL_CTL_ADD, fd, &mut event) } < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        pub fn wait(&mut self, timeout_ms: u64, out: &mut Vec<Readiness>) -> io::Result<()> {
            out.clear();
            let timeout = timeout_ms.min(i32::MAX as u64) as i32;
            let count = unsafe { epoll_wait(self.fd, self.events.as_mut_ptr(), self.events.len() as i32, timeout) };
            if count < 0 {
                let error = io::Error::last_os_error();
                return match error.kind() {
                    io::ErrorKind::Interrupted => Ok(()),
                    _ => Err(error),
                };
            }
            for event in &self.events[..count as usize] {
                let flags = event.events;
                let token = event.data;
                out.push(Readiness {
                    token,
                    readable: flags & (EPOLLIN | EPOLLRDHUP | EPOLLHUP | EPOLLERR) != 0,
                    writable: flags & (EPOLLOUT | EPOLLHUP | EPOLLERR) != 0,
                });
            }
            Ok(())
        }
    }

    impl Drop for Poller {
        fn drop(&mut self) {
            unsafe { close(self.fd) };
        }
    }
}

#[cfg(target_os = "macos")]
mod sys {
    use super::Readiness;
    use std::ffi::c_void;
    use std::io;
    use std::os::fd::RawFd;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Kevent {
        ident: usize,
        filter: i16,
        flags: u16,
        fflags: u32,
        data: isize,
        udata: *mut c_void,
    }

    #[repr(C)]
    struct Timespec {
        tv_sec: i64,
        tv_nsec: i64,
    }

    unsafe extern "C" {
        fn kqueue() -> i32;
        fn kevent(kq: i32, changelist: *const Kevent, nchanges: i32, eventlist: *mut Kevent, nevents: i32, timeout: *const Timespec)
        -> i32;
        fn close(fd: i32) -> i32;
    }

    const EVFILT_READ: i16 = -1;
    const EVFILT_WRITE: i16 = -2;
    const EV_ADD: u16 = 0x0001;
    const EV_CLEAR: u16 = 0x0020;
    const EV_ERROR: u16 = 0x4000;
    const EV_EOF: u16 = 0x8000;

    fn empty() -> Kevent {
        Kevent {
            ident: 0,
            filter: 0,
            flags: 0,
            fflags: 0,
            data: 0,
            udata: std::ptr::null_mut(),
        }
    }

    pub struct Poller {
        fd: i32,
        events: Vec<Kevent>,
    }

    unsafe impl Send for Poller {}

    impl Poller {
        pub fn new(events_max: usize) -> io::Result<Poller> {
            assert!(events_max > 0 && events_max <= i32::MAX as usize);
            let fd = unsafe { kqueue() };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Poller {
                fd,
                events: vec![empty(); events_max],
            })
        }

        pub fn register(&self, fd: RawFd, token: u64) -> io::Result<()> {
            let change = |filter: i16| Kevent {
                ident: fd as usize,
                filter,
                flags: EV_ADD | EV_CLEAR,
                fflags: 0,
                data: 0,
                udata: std::ptr::without_provenance_mut(token as usize),
            };
            let changes = [change(EVFILT_READ), change(EVFILT_WRITE)];
            let result = unsafe { kevent(self.fd, changes.as_ptr(), 2, std::ptr::null_mut(), 0, std::ptr::null()) };
            if result < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        pub fn wait(&mut self, timeout_ms: u64, out: &mut Vec<Readiness>) -> io::Result<()> {
            out.clear();
            let timeout = Timespec {
                tv_sec: (timeout_ms / 1000) as i64,
                tv_nsec: ((timeout_ms % 1000) * 1_000_000) as i64,
            };
            let count = unsafe {
                kevent(
                    self.fd,
                    std::ptr::null(),
                    0,
                    self.events.as_mut_ptr(),
                    self.events.len() as i32,
                    &timeout,
                )
            };
            if count < 0 {
                let error = io::Error::last_os_error();
                return match error.kind() {
                    io::ErrorKind::Interrupted => Ok(()),
                    _ => Err(error),
                };
            }
            for event in &self.events[..count as usize] {
                let broken = event.flags & (EV_EOF | EV_ERROR) != 0;
                out.push(Readiness {
                    token: event.udata.addr() as u64,
                    readable: event.filter == EVFILT_READ || broken,
                    writable: event.filter == EVFILT_WRITE || broken,
                });
            }
            Ok(())
        }
    }

    impl Drop for Poller {
        fn drop(&mut self) {
            unsafe { close(self.fd) };
        }
    }
}

unsafe extern "C" {
    fn listen(fd: i32, backlog: i32) -> i32;
}

pub fn listen_backlog(fd: RawFd, backlog: u64) -> io::Result<()> {
    assert!(backlog > 0);
    if unsafe { listen(fd, backlog.min(i32::MAX as u64) as i32) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

pub struct Poller(sys::Poller);

impl Poller {
    pub fn new(events_max: usize) -> io::Result<Poller> {
        sys::Poller::new(events_max).map(Poller)
    }

    pub fn register(&self, fd: RawFd, token: u64) -> io::Result<()> {
        self.0.register(fd, token)
    }

    pub fn wait(&mut self, timeout_ms: u64, out: &mut Vec<Readiness>) -> io::Result<()> {
        self.0.wait(timeout_ms, out)
    }
}
