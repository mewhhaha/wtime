use wtime_runtime::{
    Config, Engine, ErrorContext, ErrorKind, ExecutionPolicy, External, Linker, Store, TrapCode,
    TypedCaller, TypedFunc, TypedStore, V128, WasmParams, WasmResults, WasmTy,
};

fn leb(out: &mut Vec<u8>, mut n: usize) {
    loop {
        let b = (n & 0x7f) as u8;
        n >>= 7;
        if n == 0 {
            out.push(b);
            break;
        }
        out.push(b | 0x80);
    }
}

fn sec(out: &mut Vec<u8>, id: u8, payload: &[u8]) {
    out.push(id);
    leb(out, payload.len());
    out.extend_from_slice(payload);
}

#[test]
fn external_consumer_typed_func_multi_value_and_host_imports() {
    // Module imports `host.scale(i32, i64) -> (i64, i32)` and exports
    // `calc(i32, i64) -> (i64, i32)` plus `id8` with 8 params and 8 results.
    let mut wasm = b"\0asm\x01\0\0\0".to_vec();
    let ty0 = [0x60, 2, 0x7f, 0x7e, 2, 0x7e, 0x7f];
    let ty1 = [
        0x60, 8, 0x7f, 0x7f, 0x7e, 0x7e, 0x7d, 0x7c, 0x7b, 0x7f, 8, 0x7f, 0x7f, 0x7e, 0x7e, 0x7d,
        0x7c, 0x7b, 0x7f,
    ];
    let mut types = vec![2];
    types.extend_from_slice(&ty0);
    types.extend_from_slice(&ty1);
    sec(&mut wasm, 1, &types);
    sec(
        &mut wasm,
        2,
        &[
            1, 4, b'h', b'o', b's', b't', 5, b's', b'c', b'a', b'l', b'e', 0, 0,
        ],
    );
    sec(&mut wasm, 3, &[2, 0, 1]);
    sec(
        &mut wasm,
        7,
        &[
            2, 4, b'c', b'a', b'l', b'c', 0, 1, 3, b'i', b'd', b'8', 0, 2,
        ],
    );
    let b_calc = [0, 0x20, 0, 0x20, 1, 0x10, 0, 0x0b];
    let b_id8 = [
        0, 0x20, 0, 0x20, 1, 0x20, 2, 0x20, 3, 0x20, 4, 0x20, 5, 0x20, 6, 0x20, 7, 0x0b,
    ];
    let mut code = vec![2];
    for body in [&b_calc[..], &b_id8[..]] {
        leb(&mut code, body.len());
        code.extend_from_slice(body);
    }
    sec(&mut wasm, 10, &code);

    let engine = Engine::new(Config::default()).unwrap();
    let module = engine.compile(&wasm).unwrap();
    let mut store = Store::new(&engine);
    let mut linker = Linker::new(&engine);

    let host_fn = store
        .register_typed_host_func(&mut linker, "host", "scale", |(a, b): (i32, i64)| {
            Ok((b * i64::from(a), a + 1))
        })
        .unwrap();
    let host_typed: TypedFunc<(i32, i64), (i64, i32)> = store.typed_func(host_fn).unwrap();
    assert_eq!(host_typed.call(&mut store, (3, 10)).unwrap(), (30, 4));

    let instance = linker.instantiate(&mut store, &module).unwrap();
    let calc = store
        .exported_typed_func::<(i32, i64), (i64, i32)>(instance, "calc")
        .unwrap();
    assert_eq!(calc.call(&mut store, (6, 7)).unwrap(), (42, 7));

    let id8 = instance
        .typed_func::<
            (i32, u32, i64, u64, f32, f64, V128, i32),
            (i32, u32, i64, u64, f32, f64, V128, i32),
        >(&store, "id8")
        .unwrap();
    let lane = V128::from_u128(0xdead_beef_cafe_babe_0123_4567_89ab_cdef);
    let input = (-5, 99u32, -1234i64, 9876u64, 1.5f32, -2.25f64, lane, 77);
    assert_eq!(id8.call(&mut store, input).unwrap(), input);

    // Trait metadata sanity checks
    assert_eq!(<() as WasmParams>::ARITY, 0);
    assert_eq!(<() as WasmResults>::ARITY, 0);
    assert_eq!(<V128 as WasmTy>::VAL_TYPE, wtime_runtime::ValType::V128);
}

#[test]
fn external_consumer_typed_store_with_memory_and_caller() {
    // Module has 1-page memory with "hello" at offset 0, imports `env.log(i32, i32) -> i32`,
    // exports `memory` and `greet() -> i32`.
    let mut wasm = b"\0asm\x01\0\0\0".to_vec();
    sec(
        &mut wasm,
        1,
        &[2, 0x60, 2, 0x7f, 0x7f, 1, 0x7f, 0x60, 0, 1, 0x7f],
    );
    sec(
        &mut wasm,
        2,
        &[1, 3, b'e', b'n', b'v', 3, b'l', b'o', b'g', 0, 0],
    );
    sec(&mut wasm, 3, &[1, 1]);
    sec(&mut wasm, 5, &[1, 0, 1]);
    sec(
        &mut wasm,
        7,
        &[
            2, 6, b'm', b'e', b'm', b'o', b'r', b'y', 2, 0, 5, b'g', b'r', b'e', b'e', b't', 0, 1,
        ],
    );
    let body = [0, 0x41, 0, 0x41, 5, 0x10, 0, 0x0b];
    let mut code = vec![1];
    leb(&mut code, body.len());
    code.extend_from_slice(&body);
    sec(&mut wasm, 10, &code);
    // Active data segment: mem 0, offset 0, "hello"
    sec(
        &mut wasm,
        11,
        &[1, 0, 0x41, 0, 0x0b, 5, b'h', b'e', b'l', b'l', b'o'],
    );

    #[derive(Default)]
    struct LogState {
        memory: Option<wtime_runtime::Memory>,
        messages: Vec<String>,
    }

    let engine = Engine::new(Config::default()).unwrap();
    let module = engine.compile(&wasm).unwrap();
    let mut store = TypedStore::new(&engine, LogState::default());
    let mut linker = Linker::new(&engine);

    store
        .define_host_func_with_caller(
            &mut linker,
            "env",
            "log",
            |caller: &mut TypedCaller<'_, LogState>, (ptr, len): (u32, u32)| {
                let mem = caller.data().memory.ok_or_else(|| {
                    wtime_runtime::Error::new(ErrorKind::Host, "memory not bound")
                })?;
                let bytes = caller
                    .store_ref()
                    .read_memory(mem, u64::from(ptr), len as usize)?;
                let msg = String::from_utf8(bytes)
                    .map_err(|_| wtime_runtime::Error::new(ErrorKind::Host, "invalid utf8"))?;
                caller.data_mut().messages.push(msg);
                Ok(len as i32)
            },
        )
        .unwrap();

    let instance = linker.instantiate(&mut store, &module).unwrap();
    let External::Memory(mem) = instance.export(&store, "memory").unwrap() else {
        panic!("expected exported memory");
    };
    store.data_mut().memory = Some(mem);

    let greet = store
        .exported_typed_func::<(), i32>(instance, "greet")
        .unwrap();
    assert_eq!(greet.call(&mut store, ()).unwrap(), 5);
    assert_eq!(store.data().messages, vec!["hello"]);

    let (_raw_store, state) = store.into_inner();
    assert_eq!(state.messages, vec!["hello"]);
}

#[test]
fn non_exhaustive_enums_match_cleanly_with_wildcard() {
    let code = TrapCode::Unreachable;
    let label = match code {
        TrapCode::Unreachable => "unreachable",
        _ => "other",
    };
    assert_eq!(label, "unreachable");

    let ctx = ErrorContext::Function(0);
    let ctx_label = match ctx {
        ErrorContext::Function(idx) => idx,
        _ => u32::MAX,
    };
    assert_eq!(ctx_label, 0);

    let policy = ExecutionPolicy::Decoded;
    let policy_name = match policy {
        ExecutionPolicy::Decoded => "decoded",
        ExecutionPolicy::Portable => "portable",
        _ => "other",
    };
    assert_eq!(policy_name, "decoded");
}
