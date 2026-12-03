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

use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::task::Waker;
use std::thread;
use std::time::{Duration, Instant};

use wtime_aot_host::{AsContextMut, Engine, Result, Store};
use wtime_component::{
    ComponentError, ComponentFuncType, ComponentType, ComponentVal, ResourceHandle, ResourceTypeId,
    ValType, VariantCase, WasiP2Types, fresh_resource_type_id,
};
use wtime_wasi_host::WasiHostCtx;

use crate::async_rt::ComponentCallAsync;
use crate::instance::{NativeComponent, NativeComponentInstance};
use crate::linker::NativeComponentLinker;
use crate::resource::{NativeResourceDestructor, component_err};
use crate::wasi_net::{WasiNetPolicy, WasiP2Config};
use crate::wasi_p2::{
    MemoryInputStreamBuffer, MemoryOutputStreamBuffer, WasiInputStream, WasiOutputStream,
    WasiPollable, add_wasi_p2_with_config_to_linker,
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
    /// Read timeout per accepted TCP client connection.
    pub read_timeout: Duration,
    /// Write timeout per accepted TCP client connection.
    pub write_timeout: Duration,
    /// Optional cooperative shutdown flag polled by the accept loop.
    pub shutdown: Option<Arc<AtomicBool>>,
}

impl Default for HttpServerConfig {
    fn default() -> Self {
        Self {
            wasi_config: WasiP2Config::default(),
            max_requests: None,
            read_timeout: Duration::from_secs(15),
            write_timeout: Duration::from_secs(15),
            shutdown: None,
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

/// Parses a strict HTTP/1.1 response from `reader`.
pub(crate) fn parse_http1_response<R: Read>(
    reader: R,
    request_method_is_head: bool,
    max_headers: usize,
    max_header_bytes: usize,
    max_body_bytes: usize,
) -> HttpResponseOutcome {
    let mut br = BoundedReader::new(reader);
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

    let no_body_status =
        request_method_is_head || (100..200).contains(&status) || status == 204 || status == 304;
    let (body, trailers) = if no_body_status {
        (Vec::new(), None)
    } else {
        match framing {
            BodyFraming::Chunked => {
                let (b, tr) =
                    br.read_chunked_bounded(max_body_bytes, max_headers, max_header_bytes)?;
                let tr_opt = if tr.is_empty() { None } else { Some(tr) };
                (b, tr_opt)
            }
            BodyFraming::ContentLength(len) => {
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

    Ok((
        HttpResponse {
            status,
            headers,
            body,
        },
        trailers,
    ))
}

/// Parses a strict HTTP/1.1 request from `reader` (used by [`serve_wasi_http`]).
pub(crate) fn parse_http1_request<R: Read>(
    reader: R,
    max_headers: usize,
    max_header_bytes: usize,
    max_body_bytes: usize,
) -> std::result::Result<HttpRequest, HttpErrorCode> {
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

    let authority = headers
        .iter()
        .find(|(k, _)| k == "host")
        .and_then(|(_, v)| std::str::from_utf8(v).ok())
        .unwrap_or("localhost")
        .to_owned();

    let body = match framing {
        BodyFraming::Chunked => {
            let (b, _) = br.read_chunked_bounded(max_body_bytes, max_headers, max_header_bytes)?;
            b
        }
        BodyFraming::ContentLength(len) => {
            if len > max_body_bytes {
                return Err(HttpErrorCode::HttpRequestBodySize(Some(
                    max_body_bytes as u64,
                )));
            }
            br.read_exact_bounded(len)?
        }
        BodyFraming::None => Vec::new(),
    };

    Ok(HttpRequest {
        method: method.to_owned(),
        scheme: "http".into(),
        authority,
        path_with_query: target.to_owned(),
        headers,
        body,
    })
}

/// Serializes an outbound HTTP/1.1 request, re-checking for CRLF injection and conflicting framing.
pub(crate) fn serialize_http1_request(
    method: &str,
    path_with_query: &str,
    authority: &str,
    headers: &[(String, Vec<u8>)],
    body: &[u8],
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
    if !body.is_empty() || has_cl {
        let _ = write!(&mut out, "content-length: {}\r\n", body.len());
    }
    if !has_connection {
        out.extend_from_slice(b"connection: close\r\n");
    }
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(body);
    Ok(out)
}

/// Serializes an HTTP/1.1 response, enforcing header syntax safety.
pub(crate) fn serialize_http1_response(
    resp: &HttpResponse,
) -> std::result::Result<Vec<u8>, HttpErrorCode> {
    if !(100..=599).contains(&resp.status) {
        return Err(HttpErrorCode::HttpProtocolError);
    }
    let reason = status_reason(resp.status);
    let mut out = Vec::with_capacity(128 + resp.body.len());
    let _ = write!(&mut out, "HTTP/1.1 {} {reason}\r\n", resp.status);
    let mut has_connection = false;
    for (k, v) in &resp.headers {
        if !is_valid_http_header_name(k) || !is_valid_http_header_value(v) {
            return Err(HttpErrorCode::HttpProtocolError);
        }
        if k.eq_ignore_ascii_case("content-length") || k.eq_ignore_ascii_case("transfer-encoding") {
            continue;
        }
        if k.eq_ignore_ascii_case("connection") {
            has_connection = true;
        }
        out.extend_from_slice(k.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(v);
        out.extend_from_slice(b"\r\n");
    }
    let _ = write!(&mut out, "content-length: {}\r\n", resp.body.len());
    if !has_connection {
        out.extend_from_slice(b"connection: close\r\n");
    }
    out.extend_from_slice(b"\r\n");
    out.extend_from_slice(&resp.body);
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
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Status",
    }
}

// -----------------------------------------------------------------------------
// WASI HTTP 0.2.0 Types & Error Code
// -----------------------------------------------------------------------------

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
    HttpRequestDenied,
    HttpRequestBodySize(Option<u64>),
    HttpResponseIncomplete,
    HttpResponseHeaderSectionSize(Option<u32>),
    HttpResponseBodySize(Option<u64>),
    HttpResponseTrailerSectionSize(Option<u32>),
    HttpResponseTransferCoding(Option<String>),
    HttpResponseTimeout,
    HttpProtocolError,
    InternalError(Option<String>),
}

impl HttpErrorCode {
    fn to_val(&self) -> ComponentVal {
        match self {
            Self::DnsTimeout => ComponentVal::variant(0, "DNS-timeout", None),
            Self::DestinationNotFound => ComponentVal::variant(2, "destination-not-found", None),
            Self::DestinationIpProhibited => {
                ComponentVal::variant(4, "destination-IP-prohibited", None)
            }
            Self::ConnectionRefused => ComponentVal::variant(6, "connection-refused", None),
            Self::ConnectionTerminated => ComponentVal::variant(7, "connection-terminated", None),
            Self::ConnectionTimeout => ComponentVal::variant(8, "connection-timeout", None),
            Self::ConnectionReadTimeout => {
                ComponentVal::variant(9, "connection-read-timeout", None)
            }
            Self::ConnectionWriteTimeout => {
                ComponentVal::variant(10, "connection-write-timeout", None)
            }
            Self::ConnectionLimitReached => {
                ComponentVal::variant(11, "connection-limit-reached", None)
            }
            Self::TlsProtocolError => ComponentVal::variant(12, "TLS-protocol-error", None),
            Self::HttpRequestDenied => ComponentVal::variant(15, "HTTP-request-denied", None),
            Self::HttpRequestBodySize(n) => ComponentVal::variant(
                17,
                "HTTP-request-body-size",
                Some(match n {
                    Some(v) => ComponentVal::some(ComponentVal::U64(*v)),
                    None => ComponentVal::none(),
                }),
            ),
            Self::HttpResponseIncomplete => {
                ComponentVal::variant(22, "HTTP-response-incomplete", None)
            }
            Self::HttpResponseHeaderSectionSize(n) => ComponentVal::variant(
                23,
                "HTTP-response-header-section-size",
                Some(match n {
                    Some(v) => ComponentVal::some(ComponentVal::U32(*v)),
                    None => ComponentVal::none(),
                }),
            ),
            Self::HttpResponseBodySize(n) => ComponentVal::variant(
                25,
                "HTTP-response-body-size",
                Some(match n {
                    Some(v) => ComponentVal::some(ComponentVal::U64(*v)),
                    None => ComponentVal::none(),
                }),
            ),
            Self::HttpResponseTrailerSectionSize(n) => ComponentVal::variant(
                26,
                "HTTP-response-trailer-section-size",
                Some(match n {
                    Some(v) => ComponentVal::some(ComponentVal::U32(*v)),
                    None => ComponentVal::none(),
                }),
            ),
            Self::HttpResponseTransferCoding(s) => ComponentVal::variant(
                28,
                "HTTP-response-transfer-coding",
                Some(match s {
                    Some(v) => ComponentVal::some(ComponentVal::String(v.clone())),
                    None => ComponentVal::none(),
                }),
            ),
            Self::HttpResponseTimeout => ComponentVal::variant(30, "HTTP-response-timeout", None),
            Self::HttpProtocolError => ComponentVal::variant(32, "HTTP-protocol-error", None),
            Self::InternalError(msg) => ComponentVal::variant(
                35,
                "internal-error",
                Some(match msg {
                    Some(m) => ComponentVal::some(ComponentVal::String(m.clone())),
                    None => ComponentVal::none(),
                }),
            ),
        }
    }
}

fn io_err_to_http_error(err: io::Error) -> HttpErrorCode {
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

fn http_error_code_type() -> ValType {
    ValType::Variant(vec![
        VariantCase {
            name: "DNS-timeout".into(),
            ty: None,
        },
        VariantCase {
            name: "DNS-error".into(),
            ty: Some(dns_error_payload_type()),
        },
        VariantCase {
            name: "destination-not-found".into(),
            ty: None,
        },
        VariantCase {
            name: "destination-unavailable".into(),
            ty: None,
        },
        VariantCase {
            name: "destination-IP-prohibited".into(),
            ty: None,
        },
        VariantCase {
            name: "destination-IP-unroutable".into(),
            ty: None,
        },
        VariantCase {
            name: "connection-refused".into(),
            ty: None,
        },
        VariantCase {
            name: "connection-terminated".into(),
            ty: None,
        },
        VariantCase {
            name: "connection-timeout".into(),
            ty: None,
        },
        VariantCase {
            name: "connection-read-timeout".into(),
            ty: None,
        },
        VariantCase {
            name: "connection-write-timeout".into(),
            ty: None,
        },
        VariantCase {
            name: "connection-limit-reached".into(),
            ty: None,
        },
        VariantCase {
            name: "TLS-protocol-error".into(),
            ty: None,
        },
        VariantCase {
            name: "TLS-certificate-error".into(),
            ty: None,
        },
        VariantCase {
            name: "TLS-alert-received".into(),
            ty: Some(tls_alert_payload_type()),
        },
        VariantCase {
            name: "HTTP-request-denied".into(),
            ty: None,
        },
        VariantCase {
            name: "HTTP-request-length-required".into(),
            ty: None,
        },
        VariantCase {
            name: "HTTP-request-body-size".into(),
            ty: Some(ValType::option(ValType::U64)),
        },
        VariantCase {
            name: "HTTP-request-trailer-section-size".into(),
            ty: Some(ValType::option(ValType::U32)),
        },
        VariantCase {
            name: "HTTP-request-trailer-size".into(),
            ty: Some(field_size_payload_type()),
        },
        VariantCase {
            name: "HTTP-request-header-section-size".into(),
            ty: Some(ValType::option(ValType::U32)),
        },
        VariantCase {
            name: "HTTP-request-header-size".into(),
            ty: Some(ValType::option(field_size_payload_type())),
        },
        VariantCase {
            name: "HTTP-response-incomplete".into(),
            ty: None,
        },
        VariantCase {
            name: "HTTP-response-header-section-size".into(),
            ty: Some(ValType::option(ValType::U32)),
        },
        VariantCase {
            name: "HTTP-response-header-size".into(),
            ty: Some(field_size_payload_type()),
        },
        VariantCase {
            name: "HTTP-response-body-size".into(),
            ty: Some(ValType::option(ValType::U64)),
        },
        VariantCase {
            name: "HTTP-response-trailer-section-size".into(),
            ty: Some(ValType::option(ValType::U32)),
        },
        VariantCase {
            name: "HTTP-response-trailer-size".into(),
            ty: Some(field_size_payload_type()),
        },
        VariantCase {
            name: "HTTP-response-transfer-coding".into(),
            ty: Some(ValType::option(ValType::String)),
        },
        VariantCase {
            name: "HTTP-response-content-coding".into(),
            ty: Some(ValType::option(ValType::String)),
        },
        VariantCase {
            name: "HTTP-response-timeout".into(),
            ty: None,
        },
        VariantCase {
            name: "HTTP-upgrade-failed".into(),
            ty: None,
        },
        VariantCase {
            name: "HTTP-protocol-error".into(),
            ty: None,
        },
        VariantCase {
            name: "loop-detected".into(),
            ty: None,
        },
        VariantCase {
            name: "configuration-error".into(),
            ty: None,
        },
        VariantCase {
            name: "internal-error".into(),
            ty: Some(ValType::option(ValType::String)),
        },
    ])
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
    stream_taken: bool,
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
    _guard: Option<InflightHttpGuard>,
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
// Outbound HTTP/1.1 Execution (Policy-Enforced)
// -----------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn spawn_outbound_http_request(
    method: String,
    scheme: String,
    authority: String,
    path_with_query: String,
    headers: Vec<(String, Vec<u8>)>,
    body_buf: Arc<Mutex<MemoryOutputStreamBuffer>>,
    body_taken: bool,
    policy: WasiNetPolicy,
    connect_timeout: Duration,
    io_timeout: Duration,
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
        _guard: Some(guard),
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
            body_taken,
            &policy,
            connect_timeout,
            io_timeout,
            max_headers,
            max_header_bytes,
            max_body_bytes,
        );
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
    body_taken: bool,
    policy: &WasiNetPolicy,
    connect_timeout: Duration,
    io_timeout: Duration,
    max_headers: usize,
    max_header_bytes: usize,
    max_body_bytes: usize,
) -> HttpResponseOutcome {
    let default_port = if scheme.eq_ignore_ascii_case("http") {
        80
    } else if scheme.eq_ignore_ascii_case("https") {
        return Err(HttpErrorCode::TlsProtocolError);
    } else {
        return Err(HttpErrorCode::HttpProtocolError);
    };

    let (host, port) = parse_authority(authority, default_port)?;
    if !policy.permits_host_port(&host, port) {
        return Err(HttpErrorCode::HttpRequestDenied);
    }

    // Wait briefly if caller took outgoing-body and finishes it shortly after handle().
    let body = if body_taken {
        let deadline = Instant::now() + io_timeout;
        loop {
            let guard = body_buf.lock().unwrap_or_else(|e| e.into_inner());
            if guard.finished || Instant::now() >= deadline {
                break guard.data.clone();
            }
            drop(guard);
            thread::sleep(Duration::from_millis(1));
        }
    } else {
        body_buf
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .data
            .clone()
    };

    if body.len() > max_body_bytes {
        return Err(HttpErrorCode::HttpRequestBodySize(Some(
            max_body_bytes as u64,
        )));
    }

    let wire = serialize_http1_request(method, path_with_query, authority, headers, &body)?;

    // Resolve destination addresses and validate every resolved IP against policy (DNS-rebinding protection).
    let addrs: Vec<std::net::SocketAddr> = (host.as_str(), port)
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
        match TcpStream::connect_timeout(&addr, connect_timeout) {
            Ok(s) => {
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
    let mut stream = connected.ok_or(last_err)?;
    let _ = stream.set_read_timeout(Some(io_timeout));
    let _ = stream.set_write_timeout(Some(io_timeout));
    stream.write_all(&wire).map_err(|e| match e.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => {
            HttpErrorCode::ConnectionWriteTimeout
        }
        _ => HttpErrorCode::ConnectionTerminated,
    })?;
    let _ = stream.flush();

    parse_http1_response(
        stream,
        method.eq_ignore_ascii_case("HEAD"),
        max_headers,
        max_header_bytes,
        max_body_bytes,
    )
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
                    let bh = res.new_host_own(
                        out_body_ty,
                        HttpOutgoingBody {
                            buf,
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
                if let Some(ComponentVal::Option(Some(tr_val))) = args.get(1) {
                    let tr_h = expect_handle(Some(tr_val))?;
                    let _ = ctx.with_resources(|res| res.drop_handle(fields_ty, tr_h.table_id))?;
                }
                ctx.with_resources(|res| {
                    let buf = Arc::clone(
                        &res.get_payload::<HttpOutgoingBody>(out_body_ty, h.table_id)?
                            .buf,
                    );
                    {
                        let mut g = buf.lock().unwrap_or_else(|e| e.into_inner());
                        g.finished = true;
                        g.closed = true;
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
                let (opt_connect, opt_io) = match args.get(1) {
                    Some(ComponentVal::Option(Some(opt_val))) => {
                        let oh = expect_handle(Some(opt_val))?;
                        ctx.with_resources(|res| {
                            let o = res.get_payload::<HttpRequestOptions>(opts_ty, oh.table_id)?;
                            let ct = o.connect_timeout_ns.map(Duration::from_nanos);
                            let io_t = o
                                .first_byte_timeout_ns
                                .or(o.between_bytes_timeout_ns)
                                .map(Duration::from_nanos);
                            let _ = res.drop_handle(opts_ty, oh.table_id)?;
                            Ok((ct, io_t))
                        })?
                    }
                    _ => (None, None),
                };

                let (method, scheme, authority, path_with_query, headers, body_buf, body_taken) =
                    ctx.with_resources(|res| {
                        let r =
                            res.get_payload::<HttpOutgoingRequest>(out_req_ty, req_h.table_id)?;
                        let tuple = (
                            r.method.clone(),
                            r.scheme.clone().unwrap_or_else(|| "http".into()),
                            r.authority.clone(),
                            r.path_with_query.clone().unwrap_or_else(|| "/".into()),
                            r.headers.entries.clone(),
                            Arc::clone(&r.body_buf),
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
                    return Ok(Some(ComponentVal::err(Some(
                        HttpErrorCode::TlsProtocolError.to_val(),
                    ))));
                } else if scheme.eq_ignore_ascii_case("http") {
                    80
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
                let eff_io = opt_io.unwrap_or(io_timeout).min(io_timeout);

                let future_state = spawn_outbound_http_request(
                    method,
                    scheme,
                    authority,
                    path_with_query,
                    headers,
                    body_buf,
                    body_taken,
                    policy.clone(),
                    eff_connect,
                    eff_io,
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
    let (req_ty, outparam_ty) = resolve_incoming_handler_resource_ids(instance)?;
    let fields = HttpFields::from_entries(request.headers, true, 256, 64 * 1024).map_err(|_| {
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
                trailers: None,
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

fn finalize_incoming_handler_response(
    slot: &Arc<Mutex<Option<std::result::Result<HttpResponseSlot, String>>>>,
) -> Result<HttpResponse> {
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
            let body = resp
                .body_buf
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .data
                .clone();
            Ok(HttpResponse {
                status: resp.status,
                headers: resp.headers,
                body,
            })
        }
        Err(msg) => Err(component_err(ComponentError::canon(msg))),
    }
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

/// Runs a zero-dependency HTTP/1.1 server on `listener`, dispatching each incoming HTTP request
/// to a fresh [`NativeComponentInstance`] of `component` via [`run_wasi_http_incoming_handler`].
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
    let mut linker: NativeComponentLinker<WasiHostCtx> = NativeComponentLinker::new(engine);
    add_wasi_p2_with_config_to_linker(&mut linker, config.wasi_config.clone(), |ctx| ctx)?;

    if config.shutdown.is_some() {
        let _ = listener.set_nonblocking(true);
    }

    let mut handled = 0usize;
    loop {
        if let Some(max) = config.max_requests
            && handled >= max
        {
            return Ok(());
        }
        if let Some(ref flag) = config.shutdown
            && flag.load(Ordering::Acquire)
        {
            return Ok(());
        }

        let stream = match listener.accept() {
            Ok((s, _peer)) => s,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(5));
                continue;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                return Err(component_err(ComponentError::canon(format!(
                    "HTTP listener accept failed: {e}"
                ))));
            }
        };

        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(config.read_timeout));
        let _ = stream.set_write_timeout(Some(config.write_timeout));

        handle_http_connection(engine, component, &linker, stream, &config, &make_ctx);
        handled += 1;
    }
}

fn handle_http_connection<F>(
    engine: &Engine,
    component: &NativeComponent,
    linker: &NativeComponentLinker<WasiHostCtx>,
    mut stream: TcpStream,
    config: &HttpServerConfig,
    make_ctx: &F,
) where
    F: Fn() -> WasiHostCtx,
{
    let reader = match stream.try_clone() {
        Ok(r) => r,
        Err(_) => return,
    };
    let req = match parse_http1_request(
        reader,
        config.wasi_config.max_http_headers,
        config.wasi_config.max_http_header_bytes,
        config.wasi_config.max_http_body_bytes,
    ) {
        Ok(r) => r,
        Err(_) => {
            let _ = stream.write_all(
                b"HTTP/1.1 400 Bad Request\r\ncontent-length: 11\r\nconnection: close\r\n\r\nBad Request",
            );
            let _ = stream.flush();
            return;
        }
    };

    let mut store = Store::new(engine, make_ctx());
    let resp = match linker
        .instantiate(&mut store, component)
        .and_then(|inst| run_wasi_http_incoming_handler(&mut store, &inst, req))
    {
        Ok(r) => r,
        Err(e) => HttpResponse {
            status: 500,
            headers: vec![("content-type".into(), b"text/plain".to_vec())],
            body: format!("component error: {e}").into_bytes(),
        },
    };

    if let Ok(wire) = serialize_http1_response(&resp) {
        let _ = stream.write_all(&wire);
        let _ = stream.flush();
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
}
