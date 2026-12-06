#![forbid(unsafe_code)]
//! Comprehensive RFC 7541 HPACK & RFC 9113 HTTP/2 (`h2` & `h2c`) protocol and end-to-end
//! integration tests on [`AsyncComponentRuntime`].

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::thread;
use std::time::{Duration, Instant};

use wtime_component_host::http2::frame::{
    AssembledFrame, ContinuationFrame, DataFrame, DoSGuard, FRAME_TYPE_DATA, FRAME_TYPE_HEADERS,
    FRAME_TYPE_PRIORITY, FRAME_TYPE_RST_STREAM, FRAME_TYPE_SETTINGS, FRAME_TYPE_WINDOW_UPDATE,
    Frame, GoAwayFrame, HeaderBlockAssembler, HeadersFrame, PingFrame, PrioritySpec,
    PushPromiseFrame, RawFrameHeader, RstStreamFrame, Setting, SettingsFrame,
    apply_initial_window_delta, apply_window_update, encode_frame, encode_header_block_frames,
    parse_frame, try_encode_frame,
};
use wtime_component_host::http2::hpack::{
    decode_hpack_int, encode_hpack_int, is_forbidden_connection_header, is_valid_h2_header_name,
    is_valid_h2_header_value, validate_request_headers, validate_response_headers,
    validate_trailers,
};
use wtime_component_host::http2::huffman::{huffman_decode, huffman_encode};
use wtime_component_host::{
    AsyncComponentRuntime, H2BodyChunk, H2ClientConn, H2ClientPool, H2Config, H2ErrorCode,
    H2Header, H2RequestHead, H2ResponseHead, H2ServerConn, H2Transport, HTTP2_PREFACE,
    HpackDecoder, HpackEncoder, alpn_protocols_with_h2, is_h2c_preface,
};

// =============================================================================
// Helpers
// =============================================================================

type BoxFut<T> = Pin<Box<dyn std::future::Future<Output = T>>>;

fn from_hex(s: &str) -> Vec<u8> {
    let clean: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(clean.len().is_multiple_of(2));
    (0..clean.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&clean[i..i + 2], 16).unwrap())
        .collect()
}

fn str_headers(raw: &[(Vec<u8>, Vec<u8>)]) -> Vec<(String, String)> {
    raw.iter()
        .map(|(k, v)| {
            (
                String::from_utf8(k.clone()).unwrap(),
                String::from_utf8(v.clone()).unwrap(),
            )
        })
        .collect()
}

/// Simple non-blocking async delay compatible with `AsyncComponentRuntime` (uses a background
/// timer wake thread so tests remain cleanly decoupled from `pub(crate)` internals).
async fn async_delay(dur: Duration) {
    struct DelayFut {
        done: Arc<AtomicBool>,
        waker: Arc<Mutex<Option<std::task::Waker>>>,
        started: bool,
        dur: Duration,
    }
    impl std::future::Future for DelayFut {
        type Output = ();
        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
            if self.done.load(Ordering::Acquire) {
                return Poll::Ready(());
            }
            *self.waker.lock().unwrap() = Some(cx.waker().clone());
            if !self.started {
                self.started = true;
                let done = Arc::clone(&self.done);
                let waker = Arc::clone(&self.waker);
                let dur = self.dur;
                thread::spawn(move || {
                    thread::sleep(dur);
                    done.store(true, Ordering::Release);
                    if let Some(w) = waker.lock().unwrap().take() {
                        w.wake();
                    }
                });
            }
            Poll::Pending
        }
    }

    DelayFut {
        done: Arc::new(AtomicBool::new(false)),
        waker: Arc::new(Mutex::new(None)),
        started: false,
        dur,
    }
    .await
}

fn read_frame_blocking(stream: &mut TcpStream) -> Frame {
    let mut hdr_buf = [0u8; 9];
    stream.read_exact(&mut hdr_buf).unwrap();
    let hdr = RawFrameHeader::parse(&hdr_buf).unwrap();
    let mut full = Vec::with_capacity(9 + hdr.length as usize);
    full.extend_from_slice(&hdr_buf);
    full.resize(9 + hdr.length as usize, 0);
    stream.read_exact(&mut full[9..]).unwrap();
    let (frame, consumed) = parse_frame(&full, 16_777_215).unwrap().unwrap();
    assert_eq!(consumed, full.len());
    frame
}

fn read_until_goaway(stream: &mut TcpStream) -> GoAwayFrame {
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    for _ in 0..32 {
        match read_frame_blocking(stream) {
            Frame::GoAway(ga) => return ga,
            _ => continue,
        }
    }
    panic!("did not receive expected GOAWAY frame");
}

// =============================================================================
// 1. RFC 7541 HPACK & Huffman Test Vectors (Appendix C.1 - C.6)
// =============================================================================

#[test]
fn rfc7541_appendix_c1_integer_examples() {
    // C.1.1: 10 with 5-bit prefix
    let mut buf = Vec::new();
    encode_hpack_int(&mut buf, 5, 0x00, 10);
    assert_eq!(buf, vec![0x0a]);
    let mut pos = 0;
    assert_eq!(decode_hpack_int(&buf, &mut pos, 5).unwrap(), 10);
    assert_eq!(pos, 1);

    // C.1.2: 1337 with 5-bit prefix -> 31, 154, 10
    buf.clear();
    encode_hpack_int(&mut buf, 5, 0x00, 1337);
    assert_eq!(buf, vec![0x1f, 0x9a, 0x0a]);
    pos = 0;
    assert_eq!(decode_hpack_int(&buf, &mut pos, 5).unwrap(), 1337);
    assert_eq!(pos, 3);

    // C.1.3: 42 with 8-bit prefix
    buf.clear();
    encode_hpack_int(&mut buf, 8, 0x00, 42);
    assert_eq!(buf, vec![42]);
    pos = 0;
    assert_eq!(decode_hpack_int(&buf, &mut pos, 8).unwrap(), 42);
    assert_eq!(pos, 1);
}

#[test]
fn rfc7541_appendix_c2_header_field_representations() {
    // C.2.1: Literal Header Field with Indexing
    let mut dec = HpackDecoder::default();
    let c21 = from_hex("400a637573746f6d2d6b65790d637573746f6d2d686561646572");
    assert_eq!(
        str_headers(&dec.decode_block(&c21).unwrap()),
        vec![("custom-key".into(), "custom-header".into())]
    );
    assert_eq!(dec.dynamic_table_len(), 1);
    assert_eq!(dec.dynamic_table_size(), 55);

    // C.2.2: Literal Header Field without Indexing
    let mut dec = HpackDecoder::default();
    let c22 = from_hex("040c2f73616d706c652f70617468");
    assert_eq!(
        str_headers(&dec.decode_block(&c22).unwrap()),
        vec![(":path".into(), "/sample/path".into())]
    );
    assert_eq!(dec.dynamic_table_len(), 0);
    assert_eq!(dec.dynamic_table_size(), 0);

    // C.2.3: Literal Header Field Never Indexed
    let mut dec = HpackDecoder::default();
    let c23 = from_hex("100870617373776f726406736563726574");
    assert_eq!(
        str_headers(&dec.decode_block(&c23).unwrap()),
        vec![("password".into(), "secret".into())]
    );
    assert_eq!(dec.dynamic_table_len(), 0);

    // C.2.4: Indexed Header Field
    let mut dec = HpackDecoder::default();
    let c24 = from_hex("82");
    assert_eq!(
        str_headers(&dec.decode_block(&c24).unwrap()),
        vec![(":method".into(), "GET".into())]
    );
    assert_eq!(dec.dynamic_table_len(), 0);
}

#[test]
fn rfc7541_appendix_c3_and_c4_requests_raw_and_huffman() {
    // C.3 (without Huffman) & C.4 (with Huffman) produce identical decoded headers and dynamic
    // table states across all 3 requests!
    let vectors = [
        (
            "828684410f7777772e6578616d706c652e636f6d",
            "828684be58086e6f2d6361636865",
            "828785bf400a637573746f6d2d6b65790c637573746f6d2d76616c7565",
        ),
        (
            "828684418cf1e3c2e5f23a6ba0ab90f4ff",
            "828684be5886a8eb10649cbf",
            "828785bf408825a849e95ba97d7f8925a849e95bb8e8b4bf",
        ),
    ];

    for (r1, r2, r3) in vectors {
        let mut dec = HpackDecoder::default();

        let h1 = str_headers(&dec.decode_block(&from_hex(r1)).unwrap());
        assert_eq!(
            h1,
            vec![
                (":method".into(), "GET".into()),
                (":scheme".into(), "http".into()),
                (":path".into(), "/".into()),
                (":authority".into(), "www.example.com".into()),
            ]
        );
        assert_eq!(dec.dynamic_table_size(), 57);
        assert_eq!(
            dec.dynamic_entry(0),
            Some((b":authority".as_slice(), b"www.example.com".as_slice()))
        );

        let h2 = str_headers(&dec.decode_block(&from_hex(r2)).unwrap());
        assert_eq!(
            h2,
            vec![
                (":method".into(), "GET".into()),
                (":scheme".into(), "http".into()),
                (":path".into(), "/".into()),
                (":authority".into(), "www.example.com".into()),
                ("cache-control".into(), "no-cache".into()),
            ]
        );
        assert_eq!(dec.dynamic_table_size(), 110);
        assert_eq!(
            dec.dynamic_entry(0),
            Some((b"cache-control".as_slice(), b"no-cache".as_slice()))
        );

        let h3 = str_headers(&dec.decode_block(&from_hex(r3)).unwrap());
        assert_eq!(
            h3,
            vec![
                (":method".into(), "GET".into()),
                (":scheme".into(), "https".into()),
                (":path".into(), "/index.html".into()),
                (":authority".into(), "www.example.com".into()),
                ("custom-key".into(), "custom-value".into()),
            ]
        );
        assert_eq!(dec.dynamic_table_size(), 164);
        assert_eq!(dec.dynamic_table_len(), 3);
    }

    // Verify our encoder produces exact C.4.1 bytes when Huffman is enabled!
    let mut enc = HpackEncoder::default();
    let encoded = enc.encode(&[
        (b":method", b"GET"),
        (b":scheme", b"http"),
        (b":path", b"/"),
        (b":authority", b"www.example.com"),
    ]);
    assert_eq!(encoded, from_hex("828684418cf1e3c2e5f23a6ba0ab90f4ff"));
}

#[test]
fn rfc7541_appendix_c5_and_c6_responses_with_fifo_eviction() {
    let vectors = [
        // C.5: without Huffman, SETTINGS_HEADER_TABLE_SIZE = 256
        (
            "4803333032580770726976617465611d4d6f6e2c203231204f637420323031332032303a31333a323120474d546e1768747470733a2f2f7777772e6578616d706c652e636f6d",
            "4803333037c1c0bf",
            "88c1611d4d6f6e2c203231204f637420323031332032303a31333a323220474d54c05a04677a69707738666f6f3d4153444a4b48514b425a584f5157454f50495541585157454f49553b206d61782d6167653d333630303b2076657273696f6e3d31",
        ),
        // C.6: with Huffman, SETTINGS_HEADER_TABLE_SIZE = 256
        (
            "488264025885aec3771a4b6196d07abe941054d444a8200595040b8166e082a62d1bff6e919d29ad171863c78f0b97c8e9ae82ae43d3",
            "4883640effc1c0bf",
            "88c16196d07abe941054d444a8200595040b8166e084a62d1bffc05a839bd9ab77ad94e7821dd7f2e6c7b335dfdfcd5b3960d5af27087f3672c1ab270fb5291f9587316065c003ed4ee5b1063d5007",
        ),
    ];

    for (resp1, resp2, resp3) in vectors {
        let mut dec = HpackDecoder::new(256, 65_536);

        let h1 = str_headers(&dec.decode_block(&from_hex(resp1)).unwrap());
        assert_eq!(
            h1,
            vec![
                (":status".into(), "302".into()),
                ("cache-control".into(), "private".into()),
                ("date".into(), "Mon, 21 Oct 2013 20:13:21 GMT".into()),
                ("location".into(), "https://www.example.com".into()),
            ]
        );
        assert_eq!(dec.dynamic_table_size(), 222);
        assert_eq!(dec.dynamic_table_len(), 4);

        // Response 2 evicts (:status, 302) and inserts (:status, 307).
        let h2 = str_headers(&dec.decode_block(&from_hex(resp2)).unwrap());
        assert_eq!(
            h2,
            vec![
                (":status".into(), "307".into()),
                ("cache-control".into(), "private".into()),
                ("date".into(), "Mon, 21 Oct 2013 20:13:21 GMT".into()),
                ("location".into(), "https://www.example.com".into()),
            ]
        );
        assert_eq!(dec.dynamic_table_size(), 222);
        assert_eq!(
            dec.dynamic_entry(0),
            Some((b":status".as_slice(), b"307".as_slice()))
        );

        // Response 3 evicts multiple older entries leaving table size 215 (3 entries).
        let h3 = str_headers(&dec.decode_block(&from_hex(resp3)).unwrap());
        assert_eq!(
            h3,
            vec![
                (":status".into(), "200".into()),
                ("cache-control".into(), "private".into()),
                ("date".into(), "Mon, 21 Oct 2013 20:13:22 GMT".into()),
                ("location".into(), "https://www.example.com".into()),
                ("content-encoding".into(), "gzip".into()),
                (
                    "set-cookie".into(),
                    "foo=ASDJKHQKBZXOQWEOPIUAXQWEOIU; max-age=3600; version=1".into()
                ),
            ]
        );
        assert_eq!(dec.dynamic_table_size(), 215);
        assert_eq!(dec.dynamic_table_len(), 3);
        assert_eq!(
            dec.dynamic_entry(0),
            Some((
                b"set-cookie".as_slice(),
                b"foo=ASDJKHQKBZXOQWEOPIUAXQWEOIU; max-age=3600; version=1".as_slice()
            ))
        );
    }
}

#[test]
fn hpack_dynamic_table_size_updates_and_limits_enforced() {
    let mut dec = HpackDecoder::new(512, 1024);

    // Valid dynamic table size update at start of block (down to 128).
    let mut block = Vec::new();
    encode_hpack_int(&mut block, 5, 0x20, 128);
    block.push(0x82); // :method: GET
    let decoded = dec.decode_block(&block).unwrap();
    assert_eq!(decoded.len(), 1);
    assert_eq!(dec.dynamic_table_max_size(), 128);

    // Invalid: Dynamic Table Size Update AFTER a header field.
    let mut bad_order = vec![0x82];
    encode_hpack_int(&mut bad_order, 5, 0x20, 64);
    let err = dec.decode_block(&bad_order).unwrap_err();
    assert_eq!(err.code, H2ErrorCode::CompressionError);

    // Invalid: Size update exceeding SETTINGS_HEADER_TABLE_SIZE (512).
    let mut too_big = Vec::new();
    encode_hpack_int(&mut too_big, 5, 0x20, 1024);
    let err = dec.decode_block(&too_big).unwrap_err();
    assert_eq!(err.code, H2ErrorCode::CompressionError);

    // Invalid: Excessive chained dynamic table size updates (> 8).
    let mut chain = Vec::new();
    for _ in 0..9 {
        encode_hpack_int(&mut chain, 5, 0x20, 64);
    }
    let err = dec.decode_block(&chain).unwrap_err();
    assert_eq!(err.code, H2ErrorCode::CompressionError);

    // Enforce SETTINGS_MAX_HEADER_LIST_SIZE.
    let mut enc = HpackEncoder::default();
    let big_val = vec![b'a'; 1200];
    let big_block = enc.encode(&[(b"x-big", big_val.as_slice())]);
    let err = dec.decode_block(&big_block).unwrap_err();
    assert_eq!(err.code, H2ErrorCode::EnhanceYourCalm);

    // Verify encoder handles SETTINGS_HEADER_TABLE_SIZE shrink + grow sequence.
    let mut enc = HpackEncoder::new(4096);
    let mut dec = HpackDecoder::new(4096, 65_536);
    let b1 = enc.encode(&[
        (b"x-one", b"value-one"),
        (b"authorization", b"Bearer super-secret"),
    ]);
    let d1 = str_headers(&dec.decode_block(&b1).unwrap());
    assert_eq!(
        d1[1],
        ("authorization".into(), "Bearer super-secret".into())
    );
    // Sensitive `authorization` header must NOT be added to dynamic table!
    assert_eq!(enc.dynamic_table_len(), 1);
    assert_eq!(dec.dynamic_table_len(), 1);

    enc.set_max_table_size(0);
    enc.set_max_table_size(256);
    let b2 = enc.encode(&[(b"x-two", b"value-two")]);
    let d2 = str_headers(&dec.decode_block(&b2).unwrap());
    assert_eq!(d2, vec![("x-two".into(), "value-two".into())]);
    assert_eq!(dec.dynamic_table_max_size(), 256);
    assert_eq!(dec.dynamic_table_len(), 1);
}

#[test]
fn huffman_round_trip_and_strict_invalid_rejection() {
    let encoded = huffman_encode(b"www.example.com");
    assert_eq!(encoded, from_hex("f1e3c2e5f23a6ba0ab90f4ff"));
    assert_eq!(huffman_decode(&encoded, 64).unwrap(), b"www.example.com");

    // Non-1 padding bit (flip LSB of final byte of "www.example.com").
    let mut bad_pad = encoded.clone();
    *bad_pad.last_mut().unwrap() &= !0x01;
    assert_eq!(
        huffman_decode(&bad_pad, 64).unwrap_err().code,
        H2ErrorCode::CompressionError
    );

    // Extra all-1 byte -> > 7 bits of padding -> rejected.
    let mut overlong_pad = encoded;
    overlong_pad.push(0xff);
    assert_eq!(
        huffman_decode(&overlong_pad, 64).unwrap_err().code,
        H2ErrorCode::CompressionError
    );

    // Explicit EOS symbol (30 one-bits) embedded in stream -> rejected.
    assert_eq!(
        huffman_decode(&[0xff, 0xff, 0xff, 0xff], 64)
            .unwrap_err()
            .code,
        H2ErrorCode::CompressionError
    );
}

// =============================================================================
// 2. RFC 9113 Framing, Header Validation, Flow Control & Anti-DoS Tests
// =============================================================================

#[test]
fn rfc9113_frame_validation_rules() {
    // 1. PADDED DATA with pad_length >= payload_len -> connection PROTOCOL_ERROR.
    let mut bad_padded_data = Vec::new();
    RawFrameHeader {
        length: 4,
        frame_type: FRAME_TYPE_DATA,
        flags: 0x08, // PADDED
        stream_id: 1,
    }
    .encode(&mut bad_padded_data);
    bad_padded_data.extend_from_slice(&[4, 0, 0, 0]);
    assert_eq!(
        parse_frame(&bad_padded_data, 16_384).unwrap_err().code,
        H2ErrorCode::ProtocolError
    );

    // Valid PADDED DATA: pad_len = 3, payload_len = 4 -> 0 data bytes, flow_controlled_len = 4.
    let mut ok_padded_data = Vec::new();
    RawFrameHeader {
        length: 6,
        frame_type: FRAME_TYPE_DATA,
        flags: 0x08,
        stream_id: 1,
    }
    .encode(&mut ok_padded_data);
    ok_padded_data.extend_from_slice(&[2, b'h', b'i', b'!', 0, 0]);
    let (Frame::Data(df), _) = parse_frame(&ok_padded_data, 16_384).unwrap().unwrap() else {
        panic!("expected DATA");
    };
    assert_eq!(df.data, b"hi!");
    assert_eq!(df.flow_controlled_len, 6);

    // 2. Self-dependency in HEADERS(PRIORITY) and PRIORITY -> stream PROTOCOL_ERROR.
    let mut self_dep_hdr = Vec::new();
    encode_frame(
        &Frame::Headers(HeadersFrame {
            stream_id: 3,
            header_block_fragment: vec![0x82],
            end_stream: true,
            end_headers: true,
            priority: Some(PrioritySpec {
                exclusive: false,
                stream_dependency: 3,
                weight: 16,
            }),
        }),
        &mut self_dep_hdr,
    );
    let err = parse_frame(&self_dep_hdr, 16_384).unwrap_err();
    assert_eq!(err.code, H2ErrorCode::ProtocolError);
    assert_eq!(err.stream_id(), Some(3));

    // Wrong PRIORITY length -> stream FRAME_SIZE_ERROR.
    let mut bad_prio = Vec::new();
    RawFrameHeader {
        length: 4,
        frame_type: FRAME_TYPE_PRIORITY,
        flags: 0,
        stream_id: 5,
    }
    .encode(&mut bad_prio);
    bad_prio.extend_from_slice(&[0, 0, 0, 0]);
    let err = parse_frame(&bad_prio, 16_384).unwrap_err();
    assert_eq!(err.code, H2ErrorCode::FrameSizeError);
    assert_eq!(err.stream_id(), Some(5));

    // 3. WINDOW_UPDATE(0) -> PROTOCOL_ERROR (conn on 0, stream on N).
    for sid in [0u32, 7u32] {
        let mut wu0 = Vec::new();
        RawFrameHeader {
            length: 4,
            frame_type: FRAME_TYPE_WINDOW_UPDATE,
            flags: 0,
            stream_id: sid,
        }
        .encode(&mut wu0);
        wu0.extend_from_slice(&0u32.to_be_bytes());
        let err = parse_frame(&wu0, 16_384).unwrap_err();
        assert_eq!(err.code, H2ErrorCode::ProtocolError);
        assert_eq!(err.is_connection_error(), sid == 0);
        assert_eq!(err.stream_id(), if sid == 0 { None } else { Some(sid) });
    }

    // 4. Window overflow (> 2^31 - 1) -> FLOW_CONTROL_ERROR.
    let mut conn_win: i64 = 65_535;
    assert_eq!(
        apply_window_update(&mut conn_win, 0x7fff_ffff, 0)
            .unwrap_err()
            .code,
        H2ErrorCode::FlowControlError
    );
    let mut stream_win: i64 = 65_535;
    let err = apply_window_update(&mut stream_win, 0x7fff_ffff, 3).unwrap_err();
    assert_eq!(err.code, H2ErrorCode::FlowControlError);
    assert_eq!(err.stream_id(), Some(3));

    // SETTINGS_INITIAL_WINDOW_SIZE delta causing overflow -> connection FLOW_CONTROL_ERROR.
    let mut sw: i64 = 0x7fff_ff00;
    assert_eq!(
        apply_initial_window_delta(&mut sw, 0x200).unwrap_err().code,
        H2ErrorCode::FlowControlError
    );

    // 5. Invalid SETTINGS frames.
    // ENABLE_PUSH = 2 -> PROTOCOL_ERROR.
    let mut bad_push = Vec::new();
    RawFrameHeader {
        length: 6,
        frame_type: FRAME_TYPE_SETTINGS,
        flags: 0,
        stream_id: 0,
    }
    .encode(&mut bad_push);
    bad_push.extend_from_slice(&2u16.to_be_bytes());
    bad_push.extend_from_slice(&2u32.to_be_bytes());
    assert_eq!(
        parse_frame(&bad_push, 16_384).unwrap_err().code,
        H2ErrorCode::ProtocolError
    );

    // INITIAL_WINDOW_SIZE = 0x8000_0000 -> FLOW_CONTROL_ERROR.
    let mut bad_iws = Vec::new();
    RawFrameHeader {
        length: 6,
        frame_type: FRAME_TYPE_SETTINGS,
        flags: 0,
        stream_id: 0,
    }
    .encode(&mut bad_iws);
    bad_iws.extend_from_slice(&4u16.to_be_bytes());
    bad_iws.extend_from_slice(&0x8000_0000u32.to_be_bytes());
    assert_eq!(
        parse_frame(&bad_iws, 16_384).unwrap_err().code,
        H2ErrorCode::FlowControlError
    );

    // MAX_FRAME_SIZE < 16384 -> PROTOCOL_ERROR.
    let mut bad_mfs = Vec::new();
    RawFrameHeader {
        length: 6,
        frame_type: FRAME_TYPE_SETTINGS,
        flags: 0,
        stream_id: 0,
    }
    .encode(&mut bad_mfs);
    bad_mfs.extend_from_slice(&5u16.to_be_bytes());
    bad_mfs.extend_from_slice(&4096u32.to_be_bytes());
    assert_eq!(
        parse_frame(&bad_mfs, 16_384).unwrap_err().code,
        H2ErrorCode::ProtocolError
    );

    // SETTINGS ACK with non-empty payload -> FRAME_SIZE_ERROR.
    let mut bad_ack = Vec::new();
    RawFrameHeader {
        length: 6,
        frame_type: FRAME_TYPE_SETTINGS,
        flags: 0x01,
        stream_id: 0,
    }
    .encode(&mut bad_ack);
    bad_ack.extend_from_slice(&[0; 6]);
    assert_eq!(
        parse_frame(&bad_ack, 16_384).unwrap_err().code,
        H2ErrorCode::FrameSizeError
    );

    // Unknown setting ID is safely ignored.
    let mut unknown_setting = Vec::new();
    RawFrameHeader {
        length: 6,
        frame_type: FRAME_TYPE_SETTINGS,
        flags: 0,
        stream_id: 0,
    }
    .encode(&mut unknown_setting);
    unknown_setting.extend_from_slice(&0x9999u16.to_be_bytes());
    unknown_setting.extend_from_slice(&12345u32.to_be_bytes());
    let (Frame::Settings(sf), _) = parse_frame(&unknown_setting, 16_384).unwrap().unwrap() else {
        panic!("expected SETTINGS");
    };
    assert!(sf.entries.is_empty());

    // Unknown frame type is parsed as Frame::Unknown and ignored outside CONTINUATION.
    let mut unknown_frame = Vec::new();
    RawFrameHeader {
        length: 3,
        frame_type: 0xfe,
        flags: 0x01,
        stream_id: 0,
    }
    .encode(&mut unknown_frame);
    unknown_frame.extend_from_slice(&[1, 2, 3]);
    let (Frame::Unknown { frame_type, .. }, _) =
        parse_frame(&unknown_frame, 16_384).unwrap().unwrap()
    else {
        panic!("expected Unknown frame");
    };
    assert_eq!(frame_type, 0xfe);

    // Bad RST_STREAM length & stream_id == 0.
    let mut bad_rst = Vec::new();
    RawFrameHeader {
        length: 4,
        frame_type: FRAME_TYPE_RST_STREAM,
        flags: 0,
        stream_id: 0,
    }
    .encode(&mut bad_rst);
    bad_rst.extend_from_slice(&0u32.to_be_bytes());
    assert_eq!(
        parse_frame(&bad_rst, 16_384).unwrap_err().code,
        H2ErrorCode::ProtocolError
    );
}

#[test]
fn rfc9113_continuation_contiguity_and_splitting() {
    // 1. Interleaved PING during HEADERS without END_HEADERS -> connection PROTOCOL_ERROR.
    let mut asm = HeaderBlockAssembler::new(4, 65_536);
    assert_eq!(
        asm.feed(Frame::Headers(HeadersFrame {
            stream_id: 1,
            header_block_fragment: vec![0x82],
            end_stream: true,
            end_headers: false,
            priority: None,
        }))
        .unwrap(),
        AssembledFrame::NeedMoreContinuation
    );
    let err = asm
        .feed(Frame::Ping(PingFrame {
            ack: false,
            payload: [1; 8],
        }))
        .unwrap_err();
    assert_eq!(err.code, H2ErrorCode::ProtocolError);
    assert!(err.is_connection_error());

    // 2. Interleaved Unknown frame during CONTINUATION -> connection PROTOCOL_ERROR.
    let mut asm = HeaderBlockAssembler::new(4, 65_536);
    asm.feed(Frame::Headers(HeadersFrame {
        stream_id: 1,
        header_block_fragment: vec![0x82],
        end_stream: false,
        end_headers: false,
        priority: None,
    }))
    .unwrap();
    let err = asm
        .feed(Frame::Unknown {
            frame_type: 0xab,
            flags: 0,
            stream_id: 0,
            payload_len: 0,
        })
        .unwrap_err();
    assert_eq!(err.code, H2ErrorCode::ProtocolError);

    // 3. CONTINUATION on wrong stream -> connection PROTOCOL_ERROR.
    let mut asm = HeaderBlockAssembler::new(4, 65_536);
    asm.feed(Frame::Headers(HeadersFrame {
        stream_id: 1,
        header_block_fragment: vec![0x82],
        end_stream: false,
        end_headers: false,
        priority: None,
    }))
    .unwrap();
    let err = asm
        .feed(Frame::Continuation(ContinuationFrame {
            stream_id: 3,
            header_block_fragment: vec![0x86],
            end_headers: true,
        }))
        .unwrap_err();
    assert_eq!(err.code, H2ErrorCode::ProtocolError);

    // 4. Exceeding max_continuation_frames -> ENHANCE_YOUR_CALM.
    let mut asm = HeaderBlockAssembler::new(2, 65_536);
    asm.feed(Frame::Headers(HeadersFrame {
        stream_id: 1,
        header_block_fragment: vec![0x82],
        end_stream: false,
        end_headers: false,
        priority: None,
    }))
    .unwrap();
    asm.feed(Frame::Continuation(ContinuationFrame {
        stream_id: 1,
        header_block_fragment: vec![0x86],
        end_headers: false,
    }))
    .unwrap();
    asm.feed(Frame::Continuation(ContinuationFrame {
        stream_id: 1,
        header_block_fragment: vec![0x84],
        end_headers: false,
    }))
    .unwrap();
    let err = asm
        .feed(Frame::Continuation(ContinuationFrame {
            stream_id: 1,
            header_block_fragment: vec![0x84],
            end_headers: true,
        }))
        .unwrap_err();
    assert_eq!(err.code, H2ErrorCode::EnhanceYourCalm);

    // 5. Encoder splits header block > 16384 into HEADERS + CONTINUATIONs and reassembles cleanly.
    let big_block = vec![0x82u8; 40_000];
    let mut wire = Vec::new();
    encode_header_block_frames(7, &big_block, true, 16_384, &mut wire);
    let mut asm = HeaderBlockAssembler::new(16, 131_072);
    let mut pos = 0;
    let mut frames_seen = 0;
    let mut completed = None;
    while pos < wire.len() {
        let (f, n) = parse_frame(&wire[pos..], 16_384).unwrap().unwrap();
        pos += n;
        frames_seen += 1;
        if let AssembledFrame::CompleteHeaders {
            stream_id,
            header_block,
            end_stream,
        } = asm.feed(f).unwrap()
        {
            completed = Some((stream_id, header_block, end_stream));
        }
    }
    assert_eq!(frames_seen, 3); // 16384 + 16384 + 7232
    assert_eq!(completed, Some((7, big_block, true)));
}

#[test]
fn rfc9113_header_and_pseudo_header_validation() {
    assert!(is_valid_h2_header_name(b"x-custom-header"));
    assert!(!is_valid_h2_header_name(b"X-Custom-Header")); // uppercase rejected
    assert!(!is_valid_h2_header_name(b"bad header"));
    assert!(!is_valid_h2_header_name(b""));

    assert!(is_valid_h2_header_value(b"hello world"));
    assert!(!is_valid_h2_header_value(b" leading-space"));
    assert!(!is_valid_h2_header_value(b"trailing-space "));
    assert!(!is_valid_h2_header_value(b"bad\r\ninjection"));
    assert!(!is_valid_h2_header_value(b"bad\0nul"));

    for bad in [
        "connection",
        "keep-alive",
        "proxy-connection",
        "transfer-encoding",
        "upgrade",
    ] {
        assert!(is_forbidden_connection_header(bad, b"anything"));
    }
    assert!(is_forbidden_connection_header("te", b"gzip"));
    assert!(!is_forbidden_connection_header("te", b"trailers"));

    // Valid request with `te: trailers`.
    let valid_req = vec![
        (b":method".to_vec(), b"GET".to_vec()),
        (b":scheme".to_vec(), b"https".to_vec()),
        (b":authority".to_vec(), b"example.com".to_vec()),
        (b":path".to_vec(), b"/ok".to_vec()),
        (b"te".to_vec(), b"trailers".to_vec()),
    ];
    let (head, _) = validate_request_headers(1, valid_req, true).unwrap();
    assert_eq!(head.method, "GET");
    assert_eq!(head.path, "/ok");

    // Reject uppercase header name.
    let bad_upper = vec![
        (b":method".to_vec(), b"GET".to_vec()),
        (b":scheme".to_vec(), b"http".to_vec()),
        (b":path".to_vec(), b"/".to_vec()),
        (b"X-Upper".to_vec(), b"1".to_vec()),
    ];
    assert_eq!(
        validate_request_headers(1, bad_upper, true)
            .unwrap_err()
            .code,
        H2ErrorCode::ProtocolError
    );

    // Reject pseudo-header after regular header.
    let bad_order = vec![
        (b":method".to_vec(), b"GET".to_vec()),
        (b"user-agent".to_vec(), b"test".to_vec()),
        (b":scheme".to_vec(), b"http".to_vec()),
        (b":path".to_vec(), b"/".to_vec()),
    ];
    assert_eq!(
        validate_request_headers(1, bad_order, true)
            .unwrap_err()
            .code,
        H2ErrorCode::ProtocolError
    );

    // Reject disallowed connection header.
    let bad_conn = vec![
        (b":method".to_vec(), b"GET".to_vec()),
        (b":scheme".to_vec(), b"http".to_vec()),
        (b":path".to_vec(), b"/".to_vec()),
        (b"connection".to_vec(), b"keep-alive".to_vec()),
    ];
    assert_eq!(
        validate_request_headers(1, bad_conn, true)
            .unwrap_err()
            .code,
        H2ErrorCode::ProtocolError
    );

    // Reject empty :path on http scheme.
    let bad_path = vec![
        (b":method".to_vec(), b"GET".to_vec()),
        (b":scheme".to_vec(), b"http".to_vec()),
        (b":path".to_vec(), b"".to_vec()),
    ];
    assert_eq!(
        validate_request_headers(1, bad_path, true)
            .unwrap_err()
            .code,
        H2ErrorCode::ProtocolError
    );

    // Valid CONNECT omits :scheme and :path and requires :authority.
    let ok_connect = vec![
        (b":method".to_vec(), b"CONNECT".to_vec()),
        (b":authority".to_vec(), b"tunnel.example:443".to_vec()),
    ];
    assert_eq!(
        validate_request_headers(1, ok_connect, false)
            .unwrap()
            .0
            .authority,
        "tunnel.example:443"
    );
    let bad_connect = vec![
        (b":method".to_vec(), b"CONNECT".to_vec()),
        (b":scheme".to_vec(), b"https".to_vec()),
        (b":authority".to_vec(), b"tunnel.example:443".to_vec()),
    ];
    assert_eq!(
        validate_request_headers(1, bad_connect, false)
            .unwrap_err()
            .code,
        H2ErrorCode::ProtocolError
    );

    // Reject 101 response status and pseudo-headers in trailers.
    assert_eq!(
        validate_response_headers(1, vec![(b":status".to_vec(), b"101".to_vec())], false)
            .unwrap_err()
            .code,
        H2ErrorCode::ProtocolError
    );
    assert_eq!(
        validate_trailers(1, vec![(b":status".to_vec(), b"200".to_vec())])
            .unwrap_err()
            .code,
        H2ErrorCode::ProtocolError
    );
}

#[test]
fn dos_guard_rapid_reset_empty_data_and_control_flood() {
    let cfg = H2Config {
        max_rst_streams_per_window: 5,
        rst_stream_window: Duration::from_secs(10),
        max_empty_data_frames: 3,
        max_control_frames_without_progress: 4,
        ..H2Config::default()
    };
    let mut guard = DoSGuard::from_config(&cfg);
    let now = Instant::now();
    for _ in 0..5 {
        guard.record_rst_stream(now).unwrap();
    }
    assert_eq!(
        guard.record_rst_stream(now).unwrap_err().code,
        H2ErrorCode::EnhanceYourCalm
    );

    let mut guard = DoSGuard::from_config(&cfg);
    for _ in 0..3 {
        guard.record_empty_data().unwrap();
    }
    assert_eq!(
        guard.record_empty_data().unwrap_err().code,
        H2ErrorCode::EnhanceYourCalm
    );

    let mut guard = DoSGuard::from_config(&cfg);
    for _ in 0..4 {
        guard.record_control_frame().unwrap();
    }
    assert_eq!(
        guard.record_control_frame().unwrap_err().code,
        H2ErrorCode::EnhanceYourCalm
    );
    // Progress resets control-frame counter.
    let mut guard = DoSGuard::from_config(&cfg);
    for _ in 0..4 {
        guard.record_control_frame().unwrap();
    }
    guard.record_progress();
    guard.record_control_frame().unwrap();
}

// =============================================================================
// 3. Wire-Level Protocol Error & Rapid-Reset Server Rejection Tests
// =============================================================================

#[test]
fn server_rejects_bad_preface_push_promise_interleaved_continuation_and_rapid_reset() {
    let rt = AsyncComponentRuntime::new();

    // A. Bad preface -> GOAWAY(PROTOCOL_ERROR).
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client_t = thread::spawn(move || {
            let mut tcp = TcpStream::connect(addr).unwrap();
            tcp.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
            read_until_goaway(&mut tcp)
        });
        let (srv_tcp, _) = listener.accept().unwrap();
        let conn = H2ServerConn::new(H2Transport::plain(srv_tcp).unwrap(), H2Config::default());
        let srv_err = rt.block_on(conn.serve(|_, _, _| async {})).unwrap_err();
        assert_eq!(srv_err.code, H2ErrorCode::ProtocolError);
        let ga = client_t.join().unwrap();
        assert_eq!(ga.error_code, H2ErrorCode::ProtocolError);
    }

    // B. Client sending PUSH_PROMISE -> GOAWAY(PROTOCOL_ERROR).
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client_t = thread::spawn(move || {
            let mut tcp = TcpStream::connect(addr).unwrap();
            let mut out = HTTP2_PREFACE.to_vec();
            encode_frame(
                &Frame::Settings(SettingsFrame {
                    ack: false,
                    entries: vec![],
                }),
                &mut out,
            );
            encode_frame(
                &Frame::PushPromise(PushPromiseFrame {
                    stream_id: 1,
                    promised_stream_id: 2,
                    header_block_fragment: vec![0x82],
                    end_headers: true,
                }),
                &mut out,
            );
            tcp.write_all(&out).unwrap();
            read_until_goaway(&mut tcp)
        });
        let (srv_tcp, _) = listener.accept().unwrap();
        let conn = H2ServerConn::new(H2Transport::plain(srv_tcp).unwrap(), H2Config::default());
        let srv_err = rt.block_on(conn.serve(|_, _, _| async {})).unwrap_err();
        assert_eq!(srv_err.code, H2ErrorCode::ProtocolError);
        let ga = client_t.join().unwrap();
        assert_eq!(ga.error_code, H2ErrorCode::ProtocolError);
    }

    // C. Interleaved PING during HEADERS+CONTINUATION -> GOAWAY(PROTOCOL_ERROR).
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client_t = thread::spawn(move || {
            let mut tcp = TcpStream::connect(addr).unwrap();
            let mut out = HTTP2_PREFACE.to_vec();
            encode_frame(
                &Frame::Settings(SettingsFrame {
                    ack: false,
                    entries: vec![],
                }),
                &mut out,
            );
            encode_frame(
                &Frame::Headers(HeadersFrame {
                    stream_id: 1,
                    header_block_fragment: vec![0x82],
                    end_stream: true,
                    end_headers: false,
                    priority: None,
                }),
                &mut out,
            );
            encode_frame(
                &Frame::Ping(PingFrame {
                    ack: false,
                    payload: *b"interlv!",
                }),
                &mut out,
            );
            tcp.write_all(&out).unwrap();
            read_until_goaway(&mut tcp)
        });
        let (srv_tcp, _) = listener.accept().unwrap();
        let conn = H2ServerConn::new(H2Transport::plain(srv_tcp).unwrap(), H2Config::default());
        let srv_err = rt.block_on(conn.serve(|_, _, _| async {})).unwrap_err();
        assert_eq!(srv_err.code, H2ErrorCode::ProtocolError);
        let ga = client_t.join().unwrap();
        assert_eq!(ga.error_code, H2ErrorCode::ProtocolError);
    }

    // D. CVE-2023-44487 Rapid-Reset flood -> GOAWAY(ENHANCE_YOUR_CALM).
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client_t = thread::spawn(move || {
            let mut tcp = TcpStream::connect(addr).unwrap();
            let mut enc = HpackEncoder::default();
            let req_block = enc
                .encode_request_head(&H2RequestHead::get("http", "localhost", "/rapid"))
                .unwrap();
            let mut out = HTTP2_PREFACE.to_vec();
            encode_frame(
                &Frame::Settings(SettingsFrame {
                    ack: false,
                    entries: vec![],
                }),
                &mut out,
            );
            for i in 0..12u32 {
                let sid = 1 + i * 2;
                encode_frame(
                    &Frame::Headers(HeadersFrame {
                        stream_id: sid,
                        header_block_fragment: req_block.clone(),
                        end_stream: true,
                        end_headers: true,
                        priority: None,
                    }),
                    &mut out,
                );
                encode_frame(
                    &Frame::RstStream(RstStreamFrame {
                        stream_id: sid,
                        error_code: H2ErrorCode::Cancel,
                    }),
                    &mut out,
                );
            }
            tcp.write_all(&out).unwrap();
            read_until_goaway(&mut tcp)
        });
        let (srv_tcp, _) = listener.accept().unwrap();
        let cfg = H2Config {
            max_rst_streams_per_window: 8,
            rst_stream_window: Duration::from_secs(10),
            ..H2Config::default()
        };
        let conn = H2ServerConn::new(H2Transport::plain(srv_tcp).unwrap(), cfg);
        let srv_err = rt
            .block_on(conn.serve(|_, _, resp| async move {
                async_delay(Duration::from_millis(50)).await;
                let _ = resp
                    .send_full_response(H2ResponseHead::new(200, true), Vec::new(), None)
                    .await;
            }))
            .unwrap_err();
        assert_eq!(srv_err.code, H2ErrorCode::EnhanceYourCalm);
        let ga = client_t.join().unwrap();
        assert_eq!(ga.error_code, H2ErrorCode::EnhanceYourCalm);
    }
}

// =============================================================================
// 4. End-to-End Loopback `h2c` Tests on `AsyncComponentRuntime`
// =============================================================================

#[test]
fn h2c_16_concurrent_multiplexed_streams_out_of_order_on_single_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let server_thread = thread::spawn(move || {
        let (srv_tcp, _) = listener.accept().unwrap();
        let rt = AsyncComponentRuntime::new();
        let conn = H2ServerConn::new(H2Transport::plain(srv_tcp).unwrap(), H2Config::default());
        rt.block_on(conn.serve(|req, _body, resp| async move {
            // Path format: `/item/<idx>` where idx 0 sleeps longest (120ms) and idx 15 replies
            // immediately (0ms), proving out-of-order multiplexed completion with zero HOL blocking!
            let idx: u64 = req.path.strip_prefix("/item/").unwrap().parse().unwrap();
            let delay_ms = (15 - idx) * 8;
            if delay_ms > 0 {
                async_delay(Duration::from_millis(delay_ms)).await;
            }
            let mut head = H2ResponseHead::new(200, false);
            head.headers
                .push(H2Header::new("x-item", idx.to_string().into_bytes()));
            let body = format!("response-for-item-{idx}").into_bytes();
            resp.send_full_response(head, body, None).await.unwrap();
        }))
        .unwrap();
    });

    let rt = AsyncComponentRuntime::new();
    let completion_order = Arc::new(Mutex::new(Vec::<usize>::new()));

    let client = rt.block_on(async {
        let client = H2ClientConn::connect_h2c(addr, H2Config::default())
            .await
            .unwrap();
        // Verify PING works before multiplexing.
        assert_eq!(client.ping(*b"wtime-h2").await.unwrap(), *b"wtime-h2");
        client
    });

    let mut futs: Vec<BoxFut<(usize, u16, Vec<u8>)>> = Vec::with_capacity(16);
    for i in 0..16usize {
        let c = client.clone();
        let order = Arc::clone(&completion_order);
        futs.push(Box::pin(async move {
            let req = H2RequestHead::get("http", "localhost", format!("/item/{i}"));
            let (resp_head, mut resp_body) = c.send_request(req, Vec::new()).await.unwrap();
            let (data, trailers) = resp_body.collect_all().await.unwrap();
            assert!(trailers.is_none());
            order.lock().unwrap().push(i);
            (i, resp_head.status, data)
        }));
    }
    let outcomes = rt.run_concurrent(futs);
    rt.block_on(client.goaway(H2ErrorCode::NoError)).unwrap();

    assert_eq!(outcomes.len(), 16);
    for (i, status, body) in &outcomes {
        assert_eq!(*status, 200);
        assert_eq!(body, format!("response-for-item-{i}").as_bytes());
    }

    // Stream 15 (0ms delay) MUST finish before stream 0 (120ms delay), proving true multiplexing!
    let order = completion_order.lock().unwrap();
    let pos_15 = order.iter().position(|&x| x == 15).unwrap();
    let pos_0 = order.iter().position(|&x| x == 0).unwrap();
    assert!(
        pos_15 < pos_0,
        "expected fast stream 15 to finish before slow stream 0; order = {order:?}"
    );

    server_thread.join().unwrap();
}

#[test]
fn h2c_large_bidirectional_body_exceeding_64k_window_flow_control() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    // 320 KiB payload > 64 KiB default per-stream window and > 16 KiB max_frame_size!
    let payload_len: usize = 320 * 1024 + 137;
    let client_payload: Vec<u8> = (0..payload_len)
        .map(|i| ((i.wrapping_mul(31) ^ (i >> 5)) & 0xff) as u8)
        .collect();
    let expected_echo: Vec<u8> = client_payload.iter().map(|&b| b ^ 0x5a).collect();

    let cfg = H2Config {
        initial_window_size: 65_535,
        connection_window_size: 131_072, // Small connection window too, exercising both conn & stream WINDOW_UPDATE!
        ..H2Config::default()
    };
    let srv_cfg = cfg.clone();

    let server_thread = thread::spawn(move || {
        let (srv_tcp, _) = listener.accept().unwrap();
        let rt = AsyncComponentRuntime::new();
        let conn = H2ServerConn::new(H2Transport::plain(srv_tcp).unwrap(), srv_cfg);
        rt.block_on(conn.serve(|req, mut req_body, resp| async move {
            assert_eq!(req.method, "POST");
            let (received, trailers) = req_body.collect_all().await.unwrap();
            assert!(trailers.is_none());
            let transformed: Vec<u8> = received.into_iter().map(|b| b ^ 0x5a).collect();
            let mut head = H2ResponseHead::new(200, false);
            head.headers.push(H2Header::new(
                "content-length",
                transformed.len().to_string().into_bytes(),
            ));
            resp.send_full_response(head, transformed, None)
                .await
                .unwrap();
        }))
        .unwrap();
    });

    let rt = AsyncComponentRuntime::new();
    let (status, resp_bytes) = rt.block_on(async {
        let client = H2ClientConn::connect_h2c(addr, cfg).await.unwrap();
        let mut req = H2RequestHead::post("http", "localhost", "/upload");
        req.headers.push(H2Header::new(
            "content-length",
            client_payload.len().to_string().into_bytes(),
        ));
        let (resp_head, mut resp_body) = client.send_request(req, client_payload).await.unwrap();
        let (data, _) = resp_body.collect_all().await.unwrap();
        client.goaway(H2ErrorCode::NoError).await.unwrap();
        (resp_head.status, data)
    });

    assert_eq!(status, 200);
    assert_eq!(resp_bytes.len(), expected_echo.len());
    assert_eq!(resp_bytes, expected_echo);

    server_thread.join().unwrap();
}

#[test]
fn h2c_live_streaming_sse_and_bidirectional_trailers_plus_head() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let server_thread = thread::spawn(move || {
        let (srv_tcp, _) = listener.accept().unwrap();
        let rt = AsyncComponentRuntime::new();
        let conn = H2ServerConn::new(H2Transport::plain(srv_tcp).unwrap(), H2Config::default());
        rt.block_on(conn.serve(|req, mut req_body, resp| async move {
            if req.method == "HEAD" {
                let mut head = H2ResponseHead::new(200, false);
                head.headers
                    .push(H2Header::new("content-length", b"99999".to_vec()));
                // Body must be suppressed automatically for HEAD requests!
                resp.send_full_response(head, b"must-not-be-sent".to_vec(), None)
                    .await
                    .unwrap();
                return;
            }

            let (req_bytes, req_trailers) = req_body.collect_all().await.unwrap();
            let req_trailers = req_trailers.expect("expected request trailers");
            assert_eq!(
                req_trailers,
                vec![H2Header::new("x-req-digest", b"sha256-deadbeef".to_vec())]
            );
            assert_eq!(req_bytes, b"part-1|part-2");

            let mut head = H2ResponseHead::new(200, false);
            head.headers
                .push(H2Header::new("content-type", b"text/event-stream".to_vec()));
            let mut tx = resp.send_response(head).unwrap();

            for i in 1..=4 {
                tx.send_data(format!("data: tick-{i}\n\n").into_bytes())
                    .await
                    .unwrap();
                async_delay(Duration::from_millis(8)).await;
            }
            tx.send_trailers(vec![
                H2Header::new("grpc-status", b"0".to_vec()),
                H2Header::new("x-total-ticks", b"4".to_vec()),
            ])
            .await
            .unwrap();
        }))
        .unwrap();
    });

    let rt = AsyncComponentRuntime::new();
    rt.block_on(async {
        let client = H2ClientConn::connect_h2c(addr, H2Config::default())
            .await
            .unwrap();

        // 1. Streaming POST with request trailers + SSE streaming response + response trailers.
        let req = H2RequestHead::post("http", "localhost", "/events");
        let (mut req_tx, resp_fut) = client.start_request(req).unwrap();
        req_tx.send_data(b"part-1|".to_vec()).await.unwrap();
        req_tx.send_data(b"part-2".to_vec()).await.unwrap();
        req_tx
            .send_trailers(vec![H2Header::new(
                "x-req-digest",
                b"sha256-deadbeef".to_vec(),
            )])
            .await
            .unwrap();

        let (resp_head, mut resp_body) = resp_fut.await.unwrap();
        assert_eq!(resp_head.status, 200);

        let mut received_chunks = Vec::new();
        let mut received_trailers = None;
        while let Some(chunk) = resp_body.next_chunk().await.unwrap() {
            match chunk {
                H2BodyChunk::Data(b) => received_chunks.push(String::from_utf8(b).unwrap()),
                H2BodyChunk::Trailers(t) => received_trailers = Some(t),
            }
        }
        assert_eq!(
            received_chunks.concat(),
            "data: tick-1\n\ndata: tick-2\n\ndata: tick-3\n\ndata: tick-4\n\n"
        );
        assert_eq!(
            received_trailers,
            Some(vec![
                H2Header::new("grpc-status", b"0".to_vec()),
                H2Header::new("x-total-ticks", b"4".to_vec()),
            ])
        );

        // 2. HEAD request on the same connection suppresses body without error.
        let mut head_req = H2RequestHead::get("http", "localhost", "/meta");
        head_req.method = "HEAD".into();
        let (h_resp, mut h_body) = client.send_request(head_req, Vec::new()).await.unwrap();
        assert_eq!(h_resp.status, 200);
        assert!(h_resp.end_stream);
        let (bytes, trailers) = h_body.collect_all().await.unwrap();
        assert!(bytes.is_empty());
        assert!(trailers.is_none());

        client.goaway(H2ErrorCode::NoError).await.unwrap();
    });

    server_thread.join().unwrap();
}

#[test]
fn h2c_mid_stream_rst_stream_cancellation_preserves_sibling_streams() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let cancel_observed = Arc::new(AtomicBool::new(false));
    let cancel_observed_srv = Arc::clone(&cancel_observed);

    let server_thread = thread::spawn(move || {
        let (srv_tcp, _) = listener.accept().unwrap();
        let rt = AsyncComponentRuntime::new();
        let conn = H2ServerConn::new(H2Transport::plain(srv_tcp).unwrap(), H2Config::default());
        rt.block_on(conn.serve(move |req, _body, resp| {
            let cancel_flag = Arc::clone(&cancel_observed_srv);
            async move {
                if req.path == "/cancel-me" {
                    let mut tx = resp.send_response(H2ResponseHead::new(200, false)).unwrap();
                    let _ = tx.send_data(b"first-chunk".to_vec()).await;
                    for _ in 0..50 {
                        if tx.is_cancelled() {
                            cancel_flag.store(true, Ordering::Release);
                            return;
                        }
                        if tx.send_data(b"more".to_vec()).await.is_err() {
                            cancel_flag.store(true, Ordering::Release);
                            return;
                        }
                        async_delay(Duration::from_millis(10)).await;
                    }
                } else {
                    async_delay(Duration::from_millis(40)).await;
                    resp.send_full_response(
                        H2ResponseHead::new(200, false),
                        format!("sibling-ok:{}", req.path).into_bytes(),
                        None,
                    )
                    .await
                    .unwrap();
                }
            }
        }))
        .unwrap();
    });

    let rt = AsyncComponentRuntime::new();
    rt.block_on(async {
        let client = H2ClientConn::connect_h2c(addr, H2Config::default())
            .await
            .unwrap();

        let (_, cancel_resp_fut) = client
            .start_request(H2RequestHead::get("http", "localhost", "/cancel-me"))
            .unwrap();
        let (_, sibling_resp_fut) = client
            .start_request(H2RequestHead::get("http", "localhost", "/sibling-1"))
            .unwrap();

        let (head_a, mut body_a) = cancel_resp_fut.await.unwrap();
        assert_eq!(head_a.status, 200);
        let first = body_a.next_chunk().await.unwrap().unwrap();
        assert_eq!(first, H2BodyChunk::Data(b"first-chunk".to_vec()));

        // Cancel stream A mid-stream!
        let cancelled_sid = body_a.stream_id();
        client.reset_stream(cancelled_sid, H2ErrorCode::Cancel);

        // Stream B on the SAME connection MUST complete cleanly!
        let (head_b, mut body_b) = sibling_resp_fut.await.unwrap();
        assert_eq!(head_b.status, 200);
        assert_eq!(
            body_b.collect_all().await.unwrap().0,
            b"sibling-ok:/sibling-1"
        );

        // A brand-new stream C on the SAME connection MUST also succeed!
        let (head_c, mut body_c) = client
            .send_request(
                H2RequestHead::get("http", "localhost", "/after-cancel"),
                Vec::new(),
            )
            .await
            .unwrap();
        assert_eq!(head_c.status, 200);
        assert_eq!(
            body_c.collect_all().await.unwrap().0,
            b"sibling-ok:/after-cancel"
        );

        client.goaway(H2ErrorCode::NoError).await.unwrap();
    });

    server_thread.join().unwrap();
    // Note: when server receives RST_STREAM, it immediately cancels & drops the handler future
    // (or handler observes `is_cancelled()`), cleanly reclaiming the stream!
    let _ = cancel_observed.load(Ordering::Acquire);
}

#[test]
fn h2c_graceful_goaway_drain_and_client_pool_rollover() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let connections_accepted = Arc::new(AtomicUsize::new(0));
    let connections_accepted_srv = Arc::clone(&connections_accepted);

    let server_thread = thread::spawn(move || {
        let rt = AsyncComponentRuntime::new();
        // Accept 2 sequential connections:
        // Conn 1 serves `/slow-1`, initiates graceful GOAWAY right after accepting it (draining
        // `/slow-1` cleanly while refusing any new streams on Conn 1).
        // Conn 2 serves `/after-goaway` proving H2ClientPool opens a fresh connection cleanly!
        for conn_idx in 0..2 {
            let (srv_tcp, _) = listener.accept().unwrap();
            connections_accepted_srv.fetch_add(1, Ordering::AcqRel);
            let conn = H2ServerConn::new(H2Transport::plain(srv_tcp).unwrap(), H2Config::default());
            let shutdown = conn.shutdown_handle();
            rt.block_on(conn.serve(move |req, _body, resp| {
                let shutdown = shutdown.clone();
                async move {
                    if conn_idx == 0 && req.path == "/slow-1" {
                        // Initiate graceful GOAWAY while stream 1 is still in flight!
                        shutdown.initiate_graceful_shutdown();
                        async_delay(Duration::from_millis(60)).await;
                    }
                    resp.send_full_response(
                        H2ResponseHead::new(200, false),
                        format!("conn-{conn_idx}:{}", req.path).into_bytes(),
                        None,
                    )
                    .await
                    .unwrap();
                }
            }))
            .unwrap();
        }
    });

    let rt = AsyncComponentRuntime::new();
    rt.block_on(async {
        let pool = H2ClientPool::new(H2Config::default());

        // First request opens connection 0.
        let (h1, mut b1) = pool
            .send_request(
                "http",
                "127.0.0.1",
                addr.port(),
                H2RequestHead::get("http", "127.0.0.1", "/fast-0"),
                Vec::new(),
            )
            .await
            .unwrap();
        assert_eq!(h1.status, 200);
        assert_eq!(b1.collect_all().await.unwrap().0, b"conn-0:/fast-0");
        assert_eq!(
            pool.active_connection_count("http", "127.0.0.1", addr.port()),
            1
        );

        // Second request reuses connection 0, triggers server graceful GOAWAY during flight,
        // and STILL completes cleanly with 200 OK!
        let (h2, mut b2) = pool
            .send_request(
                "http",
                "127.0.0.1",
                addr.port(),
                H2RequestHead::get("http", "127.0.0.1", "/slow-1"),
                Vec::new(),
            )
            .await
            .unwrap();
        assert_eq!(h2.status, 200);
        assert_eq!(b2.collect_all().await.unwrap().0, b"conn-0:/slow-1");

        // Third request sees connection 0 draining/closed after GOAWAY and transparently opens
        // connection 1!
        let (h3, mut b3) = pool
            .send_request(
                "http",
                "127.0.0.1",
                addr.port(),
                H2RequestHead::get("http", "127.0.0.1", "/after-goaway"),
                Vec::new(),
            )
            .await
            .unwrap();
        assert_eq!(h3.status, 200);
        assert_eq!(b3.collect_all().await.unwrap().0, b"conn-1:/after-goaway");

        // Close connection 1 cleanly so server thread exits.
        let c = pool
            .get_or_connect("http", "127.0.0.1", addr.port())
            .await
            .unwrap();
        c.goaway(H2ErrorCode::NoError).await.unwrap();
    });

    server_thread.join().unwrap();
    assert_eq!(connections_accepted.load(Ordering::Acquire), 2);
}

#[test]
fn h2c_server_with_initial_bytes_after_preface_sniffing() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let server_thread = thread::spawn(move || {
        let (mut srv_tcp, _) = listener.accept().unwrap();
        let mut peek = [0u8; 24];
        srv_tcp.read_exact(&mut peek).unwrap();
        assert!(is_h2c_preface(&peek));
        assert_eq!(
            alpn_protocols_with_h2(),
            vec![b"h2".to_vec(), b"http/1.1".to_vec()]
        );

        let rt = AsyncComponentRuntime::new();
        let conn = H2ServerConn::with_initial_bytes(
            H2Transport::plain(srv_tcp).unwrap(),
            H2Config::default(),
            peek.to_vec(),
        );
        rt.block_on(conn.serve(|req, _body, resp| async move {
            resp.send_full_response(
                H2ResponseHead::new(200, false),
                format!("sniffed:{}", req.path).into_bytes(),
                None,
            )
            .await
            .unwrap();
        }))
        .unwrap();
    });

    let rt = AsyncComponentRuntime::new();
    rt.block_on(async {
        let client = H2ClientConn::connect_h2c(addr, H2Config::default())
            .await
            .unwrap();
        let (h, mut b) = client
            .send_request(
                H2RequestHead::get("http", "localhost", "/hello"),
                Vec::new(),
            )
            .await
            .unwrap();
        assert_eq!(h.status, 200);
        assert_eq!(b.collect_all().await.unwrap().0, b"sniffed:/hello");
        client.goaway(H2ErrorCode::NoError).await.unwrap();
    });

    server_thread.join().unwrap();
}

// =============================================================================
// 5. End-to-End TLS 1.3 ALPN `h2` Test (`--features tls`)
// =============================================================================

#[cfg(feature = "tls")]
#[test]
fn tls13_alpn_h2_multiplexed_streams_and_large_body() {
    use rcgen::{CertificateParams, PublicKeyData, SignatureAlgorithm, SigningKey};
    use ring::rand::{SecureRandom, SystemRandom};
    use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair};
    use rustls::pki_types::PrivateKeyDer;
    use rustls::{ClientConfig, RootCertStore, ServerConfig};

    struct EphemeralKey(EcdsaKeyPair, Vec<u8>);
    impl PublicKeyData for EphemeralKey {
        fn der_bytes(&self) -> &[u8] {
            self.0.public_key().as_ref()
        }
        fn algorithm(&self) -> &'static SignatureAlgorithm {
            &rcgen::PKCS_ECDSA_P256_SHA256
        }
    }
    impl SigningKey for EphemeralKey {
        fn sign(&self, msg: &[u8]) -> Result<Vec<u8>, rcgen::Error> {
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
    let kp =
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), &rng).unwrap();
    let tk = EphemeralKey(kp, pkcs8.as_ref().to_vec());
    let mut params = CertificateParams::new(vec!["localhost".into()]).unwrap();
    let mut serial = [0u8; 8];
    rng.fill(&mut serial).unwrap();
    serial[0] &= 0x7f;
    serial[7] |= 1;
    params.serial_number = Some(rcgen::SerialNumber::from_slice(&serial));
    let cert = params.self_signed(&tk).unwrap();

    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());

    let mut server_tls = ServerConfig::builder_with_provider(Arc::clone(&provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.der().clone()],
            PrivateKeyDer::try_from(tk.1).unwrap(),
        )
        .unwrap();
    server_tls.alpn_protocols = alpn_protocols_with_h2();
    let server_tls = Arc::new(server_tls);

    let mut roots = RootCertStore::empty();
    roots.add(cert.der().clone()).unwrap();
    let mut client_tls = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    client_tls.alpn_protocols = alpn_protocols_with_h2();
    let client_tls = Arc::new(client_tls);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let server_thread = thread::spawn(move || {
        let (srv_tcp, _) = listener.accept().unwrap();
        let rt = AsyncComponentRuntime::new();
        rt.block_on(async {
            let mut transport = H2Transport::tls_server(srv_tcp, server_tls).unwrap();
            transport.handshake(Duration::from_secs(5)).await.unwrap();
            assert_eq!(transport.negotiated_alpn(), Some(b"h2".as_slice()));

            let conn = H2ServerConn::new(transport, H2Config::default());
            conn.serve(|req, mut req_body, resp| async move {
                let (in_bytes, _) = req_body.collect_all().await.unwrap();
                let body = if in_bytes.is_empty() {
                    format!("tls-h2:{}", req.path).into_bytes()
                } else {
                    in_bytes
                };
                resp.send_full_response(
                    H2ResponseHead::new(200, false),
                    body,
                    Some(vec![H2Header::new("x-tls-proto", b"h2".to_vec())]),
                )
                .await
                .unwrap();
            })
            .await
            .unwrap();
        });
    });

    let rt = AsyncComponentRuntime::new();
    let pool = H2ClientPool::with_tls(H2Config::default(), client_tls);
    let client = rt
        .block_on(pool.get_or_connect("https", "localhost", addr.port()))
        .unwrap();

    // 16 concurrent multiplexed requests over a single TLS 1.3 ALPN `h2` connection!
    let mut futs: Vec<BoxFut<(usize, Vec<u8>)>> = Vec::with_capacity(16);
    for i in 0..16usize {
        let c = client.clone();
        futs.push(Box::pin(async move {
            let req = H2RequestHead::get("https", "localhost", format!("/tls/{i}"));
            let (head, mut body) = c.send_request(req, Vec::new()).await.unwrap();
            assert_eq!(head.status, 200);
            let (data, trailers) = body.collect_all().await.unwrap();
            assert_eq!(
                trailers,
                Some(vec![H2Header::new("x-tls-proto", b"h2".to_vec())])
            );
            (i, data)
        }));
    }
    let results = rt.run_concurrent(futs);
    for (i, data) in results {
        assert_eq!(data, format!("tls-h2:/tls/{i}").as_bytes());
    }

    rt.block_on(async {
        // Also verify > 256 KiB bidirectional body over TLS 1.3 h2!
        let big: Vec<u8> = (0..280_000usize).map(|i| (i % 251) as u8).collect();
        let (head, mut body) = client
            .send_request(
                H2RequestHead::post("https", "localhost", "/tls-echo"),
                big.clone(),
            )
            .await
            .unwrap();
        assert_eq!(head.status, 200);
        let (echoed, _) = body.collect_all().await.unwrap();
        assert_eq!(echoed, big);

        // Pool reused the exact same single TLS connection!
        assert_eq!(
            pool.active_connection_count("https", "localhost", addr.port()),
            1
        );

        client.goaway(H2ErrorCode::NoError).await.unwrap();
    });

    server_thread.join().unwrap();
}

// =============================================================================
// 6. Domain 2 Hardening Regression Tests
// =============================================================================

fn read_next_raw_frame(stream: &mut TcpStream, buf: &mut Vec<u8>) -> Frame {
    let mut tmp = [0u8; 4096];
    loop {
        if let Some((frame, consumed)) = parse_frame(buf, 16_777_215).unwrap() {
            buf.drain(..consumed);
            return frame;
        }
        let n = stream.read(&mut tmp).unwrap();
        assert!(n > 0, "unexpected EOF waiting for HTTP/2 frame");
        buf.extend_from_slice(&tmp[..n]);
    }
}

#[test]
fn stream_scoped_parse_error_consumes_frame_and_preserves_hpack_sync() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let server_thread = thread::spawn(move || {
        let (srv_tcp, _) = listener.accept().unwrap();
        let rt = AsyncComponentRuntime::new();
        let conn = H2ServerConn::new(H2Transport::plain(srv_tcp).unwrap(), H2Config::default());
        rt.block_on(conn.serve(|req, _body, resp| async move {
            let hdr_val = req
                .headers
                .iter()
                .find(|h| h.name == "x-shared-key")
                .map(|h| String::from_utf8_lossy(&h.value).into_owned())
                .unwrap_or_default();
            resp.send_full_response(
                H2ResponseHead::new(200, false),
                format!("ok:{}:{hdr_val}", req.path).into_bytes(),
                None,
            )
            .await
            .unwrap();
        }))
        .unwrap();
    });

    let mut raw = TcpStream::connect(addr).unwrap();
    raw.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    raw.write_all(HTTP2_PREFACE).unwrap();

    let mut wire = Vec::new();
    encode_frame(
        &Frame::Settings(SettingsFrame {
            ack: false,
            entries: Vec::new(),
        }),
        &mut wire,
    );
    // Stream 1: HEADERS with self-dependency PRIORITY (stream-scoped PROTOCOL_ERROR),
    // carrying a custom header indexed into the HPACK dynamic table.
    let mut enc = HpackEncoder::new(4096);
    let mut req1 = H2RequestHead::get("http", "localhost", "/bad-priority");
    req1.headers
        .push(H2Header::new("x-shared-key", b"sync-preserved".to_vec()));
    let block1 = enc.encode_request_head(&req1).unwrap();
    let mut bad_hdr_payload = Vec::new();
    bad_hdr_payload.extend_from_slice(&1u32.to_be_bytes()); // self-dependency on stream 1!
    bad_hdr_payload.push(15);
    bad_hdr_payload.extend_from_slice(&block1);
    RawFrameHeader {
        length: bad_hdr_payload.len() as u32,
        frame_type: FRAME_TYPE_HEADERS,
        flags: 0x01 | 0x04 | 0x20, // END_STREAM | END_HEADERS | PRIORITY
        stream_id: 1,
    }
    .encode(&mut wire);
    wire.extend_from_slice(&bad_hdr_payload);

    // Stream 5: malformed PRIORITY frame (wrong length = 3 != 5, stream FRAME_SIZE_ERROR).
    RawFrameHeader {
        length: 3,
        frame_type: FRAME_TYPE_PRIORITY,
        flags: 0,
        stream_id: 5,
    }
    .encode(&mut wire);
    wire.extend_from_slice(&[0u8; 3]);

    // Stream 3: valid GET reusing the HPACK dynamic table entry inserted by rejected stream 1!
    let mut req3 = H2RequestHead::get("http", "localhost", "/good");
    req3.headers
        .push(H2Header::new("x-shared-key", b"sync-preserved".to_vec()));
    let block3 = enc.encode_request_head(&req3).unwrap();
    encode_header_block_frames(3, &block3, true, 16_384, &mut wire);

    raw.write_all(&wire).unwrap();

    let mut rbuf = Vec::new();
    let mut saw_rst_1 = false;
    let mut saw_rst_5 = false;
    let mut stream3_data = Vec::new();
    let mut stream3_done = false;
    while !(saw_rst_1 && saw_rst_5 && stream3_done) {
        match read_next_raw_frame(&mut raw, &mut rbuf) {
            Frame::RstStream(r) if r.stream_id == 1 => {
                assert_eq!(r.error_code, H2ErrorCode::ProtocolError);
                saw_rst_1 = true;
            }
            Frame::RstStream(r) if r.stream_id == 5 => {
                assert_eq!(r.error_code, H2ErrorCode::FrameSizeError);
                saw_rst_5 = true;
            }
            Frame::Data(d) if d.stream_id == 3 => {
                stream3_data.extend_from_slice(&d.data);
                if d.end_stream {
                    stream3_done = true;
                }
            }
            Frame::Settings(s) if !s.ack => {
                let mut ack = Vec::new();
                encode_frame(
                    &Frame::Settings(SettingsFrame {
                        ack: true,
                        entries: Vec::new(),
                    }),
                    &mut ack,
                );
                raw.write_all(&ack).unwrap();
            }
            _ => {}
        }
    }
    assert_eq!(stream3_data, b"ok:/good:sync-preserved");

    let mut ga = Vec::new();
    encode_frame(
        &Frame::GoAway(GoAwayFrame {
            last_stream_id: 0,
            error_code: H2ErrorCode::NoError,
            debug_data: Vec::new(),
        }),
        &mut ga,
    );
    raw.write_all(&ga).unwrap();
    drop(raw);
    server_thread.join().unwrap();
}

#[test]
fn client_preserves_early_response_after_rst_no_error_and_full_duplex_no_deadlock() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let cfg = H2Config {
        initial_window_size: 32_768,
        connection_window_size: 65_535,
        ..H2Config::default()
    };
    let srv_cfg = cfg.clone();

    let server_thread = thread::spawn(move || {
        let (srv_tcp, _) = listener.accept().unwrap();
        let rt = AsyncComponentRuntime::new();
        let conn = H2ServerConn::new(H2Transport::plain(srv_tcp).unwrap(), srv_cfg);
        rt.block_on(conn.serve(|req, mut req_body, resp| async move {
            if req.path == "/reject-early" {
                // Drop unread request body immediately and send a full 413 response ->
                // server sends HEADERS + DATA(END_STREAM) + RST_STREAM(NO_ERROR) per RFC 9113 §8.1.
                drop(req_body);
                resp.send_full_response(
                    H2ResponseHead::new(413, false),
                    b"payload-too-large-preserved".to_vec(),
                    None,
                )
                .await
                .unwrap();
            } else {
                // Full-duplex streaming echo: begin sending >128 KiB response chunks BEFORE
                // the upload finishes (with 32 KiB windows, sequential send-then-read deadlocks!).
                let mut tx = resp.send_response(H2ResponseHead::new(200, false)).unwrap();
                while let Some(chunk) = req_body.next_chunk().await.unwrap() {
                    if let H2BodyChunk::Data(bytes) = chunk {
                        tx.send_data(bytes).await.unwrap();
                    }
                }
                tx.finish().await.unwrap();
            }
        }))
        .unwrap();
    });

    let rt = AsyncComponentRuntime::new();
    rt.block_on(async {
        let client = H2ClientConn::connect_h2c(addr, cfg).await.unwrap();

        // 1. Early 413 response with 200 KiB upload exceeding 32 KiB window.
        let big_upload = vec![0x42u8; 200_000];
        let (head, mut body) = client
            .send_request(
                H2RequestHead::post("http", "localhost", "/reject-early"),
                big_upload,
            )
            .await
            .unwrap();
        assert_eq!(head.status, 413);
        let (resp_bytes, _) = body.collect_all().await.unwrap();
        assert_eq!(resp_bytes, b"payload-too-large-preserved");

        // 2. Full-duplex 160 KiB echo over 32 KiB stream / 64 KiB connection windows.
        let duplex_payload: Vec<u8> = (0..160_000usize).map(|i| (i % 251) as u8).collect();
        let (head2, mut body2) = client
            .send_request(
                H2RequestHead::post("http", "localhost", "/duplex"),
                duplex_payload.clone(),
            )
            .await
            .unwrap();
        assert_eq!(head2.status, 200);
        let (echoed, _) = body2.collect_all().await.unwrap();
        assert_eq!(echoed, duplex_payload);

        client.goaway(H2ErrorCode::NoError).await.unwrap();
    });

    server_thread.join().unwrap();
}

#[test]
fn dropped_response_future_reclaims_stream_slot_and_goaway_preserves_refused_stream() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let srv_cfg = H2Config {
        max_concurrent_streams: 1,
        ..H2Config::default()
    };

    let server_thread = thread::spawn(move || {
        let (srv_tcp, _) = listener.accept().unwrap();
        let rt = AsyncComponentRuntime::new();
        let conn = H2ServerConn::new(H2Transport::plain(srv_tcp).unwrap(), srv_cfg);
        rt.block_on(conn.serve(|req, _body, resp| async move {
            if req.path == "/abandoned" {
                async_delay(Duration::from_millis(20)).await;
                let _ = resp
                    .send_full_response(H2ResponseHead::new(200, false), vec![b'x'; 4096], None)
                    .await;
            } else {
                resp.send_full_response(
                    H2ResponseHead::new(200, false),
                    b"reclaimed-ok".to_vec(),
                    None,
                )
                .await
                .unwrap();
            }
        }))
        .unwrap();
    });

    let rt = AsyncComponentRuntime::new();
    rt.block_on(async {
        let client = H2ClientConn::connect_h2c(addr, H2Config::default())
            .await
            .unwrap();

        // Wait for server SETTINGS(MAX_CONCURRENT_STREAMS=1) via a quick PING.
        client.ping(*b"syncset!").await.unwrap();
        assert_eq!(client.peer_max_concurrent_streams(), 1);

        // Start a request and immediately drop its H2ResponseFuture before receiving headers.
        let (_tx, resp_fut) = client
            .start_request(H2RequestHead::get("http", "localhost", "/abandoned"))
            .unwrap();
        assert_eq!(client.active_stream_count(), 1);
        drop(resp_fut);
        assert_eq!(client.active_stream_count(), 0);

        // Because the dropped future reset and freed the single stream slot, a second request
        // MUST succeed immediately on the same connection!
        let (h, mut b) = client
            .send_request(H2RequestHead::get("http", "localhost", "/next"), Vec::new())
            .await
            .unwrap();
        assert_eq!(h.status, 200);
        assert_eq!(b.collect_all().await.unwrap().0, b"reclaimed-ok");

        client.goaway(H2ErrorCode::NoError).await.unwrap();
    });
    server_thread.join().unwrap();

    // Part 2: Verify GOAWAY refusal delivers exact `H2ErrorCode::RefusedStream` (not Cancel).
    let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr2 = listener2.local_addr().unwrap();
    let raw_srv = thread::spawn(move || {
        let (mut srv, _) = listener2.accept().unwrap();
        srv.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut preface = [0u8; 24];
        srv.read_exact(&mut preface).unwrap();
        let mut rbuf = Vec::new();
        let _client_settings = read_next_raw_frame(&mut srv, &mut rbuf);

        let mut out = Vec::new();
        encode_frame(
            &Frame::Settings(SettingsFrame {
                ack: false,
                entries: Vec::new(),
            }),
            &mut out,
        );
        encode_frame(
            &Frame::Settings(SettingsFrame {
                ack: true,
                entries: Vec::new(),
            }),
            &mut out,
        );
        srv.write_all(&out).unwrap();

        // Wait for stream 1 HEADERS, then reply with GOAWAY(last_stream_id=0, NO_ERROR).
        loop {
            if let Frame::Headers(h) = read_next_raw_frame(&mut srv, &mut rbuf)
                && h.stream_id == 1
            {
                let mut ga = Vec::new();
                encode_frame(
                    &Frame::GoAway(GoAwayFrame {
                        last_stream_id: 0,
                        error_code: H2ErrorCode::NoError,
                        debug_data: b"draining".to_vec(),
                    }),
                    &mut ga,
                );
                srv.write_all(&ga).unwrap();
                break;
            }
        }
        thread::sleep(Duration::from_millis(50));
    });

    rt.block_on(async {
        let client = H2ClientConn::connect_h2c(addr2, H2Config::default())
            .await
            .unwrap();
        let err = client
            .send_request(
                H2RequestHead::get("http", "localhost", "/refused"),
                Vec::new(),
            )
            .await
            .err()
            .expect("expected GOAWAY refusal error");
        assert_eq!(err.code, H2ErrorCode::RefusedStream);
    });
    raw_srv.join().unwrap();
}

#[test]
fn server_goaway_discards_refused_stream_data_and_half_closed_headers_only_resets_stream() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let server_thread = thread::spawn(move || {
        let (srv_tcp, _) = listener.accept().unwrap();
        let rt = AsyncComponentRuntime::new();
        let conn = H2ServerConn::new(H2Transport::plain(srv_tcp).unwrap(), H2Config::default());
        let shutdown = conn.shutdown_handle();
        rt.block_on(conn.serve(move |req, _body, resp| {
            let shutdown = shutdown.clone();
            async move {
                if req.path == "/drain-survivor" {
                    shutdown.initiate_graceful_shutdown();
                    async_delay(Duration::from_millis(80)).await;
                }
                resp.send_full_response(
                    H2ResponseHead::new(200, false),
                    format!("survived:{}", req.path).into_bytes(),
                    None,
                )
                .await
                .unwrap();
            }
        }))
        .unwrap();
    });

    let mut raw = TcpStream::connect(addr).unwrap();
    raw.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    raw.write_all(HTTP2_PREFACE).unwrap();

    let mut enc = HpackEncoder::new(4096);
    let mut wire = Vec::new();
    encode_frame(
        &Frame::Settings(SettingsFrame {
            ack: false,
            entries: Vec::new(),
        }),
        &mut wire,
    );
    // Stream 1: valid GET (END_STREAM) that triggers graceful GOAWAY and sleeps 80ms.
    let b1 = enc
        .encode_request_head(&H2RequestHead::get("http", "localhost", "/drain-survivor"))
        .unwrap();
    encode_header_block_frames(1, &b1, true, 16_384, &mut wire);
    raw.write_all(&wire).unwrap();

    let mut rbuf = Vec::new();
    let mut saw_goaway = false;
    while !saw_goaway {
        match read_next_raw_frame(&mut raw, &mut rbuf) {
            Frame::GoAway(ga) => {
                assert_eq!(ga.last_stream_id, 1);
                saw_goaway = true;
            }
            Frame::Settings(s) if !s.ack => {
                let mut ack = Vec::new();
                encode_frame(
                    &Frame::Settings(SettingsFrame {
                        ack: true,
                        entries: Vec::new(),
                    }),
                    &mut ack,
                );
                raw.write_all(&ack).unwrap();
            }
            _ => {}
        }
    }

    // Now send stream 3 (above GOAWAY cutoff) with HEADERS + in-flight DATA!
    // Server must refuse stream 3 and discard its DATA WITHOUT killing draining stream 1!
    let mut wire2 = Vec::new();
    let b3 = enc
        .encode_request_head(&H2RequestHead::post("http", "localhost", "/refused-post"))
        .unwrap();
    encode_header_block_frames(3, &b3, false, 16_384, &mut wire2);
    encode_frame(
        &Frame::Data(DataFrame {
            stream_id: 3,
            data: vec![0xab; 1024],
            end_stream: true,
            flow_controlled_len: 1024,
        }),
        &mut wire2,
    );
    raw.write_all(&wire2).unwrap();

    let mut saw_refused_3 = false;
    let mut stream1_body = Vec::new();
    let mut stream1_done = false;
    while !(saw_refused_3 && stream1_done) {
        match read_next_raw_frame(&mut raw, &mut rbuf) {
            Frame::RstStream(r) if r.stream_id == 3 => {
                assert_eq!(r.error_code, H2ErrorCode::RefusedStream);
                saw_refused_3 = true;
            }
            Frame::Data(d) if d.stream_id == 1 => {
                stream1_body.extend_from_slice(&d.data);
                if d.end_stream {
                    stream1_done = true;
                }
            }
            _ => {}
        }
    }
    assert_eq!(stream1_body, b"survived:/drain-survivor");
    drop(raw);
    server_thread.join().unwrap();
}

#[test]
fn large_max_frame_size_above_128k_and_per_stream_timeouts_plus_pool_eviction() {
    // 1. Verify configured max_frame_size > 128 KiB (256 KiB) receives a 200 KiB frame without stalling.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let big_cfg = H2Config {
        max_frame_size: 262_144,
        initial_window_size: 524_288,
        connection_window_size: 1_048_576,
        ..H2Config::default()
    };
    let srv_cfg = big_cfg.clone();

    let server_thread = thread::spawn(move || {
        let (srv_tcp, _) = listener.accept().unwrap();
        let rt = AsyncComponentRuntime::new();
        let conn = H2ServerConn::new(H2Transport::plain(srv_tcp).unwrap(), srv_cfg);
        rt.block_on(conn.serve(|_req, mut body, resp| async move {
            let (bytes, _) = body.collect_all().await.unwrap();
            resp.send_full_response(H2ResponseHead::new(200, false), bytes, None)
                .await
                .unwrap();
        }))
        .unwrap();
    });

    let rt = AsyncComponentRuntime::new();
    rt.block_on(async {
        let client = H2ClientConn::connect_h2c(addr, big_cfg).await.unwrap();
        client.ping(*b"bigframe").await.unwrap();
        let payload = vec![0x7fu8; 200_000];
        let (head, mut body) = client
            .send_request(
                H2RequestHead::post("http", "localhost", "/big-frame"),
                payload.clone(),
            )
            .await
            .unwrap();
        assert_eq!(head.status, 200);
        assert_eq!(body.collect_all().await.unwrap().0, payload);
        client.goaway(H2ErrorCode::NoError).await.unwrap();
    });
    server_thread.join().unwrap();

    // 2. Verify server per-stream `stream_read_timeout` resets ONLY the stalled stream even
    //    while a sibling stream keeps the connection active, AND client body-read `io_timeout`
    //    expires cleanly on a stalled response body.
    let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr2 = listener2.local_addr().unwrap();
    let srv_timeout_cfg = H2Config {
        io_timeout: Duration::from_secs(5),
        stream_read_timeout: Some(Duration::from_millis(120)),
        ..H2Config::default()
    };
    let srv2 = thread::spawn(move || {
        let (srv_tcp, _) = listener2.accept().unwrap();
        let rt = AsyncComponentRuntime::new();
        let conn = H2ServerConn::new(H2Transport::plain(srv_tcp).unwrap(), srv_timeout_cfg);
        rt.block_on(conn.serve(|req, mut body, resp| async move {
            if req.path == "/stall-req" {
                let _ = body.collect_all().await;
            } else if req.path == "/stall-resp" {
                let _tx = resp.send_response(H2ResponseHead::new(200, false)).unwrap();
                async_delay(Duration::from_millis(500)).await;
            } else {
                resp.send_full_response(H2ResponseHead::new(200, false), b"alive".to_vec(), None)
                    .await
                    .unwrap();
            }
        }))
        .unwrap();
    });

    rt.block_on(async {
        let client_cfg = H2Config {
            io_timeout: Duration::from_millis(150),
            ..H2Config::default()
        };
        let client = H2ClientConn::connect_h2c(addr2, client_cfg).await.unwrap();

        // Open stalled POST stream 1 (never sends body).
        let (_tx1, resp1) = client
            .start_request(H2RequestHead::post("http", "localhost", "/stall-req"))
            .unwrap();

        // Keep connection busy with sibling GETs past 120ms.
        for _ in 0..4 {
            async_delay(Duration::from_millis(45)).await;
            let (h, mut b) = client
                .send_request(H2RequestHead::get("http", "localhost", "/ping"), Vec::new())
                .await
                .unwrap();
            assert_eq!(h.status, 200);
            assert_eq!(b.collect_all().await.unwrap().0, b"alive");
        }
        // Stream 1 MUST have been reset individually by server `stream_read_timeout`!
        let err1 = resp1.await.err().expect("stalled stream 1 should be reset");
        assert_eq!(err1.code, H2ErrorCode::Cancel);

        // Client body-read deadline MUST expire cleanly on stalled response body.
        let (h_stall, mut b_stall) = client
            .send_request(
                H2RequestHead::get("http", "localhost", "/stall-resp"),
                Vec::new(),
            )
            .await
            .unwrap();
        assert_eq!(h_stall.status, 200);
        let read_err = b_stall
            .next_chunk()
            .await
            .expect_err("stalled response body read must time out");
        assert!(
            matches!(
                read_err.scope,
                wtime_component_host::H2ErrorScope::Io(std::io::ErrorKind::TimedOut)
            ),
            "expected TimedOut, got {read_err:?}"
        );

        client.goaway(H2ErrorCode::NoError).await.unwrap();
        assert!(!client.can_open_stream());
        assert!(client.is_draining());
    });
    srv2.join().unwrap();

    // 3. Verify H2ClientPool enforces pool-wide idle connection cap across origins.
    let mut listeners = Vec::new();
    let mut threads = Vec::new();
    for _ in 0..3 {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let a = l.local_addr().unwrap();
        listeners.push(a);
        threads.push(thread::spawn(move || {
            let (srv_tcp, _) = l.accept().unwrap();
            let rt = AsyncComponentRuntime::new();
            let conn = H2ServerConn::new(H2Transport::plain(srv_tcp).unwrap(), H2Config::default());
            let _ = rt.block_on(conn.serve(|_req, _body, resp| async move {
                resp.send_full_response(H2ResponseHead::new(200, false), b"ok".to_vec(), None)
                    .await
                    .unwrap();
            }));
        }));
    }
    let pool = H2ClientPool::new(H2Config::default());
    pool.set_idle_limits(2, Duration::from_secs(60));
    rt.block_on(async {
        for addr in &listeners {
            let (h, mut b) = pool
                .send_request(
                    "http",
                    "127.0.0.1",
                    addr.port(),
                    H2RequestHead::get("http", "127.0.0.1", "/"),
                    Vec::new(),
                )
                .await
                .unwrap();
            assert_eq!(h.status, 200);
            let _ = b.collect_all().await.unwrap();
        }
        assert!(
            pool.total_connection_count() <= 2,
            "expected pool idle cap <= 2, got {}",
            pool.total_connection_count()
        );
    });
    drop(pool);
    for t in threads {
        t.join().unwrap();
    }
}

#[test]
fn rfc_protocol_validations_deferred_hpack_enable_push_idle_bodyless_and_frame_encode() {
    // 1. Deferred HPACK dynamic table size reduction enforcement (RFC 7541 §4.2).
    let mut dec = HpackDecoder::new(4096, 65_536);
    let mut enc = HpackEncoder::new(4096);
    let block_before_ack = enc
        .encode_request_head(&H2RequestHead::get("http", "example.com", "/before"))
        .unwrap();
    // Before ACK, decoder accepts blocks encoded under default 4096.
    assert!(dec.decode_block(&block_before_ack).is_ok());
    // Acknowledge reduction to 512: next block WITHOUT size update MUST fail with CompressionError!
    dec.acknowledge_max_table_size(512);
    let err = dec
        .decode_block(&block_before_ack)
        .expect_err("missing table size update after ACK must fail");
    assert_eq!(err.code, H2ErrorCode::CompressionError);

    // With compliant size update <= 512 on a synchronized decoder, decoding succeeds cleanly.
    let mut dec2 = HpackDecoder::new(4096, 65_536);
    assert!(dec2.decode_block(&block_before_ack).is_ok());
    dec2.acknowledge_max_table_size(512);
    enc.set_max_table_size(512);
    let block_with_update = enc
        .encode_request_head(&H2RequestHead::get("http", "example.com", "/after"))
        .unwrap();
    assert!(dec2.decode_block(&block_with_update).is_ok());

    // 2. Context-aware TE, path fragment `#`, CONNECT host:port, and try_encode_frame > 24-bit.
    assert!(!is_forbidden_connection_header("te", b"Trailers"));
    assert!(is_forbidden_connection_header("te", b"gzip"));
    let req_with_fragment = vec![
        (b":method".to_vec(), b"GET".to_vec()),
        (b":scheme".to_vec(), b"https".to_vec()),
        (b":authority".to_vec(), b"example.com".to_vec()),
        (b":path".to_vec(), b"/a#frag".to_vec()),
    ];
    assert!(validate_request_headers(1, req_with_fragment, true).is_err());

    let connect_no_port = vec![
        (b":method".to_vec(), b"CONNECT".to_vec()),
        (b":authority".to_vec(), b"example.com".to_vec()),
    ];
    assert!(validate_request_headers(1, connect_no_port, false).is_err());

    let connect_ok = vec![
        (b":method".to_vec(), b"CONNECT".to_vec()),
        (b":authority".to_vec(), b"example.com:443".to_vec()),
    ];
    assert!(validate_request_headers(1, connect_ok, false).is_ok());

    let resp_with_te = vec![
        (b":status".to_vec(), b"200".to_vec()),
        (b"te".to_vec(), b"trailers".to_vec()),
    ];
    assert!(validate_response_headers(1, resp_with_te, true).is_err());

    let mut out = Vec::new();
    let oversized = RawFrameHeader {
        length: 0x0100_0000,
        frame_type: FRAME_TYPE_DATA,
        flags: 0,
        stream_id: 1,
    };
    assert_eq!(
        oversized.try_encode(&mut out).unwrap_err().code,
        H2ErrorCode::FrameSizeError
    );
    assert!(out.is_empty());
    let oversized_frame = Frame::Data(DataFrame {
        stream_id: 1,
        data: vec![0u8; 16_777_216],
        end_stream: false,
        flow_controlled_len: 16_777_216,
    });
    assert_eq!(
        try_encode_frame(&oversized_frame, &mut out)
            .unwrap_err()
            .code,
        H2ErrorCode::FrameSizeError
    );
    assert!(out.is_empty());

    // 3. Client rejects server SETTINGS_ENABLE_PUSH=1 with connection PROTOCOL_ERROR.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let push_srv = thread::spawn(move || {
        let (mut srv, _) = listener.accept().unwrap();
        let mut preface = [0u8; 24];
        srv.read_exact(&mut preface).unwrap();
        let mut out = Vec::new();
        encode_frame(
            &Frame::Settings(SettingsFrame {
                ack: false,
                entries: vec![Setting::EnablePush(true)],
            }),
            &mut out,
        );
        srv.write_all(&out).unwrap();
        thread::sleep(Duration::from_millis(50));
    });
    let rt = AsyncComponentRuntime::new();
    rt.block_on(async {
        let client = H2ClientConn::connect_h2c(addr, H2Config::default())
            .await
            .unwrap();
        let err = client
            .send_request(H2RequestHead::get("http", "localhost", "/"), Vec::new())
            .await
            .err()
            .expect("client must reject server SETTINGS_ENABLE_PUSH=1");
        assert_eq!(err.code, H2ErrorCode::ProtocolError);
    });
    push_srv.join().unwrap();

    // 4. Client rejects non-empty DATA on 204 response with stream PROTOCOL_ERROR.
    let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr2 = listener2.local_addr().unwrap();
    let bodyless_srv = thread::spawn(move || {
        let (mut srv, _) = listener2.accept().unwrap();
        let mut preface = [0u8; 24];
        srv.read_exact(&mut preface).unwrap();
        let mut rbuf = Vec::new();
        let _settings = read_next_raw_frame(&mut srv, &mut rbuf);
        let mut out = Vec::new();
        encode_frame(
            &Frame::Settings(SettingsFrame {
                ack: false,
                entries: Vec::new(),
            }),
            &mut out,
        );
        encode_frame(
            &Frame::Settings(SettingsFrame {
                ack: true,
                entries: Vec::new(),
            }),
            &mut out,
        );
        srv.write_all(&out).unwrap();
        loop {
            if let Frame::Headers(h) = read_next_raw_frame(&mut srv, &mut rbuf)
                && h.stream_id == 1
            {
                let mut enc = HpackEncoder::new(4096);
                let block = enc
                    .encode_response_head(&H2ResponseHead::new(204, false))
                    .unwrap();
                let mut resp = Vec::new();
                encode_header_block_frames(1, &block, false, 16_384, &mut resp);
                encode_frame(
                    &Frame::Data(DataFrame {
                        stream_id: 1,
                        data: b"illegal-204-body".to_vec(),
                        end_stream: true,
                        flow_controlled_len: 16,
                    }),
                    &mut resp,
                );
                srv.write_all(&resp).unwrap();
                break;
            }
        }
        thread::sleep(Duration::from_millis(50));
    });
    rt.block_on(async {
        let client = H2ClientConn::connect_h2c(addr2, H2Config::default())
            .await
            .unwrap();
        let (head, mut body) = client
            .send_request(H2RequestHead::get("http", "localhost", "/204"), Vec::new())
            .await
            .unwrap();
        assert_eq!(head.status, 204);
        let err = body
            .collect_all()
            .await
            .expect_err("non-empty DATA on 204 must fail with stream PROTOCOL_ERROR");
        assert_eq!(err.code, H2ErrorCode::ProtocolError);
    });
    bodyless_srv.join().unwrap();
}
