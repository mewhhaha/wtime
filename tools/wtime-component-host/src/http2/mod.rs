//! Zero-dependency, `#![forbid(unsafe_code)]`, RFC-faithful multiplexed HTTP/2 (`h2` & `h2c`)
//! server, outbound client, and connection pool built directly on [`crate::AsyncComponentRuntime`]
//! and `wtime_wasi_host::OsReactor`.
//!
//! # Modules
//! - [`huffman`]: Complete RFC 7541 Appendix B Huffman encoder and strict decoder.
//! - [`hpack`]: RFC 7541 HPACK static/dynamic tables, integer codec, encoder/decoder, and strict
//!   RFC 9113 §8.2 / §8.3 request, response, and trailer header validation.
//! - [`frame`]: RFC 9113 binary frame parser/serializer, flow-control arithmetic,
//!   `HEADERS`+`CONTINUATION` contiguity enforcement, and anti-DoS guards (`CVE-2023-44487`
//!   rapid-reset protection, empty `DATA` flood protection, and control-frame flood limits).
//! - [`conn`]: Non-blocking reactor-driven [`H2Transport`] (plain `h2c` and optional `rustls` TLS
//!   ALPN `h2`), streaming body/trailer channels ([`H2BodyStream`], [`H2BodySender`]),
//!   multiplexed [`H2ServerConn`], multiplexed [`H2ClientConn`], and [`H2ClientPool`].

pub mod conn;
pub mod frame;
pub mod hpack;
pub mod huffman;

use std::fmt;
use std::io;
use std::time::Duration;

#[cfg(feature = "tls")]
pub(crate) use conn::H2StreamPermit;
pub use conn::{
    H2BodyChunk, H2BodySender, H2BodyStream, H2ClientConn, H2ClientPool, H2PoolKey,
    H2ResponseFuture, H2ResponseSender, H2SendCompletion, H2ServerConn, H2ShutdownHandle,
    H2Transport,
};
pub use frame::{
    AssembledFrame, ContinuationFrame, DEFAULT_INITIAL_WINDOW_SIZE, DataFrame, DoSGuard,
    FRAME_HEADER_LEN, Frame, GoAwayFrame, HeaderBlockAssembler, HeadersFrame, MAX_MAX_FRAME_SIZE,
    MAX_STREAM_ID, MAX_WINDOW_SIZE, MIN_MAX_FRAME_SIZE, PingFrame, PriorityFrame, PrioritySpec,
    PushPromiseFrame, RawFrameHeader, RstStreamFrame, Setting, SettingsFrame, WindowUpdateFrame,
    apply_initial_window_delta, apply_window_update, encode_frame, encode_header_block_frames,
    parse_frame, try_encode_frame,
};
pub use hpack::{
    DEFAULT_HEADER_TABLE_SIZE, DEFAULT_MAX_HEADER_LIST_SIZE, HEADER_ENTRY_OVERHEAD, HpackDecoder,
    HpackEncoder, MAX_DYNAMIC_TABLE_SIZE_UPDATES_PER_BLOCK, STATIC_TABLE, decode_hpack_int,
    encode_hpack_int, is_forbidden_connection_header, is_valid_h2_header_name,
    is_valid_h2_header_value, validate_request_headers, validate_response_headers,
    validate_trailers,
};
pub use huffman::{huffman_decode, huffman_encode, huffman_encode_into, huffman_encoded_len};

/// RFC 9113 §3.4 HTTP/2 client connection preface (`24` bytes).
pub const HTTP2_PREFACE: &[u8; 24] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

/// Returns `true` iff `bytes` begins with the complete 24-byte RFC 9113 HTTP/2 connection preface.
pub fn is_h2c_preface(bytes: &[u8]) -> bool {
    bytes.len() >= HTTP2_PREFACE.len() && bytes.starts_with(HTTP2_PREFACE)
}

/// Returns `true` iff `bytes` is a valid leading prefix of [`HTTP2_PREFACE`] (useful when sniffing
/// a newly accepted plaintext TCP stream before all 24 bytes have arrived).
pub fn is_h2c_preface_prefix(bytes: &[u8]) -> bool {
    let check = bytes.len().min(HTTP2_PREFACE.len());
    bytes[..check] == HTTP2_PREFACE[..check]
}

/// Returns the ALPN protocol preference list advertising HTTP/2 (`h2`) with HTTP/1.1 fallback
/// (`[b"h2", b"http/1.1"]`).
pub fn alpn_protocols_with_h2() -> Vec<Vec<u8>> {
    vec![b"h2".to_vec(), b"http/1.1".to_vec()]
}

// -----------------------------------------------------------------------------
// Error Codes & Error Type (RFC 9113 §7)
// -----------------------------------------------------------------------------

/// RFC 9113 §7 HTTP/2 32-bit error codes used in `GOAWAY` and `RST_STREAM` frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum H2ErrorCode {
    /// Graceful shutdown (`0x0`).
    NoError,
    /// Protocol error detected (`0x1`).
    ProtocolError,
    /// Implementation fault (`0x2`).
    InternalError,
    /// Flow-control limits exceeded (`0x3`).
    FlowControlError,
    /// Settings not acknowledged in time (`0x4`).
    SettingsTimeout,
    /// Frame received for closed stream (`0x5`).
    StreamClosed,
    /// Frame size incorrect (`0x6`).
    FrameSizeError,
    /// Stream not processed (`0x7`).
    RefusedStream,
    /// Stream cancelled (`0x8`).
    Cancel,
    /// Compression state not updated (`0x9`).
    CompressionError,
    /// TCP connection error for `CONNECT` method (`0xa`).
    ConnectError,
    /// Processing capacity exceeded / anti-DoS trigger (`0xb`).
    EnhanceYourCalm,
    /// Negotiated TLS parameters not acceptable (`0xc`).
    InadequateSecurity,
    /// Use HTTP/1.1 for the request (`0xd`).
    Http11Required,
    /// Unrecognized extension error code preserved verbatim per RFC 9113 §7.
    Unknown(u32),
}

impl H2ErrorCode {
    /// Converts a raw 32-bit wire error code into [`H2ErrorCode`].
    pub fn from_u32(code: u32) -> Self {
        match code {
            0x0 => Self::NoError,
            0x1 => Self::ProtocolError,
            0x2 => Self::InternalError,
            0x3 => Self::FlowControlError,
            0x4 => Self::SettingsTimeout,
            0x5 => Self::StreamClosed,
            0x6 => Self::FrameSizeError,
            0x7 => Self::RefusedStream,
            0x8 => Self::Cancel,
            0x9 => Self::CompressionError,
            0xa => Self::ConnectError,
            0xb => Self::EnhanceYourCalm,
            0xc => Self::InadequateSecurity,
            0xd => Self::Http11Required,
            other => Self::Unknown(other),
        }
    }

    /// Converts this error code to its 32-bit wire representation.
    pub fn as_u32(self) -> u32 {
        match self {
            Self::NoError => 0x0,
            Self::ProtocolError => 0x1,
            Self::InternalError => 0x2,
            Self::FlowControlError => 0x3,
            Self::SettingsTimeout => 0x4,
            Self::StreamClosed => 0x5,
            Self::FrameSizeError => 0x6,
            Self::RefusedStream => 0x7,
            Self::Cancel => 0x8,
            Self::CompressionError => 0x9,
            Self::ConnectError => 0xa,
            Self::EnhanceYourCalm => 0xb,
            Self::InadequateSecurity => 0xc,
            Self::Http11Required => 0xd,
            Self::Unknown(v) => v,
        }
    }
}

impl fmt::Display for H2ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoError => write!(f, "NO_ERROR(0x0)"),
            Self::ProtocolError => write!(f, "PROTOCOL_ERROR(0x1)"),
            Self::InternalError => write!(f, "INTERNAL_ERROR(0x2)"),
            Self::FlowControlError => write!(f, "FLOW_CONTROL_ERROR(0x3)"),
            Self::SettingsTimeout => write!(f, "SETTINGS_TIMEOUT(0x4)"),
            Self::StreamClosed => write!(f, "STREAM_CLOSED(0x5)"),
            Self::FrameSizeError => write!(f, "FRAME_SIZE_ERROR(0x6)"),
            Self::RefusedStream => write!(f, "REFUSED_STREAM(0x7)"),
            Self::Cancel => write!(f, "CANCEL(0x8)"),
            Self::CompressionError => write!(f, "COMPRESSION_ERROR(0x9)"),
            Self::ConnectError => write!(f, "CONNECT_ERROR(0xa)"),
            Self::EnhanceYourCalm => write!(f, "ENHANCE_YOUR_CALM(0xb)"),
            Self::InadequateSecurity => write!(f, "INADEQUATE_SECURITY(0xc)"),
            Self::Http11Required => write!(f, "HTTP_1_1_REQUIRED(0xd)"),
            Self::Unknown(v) => write!(f, "UNKNOWN(0x{v:x})"),
        }
    }
}

/// Scope of an [`H2Error`]: connection-wide, single-stream, or transport I/O.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum H2ErrorScope {
    /// Connection-level error requiring `GOAWAY` and connection teardown.
    Connection,
    /// Stream-level error affecting only the named stream via `RST_STREAM`.
    Stream(u32),
    /// Underlying transport/socket/TLS I/O failure.
    Io(io::ErrorKind),
}

/// Error returned by HTTP/2 HPACK, framing, validation, transport, server, and client operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct H2Error {
    /// Whether the failure is connection-wide, stream-scoped, or transport I/O.
    pub scope: H2ErrorScope,
    /// Associated RFC 9113 HTTP/2 error code.
    pub code: H2ErrorCode,
    /// Human-readable diagnostic message.
    pub message: String,
}

impl H2Error {
    /// Constructs a connection-scoped HTTP/2 error.
    pub fn connection(code: H2ErrorCode, message: impl Into<String>) -> Self {
        Self {
            scope: H2ErrorScope::Connection,
            code,
            message: message.into(),
        }
    }

    /// Constructs a stream-scoped HTTP/2 error for `stream_id`.
    pub fn stream(stream_id: u32, code: H2ErrorCode, message: impl Into<String>) -> Self {
        Self {
            scope: H2ErrorScope::Stream(stream_id),
            code,
            message: message.into(),
        }
    }

    /// Constructs a `PROTOCOL_ERROR` connection error.
    pub fn protocol(message: impl Into<String>) -> Self {
        Self::connection(H2ErrorCode::ProtocolError, message)
    }

    /// Wraps a `std::io::Error` into an I/O-scoped [`H2Error`].
    pub fn io(err: io::Error) -> Self {
        Self {
            scope: H2ErrorScope::Io(err.kind()),
            code: H2ErrorCode::InternalError,
            message: err.to_string(),
        }
    }

    /// Returns `true` if this error is connection-scoped.
    pub fn is_connection_error(&self) -> bool {
        matches!(self.scope, H2ErrorScope::Connection)
    }

    /// Returns the affected stream ID if this error is stream-scoped.
    pub fn stream_id(&self) -> Option<u32> {
        match self.scope {
            H2ErrorScope::Stream(id) => Some(id),
            _ => None,
        }
    }
}

impl From<io::Error> for H2Error {
    fn from(err: io::Error) -> Self {
        Self::io(err)
    }
}

impl fmt::Display for H2Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.scope {
            H2ErrorScope::Connection => {
                write!(f, "HTTP/2 connection error {}: {}", self.code, self.message)
            }
            H2ErrorScope::Stream(id) => {
                write!(
                    f,
                    "HTTP/2 stream {id} error {}: {}",
                    self.code, self.message
                )
            }
            H2ErrorScope::Io(kind) => write!(f, "HTTP/2 I/O error ({kind:?}): {}", self.message),
        }
    }
}

impl std::error::Error for H2Error {}

// -----------------------------------------------------------------------------
// Configuration & Anti-DoS Limits (`H2Config`)
// -----------------------------------------------------------------------------

/// Configuration and anti-DoS limits for HTTP/2 server and client connections.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct H2Config {
    /// Maximum simultaneous open streams advertised via `SETTINGS_MAX_CONCURRENT_STREAMS`
    /// (default: `100`).
    pub max_concurrent_streams: u32,
    /// Per-stream initial receive flow-control window advertised via
    /// `SETTINGS_INITIAL_WINDOW_SIZE` (default: `65,535`; max `2^31 - 1`).
    pub initial_window_size: u32,
    /// Connection-level receive flow-control window target (default: `1,048,576`, i.e. `1 MiB`;
    /// must be `>= 65,535` and `<= 2^31 - 1`).
    pub connection_window_size: u32,
    /// Maximum inbound frame payload size advertised via `SETTINGS_MAX_FRAME_SIZE` (default:
    /// `16,384`; valid range `16,384..=16,777,215`).
    pub max_frame_size: u32,
    /// Maximum decoded header list size advertised via `SETTINGS_MAX_HEADER_LIST_SIZE` (default:
    /// `65,536` octets).
    pub max_header_list_size: u32,
    /// HPACK dynamic table size advertised via `SETTINGS_HEADER_TABLE_SIZE` (default: `4,096`).
    pub header_table_size: u32,
    /// Maximum contiguous `CONTINUATION` frames allowed per header block (default: `16`).
    pub max_continuation_frames: usize,
    /// Maximum received `RST_STREAM` frames within [`Self::rst_stream_window`] before terminating
    /// the connection with `GOAWAY(ENHANCE_YOUR_CALM)` (`CVE-2023-44487` protection; default:
    /// `100`).
    pub max_rst_streams_per_window: usize,
    /// Sliding time window for [`Self::max_rst_streams_per_window`] (default: `10s`).
    pub rst_stream_window: Duration,
    /// Maximum consecutive empty `DATA` frames without `END_STREAM` before `ENHANCE_YOUR_CALM`
    /// (default: `32`).
    pub max_empty_data_frames: usize,
    /// Maximum control/unknown frames processed without forward application progress before
    /// `ENHANCE_YOUR_CALM` (default: `1,000`).
    pub max_control_frames_without_progress: usize,
    /// Maximum queued outbound control frames (guards against `PING`/`SETTINGS` ACK floods;
    /// default: `1,024`).
    pub max_outbound_control_queue: usize,
    /// Per-connection I/O idle/operation timeout (default: `30s`).
    pub io_timeout: Duration,
    /// Optional per-stream request-body read stall timeout on servers (default: `None`).
    ///
    /// When set, an open server stream expecting request body bytes or trailers that makes no
    /// inbound read progress for this duration is reset individually with `RST_STREAM(CANCEL)`
    /// even if sibling streams on the same connection remain active.
    pub stream_read_timeout: Option<Duration>,
    /// Optional per-stream response-body write stall timeout on servers (default: `None`).
    ///
    /// When set, an open server stream with queued response bytes that makes no outbound write or
    /// flow-control progress for this duration is reset individually with `RST_STREAM(CANCEL)`
    /// even if sibling streams on the same connection remain active.
    pub stream_write_timeout: Option<Duration>,
    /// Maximum duration to wait for active streams to complete during graceful `GOAWAY` drain
    /// (default: `5s`).
    pub goaway_drain_timeout: Duration,
}

impl Default for H2Config {
    fn default() -> Self {
        Self {
            max_concurrent_streams: 100,
            initial_window_size: DEFAULT_INITIAL_WINDOW_SIZE,
            connection_window_size: 1_048_576,
            max_frame_size: MIN_MAX_FRAME_SIZE,
            max_header_list_size: DEFAULT_MAX_HEADER_LIST_SIZE as u32,
            header_table_size: DEFAULT_HEADER_TABLE_SIZE as u32,
            max_continuation_frames: 16,
            max_rst_streams_per_window: 100,
            rst_stream_window: Duration::from_secs(10),
            max_empty_data_frames: 32,
            max_control_frames_without_progress: 1_000,
            max_outbound_control_queue: 1_024,
            io_timeout: Duration::from_secs(30),
            stream_read_timeout: None,
            stream_write_timeout: None,
            goaway_drain_timeout: Duration::from_secs(5),
        }
    }
}

impl H2Config {
    /// Clamps configurable RFC parameters into their legal RFC 9113 bounds.
    pub(crate) fn normalized(&self) -> Self {
        let mut cfg = self.clone();
        cfg.initial_window_size = cfg.initial_window_size.min(MAX_WINDOW_SIZE);
        cfg.connection_window_size = cfg
            .connection_window_size
            .clamp(DEFAULT_INITIAL_WINDOW_SIZE, MAX_WINDOW_SIZE);
        cfg.max_frame_size = cfg
            .max_frame_size
            .clamp(MIN_MAX_FRAME_SIZE, MAX_MAX_FRAME_SIZE);
        cfg.max_header_list_size = cfg.max_header_list_size.max(256);
        cfg
    }
}

// -----------------------------------------------------------------------------
// Message Types (`H2Header`, `H2RequestHead`, `H2ResponseHead`)
// -----------------------------------------------------------------------------

/// An HTTP/2 header field name/value pair.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct H2Header {
    /// Lowercase ASCII header field name.
    pub name: String,
    /// Raw header field value bytes.
    pub value: Vec<u8>,
}

impl H2Header {
    /// Constructs a new [`H2Header`] from a header name and byte value.
    pub fn new(name: impl Into<String>, value: impl Into<Vec<u8>>) -> Self {
        Self {
            name: name.into(),
            value: value.into(),
        }
    }

    /// Returns the header value as UTF-8 if valid.
    pub fn value_str(&self) -> Option<&str> {
        std::str::from_utf8(&self.value).ok()
    }
}

/// Decoded or outgoing HTTP/2 request header block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct H2RequestHead {
    /// `:method` pseudo-header (e.g. `"GET"`, `"POST"`).
    pub method: String,
    /// `:scheme` pseudo-header (e.g. `"http"`, `"https"`; empty for `CONNECT`).
    pub scheme: String,
    /// `:authority` pseudo-header (e.g. `"example.com:8443"`).
    pub authority: String,
    /// `:path` pseudo-header (e.g. `"/api/items?limit=10"`; empty for `CONNECT`).
    pub path: String,
    /// Regular request headers (excluding pseudo-headers).
    pub headers: Vec<H2Header>,
    /// Whether `END_STREAM` was set on the opening `HEADERS` frame (no request body/trailers).
    pub end_stream: bool,
}

impl H2RequestHead {
    /// Convenience constructor for a `GET` request with `end_stream = true`.
    pub fn get(
        scheme: impl Into<String>,
        authority: impl Into<String>,
        path: impl Into<String>,
    ) -> Self {
        Self {
            method: "GET".to_string(),
            scheme: scheme.into(),
            authority: authority.into(),
            path: path.into(),
            headers: Vec::new(),
            end_stream: true,
        }
    }

    /// Convenience constructor for a `POST` request with `end_stream = false`.
    pub fn post(
        scheme: impl Into<String>,
        authority: impl Into<String>,
        path: impl Into<String>,
    ) -> Self {
        Self {
            method: "POST".to_string(),
            scheme: scheme.into(),
            authority: authority.into(),
            path: path.into(),
            headers: Vec::new(),
            end_stream: false,
        }
    }
}

/// Decoded or outgoing HTTP/2 response header block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct H2ResponseHead {
    /// `:status` HTTP status code (e.g. `200`, `404`).
    pub status: u16,
    /// Regular response headers (excluding `:status`).
    pub headers: Vec<H2Header>,
    /// Whether `END_STREAM` was set on the response `HEADERS` frame (no response body/trailers).
    pub end_stream: bool,
}

impl H2ResponseHead {
    /// Convenience constructor for a response with `status` and empty header list.
    pub fn new(status: u16, end_stream: bool) -> Self {
        Self {
            status,
            headers: Vec::new(),
            end_stream,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn huffman_table_satisfies_exact_kraft_equality_and_all_byte_round_trip() {
        let kraft: u64 = huffman::HUFFMAN_TABLE
            .iter()
            .map(|&(_, bits)| 1u64 << (30 - u32::from(bits)))
            .sum();
        assert_eq!(kraft, 1u64 << 30);

        let all_bytes: Vec<u8> = (0u8..=255u8).collect();
        let encoded = huffman_encode(&all_bytes);
        assert_eq!(encoded.len(), huffman_encoded_len(&all_bytes));
        let decoded = huffman_decode(&encoded, 1024).expect("all 256 byte symbols decode");
        assert_eq!(decoded, all_bytes);
    }

    #[test]
    fn huffman_decoder_rejects_eos_overlong_padding_zero_padding_and_truncation() {
        // Explicit 30-bit EOS symbol (0x3fffffff) padded with 2 ones -> 0xff, 0xff, 0xff, 0xff.
        let err = huffman_decode(&[0xff, 0xff, 0xff, 0xff], 64).unwrap_err();
        assert_eq!(err.code, H2ErrorCode::CompressionError);

        // 8 bits of all-1 padding (0xff) exceeds 7-bit maximum padding.
        let err = huffman_decode(&[0xff], 64).unwrap_err();
        assert_eq!(err.code, H2ErrorCode::CompressionError);

        // '0' is 5-bit code 00000; valid padding is 111 -> 0x07. Zero padding 0x00 must fail.
        assert_eq!(huffman_decode(&[0x07], 64).unwrap(), b"0");
        let err = huffman_decode(&[0x00], 64).unwrap_err();
        assert_eq!(err.code, H2ErrorCode::CompressionError);

        // Truncated 10-bit code ('!' = 0x3f8 = 1111111000) cut to 8 bits (0xfe) must fail.
        let err = huffman_decode(&[0xfe], 64).unwrap_err();
        assert_eq!(err.code, H2ErrorCode::CompressionError);
    }

    #[test]
    fn preface_and_alpn_helpers_behave_as_documented() {
        assert!(is_h2c_preface(HTTP2_PREFACE));
        assert!(is_h2c_preface(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\nextra"));
        assert!(!is_h2c_preface(b"GET / HTTP/1.1\r\n\r\n"));
        assert!(!is_h2c_preface(&HTTP2_PREFACE[..23]));
        assert!(is_h2c_preface_prefix(&HTTP2_PREFACE[..10]));
        assert!(!is_h2c_preface_prefix(b"GET / "));
        assert_eq!(
            alpn_protocols_with_h2(),
            vec![b"h2".to_vec(), b"http/1.1".to_vec()]
        );
    }

    #[test]
    fn raw_frame_header_masks_reserved_stream_id_bit() {
        let raw = [0x00, 0x00, 0x04, 0x08, 0x00, 0x80, 0x00, 0x00, 0x05];
        let hdr = RawFrameHeader::parse(&raw).expect("9-byte header");
        assert_eq!(hdr.length, 4);
        assert_eq!(hdr.frame_type, frame::FRAME_TYPE_WINDOW_UPDATE);
        assert_eq!(hdr.stream_id, 5);

        let mut reencoded = Vec::new();
        hdr.encode(&mut reencoded);
        assert_eq!(reencoded[5] & 0x80, 0);
        assert_eq!(&reencoded[5..9], &5u32.to_be_bytes());
    }

    #[test]
    fn hpack_int_overflow_and_overlong_encoding_rejected() {
        let mut pos = 0;
        let err =
            decode_hpack_int(&[0x1f, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01], &mut pos, 5).unwrap_err();
        assert_eq!(err.code, H2ErrorCode::CompressionError);

        // Overlong zero continuation chain.
        let mut pos = 0;
        let err = decode_hpack_int(
            &[0x1f, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x00],
            &mut pos,
            5,
        )
        .unwrap_err();
        assert_eq!(err.code, H2ErrorCode::CompressionError);
    }

    #[test]
    fn h2_config_normalized_clamps_rfc_bounds() {
        let cfg = H2Config {
            initial_window_size: u32::MAX,
            connection_window_size: 1024,
            max_frame_size: 100,
            max_header_list_size: 1,
            ..H2Config::default()
        }
        .normalized();
        assert_eq!(cfg.initial_window_size, MAX_WINDOW_SIZE);
        assert_eq!(cfg.connection_window_size, DEFAULT_INITIAL_WINDOW_SIZE);
        assert_eq!(cfg.max_frame_size, MIN_MAX_FRAME_SIZE);
        assert_eq!(cfg.max_header_list_size, 256);
    }
}
