//! Capability-gated WASI Preview 2 (`0.2.0`) sockets (`wasi:sockets/*@0.2.0`) and shared
//! network policy / configuration ([`WasiNetPolicy`], [`WasiP2Config`]).
//!
//! Implemented in 100% `#![forbid(unsafe_code)]` Rust with zero external dependencies using
//! `std::net` nonblocking `TcpStream`, `TcpListener`, and `UdpSocket`. Works identically on Linux,
//! macOS, and Windows.
//!
//! Security invariants:
//! - Default-deny [`WasiNetPolicy::DenyAll`]: bind, connect, send, DNS lookup, and outbound HTTP
//!   all fail closed with `access-denied` unless explicitly enabled via
//!   [`crate::add_wasi_p2_with_config_to_linker`].
//! - Bounded simultaneous socket count (`max_sockets`), datagram payload sizes (`<= 65507` bytes),
//!   batch counts (`<= 64`), and connect timeouts.
//! - Real nonblocking readiness polling via `TcpStream::peek`, `TcpListener::accept` stashing,
//!   and `UdpSocket::peek` integrated directly into `wasi:io/poll@0.2.0`.

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::net::{
    IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs,
    UdpSocket,
};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Waker};
use std::thread;
use std::time::Duration;

use wtime_aot_host::Result;
use wtime_component::{
    ComponentError, ComponentFuncType, ComponentType, ComponentVal, ResourceHandle, ResourceTypeId,
    ValType, VariantCase, WasiP2Types, fresh_resource_type_id,
};
use wtime_wasi_host::{OsReactor, ReactorInterest, ReactorToken};

use crate::async_rt::{
    IoHandleKey, ReactorIoGuard, register_current_tcp_listener, register_current_tcp_stream,
    register_current_udp_socket,
};
use crate::linker::NativeComponentLinker;
use crate::resource::{NativeResourceDestructor, component_err};
use crate::wasi_p2::{WasiInputStream, WasiOutputStream, WasiPollable};

/// Interface name for `wasi:sockets/network@0.2.0`.
pub const WASI_SOCKETS_NETWORK: &str = "wasi:sockets/network@0.2.0";
/// Interface name for `wasi:sockets/instance-network@0.2.0`.
pub const WASI_SOCKETS_INSTANCE_NETWORK: &str = "wasi:sockets/instance-network@0.2.0";
/// Interface name for `wasi:sockets/tcp@0.2.0`.
pub const WASI_SOCKETS_TCP: &str = "wasi:sockets/tcp@0.2.0";
/// Interface name for `wasi:sockets/tcp-create-socket@0.2.0`.
pub const WASI_SOCKETS_TCP_CREATE_SOCKET: &str = "wasi:sockets/tcp-create-socket@0.2.0";
/// Interface name for `wasi:sockets/udp@0.2.0`.
pub const WASI_SOCKETS_UDP: &str = "wasi:sockets/udp@0.2.0";
/// Interface name for `wasi:sockets/udp-create-socket@0.2.0`.
pub const WASI_SOCKETS_UDP_CREATE_SOCKET: &str = "wasi:sockets/udp-create-socket@0.2.0";
/// Interface name for `wasi:sockets/ip-name-lookup@0.2.0`.
pub const WASI_SOCKETS_IP_NAME_LOOKUP: &str = "wasi:sockets/ip-name-lookup@0.2.0";

const MAX_UDP_DATAGRAM_BYTES: usize = 65_507;
const MAX_UDP_BATCH: usize = 64;
const TCP_OUTPUT_BUF_MAX: usize = 65_536;
const DEFAULT_MAX_SOCKETS: usize = 64;
const DEFAULT_MAX_HTTP_HEADERS: usize = 256;
const DEFAULT_MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;
const DEFAULT_MAX_HTTP_BODY_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_IO_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_MAX_INFLIGHT_HTTP: usize = 64;

// -----------------------------------------------------------------------------
// Capability Policy & WASI P2 Configuration
// -----------------------------------------------------------------------------

/// Capability policy governing WASI Preview 2 networking (`wasi:sockets@0.2.0`) and outbound HTTP
/// (`wasi:http/outgoing-handler@0.2.0`).
///
/// Defaults to [`Self::DenyAll`] for secure sandboxing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum WasiNetPolicy {
    /// Deny all socket bind/connect/send operations, DNS lookups, and outbound HTTP requests.
    #[default]
    DenyAll,
    /// Permit operations strictly targeting loopback addresses (`127.0.0.0/8`, `::1`, `localhost`).
    AllowLoopbackOnly,
    /// Permit operations targeting only explicitly listed `(host_or_ip, optional_port)` pairs.
    ///
    /// A `None` port permits any port on the matching host/IP; `Some(port)` restricts to that
    /// exact port.
    AllowList(Vec<(String, Option<u16>)>),
    /// Permit connections, binds, DNS lookups, and outbound HTTP requests to any host/port.
    AllowAllHosts,
}

impl WasiNetPolicy {
    /// Returns `true` if `ip` is a loopback address (including IPv4-mapped IPv6 `::ffff:127/8`).
    pub fn is_loopback_ip(ip: IpAddr) -> bool {
        match ip {
            IpAddr::V4(v4) => v4.is_loopback(),
            IpAddr::V6(v6) => {
                v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
            }
        }
    }

    /// Returns `true` if this policy allows binding, connecting, or sending to `addr`.
    pub fn permits_socket_addr(&self, addr: SocketAddr) -> bool {
        match self {
            Self::DenyAll => false,
            Self::AllowLoopbackOnly => Self::is_loopback_ip(addr.ip()),
            Self::AllowAllHosts => true,
            Self::AllowList(entries) => {
                let ip = addr.ip();
                let port = addr.port();
                entries.iter().any(|(host, allowed_port)| {
                    if let Some(p) = allowed_port
                        && *p != port
                    {
                        return false;
                    }
                    let trimmed = strip_ipv6_brackets(host);
                    if let Ok(entry_ip) = trimmed.parse::<IpAddr>() {
                        entry_ip == ip
                    } else if trimmed.eq_ignore_ascii_case("localhost") {
                        Self::is_loopback_ip(ip)
                    } else {
                        false
                    }
                })
            }
        }
    }

    /// Returns `true` if this policy allows connecting or sending HTTP requests to `(host, port)`.
    pub fn permits_host_port(&self, host: &str, port: u16) -> bool {
        let trimmed = strip_ipv6_brackets(host);
        match self {
            Self::DenyAll => false,
            Self::AllowLoopbackOnly => {
                trimmed.eq_ignore_ascii_case("localhost")
                    || trimmed.parse::<IpAddr>().is_ok_and(Self::is_loopback_ip)
            }
            Self::AllowAllHosts => true,
            Self::AllowList(entries) => entries.iter().any(|(allowed_host, allowed_port)| {
                if let Some(p) = allowed_port
                    && *p != port
                {
                    return false;
                }
                strip_ipv6_brackets(allowed_host).eq_ignore_ascii_case(trimmed)
            }),
        }
    }

    /// Returns `true` if this policy allows DNS resolution for `host`.
    pub fn permits_hostname(&self, host: &str) -> bool {
        let trimmed = strip_ipv6_brackets(host);
        match self {
            Self::DenyAll => false,
            Self::AllowLoopbackOnly => {
                trimmed.eq_ignore_ascii_case("localhost")
                    || trimmed.parse::<IpAddr>().is_ok_and(Self::is_loopback_ip)
            }
            Self::AllowAllHosts => true,
            Self::AllowList(entries) => entries.iter().any(|(allowed_host, _)| {
                strip_ipv6_brackets(allowed_host).eq_ignore_ascii_case(trimmed)
            }),
        }
    }
}

fn strip_ipv6_brackets(host: &str) -> &str {
    host.strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host)
}

/// Configuration for WASI Preview 2 (`0.2.0`) host interfaces registered via
/// [`crate::add_wasi_p2_with_config_to_linker`].
#[derive(Clone, Debug)]
pub struct WasiP2Config {
    /// Capability policy governing sockets and outbound HTTP (default: [`WasiNetPolicy::DenyAll`]).
    pub net_policy: WasiNetPolicy,
    /// Maximum simultaneous open TCP/UDP sockets per linker registration (default: 64).
    pub max_sockets: usize,
    /// Maximum HTTP header count per request or response (default: 256).
    pub max_http_headers: usize,
    /// Maximum total HTTP header section size in bytes (default: 64 KiB).
    pub max_http_header_bytes: usize,
    /// Maximum HTTP request or response body size in bytes (default: 16 MiB).
    pub max_http_body_bytes: usize,
    /// Default connect timeout for TCP sockets and outbound HTTP requests (default: 10s).
    pub connect_timeout: Duration,
    /// Default read/write I/O timeout for outbound HTTP requests (default: 30s).
    pub io_timeout: Duration,
    /// Maximum simultaneous in-flight outbound HTTP requests (default: 64).
    pub max_inflight_http_requests: usize,
    /// When `true`, `wasi:cli/terminal-{stdin,stdout,stderr}` inspects the host process's stdio
    /// handles via `std::io::IsTerminal` (default: `false`, returning `None` for sandboxed/captured
    /// stdio).
    pub detect_host_terminals: bool,
    /// Explicit override for whether `wasi:cli/terminal-stdin` returns a terminal resource.
    pub terminal_stdin: Option<bool>,
    /// Explicit override for whether `wasi:cli/terminal-stdout` returns a terminal resource.
    pub terminal_stdout: Option<bool>,
    /// Explicit override for whether `wasi:cli/terminal-stderr` returns a terminal resource.
    pub terminal_stderr: Option<bool>,
    /// When `true` (used with `add_wasi_p2_with_config_async_to_linker`), blocking poll/stream
    /// operations are registered as cooperative async host imports so guest fibers suspend cleanly
    /// instead of blocking the OS thread.
    pub async_io: bool,
    /// Additional PEM-encoded root CA certificates trusted for outbound HTTPS requests (used when
    /// the optional `tls` Cargo feature is enabled).
    pub extra_tls_root_ca_pems: Vec<Vec<u8>>,
    /// Whether outbound HTTPS trusts the bundled Mozilla `webpki-roots` CA store in addition to
    /// [`Self::extra_tls_root_ca_pems`] (default: `true`, used when the optional `tls` feature is
    /// enabled).
    pub tls_use_webpki_roots: bool,
}

impl Default for WasiP2Config {
    fn default() -> Self {
        Self {
            net_policy: WasiNetPolicy::DenyAll,
            max_sockets: DEFAULT_MAX_SOCKETS,
            max_http_headers: DEFAULT_MAX_HTTP_HEADERS,
            max_http_header_bytes: DEFAULT_MAX_HTTP_HEADER_BYTES,
            max_http_body_bytes: DEFAULT_MAX_HTTP_BODY_BYTES,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            io_timeout: DEFAULT_IO_TIMEOUT,
            max_inflight_http_requests: DEFAULT_MAX_INFLIGHT_HTTP,
            detect_host_terminals: false,
            terminal_stdin: None,
            terminal_stdout: None,
            terminal_stderr: None,
            async_io: false,
            extra_tls_root_ca_pems: Vec::new(),
            tls_use_webpki_roots: true,
        }
    }
}

impl WasiP2Config {
    /// Creates a new default [`WasiP2Config`] with networking disabled (`DenyAll`).
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the network/HTTP capability policy.
    pub fn with_net_policy(mut self, policy: WasiNetPolicy) -> Self {
        self.net_policy = policy;
        self
    }

    /// Sets the maximum simultaneous open TCP/UDP socket count.
    pub fn with_max_sockets(mut self, max: usize) -> Self {
        self.max_sockets = max;
        self
    }

    /// Sets the maximum HTTP header count per request or response.
    pub fn with_max_http_headers(mut self, max: usize) -> Self {
        self.max_http_headers = max;
        self
    }

    /// Sets the maximum HTTP header block byte length.
    pub fn with_max_http_header_bytes(mut self, max: usize) -> Self {
        self.max_http_header_bytes = max;
        self
    }

    /// Sets the maximum HTTP body size in bytes.
    pub fn with_max_http_body_bytes(mut self, max: usize) -> Self {
        self.max_http_body_bytes = max;
        self
    }

    /// Sets the connect timeout for outbound TCP/HTTP operations.
    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    /// Sets the read/write I/O timeout for outbound HTTP operations.
    pub fn with_io_timeout(mut self, timeout: Duration) -> Self {
        self.io_timeout = timeout;
        self
    }

    /// Sets the maximum simultaneous in-flight outbound HTTP requests.
    pub fn with_max_inflight_http_requests(mut self, max: usize) -> Self {
        self.max_inflight_http_requests = max;
        self
    }

    /// Enables or disables live host TTY inspection via `std::io::IsTerminal`.
    pub fn with_host_terminal_detection(mut self, enable: bool) -> Self {
        self.detect_host_terminals = enable;
        self
    }

    /// Sets explicit terminal availability overrides for `(stdin, stdout, stderr)`.
    pub fn with_terminal_overrides(
        mut self,
        stdin: Option<bool>,
        stdout: Option<bool>,
        stderr: Option<bool>,
    ) -> Self {
        self.terminal_stdin = stdin;
        self.terminal_stdout = stdout;
        self.terminal_stderr = stderr;
        self
    }

    /// Enables or disables cooperative async I/O registration for `wasi:io/poll` and blocking
    /// streams.
    pub fn with_async_io(mut self, async_io: bool) -> Self {
        self.async_io = async_io;
        self
    }

    /// Appends a PEM-encoded root CA certificate to trust for outbound HTTPS connections (when
    /// built with `--features tls`).
    pub fn allow_tls_root_ca_pem(&mut self, pem: impl Into<Vec<u8>>) -> &mut Self {
        self.extra_tls_root_ca_pems.push(pem.into());
        self
    }

    /// Consuming builder variant of [`Self::allow_tls_root_ca_pem`].
    pub fn with_tls_root_ca_pem(mut self, pem: impl Into<Vec<u8>>) -> Self {
        self.extra_tls_root_ca_pems.push(pem.into());
        self
    }

    /// Enables or disables trusting the bundled Mozilla `webpki-roots` CA store for outbound
    /// HTTPS connections (default: `true`, when built with `--features tls`).
    pub fn tls_use_webpki_roots(&mut self, enabled: bool) -> &mut Self {
        self.tls_use_webpki_roots = enabled;
        self
    }

    /// Consuming builder variant of [`Self::tls_use_webpki_roots`].
    pub fn with_tls_use_webpki_roots(mut self, enabled: bool) -> Self {
        self.tls_use_webpki_roots = enabled;
        self
    }
}

// -----------------------------------------------------------------------------
// Socket Quota & Shared Async-Aware State Primitives
// -----------------------------------------------------------------------------

#[derive(Clone)]
pub(crate) struct SocketQuota {
    active: Arc<AtomicUsize>,
    max: usize,
}

impl SocketQuota {
    pub(crate) fn new(max: usize) -> Self {
        Self {
            active: Arc::new(AtomicUsize::new(0)),
            max,
        }
    }

    pub(crate) fn try_acquire(&self) -> std::result::Result<SocketSlotGuard, NetErrorCode> {
        loop {
            let cur = self.active.load(Ordering::Acquire);
            if cur >= self.max {
                return Err(NetErrorCode::NewSocketLimit);
            }
            if self
                .active
                .compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return Ok(SocketSlotGuard {
                    active: Arc::clone(&self.active),
                });
            }
        }
    }
}

pub(crate) struct SocketSlotGuard {
    active: Arc<AtomicUsize>,
}

impl Drop for SocketSlotGuard {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Default)]
struct TcpOutputBuf {
    pending: VecDeque<u8>,
    flushing: bool,
    sticky_err: Option<io::ErrorKind>,
}

/// Shared nonblocking `TcpStream` refcounted across a `tcp-socket`, its derived `input-stream`,
/// `output-stream`, and `pollable` handles.
///
/// Lock ordering: ALWAYS lock `out` before `stream` (never `stream` before `out`).
pub(crate) struct SharedTcpStream {
    out: Mutex<TcpOutputBuf>,
    stream: Mutex<TcpStream>,
    read_closed: AtomicBool,
    write_closed: AtomicBool,
    _slot: Option<Arc<SocketSlotGuard>>,
}

impl SharedTcpStream {
    pub(crate) fn new(stream: TcpStream, slot: Option<Arc<SocketSlotGuard>>) -> Arc<Self> {
        Arc::new(Self {
            out: Mutex::new(TcpOutputBuf::default()),
            stream: Mutex::new(stream),
            read_closed: AtomicBool::new(false),
            write_closed: AtomicBool::new(false),
            _slot: slot,
        })
    }

    fn drain_out_locked(&self, out: &mut TcpOutputBuf) -> io::Result<usize> {
        if let Some(kind) = out.sticky_err {
            return Err(io::Error::from(kind));
        }
        if out.pending.is_empty() {
            out.flushing = false;
            return Ok(0);
        }
        let mut guard = self
            .stream
            .lock()
            .map_err(|_| io::Error::other("tcp stream lock poisoned"))?;
        while !out.pending.is_empty() {
            let (front, _) = out.pending.as_slices();
            match guard.write(front) {
                Ok(0) => {
                    self.write_closed.store(true, Ordering::Release);
                    out.pending.clear();
                    out.flushing = false;
                    return Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "tcp write returned 0",
                    ));
                }
                Ok(n) => {
                    out.pending.drain(..n);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    if matches!(
                        e.kind(),
                        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                    ) {
                        self.write_closed.store(true, Ordering::Release);
                        out.pending.clear();
                        out.flushing = false;
                    } else {
                        out.sticky_err = Some(e.kind());
                    }
                    return Err(e);
                }
            }
        }
        if out.pending.is_empty() {
            out.flushing = false;
        }
        Ok(out.pending.len())
    }

    pub(crate) fn is_read_ready(&self) -> bool {
        if self.read_closed.load(Ordering::Acquire) {
            return true;
        }
        let Ok(guard) = self.stream.lock() else {
            return true;
        };
        let mut probe = [0u8; 1];
        match guard.peek(&mut probe) {
            Ok(_) => true,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => false,
            Err(_) => true,
        }
    }

    pub(crate) fn is_write_ready(&self) -> bool {
        if self.write_closed.load(Ordering::Acquire) {
            return true;
        }
        let Ok(mut out) = self.out.lock() else {
            return true;
        };
        if self.drain_out_locked(&mut out).is_err() {
            return true;
        }
        if out.flushing {
            out.pending.is_empty()
        } else {
            out.pending.len() < TCP_OUTPUT_BUF_MAX
        }
    }

    pub(crate) fn check_write(&self) -> io::Result<u64> {
        if self.write_closed.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "stream closed"));
        }
        let mut out = self
            .out
            .lock()
            .map_err(|_| io::Error::other("tcp output buffer lock poisoned"))?;
        let remaining = self.drain_out_locked(&mut out)?;
        if out.flushing {
            Ok(0)
        } else {
            Ok(TCP_OUTPUT_BUF_MAX.saturating_sub(remaining) as u64)
        }
    }

    pub(crate) fn read_nonblocking(&self, max_len: usize) -> io::Result<Option<Vec<u8>>> {
        if self.read_closed.load(Ordering::Acquire) {
            return Ok(None);
        }
        if max_len == 0 {
            return Ok(Some(Vec::new()));
        }
        let mut guard = self
            .stream
            .lock()
            .map_err(|_| io::Error::other("tcp stream lock poisoned"))?;
        let mut buf = vec![0u8; max_len];
        match guard.read(&mut buf) {
            Ok(0) => {
                self.read_closed.store(true, Ordering::Release);
                Ok(None)
            }
            Ok(n) => {
                buf.truncate(n);
                Ok(Some(buf))
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(Some(Vec::new())),
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::ConnectionReset
                        | io::ErrorKind::BrokenPipe
                        | io::ErrorKind::UnexpectedEof
                ) =>
            {
                self.read_closed.store(true, Ordering::Release);
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    pub(crate) fn write_nonblocking(&self, data: &[u8]) -> io::Result<()> {
        if self.write_closed.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "stream closed"));
        }
        if data.is_empty() {
            return Ok(());
        }
        let mut out = self
            .out
            .lock()
            .map_err(|_| io::Error::other("tcp output buffer lock poisoned"))?;
        if let Some(kind) = out.sticky_err {
            return Err(io::Error::from(kind));
        }
        out.pending.extend(data);
        let _ = self.drain_out_locked(&mut out)?;
        Ok(())
    }

    pub(crate) fn flush_nonblocking(&self) -> io::Result<()> {
        let _ = self.flush_step_nonblocking()?;
        Ok(())
    }

    /// Marks any queued bytes as flushing and drains as much as possible without blocking,
    /// returning the remaining buffered byte count (`0` when fully flushed).
    pub(crate) fn flush_step_nonblocking(&self) -> io::Result<usize> {
        if self.write_closed.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "stream closed"));
        }
        let mut out = self
            .out
            .lock()
            .map_err(|_| io::Error::other("tcp output buffer lock poisoned"))?;
        if !out.pending.is_empty() {
            out.flushing = true;
        }
        self.drain_out_locked(&mut out)
    }

    /// Attempts a single non-blocking direct write to the underlying socket after pending output
    /// bytes have been flushed. Returns `Ok(0)` on `WouldBlock` when `data` is non-empty, or
    /// `Err(WriteZero)` / `Err(BrokenPipe)` when the peer has closed.
    pub(crate) fn write_some_nonblocking(&self, data: &[u8]) -> io::Result<usize> {
        if self.write_closed.load(Ordering::Acquire) {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "stream closed"));
        }
        if data.is_empty() {
            return Ok(0);
        }
        let mut guard = self
            .stream
            .lock()
            .map_err(|_| io::Error::other("tcp stream lock poisoned"))?;
        loop {
            match guard.write(data) {
                Ok(0) => {
                    self.write_closed.store(true, Ordering::Release);
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "tcp write returned 0",
                    ));
                }
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(0),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    if matches!(
                        e.kind(),
                        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                    ) {
                        self.write_closed.store(true, Ordering::Release);
                    }
                    return Err(e);
                }
            }
        }
    }

    pub(crate) fn handle_key(&self) -> io::Result<IoHandleKey> {
        let guard = self
            .stream
            .lock()
            .map_err(|_| io::Error::other("tcp stream lock poisoned"))?;
        Ok(IoHandleKey::from_tcp_stream(&guard))
    }

    pub(crate) fn register_with_current_reactor(
        &self,
        interest: ReactorInterest,
        cx: &Context<'_>,
    ) -> Option<io::Result<ReactorIoGuard>> {
        let guard = self.stream.lock().ok()?;
        register_current_tcp_stream(&guard, interest, cx)
    }

    pub(crate) fn register_in_reactor(
        &self,
        reactor: &OsReactor,
        token: ReactorToken,
        interest: ReactorInterest,
    ) -> io::Result<()> {
        let guard = self
            .stream
            .lock()
            .map_err(|_| io::Error::other("tcp stream lock poisoned"))?;
        reactor.register_tcp_stream(&guard, token, interest)
    }

    pub(crate) fn wait_io_blocking(
        &self,
        interest: ReactorInterest,
        timeout: Option<Duration>,
    ) -> io::Result<bool> {
        let reactor = OsReactor::new()?;
        let token = ReactorToken(1);
        {
            let guard = self
                .stream
                .lock()
                .map_err(|_| io::Error::other("tcp stream lock poisoned"))?;
            reactor.register_tcp_stream(&guard, token, interest)?;
        }
        let mut events = Vec::with_capacity(4);
        let res = reactor.poll(&mut events, timeout);
        let _ = reactor.deregister_token(token);
        Ok(res? > 0)
    }

    pub(crate) fn flush_blocking(&self, timeout: Duration) -> io::Result<()> {
        let start = std::time::Instant::now();
        let mut reactor: Option<OsReactor> = None;
        let token = ReactorToken(1);
        loop {
            if self.write_closed.load(Ordering::Acquire) {
                if let Some(r) = &reactor {
                    let _ = r.deregister_token(token);
                }
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "stream closed"));
            }
            let remaining = {
                let mut out = self
                    .out
                    .lock()
                    .map_err(|_| io::Error::other("tcp output buffer lock poisoned"))?;
                if !out.pending.is_empty() {
                    out.flushing = true;
                }
                self.drain_out_locked(&mut out)?
            };
            if remaining == 0 {
                if let Some(r) = &reactor {
                    let _ = r.deregister_token(token);
                }
                return Ok(());
            }
            let elapsed = start.elapsed();
            if elapsed >= timeout {
                if let Some(r) = &reactor {
                    let _ = r.deregister_token(token);
                }
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "tcp flush timed out",
                ));
            }
            let wait = timeout.saturating_sub(elapsed);
            let r = match reactor.as_ref() {
                Some(r) => r,
                None => {
                    let new_r = OsReactor::new()?;
                    {
                        let guard = self
                            .stream
                            .lock()
                            .map_err(|_| io::Error::other("tcp stream lock poisoned"))?;
                        new_r.register_tcp_stream(&guard, token, ReactorInterest::WRITABLE)?;
                    }
                    reactor.insert(new_r)
                }
            };
            let mut events = Vec::with_capacity(4);
            let _ = r.poll(&mut events, Some(wait));
        }
    }

    pub(crate) fn write_all_blocking(&self, mut data: &[u8], timeout: Duration) -> io::Result<()> {
        let start = std::time::Instant::now();
        self.flush_blocking(timeout)?;
        let mut reactor: Option<OsReactor> = None;
        let token = ReactorToken(1);
        while !data.is_empty() {
            if self.write_closed.load(Ordering::Acquire) {
                if let Some(r) = &reactor {
                    let _ = r.deregister_token(token);
                }
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "stream closed"));
            }
            let n = {
                let mut guard = self
                    .stream
                    .lock()
                    .map_err(|_| io::Error::other("tcp stream lock poisoned"))?;
                match guard.write(data) {
                    Ok(0) => {
                        self.write_closed.store(true, Ordering::Release);
                        drop(guard);
                        if let Some(r) = &reactor {
                            let _ = r.deregister_token(token);
                        }
                        return Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "tcp write returned 0",
                        ));
                    }
                    Ok(n) => Some(n),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => None,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        if matches!(
                            e.kind(),
                            io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                        ) {
                            self.write_closed.store(true, Ordering::Release);
                        }
                        drop(guard);
                        if let Some(r) = &reactor {
                            let _ = r.deregister_token(token);
                        }
                        return Err(e);
                    }
                }
            };
            if let Some(n) = n {
                data = &data[n..];
            } else {
                let elapsed = start.elapsed();
                if elapsed >= timeout {
                    if let Some(r) = &reactor {
                        let _ = r.deregister_token(token);
                    }
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "tcp write timed out",
                    ));
                }
                let wait = timeout.saturating_sub(elapsed);
                let r = match reactor.as_ref() {
                    Some(r) => r,
                    None => {
                        let new_r = OsReactor::new()?;
                        {
                            let guard = self
                                .stream
                                .lock()
                                .map_err(|_| io::Error::other("tcp stream lock poisoned"))?;
                            new_r.register_tcp_stream(&guard, token, ReactorInterest::WRITABLE)?;
                        }
                        reactor.insert(new_r)
                    }
                };
                let mut events = Vec::with_capacity(4);
                let _ = r.poll(&mut events, Some(wait));
            }
        }
        if let Some(r) = &reactor {
            let _ = r.deregister_token(token);
        }
        Ok(())
    }

    pub(crate) fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        if matches!(how, Shutdown::Write | Shutdown::Both)
            && let Ok(mut out) = self.out.lock()
        {
            let _ = self.drain_out_locked(&mut out);
        }
        match how {
            Shutdown::Read => self.read_closed.store(true, Ordering::Release),
            Shutdown::Write => self.write_closed.store(true, Ordering::Release),
            Shutdown::Both => {
                self.read_closed.store(true, Ordering::Release);
                self.write_closed.store(true, Ordering::Release);
            }
        }
        let guard = self
            .stream
            .lock()
            .map_err(|_| io::Error::other("tcp stream lock poisoned"))?;
        guard.shutdown(how)
    }

    pub(crate) fn is_read_closed(&self) -> bool {
        self.read_closed.load(Ordering::Acquire)
    }

    pub(crate) fn is_write_closed(&self) -> bool {
        self.write_closed.load(Ordering::Acquire)
    }
}

pub(crate) struct PendingTcpConnect {
    done: AtomicBool,
    result: Mutex<Option<std::result::Result<TcpStream, NetErrorCode>>>,
    wakers: Mutex<Vec<Waker>>,
    cvar: Condvar,
}

impl PendingTcpConnect {
    fn start(addr: SocketAddr, timeout: Duration) -> Arc<Self> {
        let pending = Arc::new(Self {
            done: AtomicBool::new(false),
            result: Mutex::new(None),
            wakers: Mutex::new(Vec::new()),
            cvar: Condvar::new(),
        });
        let worker = Arc::clone(&pending);
        thread::spawn(move || {
            let outcome = match TcpStream::connect_timeout(&addr, timeout) {
                Ok(stream) => {
                    if let Err(e) = stream.set_nonblocking(true) {
                        Err(io_err_to_net_error(&e))
                    } else {
                        Ok(stream)
                    }
                }
                Err(e) => Err(io_err_to_net_error(&e)),
            };
            {
                let mut guard = worker.result.lock().unwrap_or_else(|e| e.into_inner());
                *guard = Some(outcome);
                worker.done.store(true, Ordering::Release);
                worker.cvar.notify_all();
            }
            let wakers = {
                let mut wg = worker.wakers.lock().unwrap_or_else(|e| e.into_inner());
                std::mem::take(&mut *wg)
            };
            for w in wakers {
                w.wake();
            }
        });
        pending
    }

    pub(crate) fn is_ready(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }

    pub(crate) fn register_waker(&self, waker: &Waker) {
        if self.is_ready() {
            waker.wake_by_ref();
            return;
        }
        let mut wg = self.wakers.lock().unwrap_or_else(|e| e.into_inner());
        if self.is_ready() {
            drop(wg);
            waker.wake_by_ref();
        } else {
            wg.push(waker.clone());
        }
    }

    pub(crate) fn wait_blocking(&self) {
        let mut guard = self.result.lock().unwrap_or_else(|e| e.into_inner());
        while !self.done.load(Ordering::Acquire) {
            guard = self.cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn take_result(&self) -> Option<std::result::Result<TcpStream, NetErrorCode>> {
        if !self.done.load(Ordering::Acquire) {
            return None;
        }
        let mut guard = self.result.lock().unwrap_or_else(|e| e.into_inner());
        guard.take()
    }
}

pub(crate) enum TcpState {
    Unbound,
    BindInProgress {
        result: Option<std::result::Result<SocketAddr, NetErrorCode>>,
        requested_explicit: bool,
    },
    Bound {
        local_addr: SocketAddr,
        requested_explicit: bool,
    },
    ListenInProgress {
        result: Option<std::result::Result<TcpListener, NetErrorCode>>,
        local_addr: SocketAddr,
        requested_explicit: bool,
    },
    Listening {
        listener: TcpListener,
        local_addr: SocketAddr,
        pending_accept: Option<(TcpStream, SocketAddr)>,
    },
    ConnectInProgress {
        remote_addr: SocketAddr,
        pending: Arc<PendingTcpConnect>,
    },
    Connected {
        stream: Arc<SharedTcpStream>,
        local_addr: SocketAddr,
        remote_addr: SocketAddr,
    },
    Closed,
}

/// Mutable state backing a WASI Preview 2 `tcp-socket` resource.
pub(crate) struct TcpSocketState {
    family: IpAddressFamily,
    state: TcpState,
    slot: Option<Arc<SocketSlotGuard>>,
    keep_alive_enabled: bool,
    keep_alive_idle_ns: u64,
    keep_alive_interval_ns: u64,
    keep_alive_count: u32,
    hop_limit: u8,
    recv_buf_size: u64,
    send_buf_size: u64,
    listen_backlog: u64,
}

impl TcpSocketState {
    fn new(family: IpAddressFamily, slot: SocketSlotGuard) -> Self {
        Self::new_with_shared_slot(family, Arc::new(slot))
    }

    fn new_with_shared_slot(family: IpAddressFamily, slot: Arc<SocketSlotGuard>) -> Self {
        Self {
            family,
            state: TcpState::Unbound,
            slot: Some(slot),
            keep_alive_enabled: false,
            keep_alive_idle_ns: 7_200_000_000_000,
            keep_alive_interval_ns: 75_000_000_000,
            keep_alive_count: 9,
            hop_limit: 64,
            recv_buf_size: 65_536,
            send_buf_size: 65_536,
            listen_backlog: 128,
        }
    }

    pub(crate) fn is_ready(&mut self) -> bool {
        match &mut self.state {
            TcpState::Unbound
            | TcpState::BindInProgress { .. }
            | TcpState::Bound { .. }
            | TcpState::ListenInProgress { .. }
            | TcpState::Connected { .. }
            | TcpState::Closed => true,
            TcpState::ConnectInProgress { pending, .. } => pending.is_ready(),
            TcpState::Listening {
                listener,
                pending_accept,
                ..
            } => {
                if pending_accept.is_some() {
                    return true;
                }
                match listener.accept() {
                    Ok((stream, peer)) => {
                        let _ = stream.set_nonblocking(true);
                        *pending_accept = Some((stream, peer));
                        true
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => false,
                    Err(_) => true,
                }
            }
        }
    }

    pub(crate) fn pending_connect(&self) -> Option<Arc<PendingTcpConnect>> {
        match &self.state {
            TcpState::ConnectInProgress { pending, .. } => Some(Arc::clone(pending)),
            _ => None,
        }
    }

    pub(crate) fn listener_handle_key(&self) -> Option<IoHandleKey> {
        match &self.state {
            TcpState::Listening { listener, .. } => Some(IoHandleKey::from_tcp_listener(listener)),
            _ => None,
        }
    }

    pub(crate) fn register_with_current_reactor(
        &self,
        cx: &Context<'_>,
    ) -> Option<io::Result<ReactorIoGuard>> {
        match &self.state {
            TcpState::Listening { listener, .. } => {
                register_current_tcp_listener(listener, ReactorInterest::READABLE, cx)
            }
            _ => None,
        }
    }

    pub(crate) fn register_in_reactor(
        &self,
        reactor: &OsReactor,
        token: ReactorToken,
    ) -> io::Result<bool> {
        match &self.state {
            TcpState::Listening { listener, .. } => {
                reactor.register_tcp_listener(listener, token, ReactorInterest::READABLE)?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }
}

#[allow(dead_code)]
pub(crate) enum UdpState {
    Unbound,
    BindInProgress {
        result: Option<std::result::Result<(UdpSocket, SocketAddr), NetErrorCode>>,
    },
    Bound {
        socket: Option<UdpSocket>,
        local_addr: SocketAddr,
        connected_remote: Option<SocketAddr>,
    },
    Closed,
}

/// Mutable state backing a WASI Preview 2 `udp-socket` resource and its derived datagram streams.
pub(crate) struct UdpSocketState {
    family: IpAddressFamily,
    state: UdpState,
    stream_generation: u64,
    _slot: Option<SocketSlotGuard>,
    hop_limit: u8,
    recv_buf_size: u64,
    send_buf_size: u64,
}

struct UdpIncomingStreamHandle {
    socket: Arc<Mutex<UdpSocketState>>,
    generation: u64,
}

struct UdpOutgoingStreamHandle {
    socket: Arc<Mutex<UdpSocketState>>,
    generation: u64,
    send_permit: u64,
}

impl UdpSocketState {
    fn new(family: IpAddressFamily, slot: SocketSlotGuard) -> Self {
        Self {
            family,
            state: UdpState::Unbound,
            stream_generation: 0,
            _slot: Some(slot),
            hop_limit: 64,
            recv_buf_size: 65_536,
            send_buf_size: 65_536,
        }
    }

    pub(crate) fn is_incoming_ready(&self, generation: u64) -> bool {
        if self.stream_generation != generation {
            return true;
        }
        match &self.state {
            UdpState::Bound {
                socket: Some(socket),
                ..
            } => {
                let mut probe = [0u8; 1];
                match socket.peek(&mut probe) {
                    Ok(_) => true,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => false,
                    Err(_) => true,
                }
            }
            _ => true,
        }
    }

    pub(crate) fn incoming_handle_key(&self, generation: u64) -> Option<IoHandleKey> {
        if self.stream_generation != generation {
            return None;
        }
        match &self.state {
            UdpState::Bound {
                socket: Some(socket),
                ..
            } => Some(IoHandleKey::from_udp_socket(socket)),
            _ => None,
        }
    }

    pub(crate) fn register_incoming_with_current_reactor(
        &self,
        generation: u64,
        cx: &Context<'_>,
    ) -> Option<io::Result<ReactorIoGuard>> {
        if self.stream_generation != generation {
            return None;
        }
        match &self.state {
            UdpState::Bound {
                socket: Some(socket),
                ..
            } => register_current_udp_socket(socket, ReactorInterest::READABLE, cx),
            _ => None,
        }
    }

    pub(crate) fn register_in_reactor(
        &self,
        generation: u64,
        reactor: &OsReactor,
        token: ReactorToken,
    ) -> io::Result<bool> {
        if self.stream_generation != generation {
            return Ok(false);
        }
        match &self.state {
            UdpState::Bound {
                socket: Some(socket),
                ..
            } => {
                reactor.register_udp_socket(socket, token, ReactorInterest::READABLE)?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }
}

/// Asynchronous DNS resolution stream backing `wasi:sockets/ip-name-lookup@0.2.0`.
pub(crate) struct ResolveStreamState {
    done: AtomicBool,
    outcome: Mutex<Option<std::result::Result<VecDeque<IpAddr>, NetErrorCode>>>,
    wakers: Mutex<Vec<Waker>>,
    cvar: Condvar,
}

impl ResolveStreamState {
    fn start(name: String, policy: WasiNetPolicy) -> Arc<Self> {
        let state = Arc::new(Self {
            done: AtomicBool::new(false),
            outcome: Mutex::new(None),
            wakers: Mutex::new(Vec::new()),
            cvar: Condvar::new(),
        });
        let worker = Arc::clone(&state);
        thread::spawn(move || {
            let res = resolve_host_sync(&name, &policy);
            {
                let mut guard = worker.outcome.lock().unwrap_or_else(|e| e.into_inner());
                *guard = Some(res);
                worker.done.store(true, Ordering::Release);
                worker.cvar.notify_all();
            }
            let wakers = {
                let mut wg = worker.wakers.lock().unwrap_or_else(|e| e.into_inner());
                std::mem::take(&mut *wg)
            };
            for w in wakers {
                w.wake();
            }
        });
        state
    }

    pub(crate) fn is_ready(&self) -> bool {
        self.done.load(Ordering::Acquire)
    }

    pub(crate) fn register_waker(&self, waker: &Waker) {
        if self.is_ready() {
            waker.wake_by_ref();
            return;
        }
        let mut wg = self.wakers.lock().unwrap_or_else(|e| e.into_inner());
        if self.is_ready() {
            drop(wg);
            waker.wake_by_ref();
        } else {
            wg.push(waker.clone());
        }
    }

    pub(crate) fn wait_blocking(&self) {
        let mut guard = self.outcome.lock().unwrap_or_else(|e| e.into_inner());
        while !self.done.load(Ordering::Acquire) {
            guard = self.cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn next_address(&self) -> std::result::Result<Option<IpAddr>, NetErrorCode> {
        if !self.done.load(Ordering::Acquire) {
            return Err(NetErrorCode::WouldBlock);
        }
        let mut guard = self.outcome.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_mut() {
            Some(Ok(queue)) => Ok(queue.pop_front()),
            Some(Err(code)) => Err(*code),
            None => Ok(None),
        }
    }
}

fn resolve_host_sync(
    name: &str,
    policy: &WasiNetPolicy,
) -> std::result::Result<VecDeque<IpAddr>, NetErrorCode> {
    if !policy.permits_hostname(name) {
        return Err(NetErrorCode::AccessDenied);
    }
    if let Ok(ip) = strip_ipv6_brackets(name).parse::<IpAddr>() {
        if matches!(policy, WasiNetPolicy::AllowLoopbackOnly) && !WasiNetPolicy::is_loopback_ip(ip)
        {
            return Err(NetErrorCode::AccessDenied);
        }
        let mut q = VecDeque::new();
        q.push_back(ip);
        return Ok(q);
    }
    let addrs = (name, 0u16)
        .to_socket_addrs()
        .map_err(|_| NetErrorCode::NameUnresolvable)?;
    let mut out = VecDeque::new();
    for sa in addrs {
        let ip = sa.ip();
        if matches!(policy, WasiNetPolicy::AllowLoopbackOnly) && !WasiNetPolicy::is_loopback_ip(ip)
        {
            continue;
        }
        if !out.contains(&ip) {
            out.push_back(ip);
        }
    }
    if out.is_empty() {
        return Err(NetErrorCode::NameUnresolvable);
    }
    Ok(out)
}

struct NetworkResource;

// -----------------------------------------------------------------------------
// WASI Sockets 0.2.0 Types & Conversions
// -----------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IpAddressFamily {
    Ipv4,
    Ipv6,
}

impl IpAddressFamily {
    fn matches_addr(self, addr: SocketAddr) -> bool {
        matches!(
            (self, addr),
            (Self::Ipv4, SocketAddr::V4(_)) | (Self::Ipv6, SocketAddr::V6(_))
        )
    }

    fn to_val(self) -> ComponentVal {
        match self {
            Self::Ipv4 => ComponentVal::enum_val(0, "ipv4"),
            Self::Ipv6 => ComponentVal::enum_val(1, "ipv6"),
        }
    }

    fn from_val(v: Option<&ComponentVal>) -> Result<Self> {
        match v {
            Some(ComponentVal::Enum {
                discriminant: 0, ..
            }) => Ok(Self::Ipv4),
            Some(ComponentVal::Enum {
                discriminant: 1, ..
            }) => Ok(Self::Ipv6),
            _ => Err(component_err(ComponentError::canon(
                "expected ip-address-family enum",
            ))),
        }
    }
}

/// WASI `wasi:sockets/network@0.2.0::error-code` discriminant values (exact 0.2.0 order).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum NetErrorCode {
    Unknown = 0,
    AccessDenied = 1,
    NotSupported = 2,
    InvalidArgument = 3,
    OutOfMemory = 4,
    Timeout = 5,
    ConcurrencyConflict = 6,
    NotInProgress = 7,
    WouldBlock = 8,
    InvalidState = 9,
    NewSocketLimit = 10,
    AddressNotBindable = 11,
    AddressInUse = 12,
    RemoteUnreachable = 13,
    ConnectionRefused = 14,
    ConnectionReset = 15,
    ConnectionAborted = 16,
    DatagramTooLarge = 17,
    NameUnresolvable = 18,
    TemporaryResolverFailure = 19,
    PermanentResolverFailure = 20,
}

impl NetErrorCode {
    fn to_val(self) -> ComponentVal {
        let name = match self {
            Self::Unknown => "unknown",
            Self::AccessDenied => "access-denied",
            Self::NotSupported => "not-supported",
            Self::InvalidArgument => "invalid-argument",
            Self::OutOfMemory => "out-of-memory",
            Self::Timeout => "timeout",
            Self::ConcurrencyConflict => "concurrency-conflict",
            Self::NotInProgress => "not-in-progress",
            Self::WouldBlock => "would-block",
            Self::InvalidState => "invalid-state",
            Self::NewSocketLimit => "new-socket-limit",
            Self::AddressNotBindable => "address-not-bindable",
            Self::AddressInUse => "address-in-use",
            Self::RemoteUnreachable => "remote-unreachable",
            Self::ConnectionRefused => "connection-refused",
            Self::ConnectionReset => "connection-reset",
            Self::ConnectionAborted => "connection-aborted",
            Self::DatagramTooLarge => "datagram-too-large",
            Self::NameUnresolvable => "name-unresolvable",
            Self::TemporaryResolverFailure => "temporary-resolver-failure",
            Self::PermanentResolverFailure => "permanent-resolver-failure",
        };
        ComponentVal::enum_val(self as u32, name)
    }
}

fn io_err_to_net_error(err: &io::Error) -> NetErrorCode {
    match err.kind() {
        io::ErrorKind::PermissionDenied => NetErrorCode::AccessDenied,
        io::ErrorKind::AddrInUse => NetErrorCode::AddressInUse,
        io::ErrorKind::AddrNotAvailable => NetErrorCode::AddressNotBindable,
        io::ErrorKind::ConnectionRefused => NetErrorCode::ConnectionRefused,
        io::ErrorKind::ConnectionReset => NetErrorCode::ConnectionReset,
        io::ErrorKind::ConnectionAborted => NetErrorCode::ConnectionAborted,
        io::ErrorKind::WouldBlock => NetErrorCode::WouldBlock,
        io::ErrorKind::TimedOut => NetErrorCode::Timeout,
        io::ErrorKind::InvalidInput => NetErrorCode::InvalidArgument,
        io::ErrorKind::Unsupported => NetErrorCode::NotSupported,
        io::ErrorKind::OutOfMemory => NetErrorCode::OutOfMemory,
        _ => NetErrorCode::Unknown,
    }
}

pub(crate) fn net_error_code_type() -> ValType {
    ValType::Enum(vec![
        "unknown".into(),
        "access-denied".into(),
        "not-supported".into(),
        "invalid-argument".into(),
        "out-of-memory".into(),
        "timeout".into(),
        "concurrency-conflict".into(),
        "not-in-progress".into(),
        "would-block".into(),
        "invalid-state".into(),
        "new-socket-limit".into(),
        "address-not-bindable".into(),
        "address-in-use".into(),
        "remote-unreachable".into(),
        "connection-refused".into(),
        "connection-reset".into(),
        "connection-aborted".into(),
        "datagram-too-large".into(),
        "name-unresolvable".into(),
        "temporary-resolver-failure".into(),
        "permanent-resolver-failure".into(),
    ])
}

fn ip_address_family_type() -> ValType {
    ValType::Enum(vec!["ipv4".into(), "ipv6".into()])
}

fn ipv4_address_type() -> ValType {
    ValType::Tuple(vec![ValType::U8, ValType::U8, ValType::U8, ValType::U8])
}

fn ipv6_address_type() -> ValType {
    ValType::Tuple(vec![
        ValType::U16,
        ValType::U16,
        ValType::U16,
        ValType::U16,
        ValType::U16,
        ValType::U16,
        ValType::U16,
        ValType::U16,
    ])
}

fn ip_address_type() -> ValType {
    ValType::Variant(vec![
        VariantCase {
            name: "ipv4".into(),
            ty: Some(ipv4_address_type()),
        },
        VariantCase {
            name: "ipv6".into(),
            ty: Some(ipv6_address_type()),
        },
    ])
}

fn ipv4_socket_address_type() -> ValType {
    ValType::Record(vec![
        ("port".into(), ValType::U16),
        ("address".into(), ipv4_address_type()),
    ])
}

fn ipv6_socket_address_type() -> ValType {
    ValType::Record(vec![
        ("port".into(), ValType::U16),
        ("flow-info".into(), ValType::U32),
        ("address".into(), ipv6_address_type()),
        ("scope-id".into(), ValType::U32),
    ])
}

fn ip_socket_address_type() -> ValType {
    ValType::Variant(vec![
        VariantCase {
            name: "ipv4".into(),
            ty: Some(ipv4_socket_address_type()),
        },
        VariantCase {
            name: "ipv6".into(),
            ty: Some(ipv6_socket_address_type()),
        },
    ])
}

fn shutdown_type_enum() -> ValType {
    ValType::Enum(vec!["receive".into(), "send".into(), "both".into()])
}

fn incoming_datagram_type() -> ValType {
    ValType::Record(vec![
        ("data".into(), ValType::list(ValType::U8)),
        ("remote-address".into(), ip_socket_address_type()),
    ])
}

fn outgoing_datagram_type() -> ValType {
    ValType::Record(vec![
        ("data".into(), ValType::list(ValType::U8)),
        (
            "remote-address".into(),
            ValType::option(ip_socket_address_type()),
        ),
    ])
}

fn ip_to_val(ip: IpAddr) -> ComponentVal {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            ComponentVal::variant(
                0,
                "ipv4",
                Some(ComponentVal::Tuple(vec![
                    ComponentVal::U8(o[0]),
                    ComponentVal::U8(o[1]),
                    ComponentVal::U8(o[2]),
                    ComponentVal::U8(o[3]),
                ])),
            )
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            ComponentVal::variant(
                1,
                "ipv6",
                Some(ComponentVal::Tuple(
                    s.into_iter().map(ComponentVal::U16).collect(),
                )),
            )
        }
    }
}

fn socket_addr_to_val(addr: SocketAddr) -> ComponentVal {
    match addr {
        SocketAddr::V4(v4) => {
            let o = v4.ip().octets();
            ComponentVal::variant(
                0,
                "ipv4",
                Some(ComponentVal::Record(vec![
                    ("port".into(), ComponentVal::U16(v4.port())),
                    (
                        "address".into(),
                        ComponentVal::Tuple(vec![
                            ComponentVal::U8(o[0]),
                            ComponentVal::U8(o[1]),
                            ComponentVal::U8(o[2]),
                            ComponentVal::U8(o[3]),
                        ]),
                    ),
                ])),
            )
        }
        SocketAddr::V6(v6) => {
            let s = v6.ip().segments();
            ComponentVal::variant(
                1,
                "ipv6",
                Some(ComponentVal::Record(vec![
                    ("port".into(), ComponentVal::U16(v6.port())),
                    ("flow-info".into(), ComponentVal::U32(v6.flowinfo())),
                    (
                        "address".into(),
                        ComponentVal::Tuple(s.into_iter().map(ComponentVal::U16).collect()),
                    ),
                    ("scope-id".into(), ComponentVal::U32(v6.scope_id())),
                ])),
            )
        }
    }
}

fn val_to_socket_addr(val: Option<&ComponentVal>) -> Result<SocketAddr> {
    let Some(ComponentVal::Variant {
        discriminant,
        payload: Some(payload),
        ..
    }) = val
    else {
        return Err(component_err(ComponentError::canon(
            "expected ip-socket-address variant",
        )));
    };
    match discriminant {
        0 => {
            let ComponentVal::Record(fields) = payload.as_ref() else {
                return Err(component_err(ComponentError::canon(
                    "expected ipv4-socket-address record",
                )));
            };
            let Some((_, ComponentVal::U16(port))) = fields.first() else {
                return Err(component_err(ComponentError::canon("expected u16 port")));
            };
            let Some((_, ComponentVal::Tuple(octs))) = fields.get(1) else {
                return Err(component_err(ComponentError::canon(
                    "expected ipv4 tuple<u8,u8,u8,u8>",
                )));
            };
            if octs.len() != 4 {
                return Err(component_err(ComponentError::canon(
                    "ipv4 address must have 4 octets",
                )));
            }
            let b = |i: usize| match octs[i] {
                ComponentVal::U8(v) => Ok(v),
                _ => Err(component_err(ComponentError::canon("expected u8 octet"))),
            };
            let ip = Ipv4Addr::new(b(0)?, b(1)?, b(2)?, b(3)?);
            Ok(SocketAddr::from((ip, *port)))
        }
        1 => {
            let ComponentVal::Record(fields) = payload.as_ref() else {
                return Err(component_err(ComponentError::canon(
                    "expected ipv6-socket-address record",
                )));
            };
            let Some((_, ComponentVal::U16(port))) = fields.first() else {
                return Err(component_err(ComponentError::canon("expected u16 port")));
            };
            let Some((_, ComponentVal::U32(flow))) = fields.get(1) else {
                return Err(component_err(ComponentError::canon(
                    "expected u32 flow-info",
                )));
            };
            let Some((_, ComponentVal::Tuple(segs))) = fields.get(2) else {
                return Err(component_err(ComponentError::canon(
                    "expected ipv6 tuple<u16 x 8>",
                )));
            };
            let Some((_, ComponentVal::U32(scope))) = fields.get(3) else {
                return Err(component_err(ComponentError::canon(
                    "expected u32 scope-id",
                )));
            };
            if segs.len() != 8 {
                return Err(component_err(ComponentError::canon(
                    "ipv6 address must have 8 segments",
                )));
            }
            let s = |i: usize| match segs[i] {
                ComponentVal::U16(v) => Ok(v),
                _ => Err(component_err(ComponentError::canon("expected u16 segment"))),
            };
            let ip = Ipv6Addr::new(s(0)?, s(1)?, s(2)?, s(3)?, s(4)?, s(5)?, s(6)?, s(7)?);
            Ok(SocketAddr::V6(std::net::SocketAddrV6::new(
                ip, *port, *flow, *scope,
            )))
        }
        _ => Err(component_err(ComponentError::canon(
            "invalid ip-socket-address discriminant",
        ))),
    }
}

fn expect_handle(v: Option<&ComponentVal>) -> Result<ResourceHandle> {
    match v {
        Some(ComponentVal::Own(h) | ComponentVal::Borrow(h)) => Ok(*h),
        _ => Err(component_err(ComponentError::canon(
            "expected resource handle",
        ))),
    }
}

fn expect_u64(v: Option<&ComponentVal>) -> Result<u64> {
    match v {
        Some(ComponentVal::U64(n)) => Ok(*n),
        _ => Err(component_err(ComponentError::canon("expected u64"))),
    }
}

fn expect_u32(v: Option<&ComponentVal>) -> Result<u32> {
    match v {
        Some(ComponentVal::U32(n)) => Ok(*n),
        _ => Err(component_err(ComponentError::canon("expected u32"))),
    }
}

fn expect_u8(v: Option<&ComponentVal>) -> Result<u8> {
    match v {
        Some(ComponentVal::U8(n)) => Ok(*n),
        _ => Err(component_err(ComponentError::canon("expected u8"))),
    }
}

fn expect_bool(v: Option<&ComponentVal>) -> Result<bool> {
    match v {
        Some(ComponentVal::Bool(b)) => Ok(*b),
        _ => Err(component_err(ComponentError::canon("expected bool"))),
    }
}

fn expect_string(v: Option<&ComponentVal>) -> Result<String> {
    match v {
        Some(ComponentVal::String(s)) => Ok(s.clone()),
        _ => Err(component_err(ComponentError::canon("expected string"))),
    }
}

fn extract_bytes(v: &ComponentVal) -> Result<Vec<u8>> {
    let ComponentVal::List(items) = v else {
        return Err(component_err(ComponentError::canon("expected list<u8>")));
    };
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        match item {
            ComponentVal::U8(b) => out.push(*b),
            _ => {
                return Err(component_err(ComponentError::canon(
                    "expected u8 in list<u8>",
                )));
            }
        }
    }
    Ok(out)
}

// -----------------------------------------------------------------------------
// Registration of All 7 `wasi:sockets@0.2.0` Interfaces
// -----------------------------------------------------------------------------

/// Nominal resource type IDs allocated for `wasi:sockets@0.2.0`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct WasiSocketsTypes {
    pub network: ResourceTypeId,
    pub tcp_socket: ResourceTypeId,
    pub udp_socket: ResourceTypeId,
    pub incoming_datagram_stream: ResourceTypeId,
    pub outgoing_datagram_stream: ResourceTypeId,
    pub resolve_address_stream: ResourceTypeId,
}

impl WasiSocketsTypes {
    pub(crate) fn fresh() -> Self {
        Self {
            network: fresh_resource_type_id(),
            tcp_socket: fresh_resource_type_id(),
            udp_socket: fresh_resource_type_id(),
            incoming_datagram_stream: fresh_resource_type_id(),
            outgoing_datagram_stream: fresh_resource_type_id(),
            resolve_address_stream: fresh_resource_type_id(),
        }
    }
}

/// Registers all 7 `wasi:sockets@0.2.0` interfaces onto `linker`, reusing the shared
/// `wasi:io/{poll,streams}@0.2.0` resource types and destructors.
pub(crate) fn register_wasi_sockets<T: 'static>(
    linker: &mut NativeComponentLinker<T>,
    io_types: WasiP2Types,
    poll_dtor: &NativeResourceDestructor<T>,
    in_dtor: &NativeResourceDestructor<T>,
    out_dtor: &NativeResourceDestructor<T>,
    config: &WasiP2Config,
) -> Result<WasiSocketsTypes> {
    let st = WasiSocketsTypes::fresh();
    let quota = SocketQuota::new(config.max_sockets);
    let policy = config.net_policy.clone();
    let connect_timeout = config.connect_timeout;

    let err_ty = net_error_code_type();
    let fam_ty = ip_address_family_type();
    let ip_ty = ip_address_type();
    let sock_addr_ty = ip_socket_address_type();

    // 1. wasi:sockets/network@0.2.0
    {
        let inst = linker.instance(WASI_SOCKETS_NETWORK);
        inst.resource("network", st.network, NativeResourceDestructor::None)?;
        inst.ty("error-code", ComponentType::Val(err_ty.clone()));
        inst.ty("ip-address-family", ComponentType::Val(fam_ty.clone()));
        inst.ty("ipv4-address", ComponentType::Val(ipv4_address_type()));
        inst.ty("ipv6-address", ComponentType::Val(ipv6_address_type()));
        inst.ty("ip-address", ComponentType::Val(ip_ty.clone()));
        inst.ty(
            "ipv4-socket-address",
            ComponentType::Val(ipv4_socket_address_type()),
        );
        inst.ty(
            "ipv6-socket-address",
            ComponentType::Val(ipv6_socket_address_type()),
        );
        inst.ty(
            "ip-socket-address",
            ComponentType::Val(sock_addr_ty.clone()),
        );
    }

    // 2. wasi:sockets/instance-network@0.2.0
    {
        let inst = linker.instance(WASI_SOCKETS_INSTANCE_NETWORK);
        inst.resource("network", st.network, NativeResourceDestructor::None)?;
        let net_ty = st.network;
        inst.func(
            "instance-network",
            ComponentFuncType::new(vec![], Some(ValType::Own(net_ty))),
            move |ctx, _args| {
                let h = ctx.with_resources(|res| res.new_host_own(net_ty, NetworkResource))?;
                Ok(Some(ComponentVal::Own(h)))
            },
        )?;
    }

    // 3. wasi:sockets/tcp-create-socket@0.2.0
    {
        let inst = linker.instance(WASI_SOCKETS_TCP_CREATE_SOCKET);
        inst.resource("network", st.network, NativeResourceDestructor::None)?;
        inst.resource("tcp-socket", st.tcp_socket, NativeResourceDestructor::None)?;
        inst.ty("ip-address-family", ComponentType::Val(fam_ty.clone()));
        inst.ty("error-code", ComponentType::Val(err_ty.clone()));
        let tcp_ty = st.tcp_socket;
        let q = quota.clone();
        inst.func(
            "create-tcp-socket",
            ComponentFuncType::new(
                vec![("address-family".into(), fam_ty.clone())],
                Some(ValType::result(
                    Some(ValType::Own(tcp_ty)),
                    Some(err_ty.clone()),
                )),
            ),
            move |ctx, args| {
                let fam = IpAddressFamily::from_val(args.first())?;
                let slot = match q.try_acquire() {
                    Ok(s) => s,
                    Err(code) => return Ok(Some(ComponentVal::err(Some(code.to_val())))),
                };
                let state = Arc::new(Mutex::new(TcpSocketState::new(fam, slot)));
                let h = ctx.with_resources(|res| res.new_host_own(tcp_ty, state))?;
                Ok(Some(ComponentVal::ok(Some(ComponentVal::Own(h)))))
            },
        )?;
    }

    // 4. wasi:sockets/tcp@0.2.0
    register_tcp_interface(
        linker,
        st,
        io_types,
        poll_dtor,
        in_dtor,
        out_dtor,
        quota.clone(),
        policy.clone(),
        connect_timeout,
    )?;

    // 5. wasi:sockets/udp-create-socket@0.2.0
    {
        let inst = linker.instance(WASI_SOCKETS_UDP_CREATE_SOCKET);
        inst.resource("network", st.network, NativeResourceDestructor::None)?;
        inst.resource("udp-socket", st.udp_socket, NativeResourceDestructor::None)?;
        inst.ty("ip-address-family", ComponentType::Val(fam_ty.clone()));
        inst.ty("error-code", ComponentType::Val(err_ty.clone()));
        let udp_ty = st.udp_socket;
        let q = quota;
        inst.func(
            "create-udp-socket",
            ComponentFuncType::new(
                vec![("address-family".into(), fam_ty.clone())],
                Some(ValType::result(
                    Some(ValType::Own(udp_ty)),
                    Some(err_ty.clone()),
                )),
            ),
            move |ctx, args| {
                let fam = IpAddressFamily::from_val(args.first())?;
                let slot = match q.try_acquire() {
                    Ok(s) => s,
                    Err(code) => return Ok(Some(ComponentVal::err(Some(code.to_val())))),
                };
                let state = Arc::new(Mutex::new(UdpSocketState::new(fam, slot)));
                let h = ctx.with_resources(|res| res.new_host_own(udp_ty, state))?;
                Ok(Some(ComponentVal::ok(Some(ComponentVal::Own(h)))))
            },
        )?;
    }

    // 6. wasi:sockets/udp@0.2.0
    register_udp_interface(linker, st, io_types, poll_dtor, policy.clone())?;

    // 7. wasi:sockets/ip-name-lookup@0.2.0
    register_ip_name_lookup(linker, st, io_types, poll_dtor, policy)?;

    Ok(st)
}

#[allow(clippy::too_many_arguments)]
fn register_tcp_interface<T: 'static>(
    linker: &mut NativeComponentLinker<T>,
    st: WasiSocketsTypes,
    io_types: WasiP2Types,
    poll_dtor: &NativeResourceDestructor<T>,
    in_dtor: &NativeResourceDestructor<T>,
    out_dtor: &NativeResourceDestructor<T>,
    quota: SocketQuota,
    policy: WasiNetPolicy,
    connect_timeout: Duration,
) -> Result<()> {
    let inst = linker.instance(WASI_SOCKETS_TCP);
    inst.resource("network", st.network, NativeResourceDestructor::None)?;
    inst.resource("tcp-socket", st.tcp_socket, NativeResourceDestructor::None)?;
    inst.resource("pollable", io_types.pollable, poll_dtor.clone())?;
    inst.resource("input-stream", io_types.input_stream, in_dtor.clone())?;
    inst.resource("output-stream", io_types.output_stream, out_dtor.clone())?;

    let err_ty = net_error_code_type();
    let fam_ty = ip_address_family_type();
    let sock_addr_ty = ip_socket_address_type();
    let shutdown_ty = shutdown_type_enum();
    inst.ty("duration", ComponentType::Val(ValType::U64));
    inst.ty("error-code", ComponentType::Val(err_ty.clone()));
    inst.ty("ip-address-family", ComponentType::Val(fam_ty.clone()));
    inst.ty(
        "ip-socket-address",
        ComponentType::Val(sock_addr_ty.clone()),
    );
    inst.ty("shutdown-type", ComponentType::Val(shutdown_ty.clone()));

    let tcp_ty = st.tcp_socket;
    let net_ty = st.network;
    let poll_ty = io_types.pollable;
    let in_ty = io_types.input_stream;
    let out_ty = io_types.output_stream;

    // start-bind
    {
        let pol = policy.clone();
        inst.func(
            "[method]tcp-socket.start-bind",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(tcp_ty)),
                    ("network".into(), ValType::Borrow(net_ty)),
                    ("local-address".into(), sock_addr_ty.clone()),
                ],
                Some(ValType::result(None, Some(err_ty.clone()))),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let _net = expect_handle(args.get(1))?;
                let addr = val_to_socket_addr(args.get(2))?;
                let arc = ctx.with_resources(|res| {
                    Ok(Arc::clone(res.get_payload::<Arc<Mutex<TcpSocketState>>>(
                        tcp_ty, h.table_id,
                    )?))
                })?;
                let mut sock = arc.lock().unwrap_or_else(|e| e.into_inner());
                if !matches!(sock.state, TcpState::Unbound) {
                    return Ok(Some(ComponentVal::err(Some(
                        NetErrorCode::InvalidState.to_val(),
                    ))));
                }
                if !sock.family.matches_addr(addr) {
                    return Ok(Some(ComponentVal::err(Some(
                        NetErrorCode::InvalidArgument.to_val(),
                    ))));
                }
                if !pol.permits_socket_addr(addr) {
                    return Ok(Some(ComponentVal::err(Some(
                        NetErrorCode::AccessDenied.to_val(),
                    ))));
                }
                // Probe bindability and obtain any ephemeral port WITHOUT keeping a listening
                // `TcpListener` open before `start-listen` is called.
                let requested_explicit = addr.port() != 0 || !addr.ip().is_unspecified();
                let bind_res = TcpListener::bind(addr)
                    .and_then(|probe| probe.local_addr())
                    .map_err(|e| io_err_to_net_error(&e));
                sock.state = TcpState::BindInProgress {
                    result: Some(bind_res),
                    requested_explicit,
                };
                Ok(Some(ComponentVal::ok(None)))
            },
        )?;
    }

    // finish-bind
    inst.func(
        "[method]tcp-socket.finish-bind",
        ComponentFuncType::new(
            vec![("self".into(), ValType::Borrow(tcp_ty))],
            Some(ValType::result(None, Some(err_ty.clone()))),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let arc = ctx.with_resources(|res| {
                Ok(Arc::clone(res.get_payload::<Arc<Mutex<TcpSocketState>>>(
                    tcp_ty, h.table_id,
                )?))
            })?;
            let mut sock = arc.lock().unwrap_or_else(|e| e.into_inner());
            let TcpState::BindInProgress {
                result,
                requested_explicit,
            } = &mut sock.state
            else {
                return Ok(Some(ComponentVal::err(Some(
                    NetErrorCode::NotInProgress.to_val(),
                ))));
            };
            let explicit = *requested_explicit;
            match result.take() {
                Some(Ok(local_addr)) => {
                    sock.state = TcpState::Bound {
                        local_addr,
                        requested_explicit: explicit,
                    };
                    Ok(Some(ComponentVal::ok(None)))
                }
                Some(Err(code)) => {
                    sock.state = TcpState::Unbound;
                    Ok(Some(ComponentVal::err(Some(code.to_val()))))
                }
                None => Ok(Some(ComponentVal::err(Some(
                    NetErrorCode::NotInProgress.to_val(),
                )))),
            }
        },
    )?;

    // start-connect
    {
        let pol = policy.clone();
        inst.func(
            "[method]tcp-socket.start-connect",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(tcp_ty)),
                    ("network".into(), ValType::Borrow(net_ty)),
                    ("remote-address".into(), sock_addr_ty.clone()),
                ],
                Some(ValType::result(None, Some(err_ty.clone()))),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let _net = expect_handle(args.get(1))?;
                let remote = val_to_socket_addr(args.get(2))?;
                let arc = ctx.with_resources(|res| {
                    Ok(Arc::clone(res.get_payload::<Arc<Mutex<TcpSocketState>>>(
                        tcp_ty, h.table_id,
                    )?))
                })?;
                let mut sock = arc.lock().unwrap_or_else(|e| e.into_inner());
                match sock.state {
                    TcpState::Unbound => {}
                    TcpState::Bound {
                        requested_explicit: false,
                        ..
                    } => {}
                    TcpState::Bound {
                        requested_explicit: true,
                        ..
                    } => {
                        // Safe `std::net::TcpStream` has no bind-before-connect API; refuse
                        // explicitly bound local endpoints instead of silently dropping them.
                        return Ok(Some(ComponentVal::err(Some(
                            NetErrorCode::NotSupported.to_val(),
                        ))));
                    }
                    _ => {
                        return Ok(Some(ComponentVal::err(Some(
                            NetErrorCode::InvalidState.to_val(),
                        ))));
                    }
                }
                if !sock.family.matches_addr(remote) || remote.port() == 0 {
                    return Ok(Some(ComponentVal::err(Some(
                        NetErrorCode::InvalidArgument.to_val(),
                    ))));
                }
                if !pol.permits_socket_addr(remote) {
                    return Ok(Some(ComponentVal::err(Some(
                        NetErrorCode::AccessDenied.to_val(),
                    ))));
                }
                let pending = PendingTcpConnect::start(remote, connect_timeout);
                sock.state = TcpState::ConnectInProgress {
                    remote_addr: remote,
                    pending,
                };
                Ok(Some(ComponentVal::ok(None)))
            },
        )?;
    }

    // finish-connect
    inst.func(
        "[method]tcp-socket.finish-connect",
        ComponentFuncType::new(
            vec![("self".into(), ValType::Borrow(tcp_ty))],
            Some(ValType::result(
                Some(ValType::Tuple(vec![
                    ValType::Own(in_ty),
                    ValType::Own(out_ty),
                ])),
                Some(err_ty.clone()),
            )),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let arc = ctx.with_resources(|res| {
                Ok(Arc::clone(res.get_payload::<Arc<Mutex<TcpSocketState>>>(
                    tcp_ty, h.table_id,
                )?))
            })?;
            let connected = {
                let mut sock = arc.lock().unwrap_or_else(|e| e.into_inner());
                let TcpState::ConnectInProgress {
                    remote_addr,
                    pending,
                } = &sock.state
                else {
                    return Ok(Some(ComponentVal::err(Some(
                        NetErrorCode::NotInProgress.to_val(),
                    ))));
                };
                if !pending.is_ready() {
                    return Ok(Some(ComponentVal::err(Some(
                        NetErrorCode::WouldBlock.to_val(),
                    ))));
                }
                let remote = *remote_addr;
                match pending.take_result() {
                    Some(Ok(stream)) => {
                        let local_addr = stream.local_addr().unwrap_or(remote);
                        let shared = SharedTcpStream::new(stream, sock.slot.clone());
                        sock.state = TcpState::Connected {
                            stream: Arc::clone(&shared),
                            local_addr,
                            remote_addr: remote,
                        };
                        Ok(shared)
                    }
                    Some(Err(code)) => {
                        sock.state = TcpState::Closed;
                        Err(code)
                    }
                    None => Err(NetErrorCode::NotInProgress),
                }
            };
            match connected {
                Ok(shared) => {
                    let (in_h, out_h) = ctx.with_resources(|res| {
                        let ih =
                            res.new_host_own(in_ty, WasiInputStream::Tcp(Arc::clone(&shared)))?;
                        let oh = match res.new_host_own(
                            out_ty,
                            WasiOutputStream::Tcp {
                                stream: shared,
                                write_permit: 0,
                            },
                        ) {
                            Ok(oh) => oh,
                            Err(e) => {
                                let _ = res.drop_handle(in_ty, ih.table_id);
                                return Err(e);
                            }
                        };
                        Ok((ih, oh))
                    })?;
                    Ok(Some(ComponentVal::ok(Some(ComponentVal::Tuple(vec![
                        ComponentVal::Own(in_h),
                        ComponentVal::Own(out_h),
                    ])))))
                }
                Err(code) => Ok(Some(ComponentVal::err(Some(code.to_val())))),
            }
        },
    )?;

    // start-listen
    inst.func(
        "[method]tcp-socket.start-listen",
        ComponentFuncType::new(
            vec![("self".into(), ValType::Borrow(tcp_ty))],
            Some(ValType::result(None, Some(err_ty.clone()))),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let arc = ctx.with_resources(|res| {
                Ok(Arc::clone(res.get_payload::<Arc<Mutex<TcpSocketState>>>(
                    tcp_ty, h.table_id,
                )?))
            })?;
            let mut sock = arc.lock().unwrap_or_else(|e| e.into_inner());
            let prev = std::mem::replace(&mut sock.state, TcpState::Closed);
            match prev {
                TcpState::Bound {
                    local_addr,
                    requested_explicit,
                } => {
                    let listen_res = TcpListener::bind(local_addr)
                        .and_then(|listener| {
                            listener.set_nonblocking(true)?;
                            Ok(listener)
                        })
                        .map_err(|e| io_err_to_net_error(&e));
                    sock.state = TcpState::ListenInProgress {
                        result: Some(listen_res),
                        local_addr,
                        requested_explicit,
                    };
                    Ok(Some(ComponentVal::ok(None)))
                }
                other => {
                    sock.state = other;
                    Ok(Some(ComponentVal::err(Some(
                        NetErrorCode::InvalidState.to_val(),
                    ))))
                }
            }
        },
    )?;

    // finish-listen
    inst.func(
        "[method]tcp-socket.finish-listen",
        ComponentFuncType::new(
            vec![("self".into(), ValType::Borrow(tcp_ty))],
            Some(ValType::result(None, Some(err_ty.clone()))),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let arc = ctx.with_resources(|res| {
                Ok(Arc::clone(res.get_payload::<Arc<Mutex<TcpSocketState>>>(
                    tcp_ty, h.table_id,
                )?))
            })?;
            let mut sock = arc.lock().unwrap_or_else(|e| e.into_inner());
            let prev = std::mem::replace(&mut sock.state, TcpState::Closed);
            match prev {
                TcpState::ListenInProgress {
                    mut result,
                    local_addr,
                    requested_explicit,
                } => match result.take() {
                    Some(Ok(listener)) => {
                        let actual_local = listener.local_addr().unwrap_or(local_addr);
                        sock.state = TcpState::Listening {
                            listener,
                            local_addr: actual_local,
                            pending_accept: None,
                        };
                        Ok(Some(ComponentVal::ok(None)))
                    }
                    Some(Err(code)) => {
                        sock.state = TcpState::Bound {
                            local_addr,
                            requested_explicit,
                        };
                        Ok(Some(ComponentVal::err(Some(code.to_val()))))
                    }
                    None => {
                        sock.state = TcpState::Bound {
                            local_addr,
                            requested_explicit,
                        };
                        Ok(Some(ComponentVal::err(Some(
                            NetErrorCode::NotInProgress.to_val(),
                        ))))
                    }
                },
                other => {
                    sock.state = other;
                    Ok(Some(ComponentVal::err(Some(
                        NetErrorCode::NotInProgress.to_val(),
                    ))))
                }
            }
        },
    )?;

    // accept
    {
        let q = quota;
        inst.func(
            "[method]tcp-socket.accept",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(tcp_ty))],
                Some(ValType::result(
                    Some(ValType::Tuple(vec![
                        ValType::Own(tcp_ty),
                        ValType::Own(in_ty),
                        ValType::Own(out_ty),
                    ])),
                    Some(err_ty.clone()),
                )),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let arc = ctx.with_resources(|res| {
                    Ok(Arc::clone(res.get_payload::<Arc<Mutex<TcpSocketState>>>(
                        tcp_ty, h.table_id,
                    )?))
                })?;
                let accepted = {
                    let mut sock = arc.lock().unwrap_or_else(|e| e.into_inner());
                    let fam = sock.family;
                    let TcpState::Listening {
                        listener,
                        pending_accept,
                        ..
                    } = &mut sock.state
                    else {
                        return Ok(Some(ComponentVal::err(Some(
                            NetErrorCode::InvalidState.to_val(),
                        ))));
                    };
                    let slot = match q.try_acquire() {
                        Ok(s) => s,
                        Err(code) => return Ok(Some(ComponentVal::err(Some(code.to_val())))),
                    };
                    if let Some((stream, peer)) = pending_accept.take() {
                        Ok((stream, peer, fam, slot))
                    } else {
                        match listener.accept() {
                            Ok((stream, peer)) => {
                                let _ = stream.set_nonblocking(true);
                                Ok((stream, peer, fam, slot))
                            }
                            Err(e) => Err(io_err_to_net_error(&e)),
                        }
                    }
                };
                match accepted {
                    Ok((stream, remote_addr, fam, slot)) => {
                        let local_addr = stream.local_addr().unwrap_or(remote_addr);
                        let shared_slot = Arc::new(slot);
                        let shared = SharedTcpStream::new(stream, Some(Arc::clone(&shared_slot)));
                        let mut child_state =
                            TcpSocketState::new_with_shared_slot(fam, shared_slot);
                        child_state.state = TcpState::Connected {
                            stream: Arc::clone(&shared),
                            local_addr,
                            remote_addr,
                        };
                        let child_arc = Arc::new(Mutex::new(child_state));
                        let (sock_h, in_h, out_h) = ctx.with_resources(|res| {
                            let sh = res.new_host_own(tcp_ty, child_arc)?;
                            let ih = match res
                                .new_host_own(in_ty, WasiInputStream::Tcp(Arc::clone(&shared)))
                            {
                                Ok(ih) => ih,
                                Err(e) => {
                                    let _ = res.drop_handle(tcp_ty, sh.table_id);
                                    return Err(e);
                                }
                            };
                            let oh = match res.new_host_own(
                                out_ty,
                                WasiOutputStream::Tcp {
                                    stream: shared,
                                    write_permit: 0,
                                },
                            ) {
                                Ok(oh) => oh,
                                Err(e) => {
                                    let _ = res.drop_handle(in_ty, ih.table_id);
                                    let _ = res.drop_handle(tcp_ty, sh.table_id);
                                    return Err(e);
                                }
                            };
                            Ok((sh, ih, oh))
                        })?;
                        Ok(Some(ComponentVal::ok(Some(ComponentVal::Tuple(vec![
                            ComponentVal::Own(sock_h),
                            ComponentVal::Own(in_h),
                            ComponentVal::Own(out_h),
                        ])))))
                    }
                    Err(code) => Ok(Some(ComponentVal::err(Some(code.to_val())))),
                }
            },
        )?;
    }

    // local-address
    inst.func(
        "[method]tcp-socket.local-address",
        ComponentFuncType::new(
            vec![("self".into(), ValType::Borrow(tcp_ty))],
            Some(ValType::result(
                Some(sock_addr_ty.clone()),
                Some(err_ty.clone()),
            )),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let arc = ctx.with_resources(|res| {
                Ok(Arc::clone(res.get_payload::<Arc<Mutex<TcpSocketState>>>(
                    tcp_ty, h.table_id,
                )?))
            })?;
            let sock = arc.lock().unwrap_or_else(|e| e.into_inner());
            let addr = match &sock.state {
                TcpState::Bound { local_addr, .. }
                | TcpState::ListenInProgress { local_addr, .. }
                | TcpState::Listening { local_addr, .. }
                | TcpState::Connected { local_addr, .. } => Some(*local_addr),
                _ => None,
            };
            match addr {
                Some(a) => Ok(Some(ComponentVal::ok(Some(socket_addr_to_val(a))))),
                None => Ok(Some(ComponentVal::err(Some(
                    NetErrorCode::InvalidState.to_val(),
                )))),
            }
        },
    )?;

    // remote-address
    inst.func(
        "[method]tcp-socket.remote-address",
        ComponentFuncType::new(
            vec![("self".into(), ValType::Borrow(tcp_ty))],
            Some(ValType::result(
                Some(sock_addr_ty.clone()),
                Some(err_ty.clone()),
            )),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let arc = ctx.with_resources(|res| {
                Ok(Arc::clone(res.get_payload::<Arc<Mutex<TcpSocketState>>>(
                    tcp_ty, h.table_id,
                )?))
            })?;
            let sock = arc.lock().unwrap_or_else(|e| e.into_inner());
            match &sock.state {
                TcpState::Connected { remote_addr, .. } => Ok(Some(ComponentVal::ok(Some(
                    socket_addr_to_val(*remote_addr),
                )))),
                _ => Ok(Some(ComponentVal::err(Some(
                    NetErrorCode::InvalidState.to_val(),
                )))),
            }
        },
    )?;

    // is-listening
    inst.func(
        "[method]tcp-socket.is-listening",
        ComponentFuncType::new(
            vec![("self".into(), ValType::Borrow(tcp_ty))],
            Some(ValType::Bool),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let arc = ctx.with_resources(|res| {
                Ok(Arc::clone(res.get_payload::<Arc<Mutex<TcpSocketState>>>(
                    tcp_ty, h.table_id,
                )?))
            })?;
            let sock = arc.lock().unwrap_or_else(|e| e.into_inner());
            Ok(Some(ComponentVal::Bool(matches!(
                sock.state,
                TcpState::Listening { .. }
            ))))
        },
    )?;

    // address-family
    inst.func(
        "[method]tcp-socket.address-family",
        ComponentFuncType::new(
            vec![("self".into(), ValType::Borrow(tcp_ty))],
            Some(fam_ty.clone()),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let arc = ctx.with_resources(|res| {
                Ok(Arc::clone(res.get_payload::<Arc<Mutex<TcpSocketState>>>(
                    tcp_ty, h.table_id,
                )?))
            })?;
            let sock = arc.lock().unwrap_or_else(|e| e.into_inner());
            Ok(Some(sock.family.to_val()))
        },
    )?;

    // set-listen-backlog-size
    inst.func(
        "[method]tcp-socket.set-listen-backlog-size",
        ComponentFuncType::new(
            vec![
                ("self".into(), ValType::Borrow(tcp_ty)),
                ("value".into(), ValType::U64),
            ],
            Some(ValType::result(None, Some(err_ty.clone()))),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let val = expect_u64(args.get(1))?;
            if val == 0 {
                return Ok(Some(ComponentVal::err(Some(
                    NetErrorCode::InvalidArgument.to_val(),
                ))));
            }
            let arc = ctx.with_resources(|res| {
                Ok(Arc::clone(res.get_payload::<Arc<Mutex<TcpSocketState>>>(
                    tcp_ty, h.table_id,
                )?))
            })?;
            let mut sock = arc.lock().unwrap_or_else(|e| e.into_inner());
            if !matches!(
                sock.state,
                TcpState::Unbound | TcpState::BindInProgress { .. } | TcpState::Bound { .. }
            ) {
                return Ok(Some(ComponentVal::err(Some(
                    NetErrorCode::InvalidState.to_val(),
                ))));
            }
            sock.listen_backlog = val;
            Ok(Some(ComponentVal::ok(None)))
        },
    )?;

    // keep-alive getters/setters + hop-limit + buffer sizes
    inst.func(
        "[method]tcp-socket.keep-alive-enabled",
        ComponentFuncType::new(
            vec![("self".into(), ValType::Borrow(tcp_ty))],
            Some(ValType::result(Some(ValType::Bool), Some(err_ty.clone()))),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let arc = ctx.with_resources(|res| {
                Ok(Arc::clone(res.get_payload::<Arc<Mutex<TcpSocketState>>>(
                    tcp_ty, h.table_id,
                )?))
            })?;
            let sock = arc.lock().unwrap_or_else(|e| e.into_inner());
            Ok(Some(ComponentVal::ok(Some(ComponentVal::Bool(
                sock.keep_alive_enabled,
            )))))
        },
    )?;

    inst.func(
        "[method]tcp-socket.set-keep-alive-enabled",
        ComponentFuncType::new(
            vec![
                ("self".into(), ValType::Borrow(tcp_ty)),
                ("value".into(), ValType::Bool),
            ],
            Some(ValType::result(None, Some(err_ty.clone()))),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let v = expect_bool(args.get(1))?;
            let arc = ctx.with_resources(|res| {
                Ok(Arc::clone(res.get_payload::<Arc<Mutex<TcpSocketState>>>(
                    tcp_ty, h.table_id,
                )?))
            })?;
            let mut sock = arc.lock().unwrap_or_else(|e| e.into_inner());
            sock.keep_alive_enabled = v;
            Ok(Some(ComponentVal::ok(None)))
        },
    )?;

    inst.func(
        "[method]tcp-socket.keep-alive-idle-time",
        ComponentFuncType::new(
            vec![("self".into(), ValType::Borrow(tcp_ty))],
            Some(ValType::result(Some(ValType::U64), Some(err_ty.clone()))),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let arc = ctx.with_resources(|res| {
                Ok(Arc::clone(res.get_payload::<Arc<Mutex<TcpSocketState>>>(
                    tcp_ty, h.table_id,
                )?))
            })?;
            let sock = arc.lock().unwrap_or_else(|e| e.into_inner());
            Ok(Some(ComponentVal::ok(Some(ComponentVal::U64(
                sock.keep_alive_idle_ns,
            )))))
        },
    )?;

    inst.func(
        "[method]tcp-socket.set-keep-alive-idle-time",
        ComponentFuncType::new(
            vec![
                ("self".into(), ValType::Borrow(tcp_ty)),
                ("value".into(), ValType::U64),
            ],
            Some(ValType::result(None, Some(err_ty.clone()))),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let v = expect_u64(args.get(1))?;
            if v == 0 {
                return Ok(Some(ComponentVal::err(Some(
                    NetErrorCode::InvalidArgument.to_val(),
                ))));
            }
            let arc = ctx.with_resources(|res| {
                Ok(Arc::clone(res.get_payload::<Arc<Mutex<TcpSocketState>>>(
                    tcp_ty, h.table_id,
                )?))
            })?;
            let mut sock = arc.lock().unwrap_or_else(|e| e.into_inner());
            sock.keep_alive_idle_ns = v;
            Ok(Some(ComponentVal::ok(None)))
        },
    )?;

    inst.func(
        "[method]tcp-socket.keep-alive-interval",
        ComponentFuncType::new(
            vec![("self".into(), ValType::Borrow(tcp_ty))],
            Some(ValType::result(Some(ValType::U64), Some(err_ty.clone()))),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let arc = ctx.with_resources(|res| {
                Ok(Arc::clone(res.get_payload::<Arc<Mutex<TcpSocketState>>>(
                    tcp_ty, h.table_id,
                )?))
            })?;
            let sock = arc.lock().unwrap_or_else(|e| e.into_inner());
            Ok(Some(ComponentVal::ok(Some(ComponentVal::U64(
                sock.keep_alive_interval_ns,
            )))))
        },
    )?;

    inst.func(
        "[method]tcp-socket.set-keep-alive-interval",
        ComponentFuncType::new(
            vec![
                ("self".into(), ValType::Borrow(tcp_ty)),
                ("value".into(), ValType::U64),
            ],
            Some(ValType::result(None, Some(err_ty.clone()))),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let v = expect_u64(args.get(1))?;
            if v == 0 {
                return Ok(Some(ComponentVal::err(Some(
                    NetErrorCode::InvalidArgument.to_val(),
                ))));
            }
            let arc = ctx.with_resources(|res| {
                Ok(Arc::clone(res.get_payload::<Arc<Mutex<TcpSocketState>>>(
                    tcp_ty, h.table_id,
                )?))
            })?;
            let mut sock = arc.lock().unwrap_or_else(|e| e.into_inner());
            sock.keep_alive_interval_ns = v;
            Ok(Some(ComponentVal::ok(None)))
        },
    )?;

    inst.func(
        "[method]tcp-socket.keep-alive-count",
        ComponentFuncType::new(
            vec![("self".into(), ValType::Borrow(tcp_ty))],
            Some(ValType::result(Some(ValType::U32), Some(err_ty.clone()))),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let arc = ctx.with_resources(|res| {
                Ok(Arc::clone(res.get_payload::<Arc<Mutex<TcpSocketState>>>(
                    tcp_ty, h.table_id,
                )?))
            })?;
            let sock = arc.lock().unwrap_or_else(|e| e.into_inner());
            Ok(Some(ComponentVal::ok(Some(ComponentVal::U32(
                sock.keep_alive_count,
            )))))
        },
    )?;

    inst.func(
        "[method]tcp-socket.set-keep-alive-count",
        ComponentFuncType::new(
            vec![
                ("self".into(), ValType::Borrow(tcp_ty)),
                ("value".into(), ValType::U32),
            ],
            Some(ValType::result(None, Some(err_ty.clone()))),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let v = expect_u32(args.get(1))?;
            if v == 0 {
                return Ok(Some(ComponentVal::err(Some(
                    NetErrorCode::InvalidArgument.to_val(),
                ))));
            }
            let arc = ctx.with_resources(|res| {
                Ok(Arc::clone(res.get_payload::<Arc<Mutex<TcpSocketState>>>(
                    tcp_ty, h.table_id,
                )?))
            })?;
            let mut sock = arc.lock().unwrap_or_else(|e| e.into_inner());
            sock.keep_alive_count = v;
            Ok(Some(ComponentVal::ok(None)))
        },
    )?;

    inst.func(
        "[method]tcp-socket.hop-limit",
        ComponentFuncType::new(
            vec![("self".into(), ValType::Borrow(tcp_ty))],
            Some(ValType::result(Some(ValType::U8), Some(err_ty.clone()))),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let arc = ctx.with_resources(|res| {
                Ok(Arc::clone(res.get_payload::<Arc<Mutex<TcpSocketState>>>(
                    tcp_ty, h.table_id,
                )?))
            })?;
            let sock = arc.lock().unwrap_or_else(|e| e.into_inner());
            Ok(Some(ComponentVal::ok(Some(ComponentVal::U8(
                sock.hop_limit,
            )))))
        },
    )?;

    inst.func(
        "[method]tcp-socket.set-hop-limit",
        ComponentFuncType::new(
            vec![
                ("self".into(), ValType::Borrow(tcp_ty)),
                ("value".into(), ValType::U8),
            ],
            Some(ValType::result(None, Some(err_ty.clone()))),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let v = expect_u8(args.get(1))?;
            if v == 0 {
                return Ok(Some(ComponentVal::err(Some(
                    NetErrorCode::InvalidArgument.to_val(),
                ))));
            }
            let arc = ctx.with_resources(|res| {
                Ok(Arc::clone(res.get_payload::<Arc<Mutex<TcpSocketState>>>(
                    tcp_ty, h.table_id,
                )?))
            })?;
            let mut sock = arc.lock().unwrap_or_else(|e| e.into_inner());
            sock.hop_limit = v;
            if let TcpState::Connected { stream, .. } = &sock.state
                && let Ok(g) = stream.stream.lock()
            {
                let _ = g.set_ttl(u32::from(v));
            }
            Ok(Some(ComponentVal::ok(None)))
        },
    )?;

    inst.func(
        "[method]tcp-socket.receive-buffer-size",
        ComponentFuncType::new(
            vec![("self".into(), ValType::Borrow(tcp_ty))],
            Some(ValType::result(Some(ValType::U64), Some(err_ty.clone()))),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let arc = ctx.with_resources(|res| {
                Ok(Arc::clone(res.get_payload::<Arc<Mutex<TcpSocketState>>>(
                    tcp_ty, h.table_id,
                )?))
            })?;
            let sock = arc.lock().unwrap_or_else(|e| e.into_inner());
            Ok(Some(ComponentVal::ok(Some(ComponentVal::U64(
                sock.recv_buf_size,
            )))))
        },
    )?;

    inst.func(
        "[method]tcp-socket.set-receive-buffer-size",
        ComponentFuncType::new(
            vec![
                ("self".into(), ValType::Borrow(tcp_ty)),
                ("value".into(), ValType::U64),
            ],
            Some(ValType::result(None, Some(err_ty.clone()))),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let v = expect_u64(args.get(1))?;
            if v == 0 {
                return Ok(Some(ComponentVal::err(Some(
                    NetErrorCode::InvalidArgument.to_val(),
                ))));
            }
            let arc = ctx.with_resources(|res| {
                Ok(Arc::clone(res.get_payload::<Arc<Mutex<TcpSocketState>>>(
                    tcp_ty, h.table_id,
                )?))
            })?;
            let mut sock = arc.lock().unwrap_or_else(|e| e.into_inner());
            sock.recv_buf_size = v;
            Ok(Some(ComponentVal::ok(None)))
        },
    )?;

    inst.func(
        "[method]tcp-socket.send-buffer-size",
        ComponentFuncType::new(
            vec![("self".into(), ValType::Borrow(tcp_ty))],
            Some(ValType::result(Some(ValType::U64), Some(err_ty.clone()))),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let arc = ctx.with_resources(|res| {
                Ok(Arc::clone(res.get_payload::<Arc<Mutex<TcpSocketState>>>(
                    tcp_ty, h.table_id,
                )?))
            })?;
            let sock = arc.lock().unwrap_or_else(|e| e.into_inner());
            Ok(Some(ComponentVal::ok(Some(ComponentVal::U64(
                sock.send_buf_size,
            )))))
        },
    )?;

    inst.func(
        "[method]tcp-socket.set-send-buffer-size",
        ComponentFuncType::new(
            vec![
                ("self".into(), ValType::Borrow(tcp_ty)),
                ("value".into(), ValType::U64),
            ],
            Some(ValType::result(None, Some(err_ty.clone()))),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let v = expect_u64(args.get(1))?;
            if v == 0 {
                return Ok(Some(ComponentVal::err(Some(
                    NetErrorCode::InvalidArgument.to_val(),
                ))));
            }
            let arc = ctx.with_resources(|res| {
                Ok(Arc::clone(res.get_payload::<Arc<Mutex<TcpSocketState>>>(
                    tcp_ty, h.table_id,
                )?))
            })?;
            let mut sock = arc.lock().unwrap_or_else(|e| e.into_inner());
            sock.send_buf_size = v;
            Ok(Some(ComponentVal::ok(None)))
        },
    )?;

    // subscribe
    inst.func(
        "[method]tcp-socket.subscribe",
        ComponentFuncType::new(
            vec![("self".into(), ValType::Borrow(tcp_ty))],
            Some(ValType::Own(poll_ty)),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let pollable = ctx.with_resources(|res| {
                let arc =
                    Arc::clone(res.get_payload::<Arc<Mutex<TcpSocketState>>>(tcp_ty, h.table_id)?);
                res.new_host_own(poll_ty, WasiPollable::TcpSocket(arc))
            })?;
            Ok(Some(ComponentVal::Own(pollable)))
        },
    )?;

    // shutdown
    inst.func(
        "[method]tcp-socket.shutdown",
        ComponentFuncType::new(
            vec![
                ("self".into(), ValType::Borrow(tcp_ty)),
                ("shutdown-type".into(), shutdown_ty),
            ],
            Some(ValType::result(None, Some(err_ty))),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let how = match args.get(1) {
                Some(ComponentVal::Enum {
                    discriminant: 0, ..
                }) => Shutdown::Read,
                Some(ComponentVal::Enum {
                    discriminant: 1, ..
                }) => Shutdown::Write,
                Some(ComponentVal::Enum {
                    discriminant: 2, ..
                }) => Shutdown::Both,
                _ => {
                    return Err(component_err(ComponentError::canon(
                        "expected shutdown-type enum",
                    )));
                }
            };
            let arc = ctx.with_resources(|res| {
                Ok(Arc::clone(res.get_payload::<Arc<Mutex<TcpSocketState>>>(
                    tcp_ty, h.table_id,
                )?))
            })?;
            let sock = arc.lock().unwrap_or_else(|e| e.into_inner());
            let TcpState::Connected { stream, .. } = &sock.state else {
                return Ok(Some(ComponentVal::err(Some(
                    NetErrorCode::InvalidState.to_val(),
                ))));
            };
            match stream.shutdown(how) {
                Ok(()) => Ok(Some(ComponentVal::ok(None))),
                Err(e) => Ok(Some(ComponentVal::err(Some(
                    io_err_to_net_error(&e).to_val(),
                )))),
            }
        },
    )?;

    Ok(())
}

fn register_udp_interface<T: 'static>(
    linker: &mut NativeComponentLinker<T>,
    st: WasiSocketsTypes,
    io_types: WasiP2Types,
    poll_dtor: &NativeResourceDestructor<T>,
    policy: WasiNetPolicy,
) -> Result<()> {
    let inst = linker.instance(WASI_SOCKETS_UDP);
    inst.resource("network", st.network, NativeResourceDestructor::None)?;
    inst.resource("udp-socket", st.udp_socket, NativeResourceDestructor::None)?;
    inst.resource(
        "incoming-datagram-stream",
        st.incoming_datagram_stream,
        NativeResourceDestructor::None,
    )?;
    inst.resource(
        "outgoing-datagram-stream",
        st.outgoing_datagram_stream,
        NativeResourceDestructor::None,
    )?;
    inst.resource("pollable", io_types.pollable, poll_dtor.clone())?;

    let err_ty = net_error_code_type();
    let fam_ty = ip_address_family_type();
    let sock_addr_ty = ip_socket_address_type();
    let in_dg_ty = incoming_datagram_type();
    let out_dg_ty = outgoing_datagram_type();

    inst.ty("error-code", ComponentType::Val(err_ty.clone()));
    inst.ty("ip-address-family", ComponentType::Val(fam_ty.clone()));
    inst.ty(
        "ip-socket-address",
        ComponentType::Val(sock_addr_ty.clone()),
    );
    inst.ty("incoming-datagram", ComponentType::Val(in_dg_ty.clone()));
    inst.ty("outgoing-datagram", ComponentType::Val(out_dg_ty.clone()));

    let udp_ty = st.udp_socket;
    let net_ty = st.network;
    let in_stream_ty = st.incoming_datagram_stream;
    let out_stream_ty = st.outgoing_datagram_stream;
    let poll_ty = io_types.pollable;

    // start-bind
    {
        let pol = policy.clone();
        inst.func(
            "[method]udp-socket.start-bind",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(udp_ty)),
                    ("network".into(), ValType::Borrow(net_ty)),
                    ("local-address".into(), sock_addr_ty.clone()),
                ],
                Some(ValType::result(None, Some(err_ty.clone()))),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let _net = expect_handle(args.get(1))?;
                let addr = val_to_socket_addr(args.get(2))?;
                let arc = ctx.with_resources(|res| {
                    Ok(Arc::clone(res.get_payload::<Arc<Mutex<UdpSocketState>>>(
                        udp_ty, h.table_id,
                    )?))
                })?;
                let mut sock = arc.lock().unwrap_or_else(|e| e.into_inner());
                if !matches!(sock.state, UdpState::Unbound) {
                    return Ok(Some(ComponentVal::err(Some(
                        NetErrorCode::InvalidState.to_val(),
                    ))));
                }
                if !sock.family.matches_addr(addr) {
                    return Ok(Some(ComponentVal::err(Some(
                        NetErrorCode::InvalidArgument.to_val(),
                    ))));
                }
                if !pol.permits_socket_addr(addr) {
                    return Ok(Some(ComponentVal::err(Some(
                        NetErrorCode::AccessDenied.to_val(),
                    ))));
                }
                let res = UdpSocket::bind(addr)
                    .and_then(|s| {
                        s.set_nonblocking(true)?;
                        let local = s.local_addr()?;
                        Ok((s, local))
                    })
                    .map_err(|e| io_err_to_net_error(&e));
                sock.state = UdpState::BindInProgress { result: Some(res) };
                Ok(Some(ComponentVal::ok(None)))
            },
        )?;
    }

    // finish-bind
    inst.func(
        "[method]udp-socket.finish-bind",
        ComponentFuncType::new(
            vec![("self".into(), ValType::Borrow(udp_ty))],
            Some(ValType::result(None, Some(err_ty.clone()))),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let arc = ctx.with_resources(|res| {
                Ok(Arc::clone(res.get_payload::<Arc<Mutex<UdpSocketState>>>(
                    udp_ty, h.table_id,
                )?))
            })?;
            let mut sock = arc.lock().unwrap_or_else(|e| e.into_inner());
            let UdpState::BindInProgress { result } = &mut sock.state else {
                return Ok(Some(ComponentVal::err(Some(
                    NetErrorCode::NotInProgress.to_val(),
                ))));
            };
            match result.take() {
                Some(Ok((socket, local_addr))) => {
                    sock.state = UdpState::Bound {
                        socket: Some(socket),
                        local_addr,
                        connected_remote: None,
                    };
                    Ok(Some(ComponentVal::ok(None)))
                }
                Some(Err(code)) => {
                    sock.state = UdpState::Unbound;
                    Ok(Some(ComponentVal::err(Some(code.to_val()))))
                }
                None => Ok(Some(ComponentVal::err(Some(
                    NetErrorCode::NotInProgress.to_val(),
                )))),
            }
        },
    )?;

    // stream
    {
        let pol = policy.clone();
        inst.func(
            "[method]udp-socket.stream",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(udp_ty)),
                    (
                        "remote-address".into(),
                        ValType::option(sock_addr_ty.clone()),
                    ),
                ],
                Some(ValType::result(
                    Some(ValType::Tuple(vec![
                        ValType::Own(in_stream_ty),
                        ValType::Own(out_stream_ty),
                    ])),
                    Some(err_ty.clone()),
                )),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let remote = match args.get(1) {
                    Some(ComponentVal::Option(None)) => None,
                    Some(ComponentVal::Option(Some(v))) => Some(val_to_socket_addr(Some(v))?),
                    _ => {
                        return Err(component_err(ComponentError::canon(
                            "expected option<ip-socket-address>",
                        )));
                    }
                };
                let arc = ctx.with_resources(|res| {
                    Ok(Arc::clone(res.get_payload::<Arc<Mutex<UdpSocketState>>>(
                        udp_ty, h.table_id,
                    )?))
                })?;
                let generation = {
                    let mut sock = arc.lock().unwrap_or_else(|e| e.into_inner());
                    let fam = sock.family;
                    let ttl = sock.hop_limit;
                    let UdpState::Bound {
                        socket,
                        local_addr,
                        connected_remote,
                    } = &mut sock.state
                    else {
                        return Ok(Some(ComponentVal::err(Some(
                            NetErrorCode::InvalidState.to_val(),
                        ))));
                    };
                    match remote {
                        Some(addr) => {
                            if !fam.matches_addr(addr) || addr.port() == 0 {
                                return Ok(Some(ComponentVal::err(Some(
                                    NetErrorCode::InvalidArgument.to_val(),
                                ))));
                            }
                            if !pol.permits_socket_addr(addr) {
                                return Ok(Some(ComponentVal::err(Some(
                                    NetErrorCode::AccessDenied.to_val(),
                                ))));
                            }
                            let Some(udp) = socket.as_ref() else {
                                return Ok(Some(ComponentVal::err(Some(
                                    NetErrorCode::InvalidState.to_val(),
                                ))));
                            };
                            if let Err(e) = udp.connect(addr) {
                                return Ok(Some(ComponentVal::err(Some(
                                    io_err_to_net_error(&e).to_val(),
                                ))));
                            }
                            *connected_remote = Some(addr);
                        }
                        None => {
                            if connected_remote.is_some() {
                                let bind_addr = *local_addr;
                                // Drop the previously connected OS socket before rebinding so the
                                // kernel truly disassociates any old peer filter cleanly.
                                *socket = None;
                                *connected_remote = None;
                                match UdpSocket::bind(bind_addr).and_then(|fresh| {
                                    fresh.set_nonblocking(true)?;
                                    let _ = fresh.set_ttl(u32::from(ttl));
                                    Ok(fresh)
                                }) {
                                    Ok(fresh) => {
                                        *socket = Some(fresh);
                                    }
                                    Err(e) => {
                                        sock.state = UdpState::Closed;
                                        return Ok(Some(ComponentVal::err(Some(
                                            io_err_to_net_error(&e).to_val(),
                                        ))));
                                    }
                                }
                            }
                        }
                    }
                    sock.stream_generation = sock.stream_generation.wrapping_add(1);
                    sock.stream_generation
                };
                let (ih, oh) = ctx.with_resources(|res| {
                    let ih = res.new_host_own(
                        in_stream_ty,
                        UdpIncomingStreamHandle {
                            socket: Arc::clone(&arc),
                            generation,
                        },
                    )?;
                    let oh = match res.new_host_own(
                        out_stream_ty,
                        UdpOutgoingStreamHandle {
                            socket: arc,
                            generation,
                            send_permit: 0,
                        },
                    ) {
                        Ok(oh) => oh,
                        Err(e) => {
                            let _ = res.drop_handle(in_stream_ty, ih.table_id);
                            return Err(e);
                        }
                    };
                    Ok((ih, oh))
                })?;
                Ok(Some(ComponentVal::ok(Some(ComponentVal::Tuple(vec![
                    ComponentVal::Own(ih),
                    ComponentVal::Own(oh),
                ])))))
            },
        )?;
    }

    // local-address
    inst.func(
        "[method]udp-socket.local-address",
        ComponentFuncType::new(
            vec![("self".into(), ValType::Borrow(udp_ty))],
            Some(ValType::result(
                Some(sock_addr_ty.clone()),
                Some(err_ty.clone()),
            )),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let arc = ctx.with_resources(|res| {
                Ok(Arc::clone(res.get_payload::<Arc<Mutex<UdpSocketState>>>(
                    udp_ty, h.table_id,
                )?))
            })?;
            let sock = arc.lock().unwrap_or_else(|e| e.into_inner());
            match &sock.state {
                UdpState::Bound { local_addr, .. } => Ok(Some(ComponentVal::ok(Some(
                    socket_addr_to_val(*local_addr),
                )))),
                _ => Ok(Some(ComponentVal::err(Some(
                    NetErrorCode::InvalidState.to_val(),
                )))),
            }
        },
    )?;

    // remote-address
    inst.func(
        "[method]udp-socket.remote-address",
        ComponentFuncType::new(
            vec![("self".into(), ValType::Borrow(udp_ty))],
            Some(ValType::result(
                Some(sock_addr_ty.clone()),
                Some(err_ty.clone()),
            )),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let arc = ctx.with_resources(|res| {
                Ok(Arc::clone(res.get_payload::<Arc<Mutex<UdpSocketState>>>(
                    udp_ty, h.table_id,
                )?))
            })?;
            let sock = arc.lock().unwrap_or_else(|e| e.into_inner());
            match &sock.state {
                UdpState::Bound {
                    connected_remote: Some(remote),
                    ..
                } => Ok(Some(ComponentVal::ok(Some(socket_addr_to_val(*remote))))),
                _ => Ok(Some(ComponentVal::err(Some(
                    NetErrorCode::InvalidState.to_val(),
                )))),
            }
        },
    )?;

    // address-family
    inst.func(
        "[method]udp-socket.address-family",
        ComponentFuncType::new(vec![("self".into(), ValType::Borrow(udp_ty))], Some(fam_ty)),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let arc = ctx.with_resources(|res| {
                Ok(Arc::clone(res.get_payload::<Arc<Mutex<UdpSocketState>>>(
                    udp_ty, h.table_id,
                )?))
            })?;
            let sock = arc.lock().unwrap_or_else(|e| e.into_inner());
            Ok(Some(sock.family.to_val()))
        },
    )?;

    // hop-limit & buffer sizes
    inst.func(
        "[method]udp-socket.unicast-hop-limit",
        ComponentFuncType::new(
            vec![("self".into(), ValType::Borrow(udp_ty))],
            Some(ValType::result(Some(ValType::U8), Some(err_ty.clone()))),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let arc = ctx.with_resources(|res| {
                Ok(Arc::clone(res.get_payload::<Arc<Mutex<UdpSocketState>>>(
                    udp_ty, h.table_id,
                )?))
            })?;
            let sock = arc.lock().unwrap_or_else(|e| e.into_inner());
            Ok(Some(ComponentVal::ok(Some(ComponentVal::U8(
                sock.hop_limit,
            )))))
        },
    )?;

    inst.func(
        "[method]udp-socket.set-unicast-hop-limit",
        ComponentFuncType::new(
            vec![
                ("self".into(), ValType::Borrow(udp_ty)),
                ("value".into(), ValType::U8),
            ],
            Some(ValType::result(None, Some(err_ty.clone()))),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let v = expect_u8(args.get(1))?;
            if v == 0 {
                return Ok(Some(ComponentVal::err(Some(
                    NetErrorCode::InvalidArgument.to_val(),
                ))));
            }
            let arc = ctx.with_resources(|res| {
                Ok(Arc::clone(res.get_payload::<Arc<Mutex<UdpSocketState>>>(
                    udp_ty, h.table_id,
                )?))
            })?;
            let mut sock = arc.lock().unwrap_or_else(|e| e.into_inner());
            sock.hop_limit = v;
            if let UdpState::Bound {
                socket: Some(socket),
                ..
            } = &sock.state
            {
                let _ = socket.set_ttl(u32::from(v));
            }
            Ok(Some(ComponentVal::ok(None)))
        },
    )?;

    inst.func(
        "[method]udp-socket.receive-buffer-size",
        ComponentFuncType::new(
            vec![("self".into(), ValType::Borrow(udp_ty))],
            Some(ValType::result(Some(ValType::U64), Some(err_ty.clone()))),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let arc = ctx.with_resources(|res| {
                Ok(Arc::clone(res.get_payload::<Arc<Mutex<UdpSocketState>>>(
                    udp_ty, h.table_id,
                )?))
            })?;
            let sock = arc.lock().unwrap_or_else(|e| e.into_inner());
            Ok(Some(ComponentVal::ok(Some(ComponentVal::U64(
                sock.recv_buf_size,
            )))))
        },
    )?;

    inst.func(
        "[method]udp-socket.set-receive-buffer-size",
        ComponentFuncType::new(
            vec![
                ("self".into(), ValType::Borrow(udp_ty)),
                ("value".into(), ValType::U64),
            ],
            Some(ValType::result(None, Some(err_ty.clone()))),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let v = expect_u64(args.get(1))?;
            if v == 0 {
                return Ok(Some(ComponentVal::err(Some(
                    NetErrorCode::InvalidArgument.to_val(),
                ))));
            }
            let arc = ctx.with_resources(|res| {
                Ok(Arc::clone(res.get_payload::<Arc<Mutex<UdpSocketState>>>(
                    udp_ty, h.table_id,
                )?))
            })?;
            let mut sock = arc.lock().unwrap_or_else(|e| e.into_inner());
            sock.recv_buf_size = v;
            Ok(Some(ComponentVal::ok(None)))
        },
    )?;

    inst.func(
        "[method]udp-socket.send-buffer-size",
        ComponentFuncType::new(
            vec![("self".into(), ValType::Borrow(udp_ty))],
            Some(ValType::result(Some(ValType::U64), Some(err_ty.clone()))),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let arc = ctx.with_resources(|res| {
                Ok(Arc::clone(res.get_payload::<Arc<Mutex<UdpSocketState>>>(
                    udp_ty, h.table_id,
                )?))
            })?;
            let sock = arc.lock().unwrap_or_else(|e| e.into_inner());
            Ok(Some(ComponentVal::ok(Some(ComponentVal::U64(
                sock.send_buf_size,
            )))))
        },
    )?;

    inst.func(
        "[method]udp-socket.set-send-buffer-size",
        ComponentFuncType::new(
            vec![
                ("self".into(), ValType::Borrow(udp_ty)),
                ("value".into(), ValType::U64),
            ],
            Some(ValType::result(None, Some(err_ty.clone()))),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let v = expect_u64(args.get(1))?;
            if v == 0 {
                return Ok(Some(ComponentVal::err(Some(
                    NetErrorCode::InvalidArgument.to_val(),
                ))));
            }
            let arc = ctx.with_resources(|res| {
                Ok(Arc::clone(res.get_payload::<Arc<Mutex<UdpSocketState>>>(
                    udp_ty, h.table_id,
                )?))
            })?;
            let mut sock = arc.lock().unwrap_or_else(|e| e.into_inner());
            sock.send_buf_size = v;
            Ok(Some(ComponentVal::ok(None)))
        },
    )?;

    // udp-socket.subscribe
    inst.func(
        "[method]udp-socket.subscribe",
        ComponentFuncType::new(
            vec![("self".into(), ValType::Borrow(udp_ty))],
            Some(ValType::Own(poll_ty)),
        ),
        move |ctx, _args| {
            let p = ctx.with_resources(|res| res.new_host_own(poll_ty, WasiPollable::Immediate))?;
            Ok(Some(ComponentVal::Own(p)))
        },
    )?;

    // incoming-datagram-stream.receive
    inst.func(
        "[method]incoming-datagram-stream.receive",
        ComponentFuncType::new(
            vec![
                ("self".into(), ValType::Borrow(in_stream_ty)),
                ("max-results".into(), ValType::U64),
            ],
            Some(ValType::result(
                Some(ValType::list(in_dg_ty)),
                Some(err_ty.clone()),
            )),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let max_results = expect_u64(args.get(1))?.min(MAX_UDP_BATCH as u64) as usize;
            let (arc, gen_id) = ctx.with_resources(|res| {
                let stream =
                    res.get_payload::<UdpIncomingStreamHandle>(in_stream_ty, h.table_id)?;
                Ok((Arc::clone(&stream.socket), stream.generation))
            })?;
            let sock = arc.lock().unwrap_or_else(|e| e.into_inner());
            if sock.stream_generation != gen_id {
                return Ok(Some(ComponentVal::err(Some(
                    NetErrorCode::InvalidState.to_val(),
                ))));
            }
            let UdpState::Bound {
                socket: Some(socket),
                ..
            } = &sock.state
            else {
                return Ok(Some(ComponentVal::err(Some(
                    NetErrorCode::InvalidState.to_val(),
                ))));
            };
            let mut results = Vec::new();
            let mut buf = vec![0u8; MAX_UDP_DATAGRAM_BYTES];
            for _ in 0..max_results {
                match socket.recv_from(&mut buf) {
                    Ok((n, peer)) => {
                        results.push(ComponentVal::Record(vec![
                            ("data".into(), ComponentVal::bytes(&buf[..n])),
                            ("remote-address".into(), socket_addr_to_val(peer)),
                        ]));
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => {
                        if results.is_empty() {
                            return Ok(Some(ComponentVal::err(Some(
                                io_err_to_net_error(&e).to_val(),
                            ))));
                        }
                        break;
                    }
                }
            }
            Ok(Some(ComponentVal::ok(Some(ComponentVal::List(results)))))
        },
    )?;

    // incoming-datagram-stream.subscribe
    inst.func(
        "[method]incoming-datagram-stream.subscribe",
        ComponentFuncType::new(
            vec![("self".into(), ValType::Borrow(in_stream_ty))],
            Some(ValType::Own(poll_ty)),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let p = ctx.with_resources(|res| {
                let stream =
                    res.get_payload::<UdpIncomingStreamHandle>(in_stream_ty, h.table_id)?;
                res.new_host_own(
                    poll_ty,
                    WasiPollable::UdpIncoming {
                        socket: Arc::clone(&stream.socket),
                        generation: stream.generation,
                    },
                )
            })?;
            Ok(Some(ComponentVal::Own(p)))
        },
    )?;

    // outgoing-datagram-stream.check-send
    inst.func(
        "[method]outgoing-datagram-stream.check-send",
        ComponentFuncType::new(
            vec![("self".into(), ValType::Borrow(out_stream_ty))],
            Some(ValType::result(Some(ValType::U64), Some(err_ty.clone()))),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let (arc, gen_id) = ctx.with_resources(|res| {
                let stream =
                    res.get_payload::<UdpOutgoingStreamHandle>(out_stream_ty, h.table_id)?;
                Ok((Arc::clone(&stream.socket), stream.generation))
            })?;
            let valid = {
                let sock = arc.lock().unwrap_or_else(|e| e.into_inner());
                sock.stream_generation == gen_id
                    && matches!(
                        sock.state,
                        UdpState::Bound {
                            socket: Some(_),
                            ..
                        }
                    )
            };
            if !valid {
                return Ok(Some(ComponentVal::err(Some(
                    NetErrorCode::InvalidState.to_val(),
                ))));
            }
            let permit = MAX_UDP_BATCH as u64;
            ctx.with_resources(|res| {
                let stream =
                    res.get_payload_mut::<UdpOutgoingStreamHandle>(out_stream_ty, h.table_id)?;
                stream.send_permit = permit;
                Ok(())
            })?;
            Ok(Some(ComponentVal::ok(Some(ComponentVal::U64(permit)))))
        },
    )?;

    // outgoing-datagram-stream.send
    {
        let pol = policy;
        inst.func(
            "[method]outgoing-datagram-stream.send",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(out_stream_ty)),
                    ("datagrams".into(), ValType::list(out_dg_ty)),
                ],
                Some(ValType::result(Some(ValType::U64), Some(err_ty))),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let Some(ComponentVal::List(dgs)) = args.get(1) else {
                    return Err(component_err(ComponentError::canon(
                        "expected list<outgoing-datagram>",
                    )));
                };
                let (arc, gen_id, permit) = ctx.with_resources(|res| {
                    let stream =
                        res.get_payload_mut::<UdpOutgoingStreamHandle>(out_stream_ty, h.table_id)?;
                    let permit = stream.send_permit;
                    if (dgs.len() as u64) > permit {
                        return Err(ComponentError::canon(format!(
                            "outgoing-datagram-stream.send count {} exceeds check-send permit {permit}",
                            dgs.len()
                        )));
                    }
                    stream.send_permit = 0;
                    Ok((Arc::clone(&stream.socket), stream.generation, permit))
                })?;
                let _ = permit;
                if dgs.len() > MAX_UDP_BATCH {
                    return Ok(Some(ComponentVal::err(Some(
                        NetErrorCode::InvalidArgument.to_val(),
                    ))));
                }
                let sock = arc.lock().unwrap_or_else(|e| e.into_inner());
                if sock.stream_generation != gen_id {
                    return Ok(Some(ComponentVal::err(Some(
                        NetErrorCode::InvalidState.to_val(),
                    ))));
                }
                let fam = sock.family;
                let UdpState::Bound {
                    socket: Some(socket),
                    connected_remote,
                    ..
                } = &sock.state
                else {
                    return Ok(Some(ComponentVal::err(Some(
                        NetErrorCode::InvalidState.to_val(),
                    ))));
                };

                let mut sent = 0u64;
                for dg in dgs {
                    let ComponentVal::Record(fields) = dg else {
                        return Err(component_err(ComponentError::canon(
                            "expected outgoing-datagram record",
                        )));
                    };
                    let data = extract_bytes(&fields[0].1)?;
                    if data.len() > MAX_UDP_DATAGRAM_BYTES {
                        return Ok(Some(ComponentVal::err(Some(
                            NetErrorCode::DatagramTooLarge.to_val(),
                        ))));
                    }
                    let explicit_remote = match &fields[1].1 {
                        ComponentVal::Option(None) => None,
                        ComponentVal::Option(Some(v)) => Some(val_to_socket_addr(Some(v))?),
                        _ => {
                            return Err(component_err(ComponentError::canon(
                                "expected option<ip-socket-address>",
                            )));
                        }
                    };
                    let target = match (*connected_remote, explicit_remote) {
                        (Some(conn), None) => conn,
                        (Some(conn), Some(r)) if r == conn => conn,
                        (Some(_), Some(_)) => {
                            return Ok(Some(ComponentVal::err(Some(
                                NetErrorCode::InvalidArgument.to_val(),
                            ))));
                        }
                        (None, Some(r)) => r,
                        (None, None) => {
                            return Ok(Some(ComponentVal::err(Some(
                                NetErrorCode::InvalidArgument.to_val(),
                            ))));
                        }
                    };
                    if !fam.matches_addr(target) || target.port() == 0 {
                        return Ok(Some(ComponentVal::err(Some(
                            NetErrorCode::InvalidArgument.to_val(),
                        ))));
                    }
                    if !pol.permits_socket_addr(target) {
                        return Ok(Some(ComponentVal::err(Some(
                            NetErrorCode::AccessDenied.to_val(),
                        ))));
                    }
                    let res = if connected_remote.is_some() {
                        socket.send(&data)
                    } else {
                        socket.send_to(&data, target)
                    };
                    match res {
                        Ok(_) => sent += 1,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) => {
                            if sent == 0 {
                                return Ok(Some(ComponentVal::err(Some(
                                    io_err_to_net_error(&e).to_val(),
                                ))));
                            }
                            break;
                        }
                    }
                }
                Ok(Some(ComponentVal::ok(Some(ComponentVal::U64(sent)))))
            },
        )?;
    }

    // outgoing-datagram-stream.subscribe
    inst.func(
        "[method]outgoing-datagram-stream.subscribe",
        ComponentFuncType::new(
            vec![("self".into(), ValType::Borrow(out_stream_ty))],
            Some(ValType::Own(poll_ty)),
        ),
        move |ctx, _args| {
            let p = ctx.with_resources(|res| res.new_host_own(poll_ty, WasiPollable::Immediate))?;
            Ok(Some(ComponentVal::Own(p)))
        },
    )?;

    Ok(())
}

fn register_ip_name_lookup<T: 'static>(
    linker: &mut NativeComponentLinker<T>,
    st: WasiSocketsTypes,
    io_types: WasiP2Types,
    poll_dtor: &NativeResourceDestructor<T>,
    policy: WasiNetPolicy,
) -> Result<()> {
    let inst = linker.instance(WASI_SOCKETS_IP_NAME_LOOKUP);
    inst.resource("network", st.network, NativeResourceDestructor::None)?;
    inst.resource(
        "resolve-address-stream",
        st.resolve_address_stream,
        NativeResourceDestructor::None,
    )?;
    inst.resource("pollable", io_types.pollable, poll_dtor.clone())?;

    let err_ty = net_error_code_type();
    let ip_ty = ip_address_type();
    inst.ty("error-code", ComponentType::Val(err_ty.clone()));
    inst.ty("ip-address", ComponentType::Val(ip_ty.clone()));

    let net_ty = st.network;
    let res_ty = st.resolve_address_stream;
    let poll_ty = io_types.pollable;

    inst.func(
        "resolve-addresses",
        ComponentFuncType::new(
            vec![
                ("network".into(), ValType::Borrow(net_ty)),
                ("name".into(), ValType::String),
            ],
            Some(ValType::result(
                Some(ValType::Own(res_ty)),
                Some(err_ty.clone()),
            )),
        ),
        move |ctx, args| {
            let _net = expect_handle(args.first())?;
            let name = expect_string(args.get(1))?;
            if name.is_empty()
                || name.len() > 255
                || name.bytes().any(|b| b <= 0x20 || b == b'/' || b == b'\\')
            {
                return Ok(Some(ComponentVal::err(Some(
                    NetErrorCode::InvalidArgument.to_val(),
                ))));
            }
            if !policy.permits_hostname(&name) {
                return Ok(Some(ComponentVal::err(Some(
                    NetErrorCode::AccessDenied.to_val(),
                ))));
            }
            let stream = ResolveStreamState::start(name, policy.clone());
            let h = ctx.with_resources(|res| res.new_host_own(res_ty, stream))?;
            Ok(Some(ComponentVal::ok(Some(ComponentVal::Own(h)))))
        },
    )?;

    inst.func(
        "[method]resolve-address-stream.resolve-next-address",
        ComponentFuncType::new(
            vec![("self".into(), ValType::Borrow(res_ty))],
            Some(ValType::result(Some(ValType::option(ip_ty)), Some(err_ty))),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let stream = ctx.with_resources(|res| {
                Ok(Arc::clone(res.get_payload::<Arc<ResolveStreamState>>(
                    res_ty, h.table_id,
                )?))
            })?;
            match stream.next_address() {
                Ok(Some(ip)) => Ok(Some(ComponentVal::ok(Some(ComponentVal::some(ip_to_val(
                    ip,
                )))))),
                Ok(None) => Ok(Some(ComponentVal::ok(Some(ComponentVal::none())))),
                Err(code) => Ok(Some(ComponentVal::err(Some(code.to_val())))),
            }
        },
    )?;

    inst.func(
        "[method]resolve-address-stream.subscribe",
        ComponentFuncType::new(
            vec![("self".into(), ValType::Borrow(res_ty))],
            Some(ValType::Own(poll_ty)),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let p = ctx.with_resources(|res| {
                let stream =
                    Arc::clone(res.get_payload::<Arc<ResolveStreamState>>(res_ty, h.table_id)?);
                res.new_host_own(poll_ty, WasiPollable::ResolveStream(stream))
            })?;
            Ok(Some(ComponentVal::Own(p)))
        },
    )?;

    Ok(())
}
