//! RFC 9113 HTTP/2 binary framing, flow-control arithmetic, `HEADERS`+`CONTINUATION` contiguity
//! enforcement, and anti-DoS guards (including CVE-2023-44487 rapid-reset protection).

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use super::{H2Config, H2Error, H2ErrorCode};

/// Length of an RFC 9113 §4.1 HTTP/2 frame header in bytes.
pub const FRAME_HEADER_LEN: usize = 9;

/// Default RFC 9113 §6.9.2 initial flow-control window size (`65,535` bytes).
pub const DEFAULT_INITIAL_WINDOW_SIZE: u32 = 65_535;

/// Maximum legal RFC 9113 §6.9.1 flow-control window size (`2^31 - 1`).
pub const MAX_WINDOW_SIZE: u32 = 0x7fff_ffff;

/// Minimum legal RFC 9113 §6.5.2 `SETTINGS_MAX_FRAME_SIZE` (`16,384` bytes).
pub const MIN_MAX_FRAME_SIZE: u32 = 16_384;

/// Maximum legal RFC 9113 §6.5.2 `SETTINGS_MAX_FRAME_SIZE` (`16,777,215` bytes).
pub const MAX_MAX_FRAME_SIZE: u32 = 16_777_215;

/// Maximum legal 31-bit HTTP/2 stream identifier (`2^31 - 1`).
pub const MAX_STREAM_ID: u32 = 0x7fff_ffff;

/// `DATA` frame type (`0x0`, RFC 9113 §6.1).
pub const FRAME_TYPE_DATA: u8 = 0x0;
/// `HEADERS` frame type (`0x1`, RFC 9113 §6.2).
pub const FRAME_TYPE_HEADERS: u8 = 0x1;
/// `PRIORITY` frame type (`0x2`, RFC 9113 §6.3).
pub const FRAME_TYPE_PRIORITY: u8 = 0x2;
/// `RST_STREAM` frame type (`0x3`, RFC 9113 §6.4).
pub const FRAME_TYPE_RST_STREAM: u8 = 0x3;
/// `SETTINGS` frame type (`0x4`, RFC 9113 §6.5).
pub const FRAME_TYPE_SETTINGS: u8 = 0x4;
/// `PUSH_PROMISE` frame type (`0x5`, RFC 9113 §6.6).
pub const FRAME_TYPE_PUSH_PROMISE: u8 = 0x5;
/// `PING` frame type (`0x6`, RFC 9113 §6.7).
pub const FRAME_TYPE_PING: u8 = 0x6;
/// `GOAWAY` frame type (`0x7`, RFC 9113 §6.8).
pub const FRAME_TYPE_GOAWAY: u8 = 0x7;
/// `WINDOW_UPDATE` frame type (`0x8`, RFC 9113 §6.9).
pub const FRAME_TYPE_WINDOW_UPDATE: u8 = 0x8;
/// `CONTINUATION` frame type (`0x9`, RFC 9113 §6.10).
pub const FRAME_TYPE_CONTINUATION: u8 = 0x9;

/// `END_STREAM` flag (`0x1`) on `DATA` and `HEADERS` frames.
pub const FLAG_END_STREAM: u8 = 0x1;
/// `ACK` flag (`0x1`) on `SETTINGS` and `PING` frames.
pub const FLAG_ACK: u8 = 0x1;
/// `END_HEADERS` flag (`0x4`) on `HEADERS`, `PUSH_PROMISE`, and `CONTINUATION` frames.
pub const FLAG_END_HEADERS: u8 = 0x4;
/// `PADDED` flag (`0x8`) on `DATA`, `HEADERS`, and `PUSH_PROMISE` frames.
pub const FLAG_PADDED: u8 = 0x8;
/// `PRIORITY` flag (`0x20`) on `HEADERS` frames.
pub const FLAG_PRIORITY: u8 = 0x20;

/// `SETTINGS_HEADER_TABLE_SIZE` (`0x1`, RFC 9113 §6.5.2).
pub const SETTING_HEADER_TABLE_SIZE: u16 = 0x1;
/// `SETTINGS_ENABLE_PUSH` (`0x2`, RFC 9113 §6.5.2).
pub const SETTING_ENABLE_PUSH: u16 = 0x2;
/// `SETTINGS_MAX_CONCURRENT_STREAMS` (`0x3`, RFC 9113 §6.5.2).
pub const SETTING_MAX_CONCURRENT_STREAMS: u16 = 0x3;
/// `SETTINGS_INITIAL_WINDOW_SIZE` (`0x4`, RFC 9113 §6.5.2).
pub const SETTING_INITIAL_WINDOW_SIZE: u16 = 0x4;
/// `SETTINGS_MAX_FRAME_SIZE` (`0x5`, RFC 9113 §6.5.2).
pub const SETTING_MAX_FRAME_SIZE: u16 = 0x5;
/// `SETTINGS_MAX_HEADER_LIST_SIZE` (`0x6`, RFC 9113 §6.5.2).
pub const SETTING_MAX_HEADER_LIST_SIZE: u16 = 0x6;

/// Decoded 9-byte RFC 9113 §4.1 frame header.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RawFrameHeader {
    /// 24-bit payload length in octets.
    pub length: u32,
    /// 8-bit frame type identifier.
    pub frame_type: u8,
    /// 8-bit frame flags bitfield.
    pub flags: u8,
    /// 31-bit stream identifier (reserved MSB always masked to `0`).
    pub stream_id: u32,
}

impl RawFrameHeader {
    /// Parses a 9-byte HTTP/2 frame header from the start of `buf`, returning `None` if fewer than
    /// 9 bytes are available.
    pub fn parse(buf: &[u8]) -> Option<Self> {
        if buf.len() < FRAME_HEADER_LEN {
            return None;
        }
        let length = (u32::from(buf[0]) << 16) | (u32::from(buf[1]) << 8) | u32::from(buf[2]);
        let frame_type = buf[3];
        let flags = buf[4];
        let stream_id = u32::from_be_bytes([buf[5], buf[6], buf[7], buf[8]]) & MAX_STREAM_ID;
        Some(Self {
            length,
            frame_type,
            flags,
            stream_id,
        })
    }

    /// Appends this 9-byte frame header to `dst`, ensuring the reserved stream-ID MSB is `0` and
    /// `self.length <= MAX_MAX_FRAME_SIZE` (24-bit wire limit).
    pub fn try_encode(&self, dst: &mut Vec<u8>) -> Result<(), H2Error> {
        if self.length > MAX_MAX_FRAME_SIZE {
            return Err(H2Error::connection(
                H2ErrorCode::FrameSizeError,
                format!(
                    "frame payload length {} exceeds 24-bit wire limit ({MAX_MAX_FRAME_SIZE})",
                    self.length
                ),
            ));
        }
        dst.push(((self.length >> 16) & 0xff) as u8);
        dst.push(((self.length >> 8) & 0xff) as u8);
        dst.push((self.length & 0xff) as u8);
        dst.push(self.frame_type);
        dst.push(self.flags);
        dst.extend_from_slice(&(self.stream_id & MAX_STREAM_ID).to_be_bytes());
        Ok(())
    }

    /// Appends this 9-byte frame header to `dst`, ensuring the reserved stream-ID MSB is `0`.
    ///
    /// # Panics
    ///
    /// Panics if `self.length > MAX_MAX_FRAME_SIZE` (cannot be represented in 24 wire bits);
    /// prefer [`Self::try_encode`] when encoding untrusted or dynamically sized payloads.
    pub fn encode(&self, dst: &mut Vec<u8>) {
        assert!(
            self.length <= MAX_MAX_FRAME_SIZE,
            "HTTP/2 frame payload length {} exceeds 24-bit wire limit ({MAX_MAX_FRAME_SIZE})",
            self.length
        );
        dst.push(((self.length >> 16) & 0xff) as u8);
        dst.push(((self.length >> 8) & 0xff) as u8);
        dst.push((self.length & 0xff) as u8);
        dst.push(self.frame_type);
        dst.push(self.flags);
        dst.extend_from_slice(&(self.stream_id & MAX_STREAM_ID).to_be_bytes());
    }
}

/// Optional stream priority specification from `HEADERS` or `PRIORITY` frames (RFC 9113 §6.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PrioritySpec {
    /// Exclusive dependency flag.
    pub exclusive: bool,
    /// 31-bit stream dependency identifier.
    pub stream_dependency: u32,
    /// Priority weight byte (`0..=255`, representing wire weight `1..=256`).
    pub weight: u8,
}

/// Validated RFC 9113 §6.5.2 `SETTINGS` parameter entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Setting {
    /// `SETTINGS_HEADER_TABLE_SIZE` (`0x1`).
    HeaderTableSize(u32),
    /// `SETTINGS_ENABLE_PUSH` (`0x2`).
    EnablePush(bool),
    /// `SETTINGS_MAX_CONCURRENT_STREAMS` (`0x3`).
    MaxConcurrentStreams(u32),
    /// `SETTINGS_INITIAL_WINDOW_SIZE` (`0x4`).
    InitialWindowSize(u32),
    /// `SETTINGS_MAX_FRAME_SIZE` (`0x5`).
    MaxFrameSize(u32),
    /// `SETTINGS_MAX_HEADER_LIST_SIZE` (`0x6`).
    MaxHeaderListSize(u32),
}

impl Setting {
    /// Returns the wire `(identifier, value)` pair for this setting.
    pub fn to_wire(self) -> (u16, u32) {
        match self {
            Self::HeaderTableSize(v) => (SETTING_HEADER_TABLE_SIZE, v),
            Self::EnablePush(b) => (SETTING_ENABLE_PUSH, u32::from(b)),
            Self::MaxConcurrentStreams(v) => (SETTING_MAX_CONCURRENT_STREAMS, v),
            Self::InitialWindowSize(v) => (SETTING_INITIAL_WINDOW_SIZE, v),
            Self::MaxFrameSize(v) => (SETTING_MAX_FRAME_SIZE, v),
            Self::MaxHeaderListSize(v) => (SETTING_MAX_HEADER_LIST_SIZE, v),
        }
    }
}

/// Parsed `DATA` frame (`0x0`, RFC 9113 §6.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DataFrame {
    /// Non-zero stream identifier.
    pub stream_id: u32,
    /// Unpadded application payload bytes.
    pub data: Vec<u8>,
    /// Whether `END_STREAM` (`0x1`) is set.
    pub end_stream: bool,
    /// Total flow-controlled payload length (including `Pad Length` octet and padding per
    /// RFC 9113 §6.9.1).
    pub flow_controlled_len: usize,
}

/// Parsed `HEADERS` frame (`0x1`, RFC 9113 §6.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeadersFrame {
    /// Non-zero stream identifier.
    pub stream_id: u32,
    /// Unpadded HPACK header block fragment.
    pub header_block_fragment: Vec<u8>,
    /// Whether `END_STREAM` (`0x1`) is set.
    pub end_stream: bool,
    /// Whether `END_HEADERS` (`0x4`) is set.
    pub end_headers: bool,
    /// Optional legacy priority metadata (`PRIORITY` flag `0x20`).
    pub priority: Option<PrioritySpec>,
}

/// Parsed `PRIORITY` frame (`0x2`, RFC 9113 §6.3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PriorityFrame {
    /// Non-zero stream identifier.
    pub stream_id: u32,
    /// Parsed priority fields.
    pub spec: PrioritySpec,
}

/// Parsed `RST_STREAM` frame (`0x3`, RFC 9113 §6.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RstStreamFrame {
    /// Non-zero stream identifier.
    pub stream_id: u32,
    /// Stream termination error code.
    pub error_code: H2ErrorCode,
}

/// Parsed `SETTINGS` frame (`0x4`, RFC 9113 §6.5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsFrame {
    /// Whether `ACK` (`0x1`) is set.
    pub ack: bool,
    /// Known validated settings parameters (unknown identifiers are ignored per RFC 9113 §6.5.2).
    pub entries: Vec<Setting>,
}

/// Parsed `PUSH_PROMISE` frame (`0x5`, RFC 9113 §6.6).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PushPromiseFrame {
    /// Associated client-initiated stream identifier.
    pub stream_id: u32,
    /// Promised server-initiated even stream identifier.
    pub promised_stream_id: u32,
    /// Unpadded HPACK header block fragment.
    pub header_block_fragment: Vec<u8>,
    /// Whether `END_HEADERS` (`0x4`) is set.
    pub end_headers: bool,
}

/// Parsed `PING` frame (`0x6`, RFC 9113 §6.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PingFrame {
    /// Whether `ACK` (`0x1`) is set.
    pub ack: bool,
    /// 8-byte opaque payload.
    pub payload: [u8; 8],
}

/// Parsed `GOAWAY` frame (`0x7`, RFC 9113 §6.8).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GoAwayFrame {
    /// Highest peer-initiated stream identifier that may have been processed.
    pub last_stream_id: u32,
    /// Connection termination error code.
    pub error_code: H2ErrorCode,
    /// Optional diagnostic debug data.
    pub debug_data: Vec<u8>,
}

/// Parsed `WINDOW_UPDATE` frame (`0x8`, RFC 9113 §6.9).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowUpdateFrame {
    /// Stream identifier (`0` for the connection-level flow-control window).
    pub stream_id: u32,
    /// Non-zero 31-bit flow-control window increment.
    pub increment: u32,
}

/// Parsed `CONTINUATION` frame (`0x9`, RFC 9113 §6.10).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContinuationFrame {
    /// Non-zero stream identifier.
    pub stream_id: u32,
    /// HPACK header block fragment bytes.
    pub header_block_fragment: Vec<u8>,
    /// Whether `END_HEADERS` (`0x4`) is set.
    pub end_headers: bool,
}

/// Parsed RFC 9113 HTTP/2 frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Frame {
    /// `DATA` (`0x0`).
    Data(DataFrame),
    /// `HEADERS` (`0x1`).
    Headers(HeadersFrame),
    /// `PRIORITY` (`0x2`).
    Priority(PriorityFrame),
    /// `RST_STREAM` (`0x3`).
    RstStream(RstStreamFrame),
    /// `SETTINGS` (`0x4`).
    Settings(SettingsFrame),
    /// `PUSH_PROMISE` (`0x5`).
    PushPromise(PushPromiseFrame),
    /// `PING` (`0x6`).
    Ping(PingFrame),
    /// `GOAWAY` (`0x7`).
    GoAway(GoAwayFrame),
    /// `WINDOW_UPDATE` (`0x8`).
    WindowUpdate(WindowUpdateFrame),
    /// `CONTINUATION` (`0x9`).
    Continuation(ContinuationFrame),
    /// Unknown extension frame type (safely ignored per RFC 9113 §4.1 outside header blocks).
    Unknown {
        /// Unrecognized 8-bit frame type.
        frame_type: u8,
        /// Raw flags byte.
        flags: u8,
        /// 31-bit stream identifier.
        stream_id: u32,
        /// Payload length in octets.
        payload_len: usize,
    },
}

/// Error returned by [`parse_frame_with_consumed`] carrying the exact number of wire bytes
/// belonging to the rejected frame so connection loops always advance past recoverable
/// stream-scoped frame errors and preserve HPACK synchronization on rejected `HEADERS`.
#[derive(Clone, Debug)]
pub(crate) struct FrameParseError {
    pub(crate) error: H2Error,
    pub(crate) consumed: usize,
    /// Present when a `HEADERS` frame fails stream-level validation (such as self-dependency
    /// `PRIORITY`), allowing the connection to still assemble and decode the HPACK header block
    /// before resetting the stream.
    pub(crate) rejected_headers: Option<(u32, Vec<u8>, bool)>,
}

/// Attempts to parse one complete RFC 9113 frame from the front of `buf`.
///
/// Returns:
/// - `Ok(None)` if `buf` does not yet contain the full frame.
/// - `Ok(Some((frame, bytes_consumed)))` on success.
/// - `Err(H2Error)` on any RFC 9113 framing or structural violation.
pub fn parse_frame(buf: &[u8], max_frame_size: u32) -> Result<Option<(Frame, usize)>, H2Error> {
    parse_frame_with_consumed(buf, max_frame_size).map_err(|e| e.error)
}

pub(crate) fn parse_frame_with_consumed(
    buf: &[u8],
    max_frame_size: u32,
) -> Result<Option<(Frame, usize)>, FrameParseError> {
    let Some(hdr) = RawFrameHeader::parse(buf) else {
        return Ok(None);
    };

    if hdr.length > max_frame_size {
        return Err(FrameParseError {
            error: H2Error::connection(
                H2ErrorCode::FrameSizeError,
                format!(
                    "frame payload length {} exceeds SETTINGS_MAX_FRAME_SIZE ({max_frame_size})",
                    hdr.length
                ),
            ),
            consumed: 0,
            rejected_headers: None,
        });
    }

    let payload_len = hdr.length as usize;
    let total_len = FRAME_HEADER_LEN + payload_len;
    if buf.len() < total_len {
        return Ok(None);
    }
    let payload = &buf[FRAME_HEADER_LEN..total_len];

    let frame = match hdr.frame_type {
        FRAME_TYPE_DATA => parse_data_frame(hdr, payload).map_err(|error| FrameParseError {
            error,
            consumed: total_len,
            rejected_headers: None,
        })?,
        FRAME_TYPE_HEADERS => parse_headers_frame_detailed(hdr, payload, total_len)?,
        FRAME_TYPE_PRIORITY => {
            parse_priority_frame(hdr, payload).map_err(|error| FrameParseError {
                error,
                consumed: total_len,
                rejected_headers: None,
            })?
        }
        FRAME_TYPE_RST_STREAM => {
            parse_rst_stream_frame(hdr, payload).map_err(|error| FrameParseError {
                error,
                consumed: total_len,
                rejected_headers: None,
            })?
        }
        FRAME_TYPE_SETTINGS => {
            parse_settings_frame(hdr, payload).map_err(|error| FrameParseError {
                error,
                consumed: total_len,
                rejected_headers: None,
            })?
        }
        FRAME_TYPE_PUSH_PROMISE => {
            parse_push_promise_frame(hdr, payload).map_err(|error| FrameParseError {
                error,
                consumed: total_len,
                rejected_headers: None,
            })?
        }
        FRAME_TYPE_PING => parse_ping_frame(hdr, payload).map_err(|error| FrameParseError {
            error,
            consumed: total_len,
            rejected_headers: None,
        })?,
        FRAME_TYPE_GOAWAY => parse_goaway_frame(hdr, payload).map_err(|error| FrameParseError {
            error,
            consumed: total_len,
            rejected_headers: None,
        })?,
        FRAME_TYPE_WINDOW_UPDATE => {
            parse_window_update_frame(hdr, payload).map_err(|error| FrameParseError {
                error,
                consumed: total_len,
                rejected_headers: None,
            })?
        }
        FRAME_TYPE_CONTINUATION => {
            parse_continuation_frame(hdr, payload).map_err(|error| FrameParseError {
                error,
                consumed: total_len,
                rejected_headers: None,
            })?
        }
        other => Frame::Unknown {
            frame_type: other,
            flags: hdr.flags,
            stream_id: hdr.stream_id,
            payload_len,
        },
    };

    Ok(Some((frame, total_len)))
}

fn parse_data_frame(hdr: RawFrameHeader, payload: &[u8]) -> Result<Frame, H2Error> {
    if hdr.stream_id == 0 {
        return Err(H2Error::connection(
            H2ErrorCode::ProtocolError,
            "DATA frame must not have stream_id == 0",
        ));
    }
    let padded = (hdr.flags & FLAG_PADDED) != 0;
    let end_stream = (hdr.flags & FLAG_END_STREAM) != 0;
    let data = if padded {
        let (&pad_len_u8, rest) = payload.split_first().ok_or_else(|| {
            H2Error::connection(
                H2ErrorCode::ProtocolError,
                "PADDED DATA frame has empty payload",
            )
        })?;
        let pad_len = usize::from(pad_len_u8);
        // RFC 9113 §6.1: pad_length >= payload.len() is a connection PROTOCOL_ERROR.
        if pad_len >= payload.len() {
            return Err(H2Error::connection(
                H2ErrorCode::ProtocolError,
                "DATA frame pad_length >= payload length",
            ));
        }
        rest[..rest.len() - pad_len].to_vec()
    } else {
        payload.to_vec()
    };
    Ok(Frame::Data(DataFrame {
        stream_id: hdr.stream_id,
        data,
        end_stream,
        flow_controlled_len: payload.len(),
    }))
}

fn parse_priority_bytes(bytes: &[u8], stream_id: u32) -> Result<PrioritySpec, H2Error> {
    let raw_dep = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let exclusive = (raw_dep & 0x8000_0000) != 0;
    let stream_dependency = raw_dep & MAX_STREAM_ID;
    let weight = bytes[4];
    if stream_dependency == stream_id {
        return Err(H2Error::stream(
            stream_id,
            H2ErrorCode::ProtocolError,
            "stream cannot depend on itself",
        ));
    }
    Ok(PrioritySpec {
        exclusive,
        stream_dependency,
        weight,
    })
}

fn parse_headers_frame_detailed(
    hdr: RawFrameHeader,
    payload: &[u8],
    total_len: usize,
) -> Result<Frame, FrameParseError> {
    let conn_err = |msg: &'static str| FrameParseError {
        error: H2Error::connection(H2ErrorCode::ProtocolError, msg),
        consumed: total_len,
        rejected_headers: None,
    };
    if hdr.stream_id == 0 {
        return Err(conn_err("HEADERS frame must not have stream_id == 0"));
    }
    let padded = (hdr.flags & FLAG_PADDED) != 0;
    let has_priority = (hdr.flags & FLAG_PRIORITY) != 0;
    let end_stream = (hdr.flags & FLAG_END_STREAM) != 0;
    let end_headers = (hdr.flags & FLAG_END_HEADERS) != 0;

    let mut offset = 0usize;
    let pad_len = if padded {
        if payload.is_empty() {
            return Err(conn_err("PADDED HEADERS frame has empty payload"));
        }
        let pl = usize::from(payload[0]);
        offset = 1;
        if pl >= payload.len() {
            return Err(conn_err("HEADERS frame pad_length >= payload length"));
        }
        pl
    } else {
        0
    };

    let mut priority_stream_err: Option<H2Error> = None;
    let priority = if has_priority {
        if offset + 5 + pad_len > payload.len() {
            return Err(conn_err(
                "HEADERS frame payload too short for PRIORITY fields and padding",
            ));
        }
        match parse_priority_bytes(&payload[offset..offset + 5], hdr.stream_id) {
            Ok(spec) => {
                offset += 5;
                Some(spec)
            }
            Err(e) => {
                offset += 5;
                priority_stream_err = Some(e);
                None
            }
        }
    } else {
        None
    };

    let end = payload
        .len()
        .checked_sub(pad_len)
        .ok_or_else(|| conn_err("HEADERS frame padding overflow"))?;
    if offset > end {
        return Err(conn_err("HEADERS frame padding exceeds remaining payload"));
    }

    let fragment = payload[offset..end].to_vec();
    if let Some(error) = priority_stream_err {
        return Err(FrameParseError {
            error,
            consumed: total_len,
            rejected_headers: Some((hdr.stream_id, fragment, end_headers)),
        });
    }

    Ok(Frame::Headers(HeadersFrame {
        stream_id: hdr.stream_id,
        header_block_fragment: fragment,
        end_stream,
        end_headers,
        priority,
    }))
}

fn parse_priority_frame(hdr: RawFrameHeader, payload: &[u8]) -> Result<Frame, H2Error> {
    if hdr.stream_id == 0 {
        return Err(H2Error::connection(
            H2ErrorCode::ProtocolError,
            "PRIORITY frame must not have stream_id == 0",
        ));
    }
    if payload.len() != 5 {
        return Err(H2Error::stream(
            hdr.stream_id,
            H2ErrorCode::FrameSizeError,
            format!("PRIORITY frame must be 5 bytes, got {}", payload.len()),
        ));
    }
    let spec = parse_priority_bytes(payload, hdr.stream_id)?;
    Ok(Frame::Priority(PriorityFrame {
        stream_id: hdr.stream_id,
        spec,
    }))
}

fn parse_rst_stream_frame(hdr: RawFrameHeader, payload: &[u8]) -> Result<Frame, H2Error> {
    if hdr.stream_id == 0 {
        return Err(H2Error::connection(
            H2ErrorCode::ProtocolError,
            "RST_STREAM frame must not have stream_id == 0",
        ));
    }
    if payload.len() != 4 {
        return Err(H2Error::connection(
            H2ErrorCode::FrameSizeError,
            format!("RST_STREAM frame must be 4 bytes, got {}", payload.len()),
        ));
    }
    let code = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
    Ok(Frame::RstStream(RstStreamFrame {
        stream_id: hdr.stream_id,
        error_code: H2ErrorCode::from_u32(code),
    }))
}

fn parse_settings_frame(hdr: RawFrameHeader, payload: &[u8]) -> Result<Frame, H2Error> {
    if hdr.stream_id != 0 {
        return Err(H2Error::connection(
            H2ErrorCode::ProtocolError,
            "SETTINGS frame must have stream_id == 0",
        ));
    }
    let ack = (hdr.flags & FLAG_ACK) != 0;
    if ack {
        if !payload.is_empty() {
            return Err(H2Error::connection(
                H2ErrorCode::FrameSizeError,
                "SETTINGS ACK frame must have zero-length payload",
            ));
        }
        return Ok(Frame::Settings(SettingsFrame {
            ack: true,
            entries: Vec::new(),
        }));
    }
    if !payload.len().is_multiple_of(6) {
        return Err(H2Error::connection(
            H2ErrorCode::FrameSizeError,
            "SETTINGS frame payload length must be a multiple of 6",
        ));
    }
    let mut entries = Vec::with_capacity(payload.len() / 6);
    for chunk in payload.as_chunks::<6>().0 {
        let id = u16::from_be_bytes([chunk[0], chunk[1]]);
        let val = u32::from_be_bytes([chunk[2], chunk[3], chunk[4], chunk[5]]);
        match id {
            SETTING_HEADER_TABLE_SIZE => entries.push(Setting::HeaderTableSize(val)),
            SETTING_ENABLE_PUSH => {
                if val > 1 {
                    return Err(H2Error::connection(
                        H2ErrorCode::ProtocolError,
                        format!("invalid SETTINGS_ENABLE_PUSH value {val}"),
                    ));
                }
                entries.push(Setting::EnablePush(val == 1));
            }
            SETTING_MAX_CONCURRENT_STREAMS => entries.push(Setting::MaxConcurrentStreams(val)),
            SETTING_INITIAL_WINDOW_SIZE => {
                if val > MAX_WINDOW_SIZE {
                    return Err(H2Error::connection(
                        H2ErrorCode::FlowControlError,
                        format!("SETTINGS_INITIAL_WINDOW_SIZE {val} exceeds 2^31 - 1"),
                    ));
                }
                entries.push(Setting::InitialWindowSize(val));
            }
            SETTING_MAX_FRAME_SIZE => {
                if !(MIN_MAX_FRAME_SIZE..=MAX_MAX_FRAME_SIZE).contains(&val) {
                    return Err(H2Error::connection(
                        H2ErrorCode::ProtocolError,
                        format!(
                            "SETTINGS_MAX_FRAME_SIZE {val} outside legal range {MIN_MAX_FRAME_SIZE}..={MAX_MAX_FRAME_SIZE}"
                        ),
                    ));
                }
                entries.push(Setting::MaxFrameSize(val));
            }
            SETTING_MAX_HEADER_LIST_SIZE => entries.push(Setting::MaxHeaderListSize(val)),
            _ => {
                // RFC 9113 §6.5.2: unknown setting identifiers MUST be ignored.
            }
        }
    }
    Ok(Frame::Settings(SettingsFrame {
        ack: false,
        entries,
    }))
}

fn parse_push_promise_frame(hdr: RawFrameHeader, payload: &[u8]) -> Result<Frame, H2Error> {
    if hdr.stream_id == 0 {
        return Err(H2Error::connection(
            H2ErrorCode::ProtocolError,
            "PUSH_PROMISE frame must not have stream_id == 0",
        ));
    }
    let padded = (hdr.flags & FLAG_PADDED) != 0;
    let end_headers = (hdr.flags & FLAG_END_HEADERS) != 0;
    let mut offset = 0usize;
    let pad_len = if padded {
        if payload.is_empty() {
            return Err(H2Error::connection(
                H2ErrorCode::ProtocolError,
                "PADDED PUSH_PROMISE frame has empty payload",
            ));
        }
        let pl = usize::from(payload[0]);
        offset = 1;
        if pl >= payload.len() {
            return Err(H2Error::connection(
                H2ErrorCode::ProtocolError,
                "PUSH_PROMISE pad_length >= payload length",
            ));
        }
        pl
    } else {
        0
    };
    if offset + 4 + pad_len > payload.len() {
        return Err(H2Error::connection(
            H2ErrorCode::ProtocolError,
            "PUSH_PROMISE payload too short for promised stream ID and padding",
        ));
    }
    let promised_stream_id = u32::from_be_bytes([
        payload[offset],
        payload[offset + 1],
        payload[offset + 2],
        payload[offset + 3],
    ]) & MAX_STREAM_ID;
    offset += 4;
    if promised_stream_id == 0 || !promised_stream_id.is_multiple_of(2) {
        return Err(H2Error::connection(
            H2ErrorCode::ProtocolError,
            "PUSH_PROMISE promised stream ID must be a non-zero even number",
        ));
    }
    let end = payload.len() - pad_len;
    Ok(Frame::PushPromise(PushPromiseFrame {
        stream_id: hdr.stream_id,
        promised_stream_id,
        header_block_fragment: payload[offset..end].to_vec(),
        end_headers,
    }))
}

fn parse_ping_frame(hdr: RawFrameHeader, payload: &[u8]) -> Result<Frame, H2Error> {
    if hdr.stream_id != 0 {
        return Err(H2Error::connection(
            H2ErrorCode::ProtocolError,
            "PING frame must have stream_id == 0",
        ));
    }
    if payload.len() != 8 {
        return Err(H2Error::connection(
            H2ErrorCode::FrameSizeError,
            format!("PING frame must be 8 bytes, got {}", payload.len()),
        ));
    }
    let mut opaque = [0u8; 8];
    opaque.copy_from_slice(payload);
    Ok(Frame::Ping(PingFrame {
        ack: (hdr.flags & FLAG_ACK) != 0,
        payload: opaque,
    }))
}

fn parse_goaway_frame(hdr: RawFrameHeader, payload: &[u8]) -> Result<Frame, H2Error> {
    if hdr.stream_id != 0 {
        return Err(H2Error::connection(
            H2ErrorCode::ProtocolError,
            "GOAWAY frame must have stream_id == 0",
        ));
    }
    if payload.len() < 8 {
        return Err(H2Error::connection(
            H2ErrorCode::FrameSizeError,
            format!(
                "GOAWAY frame must be at least 8 bytes, got {}",
                payload.len()
            ),
        ));
    }
    let last_stream_id =
        u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]) & MAX_STREAM_ID;
    let error_code = H2ErrorCode::from_u32(u32::from_be_bytes([
        payload[4], payload[5], payload[6], payload[7],
    ]));
    Ok(Frame::GoAway(GoAwayFrame {
        last_stream_id,
        error_code,
        debug_data: payload[8..].to_vec(),
    }))
}

fn parse_window_update_frame(hdr: RawFrameHeader, payload: &[u8]) -> Result<Frame, H2Error> {
    if payload.len() != 4 {
        return Err(H2Error::connection(
            H2ErrorCode::FrameSizeError,
            format!("WINDOW_UPDATE frame must be 4 bytes, got {}", payload.len()),
        ));
    }
    let increment =
        u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]) & MAX_STREAM_ID;
    if increment == 0 {
        if hdr.stream_id == 0 {
            return Err(H2Error::connection(
                H2ErrorCode::ProtocolError,
                "connection WINDOW_UPDATE increment must not be 0",
            ));
        }
        return Err(H2Error::stream(
            hdr.stream_id,
            H2ErrorCode::ProtocolError,
            "stream WINDOW_UPDATE increment must not be 0",
        ));
    }
    Ok(Frame::WindowUpdate(WindowUpdateFrame {
        stream_id: hdr.stream_id,
        increment,
    }))
}

fn parse_continuation_frame(hdr: RawFrameHeader, payload: &[u8]) -> Result<Frame, H2Error> {
    if hdr.stream_id == 0 {
        return Err(H2Error::connection(
            H2ErrorCode::ProtocolError,
            "CONTINUATION frame must not have stream_id == 0",
        ));
    }
    Ok(Frame::Continuation(ContinuationFrame {
        stream_id: hdr.stream_id,
        header_block_fragment: payload.to_vec(),
        end_headers: (hdr.flags & FLAG_END_HEADERS) != 0,
    }))
}

// -----------------------------------------------------------------------------
// Frame Serialization Helpers
// -----------------------------------------------------------------------------

fn checked_wire_len(len: usize) -> Result<u32, H2Error> {
    if len > MAX_MAX_FRAME_SIZE as usize {
        return Err(H2Error::connection(
            H2ErrorCode::FrameSizeError,
            format!("frame payload length {len} exceeds 24-bit wire limit ({MAX_MAX_FRAME_SIZE})"),
        ));
    }
    Ok(len as u32)
}

/// Fallibly serializes `frame` into `dst` in wire RFC 9113 format, validating that the frame
/// payload fits within the 24-bit HTTP/2 wire length limit before appending any bytes.
pub fn try_encode_frame(frame: &Frame, dst: &mut Vec<u8>) -> Result<(), H2Error> {
    match frame {
        Frame::Data(f) => {
            let length = checked_wire_len(f.data.len())?;
            let flags = if f.end_stream { FLAG_END_STREAM } else { 0 };
            RawFrameHeader {
                length,
                frame_type: FRAME_TYPE_DATA,
                flags,
                stream_id: f.stream_id,
            }
            .try_encode(dst)?;
            dst.extend_from_slice(&f.data);
        }
        Frame::Headers(f) => {
            let mut flags = 0u8;
            if f.end_stream {
                flags |= FLAG_END_STREAM;
            }
            if f.end_headers {
                flags |= FLAG_END_HEADERS;
            }
            let extra = if f.priority.is_some() {
                flags |= FLAG_PRIORITY;
                5
            } else {
                0
            };
            let total = f
                .header_block_fragment
                .len()
                .checked_add(extra)
                .ok_or_else(|| {
                    H2Error::connection(
                        H2ErrorCode::FrameSizeError,
                        "HEADERS frame payload length overflow",
                    )
                })?;
            let length = checked_wire_len(total)?;
            RawFrameHeader {
                length,
                frame_type: FRAME_TYPE_HEADERS,
                flags,
                stream_id: f.stream_id,
            }
            .try_encode(dst)?;
            if let Some(p) = f.priority {
                let raw_dep = (p.stream_dependency & MAX_STREAM_ID)
                    | if p.exclusive { 0x8000_0000 } else { 0 };
                dst.extend_from_slice(&raw_dep.to_be_bytes());
                dst.push(p.weight);
            }
            dst.extend_from_slice(&f.header_block_fragment);
        }
        Frame::Priority(f) => {
            RawFrameHeader {
                length: 5,
                frame_type: FRAME_TYPE_PRIORITY,
                flags: 0,
                stream_id: f.stream_id,
            }
            .try_encode(dst)?;
            let raw_dep = (f.spec.stream_dependency & MAX_STREAM_ID)
                | if f.spec.exclusive { 0x8000_0000 } else { 0 };
            dst.extend_from_slice(&raw_dep.to_be_bytes());
            dst.push(f.spec.weight);
        }
        Frame::RstStream(f) => {
            RawFrameHeader {
                length: 4,
                frame_type: FRAME_TYPE_RST_STREAM,
                flags: 0,
                stream_id: f.stream_id,
            }
            .try_encode(dst)?;
            dst.extend_from_slice(&f.error_code.as_u32().to_be_bytes());
        }
        Frame::Settings(f) => {
            if f.ack {
                RawFrameHeader {
                    length: 0,
                    frame_type: FRAME_TYPE_SETTINGS,
                    flags: FLAG_ACK,
                    stream_id: 0,
                }
                .try_encode(dst)?;
            } else {
                let total = f.entries.len().checked_mul(6).ok_or_else(|| {
                    H2Error::connection(
                        H2ErrorCode::FrameSizeError,
                        "SETTINGS frame payload length overflow",
                    )
                })?;
                let length = checked_wire_len(total)?;
                RawFrameHeader {
                    length,
                    frame_type: FRAME_TYPE_SETTINGS,
                    flags: 0,
                    stream_id: 0,
                }
                .try_encode(dst)?;
                for entry in &f.entries {
                    let (id, val) = entry.to_wire();
                    dst.extend_from_slice(&id.to_be_bytes());
                    dst.extend_from_slice(&val.to_be_bytes());
                }
            }
        }
        Frame::PushPromise(f) => {
            let total = f
                .header_block_fragment
                .len()
                .checked_add(4)
                .ok_or_else(|| {
                    H2Error::connection(
                        H2ErrorCode::FrameSizeError,
                        "PUSH_PROMISE frame payload length overflow",
                    )
                })?;
            let length = checked_wire_len(total)?;
            let flags = if f.end_headers { FLAG_END_HEADERS } else { 0 };
            RawFrameHeader {
                length,
                frame_type: FRAME_TYPE_PUSH_PROMISE,
                flags,
                stream_id: f.stream_id,
            }
            .try_encode(dst)?;
            dst.extend_from_slice(&(f.promised_stream_id & MAX_STREAM_ID).to_be_bytes());
            dst.extend_from_slice(&f.header_block_fragment);
        }
        Frame::Ping(f) => {
            RawFrameHeader {
                length: 8,
                frame_type: FRAME_TYPE_PING,
                flags: if f.ack { FLAG_ACK } else { 0 },
                stream_id: 0,
            }
            .try_encode(dst)?;
            dst.extend_from_slice(&f.payload);
        }
        Frame::GoAway(f) => {
            let total = f.debug_data.len().checked_add(8).ok_or_else(|| {
                H2Error::connection(
                    H2ErrorCode::FrameSizeError,
                    "GOAWAY frame payload length overflow",
                )
            })?;
            let length = checked_wire_len(total)?;
            RawFrameHeader {
                length,
                frame_type: FRAME_TYPE_GOAWAY,
                flags: 0,
                stream_id: 0,
            }
            .try_encode(dst)?;
            dst.extend_from_slice(&(f.last_stream_id & MAX_STREAM_ID).to_be_bytes());
            dst.extend_from_slice(&f.error_code.as_u32().to_be_bytes());
            dst.extend_from_slice(&f.debug_data);
        }
        Frame::WindowUpdate(f) => {
            RawFrameHeader {
                length: 4,
                frame_type: FRAME_TYPE_WINDOW_UPDATE,
                flags: 0,
                stream_id: f.stream_id,
            }
            .try_encode(dst)?;
            dst.extend_from_slice(&(f.increment & MAX_STREAM_ID).to_be_bytes());
        }
        Frame::Continuation(f) => {
            let length = checked_wire_len(f.header_block_fragment.len())?;
            RawFrameHeader {
                length,
                frame_type: FRAME_TYPE_CONTINUATION,
                flags: if f.end_headers { FLAG_END_HEADERS } else { 0 },
                stream_id: f.stream_id,
            }
            .try_encode(dst)?;
            dst.extend_from_slice(&f.header_block_fragment);
        }
        Frame::Unknown {
            frame_type,
            flags,
            stream_id,
            payload_len,
        } => {
            let length = checked_wire_len(*payload_len)?;
            RawFrameHeader {
                length,
                frame_type: *frame_type,
                flags: *flags,
                stream_id: *stream_id,
            }
            .try_encode(dst)?;
            dst.resize(dst.len() + *payload_len, 0);
        }
    }
    Ok(())
}

/// Serializes `frame` into `dst` in wire RFC 9113 format.
///
/// # Panics
///
/// Panics if the frame's payload length exceeds `MAX_MAX_FRAME_SIZE` (`16,777,215` bytes); use
/// [`try_encode_frame`] for fallible encoding of untrusted/dynamic payloads.
pub fn encode_frame(frame: &Frame, dst: &mut Vec<u8>) {
    try_encode_frame(frame, dst).expect("HTTP/2 frame payload exceeds 24-bit wire limit");
}

/// Encodes an HPACK header block as a `HEADERS` frame followed by zero or more contiguous
/// `CONTINUATION` frames so no frame payload exceeds `max_frame_size`.
pub fn encode_header_block_frames(
    stream_id: u32,
    header_block: &[u8],
    end_stream: bool,
    max_frame_size: u32,
    dst: &mut Vec<u8>,
) {
    let limit = (max_frame_size as usize).max(MIN_MAX_FRAME_SIZE as usize);
    if header_block.len() <= limit {
        let mut flags = FLAG_END_HEADERS;
        if end_stream {
            flags |= FLAG_END_STREAM;
        }
        RawFrameHeader {
            length: header_block.len() as u32,
            frame_type: FRAME_TYPE_HEADERS,
            flags,
            stream_id,
        }
        .encode(dst);
        dst.extend_from_slice(header_block);
        return;
    }

    let first = &header_block[..limit];
    RawFrameHeader {
        length: first.len() as u32,
        frame_type: FRAME_TYPE_HEADERS,
        flags: if end_stream { FLAG_END_STREAM } else { 0 },
        stream_id,
    }
    .encode(dst);
    dst.extend_from_slice(first);

    let mut rest = &header_block[limit..];
    while !rest.is_empty() {
        let take = rest.len().min(limit);
        let chunk = &rest[..take];
        rest = &rest[take..];
        let flags = if rest.is_empty() { FLAG_END_HEADERS } else { 0 };
        RawFrameHeader {
            length: chunk.len() as u32,
            frame_type: FRAME_TYPE_CONTINUATION,
            flags,
            stream_id,
        }
        .encode(dst);
        dst.extend_from_slice(chunk);
    }
}

// -----------------------------------------------------------------------------
// Flow-Control Window Arithmetic (RFC 9113 §6.9)
// -----------------------------------------------------------------------------

/// Adds a positive `WINDOW_UPDATE` increment to `window`, returning `FLOW_CONTROL_ERROR` (connection
/// error if `stream_id == 0`, stream error otherwise) if the resulting window exceeds `2^31 - 1`.
pub fn apply_window_update(
    window: &mut i64,
    increment: u32,
    stream_id: u32,
) -> Result<(), H2Error> {
    let next = *window + i64::from(increment);
    if next > i64::from(MAX_WINDOW_SIZE) {
        if stream_id == 0 {
            return Err(H2Error::connection(
                H2ErrorCode::FlowControlError,
                "connection flow-control window overflow",
            ));
        }
        return Err(H2Error::stream(
            stream_id,
            H2ErrorCode::FlowControlError,
            "stream flow-control window overflow",
        ));
    }
    *window = next;
    Ok(())
}

/// Adjusts an existing stream's send window by `delta = new_initial - old_initial` following a peer
/// `SETTINGS_INITIAL_WINDOW_SIZE` change (RFC 9113 §6.9.2).
///
/// The resulting window may legally become negative, but MUST NOT exceed `2^31 - 1` (otherwise a
/// connection error of type `FLOW_CONTROL_ERROR` is returned).
pub fn apply_initial_window_delta(window: &mut i64, delta: i64) -> Result<(), H2Error> {
    let next = *window + delta;
    if next > i64::from(MAX_WINDOW_SIZE) {
        return Err(H2Error::connection(
            H2ErrorCode::FlowControlError,
            "SETTINGS_INITIAL_WINDOW_SIZE update caused stream window overflow",
        ));
    }
    *window = next;
    Ok(())
}

// -----------------------------------------------------------------------------
// Strict `HEADERS` + `CONTINUATION` Contiguity Assembler (RFC 9113 §6.10)
// -----------------------------------------------------------------------------

/// Result of feeding a decoded [`Frame`] into [`HeaderBlockAssembler`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AssembledFrame {
    /// A complete header block (from a single `HEADERS` frame or `HEADERS` + `CONTINUATION`s).
    CompleteHeaders {
        /// Stream identifier.
        stream_id: u32,
        /// Assembled HPACK header block bytes.
        header_block: Vec<u8>,
        /// Whether `END_STREAM` was set on the opening `HEADERS` frame.
        end_stream: bool,
    },
    /// A partial `HEADERS` or `CONTINUATION` fragment was buffered; more `CONTINUATION` frames are
    /// expected before any other frame may arrive.
    NeedMoreContinuation,
    /// Any non-header-block frame delivered outside an active continuation sequence.
    Other(Frame),
}

#[derive(Clone, Debug)]
struct PendingHeaderBlock {
    stream_id: u32,
    end_stream: bool,
    buf: Vec<u8>,
    continuation_count: usize,
}

/// Stateful RFC 9113 §6.10 `HEADERS`+`CONTINUATION` assembler enforcing strict frame contiguity,
/// continuation frame count limits, and bounded header block buffering.
#[derive(Clone, Debug)]
pub struct HeaderBlockAssembler {
    pending: Option<PendingHeaderBlock>,
    max_continuation_frames: usize,
    max_header_block_bytes: usize,
}

impl HeaderBlockAssembler {
    /// Creates a new assembler enforcing `max_continuation_frames` and `max_header_block_bytes`.
    pub fn new(max_continuation_frames: usize, max_header_block_bytes: usize) -> Self {
        Self {
            pending: None,
            max_continuation_frames,
            max_header_block_bytes,
        }
    }

    /// Returns `true` if the connection is currently mid-way through a `HEADERS`+`CONTINUATION`
    /// sequence.
    pub fn is_expecting_continuation(&self) -> bool {
        self.pending.is_some()
    }

    /// Feeds the next parsed [`Frame`] into the assembler.
    ///
    /// Strictly enforces RFC 9113 §6.10:
    /// - While awaiting `END_HEADERS`, ANY frame other than `CONTINUATION` on the exact same
    ///   `stream_id` (including `PING`, `SETTINGS`, `WINDOW_UPDATE`, `Unknown`, or `CONTINUATION`
    ///   on another stream) is rejected with a connection `PROTOCOL_ERROR`.
    /// - A `CONTINUATION` frame outside an active header block is rejected with a connection
    ///   `PROTOCOL_ERROR`.
    /// - Exceeding `max_continuation_frames` or `max_header_block_bytes` is rejected with a
    ///   connection `ENHANCE_YOUR_CALM`.
    pub fn feed(&mut self, frame: Frame) -> Result<AssembledFrame, H2Error> {
        if let Some(pending) = &mut self.pending {
            match frame {
                Frame::Continuation(c) if c.stream_id == pending.stream_id => {
                    pending.continuation_count += 1;
                    if pending.continuation_count > self.max_continuation_frames {
                        return Err(H2Error::connection(
                            H2ErrorCode::EnhanceYourCalm,
                            format!(
                                "exceeded max_continuation_frames ({})",
                                self.max_continuation_frames
                            ),
                        ));
                    }
                    let new_len = pending
                        .buf
                        .len()
                        .saturating_add(c.header_block_fragment.len());
                    if new_len > self.max_header_block_bytes {
                        return Err(H2Error::connection(
                            H2ErrorCode::EnhanceYourCalm,
                            "buffered CONTINUATION header block exceeds maximum size",
                        ));
                    }
                    pending.buf.extend_from_slice(&c.header_block_fragment);
                    if c.end_headers {
                        let done = self.pending.take().expect("pending block present");
                        return Ok(AssembledFrame::CompleteHeaders {
                            stream_id: done.stream_id,
                            header_block: done.buf,
                            end_stream: done.end_stream,
                        });
                    }
                    return Ok(AssembledFrame::NeedMoreContinuation);
                }
                _ => {
                    return Err(H2Error::connection(
                        H2ErrorCode::ProtocolError,
                        "interleaved frame received while awaiting CONTINUATION",
                    ));
                }
            }
        }

        match frame {
            Frame::Continuation(_) => Err(H2Error::connection(
                H2ErrorCode::ProtocolError,
                "unexpected CONTINUATION frame without preceding HEADERS",
            )),
            Frame::Headers(h) => {
                if h.header_block_fragment.len() > self.max_header_block_bytes {
                    return Err(H2Error::connection(
                        H2ErrorCode::EnhanceYourCalm,
                        "HEADERS block exceeds maximum buffered size",
                    ));
                }
                if h.end_headers {
                    Ok(AssembledFrame::CompleteHeaders {
                        stream_id: h.stream_id,
                        header_block: h.header_block_fragment,
                        end_stream: h.end_stream,
                    })
                } else {
                    self.pending = Some(PendingHeaderBlock {
                        stream_id: h.stream_id,
                        end_stream: h.end_stream,
                        buf: h.header_block_fragment,
                        continuation_count: 0,
                    });
                    Ok(AssembledFrame::NeedMoreContinuation)
                }
            }
            other => Ok(AssembledFrame::Other(other)),
        }
    }
}

// -----------------------------------------------------------------------------
// Anti-DoS Guards (Rapid Reset CVE-2023-44487, Empty DATA, Control Floods)
// -----------------------------------------------------------------------------

/// Per-connection anti-DoS guard enforcing rapid-reset (`CVE-2023-44487`), empty `DATA` frame
/// flooding, and control-frame-without-progress limits.
#[derive(Clone, Debug)]
pub struct DoSGuard {
    rst_timestamps: VecDeque<Instant>,
    max_rst_streams_per_window: usize,
    rst_stream_window: Duration,
    consecutive_empty_data: usize,
    max_empty_data_frames: usize,
    control_frames_without_progress: usize,
    max_control_frames_without_progress: usize,
}

impl DoSGuard {
    /// Creates a new [`DoSGuard`] configured from `config`.
    pub fn from_config(config: &H2Config) -> Self {
        Self {
            rst_timestamps: VecDeque::new(),
            max_rst_streams_per_window: config.max_rst_streams_per_window,
            rst_stream_window: config.rst_stream_window,
            consecutive_empty_data: 0,
            max_empty_data_frames: config.max_empty_data_frames,
            control_frames_without_progress: 0,
            max_control_frames_without_progress: config.max_control_frames_without_progress,
        }
    }

    /// Records a received `RST_STREAM` frame at `now`, returning `ENHANCE_YOUR_CALM` if the
    /// sliding-window rapid-reset threshold (`CVE-2023-44487`) is exceeded.
    pub fn record_rst_stream(&mut self, now: Instant) -> Result<(), H2Error> {
        while let Some(&oldest) = self.rst_timestamps.front() {
            if now.saturating_duration_since(oldest) >= self.rst_stream_window {
                self.rst_timestamps.pop_front();
            } else {
                break;
            }
        }
        self.rst_timestamps.push_back(now);
        if self.rst_timestamps.len() > self.max_rst_streams_per_window {
            return Err(H2Error::connection(
                H2ErrorCode::EnhanceYourCalm,
                "rapid RST_STREAM flood detected (CVE-2023-44487 protection)",
            ));
        }
        Ok(())
    }

    /// Records an empty `DATA` frame without `END_STREAM`, returning `ENHANCE_YOUR_CALM` if too
    /// many consecutive empty `DATA` frames are received.
    pub fn record_empty_data(&mut self) -> Result<(), H2Error> {
        self.consecutive_empty_data += 1;
        if self.consecutive_empty_data > self.max_empty_data_frames {
            return Err(H2Error::connection(
                H2ErrorCode::EnhanceYourCalm,
                "excessive empty DATA frames without END_STREAM",
            ));
        }
        Ok(())
    }

    /// Records a control or unknown frame (`PING`, `SETTINGS`, `PRIORITY`, `WINDOW_UPDATE`,
    /// `Unknown`), returning `ENHANCE_YOUR_CALM` if too many arrive without forward progress.
    pub fn record_control_frame(&mut self) -> Result<(), H2Error> {
        self.control_frames_without_progress += 1;
        if self.control_frames_without_progress > self.max_control_frames_without_progress {
            return Err(H2Error::connection(
                H2ErrorCode::EnhanceYourCalm,
                "excessive control frames without application progress",
            ));
        }
        Ok(())
    }

    /// Resets the consecutive empty-DATA and control-without-progress counters upon forward
    /// inbound application progress (such as a new request/response or non-empty `DATA` payload).
    pub fn record_progress(&mut self) {
        self.consecutive_empty_data = 0;
        self.control_frames_without_progress = 0;
    }

    /// Resets only the control-without-progress counter upon actual outbound `DATA` transmission
    /// progress so long one-way uploads/downloads receiving `WINDOW_UPDATE` frames do not falsely
    /// trip `ENHANCE_YOUR_CALM`, while keeping empty-DATA and rapid-reset guards independent.
    pub fn record_outbound_progress(&mut self) {
        self.control_frames_without_progress = 0;
    }
}
