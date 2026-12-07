use std::io;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::fd::RawFd;

#[derive(Debug, Clone, Copy)]
pub struct Readiness {
    pub token: u64,
    pub readable: bool,
    pub writable: bool,
    pub hangup: bool,
}

#[cfg(target_os = "linux")]
mod sys {
    use super::Readiness;
    use std::ffi::c_void;
    use std::io;
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::os::fd::{FromRawFd, RawFd};

    #[repr(C)]
    #[cfg_attr(target_arch = "x86_64", repr(packed))]
    #[derive(Clone, Copy)]
    struct EpollEvent {
        events: u32,
        data: u64,
    }

    #[repr(C)]
    struct SockAddrIn {
        sin_family: u16,
        sin_port: u16,
        sin_addr: u32,
        sin_zero: [u8; 8],
    }

    #[repr(C)]
    struct SockAddrIn6 {
        sin6_family: u16,
        sin6_port: u16,
        sin6_flowinfo: u32,
        sin6_addr: [u8; 16],
        sin6_scope_id: u32,
    }

    unsafe extern "C" {
        fn epoll_create1(flags: i32) -> i32;
        fn epoll_ctl(epfd: i32, op: i32, fd: i32, event: *mut EpollEvent) -> i32;
        fn epoll_wait(epfd: i32, events: *mut EpollEvent, maxevents: i32, timeout: i32) -> i32;
        fn socket(domain: i32, kind: i32, protocol: i32) -> i32;
        fn setsockopt(fd: i32, level: i32, name: i32, value: *const c_void, len: u32) -> i32;
        fn getsockopt(fd: i32, level: i32, name: i32, value: *mut c_void, len: *mut u32) -> i32;
        fn bind(fd: i32, addr: *const c_void, len: u32) -> i32;
        fn connect(fd: i32, addr: *const c_void, len: u32) -> i32;
        fn listen(fd: i32, backlog: i32) -> i32;
        fn accept4(fd: i32, addr: *mut c_void, len: *mut u32, flags: i32) -> i32;
        fn close(fd: i32) -> i32;
    }

    const EPOLL_CLOEXEC: i32 = 0o2_000_000;
    const EPOLL_CTL_ADD: i32 = 1;
    const EPOLL_CTL_DEL: i32 = 2;
    const EPOLLIN: u32 = 0x001;
    const EPOLLOUT: u32 = 0x004;
    const EPOLLERR: u32 = 0x008;
    const EPOLLHUP: u32 = 0x010;
    const EPOLLRDHUP: u32 = 0x2000;
    const EPOLLET: u32 = 1 << 31;

    const AF_INET: i32 = 2;
    const AF_INET6: i32 = 10;
    const SOCK_STREAM: i32 = 1;
    const SOCK_NONBLOCK: i32 = 0o4000;
    const SOCK_CLOEXEC: i32 = 0o2_000_000;
    const SOL_SOCKET: i32 = 1;
    const SO_REUSEADDR: i32 = 2;
    const SO_ERROR: i32 = 4;
    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    const SO_REUSEPORT: i32 = 15;
    const IPPROTO_TCP: i32 = 6;
    const TCP_NODELAY: i32 = 1;
    const EINPROGRESS: i32 = 115;

    fn bind_addr(fd: i32, addr: SocketAddr) -> io::Result<()> {
        let rc = match addr {
            SocketAddr::V4(v4) => {
                let raw = SockAddrIn {
                    sin_family: AF_INET as u16,
                    sin_port: v4.port().to_be(),
                    sin_addr: u32::from_ne_bytes(v4.ip().octets()),
                    sin_zero: [0; 8],
                };
                unsafe { bind(fd, (&raw as *const SockAddrIn).cast(), size_of::<SockAddrIn>() as u32) }
            }
            SocketAddr::V6(v6) => {
                let raw = SockAddrIn6 {
                    sin6_family: AF_INET6 as u16,
                    sin6_port: v6.port().to_be(),
                    sin6_flowinfo: v6.flowinfo(),
                    sin6_addr: v6.ip().octets(),
                    sin6_scope_id: v6.scope_id(),
                };
                unsafe { bind(fd, (&raw as *const SockAddrIn6).cast(), size_of::<SockAddrIn6>() as u32) }
            }
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn connect_addr(fd: i32, addr: SocketAddr) -> io::Result<()> {
        let rc = match addr {
            SocketAddr::V4(v4) => {
                let raw = SockAddrIn {
                    sin_family: AF_INET as u16,
                    sin_port: v4.port().to_be(),
                    sin_addr: u32::from_ne_bytes(v4.ip().octets()),
                    sin_zero: [0; 8],
                };
                unsafe { connect(fd, (&raw as *const SockAddrIn).cast(), size_of::<SockAddrIn>() as u32) }
            }
            SocketAddr::V6(v6) => {
                let raw = SockAddrIn6 {
                    sin6_family: AF_INET6 as u16,
                    sin6_port: v6.port().to_be(),
                    sin6_flowinfo: v6.flowinfo(),
                    sin6_addr: v6.ip().octets(),
                    sin6_scope_id: v6.scope_id(),
                };
                unsafe { connect(fd, (&raw as *const SockAddrIn6).cast(), size_of::<SockAddrIn6>() as u32) }
            }
        };
        if rc < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(EINPROGRESS) {
                return Err(error);
            }
        }
        Ok(())
    }

    fn set_int_opt(fd: i32, level: i32, name: i32, value: i32) -> io::Result<()> {
        let rc = unsafe { setsockopt(fd, level, name, (&value as *const i32).cast(), size_of::<i32>() as u32) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    pub fn bind_reuseport(addr: SocketAddr, backlog: u64, nonblocking: bool) -> io::Result<TcpListener> {
        assert!(backlog > 0);
        let domain = match addr {
            SocketAddr::V4(_) => AF_INET,
            SocketAddr::V6(_) => AF_INET6,
        };
        let mut kind = SOCK_STREAM | SOCK_CLOEXEC;
        if nonblocking {
            kind |= SOCK_NONBLOCK;
        }
        let fd = unsafe { socket(domain, kind, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let setup = (|| {
            set_int_opt(fd, SOL_SOCKET, SO_REUSEADDR, 1)?;
            set_int_opt(fd, SOL_SOCKET, SO_REUSEPORT, 1)?;
            let _ = set_int_opt(fd, IPPROTO_TCP, TCP_NODELAY, 1);
            bind_addr(fd, addr)?;
            if unsafe { listen(fd, backlog.min(i32::MAX as u64) as i32) } < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        })();
        if let Err(error) = setup {
            unsafe { close(fd) };
            return Err(error);
        }
        Ok(unsafe { TcpListener::from_raw_fd(fd) })
    }

    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    pub fn bind_reuseport(addr: SocketAddr, backlog: u64, nonblocking: bool) -> io::Result<TcpListener> {
        let _ = (addr, backlog, nonblocking);
        Err(io::Error::new(io::ErrorKind::Unsupported, "reuseport unsupported"))
    }

    pub fn accept_nonblocking(fd: RawFd) -> io::Result<Option<TcpStream>> {
        let client = unsafe { accept4(fd, std::ptr::null_mut(), std::ptr::null_mut(), SOCK_NONBLOCK | SOCK_CLOEXEC) };
        if client < 0 {
            let error = io::Error::last_os_error();
            return match error.kind() {
                io::ErrorKind::WouldBlock => Ok(None),
                _ => Err(error),
            };
        }
        Ok(Some(unsafe { TcpStream::from_raw_fd(client) }))
    }

    pub fn connect_nonblocking(remote: SocketAddr, local: Option<SocketAddr>) -> io::Result<TcpStream> {
        let domain = match remote {
            SocketAddr::V4(_) => AF_INET,
            SocketAddr::V6(_) => AF_INET6,
        };
        let fd = unsafe { socket(domain, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let setup = (|| {
            let _ = set_int_opt(fd, IPPROTO_TCP, TCP_NODELAY, 1);
            if let Some(local_addr) = local {
                bind_addr(fd, local_addr)?;
            }
            connect_addr(fd, remote)?;
            Ok(())
        })();
        if let Err(error) = setup {
            unsafe { close(fd) };
            return Err(error);
        }
        Ok(unsafe { TcpStream::from_raw_fd(fd) })
    }

    pub fn take_socket_error(fd: RawFd) -> io::Result<()> {
        let mut code: i32 = 0;
        let mut len = size_of::<i32>() as u32;
        let rc = unsafe { getsockopt(fd, SOL_SOCKET, SO_ERROR, (&mut code as *mut i32).cast(), &mut len) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        if code != 0 {
            return Err(io::Error::from_raw_os_error(code));
        }
        Ok(())
    }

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

        pub fn register_listener(&self, fd: RawFd, token: u64) -> io::Result<()> {
            let mut event = EpollEvent {
                events: EPOLLIN,
                data: token,
            };
            if unsafe { epoll_ctl(self.fd, EPOLL_CTL_ADD, fd, &mut event) } < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        pub fn unregister(&self, fd: RawFd) -> io::Result<()> {
            if unsafe { epoll_ctl(self.fd, EPOLL_CTL_DEL, fd, std::ptr::null_mut()) } < 0 {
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
                    hangup: flags & (EPOLLRDHUP | EPOLLHUP | EPOLLERR) != 0,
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
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::os::fd::{FromRawFd, RawFd};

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

    #[repr(C)]
    struct SockAddrIn {
        sin_len: u8,
        sin_family: u8,
        sin_port: u16,
        sin_addr: u32,
        sin_zero: [u8; 8],
    }

    #[repr(C)]
    struct SockAddrIn6 {
        sin6_len: u8,
        sin6_family: u8,
        sin6_port: u16,
        sin6_flowinfo: u32,
        sin6_addr: [u8; 16],
        sin6_scope_id: u32,
    }

    unsafe extern "C" {
        fn kqueue() -> i32;
        fn kevent(kq: i32, changelist: *const Kevent, nchanges: i32, eventlist: *mut Kevent, nevents: i32, timeout: *const Timespec)
        -> i32;
        fn socket(domain: i32, kind: i32, protocol: i32) -> i32;
        fn setsockopt(fd: i32, level: i32, name: i32, value: *const c_void, len: u32) -> i32;
        fn getsockopt(fd: i32, level: i32, name: i32, value: *mut c_void, len: *mut u32) -> i32;
        fn fcntl(fd: i32, cmd: i32, ...) -> i32;
        fn bind(fd: i32, addr: *const c_void, len: u32) -> i32;
        fn connect(fd: i32, addr: *const c_void, len: u32) -> i32;
        fn close(fd: i32) -> i32;
    }

    const EVFILT_READ: i16 = -1;
    const EVFILT_WRITE: i16 = -2;
    const EV_ADD: u16 = 0x0001;
    const EV_DELETE: u16 = 0x0002;
    const EV_CLEAR: u16 = 0x0020;
    const EV_ERROR: u16 = 0x4000;
    const EV_EOF: u16 = 0x8000;

    const AF_INET: i32 = 2;
    const AF_INET6: i32 = 30;
    const SOCK_STREAM: i32 = 1;
    const SOL_SOCKET: i32 = 0xffff;
    const SO_ERROR: i32 = 0x1007;
    const IPPROTO_TCP: i32 = 6;
    const TCP_NODELAY: i32 = 1;
    const F_SETFD: i32 = 2;
    const FD_CLOEXEC: i32 = 1;
    const F_GETFL: i32 = 3;
    const F_SETFL: i32 = 4;
    const O_NONBLOCK: i32 = 0x0004;
    const EINPROGRESS: i32 = 36;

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

    pub fn bind_reuseport(addr: SocketAddr, backlog: u64, nonblocking: bool) -> io::Result<TcpListener> {
        let _ = (addr, backlog, nonblocking);
        Err(io::Error::new(io::ErrorKind::Unsupported, "reuseport disabled on macos"))
    }

    pub fn accept_nonblocking(_fd: RawFd) -> io::Result<Option<TcpStream>> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "accept_nonblocking unused on macos"))
    }

    pub fn connect_nonblocking(remote: SocketAddr, local: Option<SocketAddr>) -> io::Result<TcpStream> {
        let domain = match remote {
            SocketAddr::V4(_) => AF_INET,
            SocketAddr::V6(_) => AF_INET6,
        };
        let fd = unsafe { socket(domain, SOCK_STREAM, 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let setup = (|| {
            if unsafe { fcntl(fd, F_SETFD, FD_CLOEXEC) } < 0 {
                return Err(io::Error::last_os_error());
            }
            let flags = unsafe { fcntl(fd, F_GETFL) };
            if flags < 0 || unsafe { fcntl(fd, F_SETFL, flags | O_NONBLOCK) } < 0 {
                return Err(io::Error::last_os_error());
            }
            let one: i32 = 1;
            let _ = unsafe { setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, (&one as *const i32).cast(), size_of::<i32>() as u32) };
            if let Some(local_addr) = local {
                let rc = match local_addr {
                    SocketAddr::V4(v4) => {
                        let raw = SockAddrIn {
                            sin_len: size_of::<SockAddrIn>() as u8,
                            sin_family: AF_INET as u8,
                            sin_port: v4.port().to_be(),
                            sin_addr: u32::from_ne_bytes(v4.ip().octets()),
                            sin_zero: [0; 8],
                        };
                        unsafe { bind(fd, (&raw as *const SockAddrIn).cast(), size_of::<SockAddrIn>() as u32) }
                    }
                    SocketAddr::V6(v6) => {
                        let raw = SockAddrIn6 {
                            sin6_len: size_of::<SockAddrIn6>() as u8,
                            sin6_family: AF_INET6 as u8,
                            sin6_port: v6.port().to_be(),
                            sin6_flowinfo: v6.flowinfo(),
                            sin6_addr: v6.ip().octets(),
                            sin6_scope_id: v6.scope_id(),
                        };
                        unsafe { bind(fd, (&raw as *const SockAddrIn6).cast(), size_of::<SockAddrIn6>() as u32) }
                    }
                };
                if rc < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            let rc = match remote {
                SocketAddr::V4(v4) => {
                    let raw = SockAddrIn {
                        sin_len: size_of::<SockAddrIn>() as u8,
                        sin_family: AF_INET as u8,
                        sin_port: v4.port().to_be(),
                        sin_addr: u32::from_ne_bytes(v4.ip().octets()),
                        sin_zero: [0; 8],
                    };
                    unsafe { connect(fd, (&raw as *const SockAddrIn).cast(), size_of::<SockAddrIn>() as u32) }
                }
                SocketAddr::V6(v6) => {
                    let raw = SockAddrIn6 {
                        sin6_len: size_of::<SockAddrIn6>() as u8,
                        sin6_family: AF_INET6 as u8,
                        sin6_port: v6.port().to_be(),
                        sin6_flowinfo: v6.flowinfo(),
                        sin6_addr: v6.ip().octets(),
                        sin6_scope_id: v6.scope_id(),
                    };
                    unsafe { connect(fd, (&raw as *const SockAddrIn6).cast(), size_of::<SockAddrIn6>() as u32) }
                }
            };
            if rc < 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(EINPROGRESS) {
                    return Err(error);
                }
            }
            Ok(())
        })();
        if let Err(error) = setup {
            unsafe { close(fd) };
            return Err(error);
        }
        Ok(unsafe { TcpStream::from_raw_fd(fd) })
    }

    pub fn take_socket_error(fd: RawFd) -> io::Result<()> {
        let mut code: i32 = 0;
        let mut len = size_of::<i32>() as u32;
        let rc = unsafe { getsockopt(fd, SOL_SOCKET, SO_ERROR, (&mut code as *mut i32).cast(), &mut len) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        if code != 0 {
            return Err(io::Error::from_raw_os_error(code));
        }
        Ok(())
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

        pub fn register_listener(&self, fd: RawFd, token: u64) -> io::Result<()> {
            let change = Kevent {
                ident: fd as usize,
                filter: EVFILT_READ,
                flags: EV_ADD,
                fflags: 0,
                data: 0,
                udata: std::ptr::without_provenance_mut(token as usize),
            };
            let result = unsafe { kevent(self.fd, &change, 1, std::ptr::null_mut(), 0, std::ptr::null()) };
            if result < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        pub fn unregister(&self, fd: RawFd) -> io::Result<()> {
            let changes = [
                Kevent {
                    ident: fd as usize,
                    filter: EVFILT_READ,
                    flags: EV_DELETE,
                    fflags: 0,
                    data: 0,
                    udata: std::ptr::null_mut(),
                },
                Kevent {
                    ident: fd as usize,
                    filter: EVFILT_WRITE,
                    flags: EV_DELETE,
                    fflags: 0,
                    data: 0,
                    udata: std::ptr::null_mut(),
                },
            ];
            let _ = unsafe { kevent(self.fd, changes.as_ptr(), 2, std::ptr::null_mut(), 0, std::ptr::null()) };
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
                    hangup: broken,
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

pub fn bind_reuseport(addr: SocketAddr, backlog: u64, nonblocking: bool) -> io::Result<TcpListener> {
    sys::bind_reuseport(addr, backlog, nonblocking)
}

pub fn accept_nonblocking(fd: RawFd) -> io::Result<Option<TcpStream>> {
    sys::accept_nonblocking(fd)
}

pub fn connect_nonblocking(remote: SocketAddr, local: Option<SocketAddr>) -> io::Result<TcpStream> {
    sys::connect_nonblocking(remote, local)
}

pub fn take_socket_error(fd: RawFd) -> io::Result<()> {
    sys::take_socket_error(fd)
}

pub struct Poller(sys::Poller);

impl Poller {
    pub fn new(events_max: usize) -> io::Result<Poller> {
        sys::Poller::new(events_max).map(Poller)
    }

    pub fn register(&self, fd: RawFd, token: u64) -> io::Result<()> {
        self.0.register(fd, token)
    }

    pub fn register_listener(&self, fd: RawFd, token: u64) -> io::Result<()> {
        self.0.register_listener(fd, token)
    }

    pub fn unregister(&self, fd: RawFd) -> io::Result<()> {
        self.0.unregister(fd)
    }

    pub fn wait(&mut self, timeout_ms: u64, out: &mut Vec<Readiness>) -> io::Result<()> {
        self.0.wait(timeout_ms, out)
    }
}
