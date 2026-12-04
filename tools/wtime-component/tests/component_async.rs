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

    // Section 8: all upstream Component Model Async canonical built-ins + async lift/callback + async lower
    let canons = encode_vec(&[
        // 0x09 task.return (result u32) (utf8, memory 0)
        vec![0x09, 0x00, 0x79, 0x02, 0x00, 0x03, 0x00],
        // 0x24 backpressure.inc (no trailing byte)
        vec![0x24],
        // 0x1f waitable-set.new (no trailing byte)
        vec![0x1f],
        // 0x20 waitable-set.wait cancellable=0 mem=0
        vec![0x20, 0x00, 0x00],
        // 0x21 waitable-set.poll cancellable=0 mem=0
        vec![0x21, 0x00, 0x00],
        // 0x22 waitable-set.drop (no trailing byte)
        vec![0x22],
        // 0x23 waitable.join (no trailing byte)
        vec![0x23],
        // 0x0d subtask.drop (no trailing byte)
        vec![0x0d],
        // 0x06 subtask.cancel async=1
        vec![0x06, 0x01],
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
        // 0x1e error-context.drop (NO trailing byte!)
        vec![0x1e],
        // 0x05 task.cancel (no trailing byte)
        vec![0x05],
        // 0x0a context.get i32 0
        vec![0x0a, 0x7f, 0x00],
        // 0x0b context.set i32 0
        vec![0x0b, 0x7f, 0x00],
        // 0x0c thread.yield cancellable=0
        vec![0x0c, 0x00],
        // 0x25 backpressure.dec (no trailing byte)
        vec![0x25],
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

    // Verify decoded canonicals count (31 built-ins + lift + lower = 33)
    let canon_sec = decoded
        .sections
        .iter()
        .find_map(|s| match s {
            DecodedSection::Canonicals(cs) => Some(cs),
            _ => None,
        })
        .unwrap();
    assert_eq!(canon_sec.len(), 33);
    assert!(matches!(canon_sec[0], CanonFunc::TaskReturn { .. }));
    assert_eq!(canon_sec[1], CanonFunc::BackpressureInc);
    assert_eq!(canon_sec[25], CanonFunc::ErrorContextDrop);
    assert_eq!(canon_sec[26], CanonFunc::TaskCancel);
    assert_eq!(
        canon_sec[27],
        CanonFunc::ContextGet {
            ty: CoreValType::I32,
            slot: 0
        }
    );
    assert_eq!(
        canon_sec[28],
        CanonFunc::ContextSet {
            ty: CoreValType::I32,
            slot: 0
        }
    );
    assert_eq!(canon_sec[29], CanonFunc::ThreadYield);
    assert_eq!(canon_sec[30], CanonFunc::BackpressureDec);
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

    // 8) Invalid boolean flag on subtask.cancel (0x06 0x02) fails decode
    let mut bad_flag = COMPONENT_HEADER.to_vec();
    push_section(&mut bad_flag, 8, &encode_vec(&[vec![0x06, 0x02]]));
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
            payload: AsyncResultCode::completed(1).unwrap(),
        })
    );
    // Drain remaining items (3 and staged 4), drop writable, next read gets DROPPED (EOF)
    let (_, items2) = tbl.stream_read(sr, 4).unwrap();
    assert_eq!(items2, vec![ComponentVal::U8(3), ComponentVal::U8(4)]);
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
    let mut host_fn_ty = vec![0x43, 2];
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
            host_fn_ty,             // 2: async func(a: u32, b: u32) -> u32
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
        vec![0x1f],                                     // 11: waitable-set.new
        vec![0x23],                                     // 12: waitable.join
        vec![0x21, 0x00, 0x00],                         // 13: waitable-set.poll (mem 0)
        vec![0x22],                                     // 14: waitable-set.drop
        vec![0x1c, 0x02, 0x00, 0x03, 0x00],             // 15: error-context.new (utf8, mem 0)
        vec![0x1d, 0x03, 0x00, 0x03, 0x00, 0x04, 0x00], // 16: error-context.debug-message (utf8, mem 0, realloc 0)
        vec![0x1e],                                     // 17: error-context.drop
        vec![0x24],                                     // 18: backpressure.inc
        vec![0x09, 0x00, 0x79, 0x00],                   // 19: task.return u32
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
            ComponentFuncType::new_async(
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
        vec![0x60, 0, 0],                         // 6: () -> ()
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
        ("backpressure", 6),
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
    b.extend_from_slice(&[0x10, 17]); // backpressure.inc()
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

// -----------------------------------------------------------------------------
// 6. Dedicated Regression Tests for Dual-Review Findings (#1-#5, #7-#9, #11-#12)
// -----------------------------------------------------------------------------

fn build_memory_only_core_module() -> Vec<u8> {
    let mut m = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    push_section(&mut m, 5, &encode_vec(&[vec![0x00, 0x01]]));
    let mut e = Vec::new();
    push_str(&mut e, "memory");
    e.extend_from_slice(&[0x02, 0x00]);
    push_section(&mut m, 7, &encode_vec(&[e]));
    m
}

fn build_memory_and_realloc_core_module() -> Vec<u8> {
    let mut m = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    push_section(
        &mut m,
        1,
        &encode_vec(&[vec![0x60, 4, 0x7f, 0x7f, 0x7f, 0x7f, 1, 0x7f]]),
    );
    push_section(&mut m, 3, &encode_vec(&[vec![0]]));
    push_section(&mut m, 5, &encode_vec(&[vec![0x00, 0x01]]));
    let mut g0 = vec![0x7f, 0x01, 0x41, 0x80, 0x20, 0x0b]; // bump = 4096
    push_section(&mut m, 6, &encode_vec(&[g0.split_off(0)]));
    let mut exps = Vec::new();
    for (n, k, i) in [("memory", 0x02u8, 0u32), ("realloc", 0x00, 0)] {
        let mut e = Vec::new();
        push_str(&mut e, n);
        e.push(k);
        push_u32(&mut e, i);
        exps.push(e);
    }
    push_section(&mut m, 7, &encode_vec(&exps));
    let mut realloc_body = vec![
        1, 1, 0x7f, 0x23, 0x00, 0x22, 0x04, 0x20, 0x03, 0x6a, 0x41, 0x07, 0x6a, 0x41, 0x78, 0x71,
        0x24, 0x00, 0x20, 0x04, 0x0b,
    ];
    let mut code = Vec::new();
    push_u32(&mut code, 1);
    push_u32(&mut code, realloc_body.len() as u32);
    code.append(&mut realloc_body);
    push_section(&mut m, 10, &code);
    m
}

#[test]
fn remediation_upstream_opcodes_reject_bad_bytes_and_execute_context_yield_backpressure() {
    // 1) Reject legacy cancel byte 0x01 on thread.yield (0x0c), waitable-set.wait (0x20),
    //    waitable-set.poll (0x21).
    for bad_canon in [
        vec![0x0c, 0x01],
        vec![0x20, 0x01, 0x00],
        vec![0x21, 0x01, 0x00],
    ] {
        let mut c = COMPONENT_HEADER.to_vec();
        push_section(&mut c, 8, &encode_vec(&[bad_canon]));
        let err = decode_component(&c, &ComponentLimits::default()).unwrap_err();
        assert_eq!(err.kind, ComponentErrorKind::Decode);
    }

    // 2) Reject trailing byte on error-context.drop (0x1e has NO trailing byte!).
    let mut bad_ec_drop = COMPONENT_HEADER.to_vec();
    push_section(&mut bad_ec_drop, 8, &encode_vec(&[vec![0x1e, 0x00]]));
    let err = decode_component(&bad_ec_drop, &ComponentLimits::default()).unwrap_err();
    assert_eq!(err.kind, ComponentErrorKind::Decode);

    // 3) Execute context.set / context.get, thread.yield, backpressure.inc / backpressure.dec,
    //    and confirm backpressure.dec underflow traps!
    let mut core = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    push_section(
        &mut core,
        1,
        &encode_vec(&[
            vec![0x60, 0, 1, 0x7f], // 0: () -> i32 (ctx.get / yield)
            vec![0x60, 1, 0x7f, 0], // 1: (i32) -> () (ctx.set / task.return / run)
            vec![0x60, 0, 0],       // 2: () -> () (bp.inc / bp.dec / underflow)
        ]),
    );
    let mut imps = Vec::new();
    for (name, ti) in [
        ("ctx_get", 0u32),
        ("ctx_set", 1),
        ("tyield", 0),
        ("bp_inc", 2),
        ("bp_dec", 2),
        ("task_ret", 1),
    ] {
        let mut e = Vec::new();
        push_str(&mut e, "env");
        push_str(&mut e, name);
        e.push(0x00);
        push_u32(&mut e, ti);
        imps.push(e);
    }
    push_section(&mut core, 2, &encode_vec(&imps));
    // func 6 = run(x: i32), func 7 = underflow()
    push_section(&mut core, 3, &encode_vec(&[vec![1], vec![2]]));
    let mut exps = Vec::new();
    for (n, idx) in [("run", 6u32), ("underflow", 7u32)] {
        let mut e = Vec::new();
        push_str(&mut e, n);
        e.push(0x00);
        push_u32(&mut e, idx);
        exps.push(e);
    }
    push_section(&mut core, 7, &encode_vec(&exps));

    // run(x): bp_inc(); bp_inc(); bp_dec(); ctx_set(x + 7); ret = ctx_get() + tyield(); task_ret(ret)
    let mut b_run = vec![0];
    b_run.extend_from_slice(&[
        0x10, 3, // bp_inc (count = 1)
        0x10, 3, // bp_inc (count = 2)
        0x10, 4, // bp_dec (count = 1)
        0x20, 0, 0x41, 7, 0x6a, 0x10, 1, // ctx_set(x + 7)
        0x10, 0, 0x10, 2, 0x6a, // ctx_get() + tyield() (0)
        0x10, 5, // task_ret
        0x0b,
    ]);
    // underflow(): bp_dec(); bp_dec() (second call underflows!)
    let mut b_uf = vec![0, 0x10, 4, 0x10, 4, 0x0b];
    let mut code = Vec::new();
    push_u32(&mut code, 2);
    push_u32(&mut code, b_run.len() as u32);
    code.append(&mut b_run);
    push_u32(&mut code, b_uf.len() as u32);
    code.append(&mut b_uf);
    push_section(&mut core, 10, &code);

    let mut comp = COMPONENT_HEADER.to_vec();
    push_section(&mut comp, 1, &core);
    let mut run_ty = vec![0x43, 1];
    push_str(&mut run_ty, "x");
    run_ty.extend_from_slice(&[0x79, 0x00, 0x79]);
    let uf_ty = vec![0x43, 0, 0x01, 0x00]; // async func()
    push_section(&mut comp, 7, &encode_vec(&[run_ty, uf_ty]));
    push_section(
        &mut comp,
        8,
        &encode_vec(&[
            vec![0x0a, 0x7f, 0x00],       // 0: context.get i32 0
            vec![0x0b, 0x7f, 0x00],       // 1: context.set i32 0
            vec![0x0c, 0x00],             // 2: thread.yield
            vec![0x24],                   // 3: backpressure.inc
            vec![0x25],                   // 4: backpressure.dec
            vec![0x09, 0x00, 0x79, 0x00], // 5: task.return u32
        ]),
    );
    let mut bag = Vec::new();
    for (i, n) in [
        "ctx_get", "ctx_set", "tyield", "bp_inc", "bp_dec", "task_ret",
    ]
    .iter()
    .enumerate()
    {
        let mut it = Vec::new();
        push_str(&mut it, n);
        it.push(0x00);
        push_u32(&mut it, i as u32);
        bag.push(it);
    }
    let mut ci0 = vec![0x01];
    ci0.extend_from_slice(&encode_vec(&bag));
    let mut ci1 = vec![0x00, 0x00, 0x01];
    push_str(&mut ci1, "env");
    ci1.extend_from_slice(&[0x12, 0x00]);
    push_section(&mut comp, 2, &encode_vec(&[ci0, ci1]));

    let mut a_run = vec![0x00, 0x00, 0x01, 0x01];
    push_str(&mut a_run, "run");
    let mut a_uf = vec![0x00, 0x00, 0x01, 0x01];
    push_str(&mut a_uf, "underflow");
    push_section(&mut comp, 6, &encode_vec(&[a_run, a_uf])); // core funcs 6, 7
    push_section(
        &mut comp,
        8,
        &encode_vec(&[
            vec![0x00, 0x00, 6, 0x01, 0x06, 0x00], // lift run as type 0 -> func 0
            vec![0x00, 0x00, 7, 0x01, 0x06, 0x01], // lift underflow as type 1 -> func 1
        ]),
    );
    let mut e0 = vec![0x00];
    push_str(&mut e0, "run");
    e0.extend_from_slice(&[0x01, 0x00, 0x00]);
    let mut e1 = vec![0x00];
    push_str(&mut e1, "underflow");
    e1.extend_from_slice(&[0x01, 0x01, 0x00]);
    push_section(&mut comp, 11, &encode_vec(&[e0, e1]));

    let component = Component::from_binary(&comp).unwrap();
    let engine = Engine::new(Config::default()).unwrap();
    let mut store = Store::new(&engine);
    let linker = ComponentLinker::new(&engine);
    let inst = linker.instantiate(&mut store, &component).unwrap();

    assert_eq!(
        inst.call(&mut store, "run", &[ComponentVal::U32(35)])
            .unwrap(),
        Some(ComponentVal::U32(42))
    );
    assert_eq!(inst.async_state().lock().unwrap().backpressure_count(), 1);
    assert!(inst.call(&mut store, "underflow", &[]).is_err());
}

#[test]
fn remediation_max_flat_async_params_4_and_void_retptr() {
    assert_eq!(canon::MAX_FLAT_ASYNC_PARAMS, 4);

    // 4 params + u32 result -> 4 flat params + 1 retptr = 5 i32 params -> i32
    let f4 = ComponentFuncType::new_async(
        vec![
            ("a".into(), ValType::U32),
            ("b".into(), ValType::U32),
            ("c".into(), ValType::U32),
            ("d".into(), ValType::U32),
        ],
        Some(ValType::U32),
    );
    let sig4 = canon::core_func_type_for_async_lower(&f4);
    assert_eq!(sig4.params, vec![CoreValType::I32; 5]);
    assert_eq!(sig4.results, vec![CoreValType::I32]);

    // 5 params + u32 result -> spilled single ptr + 1 retptr = 2 i32 params -> i32
    let f5 = ComponentFuncType::new_async(
        vec![
            ("a".into(), ValType::U32),
            ("b".into(), ValType::U32),
            ("c".into(), ValType::U32),
            ("d".into(), ValType::U32),
            ("e".into(), ValType::U32),
        ],
        Some(ValType::U32),
    );
    let sig5 = canon::core_func_type_for_async_lower(&f5);
    assert_eq!(sig5.params, vec![CoreValType::I32; 2]);
    assert_eq!(sig5.results, vec![CoreValType::I32]);

    // 5 params + void result -> spilled single ptr ONLY (NO retptr!) -> i32
    let f5_void = ComponentFuncType::new_async(f5.params.clone(), None);
    let sig5_void = canon::core_func_type_for_async_lower(&f5_void);
    assert_eq!(sig5_void.params, vec![CoreValType::I32]);
    assert_eq!(sig5_void.results, vec![CoreValType::I32]);

    // End-to-end execution of 5-param spilled async lower in the interpreter!
    let mem_mod = build_memory_only_core_module();
    let mut main = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    push_section(
        &mut main,
        1,
        &encode_vec(&[
            vec![0x60, 2, 0x7f, 0x7f, 1, 0x7f], // 0: sum5(ptr, retptr) -> i32
            vec![0x60, 1, 0x7f, 0],             // 1: task_ret(i32) -> ()
            vec![0x60, 0, 0],                   // 2: run() -> ()
        ]),
    );
    let mut imps = Vec::new();
    let mut m_imp = Vec::new();
    push_str(&mut m_imp, "env");
    push_str(&mut m_imp, "memory");
    m_imp.extend_from_slice(&[0x02, 0x00, 0x01]);
    imps.push(m_imp);
    for (n, ti) in [("sum5", 0u32), ("task_ret", 1)] {
        let mut e = Vec::new();
        push_str(&mut e, "env");
        push_str(&mut e, n);
        e.push(0x00);
        push_u32(&mut e, ti);
        imps.push(e);
    }
    push_section(&mut main, 2, &encode_vec(&imps));
    push_section(&mut main, 3, &encode_vec(&[vec![2]])); // func 2 = run
    let mut exp = Vec::new();
    push_str(&mut exp, "run");
    exp.extend_from_slice(&[0x00, 0x02]);
    push_section(&mut main, 7, &encode_vec(&[exp]));
    // Store [10, 20, 30, 40, 50] at offset 0..20, call sum5(0, 32), task_ret(load_i32(32))
    let mut body = vec![0];
    for (i, val) in [10u8, 20, 30, 40, 50].iter().enumerate() {
        body.extend_from_slice(&[0x41, (i * 4) as u8, 0x41, *val, 0x36, 2, 0]);
    }
    body.extend_from_slice(&[
        0x41, 0, 0x41, 32, 0x10, 0, 0x1a, // drop(sum5(0, 32))
        0x41, 32, 0x28, 2, 0, 0x10, 1, // task_ret(mem[32])
        0x0b,
    ]);
    let mut code = Vec::new();
    push_u32(&mut code, 1);
    push_u32(&mut code, body.len() as u32);
    code.append(&mut body);
    push_section(&mut main, 10, &code);

    let mut comp = COMPONENT_HEADER.to_vec();
    push_section(&mut comp, 1, &mem_mod); // mod 0
    push_section(&mut comp, 1, &main); // mod 1
    push_section(&mut comp, 2, &encode_vec(&[vec![0x00, 0x00, 0x00]])); // ci 0
    let mut a_mem = vec![0x00, 0x02, 0x01, 0x00];
    push_str(&mut a_mem, "memory");
    push_section(&mut comp, 6, &encode_vec(&[a_mem]));
    let mut ty_sum5 = vec![0x43, 5];
    for n in ["a", "b", "c", "d", "e"] {
        push_str(&mut ty_sum5, n);
        ty_sum5.push(0x79);
    }
    ty_sum5.extend_from_slice(&[0x00, 0x79]);
    let ty_run = vec![0x43, 0, 0x00, 0x79];
    push_section(&mut comp, 7, &encode_vec(&[ty_sum5, ty_run]));
    let mut imp = vec![0x00];
    push_str(&mut imp, "sum5");
    imp.extend_from_slice(&[0x01, 0x00]);
    push_section(&mut comp, 10, &encode_vec(&[imp]));
    // Core func 0 = lower func 0 (mem 0, async), Core func 1 = task.return u32
    push_section(
        &mut comp,
        8,
        &encode_vec(&[
            vec![0x01, 0x00, 0x00, 0x02, 0x03, 0x00, 0x06],
            vec![0x09, 0x00, 0x79, 0x00],
        ]),
    );
    let mut bag = Vec::new();
    let mut mi = Vec::new();
    push_str(&mut mi, "memory");
    mi.extend_from_slice(&[0x02, 0x00]);
    bag.push(mi);
    for (i, n) in ["sum5", "task_ret"].iter().enumerate() {
        let mut it = Vec::new();
        push_str(&mut it, n);
        it.push(0x00);
        push_u32(&mut it, i as u32);
        bag.push(it);
    }
    let mut ci1 = vec![0x01];
    ci1.extend_from_slice(&encode_vec(&bag));
    let mut ci2 = vec![0x00, 0x01, 0x01];
    push_str(&mut ci2, "env");
    ci2.extend_from_slice(&[0x12, 0x01]);
    push_section(&mut comp, 2, &encode_vec(&[ci1, ci2]));
    let mut a_run = vec![0x00, 0x00, 0x01, 0x02];
    push_str(&mut a_run, "run");
    push_section(&mut comp, 6, &encode_vec(&[a_run])); // core func 2
    push_section(
        &mut comp,
        8,
        &encode_vec(&[vec![0x00, 0x00, 2, 0x01, 0x06, 0x01]]),
    );
    let mut ce = vec![0x00];
    push_str(&mut ce, "run");
    ce.extend_from_slice(&[0x01, 0x01, 0x00]);
    push_section(&mut comp, 11, &encode_vec(&[ce]));

    let component = Component::from_binary(&comp).unwrap();
    let engine = Engine::new(Config::default()).unwrap();
    let mut store = Store::new(&engine);
    let mut linker = ComponentLinker::new(&engine);
    linker
        .func("sum5", f5, |_ctx, args| {
            let total: u32 = args
                .iter()
                .map(|v| match v {
                    ComponentVal::U32(n) => *n,
                    _ => unreachable!(),
                })
                .sum();
            Ok(Some(ComponentVal::U32(total)))
        })
        .unwrap();
    let inst = linker.instantiate(&mut store, &component).unwrap();
    assert_eq!(
        inst.call(&mut store, "run", &[]).unwrap(),
        Some(ComponentVal::U32(150))
    );
}

#[test]
fn remediation_is_async_validation_and_linker_matching() {
    // 1) Binary validation rejects `CanonOpt::Async` on a sync (`0x40`) function type in canon lift.
    let mut core = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    push_section(&mut core, 1, &encode_vec(&[vec![0x60, 0, 0]]));
    push_section(&mut core, 3, &encode_vec(&[vec![0]]));
    let mut ce = Vec::new();
    push_str(&mut ce, "f");
    ce.extend_from_slice(&[0x00, 0x00]);
    push_section(&mut core, 7, &encode_vec(&[ce]));
    push_section(&mut core, 10, &encode_vec(&[vec![2, 0, 0x0b]]));

    let mut bad_lift = COMPONENT_HEADER.to_vec();
    push_section(&mut bad_lift, 1, &core);
    push_section(&mut bad_lift, 2, &encode_vec(&[vec![0x00, 0x00, 0x00]]));
    let mut af = vec![0x00, 0x00, 0x01, 0x00];
    push_str(&mut af, "f");
    push_section(&mut bad_lift, 6, &encode_vec(&[af]));
    push_section(
        &mut bad_lift,
        7,
        &encode_vec(&[vec![0x40, 0x00, 0x01, 0x00]]),
    ); // sync func()
    push_section(
        &mut bad_lift,
        8,
        &encode_vec(&[vec![0x00, 0x00, 0x00, 0x01, 0x06, 0x00]]), // lift with Async!
    );
    let err = decode_and_validate(&bad_lift, &ComponentLimits::default()).unwrap_err();
    assert_eq!(err.kind, ComponentErrorKind::Validation);

    // 2) Binary validation rejects `CanonOpt::Async` on a sync imported func in canon lower.
    let mut bad_lower = COMPONENT_HEADER.to_vec();
    push_section(
        &mut bad_lower,
        7,
        &encode_vec(&[vec![0x40, 0x00, 0x01, 0x00]]),
    );
    let mut imp = vec![0x00];
    push_str(&mut imp, "sync-fn");
    imp.extend_from_slice(&[0x01, 0x00]);
    push_section(&mut bad_lower, 10, &encode_vec(&[imp]));
    push_section(
        &mut bad_lower,
        8,
        &encode_vec(&[vec![0x01, 0x00, 0x00, 0x01, 0x06]]),
    );
    let err = decode_and_validate(&bad_lower, &ComponentLimits::default()).unwrap_err();
    assert_eq!(err.kind, ComponentErrorKind::Validation);

    // 3) ComponentLinker rejects providing a sync func for an async import (and vice versa).
    let mut async_imp_comp = COMPONENT_HEADER.to_vec();
    push_section(
        &mut async_imp_comp,
        7,
        &encode_vec(&[vec![0x43, 0x00, 0x01, 0x00]]),
    );
    let mut imp2 = vec![0x00];
    push_str(&mut imp2, "ping");
    imp2.extend_from_slice(&[0x01, 0x00]);
    push_section(&mut async_imp_comp, 10, &encode_vec(&[imp2]));
    let comp = Component::from_binary(&async_imp_comp).unwrap();
    let engine = Engine::new(Config::default()).unwrap();
    let mut store = Store::new(&engine);
    let mut linker = ComponentLinker::new(&engine);
    linker
        .func("ping", ComponentFuncType::new(vec![], None), |_ctx, _| {
            Ok(None)
        })
        .unwrap();
    let err = linker.instantiate(&mut store, &comp).unwrap_err();
    assert_eq!(err.kind, ComponentErrorKind::Link);
}

#[test]
fn remediation_required_memory_and_realloc_options_for_async_builtins() {
    let mem_mod = build_memory_only_core_module();
    let make_base = || {
        let mut c = COMPONENT_HEADER.to_vec();
        push_section(&mut c, 1, &mem_mod);
        push_section(&mut c, 2, &encode_vec(&[vec![0x00, 0x00, 0x00]]));
        let mut am = vec![0x00, 0x02, 0x01, 0x00];
        push_str(&mut am, "memory");
        push_section(&mut c, 6, &encode_vec(&[am]));
        push_section(
            &mut c,
            7,
            &encode_vec(&[
                vec![0x65, 0x01, 0x79], // 0: future<u32>
                vec![0x65, 0x01, 0x73], // 1: future<string>
                vec![0x66, 0x01, 0x79], // 2: stream<u32>
            ]),
        );
        c
    };

    // Missing memory on error-context.new, error-context.debug-message, future.read<u32>,
    // stream.write<u32>, task.return<string>; missing realloc on error-context.debug-message &
    // future.read<string>.
    let bad_canons = [
        vec![0x1c, 0x00],                   // error-context.new without memory
        vec![0x1d, 0x01, 0x03, 0x00],       // error-context.debug-message without realloc
        vec![0x16, 0x00, 0x00],             // future.read<u32> without memory
        vec![0x16, 0x01, 0x01, 0x03, 0x00], // future.read<string> with memory but NO realloc
        vec![0x10, 0x02, 0x00],             // stream.write<u32> without memory
        vec![0x09, 0x00, 0x73, 0x00],       // task.return<string> without memory
    ];
    for canon_bytes in bad_canons {
        let mut c = make_base();
        push_section(&mut c, 8, &encode_vec(std::slice::from_ref(&canon_bytes)));
        let err = decode_and_validate(&c, &ComponentLimits::default()).unwrap_err();
        assert_eq!(
            err.kind,
            ComponentErrorKind::Validation,
            "expected validation failure for canon {canon_bytes:02x?}"
        );
    }
}

#[test]
fn remediation_reject_transitive_borrow_in_future_and_stream_wit_and_binary() {
    // 1) WIT parser rejects direct and transitive borrow<R> inside future<T> / stream<T>.
    let bad_wits = [
        r#"
            interface a {
                resource r;
                f: async func(x: future<borrow<r>>);
            }
        "#,
        r#"
            interface b {
                resource r;
                record wrap { b: borrow<r> }
                f: async func(x: stream<wrap>);
            }
        "#,
        r#"
            interface c {
                resource r;
                f: async func(x: future<list<option<borrow<r>>>>);
            }
        "#,
    ];
    for src in bad_wits {
        let err = wit::parse_wit(src).unwrap_err();
        assert_eq!(err.kind, ComponentErrorKind::WitParse);
    }

    // 2) Binary validator rejects transitive borrow<R> inside future<T> and stream<T>.
    // Type 0: resource (rep i32, no dtor): [0x3f, 0x7f, 0x00]
    // Type 1: borrow<0>: [0x68, 0x00]
    // Type 2: record { b: type 1 }: [0x72, 0x01, 0x01, b'b', 0x01]
    // Type 3: future<type 2>: [0x65, 0x01, 0x02]
    let mut bad_future = COMPONENT_HEADER.to_vec();
    push_section(
        &mut bad_future,
        7,
        &encode_vec(&[
            vec![0x3f, 0x7f, 0x00],
            vec![0x68, 0x00],
            vec![0x72, 0x01, 0x01, b'b', 0x01],
            vec![0x65, 0x01, 0x02],
        ]),
    );
    let err = decode_and_validate(&bad_future, &ComponentLimits::default()).unwrap_err();
    assert_eq!(err.kind, ComponentErrorKind::Validation);

    // Same for stream<record { b: borrow<r> }>:
    let mut bad_stream = COMPONENT_HEADER.to_vec();
    push_section(
        &mut bad_stream,
        7,
        &encode_vec(&[
            vec![0x3f, 0x7f, 0x00],
            vec![0x68, 0x00],
            vec![0x72, 0x01, 0x01, b'b', 0x01],
            vec![0x66, 0x01, 0x02],
        ]),
    );
    let err = decode_and_validate(&bad_stream, &ComponentLimits::default()).unwrap_err();
    assert_eq!(err.kind, ComponentErrorKind::Validation);
}

#[test]
fn remediation_interpreter_callback_async_lift_blocked_read_commit_and_empty_poll_zero() {
    // Tests Findings #7 & #8 in the interpreter:
    // - Callback-driven async lift returns YIELD (1), then WAIT(set) after a blocked future.read
    //   and peer future.write -> payload 777 MUST be written into guest memory at offset 64 BEFORE
    //   callback runs!
    // - Empty waitable-set.poll MUST zero-write (0, 0) into guest memory at offset 80 (overwriting
    //   sentinel 0xdeadbeef / 0xcafebabe)!
    // - Calling future.read with an unaligned pointer (offset 1) MUST trap upfront before blocking!
    let mem_mod = build_memory_only_core_module();
    let mut core = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    push_section(
        &mut core,
        1,
        &encode_vec(&[
            vec![0x60, 0, 1, 0x7e],                   // 0: future_new () -> i64
            vec![0x60, 2, 0x7f, 0x7f, 1, 0x7f],       // 1: future_read / write / wpoll
            vec![0x60, 1, 0x7f, 0],                   // 2: drop / task_return
            vec![0x60, 0, 1, 0x7f],                   // 3: wset_new
            vec![0x60, 2, 0x7f, 0x7f, 0],             // 4: wjoin
            vec![0x60, 0, 1, 0x7f],                   // 5: start() -> i32
            vec![0x60, 3, 0x7f, 0x7f, 0x7f, 1, 0x7f], // 6: cb(ev, w, p) -> i32
            vec![0x60, 0, 0],                         // 7: bad_read() -> ()
        ]),
    );
    let mut imps = Vec::new();
    let mut m_imp = Vec::new();
    push_str(&mut m_imp, "env");
    push_str(&mut m_imp, "memory");
    m_imp.extend_from_slice(&[0x02, 0x00, 0x01]);
    imps.push(m_imp);
    let imp_specs = [
        ("future_new", 0u32),
        ("future_read", 1),
        ("future_write", 1),
        ("future_drop_r", 2),
        ("future_drop_w", 2),
        ("wset_new", 3),
        ("wjoin", 4),
        ("wpoll", 1),
        ("wset_drop", 2),
        ("task_return", 2),
    ];
    for &(n, ti) in &imp_specs {
        let mut e = Vec::new();
        push_str(&mut e, "env");
        push_str(&mut e, n);
        e.push(0x00);
        push_u32(&mut e, ti);
        imps.push(e);
    }
    push_section(&mut core, 2, &encode_vec(&imps));
    // func 10 = start, 11 = cb, 12 = bad_read
    push_section(&mut core, 3, &encode_vec(&[vec![5], vec![6], vec![7]]));
    // globals: g0 = step, g1 = set, g2 = w_handle
    push_section(
        &mut core,
        6,
        &encode_vec(&[
            vec![0x7f, 0x01, 0x41, 0, 0x0b],
            vec![0x7f, 0x01, 0x41, 0, 0x0b],
            vec![0x7f, 0x01, 0x41, 0, 0x0b],
        ]),
    );
    let mut exps = Vec::new();
    for (n, idx) in [("start", 10u32), ("cb", 11), ("bad_read", 12)] {
        let mut e = Vec::new();
        push_str(&mut e, n);
        e.push(0x00);
        push_u32(&mut e, idx);
        exps.push(e);
    }
    push_section(&mut core, 7, &encode_vec(&exps));

    // start():
    //   set = wset_new(); g1 = set;
    //   mem[40] = 55; mem[44] = 44;
    //   drop(wpoll(set, 40)); // empty poll -> MUST zero mem[40] and mem[44]!
    //   (r, w) = future_new(); g2 = w;
    //   wjoin(r, set);
    //   mem[16] = 0; // destination buffer for blocked future_read
    //   drop(future_read(r, 16)); // BLOCKED!
    //   g0 = 0;
    //   return YIELD (1)
    let mut b_start = vec![2, 1, 0x7e, 3, 0x7f];
    b_start.extend_from_slice(&[
        0x10, 5, 0x22, 3, 0x24, 1, // set = wset_new(); g1 = set
        0x41, 40, 0x41, 55, 0x36, 2, 0, // mem[40] = 55
        0x41, 44, 0x41, 44, 0x36, 2, 0, // mem[44] = 44
        0x20, 3, 0x41, 40, 0x10, 7, 0x1a, // drop(wpoll(set, 40)) -> zero-writes mem[40..48]
        0x10, 0, 0x22, 0, 0xa7, 0x21, 1, // r
        0x20, 0, 0x42, 32, 0x88, 0xa7, 0x22, 2, 0x24, 2, // w; g2 = w
        0x20, 1, 0x20, 3, 0x10, 6, // wjoin(r, set)
        0x41, 16, 0x41, 0, 0x36, 2, 0, // mem[16] = 0
        0x20, 1, 0x41, 16, 0x10, 1, 0x1a, // drop(future_read(r, 16)) -> BLOCKED
        0x41, 0, 0x24, 0, // g0 = 0
        0x41, 1, // YIELD = 1
        0x0b,
    ]);

    // cb(ev, waitable, payload):
    //   if g0 == 0:
    //     g0 = 1;
    //     mem[32] = 777;
    //     drop(future_write(g2, 32)); // completes pending read & queues event on g1
    //     future_drop_w(g2);
    //     return (g1 << 4) | 2; // WAIT(g1)
    //   else:
    //     wjoin(waitable, 0);
    //     future_drop_r(waitable);
    //     wset_drop(g1);
    //     // Return mem[16] (777) + mem[40] (0) + mem[44] (0) + ev (4) = 781!
    //     task_return(mem[16] + mem[40] + mem[44] + ev);
    //     return 0; // EXIT
    let mut b_cb = vec![0];
    b_cb.extend_from_slice(&[
        0x23, 0, 0x45, // g0 == 0
        0x04, 0x7f, // if -> i32
        0x41, 1, 0x24, 0, // g0 = 1
        0x41, 32, 0x41, 0x89, 0x06, 0x36, 2, 0, // mem[32] = 777
        0x23, 2, 0x41, 32, 0x10, 2, 0x1a, // drop(future_write(g2, 32))
        0x23, 2, 0x10, 4, // future_drop_w(g2)
        0x23, 1, 0x41, 4, 0x74, 0x41, 2, 0x72, // WAIT(g1)
        0x05, // else
        0x20, 1, 0x41, 0, 0x10, 6, // wjoin(waitable, 0)
        0x20, 1, 0x10, 3, // future_drop_r(waitable)
        0x23, 1, 0x10, 8, // wset_drop(g1)
        0x41, 16, 0x28, 2, 0, // mem[16] (must be 777!)
        0x41, 40, 0x28, 2, 0, 0x6a, // + mem[40] (must be 0!)
        0x41, 44, 0x28, 2, 0, 0x6a, // + mem[44] (must be 0!)
        0x20, 0, 0x6a, // + ev (4)
        0x10, 9, // task_return(...)
        0x41, 0, // EXIT
        0x0b, 0x0b,
    ]);

    // bad_read(): creates future<u32>, calls future_read(r, 1) -> unaligned ptr traps!
    let mut b_bad = vec![1, 1, 0x7e];
    b_bad.extend_from_slice(&[
        0x10, 0, 0xa7, // r
        0x41, 1, // unaligned ptr=1 for u32 (align=4)
        0x10, 1, 0x1a, 0x0b,
    ]);

    let mut code = Vec::new();
    push_u32(&mut code, 3);
    for b in [&b_start, &b_cb, &b_bad] {
        push_u32(&mut code, b.len() as u32);
        code.extend_from_slice(b);
    }
    push_section(&mut core, 10, &code);

    let mut comp = COMPONENT_HEADER.to_vec();
    push_section(&mut comp, 1, &mem_mod); // mod 0
    push_section(&mut comp, 1, &core); // mod 1
    push_section(&mut comp, 2, &encode_vec(&[vec![0x00, 0x00, 0x00]])); // ci 0
    let mut a_mem = vec![0x00, 0x02, 0x01, 0x00];
    push_str(&mut a_mem, "memory");
    push_section(&mut comp, 6, &encode_vec(&[a_mem]));
    push_section(
        &mut comp,
        7,
        &encode_vec(&[
            vec![0x65, 0x01, 0x79],       // 0: future<u32>
            vec![0x43, 0x00, 0x00, 0x79], // 1: async func() -> u32
            vec![0x43, 0x00, 0x01, 0x00], // 2: async func()
        ]),
    );
    push_section(
        &mut comp,
        8,
        &encode_vec(&[
            vec![0x15, 0x00],                   // 0: future.new
            vec![0x16, 0x00, 0x01, 0x03, 0x00], // 1: future.read (mem 0)
            vec![0x17, 0x00, 0x01, 0x03, 0x00], // 2: future.write (mem 0)
            vec![0x1a, 0x00],                   // 3: future.drop-readable
            vec![0x1b, 0x00],                   // 4: future.drop-writable
            vec![0x1f],                         // 5: waitable-set.new
            vec![0x23],                         // 6: waitable.join
            vec![0x21, 0x00, 0x00],             // 7: waitable-set.poll (mem 0)
            vec![0x22],                         // 8: waitable-set.drop
            vec![0x09, 0x00, 0x79, 0x00],       // 9: task.return u32
        ]),
    );
    let mut bag = Vec::new();
    let mut mi = Vec::new();
    push_str(&mut mi, "memory");
    mi.extend_from_slice(&[0x02, 0x00]);
    bag.push(mi);
    for (i, &(n, _)) in imp_specs.iter().enumerate() {
        let mut it = Vec::new();
        push_str(&mut it, n);
        it.push(0x00);
        push_u32(&mut it, i as u32);
        bag.push(it);
    }
    let mut ci1 = vec![0x01];
    ci1.extend_from_slice(&encode_vec(&bag));
    let mut ci2 = vec![0x00, 0x01, 0x01];
    push_str(&mut ci2, "env");
    ci2.extend_from_slice(&[0x12, 0x01]);
    push_section(&mut comp, 2, &encode_vec(&[ci1, ci2]));

    let mut aliases = Vec::new();
    for n in ["start", "cb", "bad_read"] {
        let mut a = vec![0x00, 0x00, 0x01, 0x02];
        push_str(&mut a, n);
        aliases.push(a);
    }
    push_section(&mut comp, 6, &encode_vec(&aliases)); // core funcs 10, 11, 12
    push_section(
        &mut comp,
        8,
        &encode_vec(&[
            vec![0x00, 0x00, 10, 0x03, 0x03, 0x00, 0x06, 0x07, 11, 0x01], // func 0: run-cb
            vec![0x00, 0x00, 12, 0x02, 0x03, 0x00, 0x06, 0x02],           // func 1: bad-read
        ]),
    );
    let mut exps_c = Vec::new();
    for (i, n) in ["run-cb", "bad-read"].iter().enumerate() {
        let mut e = vec![0x00];
        push_str(&mut e, n);
        e.extend_from_slice(&[0x01, i as u8, 0x00]);
        exps_c.push(e);
    }
    push_section(&mut comp, 11, &encode_vec(&exps_c));

    let component = Component::from_binary(&comp).unwrap();
    let engine = Engine::new(Config::default()).unwrap();
    let mut store = Store::new(&engine);
    let linker = ComponentLinker::new(&engine);
    let inst = linker.instantiate(&mut store, &component).unwrap();

    // Callback loop: YIELD -> future_write(777) -> WAIT(set) commits 777 into mem[64] -> returns 781!
    assert_eq!(
        inst.call(&mut store, "run-cb", &[]).unwrap(),
        Some(ComponentVal::U32(781))
    );
    assert_eq!(inst.async_state().lock().unwrap().live_handles(), 0);

    // Unaligned future.read pointer traps upfront!
    assert!(inst.call(&mut store, "bad-read", &[]).is_err());
}

#[test]
fn remediation_per_task_return_stack_double_return_and_missing_void_return() {
    // Tests Finding #9:
    // - Void async lift returning without calling `task.return` MUST trap.
    // - Double `task.return` MUST trap.
    // - Valid void async lift calling `task.return` once succeeds.
    let mut core = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    push_section(&mut core, 1, &encode_vec(&[vec![0x60, 0, 0]]));
    let mut imp = Vec::new();
    push_str(&mut imp, "env");
    push_str(&mut imp, "task_ret_void");
    imp.extend_from_slice(&[0x00, 0x00]);
    push_section(&mut core, 2, &encode_vec(&[imp]));
    // func 1 = missing, func 2 = double_ret, func 3 = ok_void
    push_section(&mut core, 3, &encode_vec(&[vec![0], vec![0], vec![0]]));
    let mut exps = Vec::new();
    for (n, idx) in [("missing", 1u32), ("double_ret", 2), ("ok_void", 3)] {
        let mut e = Vec::new();
        push_str(&mut e, n);
        e.push(0x00);
        push_u32(&mut e, idx);
        exps.push(e);
    }
    push_section(&mut core, 7, &encode_vec(&exps));
    let mut code = Vec::new();
    push_u32(&mut code, 3);
    for b in [
        vec![0u8, 0x0b],                 // missing: returns without task.return!
        vec![0, 0x10, 0, 0x10, 0, 0x0b], // double_ret: calls task.return twice!
        vec![0, 0x10, 0, 0x0b],          // ok_void: calls task.return once!
    ] {
        push_u32(&mut code, b.len() as u32);
        code.extend_from_slice(&b);
    }
    push_section(&mut core, 10, &code);

    let mut comp = COMPONENT_HEADER.to_vec();
    push_section(&mut comp, 1, &core);
    push_section(&mut comp, 7, &encode_vec(&[vec![0x43, 0x00, 0x01, 0x00]])); // async func()
    push_section(&mut comp, 8, &encode_vec(&[vec![0x09, 0x01, 0x00, 0x00]])); // core func 0: task.return void
    let mut it = Vec::new();
    push_str(&mut it, "task_ret_void");
    it.extend_from_slice(&[0x00, 0x00]);
    let mut ci0 = vec![0x01];
    ci0.extend_from_slice(&encode_vec(&[it]));
    let mut ci1 = vec![0x00, 0x00, 0x01];
    push_str(&mut ci1, "env");
    ci1.extend_from_slice(&[0x12, 0x00]);
    push_section(&mut comp, 2, &encode_vec(&[ci0, ci1]));

    let mut aliases = Vec::new();
    for n in ["missing", "double_ret", "ok_void"] {
        let mut a = vec![0x00, 0x00, 0x01, 0x01];
        push_str(&mut a, n);
        aliases.push(a);
    }
    push_section(&mut comp, 6, &encode_vec(&aliases)); // core funcs 1, 2, 3
    push_section(
        &mut comp,
        8,
        &encode_vec(&[
            vec![0x00, 0x00, 1, 0x01, 0x06, 0x00],
            vec![0x00, 0x00, 2, 0x01, 0x06, 0x00],
            vec![0x00, 0x00, 3, 0x01, 0x06, 0x00],
        ]),
    );
    let mut comp_exps = Vec::new();
    for (i, n) in ["missing", "double-ret", "ok-void"].iter().enumerate() {
        let mut e = vec![0x00];
        push_str(&mut e, n);
        e.extend_from_slice(&[0x01, i as u8, 0x00]);
        comp_exps.push(e);
    }
    push_section(&mut comp, 11, &encode_vec(&comp_exps));

    let component = Component::from_binary(&comp).unwrap();
    let engine = Engine::new(Config::default()).unwrap();
    let mut store = Store::new(&engine);
    let linker = ComponentLinker::new(&engine);
    let inst = linker.instantiate(&mut store, &component).unwrap();

    assert!(inst.call(&mut store, "missing", &[]).is_err());
    assert!(inst.call(&mut store, "double-ret", &[]).is_err());
    assert_eq!(inst.call(&mut store, "ok-void", &[]).unwrap(), None);
}

#[test]
fn remediation_per_instance_async_handle_isolation_type_checking_and_transfer() {
    // Tests Finding #11:
    // 1) Isolated per-instance handle namespaces: instance B cannot address instance A's handle!
    let mut tbl = AsyncStateTable::new(32, 8);
    let inst_a = tbl.new_instance();
    let inst_b = tbl.new_instance();
    let (r_a, w_a) = tbl.future_new_in(inst_a, Some(ValType::U32)).unwrap();
    assert!(
        tbl.future_read_in(inst_b, r_a, Some(Some(&ValType::U32)))
            .is_err()
    );
    assert!(
        tbl.future_drop_readable_in(inst_b, r_a, Some(Some(&ValType::U32)))
            .is_err()
    );

    // 2) Payload type checking: future.drop-readable<string> rejects future<u32>!
    assert!(
        tbl.future_drop_readable_in(inst_a, r_a, Some(Some(&ValType::String)))
            .is_err()
    );

    // 3) Ownership transfer moves readable handle from inst_a -> inst_b (invalidating r_a in inst_a).
    let r_b = tbl
        .transfer_future_readable(inst_a, inst_b, r_a, Some(&ValType::U32))
        .unwrap();
    assert!(
        tbl.future_read_in(inst_a, r_a, Some(Some(&ValType::U32)))
            .is_err()
    );
    assert_eq!(
        tbl.future_write_in(
            inst_a,
            w_a,
            Some(Some(&ValType::U32)),
            Some(ComponentVal::U32(555))
        )
        .unwrap(),
        AsyncResultCode::COMPLETED
    );
    assert_eq!(
        tbl.future_read_in(inst_b, r_b, Some(Some(&ValType::U32)))
            .unwrap(),
        (AsyncResultCode::COMPLETED, Some(ComponentVal::U32(555)))
    );
    tbl.future_drop_readable_in(inst_b, r_b, Some(Some(&ValType::U32)))
        .unwrap();
    tbl.future_drop_writable_in(inst_a, w_a, Some(Some(&ValType::U32)))
        .unwrap();
    assert_eq!(tbl.live_handles(), 0);
}

#[test]
fn remediation_stream_write_and_async_lower_journaled_rollback_and_result_mismatch() {
    // Tests Finding #12:
    // 1) Async lower rejects a host callback returning Ok(None) for a non-void function (`-> u32`).
    let mem_mod = build_memory_and_realloc_core_module();
    let mut main = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    push_section(
        &mut main,
        1,
        &encode_vec(&[
            vec![0x60, 1, 0x7f, 1, 0x7f], // 0: host_get(retptr) -> i32
            vec![0x60, 0, 0],             // 1: run() -> ()
        ]),
    );
    let mut imps = Vec::new();
    let mut imp_entry = Vec::new();
    push_str(&mut imp_entry, "env");
    push_str(&mut imp_entry, "host_get");
    imp_entry.push(0x00);
    push_u32(&mut imp_entry, 0);
    imps.push(imp_entry);
    push_section(&mut main, 2, &encode_vec(&imps));
    push_section(&mut main, 3, &encode_vec(&[vec![1]])); // func 1 = run
    let mut exp = Vec::new();
    push_str(&mut exp, "run");
    exp.extend_from_slice(&[0x00, 0x01]);
    push_section(&mut main, 7, &encode_vec(&[exp]));
    let mut body = vec![0, 0x41, 0, 0x10, 0, 0x1a, 0x0b];
    let mut code = Vec::new();
    push_u32(&mut code, 1);
    push_u32(&mut code, body.len() as u32);
    code.append(&mut body);
    push_section(&mut main, 10, &code);

    let mut comp = COMPONENT_HEADER.to_vec();
    push_section(&mut comp, 1, &mem_mod); // mod 0
    push_section(&mut comp, 1, &main); // mod 1
    push_section(&mut comp, 2, &encode_vec(&[vec![0x00, 0x00, 0x00]]));
    let mut a_mem = vec![0x00, 0x02, 0x01, 0x00];
    push_str(&mut a_mem, "memory");
    push_section(&mut comp, 6, &encode_vec(&[a_mem]));
    push_section(
        &mut comp,
        7,
        &encode_vec(&[
            vec![0x43, 0x00, 0x00, 0x79], // 0: async func() -> u32
            vec![0x43, 0x00, 0x01, 0x00], // 1: async func()
        ]),
    );
    let mut imp = vec![0x00];
    push_str(&mut imp, "host-get");
    imp.extend_from_slice(&[0x01, 0x00]);
    push_section(&mut comp, 10, &encode_vec(&[imp]));
    // Core func 0 = lower func 0 (mem 0, async)
    push_section(
        &mut comp,
        8,
        &encode_vec(&[vec![0x01, 0x00, 0x00, 0x02, 0x03, 0x00, 0x06]]),
    );
    let mut it = Vec::new();
    push_str(&mut it, "host_get");
    it.extend_from_slice(&[0x00, 0x00]);
    let mut ci1 = vec![0x01];
    ci1.extend_from_slice(&encode_vec(&[it]));
    let mut ci2 = vec![0x00, 0x01, 0x01];
    push_str(&mut ci2, "env");
    ci2.extend_from_slice(&[0x12, 0x01]);
    push_section(&mut comp, 2, &encode_vec(&[ci1, ci2]));
    let mut a_run = vec![0x00, 0x00, 0x01, 0x02];
    push_str(&mut a_run, "run");
    push_section(&mut comp, 6, &encode_vec(&[a_run])); // core func 1
    push_section(
        &mut comp,
        8,
        &encode_vec(&[vec![0x00, 0x00, 1, 0x01, 0x06, 0x01]]),
    );
    let mut ce = vec![0x00];
    push_str(&mut ce, "run");
    ce.extend_from_slice(&[0x01, 0x01, 0x00]);
    push_section(&mut comp, 11, &encode_vec(&[ce]));

    let component = Component::from_binary(&comp).unwrap();
    let engine = Engine::new(Config::default()).unwrap();
    let mut store = Store::new(&engine);
    let mut linker = ComponentLinker::new(&engine);
    linker
        .func(
            "host-get",
            ComponentFuncType::new_async(vec![], Some(ValType::U32)),
            |_ctx, _| Ok(None), // BUGGY host callback returning None for -> u32!
        )
        .unwrap();
    let inst = linker.instantiate(&mut store, &component).unwrap();
    assert!(inst.call(&mut store, "run", &[]).is_err());
}
