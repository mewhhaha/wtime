//! Comprehensive tests for Component Model Async (WASI `0.3` preview) types, binary decoding,
//! static validation, WIT `0.3` parsing, `AsyncStateTable` state machines, and end-to-end
//! interpreter execution.

use wtime_component::{
    AsyncEventCode, AsyncResultCode, AsyncStateTable, COMPONENT_HEADER, CanonFunc, CanonOpt,
    Component, ComponentErrorKind, ComponentFuncType, ComponentLimits, ComponentLinker,
    ComponentType, ComponentVal, DecodedSection, PrimitiveType, RawComponentType, RawDefinedType,
    RawValType, SubtaskState, ValType, WaitableEvent, canon, decode_and_validate, decode_component,
    pack_handle_pair, unpack_handle_pair, validate_canon_options, validate_component, wit,
};
use wtime_runtime::{Config, Engine, Store};
use wtime_types::ValType as CoreValType;

// -----------------------------------------------------------------------------
// Minimal Binary Encoding Helpers (Component & Core Module)
// -----------------------------------------------------------------------------

fn push_u32(out: &mut Vec<u8>, mut v: u32) {
    loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    }
}

fn push_str(out: &mut Vec<u8>, s: &str) {
    push_u32(out, s.len() as u32);
    out.extend_from_slice(s.as_bytes());
}

fn push_section(out: &mut Vec<u8>, id: u8, payload: &[u8]) {
    out.push(id);
    push_u32(out, payload.len() as u32);
    out.extend_from_slice(payload);
}

fn encode_vec(items: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    push_u32(&mut out, items.len() as u32);
    for item in items {
        out.extend_from_slice(item);
    }
    out
}

// -----------------------------------------------------------------------------
// 1. Types, Values & Canonical ABI Flat Layout Tests
// -----------------------------------------------------------------------------

#[test]
fn async_valtypes_layout_flattening_and_value_matching() {
    let future_unit = ValType::future(None);
    let future_u32 = ValType::future(Some(ValType::U32));
    let stream_unit = ValType::stream(None);
    let stream_str = ValType::stream(Some(ValType::String));
    let err_ctx = ValType::ErrorContext;

    for ty in [
        &future_unit,
        &future_u32,
        &stream_unit,
        &stream_str,
        &err_ctx,
    ] {
        assert_eq!(canon::alignment(ty), 4);
        assert_eq!(canon::byte_size(ty).unwrap(), 4);
        assert_eq!(canon::flat_types(ty), vec![CoreValType::I32]);
    }

    assert!(ComponentVal::Future(1).matches_type(&future_unit));
    assert!(ComponentVal::Future(2).matches_type(&future_u32));
    assert!(!ComponentVal::Future(2).matches_type(&stream_unit));
    assert!(ComponentVal::Stream(3).matches_type(&stream_unit));
    assert!(ComponentVal::Stream(4).matches_type(&stream_str));
    assert!(!ComponentVal::Stream(4).matches_type(&err_ctx));
    assert!(ComponentVal::ErrorContext(5).matches_type(&err_ctx));
    assert!(!ComponentVal::ErrorContext(5).matches_type(&future_unit));

    let sync_fn = ComponentFuncType::new(vec![("a".into(), ValType::U32)], Some(ValType::U32));
    assert!(!sync_fn.is_async);
    let async_fn =
        ComponentFuncType::new_async(vec![("a".into(), ValType::U32)], Some(ValType::U32));
    assert!(async_fn.is_async);
    assert_eq!(sync_fn.clone().with_async(true), async_fn);

    // Async lift & lower & task.return core signatures:
    let lift_stackful = canon::core_func_type_for_async_lift(&async_fn, false);
    assert_eq!(lift_stackful.params, vec![CoreValType::I32]);
    assert!(lift_stackful.results.is_empty());

    let lift_cb = canon::core_func_type_for_async_lift(&async_fn, true);
    assert_eq!(lift_cb.params, vec![CoreValType::I32]);
    assert_eq!(lift_cb.results, vec![CoreValType::I32]);

    let lower_async = canon::core_func_type_for_async_lower(&async_fn);
    assert_eq!(lower_async.params, vec![CoreValType::I32, CoreValType::I32]);
    assert_eq!(lower_async.results, vec![CoreValType::I32]);

    let task_ret = canon::core_func_type_for_task_return(Some(&ValType::String));
    assert_eq!(task_ret.params, vec![CoreValType::I32, CoreValType::I32]);
    assert!(task_ret.results.is_empty());
}

// -----------------------------------------------------------------------------
// 2. Binary Decoder & Static Validator Tests (All Async Opcodes + Negative Cases)
// -----------------------------------------------------------------------------

#[test]
fn binary_decode_and_validate_all_async_types_options_and_builtins() {
    // Build a component binary containing:
    // - Core module with memory + realloc + valid callback + sync/async core funcs
    // - Section 7 types:
    //     0: future (unit)             [0x65, 0x00]
    //     1: future<u32>               [0x65, 0x01, 0x79]
    //     2: stream (unit)             [0x66, 0x00]
    //     3: stream<u8>                [0x66, 0x01, 0x7d]
    //     4: error-context             [0x64]
    //     5: async func(a: u32, e: error-context) -> u32 [0x43, ...]
    // - Section 8 canonicals covering ALL 26 async built-ins (0x05..=0x1e) + async lift/callback + async lower!
    let mut core_mod = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    let core_types = encode_vec(&[
        vec![0x60, 4, 0x7f, 0x7f, 0x7f, 0x7f, 1, 0x7f], // 0: realloc
        vec![0x60, 3, 0x7f, 0x7f, 0x7f, 1, 0x7f],       // 1: callback
        vec![0x60, 2, 0x7f, 0x7f, 1, 0x7f],             // 2: async entry (with cb)
    ]);
    push_section(&mut core_mod, 1, &core_types);
    push_section(&mut core_mod, 3, &encode_vec(&[vec![0], vec![1], vec![2]]));
    push_section(&mut core_mod, 5, &encode_vec(&[vec![0x00, 0x01]]));
    let mut core_exps = Vec::new();
    for (name, kind, idx) in [
        ("memory", 0x02u8, 0u32),
        ("realloc", 0x00, 0),
        ("cb", 0x00, 1),
        ("entry", 0x00, 2),
    ] {
        let mut e = Vec::new();
        push_str(&mut e, name);
        e.push(kind);
        push_u32(&mut e, idx);
        core_exps.push(e);
    }
    push_section(&mut core_mod, 7, &encode_vec(&core_exps));
    let mut code = Vec::new();
    push_u32(&mut code, 3);
    for _ in 0..3 {
        code.extend_from_slice(&[4, 0, 0x41, 0, 0x0b]);
    }
    push_section(&mut core_mod, 10, &code);

    let mut comp = COMPONENT_HEADER.to_vec();
    push_section(&mut comp, 1, &core_mod);
    // Core instance 0 = instantiate core module 0
    push_section(&mut comp, 2, &encode_vec(&[vec![0x00, 0x00, 0x00]]));
    // Aliases: core memory 0, core funcs 0 (realloc), 1 (cb), 2 (entry)
    let mut aliases = Vec::new();
    for (sort, name) in [
        (0x02u8, "memory"),
        (0x00, "realloc"),
        (0x00, "cb"),
        (0x00, "entry"),
    ] {
        let mut a = vec![0x00, sort, 0x01, 0x00];
        push_str(&mut a, name);
        aliases.push(a);
    }
    push_section(&mut comp, 6, &encode_vec(&aliases));

    // Component types (Section 7):
    let mut async_fn_bytes = vec![0x43, 0x02];
    push_str(&mut async_fn_bytes, "a");
    async_fn_bytes.push(0x79); // u32
    push_str(&mut async_fn_bytes, "e");
    async_fn_bytes.push(0x64); // inline error-context primvaltype!
    async_fn_bytes.extend_from_slice(&[0x00, 0x79]); // -> u32

    let comp_types = encode_vec(&[
        vec![0x65, 0x00],       // 0: future
        vec![0x65, 0x01, 0x79], // 1: future<u32>
        vec![0x66, 0x00],       // 2: stream
        vec![0x66, 0x01, 0x7d], // 3: stream<u8>
        vec![0x64],             // 4: error-context
        async_fn_bytes,         // 5: async func(a: u32, e: error-context) -> u32
    ]);
    push_section(&mut comp, 7, &comp_types);

    // Section 8: all async canonical built-ins + async lift (with callback) + async lower
    let canons = encode_vec(&[
        // 0x05 task.return (result u32) (utf8, memory 0)
        vec![0x05, 0x00, 0x79, 0x02, 0x00, 0x03, 0x00],
        // 0x06 task.backpressure
        vec![0x06, 0x00],
        // 0x07 waitable-set.new
        vec![0x07, 0x00],
        // 0x08 waitable-set.wait cancellable=1 mem=0
        vec![0x08, 0x01, 0x00],
        // 0x09 waitable-set.poll cancellable=0 mem=0
        vec![0x09, 0x00, 0x00],
        // 0x0a waitable-set.drop
        vec![0x0a, 0x00],
        // 0x0b waitable.join
        vec![0x0b, 0x00],
        // 0x0c subtask.drop
        vec![0x0c, 0x00],
        // 0x0d subtask.cancel async=1
        vec![0x0d, 0x01],
        // 0x0e stream.new type=3
        vec![0x0e, 0x03],
        // 0x0f stream.read type=3 opts=[memory 0, realloc 0, async]
        vec![0x0f, 0x03, 0x03, 0x03, 0x00, 0x04, 0x00, 0x06],
        // 0x10 stream.write type=3 opts=[memory 0, async]
        vec![0x10, 0x03, 0x02, 0x03, 0x00, 0x06],
        // 0x11 stream.cancel-read type=3 async=0
        vec![0x11, 0x03, 0x00],
        // 0x12 stream.cancel-write type=3 async=1
        vec![0x12, 0x03, 0x01],
        // 0x13 stream.drop-readable type=3
        vec![0x13, 0x03],
        // 0x14 stream.drop-writable type=3
        vec![0x14, 0x03],
        // 0x15 future.new type=1
        vec![0x15, 0x01],
        // 0x16 future.read type=1 opts=[memory 0, realloc 0, async]
        vec![0x16, 0x01, 0x03, 0x03, 0x00, 0x04, 0x00, 0x06],
        // 0x17 future.write type=1 opts=[memory 0, async]
        vec![0x17, 0x01, 0x02, 0x03, 0x00, 0x06],
        // 0x18 future.cancel-read type=1 async=0
        vec![0x18, 0x01, 0x00],
        // 0x19 future.cancel-write type=1 async=1
        vec![0x19, 0x01, 0x01],
        // 0x1a future.drop-readable type=1
        vec![0x1a, 0x01],
        // 0x1b future.drop-writable type=1
        vec![0x1b, 0x01],
        // 0x1c error-context.new opts=[utf8, memory 0]
        vec![0x1c, 0x02, 0x00, 0x03, 0x00],
        // 0x1d error-context.debug-message opts=[utf8, memory 0, realloc 0]
        vec![0x1d, 0x03, 0x00, 0x03, 0x00, 0x04, 0x00],
        // 0x1e error-context.drop
        vec![0x1e, 0x00],
        // 0x00 0x00 canon lift core_func=2 opts=[memory 0, async, callback 1] func_type=5
        vec![0x00, 0x00, 0x02, 0x03, 0x03, 0x00, 0x06, 0x07, 0x01, 0x05],
        // 0x01 0x00 canon lower func=0 opts=[memory 0, async]
        vec![0x01, 0x00, 0x00, 0x02, 0x03, 0x00, 0x06],
    ]);
    push_section(&mut comp, 8, &canons);

    let decoded = decode_and_validate(&comp, &ComponentLimits::default()).unwrap();

    // Verify decoded types section
    let types_sec = decoded
        .sections
        .iter()
        .find_map(|s| match s {
            DecodedSection::Types(ts) => Some(ts),
            _ => None,
        })
        .unwrap();
    assert_eq!(types_sec.len(), 6);
    assert_eq!(
        types_sec[0],
        RawComponentType::Defined(RawDefinedType::Future(None))
    );
    assert_eq!(
        types_sec[1],
        RawComponentType::Defined(RawDefinedType::Future(Some(RawValType::Primitive(
            PrimitiveType::U32
        ))))
    );
    assert_eq!(
        types_sec[2],
        RawComponentType::Defined(RawDefinedType::Stream(None))
    );
    assert_eq!(
        types_sec[3],
        RawComponentType::Defined(RawDefinedType::Stream(Some(RawValType::Primitive(
            PrimitiveType::U8
        ))))
    );
    assert_eq!(
        types_sec[4],
        RawComponentType::Defined(RawDefinedType::ErrorContext)
    );
    match &types_sec[5] {
        RawComponentType::Func(rf) => {
            assert!(rf.is_async);
            assert_eq!(rf.params.len(), 2);
            assert_eq!(
                rf.params[1].1,
                RawValType::Primitive(PrimitiveType::ErrorContext)
            );
        }
        other => panic!("expected async func, got {other:?}"),
    }

    // Verify decoded canonicals count (26 built-ins + lift + lower = 28)
    let canon_sec = decoded
        .sections
        .iter()
        .find_map(|s| match s {
            DecodedSection::Canonicals(cs) => Some(cs),
            _ => None,
        })
        .unwrap();
    assert_eq!(canon_sec.len(), 28);
    assert!(matches!(canon_sec[0], CanonFunc::TaskReturn { .. }));
    assert_eq!(canon_sec[1], CanonFunc::TaskBackpressure);
    assert_eq!(canon_sec[25], CanonFunc::ErrorContextDrop);
}

#[test]
fn validation_rejects_illegal_async_options_and_mismatched_type_kinds() {
    // 1) Duplicate async option
    let err = validate_canon_options(&[CanonOpt::Async, CanonOpt::Async], true, 1, 2).unwrap_err();
    assert_eq!(err.kind, ComponentErrorKind::Validation);

    // 2) Duplicate callback option
    let err = validate_canon_options(
        &[
            CanonOpt::Async,
            CanonOpt::Callback(0),
            CanonOpt::Callback(1),
        ],
        true,
        1,
        2,
    )
    .unwrap_err();
    assert_eq!(err.kind, ComponentErrorKind::Validation);

    // 3) Callback without async
    let err = validate_canon_options(&[CanonOpt::Callback(0)], true, 1, 2).unwrap_err();
    assert_eq!(err.kind, ComponentErrorKind::Validation);
    assert!(err.message.contains("requires async"));

    // 4) Callback on canon lower
    let err =
        validate_canon_options(&[CanonOpt::Async, CanonOpt::Callback(0)], false, 1, 2).unwrap_err();
    assert_eq!(err.kind, ComponentErrorKind::Validation);

    // 5) post-return combined with async
    let err = validate_canon_options(&[CanonOpt::Async, CanonOpt::PostReturn(0)], true, 1, 2)
        .unwrap_err();
    assert_eq!(err.kind, ComponentErrorKind::Validation);

    // 6) stream.new pointing at a future type fails validation
    let mut bad_stream = COMPONENT_HEADER.to_vec();
    push_section(&mut bad_stream, 7, &encode_vec(&[vec![0x65, 0x00]])); // type 0 = future
    push_section(&mut bad_stream, 8, &encode_vec(&[vec![0x0e, 0x00]])); // stream.new 0
    let decoded = decode_component(&bad_stream, &ComponentLimits::default()).unwrap();
    let err = validate_component(&decoded, &ComponentLimits::default()).unwrap_err();
    assert_eq!(err.kind, ComponentErrorKind::Validation);
    assert!(err.message.contains("not a stream type"));

    // 7) future.new pointing at a stream type fails validation
    let mut bad_future = COMPONENT_HEADER.to_vec();
    push_section(&mut bad_future, 7, &encode_vec(&[vec![0x66, 0x00]])); // type 0 = stream
    push_section(&mut bad_future, 8, &encode_vec(&[vec![0x15, 0x00]])); // future.new 0
    let decoded = decode_component(&bad_future, &ComponentLimits::default()).unwrap();
    let err = validate_component(&decoded, &ComponentLimits::default()).unwrap_err();
    assert_eq!(err.kind, ComponentErrorKind::Validation);
    assert!(err.message.contains("not a future type"));

    // 8) Invalid boolean flag on subtask.cancel (0x02) fails decode
    let mut bad_flag = COMPONENT_HEADER.to_vec();
    push_section(&mut bad_flag, 8, &encode_vec(&[vec![0x0d, 0x02]]));
    let err = decode_component(&bad_flag, &ComponentLimits::default()).unwrap_err();
    assert_eq!(err.kind, ComponentErrorKind::Decode);

    // 9) Bad callback core signature (not (i32, i32, i32) -> (i32)) fails validation
    let mut core_mod = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    push_section(&mut core_mod, 1, &encode_vec(&[vec![0x60, 0, 0]]));
    push_section(&mut core_mod, 3, &encode_vec(&[vec![0]]));
    let mut e = Vec::new();
    push_str(&mut e, "f");
    e.extend_from_slice(&[0x00, 0x00]);
    push_section(&mut core_mod, 7, &encode_vec(&[e]));
    push_section(&mut core_mod, 10, &encode_vec(&[vec![2, 0, 0x0b]]));

    let mut bad_cb_comp = COMPONENT_HEADER.to_vec();
    push_section(&mut bad_cb_comp, 1, &core_mod);
    push_section(&mut bad_cb_comp, 2, &encode_vec(&[vec![0x00, 0x00, 0x00]]));
    let mut a = vec![0x00, 0x00, 0x01, 0x00];
    push_str(&mut a, "f");
    push_section(&mut bad_cb_comp, 6, &encode_vec(&[a]));
    // type 0: async func()
    push_section(
        &mut bad_cb_comp,
        7,
        &encode_vec(&[vec![0x43, 0x00, 0x01, 0x00]]),
    );
    // canon lift core_func=0 opts=[async, callback 0] type=0
    push_section(
        &mut bad_cb_comp,
        8,
        &encode_vec(&[vec![0x00, 0x00, 0x00, 0x02, 0x06, 0x07, 0x00, 0x00]]),
    );
    let err = decode_and_validate(&bad_cb_comp, &ComponentLimits::default()).unwrap_err();
    assert_eq!(err.kind, ComponentErrorKind::Validation);
    assert!(err.message.contains("callback"));
}

// -----------------------------------------------------------------------------
// 3. WIT 0.3 Async Syntax Parser Tests
// -----------------------------------------------------------------------------

#[test]
fn wit_parser_parses_wasi_03_async_syntax() {
    let src = r#"
        package demo:async-io@0.3.0;

        interface channel {
            record chunk {
                seq: u32,
                payload: list<u8>,
            }

            resource pipe {
                constructor(cap: u32);
                read-next: async func() -> result<chunk, error-context>;
                open: static async func(path: string) -> result<pipe, error-context>;
            }

            send: async func(data: stream<u8>, done: future) -> future<result<u64, error-context>>;
            ping: async func(sig: stream) -> error-context;
        }

        world async-service {
            use channel.{chunk};
            import channel;
            import fetch: async func(url: string) -> future<result<string, error-context>>;
            export handle: async func(body: stream<u8>) -> result<chunk, error-context>;
        }
    "#;

    let doc = wit::parse_wit(src).unwrap();
    let chan = doc.interface("channel").unwrap();
    assert!(chan.types.contains_key("chunk"));
    assert!(chan.types.contains_key("pipe"));

    let send = chan.funcs.get("send").unwrap();
    assert!(send.is_async);
    assert_eq!(send.params[0].1, ValType::stream(Some(ValType::U8)));
    assert_eq!(send.params[1].1, ValType::future(None));
    assert_eq!(
        send.result,
        Some(ValType::future(Some(ValType::result(
            Some(ValType::U64),
            Some(ValType::ErrorContext)
        ))))
    );

    let ping = chan.funcs.get("ping").unwrap();
    assert!(ping.is_async);
    assert_eq!(ping.params[0].1, ValType::stream(None));
    assert_eq!(ping.result, Some(ValType::ErrorContext));

    let read_next = chan.funcs.get("[method]pipe.read-next").unwrap();
    assert!(read_next.is_async);
    let open = chan.funcs.get("[static]pipe.open").unwrap();
    assert!(open.is_async);

    let Some(ComponentType::Component { imports, exports }) = doc.world("async-service") else {
        panic!("expected world");
    };
    let Some(ComponentType::Func(fetch_ty)) = imports.get("fetch") else {
        panic!("expected fetch import");
    };
    assert!(fetch_ty.is_async);
    let Some(ComponentType::Func(handle_ty)) = exports.get("handle") else {
        panic!("expected handle export");
    };
    assert!(handle_ty.is_async);
    assert!(
        doc.world_types("async-service")
            .unwrap()
            .contains_key("chunk")
    );
}

// -----------------------------------------------------------------------------
// 4. AsyncStateTable State Machine & Limit Enforcement Tests
// -----------------------------------------------------------------------------

#[test]
fn async_state_table_futures_streams_waitable_sets_subtasks_and_errors() {
    // Result code packing helpers
    assert_eq!(
        AsyncResultCode::pack(5, AsyncResultCode::COMPLETED).unwrap(),
        5 << 4
    );
    assert_eq!(AsyncResultCode::count(5 << 4), 5);
    assert_eq!(AsyncResultCode::status(5 << 4), AsyncResultCode::COMPLETED);
    assert!(AsyncResultCode::is_blocked(AsyncResultCode::BLOCKED));
    assert!(AsyncResultCode::pack(AsyncResultCode::MAX_COUNT + 1, 0).is_err());

    let packed = pack_handle_pair(11, 22);
    assert_eq!(unpack_handle_pair(packed), (11, 22));

    let mut tbl = AsyncStateTable::new(32, 8);
    assert!(!tbl.backpressure());
    tbl.set_backpressure(true);
    assert!(tbl.backpressure());

    // --- Future: write then drop writable then read still delivers value ---
    let (fr, fw) = tbl.future_new(Some(ValType::U32)).unwrap();
    assert_eq!(
        tbl.future_write(fw, Some(ComponentVal::U32(99))).unwrap(),
        AsyncResultCode::COMPLETED
    );
    tbl.future_drop_writable(fw).unwrap();
    assert_eq!(
        tbl.future_read(fr).unwrap(),
        (AsyncResultCode::COMPLETED, Some(ComponentVal::U32(99)))
    );
    tbl.future_drop_readable(fr).unwrap();
    assert_eq!(tbl.live_handles(), 0);
    assert_eq!(tbl.buffered_items(), 0);

    // --- Future: pending read + drop writable notifies waitable set with DROPPED ---
    let wset = tbl.waitable_set_new().unwrap();
    let (fr2, fw2) = tbl.future_new(Some(ValType::U32)).unwrap();
    tbl.waitable_join(fr2, wset).unwrap();
    assert_eq!(
        tbl.future_read(fr2).unwrap(),
        (AsyncResultCode::BLOCKED, None)
    );
    assert_eq!(tbl.waitable_set_poll(wset).unwrap(), None);
    // Dropping waitable set while fr2 is still joined must fail!
    assert!(tbl.waitable_set_drop(wset).is_err());
    tbl.future_drop_writable(fw2).unwrap();
    assert_eq!(
        tbl.waitable_set_poll(wset).unwrap(),
        Some(WaitableEvent {
            code: AsyncEventCode::FutureRead,
            waitable: fr2,
            payload: AsyncResultCode::DROPPED,
        })
    );
    tbl.future_drop_readable(fr2).unwrap();

    // --- Future: rendezvous write + cancel ---
    let (fr3, fw3) = tbl.future_new(Some(ValType::U32)).unwrap();
    assert_eq!(
        tbl.future_write_rendezvous(fw3, Some(ComponentVal::U32(7)))
            .unwrap(),
        AsyncResultCode::BLOCKED
    );
    assert_eq!(
        tbl.future_cancel_write(fw3).unwrap(),
        AsyncResultCode::CANCELLED
    );
    assert_eq!(tbl.buffered_items(), 0);
    tbl.future_drop_readable(fr3).unwrap();
    tbl.future_drop_writable(fw3).unwrap();

    // --- Stream: bounded FIFO chunked write, backpressure BLOCKED, wakeup, EOF ---
    let (sr, sw) = tbl.stream_new_with_capacity(Some(ValType::U8), 3).unwrap();
    tbl.waitable_join(sw, wset).unwrap();
    // Write 5 bytes into cap-3 stream => partial write of 3 bytes!
    let wcode = tbl
        .stream_write(
            sw,
            vec![
                ComponentVal::U8(1),
                ComponentVal::U8(2),
                ComponentVal::U8(3),
                ComponentVal::U8(4),
                ComponentVal::U8(5),
            ],
        )
        .unwrap();
    assert_eq!(AsyncResultCode::count(wcode), 3);
    assert_eq!(AsyncResultCode::status(wcode), AsyncResultCode::COMPLETED);
    // Next write blocks because capacity (3) is full
    assert_eq!(
        tbl.stream_write(sw, vec![ComponentVal::U8(4)]).unwrap(),
        AsyncResultCode::BLOCKED
    );
    // Reading 2 items drains space and wakes writer on waitable set
    let (rcode, items) = tbl.stream_read(sr, 2).unwrap();
    assert_eq!(AsyncResultCode::count(rcode), 2);
    assert_eq!(items, vec![ComponentVal::U8(1), ComponentVal::U8(2)]);
    assert_eq!(
        tbl.waitable_set_poll(wset).unwrap(),
        Some(WaitableEvent {
            code: AsyncEventCode::StreamWrite,
            waitable: sw,
            payload: AsyncResultCode::COMPLETED,
        })
    );
    // Drain last item, drop writable, next read gets DROPPED (EOF)
    let (_, items2) = tbl.stream_read(sr, 4).unwrap();
    assert_eq!(items2, vec![ComponentVal::U8(3)]);
    tbl.stream_drop_writable(sw).unwrap();
    assert_eq!(
        tbl.stream_read(sr, 4).unwrap(),
        (AsyncResultCode::DROPPED, vec![])
    );
    tbl.stream_drop_readable(sr).unwrap();

    // --- Subtask: Starting -> Started -> Returned + drop guard ---
    let st = tbl.subtask_new().unwrap();
    tbl.waitable_join(st, wset).unwrap();
    assert!(tbl.subtask_drop(st).is_err()); // cannot drop unresolved subtask
    tbl.subtask_start(st).unwrap();
    assert_eq!(tbl.subtask_state(st).unwrap(), SubtaskState::Started);
    assert_eq!(
        tbl.waitable_set_poll(wset).unwrap(),
        Some(WaitableEvent {
            code: AsyncEventCode::Subtask,
            waitable: st,
            payload: SubtaskState::Started as u32,
        })
    );
    tbl.subtask_complete(st, Some(ComponentVal::U32(55)))
        .unwrap();
    assert_eq!(
        tbl.waitable_set_poll(wset).unwrap(),
        Some(WaitableEvent {
            code: AsyncEventCode::Subtask,
            waitable: st,
            payload: SubtaskState::Returned as u32,
        })
    );
    assert_eq!(
        tbl.subtask_take_result(st).unwrap(),
        Some(ComponentVal::U32(55))
    );
    tbl.subtask_drop(st).unwrap();

    // --- Subtask cancel transitions ---
    let st2 = tbl.subtask_new().unwrap();
    assert_eq!(
        tbl.subtask_cancel(st2).unwrap(),
        SubtaskState::StartCancelled as u32
    );
    tbl.subtask_drop(st2).unwrap();

    // --- ErrorContext lifecycle + limit ---
    let ec = tbl.error_context_new("boom").unwrap();
    assert_eq!(tbl.error_context_debug_message(ec).unwrap(), "boom");
    tbl.error_context_drop(ec).unwrap();
    assert!(tbl.error_context_debug_message(ec).is_err());

    tbl.waitable_set_drop(wset).unwrap();
    assert_eq!(tbl.live_handles(), 0);
    assert_eq!(tbl.buffered_items(), 0);

    // --- Handle capacity bound ---
    let mut tiny = AsyncStateTable::new(1, 2);
    assert_eq!(
        tiny.future_new(None).unwrap_err().kind,
        ComponentErrorKind::LimitExceeded
    );
    assert_eq!(tiny.live_handles(), 0);
}

// -----------------------------------------------------------------------------
// 5. End-to-End Interpreter Execution of Component Model Async (0.3) Binary
// -----------------------------------------------------------------------------

#[test]
fn end_to_end_interpreter_executes_async_component_builtins() {
    let mut mem_mod = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    push_section(
        &mut mem_mod,
        1,
        &encode_vec(&[vec![0x60, 4, 0x7f, 0x7f, 0x7f, 0x7f, 1, 0x7f]]),
    );
    push_section(&mut mem_mod, 3, &encode_vec(&[vec![0]]));
    push_section(&mut mem_mod, 5, &encode_vec(&[vec![0x00, 0x01]]));
    let mut g0 = vec![0x7f, 0x01, 0x41];
    g0.extend_from_slice(&[0x80, 0x20, 0x0b]); // 4096
    push_section(&mut mem_mod, 6, &encode_vec(&[g0]));
    let mut mem_exps = Vec::new();
    for (n, k, i) in [("memory", 0x02u8, 0u32), ("realloc", 0x00, 0)] {
        let mut e = Vec::new();
        push_str(&mut e, n);
        e.push(k);
        push_u32(&mut e, i);
        mem_exps.push(e);
    }
    push_section(&mut mem_mod, 7, &encode_vec(&mem_exps));
    let mut realloc_body = vec![
        1, 1, 0x7f, 0x23, 0x00, 0x22, 0x04, 0x20, 0x03, 0x6a, 0x41, 0x07, 0x6a, 0x41, 0x78, 0x71,
        0x24, 0x00, 0x20, 0x04, 0x0b,
    ];
    let mut code = Vec::new();
    push_u32(&mut code, 1);
    push_u32(&mut code, realloc_body.len() as u32);
    code.append(&mut realloc_body);
    push_section(&mut mem_mod, 10, &code);

    let main_mod = build_async_test_core_module_importing_memory();

    let mut comp = COMPONENT_HEADER.to_vec();
    push_section(&mut comp, 1, &mem_mod); // core module 0
    push_section(&mut comp, 1, &main_mod); // core module 1

    // Core instance 0 = instantiate core module 0 (memory + realloc)
    push_section(&mut comp, 2, &encode_vec(&[vec![0x00, 0x00, 0x00]]));

    // Alias memory 0 and core func 0 (realloc) from core instance 0
    let mut alias_mem = vec![0x00, 0x02, 0x01, 0x00];
    push_str(&mut alias_mem, "memory");
    let mut alias_realloc = vec![0x00, 0x00, 0x01, 0x00];
    push_str(&mut alias_realloc, "realloc");
    push_section(&mut comp, 6, &encode_vec(&[alias_mem, alias_realloc]));

    // Component types 0..=3
    let mut host_fn_ty = vec![0x40, 2];
    push_str(&mut host_fn_ty, "a");
    host_fn_ty.push(0x79);
    push_str(&mut host_fn_ty, "b");
    host_fn_ty.push(0x79);
    host_fn_ty.extend_from_slice(&[0x00, 0x79]);

    let mut guest_fn_ty = vec![0x43, 1];
    push_str(&mut guest_fn_ty, "x");
    guest_fn_ty.push(0x79);
    guest_fn_ty.extend_from_slice(&[0x00, 0x79]);

    push_section(
        &mut comp,
        7,
        &encode_vec(&[
            vec![0x65, 0x01, 0x79], // 0: future<u32>
            vec![0x66, 0x01, 0x79], // 1: stream<u32>
            host_fn_ty,             // 2: func(a: u32, b: u32) -> u32
            guest_fn_ty,            // 3: async func(x: u32) -> u32
        ]),
    );

    // Import component func 0: host-add
    let mut imp = vec![0x00];
    push_str(&mut imp, "host-add");
    imp.extend_from_slice(&[0x01, 0x02]);
    push_section(&mut comp, 10, &encode_vec(&[imp]));

    // Section 8: create core funcs 1..=20 for all async built-ins!
    // core func 0 is realloc.
    let canons = encode_vec(&[
        vec![0x15, 0x00],                               // 1: future.new (type 0)
        vec![0x17, 0x00, 0x01, 0x03, 0x00],             // 2: future.write (mem 0)
        vec![0x16, 0x00, 0x01, 0x03, 0x00],             // 3: future.read (mem 0)
        vec![0x1a, 0x00],                               // 4: future.drop-readable
        vec![0x1b, 0x00],                               // 5: future.drop-writable
        vec![0x0e, 0x01],                               // 6: stream.new (type 1)
        vec![0x10, 0x01, 0x01, 0x03, 0x00],             // 7: stream.write (mem 0)
        vec![0x0f, 0x01, 0x01, 0x03, 0x00],             // 8: stream.read (mem 0)
        vec![0x13, 0x01],                               // 9: stream.drop-readable
        vec![0x14, 0x01],                               // 10: stream.drop-writable
        vec![0x07, 0x00],                               // 11: waitable-set.new
        vec![0x0b, 0x00],                               // 12: waitable.join
        vec![0x09, 0x00, 0x00],                         // 13: waitable-set.poll (mem 0)
        vec![0x0a, 0x00],                               // 14: waitable-set.drop
        vec![0x1c, 0x02, 0x00, 0x03, 0x00],             // 15: error-context.new (utf8, mem 0)
        vec![0x1d, 0x03, 0x00, 0x03, 0x00, 0x04, 0x00], // 16: error-context.debug-message (utf8, mem 0, realloc 0)
        vec![0x1e, 0x00],                               // 17: error-context.drop
        vec![0x06, 0x00],                               // 18: task.backpressure
        vec![0x05, 0x00, 0x79, 0x00],                   // 19: task.return u32
        vec![0x01, 0x00, 0x00, 0x02, 0x03, 0x00, 0x06], // 20: lower func 0 (mem 0, async)
    ]);
    push_section(&mut comp, 8, &canons);

    // Core instance 1 = inline bag of env exports (memory + 20 funcs)
    let mut bag_items = Vec::new();
    let mut mem_item = Vec::new();
    push_str(&mut mem_item, "memory");
    mem_item.extend_from_slice(&[0x02, 0x00]); // CoreSort::Memory, idx 0
    bag_items.push(mem_item);

    let env_names = [
        "future_new",
        "future_write",
        "future_read",
        "future_drop_r",
        "future_drop_w",
        "stream_new",
        "stream_write",
        "stream_read",
        "stream_drop_r",
        "stream_drop_w",
        "wset_new",
        "wjoin",
        "wpoll",
        "wset_drop",
        "err_new",
        "err_msg",
        "err_drop",
        "backpressure",
        "task_return",
        "host_add_async",
    ];
    for (i, name) in env_names.iter().enumerate() {
        let mut item = Vec::new();
        push_str(&mut item, name);
        item.push(0x00); // CoreSort::Func
        push_u32(&mut item, (i + 1) as u32);
        bag_items.push(item);
    }
    let mut ci_from_exports = vec![0x01];
    ci_from_exports.extend_from_slice(&encode_vec(&bag_items));

    // Core instance 2 = instantiate core module 1 with ("env", core instance 1)
    let mut ci_main = vec![0x00, 0x01, 0x01];
    push_str(&mut ci_main, "env");
    ci_main.extend_from_slice(&[0x12, 0x01]);
    push_section(&mut comp, 2, &encode_vec(&[ci_from_exports, ci_main]));

    // Alias run_async from core instance 2 -> core func 21
    let mut alias_run = vec![0x00, 0x00, 0x01, 0x02];
    push_str(&mut alias_run, "run_async");
    push_section(&mut comp, 6, &encode_vec(&[alias_run]));

    // Lift core func 21 with [memory 0, async] as type 3 -> component func 1
    push_section(
        &mut comp,
        8,
        &encode_vec(&[vec![0x00, 0x00, 21, 0x02, 0x03, 0x00, 0x06, 0x03]]),
    );

    // Export component func 1 as "run-async"
    let mut exp = vec![0x00];
    push_str(&mut exp, "run-async");
    exp.extend_from_slice(&[0x01, 0x01, 0x00]); // Sort::Func, idx 1, no desc
    push_section(&mut comp, 11, &encode_vec(&[exp]));

    let component = Component::from_binary(&comp).unwrap();
    let engine = Engine::new(Config::default()).unwrap();
    let mut store = Store::new(&engine);
    let mut linker = ComponentLinker::new(&engine);
    linker
        .func(
            "host-add",
            ComponentFuncType::new(
                vec![("a".into(), ValType::U32), ("b".into(), ValType::U32)],
                Some(ValType::U32),
            ),
            |_ctx, args| {
                let (ComponentVal::U32(a), ComponentVal::U32(b)) = (&args[0], &args[1]) else {
                    unreachable!()
                };
                Ok(Some(ComponentVal::U32(a + b)))
            },
        )
        .unwrap();

    let instance = linker.instantiate(&mut store, &component).unwrap();
    let out = instance
        .call(&mut store, "run-async", &[ComponentVal::U32(20)])
        .unwrap();

    // Expected sum:
    //   future (20 + 10 = 30)
    // + stream (3 + 4 = 7)
    // + waitable-set poll event code (FutureRead = 4)
    // + error-context debug message len ("ok!" = 3)
    // + host-add(20, 5) = 25
    // = 69
    assert_eq!(out, Some(ComponentVal::U32(69)));
    assert!(instance.async_state().lock().unwrap().backpressure());
    assert_eq!(instance.async_state().lock().unwrap().live_handles(), 0);
    assert_eq!(instance.async_state().lock().unwrap().buffered_items(), 0);
}

fn build_async_test_core_module_importing_memory() -> Vec<u8> {
    let mut m = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    let types = encode_vec(&[
        vec![0x60, 0, 1, 0x7e],                   // 0: () -> i64
        vec![0x60, 2, 0x7f, 0x7f, 1, 0x7f],       // 1: (i32, i32) -> i32
        vec![0x60, 1, 0x7f, 0],                   // 2: (i32) -> ()
        vec![0x60, 3, 0x7f, 0x7f, 0x7f, 1, 0x7f], // 3: (i32, i32, i32) -> i32
        vec![0x60, 0, 1, 0x7f],                   // 4: () -> i32
        vec![0x60, 2, 0x7f, 0x7f, 0],             // 5: (i32, i32) -> ()
    ]);
    push_section(&mut m, 1, &types);

    let mut imports = Vec::new();
    // Import env.memory (min 1 page)
    let mut mem_imp = Vec::new();
    push_str(&mut mem_imp, "env");
    push_str(&mut mem_imp, "memory");
    mem_imp.extend_from_slice(&[0x02, 0x00, 0x01]);
    imports.push(mem_imp);

    let imp_specs: &[(&str, u32)] = &[
        ("future_new", 0),
        ("future_write", 1),
        ("future_read", 1),
        ("future_drop_r", 2),
        ("future_drop_w", 2),
        ("stream_new", 0),
        ("stream_write", 3),
        ("stream_read", 3),
        ("stream_drop_r", 2),
        ("stream_drop_w", 2),
        ("wset_new", 4),
        ("wjoin", 5),
        ("wpoll", 1),
        ("wset_drop", 2),
        ("err_new", 1),
        ("err_msg", 5),
        ("err_drop", 2),
        ("backpressure", 2),
        ("task_return", 2),
        ("host_add_async", 3),
    ];
    for &(name, tidx) in imp_specs {
        let mut entry = Vec::new();
        push_str(&mut entry, "env");
        push_str(&mut entry, name);
        entry.push(0x00);
        push_u32(&mut entry, tidx);
        imports.push(entry);
    }
    push_section(&mut m, 2, &encode_vec(&imports));
    push_section(&mut m, 3, &encode_vec(&[vec![2]])); // func 20 = run_async

    let mut exp = Vec::new();
    push_str(&mut exp, "run_async");
    exp.push(0x00);
    push_u32(&mut exp, 20);
    push_section(&mut m, 7, &encode_vec(&[exp]));

    // Same body as run_async in build_async_test_core_module()
    let mut b = Vec::new();
    b.extend_from_slice(&[2, 1, 0x7e, 5, 0x7f]);
    b.extend_from_slice(&[0x41, 0x01, 0x10, 17]); // backpressure(1)
    b.extend_from_slice(&[
        0x10, 0, 0x22, 1, 0xa7, 0x21, 2, 0x20, 1, 0x42, 32, 0x88, 0xa7, 0x21, 3, 0x41, 0, 0x20, 0,
        0x41, 10, 0x6a, 0x36, 2, 0, 0x20, 3, 0x41, 0, 0x10, 1, 0x1a, 0x20, 2, 0x41, 16, 0x10, 2,
        0x1a, 0x20, 2, 0x10, 3, 0x20, 3, 0x10, 4, 0x41, 16, 0x28, 2, 0, 0x21, 6,
    ]);
    b.extend_from_slice(&[
        0x10, 5, 0x22, 1, 0xa7, 0x21, 2, 0x20, 1, 0x42, 32, 0x88, 0xa7, 0x21, 3, 0x41, 32, 0x41, 3,
        0x36, 2, 0, 0x41, 36, 0x41, 4, 0x36, 2, 0, 0x20, 3, 0x41, 32, 0x41, 2, 0x10, 6, 0x1a, 0x20,
        2, 0x41, 48, 0x41, 2, 0x10, 7, 0x1a, 0x20, 2, 0x10, 8, 0x20, 3, 0x10, 9, 0x20, 6, 0x41, 48,
        0x28, 2, 0, 0x6a, 0x41, 52, 0x28, 2, 0, 0x6a, 0x21, 6,
    ]);
    b.extend_from_slice(&[
        0x10, 10, 0x21, 4, 0x10, 0, 0x22, 1, 0xa7, 0x21, 2, 0x20, 1, 0x42, 32, 0x88, 0xa7, 0x21, 3,
        0x20, 2, 0x20, 4, 0x10, 11, 0x20, 2, 0x41, 0xc0, 0x00, 0x10, 2, 0x1a, 0x20, 3, 0x10, 4,
        0x20, 4, 0x41, 0xd0, 0x00, 0x10, 12, 0x20, 6, 0x6a, 0x21, 6, 0x20, 2, 0x41, 0, 0x10, 11,
        0x20, 2, 0x10, 3, 0x20, 4, 0x10, 13,
    ]);
    b.extend_from_slice(&[
        0x41, 0xe4, 0x00, 0x41, 0xef, 0x00, 0x3a, 0, 0, 0x41, 0xe5, 0x00, 0x41, 0xeb, 0x00, 0x3a,
        0, 0, 0x41, 0xe6, 0x00, 0x41, b'!', 0x3a, 0, 0, 0x41, 0xe4, 0x00, 0x41, 3, 0x10, 14, 0x21,
        5, 0x20, 5, 0x41, 0x80, 0x01, 0x10, 15, 0x20, 6, 0x41, 0x84, 0x01, 0x28, 2, 0, 0x6a, 0x21,
        6, 0x20, 5, 0x10, 16,
    ]);
    b.extend_from_slice(&[
        0x20, 0, 0x41, 5, 0x41, 0xa0, 0x01, 0x10, 19, 0x1a, 0x20, 6, 0x41, 0xa0, 0x01, 0x28, 2, 0,
        0x6a, 0x21, 6,
    ]);
    b.extend_from_slice(&[0x20, 6, 0x10, 18, 0x0b]);

    let mut code = Vec::new();
    push_u32(&mut code, 1);
    push_u32(&mut code, b.len() as u32);
    code.append(&mut b);
    push_section(&mut m, 10, &code);
    m
}
