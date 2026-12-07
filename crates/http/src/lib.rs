mod client;
mod conn;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod event;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod poll;
mod proxy;
mod server;
mod timed;
pub mod tls;
mod wire;

pub use client::{Client, ClientConfig};
pub use conn::{Conn, OUTPUT_AHEAD_BYTES_MAX, head_hash};
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use event::stop_on_signals;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use poll::{Poller, Readiness, connect_nonblocking, take_socket_error};
pub use server::{Handler, Reply, Server, ServerConfig, Session, encode_wire, serve_connection};
pub use timed::{Clock, Pace, SystemClock, Timed, Transport};
pub use wire::{BODY_RESERVE_BYTES_MAX, HttpCanary, HttpError, Limits, Request, Response, header};
