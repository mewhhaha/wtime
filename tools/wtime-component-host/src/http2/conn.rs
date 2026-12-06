//! Reactor-driven async HTTP/2 transport ([`H2Transport`]), streaming body & trailer channels
//! ([`H2BodyStream`], [`H2BodySender`]), multiplexed server ([`H2ServerConn`]), multiplexed
//! outbound client ([`H2ClientConn`]), and connection pool ([`H2ClientPool`]).
//!
//! Built directly on `std::net::TcpStream`, `crate::async_rt` (`ReactorIoGuard`,
//! `TimerRegistration`, `register_current_tcp_stream`), and optional `rustls` under
//! `#[cfg(feature = "tls")]` with `#![forbid(unsafe_code)]`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::thread;
use std::time::{Duration, Instant};

use wtime_wasi_host::ReactorInterest;

use crate::async_rt::{ReactorIoGuard, TimerRegistration, register_current_tcp_stream};

use super::frame::{
    AssembledFrame, DEFAULT_INITIAL_WINDOW_SIZE, DataFrame, DoSGuard, FRAME_HEADER_LEN, Frame,
    GoAwayFrame, HeaderBlockAssembler, HeadersFrame, MAX_STREAM_ID, MAX_WINDOW_SIZE,
    MIN_MAX_FRAME_SIZE, PingFrame, RstStreamFrame, Setting, SettingsFrame, WindowUpdateFrame,
    apply_initial_window_delta, apply_window_update, encode_frame, encode_header_block_frames,
    parse_frame_with_consumed,
};
use super::hpack::{
    DEFAULT_HEADER_TABLE_SIZE, HpackDecoder, HpackEncoder, validate_outgoing_request_head,
    validate_outgoing_response_head, validate_outgoing_trailers, validate_request_headers,
    validate_response_headers, validate_trailers,
};
use super::{
    H2Config, H2Error, H2ErrorCode, H2Header, H2RequestHead, H2ResponseHead, HTTP2_PREFACE,
};

/// Maximum bytes buffered in a connection's outbound wire buffer before pausing `DATA` frame
/// scheduling so high-priority control frames stay low-latency.
const OUTBOUND_DATA_HIGH_WATER: usize = 65_536;

/// Maximum per-tick progress iterations inside a single `Future::poll` before yielding back to
/// `AsyncComponentRuntime` to guarantee fairness across connections.
const MAX_POLL_ITERATIONS: usize = 64;

/// Maximum single chunk size queued into a stream's send channel at once so backpressure applies
/// smoothly even when callers pass very large buffers.
const MAX_SEND_CHUNK_SLICE: usize = 16_384;

/// Maximum entries tracked in `recently_reset_locally` before pruning.
const MAX_RECENTLY_RESET_TRACKED: usize = 512;

fn update_waker(slot: &mut Option<Waker>, new_waker: &Waker) {
    match slot {
        Some(existing) if existing.will_wake(new_waker) => {}
        _ => *slot = Some(new_waker.clone()),
    }
}

fn interest_for(want_read: bool, want_write: bool) -> ReactorInterest {
    match (want_read, want_write) {
        (true, true) => ReactorInterest::READABLE | ReactorInterest::WRITABLE,
        (false, true) => ReactorInterest::WRITABLE,
        _ => ReactorInterest::READABLE,
    }
}

// -----------------------------------------------------------------------------
// Non-Blocking Async Transport (`H2Transport`: Plain `h2c` & Optional `rustls` TLS)
// -----------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum TransportReadStep {
    Bytes(usize),
    Eof,
    WouldBlock { want_read: bool, want_write: bool },
}

/// Non-blocking HTTP/2 transport supporting cleartext TCP (`h2c`) and optional `rustls` TLS 1.2/1.3
/// (`h2` via ALPN) under `#[cfg(feature = "tls")]`.
pub enum H2Transport {
    /// Cleartext non-blocking TCP transport (`h2c`).
    Plain(TcpStream),
    /// TLS-encrypted non-blocking transport (`rustls::ServerConnection` or `ClientConnection`).
    #[cfg(feature = "tls")]
    Tls {
        /// Underlying non-blocking TCP socket.
        stream: TcpStream,
        /// Boxed `rustls` server or client TLS session state.
        conn: Box<rustls::Connection>,
        /// Whether clean TLS EOF has been observed.
        eof: bool,
    },
}

impl std::fmt::Debug for H2Transport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Plain(s) => f.debug_tuple("H2Transport::Plain").field(s).finish(),
            #[cfg(feature = "tls")]
            Self::Tls { stream, eof, .. } => f
                .debug_struct("H2Transport::Tls")
                .field("stream", stream)
                .field("eof", eof)
                .finish(),
        }
    }
}

impl H2Transport {
    /// Wraps a `TcpStream` as a non-blocking cleartext (`h2c`) transport with `TCP_NODELAY`
    /// enabled.
    pub fn plain(stream: TcpStream) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        let _ = stream.set_nodelay(true);
        Ok(Self::Plain(stream))
    }

    /// Wraps a `TcpStream` as a non-blocking server-side `rustls` TLS transport.
    ///
    /// Call [`Self::handshake`] before starting [`H2ServerConn`] (or pass a connection whose
    /// handshake has already completed).
    #[cfg(feature = "tls")]
    pub fn tls_server(stream: TcpStream, config: Arc<rustls::ServerConfig>) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        let _ = stream.set_nodelay(true);
        let conn = rustls::ServerConnection::new(config)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        Ok(Self::Tls {
            stream,
            conn: Box::new(rustls::Connection::Server(conn)),
            eof: false,
        })
    }

    /// Wraps an already-established (or mid-handshake) `rustls::ServerConnection` and `TcpStream`
    /// into an [`H2Transport`].
    #[cfg(feature = "tls")]
    pub fn from_tls_server_connection(
        stream: TcpStream,
        conn: rustls::ServerConnection,
    ) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        let _ = stream.set_nodelay(true);
        Ok(Self::Tls {
            stream,
            conn: Box::new(rustls::Connection::Server(conn)),
            eof: false,
        })
    }

    /// Wraps an already-established (or mid-handshake) `rustls::ClientConnection` and `TcpStream`
    /// into an [`H2Transport`].
    #[cfg(feature = "tls")]
    pub fn from_tls_client_connection(
        stream: TcpStream,
        conn: rustls::ClientConnection,
    ) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        let _ = stream.set_nodelay(true);
        Ok(Self::Tls {
            stream,
            conn: Box::new(rustls::Connection::Client(conn)),
            eof: false,
        })
    }

    /// Unwraps a client-side TLS [`H2Transport`] back into its underlying `(TcpStream,
    /// rustls::ClientConnection)` (for example, when ALPN falls back to HTTP/1.1 after handshake).
    #[cfg(feature = "tls")]
    pub(crate) fn into_tls_client_connection(
        self,
    ) -> Option<(TcpStream, rustls::ClientConnection)> {
        match self {
            Self::Tls { stream, conn, .. } => match *conn {
                rustls::Connection::Client(client) => Some((stream, client)),
                rustls::Connection::Server(_) => None,
            },
            Self::Plain(_) => None,
        }
    }

    /// Wraps a `TcpStream` as a non-blocking client-side `rustls` TLS transport.
    #[cfg(feature = "tls")]
    pub fn tls_client(
        stream: TcpStream,
        config: Arc<rustls::ClientConfig>,
        server_name: rustls::pki_types::ServerName<'static>,
    ) -> io::Result<Self> {
        stream.set_nonblocking(true)?;
        let _ = stream.set_nodelay(true);
        let conn = rustls::ClientConnection::new(config, server_name)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        Ok(Self::Tls {
            stream,
            conn: Box::new(rustls::Connection::Client(conn)),
            eof: false,
        })
    }

    /// Returns `true` if this transport uses TLS encryption.
    pub fn is_tls(&self) -> bool {
        match self {
            Self::Plain(_) => false,
            #[cfg(feature = "tls")]
            Self::Tls { .. } => true,
        }
    }

    /// Returns a reference to the underlying `TcpStream`.
    pub fn tcp_stream(&self) -> &TcpStream {
        match self {
            Self::Plain(s) => s,
            #[cfg(feature = "tls")]
            Self::Tls { stream, .. } => stream,
        }
    }

    /// Returns the remote peer socket address.
    pub fn peer_addr(&self) -> io::Result<SocketAddr> {
        self.tcp_stream().peer_addr()
    }

    /// Returns the ALPN protocol negotiated during the TLS handshake, if any.
    #[cfg(feature = "tls")]
    pub fn negotiated_alpn(&self) -> Option<&[u8]> {
        match self {
            Self::Plain(_) => None,
            Self::Tls { conn, .. } => conn.alpn_protocol(),
        }
    }

    /// Completes the non-blocking TLS handshake using `OsReactor` readiness notifications up to
    /// `timeout`. No-op for plain `h2c` transports.
    #[cfg(feature = "tls")]
    pub async fn handshake(&mut self, timeout: Duration) -> io::Result<()> {
        H2TlsHandshakeFuture {
            transport: self,
            deadline: Instant::now() + timeout,
            io_guard: None,
            timer: TimerRegistration::new(),
        }
        .await
    }

    /// Sends a TLS `close_notify` alert and attempts a non-blocking flush up to `timeout`.
    #[cfg(feature = "tls")]
    pub async fn shutdown_tls(&mut self, timeout: Duration) {
        H2TlsShutdownFuture {
            transport: self,
            notified: false,
            deadline: Instant::now() + timeout.min(Duration::from_millis(250)),
            io_guard: None,
            timer: TimerRegistration::new(),
        }
        .await;
    }

    fn register_reactor(
        &self,
        interest: ReactorInterest,
        cx: &Context<'_>,
    ) -> Option<io::Result<ReactorIoGuard>> {
        register_current_tcp_stream(self.tcp_stream(), interest, cx)
    }

    fn wants_write(&self) -> bool {
        match self {
            Self::Plain(_) => false,
            #[cfg(feature = "tls")]
            Self::Tls { conn, .. } => conn.wants_write(),
        }
    }

    fn try_read_nonblocking(
        &mut self,
        dst: &mut Vec<u8>,
        max_extra: usize,
    ) -> io::Result<TransportReadStep> {
        let mut tmp = [0u8; 8192];
        let want = tmp.len().min(max_extra.max(1));
        match self {
            Self::Plain(stream) => loop {
                match stream.read(&mut tmp[..want]) {
                    Ok(0) => return Ok(TransportReadStep::Eof),
                    Ok(n) => {
                        dst.extend_from_slice(&tmp[..n]);
                        return Ok(TransportReadStep::Bytes(n));
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        return Ok(TransportReadStep::WouldBlock {
                            want_read: true,
                            want_write: false,
                        });
                    }
                    Err(e) => return Err(e),
                }
            },
            #[cfg(feature = "tls")]
            Self::Tls { stream, conn, eof } => loop {
                if *eof {
                    return Ok(TransportReadStep::Eof);
                }
                match conn.reader().read(&mut tmp[..want]) {
                    Ok(0) => {
                        *eof = true;
                        return Ok(TransportReadStep::Eof);
                    }
                    Ok(n) => {
                        dst.extend_from_slice(&tmp[..n]);
                        return Ok(TransportReadStep::Bytes(n));
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(e) => return Err(e),
                }
                while conn.wants_write() {
                    match conn.write_tls(stream) {
                        Ok(0) => {
                            return Err(io::Error::new(
                                io::ErrorKind::WriteZero,
                                "TLS write returned 0 bytes",
                            ));
                        }
                        Ok(_) => {}
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) => return Err(e),
                    }
                }
                if !conn.wants_read() {
                    if conn.wants_write() {
                        return Ok(TransportReadStep::WouldBlock {
                            want_read: false,
                            want_write: true,
                        });
                    }
                    *eof = true;
                    return Ok(TransportReadStep::Eof);
                }
                match conn.read_tls(stream) {
                    Ok(0) => match conn.reader().read(&mut tmp[..want]) {
                        Ok(0) => {
                            *eof = true;
                            return Ok(TransportReadStep::Eof);
                        }
                        Ok(n) => {
                            dst.extend_from_slice(&tmp[..n]);
                            return Ok(TransportReadStep::Bytes(n));
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            *eof = true;
                            return Ok(TransportReadStep::Eof);
                        }
                        Err(e) => return Err(e),
                    },
                    Ok(_) => match conn.process_new_packets() {
                        Ok(_) => continue,
                        Err(tls_err) => {
                            let _ = conn.write_tls(stream);
                            return Err(io::Error::new(io::ErrorKind::InvalidData, tls_err));
                        }
                    },
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        return Ok(TransportReadStep::WouldBlock {
                            want_read: true,
                            want_write: conn.wants_write(),
                        });
                    }
                    Err(e) => return Err(e),
                }
            },
        }
    }

    fn try_flush_nonblocking(&mut self) -> io::Result<bool> {
        match self {
            Self::Plain(_) => Ok(true),
            #[cfg(feature = "tls")]
            Self::Tls { stream, conn, .. } => {
                while conn.wants_write() {
                    match conn.write_tls(stream) {
                        Ok(0) => {
                            return Err(io::Error::new(
                                io::ErrorKind::WriteZero,
                                "TLS flush returned 0 bytes",
                            ));
                        }
                        Ok(_) => {}
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                        Err(e) => return Err(e),
                    }
                }
                Ok(true)
            }
        }
    }

    fn try_write_nonblocking(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        match self {
            Self::Plain(stream) => loop {
                match stream.write(data) {
                    Ok(0) => {
                        return Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "HTTP/2 write returned 0 bytes",
                        ));
                    }
                    Ok(n) => return Ok(n),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(0),
                    Err(e) => return Err(e),
                }
            },
            #[cfg(feature = "tls")]
            Self::Tls { .. } => {
                if !self.try_flush_nonblocking()? {
                    return Ok(0);
                }
                let chunk = &data[..data.len().min(16 * 1024)];
                let written = match self {
                    Self::Tls { conn, .. } => conn.writer().write(chunk)?,
                    Self::Plain(_) => unreachable!(),
                };
                let _ = self.try_flush_nonblocking()?;
                Ok(written)
            }
        }
    }

    fn shutdown_write_best_effort(&self) {
        let _ = self.tcp_stream().shutdown(Shutdown::Write);
    }
}

#[cfg(feature = "tls")]
struct H2TlsHandshakeFuture<'a> {
    transport: &'a mut H2Transport,
    deadline: Instant,
    io_guard: Option<ReactorIoGuard>,
    timer: TimerRegistration,
}

#[cfg(feature = "tls")]
impl Future for H2TlsHandshakeFuture<'_> {
    type Output = io::Result<()>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        this.io_guard = None;
        let H2Transport::Tls { stream, conn, .. } = &mut *this.transport else {
            this.timer.cancel();
            return Poll::Ready(Ok(()));
        };
        loop {
            let mut blocked_write = false;
            while conn.wants_write() {
                match conn.write_tls(stream) {
                    Ok(0) => {
                        this.timer.cancel();
                        return Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "TLS handshake write returned 0 bytes",
                        )));
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        blocked_write = true;
                        break;
                    }
                    Err(e) => {
                        this.timer.cancel();
                        return Poll::Ready(Err(e));
                    }
                }
            }

            if !conn.is_handshaking() && !conn.wants_write() {
                this.timer.cancel();
                return Poll::Ready(Ok(()));
            }

            let mut blocked_read = false;
            if conn.wants_read() && !blocked_write {
                match conn.read_tls(stream) {
                    Ok(0) => {
                        this.timer.cancel();
                        return Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "EOF during HTTP/2 TLS handshake",
                        )));
                    }
                    Ok(_) => match conn.process_new_packets() {
                        Ok(_) => continue,
                        Err(tls_err) => {
                            let _ = conn.write_tls(stream);
                            this.timer.cancel();
                            return Poll::Ready(Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                tls_err,
                            )));
                        }
                    },
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        blocked_read = true;
                    }
                    Err(e) => {
                        this.timer.cancel();
                        return Poll::Ready(Err(e));
                    }
                }
            }

            if blocked_read || blocked_write {
                let now = Instant::now();
                if now >= this.deadline {
                    this.timer.cancel();
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "HTTP/2 TLS handshake timed out",
                    )));
                }
                let interest = interest_for(conn.wants_read(), conn.wants_write());
                let mut wake_at = this.deadline;
                if let Some(Ok(guard)) = register_current_tcp_stream(stream, interest, cx) {
                    this.io_guard = Some(guard);
                } else {
                    wake_at = wake_at.min(now + Duration::from_millis(5));
                }
                this.timer.arm(cx, wake_at);
                return Poll::Pending;
            }
        }
    }
}

#[cfg(feature = "tls")]
struct H2TlsShutdownFuture<'a> {
    transport: &'a mut H2Transport,
    notified: bool,
    deadline: Instant,
    io_guard: Option<ReactorIoGuard>,
    timer: TimerRegistration,
}

#[cfg(feature = "tls")]
impl Future for H2TlsShutdownFuture<'_> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = self.get_mut();
        this.io_guard = None;
        let H2Transport::Tls { stream, conn, .. } = &mut *this.transport else {
            this.timer.cancel();
            return Poll::Ready(());
        };
        if !this.notified {
            conn.send_close_notify();
            this.notified = true;
        }
        while conn.wants_write() {
            match conn.write_tls(stream) {
                Ok(0) => break,
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    let now = Instant::now();
                    if now >= this.deadline {
                        break;
                    }
                    let mut wake_at = this.deadline;
                    if let Some(Ok(guard)) =
                        register_current_tcp_stream(stream, ReactorInterest::WRITABLE, cx)
                    {
                        this.io_guard = Some(guard);
                    } else {
                        wake_at = wake_at.min(now + Duration::from_millis(5));
                    }
                    this.timer.arm(cx, wake_at);
                    return Poll::Pending;
                }
                Err(_) => break,
            }
        }
        this.timer.cancel();
        Poll::Ready(())
    }
}

// -----------------------------------------------------------------------------
// Shared Wire Buffer & Streaming Body/Trailer Channels
// -----------------------------------------------------------------------------

#[derive(Default)]
struct ByteBuffer {
    buf: Vec<u8>,
    pos: usize,
}

impl ByteBuffer {
    fn from_initial(initial: Vec<u8>) -> Self {
        Self {
            buf: initial,
            pos: 0,
        }
    }

    fn available(&self) -> &[u8] {
        &self.buf[self.pos..]
    }

    fn len(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn consume(&mut self, n: usize) {
        self.pos = (self.pos + n).min(self.buf.len());
        if self.pos >= self.buf.len() {
            self.buf.clear();
            self.pos = 0;
        } else if self.pos >= 8192 && self.pos * 2 >= self.buf.len() {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
    }

    fn compact_if_needed(&mut self) {
        if self.pos > 0 && (self.pos >= 4096 || self.pos * 2 >= self.buf.len()) {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
    }

    fn push_buf_mut(&mut self) -> &mut Vec<u8> {
        self.compact_if_needed();
        &mut self.buf
    }
}

struct OutboundSendNotify {
    send_inner: Arc<Mutex<SendStreamInner>>,
    flushed_seq: u64,
    is_terminal: bool,
}

struct OutboundEntry {
    bytes: Vec<u8>,
    pos: usize,
    /// Set ONLY for cancellable `DATA` frames belonging to `stream_id`.
    /// Control frames and `HEADERS`/`CONTINUATION` blocks leave this `None` so HPACK ordering and
    /// framing are never disturbed when a stream is reset.
    data_stream_id: Option<u32>,
    notify: Option<OutboundSendNotify>,
    is_control: bool,
    app_data_bytes: usize,
}

#[derive(Default)]
struct OutboundQueue {
    entries: VecDeque<OutboundEntry>,
    total_bytes: usize,
    control_count: usize,
    in_flight_tls: Vec<OutboundSendNotify>,
}

impl OutboundQueue {
    fn len(&self) -> usize {
        self.total_bytes
    }

    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    fn control_count(&self) -> usize {
        self.control_count
    }

    fn push_raw(&mut self, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        self.total_bytes = self.total_bytes.saturating_add(bytes.len());
        self.entries.push_back(OutboundEntry {
            bytes,
            pos: 0,
            data_stream_id: None,
            notify: None,
            is_control: false,
            app_data_bytes: 0,
        });
    }

    fn push_frame(&mut self, frame: &Frame, is_control: bool) {
        let mut bytes = Vec::new();
        encode_frame(frame, &mut bytes);
        if bytes.is_empty() {
            return;
        }
        self.total_bytes = self.total_bytes.saturating_add(bytes.len());
        if is_control {
            self.control_count = self.control_count.saturating_add(1);
        }
        self.entries.push_back(OutboundEntry {
            bytes,
            pos: 0,
            data_stream_id: None,
            notify: None,
            is_control,
            app_data_bytes: 0,
        });
    }

    fn push_headers(
        &mut self,
        stream_id: u32,
        header_block: &[u8],
        end_stream: bool,
        max_frame_size: u32,
        notify: Option<OutboundSendNotify>,
    ) {
        let mut bytes = Vec::new();
        encode_header_block_frames(
            stream_id,
            header_block,
            end_stream,
            max_frame_size,
            &mut bytes,
        );
        if bytes.is_empty() {
            return;
        }
        self.total_bytes = self.total_bytes.saturating_add(bytes.len());
        self.entries.push_back(OutboundEntry {
            bytes,
            pos: 0,
            data_stream_id: None,
            notify,
            is_control: false,
            app_data_bytes: 0,
        });
    }

    fn push_stream_data(
        &mut self,
        stream_id: u32,
        data: Vec<u8>,
        end_stream: bool,
        notify: Option<OutboundSendNotify>,
    ) {
        let app_data_bytes = data.len();
        let mut bytes = Vec::with_capacity(FRAME_HEADER_LEN + app_data_bytes);
        encode_frame(
            &Frame::Data(DataFrame {
                stream_id,
                flow_controlled_len: app_data_bytes,
                data,
                end_stream,
            }),
            &mut bytes,
        );
        self.total_bytes = self.total_bytes.saturating_add(bytes.len());
        self.entries.push_back(OutboundEntry {
            bytes,
            pos: 0,
            data_stream_id: Some(stream_id),
            notify,
            is_control: false,
            app_data_bytes,
        });
    }

    /// Discards queued `DATA` frames for `stream_id` whose transmission has not yet begun (`pos == 0`).
    /// Partially written frames and `HEADERS`/control frames are preserved intact.
    fn drop_unsent_data_for_stream(&mut self, stream_id: u32) {
        let mut removed_bytes = 0usize;
        self.entries.retain(|entry| {
            let should_drop = entry.data_stream_id == Some(stream_id) && entry.pos == 0;
            if should_drop {
                removed_bytes = removed_bytes.saturating_add(entry.bytes.len());
            }
            !should_drop
        });
        self.total_bytes = self.total_bytes.saturating_sub(removed_bytes);
    }

    fn cancel_all_pending_notifies(&mut self, err: &H2Error, wakers: &mut Vec<Waker>) {
        for entry in self.entries.drain(..) {
            if let Some(n) = entry.notify {
                let mut g = n.send_inner.lock().unwrap_or_else(|e| e.into_inner());
                g.cancel_into(err.clone(), wakers);
            }
        }
        self.total_bytes = 0;
        self.control_count = 0;
        for n in self.in_flight_tls.drain(..) {
            let mut g = n.send_inner.lock().unwrap_or_else(|e| e.into_inner());
            g.cancel_into(err.clone(), wakers);
        }
    }

    fn complete_notify(notify: OutboundSendNotify, wakers: &mut Vec<Waker>) {
        let mut g = notify.send_inner.lock().unwrap_or_else(|e| e.into_inner());
        g.mark_flushed(notify.flushed_seq, notify.is_terminal, wakers);
    }

    fn flush_to_transport(
        &mut self,
        transport: &mut H2Transport,
        dos_guard: &mut DoSGuard,
        wakers: &mut Vec<Waker>,
    ) -> io::Result<bool> {
        let mut flushed_any = false;
        while let Some(front) = self.entries.front_mut() {
            let n = transport.try_write_nonblocking(&front.bytes[front.pos..])?;
            if n == 0 {
                break;
            }
            front.pos += n;
            self.total_bytes = self.total_bytes.saturating_sub(n);
            flushed_any = true;
            if front.app_data_bytes > 0 {
                dos_guard.record_outbound_progress();
            }
            if front.pos >= front.bytes.len() {
                let done = self.entries.pop_front().expect("front exists");
                if done.is_control {
                    self.control_count = self.control_count.saturating_sub(1);
                }
                if let Some(notify) = done.notify {
                    if !transport.wants_write() {
                        Self::complete_notify(notify, wakers);
                    } else {
                        self.in_flight_tls.push(notify);
                    }
                }
            }
        }
        if transport.wants_write() && transport.try_flush_nonblocking()? {
            flushed_any = true;
        }
        if !transport.wants_write() && !self.in_flight_tls.is_empty() {
            for notify in self.in_flight_tls.drain(..) {
                Self::complete_notify(notify, wakers);
            }
        }
        Ok(flushed_any)
    }
}

/// A streaming body item yielded by [`H2BodyStream`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum H2BodyChunk {
    /// Application payload bytes from an HTTP/2 `DATA` frame.
    Data(Vec<u8>),
    /// Trailing header fields received in a final `HEADERS` frame with `END_STREAM`.
    Trailers(Vec<H2Header>),
}

struct RecvStreamInner {
    chunks: VecDeque<H2BodyChunk>,
    buffered_bytes: usize,
    unreported_consumed: usize,
    conn_consumed: Arc<AtomicUsize>,
    remote_eof: bool,
    error: Option<H2Error>,
    dropped: bool,
    waker: Option<Waker>,
}

impl RecvStreamInner {
    fn new(remote_eof: bool, conn_consumed: Arc<AtomicUsize>) -> Self {
        Self {
            chunks: VecDeque::new(),
            buffered_bytes: 0,
            unreported_consumed: 0,
            conn_consumed,
            remote_eof,
            error: None,
            dropped: false,
            waker: None,
        }
    }

    fn push_data(&mut self, data: Vec<u8>) -> Option<Waker> {
        if self.dropped {
            self.unreported_consumed = self.unreported_consumed.saturating_add(data.len());
            self.conn_consumed.fetch_add(data.len(), Ordering::AcqRel);
            return None;
        }
        if !data.is_empty() {
            self.buffered_bytes = self.buffered_bytes.saturating_add(data.len());
            self.chunks.push_back(H2BodyChunk::Data(data));
        }
        self.waker.take()
    }

    fn push_trailers(&mut self, trailers: Vec<H2Header>) -> Option<Waker> {
        if !self.dropped && !trailers.is_empty() {
            self.chunks.push_back(H2BodyChunk::Trailers(trailers));
        }
        self.remote_eof = true;
        self.waker.take()
    }

    fn mark_eof(&mut self) -> Option<Waker> {
        self.remote_eof = true;
        self.waker.take()
    }

    fn set_error(&mut self, err: H2Error) -> Option<Waker> {
        if self.error.is_none() {
            self.error = Some(err);
        }
        self.remote_eof = true;
        self.waker.take()
    }

    fn take_unreported_consumed(&mut self) -> usize {
        let n = self.unreported_consumed;
        self.unreported_consumed = 0;
        n
    }

    fn discard_all_buffered(&mut self) {
        let mut discarded = 0usize;
        while let Some(chunk) = self.chunks.pop_front() {
            if let H2BodyChunk::Data(b) = chunk {
                discarded = discarded.saturating_add(b.len());
            }
        }
        self.buffered_bytes = 0;
        if discarded > 0 {
            self.conn_consumed.fetch_add(discarded, Ordering::AcqRel);
        }
    }
}

struct SendStreamInner {
    chunks: VecDeque<Vec<u8>>,
    buffered_bytes: usize,
    high_water_bytes: usize,
    queued_seq: u64,
    scheduled_seq: u64,
    flushed_seq: u64,
    terminal_flushed: bool,
    trailers: Option<Vec<H2Header>>,
    eof: bool,
    abort_code: Option<H2ErrorCode>,
    cancelled: Option<H2Error>,
    producer_waker: Option<Waker>,
    completion_waker: Option<Waker>,
}

impl SendStreamInner {
    fn new(high_water_bytes: usize, eof: bool) -> Self {
        Self {
            chunks: VecDeque::new(),
            buffered_bytes: 0,
            high_water_bytes: high_water_bytes.max(16_384),
            queued_seq: 0,
            scheduled_seq: 0,
            flushed_seq: 0,
            terminal_flushed: false,
            trailers: None,
            eof,
            abort_code: None,
            cancelled: None,
            producer_waker: None,
            completion_waker: None,
        }
    }

    fn cancel_into(&mut self, err: H2Error, wakers: &mut Vec<Waker>) {
        if self.cancelled.is_none() {
            self.cancelled = Some(err);
        }
        self.chunks.clear();
        self.buffered_bytes = 0;
        if let Some(w) = self.producer_waker.take() {
            wakers.push(w);
        }
        if let Some(w) = self.completion_waker.take() {
            wakers.push(w);
        }
    }

    fn mark_flushed(&mut self, seq: u64, is_terminal: bool, wakers: &mut Vec<Waker>) {
        let advanced = seq > self.flushed_seq;
        if advanced {
            self.flushed_seq = seq;
        }
        if is_terminal {
            self.terminal_flushed = true;
        }
        if (advanced || is_terminal)
            && let Some(w) = self.producer_waker.take()
        {
            wakers.push(w);
        }
        if is_terminal && let Some(w) = self.completion_waker.take() {
            wakers.push(w);
        }
    }

    fn is_all_queued_flushed(&self, discard_body: bool) -> bool {
        if discard_body {
            self.terminal_flushed
        } else {
            self.buffered_bytes == 0 && self.flushed_seq >= self.queued_seq
        }
    }

    fn has_pending_write(&self) -> bool {
        self.cancelled.is_none()
            && (!self.chunks.is_empty()
                || self.flushed_seq < self.queued_seq
                || (self.eof && !self.terminal_flushed))
    }
}

/// Handle observing true transport flush completion of a finished HTTP/2 send stream (including
/// its terminal `END_STREAM` frame).
pub struct H2SendCompletion {
    inner: Arc<Mutex<SendStreamInner>>,
    driver: DriverHook,
}

impl H2SendCompletion {
    /// Polls until the stream's terminal `END_STREAM` frame has been flushed to the underlying
    /// transport, or returns an error if the stream was reset or the connection failed.
    pub fn poll_complete(&mut self, cx: &Context<'_>) -> Poll<Result<(), H2Error>> {
        let pending = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(err) = guard.cancelled.clone() {
                return Poll::Ready(Err(err));
            }
            if guard.terminal_flushed {
                false
            } else {
                update_waker(&mut guard.completion_waker, cx.waker());
                true
            }
        };
        if pending {
            self.driver.notify_activity();
            Poll::Pending
        } else {
            Poll::Ready(Ok(()))
        }
    }
}

impl Future for H2SendCompletion {
    type Output = Result<(), H2Error>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.get_mut().poll_complete(cx)
    }
}

struct PendingClientUpload {
    sender: H2BodySender,
    body: Vec<u8>,
    offset: usize,
}

impl PendingClientUpload {
    /// Pumps as many remaining upload slices as fit in the stream send buffer without blocking.
    /// Returns `true` when the upload has finished or been cancelled by the peer.
    fn pump(&mut self, cx: &Context<'_>) -> bool {
        if self.sender.finished || self.sender.is_cancelled() {
            return true;
        }
        while self.offset < self.body.len() {
            let end = (self.offset + MAX_SEND_CHUNK_SLICE).min(self.body.len());
            let slice = self.body[self.offset..end].to_vec();
            match self.sender.try_push_data_or_register(cx, slice) {
                Ok(None) => {
                    self.offset = end;
                }
                Ok(Some(_backpressured)) => {
                    return false;
                }
                Err(_) => {
                    return true;
                }
            }
        }
        // All bytes queued: mark EOF cleanly without consuming `self.sender`.
        self.sender.mark_eof_in_place();
        true
    }
}

#[derive(Clone)]
enum DriverHook {
    Server(Arc<ServerWakeState>),
    Client(Arc<Mutex<ClientCore>>),
}

impl DriverHook {
    fn notify_activity(&self) {
        match self {
            Self::Server(state) => state.notify_conn(),
            Self::Client(core) => {
                let wakers = {
                    let mut guard = core.lock().unwrap_or_else(|e| e.into_inner());
                    guard.drive_nonblocking_once()
                };
                for w in wakers {
                    w.wake();
                }
            }
        }
    }
}

/// Async streaming receiver for HTTP/2 request or response body chunks and optional trailers.
///
/// Pulling chunks automatically credits the HTTP/2 stream and connection receive flow-control
/// windows, providing true end-to-end backpressure.
pub struct H2BodyStream {
    stream_id: u32,
    inner: Arc<Mutex<RecvStreamInner>>,
    driver: DriverHook,
    io_guard: Option<ReactorIoGuard>,
    timer: TimerRegistration,
    io_timeout: Duration,
    read_deadline: Option<Instant>,
    pending_upload: Option<PendingClientUpload>,
}

impl H2BodyStream {
    /// Returns the HTTP/2 stream identifier associated with this body stream.
    pub fn stream_id(&self) -> u32 {
        self.stream_id
    }

    /// Polls for the next [`H2BodyChunk`] (`Data` or `Trailers`), returning `Ok(None)` on clean
    /// `END_STREAM`.
    pub fn poll_next_chunk(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Option<H2BodyChunk>, H2Error>> {
        self.io_guard = None;

        if let Some(upload) = self.pending_upload.as_mut()
            && upload.pump(cx)
        {
            self.pending_upload = None;
        }

        if let Some(res) = self.try_pop_ready(cx) {
            self.read_deadline = None;
            self.timer.cancel();
            return Poll::Ready(res);
        }

        if let DriverHook::Client(core) = &self.driver {
            let core_cloned = Arc::clone(core);
            let deadline = *self
                .read_deadline
                .get_or_insert_with(|| Instant::now() + self.io_timeout);
            if let Err(err) = drive_client_and_register(
                &core_cloned,
                cx,
                &mut self.io_guard,
                &mut self.timer,
                deadline,
            ) {
                self.read_deadline = None;
                self.timer.cancel();
                return Poll::Ready(Err(err));
            }
            if let Some(upload) = self.pending_upload.as_mut()
                && upload.pump(cx)
            {
                self.pending_upload = None;
            }
            if let Some(res) = self.try_pop_ready(cx) {
                self.io_guard = None;
                self.read_deadline = None;
                self.timer.cancel();
                return Poll::Ready(res);
            }
        }

        Poll::Pending
    }

    fn try_pop_ready(&self, cx: &Context<'_>) -> Option<Result<Option<H2BodyChunk>, H2Error>> {
        let mut consumed = false;
        let out = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(chunk) = guard.chunks.pop_front() {
                if let H2BodyChunk::Data(ref b) = chunk {
                    guard.buffered_bytes = guard.buffered_bytes.saturating_sub(b.len());
                    guard.unreported_consumed = guard.unreported_consumed.saturating_add(b.len());
                    guard.conn_consumed.fetch_add(b.len(), Ordering::AcqRel);
                    consumed = true;
                }
                Some(Ok(Some(chunk)))
            } else if let Some(err) = guard.error.clone() {
                Some(Err(err))
            } else if guard.remote_eof {
                Some(Ok(None))
            } else {
                update_waker(&mut guard.waker, cx.waker());
                None
            }
        };
        if consumed {
            self.driver.notify_activity();
        }
        out
    }

    /// Awaits the next [`H2BodyChunk`] (`Data` or `Trailers`), or `Ok(None)` when the stream ends.
    pub async fn next_chunk(&mut self) -> Result<Option<H2BodyChunk>, H2Error> {
        std::future::poll_fn(|cx| self.poll_next_chunk(cx)).await
    }

    /// Collects all remaining body `Data` bytes and optional final `Trailers` until `END_STREAM`.
    pub async fn collect_all(&mut self) -> Result<(Vec<u8>, Option<Vec<H2Header>>), H2Error> {
        let mut body = Vec::new();
        let mut trailers: Option<Vec<H2Header>> = None;
        while let Some(chunk) = self.next_chunk().await? {
            match chunk {
                H2BodyChunk::Data(data) => body.extend_from_slice(&data),
                H2BodyChunk::Trailers(t) => match &mut trailers {
                    Some(existing) => existing.extend(t),
                    None => trailers = Some(t),
                },
            }
        }
        Ok((body, trailers))
    }
}

impl Drop for H2BodyStream {
    fn drop(&mut self) {
        self.io_guard = None;
        self.timer.cancel();
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.dropped = true;
            guard.waker = None;
            let mut discarded = 0usize;
            while let Some(chunk) = guard.chunks.pop_front() {
                if let H2BodyChunk::Data(b) = chunk {
                    discarded = discarded.saturating_add(b.len());
                }
            }
            guard.buffered_bytes = 0;
            if discarded > 0 {
                guard.unreported_consumed = guard.unreported_consumed.saturating_add(discarded);
                guard.conn_consumed.fetch_add(discarded, Ordering::AcqRel);
            }
        }
        self.driver.notify_activity();
    }
}

/// Async backpressured sender for HTTP/2 request or response body chunks and optional trailers.
pub struct H2BodySender {
    stream_id: u32,
    inner: Arc<Mutex<SendStreamInner>>,
    driver: DriverHook,
    discard_body: bool,
    finished: bool,
    io_timeout: Duration,
}

impl H2BodySender {
    /// Returns the HTTP/2 stream identifier associated with this body sender.
    pub fn stream_id(&self) -> u32 {
        self.stream_id
    }

    /// Returns `true` if the stream was cancelled by the peer (`RST_STREAM`) or connection closed.
    pub fn is_cancelled(&self) -> bool {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.cancelled.is_some()
    }

    /// Sends application body bytes on this stream, applying backpressure when the stream's send
    /// buffer is full or peer flow-control windows are exhausted.
    pub async fn send_data(&mut self, data: Vec<u8>) -> Result<(), H2Error> {
        if self.finished {
            return Err(H2Error::stream(
                self.stream_id,
                H2ErrorCode::StreamClosed,
                "cannot send DATA after stream finished",
            ));
        }
        if self.discard_body {
            // Suppress response body on HEAD requests while still surfacing peer cancellation.
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(err) = guard.cancelled.clone() {
                return Err(err);
            }
            return Ok(());
        }
        if data.is_empty() {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(err) = guard.cancelled.clone() {
                return Err(err);
            }
            return Ok(());
        }

        if data.len() <= MAX_SEND_CHUNK_SLICE {
            return self.send_single_chunk(data).await;
        }

        // Split oversized writes into bounded slices so flow-control backpressure applies smoothly.
        let mut offset = 0usize;
        while offset < data.len() {
            let end = (offset + MAX_SEND_CHUNK_SLICE).min(data.len());
            self.send_single_chunk(data[offset..end].to_vec()).await?;
            offset = end;
        }
        Ok(())
    }

    async fn send_single_chunk(&mut self, chunk: Vec<u8>) -> Result<(), H2Error> {
        let mut pending_chunk = Some(chunk);
        let mut io_guard: Option<ReactorIoGuard> = None;
        let mut timer = TimerRegistration::new();
        let deadline = Instant::now() + self.io_timeout;

        std::future::poll_fn(|cx| {
            io_guard = None;
            let pushed = {
                let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(err) = guard.cancelled.clone() {
                    timer.cancel();
                    return Poll::Ready(Err(err));
                }
                if guard.eof {
                    timer.cancel();
                    return Poll::Ready(Err(H2Error::stream(
                        self.stream_id,
                        H2ErrorCode::StreamClosed,
                        "cannot send DATA on closed stream",
                    )));
                }
                if guard.buffered_bytes < guard.high_water_bytes {
                    let bytes = pending_chunk.take().expect("chunk available");
                    guard.buffered_bytes = guard.buffered_bytes.saturating_add(bytes.len());
                    guard.queued_seq = guard.queued_seq.saturating_add(bytes.len() as u64);
                    guard.chunks.push_back(bytes);
                    true
                } else {
                    update_waker(&mut guard.producer_waker, cx.waker());
                    false
                }
            };

            if pushed {
                timer.cancel();
                self.driver.notify_activity();
                return Poll::Ready(Ok(()));
            }

            match &self.driver {
                DriverHook::Server(state) => {
                    state.notify_conn();
                    Poll::Pending
                }
                DriverHook::Client(core) => {
                    if let Err(err) =
                        drive_client_and_register(core, cx, &mut io_guard, &mut timer, deadline)
                    {
                        timer.cancel();
                        return Poll::Ready(Err(err));
                    }
                    // Re-check capacity after driving client I/O.
                    let pushed_after = {
                        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(err) = guard.cancelled.clone() {
                            timer.cancel();
                            return Poll::Ready(Err(err));
                        }
                        if guard.buffered_bytes < guard.high_water_bytes {
                            let bytes = pending_chunk.take().expect("chunk available");
                            guard.buffered_bytes = guard.buffered_bytes.saturating_add(bytes.len());
                            guard.queued_seq = guard.queued_seq.saturating_add(bytes.len() as u64);
                            guard.chunks.push_back(bytes);
                            true
                        } else {
                            update_waker(&mut guard.producer_waker, cx.waker());
                            false
                        }
                    };
                    if pushed_after {
                        io_guard = None;
                        timer.cancel();
                        self.driver.notify_activity();
                        Poll::Ready(Ok(()))
                    } else {
                        Poll::Pending
                    }
                }
            }
        })
        .await
    }

    /// Waits until all currently queued body bytes on this stream have been flushed onto the
    /// underlying connection transport.
    pub async fn flush(&mut self) -> Result<(), H2Error> {
        let mut io_guard: Option<ReactorIoGuard> = None;
        let mut timer = TimerRegistration::new();
        let deadline = Instant::now() + self.io_timeout;

        std::future::poll_fn(|cx| {
            io_guard = None;
            {
                let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(err) = guard.cancelled.clone() {
                    timer.cancel();
                    return Poll::Ready(Err(err));
                }
                if guard.is_all_queued_flushed(self.discard_body) {
                    timer.cancel();
                    return Poll::Ready(Ok(()));
                }
                update_waker(&mut guard.producer_waker, cx.waker());
            }

            match &self.driver {
                DriverHook::Server(state) => {
                    state.notify_conn();
                    Poll::Pending
                }
                DriverHook::Client(core) => {
                    if let Err(err) =
                        drive_client_and_register(core, cx, &mut io_guard, &mut timer, deadline)
                    {
                        timer.cancel();
                        return Poll::Ready(Err(err));
                    }
                    let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(err) = guard.cancelled.clone() {
                        io_guard = None;
                        timer.cancel();
                        Poll::Ready(Err(err))
                    } else if guard.is_all_queued_flushed(self.discard_body) {
                        io_guard = None;
                        timer.cancel();
                        Poll::Ready(Ok(()))
                    } else {
                        Poll::Pending
                    }
                }
            }
        })
        .await
    }

    /// Sends trailing headers (`HEADERS` with `END_STREAM`) and closes the send half of this
    /// stream.
    pub async fn send_trailers(mut self, trailers: Vec<H2Header>) -> Result<(), H2Error> {
        if self.finished {
            return Err(H2Error::stream(
                self.stream_id,
                H2ErrorCode::StreamClosed,
                "stream already finished",
            ));
        }
        validate_outgoing_trailers(&trailers)?;
        self.finished = true;
        if self.discard_body {
            return Ok(());
        }
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(err) = guard.cancelled.clone() {
                return Err(err);
            }
            if !trailers.is_empty() {
                guard.trailers = Some(trailers);
            }
            guard.eof = true;
        }
        self.driver.notify_activity();
        Ok(())
    }

    /// Finishes the send half of this stream cleanly with `END_STREAM` and no trailers.
    pub async fn finish(mut self) -> Result<(), H2Error> {
        if self.finished {
            return Ok(());
        }
        self.finished = true;
        if self.discard_body {
            return Ok(());
        }
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(err) = guard.cancelled.clone() {
                return Err(err);
            }
            guard.eof = true;
        }
        self.driver.notify_activity();
        Ok(())
    }

    /// Aborts this stream immediately by sending `RST_STREAM(code)`.
    pub fn abort(mut self, code: H2ErrorCode) {
        self.finished = true;
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.chunks.clear();
            guard.buffered_bytes = 0;
            guard.trailers = None;
            guard.abort_code = Some(code);
            guard.eof = true;
        }
        self.driver.notify_activity();
    }

    /// Non-blocking server-side chunk push helper for cooperative poll loops.
    ///
    /// Returns `Ok(None)` when `data` was accepted into the stream's send queue, `Ok(Some(data))`
    /// when backpressured (with `cx.waker()` registered), or `Err` on stream closure/cancellation.
    pub(crate) fn try_push_data_or_register(
        &mut self,
        cx: &Context<'_>,
        data: Vec<u8>,
    ) -> Result<Option<Vec<u8>>, H2Error> {
        if self.finished {
            return Err(H2Error::stream(
                self.stream_id,
                H2ErrorCode::StreamClosed,
                "cannot send DATA after stream finished",
            ));
        }
        if self.discard_body || data.is_empty() {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(err) = guard.cancelled.clone() {
                return Err(err);
            }
            return Ok(None);
        }
        let accepted = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(err) = guard.cancelled.clone() {
                return Err(err);
            }
            if guard.eof {
                return Err(H2Error::stream(
                    self.stream_id,
                    H2ErrorCode::StreamClosed,
                    "cannot send DATA on closed stream",
                ));
            }
            if guard.buffered_bytes < guard.high_water_bytes {
                guard.buffered_bytes = guard.buffered_bytes.saturating_add(data.len());
                guard.queued_seq = guard.queued_seq.saturating_add(data.len() as u64);
                guard.chunks.push_back(data);
                None
            } else {
                update_waker(&mut guard.producer_waker, cx.waker());
                Some(data)
            }
        };
        self.driver.notify_activity();
        Ok(accepted)
    }

    /// Marks EOF on the stream send queue in-place without consuming `self`.
    pub(crate) fn mark_eof_in_place(&mut self) {
        if self.finished {
            return;
        }
        self.finished = true;
        if !self.discard_body {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.eof = true;
        }
        self.driver.notify_activity();
    }

    /// Returns an [`H2SendCompletion`] handle that resolves only when the stream's terminal
    /// `END_STREAM` frame has been flushed to the underlying transport (or on stream reset/error).
    pub fn completion_handle(&self) -> H2SendCompletion {
        H2SendCompletion {
            inner: Arc::clone(&self.inner),
            driver: self.driver.clone(),
        }
    }

    /// Polls whether all queued bytes on this server stream have been flushed onto the
    /// underlying connection transport.
    pub(crate) fn poll_flushed(&mut self, cx: &Context<'_>) -> Poll<Result<(), H2Error>> {
        let pending = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(err) = guard.cancelled.clone() {
                return Poll::Ready(Err(err));
            }
            if guard.is_all_queued_flushed(self.discard_body) {
                false
            } else {
                update_waker(&mut guard.producer_waker, cx.waker());
                true
            }
        };
        if pending {
            self.driver.notify_activity();
            Poll::Pending
        } else {
            Poll::Ready(Ok(()))
        }
    }

    /// Returns the error that cancelled this send stream, if any.
    pub(crate) fn cancelled_error(&self) -> Option<H2Error> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cancelled
            .clone()
    }

    /// Synchronously finishes the send half of this stream with optional trailing headers.
    pub(crate) fn finish_sync(mut self, trailers: Option<Vec<H2Header>>) -> Result<(), H2Error> {
        if self.finished {
            return Ok(());
        }
        if let Some(ref tr) = trailers {
            validate_outgoing_trailers(tr)?;
        }
        self.finished = true;
        if self.discard_body {
            return Ok(());
        }
        {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(err) = guard.cancelled.clone() {
                return Err(err);
            }
            if let Some(tr) = trailers
                && !tr.is_empty()
            {
                guard.trailers = Some(tr);
            }
            guard.eof = true;
        }
        self.driver.notify_activity();
        Ok(())
    }
}

impl Drop for H2BodySender {
    fn drop(&mut self) {
        if !self.finished {
            self.finished = true;
            if !self.discard_body {
                let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                guard.eof = true;
            }
            self.driver.notify_activity();
        }
    }
}

// -----------------------------------------------------------------------------
// Server-Side Response Handle & Wake State
// -----------------------------------------------------------------------------

#[derive(Default)]
struct ServerResponseSlot {
    informational: VecDeque<(u16, Vec<H2Header>)>,
    head: Option<H2ResponseHead>,
    body_tx: Option<Arc<Mutex<SendStreamInner>>>,
    reset_code: Option<H2ErrorCode>,
    sender_dropped: bool,
}

/// Handle given to a server stream handler to send response headers, optional informational
/// `1xx` headers, streaming response bodies, trailers, or `RST_STREAM`.
pub struct H2ResponseSender {
    stream_id: u32,
    is_head_request: bool,
    slot: Arc<Mutex<ServerResponseSlot>>,
    wake_state: Arc<ServerWakeState>,
    high_water_bytes: usize,
    io_timeout: Duration,
    responded: bool,
}

impl H2ResponseSender {
    /// Returns the HTTP/2 stream identifier for this request/response exchange.
    pub fn stream_id(&self) -> u32 {
        self.stream_id
    }

    /// Sends an informational `1xx` response (such as `100 Continue` or `103 Early Hints`) prior
    /// to calling [`Self::send_response`]. Rejects `101 Switching Protocols`.
    pub fn send_informational(
        &mut self,
        status: u16,
        headers: Vec<H2Header>,
    ) -> Result<(), H2Error> {
        if !(100..=199).contains(&status) || status == 101 {
            return Err(H2Error::protocol(format!(
                "invalid HTTP/2 informational status {status}"
            )));
        }
        let head = H2ResponseHead {
            status,
            headers: headers.clone(),
            end_stream: false,
        };
        validate_outgoing_response_head(&head)?;
        {
            let mut guard = self.slot.lock().unwrap_or_else(|e| e.into_inner());
            guard.informational.push_back((status, headers));
        }
        self.wake_state.notify_conn();
        Ok(())
    }

    /// Sends the final response headers (`200..=599`) and returns an [`H2BodySender`] for streaming
    /// response `DATA` frames and optional trailers.
    ///
    /// For `HEAD` requests, `END_STREAM` is automatically set on the `HEADERS` frame and any
    /// subsequent body writes are suppressed per RFC 9110 §9.3.2.
    pub fn send_response(mut self, mut head: H2ResponseHead) -> Result<H2BodySender, H2Error> {
        if head.status < 200 || head.status > 599 {
            return Err(H2Error::protocol(format!(
                "final HTTP/2 response status must be 200..=599, got {}",
                head.status
            )));
        }
        validate_outgoing_response_head(&head)?;
        let discard_body = self.is_head_request || head.status == 204 || head.status == 304;
        if discard_body {
            head.end_stream = true;
        }
        let body_inner = Arc::new(Mutex::new(SendStreamInner::new(
            self.high_water_bytes,
            head.end_stream,
        )));
        self.responded = true;
        {
            let mut guard = self.slot.lock().unwrap_or_else(|e| e.into_inner());
            guard.head = Some(head);
            guard.body_tx = Some(Arc::clone(&body_inner));
        }
        self.wake_state.notify_conn();

        Ok(H2BodySender {
            stream_id: self.stream_id,
            inner: body_inner,
            driver: DriverHook::Server(Arc::clone(&self.wake_state)),
            discard_body,
            finished: false,
            io_timeout: self.io_timeout,
        })
    }

    /// Convenience helper sending a complete response (headers, optional body, optional trailers).
    pub async fn send_full_response(
        self,
        mut head: H2ResponseHead,
        body: Vec<u8>,
        trailers: Option<Vec<H2Header>>,
    ) -> Result<(), H2Error> {
        let has_trailers = trailers.as_ref().is_some_and(|t| !t.is_empty());
        head.end_stream = body.is_empty() && !has_trailers;
        let mut sender = self.send_response(head)?;
        if !body.is_empty() {
            sender.send_data(body).await?;
        }
        if let Some(t) = trailers
            && !t.is_empty()
        {
            return sender.send_trailers(t).await;
        }
        sender.finish().await
    }

    /// Terminates this stream with `RST_STREAM(code)` without sending a response.
    pub fn reset(mut self, code: H2ErrorCode) {
        self.responded = true;
        {
            let mut guard = self.slot.lock().unwrap_or_else(|e| e.into_inner());
            guard.reset_code = Some(code);
        }
        self.wake_state.notify_conn();
    }
}

impl Drop for H2ResponseSender {
    fn drop(&mut self) {
        if !self.responded {
            self.responded = true;
            {
                let mut guard = self.slot.lock().unwrap_or_else(|e| e.into_inner());
                guard.sender_dropped = true;
            }
            self.wake_state.notify_conn();
        }
    }
}

struct ServerWakeState {
    ready_handlers: Mutex<VecDeque<u32>>,
    conn_waker: Mutex<Option<Waker>>,
    shutdown_requested: AtomicBool,
}

impl ServerWakeState {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            ready_handlers: Mutex::new(VecDeque::new()),
            conn_waker: Mutex::new(None),
            shutdown_requested: AtomicBool::new(false),
        })
    }

    fn set_conn_waker(&self, waker: &Waker) {
        let mut guard = self.conn_waker.lock().unwrap_or_else(|e| e.into_inner());
        update_waker(&mut guard, waker);
    }

    fn notify_conn(&self) {
        let waker = self
            .conn_waker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(w) = waker {
            w.wake();
        }
    }

    fn mark_handler_ready(&self, stream_id: u32) {
        {
            let mut q = self
                .ready_handlers
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !q.contains(&stream_id) {
                q.push_back(stream_id);
            }
        }
        self.notify_conn();
    }

    fn drain_ready_handlers(&self, dst: &mut Vec<u32>) {
        dst.clear();
        let mut q = self
            .ready_handlers
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        dst.extend(q.drain(..));
    }
}

struct StreamHandlerWaker {
    stream_id: u32,
    state: Arc<ServerWakeState>,
}

impl Wake for StreamHandlerWaker {
    fn wake(self: Arc<Self>) {
        self.state.mark_handler_ready(self.stream_id);
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.state.mark_handler_ready(self.stream_id);
    }
}

/// Clonable handle for initiating graceful RFC 9113 §6.8 `GOAWAY` shutdown on an active
/// [`H2ServerConn`].
#[derive(Clone)]
pub struct H2ShutdownHandle {
    state: Arc<ServerWakeState>,
}

impl std::fmt::Debug for H2ShutdownHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("H2ShutdownHandle")
            .field("shutdown_requested", &self.is_shutdown_requested())
            .finish()
    }
}

impl H2ShutdownHandle {
    /// Triggers graceful `GOAWAY` shutdown: the server sends `GOAWAY(last_stream_id, NO_ERROR)`,
    /// refuses new streams with `REFUSED_STREAM`, finishes active in-flight streams up to
    /// [`H2Config::goaway_drain_timeout`], and closes cleanly.
    pub fn initiate_graceful_shutdown(&self) {
        self.state.shutdown_requested.store(true, Ordering::Release);
        self.state.notify_conn();
    }

    /// Returns `true` if graceful shutdown has been requested.
    pub fn is_shutdown_requested(&self) -> bool {
        self.state.shutdown_requested.load(Ordering::Acquire)
    }
}

// -----------------------------------------------------------------------------
// Multiplexed HTTP/2 Server (`H2ServerConn`)
// -----------------------------------------------------------------------------

struct ServerStreamState {
    recv_inner: Arc<Mutex<RecvStreamInner>>,
    resp_slot: Arc<Mutex<ServerResponseSlot>>,
    send_inner: Option<Arc<Mutex<SendStreamInner>>>,
    send_window: i64,
    recv_window: i64,
    consumed_pending: usize,
    remote_half_closed: bool,
    local_half_closed: bool,
    headers_sent: bool,
    is_head_request: bool,
    expected_content_length: Option<u64>,
    received_body_bytes: u64,
    last_read_progress: Instant,
    write_waiting_since: Option<Instant>,
    last_observed_flushed_seq: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ServerPrefaceStage {
    NeedClientPreface,
    NeedClientInitialSettings,
    Running,
}

/// Reactor-driven multiplexed HTTP/2 server connection (`h2` over TLS or `h2c` over TCP).
pub struct H2ServerConn {
    transport: H2Transport,
    config: H2Config,
    wake_state: Arc<ServerWakeState>,
    read_buf: ByteBuffer,
    outbound: OutboundQueue,
    preface_stage: ServerPrefaceStage,
    hpack_decoder: HpackDecoder,
    hpack_encoder: HpackEncoder,
    assembler: HeaderBlockAssembler,
    rejected_header_stream: Option<(u32, H2ErrorCode)>,
    dos_guard: DoSGuard,
    peer_max_frame_size: u32,
    peer_initial_window_size: u32,
    local_recv_initial_window: u32,
    initial_settings_acked: bool,
    conn_send_window: i64,
    conn_recv_window: i64,
    conn_consumed_pending: usize,
    conn_consumed_atomic: Arc<AtomicUsize>,
    max_peer_stream_id: u32,
    highest_seen_peer_stream_id: u32,
    streams: HashMap<u32, ServerStreamState>,
    rr_order: VecDeque<u32>,
    recently_reset_locally: HashSet<u32>,
    peer_eof: bool,
    peer_goaway_received: bool,
    goaway_sent_last_stream_id: Option<u32>,
    goaway_sent_at: Option<Instant>,
    last_activity: Instant,
}

impl H2ServerConn {
    /// Creates a new [`H2ServerConn`] over `transport` with the given [`H2Config`].
    pub fn new(transport: H2Transport, config: H2Config) -> Self {
        Self::with_initial_bytes(transport, config, Vec::new())
    }

    /// Creates a new [`H2ServerConn`] seeded with bytes already read from `transport` (for example,
    /// after sniffing [`HTTP2_PREFACE`] on a plaintext `h2c` connection).
    pub fn with_initial_bytes(
        transport: H2Transport,
        config: H2Config,
        initial_bytes: Vec<u8>,
    ) -> Self {
        let config = config.normalized();
        let max_header_block_bytes = (config.max_header_list_size as usize)
            .saturating_mul(2)
            .max(32_768);
        let mut conn = Self {
            transport,
            wake_state: ServerWakeState::new(),
            read_buf: ByteBuffer::from_initial(initial_bytes),
            outbound: OutboundQueue::default(),
            preface_stage: ServerPrefaceStage::NeedClientPreface,
            hpack_decoder: HpackDecoder::new(
                DEFAULT_HEADER_TABLE_SIZE,
                config.max_header_list_size as usize,
            ),
            hpack_encoder: HpackEncoder::new(DEFAULT_HEADER_TABLE_SIZE),
            assembler: HeaderBlockAssembler::new(
                config.max_continuation_frames,
                max_header_block_bytes,
            ),
            rejected_header_stream: None,
            dos_guard: DoSGuard::from_config(&config),
            peer_max_frame_size: MIN_MAX_FRAME_SIZE,
            peer_initial_window_size: DEFAULT_INITIAL_WINDOW_SIZE,
            local_recv_initial_window: DEFAULT_INITIAL_WINDOW_SIZE,
            initial_settings_acked: false,
            conn_send_window: i64::from(DEFAULT_INITIAL_WINDOW_SIZE),
            conn_recv_window: i64::from(DEFAULT_INITIAL_WINDOW_SIZE),
            conn_consumed_pending: 0,
            conn_consumed_atomic: Arc::new(AtomicUsize::new(0)),
            max_peer_stream_id: 0,
            highest_seen_peer_stream_id: 0,
            streams: HashMap::new(),
            rr_order: VecDeque::new(),
            recently_reset_locally: HashSet::new(),
            peer_eof: false,
            peer_goaway_received: false,
            goaway_sent_last_stream_id: None,
            goaway_sent_at: None,
            last_activity: Instant::now(),
            config,
        };
        conn.queue_initial_server_preface();
        conn
    }

    fn max_read_buffer_bytes(&self) -> usize {
        (FRAME_HEADER_LEN + self.config.max_frame_size as usize).max(131_072)
    }

    fn next_stream_deadline(&self) -> Option<Instant> {
        let mut earliest: Option<Instant> = None;
        for st in self.streams.values() {
            if let Some(read_to) = self.config.stream_read_timeout
                && !st.remote_half_closed
            {
                let dl = st.last_read_progress + read_to;
                earliest = Some(match earliest {
                    Some(prev) => prev.min(dl),
                    None => dl,
                });
            }
            if let Some(write_to) = self.config.stream_write_timeout
                && let Some(since) = st.write_waiting_since
            {
                let dl = since + write_to;
                earliest = Some(match earliest {
                    Some(prev) => prev.min(dl),
                    None => dl,
                });
            }
        }
        earliest
    }

    fn expire_stalled_streams<Fut>(
        &mut self,
        now: Instant,
        active_handlers: &mut HashMap<u32, (Pin<Box<Fut>>, Waker)>,
    ) -> Result<bool, H2Error> {
        let mut expired = Vec::new();
        for (&sid, st) in &self.streams {
            let read_expired = self
                .config
                .stream_read_timeout
                .is_some_and(|to| !st.remote_half_closed && now >= st.last_read_progress + to);
            let write_expired = self.config.stream_write_timeout.is_some_and(|to| {
                st.write_waiting_since
                    .is_some_and(|since| now >= since + to)
            });
            if read_expired || write_expired {
                expired.push(sid);
            }
        }
        if expired.is_empty() {
            return Ok(false);
        }
        for sid in expired {
            self.reset_and_remove_stream(sid, H2ErrorCode::Cancel, active_handlers)?;
        }
        Ok(true)
    }

    /// Returns a clonable [`H2ShutdownHandle`] that initiates graceful `GOAWAY` drain on this
    /// connection.
    pub fn shutdown_handle(&self) -> H2ShutdownHandle {
        H2ShutdownHandle {
            state: Arc::clone(&self.wake_state),
        }
    }

    /// Immediately sends `GOAWAY(last_stream_id, NO_ERROR)` and flushes pending outbound data,
    /// draining cleanly.
    pub async fn send_goaway_and_drain(&mut self) -> Result<(), H2Error> {
        self.initiate_goaway(H2ErrorCode::NoError, b"");
        self.flush_outbound_async(self.config.goaway_drain_timeout.min(Duration::from_secs(2)))
            .await?;
        #[cfg(feature = "tls")]
        if self.transport.is_tls() {
            self.transport
                .shutdown_tls(Duration::from_millis(250))
                .await;
        }
        self.transport.shutdown_write_best_effort();
        Ok(())
    }

    /// Serves incoming multiplexed HTTP/2 streams on this connection using `handler`.
    ///
    /// Each incoming request invokes `handler(req_head, req_body, resp_sender)` concurrently on
    /// the calling [`crate::AsyncComponentRuntime`] task without head-of-line blocking across
    /// streams.
    pub async fn serve<'a, F, Fut>(mut self, mut handler: F) -> Result<(), H2Error>
    where
        F: FnMut(H2RequestHead, H2BodyStream, H2ResponseSender) -> Fut + 'a,
        Fut: Future<Output = ()> + 'a,
    {
        let mut active_handlers: HashMap<u32, (Pin<Box<Fut>>, Waker)> = HashMap::new();
        let mut ready_ids: Vec<u32> = Vec::new();
        let mut io_guard: Option<ReactorIoGuard> = None;
        let mut timer = TimerRegistration::new();

        let serve_res = std::future::poll_fn(|cx| {
            io_guard = None;
            self.wake_state.set_conn_waker(cx.waker());

            for _ in 0..MAX_POLL_ITERATIONS {
                let mut made_progress = false;

                // 1. Check graceful shutdown trigger.
                if self.wake_state.shutdown_requested.load(Ordering::Acquire)
                    && self.goaway_sent_last_stream_id.is_none()
                {
                    self.initiate_goaway(H2ErrorCode::NoError, b"");
                    made_progress = true;
                }

                // 2. Non-blocking read from transport (respecting configured SETTINGS_MAX_FRAME_SIZE).
                let mut read_want_read = !self.peer_eof;
                let mut read_want_write = false;
                let read_limit = self.max_read_buffer_bytes();
                if !self.peer_eof && self.read_buf.len() < read_limit {
                    let max_extra = (read_limit - self.read_buf.len()).min(65_536);
                    match self
                        .transport
                        .try_read_nonblocking(self.read_buf.push_buf_mut(), max_extra)
                    {
                        Ok(TransportReadStep::Bytes(n)) => {
                            if n > 0 {
                                self.last_activity = Instant::now();
                                made_progress = true;
                            }
                        }
                        Ok(TransportReadStep::Eof) => {
                            self.peer_eof = true;
                            read_want_read = false;
                            made_progress = true;
                        }
                        Ok(TransportReadStep::WouldBlock {
                            want_read,
                            want_write,
                        }) => {
                            read_want_read = want_read;
                            read_want_write = want_write;
                        }
                        Err(e) => {
                            timer.cancel();
                            return Poll::Ready(Err(H2Error::io(e)));
                        }
                    }
                }

                // 3. Process preface & frames in read buffer.
                match self.process_inbound_bytes(&mut handler, &mut active_handlers) {
                    Ok(processed) => {
                        if processed {
                            self.last_activity = Instant::now();
                            made_progress = true;
                        }
                    }
                    Err(err) => {
                        timer.cancel();
                        return Poll::Ready(Err(err));
                    }
                }

                // 4. Poll ready stream handler futures cooperatively.
                self.wake_state.drain_ready_handlers(&mut ready_ids);
                for stream_id in ready_ids.drain(..) {
                    if let Some((mut fut, waker)) = active_handlers.remove(&stream_id) {
                        made_progress = true;
                        let mut hcx = Context::from_waker(&waker);
                        match fut.as_mut().poll(&mut hcx) {
                            Poll::Ready(()) => {}
                            Poll::Pending => {
                                active_handlers.insert(stream_id, (fut, waker));
                            }
                        }
                    }
                }

                // 5. Schedule outbound response HEADERS, fair round-robin DATA, trailers, and
                //    receive WINDOW_UPDATEs.
                match self.schedule_outbound_frames(&mut active_handlers) {
                    Ok(scheduled) => {
                        if scheduled {
                            made_progress = true;
                        }
                    }
                    Err(err) => {
                        timer.cancel();
                        return Poll::Ready(Err(err));
                    }
                }

                // 6. Flush outbound queue to transport.
                match self.flush_outbound_nonblocking() {
                    Ok(flushed_any) => {
                        if flushed_any {
                            self.last_activity = Instant::now();
                            made_progress = true;
                        }
                    }
                    Err(e) => {
                        timer.cancel();
                        return Poll::Ready(Err(H2Error::io(e)));
                    }
                }

                // 6b. Enforce per-stream read/write stall deadlines independently of sibling streams.
                match self.expire_stalled_streams(Instant::now(), &mut active_handlers) {
                    Ok(true) => {
                        continue;
                    }
                    Ok(false) => {}
                    Err(err) => {
                        timer.cancel();
                        return Poll::Ready(Err(err));
                    }
                }

                // 7. Check completion / drain termination conditions.
                let pending_write = !self.outbound.is_empty() || self.transport.wants_write();
                if self.goaway_sent_last_stream_id.is_some() {
                    let drained =
                        self.streams.is_empty() && active_handlers.is_empty() && !pending_write;
                    let timed_out = self
                        .goaway_sent_at
                        .is_some_and(|t| Instant::now() >= t + self.config.goaway_drain_timeout);
                    if drained || timed_out {
                        timer.cancel();
                        return Poll::Ready(Ok(()));
                    }
                }

                if self.peer_eof {
                    if self.streams.is_empty() && active_handlers.is_empty() && !pending_write {
                        timer.cancel();
                        return Poll::Ready(Ok(()));
                    }
                    // Peer closed TCP while streams were still expecting request data: signal EOF
                    // / error to any non-half-closed streams so handlers don't hang forever.
                    let mut cancelled_any = false;
                    for (&sid, st) in &mut self.streams {
                        if !st.remote_half_closed {
                            st.remote_half_closed = true;
                            let w = st
                                .recv_inner
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .set_error(H2Error::stream(
                                    sid,
                                    H2ErrorCode::Cancel,
                                    "peer closed connection before request END_STREAM",
                                ));
                            if let Some(w) = w {
                                w.wake();
                            }
                            cancelled_any = true;
                        }
                    }
                    if cancelled_any {
                        continue;
                    }
                    if !pending_write && active_handlers.is_empty() && self.streams.is_empty() {
                        timer.cancel();
                        return Poll::Ready(Ok(()));
                    }
                }

                if self.peer_goaway_received
                    && self.streams.is_empty()
                    && active_handlers.is_empty()
                    && !pending_write
                {
                    timer.cancel();
                    return Poll::Ready(Ok(()));
                }

                // Check if any handler became ready during scheduling/flushing.
                let has_ready_handlers = !self
                    .wake_state
                    .ready_handlers
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_empty();
                if has_ready_handlers {
                    continue;
                }

                if !made_progress {
                    let now = Instant::now();
                    let idle_deadline = self.last_activity + self.config.io_timeout;
                    let mut wake_at = idle_deadline;
                    if let Some(stream_dl) = self.next_stream_deadline() {
                        wake_at = wake_at.min(stream_dl);
                    }
                    if let Some(goaway_at) = self.goaway_sent_at {
                        let drain_deadline = goaway_at + self.config.goaway_drain_timeout;
                        if now >= drain_deadline {
                            timer.cancel();
                            return Poll::Ready(Ok(()));
                        }
                        wake_at = wake_at.min(drain_deadline);
                    }
                    if now >= idle_deadline {
                        timer.cancel();
                        return Poll::Ready(Err(H2Error::io(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "HTTP/2 server connection timed out",
                        ))));
                    }

                    let want_read = !self.peer_eof && read_want_read;
                    let want_write = pending_write || read_want_write;
                    if want_read || want_write {
                        let interest = interest_for(want_read, want_write);
                        if let Some(Ok(guard)) = self.transport.register_reactor(interest, cx) {
                            io_guard = Some(guard);
                        } else {
                            wake_at = wake_at.min(now + Duration::from_millis(5));
                        }
                    }
                    timer.arm(cx, wake_at);
                    return Poll::Pending;
                }
            }

            // Cooperative yield after MAX_POLL_ITERATIONS of continuous work.
            cx.waker().wake_by_ref();
            Poll::Pending
        })
        .await;

        // Cleanly cancel any remaining streams/handlers and pending wire notifications.
        drop(active_handlers);
        let mut cleanup_wakers = Vec::new();
        for (&sid, st) in &self.streams {
            let err = H2Error::stream(sid, H2ErrorCode::Cancel, "server connection closing");
            if let Some(w) = st
                .recv_inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .set_error(err.clone())
            {
                cleanup_wakers.push(w);
            }
            if let Some(send_inner) = &st.send_inner {
                send_inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .cancel_into(err, &mut cleanup_wakers);
            }
        }
        self.streams.clear();

        if let Err(ref err) = serve_res {
            self.outbound
                .cancel_all_pending_notifies(err, &mut cleanup_wakers);
            if err.is_connection_error() {
                self.initiate_goaway(err.code, err.message.as_bytes());
                let _ = self.flush_outbound_async(Duration::from_millis(250)).await;
            }
        } else {
            let _ = self.flush_outbound_async(Duration::from_millis(250)).await;
            if !self.outbound.is_empty() || !self.outbound.in_flight_tls.is_empty() {
                let err = H2Error::connection(
                    H2ErrorCode::Cancel,
                    "server connection closed before flushing remaining frames",
                );
                self.outbound
                    .cancel_all_pending_notifies(&err, &mut cleanup_wakers);
            }
        }
        for w in cleanup_wakers {
            w.wake();
        }

        #[cfg(feature = "tls")]
        if self.transport.is_tls() {
            self.transport
                .shutdown_tls(Duration::from_millis(250))
                .await;
        }
        self.transport.shutdown_write_best_effort();

        serve_res
    }

    fn queue_initial_server_preface(&mut self) {
        let settings = Frame::Settings(SettingsFrame {
            ack: false,
            entries: vec![
                Setting::HeaderTableSize(self.config.header_table_size),
                Setting::MaxConcurrentStreams(self.config.max_concurrent_streams),
                Setting::InitialWindowSize(self.config.initial_window_size),
                Setting::MaxFrameSize(self.config.max_frame_size),
                Setting::MaxHeaderListSize(self.config.max_header_list_size),
            ],
        });
        self.outbound.push_frame(&settings, false);

        if self.config.connection_window_size > DEFAULT_INITIAL_WINDOW_SIZE {
            let inc = self.config.connection_window_size - DEFAULT_INITIAL_WINDOW_SIZE;
            self.outbound.push_frame(
                &Frame::WindowUpdate(WindowUpdateFrame {
                    stream_id: 0,
                    increment: inc,
                }),
                false,
            );
            self.conn_recv_window += i64::from(inc);
        }
    }

    fn initiate_goaway(&mut self, code: H2ErrorCode, debug_data: &[u8]) {
        let last_stream_id = self
            .goaway_sent_last_stream_id
            .unwrap_or(self.max_peer_stream_id);
        self.goaway_sent_last_stream_id = Some(last_stream_id);
        if self.goaway_sent_at.is_none() {
            self.goaway_sent_at = Some(Instant::now());
        }
        let clipped = &debug_data[..debug_data.len().min(256)];
        self.outbound.push_frame(
            &Frame::GoAway(GoAwayFrame {
                last_stream_id,
                error_code: code,
                debug_data: clipped.to_vec(),
            }),
            false,
        );
    }

    fn queue_control_frame(&mut self, frame: &Frame) -> Result<(), H2Error> {
        if self.outbound.control_count() + 1 > self.config.max_outbound_control_queue {
            return Err(H2Error::connection(
                H2ErrorCode::EnhanceYourCalm,
                "outbound HTTP/2 control frame queue exceeded limit",
            ));
        }
        self.outbound.push_frame(frame, true);
        Ok(())
    }

    fn send_rst_stream(&mut self, stream_id: u32, code: H2ErrorCode) -> Result<(), H2Error> {
        if self.recently_reset_locally.len() >= MAX_RECENTLY_RESET_TRACKED {
            self.recently_reset_locally.clear();
        }
        self.recently_reset_locally.insert(stream_id);
        self.queue_control_frame(&Frame::RstStream(RstStreamFrame {
            stream_id,
            error_code: code,
        }))
    }

    fn process_inbound_bytes<'a, F, Fut>(
        &mut self,
        handler: &mut F,
        active_handlers: &mut HashMap<u32, (Pin<Box<Fut>>, Waker)>,
    ) -> Result<bool, H2Error>
    where
        F: FnMut(H2RequestHead, H2BodyStream, H2ResponseSender) -> Fut + 'a,
        Fut: Future<Output = ()> + 'a,
    {
        let mut processed_any = false;

        if self.preface_stage == ServerPrefaceStage::NeedClientPreface {
            let avail = self.read_buf.available();
            let check = avail.len().min(HTTP2_PREFACE.len());
            if avail[..check] != HTTP2_PREFACE[..check] {
                return Err(H2Error::connection(
                    H2ErrorCode::ProtocolError,
                    "invalid HTTP/2 client connection preface",
                ));
            }
            if avail.len() < HTTP2_PREFACE.len() {
                if self.peer_eof {
                    return Err(H2Error::connection(
                        H2ErrorCode::ProtocolError,
                        "truncated HTTP/2 client connection preface",
                    ));
                }
                return Ok(false);
            }
            self.read_buf.consume(HTTP2_PREFACE.len());
            self.preface_stage = ServerPrefaceStage::NeedClientInitialSettings;
            processed_any = true;
        }

        loop {
            let parsed = match parse_frame_with_consumed(
                self.read_buf.available(),
                self.config.max_frame_size,
            ) {
                Ok(Some((frame, consumed))) => {
                    self.read_buf.consume(consumed);
                    frame
                }
                Ok(None) => break,
                Err(parse_err) => {
                    if parse_err.consumed > 0 {
                        self.read_buf.consume(parse_err.consumed);
                    }
                    if self.preface_stage == ServerPrefaceStage::NeedClientInitialSettings {
                        return Err(H2Error::connection(
                            H2ErrorCode::ProtocolError,
                            "first client frame after preface must be a valid non-ACK SETTINGS frame",
                        ));
                    }
                    if self.assembler.is_expecting_continuation() {
                        return Err(H2Error::connection(
                            H2ErrorCode::ProtocolError,
                            "malformed frame received while awaiting CONTINUATION",
                        ));
                    }
                    if let Some((sid, fragment, end_headers)) = parse_err.rejected_headers {
                        // Still assemble and decode the HPACK header block so dynamic table and
                        // CONTINUATION contiguity stay synchronized before resetting `sid`.
                        let synthetic = Frame::Headers(HeadersFrame {
                            stream_id: sid,
                            header_block_fragment: fragment,
                            end_stream: false,
                            end_headers,
                            priority: None,
                        });
                        match self.assembler.feed(synthetic)? {
                            AssembledFrame::NeedMoreContinuation => {
                                self.rejected_header_stream = Some((sid, parse_err.error.code));
                            }
                            AssembledFrame::CompleteHeaders {
                                stream_id,
                                header_block,
                                ..
                            } => {
                                let _ = self.hpack_decoder.decode_block(&header_block)?;
                                if !stream_id.is_multiple_of(2)
                                    && stream_id > self.highest_seen_peer_stream_id
                                {
                                    self.highest_seen_peer_stream_id = stream_id;
                                }
                                self.reset_and_remove_stream(
                                    stream_id,
                                    parse_err.error.code,
                                    active_handlers,
                                )?;
                            }
                            AssembledFrame::Other(_) => unreachable!(),
                        }
                        processed_any = true;
                        continue;
                    }
                    if let Some(sid) = parse_err.error.stream_id() {
                        self.reset_and_remove_stream(sid, parse_err.error.code, active_handlers)?;
                        processed_any = true;
                        continue;
                    }
                    return Err(parse_err.error);
                }
            };

            processed_any = true;

            if self.preface_stage == ServerPrefaceStage::NeedClientInitialSettings {
                match &parsed {
                    Frame::Settings(s) if !s.ack => {
                        self.preface_stage = ServerPrefaceStage::Running;
                    }
                    _ => {
                        return Err(H2Error::connection(
                            H2ErrorCode::ProtocolError,
                            "first client frame after preface must be a non-ACK SETTINGS frame",
                        ));
                    }
                }
            }

            let assembled = self.assembler.feed(parsed)?;
            match assembled {
                AssembledFrame::NeedMoreContinuation => {}
                AssembledFrame::CompleteHeaders {
                    stream_id,
                    header_block,
                    end_stream,
                } => {
                    if let Some((rej_sid, rej_code)) = self.rejected_header_stream.take() {
                        if rej_sid != stream_id {
                            return Err(H2Error::connection(
                                H2ErrorCode::ProtocolError,
                                "mismatched CONTINUATION stream id for rejected HEADERS",
                            ));
                        }
                        let _ = self.hpack_decoder.decode_block(&header_block)?;
                        if !stream_id.is_multiple_of(2)
                            && stream_id > self.highest_seen_peer_stream_id
                        {
                            self.highest_seen_peer_stream_id = stream_id;
                        }
                        self.reset_and_remove_stream(stream_id, rej_code, active_handlers)?;
                        continue;
                    }
                    self.handle_complete_headers(
                        stream_id,
                        &header_block,
                        end_stream,
                        handler,
                        active_handlers,
                    )?;
                }
                AssembledFrame::Other(frame) => {
                    self.handle_non_header_frame(frame, active_handlers)?;
                }
            }
        }

        Ok(processed_any)
    }

    fn handle_complete_headers<'a, F, Fut>(
        &mut self,
        stream_id: u32,
        header_block: &[u8],
        end_stream: bool,
        handler: &mut F,
        active_handlers: &mut HashMap<u32, (Pin<Box<Fut>>, Waker)>,
    ) -> Result<(), H2Error>
    where
        F: FnMut(H2RequestHead, H2BodyStream, H2ResponseSender) -> Fut + 'a,
        Fut: Future<Output = ()> + 'a,
    {
        // Client-initiated streams MUST be odd (RFC 9113 §5.1.1).
        if stream_id.is_multiple_of(2) {
            return Err(H2Error::connection(
                H2ErrorCode::ProtocolError,
                format!("client initiated invalid even stream id {stream_id}"),
            ));
        }

        // Always decode HPACK first to keep the dynamic table synchronized (RFC 9113 §4.3).
        let raw_headers = self.hpack_decoder.decode_block(header_block)?;

        if stream_id > self.highest_seen_peer_stream_id {
            // Opening a new stream: always record the observed client stream ID separately from
            // `max_peer_stream_id` (GOAWAY cutoff) so subsequent in-flight frames for a refused
            // stream are not misclassified as arriving on an idle stream.
            self.highest_seen_peer_stream_id = stream_id;

            if let Some(goaway_last) = self.goaway_sent_last_stream_id
                && stream_id > goaway_last
            {
                self.send_rst_stream(stream_id, H2ErrorCode::RefusedStream)?;
                return Ok(());
            }

            self.max_peer_stream_id = stream_id;
            self.dos_guard.record_progress();

            if self.streams.len() >= self.config.max_concurrent_streams as usize {
                self.send_rst_stream(stream_id, H2ErrorCode::RefusedStream)?;
                return Ok(());
            }

            let (req_head, expected_cl) =
                match validate_request_headers(stream_id, raw_headers, end_stream) {
                    Ok(v) => v,
                    Err(err) => {
                        self.send_rst_stream(stream_id, err.code)?;
                        return Ok(());
                    }
                };

            let is_head_request = req_head.method == "HEAD";
            let recv_inner = Arc::new(Mutex::new(RecvStreamInner::new(
                end_stream,
                Arc::clone(&self.conn_consumed_atomic),
            )));
            let resp_slot = Arc::new(Mutex::new(ServerResponseSlot::default()));
            let high_water = (self.peer_initial_window_size as usize).clamp(32_768, 262_144);

            let body_stream = H2BodyStream {
                stream_id,
                inner: Arc::clone(&recv_inner),
                driver: DriverHook::Server(Arc::clone(&self.wake_state)),
                io_guard: None,
                timer: TimerRegistration::new(),
                io_timeout: self.config.io_timeout,
                read_deadline: None,
                pending_upload: None,
            };
            let resp_sender = H2ResponseSender {
                stream_id,
                is_head_request,
                slot: Arc::clone(&resp_slot),
                wake_state: Arc::clone(&self.wake_state),
                high_water_bytes: high_water,
                io_timeout: self.config.io_timeout,
                responded: false,
            };

            let now = Instant::now();
            self.streams.insert(
                stream_id,
                ServerStreamState {
                    recv_inner,
                    resp_slot,
                    send_inner: None,
                    send_window: i64::from(self.peer_initial_window_size),
                    recv_window: i64::from(self.local_recv_initial_window),
                    consumed_pending: 0,
                    remote_half_closed: end_stream,
                    local_half_closed: false,
                    headers_sent: false,
                    is_head_request,
                    expected_content_length: expected_cl,
                    received_body_bytes: 0,
                    last_read_progress: now,
                    write_waiting_since: None,
                    last_observed_flushed_seq: 0,
                },
            );
            self.rr_order.push_back(stream_id);

            let fut = Box::pin(handler(req_head, body_stream, resp_sender));
            let waker = Waker::from(Arc::new(StreamHandlerWaker {
                stream_id,
                state: Arc::clone(&self.wake_state),
            }));
            active_handlers.insert(stream_id, (fut, waker));
            self.wake_state.mark_handler_ready(stream_id);
            Ok(())
        } else {
            // Existing stream: must be open for remote trailers with END_STREAM set.
            let Some(st) = self.streams.get_mut(&stream_id) else {
                if self.recently_reset_locally.contains(&stream_id)
                    || self
                        .goaway_sent_last_stream_id
                        .is_some_and(|last| stream_id > last)
                {
                    return Ok(());
                }
                return Err(H2Error::connection(
                    H2ErrorCode::StreamClosed,
                    format!("HEADERS received on closed stream {stream_id}"),
                ));
            };
            if st.remote_half_closed {
                // RFC 9113 §5.1: HEADERS on a half-closed (remote) stream is a stream error.
                self.reset_and_remove_stream(
                    stream_id,
                    H2ErrorCode::StreamClosed,
                    active_handlers,
                )?;
                return Ok(());
            }
            if !end_stream {
                self.reset_and_remove_stream(
                    stream_id,
                    H2ErrorCode::ProtocolError,
                    active_handlers,
                )?;
                return Ok(());
            }
            let trailers = match validate_trailers(stream_id, raw_headers) {
                Ok(t) => t,
                Err(err) => {
                    self.reset_and_remove_stream(stream_id, err.code, active_handlers)?;
                    return Ok(());
                }
            };
            if let Some(expected) = st.expected_content_length
                && st.received_body_bytes != expected
            {
                self.reset_and_remove_stream(
                    stream_id,
                    H2ErrorCode::ProtocolError,
                    active_handlers,
                )?;
                return Ok(());
            }
            st.remote_half_closed = true;
            st.last_read_progress = Instant::now();
            let waker = st
                .recv_inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push_trailers(trailers);
            if let Some(w) = waker {
                w.wake();
            }
            Ok(())
        }
    }

    fn handle_non_header_frame<Fut>(
        &mut self,
        frame: Frame,
        active_handlers: &mut HashMap<u32, (Pin<Box<Fut>>, Waker)>,
    ) -> Result<(), H2Error> {
        match frame {
            Frame::Data(data) => self.handle_data_frame(data, active_handlers),
            Frame::Settings(s) => {
                self.dos_guard.record_control_frame()?;
                if s.ack {
                    if !self.initial_settings_acked {
                        self.initial_settings_acked = true;
                        self.hpack_decoder
                            .acknowledge_max_table_size(self.config.header_table_size as usize);
                        let delta = i64::from(self.config.initial_window_size)
                            - i64::from(self.local_recv_initial_window);
                        if delta != 0 {
                            for st in self.streams.values_mut() {
                                st.recv_window += delta;
                            }
                        }
                        self.local_recv_initial_window = self.config.initial_window_size;
                    }
                } else {
                    self.apply_peer_settings(&s.entries)?;
                    self.queue_control_frame(&Frame::Settings(SettingsFrame {
                        ack: true,
                        entries: Vec::new(),
                    }))?;
                }
                Ok(())
            }
            Frame::Ping(p) => {
                self.dos_guard.record_control_frame()?;
                if !p.ack {
                    self.queue_control_frame(&Frame::Ping(PingFrame {
                        ack: true,
                        payload: p.payload,
                    }))?;
                }
                Ok(())
            }
            Frame::WindowUpdate(wu) => {
                self.dos_guard.record_control_frame()?;
                if wu.stream_id == 0 {
                    apply_window_update(&mut self.conn_send_window, wu.increment, 0)?;
                } else {
                    if wu.stream_id.is_multiple_of(2)
                        || wu.stream_id > self.highest_seen_peer_stream_id
                    {
                        return Err(H2Error::connection(
                            H2ErrorCode::ProtocolError,
                            format!("WINDOW_UPDATE received on idle stream {}", wu.stream_id),
                        ));
                    }
                    if let Some(st) = self.streams.get_mut(&wu.stream_id)
                        && let Err(err) =
                            apply_window_update(&mut st.send_window, wu.increment, wu.stream_id)
                    {
                        self.reset_and_remove_stream(wu.stream_id, err.code, active_handlers)?;
                    }
                }
                Ok(())
            }
            Frame::RstStream(rst) => {
                self.dos_guard.record_rst_stream(Instant::now())?;
                if rst.stream_id.is_multiple_of(2)
                    || rst.stream_id > self.highest_seen_peer_stream_id
                {
                    return Err(H2Error::connection(
                        H2ErrorCode::ProtocolError,
                        format!("RST_STREAM received on idle stream {}", rst.stream_id),
                    ));
                }
                self.cancel_stream_from_peer(rst.stream_id, rst.error_code, active_handlers);
                Ok(())
            }
            Frame::GoAway(_) => {
                self.peer_goaway_received = true;
                Ok(())
            }
            Frame::Priority(_) => {
                self.dos_guard.record_control_frame()?;
                Ok(())
            }
            Frame::PushPromise(_) => Err(H2Error::connection(
                H2ErrorCode::ProtocolError,
                "clients must not send PUSH_PROMISE frames",
            )),
            Frame::Unknown { .. } => {
                self.dos_guard.record_control_frame()?;
                Ok(())
            }
            Frame::Headers(_) | Frame::Continuation(_) => unreachable!(),
        }
    }

    fn handle_data_frame<Fut>(
        &mut self,
        frame: DataFrame,
        active_handlers: &mut HashMap<u32, (Pin<Box<Fut>>, Waker)>,
    ) -> Result<(), H2Error> {
        let fc_len = frame.flow_controlled_len as i64;
        if fc_len > self.conn_recv_window {
            return Err(H2Error::connection(
                H2ErrorCode::FlowControlError,
                "DATA frame exceeded connection receive window",
            ));
        }
        self.conn_recv_window -= fc_len;

        if frame.stream_id.is_multiple_of(2) || frame.stream_id > self.highest_seen_peer_stream_id {
            return Err(H2Error::connection(
                H2ErrorCode::ProtocolError,
                format!("DATA received on idle stream {}", frame.stream_id),
            ));
        }

        let Some(st) = self.streams.get_mut(&frame.stream_id) else {
            // Stream already closed/refused: credit connection window for discarded payload.
            self.conn_consumed_pending = self
                .conn_consumed_pending
                .saturating_add(frame.flow_controlled_len);
            if self.recently_reset_locally.contains(&frame.stream_id)
                || self
                    .goaway_sent_last_stream_id
                    .is_some_and(|last| frame.stream_id > last)
            {
                return Ok(());
            }
            return Err(H2Error::connection(
                H2ErrorCode::StreamClosed,
                format!("DATA received on closed stream {}", frame.stream_id),
            ));
        };

        if st.remote_half_closed {
            self.conn_consumed_pending = self
                .conn_consumed_pending
                .saturating_add(frame.flow_controlled_len);
            self.reset_and_remove_stream(
                frame.stream_id,
                H2ErrorCode::StreamClosed,
                active_handlers,
            )?;
            return Ok(());
        }

        if fc_len > st.recv_window {
            self.conn_consumed_pending = self
                .conn_consumed_pending
                .saturating_add(frame.flow_controlled_len);
            self.reset_and_remove_stream(
                frame.stream_id,
                H2ErrorCode::FlowControlError,
                active_handlers,
            )?;
            return Ok(());
        }
        st.recv_window -= fc_len;

        // Padding bytes are never buffered for the application; credit them immediately.
        let pad_overhead = frame.flow_controlled_len.saturating_sub(frame.data.len());
        if pad_overhead > 0 {
            self.conn_consumed_pending = self.conn_consumed_pending.saturating_add(pad_overhead);
            st.consumed_pending = st.consumed_pending.saturating_add(pad_overhead);
        }

        if frame.data.is_empty() && !frame.end_stream {
            self.dos_guard.record_empty_data()?;
        } else {
            self.dos_guard.record_progress();
        }

        st.received_body_bytes = st
            .received_body_bytes
            .saturating_add(frame.data.len() as u64);
        if let Some(expected) = st.expected_content_length
            && (st.received_body_bytes > expected
                || (frame.end_stream && st.received_body_bytes != expected))
        {
            self.conn_consumed_pending =
                self.conn_consumed_pending.saturating_add(frame.data.len());
            self.reset_and_remove_stream(
                frame.stream_id,
                H2ErrorCode::ProtocolError,
                active_handlers,
            )?;
            return Ok(());
        }

        let mut wake = None;
        if !frame.data.is_empty() {
            st.last_read_progress = Instant::now();
            wake = st
                .recv_inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push_data(frame.data);
        }
        if frame.end_stream {
            st.remote_half_closed = true;
            st.last_read_progress = Instant::now();
            let w2 = st
                .recv_inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .mark_eof();
            if w2.is_some() {
                wake = w2;
            }
        }
        if let Some(w) = wake {
            w.wake();
        }
        Ok(())
    }

    fn apply_peer_settings(&mut self, entries: &[Setting]) -> Result<(), H2Error> {
        for &setting in entries {
            match setting {
                Setting::HeaderTableSize(v) => {
                    // Cap encoder table size at local configured maximum to bound memory.
                    let effective = (v as usize).min(self.config.header_table_size as usize);
                    self.hpack_encoder.set_max_table_size(effective);
                }
                Setting::EnablePush(_) => {}
                Setting::MaxConcurrentStreams(_) => {}
                Setting::InitialWindowSize(new_initial) => {
                    let delta = i64::from(new_initial) - i64::from(self.peer_initial_window_size);
                    for st in self.streams.values_mut() {
                        apply_initial_window_delta(&mut st.send_window, delta)?;
                    }
                    self.peer_initial_window_size = new_initial;
                }
                Setting::MaxFrameSize(v) => {
                    self.peer_max_frame_size = v;
                }
                Setting::MaxHeaderListSize(_) => {}
            }
        }
        Ok(())
    }

    fn cancel_stream_from_peer<Fut>(
        &mut self,
        stream_id: u32,
        code: H2ErrorCode,
        active_handlers: &mut HashMap<u32, (Pin<Box<Fut>>, Waker)>,
    ) {
        active_handlers.remove(&stream_id);
        self.outbound.drop_unsent_data_for_stream(stream_id);
        if let Some(st) = self.streams.remove(&stream_id) {
            let err = H2Error::stream(stream_id, code, format!("stream reset by peer ({code})"));
            let mut wakers = Vec::new();
            {
                let mut g = st.recv_inner.lock().unwrap_or_else(|e| e.into_inner());
                g.discard_all_buffered();
                if let Some(w) = g.set_error(err.clone()) {
                    wakers.push(w);
                }
            }
            if let Some(send_inner) = st.send_inner {
                send_inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .cancel_into(err, &mut wakers);
            }
            for w in wakers {
                w.wake();
            }
        }
    }

    fn reset_and_remove_stream<Fut>(
        &mut self,
        stream_id: u32,
        code: H2ErrorCode,
        active_handlers: &mut HashMap<u32, (Pin<Box<Fut>>, Waker)>,
    ) -> Result<(), H2Error> {
        self.cancel_stream_from_peer(stream_id, code, active_handlers);
        self.send_rst_stream(stream_id, code)
    }

    fn schedule_outbound_frames<Fut>(
        &mut self,
        active_handlers: &mut HashMap<u32, (Pin<Box<Fut>>, Waker)>,
    ) -> Result<bool, H2Error> {
        let mut scheduled_any = false;
        let mut wakers_to_wake: Vec<Waker> = Vec::new();
        let mut streams_to_reset: Vec<(u32, H2ErrorCode)> = Vec::new();
        let mut streams_no_error_stop: Vec<u32> = Vec::new();
        let mut streams_completed: Vec<u32> = Vec::new();
        let now = Instant::now();

        // Pass 1: Drain consumed receive bytes -> stream & connection WINDOW_UPDATEs, inspect
        // ServerResponseSlots for informational/final HEADERS/resets, and handle zero-credit
        // outbound transitions (aborts, trailers, empty DATA(END_STREAM)) without disturbing
        // the DATA round-robin cursor.
        let stream_ids: Vec<u32> = self.streams.keys().copied().collect();
        let stream_wu_threshold = (self.local_recv_initial_window as usize / 2).max(1);

        for sid in stream_ids {
            let Some(st) = self.streams.get_mut(&sid) else {
                continue;
            };

            let (consumed, recv_dropped) = {
                let mut g = st.recv_inner.lock().unwrap_or_else(|e| e.into_inner());
                (g.take_unreported_consumed(), g.dropped)
            };
            if consumed > 0 && !st.remote_half_closed {
                st.consumed_pending = st.consumed_pending.saturating_add(consumed);
            }
            if !st.remote_half_closed && st.consumed_pending >= stream_wu_threshold {
                let inc = st.consumed_pending.min(MAX_WINDOW_SIZE as usize) as u32;
                st.consumed_pending -= inc as usize;
                st.recv_window += i64::from(inc);
                self.outbound.push_frame(
                    &Frame::WindowUpdate(WindowUpdateFrame {
                        stream_id: sid,
                        increment: inc,
                    }),
                    false,
                );
                scheduled_any = true;
            }

            // Check response slot for informational headers / final headers / resets.
            let (infos, final_head, body_tx, reset_code, dropped_without_response) = {
                let mut g = st.resp_slot.lock().unwrap_or_else(|e| e.into_inner());
                let infos: Vec<(u16, Vec<H2Header>)> = g.informational.drain(..).collect();
                let head = g.head.take();
                let btx = g.body_tx.take();
                let rst = g.reset_code.take();
                let dropped =
                    g.sender_dropped && !st.headers_sent && head.is_none() && rst.is_none();
                (infos, head, btx, rst, dropped)
            };

            for (status, headers) in infos {
                if !st.headers_sent {
                    let info_head = H2ResponseHead {
                        status,
                        headers,
                        end_stream: false,
                    };
                    let block = self.hpack_encoder.encode_response_head(&info_head)?;
                    self.outbound
                        .push_headers(sid, &block, false, self.peer_max_frame_size, None);
                    scheduled_any = true;
                }
            }

            if let Some(code) = reset_code {
                streams_to_reset.push((sid, code));
                continue;
            }
            if dropped_without_response {
                streams_to_reset.push((sid, H2ErrorCode::InternalError));
                continue;
            }

            if let Some(mut head) = final_head {
                if st.is_head_request || head.status == 204 || head.status == 304 {
                    head.end_stream = true;
                }
                let block = self.hpack_encoder.encode_response_head(&head)?;
                let notify = if head.end_stream {
                    body_tx.as_ref().map(|tx| OutboundSendNotify {
                        send_inner: Arc::clone(tx),
                        flushed_seq: 0,
                        is_terminal: true,
                    })
                } else {
                    None
                };
                self.outbound.push_headers(
                    sid,
                    &block,
                    head.end_stream,
                    self.peer_max_frame_size,
                    notify,
                );
                st.headers_sent = true;
                st.send_inner = body_tx;
                if head.end_stream {
                    st.local_half_closed = true;
                }
                scheduled_any = true;
            }

            // Handle zero-credit send transitions (aborts, EOF trailers / empty END_STREAM).
            if !st.local_half_closed
                && let Some(send_inner) = st.send_inner.as_ref().cloned()
            {
                let mut guard = send_inner.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(code) = guard.abort_code.take() {
                    drop(guard);
                    streams_to_reset.push((sid, code));
                    continue;
                }
                if guard.chunks.is_empty() && guard.eof {
                    let trailers = guard.trailers.take();
                    let final_seq = guard.scheduled_seq;
                    if let Some(w) = guard.producer_waker.take() {
                        wakers_to_wake.push(w);
                    }
                    drop(guard);

                    let notify = Some(OutboundSendNotify {
                        send_inner: Arc::clone(&send_inner),
                        flushed_seq: final_seq,
                        is_terminal: true,
                    });
                    if let Some(t) = trailers
                        && !t.is_empty()
                    {
                        let block = self.hpack_encoder.encode_trailers(&t)?;
                        self.outbound.push_headers(
                            sid,
                            &block,
                            true,
                            self.peer_max_frame_size,
                            notify,
                        );
                    } else {
                        self.outbound
                            .push_stream_data(sid, Vec::new(), true, notify);
                    }
                    st.local_half_closed = true;
                    scheduled_any = true;
                }
            }

            // Track per-stream write stall deadline when response data/EOF is pending flush.
            if let Some(send_inner) = &st.send_inner {
                let g = send_inner.lock().unwrap_or_else(|e| e.into_inner());
                if g.flushed_seq > st.last_observed_flushed_seq {
                    st.last_observed_flushed_seq = g.flushed_seq;
                    st.write_waiting_since = None;
                }
                if g.has_pending_write() {
                    st.write_waiting_since.get_or_insert(now);
                } else {
                    st.write_waiting_since = None;
                }
            }

            // If response finished and consumer dropped unread request body while peer still
            // sending, reset cleanly with NO_ERROR per RFC 9113 §8.1.
            if st.local_half_closed && !st.remote_half_closed && recv_dropped {
                streams_no_error_stop.push(sid);
                continue;
            }
            if st.local_half_closed && st.remote_half_closed {
                streams_completed.push(sid);
            }
        }

        // Connection-level receive WINDOW_UPDATE (collects consumed/dropped bytes from all
        // streams, including streams already removed after END_STREAM).
        let conn_atomic_delta = self.conn_consumed_atomic.swap(0, Ordering::AcqRel);
        if conn_atomic_delta > 0 {
            self.conn_consumed_pending =
                self.conn_consumed_pending.saturating_add(conn_atomic_delta);
        }
        let conn_wu_threshold = (self.config.connection_window_size as usize / 2).max(1);
        if self.conn_consumed_pending >= conn_wu_threshold
            || (self.conn_recv_window < i64::from(self.local_recv_initial_window)
                && self.conn_consumed_pending > 0)
        {
            let inc = self.conn_consumed_pending.min(MAX_WINDOW_SIZE as usize) as u32;
            self.conn_consumed_pending -= inc as usize;
            self.conn_recv_window += i64::from(inc);
            self.outbound.push_frame(
                &Frame::WindowUpdate(WindowUpdateFrame {
                    stream_id: 0,
                    increment: inc,
                }),
                false,
            );
            scheduled_any = true;
        }

        // Pass 2: Fair round-robin DATA scheduling across active streams.
        // Exit immediately when `conn_send_window == 0` so the cursor rests right after the last
        // stream that consumed connection credit (preventing starvation under small grants).
        let mut rounds_remaining = self.rr_order.len();
        while rounds_remaining > 0
            && self.conn_send_window > 0
            && self.outbound.len() < OUTBOUND_DATA_HIGH_WATER
        {
            rounds_remaining -= 1;
            let Some(sid) = self.rr_order.pop_front() else {
                break;
            };
            let Some(st) = self.streams.get_mut(&sid) else {
                continue;
            };

            if st.local_half_closed {
                if st.remote_half_closed {
                    streams_completed.push(sid);
                }
                continue;
            }

            let Some(send_inner) = st.send_inner.as_ref().cloned() else {
                self.rr_order.push_back(sid);
                continue;
            };

            let mut guard = send_inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(code) = guard.abort_code.take() {
                drop(guard);
                streams_to_reset.push((sid, code));
                continue;
            }

            if !guard.chunks.is_empty() {
                let avail_win = st.send_window.min(self.conn_send_window);
                if avail_win > 0 {
                    let max_send = (self.peer_max_frame_size as usize).min(avail_win as usize);
                    let mut front = guard.chunks.pop_front().expect("chunk exists");
                    let to_send = if front.len() <= max_send {
                        front
                    } else {
                        let tail = front.split_off(max_send);
                        guard.chunks.push_front(tail);
                        front
                    };
                    guard.buffered_bytes = guard.buffered_bytes.saturating_sub(to_send.len());
                    guard.scheduled_seq = guard.scheduled_seq.saturating_add(to_send.len() as u64);
                    let target_seq = guard.scheduled_seq;
                    let is_final = guard.chunks.is_empty() && guard.eof && guard.trailers.is_none();
                    if guard.buffered_bytes < guard.high_water_bytes
                        && let Some(w) = guard.producer_waker.take()
                    {
                        wakers_to_wake.push(w);
                    }
                    drop(guard);

                    st.send_window -= to_send.len() as i64;
                    self.conn_send_window -= to_send.len() as i64;
                    st.write_waiting_since = Some(now);
                    let notify = Some(OutboundSendNotify {
                        send_inner: Arc::clone(&send_inner),
                        flushed_seq: target_seq,
                        is_terminal: is_final,
                    });
                    self.outbound
                        .push_stream_data(sid, to_send, is_final, notify);
                    scheduled_any = true;
                    if is_final {
                        st.local_half_closed = true;
                        if st.remote_half_closed {
                            streams_completed.push(sid);
                        }
                        continue;
                    }
                } else {
                    st.write_waiting_since.get_or_insert(now);
                }
            }

            self.rr_order.push_back(sid);
        }

        for (sid, code) in streams_to_reset {
            self.reset_and_remove_stream(sid, code, active_handlers)?;
            scheduled_any = true;
        }

        for sid in streams_no_error_stop {
            if let Some(st) = self.streams.remove(&sid) {
                st.recv_inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .discard_all_buffered();
            }
            self.send_rst_stream(sid, H2ErrorCode::NoError)?;
            scheduled_any = true;
        }

        for sid in streams_completed {
            // Do not discard buffered request body bytes here; the handler may still be draining
            // `H2BodyStream`, which credits `conn_consumed_atomic` on pop or drop.
            self.streams.remove(&sid);
        }

        for w in wakers_to_wake {
            w.wake();
        }

        Ok(scheduled_any)
    }

    fn flush_outbound_nonblocking(&mut self) -> io::Result<bool> {
        let mut wakers = Vec::new();
        let res =
            self.outbound
                .flush_to_transport(&mut self.transport, &mut self.dos_guard, &mut wakers);
        for w in wakers {
            w.wake();
        }
        res
    }

    async fn flush_outbound_async(&mut self, timeout: Duration) -> io::Result<()> {
        let deadline = Instant::now() + timeout;
        let mut io_guard: Option<ReactorIoGuard> = None;
        let mut timer = TimerRegistration::new();

        std::future::poll_fn(|cx| {
            io_guard = None;
            match self.flush_outbound_nonblocking() {
                Ok(_) => {
                    if self.outbound.is_empty() && !self.transport.wants_write() {
                        timer.cancel();
                        return Poll::Ready(Ok(()));
                    }
                    let now = Instant::now();
                    if now >= deadline {
                        timer.cancel();
                        return Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "HTTP/2 outbound flush timed out",
                        )));
                    }
                    let mut wake_at = deadline;
                    if let Some(Ok(guard)) = self
                        .transport
                        .register_reactor(ReactorInterest::WRITABLE, cx)
                    {
                        io_guard = Some(guard);
                    } else {
                        wake_at = wake_at.min(now + Duration::from_millis(5));
                    }
                    timer.arm(cx, wake_at);
                    Poll::Pending
                }
                Err(e) => {
                    timer.cancel();
                    Poll::Ready(Err(e))
                }
            }
        })
        .await
    }
}

// -----------------------------------------------------------------------------
// Multiplexed Outbound HTTP/2 Client (`H2ClientConn`)
// -----------------------------------------------------------------------------

enum ClientResponseOutcome {
    Pending,
    Ready(H2ResponseHead, Arc<Mutex<RecvStreamInner>>),
    Error(H2Error),
}

struct ClientResponseCompletion {
    outcome: ClientResponseOutcome,
    waker: Option<Waker>,
    abandoned: bool,
}

impl ClientResponseCompletion {
    fn new() -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self {
            outcome: ClientResponseOutcome::Pending,
            waker: None,
            abandoned: false,
        }))
    }

    /// Publishes the response head and receive body channel. Returns `false` if the response
    /// future was already dropped/abandoned before handoff.
    fn set_ready(
        &mut self,
        head: H2ResponseHead,
        recv_inner: Arc<Mutex<RecvStreamInner>>,
        wakers: &mut Vec<Waker>,
    ) -> bool {
        if self.abandoned {
            return false;
        }
        if matches!(self.outcome, ClientResponseOutcome::Pending) {
            self.outcome = ClientResponseOutcome::Ready(head, recv_inner);
            if let Some(w) = self.waker.take() {
                wakers.push(w);
            }
        }
        true
    }

    fn set_error(&mut self, err: H2Error, wakers: &mut Vec<Waker>) {
        if matches!(self.outcome, ClientResponseOutcome::Pending) {
            self.outcome = ClientResponseOutcome::Error(err);
            if let Some(w) = self.waker.take() {
                wakers.push(w);
            }
        }
    }
}

struct ClientStreamState {
    is_head_request: bool,
    forbid_response_body: bool,
    response_status: Option<u16>,
    completion: Arc<Mutex<ClientResponseCompletion>>,
    recv_inner: Arc<Mutex<RecvStreamInner>>,
    send_inner: Arc<Mutex<SendStreamInner>>,
    send_window: i64,
    recv_window: i64,
    consumed_pending: usize,
    local_half_closed: bool,
    remote_half_closed: bool,
    expected_content_length: Option<u64>,
    received_body_bytes: u64,
}

struct PendingPing {
    id: u64,
    payload: [u8; 8],
    acked: bool,
    waker: Option<Waker>,
}

struct ClientCore {
    transport: H2Transport,
    config: H2Config,
    read_buf: ByteBuffer,
    outbound: OutboundQueue,
    hpack_decoder: HpackDecoder,
    hpack_encoder: HpackEncoder,
    assembler: HeaderBlockAssembler,
    rejected_header_stream: Option<(u32, H2ErrorCode, String)>,
    dos_guard: DoSGuard,
    received_server_settings: bool,
    initial_settings_acked: bool,
    local_recv_initial_window: u32,
    peer_max_concurrent_streams: u32,
    peer_max_frame_size: u32,
    peer_initial_window_size: u32,
    conn_send_window: i64,
    conn_recv_window: i64,
    conn_consumed_pending: usize,
    conn_consumed_atomic: Arc<AtomicUsize>,
    next_stream_id: u32,
    reserved_streams: usize,
    streams: HashMap<u32, ClientStreamState>,
    rr_order: VecDeque<u32>,
    next_ping_id: u64,
    pending_pings: VecDeque<PendingPing>,
    goaway_received: Option<(u32, H2ErrorCode)>,
    local_goaway_sent: bool,
    fatal_error: Option<H2Error>,
    closed: bool,
    last_activity: Instant,
    last_read_want_read: bool,
    last_read_want_write: bool,
    drive_wakers: Vec<Waker>,
}

impl ClientCore {
    fn new(transport: H2Transport, config: H2Config) -> Self {
        let config = config.normalized();
        let max_header_block_bytes = (config.max_header_list_size as usize)
            .saturating_mul(2)
            .max(32_768);
        let mut core = Self {
            transport,
            read_buf: ByteBuffer::default(),
            outbound: OutboundQueue::default(),
            hpack_decoder: HpackDecoder::new(
                DEFAULT_HEADER_TABLE_SIZE,
                config.max_header_list_size as usize,
            ),
            hpack_encoder: HpackEncoder::new(DEFAULT_HEADER_TABLE_SIZE),
            assembler: HeaderBlockAssembler::new(
                config.max_continuation_frames,
                max_header_block_bytes,
            ),
            rejected_header_stream: None,
            dos_guard: DoSGuard::from_config(&config),
            received_server_settings: false,
            initial_settings_acked: false,
            local_recv_initial_window: DEFAULT_INITIAL_WINDOW_SIZE,
            peer_max_concurrent_streams: 100,
            peer_max_frame_size: MIN_MAX_FRAME_SIZE,
            peer_initial_window_size: DEFAULT_INITIAL_WINDOW_SIZE,
            conn_send_window: i64::from(DEFAULT_INITIAL_WINDOW_SIZE),
            conn_recv_window: i64::from(DEFAULT_INITIAL_WINDOW_SIZE),
            conn_consumed_pending: 0,
            conn_consumed_atomic: Arc::new(AtomicUsize::new(0)),
            next_stream_id: 1,
            reserved_streams: 0,
            streams: HashMap::new(),
            rr_order: VecDeque::new(),
            next_ping_id: 1,
            pending_pings: VecDeque::new(),
            goaway_received: None,
            local_goaway_sent: false,
            fatal_error: None,
            closed: false,
            last_activity: Instant::now(),
            last_read_want_read: true,
            last_read_want_write: false,
            drive_wakers: Vec::new(),
            config,
        };
        core.queue_initial_client_preface();
        core
    }

    fn max_read_buffer_bytes(&self) -> usize {
        (FRAME_HEADER_LEN + self.config.max_frame_size as usize).max(131_072)
    }

    fn is_idle_stream(&self, stream_id: u32) -> bool {
        stream_id == 0 || stream_id.is_multiple_of(2) || stream_id >= self.next_stream_id
    }

    fn is_idle(&self) -> bool {
        self.streams.is_empty() && self.reserved_streams == 0
    }

    fn is_draining(&self) -> bool {
        self.goaway_received.is_some() || self.local_goaway_sent
    }

    fn is_retired(&self) -> bool {
        self.closed || self.fatal_error.is_some() || (self.is_draining() && self.is_idle())
    }

    fn queue_initial_client_preface(&mut self) {
        self.outbound.push_raw(HTTP2_PREFACE.to_vec());
        let settings = Frame::Settings(SettingsFrame {
            ack: false,
            entries: vec![
                Setting::HeaderTableSize(self.config.header_table_size),
                Setting::EnablePush(false),
                Setting::MaxConcurrentStreams(self.config.max_concurrent_streams),
                Setting::InitialWindowSize(self.config.initial_window_size),
                Setting::MaxFrameSize(self.config.max_frame_size),
                Setting::MaxHeaderListSize(self.config.max_header_list_size),
            ],
        });
        self.outbound.push_frame(&settings, false);

        if self.config.connection_window_size > DEFAULT_INITIAL_WINDOW_SIZE {
            let inc = self.config.connection_window_size - DEFAULT_INITIAL_WINDOW_SIZE;
            self.outbound.push_frame(
                &Frame::WindowUpdate(WindowUpdateFrame {
                    stream_id: 0,
                    increment: inc,
                }),
                false,
            );
            self.conn_recv_window += i64::from(inc);
        }
    }

    fn can_open_stream(&self) -> bool {
        !self.closed
            && self.fatal_error.is_none()
            && self.goaway_received.is_none()
            && !self.local_goaway_sent
            && self.next_stream_id <= MAX_STREAM_ID
            && self.streams.len().saturating_add(self.reserved_streams)
                < self.peer_max_concurrent_streams as usize
    }

    fn needed_interest(&self) -> ReactorInterest {
        let want_read = !self.closed && self.last_read_want_read;
        let want_write =
            !self.outbound.is_empty() || self.transport.wants_write() || self.last_read_want_write;
        interest_for(want_read, want_write)
    }

    /// Runs non-blocking I/O, frame parsing, flow control, and outbound scheduling, returning all
    /// wakers that MUST be woken AFTER releasing the `ClientCore` mutex.
    fn drive_nonblocking_once(&mut self) -> Vec<Waker> {
        let mut wakers = Vec::new();
        if self.closed {
            return wakers;
        }

        for _ in 0..MAX_POLL_ITERATIONS {
            let mut made_progress = false;

            // 1. Schedule outbound DATA, trailers, and receive WINDOW_UPDATEs.
            match self.schedule_outbound_frames(&mut wakers) {
                Ok(scheduled) => {
                    if scheduled {
                        made_progress = true;
                    }
                }
                Err(err) => {
                    self.fail_connection(err, &mut wakers);
                    break;
                }
            }

            // 2. Flush outbound wire bytes.
            match self.flush_outbound_nonblocking(&mut wakers) {
                Ok(flushed) => {
                    if flushed {
                        self.last_activity = Instant::now();
                        made_progress = true;
                    }
                }
                Err(e) => {
                    self.fail_connection(H2Error::io(e), &mut wakers);
                    break;
                }
            }

            // 3. Read available inbound bytes (respecting configured SETTINGS_MAX_FRAME_SIZE).
            let read_limit = self.max_read_buffer_bytes();
            if self.read_buf.len() < read_limit {
                let max_extra = (read_limit - self.read_buf.len()).min(65_536);
                match self
                    .transport
                    .try_read_nonblocking(self.read_buf.push_buf_mut(), max_extra)
                {
                    Ok(TransportReadStep::Bytes(n)) => {
                        self.last_read_want_read = true;
                        self.last_read_want_write = false;
                        if n > 0 {
                            self.last_activity = Instant::now();
                            made_progress = true;
                        }
                    }
                    Ok(TransportReadStep::Eof) => {
                        self.last_read_want_read = false;
                        self.last_read_want_write = false;
                        self.handle_peer_eof(&mut wakers);
                        break;
                    }
                    Ok(TransportReadStep::WouldBlock {
                        want_read,
                        want_write,
                    }) => {
                        self.last_read_want_read = want_read;
                        self.last_read_want_write = want_write;
                    }
                    Err(e) => {
                        self.fail_connection(H2Error::io(e), &mut wakers);
                        break;
                    }
                }
            }

            // 4. Parse & dispatch inbound frames.
            match self.process_inbound_frames(&mut wakers) {
                Ok(processed) => {
                    if processed {
                        self.last_activity = Instant::now();
                        made_progress = true;
                    }
                }
                Err(err) => {
                    if err.is_connection_error() {
                        let clipped = &err.message.as_bytes()[..err.message.len().min(256)];
                        self.outbound.push_frame(
                            &Frame::GoAway(GoAwayFrame {
                                last_stream_id: 0,
                                error_code: err.code,
                                debug_data: clipped.to_vec(),
                            }),
                            false,
                        );
                        let _ = self.flush_outbound_nonblocking(&mut wakers);
                    }
                    self.fail_connection(err, &mut wakers);
                    break;
                }
            }

            if !made_progress {
                break;
            }
        }

        // Flush any ACK/WINDOW_UPDATE frames produced during frame processing.
        if !self.closed {
            let _ = self.flush_outbound_nonblocking(&mut wakers);
        }

        if !wakers.is_empty() {
            wakers.append(&mut self.drive_wakers);
        }
        wakers
    }

    fn flush_outbound_nonblocking(&mut self, wakers: &mut Vec<Waker>) -> io::Result<bool> {
        self.outbound
            .flush_to_transport(&mut self.transport, &mut self.dos_guard, wakers)
    }

    fn handle_peer_eof(&mut self, wakers: &mut Vec<Waker>) {
        self.closed = true;
        let err = self.fatal_error.clone().unwrap_or_else(|| {
            if let Some((_, code)) = self.goaway_received {
                H2Error::connection(
                    code,
                    format!("connection closed after server GOAWAY ({code})"),
                )
            } else {
                H2Error::io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "HTTP/2 server closed connection unexpectedly",
                ))
            }
        });
        for (sid, st) in self.streams.drain() {
            {
                let mut comp = st.completion.lock().unwrap_or_else(|e| e.into_inner());
                comp.set_error(err.clone(), wakers);
            }
            if !st.remote_half_closed
                && let Some(w) = st
                    .recv_inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .set_error(H2Error::stream(sid, err.code, err.message.clone()))
            {
                wakers.push(w);
            }
            st.send_inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .cancel_into(err.clone(), wakers);
        }
        self.outbound.cancel_all_pending_notifies(&err, wakers);
        for ping in &mut self.pending_pings {
            if let Some(w) = ping.waker.take() {
                wakers.push(w);
            }
        }
        wakers.append(&mut self.drive_wakers);
    }

    fn fail_connection(&mut self, err: H2Error, wakers: &mut Vec<Waker>) {
        if self.fatal_error.is_none() {
            self.fatal_error = Some(err);
        }
        self.handle_peer_eof(wakers);
    }

    fn process_inbound_frames(&mut self, wakers: &mut Vec<Waker>) -> Result<bool, H2Error> {
        let mut processed_any = false;
        loop {
            let parsed = match parse_frame_with_consumed(
                self.read_buf.available(),
                self.config.max_frame_size,
            ) {
                Ok(Some((frame, consumed))) => {
                    self.read_buf.consume(consumed);
                    frame
                }
                Ok(None) => break,
                Err(parse_err) => {
                    if parse_err.consumed > 0 {
                        self.read_buf.consume(parse_err.consumed);
                    }
                    if !self.received_server_settings {
                        return Err(H2Error::connection(
                            H2ErrorCode::ProtocolError,
                            "first server frame must be a valid non-ACK SETTINGS frame",
                        ));
                    }
                    if self.assembler.is_expecting_continuation() {
                        return Err(H2Error::connection(
                            H2ErrorCode::ProtocolError,
                            "malformed frame received while awaiting CONTINUATION",
                        ));
                    }
                    if let Some((sid, fragment, end_headers)) = parse_err.rejected_headers {
                        let synthetic = Frame::Headers(HeadersFrame {
                            stream_id: sid,
                            header_block_fragment: fragment,
                            end_stream: false,
                            end_headers,
                            priority: None,
                        });
                        match self.assembler.feed(synthetic)? {
                            AssembledFrame::NeedMoreContinuation => {
                                self.rejected_header_stream =
                                    Some((sid, parse_err.error.code, parse_err.error.message));
                            }
                            AssembledFrame::CompleteHeaders {
                                stream_id,
                                header_block,
                                ..
                            } => {
                                let _ = self.hpack_decoder.decode_block(&header_block)?;
                                if self.is_idle_stream(stream_id) {
                                    return Err(H2Error::connection(
                                        H2ErrorCode::ProtocolError,
                                        format!("HEADERS received on idle stream {stream_id}"),
                                    ));
                                }
                                self.reset_client_stream(
                                    stream_id,
                                    parse_err.error.code,
                                    parse_err.error.message,
                                    wakers,
                                );
                            }
                            AssembledFrame::Other(_) => unreachable!(),
                        }
                        processed_any = true;
                        continue;
                    }
                    if let Some(sid) = parse_err.error.stream_id() {
                        self.reset_client_stream(
                            sid,
                            parse_err.error.code,
                            parse_err.error.message,
                            wakers,
                        );
                        processed_any = true;
                        continue;
                    }
                    return Err(parse_err.error);
                }
            };

            processed_any = true;

            if !self.received_server_settings {
                match &parsed {
                    Frame::Settings(s) if !s.ack => {
                        self.received_server_settings = true;
                    }
                    Frame::GoAway(_) => {
                        // Server rejected connection immediately with GOAWAY.
                        self.received_server_settings = true;
                    }
                    _ => {
                        return Err(H2Error::connection(
                            H2ErrorCode::ProtocolError,
                            "first server frame must be a non-ACK SETTINGS frame",
                        ));
                    }
                }
            }

            let assembled = self.assembler.feed(parsed)?;
            match assembled {
                AssembledFrame::NeedMoreContinuation => {}
                AssembledFrame::CompleteHeaders {
                    stream_id,
                    header_block,
                    end_stream,
                } => {
                    if let Some((rej_sid, rej_code, rej_msg)) = self.rejected_header_stream.take() {
                        if rej_sid != stream_id {
                            return Err(H2Error::connection(
                                H2ErrorCode::ProtocolError,
                                "mismatched CONTINUATION stream id for rejected HEADERS",
                            ));
                        }
                        let _ = self.hpack_decoder.decode_block(&header_block)?;
                        if self.is_idle_stream(stream_id) {
                            return Err(H2Error::connection(
                                H2ErrorCode::ProtocolError,
                                format!("HEADERS received on idle stream {stream_id}"),
                            ));
                        }
                        self.reset_client_stream(stream_id, rej_code, rej_msg, wakers);
                        continue;
                    }
                    self.handle_response_headers(stream_id, &header_block, end_stream, wakers)?;
                }
                AssembledFrame::Other(frame) => {
                    self.handle_client_non_header_frame(frame, wakers)?;
                }
            }
        }
        Ok(processed_any)
    }

    fn handle_response_headers(
        &mut self,
        stream_id: u32,
        header_block: &[u8],
        end_stream: bool,
        wakers: &mut Vec<Waker>,
    ) -> Result<(), H2Error> {
        // Always decode HPACK first to keep the dynamic table synchronized (RFC 9113 §4.3).
        let raw_headers = self.hpack_decoder.decode_block(header_block)?;
        self.dos_guard.record_progress();

        if self.is_idle_stream(stream_id) {
            return Err(H2Error::connection(
                H2ErrorCode::ProtocolError,
                format!("HEADERS received on idle stream {stream_id}"),
            ));
        }

        let Some(st) = self.streams.get_mut(&stream_id) else {
            return Ok(());
        };
        if st.remote_half_closed {
            self.reset_client_stream(
                stream_id,
                H2ErrorCode::StreamClosed,
                "HEADERS received after response END_STREAM".into(),
                wakers,
            );
            return Ok(());
        }

        if st.response_status.is_none() {
            let (resp_head, expected_cl) =
                match validate_response_headers(stream_id, raw_headers, end_stream) {
                    Ok(v) => v,
                    Err(err) => {
                        self.reset_client_stream(stream_id, err.code, err.message, wakers);
                        return Ok(());
                    }
                };
            if (100..=199).contains(&resp_head.status) {
                // Informational 1xx response: must not have END_STREAM.
                if end_stream {
                    self.reset_client_stream(
                        stream_id,
                        H2ErrorCode::ProtocolError,
                        "1xx informational response must not set END_STREAM".into(),
                        wakers,
                    );
                }
                return Ok(());
            }

            let forbid_body =
                st.is_head_request || resp_head.status == 204 || resp_head.status == 304;
            if !forbid_body
                && end_stream
                && let Some(cl) = expected_cl
                && cl != 0
            {
                self.reset_client_stream(
                    stream_id,
                    H2ErrorCode::ProtocolError,
                    "response END_STREAM conflicts with non-zero content-length".into(),
                    wakers,
                );
                return Ok(());
            }

            st.response_status = Some(resp_head.status);
            st.forbid_response_body = forbid_body;
            st.expected_content_length = if forbid_body { None } else { expected_cl };
            if end_stream {
                st.remote_half_closed = true;
                if let Some(w) = st
                    .recv_inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .mark_eof()
                {
                    wakers.push(w);
                }
            }
            let accepted = {
                let mut comp = st.completion.lock().unwrap_or_else(|e| e.into_inner());
                comp.set_ready(resp_head, Arc::clone(&st.recv_inner), wakers)
            };
            if !accepted {
                if !end_stream || !st.local_half_closed {
                    self.reset_client_stream(
                        stream_id,
                        H2ErrorCode::Cancel,
                        "response future abandoned before handoff".into(),
                        wakers,
                    );
                } else {
                    self.streams.remove(&stream_id);
                }
                return Ok(());
            }
            if st.local_half_closed && st.remote_half_closed {
                self.streams.remove(&stream_id);
            }
        } else {
            // Trailing HEADERS: MUST have END_STREAM and NO pseudo-headers.
            if !end_stream {
                self.reset_client_stream(
                    stream_id,
                    H2ErrorCode::ProtocolError,
                    "response trailers must set END_STREAM".into(),
                    wakers,
                );
                return Ok(());
            }
            let trailers = match validate_trailers(stream_id, raw_headers) {
                Ok(t) => t,
                Err(err) => {
                    self.reset_client_stream(stream_id, err.code, err.message, wakers);
                    return Ok(());
                }
            };
            if let Some(expected) = st.expected_content_length
                && st.received_body_bytes != expected
            {
                self.reset_client_stream(
                    stream_id,
                    H2ErrorCode::ProtocolError,
                    "response body length does not match content-length".into(),
                    wakers,
                );
                return Ok(());
            }
            st.remote_half_closed = true;
            if let Some(w) = st
                .recv_inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push_trailers(trailers)
            {
                wakers.push(w);
            }
            if st.local_half_closed {
                self.streams.remove(&stream_id);
            }
        }
        Ok(())
    }

    fn handle_client_non_header_frame(
        &mut self,
        frame: Frame,
        wakers: &mut Vec<Waker>,
    ) -> Result<(), H2Error> {
        match frame {
            Frame::Data(data) => {
                let fc_len = data.flow_controlled_len as i64;
                if fc_len > self.conn_recv_window {
                    return Err(H2Error::connection(
                        H2ErrorCode::FlowControlError,
                        "server DATA exceeded connection receive window",
                    ));
                }
                self.conn_recv_window -= fc_len;

                if self.is_idle_stream(data.stream_id) {
                    return Err(H2Error::connection(
                        H2ErrorCode::ProtocolError,
                        format!("DATA received on idle stream {}", data.stream_id),
                    ));
                }

                let Some(st) = self.streams.get_mut(&data.stream_id) else {
                    self.conn_consumed_pending = self
                        .conn_consumed_pending
                        .saturating_add(data.flow_controlled_len);
                    return Ok(());
                };
                if st.remote_half_closed || st.response_status.is_none() {
                    self.conn_consumed_pending = self
                        .conn_consumed_pending
                        .saturating_add(data.flow_controlled_len);
                    self.reset_client_stream(
                        data.stream_id,
                        H2ErrorCode::ProtocolError,
                        "DATA received before response HEADERS or after END_STREAM".into(),
                        wakers,
                    );
                    return Ok(());
                }
                if fc_len > st.recv_window {
                    self.conn_consumed_pending = self
                        .conn_consumed_pending
                        .saturating_add(data.flow_controlled_len);
                    self.reset_client_stream(
                        data.stream_id,
                        H2ErrorCode::FlowControlError,
                        "server DATA exceeded stream receive window".into(),
                        wakers,
                    );
                    return Ok(());
                }
                st.recv_window -= fc_len;

                let pad_overhead = data.flow_controlled_len.saturating_sub(data.data.len());
                if pad_overhead > 0 {
                    self.conn_consumed_pending =
                        self.conn_consumed_pending.saturating_add(pad_overhead);
                    st.consumed_pending = st.consumed_pending.saturating_add(pad_overhead);
                }

                if st.forbid_response_body && !data.data.is_empty() {
                    self.conn_consumed_pending =
                        self.conn_consumed_pending.saturating_add(data.data.len());
                    self.reset_client_stream(
                        data.stream_id,
                        H2ErrorCode::ProtocolError,
                        "non-empty DATA received on bodyless response (HEAD/204/304)".into(),
                        wakers,
                    );
                    return Ok(());
                }

                if data.data.is_empty() && !data.end_stream {
                    self.dos_guard.record_empty_data()?;
                } else {
                    self.dos_guard.record_progress();
                }

                st.received_body_bytes = st
                    .received_body_bytes
                    .saturating_add(data.data.len() as u64);
                if let Some(expected) = st.expected_content_length
                    && (st.received_body_bytes > expected
                        || (data.end_stream && st.received_body_bytes != expected))
                {
                    self.conn_consumed_pending =
                        self.conn_consumed_pending.saturating_add(data.data.len());
                    self.reset_client_stream(
                        data.stream_id,
                        H2ErrorCode::ProtocolError,
                        "response body length mismatched content-length".into(),
                        wakers,
                    );
                    return Ok(());
                }

                if !data.data.is_empty()
                    && let Some(w) = st
                        .recv_inner
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push_data(data.data)
                {
                    wakers.push(w);
                }
                let remove_now = if data.end_stream {
                    st.remote_half_closed = true;
                    if let Some(w) = st
                        .recv_inner
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .mark_eof()
                    {
                        wakers.push(w);
                    }
                    st.local_half_closed
                } else {
                    false
                };
                if remove_now {
                    self.streams.remove(&data.stream_id);
                }
                Ok(())
            }
            Frame::Settings(s) => {
                self.dos_guard.record_control_frame()?;
                if s.ack {
                    if !self.initial_settings_acked {
                        self.initial_settings_acked = true;
                        self.hpack_decoder
                            .acknowledge_max_table_size(self.config.header_table_size as usize);
                        let delta = i64::from(self.config.initial_window_size)
                            - i64::from(self.local_recv_initial_window);
                        if delta != 0 {
                            for st in self.streams.values_mut() {
                                st.recv_window += delta;
                            }
                        }
                        self.local_recv_initial_window = self.config.initial_window_size;
                    }
                } else {
                    for &setting in &s.entries {
                        match setting {
                            Setting::HeaderTableSize(v) => {
                                let effective =
                                    (v as usize).min(self.config.header_table_size as usize);
                                self.hpack_encoder.set_max_table_size(effective);
                            }
                            Setting::EnablePush(true) => {
                                return Err(H2Error::connection(
                                    H2ErrorCode::ProtocolError,
                                    "server must not send SETTINGS_ENABLE_PUSH=1 (RFC 9113 §6.5.2)",
                                ));
                            }
                            Setting::EnablePush(false) => {}
                            Setting::MaxConcurrentStreams(v) => {
                                self.peer_max_concurrent_streams = v;
                            }
                            Setting::InitialWindowSize(new_initial) => {
                                let delta = i64::from(new_initial)
                                    - i64::from(self.peer_initial_window_size);
                                for st in self.streams.values_mut() {
                                    apply_initial_window_delta(&mut st.send_window, delta)?;
                                }
                                self.peer_initial_window_size = new_initial;
                            }
                            Setting::MaxFrameSize(v) => {
                                self.peer_max_frame_size = v;
                            }
                            Setting::MaxHeaderListSize(_) => {}
                        }
                    }
                    self.outbound.push_frame(
                        &Frame::Settings(SettingsFrame {
                            ack: true,
                            entries: Vec::new(),
                        }),
                        false,
                    );
                }
                Ok(())
            }
            Frame::Ping(p) => {
                self.dos_guard.record_control_frame()?;
                if p.ack {
                    for pending in &mut self.pending_pings {
                        if !pending.acked && pending.payload == p.payload {
                            pending.acked = true;
                            if let Some(w) = pending.waker.take() {
                                wakers.push(w);
                            }
                            break;
                        }
                    }
                } else {
                    self.outbound.push_frame(
                        &Frame::Ping(PingFrame {
                            ack: true,
                            payload: p.payload,
                        }),
                        false,
                    );
                }
                Ok(())
            }
            Frame::WindowUpdate(wu) => {
                self.dos_guard.record_control_frame()?;
                if wu.stream_id == 0 {
                    apply_window_update(&mut self.conn_send_window, wu.increment, 0)?;
                } else {
                    if self.is_idle_stream(wu.stream_id) {
                        return Err(H2Error::connection(
                            H2ErrorCode::ProtocolError,
                            format!("WINDOW_UPDATE received on idle stream {}", wu.stream_id),
                        ));
                    }
                    if let Some(st) = self.streams.get_mut(&wu.stream_id)
                        && let Err(err) =
                            apply_window_update(&mut st.send_window, wu.increment, wu.stream_id)
                    {
                        self.reset_client_stream(wu.stream_id, err.code, err.message, wakers);
                    }
                }
                // Wake any blocked producers so they can pump DATA into the newly available window.
                for st in self.streams.values() {
                    if let Some(w) = st
                        .send_inner
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .producer_waker
                        .take()
                    {
                        wakers.push(w);
                    }
                }
                Ok(())
            }
            Frame::RstStream(rst) => {
                self.dos_guard.record_rst_stream(Instant::now())?;
                if self.is_idle_stream(rst.stream_id) {
                    return Err(H2Error::connection(
                        H2ErrorCode::ProtocolError,
                        format!("RST_STREAM received on idle stream {}", rst.stream_id),
                    ));
                }
                self.outbound.drop_unsent_data_for_stream(rst.stream_id);
                if let Some(st) = self.streams.remove(&rst.stream_id) {
                    // RFC 9113 §8.1: a server may send RST_STREAM(NO_ERROR) after finishing its
                    // complete response (END_STREAM) to stop the remaining client upload. Preserve
                    // the response head and buffered body, cancelling only the upload sender.
                    if rst.error_code == H2ErrorCode::NoError
                        && st.remote_half_closed
                        && st.response_status.is_some()
                    {
                        let upload_stop = H2Error::stream(
                            rst.stream_id,
                            H2ErrorCode::NoError,
                            "server finished response early and stopped upload (NO_ERROR)",
                        );
                        st.send_inner
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .cancel_into(upload_stop, wakers);
                    } else {
                        let err = H2Error::stream(
                            rst.stream_id,
                            rst.error_code,
                            format!("stream reset by server ({})", rst.error_code),
                        );
                        {
                            let mut comp = st.completion.lock().unwrap_or_else(|e| e.into_inner());
                            comp.set_error(err.clone(), wakers);
                        }
                        let rw = {
                            let mut g = st.recv_inner.lock().unwrap_or_else(|e| e.into_inner());
                            g.discard_all_buffered();
                            g.set_error(err.clone())
                        };
                        if let Some(w) = rw {
                            wakers.push(w);
                        }
                        st.send_inner
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .cancel_into(err, wakers);
                    }
                }
                Ok(())
            }
            Frame::GoAway(ga) => {
                self.goaway_received = Some((ga.last_stream_id, ga.error_code));
                let refused_ids: Vec<u32> = self
                    .streams
                    .keys()
                    .copied()
                    .filter(|&sid| sid > ga.last_stream_id)
                    .collect();
                for sid in refused_ids {
                    self.outbound.drop_unsent_data_for_stream(sid);
                    if let Some(st) = self.streams.remove(&sid) {
                        let err = H2Error::stream(
                            sid,
                            H2ErrorCode::RefusedStream,
                            format!(
                                "stream {sid} refused by peer GOAWAY (last_stream_id={}, code={})",
                                ga.last_stream_id, ga.error_code
                            ),
                        );
                        {
                            let mut comp = st.completion.lock().unwrap_or_else(|e| e.into_inner());
                            comp.set_error(err.clone(), wakers);
                        }
                        let rw = {
                            let mut g = st.recv_inner.lock().unwrap_or_else(|e| e.into_inner());
                            g.discard_all_buffered();
                            g.set_error(err.clone())
                        };
                        if let Some(w) = rw {
                            wakers.push(w);
                        }
                        st.send_inner
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .cancel_into(err, wakers);
                    }
                }
                wakers.append(&mut self.drive_wakers);
                Ok(())
            }
            Frame::PushPromise(_) => Err(H2Error::connection(
                H2ErrorCode::ProtocolError,
                "received PUSH_PROMISE despite SETTINGS_ENABLE_PUSH=0",
            )),
            Frame::Priority(_) | Frame::Unknown { .. } => {
                self.dos_guard.record_control_frame()?;
                Ok(())
            }
            Frame::Headers(_) | Frame::Continuation(_) => unreachable!(),
        }
    }

    fn reset_client_stream(
        &mut self,
        stream_id: u32,
        code: H2ErrorCode,
        message: String,
        wakers: &mut Vec<Waker>,
    ) {
        self.outbound.drop_unsent_data_for_stream(stream_id);
        self.outbound.push_frame(
            &Frame::RstStream(RstStreamFrame {
                stream_id,
                error_code: code,
            }),
            false,
        );
        if let Some(st) = self.streams.remove(&stream_id) {
            let err = H2Error::stream(stream_id, code, message);
            {
                let mut comp = st.completion.lock().unwrap_or_else(|e| e.into_inner());
                comp.set_error(err.clone(), wakers);
            }
            let preserve_completed = code == H2ErrorCode::NoError
                && st.remote_half_closed
                && st.response_status.is_some();
            if !preserve_completed {
                let rw = {
                    let mut g = st.recv_inner.lock().unwrap_or_else(|e| e.into_inner());
                    g.discard_all_buffered();
                    g.set_error(err.clone())
                };
                if let Some(w) = rw {
                    wakers.push(w);
                }
            }
            st.send_inner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .cancel_into(err, wakers);
        }
    }

    fn schedule_outbound_frames(&mut self, wakers: &mut Vec<Waker>) -> Result<bool, H2Error> {
        let mut scheduled_any = false;
        let stream_wu_threshold = (self.local_recv_initial_window as usize / 2).max(1);
        let stream_ids: Vec<u32> = self.streams.keys().copied().collect();
        let mut to_remove = Vec::new();
        let mut to_abort = Vec::new();

        // Pass 1: receive WINDOW_UPDATEs + zero-credit outbound transitions (aborts, EOF trailers,
        // empty DATA(END_STREAM)) without disturbing the DATA round-robin cursor.
        for sid in stream_ids {
            let Some(st) = self.streams.get_mut(&sid) else {
                continue;
            };
            let (consumed, recv_dropped) = {
                let mut g = st.recv_inner.lock().unwrap_or_else(|e| e.into_inner());
                (g.take_unreported_consumed(), g.dropped)
            };
            if consumed > 0 && !st.remote_half_closed {
                st.consumed_pending = st.consumed_pending.saturating_add(consumed);
            }
            if !st.remote_half_closed && st.consumed_pending >= stream_wu_threshold {
                let inc = st.consumed_pending.min(MAX_WINDOW_SIZE as usize) as u32;
                st.consumed_pending -= inc as usize;
                st.recv_window += i64::from(inc);
                self.outbound.push_frame(
                    &Frame::WindowUpdate(WindowUpdateFrame {
                        stream_id: sid,
                        increment: inc,
                    }),
                    false,
                );
                scheduled_any = true;
            }

            if !st.local_half_closed {
                let send_inner = Arc::clone(&st.send_inner);
                let mut guard = send_inner.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(code) = guard.abort_code.take() {
                    drop(guard);
                    to_abort.push((sid, code));
                    continue;
                }
                if guard.chunks.is_empty() && guard.eof {
                    let trailers = guard.trailers.take();
                    let final_seq = guard.scheduled_seq;
                    if let Some(w) = guard.producer_waker.take() {
                        wakers.push(w);
                    }
                    drop(guard);

                    let notify = Some(OutboundSendNotify {
                        send_inner: Arc::clone(&send_inner),
                        flushed_seq: final_seq,
                        is_terminal: true,
                    });
                    if let Some(t) = trailers
                        && !t.is_empty()
                    {
                        let block = self.hpack_encoder.encode_trailers(&t)?;
                        self.outbound.push_headers(
                            sid,
                            &block,
                            true,
                            self.peer_max_frame_size,
                            notify,
                        );
                    } else {
                        self.outbound
                            .push_stream_data(sid, Vec::new(), true, notify);
                    }
                    st.local_half_closed = true;
                    scheduled_any = true;
                }
            }

            if st.local_half_closed && st.remote_half_closed {
                to_remove.push(sid);
            } else if recv_dropped && !st.remote_half_closed && st.response_status.is_some() {
                to_abort.push((sid, H2ErrorCode::Cancel));
            }
        }

        let conn_atomic_delta = self.conn_consumed_atomic.swap(0, Ordering::AcqRel);
        if conn_atomic_delta > 0 {
            self.conn_consumed_pending =
                self.conn_consumed_pending.saturating_add(conn_atomic_delta);
        }
        let conn_wu_threshold = (self.config.connection_window_size as usize / 2).max(1);
        if self.conn_consumed_pending >= conn_wu_threshold
            || (self.conn_recv_window < i64::from(self.local_recv_initial_window)
                && self.conn_consumed_pending > 0)
        {
            let inc = self.conn_consumed_pending.min(MAX_WINDOW_SIZE as usize) as u32;
            self.conn_consumed_pending -= inc as usize;
            self.conn_recv_window += i64::from(inc);
            self.outbound.push_frame(
                &Frame::WindowUpdate(WindowUpdateFrame {
                    stream_id: 0,
                    increment: inc,
                }),
                false,
            );
            scheduled_any = true;
        }

        // Pass 2: Fair round-robin request DATA scheduling.
        // Exit immediately when `conn_send_window == 0` so the cursor rests right after the last
        // stream that consumed connection credit (preventing starvation under small grants).
        let mut rounds = self.rr_order.len();
        while rounds > 0
            && self.conn_send_window > 0
            && self.outbound.len() < OUTBOUND_DATA_HIGH_WATER
        {
            rounds -= 1;
            let Some(sid) = self.rr_order.pop_front() else {
                break;
            };
            let Some(st) = self.streams.get_mut(&sid) else {
                continue;
            };
            if st.local_half_closed {
                if st.remote_half_closed {
                    to_remove.push(sid);
                }
                continue;
            }

            let send_inner = Arc::clone(&st.send_inner);
            let mut guard = send_inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(code) = guard.abort_code.take() {
                drop(guard);
                to_abort.push((sid, code));
                continue;
            }

            if !guard.chunks.is_empty() {
                let avail_win = st.send_window.min(self.conn_send_window);
                if avail_win > 0 {
                    let max_send = (self.peer_max_frame_size as usize).min(avail_win as usize);
                    let mut front = guard.chunks.pop_front().expect("chunk exists");
                    let to_send = if front.len() <= max_send {
                        front
                    } else {
                        let tail = front.split_off(max_send);
                        guard.chunks.push_front(tail);
                        front
                    };
                    guard.buffered_bytes = guard.buffered_bytes.saturating_sub(to_send.len());
                    guard.scheduled_seq = guard.scheduled_seq.saturating_add(to_send.len() as u64);
                    let target_seq = guard.scheduled_seq;
                    let is_final = guard.chunks.is_empty() && guard.eof && guard.trailers.is_none();
                    if guard.buffered_bytes < guard.high_water_bytes
                        && let Some(w) = guard.producer_waker.take()
                    {
                        wakers.push(w);
                    }
                    drop(guard);

                    st.send_window -= to_send.len() as i64;
                    self.conn_send_window -= to_send.len() as i64;
                    let notify = Some(OutboundSendNotify {
                        send_inner: Arc::clone(&send_inner),
                        flushed_seq: target_seq,
                        is_terminal: is_final,
                    });
                    self.outbound
                        .push_stream_data(sid, to_send, is_final, notify);
                    scheduled_any = true;
                    if is_final {
                        st.local_half_closed = true;
                        if st.remote_half_closed {
                            to_remove.push(sid);
                        }
                        continue;
                    }
                }
            }

            self.rr_order.push_back(sid);
        }

        for (sid, code) in to_abort {
            self.reset_client_stream(sid, code, format!("stream aborted ({code})"), wakers);
            scheduled_any = true;
        }
        for sid in to_remove {
            self.streams.remove(&sid);
        }

        Ok(scheduled_any)
    }
}

fn drive_client_and_register(
    core: &Arc<Mutex<ClientCore>>,
    cx: &Context<'_>,
    io_guard: &mut Option<ReactorIoGuard>,
    timer: &mut TimerRegistration,
    deadline: Instant,
) -> Result<(), H2Error> {
    let (wakers, reg_res, is_closed, fatal_err) = {
        let mut guard = core.lock().unwrap_or_else(|e| e.into_inner());
        let wakers = guard.drive_nonblocking_once();
        let is_closed = guard.closed;
        let fatal_err = guard.fatal_error.clone();
        let reg_res = if !is_closed {
            let interest = guard.needed_interest();
            guard.transport.register_reactor(interest, cx)
        } else {
            None
        };
        (wakers, reg_res, is_closed, fatal_err)
    };

    for w in wakers {
        w.wake();
    }

    if is_closed {
        if let Some(err) = fatal_err {
            return Err(err);
        }
        return Ok(());
    }

    let now = Instant::now();
    if now >= deadline {
        return Err(H2Error::io(io::Error::new(
            io::ErrorKind::TimedOut,
            "HTTP/2 client operation timed out",
        )));
    }

    let mut wake_at = deadline;
    if let Some(Ok(guard)) = reg_res {
        *io_guard = Some(guard);
    } else {
        wake_at = wake_at.min(now + Duration::from_millis(5));
    }
    timer.arm(cx, wake_at);
    Ok(())
}

/// Future resolving to the response headers and streaming [`H2BodyStream`] for an outbound HTTP/2
/// request started via [`H2ClientConn::start_request`].
pub struct H2ResponseFuture {
    stream_id: u32,
    core: Arc<Mutex<ClientCore>>,
    completion: Arc<Mutex<ClientResponseCompletion>>,
    handed_off: bool,
    io_guard: Option<ReactorIoGuard>,
    timer: TimerRegistration,
    deadline: Instant,
    io_timeout: Duration,
}

impl H2ResponseFuture {
    /// Returns the HTTP/2 stream identifier for this in-flight request.
    pub fn stream_id(&self) -> u32 {
        self.stream_id
    }

    /// Resets the response-header deadline to `Instant::now() + timeout` (for example, to start
    /// the first-byte timeout independently after a request upload finishes).
    pub fn set_timeout(&mut self, timeout: Duration) {
        self.deadline = Instant::now() + timeout;
    }

    fn try_take_response(
        &mut self,
        cx: &Context<'_>,
    ) -> Option<Result<(H2ResponseHead, H2BodyStream), H2Error>> {
        let mut comp = self.completion.lock().unwrap_or_else(|e| e.into_inner());
        match std::mem::replace(&mut comp.outcome, ClientResponseOutcome::Pending) {
            ClientResponseOutcome::Ready(head, recv_inner) => {
                self.handed_off = true;
                comp.waker = None;
                Some(Ok((
                    head,
                    H2BodyStream {
                        stream_id: self.stream_id,
                        inner: recv_inner,
                        driver: DriverHook::Client(Arc::clone(&self.core)),
                        io_guard: None,
                        timer: TimerRegistration::new(),
                        io_timeout: self.io_timeout,
                        read_deadline: None,
                        pending_upload: None,
                    },
                )))
            }
            ClientResponseOutcome::Error(err) => {
                self.handed_off = true;
                comp.waker = None;
                Some(Err(err))
            }
            ClientResponseOutcome::Pending => {
                update_waker(&mut comp.waker, cx.waker());
                None
            }
        }
    }
}

impl Future for H2ResponseFuture {
    type Output = Result<(H2ResponseHead, H2BodyStream), H2Error>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        this.io_guard = None;

        if let Some(res) = this.try_take_response(cx) {
            this.timer.cancel();
            return Poll::Ready(res);
        }

        let core_cloned = Arc::clone(&this.core);
        if let Err(err) = drive_client_and_register(
            &core_cloned,
            cx,
            &mut this.io_guard,
            &mut this.timer,
            this.deadline,
        ) {
            this.timer.cancel();
            return Poll::Ready(Err(err));
        }

        if let Some(res) = this.try_take_response(cx) {
            this.io_guard = None;
            this.timer.cancel();
            return Poll::Ready(res);
        }

        Poll::Pending
    }
}

impl Drop for H2ResponseFuture {
    fn drop(&mut self) {
        self.io_guard = None;
        self.timer.cancel();
        if self.handed_off {
            return;
        }
        let abandoned_outcome = {
            let mut comp = self.completion.lock().unwrap_or_else(|e| e.into_inner());
            comp.abandoned = true;
            comp.waker = None;
            std::mem::replace(&mut comp.outcome, ClientResponseOutcome::Pending)
        };
        if let ClientResponseOutcome::Ready(_, recv_inner) = abandoned_outcome {
            let mut g = recv_inner.lock().unwrap_or_else(|e| e.into_inner());
            g.dropped = true;
            g.waker = None;
            g.discard_all_buffered();
        }
        let wakers = {
            let mut guard = self.core.lock().unwrap_or_else(|e| e.into_inner());
            let mut wakers = Vec::new();
            if let Some(st) = guard.streams.get(&self.stream_id) {
                let still_open = !st.remote_half_closed || !st.local_half_closed;
                if still_open && !guard.closed {
                    guard.reset_client_stream(
                        self.stream_id,
                        H2ErrorCode::Cancel,
                        "response future dropped before handoff".into(),
                        &mut wakers,
                    );
                } else {
                    guard.streams.remove(&self.stream_id);
                }
            }
            if !guard.closed {
                wakers.extend(guard.drive_nonblocking_once());
            }
            wakers
        };
        for w in wakers {
            w.wake();
        }
    }
}

/// RAII capacity reservation for opening one outbound stream on an [`H2ClientConn`], eliminating
/// TOCTOU races between pool selection and [`H2ClientConn::start_request`].
pub(crate) struct H2StreamPermit {
    core: Arc<Mutex<ClientCore>>,
    consumed: bool,
}

impl Drop for H2StreamPermit {
    fn drop(&mut self) {
        if !self.consumed {
            let mut guard = self.core.lock().unwrap_or_else(|e| e.into_inner());
            guard.reserved_streams = guard.reserved_streams.saturating_sub(1);
        }
    }
}

/// Clonable multiplexed HTTP/2 client connection handle (`h2` or `h2c`).
///
/// Multiple concurrent tasks can invoke [`Self::start_request`] or [`Self::send_request`] on
/// clones of the same [`H2ClientConn`] over a single TCP/TLS connection with cooperative
/// reactor-driven multiplexing and zero background threads.
#[derive(Clone)]
pub struct H2ClientConn {
    core: Arc<Mutex<ClientCore>>,
}

impl std::fmt::Debug for H2ClientConn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let g = self.core.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("H2ClientConn")
            .field("active_streams", &g.streams.len())
            .field("next_stream_id", &g.next_stream_id)
            .field("goaway_received", &g.goaway_received)
            .field("local_goaway_sent", &g.local_goaway_sent)
            .field("closed", &g.closed)
            .finish()
    }
}

impl H2ClientConn {
    /// Creates an [`H2ClientConn`] from an already-connected [`H2Transport`] (cleartext `h2c` or
    /// post-handshake TLS `h2`).
    pub fn from_transport(transport: H2Transport, config: H2Config) -> Self {
        Self {
            core: Arc::new(Mutex::new(ClientCore::new(transport, config))),
        }
    }

    /// Connects a cleartext HTTP/2 (`h2c`) client to `addr` without blocking the calling executor.
    pub async fn connect_h2c(addr: SocketAddr, config: H2Config) -> Result<Self, H2Error> {
        let deadline = Instant::now() + config.io_timeout;
        let tcp = async_connect_addr(addr, deadline).await?;
        let transport = H2Transport::plain(tcp)?;
        Ok(Self::from_transport(transport, config))
    }

    /// Connects a TLS HTTP/2 (`h2`) client to `addr` without blocking the calling executor,
    /// performs an async non-blocking TLS handshake under the shared connect deadline, and
    /// verifies ALPN negotiated `b"h2"`.
    #[cfg(feature = "tls")]
    pub async fn connect_tls(
        addr: SocketAddr,
        server_name: rustls::pki_types::ServerName<'static>,
        tls_config: Arc<rustls::ClientConfig>,
        config: H2Config,
    ) -> Result<Self, H2Error> {
        let deadline = Instant::now() + config.io_timeout;
        let tcp = async_connect_addr(addr, deadline).await?;
        let mut transport = H2Transport::tls_client(tcp, tls_config, server_name)?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(H2Error::io(io::Error::new(
                io::ErrorKind::TimedOut,
                "HTTP/2 TLS connect deadline expired before handshake",
            )));
        }
        transport.handshake(remaining).await?;
        if transport.negotiated_alpn() != Some(b"h2".as_slice()) {
            return Err(H2Error::connection(
                H2ErrorCode::ProtocolError,
                format!(
                    "TLS server did not negotiate ALPN `h2` (negotiated: {:?})",
                    transport
                        .negotiated_alpn()
                        .map(|p| String::from_utf8_lossy(p).into_owned())
                ),
            ));
        }
        Ok(Self::from_transport(transport, config))
    }

    /// Returns `true` if this connection is healthy, not draining (`GOAWAY` not received or sent),
    /// and below the peer's `SETTINGS_MAX_CONCURRENT_STREAMS` limit.
    pub fn can_open_stream(&self) -> bool {
        self.core
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .can_open_stream()
    }

    /// Atomically reserves one outbound stream slot on this connection if capacity is available.
    pub(crate) fn try_reserve_stream(&self) -> Option<H2StreamPermit> {
        let mut guard = self.core.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.can_open_stream() {
            return None;
        }
        guard.reserved_streams = guard.reserved_streams.saturating_add(1);
        Some(H2StreamPermit {
            core: Arc::clone(&self.core),
            consumed: false,
        })
    }

    /// Drives one non-blocking I/O & frame-processing pass so idle pooled connections promptly
    /// detect peer `GOAWAY`, `SETTINGS` updates, or TCP closure.
    pub(crate) fn refresh_nonblocking(&self) {
        let wakers = {
            let mut guard = self.core.lock().unwrap_or_else(|e| e.into_inner());
            guard.drive_nonblocking_once()
        };
        for w in wakers {
            w.wake();
        }
    }

    /// Returns `true` if the underlying transport has closed or errored.
    pub fn is_closed(&self) -> bool {
        self.core.lock().unwrap_or_else(|e| e.into_inner()).closed
    }

    /// Returns `true` if a `GOAWAY` frame has been received from the peer or sent locally.
    pub fn is_draining(&self) -> bool {
        self.core
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_draining()
    }

    fn is_idle_and_last_activity(&self) -> (bool, Instant, bool) {
        let g = self.core.lock().unwrap_or_else(|e| e.into_inner());
        (g.is_idle(), g.last_activity, g.is_retired())
    }

    /// Returns the `(last_stream_id, error_code)` from a received `GOAWAY`, if any.
    pub fn goaway_info(&self) -> Option<(u32, H2ErrorCode)> {
        self.core
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .goaway_received
    }

    /// Returns the number of currently active in-flight streams on this connection.
    pub fn active_stream_count(&self) -> usize {
        self.core
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .streams
            .len()
    }

    /// Returns the peer's currently effective `SETTINGS_MAX_CONCURRENT_STREAMS`.
    pub fn peer_max_concurrent_streams(&self) -> u32 {
        self.core
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .peer_max_concurrent_streams
    }

    /// Starts a multiplexed outbound request, returning an [`H2BodySender`] for streaming the
    /// request body and trailers plus an [`H2ResponseFuture`] resolving to the response headers
    /// and [`H2BodyStream`].
    pub fn start_request(
        &self,
        head: H2RequestHead,
    ) -> Result<(H2BodySender, H2ResponseFuture), H2Error> {
        self.start_request_inner(head, None)
    }

    /// Starts a multiplexed outbound request consuming a previously reserved [`H2StreamPermit`].
    pub(crate) fn start_request_with_permit(
        &self,
        permit: H2StreamPermit,
        head: H2RequestHead,
    ) -> Result<(H2BodySender, H2ResponseFuture), H2Error> {
        self.start_request_inner(head, Some(permit))
    }

    fn start_request_inner(
        &self,
        head: H2RequestHead,
        mut permit: Option<H2StreamPermit>,
    ) -> Result<(H2BodySender, H2ResponseFuture), H2Error> {
        validate_outgoing_request_head(&head)?;
        let (stream_id, send_inner, completion, io_timeout, wakers) = {
            let mut guard = self.core.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref mut p) = permit {
                debug_assert!(Arc::ptr_eq(&p.core, &self.core));
                p.consumed = true;
                guard.reserved_streams = guard.reserved_streams.saturating_sub(1);
            }
            if guard.closed {
                return Err(guard.fatal_error.clone().unwrap_or_else(|| {
                    H2Error::connection(H2ErrorCode::Cancel, "HTTP/2 client connection is closed")
                }));
            }
            if guard.goaway_received.is_some() || guard.local_goaway_sent {
                return Err(H2Error::connection(
                    H2ErrorCode::RefusedStream,
                    "HTTP/2 client connection is draining after GOAWAY",
                ));
            }
            if guard.next_stream_id > MAX_STREAM_ID {
                return Err(H2Error::connection(
                    H2ErrorCode::RefusedStream,
                    "HTTP/2 client stream ID space exhausted",
                ));
            }
            if guard.streams.len().saturating_add(guard.reserved_streams)
                >= guard.peer_max_concurrent_streams as usize
            {
                return Err(H2Error::connection(
                    H2ErrorCode::RefusedStream,
                    "peer SETTINGS_MAX_CONCURRENT_STREAMS limit reached",
                ));
            }

            let stream_id = guard.next_stream_id;
            guard.next_stream_id = guard.next_stream_id.saturating_add(2);
            let block = guard.hpack_encoder.encode_request_head(&head)?;
            let peer_mfs = guard.peer_max_frame_size;

            let recv_inner = Arc::new(Mutex::new(RecvStreamInner::new(
                false,
                Arc::clone(&guard.conn_consumed_atomic),
            )));
            let high_water = (guard.peer_initial_window_size as usize).clamp(32_768, 262_144);
            let send_inner = Arc::new(Mutex::new(SendStreamInner::new(
                high_water,
                head.end_stream,
            )));
            let completion = ClientResponseCompletion::new();
            let notify = if head.end_stream {
                Some(OutboundSendNotify {
                    send_inner: Arc::clone(&send_inner),
                    flushed_seq: 0,
                    is_terminal: true,
                })
            } else {
                None
            };
            guard
                .outbound
                .push_headers(stream_id, &block, head.end_stream, peer_mfs, notify);

            let peer_iws = guard.peer_initial_window_size;
            let local_iws = guard.local_recv_initial_window;
            let io_timeout = guard.config.io_timeout;

            guard.streams.insert(
                stream_id,
                ClientStreamState {
                    is_head_request: head.method == "HEAD",
                    forbid_response_body: false,
                    response_status: None,
                    completion: Arc::clone(&completion),
                    recv_inner,
                    send_inner: Arc::clone(&send_inner),
                    send_window: i64::from(peer_iws),
                    recv_window: i64::from(local_iws),
                    consumed_pending: 0,
                    local_half_closed: head.end_stream,
                    remote_half_closed: false,
                    expected_content_length: None,
                    received_body_bytes: 0,
                },
            );
            if !head.end_stream {
                guard.rr_order.push_back(stream_id);
            }

            let wakers = guard.drive_nonblocking_once();
            (stream_id, send_inner, completion, io_timeout, wakers)
        };

        for w in wakers {
            w.wake();
        }

        let sender = H2BodySender {
            stream_id,
            inner: send_inner,
            driver: DriverHook::Client(Arc::clone(&self.core)),
            discard_body: false,
            finished: head.end_stream,
            io_timeout,
        };
        let resp_fut = H2ResponseFuture {
            stream_id,
            core: Arc::clone(&self.core),
            completion,
            handed_off: false,
            io_guard: None,
            timer: TimerRegistration::new(),
            deadline: Instant::now() + io_timeout,
            io_timeout,
        };
        Ok((sender, resp_fut))
    }

    /// Convenience helper sending a request with an optional in-memory `body` and awaiting the
    /// response headers and [`H2BodyStream`].
    ///
    /// Drives request upload and response arrival concurrently so full-duplex exchanges cannot
    /// deadlock on flow control and early final responses (including RFC 9113 §8.1
    /// `RST_STREAM(NO_ERROR)`) are preserved even if the upload was truncated.
    pub async fn send_request(
        &self,
        mut head: H2RequestHead,
        body: Vec<u8>,
    ) -> Result<(H2ResponseHead, H2BodyStream), H2Error> {
        head.end_stream = body.is_empty();
        let (sender, resp_fut) = self.start_request(head)?;
        Self::finish_send_request_full_duplex(sender, resp_fut, body).await
    }

    async fn finish_send_request_full_duplex(
        sender: H2BodySender,
        mut resp_fut: H2ResponseFuture,
        body: Vec<u8>,
    ) -> Result<(H2ResponseHead, H2BodyStream), H2Error> {
        if body.is_empty() {
            return resp_fut.await;
        }
        let io_timeout = resp_fut.io_timeout;
        let mut sender = Some(sender);
        let mut body = Some(body);
        let mut offset = 0usize;
        let mut upload_error: Option<H2Error> = None;

        std::future::poll_fn(|cx| {
            // 1. Pump as much request body as fits without blocking response polling.
            if let Some(s) = sender.as_mut()
                && !s.finished
                && !s.is_cancelled()
                && let Some(ref bytes) = body
            {
                while offset < bytes.len() {
                    let end = (offset + MAX_SEND_CHUNK_SLICE).min(bytes.len());
                    match s.try_push_data_or_register(cx, bytes[offset..end].to_vec()) {
                        Ok(None) => {
                            offset = end;
                            resp_fut.set_timeout(io_timeout);
                        }
                        Ok(Some(_backpressured)) => break,
                        Err(err) => {
                            if err.code != H2ErrorCode::NoError {
                                upload_error = Some(err);
                            }
                            sender = None;
                            break;
                        }
                    }
                }
                if let Some(s) = sender.as_mut()
                    && offset == bytes.len()
                    && !s.finished
                {
                    s.mark_eof_in_place();
                    // Start first-byte response timeout cleanly once upload bytes are queued.
                    resp_fut.set_timeout(io_timeout);
                }
            } else if let Some(s) = sender.as_ref()
                && s.is_cancelled()
            {
                if let Some(err) = s.cancelled_error()
                    && err.code != H2ErrorCode::NoError
                {
                    upload_error = Some(err);
                }
                sender = None;
            }

            // 2. Poll response future concurrently (also drives ClientCore socket I/O).
            match Pin::new(&mut resp_fut).poll(cx) {
                Poll::Ready(Ok((resp_head, mut body_stream))) => {
                    if let Some(mut s) = sender.take() {
                        if !s.finished && !s.is_cancelled() {
                            if resp_head.end_stream {
                                // Early final response with no body: stop remaining upload cleanly
                                // without discarding the completed response.
                                s.abort(H2ErrorCode::NoError);
                            } else {
                                // Server began streaming response headers/body while expecting the
                                // rest of the upload: continue pumping upload chunks inside
                                // `H2BodyStream::poll_next_chunk` for full-duplex flow control.
                                let mut pending = PendingClientUpload {
                                    sender: s,
                                    body: body.take().unwrap_or_default(),
                                    offset,
                                };
                                if !pending.pump(cx) {
                                    body_stream.pending_upload = Some(pending);
                                }
                            }
                        } else if !s.finished {
                            s.finished = true;
                        }
                    }
                    Poll::Ready(Ok((resp_head, body_stream)))
                }
                Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
                Poll::Pending => {
                    if let Some(err) = upload_error.take() {
                        return Poll::Ready(Err(err));
                    }
                    Poll::Pending
                }
            }
        })
        .await
    }

    /// Sends an HTTP/2 `PING` frame with `payload` and awaits the matching `PING(ACK)`.
    pub async fn ping(&self, payload: [u8; 8]) -> Result<[u8; 8], H2Error> {
        struct PingDropGuard<'a> {
            core: &'a Arc<Mutex<ClientCore>>,
            id: u64,
            armed: bool,
        }
        impl Drop for PingDropGuard<'_> {
            fn drop(&mut self) {
                if self.armed {
                    let mut guard = self.core.lock().unwrap_or_else(|e| e.into_inner());
                    guard.pending_pings.retain(|p| p.id != self.id);
                }
            }
        }

        let (ping_id, io_timeout) = {
            let mut guard = self.core.lock().unwrap_or_else(|e| e.into_inner());
            if guard.closed {
                return Err(guard.fatal_error.clone().unwrap_or_else(|| {
                    H2Error::connection(H2ErrorCode::Cancel, "connection closed")
                }));
            }
            let ping_id = guard.next_ping_id;
            guard.next_ping_id = guard.next_ping_id.wrapping_add(1);
            guard.outbound.push_frame(
                &Frame::Ping(PingFrame {
                    ack: false,
                    payload,
                }),
                false,
            );
            guard.pending_pings.push_back(PendingPing {
                id: ping_id,
                payload,
                acked: false,
                waker: None,
            });
            (ping_id, guard.config.io_timeout)
        };

        let mut drop_guard = PingDropGuard {
            core: &self.core,
            id: ping_id,
            armed: true,
        };
        let deadline = Instant::now() + io_timeout;
        let mut io_guard: Option<ReactorIoGuard> = None;
        let mut timer = TimerRegistration::new();

        std::future::poll_fn(|cx| {
            io_guard = None;
            {
                let mut guard = self.core.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(pos) = guard
                    .pending_pings
                    .iter()
                    .position(|p| p.id == ping_id && p.acked)
                {
                    guard.pending_pings.remove(pos);
                    drop_guard.armed = false;
                    timer.cancel();
                    return Poll::Ready(Ok(payload));
                }
                if guard.closed {
                    timer.cancel();
                    return Poll::Ready(Err(guard.fatal_error.clone().unwrap_or_else(|| {
                        H2Error::connection(H2ErrorCode::Cancel, "connection closed during PING")
                    })));
                }
                for p in &mut guard.pending_pings {
                    if p.id == ping_id && !p.acked {
                        update_waker(&mut p.waker, cx.waker());
                        break;
                    }
                }
            }

            if let Err(err) =
                drive_client_and_register(&self.core, cx, &mut io_guard, &mut timer, deadline)
            {
                timer.cancel();
                return Poll::Ready(Err(err));
            }

            let mut guard = self.core.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pos) = guard
                .pending_pings
                .iter()
                .position(|p| p.id == ping_id && p.acked)
            {
                guard.pending_pings.remove(pos);
                drop_guard.armed = false;
                io_guard = None;
                timer.cancel();
                Poll::Ready(Ok(payload))
            } else if guard.closed {
                io_guard = None;
                timer.cancel();
                Poll::Ready(Err(guard.fatal_error.clone().unwrap_or_else(|| {
                    H2Error::connection(H2ErrorCode::Cancel, "connection closed during PING")
                })))
            } else {
                Poll::Pending
            }
        })
        .await
    }

    /// Cancels a single in-flight stream (`stream_id`) via `RST_STREAM(code)` without affecting
    /// sibling streams multiplexed on this connection.
    pub fn reset_stream(&self, stream_id: u32, code: H2ErrorCode) {
        let wakers = {
            let mut guard = self.core.lock().unwrap_or_else(|e| e.into_inner());
            let mut wakers = Vec::new();
            guard.reset_client_stream(
                stream_id,
                code,
                format!("stream reset locally ({code})"),
                &mut wakers,
            );
            wakers.extend(guard.drive_nonblocking_once());
            wakers
        };
        for w in wakers {
            w.wake();
        }
    }

    /// Marks the connection draining (ineligible for new streams), sends a client
    /// `GOAWAY(0, code)` frame, and flushes outbound bytes.
    pub async fn goaway(&self, code: H2ErrorCode) -> Result<(), H2Error> {
        let deadline = {
            let mut guard = self.core.lock().unwrap_or_else(|e| e.into_inner());
            guard.local_goaway_sent = true;
            if !guard.closed {
                guard.outbound.push_frame(
                    &Frame::GoAway(GoAwayFrame {
                        last_stream_id: 0,
                        error_code: code,
                        debug_data: Vec::new(),
                    }),
                    false,
                );
            }
            Instant::now() + guard.config.io_timeout.min(Duration::from_secs(2))
        };

        let mut io_guard: Option<ReactorIoGuard> = None;
        let mut timer = TimerRegistration::new();

        std::future::poll_fn(|cx| {
            io_guard = None;
            let (done, wakers) = {
                let mut guard = self.core.lock().unwrap_or_else(|e| e.into_inner());
                let mut wakers = Vec::new();
                let _ = guard.flush_outbound_nonblocking(&mut wakers);
                let done =
                    guard.closed || (guard.outbound.is_empty() && !guard.transport.wants_write());
                (done, wakers)
            };
            for w in wakers {
                w.wake();
            }
            if done {
                timer.cancel();
                return Poll::Ready(Ok(()));
            }
            if let Err(err) =
                drive_client_and_register(&self.core, cx, &mut io_guard, &mut timer, deadline)
            {
                timer.cancel();
                return Poll::Ready(Err(err));
            }
            Poll::Pending
        })
        .await
    }

    /// Actively drives connection I/O (including idle `PING` / `GOAWAY` handling) until the
    /// connection closes.
    pub async fn drive(&self) -> Result<(), H2Error> {
        let mut io_guard: Option<ReactorIoGuard> = None;
        let mut timer = TimerRegistration::new();

        std::future::poll_fn(|cx| {
            io_guard = None;
            let deadline = {
                let mut guard = self.core.lock().unwrap_or_else(|e| e.into_inner());
                if guard.closed {
                    timer.cancel();
                    return match guard.fatal_error.clone() {
                        Some(err) => Poll::Ready(Err(err)),
                        None => Poll::Ready(Ok(())),
                    };
                }
                guard.drive_wakers.push(cx.waker().clone());
                guard.last_activity + guard.config.io_timeout
            };

            if let Err(err) =
                drive_client_and_register(&self.core, cx, &mut io_guard, &mut timer, deadline)
            {
                timer.cancel();
                return Poll::Ready(Err(err));
            }
            let guard = self.core.lock().unwrap_or_else(|e| e.into_inner());
            if guard.closed {
                io_guard = None;
                timer.cancel();
                match guard.fatal_error.clone() {
                    Some(err) => Poll::Ready(Err(err)),
                    None => Poll::Ready(Ok(())),
                }
            } else {
                Poll::Pending
            }
        })
        .await
    }
}

// -----------------------------------------------------------------------------
// Multiplexed Outbound Client Connection Pool (`H2ClientPool`)
// -----------------------------------------------------------------------------

/// Default pool-wide cap on retained idle HTTP/2 connections across all origins.
const DEFAULT_POOL_MAX_IDLE_CONNECTIONS: usize = 64;

/// Default maximum time an idle pooled HTTP/2 connection is retained without activity.
const DEFAULT_POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

/// Pool key identifying an HTTP/2 origin `(scheme, host, port)`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct H2PoolKey {
    /// Lowercase URI scheme (`"http"` or `"https"`).
    pub scheme: String,
    /// Target host name or IP literal.
    pub host: String,
    /// Target TCP port.
    pub port: u16,
}

impl H2PoolKey {
    /// Creates a normalized [`H2PoolKey`].
    pub fn new(scheme: impl Into<String>, host: impl Into<String>, port: u16) -> Self {
        Self {
            scheme: scheme.into().to_ascii_lowercase(),
            host: host.into().to_ascii_lowercase(),
            port,
        }
    }
}

struct PoolInner {
    conns: HashMap<H2PoolKey, Vec<H2ClientConn>>,
    config: H2Config,
    max_idle_connections: usize,
    idle_timeout: Duration,
    #[cfg(feature = "tls")]
    tls_config: Option<Arc<rustls::ClientConfig>>,
}

impl PoolInner {
    /// Removes retired (closed, errored, or idle-draining) connections and expired idle sockets
    /// across ALL origins, then enforces `max_idle_connections` by evicting the oldest idle
    /// sockets globally.
    fn evict_stale_and_enforce_idle_cap(&mut self) {
        let now = Instant::now();
        let idle_timeout = self.idle_timeout;
        self.conns.retain(|_, list| {
            list.retain(|conn| {
                let (is_idle, last_activity, is_retired) = conn.is_idle_and_last_activity();
                if is_retired {
                    return false;
                }
                if is_idle && now.saturating_duration_since(last_activity) >= idle_timeout {
                    return false;
                }
                true
            });
            !list.is_empty()
        });

        let mut idle_entries: Vec<(Instant, H2PoolKey, usize)> = Vec::new();
        for (key, list) in &self.conns {
            for (idx, conn) in list.iter().enumerate() {
                let (is_idle, last_activity, _) = conn.is_idle_and_last_activity();
                if is_idle {
                    idle_entries.push((last_activity, key.clone(), idx));
                }
            }
        }
        if idle_entries.len() <= self.max_idle_connections {
            return;
        }
        let excess = idle_entries.len() - self.max_idle_connections;
        idle_entries.sort_by_key(|(ts, _, _)| *ts);
        let mut to_evict: HashMap<H2PoolKey, Vec<usize>> = HashMap::new();
        for (_, key, idx) in idle_entries.into_iter().take(excess) {
            to_evict.entry(key).or_default().push(idx);
        }
        for (key, mut indices) in to_evict {
            indices.sort_unstable_by(|a, b| b.cmp(a));
            if let Some(list) = self.conns.get_mut(&key) {
                for idx in indices {
                    if idx < list.len() {
                        list.swap_remove(idx);
                    }
                }
                if list.is_empty() {
                    self.conns.remove(&key);
                }
            }
        }
    }
}

/// Multiplexed HTTP/2 outbound client connection pool keyed by `(scheme, host, port)`.
///
/// Automatically reuses open healthy [`H2ClientConn`] instances up to each connection's peer
/// `SETTINGS_MAX_CONCURRENT_STREAMS` limit, opening fresh connections whenever existing ones are
/// at capacity, closed, or draining after `GOAWAY`, while bounding total retained idle sockets
/// across origins.
#[derive(Clone)]
pub struct H2ClientPool {
    inner: Arc<Mutex<PoolInner>>,
}

impl std::fmt::Debug for H2ClientPool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("H2ClientPool")
            .field("origins", &g.conns.len())
            .field("max_idle_connections", &g.max_idle_connections)
            .finish()
    }
}

impl H2ClientPool {
    /// Creates a new [`H2ClientPool`] using `config` (for cleartext `h2c`, plus default system
    /// root CAs for `https` when `--features tls` is enabled).
    pub fn new(config: H2Config) -> Self {
        Self {
            inner: Arc::new(Mutex::new(PoolInner {
                conns: HashMap::new(),
                config: config.normalized(),
                max_idle_connections: DEFAULT_POOL_MAX_IDLE_CONNECTIONS,
                idle_timeout: DEFAULT_POOL_IDLE_TIMEOUT,
                #[cfg(feature = "tls")]
                tls_config: None,
            })),
        }
    }

    /// Creates a new [`H2ClientPool`] with an explicit `rustls::ClientConfig` for `https` (`h2`)
    /// connections.
    #[cfg(feature = "tls")]
    pub fn with_tls(config: H2Config, tls_config: Arc<rustls::ClientConfig>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(PoolInner {
                conns: HashMap::new(),
                config: config.normalized(),
                max_idle_connections: DEFAULT_POOL_MAX_IDLE_CONNECTIONS,
                idle_timeout: DEFAULT_POOL_IDLE_TIMEOUT,
                tls_config: Some(tls_config),
            })),
        }
    }

    /// Configures the pool-wide maximum number of idle connections retained across all origins
    /// and the idle expiration duration.
    pub fn set_idle_limits(&self, max_idle_connections: usize, idle_timeout: Duration) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.max_idle_connections = max_idle_connections;
        guard.idle_timeout = idle_timeout;
        guard.evict_stale_and_enforce_idle_cap();
    }

    /// Registers a pre-established [`H2ClientConn`] under `(scheme, host, port)`.
    pub fn register_connection(
        &self,
        scheme: impl Into<String>,
        host: impl Into<String>,
        port: u16,
        conn: H2ClientConn,
    ) {
        let key = H2PoolKey::new(scheme, host, port);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.evict_stale_and_enforce_idle_cap();
        let (_, _, retired) = conn.is_idle_and_last_activity();
        if !retired {
            guard.conns.entry(key).or_default().push(conn);
            guard.evict_stale_and_enforce_idle_cap();
        }
    }

    /// Atomically selects and reserves a stream slot on an existing open healthy [`H2ClientConn`]
    /// for `(scheme, host, port)`, refreshing candidates first to detect peer `GOAWAY` or EOF.
    pub(crate) fn acquire_existing_permit(
        &self,
        scheme: &str,
        host: &str,
        port: u16,
    ) -> Option<(H2ClientConn, H2StreamPermit)> {
        let key = H2PoolKey::new(scheme, host, port);
        let candidates: Vec<H2ClientConn> = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.evict_stale_and_enforce_idle_cap();
            guard.conns.get(&key).cloned().unwrap_or_default()
        };
        if candidates.is_empty() {
            return None;
        }
        for conn in &candidates {
            conn.refresh_nonblocking();
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.evict_stale_and_enforce_idle_cap();
        if let Some(list) = guard.conns.get(&key) {
            for conn in list {
                if let Some(permit) = conn.try_reserve_stream() {
                    return Some((conn.clone(), permit));
                }
            }
        }
        None
    }

    /// Returns an existing open healthy [`H2ClientConn`] for `(scheme, host, port)` with spare
    /// concurrent stream capacity, or `None` if no reusable HTTP/2 connection is currently pooled.
    pub fn get_existing(&self, scheme: &str, host: &str, port: u16) -> Option<H2ClientConn> {
        let key = H2PoolKey::new(scheme, host, port);
        let candidates: Vec<H2ClientConn> = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.evict_stale_and_enforce_idle_cap();
            guard.conns.get(&key).cloned().unwrap_or_default()
        };
        if candidates.is_empty() {
            return None;
        }
        for conn in &candidates {
            conn.refresh_nonblocking();
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.evict_stale_and_enforce_idle_cap();
        if let Some(list) = guard.conns.get(&key) {
            return list.iter().find(|c| c.can_open_stream()).cloned();
        }
        None
    }

    /// Returns an open healthy [`H2ClientConn`] for `(scheme, host, port)` with spare concurrent
    /// stream capacity, or establishes a new connection without blocking the calling executor and
    /// inserts it into the pool.
    pub async fn get_or_connect(
        &self,
        scheme: &str,
        host: &str,
        port: u16,
    ) -> Result<H2ClientConn, H2Error> {
        if let Some(existing) = self.get_existing(scheme, host, port) {
            return Ok(existing);
        }
        let key = H2PoolKey::new(scheme, host, port);
        let config;
        #[cfg(feature = "tls")]
        let tls_cfg;
        {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            config = guard.config.clone();
            #[cfg(feature = "tls")]
            {
                tls_cfg = guard.tls_config.clone();
            }
        }

        let deadline = Instant::now() + config.io_timeout;
        let tcp = async_connect_host_port(host.to_string(), port, deadline).await?;
        let conn = match key.scheme.as_str() {
            "http" => {
                let transport = H2Transport::plain(tcp)?;
                H2ClientConn::from_transport(transport, config)
            }
            "https" => {
                #[cfg(feature = "tls")]
                {
                    let tls_config = match tls_cfg {
                        Some(cfg) => cfg,
                        None => default_h2_tls_client_config()?,
                    };
                    let server_name = rustls::pki_types::ServerName::try_from(host.to_string())
                        .map_err(|_| {
                            H2Error::protocol(format!("invalid TLS server name `{host}`"))
                        })?;
                    let mut transport = H2Transport::tls_client(tcp, tls_config, server_name)?;
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(H2Error::io(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "HTTP/2 TLS connect deadline expired before handshake",
                        )));
                    }
                    transport.handshake(remaining).await?;
                    if transport.negotiated_alpn() != Some(b"h2".as_slice()) {
                        return Err(H2Error::connection(
                            H2ErrorCode::ProtocolError,
                            format!(
                                "TLS server did not negotiate ALPN `h2` (negotiated: {:?})",
                                transport
                                    .negotiated_alpn()
                                    .map(|p| String::from_utf8_lossy(p).into_owned())
                            ),
                        ));
                    }
                    H2ClientConn::from_transport(transport, config)
                }
                #[cfg(not(feature = "tls"))]
                {
                    return Err(H2Error::protocol(
                        "HTTPS HTTP/2 client requires building wtime-component-host with --features tls",
                    ));
                }
            }
            other => {
                return Err(H2Error::protocol(format!(
                    "unsupported HTTP/2 scheme `{other}`"
                )));
            }
        };

        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.conns.entry(key).or_default().push(conn.clone());
        guard.evict_stale_and_enforce_idle_cap();
        Ok(conn)
    }

    /// Acquires a pooled (or newly connected) [`H2ClientConn`] with reserved stream capacity for
    /// `(scheme, host, port)` and sends a request.
    pub async fn send_request(
        &self,
        scheme: &str,
        host: &str,
        port: u16,
        mut head: H2RequestHead,
        body: Vec<u8>,
    ) -> Result<(H2ResponseHead, H2BodyStream), H2Error> {
        head.end_stream = body.is_empty();
        for _ in 0..4 {
            let (conn, permit) =
                if let Some(pair) = self.acquire_existing_permit(scheme, host, port) {
                    pair
                } else {
                    let conn = self.get_or_connect(scheme, host, port).await?;
                    let Some(permit) = conn.try_reserve_stream() else {
                        continue;
                    };
                    (conn, permit)
                };
            let (sender, resp_fut) = conn.start_request_with_permit(permit, head)?;
            return H2ClientConn::finish_send_request_full_duplex(sender, resp_fut, body).await;
        }
        let conn = self.get_or_connect(scheme, host, port).await?;
        conn.send_request(head, body).await
    }

    /// Returns the number of live (non-retired) pooled connections currently tracked for
    /// `(scheme, host, port)`.
    pub fn active_connection_count(&self, scheme: &str, host: &str, port: u16) -> usize {
        let key = H2PoolKey::new(scheme, host, port);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.evict_stale_and_enforce_idle_cap();
        guard.conns.get(&key).map_or(0, Vec::len)
    }

    /// Returns the total number of live (non-retired) pooled connections across all origins.
    pub fn total_connection_count(&self) -> usize {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.evict_stale_and_enforce_idle_cap();
        guard.conns.values().map(Vec::len).sum()
    }

    /// Removes all closed, retired, and expired idle connections from the pool.
    pub fn prune_closed(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.evict_stale_and_enforce_idle_cap();
    }
}

struct AsyncTcpConnectOp {
    done: Arc<AtomicBool>,
    result: Arc<Mutex<Option<io::Result<TcpStream>>>>,
    waker_slot: Arc<Mutex<Option<Waker>>>,
    deadline: Instant,
    timer: TimerRegistration,
}

impl AsyncTcpConnectOp {
    fn spawn<F>(deadline: Instant, f: F) -> Result<Self, io::Error>
    where
        F: FnOnce() -> io::Result<TcpStream> + Send + 'static,
    {
        let done = Arc::new(AtomicBool::new(false));
        let result = Arc::new(Mutex::new(None));
        let waker_slot: Arc<Mutex<Option<Waker>>> = Arc::new(Mutex::new(None));
        let d = Arc::clone(&done);
        let r = Arc::clone(&result);
        let w = Arc::clone(&waker_slot);
        thread::Builder::new()
            .name("wtime-h2-connect".to_string())
            .spawn(move || {
                let outcome = f();
                {
                    let mut guard = r.lock().unwrap_or_else(|e| e.into_inner());
                    *guard = Some(outcome);
                    d.store(true, Ordering::Release);
                }
                if let Some(waker) = w.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    waker.wake();
                }
            })?;
        Ok(Self {
            done,
            result,
            waker_slot,
            deadline,
            timer: TimerRegistration::new(),
        })
    }
}

impl Future for AsyncTcpConnectOp {
    type Output = io::Result<TcpStream>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        if this.done.load(Ordering::Acquire) {
            let mut guard = this.result.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(out) = guard.take() {
                this.timer.cancel();
                return Poll::Ready(out);
            }
        }
        if Instant::now() >= this.deadline {
            this.timer.cancel();
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "HTTP/2 TCP connect timed out",
            )));
        }
        {
            let mut wg = this.waker_slot.lock().unwrap_or_else(|e| e.into_inner());
            update_waker(&mut wg, cx.waker());
        }
        if this.done.load(Ordering::Acquire) {
            let mut guard = this.result.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(out) = guard.take() {
                this.timer.cancel();
                return Poll::Ready(out);
            }
        }
        this.timer.arm(cx, this.deadline);
        Poll::Pending
    }
}

async fn async_connect_addr(addr: SocketAddr, deadline: Instant) -> Result<TcpStream, H2Error> {
    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        return Err(H2Error::io(io::Error::new(
            io::ErrorKind::TimedOut,
            "HTTP/2 TCP connect timed out",
        )));
    }
    let op = AsyncTcpConnectOp::spawn(deadline, move || {
        let now_rem = deadline.saturating_duration_since(Instant::now());
        if now_rem.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "HTTP/2 TCP connect timed out",
            ));
        }
        TcpStream::connect_timeout(&addr, now_rem)
    })
    .map_err(H2Error::io)?;
    op.await.map_err(H2Error::io)
}

async fn async_connect_host_port(
    host: String,
    port: u16,
    deadline: Instant,
) -> Result<TcpStream, H2Error> {
    let rem = deadline.saturating_duration_since(Instant::now());
    if rem.is_zero() {
        return Err(H2Error::io(io::Error::new(
            io::ErrorKind::TimedOut,
            "HTTP/2 TCP connect timed out",
        )));
    }
    let op = AsyncTcpConnectOp::spawn(deadline, move || {
        let trimmed = host.trim_start_matches('[').trim_end_matches(']');
        let addrs: Vec<SocketAddr> = if let Ok(ip) = trimmed.parse::<IpAddr>() {
            vec![SocketAddr::new(ip, port)]
        } else {
            (trimmed, port).to_socket_addrs()?.collect()
        };
        if addrs.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                format!("no socket addresses resolved for {host}:{port}"),
            ));
        }
        let mut last_err = None;
        for addr in addrs {
            let now_rem = deadline.saturating_duration_since(Instant::now());
            if now_rem.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("timed out connecting to {host}:{port}"),
                ));
            }
            match TcpStream::connect_timeout(&addr, now_rem) {
                Ok(stream) => return Ok(stream),
                Err(err) => last_err = Some(err),
            }
        }
        Err(last_err.unwrap_or_else(|| {
            io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                format!("failed to connect to {host}:{port}"),
            )
        }))
    })
    .map_err(H2Error::io)?;
    op.await.map_err(H2Error::io)
}

#[cfg(feature = "tls")]
fn default_h2_tls_client_config() -> Result<Arc<rustls::ClientConfig>, H2Error> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| H2Error::protocol(format!("failed to build TLS client config: {e}")))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"h2".to_vec()];
    Ok(Arc::new(cfg))
}
