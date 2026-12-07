//! WASI Preview 2 (`0.2.0`) HTTP (`wasi:http/{types,outgoing-handler,incoming-handler}@0.2.0`),
//! strict HTTP/1.1 parser & serializer, and native HTTP server ([`serve_wasi_http`],
//! [`run_wasi_http_incoming_handler`]).
//!
//! Implemented in 100% `#![forbid(unsafe_code)]` Rust with zero external dependencies over
//! `std::net::TcpStream` and `std::net::TcpListener`.
//!
//! Security invariants:
//! - Outbound requests via `wasi:http/outgoing-handler@0.2.0::handle` strictly enforce
//!   [`WasiNetPolicy`] (default-deny [`WasiNetPolicy::DenyAll`]) before opening any TCP socket.
//! - Rejects CRLF header injection (`\r`, `\n`, `\0`, control bytes) in request targets,
//!   authorities, header names, and header values.
//! - Rejects conflicting `Content-Length` + `Transfer-Encoding` headers and mismatched duplicate
//!   `Content-Length` headers (HTTP request smuggling protection).
//! - Strictly caps header count (`max_http_headers`, default 256), header block bytes
//!   (`max_http_header_bytes`, default 64 KiB), body size (`max_http_body_bytes`, default 16 MiB),
//!   in-flight outbound requests (`max_inflight_http_requests`), and connect/I/O timeouts.

use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::future::Future;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::path::Path;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Waker};
use std::thread;
use std::time::{Duration, Instant};

use wtime_aot_host::{AsContextMut, Engine, InterruptHandle, Result, Store};
use wtime_component::{
    ComponentError, ComponentFuncType, ComponentType, ComponentVal, ResourceHandle, ResourceTypeId,
    ValType, VariantCase, WasiP2Types, fresh_resource_type_id,
};
use wtime_wasi_host::{ReactorInterest, WasiHostCtx};

use crate::async_rt::{
    AsyncComponentRuntime, ComponentCallAsync, ReactorIoGuard, TimerRegistration,
    register_current_tcp_listener, register_current_tcp_stream,
};
use crate::http2::{
    H2BodyChunk, H2BodySender, H2BodyStream, H2Config, H2Error, H2ErrorCode, H2Header,
    H2RequestHead, H2ResponseHead, H2ResponseSender, H2ServerConn, H2ShutdownHandle, H2Transport,
    is_forbidden_connection_header, is_h2c_preface, is_h2c_preface_prefix, is_valid_h2_header_name,
    is_valid_h2_header_value,
};
#[cfg(feature = "tls")]
use crate::http2::{
    H2ClientConn, H2ClientPool, H2ErrorScope, H2StreamPermit, alpn_protocols_with_h2,
};
use crate::instance::{NativeComponent, NativeComponentInstance, NativeComponentInstancePre};
use crate::linker::{NativeComponentLinker, NativeHostCallContext, NativeHostFunc};
use crate::resource::{NativeResourceDestructor, component_err};
use crate::wasi_net::{WasiNetPolicy, WasiP2Config};
use crate::wasi_p2::{
    MemoryInputStreamBuffer, MemoryOutputStreamBuffer, WASI_IO_ERROR, WASI_IO_POLL,
    WASI_IO_STREAMS, WasiInputStream, WasiOutputStream, WasiPollable,
    add_wasi_p2_with_config_async_to_linker,
};

type HeaderList = Vec<(String, Vec<u8>)>;
type HttpResponseOutcome = std::result::Result<(HttpResponse, Option<HeaderList>), HttpErrorCode>;
type HttpResponseSlotCell = Arc<Mutex<Option<std::result::Result<HttpResponseSlot, String>>>>;

/// Interface name for `wasi:http/types@0.2.0`.
pub const WASI_HTTP_TYPES: &str = "wasi:http/types@0.2.0";
/// Interface name for `wasi:http/outgoing-handler@0.2.0`.
pub const WASI_HTTP_OUTGOING_HANDLER: &str = "wasi:http/outgoing-handler@0.2.0";
/// Interface name for `wasi:http/incoming-handler@0.2.0`.
pub const WASI_HTTP_INCOMING_HANDLER: &str = "wasi:http/incoming-handler@0.2.0";

// -----------------------------------------------------------------------------
// Public Host HTTP Request/Response & Server Configuration Types
// -----------------------------------------------------------------------------

/// Host-side HTTP request delivered to a component's `wasi:http/incoming-handler@0.2.0::handle`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpRequest {
    /// HTTP method token (e.g. `"GET"`, `"POST"`).
    pub method: String,
    /// Request scheme (`"http"`, `"https"`, or custom).
    pub scheme: String,
    /// Request authority (`"host"` or `"host:port"`).
    pub authority: String,
    /// Request path and optional query string (e.g. `"/hello?name=world"`).
    pub path_with_query: String,
    /// Request headers as `(name, value_bytes)` pairs.
    pub headers: Vec<(String, Vec<u8>)>,
    /// Request body bytes.
    pub body: Vec<u8>,
}

impl HttpRequest {
    /// Creates a `GET` request targeting `path_with_query` on `http://localhost`.
    pub fn get(path_with_query: impl Into<String>) -> Self {
        Self {
            method: "GET".into(),
            scheme: "http".into(),
            authority: "localhost".into(),
            path_with_query: path_with_query.into(),
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    /// Creates a `POST` request with `body` targeting `path_with_query` on `http://localhost`.
    pub fn post(path_with_query: impl Into<String>, body: impl Into<Vec<u8>>) -> Self {
        Self {
            method: "POST".into(),
            scheme: "http".into(),
            authority: "localhost".into(),
            path_with_query: path_with_query.into(),
            headers: Vec::new(),
            body: body.into(),
        }
    }
}

/// Host-side HTTP response produced by a component's `wasi:http/incoming-handler@0.2.0::handle`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpResponse {
    /// HTTP status code (e.g. `200`, `404`).
    pub status: u16,
    /// Response headers as `(name, value_bytes)` pairs.
    pub headers: Vec<(String, Vec<u8>)>,
    /// Response body bytes.
    pub body: Vec<u8>,
}

/// Inbound TLS server certificate chain and private key configuration for HTTPS termination in
/// [`serve_wasi_http`] and [`serve_wasi_http_fallible`].
#[derive(Clone)]
pub struct TlsServerConfig {
    /// PEM-encoded X.509 certificate chain (leaf certificate first, followed by any intermediates).
    pub cert_chain_pem: Vec<u8>,
    /// PEM-encoded private key (PKCS#8, PKCS#1 RSA, or SEC1 EC).
    pub private_key_pem: Vec<u8>,
}

impl std::fmt::Debug for TlsServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TlsServerConfig")
            .field("cert_chain_pem_len", &self.cert_chain_pem.len())
            .field("private_key_pem", &"<redacted>")
            .finish()
    }
}

impl TlsServerConfig {
    /// Constructs a [`TlsServerConfig`] from raw PEM-encoded certificate chain and private key bytes.
    pub fn from_pem(cert_pem: impl Into<Vec<u8>>, key_pem: impl Into<Vec<u8>>) -> Self {
        Self {
            cert_chain_pem: cert_pem.into(),
            private_key_pem: key_pem.into(),
        }
    }

    /// Loads a [`TlsServerConfig`] from PEM-encoded certificate chain and private key files on disk.
    pub fn from_pem_files(
        cert_path: impl AsRef<Path>,
        key_path: impl AsRef<Path>,
    ) -> io::Result<Self> {
        let cert_path = cert_path.as_ref();
        let key_path = key_path.as_ref();
        let cert_chain_pem = fs::read(cert_path).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!(
                    "failed to read TLS certificate `{}`: {e}",
                    cert_path.display()
                ),
            )
        })?;
        let private_key_pem = fs::read(key_path).map_err(|e| {
            io::Error::new(
                e.kind(),
                format!(
                    "failed to read TLS private key `{}`: {e}",
                    key_path.display()
                ),
            )
        })?;
        Ok(Self {
            cert_chain_pem,
            private_key_pem,
        })
    }
}

/// Per-request observability telemetry emitted via [`HttpServerConfig::on_request`] once an HTTP
/// request finishes (successfully or with an error).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpRequestMetrics {
    /// HTTP request method token (e.g., `"GET"`, `"POST"`).
    pub method: String,
    /// Request path and optional query string (e.g., `"/hello?name=world"`).
    pub path: String,
    /// HTTP status code transmitted for this request (e.g., `200`, `400`, `413`, `500`).
    pub status: u16,
    /// End-to-end request processing duration excluding idle Keep-Alive wait time.
    pub duration: Duration,
    /// Total request bytes consumed for this request (headers, body, and trailers).
    pub bytes_in: u64,
    /// Total response bytes written for this request (headers, body, and trailers).
    pub bytes_out: u64,
    /// Wire protocol label (e.g., `"HTTP/2"`, `"HTTP/1.1"`, or `"HTTP/1.0"`).
    pub protocol: &'static str,
    /// Zero-based index of the HTTP worker thread that processed this request.
    pub worker_id: usize,
    /// Optional human-readable error message when request handling or transmission failed.
    pub error: Option<String>,
}

/// Callback invoked once per completed or errored HTTP request with its [`HttpRequestMetrics`].
pub type HttpRequestMetricsCallback = Arc<dyn Fn(&HttpRequestMetrics) + Send + Sync>;

/// Configuration for [`serve_wasi_http`] and [`crate::serve_wasi_p3_http`].
#[derive(Clone)]
pub struct HttpServerConfig {
    /// WASI Preview 2/3 configuration applied to each request's component instance.
    pub wasi_config: WasiP2Config,
    /// Optional request cap after which the server returns cleanly (`None` = run until `shutdown`
    /// is signalled).
    pub max_requests: Option<usize>,
    /// Read timeout per incoming HTTP request.
    pub read_timeout: Duration,
    /// Write timeout per outgoing HTTP response.
    pub write_timeout: Duration,
    /// Optional cooperative shutdown flag polled by the accept loop.
    pub shutdown: Option<Arc<AtomicBool>>,
    /// Maximum simultaneous active TCP connections handled by the server (default: `64`).
    pub max_concurrent_connections: usize,
    /// Idle timeout between sequential HTTP/1.1 Keep-Alive requests on an open TCP connection
    /// before the server closes the connection cleanly (default: `2s`).
    pub keep_alive_timeout: Duration,
    /// Maximum sequential HTTP/1.1 Keep-Alive requests served on a single TCP connection before
    /// sending `Connection: close` (default: `100`).
    pub max_requests_per_connection: usize,
    /// Number of OS worker threads running independent [`AsyncComponentRuntime`] + `OsReactor`
    /// event loops over the listening socket (`1` = single-threaded default, `0` = auto-detect
    /// via `std::thread::available_parallelism()`, `N > 1` = `N` parallel worker threads).
    pub workers: usize,
    /// Optional inbound TLS configuration for HTTPS termination (`Some(...)` requires building
    /// `wtime-component-host` with `--features tls`; default: `None` for plain HTTP/1.1 + `h2c`).
    pub tls_server: Option<TlsServerConfig>,
    /// Enables HTTP/2 (`h2` via TLS ALPN and cleartext prior-knowledge `h2c`) alongside HTTP/1.1
    /// on inbound server connections (default: `true`).
    pub enable_http2: bool,
    /// Optional per-request Wasm fuel budget supplied to each request [`Store`] via
    /// [`Store::set_fuel`]. When `Some(_)`, the [`Engine`] must have `consume_fuel(true)` enabled
    /// or server startup returns an error immediately before accepting connections.
    pub max_fuel: Option<u64>,
    /// Optional per-request epoch preemption deadline. When `Some(_)`, the [`Engine`] must have
    /// `epoch_interruption(true)` enabled or server startup returns an error immediately; active
    /// requests exceeding this duration are trapped cleanly without leaking timers or threads.
    pub epoch_timeout: Option<Duration>,
    /// Maximum duration to wait for active in-flight HTTP requests and response streams to finish
    /// draining once [`Self::shutdown`] is signaled before force-closing remaining connections
    /// (default: `30s`).
    pub shutdown_timeout: Duration,
    /// Optional telemetry callback invoked once per completed or errored HTTP request.
    pub on_request: Option<HttpRequestMetricsCallback>,
}

impl std::fmt::Debug for HttpServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpServerConfig")
            .field("wasi_config", &self.wasi_config)
            .field("max_requests", &self.max_requests)
            .field("read_timeout", &self.read_timeout)
            .field("write_timeout", &self.write_timeout)
            .field("shutdown", &self.shutdown)
            .field(
                "max_concurrent_connections",
                &self.max_concurrent_connections,
            )
            .field("keep_alive_timeout", &self.keep_alive_timeout)
            .field(
                "max_requests_per_connection",
                &self.max_requests_per_connection,
            )
            .field("workers", &self.workers)
            .field("tls_server", &self.tls_server)
            .field("enable_http2", &self.enable_http2)
            .field("max_fuel", &self.max_fuel)
            .field("epoch_timeout", &self.epoch_timeout)
            .field("shutdown_timeout", &self.shutdown_timeout)
            .field(
                "on_request",
                &self.on_request.as_ref().map(|_| "<callback>"),
            )
            .finish()
    }
}

impl Default for HttpServerConfig {
    fn default() -> Self {
        Self {
            wasi_config: WasiP2Config::default(),
            max_requests: None,
            read_timeout: Duration::from_secs(15),
            write_timeout: Duration::from_secs(15),
            shutdown: None,
            max_concurrent_connections: 64,
            keep_alive_timeout: Duration::from_secs(2),
            max_requests_per_connection: 100,
            workers: 1,
            tls_server: None,
            enable_http2: true,
            max_fuel: None,
            epoch_timeout: None,
            shutdown_timeout: Duration::from_secs(30),
            on_request: None,
        }
    }
}

// -----------------------------------------------------------------------------
// Strict HTTP/1.1 Validation, Parser, Chunked Codec, and Serializer
// -----------------------------------------------------------------------------

/// Returns `true` iff `name` is a valid non-empty RFC 9110 HTTP header token (no CR/LF/CTL/space).
pub fn is_valid_http_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 256
        && name.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'!' | b'#'
                        | b'$'
                        | b'%'
                        | b'&'
                        | b'\''
                        | b'*'
                        | b'+'
                        | b'-'
                        | b'.'
                        | b'^'
                        | b'_'
                        | b'`'
                        | b'|'
                        | b'~'
                )
        })
}

/// Returns `true` iff `value` contains no CR, LF, NUL, or disallowed control characters.
pub fn is_valid_http_header_value(value: &[u8]) -> bool {
    value
        .iter()
        .all(|&b| b == b'\t' || (b >= 0x20 && b != 0x7f))
}

fn is_valid_request_target(target: &str) -> bool {
    !target.is_empty() && target.len() <= 8192 && target.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

fn is_valid_authority(auth: &str) -> bool {
    !auth.is_empty()
        && auth.len() <= 512
        && auth
            .bytes()
            .all(|b| (0x21..=0x7e).contains(&b) && !matches!(b, b'/' | b'?' | b'#' | b'\\'))
}

fn parse_authority(
    auth: &str,
    default_port: u16,
) -> std::result::Result<(String, u16), HttpErrorCode> {
    if !is_valid_authority(auth) {
        return Err(HttpErrorCode::HttpProtocolError);
    }
    if let Some(rest) = auth.strip_prefix('[') {
        let Some((host, tail)) = rest.split_once(']') else {
            return Err(HttpErrorCode::HttpProtocolError);
        };
        if host.is_empty() {
            return Err(HttpErrorCode::HttpProtocolError);
        }
        if tail.is_empty() {
            return Ok((host.to_owned(), default_port));
        }
        let Some(port_str) = tail.strip_prefix(':') else {
            return Err(HttpErrorCode::HttpProtocolError);
        };
        let port: u16 = port_str
            .parse()
            .map_err(|_| HttpErrorCode::HttpProtocolError)?;
        if port == 0 {
            return Err(HttpErrorCode::HttpProtocolError);
        }
        return Ok((host.to_owned(), port));
    }
    if let Some((host, port_str)) = auth.rsplit_once(':') {
        if host.is_empty() || host.contains(':') {
            return Err(HttpErrorCode::HttpProtocolError);
        }
        let port: u16 = port_str
            .parse()
            .map_err(|_| HttpErrorCode::HttpProtocolError)?;
        if port == 0 {
            return Err(HttpErrorCode::HttpProtocolError);
        }
        Ok((host.to_owned(), port))
    } else {
        Ok((auth.to_owned(), default_port))
    }
}

const MAX_INFORMATIONAL_RESPONSES: usize = 8;

/// Encodes `body` using HTTP/1.1 `Transfer-Encoding: chunked`.
pub fn encode_http_chunked(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 32);
    if !body.is_empty() {
        let _ = write!(&mut out, "{:x}\r\n", body.len());
        out.extend_from_slice(body);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"0\r\n\r\n");
    out
}

fn is_prohibited_trailer_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "content-length"
            | "transfer-encoding"
            | "host"
            | "trailer"
            | "connection"
            | "te"
            | "upgrade"
            | "keep-alive"
            | "proxy-connection"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "authorization"
            | "www-authenticate"
            | "cookie"
            | "set-cookie"
            | "age"
            | "cache-control"
            | "expires"
            | "date"
            | "location"
            | "retry-after"
            | "vary"
            | "warning"
            | "content-encoding"
            | "content-type"
            | "content-range"
            | "range"
            | "if-match"
            | "if-none-match"
            | "if-modified-since"
            | "if-unmodified-since"
            | "if-range"
            | "max-forwards"
            | "expect"
            | "from"
            | "pragma"
    )
}

pub(crate) fn validate_trailer_fields(
    trailers: &[(String, Vec<u8>)],
) -> std::result::Result<(), HttpErrorCode> {
    for (k, v) in trailers {
        if !is_valid_http_header_name(k)
            || !is_valid_http_header_value(v)
            || is_prohibited_trailer_name(k)
        {
            return Err(HttpErrorCode::HttpProtocolError);
        }
    }
    Ok(())
}

fn encode_http_chunked_with_trailers(
    body: &[u8],
    trailers: &[(String, Vec<u8>)],
) -> std::result::Result<Vec<u8>, HttpErrorCode> {
    validate_trailer_fields(trailers)?;
    let mut out = Vec::with_capacity(body.len() + 64);
    if !body.is_empty() {
        let _ = write!(&mut out, "{:x}\r\n", body.len());
        out.extend_from_slice(body);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"0\r\n");
    for (k, v) in trailers {
        out.extend_from_slice(k.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(v);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"\r\n");
    Ok(out)
}

/// Internal buffered reader allowing strict head/body framing over a `TcpStream` or test slice.
struct BoundedReader<R: Read> {
    inner: R,
    buf: Vec<u8>,
    pos: usize,
}

impl<R: Read> BoundedReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            buf: Vec::new(),
            pos: 0,
        }
    }

    fn available(&self) -> &[u8] {
        &self.buf[self.pos..]
    }

    fn consume(&mut self, n: usize) {
        self.pos += n;
        if self.pos >= self.buf.len() {
            self.buf.clear();
            self.pos = 0;
        }
    }

    fn fill_more(&mut self, max_extra: usize) -> io::Result<usize> {
        if self.pos > 0 && (self.pos >= 4096 || self.pos.saturating_mul(2) >= self.buf.len()) {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
        let mut tmp = [0u8; 4096];
        let want = tmp.len().min(max_extra.max(1));
        loop {
            match self.inner.read(&mut tmp[..want]) {
                Ok(n) => {
                    self.buf.extend_from_slice(&tmp[..n]);
                    return Ok(n);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
    }

    /// Reads until `\r\n\r\n` strictly bounded by `max_bytes`.
    fn read_head(&mut self, max_bytes: usize) -> std::result::Result<Vec<u8>, HttpErrorCode> {
        loop {
            if let Some(idx) = find_double_crlf(self.available()) {
                if idx > max_bytes {
                    return Err(HttpErrorCode::HttpResponseHeaderSectionSize(Some(
                        max_bytes as u32,
                    )));
                }
                let end = idx + 4;
                let head = self.available()[..end].to_vec();
                self.consume(end);
                return Ok(head);
            }
            if self.available().len() > max_bytes {
                return Err(HttpErrorCode::HttpResponseHeaderSectionSize(Some(
                    max_bytes as u32,
                )));
            }
            let remaining = max_bytes.saturating_sub(self.available().len()) + 4;
            let n = self.fill_more(remaining).map_err(io_err_to_http_error)?;
            if n == 0 {
                return Err(HttpErrorCode::HttpResponseIncomplete);
            }
            if self.available().len() > max_bytes + 4 {
                return Err(HttpErrorCode::HttpResponseHeaderSectionSize(Some(
                    max_bytes as u32,
                )));
            }
        }
    }

    /// Reads a single `\r\n`-terminated line strictly bounded by `max_len`.
    fn read_crlf_line(&mut self, max_len: usize) -> std::result::Result<Vec<u8>, HttpErrorCode> {
        loop {
            if let Some(idx) = find_crlf(self.available()) {
                if idx > max_len {
                    return Err(HttpErrorCode::HttpProtocolError);
                }
                let line = self.available()[..idx].to_vec();
                self.consume(idx + 2);
                return Ok(line);
            }
            if self.available().len() > max_len + 2 {
                return Err(HttpErrorCode::HttpProtocolError);
            }
            let n = self.fill_more(max_len + 2).map_err(io_err_to_http_error)?;
            if n == 0 {
                return Err(HttpErrorCode::HttpResponseIncomplete);
            }
        }
    }

    fn read_exact_bounded(&mut self, len: usize) -> std::result::Result<Vec<u8>, HttpErrorCode> {
        let mut out = Vec::with_capacity(len.min(64 * 1024));
        while out.len() < len {
            let avail = self.available();
            if !avail.is_empty() {
                let take = avail.len().min(len - out.len());
                out.extend_from_slice(&avail[..take]);
                self.consume(take);
                continue;
            }
            let n = self
                .fill_more(len - out.len())
                .map_err(io_err_to_http_error)?;
            if n == 0 {
                return Err(HttpErrorCode::HttpResponseIncomplete);
            }
        }
        Ok(out)
    }

    fn read_to_eof_bounded(
        &mut self,
        max_bytes: usize,
    ) -> std::result::Result<Vec<u8>, HttpErrorCode> {
        let mut out = Vec::new();
        loop {
            let avail = self.available();
            if !avail.is_empty() {
                if out.len().saturating_add(avail.len()) > max_bytes {
                    return Err(HttpErrorCode::HttpResponseBodySize(Some(max_bytes as u64)));
                }
                out.extend_from_slice(avail);
                let n = avail.len();
                self.consume(n);
            }
            let n = self.fill_more(4096).map_err(io_err_to_http_error)?;
            if n == 0 {
                return Ok(out);
            }
        }
    }

    fn read_chunked_bounded(
        &mut self,
        max_body_bytes: usize,
        max_headers: usize,
        max_header_bytes: usize,
    ) -> std::result::Result<(Vec<u8>, HeaderList), HttpErrorCode> {
        let mut body = Vec::new();
        loop {
            let size_line = self.read_crlf_line(1024)?;
            let size_str =
                std::str::from_utf8(&size_line).map_err(|_| HttpErrorCode::HttpProtocolError)?;
            let hex_part = size_str
                .split_once(';')
                .map(|(h, _)| h)
                .unwrap_or(size_str)
                .trim();
            if hex_part.is_empty() || !hex_part.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(HttpErrorCode::HttpProtocolError);
            }
            let chunk_size = usize::from_str_radix(hex_part, 16)
                .map_err(|_| HttpErrorCode::HttpProtocolError)?;
            if chunk_size == 0 {
                // Read optional trailer section terminated by empty line.
                let mut trailers = Vec::new();
                let mut trailer_bytes = 0usize;
                loop {
                    let line = self.read_crlf_line(max_header_bytes)?;
                    if line.is_empty() {
                        break;
                    }
                    trailer_bytes = trailer_bytes.saturating_add(line.len());
                    if trailers.len() >= max_headers || trailer_bytes > max_header_bytes {
                        return Err(HttpErrorCode::HttpResponseTrailerSectionSize(Some(
                            max_header_bytes as u32,
                        )));
                    }
                    let (k, v) = parse_header_line(&line)?;
                    trailers.push((k, v));
                }
                return Ok((body, trailers));
            }
            if body.len().saturating_add(chunk_size) > max_body_bytes {
                return Err(HttpErrorCode::HttpResponseBodySize(Some(
                    max_body_bytes as u64,
                )));
            }
            let chunk = self.read_exact_bounded(chunk_size)?;
            let crlf = self.read_exact_bounded(2)?;
            if crlf != b"\r\n" {
                return Err(HttpErrorCode::HttpProtocolError);
            }
            body.extend_from_slice(&chunk);
        }
    }
}

fn find_crlf(bytes: &[u8]) -> Option<usize> {
    bytes.windows(2).position(|w| w == b"\r\n")
}

fn find_double_crlf(bytes: &[u8]) -> Option<usize> {
    bytes.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_header_line(line: &[u8]) -> std::result::Result<(String, Vec<u8>), HttpErrorCode> {
    let Some(colon) = line.iter().position(|&b| b == b':') else {
        return Err(HttpErrorCode::HttpProtocolError);
    };
    let name_bytes = &line[..colon];
    let name = std::str::from_utf8(name_bytes).map_err(|_| HttpErrorCode::HttpProtocolError)?;
    if !is_valid_http_header_name(name) {
        return Err(HttpErrorCode::HttpProtocolError);
    }
    let mut val = &line[colon + 1..];
    while let Some(&first) = val.first() {
        if first == b' ' || first == b'\t' {
            val = &val[1..];
        } else {
            break;
        }
    }
    while let Some(&last) = val.last() {
        if last == b' ' || last == b'\t' {
            val = &val[..val.len() - 1];
        } else {
            break;
        }
    }
    if !is_valid_http_header_value(val) {
        return Err(HttpErrorCode::HttpProtocolError);
    }
    Ok((name.to_ascii_lowercase(), val.to_vec()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BodyFraming {
    None,
    ContentLength(usize),
    Chunked,
}

fn parse_headers_and_framing(
    lines: &[&[u8]],
    max_headers: usize,
    max_header_bytes: usize,
) -> std::result::Result<(HeaderList, BodyFraming), HttpErrorCode> {
    if lines.len() > max_headers {
        return Err(HttpErrorCode::HttpResponseHeaderSectionSize(Some(
            max_header_bytes as u32,
        )));
    }
    let mut headers = Vec::with_capacity(lines.len());
    let mut total_bytes = 0usize;
    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;

    for &line in lines {
        total_bytes = total_bytes.saturating_add(line.len());
        if total_bytes > max_header_bytes {
            return Err(HttpErrorCode::HttpResponseHeaderSectionSize(Some(
                max_header_bytes as u32,
            )));
        }
        let (name, val) = parse_header_line(line)?;
        if name == "content-length" {
            let s = std::str::from_utf8(&val).map_err(|_| HttpErrorCode::HttpProtocolError)?;
            if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
                return Err(HttpErrorCode::HttpProtocolError);
            }
            let parsed: usize = s.parse().map_err(|_| HttpErrorCode::HttpProtocolError)?;
            if let Some(prev) = content_length
                && prev != parsed
            {
                return Err(HttpErrorCode::HttpProtocolError);
            }
            content_length = Some(parsed);
        } else if name == "transfer-encoding" {
            let s = std::str::from_utf8(&val).map_err(|_| HttpErrorCode::HttpProtocolError)?;
            if s.eq_ignore_ascii_case("chunked") {
                is_chunked = true;
            } else {
                return Err(HttpErrorCode::HttpResponseTransferCoding(Some(
                    s.to_owned(),
                )));
            }
        }
        headers.push((name, val));
    }

    // Strict RFC 9112 smuggling rejection: never accept both Transfer-Encoding and Content-Length.
    if is_chunked && content_length.is_some() {
        return Err(HttpErrorCode::HttpProtocolError);
    }

    let framing = if is_chunked {
        BodyFraming::Chunked
    } else if let Some(len) = content_length {
        BodyFraming::ContentLength(len)
    } else {
        BodyFraming::None
    };

    Ok((headers, framing))
}

fn split_crlf_lines(head_without_term: &[u8]) -> std::result::Result<Vec<&[u8]>, HttpErrorCode> {
    let mut lines = Vec::new();
    let mut start = 0usize;
    while start < head_without_term.len() {
        if let Some(rel) = find_crlf(&head_without_term[start..]) {
            let line = &head_without_term[start..start + rel];
            if line.contains(&b'\r') || line.contains(&b'\n') {
                return Err(HttpErrorCode::HttpProtocolError);
            }
            lines.push(line);
            start += rel + 2;
        } else {
            let line = &head_without_term[start..];
            if line.contains(&b'\r') || line.contains(&b'\n') {
                return Err(HttpErrorCode::HttpProtocolError);
            }
            lines.push(line);
            break;
        }
    }
    Ok(lines)
}

pub(crate) fn connection_header_tokens(headers: &[(String, Vec<u8>)]) -> (bool, bool) {
    let mut has_close = false;
    let mut has_keep_alive = false;
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("connection")
            && let Ok(s) = std::str::from_utf8(v)
        {
            for token in s.split(',') {
                let tok = token.trim();
                if tok.eq_ignore_ascii_case("close") {
                    has_close = true;
                } else if tok.eq_ignore_ascii_case("keep-alive") {
                    has_keep_alive = true;
                }
            }
        }
    }
    (has_close, has_keep_alive)
}

fn is_keep_alive_version(version: &str, has_close: bool, has_keep_alive: bool) -> bool {
    if has_close {
        false
    } else if version == "HTTP/1.1" {
        true
    } else if version == "HTTP/1.0" {
        has_keep_alive
    } else {
        false
    }
}

struct ParsedHttpResponse {
    response: HttpResponse,
    trailers: Option<HeaderList>,
    keep_alive: bool,
}

fn parse_http1_response_detailed<R: Read>(
    reader: R,
    request_method: &str,
    max_headers: usize,
    max_header_bytes: usize,
    max_body_bytes: usize,
) -> std::result::Result<ParsedHttpResponse, HttpErrorCode> {
    let mut br = BoundedReader::new(reader);
    let mut info_count = 0usize;
    let (version, status, headers, framing) = loop {
        let head = br.read_head(max_header_bytes)?;
        let head_body = &head[..head.len() - 4];
        let lines = split_crlf_lines(head_body)?;
        let Some((&status_line, header_lines)) = lines.split_first() else {
            return Err(HttpErrorCode::HttpProtocolError);
        };
        let status_str =
            std::str::from_utf8(status_line).map_err(|_| HttpErrorCode::HttpProtocolError)?;
        let mut parts = status_str.splitn(3, ' ');
        let version = parts.next().ok_or(HttpErrorCode::HttpProtocolError)?;
        if version != "HTTP/1.1" && version != "HTTP/1.0" {
            return Err(HttpErrorCode::HttpProtocolError);
        }
        let code_str = parts.next().ok_or(HttpErrorCode::HttpProtocolError)?;
        if code_str.len() != 3 || !code_str.bytes().all(|b| b.is_ascii_digit()) {
            return Err(HttpErrorCode::HttpProtocolError);
        }
        let status: u16 = code_str
            .parse()
            .map_err(|_| HttpErrorCode::HttpProtocolError)?;
        if !(100..=599).contains(&status) {
            return Err(HttpErrorCode::HttpProtocolError);
        }

        let (headers, framing) =
            parse_headers_and_framing(header_lines, max_headers, max_header_bytes)?;

        if (100..200).contains(&status) {
            if status == 101 {
                return Err(HttpErrorCode::HttpUpgradeFailed);
            }
            info_count += 1;
            if info_count > MAX_INFORMATIONAL_RESPONSES {
                return Err(HttpErrorCode::HttpProtocolError);
            }
            continue;
        }
        break (version.to_owned(), status, headers, framing);
    };

    // RFC 9110 §9.1: HTTP method tokens are case-sensitive.
    // RFC 9112 §6.3: Any response to HEAD, any 2xx response to CONNECT (tunnel establishment),
    // and any 204/304 response has no HTTP message body.
    let request_method_is_head = request_method == "HEAD";
    let request_method_is_connect = request_method == "CONNECT";
    let is_connect_2xx = request_method_is_connect && (200..300).contains(&status);
    let no_body_status = request_method_is_head || is_connect_2xx || status == 204 || status == 304;
    let mut explicit_framing = no_body_status;
    let (body, trailers) = if no_body_status {
        (Vec::new(), None)
    } else {
        match framing {
            BodyFraming::Chunked => {
                explicit_framing = true;
                let (b, tr) =
                    br.read_chunked_bounded(max_body_bytes, max_headers, max_header_bytes)?;
                let tr_opt = if tr.is_empty() { None } else { Some(tr) };
                (b, tr_opt)
            }
            BodyFraming::ContentLength(len) => {
                explicit_framing = true;
                if len > max_body_bytes {
                    return Err(HttpErrorCode::HttpResponseBodySize(Some(
                        max_body_bytes as u64,
                    )));
                }
                (br.read_exact_bounded(len)?, None)
            }
            BodyFraming::None => (br.read_to_eof_bounded(max_body_bytes)?, None),
        }
    };

    let (has_close, has_keep_alive) = connection_header_tokens(&headers);
    // Never mark a CONNECT connection reusable/keep-alive (a 2xx CONNECT establishes an opaque
    // tunnel rather than an idle HTTP/1.1 connection).
    let keep_alive = !request_method_is_connect
        && explicit_framing
        && br.available().is_empty()
        && is_keep_alive_version(&version, has_close, has_keep_alive);

    Ok(ParsedHttpResponse {
        response: HttpResponse {
            status,
            headers,
            body,
        },
        trailers,
        keep_alive,
    })
}

/// Parses a strict HTTP/1.1 response from `reader`, skipping intermediate `1xx` informational
/// responses (while rejecting `101 Switching Protocols`) until a final `200..=599` status arrives.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn parse_http1_response<R: Read>(
    reader: R,
    request_method_is_head: bool,
    max_headers: usize,
    max_header_bytes: usize,
    max_body_bytes: usize,
) -> HttpResponseOutcome {
    let method = if request_method_is_head {
        "HEAD"
    } else {
        "GET"
    };
    let parsed = parse_http1_response_detailed(
        reader,
        method,
        max_headers,
        max_header_bytes,
        max_body_bytes,
    )?;
    Ok((parsed.response, parsed.trailers))
}

/// Parses a strict HTTP/1.1 request and optional chunked trailers from `reader`.
#[allow(dead_code)]
pub(crate) fn parse_http1_request<R: Read>(
    reader: R,
    max_headers: usize,
    max_header_bytes: usize,
    max_body_bytes: usize,
) -> std::result::Result<(HttpRequest, Option<HeaderList>), HttpErrorCode> {
    let mut br = BoundedReader::new(reader);
    let head = br.read_head(max_header_bytes)?;
    let head_body = &head[..head.len() - 4];
    let lines = split_crlf_lines(head_body)?;
    let Some((&req_line, header_lines)) = lines.split_first() else {
        return Err(HttpErrorCode::HttpProtocolError);
    };
    let req_str = std::str::from_utf8(req_line).map_err(|_| HttpErrorCode::HttpProtocolError)?;
    let mut parts = req_str.split(' ');
    let method = parts.next().ok_or(HttpErrorCode::HttpProtocolError)?;
    let target = parts.next().ok_or(HttpErrorCode::HttpProtocolError)?;
    let version = parts.next().ok_or(HttpErrorCode::HttpProtocolError)?;
    if parts.next().is_some() {
        return Err(HttpErrorCode::HttpProtocolError);
    }
    if !is_valid_http_header_name(method)
        || !is_valid_request_target(target)
        || (version != "HTTP/1.1" && version != "HTTP/1.0")
    {
        return Err(HttpErrorCode::HttpProtocolError);
    }

    let (headers, framing) =
        parse_headers_and_framing(header_lines, max_headers, max_header_bytes)?;

    // RFC 9112 §3.2: An HTTP/1.1 server MUST respond with 400 Bad Request to any request that
    // lacks a `Host` header field or contains more than one `Host` header field.
    let mut host_iter = headers.iter().filter(|(k, _)| k == "host");
    let first_host = host_iter.next();
    if host_iter.next().is_some() {
        return Err(HttpErrorCode::HttpProtocolError);
    }
    let authority = match first_host {
        Some((_, raw_val)) => {
            let host_str =
                std::str::from_utf8(raw_val).map_err(|_| HttpErrorCode::HttpProtocolError)?;
            let _ = parse_authority(host_str, 80)?;
            host_str.to_owned()
        }
        None if version == "HTTP/1.1" => {
            return Err(HttpErrorCode::HttpProtocolError);
        }
        None => "localhost".to_owned(),
    };

    let (body, trailers) = match framing {
        BodyFraming::Chunked => {
            let (b, tr) = br.read_chunked_bounded(max_body_bytes, max_headers, max_header_bytes)?;
            let tr_opt = if tr.is_empty() { None } else { Some(tr) };
            (b, tr_opt)
        }
        BodyFraming::ContentLength(len) => {
            if len > max_body_bytes {
                return Err(HttpErrorCode::HttpRequestBodySize(Some(
                    max_body_bytes as u64,
                )));
            }
            (br.read_exact_bounded(len)?, None)
        }
        BodyFraming::None => (Vec::new(), None),
    };

    Ok((
        HttpRequest {
            method: method.to_owned(),
            scheme: "http".into(),
            authority,
            path_with_query: target.to_owned(),
            headers,
            body,
        },
        trailers,
    ))
}

/// Serializes an outbound HTTP/1.1 request, re-checking for CRLF injection and conflicting framing.
pub(crate) fn serialize_http1_request(
    method: &str,
    path_with_query: &str,
    authority: &str,
    headers: &[(String, Vec<u8>)],
    body: &[u8],
    trailers: Option<&[(String, Vec<u8>)]>,
) -> std::result::Result<Vec<u8>, HttpErrorCode> {
    if !is_valid_http_header_name(method)
        || !is_valid_request_target(path_with_query)
        || !is_valid_authority(authority)
    {
        return Err(HttpErrorCode::HttpProtocolError);
    }
    let mut has_host = false;
    let mut has_connection = false;
    let mut has_cl = false;
    let mut has_te = false;
    for (k, v) in headers {
        if !is_valid_http_header_name(k) || !is_valid_http_header_value(v) {
            return Err(HttpErrorCode::HttpProtocolError);
        }
        if k.eq_ignore_ascii_case("host") {
            has_host = true;
        } else if k.eq_ignore_ascii_case("connection") {
            has_connection = true;
        } else if k.eq_ignore_ascii_case("content-length") {
            has_cl = true;
        } else if k.eq_ignore_ascii_case("transfer-encoding") {
            has_te = true;
        }
    }
    if has_cl && has_te {
        return Err(HttpErrorCode::HttpProtocolError);
    }

    let send_trailers = trailers.filter(|t| !t.is_empty());
    let mut out = Vec::with_capacity(256 + body.len());
    let _ = write!(&mut out, "{method} {path_with_query} HTTP/1.1\r\n");
    if !has_host {
        let _ = write!(&mut out, "host: {authority}\r\n");
    }
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("content-length") || k.eq_ignore_ascii_case("transfer-encoding") {
            continue;
        }
        out.extend_from_slice(k.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(v);
        out.extend_from_slice(b"\r\n");
    }
    if send_trailers.is_some() {
        out.extend_from_slice(b"transfer-encoding: chunked\r\n");
    } else if !body.is_empty() || has_cl {
        let _ = write!(&mut out, "content-length: {}\r\n", body.len());
    }
    if !has_connection && method != "CONNECT" {
        out.extend_from_slice(b"connection: keep-alive\r\n");
    }
    out.extend_from_slice(b"\r\n");
    if let Some(tr) = send_trailers {
        let chunked = encode_http_chunked_with_trailers(body, tr)?;
        out.extend_from_slice(&chunked);
    } else {
        out.extend_from_slice(body);
    }
    Ok(out)
}

/// Serializes an HTTP/1.1 final response, enforcing RFC 9110/9112 body and framing rules (`204`,
/// `304`, case-sensitive `HEAD`, no lone `1xx` final status, no chunked encoding on HTTP/1.0),
/// header syntax safety, and optional chunked trailers.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn serialize_http1_response(
    request_method: &str,
    resp: &HttpResponse,
    trailers: Option<&[(String, Vec<u8>)]>,
) -> std::result::Result<Vec<u8>, HttpErrorCode> {
    serialize_http1_response_with_options(request_method, resp, trailers, false, false)
}

pub(crate) fn serialize_http1_response_with_options(
    request_method: &str,
    resp: &HttpResponse,
    trailers: Option<&[(String, Vec<u8>)]>,
    keep_alive: bool,
    is_http_1_0: bool,
) -> std::result::Result<Vec<u8>, HttpErrorCode> {
    // Reject invalid status codes and lone 1xx informational responses in a single-response
    // HTTP server so clients never desynchronize waiting for a final response.
    if !(200..=599).contains(&resp.status) {
        return Err(HttpErrorCode::HttpProtocolError);
    }
    // RFC 9110 §9.1: HTTP method tokens are strictly case-sensitive.
    let is_head = request_method == "HEAD";
    let is_204 = resp.status == 204;
    let is_304 = resp.status == 304;
    let effective_keep_alive = keep_alive && !is_http_1_0;

    let reason = status_reason(resp.status);
    let mut out = Vec::with_capacity(128 + resp.body.len());
    let _ = write!(&mut out, "HTTP/1.1 {} {reason}\r\n", resp.status);
    let mut explicit_content_length: Option<&[u8]> = None;
    for (k, v) in &resp.headers {
        if !is_valid_http_header_name(k) || !is_valid_http_header_value(v) {
            return Err(HttpErrorCode::HttpProtocolError);
        }
        if k.eq_ignore_ascii_case("content-length") {
            if !v.is_empty() && v.iter().all(u8::is_ascii_digit) {
                explicit_content_length = Some(v.as_slice());
            }
            continue;
        }
        if k.eq_ignore_ascii_case("transfer-encoding") || k.eq_ignore_ascii_case("connection") {
            continue;
        }
        out.extend_from_slice(k.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(v);
        out.extend_from_slice(b"\r\n");
    }

    let conn_hdr: &[u8] = if effective_keep_alive {
        b"connection: keep-alive\r\n"
    } else {
        b"connection: close\r\n"
    };

    if let Some(tr) = trailers {
        validate_trailer_fields(tr)?;
    }

    // RFC 9112 §6.1: Never send Transfer-Encoding: chunked in a response to an HTTP/1.0 request
    // (even when the handler attached trailers — emit Content-Length framing and close).
    let send_trailers = if is_http_1_0 {
        None
    } else {
        trailers.filter(|t| !t.is_empty())
    };
    if is_204 {
        // RFC 9110 §15.3.5: 204 MUST NOT contain Content-Length, Transfer-Encoding, or body.
        out.extend_from_slice(conn_hdr);
        out.extend_from_slice(b"\r\n");
    } else if is_304 {
        // RFC 9110 §15.4.5: 304 MUST NOT contain a message body; preserve explicit Content-Length
        // if supplied by handler without synthesizing a body.
        if let Some(cl) = explicit_content_length {
            out.extend_from_slice(b"content-length: ");
            out.extend_from_slice(cl);
            out.extend_from_slice(b"\r\n");
        }
        out.extend_from_slice(conn_hdr);
        out.extend_from_slice(b"\r\n");
    } else if is_head {
        // RFC 9110 §9.3.2: HEAD MUST NOT transmit a response body, while Content-Length may reflect
        // the representation size.
        if let Some(cl) = explicit_content_length {
            out.extend_from_slice(b"content-length: ");
            out.extend_from_slice(cl);
            out.extend_from_slice(b"\r\n");
        } else {
            let _ = write!(&mut out, "content-length: {}\r\n", resp.body.len());
        }
        out.extend_from_slice(conn_hdr);
        out.extend_from_slice(b"\r\n");
    } else if let Some(tr) = send_trailers {
        out.extend_from_slice(b"transfer-encoding: chunked\r\n");
        out.extend_from_slice(conn_hdr);
        out.extend_from_slice(b"\r\n");
        let chunked = encode_http_chunked_with_trailers(&resp.body, tr)?;
        out.extend_from_slice(&chunked);
    } else {
        let _ = write!(&mut out, "content-length: {}\r\n", resp.body.len());
        out.extend_from_slice(conn_hdr);
        out.extend_from_slice(b"\r\n");
        out.extend_from_slice(&resp.body);
    }
    Ok(out)
}

fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        417 => "Expectation Failed",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

// -----------------------------------------------------------------------------
// WASI HTTP 0.2.0 Types & Error Code (exact published `wasi-http v0.2.0` WIT)
// -----------------------------------------------------------------------------

/// Single canonical definition of all 39 `wasi:http/types@0.2.0` `variant error-code` cases.
/// Both [`http_error_code_type`] and [`HttpErrorCode::to_val`] derive directly from this enum so
/// registered WIT types and runtime discriminants can never drift.
#[repr(u32)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum HttpErrorCodeKind {
    DnsTimeout = 0,
    DnsError = 1,
    DestinationNotFound = 2,
    DestinationUnavailable = 3,
    DestinationIpProhibited = 4,
    DestinationIpUnroutable = 5,
    ConnectionRefused = 6,
    ConnectionTerminated = 7,
    ConnectionTimeout = 8,
    ConnectionReadTimeout = 9,
    ConnectionWriteTimeout = 10,
    ConnectionLimitReached = 11,
    TlsProtocolError = 12,
    TlsCertificateError = 13,
    TlsAlertReceived = 14,
    HttpRequestDenied = 15,
    HttpRequestLengthRequired = 16,
    HttpRequestBodySize = 17,
    HttpRequestMethodInvalid = 18,
    HttpRequestUriInvalid = 19,
    HttpRequestUriTooLong = 20,
    HttpRequestHeaderSectionSize = 21,
    HttpRequestHeaderSize = 22,
    HttpRequestTrailerSectionSize = 23,
    HttpRequestTrailerSize = 24,
    HttpResponseIncomplete = 25,
    HttpResponseHeaderSectionSize = 26,
    HttpResponseHeaderSize = 27,
    HttpResponseBodySize = 28,
    HttpResponseTrailerSectionSize = 29,
    HttpResponseTrailerSize = 30,
    HttpResponseTransferCoding = 31,
    HttpResponseContentCoding = 32,
    HttpResponseTimeout = 33,
    HttpUpgradeFailed = 34,
    HttpProtocolError = 35,
    LoopDetected = 36,
    ConfigurationError = 37,
    InternalError = 38,
}

impl HttpErrorCodeKind {
    const ALL: [Self; 39] = [
        Self::DnsTimeout,
        Self::DnsError,
        Self::DestinationNotFound,
        Self::DestinationUnavailable,
        Self::DestinationIpProhibited,
        Self::DestinationIpUnroutable,
        Self::ConnectionRefused,
        Self::ConnectionTerminated,
        Self::ConnectionTimeout,
        Self::ConnectionReadTimeout,
        Self::ConnectionWriteTimeout,
        Self::ConnectionLimitReached,
        Self::TlsProtocolError,
        Self::TlsCertificateError,
        Self::TlsAlertReceived,
        Self::HttpRequestDenied,
        Self::HttpRequestLengthRequired,
        Self::HttpRequestBodySize,
        Self::HttpRequestMethodInvalid,
        Self::HttpRequestUriInvalid,
        Self::HttpRequestUriTooLong,
        Self::HttpRequestHeaderSectionSize,
        Self::HttpRequestHeaderSize,
        Self::HttpRequestTrailerSectionSize,
        Self::HttpRequestTrailerSize,
        Self::HttpResponseIncomplete,
        Self::HttpResponseHeaderSectionSize,
        Self::HttpResponseHeaderSize,
        Self::HttpResponseBodySize,
        Self::HttpResponseTrailerSectionSize,
        Self::HttpResponseTrailerSize,
        Self::HttpResponseTransferCoding,
        Self::HttpResponseContentCoding,
        Self::HttpResponseTimeout,
        Self::HttpUpgradeFailed,
        Self::HttpProtocolError,
        Self::LoopDetected,
        Self::ConfigurationError,
        Self::InternalError,
    ];

    const fn discriminant(self) -> u32 {
        self as u32
    }

    const fn wit_name(self) -> &'static str {
        match self {
            Self::DnsTimeout => "DNS-timeout",
            Self::DnsError => "DNS-error",
            Self::DestinationNotFound => "destination-not-found",
            Self::DestinationUnavailable => "destination-unavailable",
            Self::DestinationIpProhibited => "destination-IP-prohibited",
            Self::DestinationIpUnroutable => "destination-IP-unroutable",
            Self::ConnectionRefused => "connection-refused",
            Self::ConnectionTerminated => "connection-terminated",
            Self::ConnectionTimeout => "connection-timeout",
            Self::ConnectionReadTimeout => "connection-read-timeout",
            Self::ConnectionWriteTimeout => "connection-write-timeout",
            Self::ConnectionLimitReached => "connection-limit-reached",
            Self::TlsProtocolError => "TLS-protocol-error",
            Self::TlsCertificateError => "TLS-certificate-error",
            Self::TlsAlertReceived => "TLS-alert-received",
            Self::HttpRequestDenied => "HTTP-request-denied",
            Self::HttpRequestLengthRequired => "HTTP-request-length-required",
            Self::HttpRequestBodySize => "HTTP-request-body-size",
            Self::HttpRequestMethodInvalid => "HTTP-request-method-invalid",
            Self::HttpRequestUriInvalid => "HTTP-request-URI-invalid",
            Self::HttpRequestUriTooLong => "HTTP-request-URI-too-long",
            Self::HttpRequestHeaderSectionSize => "HTTP-request-header-section-size",
            Self::HttpRequestHeaderSize => "HTTP-request-header-size",
            Self::HttpRequestTrailerSectionSize => "HTTP-request-trailer-section-size",
            Self::HttpRequestTrailerSize => "HTTP-request-trailer-size",
            Self::HttpResponseIncomplete => "HTTP-response-incomplete",
            Self::HttpResponseHeaderSectionSize => "HTTP-response-header-section-size",
            Self::HttpResponseHeaderSize => "HTTP-response-header-size",
            Self::HttpResponseBodySize => "HTTP-response-body-size",
            Self::HttpResponseTrailerSectionSize => "HTTP-response-trailer-section-size",
            Self::HttpResponseTrailerSize => "HTTP-response-trailer-size",
            Self::HttpResponseTransferCoding => "HTTP-response-transfer-coding",
            Self::HttpResponseContentCoding => "HTTP-response-content-coding",
            Self::HttpResponseTimeout => "HTTP-response-timeout",
            Self::HttpUpgradeFailed => "HTTP-upgrade-failed",
            Self::HttpProtocolError => "HTTP-protocol-error",
            Self::LoopDetected => "loop-detected",
            Self::ConfigurationError => "configuration-error",
            Self::InternalError => "internal-error",
        }
    }

    fn payload_type(self) -> Option<ValType> {
        match self {
            Self::DnsError => Some(dns_error_payload_type()),
            Self::TlsAlertReceived => Some(tls_alert_payload_type()),
            Self::HttpRequestBodySize | Self::HttpResponseBodySize => {
                Some(ValType::option(ValType::U64))
            }
            Self::HttpRequestHeaderSectionSize
            | Self::HttpRequestTrailerSectionSize
            | Self::HttpResponseHeaderSectionSize
            | Self::HttpResponseTrailerSectionSize => Some(ValType::option(ValType::U32)),
            Self::HttpRequestHeaderSize => Some(ValType::option(field_size_payload_type())),
            Self::HttpRequestTrailerSize
            | Self::HttpResponseHeaderSize
            | Self::HttpResponseTrailerSize => Some(field_size_payload_type()),
            Self::HttpResponseTransferCoding
            | Self::HttpResponseContentCoding
            | Self::InternalError => Some(ValType::option(ValType::String)),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub(crate) enum HttpErrorCode {
    DnsTimeout,
    DestinationNotFound,
    DestinationIpProhibited,
    ConnectionRefused,
    ConnectionTerminated,
    ConnectionTimeout,
    ConnectionReadTimeout,
    ConnectionWriteTimeout,
    ConnectionLimitReached,
    TlsProtocolError,
    TlsCertificateError,
    TlsAlertReceived {
        alert_id: Option<u8>,
        alert_message: Option<String>,
    },
    HttpRequestDenied,
    HttpRequestBodySize(Option<u64>),
    HttpRequestMethodInvalid,
    HttpRequestUriInvalid,
    HttpRequestUriTooLong,
    HttpResponseIncomplete,
    HttpResponseHeaderSectionSize(Option<u32>),
    HttpResponseBodySize(Option<u64>),
    HttpResponseTrailerSectionSize(Option<u32>),
    HttpResponseTransferCoding(Option<String>),
    HttpResponseTimeout,
    HttpUpgradeFailed,
    HttpProtocolError,
    ConfigurationError,
    InternalError(Option<String>),
}

impl HttpErrorCode {
    fn kind(&self) -> HttpErrorCodeKind {
        match self {
            Self::DnsTimeout => HttpErrorCodeKind::DnsTimeout,
            Self::DestinationNotFound => HttpErrorCodeKind::DestinationNotFound,
            Self::DestinationIpProhibited => HttpErrorCodeKind::DestinationIpProhibited,
            Self::ConnectionRefused => HttpErrorCodeKind::ConnectionRefused,
            Self::ConnectionTerminated => HttpErrorCodeKind::ConnectionTerminated,
            Self::ConnectionTimeout => HttpErrorCodeKind::ConnectionTimeout,
            Self::ConnectionReadTimeout => HttpErrorCodeKind::ConnectionReadTimeout,
            Self::ConnectionWriteTimeout => HttpErrorCodeKind::ConnectionWriteTimeout,
            Self::ConnectionLimitReached => HttpErrorCodeKind::ConnectionLimitReached,
            Self::TlsProtocolError => HttpErrorCodeKind::TlsProtocolError,
            Self::TlsCertificateError => HttpErrorCodeKind::TlsCertificateError,
            Self::TlsAlertReceived { .. } => HttpErrorCodeKind::TlsAlertReceived,
            Self::HttpRequestDenied => HttpErrorCodeKind::HttpRequestDenied,
            Self::HttpRequestBodySize(_) => HttpErrorCodeKind::HttpRequestBodySize,
            Self::HttpRequestMethodInvalid => HttpErrorCodeKind::HttpRequestMethodInvalid,
            Self::HttpRequestUriInvalid => HttpErrorCodeKind::HttpRequestUriInvalid,
            Self::HttpRequestUriTooLong => HttpErrorCodeKind::HttpRequestUriTooLong,
            Self::HttpResponseIncomplete => HttpErrorCodeKind::HttpResponseIncomplete,
            Self::HttpResponseHeaderSectionSize(_) => {
                HttpErrorCodeKind::HttpResponseHeaderSectionSize
            }
            Self::HttpResponseBodySize(_) => HttpErrorCodeKind::HttpResponseBodySize,
            Self::HttpResponseTrailerSectionSize(_) => {
                HttpErrorCodeKind::HttpResponseTrailerSectionSize
            }
            Self::HttpResponseTransferCoding(_) => HttpErrorCodeKind::HttpResponseTransferCoding,
            Self::HttpResponseTimeout => HttpErrorCodeKind::HttpResponseTimeout,
            Self::HttpUpgradeFailed => HttpErrorCodeKind::HttpUpgradeFailed,
            Self::HttpProtocolError => HttpErrorCodeKind::HttpProtocolError,
            Self::ConfigurationError => HttpErrorCodeKind::ConfigurationError,
            Self::InternalError(_) => HttpErrorCodeKind::InternalError,
        }
    }

    pub(crate) fn to_val(&self) -> ComponentVal {
        let kind = self.kind();
        let payload = match self {
            Self::TlsAlertReceived {
                alert_id,
                alert_message,
            } => Some(ComponentVal::Record(vec![
                (
                    "alert-id".into(),
                    match alert_id {
                        Some(id) => ComponentVal::some(ComponentVal::U8(*id)),
                        None => ComponentVal::none(),
                    },
                ),
                (
                    "alert-message".into(),
                    match alert_message {
                        Some(msg) => ComponentVal::some(ComponentVal::String(msg.clone())),
                        None => ComponentVal::none(),
                    },
                ),
            ])),
            Self::HttpRequestBodySize(n) | Self::HttpResponseBodySize(n) => Some(match n {
                Some(v) => ComponentVal::some(ComponentVal::U64(*v)),
                None => ComponentVal::none(),
            }),
            Self::HttpResponseHeaderSectionSize(n) | Self::HttpResponseTrailerSectionSize(n) => {
                Some(match n {
                    Some(v) => ComponentVal::some(ComponentVal::U32(*v)),
                    None => ComponentVal::none(),
                })
            }
            Self::HttpResponseTransferCoding(s) | Self::InternalError(s) => Some(match s {
                Some(v) => ComponentVal::some(ComponentVal::String(v.clone())),
                None => ComponentVal::none(),
            }),
            _ => None,
        };
        ComponentVal::variant(kind.discriminant(), kind.wit_name(), payload)
    }
}

#[cfg(feature = "tls")]
fn map_rustls_error(err: &rustls::Error) -> HttpErrorCode {
    match err {
        rustls::Error::InvalidCertificate(_) => HttpErrorCode::TlsCertificateError,
        rustls::Error::AlertReceived(alert) => HttpErrorCode::TlsAlertReceived {
            alert_id: Some(u8::from(*alert)),
            alert_message: Some(format!("{alert:?}")),
        },
        _ => HttpErrorCode::TlsProtocolError,
    }
}

fn io_err_to_http_error(err: io::Error) -> HttpErrorCode {
    #[cfg(feature = "tls")]
    if let Some(tls_err) = err
        .get_ref()
        .and_then(|e| e.downcast_ref::<rustls::Error>())
    {
        return map_rustls_error(tls_err);
    }
    match err.kind() {
        io::ErrorKind::ConnectionRefused => HttpErrorCode::ConnectionRefused,
        io::ErrorKind::ConnectionReset
        | io::ErrorKind::ConnectionAborted
        | io::ErrorKind::BrokenPipe => HttpErrorCode::ConnectionTerminated,
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => HttpErrorCode::ConnectionReadTimeout,
        io::ErrorKind::UnexpectedEof => HttpErrorCode::HttpResponseIncomplete,
        _ => HttpErrorCode::InternalError(Some(err.to_string())),
    }
}

fn dns_error_payload_type() -> ValType {
    ValType::Record(vec![
        ("rcode".into(), ValType::option(ValType::String)),
        ("info-code".into(), ValType::option(ValType::U16)),
    ])
}

fn tls_alert_payload_type() -> ValType {
    ValType::Record(vec![
        ("alert-id".into(), ValType::option(ValType::U8)),
        ("alert-message".into(), ValType::option(ValType::String)),
    ])
}

fn field_size_payload_type() -> ValType {
    ValType::Record(vec![
        ("field-name".into(), ValType::option(ValType::String)),
        ("field-size".into(), ValType::option(ValType::U32)),
    ])
}

pub(crate) fn http_error_code_type_ref() -> &'static ValType {
    static CACHED: std::sync::OnceLock<ValType> = std::sync::OnceLock::new();
    CACHED.get_or_init(|| {
        ValType::Variant(
            HttpErrorCodeKind::ALL
                .iter()
                .map(|&kind| VariantCase {
                    name: kind.wit_name().to_owned(),
                    ty: kind.payload_type(),
                })
                .collect(),
        )
    })
}

pub(crate) fn http_error_code_type() -> ValType {
    http_error_code_type_ref().clone()
}

fn http_method_type() -> ValType {
    ValType::Variant(vec![
        VariantCase {
            name: "get".into(),
            ty: None,
        },
        VariantCase {
            name: "head".into(),
            ty: None,
        },
        VariantCase {
            name: "post".into(),
            ty: None,
        },
        VariantCase {
            name: "put".into(),
            ty: None,
        },
        VariantCase {
            name: "delete".into(),
            ty: None,
        },
        VariantCase {
            name: "connect".into(),
            ty: None,
        },
        VariantCase {
            name: "options".into(),
            ty: None,
        },
        VariantCase {
            name: "trace".into(),
            ty: None,
        },
        VariantCase {
            name: "patch".into(),
            ty: None,
        },
        VariantCase {
            name: "other".into(),
            ty: Some(ValType::String),
        },
    ])
}

fn http_scheme_type() -> ValType {
    ValType::Variant(vec![
        VariantCase {
            name: "HTTP".into(),
            ty: None,
        },
        VariantCase {
            name: "HTTPS".into(),
            ty: None,
        },
        VariantCase {
            name: "other".into(),
            ty: Some(ValType::String),
        },
    ])
}

fn header_error_type() -> ValType {
    ValType::Variant(vec![
        VariantCase {
            name: "invalid-syntax".into(),
            ty: None,
        },
        VariantCase {
            name: "forbidden".into(),
            ty: None,
        },
        VariantCase {
            name: "immutable".into(),
            ty: None,
        },
    ])
}

fn method_str_to_val(method: &str) -> ComponentVal {
    match method {
        "GET" => ComponentVal::variant(0, "get", None),
        "HEAD" => ComponentVal::variant(1, "head", None),
        "POST" => ComponentVal::variant(2, "post", None),
        "PUT" => ComponentVal::variant(3, "put", None),
        "DELETE" => ComponentVal::variant(4, "delete", None),
        "CONNECT" => ComponentVal::variant(5, "connect", None),
        "OPTIONS" => ComponentVal::variant(6, "options", None),
        "TRACE" => ComponentVal::variant(7, "trace", None),
        "PATCH" => ComponentVal::variant(8, "patch", None),
        other => ComponentVal::variant(9, "other", Some(ComponentVal::String(other.to_owned()))),
    }
}

fn val_to_method_str(v: Option<&ComponentVal>) -> Result<String> {
    let Some(ComponentVal::Variant {
        discriminant,
        payload,
        ..
    }) = v
    else {
        return Err(component_err(ComponentError::canon(
            "expected http method variant",
        )));
    };
    Ok(match discriminant {
        0 => "GET".into(),
        1 => "HEAD".into(),
        2 => "POST".into(),
        3 => "PUT".into(),
        4 => "DELETE".into(),
        5 => "CONNECT".into(),
        6 => "OPTIONS".into(),
        7 => "TRACE".into(),
        8 => "PATCH".into(),
        9 => match payload.as_deref() {
            Some(ComponentVal::String(s)) => s.clone(),
            _ => {
                return Err(component_err(ComponentError::canon(
                    "expected string payload for method::other",
                )));
            }
        },
        _ => {
            return Err(component_err(ComponentError::canon(
                "invalid http method discriminant",
            )));
        }
    })
}

fn scheme_str_to_val(scheme: &str) -> ComponentVal {
    if scheme.eq_ignore_ascii_case("http") {
        ComponentVal::variant(0, "HTTP", None)
    } else if scheme.eq_ignore_ascii_case("https") {
        ComponentVal::variant(1, "HTTPS", None)
    } else {
        ComponentVal::variant(2, "other", Some(ComponentVal::String(scheme.to_owned())))
    }
}

fn val_to_scheme_str(v: Option<&ComponentVal>) -> Result<String> {
    let Some(ComponentVal::Variant {
        discriminant,
        payload,
        ..
    }) = v
    else {
        return Err(component_err(ComponentError::canon(
            "expected http scheme variant",
        )));
    };
    Ok(match discriminant {
        0 => "http".into(),
        1 => "https".into(),
        2 => match payload.as_deref() {
            Some(ComponentVal::String(s)) => s.clone(),
            _ => {
                return Err(component_err(ComponentError::canon(
                    "expected string payload for scheme::other",
                )));
            }
        },
        _ => {
            return Err(component_err(ComponentError::canon(
                "invalid http scheme discriminant",
            )));
        }
    })
}

// -----------------------------------------------------------------------------
// WASI HTTP Host Resource Payloads
// -----------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct HttpFields {
    entries: Vec<(String, Vec<u8>)>,
    immutable: bool,
    max_headers: usize,
    max_header_bytes: usize,
}

impl HttpFields {
    fn new(max_headers: usize, max_header_bytes: usize) -> Self {
        Self {
            entries: Vec::new(),
            immutable: false,
            max_headers,
            max_header_bytes,
        }
    }

    fn from_entries(
        entries: Vec<(String, Vec<u8>)>,
        immutable: bool,
        max_headers: usize,
        max_header_bytes: usize,
    ) -> std::result::Result<Self, u32> {
        let mut f = Self::new(max_headers, max_header_bytes);
        for (k, v) in entries {
            f.append(&k, v)?;
        }
        f.immutable = immutable;
        Ok(f)
    }

    fn total_bytes(&self) -> usize {
        self.entries.iter().map(|(k, v)| k.len() + v.len()).sum()
    }

    fn append(&mut self, name: &str, value: Vec<u8>) -> std::result::Result<(), u32> {
        if self.immutable {
            return Err(2); // immutable
        }
        if !is_valid_http_header_name(name) || !is_valid_http_header_value(&value) {
            return Err(0); // invalid-syntax
        }
        if self.entries.len() >= self.max_headers {
            return Err(1); // forbidden (limit)
        }
        if self.total_bytes().saturating_add(name.len() + value.len()) > self.max_header_bytes {
            return Err(1); // forbidden (limit)
        }
        self.entries.push((name.to_ascii_lowercase(), value));
        Ok(())
    }

    fn set(&mut self, name: &str, values: Vec<Vec<u8>>) -> std::result::Result<(), u32> {
        if self.immutable {
            return Err(2);
        }
        if !is_valid_http_header_name(name) {
            return Err(0);
        }
        for v in &values {
            if !is_valid_http_header_value(v) {
                return Err(0);
            }
        }
        let lower = name.to_ascii_lowercase();
        let kept_count = self.entries.iter().filter(|(k, _)| k != &lower).count();
        let kept_bytes: usize = self
            .entries
            .iter()
            .filter(|(k, _)| k != &lower)
            .map(|(k, v)| k.len() + v.len())
            .sum();
        let add_bytes: usize = values.iter().map(|v| lower.len() + v.len()).sum();
        if kept_count + values.len() > self.max_headers
            || kept_bytes.saturating_add(add_bytes) > self.max_header_bytes
        {
            return Err(1);
        }
        self.entries.retain(|(k, _)| k != &lower);
        for v in values {
            self.entries.push((lower.clone(), v));
        }
        Ok(())
    }

    fn delete(&mut self, name: &str) -> std::result::Result<(), u32> {
        if self.immutable {
            return Err(2);
        }
        if !is_valid_http_header_name(name) {
            return Err(0);
        }
        let lower = name.to_ascii_lowercase();
        self.entries.retain(|(k, _)| k != &lower);
        Ok(())
    }

    fn get(&self, name: &str) -> Vec<Vec<u8>> {
        let lower = name.to_ascii_lowercase();
        self.entries
            .iter()
            .filter(|(k, _)| k == &lower)
            .map(|(_, v)| v.clone())
            .collect()
    }

    fn has(&self, name: &str) -> bool {
        let lower = name.to_ascii_lowercase();
        self.entries.iter().any(|(k, _)| k == &lower)
    }

    fn clone_mutable(&self) -> Self {
        Self {
            entries: self.entries.clone(),
            immutable: false,
            max_headers: self.max_headers,
            max_header_bytes: self.max_header_bytes,
        }
    }

    fn clone_immutable(&self) -> Self {
        Self {
            entries: self.entries.clone(),
            immutable: true,
            max_headers: self.max_headers,
            max_header_bytes: self.max_header_bytes,
        }
    }
}

fn header_error_val(code: u32) -> ComponentVal {
    match code {
        0 => ComponentVal::variant(0, "invalid-syntax", None),
        1 => ComponentVal::variant(1, "forbidden", None),
        _ => ComponentVal::variant(2, "immutable", None),
    }
}

pub(crate) const STREAM_BODY_HIGH_WATER: usize = 64 * 1024;
const STREAM_IO_CHUNK_BYTES: usize = 64 * 1024;
const MAX_STREAM_BLOCKING_WRITE_ZEROES: u64 = 64 * 1024 * 1024;
pub(crate) const MAX_UNCONSUMED_DRAIN_BYTES: usize = 64 * 1024;

/// Host `wasi:io/error@0.2.0` payload produced by streaming HTTP body I/O operations.
struct HttpIoErrorResource {
    message: String,
    code: Option<HttpErrorCode>,
}

fn store_waker(slot: &mut Option<Waker>, waker: &Waker) {
    if slot.as_ref().is_none_or(|prev| !prev.will_wake(waker)) {
        *slot = Some(waker.clone());
    }
}

/// Shared wakeup cell bridging `response-outparam.set` and streaming HTTP output writes to the
/// connection's `DriveExchangeFuture` pump.
#[derive(Default)]
struct OutparamNotify {
    waker: Mutex<Option<Waker>>,
}

impl OutparamNotify {
    fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn set_waker(&self, waker: &Waker) {
        let mut g = self.waker.lock().unwrap_or_else(|e| e.into_inner());
        store_waker(&mut g, waker);
    }

    fn wake(&self) {
        let w = self.waker.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(w) = w {
            w.wake();
        }
    }
}

struct StreamingIncomingBodyInner {
    buf: VecDeque<u8>,
    eof: bool,
    discarding: bool,
    pump_backpressured: bool,
    trailers: Option<HeaderList>,
    trailers_taken: bool,
    error: Option<HttpErrorCode>,
    reader_waker: Option<Waker>,
    trailer_waker: Option<Waker>,
    pump_waker: Option<Waker>,
}

/// Bounded streaming channel delivering incoming HTTP/1.1 request body chunks & trailers from the
/// connection socket into the guest's `incoming-body` / `input-stream` / `future-trailers`.
pub(crate) struct StreamingIncomingBodyState {
    inner: Mutex<StreamingIncomingBodyInner>,
    cvar: Condvar,
}

impl StreamingIncomingBodyState {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(StreamingIncomingBodyInner {
                buf: VecDeque::new(),
                eof: false,
                discarding: false,
                pump_backpressured: false,
                trailers: None,
                trailers_taken: false,
                error: None,
                reader_waker: None,
                trailer_waker: None,
                pump_waker: None,
            }),
            cvar: Condvar::new(),
        })
    }

    pub(crate) fn set_pump_waker(&self, waker: &Waker) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        store_waker(&mut g.pump_waker, waker);
    }

    pub(crate) fn available_space(&self) -> usize {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.discarding {
            g.pump_backpressured = false;
            return STREAM_BODY_HIGH_WATER;
        }
        let avail = STREAM_BODY_HIGH_WATER.saturating_sub(g.buf.len());
        g.pump_backpressured = avail == 0;
        avail
    }

    fn start_discarding(&self) {
        let pump = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let was_discarding = g.discarding;
            g.discarding = true;
            g.buf.clear();
            if !was_discarding && g.pump_backpressured {
                g.pump_backpressured = false;
                g.pump_waker.take()
            } else {
                None
            }
        };
        if let Some(p) = pump {
            p.wake();
        }
    }

    fn push_bytes(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let waker = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.discarding {
                return;
            }
            g.buf.extend(bytes);
            self.cvar.notify_all();
            g.reader_waker.take()
        };
        if let Some(w) = waker {
            w.wake();
        }
    }

    pub(crate) fn finish_eof(&self, trailers: Option<HeaderList>) {
        let (r_waker, t_waker) = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.trailers = trailers;
            g.eof = true;
            g.pump_backpressured = false;
            self.cvar.notify_all();
            (g.reader_waker.take(), g.trailer_waker.take())
        };
        if let Some(w) = r_waker {
            w.wake();
        }
        if let Some(w) = t_waker {
            w.wake();
        }
    }

    pub(crate) fn fail(&self, err: HttpErrorCode) {
        let (r_waker, t_waker) = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.error.is_none() {
                g.error = Some(err);
            }
            g.pump_backpressured = false;
            self.cvar.notify_all();
            (g.reader_waker.take(), g.trailer_waker.take())
        };
        if let Some(w) = r_waker {
            w.wake();
        }
        if let Some(w) = t_waker {
            w.wake();
        }
    }

    fn is_read_ready(&self) -> bool {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        !g.buf.is_empty() || g.eof || g.error.is_some()
    }

    fn is_trailers_ready(&self) -> bool {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.eof || g.error.is_some()
    }

    fn register_reader_waker(&self, waker: &Waker) {
        let immediate = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !g.buf.is_empty() || g.eof || g.error.is_some() {
                true
            } else {
                store_waker(&mut g.reader_waker, waker);
                false
            }
        };
        if immediate {
            waker.wake_by_ref();
        }
    }

    fn register_trailer_waker(&self, waker: &Waker) {
        let immediate = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.eof || g.error.is_some() {
                true
            } else {
                store_waker(&mut g.trailer_waker, waker);
                false
            }
        };
        if immediate {
            waker.wake_by_ref();
        }
    }

    fn wait_read_blocking(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        while g.buf.is_empty() && !g.eof && g.error.is_none() {
            g = self.cvar.wait(g).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn wait_trailers_blocking(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        while !g.eof && g.error.is_none() {
            g = self.cvar.wait(g).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Non-blocking read attempt. Returns:
    /// - `Ok(Some(bytes))` when bytes were read (possibly empty only when `want == 0` or pending)
    /// - `Ok(None)` when clean EOF reached
    /// - `Err(code)` when wire/limit error occurred
    pub(crate) fn try_read(
        &self,
        want: usize,
    ) -> std::result::Result<Option<(Vec<u8>, bool)>, HttpErrorCode> {
        let (res, pump) = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !g.buf.is_empty() {
                if want == 0 {
                    (Ok(Some((Vec::new(), false))), None)
                } else {
                    let take = g.buf.len().min(want);
                    let mut out = Vec::with_capacity(take);
                    for _ in 0..take {
                        if let Some(b) = g.buf.pop_front() {
                            out.push(b);
                        }
                    }
                    let wake_pump = if g.pump_backpressured && g.buf.len() < STREAM_BODY_HIGH_WATER
                    {
                        g.pump_backpressured = false;
                        g.pump_waker.take()
                    } else {
                        None
                    };
                    (Ok(Some((out, false))), wake_pump)
                }
            } else if let Some(err) = g.error.clone() {
                (Err(err), None)
            } else if g.eof {
                (Ok(None), None)
            } else {
                (Ok(Some((Vec::new(), true))), None)
            }
        };
        if let Some(p) = pump {
            p.wake();
        }
        res
    }

    pub(crate) fn take_trailers(&self) -> TakeTrailersOutcome {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !g.eof && g.error.is_none() {
            return TakeTrailersOutcome::Pending;
        }
        if g.trailers_taken {
            return TakeTrailersOutcome::AlreadyTaken;
        }
        g.trailers_taken = true;
        if let Some(err) = g.error.clone() {
            TakeTrailersOutcome::Ready(Err(err))
        } else {
            TakeTrailersOutcome::Ready(Ok(g.trailers.take()))
        }
    }
}

pub(crate) enum TakeTrailersOutcome {
    Pending,
    AlreadyTaken,
    Ready(std::result::Result<Option<HeaderList>, HttpErrorCode>),
}

struct StreamingOutputInner {
    pending: VecDeque<u8>,
    max_bytes: usize,
    total_written: usize,
    flushed_bytes: usize,
    flush_target: usize,
    attached: bool,
    committed_fixed_length: bool,
    closed: bool,
    finished: bool,
    aborted: bool,
    trailers: Option<HeaderList>,
    error: Option<String>,
    writer_waker: Option<Waker>,
    pump_notify: Option<Arc<OutparamNotify>>,
}

/// Bounded streaming channel delivering outgoing HTTP response chunks & trailers from the guest's
/// `outgoing-response` / `outgoing-body` / `output-stream` directly to the connection socket pump.
struct StreamingOutputState {
    inner: Mutex<StreamingOutputInner>,
    cvar: Condvar,
}

#[derive(Debug)]
enum OutputWriteErr {
    Closed,
    Failed(String),
}

impl StreamingOutputState {
    fn new(max_bytes: usize) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(StreamingOutputInner {
                pending: VecDeque::new(),
                max_bytes,
                total_written: 0,
                flushed_bytes: 0,
                flush_target: 0,
                attached: false,
                committed_fixed_length: false,
                closed: false,
                finished: false,
                aborted: false,
                trailers: None,
                error: None,
                writer_waker: None,
                pump_notify: None,
            }),
            cvar: Condvar::new(),
        })
    }

    fn is_write_ready_locked(g: &StreamingOutputInner) -> bool {
        if g.closed || g.aborted || g.error.is_some() {
            return true;
        }
        if g.attached && g.flushed_bytes < g.flush_target {
            return false;
        }
        if g.total_written >= g.max_bytes {
            return true;
        }
        if g.attached {
            g.pending.len() < STREAM_BODY_HIGH_WATER
        } else {
            true
        }
    }

    fn attach_to_response(&self, notify: Arc<OutparamNotify>) {
        let waker = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.attached = true;
            g.pump_notify = Some(Arc::clone(&notify));
            self.cvar.notify_all();
            g.writer_waker.take()
        };
        notify.wake();
        if let Some(w) = waker {
            w.wake();
        }
    }

    fn set_committed_fixed_length(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.committed_fixed_length = true;
    }

    fn is_finished(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .finished
    }

    fn is_aborted(&self) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).aborted
    }

    fn is_write_ready(&self) -> bool {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::is_write_ready_locked(&g)
    }

    fn register_writer_waker(&self, waker: &Waker) {
        let immediate = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if Self::is_write_ready_locked(&g) {
                true
            } else {
                store_waker(&mut g.writer_waker, waker);
                false
            }
        };
        if immediate {
            waker.wake_by_ref();
        }
    }

    fn wait_write_blocking(&self) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        while !Self::is_write_ready_locked(&g) {
            g = self.cvar.wait(g).unwrap_or_else(|e| e.into_inner());
        }
    }

    fn check_write_permit(&self) -> std::result::Result<u64, OutputWriteErr> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.closed || g.aborted {
            return Err(OutputWriteErr::Closed);
        }
        if let Some(err) = g.error.clone() {
            return Err(OutputWriteErr::Failed(err));
        }
        if g.attached && g.flushed_bytes < g.flush_target {
            return Ok(0);
        }
        let rem_total = g.max_bytes.saturating_sub(g.total_written);
        if rem_total == 0 {
            return Err(OutputWriteErr::Failed(format!(
                "HTTP response body exceeded max_http_body_bytes ({})",
                g.max_bytes
            )));
        }
        let avail = if g.attached {
            STREAM_BODY_HIGH_WATER
                .saturating_sub(g.pending.len())
                .min(rem_total)
        } else {
            rem_total
        };
        Ok(avail.min(STREAM_IO_CHUNK_BYTES) as u64)
    }

    fn check_open_for_zero_splice(&self) -> std::result::Result<(), OutputWriteErr> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.closed || g.aborted {
            return Err(OutputWriteErr::Closed);
        }
        if let Some(err) = g.error.clone() {
            return Err(OutputWriteErr::Failed(err));
        }
        Ok(())
    }

    fn request_flush(&self) -> std::result::Result<(), OutputWriteErr> {
        let notify = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.closed || g.aborted {
                return Err(OutputWriteErr::Closed);
            }
            if let Some(err) = g.error.clone() {
                return Err(OutputWriteErr::Failed(err));
            }
            if g.attached && g.total_written > g.flush_target {
                g.flush_target = g.total_written;
                if g.flushed_bytes < g.flush_target {
                    g.pump_notify.clone()
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(n) = notify {
            n.wake();
        }
        Ok(())
    }

    fn push_nonblocking(&self, bytes: &[u8]) -> std::result::Result<(), OutputWriteErr> {
        let notify = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.closed || g.aborted {
                return Err(OutputWriteErr::Closed);
            }
            if let Some(err) = g.error.clone() {
                return Err(OutputWriteErr::Failed(err));
            }
            if g.total_written.saturating_add(bytes.len()) > g.max_bytes {
                return Err(OutputWriteErr::Failed(format!(
                    "HTTP response body exceeded max_http_body_bytes ({})",
                    g.max_bytes
                )));
            }
            if bytes.is_empty() {
                None
            } else {
                g.pending.extend(bytes);
                g.total_written = g.total_written.saturating_add(bytes.len());
                g.pump_notify.clone()
            }
        };
        if let Some(n) = notify {
            n.wake();
        }
        Ok(())
    }

    fn mark_finished(
        &self,
        trailers: Option<HeaderList>,
    ) -> std::result::Result<(), HttpErrorCode> {
        let (res, notify, waker) = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.committed_fixed_length && trailers.as_ref().is_some_and(|t| !t.is_empty()) {
                let transitioned = !g.finished && !g.aborted;
                if !g.finished {
                    g.aborted = true;
                    g.closed = true;
                }
                self.cvar.notify_all();
                let notify = if transitioned {
                    g.pump_notify.clone()
                } else {
                    None
                };
                (
                    Err(HttpErrorCode::HttpProtocolError),
                    notify,
                    g.writer_waker.take(),
                )
            } else if !g.finished && !g.aborted {
                g.trailers = trailers;
                g.finished = true;
                g.closed = true;
                self.cvar.notify_all();
                (Ok(()), g.pump_notify.clone(), g.writer_waker.take())
            } else {
                (Ok(()), None, None)
            }
        };
        if let Some(n) = notify {
            n.wake();
        }
        if let Some(w) = waker {
            w.wake();
        }
        res
    }

    fn mark_aborted_if_unfinished(&self) {
        let (notify, waker) = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !g.finished && !g.aborted {
                g.aborted = true;
                g.closed = true;
                self.cvar.notify_all();
                (g.pump_notify.clone(), g.writer_waker.take())
            } else {
                (None, None)
            }
        };
        if let Some(n) = notify {
            n.wake();
        }
        if let Some(w) = waker {
            w.wake();
        }
    }

    fn fail_closed(&self, reason: impl Into<String>) {
        let waker = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            g.closed = true;
            if g.error.is_none() {
                g.error = Some(reason.into());
            }
            self.cvar.notify_all();
            g.writer_waker.take()
        };
        if let Some(w) = waker {
            w.wake();
        }
    }

    fn drain_pending_chunk(&self, max_len: usize) -> Vec<u8> {
        let (out, waker) = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.pending.is_empty() || max_len == 0 {
                return Vec::new();
            }
            let take = g.pending.len().min(max_len);
            let mut out = Vec::with_capacity(take);
            for _ in 0..take {
                if let Some(b) = g.pending.pop_front() {
                    out.push(b);
                }
            }
            let waker = if Self::is_write_ready_locked(&g) {
                self.cvar.notify_all();
                g.writer_waker.take()
            } else {
                None
            };
            (out, waker)
        };
        if let Some(w) = waker {
            w.wake();
        }
        out
    }

    fn mark_flushed_up_to(&self, flushed: usize) {
        let waker = {
            let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            if flushed > g.flushed_bytes {
                g.flushed_bytes = flushed;
                if g.flushed_bytes >= g.flush_target {
                    self.cvar.notify_all();
                    g.writer_waker.take()
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(w) = waker {
            w.wake();
        }
    }

    fn pending_is_empty(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending
            .is_empty()
    }

    fn take_trailers(&self) -> Option<HeaderList> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .trailers
            .take()
    }

    fn has_trailers(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .trailers
            .as_ref()
            .is_some_and(|t| !t.is_empty())
    }

    fn take_all_buffered(&self) -> (Vec<u8>, Option<HeaderList>) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let data: Vec<u8> = g.pending.drain(..).collect();
        let trailers = g.trailers.take();
        (data, trailers)
    }
}

struct StreamingHttpInputStream {
    state: Arc<StreamingIncomingBodyState>,
}

struct StreamingHttpOutputStream {
    state: Arc<StreamingOutputState>,
    write_permit: u64,
}

enum IncomingBodySource {
    Buffered {
        data: Vec<u8>,
        trailers: Option<HeaderList>,
    },
    Streaming(Arc<StreamingIncomingBodyState>),
}

enum FutureTrailersSource {
    Buffered(Option<Option<HeaderList>>),
    Streaming(Arc<StreamingIncomingBodyState>),
}

struct HttpIncomingRequest {
    method: String,
    scheme: Option<String>,
    authority: Option<String>,
    path_with_query: Option<String>,
    headers: HttpFields,
    body: Option<IncomingBodySource>,
}

struct HttpIncomingBody {
    source: Option<IncomingBodySource>,
    trailers: Option<FutureTrailersSource>,
}

struct HttpFutureTrailers {
    source: FutureTrailersSource,
}

struct HttpOutgoingRequest {
    method: String,
    scheme: Option<String>,
    authority: Option<String>,
    path_with_query: Option<String>,
    headers: HttpFields,
    body_buf: Arc<Mutex<MemoryOutputStreamBuffer>>,
    body_notify: Arc<Condvar>,
    body_taken: bool,
}

struct HttpOutgoingResponse {
    status: u16,
    headers: HttpFields,
    body_buf: Arc<Mutex<MemoryOutputStreamBuffer>>,
    stream_out: Arc<StreamingOutputState>,
    body_taken: bool,
}

struct HttpOutgoingBody {
    buf: Arc<Mutex<MemoryOutputStreamBuffer>>,
    stream_out: Option<Arc<StreamingOutputState>>,
    notify: Arc<Condvar>,
    stream_taken: bool,
}

impl Drop for HttpOutgoingBody {
    fn drop(&mut self) {
        let mut g = self.buf.lock().unwrap_or_else(|e| e.into_inner());
        if !g.finished {
            g.aborted = true;
            g.closed = true;
            self.notify.notify_all();
        }
        drop(g);
        if let Some(so) = &self.stream_out {
            so.mark_aborted_if_unfinished();
        }
    }
}

struct HttpRequestOptions {
    connect_timeout_ns: Option<u64>,
    first_byte_timeout_ns: Option<u64>,
    between_bytes_timeout_ns: Option<u64>,
}

struct HttpResponseSlot {
    status: u16,
    headers: Vec<(String, Vec<u8>)>,
    body_buf: Arc<Mutex<MemoryOutputStreamBuffer>>,
    stream_out: Arc<StreamingOutputState>,
}

struct HttpResponseOutparam {
    slot: Arc<Mutex<Option<std::result::Result<HttpResponseSlot, String>>>>,
    notify: Option<Arc<OutparamNotify>>,
}

struct HttpIncomingResponse {
    status: u16,
    headers: HttpFields,
    body: Option<Vec<u8>>,
    trailers: Option<Vec<(String, Vec<u8>)>>,
}

struct InflightHttpGuard {
    active: Arc<AtomicUsize>,
}

impl Drop for InflightHttpGuard {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

enum HttpFutureKind {
    OutboundResponse {
        done: AtomicBool,
        result: Mutex<Option<HttpResponseOutcome>>,
        taken: AtomicBool,
        waker: Mutex<Option<Waker>>,
        cvar: Condvar,
    },
    IncomingBodyRead(Arc<StreamingIncomingBodyState>),
    IncomingBodyTrailers(Arc<StreamingIncomingBodyState>),
    OutgoingBodyWrite(Arc<StreamingOutputState>),
}

/// Shared async-aware state backing `future-incoming-response` and streaming HTTP pollables.
pub(crate) struct HttpFutureState {
    kind: HttpFutureKind,
}

impl HttpFutureState {
    fn new_outbound() -> Arc<Self> {
        Arc::new(Self {
            kind: HttpFutureKind::OutboundResponse {
                done: AtomicBool::new(false),
                result: Mutex::new(None),
                taken: AtomicBool::new(false),
                waker: Mutex::new(None),
                cvar: Condvar::new(),
            },
        })
    }

    fn for_stream_input(state: Arc<StreamingIncomingBodyState>) -> Arc<Self> {
        Arc::new(Self {
            kind: HttpFutureKind::IncomingBodyRead(state),
        })
    }

    fn for_stream_trailers(state: Arc<StreamingIncomingBodyState>) -> Arc<Self> {
        Arc::new(Self {
            kind: HttpFutureKind::IncomingBodyTrailers(state),
        })
    }

    fn for_stream_output(state: Arc<StreamingOutputState>) -> Arc<Self> {
        Arc::new(Self {
            kind: HttpFutureKind::OutgoingBodyWrite(state),
        })
    }

    pub(crate) fn is_ready(&self) -> bool {
        match &self.kind {
            HttpFutureKind::OutboundResponse { done, .. } => done.load(Ordering::Acquire),
            HttpFutureKind::IncomingBodyRead(s) => s.is_read_ready(),
            HttpFutureKind::IncomingBodyTrailers(s) => s.is_trailers_ready(),
            HttpFutureKind::OutgoingBodyWrite(s) => s.is_write_ready(),
        }
    }

    pub(crate) fn register_waker(&self, waker: &Waker) {
        match &self.kind {
            HttpFutureKind::OutboundResponse {
                done, waker: slot, ..
            } => {
                if done.load(Ordering::Acquire) {
                    waker.wake_by_ref();
                    return;
                }
                let mut wg = slot.lock().unwrap_or_else(|e| e.into_inner());
                if done.load(Ordering::Acquire) {
                    drop(wg);
                    waker.wake_by_ref();
                } else {
                    store_waker(&mut wg, waker);
                }
            }
            HttpFutureKind::IncomingBodyRead(s) => s.register_reader_waker(waker),
            HttpFutureKind::IncomingBodyTrailers(s) => s.register_trailer_waker(waker),
            HttpFutureKind::OutgoingBodyWrite(s) => s.register_writer_waker(waker),
        }
    }

    pub(crate) fn wait_blocking(&self) {
        match &self.kind {
            HttpFutureKind::OutboundResponse {
                done, result, cvar, ..
            } => {
                let mut guard = result.lock().unwrap_or_else(|e| e.into_inner());
                while !done.load(Ordering::Acquire) {
                    guard = cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
                }
            }
            HttpFutureKind::IncomingBodyRead(s) => s.wait_read_blocking(),
            HttpFutureKind::IncomingBodyTrailers(s) => s.wait_trailers_blocking(),
            HttpFutureKind::OutgoingBodyWrite(s) => s.wait_write_blocking(),
        }
    }

    fn complete(&self, res: HttpResponseOutcome) {
        let HttpFutureKind::OutboundResponse {
            done,
            result,
            waker,
            cvar,
            ..
        } = &self.kind
        else {
            return;
        };
        {
            let mut guard = result.lock().unwrap_or_else(|e| e.into_inner());
            *guard = Some(res);
            done.store(true, Ordering::Release);
            cvar.notify_all();
        }
        let to_wake = waker.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(w) = to_wake {
            w.wake();
        }
    }

    fn take_outbound_outcome(&self) -> Option<std::result::Result<HttpResponseOutcome, ()>> {
        let HttpFutureKind::OutboundResponse {
            done,
            result,
            taken,
            ..
        } = &self.kind
        else {
            return Some(Err(()));
        };
        if !done.load(Ordering::Acquire) {
            return None;
        }
        if taken.swap(true, Ordering::AcqRel) {
            return Some(Err(()));
        }
        match result.lock().unwrap_or_else(|e| e.into_inner()).take() {
            Some(outcome) => Some(Ok(outcome)),
            None => Some(Err(())),
        }
    }
}

// -----------------------------------------------------------------------------
// Outbound HTTP/1.1 Keep-Alive Pool, Optional TLS 1.3/1.2, & Policy Execution
// -----------------------------------------------------------------------------

const DEFAULT_POOL_IDLE_TTL: Duration = Duration::from_secs(30);
const DEFAULT_POOL_MAX_IDLE_PER_ORIGIN: usize = 8;
const DEFAULT_POOL_MAX_IDLE_TOTAL: usize = 64;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct PoolOriginKey {
    scheme: String,
    host: String,
    port: u16,
}

impl PoolOriginKey {
    fn new(scheme: &str, host: &str, port: u16) -> Self {
        Self {
            scheme: scheme.to_ascii_lowercase(),
            host: host.to_ascii_lowercase(),
            port,
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum SocketTimeoutPolicy {
    None,
    Deadline(Instant),
    PerOp(Duration),
}

/// Deadline-aware `TcpStream` wrapper that checks `Instant::now() >= deadline` and updates
/// `set_read_timeout`/`set_write_timeout` to the remaining time before EVERY underlying socket
/// syscall (including multi-call loops inside `rustls::ClientConnection::complete_io` and
/// `rustls::StreamOwned::read`), and re-checks the absolute deadline after completion.
struct DeadlineTcpStream {
    sock: TcpStream,
    read_policy: SocketTimeoutPolicy,
    write_policy: SocketTimeoutPolicy,
}

impl DeadlineTcpStream {
    fn new(sock: TcpStream) -> Self {
        Self {
            sock,
            read_policy: SocketTimeoutPolicy::None,
            write_policy: SocketTimeoutPolicy::None,
        }
    }

    fn set_read_policy(&mut self, policy: SocketTimeoutPolicy) {
        self.read_policy = policy;
        match policy {
            SocketTimeoutPolicy::None => {
                let _ = self.sock.set_read_timeout(None);
            }
            SocketTimeoutPolicy::PerOp(d) => {
                let _ = self.sock.set_read_timeout(Some(clamp_socket_timeout(d)));
            }
            SocketTimeoutPolicy::Deadline(deadline) => {
                let rem = deadline.saturating_duration_since(Instant::now());
                let _ = self.sock.set_read_timeout(Some(clamp_socket_timeout(rem)));
            }
        }
    }

    fn set_write_policy(&mut self, policy: SocketTimeoutPolicy) {
        self.write_policy = policy;
        match policy {
            SocketTimeoutPolicy::None => {
                let _ = self.sock.set_write_timeout(None);
            }
            SocketTimeoutPolicy::PerOp(d) => {
                let _ = self.sock.set_write_timeout(Some(clamp_socket_timeout(d)));
            }
            SocketTimeoutPolicy::Deadline(deadline) => {
                let rem = deadline.saturating_duration_since(Instant::now());
                let _ = self.sock.set_write_timeout(Some(clamp_socket_timeout(rem)));
            }
        }
    }

    fn clear_policies(&mut self) {
        self.set_read_policy(SocketTimeoutPolicy::None);
        self.set_write_policy(SocketTimeoutPolicy::None);
    }

    fn apply_read_timeout(&self) -> io::Result<()> {
        match self.read_policy {
            SocketTimeoutPolicy::None => Ok(()),
            SocketTimeoutPolicy::PerOp(d) => {
                let _ = self.sock.set_read_timeout(Some(clamp_socket_timeout(d)));
                Ok(())
            }
            SocketTimeoutPolicy::Deadline(deadline) => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "socket read deadline expired",
                    ));
                }
                let rem = deadline.saturating_duration_since(now);
                let _ = self.sock.set_read_timeout(Some(clamp_socket_timeout(rem)));
                Ok(())
            }
        }
    }

    fn apply_write_timeout(&self) -> io::Result<()> {
        match self.write_policy {
            SocketTimeoutPolicy::None => Ok(()),
            SocketTimeoutPolicy::PerOp(d) => {
                let _ = self.sock.set_write_timeout(Some(clamp_socket_timeout(d)));
                Ok(())
            }
            SocketTimeoutPolicy::Deadline(deadline) => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "socket write deadline expired",
                    ));
                }
                let rem = deadline.saturating_duration_since(now);
                let _ = self.sock.set_write_timeout(Some(clamp_socket_timeout(rem)));
                Ok(())
            }
        }
    }
}

impl Read for DeadlineTcpStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.apply_read_timeout()?;
        let res = self.sock.read(buf);
        if let SocketTimeoutPolicy::Deadline(deadline) = self.read_policy
            && Instant::now() >= deadline
        {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "socket read deadline expired",
            ));
        }
        res
    }
}

impl Write for DeadlineTcpStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.apply_write_timeout()?;
        let res = self.sock.write(buf);
        if let SocketTimeoutPolicy::Deadline(deadline) = self.write_policy
            && Instant::now() >= deadline
        {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "socket write deadline expired",
            ));
        }
        res
    }

    fn flush(&mut self) -> io::Result<()> {
        self.apply_write_timeout()?;
        let res = self.sock.flush();
        if let SocketTimeoutPolicy::Deadline(deadline) = self.write_policy
            && Instant::now() >= deadline
        {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "socket write deadline expired",
            ));
        }
        res
    }
}

enum HttpClientTransport {
    Plain(DeadlineTcpStream),
    #[cfg(feature = "tls")]
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, DeadlineTcpStream>>),
}

impl HttpClientTransport {
    fn set_read_policy(&mut self, policy: SocketTimeoutPolicy) {
        match self {
            Self::Plain(s) => s.set_read_policy(policy),
            #[cfg(feature = "tls")]
            Self::Tls(tls) => tls.sock.set_read_policy(policy),
        }
    }

    fn set_write_policy(&mut self, policy: SocketTimeoutPolicy) {
        match self {
            Self::Plain(s) => s.set_write_policy(policy),
            #[cfg(feature = "tls")]
            Self::Tls(tls) => tls.sock.set_write_policy(policy),
        }
    }

    fn clear_timeout_policies(&mut self) {
        match self {
            Self::Plain(s) => s.clear_policies(),
            #[cfg(feature = "tls")]
            Self::Tls(tls) => tls.sock.clear_policies(),
        }
    }

    /// Probes the transport in non-blocking mode to verify the peer has not closed the connection
    /// (EOF / `close_notify`) and has sent no unexpected unread plaintext bytes.
    ///
    /// For TLS 1.3 connections, this also drains post-handshake non-application records (such as
    /// `NewSessionTicket`) cleanly so healthy persistent TLS connections remain reusable.
    fn is_clean_for_reuse(&mut self) -> bool {
        self.clear_timeout_policies();
        match self {
            Self::Plain(s) => {
                if s.sock.set_nonblocking(true).is_err() {
                    return false;
                }
                let mut probe = [0u8; 1];
                let clean = matches!(
                    s.sock.peek(&mut probe),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock
                );
                let _ = s.sock.set_nonblocking(false);
                clean
            }
            #[cfg(feature = "tls")]
            Self::Tls(tls) => {
                if tls.conn.is_handshaking() {
                    return false;
                }
                if tls.sock.sock.set_nonblocking(true).is_err() {
                    return false;
                }
                let mut probe = [0u8; 1];
                let clean = matches!(
                    tls.read(&mut probe),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock
                );
                let _ = tls.sock.sock.set_nonblocking(false);
                clean
            }
        }
    }
}

impl Read for HttpClientTransport {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.read(buf),
            #[cfg(feature = "tls")]
            Self::Tls(tls) => tls.read(buf),
        }
    }
}

impl Write for HttpClientTransport {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(s) => s.write(buf),
            #[cfg(feature = "tls")]
            Self::Tls(tls) => tls.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(s) => s.flush(),
            #[cfg(feature = "tls")]
            Self::Tls(tls) => tls.flush(),
        }
    }
}

struct PooledHttpConn {
    transport: HttpClientTransport,
    last_used: Instant,
}

pub(crate) struct HttpConnectionPool {
    idle: Mutex<HashMap<PoolOriginKey, VecDeque<PooledHttpConn>>>,
    idle_ttl: Duration,
    max_per_origin: usize,
    max_total: usize,
}

impl HttpConnectionPool {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            idle: Mutex::new(HashMap::new()),
            idle_ttl: DEFAULT_POOL_IDLE_TTL,
            max_per_origin: DEFAULT_POOL_MAX_IDLE_PER_ORIGIN,
            max_total: DEFAULT_POOL_MAX_IDLE_TOTAL,
        })
    }

    /// Takes a clean idle plain HTTP/1.1 TCP stream for `(host, port)`, configured non-blocking
    /// for async reactor use (shared with WASI 0.3 `wasi:http/client@0.3.0`).
    pub(crate) fn take_plain_tcp(&self, host: &str, port: u16) -> Option<TcpStream> {
        let key = PoolOriginKey::new("http", host, port);
        match self.take(&key) {
            Some(HttpClientTransport::Plain(dead)) => {
                let sock = dead.sock;
                if sock.set_nonblocking(true).is_ok() {
                    let _ = sock.set_nodelay(true);
                    Some(sock)
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// Returns a clean keep-alive plain HTTP/1.1 TCP stream for `(host, port)` back to the pool.
    pub(crate) fn put_plain_tcp(&self, host: &str, port: u16, sock: TcpStream) {
        let key = PoolOriginKey::new("http", host, port);
        self.put(
            key,
            HttpClientTransport::Plain(DeadlineTcpStream::new(sock)),
        );
    }

    fn evict_expired_locked(
        map: &mut HashMap<PoolOriginKey, VecDeque<PooledHttpConn>>,
        ttl: Duration,
    ) {
        let now = Instant::now();
        map.retain(|_, q| {
            while let Some(front) = q.front() {
                if now.saturating_duration_since(front.last_used) >= ttl {
                    q.pop_front();
                } else {
                    break;
                }
            }
            !q.is_empty()
        });
    }

    fn take(&self, key: &PoolOriginKey) -> Option<HttpClientTransport> {
        loop {
            let candidate = {
                let mut map = self.idle.lock().unwrap_or_else(|e| e.into_inner());
                Self::evict_expired_locked(&mut map, self.idle_ttl);
                let conn = map.get_mut(key).and_then(VecDeque::pop_back);
                if map.get(key).is_some_and(VecDeque::is_empty) {
                    map.remove(key);
                }
                conn
            };
            let mut entry = candidate?;
            if entry.last_used.elapsed() < self.idle_ttl && entry.transport.is_clean_for_reuse() {
                return Some(entry.transport);
            }
        }
    }

    fn put(&self, key: PoolOriginKey, mut transport: HttpClientTransport) {
        if !transport.is_clean_for_reuse() {
            return;
        }
        let mut map = self.idle.lock().unwrap_or_else(|e| e.into_inner());
        Self::evict_expired_locked(&mut map, self.idle_ttl);
        let total: usize = map.values().map(VecDeque::len).sum();
        if total >= self.max_total {
            // Evict the oldest idle connection globally.
            let oldest_key = map
                .iter()
                .filter_map(|(k, q)| q.front().map(|c| (k.clone(), c.last_used)))
                .min_by_key(|(_, ts)| *ts)
                .map(|(k, _)| k);
            if let Some(evict_k) = oldest_key
                && let Some(q) = map.get_mut(&evict_k)
            {
                q.pop_front();
                if q.is_empty() {
                    map.remove(&evict_k);
                }
            }
        }
        let q = map.entry(key).or_default();
        while q.len() >= self.max_per_origin {
            q.pop_front();
        }
        q.push_back(PooledHttpConn {
            transport,
            last_used: Instant::now(),
        });
    }
}

#[cfg(feature = "tls")]
#[derive(Clone)]
struct SharedTlsClientConfig {
    inner: std::result::Result<Arc<rustls::ClientConfig>, HttpErrorCode>,
}

#[cfg(feature = "tls")]
impl SharedTlsClientConfig {
    fn from_wasi_config(config: &WasiP2Config) -> Self {
        Self {
            inner: build_tls_client_config(
                config.tls_use_webpki_roots,
                &config.extra_tls_root_ca_pems,
            ),
        }
    }

    fn get(&self) -> std::result::Result<Arc<rustls::ClientConfig>, HttpErrorCode> {
        self.inner.clone()
    }
}

#[cfg(not(feature = "tls"))]
#[derive(Clone)]
struct SharedTlsClientConfig;

#[cfg(not(feature = "tls"))]
impl SharedTlsClientConfig {
    fn from_wasi_config(_config: &WasiP2Config) -> Self {
        Self
    }
}

#[cfg(feature = "tls")]
pub(crate) fn build_tls_client_config(
    use_webpki_roots: bool,
    extra_ca_pems: &[Vec<u8>],
) -> std::result::Result<Arc<rustls::ClientConfig>, HttpErrorCode> {
    build_tls_client_config_with_alpn(use_webpki_roots, extra_ca_pems, true)
}

#[cfg(feature = "tls")]
pub(crate) fn build_tls_client_config_with_alpn(
    use_webpki_roots: bool,
    extra_ca_pems: &[Vec<u8>],
    offer_h2: bool,
) -> std::result::Result<Arc<rustls::ClientConfig>, HttpErrorCode> {
    let mut roots = rustls::RootCertStore::empty();
    if use_webpki_roots {
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    }
    for pem in extra_ca_pems {
        let mut cursor = io::Cursor::new(pem.as_slice());
        let mut found_any = false;
        for cert in rustls_pemfile::certs(&mut cursor) {
            let der = cert.map_err(|_| HttpErrorCode::ConfigurationError)?;
            roots
                .add(der)
                .map_err(|_| HttpErrorCode::ConfigurationError)?;
            found_any = true;
        }
        if !found_any {
            return Err(HttpErrorCode::ConfigurationError);
        }
    }
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|_| HttpErrorCode::TlsProtocolError)?
        .with_root_certificates(roots)
        .with_no_client_auth();
    cfg.alpn_protocols = if offer_h2 {
        alpn_protocols_with_h2()
    } else {
        vec![b"http/1.1".to_vec()]
    };
    Ok(Arc::new(cfg))
}

#[cfg(feature = "tls")]
pub(crate) fn map_tls_handshake_io_error(err: io::Error) -> HttpErrorCode {
    if let Some(tls_err) = err
        .get_ref()
        .and_then(|e| e.downcast_ref::<rustls::Error>())
    {
        return map_rustls_error(tls_err);
    }
    match err.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => HttpErrorCode::ConnectionTimeout,
        io::ErrorKind::ConnectionRefused => HttpErrorCode::ConnectionRefused,
        _ => HttpErrorCode::TlsProtocolError,
    }
}

/// Wraps a borrowed [`HttpClientTransport`] so `first_byte_timeout` strictly enforces an absolute
/// deadline across EVERY underlying socket read (including multi-record TLS reads) until the first
/// HTTP response byte arrives, then switches to `between_bytes_timeout` for subsequent reads.
struct FirstByteTimeoutReader<'a> {
    transport: &'a mut HttpClientTransport,
    first_byte_deadline: Instant,
    between_bytes_timeout: Duration,
    got_first_byte: bool,
}

impl Read for FirstByteTimeoutReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if !self.got_first_byte {
            if Instant::now() >= self.first_byte_deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "first byte timeout expired",
                ));
            }
            self.transport
                .set_read_policy(SocketTimeoutPolicy::Deadline(self.first_byte_deadline));
        }
        let n = self.transport.read(buf)?;
        if !self.got_first_byte {
            if Instant::now() >= self.first_byte_deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "first byte timeout expired",
                ));
            }
            if n > 0 {
                self.got_first_byte = true;
                self.transport
                    .set_read_policy(SocketTimeoutPolicy::PerOp(self.between_bytes_timeout));
            }
        }
        Ok(n)
    }
}

fn clamp_socket_timeout(d: Duration) -> Duration {
    #[cfg(windows)]
    {
        d.max(Duration::from_millis(1))
    }
    #[cfg(not(windows))]
    {
        d.max(Duration::from_micros(1))
    }
}

/// RFC 9110 §9.1 / §9.2.2: HTTP method tokens are case-sensitive; only exact uppercase standard
/// idempotent methods may be automatically retried on a stale pooled connection.
fn is_idempotent_http_method(method: &str) -> bool {
    matches!(
        method,
        "GET" | "HEAD" | "OPTIONS" | "PUT" | "DELETE" | "TRACE"
    )
}

fn connect_outbound_transport(
    is_https: bool,
    host: &str,
    port: u16,
    policy: &WasiNetPolicy,
    connect_timeout: Duration,
    tls_cfg: &SharedTlsClientConfig,
    offer_h2: bool,
) -> std::result::Result<HttpClientTransport, HttpErrorCode> {
    #[cfg(not(feature = "tls"))]
    {
        let _ = (tls_cfg, offer_h2);
        if is_https {
            return Err(HttpErrorCode::TlsProtocolError);
        }
    }

    let connect_start = Instant::now();
    let connect_deadline = connect_start + connect_timeout;

    // Resolve destination addresses and validate every resolved IP against policy (DNS-rebinding protection).
    let addrs: Vec<std::net::SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|_| HttpErrorCode::DestinationNotFound)?
        .collect();
    if addrs.is_empty() {
        return Err(HttpErrorCode::DestinationNotFound);
    }
    let mut allowed_addrs = Vec::new();
    for addr in addrs {
        if matches!(policy, WasiNetPolicy::AllowLoopbackOnly)
            && !WasiNetPolicy::is_loopback_ip(addr.ip())
        {
            continue;
        }
        allowed_addrs.push(addr);
    }
    if allowed_addrs.is_empty() {
        return Err(HttpErrorCode::DestinationIpProhibited);
    }

    let mut last_err = HttpErrorCode::ConnectionRefused;
    let mut connected = None;
    for addr in allowed_addrs {
        let now = Instant::now();
        if now >= connect_deadline {
            last_err = HttpErrorCode::ConnectionTimeout;
            break;
        }
        let rem = connect_deadline.saturating_duration_since(now);
        match TcpStream::connect_timeout(&addr, rem) {
            Ok(s) => {
                let _ = s.set_nodelay(true);
                connected = Some(s);
                break;
            }
            Err(e) => {
                last_err = match e.kind() {
                    io::ErrorKind::TimedOut => HttpErrorCode::ConnectionTimeout,
                    io::ErrorKind::ConnectionRefused => HttpErrorCode::ConnectionRefused,
                    _ => HttpErrorCode::InternalError(Some(e.to_string())),
                };
            }
        }
    }
    let tcp = connected.ok_or(last_err)?;

    if !is_https {
        return Ok(HttpClientTransport::Plain(DeadlineTcpStream::new(tcp)));
    }

    #[cfg(feature = "tls")]
    {
        let mut deadline_tcp = DeadlineTcpStream::new(tcp);
        deadline_tcp.set_read_policy(SocketTimeoutPolicy::Deadline(connect_deadline));
        deadline_tcp.set_write_policy(SocketTimeoutPolicy::Deadline(connect_deadline));

        let mut client_cfg = tls_cfg.get()?;
        if !offer_h2 {
            let mut http1_only = (*client_cfg).clone();
            http1_only.alpn_protocols = vec![b"http/1.1".to_vec()];
            client_cfg = Arc::new(http1_only);
        }
        let server_name = rustls_pki_types::ServerName::try_from(host.to_owned())
            .map_err(|_| HttpErrorCode::TlsProtocolError)?;
        let mut conn = rustls::ClientConnection::new(client_cfg, server_name)
            .map_err(|e| map_rustls_error(&e))?;

        while conn.is_handshaking() {
            if Instant::now() >= connect_deadline {
                return Err(HttpErrorCode::ConnectionTimeout);
            }
            match conn.complete_io(&mut deadline_tcp) {
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(map_tls_handshake_io_error(e)),
            }
        }
        if Instant::now() >= connect_deadline {
            return Err(HttpErrorCode::ConnectionTimeout);
        }
        deadline_tcp.clear_policies();
        Ok(HttpClientTransport::Tls(Box::new(
            rustls::StreamOwned::new(conn, deadline_tcp),
        )))
    }
    #[cfg(not(feature = "tls"))]
    {
        drop(tcp);
        Err(HttpErrorCode::TlsProtocolError)
    }
}

pub(crate) fn trim_http_ows(mut val: &[u8]) -> &[u8] {
    while let Some(&first) = val.first() {
        if first == b' ' || first == b'\t' {
            val = &val[1..];
        } else {
            break;
        }
    }
    while let Some(&last) = val.last() {
        if last == b' ' || last == b'\t' {
            val = &val[..val.len() - 1];
        } else {
            break;
        }
    }
    val
}

pub(crate) fn sanitize_wasi_headers_for_h2(
    headers: &[(String, Vec<u8>)],
    is_request: bool,
    strip_content_length: bool,
) -> std::result::Result<Vec<H2Header>, &'static str> {
    let mut out = Vec::with_capacity(headers.len());
    for (k, v) in headers {
        let lower = k.to_ascii_lowercase();
        let trimmed = trim_http_ows(v);
        if is_forbidden_connection_header(&lower, trimmed) {
            continue;
        }
        if is_request && lower == "host" {
            continue;
        }
        if strip_content_length && lower == "content-length" {
            continue;
        }
        if !is_valid_h2_header_name(lower.as_bytes()) || !is_valid_h2_header_value(trimmed) {
            return Err("invalid HTTP/2 header name or value");
        }
        out.push(H2Header::new(lower, trimmed.to_vec()));
    }
    Ok(out)
}

pub(crate) fn sanitize_wasi_trailers_for_h2(
    trailers: &[(String, Vec<u8>)],
) -> std::result::Result<Vec<H2Header>, &'static str> {
    validate_trailer_fields(trailers).map_err(|_| "invalid or prohibited HTTP/2 trailer header")?;
    let mut out = Vec::with_capacity(trailers.len());
    for (k, v) in trailers {
        let lower = k.to_ascii_lowercase();
        let trimmed = trim_http_ows(v);
        if lower.starts_with(':')
            || is_forbidden_connection_header(&lower, trimmed)
            || !is_valid_h2_header_name(lower.as_bytes())
            || !is_valid_h2_header_value(trimmed)
        {
            return Err("invalid HTTP/2 trailer header name or value");
        }
        out.push(H2Header::new(lower, trimmed.to_vec()));
    }
    Ok(out)
}

pub(crate) fn h2_headers_byte_size(headers: &[H2Header]) -> u64 {
    headers
        .iter()
        .map(|h| (h.name.len() + h.value.len() + 4) as u64)
        .sum()
}

pub(crate) fn h2_error_to_http_error(err: &H2Error) -> HttpErrorCode {
    #[cfg(feature = "tls")]
    if let H2ErrorScope::Io(kind) = err.scope {
        return match kind {
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => {
                HttpErrorCode::ConnectionReadTimeout
            }
            io::ErrorKind::ConnectionRefused => HttpErrorCode::ConnectionRefused,
            io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::BrokenPipe => HttpErrorCode::ConnectionTerminated,
            io::ErrorKind::UnexpectedEof => HttpErrorCode::HttpResponseIncomplete,
            _ => HttpErrorCode::InternalError(Some(err.message.clone())),
        };
    }
    #[cfg(not(feature = "tls"))]
    if let crate::http2::H2ErrorScope::Io(kind) = err.scope {
        return match kind {
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => {
                HttpErrorCode::ConnectionReadTimeout
            }
            io::ErrorKind::ConnectionRefused => HttpErrorCode::ConnectionRefused,
            io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::BrokenPipe => HttpErrorCode::ConnectionTerminated,
            io::ErrorKind::UnexpectedEof => HttpErrorCode::HttpResponseIncomplete,
            _ => HttpErrorCode::InternalError(Some(err.message.clone())),
        };
    }
    match err.code {
        H2ErrorCode::RefusedStream | H2ErrorCode::Cancel | H2ErrorCode::StreamClosed => {
            HttpErrorCode::ConnectionTerminated
        }
        H2ErrorCode::ProtocolError
        | H2ErrorCode::FlowControlError
        | H2ErrorCode::FrameSizeError
        | H2ErrorCode::CompressionError
        | H2ErrorCode::Http11Required => HttpErrorCode::HttpProtocolError,
        H2ErrorCode::SettingsTimeout => HttpErrorCode::ConnectionReadTimeout,
        H2ErrorCode::InadequateSecurity => HttpErrorCode::TlsProtocolError,
        _ => HttpErrorCode::InternalError(Some(err.message.clone())),
    }
}

#[cfg(feature = "tls")]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_h2_outbound_on_conn(
    h2_conn: &H2ClientConn,
    permit: Option<H2StreamPermit>,
    method: &str,
    scheme: &str,
    authority: &str,
    path_with_query: &str,
    headers: &[(String, Vec<u8>)],
    body: &[u8],
    req_trailers: Option<&[(String, Vec<u8>)]>,
    write_timeout: Duration,
    first_byte_timeout: Duration,
    between_bytes_timeout: Duration,
    max_headers: usize,
    max_header_bytes: usize,
    max_body_bytes: usize,
) -> HttpResponseOutcome {
    let mut h2_headers = sanitize_wasi_headers_for_h2(headers, true, true)
        .map_err(|_| HttpErrorCode::HttpProtocolError)?;
    let h2_req_trailers = match req_trailers.filter(|t| !t.is_empty()) {
        Some(tr) => {
            Some(sanitize_wasi_trailers_for_h2(tr).map_err(|_| HttpErrorCode::HttpProtocolError)?)
        }
        None => None,
    };
    if !body.is_empty() && h2_req_trailers.is_none() {
        h2_headers.push(H2Header::new(
            "content-length",
            body.len().to_string().into_bytes(),
        ));
    }
    let end_stream = body.is_empty() && h2_req_trailers.is_none();
    let req_head = H2RequestHead {
        method: method.to_owned(),
        scheme: scheme.to_ascii_lowercase(),
        authority: authority.to_owned(),
        path: path_with_query.to_owned(),
        headers: h2_headers,
        end_stream,
    };

    let (body_tx, mut resp_fut) = match permit {
        Some(p) => h2_conn.start_request_with_permit(p, req_head),
        None => h2_conn.start_request(req_head),
    }
    .map_err(|e| h2_error_to_http_error(&e))?;
    let stream_id = body_tx.stream_id();

    let mut pending_upload: Option<(H2BodySender, usize, Option<Vec<H2Header>>)> = if !end_stream {
        Some((body_tx, 0, h2_req_trailers))
    } else {
        None
    };

    // Phase 1: Drive request upload and response-head arrival concurrently so bidirectional
    // exchanges cannot deadlock on flow control and early final responses (including RFC 9113
    // §8.1 `RST_STREAM(NO_ERROR)`) are preserved even when upload is cut short.
    let mut upload_deadline = Instant::now() + write_timeout;
    let mut first_byte_deadline = Instant::now() + first_byte_timeout;
    let mut phase1_timer = TimerRegistration::new();
    let mut upload_error: Option<HttpErrorCode> = None;

    let (resp_head, mut resp_stream) = std::future::poll_fn(|cx| {
        if let Some((ref mut sender, ref mut offset, _)) = pending_upload {
            let mut upload_progressed = false;
            while *offset < body.len() {
                let end = (*offset + 16_384).min(body.len());
                match sender.try_push_data_or_register(cx, body[*offset..end].to_vec()) {
                    Ok(None) => {
                        *offset = end;
                        upload_progressed = true;
                    }
                    Ok(Some(_)) => break,
                    Err(e) => {
                        if e.code != H2ErrorCode::NoError {
                            upload_error = Some(h2_error_to_http_error(&e));
                        }
                        pending_upload = None;
                        break;
                    }
                }
            }
            if upload_progressed {
                let now = Instant::now();
                upload_deadline = now + write_timeout;
                first_byte_deadline = now + first_byte_timeout;
                resp_fut.set_timeout(first_byte_timeout);
            }
            if let Some((_, off, _)) = pending_upload.as_ref()
                && *off >= body.len()
            {
                let (sender, _, tr) = pending_upload.take().expect("pending upload present");
                if let Err(e) = sender.finish_sync(tr)
                    && e.code != H2ErrorCode::NoError
                {
                    upload_error = Some(h2_error_to_http_error(&e));
                }
                first_byte_deadline = Instant::now() + first_byte_timeout;
                resp_fut.set_timeout(first_byte_timeout);
            }
        }

        match Pin::new(&mut resp_fut).poll(cx) {
            Poll::Ready(Ok(pair)) => {
                phase1_timer.cancel();
                return Poll::Ready(Ok(pair));
            }
            Poll::Ready(Err(e)) => {
                phase1_timer.cancel();
                return Poll::Ready(Err(h2_error_to_http_error(&e)));
            }
            Poll::Pending => {}
        }

        if let Some(err) = upload_error.take() {
            phase1_timer.cancel();
            return Poll::Ready(Err(err));
        }

        let now = Instant::now();
        if pending_upload.is_some() && now >= upload_deadline {
            phase1_timer.cancel();
            h2_conn.reset_stream(stream_id, H2ErrorCode::Cancel);
            return Poll::Ready(Err(HttpErrorCode::ConnectionWriteTimeout));
        }
        if pending_upload.is_none() && now >= first_byte_deadline {
            phase1_timer.cancel();
            h2_conn.reset_stream(stream_id, H2ErrorCode::Cancel);
            return Poll::Ready(Err(HttpErrorCode::ConnectionReadTimeout));
        }

        let wake_at = if pending_upload.is_some() {
            upload_deadline
        } else {
            first_byte_deadline
        };
        phase1_timer.arm(cx, wake_at);
        Poll::Pending
    })
    .await?;

    if resp_head.headers.len() > max_headers
        || h2_headers_byte_size(&resp_head.headers) as usize > max_header_bytes
    {
        h2_conn.reset_stream(stream_id, H2ErrorCode::Cancel);
        return Err(HttpErrorCode::HttpResponseHeaderSectionSize(Some(
            max_header_bytes as u32,
        )));
    }
    let resp_headers: HeaderList = resp_head
        .headers
        .into_iter()
        .map(|h| (h.name, h.value))
        .collect();

    // If the response already ended on HEADERS (`END_STREAM`), stop any unnecessary remaining
    // upload cleanly without discarding the completed response.
    if resp_head.end_stream
        && let Some((sender, _, _)) = pending_upload.take()
    {
        sender.abort(H2ErrorCode::NoError);
    }

    let mut resp_body = Vec::new();
    let mut resp_trailers: Option<HeaderList> = None;
    let mut trailer_bytes = 0usize;
    let mut trailer_count = 0usize;

    // Phase 2: Continue pumping any remaining upload slices concurrently while draining response
    // `DATA` and `Trailers`, preventing full-duplex flow-control deadlocks.
    let mut read_deadline = Instant::now() + between_bytes_timeout;
    let mut phase2_timer = TimerRegistration::new();
    let mut phase2_upload_err: Option<HttpErrorCode> = None;

    std::future::poll_fn(|cx| {
        loop {
            let mut progressed = false;

            if let Some((ref mut sender, ref mut offset, _)) = pending_upload {
                let mut upload_progressed = false;
                while *offset < body.len() {
                    let end = (*offset + 16_384).min(body.len());
                    match sender.try_push_data_or_register(cx, body[*offset..end].to_vec()) {
                        Ok(None) => {
                            *offset = end;
                            upload_progressed = true;
                            progressed = true;
                        }
                        Ok(Some(_)) => break,
                        Err(e) => {
                            if e.code != H2ErrorCode::NoError {
                                phase2_upload_err = Some(h2_error_to_http_error(&e));
                            }
                            pending_upload = None;
                            progressed = true;
                            break;
                        }
                    }
                }
                if upload_progressed {
                    upload_deadline = Instant::now() + write_timeout;
                }
                if let Some((_, off, _)) = pending_upload.as_ref()
                    && *off >= body.len()
                {
                    let (sender, _, tr) = pending_upload.take().expect("pending upload present");
                    if let Err(e) = sender.finish_sync(tr)
                        && e.code != H2ErrorCode::NoError
                    {
                        phase2_upload_err = Some(h2_error_to_http_error(&e));
                    }
                    progressed = true;
                }
            }

            match resp_stream.poll_next_chunk(cx) {
                Poll::Ready(Ok(Some(chunk))) => {
                    read_deadline = Instant::now() + between_bytes_timeout;
                    match chunk {
                        H2BodyChunk::Data(bytes) => {
                            if resp_body.len().saturating_add(bytes.len()) > max_body_bytes {
                                phase2_timer.cancel();
                                h2_conn.reset_stream(stream_id, H2ErrorCode::Cancel);
                                return Poll::Ready(Err(HttpErrorCode::HttpResponseBodySize(
                                    Some(max_body_bytes as u64),
                                )));
                            }
                            resp_body.extend_from_slice(&bytes);
                        }
                        H2BodyChunk::Trailers(tr) => {
                            for h in tr {
                                trailer_count += 1;
                                trailer_bytes = trailer_bytes
                                    .saturating_add(h.name.len())
                                    .saturating_add(h.value.len());
                                if trailer_count > max_headers || trailer_bytes > max_header_bytes {
                                    phase2_timer.cancel();
                                    h2_conn.reset_stream(stream_id, H2ErrorCode::Cancel);
                                    return Poll::Ready(Err(
                                        HttpErrorCode::HttpResponseTrailerSectionSize(Some(
                                            max_header_bytes as u32,
                                        )),
                                    ));
                                }
                                resp_trailers
                                    .get_or_insert_with(Vec::new)
                                    .push((h.name, h.value));
                            }
                        }
                    }
                }
                Poll::Ready(Ok(None)) => {
                    phase2_timer.cancel();
                    if let Some((sender, _, _)) = pending_upload.take() {
                        sender.abort(H2ErrorCode::NoError);
                    }
                    return Poll::Ready(Ok(()));
                }
                Poll::Ready(Err(e)) => {
                    phase2_timer.cancel();
                    return Poll::Ready(Err(h2_error_to_http_error(&e)));
                }
                Poll::Pending => {
                    if let Some(err) = phase2_upload_err.take() {
                        phase2_timer.cancel();
                        return Poll::Ready(Err(err));
                    }
                    let now = Instant::now();
                    if now >= read_deadline {
                        phase2_timer.cancel();
                        h2_conn.reset_stream(stream_id, H2ErrorCode::Cancel);
                        return Poll::Ready(Err(HttpErrorCode::ConnectionReadTimeout));
                    }
                    if pending_upload.is_some() && now >= upload_deadline {
                        phase2_timer.cancel();
                        h2_conn.reset_stream(stream_id, H2ErrorCode::Cancel);
                        return Poll::Ready(Err(HttpErrorCode::ConnectionWriteTimeout));
                    }
                    if !progressed {
                        let wake_at = if pending_upload.is_some() {
                            read_deadline.min(upload_deadline)
                        } else {
                            read_deadline
                        };
                        phase2_timer.arm(cx, wake_at);
                        return Poll::Pending;
                    }
                }
            }
        }
    })
    .await?;

    Ok((
        HttpResponse {
            status: resp_head.status,
            headers: resp_headers,
            body: resp_body,
        },
        resp_trailers,
    ))
}

#[allow(clippy::too_many_arguments)]
fn spawn_outbound_http_request(
    method: String,
    scheme: String,
    authority: String,
    path_with_query: String,
    headers: Vec<(String, Vec<u8>)>,
    body_buf: Arc<Mutex<MemoryOutputStreamBuffer>>,
    body_notify: Arc<Condvar>,
    body_taken: bool,
    policy: WasiNetPolicy,
    pool: Arc<HttpConnectionPool>,
    #[cfg(feature = "tls")] h2_pool: H2ClientPool,
    tls_cfg: SharedTlsClientConfig,
    connect_timeout: Duration,
    first_byte_timeout: Duration,
    between_bytes_timeout: Duration,
    write_timeout: Duration,
    max_headers: usize,
    max_header_bytes: usize,
    max_body_bytes: usize,
    guard: InflightHttpGuard,
) -> Arc<HttpFutureState> {
    let state = HttpFutureState::new_outbound();
    let worker = Arc::clone(&state);
    thread::spawn(move || {
        let outcome = execute_outbound_http_sync(
            &method,
            &scheme,
            &authority,
            &path_with_query,
            &headers,
            &body_buf,
            &body_notify,
            body_taken,
            &policy,
            &pool,
            #[cfg(feature = "tls")]
            &h2_pool,
            &tls_cfg,
            connect_timeout,
            first_byte_timeout,
            between_bytes_timeout,
            write_timeout,
            max_headers,
            max_header_bytes,
            max_body_bytes,
        );
        // Release the in-flight quota BEFORE publishing readiness so waiters woken by completion
        // can immediately start a new request even if they retain the completed future handle.
        drop(guard);
        worker.complete(outcome);
    });
    state
}

#[allow(clippy::too_many_arguments)]
fn execute_outbound_http_sync(
    method: &str,
    scheme: &str,
    authority: &str,
    path_with_query: &str,
    headers: &[(String, Vec<u8>)],
    body_buf: &Arc<Mutex<MemoryOutputStreamBuffer>>,
    body_notify: &Arc<Condvar>,
    body_taken: bool,
    policy: &WasiNetPolicy,
    pool: &HttpConnectionPool,
    #[cfg(feature = "tls")] h2_pool: &H2ClientPool,
    tls_cfg: &SharedTlsClientConfig,
    connect_timeout: Duration,
    first_byte_timeout: Duration,
    between_bytes_timeout: Duration,
    write_timeout: Duration,
    max_headers: usize,
    max_header_bytes: usize,
    max_body_bytes: usize,
) -> HttpResponseOutcome {
    let (is_https, default_port) = if scheme.eq_ignore_ascii_case("http") {
        (false, 80u16)
    } else if scheme.eq_ignore_ascii_case("https") {
        #[cfg(feature = "tls")]
        {
            (true, 443u16)
        }
        #[cfg(not(feature = "tls"))]
        {
            return Err(HttpErrorCode::TlsProtocolError);
        }
    } else {
        return Err(HttpErrorCode::HttpProtocolError);
    };

    let (host, port) = parse_authority(authority, default_port)?;
    if !policy.permits_host_port(&host, port) {
        return Err(HttpErrorCode::HttpRequestDenied);
    }

    // If caller took `outgoing-body`, NEVER transmit a partial unfinished body on timeout or drop:
    // wait on the condition variable until `outgoing-body.finish` completes, or fail explicitly on
    // abort/timeout.
    let (body, req_trailers) = if body_taken {
        let deadline = Instant::now() + write_timeout;
        let mut guard = body_buf.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if guard.finished {
                break (guard.data.clone(), guard.trailers.clone());
            }
            if guard.aborted {
                return Err(HttpErrorCode::ConnectionTerminated);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(HttpErrorCode::ConnectionWriteTimeout);
            }
            let rem = deadline.saturating_duration_since(now);
            let (next_guard, _) = body_notify
                .wait_timeout(guard, rem)
                .unwrap_or_else(|e| e.into_inner());
            guard = next_guard;
        }
    } else {
        let guard = body_buf.lock().unwrap_or_else(|e| e.into_inner());
        (guard.data.clone(), guard.trailers.clone())
    };

    if body.len() > max_body_bytes {
        return Err(HttpErrorCode::HttpRequestBodySize(Some(
            max_body_bytes as u64,
        )));
    }

    let (req_has_close, _) = connection_header_tokens(headers);
    let is_connect = method == "CONNECT";
    let req_wants_keep_alive = !req_has_close && !is_connect;

    let wire = serialize_http1_request(
        method,
        path_with_query,
        authority,
        headers,
        &body,
        req_trailers.as_deref(),
    )?;

    let origin_key = PoolOriginKey::new(if is_https { "https" } else { "http" }, &host, port);
    let mut tried_fresh = false;

    // For HTTPS origins, atomically reserve a stream slot on an already-negotiated multiplexed
    // HTTP/2 connection if available.
    #[cfg(feature = "tls")]
    if is_https
        && !is_connect
        && let Some((h2_conn, permit)) = h2_pool.acquire_existing_permit("https", &host, port)
    {
        let rt = AsyncComponentRuntime::new();
        match rt.block_on(execute_h2_outbound_on_conn(
            &h2_conn,
            Some(permit),
            method,
            "https",
            authority,
            path_with_query,
            headers,
            &body,
            req_trailers.as_deref(),
            write_timeout,
            first_byte_timeout,
            between_bytes_timeout,
            max_headers,
            max_header_bytes,
            max_body_bytes,
        )) {
            Ok(outcome) => return Ok(outcome),
            Err(err)
                if is_idempotent_http_method(method)
                    && (h2_conn.is_closed() || h2_conn.is_draining())
                    && matches!(
                        err,
                        HttpErrorCode::ConnectionTerminated | HttpErrorCode::HttpResponseIncomplete
                    ) =>
            {
                // Fall through to establish a fresh connection below.
                tried_fresh = true;
            }
            Err(err) => return Err(err),
        }
    }

    loop {
        let (mut transport, reused) = if !tried_fresh
            && !is_connect
            && let Some(pooled) = pool.take(&origin_key)
        {
            (pooled, true)
        } else {
            tried_fresh = true;
            let fresh = connect_outbound_transport(
                is_https,
                &host,
                port,
                policy,
                connect_timeout,
                tls_cfg,
                !is_connect,
            )?;
            #[cfg(feature = "tls")]
            if is_https
                && !is_connect
                && let HttpClientTransport::Tls(tls_box) = fresh
            {
                if tls_box.conn.alpn_protocol() == Some(b"h2".as_slice()) {
                    let rustls::StreamOwned { conn, mut sock } = *tls_box;
                    sock.clear_policies();
                    let h2_transport = H2Transport::from_tls_client_connection(sock.sock, conn)
                        .map_err(io_err_to_http_error)?;
                    let h2_cfg = H2Config {
                        io_timeout: first_byte_timeout
                            .max(between_bytes_timeout)
                            .max(write_timeout),
                        max_header_list_size: max_header_bytes.clamp(256, u32::MAX as usize) as u32,
                        ..H2Config::default()
                    };
                    let h2_conn = H2ClientConn::from_transport(h2_transport, h2_cfg);
                    h2_pool.register_connection("https", &host, port, h2_conn.clone());
                    let rt = AsyncComponentRuntime::new();
                    return rt.block_on(execute_h2_outbound_on_conn(
                        &h2_conn,
                        None,
                        method,
                        "https",
                        authority,
                        path_with_query,
                        headers,
                        &body,
                        req_trailers.as_deref(),
                        write_timeout,
                        first_byte_timeout,
                        between_bytes_timeout,
                        max_headers,
                        max_header_bytes,
                        max_body_bytes,
                    ));
                }
                (HttpClientTransport::Tls(tls_box), false)
            } else {
                (fresh, false)
            }
            #[cfg(not(feature = "tls"))]
            {
                (fresh, false)
            }
        };

        let write_deadline = Instant::now() + write_timeout;
        transport.set_write_policy(SocketTimeoutPolicy::Deadline(write_deadline));
        if let Err(e) = transport.write_all(&wire).and_then(|()| transport.flush()) {
            let err = match e.kind() {
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => {
                    HttpErrorCode::ConnectionWriteTimeout
                }
                _ => {
                    #[cfg(feature = "tls")]
                    if let Some(tls_err) =
                        e.get_ref().and_then(|r| r.downcast_ref::<rustls::Error>())
                    {
                        map_rustls_error(tls_err)
                    } else {
                        HttpErrorCode::ConnectionTerminated
                    }
                    #[cfg(not(feature = "tls"))]
                    {
                        HttpErrorCode::ConnectionTerminated
                    }
                }
            };
            if reused
                && !tried_fresh
                && is_idempotent_http_method(method)
                && matches!(err, HttpErrorCode::ConnectionTerminated)
            {
                tried_fresh = true;
                continue;
            }
            return Err(err);
        }
        transport.set_write_policy(SocketTimeoutPolicy::None);

        let first_byte_deadline = Instant::now() + first_byte_timeout;
        transport.set_read_policy(SocketTimeoutPolicy::Deadline(first_byte_deadline));
        let (parse_res, got_first_byte) = {
            let mut reader = FirstByteTimeoutReader {
                transport: &mut transport,
                first_byte_deadline,
                between_bytes_timeout,
                got_first_byte: false,
            };
            let res = parse_http1_response_detailed(
                &mut reader,
                method,
                max_headers,
                max_header_bytes,
                max_body_bytes,
            );
            (res, reader.got_first_byte)
        };

        match parse_res {
            Ok(parsed) => {
                if req_wants_keep_alive && parsed.keep_alive {
                    transport.clear_timeout_policies();
                    pool.put(origin_key, transport);
                }
                return Ok((parsed.response, parsed.trailers));
            }
            Err(err) => {
                if reused
                    && !tried_fresh
                    && !got_first_byte
                    && is_idempotent_http_method(method)
                    && matches!(
                        err,
                        HttpErrorCode::ConnectionTerminated | HttpErrorCode::HttpResponseIncomplete
                    )
                {
                    tried_fresh = true;
                    continue;
                }
                return Err(err);
            }
        }
    }
}

// -----------------------------------------------------------------------------
// Registration of `wasi:http/{types,outgoing-handler}@0.2.0`
// -----------------------------------------------------------------------------

/// Nominal resource type IDs allocated for `wasi:http@0.2.0`.
#[derive(Clone, Copy, Debug)]
pub(crate) struct WasiHttpTypes {
    pub fields: ResourceTypeId,
    pub incoming_request: ResourceTypeId,
    pub outgoing_request: ResourceTypeId,
    pub request_options: ResourceTypeId,
    pub response_outparam: ResourceTypeId,
    pub incoming_response: ResourceTypeId,
    pub incoming_body: ResourceTypeId,
    pub future_trailers: ResourceTypeId,
    pub outgoing_response: ResourceTypeId,
    pub outgoing_body: ResourceTypeId,
    pub future_incoming_response: ResourceTypeId,
}

impl WasiHttpTypes {
    pub(crate) fn fresh() -> Self {
        Self {
            fields: fresh_resource_type_id(),
            incoming_request: fresh_resource_type_id(),
            outgoing_request: fresh_resource_type_id(),
            request_options: fresh_resource_type_id(),
            response_outparam: fresh_resource_type_id(),
            incoming_response: fresh_resource_type_id(),
            incoming_body: fresh_resource_type_id(),
            future_trailers: fresh_resource_type_id(),
            outgoing_response: fresh_resource_type_id(),
            outgoing_body: fresh_resource_type_id(),
            future_incoming_response: fresh_resource_type_id(),
        }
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

fn expect_string(v: Option<&ComponentVal>) -> Result<String> {
    match v {
        Some(ComponentVal::String(s)) => Ok(s.clone()),
        _ => Err(component_err(ComponentError::canon("expected string"))),
    }
}

fn expect_u16(v: Option<&ComponentVal>) -> Result<u16> {
    match v {
        Some(ComponentVal::U16(n)) => Ok(*n),
        _ => Err(component_err(ComponentError::canon("expected u16"))),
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

fn opt_string_val(v: Option<&str>) -> ComponentVal {
    match v {
        Some(s) => ComponentVal::some(ComponentVal::String(s.to_owned())),
        None => ComponentVal::none(),
    }
}

/// Registers `wasi:http/types@0.2.0` and `wasi:http/outgoing-handler@0.2.0` onto `linker`.
pub(crate) fn register_wasi_http<T: 'static>(
    linker: &mut NativeComponentLinker<T>,
    io_types: WasiP2Types,
    poll_dtor: &NativeResourceDestructor<T>,
    in_dtor: &NativeResourceDestructor<T>,
    out_dtor: &NativeResourceDestructor<T>,
    config: &WasiP2Config,
) -> Result<WasiHttpTypes> {
    let ht = WasiHttpTypes::fresh();
    let max_headers = config.max_http_headers;
    let max_header_bytes = config.max_http_header_bytes;
    let max_body_bytes = config.max_http_body_bytes;
    let connect_timeout = config.connect_timeout;
    let io_timeout = config.io_timeout;
    let policy = config.net_policy.clone();
    let pool = HttpConnectionPool::new();
    #[cfg(feature = "tls")]
    let h2_pool = H2ClientPool::new(H2Config::default());
    let tls_cfg = SharedTlsClientConfig::from_wasi_config(config);
    let inflight = Arc::new(AtomicUsize::new(0));
    let max_inflight = config.max_inflight_http_requests;

    let method_ty = http_method_type();
    let scheme_ty = http_scheme_type();
    let err_ty = http_error_code_type();
    let hdr_err_ty = header_error_type();
    let field_value_ty = ValType::list(ValType::U8);
    let field_entry_ty = ValType::Tuple(vec![ValType::String, field_value_ty.clone()]);

    // -------------------------------------------------------------------------
    // wasi:http/types@0.2.0
    // -------------------------------------------------------------------------
    {
        let inst = linker.instance(WASI_HTTP_TYPES);
        inst.resource("pollable", io_types.pollable, poll_dtor.clone())?;
        inst.resource("input-stream", io_types.input_stream, in_dtor.clone())?;
        inst.resource("output-stream", io_types.output_stream, out_dtor.clone())?;
        inst.resource("io-error", io_types.error, NativeResourceDestructor::None)?;
        inst.resource("fields", ht.fields, NativeResourceDestructor::None)?;
        inst.resource("headers", ht.fields, NativeResourceDestructor::None)?;
        inst.resource("trailers", ht.fields, NativeResourceDestructor::None)?;
        inst.resource(
            "incoming-request",
            ht.incoming_request,
            NativeResourceDestructor::None,
        )?;
        inst.resource(
            "outgoing-request",
            ht.outgoing_request,
            NativeResourceDestructor::None,
        )?;
        inst.resource(
            "request-options",
            ht.request_options,
            NativeResourceDestructor::None,
        )?;
        inst.resource(
            "response-outparam",
            ht.response_outparam,
            NativeResourceDestructor::None,
        )?;
        inst.resource(
            "incoming-response",
            ht.incoming_response,
            NativeResourceDestructor::None,
        )?;
        inst.resource(
            "incoming-body",
            ht.incoming_body,
            NativeResourceDestructor::None,
        )?;
        inst.resource(
            "future-trailers",
            ht.future_trailers,
            NativeResourceDestructor::None,
        )?;
        inst.resource(
            "outgoing-response",
            ht.outgoing_response,
            NativeResourceDestructor::None,
        )?;
        inst.resource(
            "outgoing-body",
            ht.outgoing_body,
            NativeResourceDestructor::None,
        )?;
        inst.resource(
            "future-incoming-response",
            ht.future_incoming_response,
            NativeResourceDestructor::None,
        )?;

        inst.ty("method", ComponentType::Val(method_ty.clone()));
        inst.ty("scheme", ComponentType::Val(scheme_ty.clone()));
        inst.ty("error-code", ComponentType::Val(err_ty.clone()));
        inst.ty("header-error", ComponentType::Val(hdr_err_ty.clone()));
        inst.ty("field-key", ComponentType::Val(ValType::String));
        inst.ty("field-value", ComponentType::Val(field_value_ty.clone()));
        inst.ty("status-code", ComponentType::Val(ValType::U16));
        inst.ty(
            "DNS-error-payload",
            ComponentType::Val(dns_error_payload_type()),
        );
        inst.ty(
            "TLS-alert-received-payload",
            ComponentType::Val(tls_alert_payload_type()),
        );
        inst.ty(
            "field-size-payload",
            ComponentType::Val(field_size_payload_type()),
        );

        // http-error-code(err: borrow<io-error>) -> option<error-code>
        inst.func(
            "http-error-code",
            ComponentFuncType::new(
                vec![("err".into(), ValType::Borrow(io_types.error))],
                Some(ValType::option(err_ty.clone())),
            ),
            |_ctx, _args| Ok(Some(ComponentVal::none())),
        )?;

        // --- fields resource ---
        let fields_ty = ht.fields;
        inst.func(
            "[constructor]fields",
            ComponentFuncType::new(vec![], Some(ValType::Own(fields_ty))),
            move |ctx, _args| {
                let h = ctx.with_resources(|res| {
                    res.new_host_own(fields_ty, HttpFields::new(max_headers, max_header_bytes))
                })?;
                Ok(Some(ComponentVal::Own(h)))
            },
        )?;

        inst.func(
            "[static]fields.from-list",
            ComponentFuncType::new(
                vec![("entries".into(), ValType::list(field_entry_ty.clone()))],
                Some(ValType::result(
                    Some(ValType::Own(fields_ty)),
                    Some(hdr_err_ty.clone()),
                )),
            ),
            move |ctx, args| {
                let Some(ComponentVal::List(items)) = args.first() else {
                    return Err(component_err(ComponentError::canon(
                        "fields.from-list expected list<tuple<string, list<u8>>>",
                    )));
                };
                let mut pairs = Vec::with_capacity(items.len());
                for item in items {
                    let ComponentVal::Tuple(t) = item else {
                        return Err(component_err(ComponentError::canon(
                            "expected header tuple",
                        )));
                    };
                    if t.len() != 2 {
                        return Err(component_err(ComponentError::canon(
                            "expected 2-tuple header",
                        )));
                    }
                    let ComponentVal::String(k) = &t[0] else {
                        return Err(component_err(ComponentError::canon("expected string key")));
                    };
                    let v = extract_bytes(&t[1])?;
                    pairs.push((k.clone(), v));
                }
                match HttpFields::from_entries(pairs, false, max_headers, max_header_bytes) {
                    Ok(f) => {
                        let h = ctx.with_resources(|res| res.new_host_own(fields_ty, f))?;
                        Ok(Some(ComponentVal::ok(Some(ComponentVal::Own(h)))))
                    }
                    Err(code) => Ok(Some(ComponentVal::err(Some(header_error_val(code))))),
                }
            },
        )?;

        inst.func(
            "[method]fields.get",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(fields_ty)),
                    ("name".into(), ValType::String),
                ],
                Some(ValType::list(field_value_ty.clone())),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let name = expect_string(args.get(1))?;
                let vals = ctx.with_resources(|res| {
                    let f = res.get_payload::<HttpFields>(fields_ty, h.table_id)?;
                    Ok(f.get(&name))
                })?;
                Ok(Some(ComponentVal::List(
                    vals.iter().map(|v| ComponentVal::bytes(v)).collect(),
                )))
            },
        )?;

        inst.func(
            "[method]fields.has",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(fields_ty)),
                    ("name".into(), ValType::String),
                ],
                Some(ValType::Bool),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let name = expect_string(args.get(1))?;
                let present = ctx.with_resources(|res| {
                    let f = res.get_payload::<HttpFields>(fields_ty, h.table_id)?;
                    Ok(f.has(&name))
                })?;
                Ok(Some(ComponentVal::Bool(present)))
            },
        )?;

        inst.func(
            "[method]fields.set",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(fields_ty)),
                    ("name".into(), ValType::String),
                    ("value".into(), ValType::list(field_value_ty.clone())),
                ],
                Some(ValType::result(None, Some(hdr_err_ty.clone()))),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let name = expect_string(args.get(1))?;
                let Some(ComponentVal::List(items)) = args.get(2) else {
                    return Err(component_err(ComponentError::canon(
                        "expected list<field-value>",
                    )));
                };
                let mut vals = Vec::with_capacity(items.len());
                for item in items {
                    vals.push(extract_bytes(item)?);
                }
                let res_code = ctx.with_resources(|res| {
                    let f = res.get_payload_mut::<HttpFields>(fields_ty, h.table_id)?;
                    Ok(f.set(&name, vals))
                })?;
                match res_code {
                    Ok(()) => Ok(Some(ComponentVal::ok(None))),
                    Err(code) => Ok(Some(ComponentVal::err(Some(header_error_val(code))))),
                }
            },
        )?;

        inst.func(
            "[method]fields.delete",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(fields_ty)),
                    ("name".into(), ValType::String),
                ],
                Some(ValType::result(None, Some(hdr_err_ty.clone()))),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let name = expect_string(args.get(1))?;
                let res_code = ctx.with_resources(|res| {
                    let f = res.get_payload_mut::<HttpFields>(fields_ty, h.table_id)?;
                    Ok(f.delete(&name))
                })?;
                match res_code {
                    Ok(()) => Ok(Some(ComponentVal::ok(None))),
                    Err(code) => Ok(Some(ComponentVal::err(Some(header_error_val(code))))),
                }
            },
        )?;

        inst.func(
            "[method]fields.append",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(fields_ty)),
                    ("name".into(), ValType::String),
                    ("value".into(), field_value_ty),
                ],
                Some(ValType::result(None, Some(hdr_err_ty))),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let name = expect_string(args.get(1))?;
                let val = extract_bytes(args.get(2).ok_or_else(|| {
                    component_err(ComponentError::canon("expected field-value"))
                })?)?;
                let res_code = ctx.with_resources(|res| {
                    let f = res.get_payload_mut::<HttpFields>(fields_ty, h.table_id)?;
                    Ok(f.append(&name, val))
                })?;
                match res_code {
                    Ok(()) => Ok(Some(ComponentVal::ok(None))),
                    Err(code) => Ok(Some(ComponentVal::err(Some(header_error_val(code))))),
                }
            },
        )?;

        inst.func(
            "[method]fields.entries",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(fields_ty))],
                Some(ValType::list(field_entry_ty)),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let entries = ctx.with_resources(|res| {
                    let f = res.get_payload::<HttpFields>(fields_ty, h.table_id)?;
                    Ok(f.entries.clone())
                })?;
                Ok(Some(ComponentVal::List(
                    entries
                        .into_iter()
                        .map(|(k, v)| {
                            ComponentVal::Tuple(vec![
                                ComponentVal::String(k),
                                ComponentVal::bytes(&v),
                            ])
                        })
                        .collect(),
                )))
            },
        )?;

        inst.func(
            "[method]fields.clone",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(fields_ty))],
                Some(ValType::Own(fields_ty)),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let cloned = ctx.with_resources(|res| {
                    let c = res
                        .get_payload::<HttpFields>(fields_ty, h.table_id)?
                        .clone_mutable();
                    res.new_host_own(fields_ty, c)
                })?;
                Ok(Some(ComponentVal::Own(cloned)))
            },
        )?;

        // --- incoming-request ---
        let in_req_ty = ht.incoming_request;
        let in_body_ty = ht.incoming_body;
        inst.func(
            "[method]incoming-request.method",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(in_req_ty))],
                Some(method_ty.clone()),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let m = ctx.with_resources(|res| {
                    Ok(res
                        .get_payload::<HttpIncomingRequest>(in_req_ty, h.table_id)?
                        .method
                        .clone())
                })?;
                Ok(Some(method_str_to_val(&m)))
            },
        )?;

        inst.func(
            "[method]incoming-request.path-with-query",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(in_req_ty))],
                Some(ValType::option(ValType::String)),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let p = ctx.with_resources(|res| {
                    Ok(res
                        .get_payload::<HttpIncomingRequest>(in_req_ty, h.table_id)?
                        .path_with_query
                        .clone())
                })?;
                Ok(Some(opt_string_val(p.as_deref())))
            },
        )?;

        inst.func(
            "[method]incoming-request.scheme",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(in_req_ty))],
                Some(ValType::option(scheme_ty.clone())),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let s = ctx.with_resources(|res| {
                    Ok(res
                        .get_payload::<HttpIncomingRequest>(in_req_ty, h.table_id)?
                        .scheme
                        .clone())
                })?;
                Ok(Some(match s {
                    Some(sc) => ComponentVal::some(scheme_str_to_val(&sc)),
                    None => ComponentVal::none(),
                }))
            },
        )?;

        inst.func(
            "[method]incoming-request.authority",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(in_req_ty))],
                Some(ValType::option(ValType::String)),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let a = ctx.with_resources(|res| {
                    Ok(res
                        .get_payload::<HttpIncomingRequest>(in_req_ty, h.table_id)?
                        .authority
                        .clone())
                })?;
                Ok(Some(opt_string_val(a.as_deref())))
            },
        )?;

        inst.func(
            "[method]incoming-request.headers",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(in_req_ty))],
                Some(ValType::Own(fields_ty)),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let fh = ctx.with_resources(|res| {
                    let hdrs = res
                        .get_payload::<HttpIncomingRequest>(in_req_ty, h.table_id)?
                        .headers
                        .clone_immutable();
                    res.new_host_own(fields_ty, hdrs)
                })?;
                Ok(Some(ComponentVal::Own(fh)))
            },
        )?;

        inst.func(
            "[method]incoming-request.consume",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(in_req_ty))],
                Some(ValType::result(Some(ValType::Own(in_body_ty)), None)),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let taken = ctx.with_resources(|res| {
                    let req = res.get_payload_mut::<HttpIncomingRequest>(in_req_ty, h.table_id)?;
                    let Some(body) = req.body.take() else {
                        return Ok(None);
                    };
                    let trailers = match &body {
                        IncomingBodySource::Buffered { trailers, .. } => {
                            Some(FutureTrailersSource::Buffered(Some(trailers.clone())))
                        }
                        IncomingBodySource::Streaming(state) => {
                            Some(FutureTrailersSource::Streaming(Arc::clone(state)))
                        }
                    };
                    let bh = res.new_host_own(
                        in_body_ty,
                        HttpIncomingBody {
                            source: Some(body),
                            trailers,
                        },
                    )?;
                    Ok(Some(bh))
                })?;
                match taken {
                    Some(bh) => Ok(Some(ComponentVal::ok(Some(ComponentVal::Own(bh))))),
                    None => Ok(Some(ComponentVal::err(None))),
                }
            },
        )?;

        // --- outgoing-request ---
        let out_req_ty = ht.outgoing_request;
        let out_body_ty = ht.outgoing_body;
        inst.func(
            "[constructor]outgoing-request",
            ComponentFuncType::new(
                vec![("headers".into(), ValType::Own(fields_ty))],
                Some(ValType::Own(out_req_ty)),
            ),
            move |ctx, args| {
                let fh = expect_handle(args.first())?;
                let req_h = ctx.with_resources(|res| {
                    let hdrs = res
                        .get_payload::<HttpFields>(fields_ty, fh.table_id)?
                        .clone_mutable();
                    let _ = res.drop_handle(fields_ty, fh.table_id)?;
                    res.new_host_own(
                        out_req_ty,
                        HttpOutgoingRequest {
                            method: "GET".into(),
                            scheme: None,
                            authority: None,
                            path_with_query: None,
                            headers: hdrs,
                            body_buf: Arc::new(Mutex::new(MemoryOutputStreamBuffer::new(
                                max_body_bytes,
                            ))),
                            body_notify: Arc::new(Condvar::new()),
                            body_taken: false,
                        },
                    )
                })?;
                Ok(Some(ComponentVal::Own(req_h)))
            },
        )?;

        inst.func(
            "[method]outgoing-request.body",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(out_req_ty))],
                Some(ValType::result(Some(ValType::Own(out_body_ty)), None)),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let body_h = ctx.with_resources(|res| {
                    let req = res.get_payload_mut::<HttpOutgoingRequest>(out_req_ty, h.table_id)?;
                    if req.body_taken {
                        return Ok(None);
                    }
                    req.body_taken = true;
                    let buf = Arc::clone(&req.body_buf);
                    let notify = Arc::clone(&req.body_notify);
                    let bh = res.new_host_own(
                        out_body_ty,
                        HttpOutgoingBody {
                            buf,
                            stream_out: None,
                            notify,
                            stream_taken: false,
                        },
                    )?;
                    Ok(Some(bh))
                })?;
                match body_h {
                    Some(bh) => Ok(Some(ComponentVal::ok(Some(ComponentVal::Own(bh))))),
                    None => Ok(Some(ComponentVal::err(None))),
                }
            },
        )?;

        inst.func(
            "[method]outgoing-request.method",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(out_req_ty))],
                Some(method_ty.clone()),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let m = ctx.with_resources(|res| {
                    Ok(res
                        .get_payload::<HttpOutgoingRequest>(out_req_ty, h.table_id)?
                        .method
                        .clone())
                })?;
                Ok(Some(method_str_to_val(&m)))
            },
        )?;

        inst.func(
            "[method]outgoing-request.set-method",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(out_req_ty)),
                    ("method".into(), method_ty),
                ],
                Some(ValType::result(None, None)),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let m = val_to_method_str(args.get(1))?;
                if !is_valid_http_header_name(&m) {
                    return Ok(Some(ComponentVal::err(None)));
                }
                ctx.with_resources(|res| {
                    res.get_payload_mut::<HttpOutgoingRequest>(out_req_ty, h.table_id)?
                        .method = m;
                    Ok(())
                })?;
                Ok(Some(ComponentVal::ok(None)))
            },
        )?;

        inst.func(
            "[method]outgoing-request.path-with-query",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(out_req_ty))],
                Some(ValType::option(ValType::String)),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let p = ctx.with_resources(|res| {
                    Ok(res
                        .get_payload::<HttpOutgoingRequest>(out_req_ty, h.table_id)?
                        .path_with_query
                        .clone())
                })?;
                Ok(Some(opt_string_val(p.as_deref())))
            },
        )?;

        inst.func(
            "[method]outgoing-request.set-path-with-query",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(out_req_ty)),
                    ("path-with-query".into(), ValType::option(ValType::String)),
                ],
                Some(ValType::result(None, None)),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let p = match args.get(1) {
                    Some(ComponentVal::Option(None)) => None,
                    Some(ComponentVal::Option(Some(v))) => {
                        let s = expect_string(Some(v))?;
                        if !is_valid_request_target(&s) {
                            return Ok(Some(ComponentVal::err(None)));
                        }
                        Some(s)
                    }
                    _ => {
                        return Err(component_err(ComponentError::canon(
                            "expected option<string>",
                        )));
                    }
                };
                ctx.with_resources(|res| {
                    res.get_payload_mut::<HttpOutgoingRequest>(out_req_ty, h.table_id)?
                        .path_with_query = p;
                    Ok(())
                })?;
                Ok(Some(ComponentVal::ok(None)))
            },
        )?;

        inst.func(
            "[method]outgoing-request.scheme",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(out_req_ty))],
                Some(ValType::option(scheme_ty.clone())),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let s = ctx.with_resources(|res| {
                    Ok(res
                        .get_payload::<HttpOutgoingRequest>(out_req_ty, h.table_id)?
                        .scheme
                        .clone())
                })?;
                Ok(Some(match s {
                    Some(sc) => ComponentVal::some(scheme_str_to_val(&sc)),
                    None => ComponentVal::none(),
                }))
            },
        )?;

        inst.func(
            "[method]outgoing-request.set-scheme",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(out_req_ty)),
                    ("scheme".into(), ValType::option(scheme_ty)),
                ],
                Some(ValType::result(None, None)),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let s = match args.get(1) {
                    Some(ComponentVal::Option(None)) => None,
                    Some(ComponentVal::Option(Some(v))) => Some(val_to_scheme_str(Some(v))?),
                    _ => {
                        return Err(component_err(ComponentError::canon(
                            "expected option<scheme>",
                        )));
                    }
                };
                ctx.with_resources(|res| {
                    res.get_payload_mut::<HttpOutgoingRequest>(out_req_ty, h.table_id)?
                        .scheme = s;
                    Ok(())
                })?;
                Ok(Some(ComponentVal::ok(None)))
            },
        )?;

        inst.func(
            "[method]outgoing-request.authority",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(out_req_ty))],
                Some(ValType::option(ValType::String)),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let a = ctx.with_resources(|res| {
                    Ok(res
                        .get_payload::<HttpOutgoingRequest>(out_req_ty, h.table_id)?
                        .authority
                        .clone())
                })?;
                Ok(Some(opt_string_val(a.as_deref())))
            },
        )?;

        inst.func(
            "[method]outgoing-request.set-authority",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(out_req_ty)),
                    ("authority".into(), ValType::option(ValType::String)),
                ],
                Some(ValType::result(None, None)),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let a = match args.get(1) {
                    Some(ComponentVal::Option(None)) => None,
                    Some(ComponentVal::Option(Some(v))) => {
                        let s = expect_string(Some(v))?;
                        if !is_valid_authority(&s) {
                            return Ok(Some(ComponentVal::err(None)));
                        }
                        Some(s)
                    }
                    _ => {
                        return Err(component_err(ComponentError::canon(
                            "expected option<string>",
                        )));
                    }
                };
                ctx.with_resources(|res| {
                    res.get_payload_mut::<HttpOutgoingRequest>(out_req_ty, h.table_id)?
                        .authority = a;
                    Ok(())
                })?;
                Ok(Some(ComponentVal::ok(None)))
            },
        )?;

        inst.func(
            "[method]outgoing-request.headers",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(out_req_ty))],
                Some(ValType::Own(fields_ty)),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let fh = ctx.with_resources(|res| {
                    let hdrs = res
                        .get_payload::<HttpOutgoingRequest>(out_req_ty, h.table_id)?
                        .headers
                        .clone_immutable();
                    res.new_host_own(fields_ty, hdrs)
                })?;
                Ok(Some(ComponentVal::Own(fh)))
            },
        )?;

        // --- request-options ---
        let opts_ty = ht.request_options;
        inst.func(
            "[constructor]request-options",
            ComponentFuncType::new(vec![], Some(ValType::Own(opts_ty))),
            move |ctx, _args| {
                let h = ctx.with_resources(|res| {
                    res.new_host_own(
                        opts_ty,
                        HttpRequestOptions {
                            connect_timeout_ns: None,
                            first_byte_timeout_ns: None,
                            between_bytes_timeout_ns: None,
                        },
                    )
                })?;
                Ok(Some(ComponentVal::Own(h)))
            },
        )?;

        for (get_name, set_name, field_idx) in [
            (
                "[method]request-options.connect-timeout",
                "[method]request-options.set-connect-timeout",
                0u8,
            ),
            (
                "[method]request-options.first-byte-timeout",
                "[method]request-options.set-first-byte-timeout",
                1u8,
            ),
            (
                "[method]request-options.between-bytes-timeout",
                "[method]request-options.set-between-bytes-timeout",
                2u8,
            ),
        ] {
            inst.func(
                get_name,
                ComponentFuncType::new(
                    vec![("self".into(), ValType::Borrow(opts_ty))],
                    Some(ValType::option(ValType::U64)),
                ),
                move |ctx, args| {
                    let h = expect_handle(args.first())?;
                    let v = ctx.with_resources(|res| {
                        let o = res.get_payload::<HttpRequestOptions>(opts_ty, h.table_id)?;
                        Ok(match field_idx {
                            0 => o.connect_timeout_ns,
                            1 => o.first_byte_timeout_ns,
                            _ => o.between_bytes_timeout_ns,
                        })
                    })?;
                    Ok(Some(match v {
                        Some(ns) => ComponentVal::some(ComponentVal::U64(ns)),
                        None => ComponentVal::none(),
                    }))
                },
            )?;
            inst.func(
                set_name,
                ComponentFuncType::new(
                    vec![
                        ("self".into(), ValType::Borrow(opts_ty)),
                        ("duration".into(), ValType::option(ValType::U64)),
                    ],
                    Some(ValType::result(None, None)),
                ),
                move |ctx, args| {
                    let h = expect_handle(args.first())?;
                    let v = match args.get(1) {
                        Some(ComponentVal::Option(None)) => None,
                        Some(ComponentVal::Option(Some(inner))) => match inner.as_ref() {
                            ComponentVal::U64(ns) => Some(*ns),
                            _ => {
                                return Err(component_err(ComponentError::canon("expected u64")));
                            }
                        },
                        _ => {
                            return Err(component_err(ComponentError::canon(
                                "expected option<u64>",
                            )));
                        }
                    };
                    ctx.with_resources(|res| {
                        let o = res.get_payload_mut::<HttpRequestOptions>(opts_ty, h.table_id)?;
                        match field_idx {
                            0 => o.connect_timeout_ns = v,
                            1 => o.first_byte_timeout_ns = v,
                            _ => o.between_bytes_timeout_ns = v,
                        }
                        Ok(())
                    })?;
                    Ok(Some(ComponentVal::ok(None)))
                },
            )?;
        }

        // --- response-outparam ---
        let outparam_ty = ht.response_outparam;
        let out_resp_ty = ht.outgoing_response;
        inst.func(
            "[static]response-outparam.set",
            ComponentFuncType::new(
                vec![
                    ("param".into(), ValType::Own(outparam_ty)),
                    (
                        "response".into(),
                        ValType::result(Some(ValType::Own(out_resp_ty)), Some(err_ty.clone())),
                    ),
                ],
                None,
            ),
            move |ctx, args| {
                let param_h = expect_handle(args.first())?;
                let (slot, notify) = ctx.with_resources(|res| {
                    let p =
                        res.get_payload::<HttpResponseOutparam>(outparam_ty, param_h.table_id)?;
                    let pair = (Arc::clone(&p.slot), p.notify.clone());
                    let _ = res.drop_handle(outparam_ty, param_h.table_id)?;
                    Ok(pair)
                })?;
                let outcome = match args.get(1) {
                    Some(ComponentVal::Result(Ok(Some(resp_val)))) => {
                        let resp_h = expect_handle(Some(resp_val))?;
                        let captured = ctx.with_resources(|res| {
                            let r = res
                                .get_payload::<HttpOutgoingResponse>(out_resp_ty, resp_h.table_id)?;
                            if !r.body_taken {
                                let mut g = r.body_buf.lock().unwrap_or_else(|e| e.into_inner());
                                g.finished = true;
                                g.closed = true;
                                drop(g);
                                let _ = r.stream_out.mark_finished(None);
                            }
                            let cap = HttpResponseSlot {
                                status: r.status,
                                headers: r.headers.entries.clone(),
                                body_buf: Arc::clone(&r.body_buf),
                                stream_out: Arc::clone(&r.stream_out),
                            };
                            let _ = res.drop_handle(out_resp_ty, resp_h.table_id)?;
                            Ok(cap)
                        })?;
                        if let Some(n) = &notify {
                            captured.stream_out.attach_to_response(Arc::clone(n));
                        }
                        Ok(captured)
                    }
                    Some(ComponentVal::Result(Err(err_val))) => {
                        Err(format!("component returned HTTP error: {err_val:?}"))
                    }
                    _ => {
                        return Err(component_err(ComponentError::canon(
                            "response-outparam.set expected result<own<outgoing-response>, error-code>",
                        )));
                    }
                };
                *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(outcome);
                if let Some(n) = notify {
                    n.wake();
                }
                Ok(None)
            },
        )?;

        // --- incoming-response ---
        let in_resp_ty = ht.incoming_response;
        inst.func(
            "[method]incoming-response.status",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(in_resp_ty))],
                Some(ValType::U16),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let st = ctx.with_resources(|res| {
                    Ok(res
                        .get_payload::<HttpIncomingResponse>(in_resp_ty, h.table_id)?
                        .status)
                })?;
                Ok(Some(ComponentVal::U16(st)))
            },
        )?;

        inst.func(
            "[method]incoming-response.headers",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(in_resp_ty))],
                Some(ValType::Own(fields_ty)),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let fh = ctx.with_resources(|res| {
                    let hdrs = res
                        .get_payload::<HttpIncomingResponse>(in_resp_ty, h.table_id)?
                        .headers
                        .clone_immutable();
                    res.new_host_own(fields_ty, hdrs)
                })?;
                Ok(Some(ComponentVal::Own(fh)))
            },
        )?;

        inst.func(
            "[method]incoming-response.consume",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(in_resp_ty))],
                Some(ValType::result(Some(ValType::Own(in_body_ty)), None)),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let bh = ctx.with_resources(|res| {
                    let r = res.get_payload_mut::<HttpIncomingResponse>(in_resp_ty, h.table_id)?;
                    let Some(body) = r.body.take() else {
                        return Ok(None);
                    };
                    let trailers = r.trailers.take();
                    let bh = res.new_host_own(
                        in_body_ty,
                        HttpIncomingBody {
                            source: Some(IncomingBodySource::Buffered {
                                data: body,
                                trailers: trailers.clone(),
                            }),
                            trailers: Some(FutureTrailersSource::Buffered(Some(trailers))),
                        },
                    )?;
                    Ok(Some(bh))
                })?;
                match bh {
                    Some(bh) => Ok(Some(ComponentVal::ok(Some(ComponentVal::Own(bh))))),
                    None => Ok(Some(ComponentVal::err(None))),
                }
            },
        )?;

        // --- incoming-body ---
        let in_stream_ty = io_types.input_stream;
        let fut_tr_ty = ht.future_trailers;
        inst.func(
            "[method]incoming-body.stream",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(in_body_ty))],
                Some(ValType::result(Some(ValType::Own(in_stream_ty)), None)),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let sh = ctx.with_resources(|res| {
                    let b = res.get_payload_mut::<HttpIncomingBody>(in_body_ty, h.table_id)?;
                    let Some(source) = b.source.take() else {
                        return Ok(None);
                    };
                    let sh = match source {
                        IncomingBodySource::Buffered { data, .. } => res.new_host_own(
                            in_stream_ty,
                            WasiInputStream::Memory(Arc::new(Mutex::new(
                                MemoryInputStreamBuffer::new(data),
                            ))),
                        )?,
                        IncomingBodySource::Streaming(state) => {
                            res.new_host_own(in_stream_ty, StreamingHttpInputStream { state })?
                        }
                    };
                    Ok(Some(sh))
                })?;
                match sh {
                    Some(sh) => Ok(Some(ComponentVal::ok(Some(ComponentVal::Own(sh))))),
                    None => Ok(Some(ComponentVal::err(None))),
                }
            },
        )?;

        inst.func(
            "[static]incoming-body.finish",
            ComponentFuncType::new(
                vec![("this".into(), ValType::Own(in_body_ty))],
                Some(ValType::Own(fut_tr_ty)),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let fh = ctx.with_resources(|res| {
                    let source = res
                        .get_payload_mut::<HttpIncomingBody>(in_body_ty, h.table_id)?
                        .trailers
                        .take()
                        .unwrap_or(FutureTrailersSource::Buffered(Some(None)));
                    if let FutureTrailersSource::Streaming(state) = &source {
                        state.start_discarding();
                    }
                    let _ = res.drop_handle(in_body_ty, h.table_id)?;
                    res.new_host_own(fut_tr_ty, HttpFutureTrailers { source })
                })?;
                Ok(Some(ComponentVal::Own(fh)))
            },
        )?;

        // --- future-trailers ---
        let poll_ty = io_types.pollable;
        inst.func(
            "[method]future-trailers.subscribe",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(fut_tr_ty))],
                Some(ValType::Own(poll_ty)),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let p = ctx.with_resources(|res| {
                    let f = res.get_payload::<HttpFutureTrailers>(fut_tr_ty, h.table_id)?;
                    let pollable = match &f.source {
                        FutureTrailersSource::Buffered(_) => WasiPollable::Immediate,
                        FutureTrailersSource::Streaming(state) => WasiPollable::HttpFuture(
                            HttpFutureState::for_stream_trailers(Arc::clone(state)),
                        ),
                    };
                    res.new_host_own(poll_ty, pollable)
                })?;
                Ok(Some(ComponentVal::Own(p)))
            },
        )?;

        inst.func(
            "[method]future-trailers.get",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(fut_tr_ty))],
                Some(ValType::option(ValType::result(
                    Some(ValType::result(
                        Some(ValType::option(ValType::Own(fields_ty))),
                        Some(err_ty.clone()),
                    )),
                    None,
                ))),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                enum TrailerPollVal {
                    Pending,
                    AlreadyTaken,
                    Ok(Option<ResourceHandle>),
                    Err(HttpErrorCode),
                }
                let tr = ctx.with_resources(|res| {
                    let f = res.get_payload_mut::<HttpFutureTrailers>(fut_tr_ty, h.table_id)?;
                    match &mut f.source {
                        FutureTrailersSource::Buffered(slot) => {
                            let Some(opt_tr) = slot.take() else {
                                return Ok(TrailerPollVal::AlreadyTaken);
                            };
                            let fields_opt = match opt_tr {
                                Some(pairs) => {
                                    let hf = HttpFields::from_entries(
                                        pairs,
                                        true,
                                        max_headers,
                                        max_header_bytes,
                                    )
                                    .unwrap_or_else(|_| {
                                        HttpFields::new(max_headers, max_header_bytes)
                                    });
                                    Some(res.new_host_own(fields_ty, hf)?)
                                }
                                None => None,
                            };
                            Ok(TrailerPollVal::Ok(fields_opt))
                        }
                        FutureTrailersSource::Streaming(state) => {
                            let state = Arc::clone(state);
                            match state.take_trailers() {
                                TakeTrailersOutcome::Pending => Ok(TrailerPollVal::Pending),
                                TakeTrailersOutcome::AlreadyTaken => {
                                    Ok(TrailerPollVal::AlreadyTaken)
                                }
                                TakeTrailersOutcome::Ready(Ok(opt_tr)) => {
                                    let fields_opt = match opt_tr {
                                        Some(pairs) => {
                                            let hf = HttpFields::from_entries(
                                                pairs,
                                                true,
                                                max_headers,
                                                max_header_bytes,
                                            )
                                            .unwrap_or_else(|_| {
                                                HttpFields::new(max_headers, max_header_bytes)
                                            });
                                            Some(res.new_host_own(fields_ty, hf)?)
                                        }
                                        None => None,
                                    };
                                    Ok(TrailerPollVal::Ok(fields_opt))
                                }
                                TakeTrailersOutcome::Ready(Err(code)) => {
                                    Ok(TrailerPollVal::Err(code))
                                }
                            }
                        }
                    }
                })?;
                match tr {
                    TrailerPollVal::Pending => Ok(Some(ComponentVal::none())),
                    TrailerPollVal::AlreadyTaken => {
                        Ok(Some(ComponentVal::some(ComponentVal::err(None))))
                    }
                    TrailerPollVal::Ok(Some(fh)) => {
                        Ok(Some(ComponentVal::some(ComponentVal::ok(Some(
                            ComponentVal::ok(Some(ComponentVal::some(ComponentVal::Own(fh)))),
                        )))))
                    }
                    TrailerPollVal::Ok(None) => Ok(Some(ComponentVal::some(ComponentVal::ok(
                        Some(ComponentVal::ok(Some(ComponentVal::none()))),
                    )))),
                    TrailerPollVal::Err(code) => Ok(Some(ComponentVal::some(ComponentVal::ok(
                        Some(ComponentVal::err(Some(code.to_val()))),
                    )))),
                }
            },
        )?;

        // --- outgoing-response ---
        inst.func(
            "[constructor]outgoing-response",
            ComponentFuncType::new(
                vec![("headers".into(), ValType::Own(fields_ty))],
                Some(ValType::Own(out_resp_ty)),
            ),
            move |ctx, args| {
                let fh = expect_handle(args.first())?;
                let rh = ctx.with_resources(|res| {
                    let hdrs = res
                        .get_payload::<HttpFields>(fields_ty, fh.table_id)?
                        .clone_mutable();
                    let _ = res.drop_handle(fields_ty, fh.table_id)?;
                    res.new_host_own(
                        out_resp_ty,
                        HttpOutgoingResponse {
                            status: 200,
                            headers: hdrs,
                            body_buf: Arc::new(Mutex::new(MemoryOutputStreamBuffer::new(
                                max_body_bytes,
                            ))),
                            stream_out: StreamingOutputState::new(max_body_bytes),
                            body_taken: false,
                        },
                    )
                })?;
                Ok(Some(ComponentVal::Own(rh)))
            },
        )?;

        inst.func(
            "[method]outgoing-response.status-code",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(out_resp_ty))],
                Some(ValType::U16),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let s = ctx.with_resources(|res| {
                    Ok(res
                        .get_payload::<HttpOutgoingResponse>(out_resp_ty, h.table_id)?
                        .status)
                })?;
                Ok(Some(ComponentVal::U16(s)))
            },
        )?;

        inst.func(
            "[method]outgoing-response.set-status-code",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(out_resp_ty)),
                    ("status-code".into(), ValType::U16),
                ],
                Some(ValType::result(None, None)),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let code = expect_u16(args.get(1))?;
                if !(100..=599).contains(&code) {
                    return Ok(Some(ComponentVal::err(None)));
                }
                ctx.with_resources(|res| {
                    res.get_payload_mut::<HttpOutgoingResponse>(out_resp_ty, h.table_id)?
                        .status = code;
                    Ok(())
                })?;
                Ok(Some(ComponentVal::ok(None)))
            },
        )?;

        inst.func(
            "[method]outgoing-response.headers",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(out_resp_ty))],
                Some(ValType::Own(fields_ty)),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let fh = ctx.with_resources(|res| {
                    let hdrs = res
                        .get_payload::<HttpOutgoingResponse>(out_resp_ty, h.table_id)?
                        .headers
                        .clone_immutable();
                    res.new_host_own(fields_ty, hdrs)
                })?;
                Ok(Some(ComponentVal::Own(fh)))
            },
        )?;

        inst.func(
            "[method]outgoing-response.body",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(out_resp_ty))],
                Some(ValType::result(Some(ValType::Own(out_body_ty)), None)),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let bh = ctx.with_resources(|res| {
                    let r = res.get_payload_mut::<HttpOutgoingResponse>(out_resp_ty, h.table_id)?;
                    if r.body_taken {
                        return Ok(None);
                    }
                    r.body_taken = true;
                    let buf = Arc::clone(&r.body_buf);
                    let stream_out = Arc::clone(&r.stream_out);
                    let bh = res.new_host_own(
                        out_body_ty,
                        HttpOutgoingBody {
                            buf,
                            stream_out: Some(stream_out),
                            notify: Arc::new(Condvar::new()),
                            stream_taken: false,
                        },
                    )?;
                    Ok(Some(bh))
                })?;
                match bh {
                    Some(bh) => Ok(Some(ComponentVal::ok(Some(ComponentVal::Own(bh))))),
                    None => Ok(Some(ComponentVal::err(None))),
                }
            },
        )?;

        // --- outgoing-body ---
        let out_stream_ty = io_types.output_stream;
        inst.func(
            "[method]outgoing-body.write",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(out_body_ty))],
                Some(ValType::result(Some(ValType::Own(out_stream_ty)), None)),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let sh = ctx.with_resources(|res| {
                    let b = res.get_payload_mut::<HttpOutgoingBody>(out_body_ty, h.table_id)?;
                    if b.stream_taken {
                        return Ok(None);
                    }
                    b.stream_taken = true;
                    let buf = Arc::clone(&b.buf);
                    let sh = res.new_host_own(
                        out_stream_ty,
                        WasiOutputStream::Memory {
                            buf,
                            write_permit: 0,
                        },
                    )?;
                    Ok(Some(sh))
                })?;
                match sh {
                    Some(sh) => Ok(Some(ComponentVal::ok(Some(ComponentVal::Own(sh))))),
                    None => Ok(Some(ComponentVal::err(None))),
                }
            },
        )?;

        inst.func(
            "[static]outgoing-body.finish",
            ComponentFuncType::new(
                vec![
                    ("this".into(), ValType::Own(out_body_ty)),
                    ("trailers".into(), ValType::option(ValType::Own(fields_ty))),
                ],
                Some(ValType::result(None, Some(err_ty.clone()))),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let trailers = match args.get(1) {
                    Some(ComponentVal::Option(Some(tr_val))) => {
                        let tr_h = expect_handle(Some(tr_val))?;
                        ctx.with_resources(|res| {
                            let entries = res
                                .get_payload::<HttpFields>(fields_ty, tr_h.table_id)?
                                .entries
                                .clone();
                            let _ = res.drop_handle(fields_ty, tr_h.table_id)?;
                            Ok(if entries.is_empty() {
                                None
                            } else {
                                Some(entries)
                            })
                        })?
                    }
                    _ => None,
                };
                let finish_res: std::result::Result<(), HttpErrorCode> =
                    ctx.with_resources(|res| {
                        let (buf, stream_out, notify) = {
                            let ob =
                                res.get_payload::<HttpOutgoingBody>(out_body_ty, h.table_id)?;
                            (
                                Arc::clone(&ob.buf),
                                ob.stream_out.clone(),
                                Arc::clone(&ob.notify),
                            )
                        };
                        let validation = if let Some(ref tr) = trailers {
                            validate_trailer_fields(tr)
                        } else {
                            Ok(())
                        };
                        let outcome = match validation {
                            Err(code) => Err(code),
                            Ok(()) => {
                                if let Some(ref so) = stream_out {
                                    so.mark_finished(trailers.clone())
                                } else {
                                    Ok(())
                                }
                            }
                        };
                        match outcome {
                            Ok(()) => {
                                let mut g = buf.lock().unwrap_or_else(|e| e.into_inner());
                                g.trailers = trailers;
                                g.finished = true;
                                g.closed = true;
                                notify.notify_all();
                            }
                            Err(_) => {
                                {
                                    let mut g = buf.lock().unwrap_or_else(|e| e.into_inner());
                                    if !g.finished {
                                        g.aborted = true;
                                        g.closed = true;
                                        notify.notify_all();
                                    }
                                }
                                if let Some(ref so) = stream_out {
                                    so.mark_aborted_if_unfinished();
                                }
                            }
                        }
                        let _ = res.drop_handle(out_body_ty, h.table_id)?;
                        Ok(outcome)
                    })?;
                match finish_res {
                    Ok(()) => Ok(Some(ComponentVal::ok(None))),
                    Err(code) => Ok(Some(ComponentVal::err(Some(code.to_val())))),
                }
            },
        )?;

        // --- future-incoming-response ---
        let fut_resp_ty = ht.future_incoming_response;
        inst.func(
            "[method]future-incoming-response.subscribe",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(fut_resp_ty))],
                Some(ValType::Own(poll_ty)),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let p = ctx.with_resources(|res| {
                    let state = Arc::clone(
                        res.get_payload::<Arc<HttpFutureState>>(fut_resp_ty, h.table_id)?,
                    );
                    res.new_host_own(poll_ty, WasiPollable::HttpFuture(state))
                })?;
                Ok(Some(ComponentVal::Own(p)))
            },
        )?;

        inst.func(
            "[method]future-incoming-response.get",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(fut_resp_ty))],
                Some(ValType::option(ValType::result(
                    Some(ValType::result(
                        Some(ValType::Own(in_resp_ty)),
                        Some(err_ty.clone()),
                    )),
                    None,
                ))),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let state = ctx.with_resources(|res| {
                    Ok(Arc::clone(res.get_payload::<Arc<HttpFutureState>>(
                        fut_resp_ty,
                        h.table_id,
                    )?))
                })?;
                let Some(taken_res) = state.take_outbound_outcome() else {
                    return Ok(Some(ComponentVal::none()));
                };
                let Ok(outcome) = taken_res else {
                    return Ok(Some(ComponentVal::some(ComponentVal::err(None))));
                };
                match outcome {
                    Ok((resp, trailers)) => {
                        let fields = HttpFields::from_entries(
                            resp.headers,
                            true,
                            max_headers,
                            max_header_bytes,
                        )
                        .unwrap_or_else(|_| HttpFields::new(max_headers, max_header_bytes));
                        let rh = ctx.with_resources(|res| {
                            res.new_host_own(
                                in_resp_ty,
                                HttpIncomingResponse {
                                    status: resp.status,
                                    headers: fields,
                                    body: Some(resp.body),
                                    trailers,
                                },
                            )
                        })?;
                        Ok(Some(ComponentVal::some(ComponentVal::ok(Some(
                            ComponentVal::ok(Some(ComponentVal::Own(rh))),
                        )))))
                    }
                    Err(code) => Ok(Some(ComponentVal::some(ComponentVal::ok(Some(
                        ComponentVal::err(Some(code.to_val())),
                    ))))),
                }
            },
        )?;
    }

    // -------------------------------------------------------------------------
    // wasi:http/outgoing-handler@0.2.0
    // -------------------------------------------------------------------------
    {
        let inst = linker.instance(WASI_HTTP_OUTGOING_HANDLER);
        inst.resource(
            "outgoing-request",
            ht.outgoing_request,
            NativeResourceDestructor::None,
        )?;
        inst.resource(
            "request-options",
            ht.request_options,
            NativeResourceDestructor::None,
        )?;
        inst.resource(
            "future-incoming-response",
            ht.future_incoming_response,
            NativeResourceDestructor::None,
        )?;
        inst.ty("error-code", ComponentType::Val(err_ty.clone()));

        let out_req_ty = ht.outgoing_request;
        let opts_ty = ht.request_options;
        let fut_resp_ty = ht.future_incoming_response;

        inst.func(
            "handle",
            ComponentFuncType::new(
                vec![
                    ("request".into(), ValType::Own(out_req_ty)),
                    ("options".into(), ValType::option(ValType::Own(opts_ty))),
                ],
                Some(ValType::result(
                    Some(ValType::Own(fut_resp_ty)),
                    Some(err_ty),
                )),
            ),
            move |ctx, args| {
                let req_h = expect_handle(args.first())?;
                let (opt_connect, opt_first_byte, opt_between_bytes) = match args.get(1) {
                    Some(ComponentVal::Option(Some(opt_val))) => {
                        let oh = expect_handle(Some(opt_val))?;
                        ctx.with_resources(|res| {
                            let o = res.get_payload::<HttpRequestOptions>(opts_ty, oh.table_id)?;
                            let ct = o.connect_timeout_ns.map(Duration::from_nanos);
                            let fb = o.first_byte_timeout_ns.map(Duration::from_nanos);
                            let bb = o.between_bytes_timeout_ns.map(Duration::from_nanos);
                            let _ = res.drop_handle(opts_ty, oh.table_id)?;
                            Ok((ct, fb, bb))
                        })?
                    }
                    _ => (None, None, None),
                };

                let (
                    method,
                    scheme,
                    authority,
                    path_with_query,
                    headers,
                    body_buf,
                    body_notify,
                    body_taken,
                ) = ctx.with_resources(|res| {
                    let r = res.get_payload::<HttpOutgoingRequest>(out_req_ty, req_h.table_id)?;
                    let tuple = (
                        r.method.clone(),
                        r.scheme.clone().unwrap_or_else(|| "http".into()),
                        r.authority.clone(),
                        r.path_with_query.clone().unwrap_or_else(|| "/".into()),
                        r.headers.entries.clone(),
                        Arc::clone(&r.body_buf),
                        Arc::clone(&r.body_notify),
                        r.body_taken,
                    );
                    let _ = res.drop_handle(out_req_ty, req_h.table_id)?;
                    Ok(tuple)
                })?;

                let Some(authority) = authority else {
                    return Ok(Some(ComponentVal::err(Some(
                        HttpErrorCode::HttpProtocolError.to_val(),
                    ))));
                };
                let default_port = if scheme.eq_ignore_ascii_case("https") {
                    #[cfg(feature = "tls")]
                    {
                        443u16
                    }
                    #[cfg(not(feature = "tls"))]
                    {
                        return Ok(Some(ComponentVal::err(Some(
                            HttpErrorCode::TlsProtocolError.to_val(),
                        ))));
                    }
                } else if scheme.eq_ignore_ascii_case("http") {
                    80u16
                } else {
                    return Ok(Some(ComponentVal::err(Some(
                        HttpErrorCode::HttpProtocolError.to_val(),
                    ))));
                };
                let (host, port) = match parse_authority(&authority, default_port) {
                    Ok(hp) => hp,
                    Err(code) => return Ok(Some(ComponentVal::err(Some(code.to_val())))),
                };
                if !policy.permits_host_port(&host, port) {
                    return Ok(Some(ComponentVal::err(Some(
                        HttpErrorCode::HttpRequestDenied.to_val(),
                    ))));
                }

                // Acquire bounded in-flight request slot.
                let acquired = loop {
                    let cur = inflight.load(Ordering::Acquire);
                    if cur >= max_inflight {
                        break None;
                    }
                    if inflight
                        .compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                    {
                        break Some(InflightHttpGuard {
                            active: Arc::clone(&inflight),
                        });
                    }
                };
                let Some(guard) = acquired else {
                    return Ok(Some(ComponentVal::err(Some(
                        HttpErrorCode::ConnectionLimitReached.to_val(),
                    ))));
                };

                let eff_connect = opt_connect.unwrap_or(connect_timeout).min(connect_timeout);
                let eff_first_byte = opt_first_byte.unwrap_or(io_timeout).min(io_timeout);
                let eff_between_bytes = opt_between_bytes.unwrap_or(io_timeout).min(io_timeout);
                let eff_write = opt_between_bytes
                    .or(opt_first_byte)
                    .unwrap_or(io_timeout)
                    .min(io_timeout);

                let future_state = spawn_outbound_http_request(
                    method,
                    scheme,
                    authority,
                    path_with_query,
                    headers,
                    body_buf,
                    body_notify,
                    body_taken,
                    policy.clone(),
                    Arc::clone(&pool),
                    #[cfg(feature = "tls")]
                    h2_pool.clone(),
                    tls_cfg.clone(),
                    eff_connect,
                    eff_first_byte,
                    eff_between_bytes,
                    eff_write,
                    max_headers,
                    max_header_bytes,
                    max_body_bytes,
                    guard,
                );
                let fh = ctx.with_resources(|res| res.new_host_own(fut_resp_ty, future_state))?;
                Ok(Some(ComponentVal::ok(Some(ComponentVal::Own(fh)))))
            },
        )?;
    }

    Ok(ht)
}

// -----------------------------------------------------------------------------
// Host-Driven `wasi:http/incoming-handler@0.2.0` Execution & HTTP/1.1 Server
// -----------------------------------------------------------------------------

fn resolve_incoming_handler_resource_ids<T>(
    instance: &NativeComponentInstance<T>,
) -> Result<(ResourceTypeId, ResourceTypeId)> {
    let iface = instance.get_instance(WASI_HTTP_INCOMING_HANDLER)?;
    let handle_fn = iface.get_func("handle").ok_or_else(|| {
        component_err(ComponentError::link(format!(
            "missing 'handle' function on exported interface '{WASI_HTTP_INCOMING_HANDLER}'"
        )))
    })?;
    let ty = handle_fn.ty();
    if ty.params.len() != 2 {
        return Err(component_err(ComponentError::link(
            "wasi:http/incoming-handler::handle must take 2 parameters",
        )));
    }
    let ValType::Own(req_ty) = ty.params[0].1 else {
        return Err(component_err(ComponentError::link(
            "incoming-handler::handle param 0 must be own<incoming-request>",
        )));
    };
    let ValType::Own(out_ty) = ty.params[1].1 else {
        return Err(component_err(ComponentError::link(
            "incoming-handler::handle param 1 must be own<response-outparam>",
        )));
    };
    Ok((req_ty, out_ty))
}

fn prepare_incoming_handler_call<T>(
    instance: &NativeComponentInstance<T>,
    request: HttpRequest,
) -> Result<(ResourceHandle, ResourceHandle, HttpResponseSlotCell)> {
    let max_headers = request.headers.len().max(256);
    let req_header_bytes: usize = request.headers.iter().map(|(k, v)| k.len() + v.len()).sum();
    let max_header_bytes = req_header_bytes.max(64 * 1024);
    prepare_incoming_handler_call_with_options(
        instance,
        request,
        None,
        max_headers,
        max_header_bytes,
    )
}

fn prepare_incoming_handler_call_with_options<T>(
    instance: &NativeComponentInstance<T>,
    request: HttpRequest,
    trailers: Option<HeaderList>,
    max_headers: usize,
    max_header_bytes: usize,
) -> Result<(ResourceHandle, ResourceHandle, HttpResponseSlotCell)> {
    prepare_incoming_handler_call_with_body_source(
        instance,
        request.method,
        request.scheme,
        request.authority,
        request.path_with_query,
        request.headers,
        IncomingBodySource::Buffered {
            data: request.body,
            trailers,
        },
        max_headers,
        max_header_bytes,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn prepare_incoming_handler_call_with_body_source<T>(
    instance: &NativeComponentInstance<T>,
    method: String,
    scheme: String,
    authority: String,
    path_with_query: String,
    headers: HeaderList,
    body_source: IncomingBodySource,
    max_headers: usize,
    max_header_bytes: usize,
    notify: Option<Arc<OutparamNotify>>,
) -> Result<(ResourceHandle, ResourceHandle, HttpResponseSlotCell)> {
    let (req_ty, outparam_ty) = resolve_incoming_handler_resource_ids(instance)?;
    let fields =
        HttpFields::from_entries(headers, true, max_headers, max_header_bytes).map_err(|_| {
            component_err(ComponentError::canon(
                "invalid incoming HTTP request headers",
            ))
        })?;
    let slot = Arc::new(Mutex::new(None));
    let mut guard = instance
        .resources()
        .lock()
        .map_err(|_| component_err(ComponentError::resource("resource table poisoned")))?;
    let req_h = guard
        .new_host_own(
            req_ty,
            HttpIncomingRequest {
                method,
                scheme: Some(scheme),
                authority: Some(authority),
                path_with_query: Some(path_with_query),
                headers: fields,
                body: Some(body_source),
            },
        )
        .map_err(component_err)?;
    let out_h = match guard.new_host_own(
        outparam_ty,
        HttpResponseOutparam {
            slot: Arc::clone(&slot),
            notify,
        },
    ) {
        Ok(h) => h,
        Err(e) => {
            let _ = guard.drop_handle(req_ty, req_h.table_id);
            return Err(component_err(e));
        }
    };
    Ok((req_h, out_h, slot))
}

fn finalize_incoming_handler_response_with_trailers(
    slot: &Arc<Mutex<Option<std::result::Result<HttpResponseSlot, String>>>>,
) -> Result<(HttpResponse, Option<HeaderList>)> {
    let captured = slot
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .ok_or_else(|| {
            component_err(ComponentError::canon(
                "component incoming-handler::handle returned without setting response-outparam",
            ))
        })?;
    match captured {
        Ok(resp) => {
            let (body, trailers) = {
                let g = resp.body_buf.lock().unwrap_or_else(|e| e.into_inner());
                (g.data.clone(), g.trailers.clone())
            };
            Ok((
                HttpResponse {
                    status: resp.status,
                    headers: resp.headers,
                    body,
                },
                trailers,
            ))
        }
        Err(msg) => Err(component_err(ComponentError::canon(msg))),
    }
}

fn finalize_incoming_handler_response(
    slot: &Arc<Mutex<Option<std::result::Result<HttpResponseSlot, String>>>>,
) -> Result<HttpResponse> {
    finalize_incoming_handler_response_with_trailers(slot).map(|(resp, _)| resp)
}

/// Invokes a component's exported `wasi:http/incoming-handler@0.2.0::handle` function with
/// `request` and returns the [`HttpResponse`] written to `response-outparam`.
pub fn run_wasi_http_incoming_handler<T>(
    mut store: impl AsContextMut<Data = T>,
    instance: &NativeComponentInstance<T>,
    request: HttpRequest,
) -> Result<HttpResponse> {
    let (req_h, out_h, slot) = prepare_incoming_handler_call(instance, request)?;
    instance.call_interface(
        &mut store,
        WASI_HTTP_INCOMING_HANDLER,
        "handle",
        &[ComponentVal::Own(req_h), ComponentVal::Own(out_h)],
    )?;
    finalize_incoming_handler_response(&slot)
}

/// Asynchronous version of [`run_wasi_http_incoming_handler`] executing the component's
/// `wasi:http/incoming-handler@0.2.0::handle` on a managed guest fiber.
pub fn run_wasi_http_incoming_handler_async<'a, T: Send + 'static>(
    store: &'a mut Store<T>,
    instance: &'a NativeComponentInstance<T>,
    request: HttpRequest,
) -> ComponentCallAsync<'a, HttpResponse> {
    ComponentCallAsync::new(async move {
        let (req_h, out_h, slot) = prepare_incoming_handler_call(instance, request)?;
        instance
            .call_interface_async(
                store,
                WASI_HTTP_INCOMING_HANDLER,
                "handle",
                &[ComponentVal::Own(req_h), ComponentVal::Own(out_h)],
            )
            .await?;
        finalize_incoming_handler_response(&slot)
    })
}

// -----------------------------------------------------------------------------
// Streaming HTTP Stream Hooks for `serve_wasi_http`
// -----------------------------------------------------------------------------

fn expect_u64_arg(v: Option<&ComponentVal>) -> Result<u64> {
    match v {
        Some(ComponentVal::U64(n)) => Ok(*n),
        _ => Err(component_err(ComponentError::canon("expected u64"))),
    }
}

fn http_stream_closed_val() -> ComponentVal {
    ComponentVal::variant(1, "closed", None)
}

fn make_http_stream_failed(
    resources: &Arc<Mutex<wtime_component::ResourceTable>>,
    err_ty: ResourceTypeId,
    message: String,
    code: Option<HttpErrorCode>,
) -> Result<ComponentVal> {
    let mut guard = resources
        .lock()
        .map_err(|_| component_err(ComponentError::resource("resource table lock poisoned")))?;
    let err_h = guard
        .new_host_own(err_ty, HttpIoErrorResource { message, code })
        .map_err(component_err)?;
    Ok(ComponentVal::variant(
        0,
        "last-operation-failed",
        Some(ComponentVal::Own(err_h)),
    ))
}

struct AsyncStreamingHttpReadFuture {
    state: Arc<StreamingIncomingBodyState>,
    want: usize,
}

impl Future for AsyncStreamingHttpReadFuture {
    type Output = std::result::Result<Option<Vec<u8>>, HttpErrorCode>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let (outcome, pump) = {
            let mut g = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
            if !g.buf.is_empty() {
                if self.want == 0 {
                    (Some(Ok(Some(Vec::new()))), None)
                } else {
                    let take = g.buf.len().min(self.want);
                    let mut out = Vec::with_capacity(take);
                    for _ in 0..take {
                        if let Some(b) = g.buf.pop_front() {
                            out.push(b);
                        }
                    }
                    let wake_pump = if g.pump_backpressured && g.buf.len() < STREAM_BODY_HIGH_WATER
                    {
                        g.pump_backpressured = false;
                        g.pump_waker.take()
                    } else {
                        None
                    };
                    (Some(Ok(Some(out))), wake_pump)
                }
            } else if let Some(err) = g.error.clone() {
                (Some(Err(err)), None)
            } else if g.eof {
                (Some(Ok(None)), None)
            } else if self.want == 0 {
                (Some(Ok(Some(Vec::new()))), None)
            } else {
                store_waker(&mut g.reader_waker, cx.waker());
                (None, None)
            }
        };
        if let Some(p) = pump {
            p.wake();
        }
        match outcome {
            Some(res) => Poll::Ready(res),
            None => Poll::Pending,
        }
    }
}

struct AsyncStreamingHttpWriteAndFlushFuture {
    state: Arc<StreamingOutputState>,
    data: Vec<u8>,
    offset: usize,
    flush_target: Option<usize>,
}

impl Future for AsyncStreamingHttpWriteAndFlushFuture {
    type Output = std::result::Result<(), OutputWriteErr>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let (res, notify) = {
            let mut g = this.state.inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.closed || g.aborted {
                (Some(Err(OutputWriteErr::Closed)), None)
            } else if let Some(err) = g.error.clone() {
                (Some(Err(OutputWriteErr::Failed(err))), None)
            } else {
                let mut pushed_any = false;
                let mut exceeded = false;
                while this.offset < this.data.len() {
                    let rem_total = g.max_bytes.saturating_sub(g.total_written);
                    if rem_total == 0 {
                        exceeded = true;
                        break;
                    }
                    let avail = if g.attached {
                        STREAM_BODY_HIGH_WATER
                            .saturating_sub(g.pending.len())
                            .min(rem_total)
                    } else {
                        rem_total
                    };
                    if avail == 0 {
                        break;
                    }
                    let take = avail.min(this.data.len() - this.offset);
                    g.pending
                        .extend(&this.data[this.offset..this.offset + take]);
                    g.total_written = g.total_written.saturating_add(take);
                    this.offset += take;
                    pushed_any = true;
                }
                if exceeded {
                    let notify = if pushed_any {
                        g.pump_notify.clone()
                    } else {
                        None
                    };
                    (
                        Some(Err(OutputWriteErr::Failed(format!(
                            "HTTP response body exceeded max_http_body_bytes ({})",
                            g.max_bytes
                        )))),
                        notify,
                    )
                } else if this.offset < this.data.len() {
                    store_waker(&mut g.writer_waker, cx.waker());
                    let notify = if pushed_any {
                        g.pump_notify.clone()
                    } else {
                        None
                    };
                    (None, notify)
                } else if !g.attached {
                    (Some(Ok(())), None)
                } else {
                    let target = *this.flush_target.get_or_insert(g.total_written);
                    let advanced = target > g.flush_target;
                    if advanced {
                        g.flush_target = target;
                    }
                    if g.flushed_bytes >= target {
                        (Some(Ok(())), None)
                    } else {
                        store_waker(&mut g.writer_waker, cx.waker());
                        let notify = if pushed_any || advanced {
                            g.pump_notify.clone()
                        } else {
                            None
                        };
                        (None, notify)
                    }
                }
            }
        };
        if let Some(n) = notify {
            n.wake();
        }
        match res {
            Some(r) => Poll::Ready(r),
            None => Poll::Pending,
        }
    }
}

struct AsyncStreamingHttpFlushFuture {
    state: Arc<StreamingOutputState>,
    target: Option<usize>,
}

impl Future for AsyncStreamingHttpFlushFuture {
    type Output = std::result::Result<(), OutputWriteErr>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let (res, notify) = {
            let mut g = this.state.inner.lock().unwrap_or_else(|e| e.into_inner());
            if g.closed || g.aborted {
                (Some(Err(OutputWriteErr::Closed)), None)
            } else if let Some(err) = g.error.clone() {
                (Some(Err(OutputWriteErr::Failed(err))), None)
            } else if !g.attached {
                (Some(Ok(())), None)
            } else {
                let target = *this.target.get_or_insert(g.total_written);
                let advanced = target > g.flush_target;
                if advanced {
                    g.flush_target = target;
                }
                if g.flushed_bytes >= target {
                    (Some(Ok(())), None)
                } else {
                    store_waker(&mut g.writer_waker, cx.waker());
                    let notify = if advanced {
                        g.pump_notify.clone()
                    } else {
                        None
                    };
                    (None, notify)
                }
            }
        };
        if let Some(n) = notify {
            n.wake();
        }
        match res {
            Some(r) => Poll::Ready(r),
            None => Poll::Pending,
        }
    }
}

struct AsyncStreamingHttpWaitWritableFuture {
    state: Arc<StreamingOutputState>,
}

impl Future for AsyncStreamingHttpWaitWritableFuture {
    type Output = std::result::Result<u64, OutputWriteErr>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut g = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.closed || g.aborted {
            return Poll::Ready(Err(OutputWriteErr::Closed));
        }
        if let Some(err) = g.error.clone() {
            return Poll::Ready(Err(OutputWriteErr::Failed(err)));
        }
        if g.attached && g.flushed_bytes < g.flush_target {
            store_waker(&mut g.writer_waker, cx.waker());
            return Poll::Pending;
        }
        let rem_total = g.max_bytes.saturating_sub(g.total_written);
        if rem_total == 0 {
            return Poll::Ready(Err(OutputWriteErr::Failed(format!(
                "HTTP response body exceeded max_http_body_bytes ({})",
                g.max_bytes
            ))));
        }
        let avail = if g.attached {
            STREAM_BODY_HIGH_WATER
                .saturating_sub(g.pending.len())
                .min(rem_total)
        } else {
            rem_total
        };
        if avail == 0 {
            store_waker(&mut g.writer_waker, cx.waker());
            return Poll::Pending;
        }
        Poll::Ready(Ok(avail.min(STREAM_IO_CHUNK_BYTES) as u64))
    }
}

fn clear_wasi_output_stream_permit(stream: &mut WasiOutputStream) {
    match stream {
        WasiOutputStream::Stdio { write_permit, .. }
        | WasiOutputStream::FilePositional { write_permit, .. }
        | WasiOutputStream::FileAppend { write_permit, .. }
        | WasiOutputStream::Memory { write_permit, .. }
        | WasiOutputStream::Tcp { write_permit, .. } => *write_permit = 0,
    }
}

async fn delegate_async_host_func<'a>(
    prev: &NativeHostFunc<WasiHostCtx>,
    mut ctx: crate::async_rt::NativeAsyncHostCallContext<'a, WasiHostCtx>,
    args: Vec<ComponentVal>,
) -> Result<(
    crate::async_rt::NativeAsyncHostCallContext<'a, WasiHostCtx>,
    Option<ComponentVal>,
)> {
    if let Some(async_cb) = &prev.async_callback {
        (async_cb)(ctx, args).await
    } else {
        let out = {
            let (store, resources) = ctx.split();
            let mut sync_ctx = NativeHostCallContext::new(store, resources);
            (prev.callback)(&mut sync_ctx, &args)?
        };
        Ok((ctx, out))
    }
}

/// Installs cooperative streaming HTTP input/output stream wrappers onto `linker` so incoming
/// request bodies and outgoing response bodies stream incrementally over the server socket.
fn install_server_streaming_hooks(
    linker: &mut NativeComponentLinker<WasiHostCtx>,
    io_types: WasiP2Types,
) -> Result<()> {
    let err_ty = io_types.error;
    let poll_ty = io_types.pollable;
    let in_ty = io_types.input_stream;
    let out_ty = io_types.output_stream;

    // 1. Wrap `wasi:io/error@0.2.0::[method]error.to-debug-string` for `HttpIoErrorResource`.
    if let Some(err_inst) = linker.instances.get_mut(WASI_IO_ERROR)
        && let Some(prev) = err_inst.funcs.remove("[method]error.to-debug-string")
    {
        let ty = prev.ty.clone();
        let prev_cb = Arc::clone(&prev.callback);
        err_inst.funcs.insert(
            "[method]error.to-debug-string".into(),
            NativeHostFunc::new(ty, move |ctx, args| {
                let h = expect_handle(args.first())?;
                let http_msg = ctx.with_resources(|res| {
                    Ok(res
                        .get_payload::<HttpIoErrorResource>(err_ty, h.table_id)
                        .ok()
                        .map(|e| e.message.clone()))
                })?;
                if let Some(msg) = http_msg {
                    return Ok(Some(ComponentVal::String(msg)));
                }
                (prev_cb)(ctx, args)
            }),
        );
    }

    // 2. Wrap `wasi:http/types@0.2.0::http-error-code` and `[method]outgoing-body.write`.
    if let Some(http_inst) = linker.instances.get_mut(WASI_HTTP_TYPES) {
        if let Some(prev) = http_inst.funcs.remove("http-error-code") {
            let ty = prev.ty.clone();
            let prev_cb = Arc::clone(&prev.callback);
            http_inst.funcs.insert(
                "http-error-code".into(),
                NativeHostFunc::new(ty, move |ctx, args| {
                    let h = expect_handle(args.first())?;
                    let code_opt = ctx.with_resources(|res| {
                        Ok(res
                            .get_payload::<HttpIoErrorResource>(err_ty, h.table_id)
                            .ok()
                            .map(|e| e.code.clone()))
                    })?;
                    if let Some(code_opt) = code_opt {
                        return Ok(Some(match code_opt {
                            Some(code) => ComponentVal::some(code.to_val()),
                            None => ComponentVal::none(),
                        }));
                    }
                    (prev_cb)(ctx, args)
                }),
            );
        }

        let out_body_ty = http_inst
            .resources
            .get("outgoing-body")
            .map(|r| r.type_id)
            .ok_or_else(|| {
                component_err(ComponentError::link(
                    "missing outgoing-body resource in wasi:http/types",
                ))
            })?;
        if let Some(prev) = http_inst.funcs.remove("[method]outgoing-body.write") {
            let ty = prev.ty.clone();
            http_inst.funcs.insert(
                "[method]outgoing-body.write".into(),
                NativeHostFunc::new(ty, move |ctx, args| {
                    let h = expect_handle(args.first())?;
                    let sh = ctx.with_resources(|res| {
                        let b = res.get_payload_mut::<HttpOutgoingBody>(out_body_ty, h.table_id)?;
                        if b.stream_taken {
                            return Ok(None);
                        }
                        b.stream_taken = true;
                        let stream_out = b.stream_out.clone();
                        let buf = Arc::clone(&b.buf);
                        let sh = if let Some(state) = stream_out {
                            res.new_host_own(
                                out_ty,
                                StreamingHttpOutputStream {
                                    state,
                                    write_permit: 0,
                                },
                            )?
                        } else {
                            res.new_host_own(
                                out_ty,
                                WasiOutputStream::Memory {
                                    buf,
                                    write_permit: 0,
                                },
                            )?
                        };
                        Ok(Some(sh))
                    })?;
                    match sh {
                        Some(sh) => Ok(Some(ComponentVal::ok(Some(ComponentVal::Own(sh))))),
                        None => Ok(Some(ComponentVal::err(None))),
                    }
                }),
            );
        }
    }

    // 3. Wrap `wasi:io/streams@0.2.0` operations for `StreamingHttpInputStream` and
    //    `StreamingHttpOutputStream`, delegating all non-HTTP streams untouched to `wasi_p2`.
    let orig_poll_block = linker
        .instances
        .get(WASI_IO_POLL)
        .and_then(|inst| inst.funcs.get("[method]pollable.block"))
        .cloned();
    let Some(streams_inst) = linker.instances.get_mut(WASI_IO_STREAMS) else {
        return Ok(());
    };

    let orig_in_read = streams_inst.funcs.get("[method]input-stream.read").cloned();
    let orig_in_bread = streams_inst
        .funcs
        .get("[method]input-stream.blocking-read")
        .cloned();
    let orig_out_check_write = streams_inst
        .funcs
        .get("[method]output-stream.check-write")
        .cloned();
    let orig_out_write = streams_inst
        .funcs
        .get("[method]output-stream.write")
        .cloned();
    let orig_out_bwrite = streams_inst
        .funcs
        .get("[method]output-stream.blocking-write-and-flush")
        .cloned();
    let orig_out_subscribe = streams_inst
        .funcs
        .get("[method]output-stream.subscribe")
        .cloned();

    // [method]input-stream.read
    if let Some(prev) = streams_inst.funcs.remove("[method]input-stream.read") {
        let ty = prev.ty.clone();
        let prev_cb = Arc::clone(&prev.callback);
        streams_inst.funcs.insert(
            "[method]input-stream.read".into(),
            NativeHostFunc::new(ty, move |ctx, args| {
                let h = expect_handle(args.first())?;
                let len = expect_u64_arg(args.get(1))?;
                let http_in = ctx.with_resources(|res| {
                    Ok(res
                        .get_payload::<StreamingHttpInputStream>(in_ty, h.table_id)
                        .ok()
                        .map(|s| Arc::clone(&s.state)))
                })?;
                if let Some(state) = http_in {
                    let want = len.min(STREAM_IO_CHUNK_BYTES as u64) as usize;
                    return match state.try_read(want) {
                        Ok(Some((bytes, _))) => {
                            Ok(Some(ComponentVal::ok(Some(ComponentVal::bytes(&bytes)))))
                        }
                        Ok(None) => Ok(Some(ComponentVal::err(Some(http_stream_closed_val())))),
                        Err(code) => {
                            let se = make_http_stream_failed(
                                ctx.resources(),
                                err_ty,
                                format!("HTTP incoming body error: {code:?}"),
                                Some(code),
                            )?;
                            Ok(Some(ComponentVal::err(Some(se))))
                        }
                    };
                }
                (prev_cb)(ctx, args)
            }),
        );
    }

    // [method]input-stream.blocking-read
    if let Some(prev) = streams_inst
        .funcs
        .remove("[method]input-stream.blocking-read")
    {
        let ty = prev.ty.clone();
        streams_inst.funcs.insert(
            "[method]input-stream.blocking-read".into(),
            NativeHostFunc::new_async(ty, move |mut ctx, args| {
                let prev = prev.clone();
                Box::pin(async move {
                    let h = expect_handle(args.first())?;
                    let len = expect_u64_arg(args.get(1))?;
                    let http_in = ctx.with_resources(|res| {
                        Ok(res
                            .get_payload::<StreamingHttpInputStream>(in_ty, h.table_id)
                            .ok()
                            .map(|s| Arc::clone(&s.state)))
                    })?;
                    if let Some(state) = http_in {
                        let want = len.min(STREAM_IO_CHUNK_BYTES as u64) as usize;
                        let val = match (AsyncStreamingHttpReadFuture { state, want }).await {
                            Ok(Some(bytes)) => ComponentVal::ok(Some(ComponentVal::bytes(&bytes))),
                            Ok(None) => ComponentVal::err(Some(http_stream_closed_val())),
                            Err(code) => {
                                let (_, resources) = ctx.split();
                                let se = make_http_stream_failed(
                                    resources,
                                    err_ty,
                                    format!("HTTP incoming body error: {code:?}"),
                                    Some(code),
                                )?;
                                ComponentVal::err(Some(se))
                            }
                        };
                        return Ok((ctx, Some(val)));
                    }
                    delegate_async_host_func(&prev, ctx, args).await
                })
            }),
        );
    }

    // [method]input-stream.skip
    if let Some(prev) = streams_inst.funcs.remove("[method]input-stream.skip") {
        let ty = prev.ty.clone();
        let prev_cb = Arc::clone(&prev.callback);
        streams_inst.funcs.insert(
            "[method]input-stream.skip".into(),
            NativeHostFunc::new(ty, move |ctx, args| {
                let h = expect_handle(args.first())?;
                let len = expect_u64_arg(args.get(1))?;
                let http_in = ctx.with_resources(|res| {
                    Ok(res
                        .get_payload::<StreamingHttpInputStream>(in_ty, h.table_id)
                        .ok()
                        .map(|s| Arc::clone(&s.state)))
                })?;
                if let Some(state) = http_in {
                    let want = len.min(STREAM_IO_CHUNK_BYTES as u64) as usize;
                    return match state.try_read(want) {
                        Ok(Some((bytes, _))) => Ok(Some(ComponentVal::ok(Some(
                            ComponentVal::U64(bytes.len() as u64),
                        )))),
                        Ok(None) => Ok(Some(ComponentVal::err(Some(http_stream_closed_val())))),
                        Err(code) => {
                            let se = make_http_stream_failed(
                                ctx.resources(),
                                err_ty,
                                format!("HTTP incoming body error: {code:?}"),
                                Some(code),
                            )?;
                            Ok(Some(ComponentVal::err(Some(se))))
                        }
                    };
                }
                (prev_cb)(ctx, args)
            }),
        );
    }

    // [method]input-stream.blocking-skip
    if let Some(prev) = streams_inst
        .funcs
        .remove("[method]input-stream.blocking-skip")
    {
        let ty = prev.ty.clone();
        streams_inst.funcs.insert(
            "[method]input-stream.blocking-skip".into(),
            NativeHostFunc::new_async(ty, move |mut ctx, args| {
                let prev = prev.clone();
                Box::pin(async move {
                    let h = expect_handle(args.first())?;
                    let len = expect_u64_arg(args.get(1))?;
                    let http_in = ctx.with_resources(|res| {
                        Ok(res
                            .get_payload::<StreamingHttpInputStream>(in_ty, h.table_id)
                            .ok()
                            .map(|s| Arc::clone(&s.state)))
                    })?;
                    if let Some(state) = http_in {
                        let want = len.min(STREAM_IO_CHUNK_BYTES as u64) as usize;
                        let val = match (AsyncStreamingHttpReadFuture { state, want }).await {
                            Ok(Some(bytes)) => {
                                ComponentVal::ok(Some(ComponentVal::U64(bytes.len() as u64)))
                            }
                            Ok(None) => ComponentVal::err(Some(http_stream_closed_val())),
                            Err(code) => {
                                let (_, resources) = ctx.split();
                                let se = make_http_stream_failed(
                                    resources,
                                    err_ty,
                                    format!("HTTP incoming body error: {code:?}"),
                                    Some(code),
                                )?;
                                ComponentVal::err(Some(se))
                            }
                        };
                        return Ok((ctx, Some(val)));
                    }
                    delegate_async_host_func(&prev, ctx, args).await
                })
            }),
        );
    }

    // [method]input-stream.subscribe
    if let Some(prev) = streams_inst.funcs.remove("[method]input-stream.subscribe") {
        let ty = prev.ty.clone();
        let prev_cb = Arc::clone(&prev.callback);
        streams_inst.funcs.insert(
            "[method]input-stream.subscribe".into(),
            NativeHostFunc::new(ty, move |ctx, args| {
                let h = expect_handle(args.first())?;
                let http_in = ctx.with_resources(|res| {
                    Ok(res
                        .get_payload::<StreamingHttpInputStream>(in_ty, h.table_id)
                        .ok()
                        .map(|s| Arc::clone(&s.state)))
                })?;
                if let Some(state) = http_in {
                    let ph = ctx.with_resources(|res| {
                        res.new_host_own(
                            poll_ty,
                            WasiPollable::HttpFuture(HttpFutureState::for_stream_input(state)),
                        )
                    })?;
                    return Ok(Some(ComponentVal::Own(ph)));
                }
                (prev_cb)(ctx, args)
            }),
        );
    }

    // [method]output-stream.check-write
    if let Some(prev) = streams_inst
        .funcs
        .remove("[method]output-stream.check-write")
    {
        let ty = prev.ty.clone();
        let prev_cb = Arc::clone(&prev.callback);
        streams_inst.funcs.insert(
            "[method]output-stream.check-write".into(),
            NativeHostFunc::new(ty, move |ctx, args| {
                let h = expect_handle(args.first())?;
                let http_out = ctx.with_resources(|res| {
                    Ok(res
                        .get_payload::<StreamingHttpOutputStream>(out_ty, h.table_id)
                        .ok()
                        .map(|s| Arc::clone(&s.state)))
                })?;
                if let Some(state) = http_out {
                    return match state.check_write_permit() {
                        Ok(permit) => {
                            ctx.with_resources(|res| {
                                let s = res.get_payload_mut::<StreamingHttpOutputStream>(
                                    out_ty, h.table_id,
                                )?;
                                s.write_permit = permit;
                                Ok(())
                            })?;
                            Ok(Some(ComponentVal::ok(Some(ComponentVal::U64(permit)))))
                        }
                        Err(OutputWriteErr::Closed) => {
                            let _ = ctx.with_resources(|res| {
                                let s = res.get_payload_mut::<StreamingHttpOutputStream>(
                                    out_ty, h.table_id,
                                )?;
                                s.write_permit = 0;
                                Ok(())
                            });
                            Ok(Some(ComponentVal::err(Some(http_stream_closed_val()))))
                        }
                        Err(OutputWriteErr::Failed(msg)) => {
                            let _ = ctx.with_resources(|res| {
                                let s = res.get_payload_mut::<StreamingHttpOutputStream>(
                                    out_ty, h.table_id,
                                )?;
                                s.write_permit = 0;
                                Ok(())
                            });
                            let se = make_http_stream_failed(ctx.resources(), err_ty, msg, None)?;
                            Ok(Some(ComponentVal::err(Some(se))))
                        }
                    };
                }
                (prev_cb)(ctx, args)
            }),
        );
    }

    // [method]output-stream.write
    if let Some(prev) = streams_inst.funcs.remove("[method]output-stream.write") {
        let ty = prev.ty.clone();
        let prev_cb = Arc::clone(&prev.callback);
        streams_inst.funcs.insert(
            "[method]output-stream.write".into(),
            NativeHostFunc::new(ty, move |ctx, args| {
                let h = expect_handle(args.first())?;
                let is_http = ctx.with_resources(|res| {
                    Ok(res
                        .get_payload::<StreamingHttpOutputStream>(out_ty, h.table_id)
                        .is_ok())
                })?;
                if is_http {
                    let bytes = args
                        .get(1)
                        .ok_or_else(|| {
                            component_err(ComponentError::canon("missing contents argument"))
                        })?
                        .as_bytes()
                        .map_err(component_err)?;
                    let req_len = bytes.len() as u64;
                    let state = ctx.with_resources(|res| {
                        let s = res
                            .get_payload_mut::<StreamingHttpOutputStream>(out_ty, h.table_id)?;
                        if req_len > s.write_permit {
                            return Err(ComponentError::canon(format!(
                                "output-stream.write length {req_len} exceeds check-write permit {}",
                                s.write_permit
                            )));
                        }
                        s.write_permit -= req_len;
                        Ok(Arc::clone(&s.state))
                    })?;
                    return match state.push_nonblocking(&bytes) {
                        Ok(()) => Ok(Some(ComponentVal::ok(None))),
                        Err(OutputWriteErr::Closed) => {
                            Ok(Some(ComponentVal::err(Some(http_stream_closed_val()))))
                        }
                        Err(OutputWriteErr::Failed(msg)) => {
                            let se = make_http_stream_failed(ctx.resources(), err_ty, msg, None)?;
                            Ok(Some(ComponentVal::err(Some(se))))
                        }
                    };
                }
                (prev_cb)(ctx, args)
            }),
        );
    }

    // [method]output-stream.blocking-write-and-flush
    if let Some(prev) = streams_inst
        .funcs
        .remove("[method]output-stream.blocking-write-and-flush")
    {
        let ty = prev.ty.clone();
        streams_inst.funcs.insert(
            "[method]output-stream.blocking-write-and-flush".into(),
            NativeHostFunc::new_async(ty, move |mut ctx, args| {
                let prev = prev.clone();
                Box::pin(async move {
                    let h = expect_handle(args.first())?;
                    let http_out = ctx.with_resources(|res| {
                        Ok(res
                            .get_payload_mut::<StreamingHttpOutputStream>(out_ty, h.table_id)
                            .ok()
                            .map(|s| {
                                s.write_permit = 0;
                                Arc::clone(&s.state)
                            }))
                    })?;
                    if let Some(state) = http_out {
                        let bytes = args
                            .get(1)
                            .ok_or_else(|| {
                                component_err(ComponentError::canon("missing contents argument"))
                            })?
                            .as_bytes()
                            .map_err(component_err)?;
                        let val = match (AsyncStreamingHttpWriteAndFlushFuture {
                            state,
                            data: bytes,
                            offset: 0,
                            flush_target: None,
                        })
                        .await
                        {
                            Ok(()) => ComponentVal::ok(None),
                            Err(OutputWriteErr::Closed) => {
                                ComponentVal::err(Some(http_stream_closed_val()))
                            }
                            Err(OutputWriteErr::Failed(msg)) => {
                                let (_, resources) = ctx.split();
                                let se = make_http_stream_failed(resources, err_ty, msg, None)?;
                                ComponentVal::err(Some(se))
                            }
                        };
                        return Ok((ctx, Some(val)));
                    }
                    delegate_async_host_func(&prev, ctx, args).await
                })
            }),
        );
    }

    // [method]output-stream.flush
    if let Some(prev) = streams_inst.funcs.remove("[method]output-stream.flush") {
        let ty = prev.ty.clone();
        let prev_cb = Arc::clone(&prev.callback);
        streams_inst.funcs.insert(
            "[method]output-stream.flush".into(),
            NativeHostFunc::new(ty, move |ctx, args| {
                let h = expect_handle(args.first())?;
                let http_out = ctx.with_resources(|res| {
                    Ok(res
                        .get_payload_mut::<StreamingHttpOutputStream>(out_ty, h.table_id)
                        .ok()
                        .map(|s| {
                            s.write_permit = 0;
                            Arc::clone(&s.state)
                        }))
                })?;
                if let Some(state) = http_out {
                    return match state.request_flush() {
                        Ok(()) => Ok(Some(ComponentVal::ok(None))),
                        Err(OutputWriteErr::Closed) => {
                            Ok(Some(ComponentVal::err(Some(http_stream_closed_val()))))
                        }
                        Err(OutputWriteErr::Failed(msg)) => {
                            let se = make_http_stream_failed(ctx.resources(), err_ty, msg, None)?;
                            Ok(Some(ComponentVal::err(Some(se))))
                        }
                    };
                }
                (prev_cb)(ctx, args)
            }),
        );
    }

    // [method]output-stream.blocking-flush
    if let Some(prev) = streams_inst
        .funcs
        .remove("[method]output-stream.blocking-flush")
    {
        let ty = prev.ty.clone();
        streams_inst.funcs.insert(
            "[method]output-stream.blocking-flush".into(),
            NativeHostFunc::new_async(ty, move |mut ctx, args| {
                let prev = prev.clone();
                Box::pin(async move {
                    let h = expect_handle(args.first())?;
                    let http_out = ctx.with_resources(|res| {
                        Ok(res
                            .get_payload_mut::<StreamingHttpOutputStream>(out_ty, h.table_id)
                            .ok()
                            .map(|s| {
                                s.write_permit = 0;
                                Arc::clone(&s.state)
                            }))
                    })?;
                    if let Some(state) = http_out {
                        let val = match (AsyncStreamingHttpFlushFuture {
                            state,
                            target: None,
                        })
                        .await
                        {
                            Ok(()) => ComponentVal::ok(None),
                            Err(OutputWriteErr::Closed) => {
                                ComponentVal::err(Some(http_stream_closed_val()))
                            }
                            Err(OutputWriteErr::Failed(msg)) => {
                                let (_, resources) = ctx.split();
                                let se = make_http_stream_failed(resources, err_ty, msg, None)?;
                                ComponentVal::err(Some(se))
                            }
                        };
                        return Ok((ctx, Some(val)));
                    }
                    delegate_async_host_func(&prev, ctx, args).await
                })
            }),
        );
    }

    // [method]output-stream.write-zeroes
    if let Some(prev) = streams_inst
        .funcs
        .remove("[method]output-stream.write-zeroes")
    {
        let ty = prev.ty.clone();
        let prev_cb = Arc::clone(&prev.callback);
        streams_inst.funcs.insert(
            "[method]output-stream.write-zeroes".into(),
            NativeHostFunc::new(ty, move |ctx, args| {
                let h = expect_handle(args.first())?;
                let len = expect_u64_arg(args.get(1))?;
                let is_http = ctx.with_resources(|res| {
                    Ok(res
                        .get_payload::<StreamingHttpOutputStream>(out_ty, h.table_id)
                        .is_ok())
                })?;
                if is_http {
                    let state = ctx.with_resources(|res| {
                        let s = res
                            .get_payload_mut::<StreamingHttpOutputStream>(out_ty, h.table_id)?;
                        if len > s.write_permit {
                            return Err(ComponentError::canon(format!(
                                "output-stream.write-zeroes length {len} exceeds check-write permit {}",
                                s.write_permit
                            )));
                        }
                        s.write_permit -= len;
                        Ok(Arc::clone(&s.state))
                    })?;
                    let zeroes = vec![0u8; len as usize];
                    return match state.push_nonblocking(&zeroes) {
                        Ok(()) => Ok(Some(ComponentVal::ok(None))),
                        Err(OutputWriteErr::Closed) => {
                            Ok(Some(ComponentVal::err(Some(http_stream_closed_val()))))
                        }
                        Err(OutputWriteErr::Failed(msg)) => {
                            let se = make_http_stream_failed(ctx.resources(), err_ty, msg, None)?;
                            Ok(Some(ComponentVal::err(Some(se))))
                        }
                    };
                }
                (prev_cb)(ctx, args)
            }),
        );
    }

    // [method]output-stream.blocking-write-zeroes-and-flush
    if let Some(prev) = streams_inst
        .funcs
        .remove("[method]output-stream.blocking-write-zeroes-and-flush")
    {
        let ty = prev.ty.clone();
        streams_inst.funcs.insert(
            "[method]output-stream.blocking-write-zeroes-and-flush".into(),
            NativeHostFunc::new_async(ty, move |mut ctx, args| {
                let prev = prev.clone();
                Box::pin(async move {
                    let h = expect_handle(args.first())?;
                    let len = expect_u64_arg(args.get(1))?;
                    let http_out = ctx.with_resources(|res| {
                        Ok(res
                            .get_payload_mut::<StreamingHttpOutputStream>(out_ty, h.table_id)
                            .ok()
                            .map(|s| {
                                s.write_permit = 0;
                                Arc::clone(&s.state)
                            }))
                    })?;
                    if let Some(state) = http_out {
                        if len > MAX_STREAM_BLOCKING_WRITE_ZEROES {
                            return Err(component_err(ComponentError::limit(format!(
                                "output-stream.blocking-write-zeroes-and-flush length {len} exceeds cap {MAX_STREAM_BLOCKING_WRITE_ZEROES}"
                            ))));
                        }
                        let mut rem = len;
                        while rem > 0 {
                            let step = rem.min(STREAM_IO_CHUNK_BYTES as u64) as usize;
                            match (AsyncStreamingHttpWriteAndFlushFuture {
                                state: Arc::clone(&state),
                                data: vec![0u8; step],
                                offset: 0,
                                flush_target: None,
                            })
                            .await
                            {
                                Ok(()) => rem -= step as u64,
                                Err(OutputWriteErr::Closed) => {
                                    return Ok((
                                        ctx,
                                        Some(ComponentVal::err(Some(http_stream_closed_val()))),
                                    ));
                                }
                                Err(OutputWriteErr::Failed(msg)) => {
                                    let (_, resources) = ctx.split();
                                    let se = make_http_stream_failed(resources, err_ty, msg, None)?;
                                    return Ok((ctx, Some(ComponentVal::err(Some(se)))));
                                }
                            }
                        }
                        if len == 0 {
                            match (AsyncStreamingHttpFlushFuture {
                                state,
                                target: None,
                            })
                            .await
                            {
                                Ok(()) => {}
                                Err(OutputWriteErr::Closed) => {
                                    return Ok((
                                        ctx,
                                        Some(ComponentVal::err(Some(http_stream_closed_val()))),
                                    ));
                                }
                                Err(OutputWriteErr::Failed(msg)) => {
                                    let (_, resources) = ctx.split();
                                    let se = make_http_stream_failed(resources, err_ty, msg, None)?;
                                    return Ok((ctx, Some(ComponentVal::err(Some(se)))));
                                }
                            }
                        }
                        return Ok((ctx, Some(ComponentVal::ok(None))));
                    }
                    delegate_async_host_func(&prev, ctx, args).await
                })
            }),
        );
    }

    // [method]output-stream.splice
    if let Some(prev) = streams_inst.funcs.remove("[method]output-stream.splice") {
        let ty = prev.ty.clone();
        let prev_cb = Arc::clone(&prev.callback);
        let orig_in_read = orig_in_read.clone();
        let orig_out_check_write = orig_out_check_write.clone();
        let orig_out_write = orig_out_write.clone();
        streams_inst.funcs.insert(
            "[method]output-stream.splice".into(),
            NativeHostFunc::new(ty, move |ctx, args| {
                let dst_h = expect_handle(args.first())?;
                let src_h = expect_handle(args.get(1))?;
                let len = expect_u64_arg(args.get(2))?;
                let (dst_http, src_http) = ctx.with_resources(|res| {
                    let d = res
                        .get_payload_mut::<StreamingHttpOutputStream>(out_ty, dst_h.table_id)
                        .ok()
                        .map(|s| {
                            s.write_permit = 0;
                            Arc::clone(&s.state)
                        });
                    let s = res
                        .get_payload::<StreamingHttpInputStream>(in_ty, src_h.table_id)
                        .ok()
                        .map(|s| Arc::clone(&s.state));
                    Ok((d, s))
                })?;
                if dst_http.is_none() && src_http.is_none() {
                    return (prev_cb)(ctx, args);
                }

                // Determine destination write allowance first.
                let max_dst = if let Some(dst) = &dst_http {
                    match dst.check_write_permit() {
                        Ok(avail) => avail,
                        Err(OutputWriteErr::Closed) => {
                            return Ok(Some(ComponentVal::err(Some(http_stream_closed_val()))));
                        }
                        Err(OutputWriteErr::Failed(msg)) => {
                            let se = make_http_stream_failed(ctx.resources(), err_ty, msg, None)?;
                            return Ok(Some(ComponentVal::err(Some(se))));
                        }
                    }
                } else if let Some(chk) = &orig_out_check_write {
                    match (chk.callback)(ctx, &[ComponentVal::Borrow(dst_h)])? {
                        Some(ComponentVal::Result(Ok(Some(v)))) => match v.as_ref() {
                            ComponentVal::U64(avail) => *avail,
                            _ => 0,
                        },
                        Some(other) => return Ok(Some(other)),
                        None => 0,
                    }
                } else {
                    len
                };
                let want = len.min(max_dst).min(STREAM_IO_CHUNK_BYTES as u64);
                if want == 0 {
                    return Ok(Some(ComponentVal::ok(Some(ComponentVal::U64(0)))));
                }

                // Read from source.
                let bytes = if let Some(src) = &src_http {
                    match src.try_read(want as usize) {
                        Ok(Some((b, _))) => b,
                        Ok(None) => {
                            return Ok(Some(ComponentVal::err(Some(http_stream_closed_val()))));
                        }
                        Err(code) => {
                            let se = make_http_stream_failed(
                                ctx.resources(),
                                err_ty,
                                format!("HTTP incoming body error: {code:?}"),
                                Some(code),
                            )?;
                            return Ok(Some(ComponentVal::err(Some(se))));
                        }
                    }
                } else if let Some(rd) = &orig_in_read {
                    match (rd.callback)(
                        ctx,
                        &[ComponentVal::Borrow(src_h), ComponentVal::U64(want)],
                    )? {
                        Some(ComponentVal::Result(Ok(Some(v)))) => {
                            v.as_bytes().map_err(component_err)?
                        }
                        Some(other) => return Ok(Some(other)),
                        None => Vec::new(),
                    }
                } else {
                    Vec::new()
                };
                if bytes.is_empty() {
                    return Ok(Some(ComponentVal::ok(Some(ComponentVal::U64(0)))));
                }
                let count = bytes.len() as u64;
                if let Some(dst) = &dst_http {
                    match dst.push_nonblocking(&bytes) {
                        Ok(()) => Ok(Some(ComponentVal::ok(Some(ComponentVal::U64(count))))),
                        Err(OutputWriteErr::Closed) => {
                            Ok(Some(ComponentVal::err(Some(http_stream_closed_val()))))
                        }
                        Err(OutputWriteErr::Failed(msg)) => {
                            let se = make_http_stream_failed(ctx.resources(), err_ty, msg, None)?;
                            Ok(Some(ComponentVal::err(Some(se))))
                        }
                    }
                } else if let Some(wr) = &orig_out_write {
                    match (wr.callback)(
                        ctx,
                        &[ComponentVal::Borrow(dst_h), ComponentVal::bytes(&bytes)],
                    )? {
                        Some(ComponentVal::Result(Ok(_))) => {
                            Ok(Some(ComponentVal::ok(Some(ComponentVal::U64(count)))))
                        }
                        Some(other) => Ok(Some(other)),
                        None => Ok(Some(ComponentVal::ok(Some(ComponentVal::U64(count))))),
                    }
                } else {
                    Ok(Some(ComponentVal::ok(Some(ComponentVal::U64(0)))))
                }
            }),
        );
    }

    // [method]output-stream.blocking-splice
    if let Some(prev) = streams_inst
        .funcs
        .remove("[method]output-stream.blocking-splice")
    {
        let ty = prev.ty.clone();
        streams_inst.funcs.insert(
            "[method]output-stream.blocking-splice".into(),
            NativeHostFunc::new_async(ty, move |mut ctx, args| {
                let prev = prev.clone();
                let orig_in_bread = orig_in_bread.clone();
                let orig_out_check_write = orig_out_check_write.clone();
                let orig_out_bwrite = orig_out_bwrite.clone();
                let orig_out_subscribe = orig_out_subscribe.clone();
                let orig_poll_block = orig_poll_block.clone();
                Box::pin(async move {
                    let dst_h = expect_handle(args.first())?;
                    let src_h = expect_handle(args.get(1))?;
                    let len = expect_u64_arg(args.get(2))?;
                    let (dst_http, src_http) = ctx.with_resources(|res| {
                        let d = res
                            .get_payload_mut::<StreamingHttpOutputStream>(out_ty, dst_h.table_id)
                            .ok()
                            .map(|s| {
                                s.write_permit = 0;
                                Arc::clone(&s.state)
                            });
                        let s = res
                            .get_payload::<StreamingHttpInputStream>(in_ty, src_h.table_id)
                            .ok()
                            .map(|s| Arc::clone(&s.state));
                        Ok((d, s))
                    })?;
                    if dst_http.is_none() && src_http.is_none() {
                        return delegate_async_host_func(&prev, ctx, args).await;
                    }

                    // Check destination readiness, error state, and write permit BEFORE reading
                    // any bytes from `src` so a closed, failed, or nearly-full destination never
                    // consumes extra source bytes.
                    let max_dst = if let Some(dst) = &dst_http {
                        if len == 0 {
                            match dst.check_open_for_zero_splice() {
                                Ok(()) => {
                                    return Ok((
                                        ctx,
                                        Some(ComponentVal::ok(Some(ComponentVal::U64(0)))),
                                    ));
                                }
                                Err(OutputWriteErr::Closed) => {
                                    return Ok((
                                        ctx,
                                        Some(ComponentVal::err(Some(http_stream_closed_val()))),
                                    ));
                                }
                                Err(OutputWriteErr::Failed(msg)) => {
                                    let (_, resources) = ctx.split();
                                    let se = make_http_stream_failed(resources, err_ty, msg, None)?;
                                    return Ok((ctx, Some(ComponentVal::err(Some(se)))));
                                }
                            }
                        }
                        match (AsyncStreamingHttpWaitWritableFuture {
                            state: Arc::clone(dst),
                        })
                        .await
                        {
                            Ok(avail) => avail,
                            Err(OutputWriteErr::Closed) => {
                                return Ok((
                                    ctx,
                                    Some(ComponentVal::err(Some(http_stream_closed_val()))),
                                ));
                            }
                            Err(OutputWriteErr::Failed(msg)) => {
                                let (_, resources) = ctx.split();
                                let se = make_http_stream_failed(resources, err_ty, msg, None)?;
                                return Ok((ctx, Some(ComponentVal::err(Some(se)))));
                            }
                        }
                    } else if let Some(chk) = &orig_out_check_write {
                        loop {
                            let (next_ctx, res) = delegate_async_host_func(
                                chk,
                                ctx,
                                vec![ComponentVal::Borrow(dst_h)],
                            )
                            .await?;
                            ctx = next_ctx;
                            match res {
                                Some(ComponentVal::Result(Ok(Some(v)))) => {
                                    let avail = match v.as_ref() {
                                        ComponentVal::U64(n) => *n,
                                        _ => 0,
                                    };
                                    let _ = ctx.with_resources(|res| {
                                        if let Ok(s) = res.get_payload_mut::<WasiOutputStream>(
                                            out_ty,
                                            dst_h.table_id,
                                        ) {
                                            clear_wasi_output_stream_permit(s);
                                        }
                                        Ok(())
                                    });
                                    if len == 0 {
                                        return Ok((
                                            ctx,
                                            Some(ComponentVal::ok(Some(ComponentVal::U64(0)))),
                                        ));
                                    }
                                    if avail > 0 {
                                        break avail;
                                    }
                                    let is_mem = ctx.with_resources(|res| {
                                        Ok(matches!(
                                            res.get_payload::<WasiOutputStream>(
                                                out_ty,
                                                dst_h.table_id
                                            ),
                                            Ok(WasiOutputStream::Memory { .. })
                                        ))
                                    })?;
                                    if is_mem {
                                        let (_, resources) = ctx.split();
                                        let se = make_http_stream_failed(
                                            resources,
                                            err_ty,
                                            "output stream memory buffer exceeded capacity".into(),
                                            None,
                                        )?;
                                        return Ok((ctx, Some(ComponentVal::err(Some(se)))));
                                    }
                                    if let (Some(sub), Some(blk)) =
                                        (&orig_out_subscribe, &orig_poll_block)
                                    {
                                        let (next_ctx, sub_res) = delegate_async_host_func(
                                            sub,
                                            ctx,
                                            vec![ComponentVal::Borrow(dst_h)],
                                        )
                                        .await?;
                                        ctx = next_ctx;
                                        if let Some(ComponentVal::Own(ph)) = sub_res {
                                            let (next_ctx, _) = delegate_async_host_func(
                                                blk,
                                                ctx,
                                                vec![ComponentVal::Borrow(ph)],
                                            )
                                            .await?;
                                            ctx = next_ctx;
                                            let _ = ctx.with_resources(|res| {
                                                let _ = res.drop_handle(poll_ty, ph.table_id);
                                                Ok(())
                                            });
                                            continue;
                                        }
                                    }
                                    return Ok((
                                        ctx,
                                        Some(ComponentVal::ok(Some(ComponentVal::U64(0)))),
                                    ));
                                }
                                other => return Ok((ctx, other)),
                            }
                        }
                    } else {
                        len
                    };

                    let want = len.min(max_dst).min(STREAM_IO_CHUNK_BYTES as u64);
                    if want == 0 {
                        return Ok((ctx, Some(ComponentVal::ok(Some(ComponentVal::U64(0))))));
                    }
                    let bytes = if let Some(src) = src_http {
                        match (AsyncStreamingHttpReadFuture {
                            state: src,
                            want: want as usize,
                        })
                        .await
                        {
                            Ok(Some(b)) => b,
                            Ok(None) => {
                                return Ok((
                                    ctx,
                                    Some(ComponentVal::err(Some(http_stream_closed_val()))),
                                ));
                            }
                            Err(code) => {
                                let (_, resources) = ctx.split();
                                let se = make_http_stream_failed(
                                    resources,
                                    err_ty,
                                    format!("HTTP incoming body error: {code:?}"),
                                    Some(code),
                                )?;
                                return Ok((ctx, Some(ComponentVal::err(Some(se)))));
                            }
                        }
                    } else if let Some(rd) = &orig_in_bread {
                        let (next_ctx, res) = delegate_async_host_func(
                            rd,
                            ctx,
                            vec![ComponentVal::Borrow(src_h), ComponentVal::U64(want)],
                        )
                        .await?;
                        ctx = next_ctx;
                        match res {
                            Some(ComponentVal::Result(Ok(Some(v)))) => {
                                v.as_bytes().map_err(component_err)?
                            }
                            other => return Ok((ctx, other)),
                        }
                    } else {
                        Vec::new()
                    };
                    if bytes.is_empty() {
                        return Ok((ctx, Some(ComponentVal::ok(Some(ComponentVal::U64(0))))));
                    }
                    let count = bytes.len() as u64;
                    if let Some(dst) = dst_http {
                        match dst.push_nonblocking(&bytes) {
                            Ok(()) => {
                                Ok((ctx, Some(ComponentVal::ok(Some(ComponentVal::U64(count))))))
                            }
                            Err(OutputWriteErr::Closed) => {
                                Ok((ctx, Some(ComponentVal::err(Some(http_stream_closed_val())))))
                            }
                            Err(OutputWriteErr::Failed(msg)) => {
                                let (_, resources) = ctx.split();
                                let se = make_http_stream_failed(resources, err_ty, msg, None)?;
                                Ok((ctx, Some(ComponentVal::err(Some(se)))))
                            }
                        }
                    } else if let Some(wr) = &orig_out_bwrite {
                        let (next_ctx, res) = delegate_async_host_func(
                            wr,
                            ctx,
                            vec![ComponentVal::Borrow(dst_h), ComponentVal::bytes(&bytes)],
                        )
                        .await?;
                        match res {
                            Some(ComponentVal::Result(Ok(_))) => Ok((
                                next_ctx,
                                Some(ComponentVal::ok(Some(ComponentVal::U64(count)))),
                            )),
                            other => Ok((next_ctx, other)),
                        }
                    } else {
                        Ok((ctx, Some(ComponentVal::ok(Some(ComponentVal::U64(0))))))
                    }
                })
            }),
        );
    }

    // [method]output-stream.subscribe
    if let Some(prev) = streams_inst.funcs.remove("[method]output-stream.subscribe") {
        let ty = prev.ty.clone();
        let prev_cb = Arc::clone(&prev.callback);
        streams_inst.funcs.insert(
            "[method]output-stream.subscribe".into(),
            NativeHostFunc::new(ty, move |ctx, args| {
                let h = expect_handle(args.first())?;
                let http_out = ctx.with_resources(|res| {
                    Ok(res
                        .get_payload::<StreamingHttpOutputStream>(out_ty, h.table_id)
                        .ok()
                        .map(|s| Arc::clone(&s.state)))
                })?;
                if let Some(state) = http_out {
                    let ph = ctx.with_resources(|res| {
                        res.new_host_own(
                            poll_ty,
                            WasiPollable::HttpFuture(HttpFutureState::for_stream_output(state)),
                        )
                    })?;
                    return Ok(Some(ComponentVal::Own(ph)));
                }
                (prev_cb)(ctx, args)
            }),
        );
    }

    Ok(())
}

// -----------------------------------------------------------------------------
// Inbound TLS Server Configuration, Multi-Worker Coordination & Async Transport
// -----------------------------------------------------------------------------

#[cfg(feature = "tls")]
#[derive(Clone)]
pub(crate) struct SharedTlsServerConfig {
    inner: Arc<rustls::ServerConfig>,
}

#[cfg(not(feature = "tls"))]
#[derive(Clone)]
pub(crate) struct SharedTlsServerConfig;

#[cfg(feature = "tls")]
pub(crate) fn build_tls_server_config(
    cfg: &TlsServerConfig,
    enable_http2: bool,
) -> Result<SharedTlsServerConfig> {
    let mut cert_cursor = io::Cursor::new(cfg.cert_chain_pem.as_slice());
    let mut certs = Vec::new();
    for item in rustls_pemfile::certs(&mut cert_cursor) {
        let cert = item.map_err(|e| {
            component_err(ComponentError::canon(format!(
                "invalid PEM certificate chain in TlsServerConfig: {e}"
            )))
        })?;
        certs.push(cert);
    }
    if certs.is_empty() {
        return Err(component_err(ComponentError::canon(
            "TlsServerConfig contains no PEM certificates",
        )));
    }

    let mut key_cursor = io::Cursor::new(cfg.private_key_pem.as_slice());
    let key = rustls_pemfile::private_key(&mut key_cursor)
        .map_err(|e| {
            component_err(ComponentError::canon(format!(
                "invalid PEM private key in TlsServerConfig: {e}"
            )))
        })?
        .ok_or_else(|| {
            component_err(ComponentError::canon(
                "TlsServerConfig contains no PEM private key",
            ))
        })?;

    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut server_cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| {
            component_err(ComponentError::canon(format!(
                "failed to configure TLS server protocol versions: {e}"
            )))
        })?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| {
            component_err(ComponentError::canon(format!(
                "invalid TLS server certificate or private key: {e}"
            )))
        })?;
    server_cfg.alpn_protocols = if enable_http2 {
        alpn_protocols_with_h2()
    } else {
        vec![b"http/1.1".to_vec()]
    };
    Ok(SharedTlsServerConfig {
        inner: Arc::new(server_cfg),
    })
}

#[cfg(not(feature = "tls"))]
pub(crate) fn build_tls_server_config(
    _cfg: &TlsServerConfig,
    _enable_http2: bool,
) -> Result<SharedTlsServerConfig> {
    Err(component_err(ComponentError::canon(
        "HTTPS server TLS termination requires building wtime-component-host with --features tls",
    )))
}

pub(crate) fn resolve_worker_count(workers: usize) -> usize {
    if workers == 0 {
        thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(1)
            .max(1)
    } else {
        workers
    }
}

/// Runs a non-blocking, OS-reactor-driven streaming HTTP/1.1 & HTTPS server on `listener`,
/// scaling across [`HttpServerConfig::workers`] independent [`AsyncComponentRuntime`] threads
/// (each with its own `OsReactor` and `NativeComponentLinker`) and multiplexing connections and
/// `wasi:http/incoming-handler@0.2.0::handle` guest fibers without blocking worker threads.
pub fn serve_wasi_http<F>(
    engine: &Engine,
    component: &NativeComponent,
    listener: TcpListener,
    config: HttpServerConfig,
    make_ctx: F,
) -> Result<()>
where
    F: Fn() -> WasiHostCtx + Sync,
{
    serve_wasi_http_fallible(engine, component, listener, config, || Ok(make_ctx()))
}

struct ActiveStoresState {
    next_id: u64,
    handles: HashMap<u64, InterruptHandle>,
    hard_shutdown_expired: bool,
}

/// RAII guard registering an active request `Store`'s [`InterruptHandle`] with
/// [`SharedServerCoordinator`] so the off-reactor shutdown watchdog can preempt non-yielding Wasm
/// execution (including component initialization) if `shutdown_timeout` expires.
pub(crate) struct ActiveStoreGuard {
    coordinator: Arc<SharedServerCoordinator>,
    id: u64,
}

impl Drop for ActiveStoreGuard {
    fn drop(&mut self) {
        let mut st = self
            .coordinator
            .active_stores
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        st.handles.remove(&self.id);
    }
}

pub(crate) struct SharedServerCoordinator {
    max_requests: Option<usize>,
    handled: AtomicUsize,
    external_shutdown: Option<Arc<AtomicBool>>,
    internal_stop: AtomicBool,
    worker_accept_wakers: Mutex<Vec<Option<Waker>>>,
    worker_idle_maps: Vec<Arc<Mutex<HashMap<u64, Waker>>>>,
    active_stores: Mutex<ActiveStoresState>,
    #[cfg(any(windows, test))]
    acceptor_waker: Mutex<Option<Waker>>,
}

impl SharedServerCoordinator {
    pub(crate) fn new(config: &HttpServerConfig, num_workers: usize) -> Arc<Self> {
        let mut accept_wakers = Vec::with_capacity(num_workers);
        let mut idle_maps = Vec::with_capacity(num_workers);
        for _ in 0..num_workers {
            accept_wakers.push(None);
            idle_maps.push(Arc::new(Mutex::new(HashMap::new())));
        }
        Arc::new(Self {
            max_requests: config.max_requests,
            handled: AtomicUsize::new(0),
            external_shutdown: config.shutdown.clone(),
            internal_stop: AtomicBool::new(false),
            worker_accept_wakers: Mutex::new(accept_wakers),
            worker_idle_maps: idle_maps,
            active_stores: Mutex::new(ActiveStoresState {
                next_id: 1,
                handles: HashMap::new(),
                hard_shutdown_expired: false,
            }),
            #[cfg(any(windows, test))]
            acceptor_waker: Mutex::new(None),
        })
    }

    pub(crate) fn register_active_store(
        self: &Arc<Self>,
        handle: InterruptHandle,
    ) -> ActiveStoreGuard {
        let (id, already_expired) = {
            let mut st = self.active_stores.lock().unwrap_or_else(|e| e.into_inner());
            let id = st.next_id;
            st.next_id = id.wrapping_add(1);
            let expired = st.hard_shutdown_expired;
            st.handles.insert(id, handle.clone());
            (id, expired)
        };
        if already_expired {
            handle.interrupt();
        }
        ActiveStoreGuard {
            coordinator: Arc::clone(self),
            id,
        }
    }

    fn interrupt_all_active_stores(&self) {
        let handles: Vec<InterruptHandle> = {
            let mut st = self.active_stores.lock().unwrap_or_else(|e| e.into_inner());
            st.hard_shutdown_expired = true;
            st.handles.values().cloned().collect()
        };
        for h in handles {
            h.interrupt();
        }
    }

    fn is_shutdown(&self) -> bool {
        self.internal_stop.load(Ordering::Acquire)
            || self
                .external_shutdown
                .as_ref()
                .is_some_and(|flag| flag.load(Ordering::Acquire))
    }

    fn reached_max_requests(&self) -> bool {
        self.max_requests
            .is_some_and(|max| self.handled.load(Ordering::Acquire) >= max)
    }

    fn should_stop_accepting(&self) -> bool {
        self.reached_max_requests() || self.is_shutdown()
    }

    #[cfg(any(windows, test))]
    fn has_external_shutdown(&self) -> bool {
        self.external_shutdown.is_some()
    }

    pub(crate) fn notify_all_stop(&self) {
        self.internal_stop.store(true, Ordering::Release);
        #[cfg(any(windows, test))]
        self.wake_acceptor();
        let accept_wakers: Vec<Waker> = {
            let mut g = self
                .worker_accept_wakers
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            g.iter_mut().filter_map(Option::take).collect()
        };
        for w in accept_wakers {
            w.wake();
        }
        for idle_map in &self.worker_idle_maps {
            let idle_wakers: Vec<Waker> = {
                let mut g = idle_map.lock().unwrap_or_else(|e| e.into_inner());
                g.drain().map(|(_, w)| w).collect()
            };
            for w in idle_wakers {
                w.wake();
            }
        }
    }

    #[cfg(any(windows, test))]
    fn set_acceptor_waker(&self, waker: &Waker) {
        let mut g = self
            .acceptor_waker
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        store_waker(&mut g, waker);
    }

    #[cfg(any(windows, test))]
    fn clear_acceptor_waker(&self) {
        let mut g = self
            .acceptor_waker
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *g = None;
    }

    #[cfg(any(windows, test))]
    fn wake_acceptor(&self) {
        let w = self
            .acceptor_waker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(w) = w {
            w.wake();
        }
    }

    fn set_accept_waker(&self, worker_idx: usize, waker: &Waker) {
        let mut g = self
            .worker_accept_wakers
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = g.get_mut(worker_idx) {
            store_waker(slot, waker);
        }
    }

    fn clear_accept_waker(&self, worker_idx: usize) {
        let mut g = self
            .worker_accept_wakers
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = g.get_mut(worker_idx) {
            *slot = None;
        }
    }

    fn wake_accept(&self, worker_idx: usize) {
        let w = {
            let mut g = self
                .worker_accept_wakers
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            g.get_mut(worker_idx).and_then(Option::take)
        };
        if let Some(w) = w {
            w.wake();
        }
    }
}

pub(crate) struct ServerControl {
    coordinator: Arc<SharedServerCoordinator>,
    pub(crate) worker_idx: usize,
    max_concurrent: usize,
    active_connections: Cell<usize>,
    next_idle_waker_id: Cell<u64>,
    idle_wakers: Arc<Mutex<HashMap<u64, Waker>>>,
}

impl ServerControl {
    #[cfg(test)]
    fn new(config: &HttpServerConfig) -> Rc<Self> {
        let coordinator = SharedServerCoordinator::new(config, 1);
        Self::for_worker(coordinator, 0, config.max_concurrent_connections.max(1))
    }

    pub(crate) fn for_worker(
        coordinator: Arc<SharedServerCoordinator>,
        worker_idx: usize,
        max_concurrent: usize,
    ) -> Rc<Self> {
        let idle_wakers = Arc::clone(&coordinator.worker_idle_maps[worker_idx]);
        Rc::new(Self {
            coordinator,
            worker_idx,
            max_concurrent: max_concurrent.max(1),
            active_connections: Cell::new(0),
            next_idle_waker_id: Cell::new(1),
            idle_wakers,
        })
    }

    fn has_external_shutdown(&self) -> bool {
        self.coordinator.external_shutdown.is_some()
    }

    pub(crate) fn is_shutdown(&self) -> bool {
        self.coordinator.is_shutdown()
    }

    pub(crate) fn should_stop_accepting(&self) -> bool {
        self.coordinator.should_stop_accepting()
    }

    /// Atomically attempts to claim one global request slot toward `max_requests`.
    /// Returns `(claimed, reached_cap_now)`.
    pub(crate) fn try_claim_request(&self) -> (bool, bool) {
        if let Some(max) = self.coordinator.max_requests {
            loop {
                let cur = self.coordinator.handled.load(Ordering::Acquire);
                if cur >= max {
                    return (false, true);
                }
                let next = cur + 1;
                if self
                    .coordinator
                    .handled
                    .compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    let reached = next >= max;
                    if reached {
                        self.coordinator.notify_all_stop();
                    }
                    return (true, reached);
                }
            }
        } else {
            self.coordinator.handled.fetch_add(1, Ordering::Relaxed);
            (true, false)
        }
    }

    pub(crate) fn notify_stop(&self) {
        self.coordinator.notify_all_stop();
    }

    pub(crate) fn register_active_store(&self, handle: InterruptHandle) -> ActiveStoreGuard {
        self.coordinator.register_active_store(handle)
    }

    fn set_accept_waker(&self, waker: &Waker) {
        self.coordinator.set_accept_waker(self.worker_idx, waker);
    }

    fn clear_accept_waker(&self) {
        self.coordinator.clear_accept_waker(self.worker_idx);
    }

    fn wake_accept(&self) {
        self.coordinator.wake_accept(self.worker_idx);
    }

    fn upsert_idle_waker(&self, existing_id: Option<u64>, waker: &Waker) -> u64 {
        let mut map = self.idle_wakers.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(id) = existing_id {
            if map.get(&id).is_none_or(|prev| !prev.will_wake(waker)) {
                map.insert(id, waker.clone());
            }
            return id;
        }
        let id = loop {
            let cand = self.next_idle_waker_id.get();
            self.next_idle_waker_id.set(cand.wrapping_add(1));
            if cand != 0 && !map.contains_key(&cand) {
                break cand;
            }
        };
        map.insert(id, waker.clone());
        id
    }

    fn remove_idle_waker(&self, id: u64) {
        self.idle_wakers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
    }

    #[cfg(test)]
    fn idle_waker_count(&self) -> usize {
        self.idle_wakers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }
}

#[cfg(any(windows, test))]
pub(crate) struct WorkerStreamQueue {
    queue: Mutex<VecDeque<TcpStream>>,
    in_flight: AtomicUsize,
    closed: AtomicBool,
    max_conns: usize,
}

#[cfg(any(windows, test))]
impl WorkerStreamQueue {
    fn new(max_conns: usize) -> Arc<Self> {
        Arc::new(Self {
            queue: Mutex::new(VecDeque::new()),
            in_flight: AtomicUsize::new(0),
            closed: AtomicBool::new(false),
            max_conns: max_conns.max(1),
        })
    }

    fn has_capacity(&self) -> bool {
        !self.closed.load(Ordering::Acquire)
            && self.in_flight.load(Ordering::Acquire) < self.max_conns
    }

    fn try_push(&self, stream: TcpStream) -> std::result::Result<(), TcpStream> {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if self.closed.load(Ordering::Acquire)
            || self.in_flight.load(Ordering::Acquire) >= self.max_conns
        {
            return Err(stream);
        }
        self.in_flight.fetch_add(1, Ordering::AcqRel);
        q.push_back(stream);
        Ok(())
    }

    fn try_pop(&self) -> Option<TcpStream> {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if self.closed.load(Ordering::Acquire) {
            return None;
        }
        q.pop_front()
    }

    fn close_and_discard(&self) {
        let discarded: Vec<TcpStream> = {
            let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            self.closed.store(true, Ordering::Release);
            let drained: Vec<TcpStream> = q.drain(..).collect();
            if !drained.is_empty() {
                self.in_flight.fetch_sub(drained.len(), Ordering::AcqRel);
            }
            drained
        };
        drop(discarded);
    }

    fn release_slot(&self) {
        self.in_flight.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(crate) enum WorkerAcceptSource {
    Listener(TcpListener),
    #[cfg(any(windows, test))]
    Channel(Arc<WorkerStreamQueue>),
}

impl WorkerAcceptSource {
    #[cfg(any(windows, test))]
    fn channel_queue(&self) -> Option<Arc<WorkerStreamQueue>> {
        match self {
            Self::Listener(_) => None,
            Self::Channel(q) => Some(Arc::clone(q)),
        }
    }
}

pub(crate) struct ActiveConnGuard {
    ctrl: Rc<ServerControl>,
    #[cfg(any(windows, test))]
    channel_queue: Option<Arc<WorkerStreamQueue>>,
}

impl ActiveConnGuard {
    pub(crate) fn new(ctrl: Rc<ServerControl>, source: &WorkerAcceptSource) -> Self {
        ctrl.active_connections
            .set(ctrl.active_connections.get().saturating_add(1));
        #[cfg(not(any(windows, test)))]
        let _ = source;
        Self {
            ctrl,
            #[cfg(any(windows, test))]
            channel_queue: source.channel_queue(),
        }
    }
}

impl Drop for ActiveConnGuard {
    fn drop(&mut self) {
        self.ctrl
            .active_connections
            .set(self.ctrl.active_connections.get().saturating_sub(1));
        #[cfg(any(windows, test))]
        if let Some(q) = &self.channel_queue {
            q.release_slot();
            self.ctrl.coordinator.wake_acceptor();
        }
        self.ctrl.wake_accept();
    }
}

pub(crate) struct AsyncAcceptFuture<'a> {
    pub(crate) source: &'a WorkerAcceptSource,
    pub(crate) ctrl: &'a Rc<ServerControl>,
    pub(crate) io_guard: Option<ReactorIoGuard>,
    pub(crate) timer: TimerRegistration,
}

impl Drop for AsyncAcceptFuture<'_> {
    fn drop(&mut self) {
        self.io_guard = None;
        self.timer.cancel();
        self.ctrl.clear_accept_waker();
    }
}

impl Future for AsyncAcceptFuture<'_> {
    type Output = std::result::Result<Option<TcpStream>, io::Error>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.io_guard = None;
        if self.ctrl.should_stop_accepting() {
            self.timer.cancel();
            self.ctrl.clear_accept_waker();
            self.ctrl.notify_stop();
            return Poll::Ready(Ok(None));
        }
        if self.ctrl.active_connections.get() >= self.ctrl.max_concurrent {
            self.ctrl.set_accept_waker(cx.waker());
            if self.ctrl.should_stop_accepting() {
                self.timer.cancel();
                self.ctrl.clear_accept_waker();
                self.ctrl.notify_stop();
                return Poll::Ready(Ok(None));
            }
            if self.ctrl.has_external_shutdown() {
                self.timer
                    .arm(cx, Instant::now() + Duration::from_millis(25));
            } else {
                self.timer.cancel();
            }
            return Poll::Pending;
        }
        match self.source {
            WorkerAcceptSource::Listener(listener) => loop {
                match listener.accept() {
                    Ok((stream, _peer)) => {
                        self.timer.cancel();
                        self.ctrl.clear_accept_waker();
                        return Poll::Ready(Ok(Some(stream)));
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        self.ctrl.set_accept_waker(cx.waker());
                        if self.ctrl.should_stop_accepting() {
                            self.timer.cancel();
                            self.ctrl.clear_accept_waker();
                            self.ctrl.notify_stop();
                            return Poll::Ready(Ok(None));
                        }
                        let now = Instant::now();
                        let mut wake_at: Option<Instant> = None;
                        if let Some(Ok(guard)) =
                            register_current_tcp_listener(listener, ReactorInterest::READABLE, cx)
                        {
                            self.io_guard = Some(guard);
                        } else {
                            wake_at = Some(now + Duration::from_millis(5));
                        }
                        if self.ctrl.has_external_shutdown() {
                            let shutdown_poll = now + Duration::from_millis(25);
                            wake_at = Some(match wake_at {
                                Some(prev) => prev.min(shutdown_poll),
                                None => shutdown_poll,
                            });
                        }
                        if let Some(dl) = wake_at {
                            self.timer.arm(cx, dl);
                        } else {
                            self.timer.cancel();
                        }
                        return Poll::Pending;
                    }
                    Err(e) => {
                        self.timer.cancel();
                        self.ctrl.clear_accept_waker();
                        return Poll::Ready(Err(e));
                    }
                }
            },
            #[cfg(any(windows, test))]
            WorkerAcceptSource::Channel(queue) => {
                if let Some(stream) = queue.try_pop() {
                    self.timer.cancel();
                    self.ctrl.clear_accept_waker();
                    return Poll::Ready(Ok(Some(stream)));
                }
                self.ctrl.set_accept_waker(cx.waker());
                if self.ctrl.should_stop_accepting() {
                    self.timer.cancel();
                    self.ctrl.clear_accept_waker();
                    self.ctrl.notify_stop();
                    return Poll::Ready(Ok(None));
                }
                if let Some(stream) = queue.try_pop() {
                    self.timer.cancel();
                    self.ctrl.clear_accept_waker();
                    return Poll::Ready(Ok(Some(stream)));
                }
                if self.ctrl.has_external_shutdown() {
                    self.timer
                        .arm(cx, Instant::now() + Duration::from_millis(25));
                } else {
                    self.timer.cancel();
                }
                Poll::Pending
            }
        }
    }
}

#[cfg(any(windows, test))]
struct DedicatedAcceptorFuture<'a> {
    listener: &'a TcpListener,
    coordinator: &'a Arc<SharedServerCoordinator>,
    queues: &'a [Arc<WorkerStreamQueue>],
    next_worker: usize,
    io_guard: Option<ReactorIoGuard>,
    timer: TimerRegistration,
}

#[cfg(any(windows, test))]
impl DedicatedAcceptorFuture<'_> {
    fn any_has_capacity(&self) -> bool {
        self.queues.iter().any(|q| q.has_capacity())
    }

    fn dispatch_stream(&mut self, mut stream: TcpStream) {
        let n = self.queues.len();
        for offset in 0..n {
            let idx = (self.next_worker + offset) % n;
            match self.queues[idx].try_push(stream) {
                Ok(()) => {
                    self.next_worker = (idx + 1) % n;
                    self.coordinator.wake_accept(idx);
                    return;
                }
                Err(returned) => {
                    stream = returned;
                }
            }
        }
        // Unreachable while only the acceptor increments `in_flight`, because `any_has_capacity()`
        // held before `accept()`. Drop `stream` cleanly as a defensive fallback.
        drop(stream);
    }
}

#[cfg(any(windows, test))]
impl Drop for DedicatedAcceptorFuture<'_> {
    fn drop(&mut self) {
        self.io_guard = None;
        self.timer.cancel();
        self.coordinator.clear_acceptor_waker();
    }
}

#[cfg(any(windows, test))]
impl Future for DedicatedAcceptorFuture<'_> {
    type Output = std::result::Result<(), io::Error>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.io_guard = None;
        loop {
            if self.coordinator.should_stop_accepting() {
                self.timer.cancel();
                self.coordinator.clear_acceptor_waker();
                for q in self.queues {
                    q.close_and_discard();
                }
                self.coordinator.notify_all_stop();
                return Poll::Ready(Ok(()));
            }
            if !self.any_has_capacity() {
                self.coordinator.set_acceptor_waker(cx.waker());
                if self.coordinator.should_stop_accepting() {
                    self.timer.cancel();
                    self.coordinator.clear_acceptor_waker();
                    for q in self.queues {
                        q.close_and_discard();
                    }
                    self.coordinator.notify_all_stop();
                    return Poll::Ready(Ok(()));
                }
                if self.any_has_capacity() {
                    continue;
                }
                if self.coordinator.has_external_shutdown() {
                    self.timer
                        .arm(cx, Instant::now() + Duration::from_millis(25));
                } else {
                    self.timer.cancel();
                }
                return Poll::Pending;
            }
            match self.listener.accept() {
                Ok((stream, _peer)) => {
                    self.dispatch_stream(stream);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    self.coordinator.set_acceptor_waker(cx.waker());
                    if self.coordinator.should_stop_accepting() {
                        self.timer.cancel();
                        self.coordinator.clear_acceptor_waker();
                        for q in self.queues {
                            q.close_and_discard();
                        }
                        self.coordinator.notify_all_stop();
                        return Poll::Ready(Ok(()));
                    }
                    let now = Instant::now();
                    let mut wake_at: Option<Instant> = None;
                    if let Some(Ok(guard)) =
                        register_current_tcp_listener(self.listener, ReactorInterest::READABLE, cx)
                    {
                        self.io_guard = Some(guard);
                    } else {
                        wake_at = Some(now + Duration::from_millis(5));
                    }
                    if self.coordinator.has_external_shutdown() {
                        let shutdown_poll = now + Duration::from_millis(25);
                        wake_at = Some(match wake_at {
                            Some(prev) => prev.min(shutdown_poll),
                            None => shutdown_poll,
                        });
                    }
                    if let Some(dl) = wake_at {
                        self.timer.arm(cx, dl);
                    } else {
                        self.timer.cancel();
                    }
                    return Poll::Pending;
                }
                Err(e) => {
                    self.timer.cancel();
                    self.coordinator.clear_acceptor_waker();
                    self.coordinator.notify_all_stop();
                    return Poll::Ready(Err(e));
                }
            }
        }
    }
}

pub(crate) struct AsyncDrainConnectionsFuture<'a> {
    pub(crate) ctrl: &'a Rc<ServerControl>,
    pub(crate) deadline: Instant,
    pub(crate) timer: TimerRegistration,
}

impl Drop for AsyncDrainConnectionsFuture<'_> {
    fn drop(&mut self) {
        self.timer.cancel();
        self.ctrl.clear_accept_waker();
    }
}

impl Future for AsyncDrainConnectionsFuture<'_> {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.ctrl.active_connections.get() == 0 {
            self.timer.cancel();
            self.ctrl.clear_accept_waker();
            return Poll::Ready(());
        }
        let now = Instant::now();
        if now >= self.deadline {
            self.timer.cancel();
            self.ctrl.clear_accept_waker();
            return Poll::Ready(());
        }
        self.ctrl.set_accept_waker(cx.waker());
        if self.ctrl.active_connections.get() == 0 {
            self.timer.cancel();
            self.ctrl.clear_accept_waker();
            return Poll::Ready(());
        }
        let deadline = self.deadline;
        self.timer.arm(cx, deadline);
        Poll::Pending
    }
}

// -----------------------------------------------------------------------------
// Shared Server Validation, Epoch Ticker & Telemetry Helpers
// -----------------------------------------------------------------------------

pub(crate) fn validate_server_config_on_engine(
    engine: &Engine,
    config: &HttpServerConfig,
) -> Result<()> {
    if let Some(fuel) = config.max_fuel {
        let mut probe = Store::try_new(engine, ()).map_err(|e| {
            component_err(ComponentError::canon(format!(
                "failed to validate fuel configuration on Engine: {e}"
            )))
        })?;
        probe.set_fuel(fuel).map_err(|_| {
            component_err(ComponentError::canon(
                "HttpServerConfig::max_fuel requires Config::consume_fuel(true) on the Engine",
            ))
        })?;
    }
    if config.epoch_timeout.is_some() && !engine.get_epoch_interruption() {
        return Err(component_err(ComponentError::canon(
            "HttpServerConfig::epoch_timeout requires Config::epoch_interruption(true) on the Engine",
        )));
    }
    Ok(())
}

struct EpochDeadlineEntry {
    deadline: Instant,
    handle: InterruptHandle,
    expired: Arc<AtomicBool>,
}

struct EpochTickerState {
    entries: HashMap<u64, EpochDeadlineEntry>,
    stop: bool,
}

/// Shared single-thread monotonic deadline watchdog driving per-request
/// [`HttpServerConfig::epoch_timeout`] deadlines across all HTTP workers of a single server
/// instance.
///
/// Targets each request's individual [`InterruptHandle`] directly rather than incrementing the
/// shared [`Engine`] epoch counter, preventing interference across multiple servers sharing one
/// [`Engine`] and never firing early on spurious condvar wakeups. Sleeps with zero CPU usage
/// whenever no requests are active.
pub(crate) struct ServerEpochTicker {
    state: Arc<(Mutex<EpochTickerState>, Condvar)>,
    next_id: AtomicU64,
    timeout: Duration,
    handle: Option<thread::JoinHandle<()>>,
}

/// RAII guard registering a request's [`Store`] with [`ServerEpochTicker`] and carrying its
/// monotonic deadline for cooperative async reactor cancellation.
pub(crate) struct EpochRequestGuard {
    state: Arc<(Mutex<EpochTickerState>, Condvar)>,
    id: u64,
    deadline: Instant,
}

impl EpochRequestGuard {
    pub(crate) fn deadline(&self) -> Instant {
        self.deadline
    }
}

impl Drop for EpochRequestGuard {
    fn drop(&mut self) {
        let (lock, _) = &*self.state;
        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
        st.entries.remove(&self.id);
    }
}

/// Pairs native Wasm preemption from [`ServerEpochTicker`] with a cooperative reactor timer so
/// guests suspended inside async host waits (such as `wasi:io/poll` or outbound HTTP) are also
/// cancelled promptly when `epoch_timeout` expires.
pub(crate) struct EpochTimeoutFuture<F> {
    inner: Pin<Box<F>>,
    deadline: Option<Instant>,
    timer: TimerRegistration,
}

impl<F> EpochTimeoutFuture<F> {
    pub(crate) fn new(inner: F, deadline: Option<Instant>) -> Self {
        Self {
            inner: Box::pin(inner),
            deadline,
            timer: TimerRegistration::new(),
        }
    }
}

impl<F: Future<Output = Result<R>>, R> Future for EpochTimeoutFuture<F> {
    type Output = Result<R>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if let Poll::Ready(res) = self.inner.as_mut().poll(cx) {
            self.timer.cancel();
            return Poll::Ready(res);
        }
        if let Some(deadline) = self.deadline {
            if Instant::now() >= deadline {
                self.timer.cancel();
                return Poll::Ready(Err(component_err(ComponentError::canon(
                    "HTTP request epoch_timeout expired",
                ))));
            }
            self.timer.arm(cx, deadline);
        }
        Poll::Pending
    }
}

impl<F> Drop for EpochTimeoutFuture<F> {
    fn drop(&mut self) {
        self.timer.cancel();
    }
}

impl ServerEpochTicker {
    pub(crate) fn start(_engine: &Engine, timeout: Duration) -> Result<Self> {
        let state = Arc::new((
            Mutex::new(EpochTickerState {
                entries: HashMap::new(),
                stop: false,
            }),
            Condvar::new(),
        ));
        let worker_state = Arc::clone(&state);
        let handle = thread::Builder::new()
            .name("wtime-http-epoch-ticker".to_owned())
            .spawn(move || {
                let (lock, cvar) = &*worker_state;
                loop {
                    let expired_handles: Vec<(InterruptHandle, Arc<AtomicBool>)> = {
                        let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if st.stop {
                                return;
                            }
                            let now = Instant::now();
                            let mut due_ids = Vec::new();
                            let mut earliest: Option<Instant> = None;
                            for (&id, entry) in &st.entries {
                                if entry.deadline <= now {
                                    due_ids.push(id);
                                } else {
                                    earliest = Some(match earliest {
                                        Some(prev) => prev.min(entry.deadline),
                                        None => entry.deadline,
                                    });
                                }
                            }
                            if !due_ids.is_empty() {
                                let mut to_interrupt = Vec::with_capacity(due_ids.len());
                                for id in due_ids {
                                    if let Some(entry) = st.entries.remove(&id) {
                                        to_interrupt.push((entry.handle, entry.expired));
                                    }
                                }
                                break to_interrupt;
                            }
                            st = match earliest {
                                Some(dl) => {
                                    let wait = dl.saturating_duration_since(Instant::now());
                                    if wait.is_zero() {
                                        continue;
                                    }
                                    let (next_st, _) = cvar
                                        .wait_timeout(st, wait)
                                        .unwrap_or_else(|e| e.into_inner());
                                    next_st
                                }
                                None => cvar.wait(st).unwrap_or_else(|e| e.into_inner()),
                            };
                        }
                    };
                    for (handle, expired) in expired_handles {
                        expired.store(true, Ordering::Release);
                        handle.interrupt();
                    }
                }
            })
            .map_err(|e| {
                component_err(ComponentError::canon(format!(
                    "failed to spawn HTTP server epoch ticker thread: {e}"
                )))
            })?;
        Ok(Self {
            state,
            next_id: AtomicU64::new(1),
            timeout,
            handle: Some(handle),
        })
    }

    pub(crate) fn arm_store<T>(&self, store: &mut Store<T>) -> EpochRequestGuard {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let now = Instant::now();
        let deadline = now + self.timeout;
        let handle = store.interrupt_handle();
        let expired = Arc::new(AtomicBool::new(false));
        if self.timeout.is_zero() {
            expired.store(true, Ordering::Release);
            handle.interrupt();
        } else {
            let (lock, cvar) = &*self.state;
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            let earlier = st
                .entries
                .values()
                .map(|e| e.deadline)
                .min()
                .is_none_or(|min_dl| deadline < min_dl);
            st.entries.insert(
                id,
                EpochDeadlineEntry {
                    deadline,
                    handle,
                    expired,
                },
            );
            if earlier {
                cvar.notify_all();
            }
        }
        EpochRequestGuard {
            state: Arc::clone(&self.state),
            id,
            deadline,
        }
    }
}

impl Drop for ServerEpochTicker {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.state;
        {
            let mut st = lock.lock().unwrap_or_else(|e| e.into_inner());
            st.stop = true;
            cvar.notify_all();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Off-reactor shutdown watchdog that monitors an external [`HttpServerConfig::shutdown`] flag
/// and enforces `shutdown_timeout` against non-yielding Wasm guests by interrupting all active
/// [`Store`] handles registered on [`SharedServerCoordinator`] once the drain grace period ends.
struct ServerShutdownWatchdog {
    stop_state: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<thread::JoinHandle<()>>,
}

impl ServerShutdownWatchdog {
    fn start(
        coordinator: Arc<SharedServerCoordinator>,
        shutdown_flag: Arc<AtomicBool>,
        shutdown_timeout: Duration,
    ) -> Result<Self> {
        let stop_state = Arc::new((Mutex::new(false), Condvar::new()));
        let worker_stop = Arc::clone(&stop_state);
        let handle = thread::Builder::new()
            .name("wtime-http-shutdown-watchdog".to_owned())
            .spawn(move || {
                let (lock, cvar) = &*worker_stop;
                let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
                while !*stopped && !shutdown_flag.load(Ordering::Acquire) {
                    let (next, _) = cvar
                        .wait_timeout(stopped, Duration::from_millis(10))
                        .unwrap_or_else(|e| e.into_inner());
                    stopped = next;
                }
                if *stopped {
                    return;
                }
                drop(stopped);

                // Wake idle/accepting workers promptly as soon as shutdown is observed.
                coordinator.notify_all_stop();

                let drain_deadline = Instant::now() + shutdown_timeout;
                let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
                while !*stopped {
                    let now = Instant::now();
                    if now >= drain_deadline {
                        drop(stopped);
                        coordinator.interrupt_all_active_stores();
                        coordinator.notify_all_stop();
                        // Periodically re-interrupt until workers unwind cleanly in case a store
                        // was mid-boundary right at the deadline.
                        stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
                        while !*stopped {
                            let (next, _) = cvar
                                .wait_timeout(stopped, Duration::from_millis(25))
                                .unwrap_or_else(|e| e.into_inner());
                            stopped = next;
                            if !*stopped {
                                drop(stopped);
                                coordinator.interrupt_all_active_stores();
                                stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
                            }
                        }
                        return;
                    }
                    let rem = drain_deadline.saturating_duration_since(now);
                    let (next, _) = cvar
                        .wait_timeout(stopped, rem)
                        .unwrap_or_else(|e| e.into_inner());
                    stopped = next;
                }
            })
            .map_err(|e| {
                component_err(ComponentError::canon(format!(
                    "failed to spawn HTTP shutdown watchdog thread: {e}"
                )))
            })?;
        Ok(Self {
            stop_state,
            handle: Some(handle),
        })
    }
}

impl Drop for ServerShutdownWatchdog {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.stop_state;
        {
            let mut stopped = lock.lock().unwrap_or_else(|e| e.into_inner());
            *stopped = true;
            cvar.notify_all();
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Exactly-once RAII metrics guard guaranteeing that every claimed HTTP request reports to
/// [`HttpServerConfig::on_request`], including requests aborted mid-flight by HTTP/2 peer resets
/// or `shutdown_timeout` drain expiry.
pub(crate) struct RequestMetricsGuard<'a> {
    config: &'a HttpServerConfig,
    method: String,
    path: String,
    status: u16,
    started_at: Instant,
    bytes_in: u64,
    bytes_out: u64,
    protocol: &'static str,
    worker_id: usize,
    error: Option<String>,
    emitted: bool,
}

impl<'a> RequestMetricsGuard<'a> {
    pub(crate) fn new(
        config: &'a HttpServerConfig,
        method: String,
        path: String,
        started_at: Instant,
        protocol: &'static str,
        worker_id: usize,
        initial_bytes_in: u64,
    ) -> Self {
        Self {
            config,
            method,
            path,
            status: 499,
            started_at,
            bytes_in: initial_bytes_in,
            bytes_out: 0,
            protocol,
            worker_id,
            error: Some("request cancelled before completion".to_owned()),
            emitted: false,
        }
    }

    pub(crate) fn set_request_info(&mut self, method: String, path: String, bytes_in: u64) {
        self.method = method;
        self.path = path;
        self.bytes_in = bytes_in;
    }

    pub(crate) fn finish(
        mut self,
        status: u16,
        bytes_in: u64,
        bytes_out: u64,
        error: Option<String>,
    ) {
        self.status = status;
        self.bytes_in = bytes_in;
        self.bytes_out = bytes_out;
        self.error = error;
        self.emit_once();
    }

    fn emit_once(&mut self) {
        if self.emitted {
            return;
        }
        self.emitted = true;
        emit_request_metrics_with_protocol(
            self.config,
            std::mem::take(&mut self.method),
            std::mem::take(&mut self.path),
            self.status,
            self.started_at,
            self.bytes_in,
            self.bytes_out,
            self.protocol,
            self.worker_id,
            self.error.take(),
        );
    }
}

impl Drop for RequestMetricsGuard<'_> {
    fn drop(&mut self) {
        self.emit_once();
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn emit_request_metrics_with_protocol(
    config: &HttpServerConfig,
    method: String,
    path: String,
    status: u16,
    started_at: Instant,
    bytes_in: u64,
    bytes_out: u64,
    protocol: &'static str,
    worker_id: usize,
    error: Option<String>,
) {
    if let Some(cb) = &config.on_request {
        let metrics = HttpRequestMetrics {
            method,
            path,
            status,
            duration: started_at.elapsed(),
            bytes_in,
            bytes_out,
            protocol,
            worker_id,
            error,
        };
        cb(&metrics);
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn emit_request_metrics(
    config: &HttpServerConfig,
    method: String,
    path: String,
    status: u16,
    started_at: Instant,
    bytes_in: u64,
    bytes_out: u64,
    is_http_1_0: bool,
    worker_id: usize,
    error: Option<String>,
) {
    emit_request_metrics_with_protocol(
        config,
        method,
        path,
        status,
        started_at,
        bytes_in,
        bytes_out,
        if is_http_1_0 { "HTTP/1.0" } else { "HTTP/1.1" },
        worker_id,
        error,
    );
}

enum TransportReadStep {
    Bytes(usize),
    Eof,
    WouldBlock { want_read: bool, want_write: bool },
}

enum ServerTransport {
    Plain(TcpStream),
    #[cfg(feature = "tls")]
    Tls {
        stream: TcpStream,
        conn: Box<rustls::ServerConnection>,
        eof: bool,
    },
}

impl ServerTransport {
    fn is_tls(&self) -> bool {
        match self {
            Self::Plain(_) => false,
            #[cfg(feature = "tls")]
            Self::Tls { .. } => true,
        }
    }

    fn tcp_stream(&self) -> &TcpStream {
        match self {
            Self::Plain(s) => s,
            #[cfg(feature = "tls")]
            Self::Tls { stream, .. } => stream,
        }
    }

    fn register_reactor(
        &self,
        interest: ReactorInterest,
        cx: &Context<'_>,
    ) -> Option<io::Result<ReactorIoGuard>> {
        register_current_tcp_stream(self.tcp_stream(), interest, cx)
    }

    fn try_read_plaintext_nonblocking(
        &mut self,
        dst: &mut Vec<u8>,
        max_extra: usize,
    ) -> io::Result<TransportReadStep> {
        let mut tmp = [0u8; 4096];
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
                                "TLS server write returned 0 bytes",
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
                            return Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "TLS peer closed connection without close_notify",
                            ));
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
                                "TLS server flush returned 0 bytes",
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

    fn try_write_plaintext_nonblocking(&mut self, data: &[u8]) -> io::Result<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        match self {
            Self::Plain(stream) => loop {
                match stream.write(data) {
                    Ok(0) => {
                        return Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "http write returned 0 bytes",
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
}

#[cfg(feature = "tls")]
struct AsyncTlsHandshakeFuture<'a> {
    transport: &'a mut ServerTransport,
    deadline: Instant,
    ctrl: &'a Rc<ServerControl>,
    idle_waker_id: Option<u64>,
    io_guard: Option<ReactorIoGuard>,
    timer: TimerRegistration,
}

#[cfg(feature = "tls")]
impl AsyncTlsHandshakeFuture<'_> {
    fn clear_wait_registrations(&mut self) {
        self.io_guard = None;
        self.timer.cancel();
        if let Some(id) = self.idle_waker_id.take() {
            self.ctrl.remove_idle_waker(id);
        }
    }
}

#[cfg(feature = "tls")]
impl Drop for AsyncTlsHandshakeFuture<'_> {
    fn drop(&mut self) {
        self.clear_wait_registrations();
    }
}

#[cfg(feature = "tls")]
impl Future for AsyncTlsHandshakeFuture<'_> {
    type Output = io::Result<()>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        this.io_guard = None;
        if this.ctrl.should_stop_accepting() {
            this.clear_wait_registrations();
            this.ctrl.notify_stop();
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "server shutting down during TLS handshake",
            )));
        }
        let ServerTransport::Tls { stream, conn, .. } = &mut *this.transport else {
            this.clear_wait_registrations();
            return Poll::Ready(Ok(()));
        };
        loop {
            let mut blocked_write = false;
            while conn.wants_write() {
                match conn.write_tls(stream) {
                    Ok(0) => {
                        this.clear_wait_registrations();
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
                        this.clear_wait_registrations();
                        return Poll::Ready(Err(e));
                    }
                }
            }

            if !conn.is_handshaking() && !conn.wants_write() {
                this.clear_wait_registrations();
                return Poll::Ready(Ok(()));
            }

            let mut blocked_read = false;
            if conn.wants_read() && !blocked_write {
                match conn.read_tls(stream) {
                    Ok(0) => {
                        this.clear_wait_registrations();
                        return Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "EOF during TLS handshake",
                        )));
                    }
                    Ok(_) => match conn.process_new_packets() {
                        Ok(_) => continue,
                        Err(tls_err) => {
                            let _ = conn.write_tls(stream);
                            this.clear_wait_registrations();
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
                        this.clear_wait_registrations();
                        return Poll::Ready(Err(e));
                    }
                }
            }

            if blocked_read || blocked_write {
                let now = Instant::now();
                if now >= this.deadline {
                    this.clear_wait_registrations();
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "TLS handshake timed out",
                    )));
                }
                let id = this.ctrl.upsert_idle_waker(this.idle_waker_id, cx.waker());
                this.idle_waker_id = Some(id);
                if this.ctrl.should_stop_accepting() {
                    this.clear_wait_registrations();
                    this.ctrl.notify_stop();
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "server shutting down during TLS handshake",
                    )));
                }
                let interest = match (conn.wants_read(), conn.wants_write()) {
                    (true, true) => ReactorInterest::READABLE | ReactorInterest::WRITABLE,
                    (false, true) => ReactorInterest::WRITABLE,
                    _ => ReactorInterest::READABLE,
                };
                let mut wake_at = this.deadline;
                if let Some(Ok(guard)) = register_current_tcp_stream(stream, interest, cx) {
                    this.io_guard = Some(guard);
                } else {
                    wake_at = wake_at.min(now + Duration::from_millis(5));
                }
                if this.ctrl.has_external_shutdown() {
                    wake_at = wake_at.min(now + Duration::from_millis(25));
                }
                this.timer.arm(cx, wake_at);
                return Poll::Pending;
            }
        }
    }
}

#[cfg(feature = "tls")]
struct AsyncTlsShutdownFuture<'a> {
    transport: &'a mut ServerTransport,
    notified: bool,
    deadline: Instant,
    io_guard: Option<ReactorIoGuard>,
    timer: TimerRegistration,
}

#[cfg(feature = "tls")]
impl Future for AsyncTlsShutdownFuture<'_> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = self.get_mut();
        this.io_guard = None;
        let ServerTransport::Tls { stream, conn, .. } = &mut *this.transport else {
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

struct AsyncReadMoreFuture<'a> {
    transport: &'a mut ServerTransport,
    buf: &'a mut Vec<u8>,
    max_extra: usize,
    deadline: Instant,
    idle_ctrl: Option<&'a Rc<ServerControl>>,
    idle_waker_id: Option<u64>,
    io_guard: Option<ReactorIoGuard>,
    timer: TimerRegistration,
}

impl AsyncReadMoreFuture<'_> {
    fn clear_wait_registrations(&mut self) {
        self.io_guard = None;
        self.timer.cancel();
        if let (Some(ctrl), Some(id)) = (self.idle_ctrl, self.idle_waker_id.take()) {
            ctrl.remove_idle_waker(id);
        }
    }
}

impl Drop for AsyncReadMoreFuture<'_> {
    fn drop(&mut self) {
        self.clear_wait_registrations();
    }
}

impl Future for AsyncReadMoreFuture<'_> {
    type Output = io::Result<usize>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.io_guard = None;
        if let Some(ctrl) = self.idle_ctrl
            && ctrl.should_stop_accepting()
        {
            self.clear_wait_registrations();
            return Poll::Ready(Ok(0));
        }
        let max_extra = self.max_extra;
        let read_step = {
            let this = self.as_mut().get_mut();
            this.transport
                .try_read_plaintext_nonblocking(this.buf, max_extra)
        };
        match read_step {
            Ok(TransportReadStep::Bytes(n)) => {
                self.clear_wait_registrations();
                Poll::Ready(Ok(n))
            }
            Ok(TransportReadStep::Eof) => {
                self.clear_wait_registrations();
                Poll::Ready(Ok(0))
            }
            Ok(TransportReadStep::WouldBlock {
                want_read,
                want_write,
            }) => {
                let now = Instant::now();
                if now >= self.deadline {
                    self.clear_wait_registrations();
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "http connection read timed out",
                    )));
                }
                if let Some(ctrl) = self.idle_ctrl {
                    let id = ctrl.upsert_idle_waker(self.idle_waker_id, cx.waker());
                    self.idle_waker_id = Some(id);
                    if ctrl.should_stop_accepting() {
                        self.clear_wait_registrations();
                        ctrl.notify_stop();
                        return Poll::Ready(Ok(0));
                    }
                }
                let interest = match (want_read, want_write) {
                    (true, true) => ReactorInterest::READABLE | ReactorInterest::WRITABLE,
                    (false, true) => ReactorInterest::WRITABLE,
                    _ => ReactorInterest::READABLE,
                };
                let mut wake_at = self.deadline;
                if let Some(Ok(guard)) = self.transport.register_reactor(interest, cx) {
                    self.io_guard = Some(guard);
                } else {
                    wake_at = wake_at.min(now + Duration::from_millis(5));
                }
                if let Some(ctrl) = self.idle_ctrl
                    && ctrl.has_external_shutdown()
                {
                    wake_at = wake_at.min(now + Duration::from_millis(25));
                }
                self.timer.arm(cx, wake_at);
                Poll::Pending
            }
            Err(e) => {
                self.clear_wait_registrations();
                Poll::Ready(Err(e))
            }
        }
    }
}

struct AsyncWriteAllFuture<'a> {
    transport: &'a mut ServerTransport,
    data: &'a [u8],
    written: usize,
    deadline: Instant,
    io_guard: Option<ReactorIoGuard>,
    timer: TimerRegistration,
}

impl Future for AsyncWriteAllFuture<'_> {
    type Output = io::Result<()>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.io_guard = None;
        while self.written < self.data.len() {
            let remaining = &self.data[self.written..];
            match self.transport.try_write_plaintext_nonblocking(remaining) {
                Ok(0) => {
                    let now = Instant::now();
                    if now >= self.deadline {
                        self.timer.cancel();
                        return Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "http connection write timed out",
                        )));
                    }
                    let mut wake_at = self.deadline;
                    if let Some(Ok(guard)) = self
                        .transport
                        .register_reactor(ReactorInterest::WRITABLE, cx)
                    {
                        self.io_guard = Some(guard);
                    } else {
                        wake_at = wake_at.min(now + Duration::from_millis(5));
                    }
                    self.timer.arm(cx, wake_at);
                    return Poll::Pending;
                }
                Ok(n) => {
                    self.written += n;
                }
                Err(e) => {
                    self.timer.cancel();
                    return Poll::Ready(Err(e));
                }
            }
        }
        match self.transport.try_flush_nonblocking() {
            Ok(true) => {
                self.timer.cancel();
                Poll::Ready(Ok(()))
            }
            Ok(false) => {
                let now = Instant::now();
                if now >= self.deadline {
                    self.timer.cancel();
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "http connection write timed out",
                    )));
                }
                let mut wake_at = self.deadline;
                if let Some(Ok(guard)) = self
                    .transport
                    .register_reactor(ReactorInterest::WRITABLE, cx)
                {
                    self.io_guard = Some(guard);
                } else {
                    wake_at = wake_at.min(now + Duration::from_millis(5));
                }
                self.timer.arm(cx, wake_at);
                Poll::Pending
            }
            Err(e) => {
                self.timer.cancel();
                Poll::Ready(Err(e))
            }
        }
    }
}

pub(crate) struct ParsedRequestHead {
    pub(crate) method: String,
    pub(crate) scheme: String,
    pub(crate) authority: String,
    pub(crate) path_with_query: String,
    pub(crate) headers: HeaderList,
    pub(crate) framing: BodyFraming,
    pub(crate) client_keep_alive: bool,
    pub(crate) is_http_1_0: bool,
    pub(crate) read_deadline: Instant,
    pub(crate) started_at: Instant,
}

pub(crate) enum ReadRequestHeadOutcome {
    ClosedCleanly,
    Head(ParsedRequestHead),
    Malformed(Option<String>, Instant),
    ExpectationFailed(String, Instant),
}

pub(crate) enum PlaintextSniffResult {
    Http1,
    H2c,
    ClosedCleanly,
}

pub(crate) struct AsyncServerConn {
    transport: ServerTransport,
    buf: Vec<u8>,
    pos: usize,
    bytes_consumed: u64,
    bytes_written: u64,
}

impl AsyncServerConn {
    pub(crate) fn new_plain(stream: TcpStream) -> Self {
        Self {
            transport: ServerTransport::Plain(stream),
            buf: Vec::new(),
            pos: 0,
            bytes_consumed: 0,
            bytes_written: 0,
        }
    }

    #[cfg(feature = "tls")]
    pub(crate) fn new_tls(stream: TcpStream, tls_cfg: &SharedTlsServerConfig) -> io::Result<Self> {
        let conn = rustls::ServerConnection::new(Arc::clone(&tls_cfg.inner))
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        Ok(Self {
            transport: ServerTransport::Tls {
                stream,
                conn: Box::new(conn),
                eof: false,
            },
            buf: Vec::new(),
            pos: 0,
            bytes_consumed: 0,
            bytes_written: 0,
        })
    }

    #[cfg(feature = "tls")]
    pub(crate) fn negotiated_alpn(&self) -> Option<&[u8]> {
        match &self.transport {
            ServerTransport::Plain(_) => None,
            ServerTransport::Tls { conn, .. } => conn.alpn_protocol(),
        }
    }

    #[cfg(feature = "tls")]
    pub(crate) fn into_h2_tls_transport(self) -> io::Result<(H2Transport, Vec<u8>)> {
        let initial = self.buf[self.pos..].to_vec();
        match self.transport {
            ServerTransport::Tls { stream, conn, .. } => Ok((
                H2Transport::from_tls_server_connection(stream, *conn)?,
                initial,
            )),
            ServerTransport::Plain(stream) => Ok((H2Transport::plain(stream)?, initial)),
        }
    }

    pub(crate) fn into_h2_plain_transport(self) -> io::Result<(H2Transport, Vec<u8>)> {
        let initial = self.buf[self.pos..].to_vec();
        match self.transport {
            ServerTransport::Plain(stream) => Ok((H2Transport::plain(stream)?, initial)),
            #[cfg(feature = "tls")]
            ServerTransport::Tls { stream, conn, .. } => Ok((
                H2Transport::from_tls_server_connection(stream, *conn)?,
                initial,
            )),
        }
    }

    /// Sniffs initial plaintext TCP bytes to detect prior-knowledge HTTP/2 (`h2c`) without losing
    /// any buffered bytes if the peer speaks HTTP/1.x.
    pub(crate) async fn sniff_h2c_preface(
        &mut self,
        timeout: Duration,
        ctrl: &Rc<ServerControl>,
    ) -> PlaintextSniffResult {
        let deadline = Instant::now() + timeout;
        loop {
            let avail = self.available();
            if !avail.is_empty() {
                if !is_h2c_preface_prefix(avail) {
                    return PlaintextSniffResult::Http1;
                }
                if is_h2c_preface(avail) {
                    return PlaintextSniffResult::H2c;
                }
            }
            match self.fill_more(4096, deadline, Some(ctrl)).await {
                Ok(0) => {
                    return if self.available().is_empty() {
                        PlaintextSniffResult::ClosedCleanly
                    } else {
                        PlaintextSniffResult::Http1
                    };
                }
                Ok(_) => continue,
                Err(_) => return PlaintextSniffResult::ClosedCleanly,
            }
        }
    }

    fn is_tls(&self) -> bool {
        self.transport.is_tls()
    }

    pub(crate) fn bytes_consumed(&self) -> u64 {
        self.bytes_consumed
    }

    pub(crate) fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    pub(crate) fn available(&self) -> &[u8] {
        &self.buf[self.pos..]
    }

    fn consume(&mut self, n: usize) {
        self.pos += n;
        self.bytes_consumed = self.bytes_consumed.saturating_add(n as u64);
        if self.pos >= self.buf.len() {
            self.buf.clear();
            self.pos = 0;
        }
    }

    fn compact_if_needed(&mut self) {
        if self.pos > 0 && (self.pos >= 4096 || self.pos.saturating_mul(2) >= self.buf.len()) {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
    }

    pub(crate) fn register_reactor(
        &self,
        interest: ReactorInterest,
        cx: &Context<'_>,
    ) -> Option<io::Result<ReactorIoGuard>> {
        self.transport.register_reactor(interest, cx)
    }

    fn try_fill_more_nonblocking(&mut self, max_extra: usize) -> io::Result<TransportReadStep> {
        self.compact_if_needed();
        self.transport
            .try_read_plaintext_nonblocking(&mut self.buf, max_extra)
    }

    pub(crate) fn try_write_nonblocking(&mut self, data: &[u8]) -> io::Result<usize> {
        let n = self.transport.try_write_plaintext_nonblocking(data)?;
        self.bytes_written = self.bytes_written.saturating_add(n as u64);
        Ok(n)
    }

    pub(crate) fn try_flush_nonblocking(&mut self) -> io::Result<bool> {
        self.transport.try_flush_nonblocking()
    }

    #[cfg(feature = "tls")]
    pub(crate) async fn handshake_tls(
        &mut self,
        timeout: Duration,
        ctrl: &Rc<ServerControl>,
    ) -> io::Result<()> {
        AsyncTlsHandshakeFuture {
            transport: &mut self.transport,
            deadline: Instant::now() + timeout,
            ctrl,
            idle_waker_id: None,
            io_guard: None,
            timer: TimerRegistration::new(),
        }
        .await
    }

    #[cfg(feature = "tls")]
    async fn shutdown_tls(&mut self, timeout: Duration) {
        AsyncTlsShutdownFuture {
            transport: &mut self.transport,
            notified: false,
            deadline: Instant::now() + timeout.min(Duration::from_millis(250)),
            io_guard: None,
            timer: TimerRegistration::new(),
        }
        .await;
    }

    pub(crate) async fn graceful_close(&mut self, timeout: Duration) {
        #[cfg(feature = "tls")]
        if self.is_tls() {
            self.shutdown_tls(timeout).await;
        }
        #[cfg(not(feature = "tls"))]
        let _ = timeout;
        // RFC 9112 §9.6 graceful tear-down: half-close the write side so the peer receives a
        // clean TCP FIN after our final response bytes, then drain any already-buffered unread
        // kernel RX bytes non-blockingly so dropping the socket does not emit a TCP RST that
        // could discard an in-flight error response (e.g., 413 Payload Too Large) at the peer.
        let tcp = self.transport.tcp_stream();
        let _ = tcp.shutdown(std::net::Shutdown::Write);
        let mut discard = [0u8; 4096];
        let mut drained = 0usize;
        const MAX_CLOSE_DRAIN_BYTES: usize = 64 * 1024;
        while drained < MAX_CLOSE_DRAIN_BYTES {
            match (&*tcp).read(&mut discard) {
                Ok(0) => break,
                Ok(n) => drained += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    }

    async fn fill_more(
        &mut self,
        max_extra: usize,
        deadline: Instant,
        idle_ctrl: Option<&Rc<ServerControl>>,
    ) -> io::Result<usize> {
        self.compact_if_needed();
        AsyncReadMoreFuture {
            transport: &mut self.transport,
            buf: &mut self.buf,
            max_extra,
            deadline,
            idle_ctrl,
            idle_waker_id: None,
            io_guard: None,
            timer: TimerRegistration::new(),
        }
        .await
    }

    pub(crate) async fn write_all(&mut self, data: &[u8], timeout: Duration) -> io::Result<()> {
        let mut fut = AsyncWriteAllFuture {
            transport: &mut self.transport,
            data,
            written: 0,
            deadline: Instant::now() + timeout,
            io_guard: None,
            timer: TimerRegistration::new(),
        };
        let res = (&mut fut).await;
        let written = fut.written as u64;
        self.bytes_written = self.bytes_written.saturating_add(written);
        res
    }

    async fn read_head(
        &mut self,
        max_bytes: usize,
        deadline: Instant,
    ) -> std::result::Result<Vec<u8>, HttpErrorCode> {
        loop {
            if let Some(idx) = find_double_crlf(self.available()) {
                if idx > max_bytes {
                    return Err(HttpErrorCode::HttpResponseHeaderSectionSize(Some(
                        max_bytes as u32,
                    )));
                }
                let end = idx + 4;
                let head = self.available()[..end].to_vec();
                self.consume(end);
                return Ok(head);
            }
            if self.available().len() > max_bytes {
                return Err(HttpErrorCode::HttpResponseHeaderSectionSize(Some(
                    max_bytes as u32,
                )));
            }
            let remaining = max_bytes.saturating_sub(self.available().len()) + 4;
            let n = self
                .fill_more(remaining, deadline, None)
                .await
                .map_err(io_err_to_http_error)?;
            if n == 0 {
                return Err(HttpErrorCode::HttpResponseIncomplete);
            }
            if self.available().len() > max_bytes + 4 {
                return Err(HttpErrorCode::HttpResponseHeaderSectionSize(Some(
                    max_bytes as u32,
                )));
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn read_next_request_head(
        &mut self,
        is_keep_alive_wait: bool,
        idle_timeout: Duration,
        read_timeout: Duration,
        write_timeout: Duration,
        max_headers: usize,
        max_header_bytes: usize,
        max_body_bytes: usize,
        ctrl: &Rc<ServerControl>,
    ) -> ReadRequestHeadOutcome {
        let (started_at, request_deadline) = if self.available().is_empty() {
            if is_keep_alive_wait {
                match self
                    .fill_more(
                        max_header_bytes + 4,
                        Instant::now() + idle_timeout,
                        Some(ctrl),
                    )
                    .await
                {
                    Ok(0) | Err(_) => return ReadRequestHeadOutcome::ClosedCleanly,
                    Ok(_) => {
                        let now = Instant::now();
                        (now, now + read_timeout)
                    }
                }
            } else {
                let dl = Instant::now() + read_timeout;
                match self.fill_more(max_header_bytes + 4, dl, Some(ctrl)).await {
                    Ok(0) | Err(_) => return ReadRequestHeadOutcome::ClosedCleanly,
                    Ok(_) => (Instant::now(), dl),
                }
            }
        } else {
            let now = Instant::now();
            (now, now + read_timeout)
        };

        let Ok(head) = self.read_head(max_header_bytes, request_deadline).await else {
            return ReadRequestHeadOutcome::Malformed(None, started_at);
        };
        let head_body = &head[..head.len() - 4];
        let Ok(lines) = split_crlf_lines(head_body) else {
            return ReadRequestHeadOutcome::Malformed(None, started_at);
        };
        let Some((&req_line, header_lines)) = lines.split_first() else {
            return ReadRequestHeadOutcome::Malformed(None, started_at);
        };
        let Ok(req_str) = std::str::from_utf8(req_line) else {
            return ReadRequestHeadOutcome::Malformed(None, started_at);
        };
        let mut parts = req_str.split(' ');
        let Some(method) = parts.next() else {
            return ReadRequestHeadOutcome::Malformed(None, started_at);
        };
        let Some(target) = parts.next() else {
            return ReadRequestHeadOutcome::Malformed(None, started_at);
        };
        let Some(version) = parts.next() else {
            return ReadRequestHeadOutcome::Malformed(None, started_at);
        };
        if parts.next().is_some()
            || !is_valid_http_header_name(method)
            || !is_valid_request_target(target)
            || (version != "HTTP/1.1" && version != "HTTP/1.0")
        {
            return ReadRequestHeadOutcome::Malformed(None, started_at);
        }
        let parsed_method = Some(method.to_owned());
        let is_http_1_0 = version == "HTTP/1.0";

        let Ok((headers, framing)) =
            parse_headers_and_framing(header_lines, max_headers, max_header_bytes)
        else {
            return ReadRequestHeadOutcome::Malformed(parsed_method, started_at);
        };

        let default_port = if self.is_tls() { 443u16 } else { 80u16 };
        // RFC 9112 §3.2: HTTP/1.1 requires exactly one valid Host header.
        let mut host_iter = headers.iter().filter(|(k, _)| k == "host");
        let first_host = host_iter.next();
        if host_iter.next().is_some() {
            return ReadRequestHeadOutcome::Malformed(parsed_method, started_at);
        }
        let authority = match first_host {
            Some((_, raw_val)) => {
                let Ok(host_str) = std::str::from_utf8(raw_val) else {
                    return ReadRequestHeadOutcome::Malformed(parsed_method, started_at);
                };
                if parse_authority(host_str, default_port).is_err() {
                    return ReadRequestHeadOutcome::Malformed(parsed_method, started_at);
                }
                host_str.to_owned()
            }
            None if version == "HTTP/1.1" => {
                return ReadRequestHeadOutcome::Malformed(parsed_method, started_at);
            }
            None => "localhost".to_owned(),
        };

        // Validate Content-Length limit BEFORE answering `Expect: 100-continue`.
        if let BodyFraming::ContentLength(len) = framing
            && len > max_body_bytes
        {
            return ReadRequestHeadOutcome::Malformed(parsed_method, started_at);
        }

        // RFC 9110 §10.1.1: Handle `Expect: 100-continue` on HTTP/1.1 requests after header and
        // size-limit validation and before reading the request body.
        let mut expects_100_continue = false;
        let mut has_unsupported_expect = false;
        for (k, v) in &headers {
            if k == "expect" {
                let Ok(s) = std::str::from_utf8(v) else {
                    return ReadRequestHeadOutcome::Malformed(parsed_method, started_at);
                };
                for token in s.split(',') {
                    let tok = token.trim();
                    if tok.is_empty() {
                        continue;
                    }
                    if tok.eq_ignore_ascii_case("100-continue") {
                        expects_100_continue = true;
                    } else {
                        has_unsupported_expect = true;
                    }
                }
            }
        }
        if has_unsupported_expect {
            return ReadRequestHeadOutcome::ExpectationFailed(method.to_owned(), started_at);
        }
        if version == "HTTP/1.1" && expects_100_continue {
            let body_expected = matches!(framing, BodyFraming::Chunked)
                || matches!(framing, BodyFraming::ContentLength(len) if len > 0);
            if body_expected
                && self
                    .write_all(b"HTTP/1.1 100 Continue\r\n\r\n", write_timeout)
                    .await
                    .is_err()
            {
                return ReadRequestHeadOutcome::ClosedCleanly;
            }
        }

        let (has_close, has_keep_alive) = connection_header_tokens(&headers);
        let client_keep_alive = is_keep_alive_version(version, has_close, has_keep_alive);

        ReadRequestHeadOutcome::Head(ParsedRequestHead {
            method: method.to_owned(),
            scheme: if self.is_tls() {
                "https".into()
            } else {
                "http".into()
            },
            authority,
            path_with_query: target.to_owned(),
            headers,
            framing,
            client_keep_alive,
            is_http_1_0,
            read_deadline: request_deadline,
            started_at,
        })
    }
}

// -----------------------------------------------------------------------------
// Incremental Bidirectional Request/Response Pump (`DriveExchangeFuture`)
// -----------------------------------------------------------------------------

pub(crate) enum ChunkedDecodePhase {
    SizeLine,
    Data { remaining: usize },
    DataCrlf,
    TrailerLine,
}

pub(crate) enum IncomingBodyDecoder {
    Done,
    FixedLength {
        remaining: usize,
    },
    Chunked {
        phase: ChunkedDecodePhase,
        total_body_bytes: usize,
        max_body_bytes: usize,
        max_headers: usize,
        max_header_bytes: usize,
        trailers: HeaderList,
        trailer_bytes: usize,
    },
}

pub(crate) enum IncomingPumpStep {
    Progress,
    Backpressured,
    WouldBlock { want_read: bool, want_write: bool },
    Failed(HttpErrorCode),
}

impl IncomingBodyDecoder {
    pub(crate) fn from_framing(
        framing: BodyFraming,
        max_body_bytes: usize,
        max_headers: usize,
        max_header_bytes: usize,
    ) -> Self {
        match framing {
            BodyFraming::None | BodyFraming::ContentLength(0) => Self::Done,
            BodyFraming::ContentLength(len) => Self::FixedLength { remaining: len },
            BodyFraming::Chunked => Self::Chunked {
                phase: ChunkedDecodePhase::SizeLine,
                total_body_bytes: 0,
                max_body_bytes,
                max_headers,
                max_header_bytes,
                trailers: Vec::new(),
                trailer_bytes: 0,
            },
        }
    }

    pub(crate) fn is_done(&self) -> bool {
        matches!(self, Self::Done)
    }

    /// Advances incoming body decoding non-blockingly. When `sink` is `Some`, decoded bytes are
    /// pushed into the guest's bounded channel (applying backpressure at `STREAM_BODY_HIGH_WATER`);
    /// when `sink` is `None`, decoded bytes are discarded (used for Keep-Alive draining).
    pub(crate) fn step(
        &mut self,
        conn: &mut AsyncServerConn,
        sink: Option<&StreamingIncomingBodyState>,
        drain_budget: Option<&mut usize>,
    ) -> IncomingPumpStep {
        let mut made_progress = false;
        let mut budget = drain_budget;
        loop {
            match self {
                Self::Done => {
                    return if made_progress {
                        IncomingPumpStep::Progress
                    } else {
                        IncomingPumpStep::Backpressured
                    };
                }
                Self::FixedLength { remaining } => {
                    if *remaining == 0 {
                        if let Some(s) = sink {
                            s.finish_eof(None);
                        }
                        *self = Self::Done;
                        return IncomingPumpStep::Progress;
                    }
                    let space = if let Some(s) = sink {
                        s.available_space()
                    } else if let Some(b) = budget.as_deref() {
                        *b
                    } else {
                        STREAM_BODY_HIGH_WATER
                    };
                    if space == 0 {
                        return if made_progress {
                            IncomingPumpStep::Progress
                        } else if sink.is_none() {
                            IncomingPumpStep::Failed(HttpErrorCode::HttpRequestBodySize(None))
                        } else {
                            IncomingPumpStep::Backpressured
                        };
                    }
                    if !conn.available().is_empty() {
                        let take = conn.available().len().min(*remaining).min(space);
                        if let Some(s) = sink {
                            s.push_bytes(&conn.available()[..take]);
                        }
                        if let Some(b) = budget.as_deref_mut() {
                            *b = b.saturating_sub(take);
                        }
                        conn.consume(take);
                        *remaining -= take;
                        made_progress = true;
                        continue;
                    }
                    let want = (*remaining).min(space).max(1);
                    match conn.try_fill_more_nonblocking(want) {
                        Ok(TransportReadStep::Bytes(_)) => {
                            made_progress = true;
                            continue;
                        }
                        Ok(TransportReadStep::Eof) => {
                            return IncomingPumpStep::Failed(HttpErrorCode::HttpResponseIncomplete);
                        }
                        Ok(TransportReadStep::WouldBlock {
                            want_read,
                            want_write,
                        }) => {
                            return if made_progress {
                                IncomingPumpStep::Progress
                            } else {
                                IncomingPumpStep::WouldBlock {
                                    want_read,
                                    want_write,
                                }
                            };
                        }
                        Err(e) => return IncomingPumpStep::Failed(io_err_to_http_error(e)),
                    }
                }
                Self::Chunked {
                    phase,
                    total_body_bytes,
                    max_body_bytes,
                    max_headers,
                    max_header_bytes,
                    trailers,
                    trailer_bytes,
                } => match phase {
                    ChunkedDecodePhase::SizeLine => {
                        if let Some(idx) = find_crlf(conn.available()) {
                            if idx > 1024 {
                                return IncomingPumpStep::Failed(HttpErrorCode::HttpProtocolError);
                            }
                            let Ok(size_str) = std::str::from_utf8(&conn.available()[..idx]) else {
                                return IncomingPumpStep::Failed(HttpErrorCode::HttpProtocolError);
                            };
                            let hex_part = size_str
                                .split_once(';')
                                .map(|(h, _)| h)
                                .unwrap_or(size_str)
                                .trim();
                            if hex_part.is_empty()
                                || !hex_part.bytes().all(|b| b.is_ascii_hexdigit())
                            {
                                return IncomingPumpStep::Failed(HttpErrorCode::HttpProtocolError);
                            }
                            let Ok(chunk_size) = usize::from_str_radix(hex_part, 16) else {
                                return IncomingPumpStep::Failed(HttpErrorCode::HttpProtocolError);
                            };
                            conn.consume(idx + 2);
                            made_progress = true;
                            if chunk_size == 0 {
                                *phase = ChunkedDecodePhase::TrailerLine;
                            } else {
                                let Some(next_total) = total_body_bytes.checked_add(chunk_size)
                                else {
                                    return IncomingPumpStep::Failed(
                                        HttpErrorCode::HttpRequestBodySize(Some(
                                            *max_body_bytes as u64,
                                        )),
                                    );
                                };
                                if next_total > *max_body_bytes {
                                    return IncomingPumpStep::Failed(
                                        HttpErrorCode::HttpRequestBodySize(Some(
                                            *max_body_bytes as u64,
                                        )),
                                    );
                                }
                                *total_body_bytes = next_total;
                                *phase = ChunkedDecodePhase::Data {
                                    remaining: chunk_size,
                                };
                            }
                            continue;
                        }
                        if conn.available().len() > 1026 {
                            return IncomingPumpStep::Failed(HttpErrorCode::HttpProtocolError);
                        }
                        match conn.try_fill_more_nonblocking(1026) {
                            Ok(TransportReadStep::Bytes(_)) => {
                                made_progress = true;
                                continue;
                            }
                            Ok(TransportReadStep::Eof) => {
                                return IncomingPumpStep::Failed(
                                    HttpErrorCode::HttpResponseIncomplete,
                                );
                            }
                            Ok(TransportReadStep::WouldBlock {
                                want_read,
                                want_write,
                            }) => {
                                return if made_progress {
                                    IncomingPumpStep::Progress
                                } else {
                                    IncomingPumpStep::WouldBlock {
                                        want_read,
                                        want_write,
                                    }
                                };
                            }
                            Err(e) => return IncomingPumpStep::Failed(io_err_to_http_error(e)),
                        }
                    }
                    ChunkedDecodePhase::Data { remaining } => {
                        if *remaining == 0 {
                            *phase = ChunkedDecodePhase::DataCrlf;
                            made_progress = true;
                            continue;
                        }
                        let space = if let Some(s) = sink {
                            s.available_space()
                        } else if let Some(b) = budget.as_deref() {
                            *b
                        } else {
                            STREAM_BODY_HIGH_WATER
                        };
                        if space == 0 {
                            return if made_progress {
                                IncomingPumpStep::Progress
                            } else if sink.is_none() {
                                IncomingPumpStep::Failed(HttpErrorCode::HttpRequestBodySize(None))
                            } else {
                                IncomingPumpStep::Backpressured
                            };
                        }
                        if !conn.available().is_empty() {
                            let take = conn.available().len().min(*remaining).min(space);
                            if let Some(s) = sink {
                                s.push_bytes(&conn.available()[..take]);
                            }
                            if let Some(b) = budget.as_deref_mut() {
                                *b = b.saturating_sub(take);
                            }
                            conn.consume(take);
                            *remaining -= take;
                            made_progress = true;
                            continue;
                        }
                        let want = (*remaining).min(space).max(1);
                        match conn.try_fill_more_nonblocking(want) {
                            Ok(TransportReadStep::Bytes(_)) => {
                                made_progress = true;
                                continue;
                            }
                            Ok(TransportReadStep::Eof) => {
                                return IncomingPumpStep::Failed(
                                    HttpErrorCode::HttpResponseIncomplete,
                                );
                            }
                            Ok(TransportReadStep::WouldBlock {
                                want_read,
                                want_write,
                            }) => {
                                return if made_progress {
                                    IncomingPumpStep::Progress
                                } else {
                                    IncomingPumpStep::WouldBlock {
                                        want_read,
                                        want_write,
                                    }
                                };
                            }
                            Err(e) => return IncomingPumpStep::Failed(io_err_to_http_error(e)),
                        }
                    }
                    ChunkedDecodePhase::DataCrlf => {
                        if conn.available().len() >= 2 {
                            if &conn.available()[..2] != b"\r\n" {
                                return IncomingPumpStep::Failed(HttpErrorCode::HttpProtocolError);
                            }
                            conn.consume(2);
                            *phase = ChunkedDecodePhase::SizeLine;
                            made_progress = true;
                            continue;
                        }
                        match conn.try_fill_more_nonblocking(2) {
                            Ok(TransportReadStep::Bytes(_)) => {
                                made_progress = true;
                                continue;
                            }
                            Ok(TransportReadStep::Eof) => {
                                return IncomingPumpStep::Failed(
                                    HttpErrorCode::HttpResponseIncomplete,
                                );
                            }
                            Ok(TransportReadStep::WouldBlock {
                                want_read,
                                want_write,
                            }) => {
                                return if made_progress {
                                    IncomingPumpStep::Progress
                                } else {
                                    IncomingPumpStep::WouldBlock {
                                        want_read,
                                        want_write,
                                    }
                                };
                            }
                            Err(e) => return IncomingPumpStep::Failed(io_err_to_http_error(e)),
                        }
                    }
                    ChunkedDecodePhase::TrailerLine => {
                        if let Some(idx) = find_crlf(conn.available()) {
                            if idx > *max_header_bytes {
                                return IncomingPumpStep::Failed(HttpErrorCode::HttpProtocolError);
                            }
                            if idx == 0 {
                                conn.consume(2);
                                let tr = std::mem::take(trailers);
                                let tr_opt = if tr.is_empty() { None } else { Some(tr) };
                                if let Some(s) = sink {
                                    s.finish_eof(tr_opt);
                                }
                                *self = Self::Done;
                                return IncomingPumpStep::Progress;
                            }
                            let line = conn.available()[..idx].to_vec();
                            conn.consume(idx + 2);
                            *trailer_bytes = trailer_bytes.saturating_add(line.len());
                            if trailers.len() >= *max_headers || *trailer_bytes > *max_header_bytes
                            {
                                return IncomingPumpStep::Failed(
                                    HttpErrorCode::HttpResponseTrailerSectionSize(Some(
                                        *max_header_bytes as u32,
                                    )),
                                );
                            }
                            match parse_header_line(&line) {
                                Ok((k, v)) => {
                                    trailers.push((k, v));
                                    made_progress = true;
                                    continue;
                                }
                                Err(e) => return IncomingPumpStep::Failed(e),
                            }
                        }
                        if conn.available().len() > max_header_bytes.saturating_add(2) {
                            return IncomingPumpStep::Failed(HttpErrorCode::HttpProtocolError);
                        }
                        match conn.try_fill_more_nonblocking(max_header_bytes.saturating_add(2)) {
                            Ok(TransportReadStep::Bytes(_)) => {
                                made_progress = true;
                                continue;
                            }
                            Ok(TransportReadStep::Eof) => {
                                return IncomingPumpStep::Failed(
                                    HttpErrorCode::HttpResponseIncomplete,
                                );
                            }
                            Ok(TransportReadStep::WouldBlock {
                                want_read,
                                want_write,
                            }) => {
                                return if made_progress {
                                    IncomingPumpStep::Progress
                                } else {
                                    IncomingPumpStep::WouldBlock {
                                        want_read,
                                        want_write,
                                    }
                                };
                            }
                            Err(e) => return IncomingPumpStep::Failed(io_err_to_http_error(e)),
                        }
                    }
                },
            }
        }
    }

    /// Best-effort non-blocking drain of already-arrived small unread request body bytes (used
    /// when a handler completes a buffered response without consuming the incoming body).
    pub(crate) fn drain_available_nonblocking(
        &mut self,
        conn: &mut AsyncServerConn,
        mut max_bytes: usize,
    ) -> bool {
        while !self.is_done() {
            match self.step(conn, None, Some(&mut max_bytes)) {
                IncomingPumpStep::Progress => continue,
                IncomingPumpStep::Backpressured
                | IncomingPumpStep::WouldBlock { .. }
                | IncomingPumpStep::Failed(_) => break,
            }
        }
        self.is_done()
    }
}

pub(crate) struct AsyncDrainIncomingBodyFuture<'a> {
    pub(crate) conn: &'a mut AsyncServerConn,
    pub(crate) decoder: &'a mut IncomingBodyDecoder,
    pub(crate) remaining_budget: usize,
    pub(crate) deadline: Instant,
    pub(crate) io_guard: Option<ReactorIoGuard>,
    pub(crate) timer: TimerRegistration,
}

impl Future for AsyncDrainIncomingBodyFuture<'_> {
    type Output = bool;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<bool> {
        let this = self.get_mut();
        this.io_guard = None;
        loop {
            if this.decoder.is_done() {
                this.timer.cancel();
                return Poll::Ready(true);
            }
            match this
                .decoder
                .step(this.conn, None, Some(&mut this.remaining_budget))
            {
                IncomingPumpStep::Progress => continue,
                IncomingPumpStep::Backpressured | IncomingPumpStep::Failed(_) => {
                    this.timer.cancel();
                    return Poll::Ready(false);
                }
                IncomingPumpStep::WouldBlock {
                    want_read,
                    want_write,
                } => {
                    let now = Instant::now();
                    if now >= this.deadline {
                        this.timer.cancel();
                        return Poll::Ready(false);
                    }
                    let interest = match (want_read, want_write) {
                        (true, true) => ReactorInterest::READABLE | ReactorInterest::WRITABLE,
                        (false, true) => ReactorInterest::WRITABLE,
                        _ => ReactorInterest::READABLE,
                    };
                    let mut wake_at = this.deadline;
                    if let Some(Ok(guard)) = this.conn.register_reactor(interest, cx) {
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
}

pub(crate) enum StreamingResponseMode {
    Chunked,
    FixedLength { expected_len: usize },
    RawCloseDelimited,
    NoBody,
}

pub(crate) fn serialize_streaming_response_head(
    request_method: &str,
    status: u16,
    headers: &[(String, Vec<u8>)],
    keep_alive: bool,
    is_http_1_0: bool,
) -> std::result::Result<(Vec<u8>, StreamingResponseMode, bool), HttpErrorCode> {
    if !(200..=599).contains(&status) {
        return Err(HttpErrorCode::HttpProtocolError);
    }
    let is_head = request_method == "HEAD";
    let is_204 = status == 204;
    let is_304 = status == 304;

    let reason = status_reason(status);
    let mut out = Vec::with_capacity(256);
    let _ = write!(&mut out, "HTTP/1.1 {status} {reason}\r\n");

    let mut explicit_cl_bytes: Option<&[u8]> = None;
    let mut explicit_cl_len: Option<usize> = None;
    let mut has_trailer_header = false;
    for (k, v) in headers {
        if !is_valid_http_header_name(k) || !is_valid_http_header_value(v) {
            return Err(HttpErrorCode::HttpProtocolError);
        }
        if k.eq_ignore_ascii_case("trailer") {
            has_trailer_header = true;
        }
        if k.eq_ignore_ascii_case("content-length") {
            if let Ok(s) = std::str::from_utf8(v)
                && !s.is_empty()
                && s.bytes().all(|b| b.is_ascii_digit())
                && let Ok(parsed) = s.parse::<usize>()
            {
                if let Some(prev) = explicit_cl_len
                    && prev != parsed
                {
                    return Err(HttpErrorCode::HttpProtocolError);
                }
                explicit_cl_len = Some(parsed);
                explicit_cl_bytes = Some(v.as_slice());
            }
            continue;
        }
        if k.eq_ignore_ascii_case("transfer-encoding") || k.eq_ignore_ascii_case("connection") {
            continue;
        }
        out.extend_from_slice(k.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(v);
        out.extend_from_slice(b"\r\n");
    }

    let (mode, effective_keep_alive) = if is_204 {
        (StreamingResponseMode::NoBody, keep_alive && !is_http_1_0)
    } else if is_304 || is_head {
        if let Some(cl) = explicit_cl_bytes {
            out.extend_from_slice(b"content-length: ");
            out.extend_from_slice(cl);
            out.extend_from_slice(b"\r\n");
        }
        (StreamingResponseMode::NoBody, keep_alive && !is_http_1_0)
    } else if has_trailer_header && !is_http_1_0 {
        out.extend_from_slice(b"transfer-encoding: chunked\r\n");
        (StreamingResponseMode::Chunked, keep_alive)
    } else if let Some(expected_len) = explicit_cl_len {
        let _ = write!(&mut out, "content-length: {expected_len}\r\n");
        (
            StreamingResponseMode::FixedLength { expected_len },
            keep_alive && !is_http_1_0,
        )
    } else if is_http_1_0 {
        // RFC 9112 §6.1: Never emit Transfer-Encoding: chunked to an HTTP/1.0 client; stream raw
        // body bytes delimited by connection close.
        (StreamingResponseMode::RawCloseDelimited, false)
    } else {
        out.extend_from_slice(b"transfer-encoding: chunked\r\n");
        (StreamingResponseMode::Chunked, keep_alive)
    };

    if effective_keep_alive {
        out.extend_from_slice(b"connection: keep-alive\r\n\r\n");
    } else {
        out.extend_from_slice(b"connection: close\r\n\r\n");
    }
    Ok((out, mode, effective_keep_alive))
}

pub(crate) fn serialize_error_response(request_method: &str, status: u16, msg: &str) -> Vec<u8> {
    let resp = HttpResponse {
        status,
        headers: vec![("content-type".into(), b"text/plain".to_vec())],
        body: msg.as_bytes().to_vec(),
    };
    serialize_http1_response_with_options(request_method, &resp, None, false, false).unwrap_or_else(
        |_| {
            if request_method == "HEAD" {
                b"HTTP/1.1 500 Internal Server Error\r\ncontent-length: 21\r\nconnection: close\r\n\r\n".to_vec()
            } else {
                b"HTTP/1.1 500 Internal Server Error\r\ncontent-length: 21\r\nconnection: close\r\n\r\nInternal Server Error".to_vec()
            }
        },
    )
}

enum OutgoingPumpState {
    WaitingForResponse,
    /// Used for `HEAD` responses without an explicit `Content-Length` so we can count streamed
    /// bytes without transmitting any body bytes and emit exact `content-length: N`.
    CountingHead {
        status: u16,
        headers: HeaderList,
        stream_out: Arc<StreamingOutputState>,
        counted_bytes: usize,
    },
    Streaming {
        mode: StreamingResponseMode,
        stream_out: Arc<StreamingOutputState>,
        wire_buf: VecDeque<u8>,
        body_bytes_queued: usize,
        final_frame_queued: bool,
        write_deadline: Instant,
    },
    BufferedWrite {
        wire: Vec<u8>,
        written: usize,
        write_deadline: Instant,
    },
    Finished {
        write_failed: bool,
    },
}

enum OutgoingPumpStep {
    Progress,
    WaitingForGuest,
    WouldBlock { deadline: Instant },
    Done,
}

struct ExchangeOutcome {
    keep_alive: bool,
    write_failed: bool,
    status: u16,
    error: Option<String>,
    remaining_decoder: IncomingBodyDecoder,
}

pub(crate) fn min_instant(a: Option<Instant>, b: Option<Instant>) -> Option<Instant> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

struct DriveExchangeFuture<'a> {
    conn: &'a mut AsyncServerConn,
    guest_fut: Option<Pin<Box<dyn Future<Output = Result<()>> + 'a>>>,
    guest_result: Option<Result<()>>,
    incoming_decoder: IncomingBodyDecoder,
    incoming_state: Option<Arc<StreamingIncomingBodyState>>,
    incoming_read_deadline: Instant,
    incoming_backpressured_since: Option<Instant>,
    incoming_error: Option<HttpErrorCode>,
    response_slot: HttpResponseSlotCell,
    outparam_notify: Arc<OutparamNotify>,
    out_state: OutgoingPumpState,
    keep_alive: bool,
    req_method: String,
    is_http_1_0: bool,
    write_timeout: Duration,
    response_status: u16,
    response_error: Option<String>,
    io_guard: Option<ReactorIoGuard>,
    timer: TimerRegistration,
}

impl DriveExchangeFuture<'_> {
    fn has_explicit_valid_content_length(headers: &[(String, Vec<u8>)]) -> bool {
        headers.iter().any(|(k, v)| {
            k.eq_ignore_ascii_case("content-length")
                && !v.is_empty()
                && v.iter().all(u8::is_ascii_digit)
        })
    }

    fn incoming_error_response(&self) -> Option<(u16, &'static str)> {
        match self.incoming_error.as_ref()? {
            HttpErrorCode::HttpRequestBodySize(_) => Some((413, "Payload Too Large")),
            HttpErrorCode::HttpProtocolError
            | HttpErrorCode::HttpResponseIncomplete
            | HttpErrorCode::HttpResponseTrailerSectionSize(_) => Some((400, "Bad Request")),
            _ => None,
        }
    }

    fn try_begin_outgoing_response(&mut self, guest_done: bool) -> bool {
        let captured = self
            .response_slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if captured.is_none() && !guest_done {
            return false;
        }

        // If the incoming request body decoder already recorded a framing (400) or size (413)
        // error before response headers were committed, give that error precedence over any
        // uncommitted guest response and close the connection.
        if let Some((status, msg)) = self.incoming_error_response() {
            if let Some(Ok(resp)) = captured {
                resp.stream_out.fail_closed(msg);
            }
            self.keep_alive = false;
            self.response_status = status;
            self.response_error = Some(msg.to_owned());
            self.out_state = OutgoingPumpState::BufferedWrite {
                wire: serialize_error_response(&self.req_method, status, msg),
                written: 0,
                write_deadline: Instant::now() + self.write_timeout,
            };
            return true;
        }

        let Some(captured) = captured else {
            // Guest exited without setting `response-outparam`.
            self.keep_alive = false;
            let msg = match &self.guest_result {
                Some(Err(e)) => format!("component error: {e}"),
                _ => "component error: component incoming-handler::handle returned without setting response-outparam".to_owned(),
            };
            self.response_status = 500;
            self.response_error = Some(msg.clone());
            self.out_state = OutgoingPumpState::BufferedWrite {
                wire: serialize_error_response(&self.req_method, 500, &msg),
                written: 0,
                write_deadline: Instant::now() + self.write_timeout,
            };
            return true;
        };

        let resp = match captured {
            Ok(r) => r,
            Err(err_msg) => {
                self.keep_alive = false;
                let msg = format!("component error: {err_msg}");
                self.response_status = 500;
                self.response_error = Some(msg.clone());
                self.out_state = OutgoingPumpState::BufferedWrite {
                    wire: serialize_error_response(&self.req_method, 500, &msg),
                    written: 0,
                    write_deadline: Instant::now() + self.write_timeout,
                };
                return true;
            }
        };

        // Reject lone 1xx informational or invalid status codes immediately.
        if !(200..=599).contains(&resp.status) {
            resp.stream_out.fail_closed("invalid HTTP response status");
            self.keep_alive = false;
            let msg = format!(
                "invalid informational/final HTTP response status: {}",
                resp.status
            );
            self.response_status = 500;
            self.response_error = Some(msg.clone());
            self.out_state = OutgoingPumpState::BufferedWrite {
                wire: serialize_error_response(&self.req_method, 500, &msg),
                written: 0,
                write_deadline: Instant::now() + self.write_timeout,
            };
            return true;
        }

        // If the guest dropped an unfinished `outgoing-body` or exited without finishing it before
        // headers were committed, never serialize the partial response as complete: send 500.
        if resp.stream_out.is_aborted() || (guest_done && !resp.stream_out.is_finished()) {
            resp.stream_out.mark_aborted_if_unfinished();
            self.keep_alive = false;
            let msg = match &self.guest_result {
                Some(Err(e)) => format!("component error: {e}"),
                _ => "component error: outgoing-body dropped or handler returned without calling outgoing-body.finish".to_owned(),
            };
            self.response_status = 500;
            self.response_error = Some(msg.clone());
            self.out_state = OutgoingPumpState::BufferedWrite {
                wire: serialize_error_response(&self.req_method, 500, &msg),
                written: 0,
                write_deadline: Instant::now() + self.write_timeout,
            };
            return true;
        }

        let (resp_has_close, _) = connection_header_tokens(&resp.headers);
        if resp_has_close {
            self.keep_alive = false;
        }

        // Fast buffered path: guest already finished the response body.
        if resp.stream_out.is_finished() {
            let incoming_abandoned = guest_done
                || self
                    .incoming_state
                    .as_ref()
                    .is_none_or(|s| Arc::strong_count(s) == 1);
            if incoming_abandoned && !self.incoming_decoder.is_done() {
                // Only discard unread request bytes once the guest has exited or dropped all
                // handles to the incoming body/stream/trailers.
                self.incoming_state = None;
                if !self
                    .incoming_decoder
                    .drain_available_nonblocking(self.conn, MAX_UNCONSUMED_DRAIN_BYTES)
                {
                    self.keep_alive = false;
                }
            }
            let (mut body, mut trailers) = resp.stream_out.take_all_buffered();
            if body.is_empty() && trailers.is_none() {
                let g = resp.body_buf.lock().unwrap_or_else(|e| e.into_inner());
                if !g.data.is_empty() || g.trailers.is_some() {
                    body = g.data.clone();
                    trailers = g.trailers.clone();
                }
            }
            let http_resp = HttpResponse {
                status: resp.status,
                headers: resp.headers,
                body,
            };
            match serialize_http1_response_with_options(
                &self.req_method,
                &http_resp,
                trailers.as_deref(),
                self.keep_alive,
                self.is_http_1_0,
            ) {
                Ok(wire) => {
                    self.response_status = http_resp.status;
                    self.out_state = OutgoingPumpState::BufferedWrite {
                        wire,
                        written: 0,
                        write_deadline: Instant::now() + self.write_timeout,
                    };
                }
                Err(_) => {
                    self.keep_alive = false;
                    self.response_status = 500;
                    self.response_error = Some("invalid HTTP response headers".to_owned());
                    self.out_state = OutgoingPumpState::BufferedWrite {
                        wire: serialize_error_response(
                            &self.req_method,
                            500,
                            "invalid HTTP response headers",
                        ),
                        written: 0,
                        write_deadline: Instant::now() + self.write_timeout,
                    };
                }
            }
            return true;
        }

        // Streaming HEAD without explicit Content-Length: count guest writes until finish, then
        // emit exact `content-length: N` with zero body bytes.
        if self.req_method == "HEAD"
            && resp.status != 204
            && resp.status != 304
            && !Self::has_explicit_valid_content_length(&resp.headers)
        {
            self.response_status = resp.status;
            self.out_state = OutgoingPumpState::CountingHead {
                status: resp.status,
                headers: resp.headers,
                stream_out: resp.stream_out,
                counted_bytes: 0,
            };
            return true;
        }

        // True incremental streaming path: flush HTTP status + headers immediately!
        match serialize_streaming_response_head(
            &self.req_method,
            resp.status,
            &resp.headers,
            self.keep_alive,
            self.is_http_1_0,
        ) {
            Ok((head_wire, mode, effective_keep_alive)) => {
                if matches!(mode, StreamingResponseMode::FixedLength { .. }) {
                    resp.stream_out.set_committed_fixed_length();
                }
                self.keep_alive = effective_keep_alive;
                self.response_status = resp.status;
                let wire_buf: VecDeque<u8> = head_wire.into();
                self.out_state = OutgoingPumpState::Streaming {
                    mode,
                    stream_out: resp.stream_out,
                    wire_buf,
                    body_bytes_queued: 0,
                    final_frame_queued: false,
                    write_deadline: Instant::now() + self.write_timeout,
                };
            }
            Err(_) => {
                resp.stream_out
                    .fail_closed("invalid HTTP streaming response headers");
                self.keep_alive = false;
                self.response_status = 500;
                self.response_error = Some("invalid HTTP response headers".to_owned());
                self.out_state = OutgoingPumpState::BufferedWrite {
                    wire: serialize_error_response(
                        &self.req_method,
                        500,
                        "invalid HTTP response headers",
                    ),
                    written: 0,
                    write_deadline: Instant::now() + self.write_timeout,
                };
            }
        }
        true
    }

    fn step_outgoing_response(&mut self, guest_done: bool) -> OutgoingPumpStep {
        let incoming_err = self.incoming_error_response();
        match &mut self.out_state {
            OutgoingPumpState::WaitingForResponse => OutgoingPumpStep::WaitingForGuest,
            OutgoingPumpState::CountingHead {
                status,
                headers,
                stream_out,
                counted_bytes,
            } => {
                if let Some((err_status, err_msg)) = incoming_err {
                    stream_out.fail_closed(err_msg);
                    self.keep_alive = false;
                    self.response_status = err_status;
                    self.response_error = Some(err_msg.to_owned());
                    self.out_state = OutgoingPumpState::BufferedWrite {
                        wire: serialize_error_response(&self.req_method, err_status, err_msg),
                        written: 0,
                        write_deadline: Instant::now() + self.write_timeout,
                    };
                    return OutgoingPumpStep::Progress;
                }
                let mut progressed = false;
                let drained = stream_out.drain_pending_chunk(STREAM_IO_CHUNK_BYTES);
                if !drained.is_empty() {
                    *counted_bytes = counted_bytes.saturating_add(drained.len());
                    stream_out.mark_flushed_up_to(*counted_bytes);
                    progressed = true;
                }
                if stream_out.is_finished() || stream_out.is_aborted() || guest_done {
                    if !stream_out.is_finished() {
                        stream_out.mark_aborted_if_unfinished();
                        self.keep_alive = false;
                        let msg = match &self.guest_result {
                            Some(Err(e)) => format!("component error: {e}"),
                            _ => "component error: outgoing-body dropped or handler returned without calling outgoing-body.finish".to_owned(),
                        };
                        self.response_status = 500;
                        self.response_error = Some(msg.clone());
                        self.out_state = OutgoingPumpState::BufferedWrite {
                            wire: serialize_error_response(&self.req_method, 500, &msg),
                            written: 0,
                            write_deadline: Instant::now() + self.write_timeout,
                        };
                        return OutgoingPumpStep::Progress;
                    }
                    let resp_status = *status;
                    let mut final_headers = std::mem::take(headers);
                    final_headers.push((
                        "content-length".into(),
                        counted_bytes.to_string().into_bytes(),
                    ));
                    let http_resp = HttpResponse {
                        status: resp_status,
                        headers: final_headers,
                        body: Vec::new(),
                    };
                    let wire = match serialize_http1_response_with_options(
                        &self.req_method,
                        &http_resp,
                        None,
                        self.keep_alive,
                        self.is_http_1_0,
                    ) {
                        Ok(w) => {
                            self.response_status = resp_status;
                            w
                        }
                        Err(_) => {
                            self.keep_alive = false;
                            self.response_status = 500;
                            self.response_error = Some("invalid HTTP response headers".to_owned());
                            serialize_error_response(
                                &self.req_method,
                                500,
                                "invalid HTTP response headers",
                            )
                        }
                    };
                    self.out_state = OutgoingPumpState::BufferedWrite {
                        wire,
                        written: 0,
                        write_deadline: Instant::now() + self.write_timeout,
                    };
                    return OutgoingPumpStep::Progress;
                }
                if progressed {
                    OutgoingPumpStep::Progress
                } else {
                    OutgoingPumpStep::WaitingForGuest
                }
            }
            OutgoingPumpState::BufferedWrite {
                wire,
                written,
                write_deadline,
            } => {
                let mut progressed = false;
                while *written < wire.len() {
                    match self.conn.try_write_nonblocking(&wire[*written..]) {
                        Ok(0) => {
                            return if progressed {
                                OutgoingPumpStep::Progress
                            } else {
                                OutgoingPumpStep::WouldBlock {
                                    deadline: *write_deadline,
                                }
                            };
                        }
                        Ok(n) => {
                            *written += n;
                            *write_deadline = Instant::now() + self.write_timeout;
                            progressed = true;
                        }
                        Err(_) => {
                            self.keep_alive = false;
                            self.out_state = OutgoingPumpState::Finished { write_failed: true };
                            return OutgoingPumpStep::Progress;
                        }
                    }
                }
                match self.conn.try_flush_nonblocking() {
                    Ok(true) => {
                        self.out_state = OutgoingPumpState::Finished {
                            write_failed: false,
                        };
                        OutgoingPumpStep::Progress
                    }
                    Ok(false) => {
                        if progressed {
                            OutgoingPumpStep::Progress
                        } else {
                            OutgoingPumpStep::WouldBlock {
                                deadline: *write_deadline,
                            }
                        }
                    }
                    Err(_) => {
                        self.keep_alive = false;
                        self.out_state = OutgoingPumpState::Finished { write_failed: true };
                        OutgoingPumpStep::Progress
                    }
                }
            }
            OutgoingPumpState::Streaming {
                mode,
                stream_out,
                wire_buf,
                body_bytes_queued,
                final_frame_queued,
                write_deadline,
            } => {
                let mut progressed = false;

                // 1. Pull pending body bytes from guest into `wire_buf` while below high-water.
                if !*final_frame_queued && wire_buf.len() < STREAM_BODY_HIGH_WATER {
                    let max_pull = STREAM_BODY_HIGH_WATER.saturating_sub(wire_buf.len());
                    let chunk = stream_out.drain_pending_chunk(max_pull);
                    if !chunk.is_empty() {
                        progressed = true;
                        match mode {
                            StreamingResponseMode::Chunked => {
                                let header = format!("{:x}\r\n", chunk.len());
                                wire_buf.extend(header.as_bytes());
                                wire_buf.extend(&chunk);
                                wire_buf.extend(b"\r\n");
                                *body_bytes_queued = body_bytes_queued.saturating_add(chunk.len());
                            }
                            StreamingResponseMode::FixedLength { expected_len } => {
                                let rem = expected_len.saturating_sub(*body_bytes_queued);
                                if chunk.len() > rem {
                                    // Guest wrote more bytes than declared Content-Length; emit up
                                    // to declared length and force connection close.
                                    wire_buf.extend(&chunk[..rem]);
                                    *body_bytes_queued = *expected_len;
                                    self.keep_alive = false;
                                    stream_out.fail_closed(
                                        "HTTP response body exceeded declared Content-Length",
                                    );
                                    *final_frame_queued = true;
                                } else {
                                    wire_buf.extend(&chunk);
                                    *body_bytes_queued =
                                        body_bytes_queued.saturating_add(chunk.len());
                                }
                            }
                            StreamingResponseMode::RawCloseDelimited => {
                                wire_buf.extend(&chunk);
                                *body_bytes_queued = body_bytes_queued.saturating_add(chunk.len());
                            }
                            StreamingResponseMode::NoBody => {
                                *body_bytes_queued = body_bytes_queued.saturating_add(chunk.len());
                                stream_out.mark_flushed_up_to(*body_bytes_queued);
                            }
                        }
                    }
                }

                // 2. Abort immediately if guest dropped/exited without calling `outgoing-body.finish`.
                //    NEVER emit a terminating `0\r\n\r\n` chunk or TLS `close_notify` for an incomplete stream!
                if !*final_frame_queued
                    && !stream_out.is_finished()
                    && (stream_out.is_aborted() || guest_done)
                {
                    stream_out.mark_aborted_if_unfinished();
                    self.keep_alive = false;
                    self.out_state = OutgoingPumpState::Finished { write_failed: true };
                    return OutgoingPumpStep::Progress;
                }

                // 3. Check completion once guest's pending queue is drained.
                if !*final_frame_queued && stream_out.pending_is_empty() && stream_out.is_finished()
                {
                    progressed = true;
                    match mode {
                        StreamingResponseMode::Chunked => {
                            let trailers = stream_out.take_trailers();
                            let mut term = b"0\r\n".to_vec();
                            if let Some(tr_list) = trailers {
                                if validate_trailer_fields(&tr_list).is_err() {
                                    // Refuse to emit malformed or prohibited trailers; abort stream cleanly.
                                    self.keep_alive = false;
                                    self.out_state =
                                        OutgoingPumpState::Finished { write_failed: true };
                                    return OutgoingPumpStep::Progress;
                                }
                                for (k, v) in &tr_list {
                                    term.extend_from_slice(k.as_bytes());
                                    term.extend_from_slice(b": ");
                                    term.extend_from_slice(v);
                                    term.extend_from_slice(b"\r\n");
                                }
                            }
                            term.extend_from_slice(b"\r\n");
                            wire_buf.extend(&term);
                            *final_frame_queued = true;
                        }
                        StreamingResponseMode::FixedLength { expected_len } => {
                            if *body_bytes_queued != *expected_len || stream_out.has_trailers() {
                                self.keep_alive = false;
                                self.out_state = OutgoingPumpState::Finished { write_failed: true };
                                return OutgoingPumpStep::Progress;
                            }
                            *final_frame_queued = true;
                        }
                        StreamingResponseMode::RawCloseDelimited
                        | StreamingResponseMode::NoBody => {
                            *final_frame_queued = true;
                        }
                    }
                }

                // 3. Flush serialized wire bytes onto TCP / TLS socket non-blockingly.
                while !wire_buf.is_empty() {
                    let (front, _) = wire_buf.as_slices();
                    match self.conn.try_write_nonblocking(front) {
                        Ok(0) => {
                            return if progressed {
                                OutgoingPumpStep::Progress
                            } else {
                                OutgoingPumpStep::WouldBlock {
                                    deadline: *write_deadline,
                                }
                            };
                        }
                        Ok(n) => {
                            wire_buf.drain(..n);
                            *write_deadline = Instant::now() + self.write_timeout;
                            progressed = true;
                        }
                        Err(e) => {
                            stream_out.fail_closed(format!("HTTP socket write failed: {e}"));
                            self.keep_alive = false;
                            self.out_state = OutgoingPumpState::Finished { write_failed: true };
                            return OutgoingPumpStep::Progress;
                        }
                    }
                }

                // 4. Ensure TLS ciphertext records are flushed to the kernel socket buffer before
                //    signaling flush completion back to the guest.
                match self.conn.try_flush_nonblocking() {
                    Ok(true) => {
                        stream_out.mark_flushed_up_to(*body_bytes_queued);
                        if *final_frame_queued {
                            self.out_state = OutgoingPumpState::Finished {
                                write_failed: false,
                            };
                            return OutgoingPumpStep::Progress;
                        }
                        if progressed {
                            OutgoingPumpStep::Progress
                        } else {
                            OutgoingPumpStep::WaitingForGuest
                        }
                    }
                    Ok(false) => {
                        if progressed {
                            OutgoingPumpStep::Progress
                        } else {
                            OutgoingPumpStep::WouldBlock {
                                deadline: *write_deadline,
                            }
                        }
                    }
                    Err(e) => {
                        stream_out.fail_closed(format!("HTTP socket flush failed: {e}"));
                        self.keep_alive = false;
                        self.out_state = OutgoingPumpState::Finished { write_failed: true };
                        OutgoingPumpStep::Progress
                    }
                }
            }
            OutgoingPumpState::Finished { .. } => OutgoingPumpStep::Done,
        }
    }

    fn fail_outgoing_if_timed_out(&mut self, now: Instant) -> bool {
        match &mut self.out_state {
            OutgoingPumpState::Streaming {
                stream_out,
                write_deadline,
                ..
            } if now >= *write_deadline => {
                stream_out.fail_closed("http connection write timed out");
                self.keep_alive = false;
                self.out_state = OutgoingPumpState::Finished { write_failed: true };
                true
            }
            OutgoingPumpState::BufferedWrite { write_deadline, .. } if now >= *write_deadline => {
                self.keep_alive = false;
                self.out_state = OutgoingPumpState::Finished { write_failed: true };
                true
            }
            _ => false,
        }
    }
}

impl Future for DriveExchangeFuture<'_> {
    type Output = ExchangeOutcome;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        this.io_guard = None;

        if let Some(inc) = &this.incoming_state {
            inc.set_pump_waker(cx.waker());
        }
        this.outparam_notify.set_waker(cx.waker());

        loop {
            let mut made_progress = false;
            let mut need_socket_read = false;
            let mut need_socket_write = false;
            let mut earliest_deadline: Option<Instant> = None;

            // 1. Pump incoming request body from client socket into bounded guest channel.
            if !this.incoming_decoder.is_done() {
                let sink = this.incoming_state.as_deref();
                match this.incoming_decoder.step(this.conn, sink, None) {
                    IncomingPumpStep::Progress => {
                        if let Some(paused_at) = this.incoming_backpressured_since.take() {
                            this.incoming_read_deadline +=
                                Instant::now().saturating_duration_since(paused_at);
                        }
                        made_progress = true;
                    }
                    IncomingPumpStep::Backpressured => {
                        this.incoming_backpressured_since
                            .get_or_insert_with(Instant::now);
                    }
                    IncomingPumpStep::WouldBlock {
                        want_read,
                        want_write,
                    } => {
                        if let Some(paused_at) = this.incoming_backpressured_since.take() {
                            this.incoming_read_deadline +=
                                Instant::now().saturating_duration_since(paused_at);
                        }
                        need_socket_read |= want_read;
                        need_socket_write |= want_write;
                        earliest_deadline =
                            min_instant(earliest_deadline, Some(this.incoming_read_deadline));
                    }
                    IncomingPumpStep::Failed(err) => {
                        this.incoming_backpressured_since = None;
                        this.incoming_error = Some(err.clone());
                        this.keep_alive = false;
                        if let Some(inc) = &this.incoming_state {
                            inc.fail(err);
                        }
                        this.incoming_decoder = IncomingBodyDecoder::Done;
                        made_progress = true;
                    }
                }
            }

            // 2. Poll the managed guest fiber future.
            if let Some(mut gf) = this.guest_fut.take() {
                match gf.as_mut().poll(cx) {
                    Poll::Ready(res) => {
                        this.guest_result = Some(res);
                        made_progress = true;
                    }
                    Poll::Pending => {
                        this.guest_fut = Some(gf);
                    }
                }
            }

            // 3. Begin sending response as soon as `response-outparam.set` fires or guest exits.
            let guest_done = this.guest_fut.is_none();
            if matches!(this.out_state, OutgoingPumpState::WaitingForResponse)
                && this.try_begin_outgoing_response(guest_done)
            {
                made_progress = true;
            }

            // 4. Pump outgoing response bytes (headers + streaming chunks + trailers) to socket.
            match this.step_outgoing_response(guest_done) {
                OutgoingPumpStep::Progress => made_progress = true,
                OutgoingPumpStep::WaitingForGuest | OutgoingPumpStep::Done => {}
                OutgoingPumpStep::WouldBlock { deadline } => {
                    need_socket_write = true;
                    earliest_deadline = min_instant(earliest_deadline, Some(deadline));
                }
            }

            // 5. Complete exchange once both guest fiber and response flushing finish.
            let out_done = matches!(this.out_state, OutgoingPumpState::Finished { .. });
            if guest_done && out_done {
                this.timer.cancel();
                this.io_guard = None;
                let write_failed = matches!(
                    this.out_state,
                    OutgoingPumpState::Finished { write_failed: true }
                );
                let mut error = this.response_error.take();
                if error.is_none()
                    && let Some(Err(ref e)) = this.guest_result
                {
                    error = Some(e.to_string());
                }
                if error.is_none() && write_failed {
                    error = Some("HTTP response transmission failed".to_owned());
                }
                return Poll::Ready(ExchangeOutcome {
                    keep_alive: this.keep_alive && !write_failed,
                    write_failed,
                    status: this.response_status,
                    error,
                    remaining_decoder: std::mem::replace(
                        &mut this.incoming_decoder,
                        IncomingBodyDecoder::Done,
                    ),
                });
            }

            if made_progress {
                continue;
            }

            // 6. Enforce deadlines and register combined OS reactor interest.
            let now = Instant::now();
            if let Some(dl) = earliest_deadline
                && now >= dl
            {
                if !this.incoming_decoder.is_done() && now >= this.incoming_read_deadline {
                    this.incoming_error = Some(HttpErrorCode::ConnectionReadTimeout);
                    this.keep_alive = false;
                    if let Some(inc) = &this.incoming_state {
                        inc.fail(HttpErrorCode::ConnectionReadTimeout);
                    }
                    this.incoming_decoder = IncomingBodyDecoder::Done;
                    continue;
                }
                if this.fail_outgoing_if_timed_out(now) {
                    continue;
                }
            }

            let interest = match (need_socket_read, need_socket_write) {
                (true, true) => Some(ReactorInterest::READABLE | ReactorInterest::WRITABLE),
                (true, false) => Some(ReactorInterest::READABLE),
                (false, true) => Some(ReactorInterest::WRITABLE),
                (false, false) => None,
            };

            let mut wake_at = earliest_deadline;
            if let Some(int) = interest {
                if let Some(Ok(guard)) = this.conn.register_reactor(int, cx) {
                    this.io_guard = Some(guard);
                } else {
                    wake_at = min_instant(wake_at, Some(now + Duration::from_millis(5)));
                }
            }
            if let Some(dl) = wake_at {
                this.timer.arm(cx, dl);
            } else {
                this.timer.cancel();
            }
            return Poll::Pending;
        }
    }
}

fn prelink_p2_http_component(
    engine: &Engine,
    component: &NativeComponent,
    config: &HttpServerConfig,
) -> Result<NativeComponentInstancePre<WasiHostCtx>> {
    let mut linker: NativeComponentLinker<WasiHostCtx> = NativeComponentLinker::new(engine);
    let wasi_cfg = config.wasi_config.clone().with_async_io(true);
    let io_types = add_wasi_p2_with_config_async_to_linker(&mut linker, wasi_cfg, |ctx| ctx)?;
    install_server_streaming_hooks(&mut linker, io_types)?;
    linker.instantiate_pre(component)
}

/// Shared multi-worker HTTP/HTTPS server orchestration used by both WASI Preview 2
/// ([`serve_wasi_http_fallible`]) and WASI Preview 3 ([`crate::serve_wasi_p3_http_fallible`]).
///
/// Validates engine fuel/epoch settings and TLS credentials upfront, manages the shared
/// [`ServerEpochTicker`] when `config.epoch_timeout` is configured, and dispatches accepted
/// connections across `1` or `N` worker threads (using a single-listener `OsReactor` acceptor on
/// Windows so Winsock never shares duplicated listening sockets across `WSAPoll` reactors).
pub(crate) fn run_http_server_workers<W>(
    engine: &Engine,
    listener: TcpListener,
    config: &HttpServerConfig,
    worker_fn: W,
) -> Result<()>
where
    W: Fn(
            usize,
            WorkerAcceptSource,
            Option<&SharedTlsServerConfig>,
            Arc<SharedServerCoordinator>,
            usize,
            Option<&ServerEpochTicker>,
        ) -> Result<()>
        + Sync,
{
    let tls_cfg = match &config.tls_server {
        Some(tls) => Some(build_tls_server_config(tls, config.enable_http2)?),
        None => None,
    };

    listener.set_nonblocking(true).map_err(|e| {
        component_err(ComponentError::canon(format!(
            "failed to set HTTP listener non-blocking: {e}"
        )))
    })?;

    let epoch_ticker = match config.epoch_timeout {
        Some(timeout) => Some(ServerEpochTicker::start(engine, timeout)?),
        None => None,
    };

    let total_max_conns = config.max_concurrent_connections.max(1);
    let requested_workers = resolve_worker_count(config.workers);
    let effective_workers = requested_workers.min(total_max_conns).max(1);

    let coordinator = SharedServerCoordinator::new(config, effective_workers);
    let _shutdown_watchdog = match &config.shutdown {
        Some(flag) => Some(ServerShutdownWatchdog::start(
            Arc::clone(&coordinator),
            Arc::clone(flag),
            config.shutdown_timeout,
        )?),
        None => None,
    };

    if effective_workers == 1 {
        return worker_fn(
            0,
            WorkerAcceptSource::Listener(listener),
            tls_cfg.as_ref(),
            coordinator,
            total_max_conns,
            epoch_ticker.as_ref(),
        );
    }

    #[cfg(windows)]
    {
        run_workers_with_dedicated_acceptor(
            listener,
            tls_cfg.as_ref(),
            coordinator,
            effective_workers,
            total_max_conns,
            epoch_ticker.as_ref(),
            &worker_fn,
        )
    }

    #[cfg(not(windows))]
    {
        // Pre-clone listeners for sibling workers upfront before spawning any OS threads so
        // failures abort cleanly without leaking worker threads.
        let mut worker_listeners = Vec::with_capacity(effective_workers);
        for _ in 1..effective_workers {
            let cloned = listener.try_clone().map_err(|e| {
                component_err(ComponentError::canon(format!(
                    "failed to clone HTTP listener for worker thread: {e}"
                )))
            })?;
            cloned.set_nonblocking(true).map_err(|e| {
                component_err(ComponentError::canon(format!(
                    "failed to set cloned HTTP listener non-blocking: {e}"
                )))
            })?;
            worker_listeners.push(cloned);
        }

        let base_conns = total_max_conns / effective_workers;
        let extra_conns = total_max_conns % effective_workers;
        let tls_ref = tls_cfg.as_ref();
        let ticker_ref = epoch_ticker.as_ref();
        let worker_fn_ref = &worker_fn;

        thread::scope(|scope| {
            let mut handles = Vec::with_capacity(effective_workers - 1);
            let mut first_err: Option<wtime_aot_host::Error> = None;
            for (offset, worker_listener) in worker_listeners.into_iter().enumerate() {
                let worker_idx = offset + 1;
                let worker_max_conns = base_conns + usize::from(worker_idx < extra_conns);
                let worker_coord = Arc::clone(&coordinator);
                let spawn_res = thread::Builder::new()
                    .name(format!("wtime-http-worker-{worker_idx}"))
                    .spawn_scoped(scope, move || {
                        let mut unwind_guard = StopOnUnwindGuard::new(Arc::clone(&worker_coord));
                        let res = worker_fn_ref(
                            worker_idx,
                            WorkerAcceptSource::Listener(worker_listener),
                            tls_ref,
                            Arc::clone(&worker_coord),
                            worker_max_conns,
                            ticker_ref,
                        );
                        if res.is_ok() {
                            unwind_guard.disarm();
                        }
                        res
                    });
                match spawn_res {
                    Ok(handle) => handles.push(handle),
                    Err(e) => {
                        coordinator.notify_all_stop();
                        first_err = Some(component_err(ComponentError::canon(format!(
                            "failed to spawn HTTP server worker thread {worker_idx}: {e}"
                        ))));
                        break;
                    }
                }
            }

            if first_err.is_none() {
                let worker0_max_conns = base_conns + usize::from(0 < extra_conns);
                let mut worker0_unwind_guard = StopOnUnwindGuard::new(Arc::clone(&coordinator));
                let worker0_res = worker_fn_ref(
                    0,
                    WorkerAcceptSource::Listener(listener),
                    tls_ref,
                    Arc::clone(&coordinator),
                    worker0_max_conns,
                    ticker_ref,
                );
                if worker0_res.is_ok() {
                    worker0_unwind_guard.disarm();
                }
                drop(worker0_unwind_guard);
                if let Err(e) = worker0_res {
                    first_err = Some(e);
                }
            }

            for handle in handles {
                match handle.join() {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        coordinator.notify_all_stop();
                        if first_err.is_none() {
                            first_err = Some(e);
                        }
                    }
                    Err(_) => {
                        coordinator.notify_all_stop();
                        if first_err.is_none() {
                            first_err = Some(component_err(ComponentError::canon(
                                "HTTP server worker thread panicked",
                            )));
                        }
                    }
                }
            }

            match first_err {
                Some(e) => Err(e),
                None => Ok(()),
            }
        })
    }
}

/// Fallible variant of [`serve_wasi_http`] whose `make_ctx` closure may return `Err` (for example,
/// when reopening configured `--dir`/`--ro-dir` preopens fails); failed context creation responds
/// with HTTP `500` instead of silently invoking the component with missing capabilities.
pub fn serve_wasi_http_fallible<F>(
    engine: &Engine,
    component: &NativeComponent,
    listener: TcpListener,
    config: HttpServerConfig,
    make_ctx: F,
) -> Result<()>
where
    F: Fn() -> Result<WasiHostCtx> + Sync,
{
    validate_server_config_on_engine(engine, &config)?;
    // Pre-link worker 0's template upfront so mismatched component imports fail fast before
    // binding workers or accepting any connections.
    let worker0_pre = Mutex::new(Some(prelink_p2_http_component(engine, component, &config)?));

    run_http_server_workers(
        engine,
        listener,
        &config,
        |worker_idx, accept_source, tls_cfg, coordinator, worker_max_conns, epoch_ticker| {
            let instance_pre = if worker_idx == 0 {
                match worker0_pre.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    Some(pre) => pre,
                    None => prelink_p2_http_component(engine, component, &config)?,
                }
            } else {
                prelink_p2_http_component(engine, component, &config)?
            };
            run_http_worker(
                worker_idx,
                engine,
                &instance_pre,
                accept_source,
                &config,
                tls_cfg,
                &make_ctx,
                coordinator,
                worker_max_conns,
                epoch_ticker,
            )
        },
    )
}

struct StopOnUnwindGuard {
    coordinator: Arc<SharedServerCoordinator>,
    armed: bool,
}

impl StopOnUnwindGuard {
    fn new(coordinator: Arc<SharedServerCoordinator>) -> Self {
        Self {
            coordinator,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StopOnUnwindGuard {
    fn drop(&mut self) {
        if self.armed {
            self.coordinator.notify_all_stop();
        }
    }
}

#[cfg(any(windows, test))]
#[allow(clippy::too_many_arguments)]
fn run_workers_with_dedicated_acceptor<W>(
    listener: TcpListener,
    tls_cfg: Option<&SharedTlsServerConfig>,
    coordinator: Arc<SharedServerCoordinator>,
    effective_workers: usize,
    total_max_conns: usize,
    epoch_ticker: Option<&ServerEpochTicker>,
    worker_fn: &W,
) -> Result<()>
where
    W: Fn(
            usize,
            WorkerAcceptSource,
            Option<&SharedTlsServerConfig>,
            Arc<SharedServerCoordinator>,
            usize,
            Option<&ServerEpochTicker>,
        ) -> Result<()>
        + Sync,
{
    let base_conns = total_max_conns / effective_workers;
    let extra_conns = total_max_conns % effective_workers;
    let mut queues = Vec::with_capacity(effective_workers);
    for worker_idx in 0..effective_workers {
        let worker_max_conns = base_conns + usize::from(worker_idx < extra_conns);
        queues.push(WorkerStreamQueue::new(worker_max_conns));
    }

    thread::scope(|scope| {
        let mut handles = Vec::with_capacity(effective_workers);
        let mut first_err: Option<wtime_aot_host::Error> = None;

        // Spawn dedicated single-listener acceptor thread first, moving `listener` inside so it
        // closes immediately once shutdown stops accepting (while workers finish draining).
        let acceptor_coord = Arc::clone(&coordinator);
        let acceptor_queues = queues.clone();
        let acceptor_handle = match thread::Builder::new()
            .name("wtime-http-acceptor".to_owned())
            .spawn_scoped(scope, move || -> Result<()> {
                let mut unwind_guard = StopOnUnwindGuard::new(Arc::clone(&acceptor_coord));
                let rt = AsyncComponentRuntime::new();
                let res = rt.block_on(DedicatedAcceptorFuture {
                    listener: &listener,
                    coordinator: &acceptor_coord,
                    queues: &acceptor_queues,
                    next_worker: 0,
                    io_guard: None,
                    timer: TimerRegistration::new(),
                });
                drop(listener);
                for q in &acceptor_queues {
                    q.close_and_discard();
                }
                match res {
                    Ok(()) => {
                        unwind_guard.disarm();
                        Ok(())
                    }
                    Err(e) => Err(component_err(ComponentError::canon(format!(
                        "HTTP listener accept failed: {e}"
                    )))),
                }
            }) {
            Ok(h) => Some(h),
            Err(e) => {
                coordinator.notify_all_stop();
                first_err = Some(component_err(ComponentError::canon(format!(
                    "failed to spawn HTTP server acceptor thread: {e}"
                ))));
                None
            }
        };

        if first_err.is_none() {
            for (worker_idx, queue) in queues.iter().enumerate().skip(1) {
                let worker_max_conns = base_conns + usize::from(worker_idx < extra_conns);
                let worker_coord = Arc::clone(&coordinator);
                let worker_queue = Arc::clone(queue);
                let spawn_res = thread::Builder::new()
                    .name(format!("wtime-http-worker-{worker_idx}"))
                    .spawn_scoped(scope, move || {
                        let mut unwind_guard = StopOnUnwindGuard::new(Arc::clone(&worker_coord));
                        let res = worker_fn(
                            worker_idx,
                            WorkerAcceptSource::Channel(worker_queue),
                            tls_cfg,
                            Arc::clone(&worker_coord),
                            worker_max_conns,
                            epoch_ticker,
                        );
                        if res.is_ok() {
                            unwind_guard.disarm();
                        }
                        res
                    });
                match spawn_res {
                    Ok(handle) => handles.push(handle),
                    Err(e) => {
                        coordinator.notify_all_stop();
                        first_err = Some(component_err(ComponentError::canon(format!(
                            "failed to spawn HTTP server worker thread {worker_idx}: {e}"
                        ))));
                        break;
                    }
                }
            }
        }

        if first_err.is_none() {
            let worker0_max_conns = base_conns + usize::from(0 < extra_conns);
            let worker0_queue = Arc::clone(&queues[0]);
            let mut worker0_unwind_guard = StopOnUnwindGuard::new(Arc::clone(&coordinator));
            let worker0_res = worker_fn(
                0,
                WorkerAcceptSource::Channel(worker0_queue),
                tls_cfg,
                Arc::clone(&coordinator),
                worker0_max_conns,
                epoch_ticker,
            );
            if worker0_res.is_ok() {
                worker0_unwind_guard.disarm();
            }
            drop(worker0_unwind_guard);
            if let Err(e) = worker0_res {
                first_err = Some(e);
            }
        }

        if let Some(ah) = acceptor_handle {
            handles.push(ah);
        }

        for handle in handles {
            match handle.join() {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    coordinator.notify_all_stop();
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
                Err(_) => {
                    coordinator.notify_all_stop();
                    if first_err.is_none() {
                        first_err = Some(component_err(ComponentError::canon(
                            "HTTP server worker thread panicked",
                        )));
                    }
                }
            }
        }

        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    })
}

/// Multi-worker HTTP/HTTPS server orchestration backed by a single non-blocking `OsReactor`
/// acceptor thread dispatching accepted `TcpStream`s round-robin to per-worker queues.
///
/// Used on Windows (`workers > 1`) so Winsock never shares duplicated `TcpListener` handles
/// (`WSADuplicateSocketW`) across multiple concurrent `WSAPoll` reactors, while preserving worker
/// 0 execution on the calling thread and identical panic/shutdown coordination semantics.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn serve_wasi_http_with_dedicated_acceptor<F>(
    engine: &Engine,
    component: &NativeComponent,
    listener: TcpListener,
    config: &HttpServerConfig,
    tls_cfg: Option<&SharedTlsServerConfig>,
    make_ctx: &F,
    coordinator: Arc<SharedServerCoordinator>,
    effective_workers: usize,
    total_max_conns: usize,
) -> Result<()>
where
    F: Fn() -> Result<WasiHostCtx> + Sync,
{
    validate_server_config_on_engine(engine, config)?;
    let epoch_ticker = match config.epoch_timeout {
        Some(timeout) => Some(ServerEpochTicker::start(engine, timeout)?),
        None => None,
    };
    let worker0_pre = Mutex::new(Some(prelink_p2_http_component(engine, component, config)?));
    run_workers_with_dedicated_acceptor(
        listener,
        tls_cfg,
        coordinator,
        effective_workers,
        total_max_conns,
        epoch_ticker.as_ref(),
        &|worker_idx, accept_source, tls_ref, coord, worker_max_conns, ticker| {
            let instance_pre = if worker_idx == 0 {
                match worker0_pre.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    Some(pre) => pre,
                    None => prelink_p2_http_component(engine, component, config)?,
                }
            } else {
                prelink_p2_http_component(engine, component, config)?
            };
            run_http_worker(
                worker_idx,
                engine,
                &instance_pre,
                accept_source,
                config,
                tls_ref,
                make_ctx,
                coord,
                worker_max_conns,
                ticker,
            )
        },
    )
}

#[allow(clippy::too_many_arguments)]
fn run_http_worker<F>(
    worker_idx: usize,
    engine: &Engine,
    instance_pre: &NativeComponentInstancePre<WasiHostCtx>,
    accept_source: WorkerAcceptSource,
    config: &HttpServerConfig,
    tls_cfg: Option<&SharedTlsServerConfig>,
    make_ctx: &F,
    coordinator: Arc<SharedServerCoordinator>,
    worker_max_conns: usize,
    epoch_ticker: Option<&ServerEpochTicker>,
) -> Result<()>
where
    F: Fn() -> Result<WasiHostCtx>,
{
    let ctrl = ServerControl::for_worker(coordinator, worker_idx, worker_max_conns);
    let rt = AsyncComponentRuntime::new();

    rt.run_local_set(|spawner| {
        let ctrl_root = Rc::clone(&ctrl);
        Box::pin(async move {
            let mut accept_source = Some(accept_source);
            let mut accept_err: Option<io::Error> = None;
            loop {
                let source_ref = accept_source.as_ref().expect("accept source present");
                match (AsyncAcceptFuture {
                    source: source_ref,
                    ctrl: &ctrl_root,
                    io_guard: None,
                    timer: TimerRegistration::new(),
                })
                .await
                {
                    Ok(Some(stream)) => {
                        let _ = stream.set_nonblocking(true);
                        let _ = stream.set_nodelay(true);
                        let conn_ctrl = Rc::clone(&ctrl_root);
                        let conn_guard = ActiveConnGuard::new(Rc::clone(&conn_ctrl), source_ref);
                        let conn_tls = tls_cfg.cloned();
                        spawner.spawn(async move {
                            let _guard = conn_guard;
                            drive_http_connection_async(
                                engine,
                                instance_pre,
                                stream,
                                config,
                                conn_tls.as_ref(),
                                make_ctx,
                                conn_ctrl,
                                epoch_ticker,
                            )
                            .await;
                        });
                    }
                    Ok(None) => break,
                    Err(e) => {
                        accept_err = Some(e);
                        ctrl_root.notify_stop();
                        break;
                    }
                }
            }

            // Close listener / queue handle immediately upon stopping acceptance so new connections
            // are refused while in-flight requests drain up to `config.shutdown_timeout`.
            drop(accept_source.take());

            AsyncDrainConnectionsFuture {
                ctrl: &ctrl_root,
                deadline: Instant::now() + config.shutdown_timeout,
                timer: TimerRegistration::new(),
            }
            .await;

            if let Some(e) = accept_err {
                return Err(component_err(ComponentError::canon(format!(
                    "HTTP listener accept failed: {e}"
                ))));
            }
            Ok(())
        })
    })
}

pub(crate) fn h2_server_config_from(config: &HttpServerConfig) -> H2Config {
    H2Config {
        io_timeout: config.read_timeout.max(config.write_timeout),
        stream_read_timeout: Some(config.read_timeout),
        stream_write_timeout: Some(config.write_timeout),
        goaway_drain_timeout: config.shutdown_timeout,
        max_header_list_size: config
            .wasi_config
            .max_http_header_bytes
            .clamp(256, u32::MAX as usize) as u32,
        ..H2Config::default()
    }
}

pub(crate) struct H2ParsedRequestInfo {
    pub(crate) method: String,
    pub(crate) scheme: String,
    pub(crate) authority: String,
    pub(crate) path_with_query: String,
    pub(crate) headers: HeaderList,
    pub(crate) end_stream: bool,
    pub(crate) expect_100_continue: bool,
    pub(crate) header_bytes_in: u64,
}

#[derive(Debug)]
pub(crate) struct H2RequestHeadReject {
    pub(crate) status: u16,
    pub(crate) message: &'static str,
}

pub(crate) fn parse_explicit_content_length_from_h2(
    headers: &[H2Header],
) -> std::result::Result<Option<u64>, &'static str> {
    let mut declared: Option<u64> = None;
    for h in headers {
        if h.name == "content-length" {
            let s = std::str::from_utf8(trim_http_ows(&h.value))
                .map_err(|_| "invalid HTTP/2 content-length header")?;
            if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
                return Err("invalid HTTP/2 content-length header");
            }
            let val = s
                .parse::<u64>()
                .map_err(|_| "overflow in HTTP/2 content-length header")?;
            if let Some(prev) = declared
                && prev != val
            {
                return Err("conflicting HTTP/2 content-length headers");
            }
            declared = Some(val);
        }
    }
    Ok(declared)
}

pub(crate) fn h2_request_head_to_wasi(
    req_head: H2RequestHead,
    is_tls: bool,
    max_headers: usize,
    max_header_bytes: usize,
    max_body_bytes: usize,
) -> std::result::Result<H2ParsedRequestInfo, H2RequestHeadReject> {
    if req_head.headers.len() > max_headers {
        return Err(H2RequestHeadReject {
            status: 400,
            message: "HTTP/2 request header count exceeded max_http_headers",
        });
    }
    let header_bytes = h2_headers_byte_size(&req_head.headers);
    if header_bytes as usize > max_header_bytes {
        return Err(H2RequestHeadReject {
            status: 400,
            message: "HTTP/2 request header block exceeded max_http_header_bytes",
        });
    }
    let declared_cl = parse_explicit_content_length_from_h2(&req_head.headers).map_err(|msg| {
        H2RequestHeadReject {
            status: 400,
            message: msg,
        }
    })?;
    if let Some(cl) = declared_cl
        && cl > max_body_bytes as u64
    {
        return Err(H2RequestHeadReject {
            status: 413,
            message: "Payload Too Large",
        });
    }

    // RFC 9110 §10.1.1: validate `Expect` header; only `100-continue` is supported.
    let mut saw_expect_100 = false;
    for h in &req_head.headers {
        if h.name == "expect" {
            let trimmed = trim_http_ows(&h.value);
            if trimmed.eq_ignore_ascii_case(b"100-continue") {
                saw_expect_100 = true;
            } else {
                return Err(H2RequestHeadReject {
                    status: 417,
                    message: "Expectation Failed",
                });
            }
        }
    }
    let expect_100_continue = saw_expect_100 && !req_head.end_stream;

    let pseudo_bytes = (req_head.method.len()
        + req_head.scheme.len()
        + req_head.authority.len()
        + req_head.path.len()
        + 32) as u64;
    let scheme = if req_head.scheme.is_empty() {
        if is_tls {
            "https".to_owned()
        } else {
            "http".to_owned()
        }
    } else {
        req_head.scheme
    };
    let mut authority = req_head.authority;
    if authority.is_empty() {
        authority = req_head
            .headers
            .iter()
            .find(|h| h.name == "host")
            .and_then(|h| std::str::from_utf8(&h.value).ok())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| "localhost".to_owned());
    }
    let path_with_query = if req_head.path.is_empty() {
        "/".to_owned()
    } else {
        req_head.path
    };

    // RFC 9113 §8.2.3: concatenate multiple `cookie` header fields with `"; "` in arrival order
    // before passing them across the non-HTTP/2 WASI boundary.
    let mut headers: HeaderList = Vec::with_capacity(req_head.headers.len());
    let mut cookie_slot: Option<usize> = None;
    for h in req_head.headers {
        if h.name == "cookie" {
            if let Some(idx) = cookie_slot {
                headers[idx].1.extend_from_slice(b"; ");
                headers[idx].1.extend_from_slice(&h.value);
            } else {
                cookie_slot = Some(headers.len());
                headers.push((h.name, h.value));
            }
        } else {
            headers.push((h.name, h.value));
        }
    }

    Ok(H2ParsedRequestInfo {
        method: req_head.method,
        scheme,
        authority,
        path_with_query,
        headers,
        end_stream: req_head.end_stream,
        expect_100_continue,
        header_bytes_in: pseudo_bytes.saturating_add(header_bytes),
    })
}

pub(crate) async fn send_h2_error_response(
    resp_sender: H2ResponseSender,
    req_method: &str,
    status: u16,
    msg: &str,
) -> u64 {
    let body = if req_method == "HEAD" {
        Vec::new()
    } else {
        msg.as_bytes().to_vec()
    };
    let headers = vec![
        H2Header::new("content-type", b"text/plain".to_vec()),
        H2Header::new("content-length", msg.len().to_string().into_bytes()),
    ];
    let bytes_out = h2_headers_byte_size(&headers)
        .saturating_add(body.len() as u64)
        .saturating_add(16);
    let head = H2ResponseHead {
        status,
        headers,
        end_stream: body.is_empty(),
    };
    match resp_sender.send_full_response(head, body, None).await {
        Ok(()) => bytes_out,
        Err(_) => 0,
    }
}

pub(crate) fn send_h2_error_response_sync(
    resp_sender: H2ResponseSender,
    req_method: &str,
    status: u16,
    msg: &str,
) -> (Option<(H2BodySender, Vec<u8>)>, u64) {
    let body = if req_method == "HEAD" {
        Vec::new()
    } else {
        msg.as_bytes().to_vec()
    };
    let headers = vec![
        H2Header::new("content-type", b"text/plain".to_vec()),
        H2Header::new("content-length", msg.len().to_string().into_bytes()),
    ];
    // Return only the logical header estimate here; the buffered body pump accounts for each
    // accepted body byte once so error-response bodies are never double-counted.
    let head_bytes = h2_headers_byte_size(&headers).saturating_add(16);
    let head = H2ResponseHead {
        status,
        headers,
        end_stream: body.is_empty(),
    };
    match resp_sender.send_response(head) {
        Ok(sender) if body.is_empty() => {
            let _ = sender.finish_sync(None);
            (None, head_bytes)
        }
        Ok(sender) => (Some((sender, body)), head_bytes),
        Err(_) => (None, 0),
    }
}

/// Bridges [`ServerControl`] (`shutdown` flag and `max_requests` cap) to [`H2ShutdownHandle`] so
/// active and idle HTTP/2 server connections initiate graceful `GOAWAY` draining promptly.
pub(crate) struct DriveH2WithShutdownFuture<'a, F> {
    serve_fut: Pin<Box<F>>,
    h2_shutdown: H2ShutdownHandle,
    ctrl: &'a Rc<ServerControl>,
    idle_waker_id: Option<u64>,
    timer: TimerRegistration,
    shutdown_forwarded: bool,
}

impl<'a, F> DriveH2WithShutdownFuture<'a, F> {
    pub(crate) fn new(
        serve_fut: F,
        h2_shutdown: H2ShutdownHandle,
        ctrl: &'a Rc<ServerControl>,
    ) -> Self {
        Self {
            serve_fut: Box::pin(serve_fut),
            h2_shutdown,
            ctrl,
            idle_waker_id: None,
            timer: TimerRegistration::new(),
            shutdown_forwarded: false,
        }
    }

    fn clear_registrations(&mut self) {
        self.timer.cancel();
        if let Some(id) = self.idle_waker_id.take() {
            self.ctrl.remove_idle_waker(id);
        }
    }
}

impl<F> Drop for DriveH2WithShutdownFuture<'_, F> {
    fn drop(&mut self) {
        self.clear_registrations();
    }
}

impl<F: Future> Future for DriveH2WithShutdownFuture<'_, F> {
    type Output = F::Output;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        loop {
            if !self.shutdown_forwarded && self.ctrl.should_stop_accepting() {
                self.shutdown_forwarded = true;
                self.h2_shutdown.initiate_graceful_shutdown();
                self.clear_registrations();
            }
            if let Poll::Ready(res) = self.serve_fut.as_mut().poll(cx) {
                self.clear_registrations();
                return Poll::Ready(res);
            }
            if self.shutdown_forwarded {
                return Poll::Pending;
            }
            let id = self.ctrl.upsert_idle_waker(self.idle_waker_id, cx.waker());
            self.idle_waker_id = Some(id);
            if self.ctrl.should_stop_accepting() {
                continue;
            }
            if self.ctrl.has_external_shutdown() {
                self.timer
                    .arm(cx, Instant::now() + Duration::from_millis(25));
            } else {
                self.timer.cancel();
            }
            return Poll::Pending;
        }
    }
}

pub(crate) enum H2IncomingPumpStep {
    Progress,
    Backpressured,
    Pending,
    Done,
    Failed(HttpErrorCode),
}

/// Pumps an incoming HTTP/2 stream's [`H2BodyStream`] chunks & trailers into a bounded
/// [`StreamingIncomingBodyState`] while preserving end-to-end HTTP/2 receive flow-control
/// backpressure and enforcing `max_http_body_bytes` / `max_http_headers` / `max_http_header_bytes`.
pub(crate) struct H2IncomingPump {
    body_stream: Option<H2BodyStream>,
    received_body_bytes: usize,
    max_body_bytes: usize,
    max_headers: usize,
    max_header_bytes: usize,
    pending_trailers: Option<HeaderList>,
    trailer_count: usize,
    trailer_bytes: usize,
    pub(crate) bytes_in: u64,
}

impl H2IncomingPump {
    pub(crate) fn new(
        body_stream: Option<H2BodyStream>,
        max_body_bytes: usize,
        max_headers: usize,
        max_header_bytes: usize,
    ) -> Self {
        Self {
            body_stream,
            received_body_bytes: 0,
            max_body_bytes,
            max_headers,
            max_header_bytes,
            pending_trailers: None,
            trailer_count: 0,
            trailer_bytes: 0,
            bytes_in: 0,
        }
    }

    pub(crate) fn is_done(&self) -> bool {
        self.body_stream.is_none()
    }

    pub(crate) fn poll_into_state(
        &mut self,
        sink: &StreamingIncomingBodyState,
        cx: &mut Context<'_>,
    ) -> H2IncomingPumpStep {
        if self.body_stream.is_none() {
            return H2IncomingPumpStep::Done;
        }
        let mut made_progress = false;
        while sink.available_space() > 0 {
            let Some(stream) = self.body_stream.as_mut() else {
                return H2IncomingPumpStep::Done;
            };
            match stream.poll_next_chunk(cx) {
                Poll::Ready(Ok(Some(H2BodyChunk::Data(bytes)))) => {
                    self.received_body_bytes = self.received_body_bytes.saturating_add(bytes.len());
                    if self.received_body_bytes > self.max_body_bytes {
                        let err =
                            HttpErrorCode::HttpRequestBodySize(Some(self.max_body_bytes as u64));
                        sink.fail(err.clone());
                        self.body_stream = None;
                        return H2IncomingPumpStep::Failed(err);
                    }
                    self.bytes_in = self.bytes_in.saturating_add(bytes.len() as u64);
                    sink.push_bytes(&bytes);
                    made_progress = true;
                }
                Poll::Ready(Ok(Some(H2BodyChunk::Trailers(tr)))) => {
                    for h in tr {
                        self.trailer_count += 1;
                        self.trailer_bytes = self
                            .trailer_bytes
                            .saturating_add(h.name.len())
                            .saturating_add(h.value.len());
                        if self.trailer_count > self.max_headers
                            || self.trailer_bytes > self.max_header_bytes
                        {
                            let err = HttpErrorCode::HttpResponseTrailerSectionSize(Some(
                                self.max_header_bytes as u32,
                            ));
                            sink.fail(err.clone());
                            self.body_stream = None;
                            return H2IncomingPumpStep::Failed(err);
                        }
                        self.bytes_in = self
                            .bytes_in
                            .saturating_add((h.name.len() + h.value.len() + 4) as u64);
                        self.pending_trailers
                            .get_or_insert_with(Vec::new)
                            .push((h.name, h.value));
                    }
                    made_progress = true;
                }
                Poll::Ready(Ok(None)) => {
                    sink.finish_eof(self.pending_trailers.take());
                    self.body_stream = None;
                    return H2IncomingPumpStep::Done;
                }
                Poll::Ready(Err(h2_err)) => {
                    let err = h2_error_to_http_error(&h2_err);
                    sink.fail(err.clone());
                    self.body_stream = None;
                    return H2IncomingPumpStep::Failed(err);
                }
                Poll::Pending => {
                    return if made_progress {
                        H2IncomingPumpStep::Progress
                    } else {
                        H2IncomingPumpStep::Pending
                    };
                }
            }
        }
        if made_progress {
            H2IncomingPumpStep::Progress
        } else {
            H2IncomingPumpStep::Backpressured
        }
    }
}

enum H2OutgoingPumpState {
    WaitingForResponse {
        resp_sender: Option<H2ResponseSender>,
    },
    BufferedBody {
        body_sender: Option<H2BodySender>,
        remaining: Vec<u8>,
        offset: usize,
        trailers: Option<Vec<H2Header>>,
    },
    Streaming {
        body_sender: Option<H2BodySender>,
        stream_out: Arc<StreamingOutputState>,
        no_body: bool,
        expected_content_length: Option<u64>,
        pending_chunk: Option<Vec<u8>>,
        body_bytes_queued: usize,
        body_bytes_flushed: usize,
    },
    Finished {
        write_failed: bool,
    },
}

struct H2ExchangeOutcome {
    status: u16,
    bytes_in: u64,
    bytes_out: u64,
    error: Option<String>,
}

struct DriveH2ExchangeFuture<'a> {
    guest_fut: Option<Pin<Box<dyn Future<Output = Result<()>> + 'a>>>,
    guest_result: Option<Result<()>>,
    incoming_pump: H2IncomingPump,
    incoming_state: Option<Arc<StreamingIncomingBodyState>>,
    incoming_error: Option<HttpErrorCode>,
    response_slot: HttpResponseSlotCell,
    outparam_notify: Arc<OutparamNotify>,
    out_state: H2OutgoingPumpState,
    req_method: String,
    response_status: u16,
    response_error: Option<String>,
    header_bytes_in: u64,
    bytes_out: u64,
}

impl DriveH2ExchangeFuture<'_> {
    fn incoming_error_response(&self) -> Option<(u16, &'static str)> {
        match self.incoming_error.as_ref()? {
            HttpErrorCode::HttpRequestBodySize(_) => Some((413, "Payload Too Large")),
            HttpErrorCode::HttpProtocolError
            | HttpErrorCode::HttpResponseIncomplete
            | HttpErrorCode::HttpResponseTrailerSectionSize(_) => Some((400, "Bad Request")),
            _ => None,
        }
    }

    fn start_error_response(&mut self, resp_sender: H2ResponseSender, status: u16, msg: String) {
        self.response_status = status;
        self.response_error = Some(msg.clone());
        let (pending, est_bytes) =
            send_h2_error_response_sync(resp_sender, &self.req_method, status, &msg);
        self.bytes_out = self.bytes_out.saturating_add(est_bytes);
        if let Some((sender, body)) = pending {
            self.out_state = H2OutgoingPumpState::BufferedBody {
                body_sender: Some(sender),
                remaining: body,
                offset: 0,
                trailers: None,
            };
        } else {
            self.out_state = H2OutgoingPumpState::Finished {
                write_failed: false,
            };
        }
    }

    fn try_begin_outgoing_response(&mut self, guest_done: bool) -> bool {
        let captured = self
            .response_slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if captured.is_none() && !guest_done {
            return false;
        }
        let H2OutgoingPumpState::WaitingForResponse { resp_sender } = &mut self.out_state else {
            return false;
        };
        let Some(resp_sender) = resp_sender.take() else {
            return false;
        };

        if let Some((status, msg)) = self.incoming_error_response() {
            if let Some(Ok(resp)) = captured {
                resp.stream_out.fail_closed(msg);
            }
            self.start_error_response(resp_sender, status, msg.to_owned());
            return true;
        }

        let Some(captured) = captured else {
            let msg = match &self.guest_result {
                Some(Err(e)) => format!("component error: {e}"),
                _ => "component error: component incoming-handler::handle returned without setting response-outparam".to_owned(),
            };
            self.start_error_response(resp_sender, 500, msg);
            return true;
        };

        let resp = match captured {
            Ok(r) => r,
            Err(err_msg) => {
                self.start_error_response(resp_sender, 500, format!("component error: {err_msg}"));
                return true;
            }
        };

        if !(200..=599).contains(&resp.status) {
            resp.stream_out.fail_closed("invalid HTTP response status");
            self.start_error_response(
                resp_sender,
                500,
                format!(
                    "invalid informational/final HTTP response status: {}",
                    resp.status
                ),
            );
            return true;
        }

        if resp.stream_out.is_aborted() || (guest_done && !resp.stream_out.is_finished()) {
            resp.stream_out.mark_aborted_if_unfinished();
            let msg = match &self.guest_result {
                Some(Err(e)) => format!("component error: {e}"),
                _ => "component error: outgoing-body dropped or handler returned without calling outgoing-body.finish".to_owned(),
            };
            self.start_error_response(resp_sender, 500, msg);
            return true;
        }

        let is_204 = resp.status == 204;
        let is_304 = resp.status == 304;
        let is_head = self.req_method == "HEAD";
        let no_body = is_head || is_204 || is_304;

        let mut h2_headers = match sanitize_wasi_headers_for_h2(&resp.headers, false, is_204) {
            Ok(h) => h,
            Err(msg) => {
                resp.stream_out.fail_closed(msg);
                self.start_error_response(resp_sender, 500, msg.to_owned());
                return true;
            }
        };
        let declared_cl = match parse_explicit_content_length_from_h2(&h2_headers) {
            Ok(cl) => cl,
            Err(msg) => {
                resp.stream_out.fail_closed(msg);
                self.start_error_response(resp_sender, 500, msg.to_owned());
                return true;
            }
        };

        // Fast buffered path: guest already finished the response body.
        if resp.stream_out.is_finished() {
            let (mut body, mut trailers) = resp.stream_out.take_all_buffered();
            if body.is_empty() && trailers.is_none() {
                let g = resp.body_buf.lock().unwrap_or_else(|e| e.into_inner());
                if !g.data.is_empty() || g.trailers.is_some() {
                    body = g.data.clone();
                    trailers = g.trailers.clone();
                }
            }
            if !no_body
                && let Some(expected) = declared_cl
                && body.len() as u64 != expected
            {
                self.start_error_response(
                    resp_sender,
                    500,
                    format!(
                        "response body length ({}) mismatched declared content-length ({expected})",
                        body.len()
                    ),
                );
                return true;
            }
            if is_head
                && !is_204
                && !is_304
                && !DriveExchangeFuture::has_explicit_valid_content_length(&resp.headers)
            {
                h2_headers.push(H2Header::new(
                    "content-length",
                    body.len().to_string().into_bytes(),
                ));
            }
            let h2_trailers = if no_body {
                None
            } else if let Some(tr) = trailers.filter(|t| !t.is_empty()) {
                match sanitize_wasi_trailers_for_h2(&tr) {
                    Ok(valid) => Some(valid),
                    Err(msg) => {
                        self.start_error_response(resp_sender, 500, msg.to_owned());
                        return true;
                    }
                }
            } else {
                None
            };
            let body_to_send = if no_body { Vec::new() } else { body };
            let end_stream = no_body || (body_to_send.is_empty() && h2_trailers.is_none());
            let head_bytes = h2_headers_byte_size(&h2_headers).saturating_add(16);
            match resp_sender.send_response(H2ResponseHead {
                status: resp.status,
                headers: h2_headers,
                end_stream,
            }) {
                Ok(sender) => {
                    self.response_status = resp.status;
                    self.bytes_out = self.bytes_out.saturating_add(head_bytes);
                    if end_stream {
                        let _ = sender.finish_sync(None);
                        self.out_state = H2OutgoingPumpState::Finished {
                            write_failed: false,
                        };
                    } else {
                        self.out_state = H2OutgoingPumpState::BufferedBody {
                            body_sender: Some(sender),
                            remaining: body_to_send,
                            offset: 0,
                            trailers: h2_trailers,
                        };
                    }
                }
                Err(e) => {
                    self.response_status = resp.status;
                    self.response_error = Some(e.to_string());
                    self.out_state = H2OutgoingPumpState::Finished { write_failed: true };
                }
            }
            return true;
        }

        // Live streaming path: commit HTTP/2 HEADERS immediately upon `response-outparam.set`!
        let head_bytes = h2_headers_byte_size(&h2_headers).saturating_add(16);
        match resp_sender.send_response(H2ResponseHead {
            status: resp.status,
            headers: h2_headers,
            end_stream: no_body,
        }) {
            Ok(sender) => {
                self.response_status = resp.status;
                self.bytes_out = self.bytes_out.saturating_add(head_bytes);
                self.out_state = H2OutgoingPumpState::Streaming {
                    body_sender: Some(sender),
                    stream_out: resp.stream_out,
                    no_body,
                    expected_content_length: if no_body { None } else { declared_cl },
                    pending_chunk: None,
                    body_bytes_queued: 0,
                    body_bytes_flushed: 0,
                };
            }
            Err(e) => {
                resp.stream_out.fail_closed(e.to_string());
                self.response_status = resp.status;
                self.response_error = Some(e.to_string());
                self.out_state = H2OutgoingPumpState::Finished { write_failed: true };
            }
        }
        true
    }

    fn step_outgoing_response(&mut self, guest_done: bool, cx: &Context<'_>) -> bool {
        let mut progressed = false;
        match &mut self.out_state {
            H2OutgoingPumpState::WaitingForResponse { .. }
            | H2OutgoingPumpState::Finished { .. } => {}
            H2OutgoingPumpState::BufferedBody {
                body_sender,
                remaining,
                offset,
                trailers,
            } => {
                while *offset < remaining.len() {
                    let Some(sender) = body_sender.as_mut() else {
                        break;
                    };
                    let end = (*offset + 16_384).min(remaining.len());
                    let slice = remaining[*offset..end].to_vec();
                    match sender.try_push_data_or_register(cx, slice) {
                        Ok(None) => {
                            let sent = end - *offset;
                            *offset = end;
                            self.bytes_out = self.bytes_out.saturating_add(sent as u64);
                            progressed = true;
                        }
                        Ok(Some(_)) => break,
                        Err(e) => {
                            self.response_error.get_or_insert_with(|| e.to_string());
                            self.out_state = H2OutgoingPumpState::Finished { write_failed: true };
                            return true;
                        }
                    }
                }
                if *offset >= remaining.len() {
                    let tr = trailers.take();
                    if let Some(ref tr_list) = tr {
                        self.bytes_out =
                            self.bytes_out.saturating_add(h2_headers_byte_size(tr_list));
                    }
                    let write_failed = if let Some(sender) = body_sender.take() {
                        if let Err(e) = sender.finish_sync(tr) {
                            self.response_error.get_or_insert_with(|| e.to_string());
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    self.out_state = H2OutgoingPumpState::Finished { write_failed };
                    return true;
                }
            }
            H2OutgoingPumpState::Streaming {
                body_sender,
                stream_out,
                no_body,
                expected_content_length,
                pending_chunk,
                body_bytes_queued,
                body_bytes_flushed,
            } => {
                if let Some(chunk) = pending_chunk.take()
                    && let Some(sender) = body_sender.as_mut()
                {
                    let len = chunk.len();
                    if let Some(expected) = *expected_content_length
                        && (*body_bytes_queued as u64).saturating_add(len as u64) > expected
                    {
                        let msg = format!(
                            "streaming response body exceeded declared content-length ({expected})"
                        );
                        stream_out.fail_closed(&msg);
                        if let Some(s) = body_sender.take() {
                            s.abort(H2ErrorCode::InternalError);
                        }
                        self.response_error.get_or_insert(msg);
                        self.out_state = H2OutgoingPumpState::Finished { write_failed: true };
                        return true;
                    }
                    match sender.try_push_data_or_register(cx, chunk) {
                        Ok(None) => {
                            *body_bytes_queued = body_bytes_queued.saturating_add(len);
                            self.bytes_out = self.bytes_out.saturating_add(len as u64);
                            progressed = true;
                        }
                        Ok(Some(ch)) => {
                            *pending_chunk = Some(ch);
                        }
                        Err(e) => {
                            stream_out.fail_closed(e.to_string());
                            self.response_error.get_or_insert_with(|| e.to_string());
                            self.out_state = H2OutgoingPumpState::Finished { write_failed: true };
                            return true;
                        }
                    }
                }

                while pending_chunk.is_none() {
                    let chunk = stream_out.drain_pending_chunk(16_384);
                    if chunk.is_empty() {
                        break;
                    }
                    let len = chunk.len();
                    if *no_body {
                        *body_bytes_queued = body_bytes_queued.saturating_add(len);
                        *body_bytes_flushed = *body_bytes_queued;
                        stream_out.mark_flushed_up_to(*body_bytes_flushed);
                        progressed = true;
                        continue;
                    }
                    if let Some(expected) = *expected_content_length
                        && (*body_bytes_queued as u64).saturating_add(len as u64) > expected
                    {
                        let msg = format!(
                            "streaming response body exceeded declared content-length ({expected})"
                        );
                        stream_out.fail_closed(&msg);
                        if let Some(s) = body_sender.take() {
                            s.abort(H2ErrorCode::InternalError);
                        }
                        self.response_error.get_or_insert(msg);
                        self.out_state = H2OutgoingPumpState::Finished { write_failed: true };
                        return true;
                    }
                    if let Some(sender) = body_sender.as_mut() {
                        match sender.try_push_data_or_register(cx, chunk) {
                            Ok(None) => {
                                *body_bytes_queued = body_bytes_queued.saturating_add(len);
                                self.bytes_out = self.bytes_out.saturating_add(len as u64);
                                progressed = true;
                            }
                            Ok(Some(ch)) => {
                                *pending_chunk = Some(ch);
                                break;
                            }
                            Err(e) => {
                                stream_out.fail_closed(e.to_string());
                                self.response_error.get_or_insert_with(|| e.to_string());
                                self.out_state =
                                    H2OutgoingPumpState::Finished { write_failed: true };
                                return true;
                            }
                        }
                    }
                }

                if pending_chunk.is_none()
                    && !*no_body
                    && *body_bytes_flushed < *body_bytes_queued
                    && let Some(sender) = body_sender.as_mut()
                {
                    match sender.poll_flushed(cx) {
                        Poll::Ready(Ok(())) => {
                            *body_bytes_flushed = *body_bytes_queued;
                            stream_out.mark_flushed_up_to(*body_bytes_flushed);
                            progressed = true;
                        }
                        Poll::Ready(Err(e)) => {
                            stream_out.fail_closed(e.to_string());
                            self.response_error.get_or_insert_with(|| e.to_string());
                            self.out_state = H2OutgoingPumpState::Finished { write_failed: true };
                            return true;
                        }
                        Poll::Pending => {}
                    }
                }

                if !stream_out.is_finished() && (stream_out.is_aborted() || guest_done) {
                    stream_out.mark_aborted_if_unfinished();
                    if let Some(sender) = body_sender.take() {
                        sender.abort(H2ErrorCode::InternalError);
                    }
                    self.response_error.get_or_insert_with(|| {
                        "outgoing-body aborted before calling finish".to_owned()
                    });
                    self.out_state = H2OutgoingPumpState::Finished { write_failed: true };
                    return true;
                }

                if pending_chunk.is_none()
                    && stream_out.pending_is_empty()
                    && stream_out.is_finished()
                {
                    if *no_body {
                        if let Some(sender) = body_sender.take() {
                            let _ = sender.finish_sync(None);
                        }
                        self.out_state = H2OutgoingPumpState::Finished {
                            write_failed: false,
                        };
                        return true;
                    }
                    if let Some(expected) = *expected_content_length
                        && (*body_bytes_queued as u64) != expected
                    {
                        let msg = format!(
                            "streaming response body length ({}) mismatched declared content-length ({expected})",
                            *body_bytes_queued
                        );
                        if let Some(sender) = body_sender.take() {
                            sender.abort(H2ErrorCode::InternalError);
                        }
                        self.response_error.get_or_insert(msg);
                        self.out_state = H2OutgoingPumpState::Finished { write_failed: true };
                        return true;
                    }
                    let trailers = match stream_out.take_trailers().filter(|t| !t.is_empty()) {
                        Some(tr) => match sanitize_wasi_trailers_for_h2(&tr) {
                            Ok(valid) => {
                                self.bytes_out =
                                    self.bytes_out.saturating_add(h2_headers_byte_size(&valid));
                                Some(valid)
                            }
                            Err(msg) => {
                                if let Some(sender) = body_sender.take() {
                                    sender.abort(H2ErrorCode::InternalError);
                                }
                                self.response_error.get_or_insert_with(|| msg.to_owned());
                                self.out_state =
                                    H2OutgoingPumpState::Finished { write_failed: true };
                                return true;
                            }
                        },
                        None => None,
                    };
                    let write_failed = if let Some(sender) = body_sender.take() {
                        if let Err(e) = sender.finish_sync(trailers) {
                            self.response_error.get_or_insert_with(|| e.to_string());
                            true
                        } else {
                            false
                        }
                    } else {
                        false
                    };
                    self.out_state = H2OutgoingPumpState::Finished { write_failed };
                    return true;
                }
            }
        }
        progressed
    }
}

impl Future for DriveH2ExchangeFuture<'_> {
    type Output = H2ExchangeOutcome;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();

        if let Some(inc) = &this.incoming_state {
            inc.set_pump_waker(cx.waker());
        }
        this.outparam_notify.set_waker(cx.waker());

        loop {
            let mut made_progress = false;

            if !this.incoming_pump.is_done()
                && let Some(inc) = &this.incoming_state
            {
                match this.incoming_pump.poll_into_state(inc, cx) {
                    H2IncomingPumpStep::Progress | H2IncomingPumpStep::Done => {
                        made_progress = true;
                    }
                    H2IncomingPumpStep::Failed(err) => {
                        this.incoming_error = Some(err);
                        made_progress = true;
                    }
                    H2IncomingPumpStep::Backpressured | H2IncomingPumpStep::Pending => {}
                }
            }

            if let Some(mut gf) = this.guest_fut.take() {
                match gf.as_mut().poll(cx) {
                    Poll::Ready(res) => {
                        this.guest_result = Some(res);
                        made_progress = true;
                    }
                    Poll::Pending => {
                        this.guest_fut = Some(gf);
                    }
                }
            }

            let guest_done = this.guest_fut.is_none();
            if matches!(
                this.out_state,
                H2OutgoingPumpState::WaitingForResponse { .. }
            ) && this.try_begin_outgoing_response(guest_done)
            {
                made_progress = true;
            }

            if this.step_outgoing_response(guest_done, cx) {
                made_progress = true;
            }

            let out_done = matches!(this.out_state, H2OutgoingPumpState::Finished { .. });
            if guest_done && out_done {
                let write_failed = matches!(
                    this.out_state,
                    H2OutgoingPumpState::Finished { write_failed: true }
                );
                let mut error = this.response_error.take();
                if error.is_none()
                    && let Some(Err(ref e)) = this.guest_result
                {
                    error = Some(e.to_string());
                }
                if error.is_none() && write_failed {
                    error = Some("HTTP/2 response transmission failed".to_owned());
                }
                return Poll::Ready(H2ExchangeOutcome {
                    status: this.response_status,
                    bytes_in: this
                        .header_bytes_in
                        .saturating_add(this.incoming_pump.bytes_in),
                    bytes_out: this.bytes_out,
                    error,
                });
            }

            if !made_progress {
                return Poll::Pending;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn drive_h2_connection_async<F>(
    engine: &Engine,
    instance_pre: &NativeComponentInstancePre<WasiHostCtx>,
    transport: H2Transport,
    initial_bytes: Vec<u8>,
    config: &HttpServerConfig,
    make_ctx: &F,
    ctrl: Rc<ServerControl>,
    epoch_ticker: Option<&ServerEpochTicker>,
) where
    F: Fn() -> Result<WasiHostCtx>,
{
    let is_tls = transport.is_tls();
    let h2_cfg = h2_server_config_from(config);
    let h2_conn = H2ServerConn::with_initial_bytes(transport, h2_cfg, initial_bytes);
    let h2_shutdown = h2_conn.shutdown_handle();
    let worker_id = ctrl.worker_idx;

    let ctrl_ref = &ctrl;
    let serve_fut = h2_conn.serve(|req_head, req_body, mut resp_sender| {
        let started_at = Instant::now();
        let (claimed, reached_cap) = ctrl_ref.try_claim_request();
        if reached_cap {
            h2_shutdown.initiate_graceful_shutdown();
        }
        let metrics_guard = claimed.then(|| {
            RequestMetricsGuard::new(
                config,
                req_head.method.clone(),
                req_head.path.clone(),
                started_at,
                "HTTP/2",
                worker_id,
                0,
            )
        });
        async move {
            let Some(mut metrics_guard) = metrics_guard else {
                resp_sender.reset(H2ErrorCode::RefusedStream);
                return;
            };

            let raw_method = req_head.method.clone();
            let parsed = match h2_request_head_to_wasi(
                req_head,
                is_tls,
                config.wasi_config.max_http_headers,
                config.wasi_config.max_http_header_bytes,
                config.wasi_config.max_http_body_bytes,
            ) {
                Ok(p) => p,
                Err(rej) => {
                    let bytes_out =
                        send_h2_error_response(resp_sender, &raw_method, rej.status, rej.message)
                            .await;
                    metrics_guard.finish(rej.status, 0, bytes_out, Some(rej.message.to_owned()));
                    return;
                }
            };

            let req_method = parsed.method.clone();
            let req_path = parsed.path_with_query.clone();
            let header_bytes_in = parsed.header_bytes_in;
            metrics_guard.set_request_info(req_method.clone(), req_path, header_bytes_in);

            // RFC 9110 §10.1.1: after validating request head and size limits, emit `100 Continue`
            // so clients awaiting the interim response proceed with sending request DATA.
            if parsed.expect_100_continue {
                let _ = resp_sender.send_informational(100, Vec::new());
            }

            let (body_source, incoming_state, incoming_pump) = if parsed.end_stream {
                drop(req_body);
                (
                    IncomingBodySource::Buffered {
                        data: Vec::new(),
                        trailers: None,
                    },
                    None,
                    H2IncomingPump::new(
                        None,
                        config.wasi_config.max_http_body_bytes,
                        config.wasi_config.max_http_headers,
                        config.wasi_config.max_http_header_bytes,
                    ),
                )
            } else {
                let state = StreamingIncomingBodyState::new();
                (
                    IncomingBodySource::Streaming(Arc::clone(&state)),
                    Some(state),
                    H2IncomingPump::new(
                        Some(req_body),
                        config.wasi_config.max_http_body_bytes,
                        config.wasi_config.max_http_headers,
                        config.wasi_config.max_http_header_bytes,
                    ),
                )
            };

            let ctx = match make_ctx() {
                Ok(c) => c,
                Err(e) => {
                    let msg = format!("component error: {e}");
                    let bytes_out =
                        send_h2_error_response(resp_sender, &req_method, 500, &msg).await;
                    metrics_guard.finish(500, header_bytes_in, bytes_out, Some(msg));
                    return;
                }
            };
            let mut store = match Store::try_new(engine, ctx) {
                Ok(s) => s,
                Err(e) => {
                    let msg = format!("store allocation error: {e}");
                    let bytes_out =
                        send_h2_error_response(resp_sender, &req_method, 500, &msg).await;
                    metrics_guard.finish(500, header_bytes_in, bytes_out, Some(msg));
                    return;
                }
            };
            if let Some(fuel) = config.max_fuel
                && let Err(e) = store.set_fuel(fuel)
            {
                let msg = format!("fuel configuration error: {e}");
                let bytes_out = send_h2_error_response(resp_sender, &req_method, 500, &msg).await;
                metrics_guard.finish(500, header_bytes_in, bytes_out, Some(msg));
                return;
            }
            let _shutdown_store_guard = ctrl_ref.register_active_store(store.interrupt_handle());
            let epoch_guard = epoch_ticker.map(|ticker| ticker.arm_store(&mut store));
            let epoch_deadline = epoch_guard.as_ref().map(EpochRequestGuard::deadline);

            let inst = match instance_pre.instantiate(&mut store) {
                Ok(i) => i,
                Err(e) => {
                    let msg = format!("component error: {e}");
                    let bytes_out =
                        send_h2_error_response(resp_sender, &req_method, 500, &msg).await;
                    metrics_guard.finish(500, header_bytes_in, bytes_out, Some(msg));
                    return;
                }
            };

            let outparam_notify = OutparamNotify::new();
            let (req_h, out_h, slot) = match prepare_incoming_handler_call_with_body_source(
                &inst,
                parsed.method,
                parsed.scheme,
                parsed.authority,
                parsed.path_with_query,
                parsed.headers,
                body_source,
                config.wasi_config.max_http_headers,
                config.wasi_config.max_http_header_bytes,
                Some(Arc::clone(&outparam_notify)),
            ) {
                Ok(triple) => triple,
                Err(e) => {
                    let msg = format!("component error: {e}");
                    let bytes_out =
                        send_h2_error_response(resp_sender, &req_method, 500, &msg).await;
                    metrics_guard.finish(500, header_bytes_in, bytes_out, Some(msg));
                    return;
                }
            };

            let outcome = {
                let guest_fut = Box::pin(EpochTimeoutFuture::new(
                    async {
                        inst.call_interface_async(
                            &mut store,
                            WASI_HTTP_INCOMING_HANDLER,
                            "handle",
                            &[ComponentVal::Own(req_h), ComponentVal::Own(out_h)],
                        )
                        .await
                        .map(|_| ())
                    },
                    epoch_deadline,
                ));
                DriveH2ExchangeFuture {
                    guest_fut: Some(guest_fut),
                    guest_result: None,
                    incoming_pump,
                    incoming_state,
                    incoming_error: None,
                    response_slot: slot,
                    outparam_notify,
                    out_state: H2OutgoingPumpState::WaitingForResponse {
                        resp_sender: Some(resp_sender),
                    },
                    req_method: req_method.clone(),
                    response_status: 500,
                    response_error: None,
                    header_bytes_in,
                    bytes_out: 0,
                }
                .await
            };

            drop(epoch_guard);
            drop(_shutdown_store_guard);

            metrics_guard.finish(
                outcome.status,
                outcome.bytes_in,
                outcome.bytes_out,
                outcome.error,
            );
        }
    });

    let _ = DriveH2WithShutdownFuture::new(serve_fut, h2_shutdown.clone(), &ctrl).await;
}

#[allow(clippy::too_many_arguments)]
async fn drive_http_connection_async<F>(
    engine: &Engine,
    instance_pre: &NativeComponentInstancePre<WasiHostCtx>,
    stream: TcpStream,
    config: &HttpServerConfig,
    tls_cfg: Option<&SharedTlsServerConfig>,
    make_ctx: &F,
    ctrl: Rc<ServerControl>,
    epoch_ticker: Option<&ServerEpochTicker>,
) where
    F: Fn() -> Result<WasiHostCtx>,
{
    #[cfg(feature = "tls")]
    let mut conn = if let Some(tls) = tls_cfg {
        let Ok(mut tls_conn) = AsyncServerConn::new_tls(stream, tls) else {
            return;
        };
        if tls_conn
            .handshake_tls(config.read_timeout, &ctrl)
            .await
            .is_err()
        {
            return;
        }
        if config.enable_http2 && tls_conn.negotiated_alpn() == Some(b"h2".as_slice()) {
            let Ok((h2_transport, initial_bytes)) = tls_conn.into_h2_tls_transport() else {
                return;
            };
            drive_h2_connection_async(
                engine,
                instance_pre,
                h2_transport,
                initial_bytes,
                config,
                make_ctx,
                ctrl,
                epoch_ticker,
            )
            .await;
            return;
        }
        tls_conn
    } else {
        let mut plain = AsyncServerConn::new_plain(stream);
        if config.enable_http2 {
            match plain.sniff_h2c_preface(config.read_timeout, &ctrl).await {
                PlaintextSniffResult::H2c => {
                    let Ok((h2_transport, initial_bytes)) = plain.into_h2_plain_transport() else {
                        return;
                    };
                    drive_h2_connection_async(
                        engine,
                        instance_pre,
                        h2_transport,
                        initial_bytes,
                        config,
                        make_ctx,
                        ctrl,
                        epoch_ticker,
                    )
                    .await;
                    return;
                }
                PlaintextSniffResult::ClosedCleanly => return,
                PlaintextSniffResult::Http1 => {}
            }
        }
        plain
    };
    #[cfg(not(feature = "tls"))]
    let mut conn = {
        let _ = tls_cfg;
        let mut plain = AsyncServerConn::new_plain(stream);
        if config.enable_http2 {
            match plain.sniff_h2c_preface(config.read_timeout, &ctrl).await {
                PlaintextSniffResult::H2c => {
                    let Ok((h2_transport, initial_bytes)) = plain.into_h2_plain_transport() else {
                        return;
                    };
                    drive_h2_connection_async(
                        engine,
                        instance_pre,
                        h2_transport,
                        initial_bytes,
                        config,
                        make_ctx,
                        ctrl,
                        epoch_ticker,
                    )
                    .await;
                    return;
                }
                PlaintextSniffResult::ClosedCleanly => return,
                PlaintextSniffResult::Http1 => {}
            }
        }
        plain
    };

    let max_per_conn = config.max_requests_per_connection.max(1);
    let mut reqs_on_conn = 0usize;
    let mut abort_close = false;
    let worker_id = ctrl.worker_idx;

    loop {
        if ctrl.is_shutdown() || (ctrl.should_stop_accepting() && conn.available().is_empty()) {
            break;
        }
        let conn_in_before = conn.bytes_consumed();
        let conn_out_before = conn.bytes_written();
        let outcome = conn
            .read_next_request_head(
                reqs_on_conn > 0,
                config.keep_alive_timeout,
                config.read_timeout,
                config.write_timeout,
                config.wasi_config.max_http_headers,
                config.wasi_config.max_http_header_bytes,
                config.wasi_config.max_http_body_bytes,
                &ctrl,
            )
            .await;

        let head = match outcome {
            ReadRequestHeadOutcome::ClosedCleanly => break,
            ReadRequestHeadOutcome::Malformed(method, started_at) => {
                let (claimed, _) = ctrl.try_claim_request();
                if claimed {
                    let wire: &[u8] = if method.as_deref() == Some("HEAD") {
                        b"HTTP/1.1 400 Bad Request\r\ncontent-length: 11\r\nconnection: close\r\n\r\n"
                    } else {
                        b"HTTP/1.1 400 Bad Request\r\ncontent-length: 11\r\nconnection: close\r\n\r\nBad Request"
                    };
                    if conn.write_all(wire, config.write_timeout).await.is_err() {
                        abort_close = true;
                    }
                    emit_request_metrics(
                        config,
                        method.unwrap_or_else(|| "UNKNOWN".to_owned()),
                        String::new(),
                        400,
                        started_at,
                        conn.bytes_consumed().saturating_sub(conn_in_before),
                        conn.bytes_written().saturating_sub(conn_out_before),
                        false,
                        worker_id,
                        Some("malformed HTTP request".to_owned()),
                    );
                }
                break;
            }
            ReadRequestHeadOutcome::ExpectationFailed(method, started_at) => {
                let (claimed, _) = ctrl.try_claim_request();
                if claimed {
                    let wire: &[u8] = if method == "HEAD" {
                        b"HTTP/1.1 417 Expectation Failed\r\ncontent-length: 18\r\nconnection: close\r\n\r\n"
                    } else {
                        b"HTTP/1.1 417 Expectation Failed\r\ncontent-length: 18\r\nconnection: close\r\n\r\nExpectation Failed"
                    };
                    if conn.write_all(wire, config.write_timeout).await.is_err() {
                        abort_close = true;
                    }
                    emit_request_metrics(
                        config,
                        method,
                        String::new(),
                        417,
                        started_at,
                        conn.bytes_consumed().saturating_sub(conn_in_before),
                        conn.bytes_written().saturating_sub(conn_out_before),
                        false,
                        worker_id,
                        Some("expectation failed".to_owned()),
                    );
                }
                break;
            }
            ReadRequestHeadOutcome::Head(h) => h,
        };

        let (claimed, reached_cap) = ctrl.try_claim_request();
        if !claimed {
            break;
        }

        reqs_on_conn += 1;
        let initial_keep_alive = head.client_keep_alive
            && !head.is_http_1_0
            && !reached_cap
            && !ctrl.is_shutdown()
            && reqs_on_conn < max_per_conn;

        let incoming_decoder = IncomingBodyDecoder::from_framing(
            head.framing,
            config.wasi_config.max_http_body_bytes,
            config.wasi_config.max_http_headers,
            config.wasi_config.max_http_header_bytes,
        );
        let (body_source, incoming_state) = if incoming_decoder.is_done() {
            (
                IncomingBodySource::Buffered {
                    data: Vec::new(),
                    trailers: None,
                },
                None,
            )
        } else {
            let state = StreamingIncomingBodyState::new();
            (
                IncomingBodySource::Streaming(Arc::clone(&state)),
                Some(state),
            )
        };

        let req_method = head.method.clone();
        let req_path = head.path_with_query.clone();
        let req_started_at = head.started_at;
        let req_is_http_1_0 = head.is_http_1_0;
        let req_proto = if req_is_http_1_0 {
            "HTTP/1.0"
        } else {
            "HTTP/1.1"
        };
        let metrics_guard = RequestMetricsGuard::new(
            config,
            req_method.clone(),
            req_path.clone(),
            req_started_at,
            req_proto,
            worker_id,
            conn.bytes_consumed().saturating_sub(conn_in_before),
        );

        let ctx = match make_ctx() {
            Ok(c) => c,
            Err(e) => {
                let msg = format!("component error: {e}");
                let wire = serialize_error_response(&req_method, 500, &msg);
                if conn.write_all(&wire, config.write_timeout).await.is_err() {
                    abort_close = true;
                }
                metrics_guard.finish(
                    500,
                    conn.bytes_consumed().saturating_sub(conn_in_before),
                    conn.bytes_written().saturating_sub(conn_out_before),
                    Some(msg),
                );
                break;
            }
        };
        let mut store = match Store::try_new(engine, ctx) {
            Ok(s) => s,
            Err(e) => {
                let msg = format!("store allocation error: {e}");
                let wire = serialize_error_response(&req_method, 500, &msg);
                if conn.write_all(&wire, config.write_timeout).await.is_err() {
                    abort_close = true;
                }
                metrics_guard.finish(
                    500,
                    conn.bytes_consumed().saturating_sub(conn_in_before),
                    conn.bytes_written().saturating_sub(conn_out_before),
                    Some(msg),
                );
                break;
            }
        };
        if let Some(fuel) = config.max_fuel
            && let Err(e) = store.set_fuel(fuel)
        {
            let msg = format!("fuel configuration error: {e}");
            let wire = serialize_error_response(&req_method, 500, &msg);
            if conn.write_all(&wire, config.write_timeout).await.is_err() {
                abort_close = true;
            }
            metrics_guard.finish(
                500,
                conn.bytes_consumed().saturating_sub(conn_in_before),
                conn.bytes_written().saturating_sub(conn_out_before),
                Some(msg),
            );
            break;
        }
        let _shutdown_store_guard = ctrl.register_active_store(store.interrupt_handle());
        let epoch_guard = epoch_ticker.map(|ticker| ticker.arm_store(&mut store));
        let epoch_deadline = epoch_guard.as_ref().map(EpochRequestGuard::deadline);

        let inst = match instance_pre.instantiate(&mut store) {
            Ok(i) => i,
            Err(e) => {
                let msg = format!("component error: {e}");
                let wire = serialize_error_response(&req_method, 500, &msg);
                if conn.write_all(&wire, config.write_timeout).await.is_err() {
                    abort_close = true;
                }
                metrics_guard.finish(
                    500,
                    conn.bytes_consumed().saturating_sub(conn_in_before),
                    conn.bytes_written().saturating_sub(conn_out_before),
                    Some(msg),
                );
                break;
            }
        };

        let outparam_notify = OutparamNotify::new();
        let (req_h, out_h, slot) = match prepare_incoming_handler_call_with_body_source(
            &inst,
            head.method,
            head.scheme,
            head.authority,
            head.path_with_query,
            head.headers,
            body_source,
            config.wasi_config.max_http_headers,
            config.wasi_config.max_http_header_bytes,
            Some(Arc::clone(&outparam_notify)),
        ) {
            Ok(triple) => triple,
            Err(e) => {
                let msg = format!("component error: {e}");
                let wire = serialize_error_response(&req_method, 500, &msg);
                if conn.write_all(&wire, config.write_timeout).await.is_err() {
                    abort_close = true;
                }
                metrics_guard.finish(
                    500,
                    conn.bytes_consumed().saturating_sub(conn_in_before),
                    conn.bytes_written().saturating_sub(conn_out_before),
                    Some(msg),
                );
                break;
            }
        };

        let mut exchange = {
            let guest_fut = Box::pin(EpochTimeoutFuture::new(
                async {
                    inst.call_interface_async(
                        &mut store,
                        WASI_HTTP_INCOMING_HANDLER,
                        "handle",
                        &[ComponentVal::Own(req_h), ComponentVal::Own(out_h)],
                    )
                    .await
                    .map(|_| ())
                },
                epoch_deadline,
            ));
            DriveExchangeFuture {
                conn: &mut conn,
                guest_fut: Some(guest_fut),
                guest_result: None,
                incoming_decoder,
                incoming_state,
                incoming_read_deadline: head.read_deadline,
                incoming_backpressured_since: None,
                incoming_error: None,
                response_slot: slot,
                outparam_notify,
                out_state: OutgoingPumpState::WaitingForResponse,
                keep_alive: initial_keep_alive,
                req_method: req_method.clone(),
                is_http_1_0: req_is_http_1_0,
                write_timeout: config.write_timeout,
                response_status: 500,
                response_error: None,
                io_guard: None,
                timer: TimerRegistration::new(),
            }
            .await
        };

        drop(epoch_guard);
        drop(_shutdown_store_guard);

        let mut drain_failed = false;
        if !exchange.write_failed && exchange.keep_alive && !exchange.remaining_decoder.is_done() {
            let drained = AsyncDrainIncomingBodyFuture {
                conn: &mut conn,
                decoder: &mut exchange.remaining_decoder,
                remaining_budget: MAX_UNCONSUMED_DRAIN_BYTES,
                deadline: Instant::now() + config.read_timeout.min(Duration::from_millis(250)),
                io_guard: None,
                timer: TimerRegistration::new(),
            }
            .await;
            if !drained {
                drain_failed = true;
            }
        }

        metrics_guard.finish(
            exchange.status,
            conn.bytes_consumed().saturating_sub(conn_in_before),
            conn.bytes_written().saturating_sub(conn_out_before),
            exchange.error,
        );

        if exchange.write_failed {
            abort_close = true;
            break;
        }
        if !exchange.keep_alive || drain_failed {
            break;
        }
    }

    if !abort_close {
        conn.graceful_close(config.write_timeout).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_crlf_injection_and_conflicting_framing_headers() {
        assert!(!is_valid_http_header_name("X-Bad\r\nInjected"));
        assert!(!is_valid_http_header_value(b"ok\r\nEvil: 1"));
        assert!(!is_valid_http_header_value(b"null\0byte"));

        // Conflicting Content-Length + Transfer-Encoding must be rejected.
        let smuggling =
            b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n";
        assert!(parse_http1_response(&smuggling[..], false, 256, 65536, 1024).is_err());

        // Mismatched duplicate Content-Length must be rejected.
        let dup_cl = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nContent-Length: 6\r\n\r\nhello";
        assert!(parse_http1_response(&dup_cl[..], false, 256, 65536, 1024).is_err());

        // Valid chunked response with trailer decodes cleanly.
        let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\nX-Check: yes\r\n\r\n";
        let (resp, trailers) = parse_http1_response(&chunked[..], false, 256, 65536, 1024).unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"hello world");
        assert_eq!(
            trailers,
            Some(vec![("x-check".to_owned(), b"yes".to_vec())])
        );
    }

    #[test]
    fn enforces_header_count_header_bytes_and_body_size_caps() {
        let mut raw = b"HTTP/1.1 200 OK\r\n".to_vec();
        for i in 0..10 {
            raw.extend_from_slice(format!("X-H-{i}: v\r\n").as_bytes());
        }
        raw.extend_from_slice(b"Content-Length: 0\r\n\r\n");
        // Cap of 5 headers rejects 11 headers.
        assert!(parse_http1_response(&raw[..], false, 5, 65536, 1024).is_err());
        // Cap of 32 header bytes rejects larger header block.
        assert!(parse_http1_response(&raw[..], false, 256, 32, 1024).is_err());

        // Oversized Content-Length rejected before allocating body.
        let big = b"HTTP/1.1 200 OK\r\nContent-Length: 999999999\r\n\r\n";
        assert!(parse_http1_response(&big[..], false, 256, 65536, 1024).is_err());
    }

    #[test]
    fn http_error_code_matches_published_wasi_http_0_2_0_wit_exactly() {
        let ValType::Variant(cases) = http_error_code_type() else {
            panic!("expected variant");
        };
        let expected: &[(&str, Option<ValType>)] = &[
            ("DNS-timeout", None),
            ("DNS-error", Some(dns_error_payload_type())),
            ("destination-not-found", None),
            ("destination-unavailable", None),
            ("destination-IP-prohibited", None),
            ("destination-IP-unroutable", None),
            ("connection-refused", None),
            ("connection-terminated", None),
            ("connection-timeout", None),
            ("connection-read-timeout", None),
            ("connection-write-timeout", None),
            ("connection-limit-reached", None),
            ("TLS-protocol-error", None),
            ("TLS-certificate-error", None),
            ("TLS-alert-received", Some(tls_alert_payload_type())),
            ("HTTP-request-denied", None),
            ("HTTP-request-length-required", None),
            (
                "HTTP-request-body-size",
                Some(ValType::option(ValType::U64)),
            ),
            ("HTTP-request-method-invalid", None),
            ("HTTP-request-URI-invalid", None),
            ("HTTP-request-URI-too-long", None),
            (
                "HTTP-request-header-section-size",
                Some(ValType::option(ValType::U32)),
            ),
            (
                "HTTP-request-header-size",
                Some(ValType::option(field_size_payload_type())),
            ),
            (
                "HTTP-request-trailer-section-size",
                Some(ValType::option(ValType::U32)),
            ),
            ("HTTP-request-trailer-size", Some(field_size_payload_type())),
            ("HTTP-response-incomplete", None),
            (
                "HTTP-response-header-section-size",
                Some(ValType::option(ValType::U32)),
            ),
            ("HTTP-response-header-size", Some(field_size_payload_type())),
            (
                "HTTP-response-body-size",
                Some(ValType::option(ValType::U64)),
            ),
            (
                "HTTP-response-trailer-section-size",
                Some(ValType::option(ValType::U32)),
            ),
            (
                "HTTP-response-trailer-size",
                Some(field_size_payload_type()),
            ),
            (
                "HTTP-response-transfer-coding",
                Some(ValType::option(ValType::String)),
            ),
            (
                "HTTP-response-content-coding",
                Some(ValType::option(ValType::String)),
            ),
            ("HTTP-response-timeout", None),
            ("HTTP-upgrade-failed", None),
            ("HTTP-protocol-error", None),
            ("loop-detected", None),
            ("configuration-error", None),
            ("internal-error", Some(ValType::option(ValType::String))),
        ];
        assert_eq!(cases.len(), 39);
        assert_eq!(expected.len(), 39);
        for (idx, (case, (exp_name, exp_ty))) in cases.iter().zip(expected.iter()).enumerate() {
            assert_eq!(case.name, *exp_name, "case {idx} name mismatch");
            assert_eq!(
                case.ty, *exp_ty,
                "case {idx} ({exp_name}) payload type mismatch"
            );
        }

        // Verify `HttpErrorCode::to_val()` discriminants align with the exact 0..=38 table.
        let sample_codes: &[(HttpErrorCode, u32, &str)] = &[
            (HttpErrorCode::DnsTimeout, 0, "DNS-timeout"),
            (
                HttpErrorCode::ConnectionWriteTimeout,
                10,
                "connection-write-timeout",
            ),
            (HttpErrorCode::TlsProtocolError, 12, "TLS-protocol-error"),
            (
                HttpErrorCode::TlsCertificateError,
                13,
                "TLS-certificate-error",
            ),
            (
                HttpErrorCode::TlsAlertReceived {
                    alert_id: Some(40),
                    alert_message: Some("HandshakeFailure".into()),
                },
                14,
                "TLS-alert-received",
            ),
            (HttpErrorCode::HttpRequestDenied, 15, "HTTP-request-denied"),
            (
                HttpErrorCode::HttpRequestBodySize(Some(1)),
                17,
                "HTTP-request-body-size",
            ),
            (
                HttpErrorCode::HttpRequestMethodInvalid,
                18,
                "HTTP-request-method-invalid",
            ),
            (
                HttpErrorCode::HttpRequestUriInvalid,
                19,
                "HTTP-request-URI-invalid",
            ),
            (
                HttpErrorCode::HttpRequestUriTooLong,
                20,
                "HTTP-request-URI-too-long",
            ),
            (
                HttpErrorCode::HttpResponseIncomplete,
                25,
                "HTTP-response-incomplete",
            ),
            (
                HttpErrorCode::HttpResponseHeaderSectionSize(Some(64)),
                26,
                "HTTP-response-header-section-size",
            ),
            (
                HttpErrorCode::HttpResponseBodySize(Some(99)),
                28,
                "HTTP-response-body-size",
            ),
            (
                HttpErrorCode::HttpResponseTrailerSectionSize(Some(32)),
                29,
                "HTTP-response-trailer-section-size",
            ),
            (
                HttpErrorCode::HttpResponseTransferCoding(Some("br".into())),
                31,
                "HTTP-response-transfer-coding",
            ),
            (
                HttpErrorCode::HttpResponseTimeout,
                33,
                "HTTP-response-timeout",
            ),
            (HttpErrorCode::HttpUpgradeFailed, 34, "HTTP-upgrade-failed"),
            (HttpErrorCode::HttpProtocolError, 35, "HTTP-protocol-error"),
            (
                HttpErrorCode::InternalError(Some("boom".into())),
                38,
                "internal-error",
            ),
        ];
        for (code, exp_disc, exp_name) in sample_codes {
            let ComponentVal::Variant {
                discriminant, name, ..
            } = code.to_val()
            else {
                panic!("expected variant");
            };
            assert_eq!(discriminant, *exp_disc);
            assert_eq!(name, *exp_name);
            assert_eq!(cases[*exp_disc as usize].name, *exp_name);
        }
    }

    #[test]
    fn skips_1xx_informational_heads_and_rejects_101() {
        let raw = b"HTTP/1.1 103 Early Hints\r\nLink: </a.css>\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok";
        let (resp, trailers) = parse_http1_response(&raw[..], false, 256, 65536, 1024).unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"ok");
        assert!(trailers.is_none());

        let upgrade = b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n";
        let err = parse_http1_response(&upgrade[..], false, 256, 65536, 1024).unwrap_err();
        assert!(matches!(err, HttpErrorCode::HttpUpgradeFailed));
    }

    #[test]
    fn enforces_rfc9110_no_body_framing_and_host_header_rules() {
        // 204 must not emit Content-Length, Transfer-Encoding, or body bytes.
        let r204 = HttpResponse {
            status: 204,
            headers: vec![("x-test".into(), b"1".to_vec())],
            body: b"ignored".to_vec(),
        };
        let wire204 = serialize_http1_response("GET", &r204, None).unwrap();
        let text204 = String::from_utf8(wire204).unwrap();
        assert!(text204.starts_with("HTTP/1.1 204 No Content\r\n"));
        assert!(!text204.to_ascii_lowercase().contains("content-length"));
        assert!(!text204.to_ascii_lowercase().contains("transfer-encoding"));
        assert!(text204.ends_with("\r\n\r\n"));

        // HEAD must not emit body bytes.
        let rhead = HttpResponse {
            status: 200,
            headers: vec![],
            body: b"hello".to_vec(),
        };
        let wire_head = serialize_http1_response("HEAD", &rhead, None).unwrap();
        let text_head = String::from_utf8(wire_head).unwrap();
        assert!(text_head.contains("content-length: 5\r\n"));
        assert!(text_head.ends_with("\r\n\r\n"));

        // 304 must not emit body bytes or synthesized Content-Length.
        let r304 = HttpResponse {
            status: 304,
            headers: vec![],
            body: b"ignored".to_vec(),
        };
        let wire304 = serialize_http1_response("GET", &r304, None).unwrap();
        let text304 = String::from_utf8(wire304).unwrap();
        assert!(!text304.to_ascii_lowercase().contains("content-length"));
        assert!(text304.ends_with("\r\n\r\n"));

        // Missing or duplicate Host header on HTTP/1.1 must be rejected.
        let missing_host = b"GET / HTTP/1.1\r\nUser-Agent: test\r\n\r\n";
        assert!(parse_http1_request(&missing_host[..], 256, 65536, 1024).is_err());

        let dup_host = b"GET / HTTP/1.1\r\nHost: a.local\r\nHost: b.local\r\n\r\n";
        assert!(parse_http1_request(&dup_host[..], 256, 65536, 1024).is_err());

        // Chunked request trailers are preserved.
        let req_chunked = b"POST /tr HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n4\r\ndata\r\n0\r\nX-Req-Trailer: ok\r\n\r\n";
        let (req, tr) = parse_http1_request(&req_chunked[..], 256, 65536, 1024).unwrap();
        assert_eq!(req.body, b"data");
        assert_eq!(tr, Some(vec![("x-req-trailer".to_owned(), b"ok".to_vec())]));
    }

    #[test]
    fn http_method_matching_is_strictly_case_sensitive() {
        for m in ["GET", "HEAD", "OPTIONS", "PUT", "DELETE", "TRACE"] {
            assert!(is_idempotent_http_method(m), "expected {m} idempotent");
        }
        for m in [
            "get", "Get", "head", "Head", "put", "delete", "options", "trace", "POST", "PATCH",
            "CONNECT",
        ] {
            assert!(
                !is_idempotent_http_method(m),
                "lowercase or non-idempotent method {m:?} must NOT be retried"
            );
        }

        // Case-sensitive HEAD response framing: lowercase "head" is a custom method, NOT HEAD.
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello";
        let parsed_head = parse_http1_response_detailed(&raw[..], "HEAD", 256, 65536, 1024)
            .expect("HEAD response");
        assert!(parsed_head.response.body.is_empty());

        let parsed_lower = parse_http1_response_detailed(&raw[..], "head", 256, 65536, 1024)
            .expect("lowercase head response");
        assert_eq!(parsed_lower.response.body, b"hello");

        let resp = HttpResponse {
            status: 200,
            headers: vec![],
            body: b"hello".to_vec(),
        };
        let wire_head = serialize_http1_response("HEAD", &resp, None).unwrap();
        assert!(wire_head.ends_with(b"\r\n\r\n"));
        let wire_lower = serialize_http1_response("head", &resp, None).unwrap();
        assert!(wire_lower.ends_with(b"\r\n\r\nhello"));
    }

    #[test]
    fn connect_2xx_has_no_body_and_is_never_marked_keep_alive() {
        // Tunnel response with NO Content-Length / Transfer-Encoding must NOT wait for EOF
        // and must NEVER be marked keep_alive/reusable.
        let raw = b"HTTP/1.1 200 Connection Established\r\nConnection: keep-alive\r\n\r\n";
        let parsed = parse_http1_response_detailed(&raw[..], "CONNECT", 256, 65536, 1024)
            .expect("CONNECT 200 response");
        assert_eq!(parsed.response.status, 200);
        assert!(parsed.response.body.is_empty());
        assert!(!parsed.keep_alive, "CONNECT tunnel must never be pooled");

        // Even with Content-Length: 0, CONNECT must not be reusable.
        let raw_cl =
            b"HTTP/1.1 200 Connection Established\r\nContent-Length: 0\r\nConnection: keep-alive\r\n\r\n";
        let parsed_cl = parse_http1_response_detailed(&raw_cl[..], "CONNECT", 256, 65536, 1024)
            .expect("CONNECT 200 CL=0 response");
        assert!(!parsed_cl.keep_alive);
    }

    #[test]
    fn http_1_0_response_never_emits_chunked_and_rejects_lone_1xx_status() {
        let resp = HttpResponse {
            status: 200,
            headers: vec![("x-test".into(), b"1".to_vec())],
            body: b"hello-10".to_vec(),
        };
        let trailers = vec![("x-trailer".to_owned(), b"val".to_vec())];

        // HTTP/1.1 with trailers emits chunked encoding.
        let wire_11 =
            serialize_http1_response_with_options("GET", &resp, Some(&trailers), true, false)
                .unwrap();
        let text_11 = String::from_utf8(wire_11).unwrap();
        assert!(text_11.contains("transfer-encoding: chunked\r\n"));
        assert!(text_11.contains("x-trailer: val\r\n"));

        // HTTP/1.0 with trailers MUST NOT emit Transfer-Encoding: chunked; uses Content-Length
        // without trailers and Connection: close.
        let wire_10 =
            serialize_http1_response_with_options("GET", &resp, Some(&trailers), true, true)
                .unwrap();
        let text_10 = String::from_utf8(wire_10).unwrap();
        assert!(
            !text_10.to_ascii_lowercase().contains("transfer-encoding"),
            "HTTP/1.0 response must never contain Transfer-Encoding: {text_10}"
        );
        assert!(text_10.contains("content-length: 8\r\n"));
        assert!(text_10.contains("connection: close\r\n"));
        assert!(text_10.ends_with("\r\n\r\nhello-10"));

        // Lone 1xx informational status MUST be rejected by single-response serialization.
        for code in [100u16, 101, 102, 103, 199] {
            let r1xx = HttpResponse {
                status: code,
                headers: vec![],
                body: vec![],
            };
            assert!(
                serialize_http1_response_with_options("GET", &r1xx, None, true, false).is_err(),
                "status {code} must be rejected as lone final response"
            );
        }
    }

    #[test]
    fn idle_wakers_are_updated_in_place_and_removed_on_completion_timeout_and_drop() {
        let shutdown = Arc::new(AtomicBool::new(false));
        let cfg = HttpServerConfig {
            shutdown: Some(Arc::clone(&shutdown)),
            ..HttpServerConfig::default()
        };
        let ctrl = ServerControl::new(&cfg);

        // 1. Read completion removes idle waker immediately.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let mut client = TcpStream::connect(addr).unwrap();
        let (server, _) = listener.accept().unwrap();
        server.set_nonblocking(true).unwrap();
        let mut server = ServerTransport::Plain(server);

        let ctrl_check = Rc::clone(&ctrl);
        let rt = AsyncComponentRuntime::new();
        rt.block_on(async move {
            let mut buf = Vec::new();
            let writer = thread::spawn(move || {
                thread::sleep(Duration::from_millis(45));
                client.write_all(b"hi").unwrap();
            });
            let n = AsyncReadMoreFuture {
                transport: &mut server,
                buf: &mut buf,
                max_extra: 64,
                deadline: Instant::now() + Duration::from_secs(2),
                idle_ctrl: Some(&ctrl_check),
                idle_waker_id: None,
                io_guard: None,
                timer: TimerRegistration::new(),
            }
            .await
            .unwrap();
            writer.join().unwrap();
            assert_eq!(n, 2);
            assert_eq!(
                ctrl_check.idle_waker_count(),
                0,
                "idle waker must be removed on read completion"
            );
        });

        // 2. Timeout removes idle waker immediately.
        let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let _client2 = TcpStream::connect(addr2).unwrap();
        let (server2, _) = listener2.accept().unwrap();
        server2.set_nonblocking(true).unwrap();
        let mut server2 = ServerTransport::Plain(server2);
        let ctrl_check2 = Rc::clone(&ctrl);
        rt.block_on(async move {
            let mut buf = Vec::new();
            let err = AsyncReadMoreFuture {
                transport: &mut server2,
                buf: &mut buf,
                max_extra: 64,
                deadline: Instant::now() + Duration::from_millis(60),
                idle_ctrl: Some(&ctrl_check2),
                idle_waker_id: None,
                io_guard: None,
                timer: TimerRegistration::new(),
            }
            .await
            .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::TimedOut);
            assert_eq!(
                ctrl_check2.idle_waker_count(),
                0,
                "idle waker must be removed on read timeout"
            );
        });

        // 3. Dropping a pending AsyncReadMoreFuture removes its idle waker cleanly (and repeated
        //    repolls keep count == 1).
        let listener3 = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr3 = listener3.local_addr().unwrap();
        let _client3 = TcpStream::connect(addr3).unwrap();
        let (server3, _) = listener3.accept().unwrap();
        server3.set_nonblocking(true).unwrap();
        let mut server3 = ServerTransport::Plain(server3);
        let mut buf3 = Vec::new();
        {
            let mut fut = AsyncReadMoreFuture {
                transport: &mut server3,
                buf: &mut buf3,
                max_extra: 64,
                deadline: Instant::now() + Duration::from_secs(5),
                idle_ctrl: Some(&ctrl),
                idle_waker_id: None,
                io_guard: None,
                timer: TimerRegistration::new(),
            };
            let waker = std::task::Waker::noop();
            let mut cx = Context::from_waker(waker);
            for _ in 0..10 {
                assert!(matches!(Pin::new(&mut fut).poll(&mut cx), Poll::Pending));
                assert_eq!(
                    ctrl.idle_waker_count(),
                    1,
                    "repeated repolls must update idle waker in place, not grow unbounded"
                );
            }
        }
        assert_eq!(
            ctrl.idle_waker_count(),
            0,
            "dropping pending AsyncReadMoreFuture must remove its idle waker"
        );
    }

    #[test]
    fn streaming_response_head_enforces_http11_chunked_http10_raw_and_rfc9110_invariants() {
        // HTTP/1.1 streaming SSE response without Content-Length -> chunked + keep-alive.
        let (head, mode, ka) = serialize_streaming_response_head(
            "GET",
            200,
            &[("content-type".into(), b"text/event-stream".to_vec())],
            true,
            false,
        )
        .unwrap();
        let text = String::from_utf8(head).unwrap();
        assert!(matches!(mode, StreamingResponseMode::Chunked));
        assert!(ka);
        assert!(text.contains("transfer-encoding: chunked\r\n"));
        assert!(text.contains("connection: keep-alive\r\n"));

        // HTTP/1.0 streaming response NEVER emits Transfer-Encoding: chunked and closes.
        let (head10, mode10, ka10) = serialize_streaming_response_head(
            "GET",
            200,
            &[("content-type".into(), b"text/event-stream".to_vec())],
            true,
            true,
        )
        .unwrap();
        let text10 = String::from_utf8(head10).unwrap();
        assert!(matches!(mode10, StreamingResponseMode::RawCloseDelimited));
        assert!(!ka10);
        assert!(!text10.to_ascii_lowercase().contains("transfer-encoding"));
        assert!(text10.contains("connection: close\r\n"));

        // Lone 1xx status is rejected.
        assert!(serialize_streaming_response_head("GET", 103, &[], true, false).is_err());

        // TlsServerConfig Debug redacts private key bytes.
        let tls = TlsServerConfig::from_pem(b"CERT-PEM", b"SUPER-SECRET-KEY");
        let dbg = format!("{tls:?}");
        assert!(!dbg.contains("SUPER-SECRET-KEY"));
        assert!(dbg.contains("<redacted>"));

        // Worker count auto-detection clamps >= 1.
        assert!(resolve_worker_count(0) >= 1);
        assert_eq!(resolve_worker_count(1), 1);
        assert_eq!(resolve_worker_count(4), 4);
    }

    struct CountingWaker {
        wakes: AtomicUsize,
    }

    impl CountingWaker {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                wakes: AtomicUsize::new(0),
            })
        }

        fn count(&self) -> usize {
            self.wakes.load(Ordering::Acquire)
        }
    }

    impl std::task::Wake for CountingWaker {
        fn wake(self: Arc<Self>) {
            self.wakes.fetch_add(1, Ordering::AcqRel);
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.wakes.fetch_add(1, Ordering::AcqRel);
        }
    }

    #[test]
    fn stalled_body_io_does_not_busy_spin_or_leak_wakers_and_tracks_flush_and_limits() {
        // 1. Incoming body stalled read & trailer waits must not spin the pump or grow wakers.
        let inc = StreamingIncomingBodyState::new();
        let pump_counter = CountingWaker::new();
        let pump_waker = Waker::from(Arc::clone(&pump_counter));
        let reader_counter = CountingWaker::new();
        let reader_waker = Waker::from(Arc::clone(&reader_counter));
        let trailer_counter = CountingWaker::new();
        let trailer_waker = Waker::from(Arc::clone(&trailer_counter));

        inc.set_pump_waker(&pump_waker);
        let mut read_fut = AsyncStreamingHttpReadFuture {
            state: Arc::clone(&inc),
            want: 1024,
        };
        let mut read_cx = Context::from_waker(&reader_waker);
        for _ in 0..32 {
            assert!(matches!(
                Pin::new(&mut read_fut).poll(&mut read_cx),
                Poll::Pending
            ));
            inc.register_reader_waker(&reader_waker);
            inc.register_trailer_waker(&trailer_waker);
            let pending_try = inc.try_read(1024).unwrap().unwrap();
            assert!(pending_try.0.is_empty() && pending_try.1);
        }
        assert_eq!(
            pump_counter.count(),
            0,
            "stalled incoming body polls must never spin the exchange pump"
        );

        // Delivering bytes wakes reader exactly once (deduplicated slot).
        inc.push_bytes(b"abc");
        assert_eq!(reader_counter.count(), 1);
        assert_eq!(
            match Pin::new(&mut read_fut).poll(&mut read_cx) {
                Poll::Ready(Ok(Some(v))) => v,
                other => panic!("expected Ready(Ok(Some(abc))), got {other:?}"),
            },
            b"abc"
        );
        assert_eq!(
            pump_counter.count(),
            0,
            "reading from a non-backpressured queue must not spuriously wake pump"
        );

        // Filling to high-water marks backpressure; draining below high-water wakes pump ONCE.
        inc.push_bytes(&vec![b'x'; STREAM_BODY_HIGH_WATER]);
        assert_eq!(inc.available_space(), 0);
        let _ = inc.try_read(1024).unwrap();
        assert_eq!(
            pump_counter.count(),
            1,
            "transitioning out of backpressure must wake pump exactly once"
        );
        inc.set_pump_waker(&pump_waker);
        let _ = inc.try_read(1024).unwrap();
        assert_eq!(
            pump_counter.count(),
            1,
            "subsequent reads after backpressure cleared must not re-wake pump"
        );

        // Finishing EOF wakes trailer waiter exactly once.
        inc.finish_eof(Some(vec![("x-ok".into(), b"1".to_vec())]));
        assert_eq!(trailer_counter.count(), 1);

        // 2. Outgoing body nonblocking flush target, zero-spin, and max_http_body_bytes limit.
        let out = StreamingOutputState::new(16);
        let out_pump_counter = CountingWaker::new();
        let out_pump_waker = Waker::from(Arc::clone(&out_pump_counter));
        let notify = OutparamNotify::new();
        notify.set_waker(&out_pump_waker);
        out.attach_to_response(Arc::clone(&notify));
        assert_eq!(out_pump_counter.count(), 1);
        notify.set_waker(&out_pump_waker);

        assert_eq!(out.check_write_permit().ok(), Some(16));
        out.push_nonblocking(b"0123456789").unwrap();
        assert_eq!(out_pump_counter.count(), 2);
        notify.set_waker(&out_pump_waker);

        // Nonblocking flush records flush_target=10, wakes pump once, and withholds write readiness
        // until flushed_bytes >= 10.
        out.request_flush().unwrap();
        assert_eq!(out_pump_counter.count(), 3);
        notify.set_waker(&out_pump_waker);
        assert!(!out.is_write_ready());
        assert_eq!(out.check_write_permit().ok(), Some(0));

        // Repeated flush/poll/subscribe while stalled must NEVER wake the pump again.
        let writer_counter = CountingWaker::new();
        let writer_waker = Waker::from(Arc::clone(&writer_counter));
        let mut flush_fut = AsyncStreamingHttpFlushFuture {
            state: Arc::clone(&out),
            target: None,
        };
        let mut writer_cx = Context::from_waker(&writer_waker);
        for _ in 0..32 {
            out.request_flush().unwrap();
            out.register_writer_waker(&writer_waker);
            assert!(matches!(
                Pin::new(&mut flush_fut).poll(&mut writer_cx),
                Poll::Pending
            ));
        }
        assert_eq!(
            out_pump_counter.count(),
            3,
            "repeated stalled flush/writer polls must not spin the pump"
        );

        // Partial flush (< 10) still withholds readiness; reaching 10 wakes writer once!
        let _ = out.drain_pending_chunk(10);
        assert!(
            !out.is_write_ready(),
            "draining pending queue before socket flush completes must not prematurely satisfy flush"
        );
        out.mark_flushed_up_to(5);
        assert!(!out.is_write_ready());
        assert_eq!(writer_counter.count(), 0);
        out.mark_flushed_up_to(10);
        assert!(out.is_write_ready());
        assert_eq!(writer_counter.count(), 1);
        assert!(matches!(
            Pin::new(&mut flush_fut).poll(&mut writer_cx),
            Poll::Ready(Ok(()))
        ));
        assert_eq!(out.check_write_permit().ok(), Some(6));

        // Writing final 6 bytes reaches exact max_http_body_bytes (16):
        // check_write_permit MUST return terminal error (not Ok(0)) while flush & finish still succeed!
        out.push_nonblocking(b"abcdef").unwrap();
        assert!(out.is_write_ready());
        match out.check_write_permit() {
            Err(OutputWriteErr::Failed(msg)) => {
                assert!(msg.contains("max_http_body_bytes"), "unexpected msg: {msg}");
            }
            Ok(n) => panic!("expected terminal limit error at max_http_body_bytes, got Ok({n})"),
            Err(OutputWriteErr::Closed) => panic!("expected Failed, got Closed"),
        }
        assert!(out.request_flush().is_ok());
        assert!(out.mark_finished(None).is_ok());
    }

    #[test]
    fn receive_buffer_compacts_consumed_prefix_during_partial_reads() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let mut client = TcpStream::connect(addr).unwrap();
        let (server, _) = listener.accept().unwrap();
        server.set_nonblocking(true).unwrap();
        let mut conn = AsyncServerConn::new_plain(server);

        // Stream 128 iterations of 100 bytes where each iteration consumes 99 bytes, leaving 1
        // partial byte so `pos != buf.len()` continuously. Without prefix compaction `buf.len()`
        // would grow to >12 KiB; with compaction it stays tightly bounded.
        let payload = vec![b'a'; 100];
        for _ in 0..128 {
            client.write_all(&payload).unwrap();
            while conn.available().len() < 100 {
                match conn.try_fill_more_nonblocking(256).unwrap() {
                    TransportReadStep::Bytes(_) => {}
                    TransportReadStep::WouldBlock { .. } => thread::yield_now(),
                    TransportReadStep::Eof => panic!("unexpected EOF"),
                }
            }
            conn.consume(99);
            assert!(
                conn.buf.len() < 8192,
                "receive buffer grew unbounded without prefix compaction: len={}, pos={}",
                conn.buf.len(),
                conn.pos
            );
        }
    }

    #[test]
    fn validates_prohibited_trailers_and_streaming_content_length_rules() {
        let prohibited = [
            "content-length",
            "Content-Length",
            "transfer-encoding",
            "host",
            "trailer",
            "connection",
            "te",
            "upgrade",
            "keep-alive",
            "proxy-connection",
            "authorization",
            "set-cookie",
        ];
        for name in prohibited {
            let tr = vec![(name.to_owned(), b"val".to_vec())];
            assert!(
                encode_http_chunked_with_trailers(b"ok", &tr).is_err(),
                "chunk encoder must reject prohibited trailer {name}"
            );
            let resp = HttpResponse {
                status: 200,
                headers: vec![],
                body: b"ok".to_vec(),
            };
            assert!(
                serialize_http1_response_with_options("GET", &resp, Some(&tr), true, false)
                    .is_err(),
                "response serializer must reject prohibited trailer {name}"
            );
        }

        // Valid trailer passes.
        let ok_tr = vec![("x-checksum".to_owned(), b"deadbeef".to_vec())];
        assert!(encode_http_chunked_with_trailers(b"ok", &ok_tr).is_ok());

        // Declaring `Trailer` alongside `Content-Length` prefers chunked framing on HTTP/1.1.
        let (head, mode, ka) = serialize_streaming_response_head(
            "GET",
            200,
            &[
                ("content-length".into(), b"5".to_vec()),
                ("trailer".into(), b"x-checksum".to_vec()),
            ],
            true,
            false,
        )
        .unwrap();
        let text = String::from_utf8(head).unwrap();
        assert!(matches!(mode, StreamingResponseMode::Chunked));
        assert!(ka);
        assert!(text.contains("transfer-encoding: chunked\r\n"));
        assert!(!text.to_ascii_lowercase().contains("content-length"));

        // Committed fixed Content-Length streaming output rejects trailers in `mark_finished`.
        let out = StreamingOutputState::new(1024);
        out.set_committed_fixed_length();
        assert!(matches!(
            out.mark_finished(Some(ok_tr)),
            Err(HttpErrorCode::HttpProtocolError)
        ));
        assert!(out.is_aborted());
        assert!(!out.is_finished());

        // HEAD error responses emit zero body bytes.
        let head_err = String::from_utf8(serialize_error_response("HEAD", 500, "boom")).unwrap();
        assert!(head_err.starts_with("HTTP/1.1 500 Internal Server Error\r\n"));
        assert!(head_err.contains("content-length: 4\r\n"));
        assert!(head_err.ends_with("\r\n\r\n"));
        let get_err = String::from_utf8(serialize_error_response("GET", 500, "boom")).unwrap();
        assert!(get_err.ends_with("\r\n\r\nboom"));
    }

    #[cfg(feature = "tls")]
    #[test]
    fn tls_transport_distinguishes_authenticated_close_notify_from_unexpected_eof() {
        use rcgen::{CertificateParams, PublicKeyData, SignatureAlgorithm, SigningKey};
        use ring::rand::{SecureRandom, SystemRandom};
        use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};
        use rustls::pki_types::ServerName;
        use rustls::{ClientConfig, ClientConnection, RootCertStore};

        struct TestKey(EcdsaKeyPair, Vec<u8>);
        impl PublicKeyData for TestKey {
            fn der_bytes(&self) -> &[u8] {
                self.0.public_key().as_ref()
            }
            fn algorithm(&self) -> &'static SignatureAlgorithm {
                &rcgen::PKCS_ECDSA_P256_SHA256
            }
        }
        impl SigningKey for TestKey {
            fn sign(&self, msg: &[u8]) -> std::result::Result<Vec<u8>, rcgen::Error> {
                let rng = SystemRandom::new();
                let sig = self
                    .0
                    .sign(&rng, msg)
                    .map_err(|_| rcgen::Error::RemoteKeyError)?;
                Ok(sig.as_ref().to_vec())
            }
        }

        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
        let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), &rng)
            .unwrap();
        let tk = TestKey(kp, pkcs8.as_ref().to_vec());
        let mut params = CertificateParams::new(vec!["localhost".into()]).unwrap();
        let mut serial = [0u8; 8];
        rng.fill(&mut serial).unwrap();
        serial[0] &= 0x7f;
        serial[7] |= 1;
        params.serial_number = Some(rcgen::SerialNumber::from_slice(&serial));
        let cert = params.self_signed(&tk).unwrap();

        let mut roots = RootCertStore::empty();
        roots.add(cert.der().clone()).unwrap();
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let client_cfg = Arc::new(
            ClientConfig::builder_with_provider(Arc::clone(&provider))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        );
        let server_cfg = Arc::new(
            rustls::ServerConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(
                    vec![cert.der().clone()],
                    rustls::pki_types::PrivateKeyDer::try_from(tk.1).unwrap(),
                )
                .unwrap(),
        );

        for send_close_notify in [true, false] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let ccfg = Arc::clone(&client_cfg);
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            let client_thread = thread::spawn(move || {
                let mut tcp = TcpStream::connect(addr).unwrap();
                let mut cconn =
                    ClientConnection::new(ccfg, ServerName::try_from("localhost").unwrap())
                        .unwrap();
                while cconn.is_handshaking() {
                    cconn.complete_io(&mut tcp).unwrap();
                }
                cconn.writer().write_all(b"hello").unwrap();
                while cconn.wants_write() {
                    cconn.write_tls(&mut tcp).unwrap();
                }
                if send_close_notify {
                    cconn.send_close_notify();
                    while cconn.wants_write() {
                        cconn.write_tls(&mut tcp).unwrap();
                    }
                }
                // Half-close the write side to send a clean TCP FIN and hold the socket open until
                // the server finishes reading so unread TLS 1.3 NewSessionTicket records in our RX
                // buffer never trigger a TCP RST on drop.
                let _ = tcp.shutdown(std::net::Shutdown::Write);
                let _ = done_rx.recv_timeout(Duration::from_secs(5));
                drop(tcp);
            });

            let (srv_tcp, _) = listener.accept().unwrap();
            let mut sconn = rustls::ServerConnection::new(Arc::clone(&server_cfg)).unwrap();
            let mut srv_tcp = srv_tcp;
            while sconn.is_handshaking() {
                sconn.complete_io(&mut srv_tcp).unwrap();
            }
            srv_tcp.set_nonblocking(true).unwrap();
            let mut transport = ServerTransport::Tls {
                stream: srv_tcp,
                conn: Box::new(sconn),
                eof: false,
            };

            let mut received = Vec::new();
            let final_res = loop {
                match transport.try_read_plaintext_nonblocking(&mut received, 64) {
                    Ok(TransportReadStep::Bytes(_)) => continue,
                    Ok(TransportReadStep::WouldBlock { .. }) => {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    Ok(TransportReadStep::Eof) => break Ok(()),
                    Err(e) => break Err(e),
                }
            };
            let _ = done_tx.send(());
            client_thread.join().unwrap();
            assert_eq!(
                received, b"hello",
                "already-decrypted plaintext must be preserved (close_notify={send_close_notify})"
            );
            if send_close_notify {
                assert!(
                    final_res.is_ok(),
                    "authenticated close_notify must report clean Eof, got {final_res:?}"
                );
            } else {
                let err =
                    final_res.expect_err("unauthenticated TCP EOF without close_notify must fail");
                assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
            }
        }
    }

    #[test]
    fn dedicated_acceptor_dispatch_handles_concurrent_clients_shutdown_and_worker_panics() {
        use wtime_aot_host::Config;

        // Minimal empty component (invoking `handle` yields 500 error cleanly without needing Wasm
        // handler bytecode — sufficient to exercise full multi-worker accept, dispatch, keep-alive,
        // max_requests, shutdown, and panic unwind coordination).
        let engine = Engine::new(&Config::new()).unwrap();
        let comp = NativeComponent::from_binary(&engine, &crate::COMPONENT_HEADER).unwrap();

        // (A) 4 workers with dedicated single-listener acceptor serving 32 concurrent clients
        //     under `max_requests` coordination.
        {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let addr = listener.local_addr().unwrap();
            let cfg = HttpServerConfig {
                workers: 4,
                max_requests: Some(32),
                max_concurrent_connections: 16,
                read_timeout: Duration::from_secs(5),
                keep_alive_timeout: Duration::from_secs(5),
                ..HttpServerConfig::default()
            };
            let coord = SharedServerCoordinator::new(&cfg, 4);
            let srv_engine = engine.clone();
            let srv_comp = comp.clone();
            let srv = thread::spawn(move || {
                serve_wasi_http_with_dedicated_acceptor(
                    &srv_engine,
                    &srv_comp,
                    listener,
                    &cfg,
                    None,
                    &|| Ok(wtime_wasi_host::WasiHostCtxBuilder::new().build()),
                    coord,
                    4,
                    16,
                )
                .unwrap();
            });

            let mut clients = Vec::new();
            for _ in 0..32 {
                clients.push(thread::spawn(move || {
                    let mut s = TcpStream::connect(addr).unwrap();
                    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                    s.write_all(
                        b"GET /ping HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
                    )
                    .unwrap();
                    let mut resp = Vec::new();
                    s.read_to_end(&mut resp).unwrap();
                    assert!(
                        resp.starts_with(b"HTTP/1.1 500 "),
                        "unexpected response: {:?}",
                        String::from_utf8_lossy(&resp)
                    );
                }));
            }
            for c in clients {
                c.join().unwrap();
            }
            srv.join().unwrap();
        }

        // (B) Worker panic (both spawned worker and worker 0) with idle open client wakes acceptor
        //     and all siblings promptly without hanging.
        for panic_on_spawned in [true, false] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let addr = listener.local_addr().unwrap();
            let panicked_once = Arc::new(AtomicBool::new(false));
            let panicked_srv = Arc::clone(&panicked_once);
            let cfg = HttpServerConfig {
                workers: 4,
                read_timeout: Duration::from_secs(10),
                keep_alive_timeout: Duration::from_secs(10),
                ..HttpServerConfig::default()
            };
            let coord = SharedServerCoordinator::new(&cfg, 4);
            let srv_engine = engine.clone();
            let srv_comp = comp.clone();
            let srv = thread::spawn(move || {
                serve_wasi_http_with_dedicated_acceptor(
                    &srv_engine,
                    &srv_comp,
                    listener,
                    &cfg,
                    None,
                    &move || {
                        let is_spawned = thread::current()
                            .name()
                            .is_some_and(|n| n.starts_with("wtime-http-worker-"));
                        if is_spawned == panic_on_spawned
                            && !panicked_srv.swap(true, Ordering::AcqRel)
                        {
                            panic!("simulated dedicated-acceptor worker panic");
                        }
                        Ok(wtime_wasi_host::WasiHostCtxBuilder::new().build())
                    },
                    coord,
                    4,
                    16,
                )
            });

            let _idle = TcpStream::connect(addr).unwrap();
            let start = Instant::now();
            for _ in 0..32 {
                if panicked_once.load(Ordering::Acquire) {
                    break;
                }
                if let Ok(mut s) = TcpStream::connect(addr) {
                    let _ = s.set_read_timeout(Some(Duration::from_millis(200)));
                    let _ = s.write_all(
                        b"GET /panic HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
                    );
                    let mut buf = [0u8; 256];
                    let _ = s.read(&mut buf);
                }
            }
            assert!(panicked_once.load(Ordering::Acquire));
            let res = srv.join();
            assert!(
                start.elapsed() < Duration::from_secs(3),
                "dedicated acceptor hung after panic (spawned={panic_on_spawned})"
            );
            if panic_on_spawned {
                assert!(res.expect("main thread ok").is_err());
            } else {
                assert!(res.is_err());
            }
        }
    }

    #[test]
    fn h2_request_head_joins_cookies_validates_expect_and_content_length() {
        // 1. Multiple RFC 9113 §8.2.3 `cookie` fields are joined with `"; "`, and `Expect: 100-continue`
        //    is recognized when `content-length <= max_body_bytes`.
        let head = H2RequestHead {
            method: "POST".to_owned(),
            scheme: "https".to_owned(),
            authority: "example.test".to_owned(),
            path: "/upload".to_owned(),
            headers: vec![
                H2Header::new("cookie", b"a=1".to_vec()),
                H2Header::new("x-custom", b"ok".to_vec()),
                H2Header::new("cookie", b"b=2".to_vec()),
                H2Header::new("expect", b"100-Continue".to_vec()),
                H2Header::new("content-length", b"16".to_vec()),
            ],
            end_stream: false,
        };
        let parsed = h2_request_head_to_wasi(head, true, 64, 4096, 32).expect("valid h2 head");
        assert!(parsed.expect_100_continue);
        let cookies: Vec<&[u8]> = parsed
            .headers
            .iter()
            .filter(|(k, _)| k == "cookie")
            .map(|(_, v)| v.as_slice())
            .collect();
        assert_eq!(cookies, vec![b"a=1; b=2".as_slice()]);

        // 2. Oversized `content-length` rejects with 413 before 100 Continue.
        let oversized = H2RequestHead {
            method: "POST".to_owned(),
            scheme: "http".to_owned(),
            authority: "example.test".to_owned(),
            path: "/upload".to_owned(),
            headers: vec![
                H2Header::new("expect", b"100-continue".to_vec()),
                H2Header::new("content-length", b"1024".to_vec()),
            ],
            end_stream: false,
        };
        let err = h2_request_head_to_wasi(oversized, false, 64, 4096, 32)
            .err()
            .expect("must reject oversized content-length");
        assert_eq!(err.status, 413);

        // 3. Unsupported `Expect` token rejects with 417.
        let bad_expect = H2RequestHead {
            method: "POST".to_owned(),
            scheme: "http".to_owned(),
            authority: "example.test".to_owned(),
            path: "/upload".to_owned(),
            headers: vec![H2Header::new("expect", b"unsupported-token".to_vec())],
            end_stream: false,
        };
        let err = h2_request_head_to_wasi(bad_expect, false, 64, 4096, 32)
            .err()
            .expect("must reject unsupported expect");
        assert_eq!(err.status, 417);

        // 4. `parse_explicit_content_length_from_h2` parses consistent lengths and rejects conflicts.
        assert_eq!(
            parse_explicit_content_length_from_h2(&[
                H2Header::new("content-length", b"42".to_vec()),
                H2Header::new("content-length", b"42".to_vec()),
            ])
            .unwrap(),
            Some(42)
        );
        assert!(
            parse_explicit_content_length_from_h2(&[
                H2Header::new("content-length", b"42".to_vec()),
                H2Header::new("content-length", b"43".to_vec()),
            ])
            .is_err()
        );
    }
}
