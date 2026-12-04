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

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Context, Poll, Waker};
use std::thread;
use std::time::{Duration, Instant};

use wtime_aot_host::{AsContextMut, Engine, Result, Store};
use wtime_component::{
    ComponentError, ComponentFuncType, ComponentType, ComponentVal, ResourceHandle, ResourceTypeId,
    ValType, VariantCase, WasiP2Types, fresh_resource_type_id,
};
use wtime_wasi_host::{ReactorInterest, WasiHostCtx};

use crate::async_rt::{
    AsyncComponentRuntime, ComponentCallAsync, ReactorIoGuard, TimerRegistration,
    register_current_tcp_listener, register_current_tcp_stream,
};
use crate::instance::{NativeComponent, NativeComponentInstance};
use crate::linker::NativeComponentLinker;
use crate::resource::{NativeResourceDestructor, component_err};
use crate::wasi_net::{WasiNetPolicy, WasiP2Config};
use crate::wasi_p2::{
    MemoryInputStreamBuffer, MemoryOutputStreamBuffer, WasiInputStream, WasiOutputStream,
    WasiPollable, add_wasi_p2_with_config_async_to_linker,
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

/// Configuration for [`serve_wasi_http`].
#[derive(Clone, Debug)]
pub struct HttpServerConfig {
    /// WASI Preview 2 configuration applied to each request's component instance.
    pub wasi_config: WasiP2Config,
    /// Optional request cap after which [`serve_wasi_http`] returns cleanly (`None` = run until
    /// `shutdown` is signalled).
    pub max_requests: Option<usize>,
    /// Read timeout per incoming HTTP request.
    pub read_timeout: Duration,
    /// Write timeout per outgoing HTTP response.
    pub write_timeout: Duration,
    /// Optional cooperative shutdown flag polled by the accept loop.
    pub shutdown: Option<Arc<AtomicBool>>,
    /// Maximum simultaneous active TCP connections handled by [`serve_wasi_http`] (default: `64`).
    pub max_concurrent_connections: usize,
    /// Idle timeout between sequential HTTP/1.1 Keep-Alive requests on an open TCP connection
    /// before the server closes the connection cleanly (default: `2s`).
    pub keep_alive_timeout: Duration,
    /// Maximum sequential HTTP/1.1 Keep-Alive requests served on a single TCP connection before
    /// sending `Connection: close` (default: `100`).
    pub max_requests_per_connection: usize,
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

fn encode_http_chunked_with_trailers(
    body: &[u8],
    trailers: &[(String, Vec<u8>)],
) -> std::result::Result<Vec<u8>, HttpErrorCode> {
    let mut out = Vec::with_capacity(body.len() + 64);
    if !body.is_empty() {
        let _ = write!(&mut out, "{:x}\r\n", body.len());
        out.extend_from_slice(body);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"0\r\n");
    for (k, v) in trailers {
        if !is_valid_http_header_name(k) || !is_valid_http_header_value(v) {
            return Err(HttpErrorCode::HttpProtocolError);
        }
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
enum BodyFraming {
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

fn connection_header_tokens(headers: &[(String, Vec<u8>)]) -> (bool, bool) {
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

pub(crate) fn http_error_code_type() -> ValType {
    ValType::Variant(
        HttpErrorCodeKind::ALL
            .iter()
            .map(|&kind| VariantCase {
                name: kind.wit_name().to_owned(),
                ty: kind.payload_type(),
            })
            .collect(),
    )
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

struct HttpIncomingRequest {
    method: String,
    scheme: Option<String>,
    authority: Option<String>,
    path_with_query: Option<String>,
    headers: HttpFields,
    body: Option<Vec<u8>>,
    trailers: Option<Vec<(String, Vec<u8>)>>,
}

struct HttpIncomingBody {
    data: Option<Vec<u8>>,
    trailers: Option<Vec<(String, Vec<u8>)>>,
}

struct HttpFutureTrailers {
    trailers: Option<Option<HeaderList>>,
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
    body_taken: bool,
}

struct HttpOutgoingBody {
    buf: Arc<Mutex<MemoryOutputStreamBuffer>>,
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
}

struct HttpResponseOutparam {
    slot: Arc<Mutex<Option<std::result::Result<HttpResponseSlot, String>>>>,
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

/// Shared async-aware state backing `future-incoming-response` and its `pollable`.
pub(crate) struct HttpFutureState {
    done: AtomicBool,
    result: Mutex<Option<HttpResponseOutcome>>,
    taken: AtomicBool,
    wakers: Mutex<Vec<Waker>>,
    cvar: Condvar,
}

impl HttpFutureState {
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

    fn complete(&self, res: HttpResponseOutcome) {
        {
            let mut guard = self.result.lock().unwrap_or_else(|e| e.into_inner());
            *guard = Some(res);
            self.done.store(true, Ordering::Release);
            self.cvar.notify_all();
        }
        let wakers = {
            let mut wg = self.wakers.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *wg)
        };
        for w in wakers {
            w.wake();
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

struct HttpConnectionPool {
    idle: Mutex<HashMap<PoolOriginKey, VecDeque<PooledHttpConn>>>,
    idle_ttl: Duration,
    max_per_origin: usize,
    max_total: usize,
}

impl HttpConnectionPool {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            idle: Mutex::new(HashMap::new()),
            idle_ttl: DEFAULT_POOL_IDLE_TTL,
            max_per_origin: DEFAULT_POOL_MAX_IDLE_PER_ORIGIN,
            max_total: DEFAULT_POOL_MAX_IDLE_TOTAL,
        })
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
fn build_tls_client_config(
    use_webpki_roots: bool,
    extra_ca_pems: &[Vec<u8>],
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
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(cfg))
}

#[cfg(feature = "tls")]
fn map_tls_handshake_io_error(err: io::Error) -> HttpErrorCode {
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
) -> std::result::Result<HttpClientTransport, HttpErrorCode> {
    #[cfg(not(feature = "tls"))]
    {
        let _ = tls_cfg;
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

        let client_cfg = tls_cfg.get()?;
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
    let state = Arc::new(HttpFutureState {
        done: AtomicBool::new(false),
        result: Mutex::new(None),
        taken: AtomicBool::new(false),
        wakers: Mutex::new(Vec::new()),
        cvar: Condvar::new(),
    });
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
            )?;
            (fresh, false)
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
                    let trailers = req.trailers.take();
                    let bh = res.new_host_own(
                        in_body_ty,
                        HttpIncomingBody {
                            data: Some(body),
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
                let slot = ctx.with_resources(|res| {
                    let s = Arc::clone(
                        &res.get_payload::<HttpResponseOutparam>(outparam_ty, param_h.table_id)?
                            .slot,
                    );
                    let _ = res.drop_handle(outparam_ty, param_h.table_id)?;
                    Ok(s)
                })?;
                let outcome = match args.get(1) {
                    Some(ComponentVal::Result(Ok(Some(resp_val)))) => {
                        let resp_h = expect_handle(Some(resp_val))?;
                        let captured = ctx.with_resources(|res| {
                            let r = res
                                .get_payload::<HttpOutgoingResponse>(out_resp_ty, resp_h.table_id)?;
                            let cap = HttpResponseSlot {
                                status: r.status,
                                headers: r.headers.entries.clone(),
                                body_buf: Arc::clone(&r.body_buf),
                            };
                            let _ = res.drop_handle(out_resp_ty, resp_h.table_id)?;
                            Ok(cap)
                        })?;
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
                            data: Some(body),
                            trailers,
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
                    let Some(data) = b.data.take() else {
                        return Ok(None);
                    };
                    let sh = res.new_host_own(
                        in_stream_ty,
                        WasiInputStream::Memory(Arc::new(Mutex::new(
                            MemoryInputStreamBuffer::new(data),
                        ))),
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
            "[static]incoming-body.finish",
            ComponentFuncType::new(
                vec![("this".into(), ValType::Own(in_body_ty))],
                Some(ValType::Own(fut_tr_ty)),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let fh = ctx.with_resources(|res| {
                    let trailers = res
                        .get_payload_mut::<HttpIncomingBody>(in_body_ty, h.table_id)?
                        .trailers
                        .take();
                    let _ = res.drop_handle(in_body_ty, h.table_id)?;
                    res.new_host_own(
                        fut_tr_ty,
                        HttpFutureTrailers {
                            trailers: Some(trailers),
                        },
                    )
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
            move |ctx, _args| {
                let p =
                    ctx.with_resources(|res| res.new_host_own(poll_ty, WasiPollable::Immediate))?;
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
                let tr = ctx.with_resources(|res| {
                    let f = res.get_payload_mut::<HttpFutureTrailers>(fut_tr_ty, h.table_id)?;
                    let Some(opt_tr) = f.trailers.take() else {
                        return Ok(None);
                    };
                    let fields_opt = match opt_tr {
                        Some(pairs) => {
                            let hf = HttpFields::from_entries(
                                pairs,
                                true,
                                max_headers,
                                max_header_bytes,
                            )
                            .unwrap_or_else(|_| HttpFields::new(max_headers, max_header_bytes));
                            Some(res.new_host_own(fields_ty, hf)?)
                        }
                        None => None,
                    };
                    Ok(Some(fields_opt))
                })?;
                match tr {
                    Some(Some(fh)) => Ok(Some(ComponentVal::some(ComponentVal::ok(Some(
                        ComponentVal::ok(Some(ComponentVal::some(ComponentVal::Own(fh)))),
                    ))))),
                    Some(None) => Ok(Some(ComponentVal::some(ComponentVal::ok(Some(
                        ComponentVal::ok(Some(ComponentVal::none())),
                    ))))),
                    None => Ok(Some(ComponentVal::some(ComponentVal::err(None)))),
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
                    let bh = res.new_host_own(
                        out_body_ty,
                        HttpOutgoingBody {
                            buf,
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
                ctx.with_resources(|res| {
                    let (buf, notify) = {
                        let ob = res.get_payload::<HttpOutgoingBody>(out_body_ty, h.table_id)?;
                        (Arc::clone(&ob.buf), Arc::clone(&ob.notify))
                    };
                    {
                        let mut g = buf.lock().unwrap_or_else(|e| e.into_inner());
                        g.trailers = trailers;
                        g.finished = true;
                        g.closed = true;
                        notify.notify_all();
                    }
                    let _ = res.drop_handle(out_body_ty, h.table_id)?;
                    Ok(())
                })?;
                Ok(Some(ComponentVal::ok(None)))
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
                if !state.is_ready() {
                    return Ok(Some(ComponentVal::none()));
                }
                if state.taken.swap(true, Ordering::AcqRel) {
                    return Ok(Some(ComponentVal::some(ComponentVal::err(None))));
                }
                let outcome = state
                    .result
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                match outcome {
                    Some(Ok((resp, trailers))) => {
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
                    Some(Err(code)) => Ok(Some(ComponentVal::some(ComponentVal::ok(Some(
                        ComponentVal::err(Some(code.to_val())),
                    ))))),
                    None => Ok(Some(ComponentVal::some(ComponentVal::err(None)))),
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
    let (req_ty, outparam_ty) = resolve_incoming_handler_resource_ids(instance)?;
    let fields = HttpFields::from_entries(request.headers, true, max_headers, max_header_bytes)
        .map_err(|_| {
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
                method: request.method,
                scheme: Some(request.scheme),
                authority: Some(request.authority),
                path_with_query: Some(request.path_with_query),
                headers: fields,
                body: Some(request.body),
                trailers,
            },
        )
        .map_err(component_err)?;
    let out_h = match guard.new_host_own(
        outparam_ty,
        HttpResponseOutparam {
            slot: Arc::clone(&slot),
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

/// Runs a non-blocking, OS-reactor-driven HTTP/1.1 Keep-Alive server on `listener`, multiplexing
/// incoming connections and component `wasi:http/incoming-handler@0.2.0::handle` fibers on a
/// single [`AsyncComponentRuntime`] thread.
pub fn serve_wasi_http<F>(
    engine: &Engine,
    component: &NativeComponent,
    listener: TcpListener,
    config: HttpServerConfig,
    make_ctx: F,
) -> Result<()>
where
    F: Fn() -> WasiHostCtx,
{
    serve_wasi_http_fallible(engine, component, listener, config, || Ok(make_ctx()))
}

struct ServerControl {
    max_requests: Option<usize>,
    max_concurrent: usize,
    shutdown: Option<Arc<AtomicBool>>,
    handled: Cell<usize>,
    active_connections: Cell<usize>,
    accept_waker: RefCell<Option<Waker>>,
    next_idle_waker_id: Cell<u64>,
    idle_wakers: RefCell<HashMap<u64, Waker>>,
}

impl ServerControl {
    fn new(config: &HttpServerConfig) -> Rc<Self> {
        Rc::new(Self {
            max_requests: config.max_requests,
            max_concurrent: config.max_concurrent_connections.max(1),
            shutdown: config.shutdown.clone(),
            handled: Cell::new(0),
            active_connections: Cell::new(0),
            accept_waker: RefCell::new(None),
            next_idle_waker_id: Cell::new(1),
            idle_wakers: RefCell::new(HashMap::new()),
        })
    }

    fn is_shutdown(&self) -> bool {
        self.shutdown
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
    }

    fn reached_max_requests(&self) -> bool {
        self.max_requests
            .is_some_and(|max| self.handled.get() >= max)
    }

    fn should_stop_accepting(&self) -> bool {
        self.reached_max_requests() || self.is_shutdown()
    }

    /// Attempts to claim one request slot toward `max_requests`.
    /// Returns `(claimed, reached_cap_now)`.
    fn try_claim_request(&self) -> (bool, bool) {
        if let Some(max) = self.max_requests {
            let cur = self.handled.get();
            if cur >= max {
                return (false, true);
            }
            let next = cur + 1;
            self.handled.set(next);
            let reached = next >= max;
            if reached {
                self.notify_stop();
            }
            (true, reached)
        } else {
            self.handled.set(self.handled.get().saturating_add(1));
            (true, false)
        }
    }

    fn notify_stop(&self) {
        if let Some(w) = self.accept_waker.borrow_mut().take() {
            w.wake();
        }
        let wakers: Vec<Waker> = self
            .idle_wakers
            .borrow_mut()
            .drain()
            .map(|(_, w)| w)
            .collect();
        for w in wakers {
            w.wake();
        }
    }

    fn wake_accept(&self) {
        if let Some(w) = self.accept_waker.borrow_mut().take() {
            w.wake();
        }
    }

    fn upsert_idle_waker(&self, existing_id: Option<u64>, waker: &Waker) -> u64 {
        let mut map = self.idle_wakers.borrow_mut();
        if let Some(id) = existing_id {
            map.insert(id, waker.clone());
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
        self.idle_wakers.borrow_mut().remove(&id);
    }

    #[cfg(test)]
    fn idle_waker_count(&self) -> usize {
        self.idle_wakers.borrow().len()
    }
}

struct ActiveConnGuard {
    ctrl: Rc<ServerControl>,
}

impl ActiveConnGuard {
    fn new(ctrl: Rc<ServerControl>) -> Self {
        ctrl.active_connections
            .set(ctrl.active_connections.get().saturating_add(1));
        Self { ctrl }
    }
}

impl Drop for ActiveConnGuard {
    fn drop(&mut self) {
        self.ctrl
            .active_connections
            .set(self.ctrl.active_connections.get().saturating_sub(1));
        self.ctrl.wake_accept();
    }
}

struct AsyncAcceptFuture<'a> {
    listener: &'a TcpListener,
    ctrl: &'a Rc<ServerControl>,
    io_guard: Option<ReactorIoGuard>,
    timer: TimerRegistration,
}

impl Future for AsyncAcceptFuture<'_> {
    type Output = std::result::Result<Option<TcpStream>, io::Error>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.io_guard = None;
        if self.ctrl.should_stop_accepting() {
            self.timer.cancel();
            self.ctrl.notify_stop();
            return Poll::Ready(Ok(None));
        }
        if self.ctrl.active_connections.get() >= self.ctrl.max_concurrent {
            *self.ctrl.accept_waker.borrow_mut() = Some(cx.waker().clone());
            if self.ctrl.shutdown.is_some() {
                self.timer
                    .arm(cx, Instant::now() + Duration::from_millis(25));
            } else {
                self.timer.cancel();
            }
            return Poll::Pending;
        }
        loop {
            match self.listener.accept() {
                Ok((stream, _peer)) => {
                    self.timer.cancel();
                    return Poll::Ready(Ok(Some(stream)));
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    *self.ctrl.accept_waker.borrow_mut() = Some(cx.waker().clone());
                    let now = Instant::now();
                    let mut wake_at: Option<Instant> = None;
                    if let Some(Ok(guard)) =
                        register_current_tcp_listener(self.listener, ReactorInterest::READABLE, cx)
                    {
                        self.io_guard = Some(guard);
                    } else {
                        wake_at = Some(now + Duration::from_millis(5));
                    }
                    if self.ctrl.shutdown.is_some() {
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
                    return Poll::Ready(Err(e));
                }
            }
        }
    }
}

struct AsyncDrainConnectionsFuture<'a> {
    ctrl: &'a Rc<ServerControl>,
}

impl Future for AsyncDrainConnectionsFuture<'_> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.ctrl.active_connections.get() == 0 {
            return Poll::Ready(());
        }
        *self.ctrl.accept_waker.borrow_mut() = Some(cx.waker().clone());
        Poll::Pending
    }
}

struct AsyncReadMoreFuture<'a> {
    stream: &'a mut TcpStream,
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
        let mut tmp = [0u8; 4096];
        let want = tmp.len().min(self.max_extra.max(1));
        loop {
            match self.stream.read(&mut tmp[..want]) {
                Ok(n) => {
                    self.buf.extend_from_slice(&tmp[..n]);
                    self.clear_wait_registrations();
                    return Poll::Ready(Ok(n));
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    let now = Instant::now();
                    if now >= self.deadline {
                        self.clear_wait_registrations();
                        return Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "http connection read timed out",
                        )));
                    }
                    if let Some(ctrl) = self.idle_ctrl {
                        if ctrl.should_stop_accepting() {
                            self.clear_wait_registrations();
                            return Poll::Ready(Ok(0));
                        }
                        let id = ctrl.upsert_idle_waker(self.idle_waker_id, cx.waker());
                        self.idle_waker_id = Some(id);
                    }
                    let mut wake_at = self.deadline;
                    if let Some(Ok(guard)) =
                        register_current_tcp_stream(self.stream, ReactorInterest::READABLE, cx)
                    {
                        self.io_guard = Some(guard);
                    } else {
                        wake_at = wake_at.min(now + Duration::from_millis(5));
                    }
                    if let Some(ctrl) = self.idle_ctrl
                        && ctrl.shutdown.is_some()
                    {
                        wake_at = wake_at.min(now + Duration::from_millis(25));
                    }
                    self.timer.arm(cx, wake_at);
                    return Poll::Pending;
                }
                Err(e) => {
                    self.clear_wait_registrations();
                    return Poll::Ready(Err(e));
                }
            }
        }
    }
}

struct AsyncWriteAllFuture<'a> {
    stream: &'a mut TcpStream,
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
            match self.stream.write(remaining) {
                Ok(0) => {
                    self.timer.cancel();
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "http write returned 0 bytes",
                    )));
                }
                Ok(n) => {
                    self.written += n;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    let now = Instant::now();
                    if now >= self.deadline {
                        self.timer.cancel();
                        return Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "http connection write timed out",
                        )));
                    }
                    let mut wake_at = self.deadline;
                    if let Some(Ok(guard)) =
                        register_current_tcp_stream(self.stream, ReactorInterest::WRITABLE, cx)
                    {
                        self.io_guard = Some(guard);
                    } else {
                        wake_at = wake_at.min(now + Duration::from_millis(5));
                    }
                    self.timer.arm(cx, wake_at);
                    return Poll::Pending;
                }
                Err(e) => {
                    self.timer.cancel();
                    return Poll::Ready(Err(e));
                }
            }
        }
        self.timer.cancel();
        Poll::Ready(Ok(()))
    }
}

enum ReadRequestOutcome {
    ClosedCleanly,
    Request {
        req: HttpRequest,
        trailers: Option<HeaderList>,
        client_keep_alive: bool,
        is_http_1_0: bool,
    },
    Malformed,
    ExpectationFailed,
}

struct AsyncTcpConn {
    stream: TcpStream,
    buf: Vec<u8>,
    pos: usize,
}

impl AsyncTcpConn {
    fn new(stream: TcpStream) -> Self {
        Self {
            stream,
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

    async fn fill_more(
        &mut self,
        max_extra: usize,
        deadline: Instant,
        idle_ctrl: Option<&Rc<ServerControl>>,
    ) -> io::Result<usize> {
        AsyncReadMoreFuture {
            stream: &mut self.stream,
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

    async fn write_all(&mut self, data: &[u8], timeout: Duration) -> io::Result<()> {
        AsyncWriteAllFuture {
            stream: &mut self.stream,
            data,
            written: 0,
            deadline: Instant::now() + timeout,
            io_guard: None,
            timer: TimerRegistration::new(),
        }
        .await
    }

    async fn read_head(
        &mut self,
        max_bytes: usize,
        deadline: Instant,
    ) -> std::result::Result<Vec<u8>, HttpErrorCode> {
        loop {
            if let Some(idx) = find_double_crlf(self.available()) {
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

    async fn read_crlf_line(
        &mut self,
        max_len: usize,
        deadline: Instant,
    ) -> std::result::Result<Vec<u8>, HttpErrorCode> {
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
            let n = self
                .fill_more(max_len + 2, deadline, None)
                .await
                .map_err(io_err_to_http_error)?;
            if n == 0 {
                return Err(HttpErrorCode::HttpResponseIncomplete);
            }
        }
    }

    async fn read_exact_bounded(
        &mut self,
        len: usize,
        deadline: Instant,
    ) -> std::result::Result<Vec<u8>, HttpErrorCode> {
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
                .fill_more(len - out.len(), deadline, None)
                .await
                .map_err(io_err_to_http_error)?;
            if n == 0 {
                return Err(HttpErrorCode::HttpResponseIncomplete);
            }
        }
        Ok(out)
    }

    async fn read_chunked_bounded(
        &mut self,
        max_body_bytes: usize,
        max_headers: usize,
        max_header_bytes: usize,
        deadline: Instant,
    ) -> std::result::Result<(Vec<u8>, HeaderList), HttpErrorCode> {
        let mut body = Vec::new();
        loop {
            let size_line = self.read_crlf_line(1024, deadline).await?;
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
                let mut trailers = Vec::new();
                let mut trailer_bytes = 0usize;
                loop {
                    let line = self.read_crlf_line(max_header_bytes, deadline).await?;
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
                return Err(HttpErrorCode::HttpRequestBodySize(Some(
                    max_body_bytes as u64,
                )));
            }
            let chunk = self.read_exact_bounded(chunk_size, deadline).await?;
            let crlf = self.read_exact_bounded(2, deadline).await?;
            if crlf != b"\r\n" {
                return Err(HttpErrorCode::HttpProtocolError);
            }
            body.extend_from_slice(&chunk);
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn read_next_request(
        &mut self,
        is_keep_alive_wait: bool,
        idle_timeout: Duration,
        read_timeout: Duration,
        write_timeout: Duration,
        max_headers: usize,
        max_header_bytes: usize,
        max_body_bytes: usize,
        ctrl: &Rc<ServerControl>,
    ) -> ReadRequestOutcome {
        if self.available().is_empty() {
            let wait = if is_keep_alive_wait {
                idle_timeout
            } else {
                read_timeout
            };
            match self
                .fill_more(max_header_bytes + 4, Instant::now() + wait, Some(ctrl))
                .await
            {
                Ok(0) | Err(_) => return ReadRequestOutcome::ClosedCleanly,
                Ok(_) => {}
            }
        }

        let deadline = Instant::now() + read_timeout;
        let Ok(head) = self.read_head(max_header_bytes, deadline).await else {
            return ReadRequestOutcome::Malformed;
        };
        let head_body = &head[..head.len() - 4];
        let Ok(lines) = split_crlf_lines(head_body) else {
            return ReadRequestOutcome::Malformed;
        };
        let Some((&req_line, header_lines)) = lines.split_first() else {
            return ReadRequestOutcome::Malformed;
        };
        let Ok(req_str) = std::str::from_utf8(req_line) else {
            return ReadRequestOutcome::Malformed;
        };
        let mut parts = req_str.split(' ');
        let Some(method) = parts.next() else {
            return ReadRequestOutcome::Malformed;
        };
        let Some(target) = parts.next() else {
            return ReadRequestOutcome::Malformed;
        };
        let Some(version) = parts.next() else {
            return ReadRequestOutcome::Malformed;
        };
        if parts.next().is_some()
            || !is_valid_http_header_name(method)
            || !is_valid_request_target(target)
            || (version != "HTTP/1.1" && version != "HTTP/1.0")
        {
            return ReadRequestOutcome::Malformed;
        }
        let is_http_1_0 = version == "HTTP/1.0";

        let Ok((headers, framing)) =
            parse_headers_and_framing(header_lines, max_headers, max_header_bytes)
        else {
            return ReadRequestOutcome::Malformed;
        };

        // RFC 9112 §3.2: HTTP/1.1 requires exactly one valid Host header.
        let mut host_iter = headers.iter().filter(|(k, _)| k == "host");
        let first_host = host_iter.next();
        if host_iter.next().is_some() {
            return ReadRequestOutcome::Malformed;
        }
        let authority = match first_host {
            Some((_, raw_val)) => {
                let Ok(host_str) = std::str::from_utf8(raw_val) else {
                    return ReadRequestOutcome::Malformed;
                };
                if parse_authority(host_str, 80).is_err() {
                    return ReadRequestOutcome::Malformed;
                }
                host_str.to_owned()
            }
            None if version == "HTTP/1.1" => return ReadRequestOutcome::Malformed,
            None => "localhost".to_owned(),
        };

        // Validate Content-Length limit BEFORE answering `Expect: 100-continue`.
        if let BodyFraming::ContentLength(len) = framing
            && len > max_body_bytes
        {
            return ReadRequestOutcome::Malformed;
        }

        // RFC 9110 §10.1.1: Handle `Expect: 100-continue` on HTTP/1.1 requests after header and
        // size-limit validation and before reading the request body.
        let mut expects_100_continue = false;
        let mut has_unsupported_expect = false;
        for (k, v) in &headers {
            if k == "expect" {
                let Ok(s) = std::str::from_utf8(v) else {
                    return ReadRequestOutcome::Malformed;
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
            return ReadRequestOutcome::ExpectationFailed;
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
                return ReadRequestOutcome::ClosedCleanly;
            }
        }

        let (has_close, has_keep_alive) = connection_header_tokens(&headers);
        let client_keep_alive = is_keep_alive_version(version, has_close, has_keep_alive);

        let (body, trailers) = match framing {
            BodyFraming::Chunked => {
                let Ok((b, tr)) = self
                    .read_chunked_bounded(max_body_bytes, max_headers, max_header_bytes, deadline)
                    .await
                else {
                    return ReadRequestOutcome::Malformed;
                };
                let tr_opt = if tr.is_empty() { None } else { Some(tr) };
                (b, tr_opt)
            }
            BodyFraming::ContentLength(len) => {
                let Ok(b) = self.read_exact_bounded(len, deadline).await else {
                    return ReadRequestOutcome::Malformed;
                };
                (b, None)
            }
            BodyFraming::None => (Vec::new(), None),
        };

        ReadRequestOutcome::Request {
            req: HttpRequest {
                method: method.to_owned(),
                scheme: "http".into(),
                authority,
                path_with_query: target.to_owned(),
                headers,
                body,
            },
            trailers,
            client_keep_alive,
            is_http_1_0,
        }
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
    F: Fn() -> Result<WasiHostCtx>,
{
    let mut linker: NativeComponentLinker<WasiHostCtx> = NativeComponentLinker::new(engine);
    let wasi_cfg = config.wasi_config.clone().with_async_io(true);
    add_wasi_p2_with_config_async_to_linker(&mut linker, wasi_cfg, |ctx| ctx)?;

    listener.set_nonblocking(true).map_err(|e| {
        component_err(ComponentError::canon(format!(
            "failed to set HTTP listener non-blocking: {e}"
        )))
    })?;

    let ctrl = ServerControl::new(&config);
    let rt = AsyncComponentRuntime::new();
    let config_ref = &config;
    let linker_ref = &linker;
    let make_ctx_ref = &make_ctx;

    rt.run_local_set(|spawner| {
        let ctrl_root = Rc::clone(&ctrl);
        Box::pin(async move {
            let mut accept_err: Option<io::Error> = None;
            loop {
                match (AsyncAcceptFuture {
                    listener: &listener,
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
                        let conn_guard = ActiveConnGuard::new(Rc::clone(&conn_ctrl));
                        spawner.spawn(async move {
                            let _guard = conn_guard;
                            drive_http_connection_async(
                                engine,
                                component,
                                linker_ref,
                                stream,
                                config_ref,
                                make_ctx_ref,
                                conn_ctrl,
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

            // Wait for all active connections to finish writing in-flight responses cleanly.
            AsyncDrainConnectionsFuture { ctrl: &ctrl_root }.await;

            if let Some(e) = accept_err {
                return Err(component_err(ComponentError::canon(format!(
                    "HTTP listener accept failed: {e}"
                ))));
            }
            Ok(())
        })
    })
}

async fn drive_http_connection_async<F>(
    engine: &Engine,
    component: &NativeComponent,
    linker: &NativeComponentLinker<WasiHostCtx>,
    stream: TcpStream,
    config: &HttpServerConfig,
    make_ctx: &F,
    ctrl: Rc<ServerControl>,
) where
    F: Fn() -> Result<WasiHostCtx>,
{
    let mut conn = AsyncTcpConn::new(stream);
    let max_per_conn = config.max_requests_per_connection.max(1);
    let mut reqs_on_conn = 0usize;

    loop {
        if ctrl.should_stop_accepting() && conn.available().is_empty() {
            break;
        }
        let outcome = conn
            .read_next_request(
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

        let (req, req_trailers, client_keep_alive, is_http_1_0) = match outcome {
            ReadRequestOutcome::ClosedCleanly => break,
            ReadRequestOutcome::Malformed => {
                let (claimed, _) = ctrl.try_claim_request();
                if claimed {
                    let _ = conn
                        .write_all(
                            b"HTTP/1.1 400 Bad Request\r\ncontent-length: 11\r\nconnection: close\r\n\r\nBad Request",
                            config.write_timeout,
                        )
                        .await;
                }
                break;
            }
            ReadRequestOutcome::ExpectationFailed => {
                let (claimed, _) = ctrl.try_claim_request();
                if claimed {
                    let _ = conn
                        .write_all(
                            b"HTTP/1.1 417 Expectation Failed\r\ncontent-length: 18\r\nconnection: close\r\n\r\nExpectation Failed",
                            config.write_timeout,
                        )
                        .await;
                }
                break;
            }
            ReadRequestOutcome::Request {
                req,
                trailers,
                client_keep_alive,
                is_http_1_0,
            } => (req, trailers, client_keep_alive, is_http_1_0),
        };

        let (claimed, reached_cap) = ctrl.try_claim_request();
        if !claimed {
            break;
        }

        let req_method = req.method.clone();
        let (resp, resp_trailers) = match make_ctx() {
            Ok(ctx) => {
                let mut store = Store::new(engine, ctx);
                let call_res = match linker.instantiate(&mut store, component) {
                    Ok(inst) => match prepare_incoming_handler_call_with_options(
                        &inst,
                        req,
                        req_trailers,
                        config.wasi_config.max_http_headers,
                        config.wasi_config.max_http_header_bytes,
                    ) {
                        Ok((req_h, out_h, slot)) => match inst
                            .call_interface_async(
                                &mut store,
                                WASI_HTTP_INCOMING_HANDLER,
                                "handle",
                                &[ComponentVal::Own(req_h), ComponentVal::Own(out_h)],
                            )
                            .await
                        {
                            Ok(_) => finalize_incoming_handler_response_with_trailers(&slot),
                            Err(e) => Err(e),
                        },
                        Err(e) => Err(e),
                    },
                    Err(e) => Err(e),
                };
                match call_res {
                    Ok(r) => r,
                    Err(e) => (
                        HttpResponse {
                            status: 500,
                            headers: vec![("content-type".into(), b"text/plain".to_vec())],
                            body: format!("component error: {e}").into_bytes(),
                        },
                        None,
                    ),
                }
            }
            Err(e) => (
                HttpResponse {
                    status: 500,
                    headers: vec![("content-type".into(), b"text/plain".to_vec())],
                    body: format!("component error: {e}").into_bytes(),
                },
                None,
            ),
        };

        // Reject lone 1xx informational (or invalid) final handler status codes in single-response
        // HTTP/1.1 mode to prevent keep-alive request/response desynchronization.
        let (resp, resp_trailers, force_close) = if !(200..=599).contains(&resp.status) {
            (
                HttpResponse {
                    status: 500,
                    headers: vec![("content-type".into(), b"text/plain".to_vec())],
                    body: format!(
                        "invalid informational/final HTTP response status: {}",
                        resp.status
                    )
                    .into_bytes(),
                },
                None,
                true,
            )
        } else {
            (resp, resp_trailers, false)
        };

        reqs_on_conn += 1;
        let (resp_has_close, _) = connection_header_tokens(&resp.headers);
        let keep_alive = client_keep_alive
            && !is_http_1_0
            && !force_close
            && !resp_has_close
            && !reached_cap
            && !ctrl.is_shutdown()
            && reqs_on_conn < max_per_conn;

        let Ok(wire) = serialize_http1_response_with_options(
            &req_method,
            &resp,
            resp_trailers.as_deref(),
            keep_alive,
            is_http_1_0,
        ) else {
            break;
        };
        if conn.write_all(&wire, config.write_timeout).await.is_err() {
            break;
        }
        if !keep_alive {
            break;
        }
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
        let (mut server, _) = listener.accept().unwrap();
        server.set_nonblocking(true).unwrap();

        let ctrl_check = Rc::clone(&ctrl);
        let rt = AsyncComponentRuntime::new();
        rt.block_on(async move {
            let mut buf = Vec::new();
            let writer = thread::spawn(move || {
                thread::sleep(Duration::from_millis(45));
                client.write_all(b"hi").unwrap();
            });
            let n = AsyncReadMoreFuture {
                stream: &mut server,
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
        let (mut server2, _) = listener2.accept().unwrap();
        server2.set_nonblocking(true).unwrap();
        let ctrl_check2 = Rc::clone(&ctrl);
        rt.block_on(async move {
            let mut buf = Vec::new();
            let err = AsyncReadMoreFuture {
                stream: &mut server2,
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
        let (mut server3, _) = listener3.accept().unwrap();
        server3.set_nonblocking(true).unwrap();
        let mut buf3 = Vec::new();
        {
            let mut fut = AsyncReadMoreFuture {
                stream: &mut server3,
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
}
