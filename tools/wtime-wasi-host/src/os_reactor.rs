//! Zero-dependency cross-platform OS I/O reactor (`epoll` on Linux, `kqueue` on macOS/BSD,
//! `WSAPoll` on Windows).
//!
//! Provides a completely safe, interior-synchronized Rust API so `#![forbid(unsafe_code)]` callers
//! (such as `wtime-component-host`) can multiplex thousands of concurrent non-blocking TCP
//! streams, TCP listeners, UDP sockets, and cross-thread wakeups without helper sleep loops or
//! `unsafe` code.
//!
//! # Platform Backends
//!
//! - **Linux (`target_os = "linux"`)**: level-triggered `epoll_create1(EPOLL_CLOEXEC)` paired with
//!   a non-blocking `eventfd` registered under the reserved internal token `u64::MAX`.
//! - **macOS / BSD (`macos`, `freebsd`, `netbsd`, `openbsd`, `dragonfly`)**: level-triggered
//!   `kqueue()` (with `FD_CLOEXEC`) and an `EVFILT_USER` (`NOTE_TRIGGER`) waker, tracking per-FD
//!   active filters to avoid spurious `ENOENT` errors and coalescing `EVFILT_READ` + `EVFILT_WRITE`
//!   notifications per token in each poll call.
//! - **Windows (`target_os = "windows"`)**: direct zero-dependency FFI to `ws2_32.dll`
//!   (`WSAPoll` / `WSAGetLastError`) paired with a self-connected non-blocking loopback UDP wakeup
//!   socket.

use std::collections::HashMap;
use std::fmt;
use std::hash::Hash;
use std::io;
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::ops::{BitOr, BitOrAssign};
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::fd::{AsFd, AsRawFd, RawFd};
#[cfg(windows)]
use std::os::windows::io::AsRawSocket;

/// Internal token reserved for the kernel wakeup handle on all platforms.
///
/// User registrations attempting to use `ReactorToken(u64::MAX)` are rejected with
/// [`io::ErrorKind::InvalidInput`].
const RESERVED_WAKER_TOKEN: u64 = u64::MAX;

/// Opaque user-chosen identifier associated with a handle registered in an [`OsReactor`].
///
/// The value `u64::MAX` is reserved internally for [`ReactorWaker`] notifications and is rejected
/// with [`io::ErrorKind::InvalidInput`] by all registration, reregistration, and token
/// deregistration methods.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ReactorToken(pub u64);

impl ReactorToken {
    /// Highest valid user token value (`u64::MAX - 1`).
    pub const MAX_USER: Self = Self(u64::MAX - 1);

    /// Returns the raw `u64` token value.
    #[inline]
    pub const fn as_u64(self) -> u64 {
        self.0
    }
}

/// Readiness interest bitmask for a handle registered in an [`OsReactor`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ReactorInterest(u8);

impl ReactorInterest {
    /// Empty interest set (disarms read and write monitoring while keeping the registration).
    pub const EMPTY: Self = Self(0);
    /// Monitor for read, accept, or datagram-receive readiness (plus peer read-half hangup).
    pub const READABLE: Self = Self(0b01);
    /// Monitor for write, send, or non-blocking connect-completion readiness.
    pub const WRITABLE: Self = Self(0b10);
    /// Monitor for both read and write readiness.
    pub const BOTH: Self = Self(0b11);

    /// Returns `true` if read readiness is requested.
    #[inline]
    pub const fn is_readable(self) -> bool {
        (self.0 & Self::READABLE.0) != 0
    }

    /// Returns `true` if write readiness is requested.
    #[inline]
    pub const fn is_writable(self) -> bool {
        (self.0 & Self::WRITABLE.0) != 0
    }

    /// Returns `true` if neither read nor write readiness is requested.
    #[inline]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Returns the bitwise union of `self` and `other`.
    #[inline]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

impl BitOr for ReactorInterest {
    type Output = Self;

    #[inline]
    fn bitor(self, rhs: Self) -> Self::Output {
        self.union(rhs)
    }
}

impl BitOrAssign for ReactorInterest {
    #[inline]
    fn bitor_assign(&mut self, rhs: Self) {
        *self = self.union(rhs);
    }
}

/// Readiness notification returned by [`OsReactor::poll`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ReactorEvent {
    /// Token supplied when the handle was registered or reregistered.
    pub token: ReactorToken,
    /// The handle is ready for a non-blocking read, accept, or datagram receive.
    pub readable: bool,
    /// The handle is ready for a non-blocking write, send, or connect completion.
    pub writable: bool,
    /// The peer closed its side of the connection or hung up the stream/pipe.
    pub hangup: bool,
    /// An asynchronous socket error or invalid handle condition was reported.
    pub error: bool,
}

/// Thread-safe, coalescing wakeup handle for an [`OsReactor`].
///
/// Obtained via [`OsReactor::waker`] and cheaply cloneable across threads. Calling
/// [`ReactorWaker::wake`] interrupts a blocked [`OsReactor::poll`] immediately, or ensures the
/// next `poll` returns immediately if called before `poll` starts.
///
/// If the owning [`OsReactor`] has already been dropped, [`ReactorWaker::wake`] becomes a safe
/// no-op and never writes to or signals a closed OS descriptor.
#[derive(Clone)]
pub struct ReactorWaker {
    inner: backend::BackendWaker,
}

impl fmt::Debug for ReactorWaker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReactorWaker").finish_non_exhaustive()
    }
}

impl ReactorWaker {
    /// Signals the associated [`OsReactor`] to wake up immediately.
    ///
    /// Multiple calls before the reactor drains the wakeup are coalesced without blocking or
    /// overflowing kernel buffers. Safe to call after the [`OsReactor`] has been dropped (returns
    /// `Ok(())`).
    pub fn wake(&self) -> io::Result<()> {
        self.inner.wake()
    }
}

/// Cross-platform OS I/O readiness multiplexer.
///
/// `OsReactor` is `Send + Sync` with internal synchronization so handles can be registered,
/// reregistered, deregistered, and woken safely from any thread while another thread drives
/// [`OsReactor::poll`].
///
/// All socket registration methods borrow standard library types (`TcpStream`, `TcpListener`,
/// `UdpSocket`) so callers never need `unsafe` code. Callers should deregister handles before
/// dropping them; if a handle was already dropped, [`OsReactor::deregister_token`] safely cleans
/// up any remaining reactor tracking state.
pub struct OsReactor {
    inner: backend::BackendReactor,
}

impl fmt::Debug for OsReactor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OsReactor").finish_non_exhaustive()
    }
}

impl OsReactor {
    /// Creates a new OS I/O reactor backed by the native platform polling primitive (`epoll`,
    /// `kqueue`, or `WSAPoll`).
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            inner: backend::BackendReactor::new()?,
        })
    }

    /// Returns a cloneable, thread-safe [`ReactorWaker`] bound to this reactor.
    pub fn waker(&self) -> ReactorWaker {
        ReactorWaker {
            inner: self.inner.waker(),
        }
    }

    /// Registers a [`TcpStream`] for readiness notifications with the given `token` and `interest`.
    ///
    /// Returns [`io::ErrorKind::InvalidInput`] if `token == ReactorToken(u64::MAX)`, or
    /// [`io::ErrorKind::AlreadyExists`] if the socket is already registered.
    pub fn register_tcp_stream(
        &self,
        stream: &TcpStream,
        token: ReactorToken,
        interest: ReactorInterest,
    ) -> io::Result<()> {
        validate_user_token(token)?;
        #[cfg(unix)]
        {
            self.inner.register_raw(stream.as_raw_fd(), token, interest)
        }
        #[cfg(windows)]
        {
            self.inner
                .register_raw_socket(stream.as_raw_socket(), token, interest)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (stream, token, interest);
            Err(unsupported_error())
        }
    }

    /// Updates the `token` and `interest` for an already-registered [`TcpStream`].
    ///
    /// Returns [`io::ErrorKind::InvalidInput`] if `token == ReactorToken(u64::MAX)`, or
    /// [`io::ErrorKind::NotFound`] if the socket is not currently registered.
    pub fn reregister_tcp_stream(
        &self,
        stream: &TcpStream,
        token: ReactorToken,
        interest: ReactorInterest,
    ) -> io::Result<()> {
        validate_user_token(token)?;
        #[cfg(unix)]
        {
            self.inner
                .reregister_raw(stream.as_raw_fd(), token, interest)
        }
        #[cfg(windows)]
        {
            self.inner
                .reregister_raw_socket(stream.as_raw_socket(), token, interest)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (stream, token, interest);
            Err(unsupported_error())
        }
    }

    /// Deregisters a [`TcpStream`] from this reactor.
    ///
    /// Idempotent: returns `Ok(())` if the socket is already deregistered.
    pub fn deregister_tcp_stream(&self, stream: &TcpStream) -> io::Result<()> {
        #[cfg(unix)]
        {
            self.inner.deregister_raw(stream.as_raw_fd())
        }
        #[cfg(windows)]
        {
            self.inner.deregister_raw_socket(stream.as_raw_socket())
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = stream;
            Err(unsupported_error())
        }
    }

    /// Registers a [`TcpListener`] for readiness notifications (typically
    /// [`ReactorInterest::READABLE`] for incoming connections).
    ///
    /// Returns [`io::ErrorKind::InvalidInput`] if `token == ReactorToken(u64::MAX)`, or
    /// [`io::ErrorKind::AlreadyExists`] if the listener is already registered.
    pub fn register_tcp_listener(
        &self,
        listener: &TcpListener,
        token: ReactorToken,
        interest: ReactorInterest,
    ) -> io::Result<()> {
        validate_user_token(token)?;
        #[cfg(unix)]
        {
            self.inner
                .register_raw(listener.as_raw_fd(), token, interest)
        }
        #[cfg(windows)]
        {
            self.inner
                .register_raw_socket(listener.as_raw_socket(), token, interest)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (listener, token, interest);
            Err(unsupported_error())
        }
    }

    /// Updates the `token` and `interest` for an already-registered [`TcpListener`].
    ///
    /// Returns [`io::ErrorKind::InvalidInput`] if `token == ReactorToken(u64::MAX)`, or
    /// [`io::ErrorKind::NotFound`] if the listener is not currently registered.
    pub fn reregister_tcp_listener(
        &self,
        listener: &TcpListener,
        token: ReactorToken,
        interest: ReactorInterest,
    ) -> io::Result<()> {
        validate_user_token(token)?;
        #[cfg(unix)]
        {
            self.inner
                .reregister_raw(listener.as_raw_fd(), token, interest)
        }
        #[cfg(windows)]
        {
            self.inner
                .reregister_raw_socket(listener.as_raw_socket(), token, interest)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (listener, token, interest);
            Err(unsupported_error())
        }
    }

    /// Deregisters a [`TcpListener`] from this reactor.
    ///
    /// Idempotent: returns `Ok(())` if the listener is already deregistered.
    pub fn deregister_tcp_listener(&self, listener: &TcpListener) -> io::Result<()> {
        #[cfg(unix)]
        {
            self.inner.deregister_raw(listener.as_raw_fd())
        }
        #[cfg(windows)]
        {
            self.inner.deregister_raw_socket(listener.as_raw_socket())
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = listener;
            Err(unsupported_error())
        }
    }

    /// Registers a [`UdpSocket`] for readiness notifications with the given `token` and `interest`.
    ///
    /// Returns [`io::ErrorKind::InvalidInput`] if `token == ReactorToken(u64::MAX)`, or
    /// [`io::ErrorKind::AlreadyExists`] if the socket is already registered.
    pub fn register_udp_socket(
        &self,
        socket: &UdpSocket,
        token: ReactorToken,
        interest: ReactorInterest,
    ) -> io::Result<()> {
        validate_user_token(token)?;
        #[cfg(unix)]
        {
            self.inner.register_raw(socket.as_raw_fd(), token, interest)
        }
        #[cfg(windows)]
        {
            self.inner
                .register_raw_socket(socket.as_raw_socket(), token, interest)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (socket, token, interest);
            Err(unsupported_error())
        }
    }

    /// Updates the `token` and `interest` for an already-registered [`UdpSocket`].
    ///
    /// Returns [`io::ErrorKind::InvalidInput`] if `token == ReactorToken(u64::MAX)`, or
    /// [`io::ErrorKind::NotFound`] if the socket is not currently registered.
    pub fn reregister_udp_socket(
        &self,
        socket: &UdpSocket,
        token: ReactorToken,
        interest: ReactorInterest,
    ) -> io::Result<()> {
        validate_user_token(token)?;
        #[cfg(unix)]
        {
            self.inner
                .reregister_raw(socket.as_raw_fd(), token, interest)
        }
        #[cfg(windows)]
        {
            self.inner
                .reregister_raw_socket(socket.as_raw_socket(), token, interest)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (socket, token, interest);
            Err(unsupported_error())
        }
    }

    /// Deregisters a [`UdpSocket`] from this reactor.
    ///
    /// Idempotent: returns `Ok(())` if the socket is already deregistered.
    pub fn deregister_udp_socket(&self, socket: &UdpSocket) -> io::Result<()> {
        #[cfg(unix)]
        {
            self.inner.deregister_raw(socket.as_raw_fd())
        }
        #[cfg(windows)]
        {
            self.inner.deregister_raw_socket(socket.as_raw_socket())
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = socket;
            Err(unsupported_error())
        }
    }

    /// Registers a Unix file descriptor (such as a pipe or stdio handle) by raw descriptor number.
    ///
    /// Callers using [`TcpStream`], [`TcpListener`], or [`UdpSocket`] should prefer the typed
    /// registration methods above. Callers should deregister `fd` before closing it (or call
    /// [`Self::deregister_token`] to clean up tracking state if the descriptor was already closed).
    ///
    /// Returns [`io::ErrorKind::InvalidInput`] if `fd < 0` or `token == ReactorToken(u64::MAX)`.
    #[cfg(unix)]
    pub fn register_raw_fd(
        &self,
        fd: RawFd,
        token: ReactorToken,
        interest: ReactorInterest,
    ) -> io::Result<()> {
        validate_user_token(token)?;
        validate_raw_fd(fd)?;
        self.inner.register_raw(fd, token, interest)
    }

    /// Updates the `token` and `interest` for an already-registered Unix file descriptor.
    ///
    /// Returns [`io::ErrorKind::InvalidInput`] if `fd < 0` or `token == ReactorToken(u64::MAX)`,
    /// or [`io::ErrorKind::NotFound`] if `fd` is not currently registered.
    #[cfg(unix)]
    pub fn reregister_raw_fd(
        &self,
        fd: RawFd,
        token: ReactorToken,
        interest: ReactorInterest,
    ) -> io::Result<()> {
        validate_user_token(token)?;
        validate_raw_fd(fd)?;
        self.inner.reregister_raw(fd, token, interest)
    }

    /// Deregisters a Unix file descriptor by raw descriptor number.
    ///
    /// Idempotent: returns `Ok(())` if `fd` is already deregistered. Returns
    /// [`io::ErrorKind::InvalidInput`] if `fd < 0`.
    #[cfg(unix)]
    pub fn deregister_raw_fd(&self, fd: RawFd) -> io::Result<()> {
        validate_raw_fd(fd)?;
        self.inner.deregister_raw(fd)
    }

    /// Registers any Unix handle implementing [`AsFd`] (such as pipes, child stdio streams, or
    /// [`std::io::Stdin`]).
    #[cfg(unix)]
    pub fn register_fd<F: AsFd>(
        &self,
        fd: &F,
        token: ReactorToken,
        interest: ReactorInterest,
    ) -> io::Result<()> {
        self.register_raw_fd(fd.as_fd().as_raw_fd(), token, interest)
    }

    /// Updates the `token` and `interest` for an already-registered Unix [`AsFd`] handle.
    #[cfg(unix)]
    pub fn reregister_fd<F: AsFd>(
        &self,
        fd: &F,
        token: ReactorToken,
        interest: ReactorInterest,
    ) -> io::Result<()> {
        self.reregister_raw_fd(fd.as_fd().as_raw_fd(), token, interest)
    }

    /// Deregisters a Unix [`AsFd`] handle from this reactor.
    #[cfg(unix)]
    pub fn deregister_fd<F: AsFd>(&self, fd: &F) -> io::Result<()> {
        self.deregister_raw_fd(fd.as_fd().as_raw_fd())
    }

    /// Deregisters any handle(s) currently tracked under `token`.
    ///
    /// Safe cleanup helper when the underlying socket or file descriptor has already been dropped
    /// (for example after receiving `error = true` from Windows `WSAPoll` `POLLNVAL`). Tolerates
    /// already-closed OS descriptors cleanly without returning `EBADF`/`ENOENT`.
    ///
    /// Returns [`io::ErrorKind::InvalidInput`] if `token == ReactorToken(u64::MAX)`.
    pub fn deregister_token(&self, token: ReactorToken) -> io::Result<()> {
        validate_user_token(token)?;
        self.inner.deregister_token(token)
    }

    /// Waits for readiness events on registered handles or a [`ReactorWaker::wake`] signal.
    ///
    /// Always clears `events` before populating newly observed non-waker events, and returns the
    /// number of non-waker events pushed into `events` (`0` on timeout or wakeup-only return).
    ///
    /// - `timeout == Some(Duration::ZERO)` performs an immediate non-blocking check.
    /// - `timeout == Some(d)` blocks for up to `d`, recomputing remaining time across `EINTR`
    ///   signal interruptions.
    /// - `timeout == None` blocks indefinitely until at least one handle becomes ready or
    ///   [`ReactorWaker::wake`] is invoked.
    ///
    /// If [`ReactorWaker::wake`] was called before `poll`, `poll` drains the coalesced wakeup and
    /// returns promptly without missing the signal.
    pub fn poll(
        &self,
        events: &mut Vec<ReactorEvent>,
        timeout: Option<Duration>,
    ) -> io::Result<usize> {
        events.clear();
        self.inner.poll(events, timeout)
    }
}

// Compile-time guarantees that `OsReactor` and `ReactorWaker` are `Send + Sync`.
const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<OsReactor>();
    assert_send_sync::<ReactorWaker>();
};

#[inline]
fn validate_user_token(token: ReactorToken) -> io::Result<()> {
    if token.0 == RESERVED_WAKER_TOKEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "ReactorToken(u64::MAX) is reserved for the internal reactor waker",
        ));
    }
    Ok(())
}

#[cfg(unix)]
#[inline]
fn validate_raw_fd(fd: RawFd) -> io::Result<()> {
    if fd < 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "file descriptor must be non-negative",
        ));
    }
    Ok(())
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly",
    target_os = "windows"
)))]
fn unsupported_error() -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        "OsReactor is not supported on this target platform",
    )
}

/// Converts a positive duration to a millisecond poll timeout (`epoll_wait` / `WSAPoll`),
/// ceiling-rounding sub-millisecond remainders to avoid premature zero-timeout returns and
/// clamping large durations to `i32::MAX`.
#[cfg(any(test, target_os = "linux", target_os = "windows"))]
fn duration_to_poll_ms(d: Duration) -> i32 {
    if d.is_zero() {
        return 0;
    }
    let ms = d.as_millis();
    let ceil_ms = if !d.subsec_nanos().is_multiple_of(1_000_000) {
        ms.saturating_add(1)
    } else {
        ms
    };
    i32::try_from(ceil_ms).unwrap_or(i32::MAX)
}

/// Represents the effective timeout strategy for a `poll` invocation.
#[cfg(any(
    test,
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly",
    target_os = "windows"
))]
#[derive(Clone, Copy, Debug)]
enum PollDeadline {
    Infinite,
    Immediate,
    Until(Instant),
}

#[cfg(any(
    test,
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly",
    target_os = "windows"
))]
impl PollDeadline {
    fn from_timeout(timeout: Option<Duration>) -> Self {
        match timeout {
            None => Self::Infinite,
            Some(d) if d.is_zero() => Self::Immediate,
            Some(d) => match Instant::now().checked_add(d) {
                Some(deadline) => Self::Until(deadline),
                None => Self::Infinite,
            },
        }
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    fn remaining_ms(self, first_attempt: bool) -> Option<i32> {
        match self {
            Self::Infinite => Some(-1),
            Self::Immediate => {
                if first_attempt {
                    Some(0)
                } else {
                    None
                }
            }
            Self::Until(deadline) => {
                let now = Instant::now();
                if now >= deadline {
                    if first_attempt { Some(0) } else { None }
                } else {
                    Some(duration_to_poll_ms(deadline.saturating_duration_since(now)))
                }
            }
        }
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly"
    ))]
    fn remaining_duration(self, first_attempt: bool) -> Option<Option<Duration>> {
        match self {
            Self::Infinite => Some(None),
            Self::Immediate => {
                if first_attempt {
                    Some(Some(Duration::ZERO))
                } else {
                    None
                }
            }
            Self::Until(deadline) => {
                let now = Instant::now();
                if now >= deadline {
                    if first_attempt {
                        Some(Some(Duration::ZERO))
                    } else {
                        None
                    }
                } else {
                    Some(Some(deadline.saturating_duration_since(now)))
                }
            }
        }
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly",
        target_os = "windows"
    ))]
    fn is_expired(self) -> bool {
        match self {
            Self::Infinite => false,
            Self::Immediate => true,
            Self::Until(deadline) => Instant::now() >= deadline,
        }
    }
}

/// Compact reverse-mapping bucket for `token -> handle(s)` lookup without heap allocation in the
/// common 1:1 case.
#[cfg(any(
    test,
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly",
    target_os = "windows"
))]
enum TokenTargets<K> {
    One(K),
    Many(Vec<K>),
}

/// Per-handle registration metadata tracked by reactor backends.
#[cfg(any(
    test,
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly",
    target_os = "windows"
))]
#[derive(Clone, Copy, Debug)]
struct RegisteredEntry {
    token: ReactorToken,
    #[cfg(not(target_os = "linux"))]
    interest: ReactorInterest,
    #[cfg(target_os = "linux")]
    active_in_kernel: bool,
}

/// Bidirectional registration table (`handle -> entry`, `token -> handle(s)`).
#[cfg(any(
    test,
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly",
    target_os = "windows"
))]
struct RegistrationTable<K: Copy + Eq + Hash> {
    entries: HashMap<K, RegisteredEntry>,
    by_token: HashMap<ReactorToken, TokenTargets<K>>,
}

#[cfg(any(
    test,
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly",
    target_os = "windows"
))]
impl<K: Copy + Eq + Hash> RegistrationTable<K> {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            by_token: HashMap::new(),
        }
    }

    #[cfg(any(test, not(target_os = "windows")))]
    fn len(&self) -> usize {
        self.entries.len()
    }

    fn contains_key(&self, key: &K) -> bool {
        self.entries.contains_key(key)
    }

    #[cfg(any(test, not(target_os = "windows")))]
    fn get(&self, key: &K) -> Option<&RegisteredEntry> {
        self.entries.get(key)
    }

    fn insert(&mut self, key: K, entry: RegisteredEntry) {
        if let Some(old) = self.entries.insert(key, entry) {
            self.detach_token_key(old.token, key);
        }
        self.attach_token_key(entry.token, key);
    }

    fn update(&mut self, key: K, new_entry: RegisteredEntry) {
        if let Some(slot) = self.entries.get_mut(&key) {
            let old_token = slot.token;
            *slot = new_entry;
            if old_token != new_entry.token {
                self.detach_token_key(old_token, key);
                self.attach_token_key(new_entry.token, key);
            }
        }
    }

    fn remove_key(&mut self, key: K) -> Option<RegisteredEntry> {
        let entry = self.entries.remove(&key)?;
        self.detach_token_key(entry.token, key);
        Some(entry)
    }

    fn remove_token(&mut self, token: ReactorToken) -> Vec<(K, RegisteredEntry)> {
        let Some(targets) = self.by_token.remove(&token) else {
            return Vec::new();
        };
        let mut removed = Vec::new();
        match targets {
            TokenTargets::One(key) => {
                if let Some(entry) = self.entries.remove(&key) {
                    removed.push((key, entry));
                }
            }
            TokenTargets::Many(keys) => {
                for key in keys {
                    if let Some(entry) = self.entries.remove(&key) {
                        removed.push((key, entry));
                    }
                }
            }
        }
        removed
    }

    fn attach_token_key(&mut self, token: ReactorToken, key: K) {
        match self.by_token.get_mut(&token) {
            None => {
                self.by_token.insert(token, TokenTargets::One(key));
            }
            Some(TokenTargets::One(existing)) => {
                if *existing != key {
                    let first = *existing;
                    self.by_token
                        .insert(token, TokenTargets::Many(vec![first, key]));
                }
            }
            Some(TokenTargets::Many(keys)) => {
                if !keys.contains(&key) {
                    keys.push(key);
                }
            }
        }
    }

    fn detach_token_key(&mut self, token: ReactorToken, key: K) {
        let mut remove_bucket = false;
        let mut collapse_to_one = None;
        if let Some(targets) = self.by_token.get_mut(&token) {
            match targets {
                TokenTargets::One(existing) => {
                    if *existing == key {
                        remove_bucket = true;
                    }
                }
                TokenTargets::Many(keys) => {
                    keys.retain(|&k| k != key);
                    if keys.is_empty() {
                        remove_bucket = true;
                    } else if keys.len() == 1 {
                        collapse_to_one = Some(keys[0]);
                    }
                }
            }
        }
        if remove_bucket {
            self.by_token.remove(&token);
        } else if let Some(remaining) = collapse_to_one {
            self.by_token.insert(token, TokenTargets::One(remaining));
        }
    }
}

// =============================================================================
// Platform Backend: Linux (`epoll` + `eventfd`)
// =============================================================================

#[cfg(target_os = "linux")]
mod backend {
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::sync::{Arc, Mutex, RwLock};
    use std::time::Duration;

    use super::{
        PollDeadline, RESERVED_WAKER_TOKEN, ReactorEvent, ReactorInterest, ReactorToken,
        RegisteredEntry, RegistrationTable,
    };

    const MIN_EPOLL_BATCH: usize = 64;
    const MAX_EPOLL_BATCH: usize = 4096;

    struct LinuxWakerInner {
        /// Owned `eventfd` guarded by an `RwLock`. `wake()` and `drain()` hold the read lock for
        /// their non-blocking syscall; `BackendReactor::drop` takes the write lock and drops the
        /// `OwnedFd` immediately so a waker outliving the reactor can never touch a closed or
        /// recycled FD.
        event_fd: RwLock<Option<OwnedFd>>,
        /// Coalescing state: `true` iff `eventfd` currently holds an undrained wakeup.
        pending: Mutex<bool>,
    }

    #[derive(Clone)]
    pub(super) struct BackendWaker {
        inner: Arc<LinuxWakerInner>,
    }

    impl BackendWaker {
        pub(super) fn wake(&self) -> io::Result<()> {
            let fd_guard = self
                .inner
                .event_fd
                .read()
                .unwrap_or_else(|e| e.into_inner());
            let Some(event_fd) = fd_guard.as_ref() else {
                return Ok(());
            };
            let mut pending = self.inner.pending.lock().unwrap_or_else(|e| e.into_inner());
            if *pending {
                return Ok(());
            }
            write_eventfd(event_fd.as_raw_fd())?;
            *pending = true;
            Ok(())
        }
    }

    pub(super) struct BackendReactor {
        epoll_fd: Option<OwnedFd>,
        waker: Arc<LinuxWakerInner>,
        registrations: Mutex<RegistrationTable<RawFd>>,
        poll_scratch: Mutex<Vec<libc::epoll_event>>,
    }

    impl Drop for BackendReactor {
        fn drop(&mut self) {
            // Close epoll first, then take the write lock on event_fd so any in-flight non-blocking
            // `wake()` finishes before closing `event_fd`.
            self.epoll_fd = None;
            let mut fd_guard = self
                .waker
                .event_fd
                .write()
                .unwrap_or_else(|e| e.into_inner());
            *fd_guard = None;
        }
    }

    impl BackendReactor {
        pub(super) fn new() -> io::Result<Self> {
            // SAFETY: `epoll_create1` with `EPOLL_CLOEXEC` is a standard Linux syscall taking no
            // pointers and returning a newly owned FD or `-1`.
            let ep_raw = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
            if ep_raw < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `ep_raw >= 0` is a freshly created file descriptor owned exclusively by us.
            let epoll_fd = unsafe { OwnedFd::from_raw_fd(ep_raw) };

            // SAFETY: `eventfd` returns a freshly created non-blocking CLOEXEC descriptor or `-1`.
            let ev_raw = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
            if ev_raw < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `ev_raw >= 0` is a freshly created file descriptor owned exclusively by us.
            let event_fd = unsafe { OwnedFd::from_raw_fd(ev_raw) };

            let mut waker_ev = libc::epoll_event {
                events: libc::EPOLLIN as u32,
                u64: RESERVED_WAKER_TOKEN,
            };
            // SAFETY: Both `epoll_fd` and `event_fd` are valid open FDs and `waker_ev` is valid.
            let rc = unsafe {
                libc::epoll_ctl(
                    epoll_fd.as_raw_fd(),
                    libc::EPOLL_CTL_ADD,
                    event_fd.as_raw_fd(),
                    &mut waker_ev,
                )
            };
            if rc < 0 {
                return Err(io::Error::last_os_error());
            }

            Ok(Self {
                epoll_fd: Some(epoll_fd),
                waker: Arc::new(LinuxWakerInner {
                    event_fd: RwLock::new(Some(event_fd)),
                    pending: Mutex::new(false),
                }),
                registrations: Mutex::new(RegistrationTable::new()),
                poll_scratch: Mutex::new(Vec::with_capacity(MIN_EPOLL_BATCH)),
            })
        }

        #[inline]
        fn epoll_raw_fd(&self) -> RawFd {
            self.epoll_fd
                .as_ref()
                .expect("epoll_fd is valid until Drop")
                .as_raw_fd()
        }

        pub(super) fn waker(&self) -> BackendWaker {
            BackendWaker {
                inner: Arc::clone(&self.waker),
            }
        }

        pub(super) fn register_raw(
            &self,
            fd: RawFd,
            token: ReactorToken,
            interest: ReactorInterest,
        ) -> io::Result<()> {
            let mut table = self.registrations.lock().unwrap_or_else(|e| e.into_inner());
            if !interest.is_empty() {
                let mut ev = libc::epoll_event {
                    events: interest_to_epoll_events(interest),
                    u64: token.0,
                };
                // SAFETY: `epoll_raw_fd()` is valid while `&self` is alive, and `&mut ev` is valid.
                let rc = unsafe {
                    libc::epoll_ctl(self.epoll_raw_fd(), libc::EPOLL_CTL_ADD, fd, &mut ev)
                };
                if rc < 0 {
                    return Err(io::Error::last_os_error());
                }
                // `EPOLL_CTL_ADD` succeeded, so even if `table` held a stale record from a
                // previously closed FD that reused this integer, `insert` replaces it cleanly.
                table.insert(
                    fd,
                    RegisteredEntry {
                        token,
                        active_in_kernel: true,
                    },
                );
            } else {
                if table.contains_key(&fd) {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "file descriptor is already registered in reactor",
                    ));
                }
                validate_fd_open(fd)?;
                table.insert(
                    fd,
                    RegisteredEntry {
                        token,
                        active_in_kernel: false,
                    },
                );
            }
            Ok(())
        }

        pub(super) fn reregister_raw(
            &self,
            fd: RawFd,
            token: ReactorToken,
            interest: ReactorInterest,
        ) -> io::Result<()> {
            let mut table = self.registrations.lock().unwrap_or_else(|e| e.into_inner());
            let Some(&existing) = table.get(&fd) else {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "file descriptor is not registered in reactor",
                ));
            };

            let new_active = !interest.is_empty();
            match (existing.active_in_kernel, new_active) {
                (true, true) => {
                    let mut ev = libc::epoll_event {
                        events: interest_to_epoll_events(interest),
                        u64: token.0,
                    };
                    // SAFETY: `epoll_raw_fd()` is valid while `&self` is alive.
                    let rc = unsafe {
                        libc::epoll_ctl(self.epoll_raw_fd(), libc::EPOLL_CTL_MOD, fd, &mut ev)
                    };
                    if rc < 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                (false, true) => {
                    let mut ev = libc::epoll_event {
                        events: interest_to_epoll_events(interest),
                        u64: token.0,
                    };
                    // SAFETY: `epoll_raw_fd()` is valid while `&self` is alive.
                    let rc = unsafe {
                        libc::epoll_ctl(self.epoll_raw_fd(), libc::EPOLL_CTL_ADD, fd, &mut ev)
                    };
                    if rc < 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                (true, false) => {
                    // SAFETY: `EPOLL_CTL_DEL` ignores the event pointer on Linux >= 2.6.9.
                    let rc = unsafe {
                        libc::epoll_ctl(
                            self.epoll_raw_fd(),
                            libc::EPOLL_CTL_DEL,
                            fd,
                            std::ptr::null_mut(),
                        )
                    };
                    if rc < 0 {
                        return Err(io::Error::last_os_error());
                    }
                }
                (false, false) => {
                    validate_fd_open(fd)?;
                }
            }

            table.update(
                fd,
                RegisteredEntry {
                    token,
                    active_in_kernel: new_active,
                },
            );
            Ok(())
        }

        pub(super) fn deregister_raw(&self, fd: RawFd) -> io::Result<()> {
            let mut table = self.registrations.lock().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = table.remove_key(fd) else {
                return Ok(());
            };
            if entry.active_in_kernel {
                epoll_del_ignore_missing(self.epoll_raw_fd(), fd)?;
            }
            Ok(())
        }

        pub(super) fn deregister_token(&self, token: ReactorToken) -> io::Result<()> {
            let mut table = self.registrations.lock().unwrap_or_else(|e| e.into_inner());
            let removed = table.remove_token(token);
            for (fd, entry) in removed {
                if entry.active_in_kernel {
                    epoll_del_ignore_missing(self.epoll_raw_fd(), fd)?;
                }
            }
            Ok(())
        }

        pub(super) fn poll(
            &self,
            events: &mut Vec<ReactorEvent>,
            timeout: Option<Duration>,
        ) -> io::Result<usize> {
            let mut scratch = self.poll_scratch.lock().unwrap_or_else(|e| e.into_inner());
            let registered = self
                .registrations
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len();
            let batch_len = registered
                .saturating_add(1)
                .clamp(MIN_EPOLL_BATCH, MAX_EPOLL_BATCH);
            scratch.resize(batch_len, libc::epoll_event { events: 0, u64: 0 });

            let deadline = PollDeadline::from_timeout(timeout);
            let mut first_attempt = true;

            loop {
                let Some(timeout_ms) = deadline.remaining_ms(first_attempt) else {
                    return Ok(0);
                };
                first_attempt = false;

                // SAFETY: `epoll_raw_fd()` is valid while `&self` is borrowed and `scratch` is an
                // initialized mutable slice of `batch_len` `epoll_event`s.
                let n = unsafe {
                    libc::epoll_wait(
                        self.epoll_raw_fd(),
                        scratch.as_mut_ptr(),
                        batch_len as libc::c_int,
                        timeout_ms,
                    )
                };

                if n < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        if deadline.is_expired() {
                            return Ok(0);
                        }
                        continue;
                    }
                    return Err(err);
                }

                if n == 0 {
                    if timeout_ms == i32::MAX && !deadline.is_expired() {
                        continue;
                    }
                    return Ok(0);
                }

                let mut saw_waker = false;
                for ev in &scratch[..n as usize] {
                    // Copy fields by value (`epoll_event` is `#[repr(C, packed)]` on x86_64).
                    let token_raw = ev.u64;
                    let bits = ev.events;
                    if token_raw == RESERVED_WAKER_TOKEN {
                        saw_waker = true;
                        continue;
                    }
                    events.push(ReactorEvent {
                        token: ReactorToken(token_raw),
                        readable: (bits & (libc::EPOLLIN as u32)) != 0,
                        writable: (bits & (libc::EPOLLOUT as u32)) != 0,
                        hangup: (bits & ((libc::EPOLLHUP | libc::EPOLLRDHUP) as u32)) != 0,
                        error: (bits & (libc::EPOLLERR as u32)) != 0,
                    });
                }

                if saw_waker {
                    self.drain_wakeup()?;
                }

                return Ok(events.len());
            }
        }

        fn drain_wakeup(&self) -> io::Result<()> {
            let fd_guard = self
                .waker
                .event_fd
                .read()
                .unwrap_or_else(|e| e.into_inner());
            let Some(event_fd) = fd_guard.as_ref() else {
                return Ok(());
            };
            let mut pending = self.waker.pending.lock().unwrap_or_else(|e| e.into_inner());
            drain_eventfd(event_fd.as_raw_fd())?;
            *pending = false;
            Ok(())
        }
    }

    #[inline]
    fn interest_to_epoll_events(interest: ReactorInterest) -> u32 {
        let mut ev: u32 = 0;
        if interest.is_readable() {
            ev |= (libc::EPOLLIN | libc::EPOLLRDHUP) as u32;
        }
        if interest.is_writable() {
            ev |= libc::EPOLLOUT as u32;
        }
        ev
    }

    fn validate_fd_open(fd: RawFd) -> io::Result<()> {
        // SAFETY: `fcntl(fd, F_GETFD)` is a read-only descriptor validity check.
        let rc = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn epoll_del_ignore_missing(epfd: RawFd, fd: RawFd) -> io::Result<()> {
        // SAFETY: `EPOLL_CTL_DEL` with null event pointer is valid on Linux >= 2.6.9.
        let rc = unsafe { libc::epoll_ctl(epfd, libc::EPOLL_CTL_DEL, fd, std::ptr::null_mut()) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::ENOENT) | Some(libc::EBADF) => Ok(()),
                _ => Err(err),
            }
        } else {
            Ok(())
        }
    }

    fn write_eventfd(fd: RawFd) -> io::Result<()> {
        let value: u64 = 1;
        loop {
            // SAFETY: `fd` is a valid non-blocking `eventfd` guarded by `RwLock` read lock, and
            // `&value` points to 8 readable bytes.
            let n = unsafe {
                libc::write(
                    fd,
                    (&raw const value).cast::<libc::c_void>(),
                    size_of::<u64>(),
                )
            };
            if n == size_of::<u64>() as isize {
                return Ok(());
            }
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                if err.kind() == io::ErrorKind::WouldBlock {
                    // Counter is already saturated (already signaled).
                    return Ok(());
                }
                return Err(err);
            }
            return Err(io::Error::other("short write to eventfd"));
        }
    }

    fn drain_eventfd(fd: RawFd) -> io::Result<()> {
        let mut value: u64 = 0;
        loop {
            // SAFETY: `fd` is a valid non-blocking `eventfd` guarded by `RwLock` read lock, and
            // `&mut value` points to 8 writable bytes.
            let n = unsafe {
                libc::read(
                    fd,
                    (&raw mut value).cast::<libc::c_void>(),
                    size_of::<u64>(),
                )
            };
            if n >= 0 {
                // For a non-semaphore `eventfd`, a single read resets the kernel counter to zero.
                return Ok(());
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if err.kind() == io::ErrorKind::WouldBlock {
                return Ok(());
            }
            return Err(err);
        }
    }
}

// =============================================================================
// Platform Backend: macOS / BSD (`kqueue` + `EVFILT_USER`)
// =============================================================================

#[cfg(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly"
))]
mod backend {
    use std::collections::HashMap;
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::sync::{Arc, Mutex, RwLock};
    use std::time::Duration;

    use super::{
        PollDeadline, ReactorEvent, ReactorInterest, ReactorToken, RegisteredEntry,
        RegistrationTable,
    };

    const WAKER_IDENT: libc::uintptr_t = 0;
    const MIN_KQUEUE_BATCH: usize = 64;
    const MAX_KQUEUE_BATCH: usize = 4096;
    /// Cap individual `kevent` timeout chunks to 1 day so Darwin/XNU never rejects huge `tv_sec`
    /// values with `EINVAL`.
    const MAX_KQUEUE_TIMEOUT_SECS: u64 = 86_400;

    struct KqueueWakerInner {
        /// Owned kqueue descriptor guarded by an `RwLock`. `wake()` holds the read lock while
        /// submitting the non-blocking `EVFILT_USER` trigger; `BackendReactor::drop` takes the
        /// write lock and drops the `OwnedFd` immediately so a waker outliving the reactor can
        /// never invoke `kevent` on a closed or recycled FD.
        kq_fd: RwLock<Option<OwnedFd>>,
        /// Coalescing state: `true` iff `EVFILT_USER` currently holds an undrained trigger.
        pending: Mutex<bool>,
    }

    #[derive(Clone)]
    pub(super) struct BackendWaker {
        inner: Arc<KqueueWakerInner>,
    }

    impl BackendWaker {
        pub(super) fn wake(&self) -> io::Result<()> {
            let fd_guard = self.inner.kq_fd.read().unwrap_or_else(|e| e.into_inner());
            let Some(kq_fd) = fd_guard.as_ref() else {
                return Ok(());
            };
            let mut pending = self.inner.pending.lock().unwrap_or_else(|e| e.into_inner());
            if *pending {
                return Ok(());
            }
            let trigger = build_kevent(WAKER_IDENT, libc::EVFILT_USER, 0, libc::NOTE_TRIGGER, 0);
            loop {
                // SAFETY: `kq_fd` is valid under the read guard, `trigger` is valid, and
                // `nevents = 0` submits the trigger without consuming pending events.
                #[allow(clippy::unnecessary_cast)]
                let rc = unsafe {
                    libc::kevent(
                        kq_fd.as_raw_fd(),
                        &raw const trigger,
                        1 as _,
                        std::ptr::null_mut(),
                        0 as _,
                        std::ptr::null(),
                    )
                };
                if rc < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(err);
                }
                break;
            }
            *pending = true;
            Ok(())
        }
    }

    struct KqueuePollScratch {
        events: Vec<libc::kevent>,
        coalesce: HashMap<ReactorToken, usize>,
    }

    // SAFETY: `KqueuePollScratch` is only ever accessed under a `Mutex` and the `udata` pointer
    // field inside `libc::kevent` exclusively carries opaque `ReactorToken` integer values that
    // are never dereferenced.
    unsafe impl Send for KqueuePollScratch {}

    pub(super) struct BackendReactor {
        /// Cached raw descriptor equal to `waker.kq_fd` for the entire lifetime of `&self` (until
        /// `Drop` takes `waker.kq_fd.write()`).
        kq_raw: RawFd,
        waker: Arc<KqueueWakerInner>,
        registrations: Mutex<RegistrationTable<RawFd>>,
        poll_scratch: Mutex<KqueuePollScratch>,
    }

    impl Drop for BackendReactor {
        fn drop(&mut self) {
            let mut fd_guard = self.waker.kq_fd.write().unwrap_or_else(|e| e.into_inner());
            *fd_guard = None;
        }
    }

    impl BackendReactor {
        pub(super) fn new() -> io::Result<Self> {
            // SAFETY: `kqueue()` takes no arguments and returns a new owned FD or `-1`.
            let kq_raw = unsafe { libc::kqueue() };
            if kq_raw < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `kq_raw >= 0` is a freshly created kqueue descriptor owned exclusively by us.
            let kq_fd = unsafe { OwnedFd::from_raw_fd(kq_raw) };

            // Mark `FD_CLOEXEC` immediately.
            // SAFETY: `kq_raw` is valid and open.
            let flags = unsafe { libc::fcntl(kq_raw, libc::F_GETFD) };
            if flags < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `kq_raw` is valid and open.
            if unsafe { libc::fcntl(kq_raw, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
                return Err(io::Error::last_os_error());
            }

            // Register the `EVFILT_USER` waker event with `EV_CLEAR` so receiving it clears the
            // trigger automatically.
            let register_waker = build_kevent(
                WAKER_IDENT,
                libc::EVFILT_USER,
                libc::EV_ADD | libc::EV_CLEAR | libc::EV_RECEIPT,
                0,
                0,
            );
            apply_kqueue_changes(kq_raw, &[register_waker], false)?;

            Ok(Self {
                kq_raw,
                waker: Arc::new(KqueueWakerInner {
                    kq_fd: RwLock::new(Some(kq_fd)),
                    pending: Mutex::new(false),
                }),
                registrations: Mutex::new(RegistrationTable::new()),
                poll_scratch: Mutex::new(KqueuePollScratch {
                    events: Vec::with_capacity(MIN_KQUEUE_BATCH),
                    coalesce: HashMap::new(),
                }),
            })
        }

        pub(super) fn waker(&self) -> BackendWaker {
            BackendWaker {
                inner: Arc::clone(&self.waker),
            }
        }

        pub(super) fn register_raw(
            &self,
            fd: RawFd,
            token: ReactorToken,
            interest: ReactorInterest,
        ) -> io::Result<()> {
            let mut table = self.registrations.lock().unwrap_or_else(|e| e.into_inner());
            if table.contains_key(&fd) {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "file descriptor is already registered in reactor",
                ));
            }

            if interest.is_empty() {
                validate_fd_open(fd)?;
                table.insert(fd, RegisteredEntry { token, interest });
                return Ok(());
            }

            let mut changes = [zeroed_kevent(); 2];
            let mut count = 0usize;
            if interest.is_readable() {
                changes[count] = build_kevent(
                    fd as libc::uintptr_t,
                    libc::EVFILT_READ,
                    libc::EV_ADD | libc::EV_ENABLE | libc::EV_RECEIPT,
                    0,
                    token.0,
                );
                count += 1;
            }
            if interest.is_writable() {
                changes[count] = build_kevent(
                    fd as libc::uintptr_t,
                    libc::EVFILT_WRITE,
                    libc::EV_ADD | libc::EV_ENABLE | libc::EV_RECEIPT,
                    0,
                    token.0,
                );
                count += 1;
            }

            apply_kqueue_changes_with_rollback(self.kq_raw, &changes[..count])?;
            table.insert(fd, RegisteredEntry { token, interest });
            Ok(())
        }

        pub(super) fn reregister_raw(
            &self,
            fd: RawFd,
            token: ReactorToken,
            interest: ReactorInterest,
        ) -> io::Result<()> {
            let mut table = self.registrations.lock().unwrap_or_else(|e| e.into_inner());
            let Some(&existing) = table.get(&fd) else {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "file descriptor is not registered in reactor",
                ));
            };

            let token_changed = existing.token != token;
            let mut changes = [zeroed_kevent(); 2];
            let mut rollbacks = [None; 2];
            let mut count = 0usize;

            match (existing.interest.is_readable(), interest.is_readable()) {
                (false, true) => {
                    changes[count] = build_kevent(
                        fd as libc::uintptr_t,
                        libc::EVFILT_READ,
                        libc::EV_ADD | libc::EV_ENABLE | libc::EV_RECEIPT,
                        0,
                        token.0,
                    );
                    rollbacks[count] = Some(build_kevent(
                        fd as libc::uintptr_t,
                        libc::EVFILT_READ,
                        libc::EV_DELETE | libc::EV_RECEIPT,
                        0,
                        0,
                    ));
                    count += 1;
                }
                (true, true) if token_changed => {
                    changes[count] = build_kevent(
                        fd as libc::uintptr_t,
                        libc::EVFILT_READ,
                        libc::EV_ADD | libc::EV_ENABLE | libc::EV_RECEIPT,
                        0,
                        token.0,
                    );
                    rollbacks[count] = Some(build_kevent(
                        fd as libc::uintptr_t,
                        libc::EVFILT_READ,
                        libc::EV_ADD | libc::EV_ENABLE | libc::EV_RECEIPT,
                        0,
                        existing.token.0,
                    ));
                    count += 1;
                }
                (true, false) => {
                    changes[count] = build_kevent(
                        fd as libc::uintptr_t,
                        libc::EVFILT_READ,
                        libc::EV_DELETE | libc::EV_RECEIPT,
                        0,
                        0,
                    );
                    rollbacks[count] = Some(build_kevent(
                        fd as libc::uintptr_t,
                        libc::EVFILT_READ,
                        libc::EV_ADD | libc::EV_ENABLE | libc::EV_RECEIPT,
                        0,
                        existing.token.0,
                    ));
                    count += 1;
                }
                _ => {}
            }

            match (existing.interest.is_writable(), interest.is_writable()) {
                (false, true) => {
                    changes[count] = build_kevent(
                        fd as libc::uintptr_t,
                        libc::EVFILT_WRITE,
                        libc::EV_ADD | libc::EV_ENABLE | libc::EV_RECEIPT,
                        0,
                        token.0,
                    );
                    rollbacks[count] = Some(build_kevent(
                        fd as libc::uintptr_t,
                        libc::EVFILT_WRITE,
                        libc::EV_DELETE | libc::EV_RECEIPT,
                        0,
                        0,
                    ));
                    count += 1;
                }
                (true, true) if token_changed => {
                    changes[count] = build_kevent(
                        fd as libc::uintptr_t,
                        libc::EVFILT_WRITE,
                        libc::EV_ADD | libc::EV_ENABLE | libc::EV_RECEIPT,
                        0,
                        token.0,
                    );
                    rollbacks[count] = Some(build_kevent(
                        fd as libc::uintptr_t,
                        libc::EVFILT_WRITE,
                        libc::EV_ADD | libc::EV_ENABLE | libc::EV_RECEIPT,
                        0,
                        existing.token.0,
                    ));
                    count += 1;
                }
                (true, false) => {
                    changes[count] = build_kevent(
                        fd as libc::uintptr_t,
                        libc::EVFILT_WRITE,
                        libc::EV_DELETE | libc::EV_RECEIPT,
                        0,
                        0,
                    );
                    rollbacks[count] = Some(build_kevent(
                        fd as libc::uintptr_t,
                        libc::EVFILT_WRITE,
                        libc::EV_ADD | libc::EV_ENABLE | libc::EV_RECEIPT,
                        0,
                        existing.token.0,
                    ));
                    count += 1;
                }
                _ => {}
            }

            if count > 0 {
                apply_kqueue_changes_with_explicit_rollback(
                    self.kq_raw,
                    &changes[..count],
                    &rollbacks[..count],
                )?;
            } else if interest.is_empty() {
                validate_fd_open(fd)?;
            }

            table.update(fd, RegisteredEntry { token, interest });
            Ok(())
        }

        pub(super) fn deregister_raw(&self, fd: RawFd) -> io::Result<()> {
            let mut table = self.registrations.lock().unwrap_or_else(|e| e.into_inner());
            let Some(entry) = table.remove_key(fd) else {
                return Ok(());
            };
            self.delete_entry_filters(fd, entry.interest)
        }

        pub(super) fn deregister_token(&self, token: ReactorToken) -> io::Result<()> {
            let mut table = self.registrations.lock().unwrap_or_else(|e| e.into_inner());
            let removed = table.remove_token(token);
            for (fd, entry) in removed {
                self.delete_entry_filters(fd, entry.interest)?;
            }
            Ok(())
        }

        fn delete_entry_filters(&self, fd: RawFd, interest: ReactorInterest) -> io::Result<()> {
            let mut changes = [zeroed_kevent(); 2];
            let mut count = 0usize;
            if interest.is_readable() {
                changes[count] = build_kevent(
                    fd as libc::uintptr_t,
                    libc::EVFILT_READ,
                    libc::EV_DELETE | libc::EV_RECEIPT,
                    0,
                    0,
                );
                count += 1;
            }
            if interest.is_writable() {
                changes[count] = build_kevent(
                    fd as libc::uintptr_t,
                    libc::EVFILT_WRITE,
                    libc::EV_DELETE | libc::EV_RECEIPT,
                    0,
                    0,
                );
                count += 1;
            }
            if count > 0 {
                apply_kqueue_changes(self.kq_raw, &changes[..count], true)?;
            }
            Ok(())
        }

        pub(super) fn poll(
            &self,
            events: &mut Vec<ReactorEvent>,
            timeout: Option<Duration>,
        ) -> io::Result<usize> {
            let mut scratch = self.poll_scratch.lock().unwrap_or_else(|e| e.into_inner());
            let registered = self
                .registrations
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len();
            // Each registered FD can yield up to two filters (`EVFILT_READ` + `EVFILT_WRITE`).
            let batch_len = registered
                .saturating_mul(2)
                .saturating_add(1)
                .clamp(MIN_KQUEUE_BATCH, MAX_KQUEUE_BATCH);
            scratch.events.resize(batch_len, zeroed_kevent());
            scratch.coalesce.clear();

            let deadline = PollDeadline::from_timeout(timeout);
            let mut first_attempt = true;

            loop {
                let Some(rem_opt) = deadline.remaining_duration(first_attempt) else {
                    return Ok(0);
                };
                first_attempt = false;

                let (ts_storage, ts_ptr, chunked) = match rem_opt {
                    None => (
                        libc::timespec {
                            tv_sec: 0,
                            tv_nsec: 0,
                        },
                        std::ptr::null(),
                        false,
                    ),
                    Some(rem) => {
                        let chunked = rem.as_secs() > MAX_KQUEUE_TIMEOUT_SECS;
                        let secs = rem.as_secs().min(MAX_KQUEUE_TIMEOUT_SECS);
                        let nsec = if chunked { 0 } else { rem.subsec_nanos() };
                        let ts = libc::timespec {
                            tv_sec: secs as libc::time_t,
                            tv_nsec: nsec as libc::c_long,
                        };
                        (ts, std::ptr::null(), chunked)
                    }
                };
                let timeout_ptr = if rem_opt.is_some() {
                    &raw const ts_storage
                } else {
                    ts_ptr
                };

                // SAFETY: `kq_raw` is valid for `&self`, `scratch.events` has `batch_len`
                // initialized entries, and `timeout_ptr` is either null or points to `ts_storage`.
                #[allow(clippy::unnecessary_cast)]
                let n = unsafe {
                    libc::kevent(
                        self.kq_raw,
                        std::ptr::null(),
                        0,
                        scratch.events.as_mut_ptr(),
                        batch_len as _,
                        timeout_ptr,
                    )
                };

                if n < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        if deadline.is_expired() {
                            return Ok(0);
                        }
                        continue;
                    }
                    return Err(err);
                }

                if n == 0 {
                    if chunked && !deadline.is_expired() {
                        continue;
                    }
                    return Ok(0);
                }

                let mut saw_waker = false;
                let KqueuePollScratch {
                    events: raw_events,
                    coalesce,
                } = &mut *scratch;

                for ev in &raw_events[..n as usize] {
                    if ev.filter == libc::EVFILT_USER {
                        saw_waker = true;
                        continue;
                    }

                    let token = self.extract_token(ev);
                    let is_eof = (ev.flags & libc::EV_EOF) != 0;
                    let is_err = (ev.flags & libc::EV_ERROR) != 0;

                    let mut readable = false;
                    let mut writable = false;
                    let mut hangup = false;
                    let mut error = false;

                    if ev.filter == libc::EVFILT_READ {
                        if is_err {
                            error = true;
                        } else if is_eof {
                            hangup = true;
                            if ev.fflags != 0 {
                                error = true;
                            }
                            if ev.data > 0 {
                                readable = true;
                            }
                        } else {
                            readable = true;
                        }
                    } else if ev.filter == libc::EVFILT_WRITE {
                        if is_err {
                            error = true;
                        } else if is_eof {
                            hangup = true;
                            if ev.fflags != 0 {
                                error = true;
                            }
                        } else {
                            writable = true;
                        }
                    } else {
                        continue;
                    }

                    if let Some(&idx) = coalesce.get(&token) {
                        let existing = &mut events[idx];
                        existing.readable |= readable;
                        existing.writable |= writable;
                        existing.hangup |= hangup;
                        existing.error |= error;
                    } else {
                        let idx = events.len();
                        coalesce.insert(token, idx);
                        events.push(ReactorEvent {
                            token,
                            readable,
                            writable,
                            hangup,
                            error,
                        });
                    }
                }

                if saw_waker {
                    let mut pending = self.waker.pending.lock().unwrap_or_else(|e| e.into_inner());
                    *pending = false;
                }

                return Ok(events.len());
            }
        }

        fn extract_token(&self, ev: &libc::kevent) -> ReactorToken {
            #[cfg(target_pointer_width = "64")]
            {
                ReactorToken(ev.udata as usize as u64)
            }
            #[cfg(not(target_pointer_width = "64"))]
            {
                let fd = ev.ident as RawFd;
                self.registrations
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&fd)
                    .map(|e| e.token)
                    .unwrap_or_else(|| ReactorToken(ev.udata as usize as u64))
            }
        }
    }

    #[inline]
    fn zeroed_kevent() -> libc::kevent {
        // SAFETY: `libc::kevent` is a plain C struct where all-zero bytes are valid.
        unsafe { std::mem::zeroed() }
    }

    #[allow(clippy::unnecessary_cast)]
    fn build_kevent<F, Fl>(
        ident: libc::uintptr_t,
        filter: F,
        flags: Fl,
        fflags: u32,
        token: u64,
    ) -> libc::kevent
    where
        F: Copy,
        Fl: Copy,
        libc::kevent: SetKeventFields<F, Fl>,
    {
        let mut ev = zeroed_kevent();
        ev.ident = ident;
        ev.set_fields(filter, flags, fflags, token);
        ev
    }

    trait SetKeventFields<F, Fl> {
        fn set_fields(&mut self, filter: F, flags: Fl, fflags: u32, token: u64);
    }

    #[cfg(not(target_os = "netbsd"))]
    impl SetKeventFields<i16, u16> for libc::kevent {
        #[inline]
        fn set_fields(&mut self, filter: i16, flags: u16, fflags: u32, token: u64) {
            self.filter = filter;
            self.flags = flags;
            self.fflags = fflags;
            self.udata = token as usize as *mut libc::c_void;
        }
    }

    #[cfg(target_os = "netbsd")]
    impl SetKeventFields<u32, u32> for libc::kevent {
        #[inline]
        fn set_fields(&mut self, filter: u32, flags: u32, fflags: u32, token: u64) {
            self.filter = filter;
            self.flags = flags;
            self.fflags = fflags;
            self.udata = token as usize as libc::intptr_t;
        }
    }

    fn validate_fd_open(fd: RawFd) -> io::Result<()> {
        // SAFETY: `fcntl(fd, F_GETFD)` is a read-only descriptor validity check.
        let rc = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    #[allow(clippy::unnecessary_cast)]
    fn apply_kqueue_changes(
        kq: RawFd,
        changes: &[libc::kevent],
        ignore_missing: bool,
    ) -> io::Result<()> {
        debug_assert!(changes.len() <= 2);
        let mut receipts = [zeroed_kevent(); 2];
        let n = loop {
            // SAFETY: `kq` is valid, `changes` and `receipts` have `changes.len()` elements.
            let rc = unsafe {
                libc::kevent(
                    kq,
                    changes.as_ptr(),
                    changes.len() as _,
                    receipts.as_mut_ptr(),
                    changes.len() as _,
                    std::ptr::null(),
                )
            };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            break rc as usize;
        };

        for receipt in &receipts[..n] {
            if (receipt.flags & libc::EV_ERROR) != 0 && receipt.data != 0 {
                let errno = receipt.data as i32;
                if ignore_missing && (errno == libc::ENOENT || errno == libc::EBADF) {
                    continue;
                }
                return Err(io::Error::from_raw_os_error(errno));
            }
        }
        Ok(())
    }

    fn apply_kqueue_changes_with_rollback(kq: RawFd, changes: &[libc::kevent]) -> io::Result<()> {
        let mut rollbacks = [None; 2];
        for (slot, ch) in rollbacks.iter_mut().zip(changes.iter()) {
            *slot = Some(build_kevent(
                ch.ident,
                ch.filter,
                libc::EV_DELETE | libc::EV_RECEIPT,
                0,
                0,
            ));
        }
        apply_kqueue_changes_with_explicit_rollback(kq, changes, &rollbacks[..changes.len()])
    }

    #[allow(clippy::unnecessary_cast)]
    fn apply_kqueue_changes_with_explicit_rollback(
        kq: RawFd,
        changes: &[libc::kevent],
        rollbacks: &[Option<libc::kevent>],
    ) -> io::Result<()> {
        debug_assert!(changes.len() <= 2);
        debug_assert_eq!(changes.len(), rollbacks.len());
        let mut receipts = [zeroed_kevent(); 2];
        let n = loop {
            // SAFETY: `kq` is valid, `changes` and `receipts` have `changes.len()` elements.
            let rc = unsafe {
                libc::kevent(
                    kq,
                    changes.as_ptr(),
                    changes.len() as _,
                    receipts.as_mut_ptr(),
                    changes.len() as _,
                    std::ptr::null(),
                )
            };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            break rc as usize;
        };

        let mut first_err: Option<io::Error> = None;
        for (i, receipt) in receipts[..n].iter().enumerate() {
            if (receipt.flags & libc::EV_ERROR) != 0 && receipt.data != 0 {
                first_err = Some(io::Error::from_raw_os_error(receipt.data as i32));
                // Roll back any preceding change in this batch that succeeded.
                for rollback in rollbacks[..i].iter().flatten() {
                    let _ = apply_kqueue_changes(kq, &[*rollback], true);
                }
                break;
            }
        }

        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}

// =============================================================================
// Platform Backend: Windows (`WSAPoll` + loopback UDP waker)
// =============================================================================

#[cfg(any(test, target_os = "windows"))]
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct WsaPollFd {
    fd: usize,
    events: i16,
    revents: i16,
}

#[cfg(all(any(test, target_os = "windows"), target_pointer_width = "64"))]
const _: () = {
    assert!(size_of::<WsaPollFd>() == 16);
    assert!(align_of::<WsaPollFd>() == 8);
    assert!(std::mem::offset_of!(WsaPollFd, fd) == 0);
    assert!(std::mem::offset_of!(WsaPollFd, events) == 8);
    assert!(std::mem::offset_of!(WsaPollFd, revents) == 10);
};

#[cfg(all(any(test, target_os = "windows"), target_pointer_width = "32"))]
const _: () = {
    assert!(size_of::<WsaPollFd>() == 8);
    assert!(align_of::<WsaPollFd>() == 4);
    assert!(std::mem::offset_of!(WsaPollFd, fd) == 0);
    assert!(std::mem::offset_of!(WsaPollFd, events) == 4);
    assert!(std::mem::offset_of!(WsaPollFd, revents) == 6);
};

#[cfg(target_os = "windows")]
mod backend {
    use std::io;
    use std::net::UdpSocket;
    use std::os::windows::io::{AsRawSocket, RawSocket};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, RwLock};
    use std::time::Duration;

    use super::{
        PollDeadline, ReactorEvent, ReactorInterest, ReactorToken, RegisteredEntry,
        RegistrationTable, WsaPollFd,
    };

    const POLLRDNORM: i16 = 0x0100;
    const POLLRDBAND: i16 = 0x0200;
    const POLLWRNORM: i16 = 0x0010;
    const POLLERR: i16 = 0x0001;
    const POLLHUP: i16 = 0x0002;
    const POLLNVAL: i16 = 0x0004;
    const WSAEINTR: i32 = 10004;

    #[link(name = "ws2_32")]
    unsafe extern "system" {
        fn WSAPoll(fd_array: *mut WsaPollFd, fds: u32, timeout: i32) -> i32;
        fn WSAGetLastError() -> i32;
    }

    #[derive(Default)]
    struct WindowsWakeFlags {
        user_woken: bool,
        reconfigure: bool,
        signaled: bool,
    }

    struct WindowsWakerInner {
        /// Self-connected non-blocking loopback UDP socket guarded by an `RwLock`. `wake()` holds
        /// the read lock while sending; `BackendReactor::drop` takes the write lock and drops the
        /// socket immediately so a waker outliving the reactor never writes to a closed socket.
        sock: RwLock<Option<UdpSocket>>,
        flags: Mutex<WindowsWakeFlags>,
    }

    impl WindowsWakerInner {
        fn signal(&self, is_user_wake: bool) -> io::Result<()> {
            let sock_guard = self.sock.read().unwrap_or_else(|e| e.into_inner());
            let Some(sock) = sock_guard.as_ref() else {
                return Ok(());
            };
            let mut flags = self.flags.lock().unwrap_or_else(|e| e.into_inner());
            if is_user_wake {
                if flags.user_woken && flags.signaled {
                    return Ok(());
                }
                flags.user_woken = true;
            } else {
                flags.reconfigure = true;
            }
            if flags.signaled {
                return Ok(());
            }
            match sock.send(&[1u8]) {
                Ok(_) => {
                    flags.signaled = true;
                    Ok(())
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    // Socket buffer is already full, meaning a wakeup packet is already queued.
                    flags.signaled = true;
                    Ok(())
                }
                Err(err) => Err(err),
            }
        }

        fn drain(&self) -> io::Result<(bool, bool)> {
            let sock_guard = self.sock.read().unwrap_or_else(|e| e.into_inner());
            let Some(sock) = sock_guard.as_ref() else {
                return Ok((false, false));
            };
            let mut flags = self.flags.lock().unwrap_or_else(|e| e.into_inner());
            let mut buf = [0u8; 64];
            loop {
                match sock.recv(&mut buf) {
                    Ok(_) => continue,
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(err) => return Err(err),
                }
            }
            let was_user = flags.user_woken;
            let was_reconf = flags.reconfigure;
            flags.user_woken = false;
            flags.reconfigure = false;
            flags.signaled = false;
            Ok((was_user, was_reconf))
        }
    }

    #[derive(Clone)]
    pub(super) struct BackendWaker {
        inner: Arc<WindowsWakerInner>,
    }

    impl BackendWaker {
        pub(super) fn wake(&self) -> io::Result<()> {
            self.inner.signal(true)
        }
    }

    struct WindowsPollScratch {
        poll_fds: Vec<WsaPollFd>,
        tokens: Vec<ReactorToken>,
    }

    struct PollingGuard<'a>(&'a AtomicBool);

    impl Drop for PollingGuard<'_> {
        fn drop(&mut self) {
            self.0.store(false, Ordering::SeqCst);
        }
    }

    pub(super) struct BackendReactor {
        /// Cached raw `SOCKET` handle for the wakeup UDP socket, valid for the lifetime of `&self`.
        waker_raw: usize,
        waker: Arc<WindowsWakerInner>,
        registrations: Mutex<RegistrationTable<usize>>,
        poll_scratch: Mutex<WindowsPollScratch>,
        polling: AtomicBool,
    }

    impl Drop for BackendReactor {
        fn drop(&mut self) {
            let mut sock_guard = self.waker.sock.write().unwrap_or_else(|e| e.into_inner());
            *sock_guard = None;
        }
    }

    impl BackendReactor {
        pub(super) fn new() -> io::Result<Self> {
            // Creating `UdpSocket` also guarantees Winsock (`WSAStartup`) is initialized.
            let sock = UdpSocket::bind("127.0.0.1:0")?;
            let addr = sock.local_addr()?;
            sock.set_nonblocking(true)?;
            sock.connect(addr)?;
            let waker_raw = raw_socket_to_usize(sock.as_raw_socket())?;

            Ok(Self {
                waker_raw,
                waker: Arc::new(WindowsWakerInner {
                    sock: RwLock::new(Some(sock)),
                    flags: Mutex::new(WindowsWakeFlags::default()),
                }),
                registrations: Mutex::new(RegistrationTable::new()),
                poll_scratch: Mutex::new(WindowsPollScratch {
                    poll_fds: Vec::with_capacity(64),
                    tokens: Vec::with_capacity(64),
                }),
                polling: AtomicBool::new(false),
            })
        }

        pub(super) fn waker(&self) -> BackendWaker {
            BackendWaker {
                inner: Arc::clone(&self.waker),
            }
        }

        pub(super) fn register_raw_socket(
            &self,
            raw_socket: RawSocket,
            token: ReactorToken,
            interest: ReactorInterest,
        ) -> io::Result<()> {
            let key = raw_socket_to_usize(raw_socket)?;
            {
                let mut table = self.registrations.lock().unwrap_or_else(|e| e.into_inner());
                if table.contains_key(&key) {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "socket is already registered in reactor",
                    ));
                }
                table.insert(key, RegisteredEntry { token, interest });
            }
            self.notify_if_polling();
            Ok(())
        }

        pub(super) fn reregister_raw_socket(
            &self,
            raw_socket: RawSocket,
            token: ReactorToken,
            interest: ReactorInterest,
        ) -> io::Result<()> {
            let key = raw_socket_to_usize(raw_socket)?;
            {
                let mut table = self.registrations.lock().unwrap_or_else(|e| e.into_inner());
                if !table.contains_key(&key) {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        "socket is not registered in reactor",
                    ));
                }
                table.update(key, RegisteredEntry { token, interest });
            }
            self.notify_if_polling();
            Ok(())
        }

        pub(super) fn deregister_raw_socket(&self, raw_socket: RawSocket) -> io::Result<()> {
            let key = raw_socket_to_usize(raw_socket)?;
            let removed = {
                let mut table = self.registrations.lock().unwrap_or_else(|e| e.into_inner());
                table.remove_key(key).is_some()
            };
            if removed {
                self.notify_if_polling();
            }
            Ok(())
        }

        pub(super) fn deregister_token(&self, token: ReactorToken) -> io::Result<()> {
            let removed = {
                let mut table = self.registrations.lock().unwrap_or_else(|e| e.into_inner());
                !table.remove_token(token).is_empty()
            };
            if removed {
                self.notify_if_polling();
            }
            Ok(())
        }

        #[inline]
        fn notify_if_polling(&self) {
            if self.polling.load(Ordering::SeqCst) {
                let _ = self.waker.signal(false);
            }
        }

        pub(super) fn poll(
            &self,
            events: &mut Vec<ReactorEvent>,
            timeout: Option<Duration>,
        ) -> io::Result<usize> {
            let mut scratch = self.poll_scratch.lock().unwrap_or_else(|e| e.into_inner());
            let deadline = PollDeadline::from_timeout(timeout);
            let mut first_attempt = true;

            loop {
                let Some(timeout_ms) = deadline.remaining_ms(first_attempt) else {
                    return Ok(0);
                };
                first_attempt = false;

                // Mark polling BEFORE taking the table snapshot so concurrent cross-thread
                // register/reregister/deregister updates cannot race past the snapshot without
                // signaling the wakeup socket.
                self.polling.store(true, Ordering::SeqCst);
                let _guard = PollingGuard(&self.polling);

                scratch.poll_fds.clear();
                scratch.tokens.clear();
                scratch.poll_fds.push(WsaPollFd {
                    fd: self.waker_raw,
                    events: POLLRDNORM,
                    revents: 0,
                });

                {
                    let table = self.registrations.lock().unwrap_or_else(|e| e.into_inner());
                    for (&sock_raw, entry) in &table.entries {
                        if entry.interest.is_empty() {
                            continue;
                        }
                        let mut ev_mask: i16 = 0;
                        if entry.interest.is_readable() {
                            ev_mask |= POLLRDNORM;
                        }
                        if entry.interest.is_writable() {
                            ev_mask |= POLLWRNORM;
                        }
                        scratch.poll_fds.push(WsaPollFd {
                            fd: sock_raw,
                            events: ev_mask,
                            revents: 0,
                        });
                        scratch.tokens.push(entry.token);
                    }
                }

                let fds_len = u32::try_from(scratch.poll_fds.len()).map_err(|_| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "too many registered sockets for WSAPoll",
                    )
                })?;

                // SAFETY: `scratch.poll_fds` contains `fds_len >= 1` initialized `WsaPollFd`
                // entries (entry 0 is always the live loopback wakeup socket).
                let rc = unsafe { WSAPoll(scratch.poll_fds.as_mut_ptr(), fds_len, timeout_ms) };
                drop(_guard);

                if rc < 0 {
                    // SAFETY: `WSAGetLastError` is thread-local and always safe to call after a
                    // failed Winsock call.
                    let err = unsafe { WSAGetLastError() };
                    if err == WSAEINTR {
                        if deadline.is_expired() {
                            return Ok(0);
                        }
                        continue;
                    }
                    return Err(io::Error::from_raw_os_error(err));
                }

                if rc == 0 {
                    if timeout_ms == i32::MAX && !deadline.is_expired() {
                        continue;
                    }
                    return Ok(0);
                }

                let (user_woken, reconfigured) = if scratch.poll_fds[0].revents != 0 {
                    self.waker.drain()?
                } else {
                    (false, false)
                };

                for (pfd, &token) in scratch.poll_fds[1..].iter().zip(scratch.tokens.iter()) {
                    let revents = pfd.revents;
                    if revents == 0 {
                        continue;
                    }
                    events.push(ReactorEvent {
                        token,
                        readable: (revents & (POLLRDNORM | POLLRDBAND)) != 0,
                        writable: (revents & POLLWRNORM) != 0,
                        hangup: (revents & POLLHUP) != 0,
                        error: (revents & (POLLERR | POLLNVAL)) != 0,
                    });
                }

                if !events.is_empty() || user_woken {
                    return Ok(events.len());
                }

                if reconfigured && !deadline.is_expired() {
                    continue;
                }

                return Ok(0);
            }
        }
    }

    #[inline]
    fn raw_socket_to_usize(raw: RawSocket) -> io::Result<usize> {
        usize::try_from(raw).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "raw socket handle exceeds pointer width",
            )
        })
    }
}

// =============================================================================
// Fallback Backend (unsupported targets)
// =============================================================================

#[cfg(not(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly",
    target_os = "windows"
)))]
mod backend {
    use std::io;
    use std::time::Duration;

    use super::{ReactorEvent, ReactorInterest, ReactorToken, unsupported_error};

    #[derive(Clone)]
    pub(super) struct BackendWaker;

    impl BackendWaker {
        pub(super) fn wake(&self) -> io::Result<()> {
            Err(unsupported_error())
        }
    }

    pub(super) struct BackendReactor;

    impl BackendReactor {
        pub(super) fn new() -> io::Result<Self> {
            Err(unsupported_error())
        }

        pub(super) fn waker(&self) -> BackendWaker {
            BackendWaker
        }

        #[cfg(unix)]
        pub(super) fn register_raw(
            &self,
            _fd: std::os::fd::RawFd,
            _token: ReactorToken,
            _interest: ReactorInterest,
        ) -> io::Result<()> {
            Err(unsupported_error())
        }

        #[cfg(unix)]
        pub(super) fn reregister_raw(
            &self,
            _fd: std::os::fd::RawFd,
            _token: ReactorToken,
            _interest: ReactorInterest,
        ) -> io::Result<()> {
            Err(unsupported_error())
        }

        #[cfg(unix)]
        pub(super) fn deregister_raw(&self, _fd: std::os::fd::RawFd) -> io::Result<()> {
            Err(unsupported_error())
        }

        pub(super) fn deregister_token(&self, _token: ReactorToken) -> io::Result<()> {
            Err(unsupported_error())
        }

        pub(super) fn poll(
            &self,
            _events: &mut Vec<ReactorEvent>,
            _timeout: Option<Duration>,
        ) -> io::Result<usize> {
            Err(unsupported_error())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interest_bitmask_operations() {
        assert!(ReactorInterest::EMPTY.is_empty());
        assert!(!ReactorInterest::EMPTY.is_readable());
        assert!(!ReactorInterest::EMPTY.is_writable());

        assert!(ReactorInterest::READABLE.is_readable());
        assert!(!ReactorInterest::READABLE.is_writable());
        assert!(!ReactorInterest::READABLE.is_empty());

        assert!(!ReactorInterest::WRITABLE.is_readable());
        assert!(ReactorInterest::WRITABLE.is_writable());
        assert!(!ReactorInterest::WRITABLE.is_empty());

        assert_eq!(
            ReactorInterest::READABLE.union(ReactorInterest::WRITABLE),
            ReactorInterest::BOTH
        );
        assert_eq!(
            ReactorInterest::READABLE | ReactorInterest::WRITABLE,
            ReactorInterest::BOTH
        );

        let mut interest = ReactorInterest::EMPTY;
        interest |= ReactorInterest::READABLE;
        assert_eq!(interest, ReactorInterest::READABLE);
        interest |= ReactorInterest::WRITABLE;
        assert_eq!(interest, ReactorInterest::BOTH);
        assert_eq!(ReactorInterest::default(), ReactorInterest::EMPTY);
    }

    #[test]
    fn reserved_waker_token_rejected() {
        let err = validate_user_token(ReactorToken(u64::MAX)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(validate_user_token(ReactorToken::MAX_USER).is_ok());
        assert_eq!(ReactorToken(42).as_u64(), 42);
    }

    #[test]
    fn duration_to_poll_ms_rounds_up_submillisecond() {
        assert_eq!(duration_to_poll_ms(Duration::ZERO), 0);
        assert_eq!(duration_to_poll_ms(Duration::from_nanos(1)), 1);
        assert_eq!(duration_to_poll_ms(Duration::from_micros(500)), 1);
        assert_eq!(duration_to_poll_ms(Duration::from_millis(1)), 1);
        assert_eq!(
            duration_to_poll_ms(Duration::from_millis(1) + Duration::from_nanos(1)),
            2
        );
        assert_eq!(duration_to_poll_ms(Duration::from_secs(10)), 10_000);
        assert_eq!(duration_to_poll_ms(Duration::MAX), i32::MAX);
    }

    #[test]
    fn registration_table_handles_unique_and_shared_tokens() {
        let mut table = RegistrationTable::<u32>::new();
        let mk = |tok: u64, interest: ReactorInterest| RegisteredEntry {
            token: ReactorToken(tok),
            #[cfg(not(target_os = "linux"))]
            interest,
            #[cfg(target_os = "linux")]
            active_in_kernel: !interest.is_empty(),
        };

        table.insert(10, mk(1, ReactorInterest::READABLE));
        table.insert(20, mk(1, ReactorInterest::WRITABLE));
        table.insert(30, mk(2, ReactorInterest::BOTH));
        assert_eq!(table.len(), 3);

        // Reassign handle 20 from token 1 to token 3.
        table.update(20, mk(3, ReactorInterest::BOTH));
        assert_eq!(table.get(&20).unwrap().token, ReactorToken(3));

        // Removing token 1 should remove only handle 10 now.
        let removed_1 = table.remove_token(ReactorToken(1));
        assert_eq!(removed_1.len(), 1);
        assert_eq!(removed_1[0].0, 10);
        assert!(!table.contains_key(&10));
        assert!(table.contains_key(&20));

        // Removing handle 30 cleans up token 2.
        assert!(table.remove_key(30).is_some());
        assert!(table.remove_token(ReactorToken(2)).is_empty());

        // Removing token 3 cleans up handle 20.
        let removed_3 = table.remove_token(ReactorToken(3));
        assert_eq!(removed_3.len(), 1);
        assert_eq!(removed_3[0].0, 20);
        assert_eq!(table.len(), 0);
    }

    #[test]
    fn wsa_poll_fd_layout_matches_platform_abi() {
        let sample = WsaPollFd {
            fd: 0x1234,
            events: 0x0100,
            revents: 0x0010,
        };
        assert_eq!(sample.fd, 0x1234);
        assert_eq!(sample.events, 0x0100);
        assert_eq!(sample.revents, 0x0010);
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(size_of::<WsaPollFd>(), 16);
            assert_eq!(align_of::<WsaPollFd>(), 8);
            assert_eq!(std::mem::offset_of!(WsaPollFd, fd), 0);
            assert_eq!(std::mem::offset_of!(WsaPollFd, events), 8);
            assert_eq!(std::mem::offset_of!(WsaPollFd, revents), 10);
        }
        #[cfg(target_pointer_width = "32")]
        {
            assert_eq!(size_of::<WsaPollFd>(), 8);
            assert_eq!(align_of::<WsaPollFd>(), 4);
            assert_eq!(std::mem::offset_of!(WsaPollFd, fd), 0);
            assert_eq!(std::mem::offset_of!(WsaPollFd, events), 4);
            assert_eq!(std::mem::offset_of!(WsaPollFd, revents), 6);
        }
    }
}
