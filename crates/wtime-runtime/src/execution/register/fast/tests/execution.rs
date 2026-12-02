use super::*;

fn build_ecs_f64_wasm() -> Vec<u8> {
    fn push_f64(out: &mut Vec<u8>, v: f64) {
        out.push(0x44);
        out.extend_from_slice(&v.to_le_bytes());
    }
    // export "prepare"(i32)->() and "run"(i32)->i64
    let types = vec![
        2, 0x60, 1, 0x7f, 0, // 0: (i32)->()
        0x60, 1, 0x7f, 1, 0x7e, // 1: (i32)->i64
    ];
    let funcs = vec![2, 0, 1];
    let mem = vec![1, 0x01, 4, 8];
    let mut exps = vec![3];
    for (name, kind, idx) in [("memory", 2u8, 0u32), ("prepare", 0, 0), ("run", 0, 1)] {
        leb_u32(&mut exps, name.len() as u32);
        exps.extend_from_slice(name.as_bytes());
        exps.push(kind);
        leb_u32(&mut exps, idx);
    }
    // prepare(n): locals 1:i32(i), 2:i32(off)
    let mut bp = Vec::new();
    bp.extend_from_slice(&[0x03, 0x40]); // loop
    bp.extend_from_slice(&[0x20, 1, 0x41, 5, 0x74, 0x22, 2]); // off = i << 5
    bp.extend_from_slice(&[0x20, 1, 0xb7]); // f64(i)
    push_f64(&mut bp, 0.25);
    bp.extend_from_slice(&[0xa2, 0x39, 3, 0]); // mem[off+0] = i*0.25
    bp.extend_from_slice(&[0x20, 2, 0x20, 1, 0xb7]);
    push_f64(&mut bp, -0.125);
    bp.extend_from_slice(&[0xa2, 0x39, 3, 8]); // mem[off+8]
    bp.extend_from_slice(&[0x20, 2]);
    push_f64(&mut bp, 0.5);
    bp.extend_from_slice(&[0x39, 3, 16]); // vx
    bp.extend_from_slice(&[0x20, 2]);
    push_f64(&mut bp, -0.25);
    bp.extend_from_slice(&[0x39, 3, 24]); // vy
    bp.extend_from_slice(&[
        0x20, 1, 0x41, 1, 0x6a, 0x22, 1, 0x20, 0, 0x49, 0x0d, 0, 0x0b,
    ]);

    // run(n): locals 1:i32(i), 2:i32(off), 3:f64(acc0), 4:f64(acc1)
    let mut br = Vec::new();
    br.extend_from_slice(&[0x03, 0x40]);
    br.extend_from_slice(&[0x20, 1, 0x41, 5, 0x74, 0x22, 2]); // off = i << 5
    // nx = min(max(x + vx*0.5, -10.0), 10.0)
    br.extend_from_slice(&[0x20, 2, 0x2b, 3, 0, 0x20, 2, 0x2b, 3, 16]);
    push_f64(&mut br, 0.5);
    br.extend_from_slice(&[0xa2, 0xa0]);
    push_f64(&mut br, -10.0);
    br.push(0xa5);
    push_f64(&mut br, 10.0);
    br.push(0xa4);
    br.extend_from_slice(&[0x39, 3, 0]);
    // ny = min(max(y + vy*0.5, -10.0), 10.0)
    br.extend_from_slice(&[0x20, 2, 0x20, 2, 0x2b, 3, 8, 0x20, 2, 0x2b, 3, 24]);
    push_f64(&mut br, 0.5);
    br.extend_from_slice(&[0xa2, 0xa0]);
    push_f64(&mut br, -10.0);
    br.push(0xa5);
    push_f64(&mut br, 10.0);
    br.push(0xa4);
    br.extend_from_slice(&[0x39, 3, 8]);
    // acc0 += mem[off+0]; acc1 += mem[off+8]
    br.extend_from_slice(&[0x20, 3, 0x20, 2, 0x2b, 3, 0, 0xa0, 0x21, 3]);
    br.extend_from_slice(&[0x20, 4, 0x20, 2, 0x2b, 3, 8, 0xa0, 0x21, 4]);
    br.extend_from_slice(&[
        0x20, 1, 0x41, 1, 0x6a, 0x22, 1, 0x20, 0, 0x49, 0x0d, 0, 0x0b,
    ]);
    br.extend_from_slice(&[0x20, 3, 0x20, 4, 0xa0, 0xbd]);

    let mut code = vec![2];
    code.extend_from_slice(&body(&[(2, 0x7f)], &bp));
    code.extend_from_slice(&body(&[(2, 0x7f), (2, 0x7c)], &br));
    wasm_mod(&[
        sec(1, &types),
        sec(3, &funcs),
        sec(5, &mem),
        sec(7, &exps),
        sec(10, &code),
    ])
}

#[test]
fn fast_register_exact_fuel_prefix_traps_calls_memory64_and_cancellation() {
    // Module with:
    // - f0: helper(x: i32) -> i32 { x * 3 + 1 } (called via direct register call)
    // - f1: stores_and_calls(n: i32) -> i32 (writes 3 memory words + calls helper + loop + div)
    // - f2: rec(n: i32) -> i32 (recursive call to test max_call_depth)
    // - f3: call_host(x: i32) -> i32 (calls helper, then calls imported host func -> bail mid-stack!)
    let mut imp = vec![1];
    for s in ["env", "bump"] {
        leb_u32(&mut imp, s.len() as u32);
        imp.extend_from_slice(s.as_bytes());
    }
    imp.extend_from_slice(&[0x00, 0]); // func type 0: (i32)->i32

    let types = vec![
        2, 0x60, 1, 0x7f, 1, 0x7f, // 0: (i32)->i32
        0x60, 2, 0x7f, 0x7f, 2, 0x7f, 0x7f, // 1: (i32, i32) -> (i32, i32)
    ];
    let funcs = vec![5, 0, 0, 0, 0, 1];
    let mem = vec![1, 0x01, 1, 2];
    let mut exps = vec![6];
    for (name, kind, idx) in [
        ("memory", 2u8, 0u32),
        ("helper", 0, 1),
        ("stores_and_calls", 0, 2),
        ("rec", 0, 3),
        ("call_host", 0, 4),
        ("swap_mv", 0, 5),
    ] {
        leb_u32(&mut exps, name.len() as u32);
        exps.extend_from_slice(name.as_bytes());
        exps.push(kind);
        leb_u32(&mut exps, idx);
    }

    // f1 (idx 1): helper(x) = x*3 + 1
    let b1 = vec![0x20, 0, 0x41, 3, 0x6c, 0x41, 1, 0x6a];
    // f2 (idx 2): stores_and_calls(d):
    //   mem[0] = helper(5); mem[4] = 100 / d; mem[8] = helper(9); return mem[0] + mem[4] + mem[8]
    let b2 = vec![
        0x41, 0, 0x41, 5, 0x10, 1, 0x36, 2, 0, // store mem[0] = 16
        0x41, 4, 0x41, 0xe4, 0x00, 0x20, 0, 0x6d, 0x36, 2, 0, // store mem[4] = 100 / d
        0x41, 8, 0x41, 9, 0x10, 1, 0x36, 2, 0, // store mem[8] = 28
        0x41, 0, 0x28, 2, 0, 0x41, 4, 0x28, 2, 0, 0x6a, 0x41, 8, 0x28, 2, 0, 0x6a,
    ];
    // f3 (idx 3): rec(n) = if n == 0 { 1 } else { rec(n - 1) + 1 }
    let b3 = vec![
        0x20, 0, 0x45, 0x04, 0x7f, 0x41, 1, 0x05, 0x20, 0, 0x41, 1, 0x6b, 0x10, 3, 0x41, 1, 0x6a,
        0x0b,
    ];
    // f4 (idx 4): call_host(x) = helper(bump(helper(x)))
    let b4 = vec![0x20, 0, 0x10, 1, 0x10, 0, 0x10, 1];
    // f5 (idx 5): swap_mv(a, b) -> (b+1, a+2) via multivalue block + br_if
    let b5_full = vec![
        0x20, 0, 0x20, 1, // push block params (a, b)
        0x02, 1, // block (i32, i32) -> (i32, i32)
        0x1a, 0x1a, // drop block params
        0x20, 1, 0x41, 1, 0x6a, 0x20, 0, 0x41, 2, 0x6a, 0x41, 1, 0x0d, 0, 0x1a, 0x1a, 0x41, 0,
        0x41, 0, 0x0b,
    ];

    let mut code = vec![5];
    code.extend_from_slice(&body(&[], &b1));
    code.extend_from_slice(&body(&[], &b2));
    code.extend_from_slice(&body(&[], &b3));
    code.extend_from_slice(&body(&[], &b4));
    code.extend_from_slice(&body(&[], &b5_full));

    let wasm = wasm_mod(&[
        sec(1, &types),
        sec(2, &imp),
        sec(3, &funcs),
        sec(5, &mem),
        sec(7, &exps),
        sec(10, &code),
    ]);

    let run_case = |policy: ExecutionPolicy, fuel: Option<u64>, call_depth: usize| {
        let mut cfg = Config::default();
        cfg.limits.fuel = fuel;
        cfg.limits.max_call_depth = call_depth;
        let engine = Engine::with_execution_policy(cfg, policy).unwrap();
        let module = engine.compile(&wasm).unwrap();
        if policy == ExecutionPolicy::Register {
            for b in 0..5 {
                assert!(is_admitted(&module, b), "body {b} must be admitted");
            }
        }
        let mut store = Store::new(&engine);
        let mut linker = Linker::new(&engine);
        let host_fn = store
            .create_host_func(
                crate::FuncType {
                    params: vec![ValType::I32],
                    results: vec![ValType::I32],
                },
                |args| {
                    let Value::I32(v) = args[0] else { panic!() };
                    Ok(vec![Value::I32(v + 10)])
                },
            )
            .unwrap();
        linker
            .define("env", "bump", External::Func(host_fn))
            .unwrap();
        let inst = linker.instantiate(&mut store, &module).unwrap();
        (store, inst)
    };

    // 1. Exact fuel prefix sweep (fuel = 0..=55): results AND memory bytes must match Decoded bit-for-bit!
    for fuel in 0..=55u64 {
        let (mut sd, id) = run_case(ExecutionPolicy::Decoded, Some(fuel), 64);
        let (mut sr, ir) = run_case(ExecutionPolicy::Register, Some(fuel), 64);
        let External::Func(fd) = id.export(&sd, "stores_and_calls").unwrap() else {
            panic!()
        };
        let External::Func(fr) = ir.export(&sr, "stores_and_calls").unwrap() else {
            panic!()
        };
        let External::Memory(md) = id.export(&sd, "memory").unwrap() else {
            panic!()
        };
        let External::Memory(mr) = ir.export(&sr, "memory").unwrap() else {
            panic!()
        };
        let od = sd.invoke(fd, &[Value::I32(4)]);
        let or = sr.invoke(fr, &[Value::I32(4)]);
        match (&od, &or) {
            (Ok(a), Ok(b)) => assert_eq!(a, b, "fuel={fuel} result mismatch"),
            (Err(a), Err(b)) => {
                assert_eq!((a.kind, &a.message), (b.kind, &b.message), "fuel={fuel}")
            }
            _ => panic!("fuel={fuel}: Decoded={od:?} != Register={or:?}"),
        }
        assert_eq!(
            sd.read_memory(md, 0, 16).unwrap(),
            sr.read_memory(mr, 0, 16).unwrap(),
            "fuel={fuel} memory prefix mismatch"
        );
        assert_eq!(
            sd.current_fuel, sr.current_fuel,
            "fuel={fuel} remaining mismatch"
        );
    }

    // 2. Mid-block trap (div by zero) must leave exact earlier store AND exact remaining fuel!
    {
        let (mut sd, id) = run_case(ExecutionPolicy::Decoded, Some(100), 64);
        let (mut sr, ir) = run_case(ExecutionPolicy::Register, Some(100), 64);
        let External::Func(fd) = id.export(&sd, "stores_and_calls").unwrap() else {
            panic!()
        };
        let External::Func(fr) = ir.export(&sr, "stores_and_calls").unwrap() else {
            panic!()
        };
        let External::Memory(md) = id.export(&sd, "memory").unwrap() else {
            panic!()
        };
        let External::Memory(mr) = ir.export(&sr, "memory").unwrap() else {
            panic!()
        };
        let ed = sd.invoke(fd, &[Value::I32(0)]).unwrap_err();
        let er = sr.invoke(fr, &[Value::I32(0)]).unwrap_err();
        assert_eq!((ed.kind, ed.message), (er.kind, er.message));
        assert_eq!(
            sd.read_memory(md, 0, 16).unwrap(),
            sr.read_memory(mr, 0, 16).unwrap()
        );
        assert_eq!(sd.current_fuel, sr.current_fuel);
    }

    // 3. Direct recursion + call depth exhaustion + host bail + multivalue block!
    for n in [0, 5, 12, 20] {
        let (mut sd, id) = run_case(ExecutionPolicy::Decoded, Some(500), 10);
        let (mut sr, ir) = run_case(ExecutionPolicy::Register, Some(500), 10);
        let External::Func(fd) = id.export(&sd, "rec").unwrap() else {
            panic!()
        };
        let External::Func(fr) = ir.export(&sr, "rec").unwrap() else {
            panic!()
        };
        let od = sd.invoke(fd, &[Value::I32(n)]);
        let or = sr.invoke(fr, &[Value::I32(n)]);
        match (&od, &or) {
            (Ok(a), Ok(b)) => assert_eq!(a, b),
            (Err(a), Err(b)) => assert_eq!((a.kind, &a.message), (b.kind, &b.message)),
            _ => panic!("rec({n}): {od:?} vs {or:?}"),
        }
        assert_eq!(sd.current_fuel, sr.current_fuel, "rec({n}) fuel mismatch");
    }
    {
        let (mut sd, id) = run_case(ExecutionPolicy::Decoded, Some(100), 64);
        let (mut sr, ir) = run_case(ExecutionPolicy::Register, Some(100), 64);
        let External::Func(fd) = id.export(&sd, "call_host").unwrap() else {
            panic!()
        };
        let External::Func(fr) = ir.export(&sr, "call_host").unwrap() else {
            panic!()
        };
        assert_eq!(
            sd.invoke(fd, &[Value::I32(7)]).unwrap(),
            sr.invoke(fr, &[Value::I32(7)]).unwrap()
        );
        assert_eq!(sd.current_fuel, sr.current_fuel);

        let External::Func(mvd) = id.export(&sd, "swap_mv").unwrap() else {
            panic!()
        };
        let External::Func(mvr) = ir.export(&sr, "swap_mv").unwrap() else {
            panic!()
        };
        assert_eq!(
            sd.invoke(mvd, &[Value::I32(10), Value::I32(20)]).unwrap(),
            sr.invoke(mvr, &[Value::I32(10), Value::I32(20)]).unwrap()
        );
    }

    // 4. Cancellation stops an infinite/long loop cleanly!
    {
        let (mut sr, ir) = run_case(ExecutionPolicy::Register, None, 64);
        sr.cancellation_token().cancel();
        let External::Func(fr) = ir.export(&sr, "stores_and_calls").unwrap() else {
            panic!()
        };
        let e = sr.invoke(fr, &[Value::I32(4)]).unwrap_err();
        assert_eq!(
            (e.kind, e.message.as_str()),
            (ErrorKind::ResourceLimit, "execution cancelled")
        );
    }

    // 5. Memory64 parity!
    {
        let m64 = wasm_mod(&[
            sec(1, &[1, 0x60, 1, 0x7e, 1, 0x7e]),
            sec(3, &[1, 0]),
            sec(5, &[1, 0x05, 1, 2]),
            sec(7, &[1, 3, b'r', b'u', b'n', 0, 0]),
            sec(
                10,
                &[1].into_iter()
                    .chain(body(
                        &[],
                        &[
                            0x42, 16, 0x20, 0, 0x37, 3, 0, // i64.store(16, x)
                            0x42, 16, 0x29, 3, 0, 0x42, 7, 0x7c, // i64.load(16) + 7
                        ],
                    ))
                    .collect::<Vec<_>>(),
            ),
        ]);
        let cfg = Config {
            features: FeatureSet::all_phase3_core(),
            ..Config::default()
        };
        let ed = Engine::with_execution_policy(cfg.clone(), ExecutionPolicy::Decoded).unwrap();
        let er = Engine::with_execution_policy(cfg, ExecutionPolicy::Register).unwrap();
        let md = ed.compile(&m64).unwrap();
        let mr = er.compile(&m64).unwrap();
        assert!(is_admitted(&mr, 0));
        let mut sd = Store::new(&ed);
        let mut sr = Store::new(&er);
        let id = Linker::new(&ed).instantiate(&mut sd, &md).unwrap();
        let ir = Linker::new(&er).instantiate(&mut sr, &mr).unwrap();
        let External::Func(fd) = id.export(&sd, "run").unwrap() else {
            panic!()
        };
        let External::Func(fr) = ir.export(&sr, "run").unwrap() else {
            panic!()
        };
        assert_eq!(
            sd.invoke(fd, &[Value::I64(42)]).unwrap(),
            sr.invoke(fr, &[Value::I64(42)]).unwrap()
        );
    }

    // 6. RegOp compact size invariant & Lemire u32 reciprocal exactness!
    assert!(
        std::mem::size_of::<RegOp>() <= 12,
        "RegOp grew to {} bytes (> 12B)",
        std::mem::size_of::<RegOp>()
    );
    for d in [3u32, 5, 7, 10, 17, 255, 65535, 1_000_000_007, u32::MAX] {
        let magic = (u64::MAX / u64::from(d)) + 1;
        for a in [
            0u32,
            1,
            d - 1,
            d,
            d.saturating_add(1),
            u32::MAX / 2,
            u32::MAX - d,
            u32::MAX - 1,
            u32::MAX,
        ] {
            let q = (((u128::from(a)) * u128::from(magic)) >> 64) as u32;
            assert_eq!(q, a / d, "Lemire reciprocal mismatch for {a} / {d}");
        }
    }
}

#[test]
fn fast_register_call_indirect_bulk_memory_and_grow_parity() {
    // Module with:
    // - type 0: (i32) -> i32
    // - type 1: (i32, i32) -> i32
    // - type 2: () -> i32
    // - import env.bump : type 0 (host func, tests call_indirect bail to host!)
    // - table 0: funcref min=5, elem [f1(double), f2(add), host(bump)] at indices 0, 1, 2 (index 3 is null)
    // - memory 0: min=1 max=3
    // - f1 (idx 1): double(x) = x * 2
    // - f2 (idx 2): add(a, b) = a + b
    // - f3 (idx 3): indirect_dispatch(idx, x) -> i32 = call_indirect(type 0, table 0)(x, idx)
    // - f4 (idx 4): bulk_and_grow() -> i32:
    //     memory.fill(0, 0x5a, 32)
    //     memory.copy(16, 0, 32) // overlapping forward copy
    //     memory.copy(8, 16, 16) // overlapping backward copy
    //     old = memory.grow(1)   // 1 -> 2 pages
    //     fail = memory.grow(5)  // > max(3) -> -1
    //     store i32 at 65536 (page 1) = 0x12345678
    //     memory.copy(65540, 0, 4) // cross-page copy page 0 -> page 1!
    //     return old + fail + load(65536) + load8_u(65540) + load8_u(10)
    // - f5 (idx 5): bulk_oob(dst, src, len) -> (): memory.copy(dst, src, len)
    let mut imp = vec![1];
    for s in ["env", "bump"] {
        leb_u32(&mut imp, s.len() as u32);
        imp.extend_from_slice(s.as_bytes());
    }
    imp.extend_from_slice(&[0x00, 0]);

    let types = vec![
        4, 0x60, 1, 0x7f, 1, 0x7f, // 0: (i32) -> i32
        0x60, 2, 0x7f, 0x7f, 1, 0x7f, // 1: (i32, i32) -> i32
        0x60, 0, 1, 0x7f, // 2: () -> i32
        0x60, 3, 0x7f, 0x7f, 0x7f, 0, // 3: (i32, i32, i32) -> ()
    ];
    let funcs = vec![5, 0, 1, 1, 2, 3];
    let tables = vec![1, 0x70, 0x00, 5]; // funcref min=5
    let mem = vec![1, 0x01, 1, 3]; // min=1 max=3
    let mut exps = vec![4];
    for (name, kind, idx) in [
        ("memory", 2u8, 0u32),
        ("indirect_dispatch", 0, 3),
        ("bulk_and_grow", 0, 4),
        ("bulk_oob", 0, 5),
    ] {
        leb_u32(&mut exps, name.len() as u32);
        exps.extend_from_slice(name.as_bytes());
        exps.push(kind);
        leb_u32(&mut exps, idx);
    }
    // elem segment: table 0, offset 0, [func 1, func 2, func 0]
    let elem = vec![1, 0x00, 0x41, 0x00, 0x0b, 3, 1, 2, 0];

    let b1 = vec![0x20, 0, 0x41, 2, 0x6c]; // x * 2
    let b2 = vec![0x20, 0, 0x20, 1, 0x6a]; // a + b
    let b3 = vec![0x20, 1, 0x20, 0, 0x11, 0, 0]; // call_indirect type=0 table=0 (x, idx)
    let mut b4 = Vec::new();
    // memory.fill(0, 0x5a, 32)
    b4.extend_from_slice(&[0x41, 0, 0x41, 0xda, 0x00, 0x41, 32, 0xfc, 0x0b, 0]);
    // memory.copy(16, 0, 32)
    b4.extend_from_slice(&[0x41, 16, 0x41, 0, 0x41, 32, 0xfc, 0x0a, 0, 0]);
    // memory.copy(8, 16, 16)
    b4.extend_from_slice(&[0x41, 8, 0x41, 16, 0x41, 16, 0xfc, 0x0a, 0, 0]);
    // local 0 = memory.grow(1)
    b4.extend_from_slice(&[0x41, 1, 0x40, 0, 0x21, 0]);
    // local 1 = memory.grow(5) -> -1
    b4.extend_from_slice(&[0x41, 5, 0x40, 0, 0x21, 1]);
    // i32.store(65536, 123456)
    b4.push(0x41);
    b4.extend_from_slice(&[0x80, 0x80, 0x04]); // 65536 sleb128
    b4.push(0x41);
    b4.extend_from_slice(&[0xc0, 0xc4, 0x07]); // 123456 sleb128
    b4.extend_from_slice(&[0x36, 2, 0]);
    // memory.copy(65540, 0, 4) -> cross-page!
    b4.push(0x41);
    b4.extend_from_slice(&[0x84, 0x80, 0x04]); // 65540 sleb128
    b4.extend_from_slice(&[0x41, 0, 0x41, 4, 0xfc, 0x0a, 0, 0]);
    // result = local0 + local1 + load(65536) + load8_u(65540) + load8_u(10)
    b4.extend_from_slice(&[0x20, 0, 0x20, 1, 0x6a]);
    b4.push(0x41);
    b4.extend_from_slice(&[0x80, 0x80, 0x04]);
    b4.extend_from_slice(&[0x28, 2, 0, 0x6a]);
    b4.push(0x41);
    b4.extend_from_slice(&[0x84, 0x80, 0x04]);
    b4.extend_from_slice(&[0x2d, 0, 0, 0x6a]);
    b4.extend_from_slice(&[0x41, 10, 0x2d, 0, 0, 0x6a]);

    let b5 = vec![0x20, 0, 0x20, 1, 0x20, 2, 0xfc, 0x0a, 0, 0];

    let mut code = vec![5];
    code.extend_from_slice(&body(&[], &b1));
    code.extend_from_slice(&body(&[], &b2));
    code.extend_from_slice(&body(&[], &b3));
    code.extend_from_slice(&body(&[(2, 0x7f)], &b4));
    code.extend_from_slice(&body(&[], &b5));

    let wasm = wasm_mod(&[
        sec(1, &types),
        sec(2, &imp),
        sec(3, &funcs),
        sec(4, &tables),
        sec(5, &mem),
        sec(7, &exps),
        sec(9, &elem),
        sec(10, &code),
    ]);

    let make_inst = |policy: ExecutionPolicy, fuel: Option<u64>| {
        let mut cfg = Config::default();
        cfg.limits.fuel = fuel;
        let engine = Engine::with_execution_policy(cfg, policy).unwrap();
        let module = engine.compile(&wasm).unwrap();
        if policy == ExecutionPolicy::Register {
            for b in 0..5 {
                assert!(is_admitted(&module, b), "body {b} must be admitted");
            }
        }
        let mut store = Store::new(&engine);
        let mut linker = Linker::new(&engine);
        let host_fn = store
            .create_host_func(
                crate::FuncType {
                    params: vec![ValType::I32],
                    results: vec![ValType::I32],
                },
                |args| {
                    let Value::I32(v) = args[0] else { panic!() };
                    Ok(vec![Value::I32(v + 100)])
                },
            )
            .unwrap();
        linker
            .define("env", "bump", External::Func(host_fn))
            .unwrap();
        let inst = linker.instantiate(&mut store, &module).unwrap();
        (store, inst)
    };

    // Test call_indirect: idx=0 (guest double), idx=1 (type mismatch), idx=2 (host bail), idx=3 (null), idx=9 (OOB)
    for idx in [0, 1, 2, 3, 9] {
        for fuel in [None, Some(0), Some(1), Some(3), Some(4), Some(100)] {
            let (mut sd, id) = make_inst(ExecutionPolicy::Decoded, fuel);
            let (mut sr, ir) = make_inst(ExecutionPolicy::Register, fuel);
            let External::Func(fd) = id.export(&sd, "indirect_dispatch").unwrap() else {
                panic!()
            };
            let External::Func(fr) = ir.export(&sr, "indirect_dispatch").unwrap() else {
                panic!()
            };
            let od = sd.invoke(fd, &[Value::I32(idx), Value::I32(21)]);
            let or = sr.invoke(fr, &[Value::I32(idx), Value::I32(21)]);
            match (&od, &or) {
                (Ok(a), Ok(b)) => assert_eq!(a, b, "idx={idx} fuel={fuel:?}"),
                (Err(a), Err(b)) => {
                    assert_eq!(
                        (a.kind, a.trap_code, &a.message),
                        (b.kind, b.trap_code, &b.message),
                        "idx={idx} fuel={fuel:?}"
                    )
                }
                _ => panic!("idx={idx} fuel={fuel:?}: {od:?} vs {or:?}"),
            }
            assert_eq!(
                sd.current_fuel, sr.current_fuel,
                "idx={idx} fuel={fuel:?} remaining mismatch"
            );
        }
    }

    // Test bulk_and_grow with exact fuel prefix sweep!
    for fuel in 0..=45u64 {
        let (mut sd, id) = make_inst(ExecutionPolicy::Decoded, Some(fuel));
        let (mut sr, ir) = make_inst(ExecutionPolicy::Register, Some(fuel));
        let External::Func(fd) = id.export(&sd, "bulk_and_grow").unwrap() else {
            panic!()
        };
        let External::Func(fr) = ir.export(&sr, "bulk_and_grow").unwrap() else {
            panic!()
        };
        let od = sd.invoke(fd, &[]);
        let or = sr.invoke(fr, &[]);
        match (&od, &or) {
            (Ok(a), Ok(b)) => assert_eq!(a, b, "bulk fuel={fuel}"),
            (Err(a), Err(b)) => assert_eq!((a.kind, &a.message), (b.kind, &b.message)),
            _ => panic!("bulk fuel={fuel}: {od:?} vs {or:?}"),
        }
        assert_eq!(sd.current_fuel, sr.current_fuel, "bulk fuel={fuel}");
    }

    // Test zero-length copy at exact mem_len (valid) vs mem_len + 1 (trap!)
    for (dst, src, len) in [(65536, 0, 0), (65537, 0, 0), (65530, 0, 10)] {
        let (mut sd, id) = make_inst(ExecutionPolicy::Decoded, Some(50));
        let (mut sr, ir) = make_inst(ExecutionPolicy::Register, Some(50));
        let External::Func(fd) = id.export(&sd, "bulk_oob").unwrap() else {
            panic!()
        };
        let External::Func(fr) = ir.export(&sr, "bulk_oob").unwrap() else {
            panic!()
        };
        let od = sd.invoke(fd, &[Value::I32(dst), Value::I32(src), Value::I32(len)]);
        let or = sr.invoke(fr, &[Value::I32(dst), Value::I32(src), Value::I32(len)]);
        match (&od, &or) {
            (Ok(a), Ok(b)) => assert_eq!(a, b),
            (Err(a), Err(b)) => assert_eq!((a.kind, &a.message), (b.kind, &b.message)),
            _ => panic!("bulk_oob({dst},{src},{len}): {od:?} vs {or:?}"),
        }
        assert_eq!(sd.current_fuel, sr.current_fuel);
    }
}

#[test]
fn fast_register_kernels_parity_speedup_and_large_module_admission() {
    let fixtures_dir =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tools/wtime-aot/fixtures");
    let ecs_wasm = build_ecs_f64_wasm();
    let mut cases: Vec<(&str, Vec<u8>, i32, usize)> = vec![("ecs_f64", ecs_wasm, 512, 30)];
    for (name, file, n) in [
        ("graph_bfs", "graph_bfs.wasm", 512),
        ("parser_hash", "parser_hash.wasm", 1024),
        ("image_filter", "image_filter.wasm", 256),
    ] {
        if let Ok(bytes) = std::fs::read(fixtures_dir.join(file)) {
            cases.push((name, bytes, n, 30));
        }
    }

    for (name, bytes, n, iters) in cases {
        let mut times_us = [0.0f64; 2];
        let mut outputs = Vec::new();
        for (idx, policy) in [ExecutionPolicy::Decoded, ExecutionPolicy::Register]
            .into_iter()
            .enumerate()
        {
            let engine = Engine::with_execution_policy(Config::default(), policy).unwrap();
            let module = engine.compile(&bytes).unwrap();
            let mut store = Store::new(&engine);
            let inst = Linker::new(&engine)
                .instantiate(&mut store, &module)
                .unwrap();
            let External::Func(prep) = inst.export(&store, "prepare").unwrap() else {
                panic!()
            };
            let External::Func(run_fn) = inst.export(&store, "run").unwrap() else {
                panic!()
            };
            store.invoke(prep, &[Value::I32(n)]).unwrap();
            // Warm up
            let first = store.invoke(run_fn, &[Value::I32(n)]).unwrap();
            let t0 = std::time::Instant::now();
            let mut last = first;
            for _ in 0..iters {
                last = store.invoke(run_fn, &[Value::I32(n)]).unwrap();
            }
            let us = t0.elapsed().as_secs_f64() * 1e6 / iters as f64;
            times_us[idx] = us;
            outputs.push(last);
        }
        assert_eq!(outputs[0], outputs[1], "{name}: Register != Decoded output");
        eprintln!(
            "HILL5_BENCH {name}: decoded={:.1} us, register={:.1} us, speedup={:.2}x",
            times_us[0],
            times_us[1],
            times_us[0] / times_us[1].max(0.001)
        );
    }

    // Verify lazy admission on real 5,028-function game.wasm (if present on host):
    let game_path = std::path::Path::new("/home/mewhhaha/src/gdev/.pen/runtime/game.wasm");
    if let Ok(game_bytes) = std::fs::read(game_path) {
        let cfg = Config {
            features: FeatureSet::all_phase3_core(),
            limits: crate::ResourceLimits {
                max_module_bytes: 32 << 20,
                max_functions: 32_768,
                max_instructions: 4_000_000,
                max_locals: 16_384,
                max_total_locals: 1_000_000,
                ..Default::default()
            },
        };
        let engine = Engine::with_execution_policy(cfg, ExecutionPolicy::Register).unwrap();
        let t0 = std::time::Instant::now();
        let module = engine.compile(&game_bytes).unwrap();
        let compile_ms = t0.elapsed().as_secs_f64() * 1e3;
        let total = module.data.inner.decoded().code.len();
        assert!(
            module.data.plans.is_none(),
            "expected game.wasm to exceed eager 100k FunctionPlans cap"
        );
        let t1 = std::time::Instant::now();
        let mut admitted = 0usize;
        for b in 0..total {
            if is_admitted(&module, b) {
                admitted += 1;
            }
        }
        let lazy_ms = t1.elapsed().as_secs_f64() * 1e3;
        eprintln!(
            "HILL5_GAME_WASM: total_fns={total}, admitted_register_fast={admitted} ({:.1}%), compile_ms={compile_ms:.1}, lazy_compile_all_ms={lazy_ms:.1}",
            100.0 * admitted as f64 / total as f64
        );
        assert!(
            admitted > total / 2,
            "expected majority of game.wasm functions admitted"
        );
    }
}

#[test]
fn fast_register_dense_multipage_parity_and_demotion() {
    // 8-page (512 KiB) memory with 4-page strided scatter/gather across pages 0, 2, 4, 6,
    // cross-64KiB-page unaligned i32 load/store, cross-page memory.copy/fill, OOB trap,
    // and growth past DENSE_MAX_BYTES (16 MiB) verifying clean demotion back to sparse!
    //
    // fn stride_sum(n: i32) -> i32:
    //   for i in 0..n:
    //     addr0 = i * 4 (page 0..1)
    //     addr1 = 131072 + i * 4 (page 2..3)
    //     addr2 = 262144 + i * 4 (page 4..5)
    //     addr3 = 393216 + i * 4 (page 6..7)
    //     v = mem[addr0] + mem[addr1] + mem[addr2]
    //     mem[addr3] = v ^ i
    //     acc += v
    //   // Cross-64KiB-page unaligned write & read at 65534:
    //   mem[65534] = acc
    //   // Cross-page memory.copy (20 bytes from 65526 -> 131062):
    //   memory.copy(131062, 65526, 20)
    //   // Cross-page memory.fill (8 bytes at 196604 = 0x3c):
    //   memory.fill(196604, 0x3c, 8)
    //   return mem[131070] + mem[196606]
    //
    // fn grow_and_probe(delta: i32, probe_addr: i32) -> i32:
    //   let prev = memory.grow(delta);
    //   mem[probe_addr] = prev + 0x1234_5678;
    //   mem[probe_addr]
    let types = {
        let mut p = vec![2];
        // type 0: (i32) -> (i32)
        p.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x7f]);
        // type 1: (i32, i32) -> (i32)
        p.extend_from_slice(&[0x60, 2, 0x7f, 0x7f, 1, 0x7f]);
        p
    };
    let funcs = vec![2, 0, 1];
    // Initial 8 pages (512 KiB), max past DENSE_MAX_BYTES so grow-and-demote works.
    let mut mem = vec![1, 0x01];
    leb_u32(&mut mem, 8);
    leb_u32(
        &mut mem,
        (crate::linear::DENSE_MAX_BYTES / 65536 + 64) as u32,
    );
    let mut exps = vec![3];
    for (name, kind, idx) in [
        ("memory", 2u8, 0u32),
        ("stride_sum", 0, 0),
        ("grow_and_probe", 0, 1),
    ] {
        leb_u32(&mut exps, name.len() as u32);
        exps.extend_from_slice(name.as_bytes());
        exps.push(kind);
        leb_u32(&mut exps, idx);
    }

    // Body 0: stride_sum(n: i32) -> i32; locals: 1: i, 2: acc, 3: off, 4: v
    let mut b0 = Vec::new();
    let push_i32 = |out: &mut Vec<u8>, v: i32| {
        out.push(0x41);
        let mut x = v;
        loop {
            let b = (x & 0x7f) as u8;
            x >>= 7;
            if (x == 0 && (b & 0x40) == 0) || (x == -1 && (b & 0x40) != 0) {
                out.push(b);
                break;
            }
            out.push(b | 0x80);
        }
    };
    b0.extend_from_slice(&[0x03, 0x40]); // loop
    b0.extend_from_slice(&[0x20, 1, 0x20, 0, 0x49, 0x04, 0x40]); // if i <u n
    b0.extend_from_slice(&[0x20, 1, 0x41, 2, 0x74, 0x21, 3]); // off = i << 2
    // mem[off] = i + 1; mem[off+131072] = i * 3; mem[off+262144] = i * 5
    b0.extend_from_slice(&[0x20, 3, 0x20, 1, 0x41, 1, 0x6a, 0x36, 2, 0]);
    b0.extend_from_slice(&[0x20, 3]);
    push_i32(&mut b0, 131_072);
    b0.extend_from_slice(&[0x6a, 0x20, 1, 0x41, 3, 0x6c, 0x36, 2, 0]);
    b0.extend_from_slice(&[0x20, 3]);
    push_i32(&mut b0, 262_144);
    b0.extend_from_slice(&[0x6a, 0x20, 1, 0x41, 5, 0x6c, 0x36, 2, 0]);
    // v = mem[off] + mem[off+131072] + mem[off+262144]
    b0.extend_from_slice(&[0x20, 3, 0x28, 2, 0]);
    b0.extend_from_slice(&[0x20, 3]);
    push_i32(&mut b0, 131_072);
    b0.extend_from_slice(&[0x6a, 0x28, 2, 0, 0x6a]);
    b0.extend_from_slice(&[0x20, 3]);
    push_i32(&mut b0, 262_144);
    b0.extend_from_slice(&[0x6a, 0x28, 2, 0, 0x6a, 0x21, 4]);
    // mem[off+393216] = v ^ i
    b0.extend_from_slice(&[0x20, 3]);
    push_i32(&mut b0, 393_216);
    b0.extend_from_slice(&[0x6a, 0x20, 4, 0x20, 1, 0x73, 0x36, 2, 0]);
    // acc += mem[off+393216]
    b0.extend_from_slice(&[0x20, 2, 0x20, 3]);
    push_i32(&mut b0, 393_216);
    b0.extend_from_slice(&[0x6a, 0x28, 2, 0, 0x6a, 0x21, 2]);
    // i += 1; br 1
    b0.extend_from_slice(&[0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 1, 0x0b, 0x0b]);
    // Cross-page unaligned store at 65534:
    push_i32(&mut b0, 65_534);
    b0.extend_from_slice(&[0x20, 2, 0x36, 0, 0]);
    // Cross-page memory.copy(131062, 65526, 20):
    push_i32(&mut b0, 131_062);
    push_i32(&mut b0, 65_526);
    push_i32(&mut b0, 20);
    b0.extend_from_slice(&[0xfc, 10, 0, 0]);
    // Cross-page memory.fill(196604, 0x3c, 8):
    push_i32(&mut b0, 196_604);
    push_i32(&mut b0, 0x3c);
    push_i32(&mut b0, 8);
    b0.extend_from_slice(&[0xfc, 11, 0]);
    // return mem[131070] + mem[196606]
    push_i32(&mut b0, 131_070);
    b0.extend_from_slice(&[0x28, 0, 0]);
    push_i32(&mut b0, 196_606);
    b0.extend_from_slice(&[0x28, 0, 0, 0x6a]);

    // Body 1: grow_and_probe(delta: i32, probe_addr: i32) -> i32
    let mut b1 = Vec::new();
    b1.extend_from_slice(&[0x20, 1, 0x20, 0, 0x40, 0]); // probe_addr, memory.grow(delta)
    push_i32(&mut b1, 0x1234_5678);
    b1.extend_from_slice(&[0x6a, 0x36, 2, 0, 0x20, 1, 0x28, 2, 0]);

    let mut code = vec![2];
    code.extend_from_slice(&body(&[(4, 0x7f)], &b0));
    code.extend_from_slice(&body(&[], &b1));

    let mut wasm = b"\0asm\x01\0\0\0".to_vec();
    for s in [
        sec(1, &types),
        sec(3, &funcs),
        sec(5, &mem),
        sec(7, &exps),
        sec(10, &code),
    ] {
        wasm.extend_from_slice(&s);
    }

    // 1. Parity + speedup on multi-page workload (n = 4096 -> spans all 8 pages / 512 KiB!)
    let mut results = Vec::new();
    let mut times_us = [0.0f64; 2];
    for (idx, policy) in [ExecutionPolicy::Decoded, ExecutionPolicy::Register]
        .into_iter()
        .enumerate()
    {
        let mut cfg = Config::default();
        let dense_max_pages = crate::linear::DENSE_MAX_BYTES / 65536;
        cfg.limits.max_memory_pages = (dense_max_pages + 64) as u64;
        cfg.limits.max_memory_bytes = (crate::linear::DENSE_MAX_BYTES + (4 << 20)) as u64;
        cfg.limits.max_store_memory_bytes = (crate::linear::DENSE_MAX_BYTES + (4 << 20)) as u64;
        let engine = Engine::with_execution_policy(cfg, policy).unwrap();
        let module = engine.compile(&wasm).unwrap();
        let mut store = Store::new(&engine);
        let inst = Linker::new(&engine)
            .instantiate(&mut store, &module)
            .unwrap();
        let External::Func(f_sum) = inst.export(&store, "stride_sum").unwrap() else {
            panic!()
        };
        let External::Func(f_grow) = inst.export(&store, "grow_and_probe").unwrap() else {
            panic!()
        };
        let first = store.invoke(f_sum, &[Value::I32(4096)]).unwrap();
        if policy == ExecutionPolicy::Register {
            let mem_h = store.instances[0].mems[0];
            assert!(
                store.mems[mem_h.0.index].bytes.is_dense(),
                "512 KiB active memory must be promoted to dense backing"
            );
        }
        let t0 = std::time::Instant::now();
        for _ in 0..20 {
            let r = store.invoke(f_sum, &[Value::I32(4096)]).unwrap();
            assert_eq!(r, first);
        }
        times_us[idx] = t0.elapsed().as_secs_f64() * 1e6 / 20.0;

        // OOB trap check at exact boundary (512 KiB - 2 -> 4-byte store traps!)
        let oob_err = store
            .invoke(f_grow, &[Value::I32(0), Value::I32(8 * 65536 - 2)])
            .unwrap_err();
        assert_eq!(oob_err.kind, ErrorKind::Trap);

        // Grow past DENSE_MAX_BYTES (8 + dense_max_pages pages) -> demotes cleanly to sparse!
        let grow_pages = (crate::linear::DENSE_MAX_BYTES / 65536) as i32;
        let probe_addr = ((grow_pages + 4) * 65536) + 12;
        let probe = store
            .invoke(f_grow, &[Value::I32(grow_pages), Value::I32(probe_addr)])
            .unwrap();
        if policy == ExecutionPolicy::Register {
            let mem_h = store.instances[0].mems[0];
            assert!(
                !store.mems[mem_h.0.index].bytes.is_dense(),
                "memory grown past DENSE_MAX_BYTES must demote back to sparse"
            );
        }
        // Subsequent multi-page run still matches after demotion!
        let after_demote = store.invoke(f_sum, &[Value::I32(64)]).unwrap();
        results.push((first, probe, after_demote));
    }
    assert_eq!(results[0], results[1], "Register != Decoded on multipage");
    eprintln!(
        "STEP5_DENSE_MULTIPAGE (8 pages / 512 KiB): decoded={:.1} us, register={:.1} us, speedup={:.2}x",
        times_us[0],
        times_us[1],
        times_us[0] / times_us[1].max(0.001)
    );

    // 2. Fuel prefix parity on dense promotion + cross-page ops.
    for fuel in [0u64, 1, 5, 25, 60, 120, 500] {
        let mut res_pair = Vec::new();
        for policy in [ExecutionPolicy::Decoded, ExecutionPolicy::Register] {
            let mut cfg = Config::default();
            cfg.limits.fuel = Some(fuel);
            let engine = Engine::with_execution_policy(cfg, policy).unwrap();
            let module = engine.compile(&wasm).unwrap();
            let mut store = Store::new(&engine);
            let inst = Linker::new(&engine)
                .instantiate(&mut store, &module)
                .unwrap();
            let External::Func(f_sum) = inst.export(&store, "stride_sum").unwrap() else {
                panic!()
            };
            let out = store.invoke(f_sum, &[Value::I32(4)]);
            res_pair.push((out.map_err(|e| (e.kind, e.message)), store.current_fuel));
        }
        assert_eq!(res_pair[0], res_pair[1], "dense fuel={fuel} mismatch");
    }
}

#[test]
fn fast_register_tail_call_and_wide_arith_full_parity() {
    let mut features = FeatureSet::stable_core();
    features.tail_call = true;
    features.wide_arithmetic = true;

    // Module with:
    // - f0: import env::host_add (i32) -> (i32)
    // - f1: even(n) -> if n == 0 { 1 } else { return_call odd(n - 1) }  [3 extra locals]
    // - f2: odd(n)  -> if n == 0 { 0 } else { return_call even(n - 1) } [0 extra locals]
    // - f3: even_ind(n) -> if n == 0 { 1 } else { return_call_indirect type 0 table 0 (n-1, 1) }
    // - f4: odd_ind(n)  -> if n == 0 { 0 } else { return_call_indirect type 0 table 0 (n-1, 0) }
    // - f5: tail_host(x) -> return_call host_add(x + 10) [bails cleanly to decoded host tail call!]
    // - f6: inf_tail(n) -> return_call inf_tail(n + 1) [cancellation & fuel test]
    // - f7: wide_test(a: i64, b: i64) -> i64 (exercises i64.add128, sub128, mul_wide_s, mul_wide_u)
    let types = vec![
        2, // 2 types
        0x60, 1, 0x7f, 1, 0x7f, // type 0: (i32) -> (i32)
        0x60, 2, 0x7e, 0x7e, 1, 0x7e, // type 1: (i64, i64) -> (i64)
    ];
    let mut imps = vec![1];
    imps.push(3);
    imps.extend_from_slice(b"env");
    imps.push(8);
    imps.extend_from_slice(b"host_add");
    imps.push(0x00);
    imps.push(0);
    let funcs = vec![7, 0, 0, 0, 0, 0, 0, 1];
    let tbl = vec![1, 0x70, 0x00, 3]; // funcref len=3 (slot 2 null!)
    let elem = vec![1, 0x00, 0x41, 0x00, 0x0b, 2, 3, 4]; // [even_ind, odd_ind]
    let mut exps = vec![5];
    for (name, idx) in [
        ("even", 1u32),
        ("even_ind", 3),
        ("tail_host", 5),
        ("inf_tail", 6),
        ("wide_test", 7),
    ] {
        exps.push(name.len() as u8);
        exps.extend_from_slice(name.as_bytes());
        exps.push(0x00);
        leb_u32(&mut exps, idx);
    }

    let b_even = vec![
        0x20, 0, 0x45, 0x04, 0x7f, 0x41, 1, 0x05, 0x20, 0, 0x41, 1, 0x6b, 0x12, 2, 0x0b,
    ];
    let b_odd = vec![
        0x20, 0, 0x45, 0x04, 0x7f, 0x41, 0, 0x05, 0x20, 0, 0x41, 1, 0x6b, 0x12, 1, 0x0b,
    ];
    let b_even_ind = vec![
        0x20, 0, 0x45, 0x04, 0x7f, 0x41, 1, 0x05, 0x20, 0, 0x41, 1, 0x6b, 0x41, 1, 0x13, 0, 0, 0x0b,
    ];
    let b_odd_ind = vec![
        0x20, 0, 0x45, 0x04, 0x7f, 0x41, 0, 0x05, 0x20, 0, 0x41, 1, 0x6b, 0x41, 0, 0x13, 0, 0, 0x0b,
    ];
    let b_tail_host = vec![0x20, 0, 0x41, 10, 0x6a, 0x12, 0];
    let b_inf_tail = vec![0x20, 0, 0x41, 1, 0x6a, 0x12, 6];
    // wide_test(a, b):
    // (lo1, hi1) = mul_wide_s(a, b)
    // (lo2, hi2) = mul_wide_u(a, b)
    // (lo3, hi3) = add128(lo1, hi1, lo2, hi2)
    // (lo4, hi4) = sub128(lo3, hi3, a, b)
    // return lo4 ^ (hi4 * 31)
    let b_wide = vec![
        0x20, 0, 0x20, 1, 0xfc, 0x15, // (lo1, hi1)
        0x20, 0, 0x20, 1, 0xfc, 0x16, // (lo2, hi2)
        0xfc, 0x13, // add128 -> (lo3, hi3)
        0x20, 0, 0x20, 1, 0xfc, 0x14, // sub128 -> (lo4, hi4)
        0x42, 31, 0x7e, 0x85, // hi4 * 31 ^ lo4
    ];
    let mut code = vec![7];
    code.extend_from_slice(&body(&[(3, 0x7f)], &b_even));
    code.extend_from_slice(&body(&[], &b_odd));
    code.extend_from_slice(&body(&[], &b_even_ind));
    code.extend_from_slice(&body(&[], &b_odd_ind));
    code.extend_from_slice(&body(&[], &b_tail_host));
    code.extend_from_slice(&body(&[], &b_inf_tail));
    code.extend_from_slice(&body(&[], &b_wide));

    let wasm = wasm_mod(&[
        sec(1, &types),
        sec(2, &imps),
        sec(3, &funcs),
        sec(4, &tbl),
        sec(7, &exps),
        sec(9, &elem),
        sec(10, &code),
    ]);

    // 1. Deep O(1) tail recursion (50,000 steps with max_call_depth = 2!), host tail call, and wide-arith parity.
    let mut results = Vec::new();
    for policy in [ExecutionPolicy::Decoded, ExecutionPolicy::Register] {
        let mut cfg = Config {
            features,
            ..Config::default()
        };
        cfg.limits.max_call_depth = 2;
        let engine = Engine::with_execution_policy(cfg, policy).unwrap();
        let module = engine.compile(&wasm).unwrap();
        if policy == ExecutionPolicy::Register {
            for bi in 0..7 {
                assert!(
                    is_admitted(&module, bi),
                    "body {bi} must be admitted by fast register tier"
                );
            }
        }
        let mut store = Store::new(&engine);
        let mut linker = Linker::new(&engine);
        let host_fn = store
            .create_host_func(
                crate::FuncType {
                    params: vec![ValType::I32],
                    results: vec![ValType::I32],
                },
                |args| {
                    let Value::I32(x) = args[0] else { panic!() };
                    Ok(vec![Value::I32(x.wrapping_mul(3).wrapping_add(1))])
                },
            )
            .unwrap();
        linker
            .define("env", "host_add", External::Func(host_fn))
            .unwrap();
        let inst = linker.instantiate(&mut store, &module).unwrap();
        let get = |s: &Store, name: &str| match inst.export(s, name).unwrap() {
            External::Func(f) => f,
            _ => panic!(),
        };
        let f_even = get(&store, "even");
        let f_ind = get(&store, "even_ind");
        let f_host = get(&store, "tail_host");
        let f_wide = get(&store, "wide_test");
        let r_even = store.invoke(f_even, &[Value::I32(50_000)]).unwrap();
        let r_odd = store.invoke(f_even, &[Value::I32(50_001)]).unwrap();
        let r_ind = store.invoke(f_ind, &[Value::I32(10_000)]).unwrap();
        let r_host = store.invoke(f_host, &[Value::I32(7)]).unwrap();
        let r_w1 = store
            .invoke(f_wide, &[Value::I64(i64::MIN), Value::I64(-1)])
            .unwrap();
        let r_w2 = store
            .invoke(
                f_wide,
                &[Value::I64(-123_456_789_012_345), Value::I64(987_654_321)],
            )
            .unwrap();
        assert_eq!(store.active_local_slots, 0, "local slots leaked");
        results.push((r_even, r_odd, r_ind, r_host, r_w1, r_w2));
    }
    assert_eq!(
        results[0], results[1],
        "Register != Decoded on tail_call/wide"
    );
    assert_eq!(
        results[1].0,
        crate::RunOutcome::Returned(vec![Value::I32(1)])
    );
    assert_eq!(
        results[1].1,
        crate::RunOutcome::Returned(vec![Value::I32(0)])
    );
    assert_eq!(
        results[1].2,
        crate::RunOutcome::Returned(vec![Value::I32(1)])
    );
    assert_eq!(
        results[1].3,
        crate::RunOutcome::Returned(vec![Value::I32(52)])
    );

    // 2. Instruction-exact fuel parity across tail calls (including host tail call & infinite tail loop).
    for fuel in [0u64, 1, 2, 3, 4, 5, 7, 10, 15, 25, 40, 60] {
        let mut pair = Vec::new();
        for policy in [ExecutionPolicy::Decoded, ExecutionPolicy::Register] {
            let mut cfg = Config {
                features,
                ..Config::default()
            };
            cfg.limits.fuel = Some(fuel);
            let engine = Engine::with_execution_policy(cfg, policy).unwrap();
            let module = engine.compile(&wasm).unwrap();
            let mut store = Store::new(&engine);
            let mut linker = Linker::new(&engine);
            let host_fn = store
                .create_host_func(
                    crate::FuncType {
                        params: vec![ValType::I32],
                        results: vec![ValType::I32],
                    },
                    |args| Ok(args.to_vec()),
                )
                .unwrap();
            linker
                .define("env", "host_add", External::Func(host_fn))
                .unwrap();
            let inst = linker.instantiate(&mut store, &module).unwrap();
            let External::Func(f_even) = inst.export(&store, "even").unwrap() else {
                panic!()
            };
            let out = store.invoke(f_even, &[Value::I32(5)]);
            assert_eq!(store.active_local_slots, 0);
            pair.push((out.map_err(|e| (e.kind, e.message)), store.current_fuel));
        }
        assert_eq!(pair[0], pair[1], "tail_call fuel={fuel} mismatch");
    }

    // 3. Cooperative cancellation terminates infinite tail recursion cleanly.
    let cfg = Config {
        features,
        ..Config::default()
    };
    let engine = Engine::with_execution_policy(cfg, ExecutionPolicy::Register).unwrap();
    let module = engine.compile(&wasm).unwrap();
    let mut store = Store::new(&engine);
    let mut linker = Linker::new(&engine);
    let host_fn = store
        .create_host_func(
            crate::FuncType {
                params: vec![ValType::I32],
                results: vec![ValType::I32],
            },
            |args| Ok(args.to_vec()),
        )
        .unwrap();
    linker
        .define("env", "host_add", External::Func(host_fn))
        .unwrap();
    let inst = linker.instantiate(&mut store, &module).unwrap();
    let External::Func(f_inf) = inst.export(&store, "inf_tail").unwrap() else {
        panic!()
    };
    let cancel = store.cancellation_token();
    let canceller = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(5));
        cancel.cancel();
    });
    let err = store.invoke(f_inf, &[Value::I32(0)]).unwrap_err();
    canceller.join().unwrap();
    assert_eq!(err.kind, ErrorKind::ResourceLimit);
    assert_eq!(store.active_local_slots, 0);
}

#[test]
fn fast_compile_declines_quadratic_metadata_and_zero_remaining_fuel() {
    // Push 512 i32s onto the operand stack, then run 600 empty block/end pairs
    // (512 * 600 = 307,200 > MAX_FAST_PREFIX_COPIES and MAX_FAST_STACK_TYPES),
    // drop the 512 values, and return 42.
    const DEPTH: usize = 512;
    const BLOCKS: usize = 600;
    let mut insns = Vec::with_capacity(DEPTH * 2 + BLOCKS * 3 + 4);
    for _ in 0..DEPTH {
        insns.extend_from_slice(&[0x41, 0x01]); // i32.const 1
    }
    for _ in 0..BLOCKS {
        insns.extend_from_slice(&[0x02, 0x40, 0x0b]); // block; end
    }
    insns.extend(std::iter::repeat_n(0x1a, DEPTH)); // drop
    insns.extend_from_slice(&[0x41, 0x2a]); // i32.const 42 (`body()` appends final `end`)

    let wasm = wasm_mod(&[
        sec(1, &[1, 0x60, 0, 1, 0x7f]), // type 0: () -> i32
        sec(3, &[1, 0]),                // func 0 -> type 0
        sec(7, &[1, 1, b'f', 0x00, 0]), // export "f" -> func 0
        sec(10, &{
            let mut c = vec![1];
            c.extend_from_slice(&body(&[], &insns));
            c
        }),
    ]);

    for fuel in [None, Some(50_000)] {
        let mut cfg = Config::default();
        cfg.limits.fuel = fuel;
        let engine = Engine::with_execution_policy(cfg, ExecutionPolicy::Register).unwrap();
        let module = engine.compile(&wasm).unwrap();
        assert!(
            !is_admitted(&module, 0),
            "quadratic metadata amplification must cleanly decline register fast tier (fuel={fuel:?})"
        );
        let mut store = Store::new(&engine);
        let inst = Linker::new(&engine)
            .instantiate(&mut store, &module)
            .unwrap();
        let External::Func(f) = inst.export(&store, "f").unwrap() else {
            panic!()
        };
        assert_eq!(
            store.invoke(f, &[]).unwrap(),
            RunOutcome::Returned(vec![Value::I32(42)])
        );
    }

    // With `fuel = Some(1)`, op 0 is charged by `execution.rs` leaving 0 remaining fuel;
    // an uncached multi-instruction function must decline before populating `register_fast`.
    let small_wasm = wasm_mod(&[
        sec(1, &[1, 0x60, 0, 1, 0x7f]),
        sec(3, &[1, 0]),
        sec(7, &[1, 1, b'f', 0x00, 0]),
        sec(10, &{
            let mut c = vec![1];
            c.extend_from_slice(&body(&[], &[0x41, 0x01, 0x41, 0x02, 0x6a]));
            c
        }),
    ]);
    let mut cfg = Config::default();
    cfg.limits.fuel = Some(1);
    let engine = Engine::with_execution_policy(cfg, ExecutionPolicy::Register).unwrap();
    let module = engine.compile(&small_wasm).unwrap();
    let mut store = Store::new(&engine);
    let inst = Linker::new(&engine)
        .instantiate(&mut store, &module)
        .unwrap();
    let External::Func(f) = inst.export(&store, "f").unwrap() else {
        panic!()
    };
    assert_eq!(
        store.invoke(f, &[]).unwrap_err().kind,
        ErrorKind::ResourceLimit
    );
    assert!(
        module.data.register_fast[0].get().is_none(),
        "zero-remaining-fuel call must decline without compiling uncached body"
    );
}

#[test]
fn fast_register_ref_ops_gc_root_survival_and_reentry_parity() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct DropFlag(Arc<AtomicBool>);
    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    // Types:
    //  0: (externref, i32) -> (i32, externref)   [entry & tail callee]
    //  1: (i32) -> i32                           [host gc_and_reenter]
    //  2: (externref) -> externref               [nested re-entry & indirect callee]
    //  3: (funcref, i32) -> i32                  [ref.as_non_null / table / eq / traps]
    //  4: (i32) -> (i32, externref)              [block signature for multi-value ref br]
    let mut type_sec = vec![5];
    type_sec.extend_from_slice(&[0x60, 2, 0x6f, 0x7f, 2, 0x7f, 0x6f]); // type 0
    type_sec.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x7f]); // type 1
    type_sec.extend_from_slice(&[0x60, 1, 0x6f, 1, 0x6f]); // type 2
    type_sec.extend_from_slice(&[0x60, 2, 0x70, 0x7f, 1, 0x7f]); // type 3
    type_sec.extend_from_slice(&[0x60, 1, 0x7f, 2, 0x7f, 0x6f]); // type 4

    // Import 0: env.gc_and_reenter : type 1
    let mut imp_sec = vec![1];
    imp_sec.extend_from_slice(&[3, b'e', b'n', b'v', 2, b'g', b'c', 0x00, 1]);

    // Defined functions (indices 1..=4):
    //  func 1 (body 0): type 0  ("entry")
    //  func 2 (body 1): type 2  ("nested")
    //  func 3 (body 2): type 0  ("tail_target")
    //  func 4 (body 3): type 3  ("ref_edge")
    let func_sec = vec![4, 0, 2, 0, 3];

    // Tables:
    //  table 0: externref, min 4
    //  table 1: funcref, min 4
    let tab_sec = vec![2, 0x6f, 0x00, 4, 0x70, 0x00, 4];

    // Globals:
    //  global 0: mut externref = ref.null extern
    let glob_sec = vec![1, 0x6f, 0x01, 0xd0, 0x6f, 0x0b];

    // Exports: "entry" -> 1, "nested" -> 2, "ref_edge" -> 4
    let mut exp_sec = vec![3];
    exp_sec.extend_from_slice(&[5, b'e', b'n', b't', b'r', b'y', 0x00, 1]);
    exp_sec.extend_from_slice(&[6, b'n', b'e', b's', b't', b'e', b'd', 0x00, 2]);
    exp_sec.extend_from_slice(&[8, b'r', b'e', b'f', b'_', b'e', b'd', b'g', b'e', 0x00, 4]);

    // Element section: active table 1 offset 0 -> [func 2] (also declares func 2 & 3 for ref.func!)
    let mut elem_sec = vec![2];
    // Active elem for table 1 at offset 0: [func 2]
    elem_sec.extend_from_slice(&[0x02, 1, 0x41, 0x00, 0x0b, 0x00, 1, 2]);
    // Declarative elem for func 3 (so `ref.func 3` is valid)
    elem_sec.extend_from_slice(&[0x03, 0x00, 1, 3]);

    // Body 0 (func 1, "entry"): (local 0: externref, local 1: i32) -> (i32, externref)
    // Locals: 1 externref (local 2)
    // 1) local.set 2 = local.get 0 (keep a local ref copy)
    // 2) table.set 0[1] = local.get 0; global.set 0 = table.get 0[1]
    // 3) push local.get 0 onto operand stack, THEN call host func 0 (gc_and_reenter)
    //    -> forces clean bailout + materialize_all with ref LIVE in BOTH local 2 and operand stack!
    // 4) after host returns i32, use typed select (0x1c, 1, externref) between stack ref and global.get 0
    // 5) call_indirect table 1 type 2 (func 2 "nested") passing selected externref
    // 6) multi-value block returning (i32, externref) via br_if / br_table
    // 7) return_call func 3 ("tail_target")
    let body0 = body(
        &[(1, 0x6f)],
        &[
            // local.set 2 = local.get 0
            0x20, 0x00, 0x21, 0x02, // table.set 0[1] = local.get 2
            0x41, 0x01, 0x20, 0x02, 0x26, 0x00, // global.set 0 = table.get 0[1]
            0x41, 0x01, 0x25, 0x00, 0x24, 0x00,
            // clear table 0[1] and global 0 BEFORE host collect so ONLY stack + local 2 root the externref!
            0x41, 0x01, 0xd0, 0x6f, 0x26, 0x00, 0xd0, 0x6f, 0x24, 0x00,
            // push local.get 0 onto operand stack (stays live across host call!)
            0x20, 0x00, // call host env.gc(local.get 1)
            0x20, 0x01, 0x10, 0x00,
            // stack: [externref_on_stack, host_i32]
            // local.set 1 = host_i32
            0x21, 0x01, // push local.get 2, push local.get 1, typed select externref
            0x20, 0x02, 0x20, 0x01, 0x1c, 0x01, 0x6f,
            // call_indirect table 1 type 2 (idx 0 -> func 2 "nested")
            0x41, 0x00, 0x11, 0x02, 0x01, // local.tee 2
            0x22, 0x02,
            // multi-value block (type 4: i32 -> (i32, externref))
            0x1a, // drop tee copy
            0x20, 0x01, // push i32 param to block
            0x02, 0x04, // block (type 4)
            // stack inside block: [i32]
            0x20, 0x02, // push externref -> stack: [i32, externref]
            // br_if 0 if local.get 1 != 0
            0x20, 0x01, 0x0d, 0x00,
            // fallthrough if local.get 1 == 0: drop ref, push ref.null extern
            0x1a, 0xd0, 0x6f, 0x0b, // end block -> stack: [i32, externref]
            // swap order to (externref, i32) for tail call to func 3:
            0x21, 0x02, // save externref in local 2
            0x21, 0x01, // save i32 in local 1
            0x20, 0x02, // arg 0: externref
            0x20, 0x01, // arg 1: i32
            0x12, 0x03, // return_call func 3
        ],
    );

    // Body 1 (func 2, "nested"): (externref) -> externref
    // Exercises ref.is_null, select, table.set/get, global.set/get without host bailout!
    let body1 = body(
        &[],
        &[
            // table.set 0[2] = local.get 0
            0x41, 0x02, 0x20, 0x00, 0x26, 0x00, // global.set 0 = table.get 0[2]
            0x41, 0x02, 0x25, 0x00, 0x24, 0x00,
            // return select(global.get 0, ref.null extern, i32.eqz(ref.is_null(local.get 0)))
            0x23, 0x00, 0xd0, 0x6f, 0x20, 0x00, 0xd1, 0x45, 0x1c, 0x01, 0x6f,
            // clear table 0[2] and global 0 so no extra root remains
            0x21, 0x00, 0x41, 0x02, 0xd0, 0x6f, 0x26, 0x00, 0xd0, 0x6f, 0x24, 0x00, 0x20, 0x00,
        ],
    );

    // Body 2 (func 3, "tail_target"): (externref, i32) -> (i32, externref)
    let body2 = body(
        &[],
        &[
            // push (i32 + (ref.is_null(arg0) ? 10 : 1), arg0)
            0x20, 0x01, 0x41, 0x0a, 0x41, 0x01, 0x20, 0x00, 0xd1, 0x1b, 0x6a, 0x20, 0x00,
        ],
    );

    // Body 3 (func 4, "ref_edge"): (funcref, i32) -> i32
    // mode 0: ref.as_non_null(arg0) -> returns 7 (traps on null!)
    // mode 1: table.get 1[99] -> traps OOB!
    // mode 2: table.set 1[99] = ref.func 3 -> traps OOB!
    // mode 3: ref.eq on eqref nulls + ref.func + ref.is_null
    let body3 = body(
        &[(1, 0x70)],
        &[
            // if mode == 0: ref.as_non_null(local 0); return 7
            0x20, 0x01, 0x45, 0x04, 0x40, 0x20, 0x00, 0xd4, 0x1a, 0x41, 0x07, 0x0f, 0x0b,
            // if mode == 1: table.get 1[99]; drop; return 1
            0x20, 0x01, 0x41, 0x01, 0x46, 0x04, 0x40, 0x41, 0xe3, 0x00, 0x25, 0x01, 0x1a, 0x41,
            0x01, 0x0f, 0x0b, // if mode == 2: table.set 1[99] = ref.func 3; return 2
            0x20, 0x01, 0x41, 0x02, 0x46, 0x04, 0x40, 0x41, 0xe3, 0x00, 0xd2, 0x03, 0x26, 0x01,
            0x41, 0x02, 0x0f, 0x0b,
            // mode 3: ref.func 3 -> local 2, check !is_null && ref.eq(null eq, null eq)
            0xd2, 0x03, 0x21, 0x02, 0x20, 0x02, 0xd1, 0x45, // 1
            0xd0, 0x6d, 0xd0, 0x6d, 0xd3, // ref.eq(ref.null eq, ref.null eq) == 1
            0x6a, // 2
            0xd0, 0x71, 0xd0, 0x6d, 0xd3, // ref.eq(ref.null none, ref.null eq) == 1
            0x6a, // 3
        ],
    );

    let mut code_sec = vec![4];
    code_sec.extend_from_slice(&body0);
    code_sec.extend_from_slice(&body1);
    code_sec.extend_from_slice(&body2);
    code_sec.extend_from_slice(&body3);

    let wasm = wasm_mod(&[
        sec(1, &type_sec),
        sec(2, &imp_sec),
        sec(3, &func_sec),
        sec(4, &tab_sec),
        sec(6, &glob_sec),
        sec(7, &exp_sec),
        sec(9, &elem_sec),
        sec(10, &code_sec),
    ]);

    // 1) Verify admission AND GC root survival across host `store.collect()` + nested re-entry!
    let mut cfg = Config::default();
    cfg.features.gc = true;
    cfg.features.function_references = true;
    cfg.features.tail_call = true;
    let reg_engine = Engine::with_execution_policy(cfg.clone(), ExecutionPolicy::Register).unwrap();
    let reg_mod = reg_engine.compile(&wasm).unwrap();
    for b in 0..4 {
        assert!(
            is_admitted(&reg_mod, b),
            "ref-bearing body {b} must be admitted to register fast tier"
        );
    }

    let dropped = Arc::new(AtomicBool::new(false));
    let reentered = Arc::new(AtomicUsize::new(0));
    let nested_slot: Arc<std::sync::Mutex<Option<crate::Func>>> =
        Arc::new(std::sync::Mutex::new(None));
    let mut store = Store::new(&reg_engine);
    let mut linker = Linker::new(&reg_engine);
    let dropped_cb = Arc::clone(&dropped);
    let reentered_cb = Arc::clone(&reentered);
    let nested_cb = Arc::clone(&nested_slot);
    let host_gc = store
        .create_host_func_with_caller(
            wtime_types::FuncType::new(vec![ValType::I32], vec![ValType::I32]),
            move |caller, args| {
                let Value::I32(x) = args[0] else {
                    return Err(trap("bad arg"));
                };
                // Trigger full GC while outer register frame holds owned externref in local + stack!
                caller.store.collect()?;
                assert!(
                    !dropped_cb.load(Ordering::SeqCst),
                    "owned externref rooted in register frame must NOT be collected during host callback"
                );
                // Re-enter a register-admitted ref function from inside the host callback!
                if let Some(nf) = *nested_cb.lock().unwrap() {
                    let tmp = caller.store.create_extern_ref(999)?;
                    let out = caller.store.invoke(nf, &[tmp])?;
                    assert_eq!(out, RunOutcome::Returned(vec![tmp]));
                    assert!(
                        caller.store.fast_ref_bank.is_empty(),
                        "nested fast::run must clear fast_ref_bank before returning"
                    );
                    reentered_cb.fetch_add(1, Ordering::SeqCst);
                }
                Ok(vec![Value::I32(x + 5)])
            },
        )
        .unwrap();
    linker.define("env", "gc", External::Func(host_gc)).unwrap();
    let inst = linker.instantiate(&mut store, &reg_mod).unwrap();
    let External::Func(f_entry) = inst.export(&store, "entry").unwrap() else {
        panic!()
    };
    let External::Func(f_nested) = inst.export(&store, "nested").unwrap() else {
        panic!()
    };
    *nested_slot.lock().unwrap() = Some(f_nested);

    let owned = store
        .create_owned_extern_ref(77, DropFlag(Arc::clone(&dropped)))
        .unwrap();
    // Release published roots so ONLY the invocation argument / active frame keeps `owned` alive!
    store.release_published(&[owned]);
    let out = store.invoke(f_entry, &[owned, Value::I32(10)]).unwrap();
    assert_eq!(
        out,
        RunOutcome::Returned(vec![Value::I32(16), owned]),
        "entry must return exact (i32, externref)"
    );
    assert_eq!(reentered.load(Ordering::SeqCst), 1);
    assert!(
        !dropped.load(Ordering::SeqCst),
        "returned published externref must still be live"
    );
    assert!(
        store.fast_ref_bank.is_empty(),
        "pooled fast_ref_bank must be empty after return"
    );
    // Now release published results and collect: proves zero leaked refs in `fast_ref_bank`!
    store.release_published(&[owned]);
    store.collect().unwrap();
    assert!(
        dropped.load(Ordering::SeqCst),
        "owned externref must be reclaimed once published results are released (no stale pool leak)"
    );

    // 2) Fuel-prefix parity across `Decoded` vs `Register` for `ref_edge` (all modes including null & OOB traps)!
    for (mode, fref) in [
        (0, Value::Ref(RefValue::Null(crate::HeapType::Func))),
        (1, Value::Ref(RefValue::Null(crate::HeapType::Func))),
        (2, Value::Ref(RefValue::Null(crate::HeapType::Func))),
        (3, Value::Ref(RefValue::Null(crate::HeapType::Func))),
    ] {
        for fuel_limit in 0u64..=40 {
            let mut pair = Vec::with_capacity(2);
            for policy in [ExecutionPolicy::Decoded, ExecutionPolicy::Register] {
                let mut fcfg = Config::default();
                fcfg.features.gc = true;
                fcfg.features.function_references = true;
                fcfg.features.tail_call = true;
                fcfg.limits.fuel = Some(fuel_limit);
                let eng = Engine::with_execution_policy(fcfg, policy).unwrap();
                let m = eng.compile(&wasm).unwrap();
                let mut st = Store::new(&eng);
                let mut lnk = Linker::new(&eng);
                let hfn = st
                    .create_host_func_with_caller(
                        wtime_types::FuncType::new(vec![ValType::I32], vec![ValType::I32]),
                        |_c, a| Ok(vec![a[0]]),
                    )
                    .unwrap();
                lnk.define("env", "gc", External::Func(hfn)).unwrap();
                let ins = lnk.instantiate(&mut st, &m).unwrap();
                let External::Func(fe) = ins.export(&st, "ref_edge").unwrap() else {
                    panic!()
                };
                let r = st.invoke(fe, &[fref, Value::I32(mode)]);
                if policy == ExecutionPolicy::Register {
                    assert!(st.fast_ref_bank.is_empty());
                }
                pair.push((
                    r.map_err(|e| (e.kind, e.trap_code, e.message)),
                    st.current_fuel,
                ));
            }
            assert_eq!(
                pair[0], pair[1],
                "ref_edge parity mismatch for mode={mode}, fuel={fuel_limit}"
            );
        }
    }
}

#[test]
fn fast_register_superinstructions_and_pure_leaf_parity() {
    // Types:
    //  0: (f64, f64, f64) -> f64         ("fma_check": acc + a * b)
    //  1: (f64, f64, f64) -> f64         ("fma_rev": (a * b) + acc)
    //  2: (i32, i32, i32) -> i32         ("scaled_mem": tests AddShl/ShlImm wrap + local mutation flush)
    //  3: (i32, i32) -> i64              ("scaled_i64": tests LoadI64Shl3Add/StoreI64Shl3Add/LoadI64AddAddr)
    //  4: (i32) -> (i32, i64)            ("multi_leaf": pure_leaf multi-result)
    //  5: () -> ()                       ("void_leaf": pure_leaf 0-result)
    let mut type_sec = vec![6];
    type_sec.extend_from_slice(&[0x60, 3, 0x7c, 0x7c, 0x7c, 1, 0x7c]); // 0
    type_sec.extend_from_slice(&[0x60, 3, 0x7c, 0x7c, 0x7c, 1, 0x7c]); // 1
    type_sec.extend_from_slice(&[0x60, 3, 0x7f, 0x7f, 0x7f, 1, 0x7f]); // 2
    type_sec.extend_from_slice(&[0x60, 2, 0x7f, 0x7f, 1, 0x7e]); // 3
    type_sec.extend_from_slice(&[0x60, 1, 0x7f, 2, 0x7f, 0x7e]); // 4
    type_sec.extend_from_slice(&[0x60, 0, 0]); // 5

    let func_sec = vec![6, 0, 1, 2, 3, 4, 5];
    let mem_sec = vec![1, 0x00, 1]; // 1 page (64 KiB)

    let mut exp_sec = vec![6];
    for (idx, name) in [
        "fma_check",
        "fma_rev",
        "scaled_mem",
        "scaled_i64",
        "multi_leaf",
        "void_leaf",
    ]
    .iter()
    .enumerate()
    {
        exp_sec.push(name.len() as u8);
        exp_sec.extend_from_slice(name.as_bytes());
        exp_sec.push(0x00);
        exp_sec.push(idx as u8);
    }

    // func 0 ("fma_check"): local.get 0 + (local.get 1 * local.get 2) -> exercises F64MulAdd + pure_leaf!
    let b0 = body(&[], &[0x20, 0x00, 0x20, 0x01, 0x20, 0x02, 0xa2, 0xa0]);
    // func 1 ("fma_rev"): (local.get 1 * local.get 2) + local.get 0 -> must preserve prod-first NaN order!
    let b1 = body(&[], &[0x20, 0x01, 0x20, 0x02, 0xa2, 0x20, 0x00, 0xa0]);
    // func 2 ("scaled_mem"): (base: i32, idx: i32, val: i32) -> i32
    //  - stores val at (base + (idx << 2)) via StoreI32Shl2Add
    //  - stores (val ^ 0x55) at (idx * 4 + offset 4) via StoreI32Shl2
    //  - pushes lazy (base + (idx << 2)) onto stack, MUTATES base & idx BEFORE i32.load -> tests flush_local!
    //  - returns sum of both loads!
    let b2 = body(
        &[(1, 0x7f)],
        &[
            // StoreI32Shl2Add: mem[base + (idx << 2)] = val
            0x20, 0x00, 0x20, 0x01, 0x41, 0x02, 0x74, 0x6a, 0x20, 0x02, 0x36, 0x02, 0x00,
            // StoreI32Shl2 (via i32.mul 4): mem[(idx * 4) + 4] = val ^ 0x55
            0x20, 0x01, 0x41, 0x04, 0x6c, 0x20, 0x02, 0x41, 0xd5, 0x00, 0x73, 0x36, 0x02, 0x04,
            // Push lazy AddShl(base, idx, 2) onto stack, THEN mutate local 0 and local 1!
            0x20, 0x00, 0x20, 0x01, 0x41, 0x02, 0x74, 0x6a, 0x41, 0x7f, 0x21,
            0x00, // local.set 0 = 127 (must flush lazy AddShl first!)
            0x41, 0x7f, 0x21, 0x01, // local.set 1 = 127
            0x28, 0x02, 0x00, // i32.load from flushed original address!
            0x21, 0x03,
            // LoadI32Shl2Add on mutated locals (127 + (127 << 2) = 635) + original loaded value
            0x20, 0x00, 0x20, 0x01, 0x41, 0x02, 0x74, 0x6a, 0x28, 0x02, 0x00, 0x20, 0x03, 0x6a,
        ],
    );
    // func 3 ("scaled_i64"): (base: i32, idx: i32) -> i64
    // Exercises StoreI64Shl3Add, LoadI64Shl3Add, and LoadI64AddAddr!
    let b3 = body(
        &[],
        &[
            // mem64[base + (idx << 3)] = 0x1122334455667788
            0x20, 0x00, 0x20, 0x01, 0x41, 0x03, 0x74, 0x6a, 0x42, 0x88, 0xef, 0x99, 0xab, 0xc4,
            0xe6, 0xa8, 0x89, 0x11, // i64.const
            0x37, 0x03, 0x00, // LoadI64Shl3Add
            0x20, 0x00, 0x20, 0x01, 0x41, 0x03, 0x74, 0x6a, 0x29, 0x03, 0x00,
            // LoadI64AddAddr (base + (idx * 8) where idx*8 is materialized via i32.mul 16 >> 1)
            0x20, 0x00, 0x20, 0x01, 0x41, 0x10, 0x6c, 0x41, 0x01, 0x76, 0x6a, 0x29, 0x03, 0x00,
            0x7c, // i64.add
        ],
    );
    // func 4 ("multi_leaf"): (x: i32) -> (i32, i64)
    let b4 = body(
        &[],
        &[
            0x20, 0x00, 0x41, 0x07, 0x6a, 0x20, 0x00, 0xac, 0x42, 0x03, 0x7c,
        ],
    );
    // func 5 ("void_leaf"): () -> ()
    let b5 = body(&[], &[]);

    let mut code_sec = vec![6];
    for b in [&b0, &b1, &b2, &b3, &b4, &b5] {
        code_sec.extend_from_slice(b);
    }

    let wasm = wasm_mod(&[
        sec(1, &type_sec),
        sec(3, &func_sec),
        sec(5, &mem_sec),
        sec(7, &exp_sec),
        sec(10, &code_sec),
    ]);

    // Verify `pure_leaf` classification on unfueled Register engine!
    let reg_eng =
        Engine::with_execution_policy(Config::default(), ExecutionPolicy::Register).unwrap();
    let reg_mod = reg_eng.compile(&wasm).unwrap();
    assert!(get_or_compile_ref(&reg_mod, 0).unwrap().pure_leaf);
    assert!(get_or_compile_ref(&reg_mod, 1).unwrap().pure_leaf);
    assert!(!get_or_compile_ref(&reg_mod, 2).unwrap().pure_leaf);
    assert!(get_or_compile_ref(&reg_mod, 4).unwrap().pure_leaf);
    assert!(get_or_compile_ref(&reg_mod, 5).unwrap().pure_leaf);

    // 1) F64MulAdd two-rounding IEEE-754 + signed zero + dual-NaN payload parity!
    let one_plus_eps = f64::from_bits(1.0_f64.to_bits() + 1);
    let one_minus_eps = f64::from_bits(1.0_f64.to_bits() - 1);
    let qnan1 = 0x7ff8_0000_0000_0001_u64;
    let qnan2 = 0x7ff8_0000_0000_0002_u64;
    let fma_cases = [
        (
            (-1.0_f64).to_bits(),
            one_plus_eps.to_bits(),
            one_minus_eps.to_bits(),
        ),
        (
            (-0.0_f64).to_bits(),
            (-0.0_f64).to_bits(),
            1.0_f64.to_bits(),
        ),
        (qnan1, qnan2, 1.0_f64.to_bits()),
        (qnan2, qnan1, 1.0_f64.to_bits()),
    ];
    for fname in ["fma_check", "fma_rev"] {
        for (acc, a, b) in fma_cases {
            let mut pair = Vec::new();
            for policy in [ExecutionPolicy::Decoded, ExecutionPolicy::Register] {
                let eng = Engine::with_execution_policy(Config::default(), policy).unwrap();
                let m = eng.compile(&wasm).unwrap();
                let mut st = Store::new(&eng);
                let ins = Linker::new(&eng).instantiate(&mut st, &m).unwrap();
                let External::Func(f) = ins.export(&st, fname).unwrap() else {
                    panic!()
                };
                pair.push(
                    st.invoke(f, &[Value::F64(acc), Value::F64(a), Value::F64(b)])
                        .unwrap(),
                );
            }
            assert_eq!(pair[0], pair[1], "{fname} bit-exact parity mismatch");
        }
    }

    // 2) Scaled memory superinstructions: 32-bit wrap-around + local mutation flush + OOB fuel prefix!
    let mem_cases = [
        (0i32, 3i32, 0x1234_5678i32),
        // 32-bit wrap-around: base = 0xffff_fffc (-4), idx = 1 => (-4 + 4) as u32 = 0!
        (-4i32, 1i32, 0x0bad_f00di32),
        // OOB trap case: base = 65536, idx = 1
        (65536i32, 1i32, 99i32),
    ];
    for (base, idx, val) in mem_cases {
        for fuel in [
            None,
            Some(0),
            Some(1),
            Some(5),
            Some(12),
            Some(20),
            Some(30),
            Some(60),
        ] {
            let mut pair = Vec::new();
            for policy in [ExecutionPolicy::Decoded, ExecutionPolicy::Register] {
                let mut c = Config::default();
                c.limits.fuel = fuel;
                let eng = Engine::with_execution_policy(c, policy).unwrap();
                let m = eng.compile(&wasm).unwrap();
                let mut st = Store::new(&eng);
                let ins = Linker::new(&eng).instantiate(&mut st, &m).unwrap();
                let External::Func(f2) = ins.export(&st, "scaled_mem").unwrap() else {
                    panic!()
                };
                let External::Func(f3) = ins.export(&st, "scaled_i64").unwrap() else {
                    panic!()
                };
                let r2 = st
                    .invoke(f2, &[Value::I32(base), Value::I32(idx), Value::I32(val)])
                    .map_err(|e| (e.kind, e.trap_code, e.message));
                let f2_rem = st.current_fuel;
                let r3 = st
                    .invoke(f3, &[Value::I32(base), Value::I32(idx)])
                    .map_err(|e| (e.kind, e.trap_code, e.message));
                let f3_rem = st.current_fuel;
                pair.push((r2, f2_rem, r3, f3_rem));
            }
            assert_eq!(
                pair[0], pair[1],
                "scaled mem parity mismatch for base={base}, idx={idx}, fuel={fuel:?}"
            );
        }
    }

    // 3) Pure leaf zero-frame entry: multi-result, void-result, error parity, and cancellation!
    let mut st = Store::new(&reg_eng);
    let ins = Linker::new(&reg_eng)
        .instantiate(&mut st, &reg_mod)
        .unwrap();
    let External::Func(f_multi) = ins.export(&st, "multi_leaf").unwrap() else {
        panic!()
    };
    let External::Func(f_void) = ins.export(&st, "void_leaf").unwrap() else {
        panic!()
    };
    assert_eq!(
        st.invoke(f_multi, &[Value::I32(-10)]).unwrap(),
        RunOutcome::Returned(vec![Value::I32(-3), Value::I64(-7)])
    );
    assert_eq!(
        st.invoke(f_void, &[]).unwrap(),
        RunOutcome::Returned(vec![])
    );
    // Wrong argument type / count must fall through to canonical error!
    assert_eq!(
        st.invoke(f_multi, &[Value::I64(1)]).unwrap_err().kind,
        ErrorKind::Host
    );
    assert_eq!(st.invoke(f_multi, &[]).unwrap_err().kind, ErrorKind::Host);
    // Cancellation must still be honored before leaf execution!
    st.cancellation_token().cancel();
    assert_eq!(
        st.invoke(f_multi, &[Value::I32(1)]).unwrap_err().kind,
        ErrorKind::ResourceLimit
    );
}

#[test]
fn fast_register_store_peephole_lhs_imm_no_clobber_and_exact_func_import() {
    // 1) Regression for commutative LHS immediate in StoreI32Shl2 / StoreI32AddImm:
    //    `i32.const 4; local.get 0; i32.const 1; i32.add; i32.mul; i32.const 99; i32.store`
    //    and `i32.const 16; local.get 0; i32.const 1; i32.add; i32.add; i32.const 77; i32.store`
    //    must not let `mat(val)` overwrite the popped `idx` / `base_reg` temp slot!
    let type_sec = vec![1, 0x60, 1, 0x7f, 0];
    let func_sec = vec![1, 0];
    let mem_sec = vec![1, 0x00, 1];
    let exp_sec = vec![2, 3, b'b', b'u', b'g', 0x00, 0, 1, b'm', 0x02, 0];
    let b0 = body(
        &[],
        &[
            // mem[((x + 1) * 4)] = 99
            0x41, 0x04, 0x20, 0x00, 0x41, 0x01, 0x6a, 0x6c, 0x41, 0xe3, 0x00, 0x36, 0x02, 0x00,
            // mem[(16 + (x + 1))] = 77
            0x41, 0x10, 0x20, 0x00, 0x41, 0x01, 0x6a, 0x6a, 0x41, 0xcd, 0x00, 0x36, 0x02, 0x00,
        ],
    );
    let mut code_sec = vec![1];
    code_sec.extend_from_slice(&b0);
    let wasm = wasm_mod(&[
        sec(1, &type_sec),
        sec(3, &func_sec),
        sec(5, &mem_sec),
        sec(7, &exp_sec),
        sec(10, &code_sec),
    ]);
    let mut imgs = Vec::new();
    for policy in [ExecutionPolicy::Decoded, ExecutionPolicy::Register] {
        let eng = Engine::with_execution_policy(Config::default(), policy).unwrap();
        let m = eng.compile(&wasm).unwrap();
        let mut st = Store::new(&eng);
        let ins = Linker::new(&eng).instantiate(&mut st, &m).unwrap();
        let External::Func(f) = ins.export(&st, "bug").unwrap() else {
            panic!()
        };
        let External::Memory(mem) = ins.export(&st, "m").unwrap() else {
            panic!()
        };
        st.invoke(f, &[Value::I32(0)]).unwrap();
        let bytes = st.read_memory(mem, 0, 512).unwrap();
        assert_eq!(&bytes[4..8], &99i32.to_le_bytes());
        assert_eq!(&bytes[17..21], &77i32.to_le_bytes());
        imgs.push(bytes);
    }
    assert_eq!(imgs[0], imgs[1]);

    // 2) Regression for `declared_func_type` with `ImportKind::ExactFunc`:
    //    Import 0 is exact func type 0 `(i32) -> i32`, defined func 1 is type 1 `(i64) -> i64`.
    //    Calling func 0 and taking `ref.func 1` must resolve exact signatures!
    let exact_wasm = wasm_mod(&[
        sec(1, &[2, 0x60, 1, 0x7f, 1, 0x7f, 0x60, 1, 0x7e, 1, 0x7e]),
        // Import 0: env.f : exact func (0x20 <typeidx=0>)
        sec(2, &[1, 3, b'e', b'n', b'v', 1, b'f', 0x20, 0x00]),
        sec(3, &[1, 1]), // defined func 1 -> type 1: (i64) -> i64
        sec(7, &[1, 1, b'g', 0x00, 1]),
        sec(9, &[1, 0x03, 0x00, 1, 1]), // declarative elem for ref.func 1
        sec(10, &{
            let mut c = vec![1];
            // call 0 with i32(41), extend to i64, add arg0, check !ref.is_null(ref.func 1)
            c.extend_from_slice(&body(
                &[],
                &[
                    0x41, 0x29, 0x10, 0x00, 0xac, 0x20, 0x00, 0x7c, 0xd2, 0x01, 0xd1, 0x45, 0xac,
                    0x7c,
                ],
            ));
            c
        }),
    ]);
    let mut cfg = Config::default();
    cfg.features.custom_descriptors = true;
    cfg.features.gc = true;
    cfg.features.function_references = true;
    let eng = Engine::with_execution_policy(cfg, ExecutionPolicy::Register).unwrap();
    let m = eng.compile(&exact_wasm).unwrap();
    assert!(
        is_admitted(&m, 0),
        "function referencing ExactFunc import and ref.func 1 must be admitted"
    );
    let mut st = Store::new(&eng);
    let h = st
        .create_host_func_with_caller(
            wtime_types::FuncType::new(vec![ValType::I32], vec![ValType::I32]),
            |_c, a| {
                let Value::I32(n) = a[0] else {
                    return Err(trap("arg"));
                };
                Ok(vec![Value::I32(n + 1)])
            },
        )
        .unwrap();
    let mut lnk = Linker::new(&eng);
    lnk.define("env", "f", External::Func(h)).unwrap();
    let ins = lnk.instantiate(&mut st, &m).unwrap();
    let External::Func(fg) = ins.export(&st, "g").unwrap() else {
        panic!()
    };
    assert_eq!(
        st.invoke(fg, &[Value::I64(10)]).unwrap(),
        RunOutcome::Returned(vec![Value::I64(53)])
    );
}

#[test]
fn fast_register_skips_eager_legacy_prepared_module() {
    let wasm = wasm_mod(&[
        sec(1, &[1, 0x60, 1, 0x7f, 1, 0x7f]),
        sec(3, &[1, 0]),
        sec(7, &[1, 1, b'f', 0, 0]),
        sec(10, &{
            let mut c = vec![1];
            c.extend_from_slice(&body(&[], &[0x20, 0, 0x41, 1, 0x6a]));
            c
        }),
    ]);
    let eng = Engine::with_execution_policy(Config::default(), ExecutionPolicy::Register).unwrap();
    let m = eng.compile(&wasm).unwrap();
    assert!(
        m.data.register.is_none(),
        "non-diagnostic register-executor compile must skip dead legacy PreparedModule::prepare"
    );
    assert!(is_admitted(&m, 0));
}

#[test]
fn fast_register_host_call_stays_fast_with_reentry_gc_roots_traps_exceptions_and_fuel() {
    // Module with:
    //  type 0: (i32) -> i32
    //  type 1: (externref, i32) -> (externref, i32)
    //  type 2: () -> i32
    //  import 0: env.host_step : (i32) -> i32
    //  import 1: env.host_gc : (externref, i32) -> (externref, i32)
    //  import 2: env.host_boom : () -> i32
    //  func 3 ("loop_host"): (n: i32) -> i32
    //    loops n times calling host_step, accumulating mem0[0] + result, writing mem0[0]
    //  func 4 ("tail_host"): (x: i32) -> i32
    //    return_call 0 (tail call to host_step)
    //  func 5 ("call_tail_host"): (x: i32) -> i32
    //    call 4; i32.const 10; i32.add  (fast caller -> fast tail host -> fast caller!)
    //  func 6 ("gc_host"): (r: externref, n: i32) -> i32
    //    keeps `r` in local 0 AND on operand stack across `call 1` (host runs GC + re-enters Wasm!),
    //    then checks both returned externref and preserved stack/local externref are non-null!
    //  func 7 ("call_boom"): () -> i32
    //    call 2 (host re-enters func 8 which traps, OR host returns an exception!)
    //  func 8 ("inner_trap"): () -> i32
    //    unreachable
    //  func 9 ("inner_add"): (x: i32) -> i32
    //    x + 7
    let mut type_sec = vec![4];
    type_sec.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x7f]); // 0
    type_sec.extend_from_slice(&[0x60, 2, 0x6f, 0x7f, 2, 0x6f, 0x7f]); // 1
    type_sec.extend_from_slice(&[0x60, 0, 1, 0x7f]); // 2
    type_sec.extend_from_slice(&[0x60, 2, 0x6f, 0x7f, 1, 0x7f]); // 3

    let mut imp_sec = vec![3];
    for (name, ty) in [("host_step", 0u8), ("host_gc", 1u8), ("host_boom", 2u8)] {
        imp_sec.push(3);
        imp_sec.extend_from_slice(b"env");
        imp_sec.push(name.len() as u8);
        imp_sec.extend_from_slice(name.as_bytes());
        imp_sec.push(0x00);
        imp_sec.push(ty);
    }

    let func_sec = vec![7, 0, 0, 0, 3, 2, 2, 0];
    let mem_sec = vec![1, 0x00, 1];
    let mut exp_sec = vec![8];
    for (name, kind, idx) in [
        ("loop_host", 0u8, 3u8),
        ("tail_host", 0, 4),
        ("call_tail_host", 0, 5),
        ("gc_host", 0, 6),
        ("call_boom", 0, 7),
        ("inner_trap", 0, 8),
        ("inner_add", 0, 9),
        ("mem", 2, 0),
    ] {
        exp_sec.push(name.len() as u8);
        exp_sec.extend_from_slice(name.as_bytes());
        exp_sec.push(kind);
        exp_sec.push(idx);
    }

    // func 3 (body 0): (n: i32) -> i32; locals: 1=acc, 2=i
    let b0 = body(
        &[(2, 0x7f)],
        &[
            0x02, 0x40, // block
            0x03, 0x40, // loop
            0x20, 0x02, 0x20, 0x00, 0x4e, 0x0d, 0x01, // if i >=s n break
            // acc += host_step(i) + mem0[0]
            0x20, 0x01, 0x20, 0x02, 0x10, 0x00, 0x41, 0x00, 0x28, 0x02, 0x00, 0x6a, 0x6a, 0x21,
            0x01, // mem0[0] = acc
            0x41, 0x00, 0x20, 0x01, 0x36, 0x02, 0x00, // i += 1; br 0
            0x20, 0x02, 0x41, 0x01, 0x6a, 0x21, 0x02, 0x0c, 0x00, 0x0b, 0x0b, 0x20, 0x01,
        ],
    );
    // func 4 (body 1): return_call 0
    let b1 = body(&[], &[0x20, 0x00, 0x12, 0x00]);
    // func 5 (body 2): call 4; i32.const 10; i32.add
    let b2 = body(&[], &[0x20, 0x00, 0x10, 0x04, 0x41, 0x0a, 0x6a]);
    // func 6 (body 3): (r: externref, n: i32) -> i32
    // Push `r` onto stack (stays live on operand stack across call!), then push `(r, n)` and `call 1`.
    // Result on stack: [r_saved, r_ret, v_ret].
    // Verify `!ref.is_null(r_ret)` and `!ref.is_null(r_saved)` and `!ref.is_null(local 0)`, return v_ret + checks.
    let b3 = body(
        &[(1, 0x7f)],
        &[
            0x20, 0x00, // push r_saved onto operand stack
            0x20, 0x00, 0x20, 0x01, 0x10, 0x01, // call host_gc(r, n) -> (r_ret, v_ret)
            0x21, 0x02, // local 2 = v_ret
            0xd1, 0x45, // !is_null(r_ret)
            0x20, 0x02, 0x6a, 0x21, 0x02, // local 2 += !is_null(r_ret)
            0xd1, 0x45, // !is_null(r_saved)
            0x20, 0x02, 0x6a, 0x21, 0x02, // local 2 += !is_null(r_saved)
            0x20, 0x00, 0xd1, 0x45, // !is_null(local 0)
            0x20, 0x02, 0x6a,
        ],
    );
    // func 7 (body 4): call 2 (host_boom)
    let b4 = body(&[], &[0x10, 0x02]);
    // func 8 (body 5): unreachable
    let b5 = body(&[], &[0x00]);
    // func 9 (body 6): if x == 4 { drop(memory.grow(1)) }; x + 7
    let b6 = body(
        &[],
        &[
            0x20, 0x00, 0x41, 0x04, 0x46, 0x04, 0x40, 0x41, 0x01, 0x40, 0x00, 0x1a, 0x0b, 0x20,
            0x00, 0x41, 0x07, 0x6a,
        ],
    );

    let mut code_sec = vec![7];
    for b in [&b0, &b1, &b2, &b3, &b4, &b5, &b6] {
        code_sec.extend_from_slice(b);
    }
    let wasm = wasm_mod(&[
        sec(1, &type_sec),
        sec(2, &imp_sec),
        sec(3, &func_sec),
        sec(5, &mem_sec),
        sec(7, &exp_sec),
        sec(10, &code_sec),
    ]);

    // 1) Differential parity across Decoded vs Register for host calls, re-entry, memory grow in host,
    //    GC rooting across host calls, tail host calls, traps + backtraces, and uncaught host exceptions!
    let run_scenario = |policy: ExecutionPolicy, fuel_limit: Option<u64>| {
        let mut cfg = Config {
            features: FeatureSet::all_phase3_core(),
            ..Default::default()
        };
        cfg.limits.fuel = fuel_limit;
        let eng = Engine::with_execution_policy(cfg, policy).unwrap();
        let m = eng.compile(&wasm).unwrap();
        if policy == ExecutionPolicy::Register {
            for b in 0..7 {
                assert!(is_admitted(&m, b), "body {b} should be admitted");
                let f = get_or_compile_ref(&m, b).unwrap();
                assert!(
                    !f.ops.iter().any(|op| matches!(op, RegOp::Bail { .. })),
                    "body {b} must not emit RegOp::Bail"
                );
            }
        }
        let mut st = Store::new(&eng);
        let inner_add_slot: Arc<std::sync::Mutex<Option<crate::Func>>> =
            Arc::new(std::sync::Mutex::new(None));
        let inner_trap_slot: Arc<std::sync::Mutex<Option<crate::Func>>> =
            Arc::new(std::sync::Mutex::new(None));
        let mem_slot: Arc<std::sync::Mutex<Option<crate::Memory>>> =
            Arc::new(std::sync::Mutex::new(None));
        let boom_mode = Arc::new(std::sync::atomic::AtomicU8::new(0));
        let ex_tag = st.create_tag(crate::FuncType::default()).unwrap();

        let add_ref = inner_add_slot.clone();
        let mem_ref = mem_slot.clone();
        let host_step = st
            .create_host_func_with_caller(
                crate::FuncType::new(vec![ValType::I32], vec![ValType::I32]),
                move |caller, args| {
                    let Value::I32(x) = args[0] else {
                        return Err(trap("bad arg"));
                    };
                    // Re-enter Wasm (`inner_add`) AND grow memory 0 on iteration 2!
                    let f_add = add_ref.lock().unwrap().unwrap();
                    let RunOutcome::Returned(res) =
                        caller.store().invoke(f_add, &[Value::I32(x * 2)])?
                    else {
                        return Err(trap("unexpected outcome"));
                    };
                    if x == 2
                        && let Some(mem) = *mem_ref.lock().unwrap()
                    {
                        // Write into the newly grown page (grown inside `inner_add` when x*2 == 4)
                        // and also mutate offset 0 so the caller's next load must see fresh memory!
                        caller.store().write_memory(mem, 65536, &[42, 0, 0, 0])?;
                    }
                    Ok(res)
                },
            )
            .unwrap();

        let add_ref2 = inner_add_slot.clone();
        let host_gc = st
            .create_host_func_with_caller(
                crate::FuncType::new(
                    vec![ValType::EXTERNREF, ValType::I32],
                    vec![ValType::EXTERNREF, ValType::I32],
                ),
                move |caller, args| {
                    // Force a GC cycle while caller holds `externref` in local & operand stack!
                    let _ = caller.store().collect();
                    let f_add = add_ref2.lock().unwrap().unwrap();
                    let RunOutcome::Returned(res) = caller.store().invoke(f_add, &[args[1]])?
                    else {
                        return Err(trap("unexpected"));
                    };
                    Ok(vec![args[0], res[0]])
                },
            )
            .unwrap();

        let trap_ref = inner_trap_slot.clone();
        let mode_ref = boom_mode.clone();
        let host_boom = st
            .create_host_func_with_outcome(
                crate::FuncType::new(vec![], vec![ValType::I32]),
                move |caller, _| match mode_ref.load(std::sync::atomic::Ordering::Relaxed) {
                    0 => {
                        let f_trap = trap_ref.lock().unwrap().unwrap();
                        caller.store().invoke(f_trap, &[])
                    }
                    _ => {
                        let ex = caller.store().create_exception(ex_tag, &[])?;
                        Ok(RunOutcome::Exception(ex))
                    }
                },
            )
            .unwrap();

        let mut lnk = Linker::new(&eng);
        lnk.define("env", "host_step", External::Func(host_step))
            .unwrap();
        lnk.define("env", "host_gc", External::Func(host_gc))
            .unwrap();
        lnk.define("env", "host_boom", External::Func(host_boom))
            .unwrap();
        let ins = lnk.instantiate(&mut st, &m).unwrap();
        let External::Func(f_loop) = ins.export(&st, "loop_host").unwrap() else {
            panic!();
        };
        let External::Func(f_tail) = ins.export(&st, "tail_host").unwrap() else {
            panic!();
        };
        let External::Func(f_call_tail) = ins.export(&st, "call_tail_host").unwrap() else {
            panic!();
        };
        let External::Func(f_gc) = ins.export(&st, "gc_host").unwrap() else {
            panic!();
        };
        let External::Func(f_boom) = ins.export(&st, "call_boom").unwrap() else {
            panic!();
        };
        let External::Func(f_inner_trap) = ins.export(&st, "inner_trap").unwrap() else {
            panic!();
        };
        let External::Func(f_inner_add) = ins.export(&st, "inner_add").unwrap() else {
            panic!();
        };
        let External::Memory(mem_h) = ins.export(&st, "mem").unwrap() else {
            panic!();
        };
        *inner_add_slot.lock().unwrap() = Some(f_inner_add);
        *inner_trap_slot.lock().unwrap() = Some(f_inner_trap);
        *mem_slot.lock().unwrap() = Some(mem_h);

        let r_loop = st.invoke(f_loop, &[Value::I32(5)]);
        let f_after_loop = st.current_fuel;
        let r_tail = st.invoke(f_tail, &[Value::I32(11)]);
        let f_after_tail = st.current_fuel;
        let r_call_tail = st.invoke(f_call_tail, &[Value::I32(11)]);
        let f_after_call_tail = st.current_fuel;
        let ext = st.create_extern_ref(42).unwrap();
        let r_gc = st.invoke(f_gc, &[ext, Value::I32(100)]);
        let f_after_gc = st.current_fuel;

        boom_mode.store(0, std::sync::atomic::Ordering::Relaxed);
        let r_trap = st.invoke(f_boom, &[]);

        boom_mode.store(1, std::sync::atomic::Ordering::Relaxed);
        let r_exn = st.invoke(f_boom, &[]);

        (
            r_loop,
            f_after_loop,
            r_tail,
            f_after_tail,
            r_call_tail,
            f_after_call_tail,
            r_gc,
            f_after_gc,
            r_trap,
            matches!(r_exn, Ok(RunOutcome::Exception(_))),
        )
    };

    let dec = run_scenario(ExecutionPolicy::Decoded, None);
    let reg = run_scenario(ExecutionPolicy::Register, None);
    assert_eq!(dec.0, reg.0);
    assert_eq!(dec.2, reg.2);
    assert_eq!(dec.4, reg.4);
    assert_eq!(dec.6, reg.6);
    assert_eq!(
        dec.6.as_ref().unwrap(),
        &RunOutcome::Returned(vec![Value::I32(110)])
    );
    assert_eq!(dec.8, reg.8);
    let trap_err = reg.8.as_ref().unwrap_err();
    assert_eq!(trap_err.backtrace().len(), 2);
    assert_eq!(
        trap_err.backtrace()[0].func_name.as_deref(),
        Some("inner_trap")
    );
    assert_eq!(
        trap_err.backtrace()[1].func_name.as_deref(),
        Some("call_boom")
    );
    assert!(dec.9 && reg.9);

    // 2) Exact source-level fuel parity across EVERY fuel limit 0..=80 for host-calling loops!
    for fuel in 0..=80u64 {
        let dec_f = run_scenario(ExecutionPolicy::Decoded, Some(fuel));
        let reg_f = run_scenario(ExecutionPolicy::Register, Some(fuel));
        assert_eq!(
            dec_f.0, reg_f.0,
            "loop_host outcome mismatch at fuel={fuel}"
        );
        assert_eq!(
            dec_f.1, reg_f.1,
            "loop_host remaining fuel mismatch at fuel={fuel}"
        );
        assert_eq!(
            dec_f.2, reg_f.2,
            "tail_host outcome mismatch at fuel={fuel}"
        );
        assert_eq!(dec_f.3, reg_f.3, "tail_host fuel mismatch at fuel={fuel}");
        assert_eq!(
            dec_f.4, reg_f.4,
            "call_tail_host outcome mismatch at fuel={fuel}"
        );
        assert_eq!(
            dec_f.5, reg_f.5,
            "call_tail_host fuel mismatch at fuel={fuel}"
        );
        assert_eq!(dec_f.6, reg_f.6, "gc_host outcome mismatch at fuel={fuel}");
        assert_eq!(dec_f.7, reg_f.7, "gc_host fuel mismatch at fuel={fuel}");
    }
}

#[test]
fn fast_register_dense_memory64_parity_bounds_overflow_and_demotion() {
    // Memory64 (flags=0x05 -> i64 + max): initial 2 pages (128 KiB), max past DENSE_MAX_BYTES!
    let mut mem_sec = vec![1, 0x05];
    leb_u32(&mut mem_sec, 2);
    leb_u32(
        &mut mem_sec,
        (crate::linear::DENSE_MAX_BYTES / 65536 + 8) as u32,
    );

    // Types:
    //  0: (i64, i32) -> i32     ("rw32": store32 + load32 + store8 + load8_u + load16_u)
    //  1: (i64, i64) -> i64     ("rw64": store64 + load64 + v128 store/load)
    //  2: (i64) -> i32          ("load_off4": i32.load offset=4, tests u64 overflow!)
    //  3: (i64, i64, i64) -> i64 ("copy_fill_grow": memory.fill + memory.copy + memory.grow)
    let mut type_sec = vec![4];
    type_sec.extend_from_slice(&[0x60, 2, 0x7e, 0x7f, 1, 0x7f]); // 0
    type_sec.extend_from_slice(&[0x60, 2, 0x7e, 0x7e, 1, 0x7e]); // 1
    type_sec.extend_from_slice(&[0x60, 1, 0x7e, 1, 0x7f]); // 2
    type_sec.extend_from_slice(&[0x60, 3, 0x7e, 0x7e, 0x7e, 1, 0x7e]); // 3

    let func_sec = vec![4, 0, 1, 2, 3];
    let mut exp_sec = vec![5];
    for (name, kind, idx) in [
        ("rw32", 0u8, 0u8),
        ("rw64", 0, 1),
        ("load_off4", 0, 2),
        ("copy_fill_grow", 0, 3),
        ("mem", 2, 0),
    ] {
        exp_sec.push(name.len() as u8);
        exp_sec.extend_from_slice(name.as_bytes());
        exp_sec.push(kind);
        exp_sec.push(idx);
    }

    // Body 0 ("rw32"): mem[addr] = val; mem8[addr] = val as u8 ^ 0x55; return mem32[addr] + mem16_u[addr] + mem8_u[addr]
    let b0 = body(
        &[],
        &[
            0x20, 0x00, 0x20, 0x01, 0x36, 0x02, 0x00, // i32.store
            0x20, 0x00, 0x20, 0x01, 0x41, 0xd5, 0x00, 0x73, 0x3a, 0x00, 0x00, // i32.store8
            0x20, 0x00, 0x28, 0x02, 0x00, // i32.load
            0x20, 0x00, 0x2f, 0x01, 0x00, // i32.load16_u
            0x6a, // add
            0x20, 0x00, 0x2d, 0x00, 0x00, // i32.load8_u
            0x6a,
        ],
    );
    // Body 1 ("rw64"): mem64[addr] = val; v128.store(addr, splat64(val)); return mem64[addr] ^ extract_lane(v128.load(addr), 1)
    let mut b1_code = vec![
        0x20, 0x00, 0x20, 0x01, 0x37, 0x03, 0x00, // i64.store
        0x20, 0x00, 0x20, 0x01, // addr, val
    ];
    simd_op(&mut b1_code, 0x12); // i64x2.splat
    simd_op(&mut b1_code, 0x0b); // v128.store
    b1_code.extend_from_slice(&[0x03, 0x00]); // align=3, offset=0
    b1_code.extend_from_slice(&[0x20, 0x00, 0x29, 0x03, 0x00]); // i64.load
    b1_code.push(0x20);
    b1_code.push(0x00);
    simd_op(&mut b1_code, 0x00); // v128.load
    b1_code.extend_from_slice(&[0x03, 0x00]);
    simd_op(&mut b1_code, 0x1d); // i64x2.extract_lane 1
    b1_code.push(0x01);
    b1_code.push(0x85); // i64.xor
    let b1 = body(&[], &b1_code);

    // Body 2 ("load_off4"): i32.load offset=4
    let b2 = body(&[], &[0x20, 0x00, 0x28, 0x02, 0x04]);

    // Body 3 ("copy_fill_grow"): (dst, len, grow_pages) -> old_pages
    let b3 = body(
        &[],
        &[
            0x20, 0x00, 0x41, 0x2a, 0x20, 0x01, 0xfc, 0x0b,
            0x00, // memory.fill(dst, 0x2a, len)
            0x20, 0x00, 0x42, 0x40, 0x7c, 0x20, 0x00, 0x20, 0x01, 0xfc, 0x0a, 0x00,
            0x00, // memory.copy(dst+64, dst, len)
            0x20, 0x02, 0x40, 0x00, // memory.grow(grow_pages)
        ],
    );

    let mut code_sec = vec![4];
    for b in [&b0, &b1, &b2, &b3] {
        code_sec.extend_from_slice(b);
    }
    let wasm = wasm_mod(&[
        sec(1, &type_sec),
        sec(3, &func_sec),
        sec(5, &mem_sec),
        sec(7, &exp_sec),
        sec(10, &code_sec),
    ]);

    let mut results = Vec::new();
    for policy in [ExecutionPolicy::Decoded, ExecutionPolicy::Register] {
        let mut cfg = Config {
            features: FeatureSet::all_phase3_core(),
            ..Default::default()
        };
        cfg.limits.max_memory_bytes = (crate::linear::DENSE_MAX_BYTES + (4 << 20)) as u64;
        cfg.limits.max_store_memory_bytes = (crate::linear::DENSE_MAX_BYTES + (4 << 20)) as u64;
        cfg.limits.fuel = Some(500);
        let eng = Engine::with_execution_policy(cfg, policy).unwrap();
        let m = eng.compile(&wasm).unwrap();
        let mut st = Store::new(&eng);
        let ins = Linker::new(&eng).instantiate(&mut st, &m).unwrap();
        let External::Func(rw32) = ins.export(&st, "rw32").unwrap() else {
            panic!();
        };
        let External::Func(rw64) = ins.export(&st, "rw64").unwrap() else {
            panic!();
        };
        let External::Func(load_off4) = ins.export(&st, "load_off4").unwrap() else {
            panic!();
        };
        let External::Func(cfg_fn) = ins.export(&st, "copy_fill_grow").unwrap() else {
            panic!();
        };
        let External::Memory(mem_h) = ins.export(&st, "mem").unwrap() else {
            panic!();
        };

        // First write promotes memory64 to dense!
        let r0 = st.invoke(rw32, &[Value::I64(16), Value::I32(0x1234_5678)]);
        let f0 = st.current_fuel;
        if policy == ExecutionPolicy::Register {
            assert!(
                st.mems[mem_h.0.index].bytes.is_dense(),
                "memory64 <= DENSE_MAX_BYTES must promote to dense"
            );
        }
        // Dense memory64 in-bounds hit (including exact edge 131072 - 4 = 131068) & v128 hit:
        let r1 = st.invoke(rw32, &[Value::I64(131_068), Value::I32(0x7654_3210)]);
        let f1 = st.current_fuel;
        let r2 = st.invoke(
            rw64,
            &[Value::I64(65_536), Value::I64(0x1122_3344_5566_7788)],
        );
        let f2 = st.current_fuel;
        // CRITICAL: 0x1_0000_0000 (4 GiB) MUST trap OOB and NOT truncate to 0!
        let r_4gib = st.invoke(rw32, &[Value::I64(1i64 << 32), Value::I32(1)]);
        let f_4gib = st.current_fuel;
        assert_eq!(
            r_4gib.as_ref().unwrap_err().trap_code,
            Some(crate::TrapCode::MemoryOutOfBounds)
        );
        // CRITICAL: u64::MAX - 2 with offset=4 MUST trap address overflow!
        let r_ovf = st.invoke(load_off4, &[Value::I64((u64::MAX - 2) as i64)]);
        let f_ovf = st.current_fuel;
        assert_eq!(
            r_ovf.as_ref().unwrap_err().trap_code,
            Some(crate::TrapCode::MemoryOutOfBounds)
        );
        // Exact OOB edge: 131069 + 4 > 131072 traps!
        let r_edge = st.invoke(rw32, &[Value::I64(131_069), Value::I32(1)]);
        assert_eq!(
            r_edge.as_ref().unwrap_err().trap_code,
            Some(crate::TrapCode::MemoryOutOfBounds)
        );
        // Dense memory.fill + memory.copy + grow past DENSE_MAX_BYTES -> demotes to sparse!
        let grow_pages = (crate::linear::DENSE_MAX_BYTES / 65536) as i64;
        let r_grow = st.invoke(
            cfg_fn,
            &[Value::I64(1024), Value::I64(32), Value::I64(grow_pages)],
        );
        if policy == ExecutionPolicy::Register {
            assert!(
                !st.mems[mem_h.0.index].bytes.is_dense(),
                "memory64 grown past DENSE_MAX_BYTES must demote cleanly to sparse"
            );
        }
        // Access in newly grown sparse region past 64 MiB!
        let high_addr = (crate::linear::DENSE_MAX_BYTES + 4096) as i64;
        let r_sparse = st.invoke(rw32, &[Value::I64(high_addr), Value::I32(99)]);

        results.push(vec![
            (r0, f0),
            (r1, f1),
            (r2, f2),
            (r_4gib, f_4gib),
            (r_ovf, f_ovf),
            (r_edge, None),
            (r_grow, None),
            (r_sparse, None),
        ]);
    }
    assert_eq!(results[0], results[1]);
}

#[test]
fn fast_register_br_on_null_br_on_non_null_call_ref_and_backtraces_parity() {
    // Types:
    //  0: (i32) -> i32
    //  1: (funcref, i32) -> i32          ("br_null_nonnull_call_ref")
    //  2: (funcref, i32) -> i32          ("tail_call_ref")
    //  3: (i32) -> i32                   (same as 0, helper)
    //  import 0: env.host_inc : (i32) -> i32
    //  func 1 ("guest_mul3"): (i32) -> i32  { x * 3 }
    //  func 2 ("guest_trap"): (i32) -> i32  { unreachable }
    //  func 3 ("dispatch_ref"): (r: (ref null 0), x: i32) -> i32
    //    Uses `br_on_null`, `br_on_non_null` (with stack-shift moves AND direct branches),
    //    and `call_ref 0`!
    //  func 4 ("tail_dispatch_ref"): (r: (ref null 0), x: i32) -> i32
    //    Uses `return_call_ref 0`!
    //  func 5 ("call_null_ref"): (x: i32) -> i32
    //    Calls `call_ref 0` on `ref.null 0` (traps NullReference with backtrace!)
    let mut type_sec = vec![4];
    type_sec.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x7f]); // type 0: (i32) -> i32
    type_sec.extend_from_slice(&[0x60, 2, 0x63, 0x00, 0x7f, 1, 0x7f]); // type 1: ((ref null 0), i32) -> i32
    type_sec.extend_from_slice(&[0x60, 0, 1, 0x64, 0x00]); // type 2: () -> (ref 0)
    type_sec.extend_from_slice(&[0x60, 0, 2, 0x7f, 0x64, 0x00]); // type 3: () -> (i32, (ref 0))

    let mut imp_sec = vec![1, 3, b'e', b'n', b'v', 8];
    imp_sec.extend_from_slice(b"host_inc");
    imp_sec.extend_from_slice(&[0x00, 0x00]); // func 0: type 0

    let func_sec = vec![5, 0, 0, 1, 1, 0];
    // Declarative elem segment declaring funcs 0, 1, 2 for `ref.func`.
    let elem_sec = vec![1, 0x03, 0x00, 3, 0, 1, 2];
    let mut exp_sec = vec![6];
    for (name, idx) in [
        ("guest_mul3", 1u8),
        ("guest_trap", 2),
        ("dispatch_ref", 3),
        ("tail_dispatch_ref", 4),
        ("call_null_ref", 5),
        ("host_inc", 0),
    ] {
        exp_sec.push(name.len() as u8);
        exp_sec.extend_from_slice(name.as_bytes());
        exp_sec.push(0x00);
        exp_sec.push(idx);
    }

    // body 0 (func 1 "guest_mul3"): x * 3
    let b0 = body(&[], &[0x20, 0x00, 0x41, 0x03, 0x6c]);
    // body 1 (func 2 "guest_trap"): unreachable
    let b1 = body(&[], &[0x00]);
    // body 2 (func 3 "dispatch_ref"): (r: (ref null 0), x: i32) -> i32
    let b2 = {
        let mut p = vec![1, 1, 0x63, 0x00]; // local 2: (ref null 0)
        p.extend_from_slice(&[
            0x02, 0x7f, // block $is_null (result i32)
            0x41, 0xe7, 0x07, // dummy 999 below result to exercise MoveRange on br_on_null
            0x20, 0x01, 0x41, 0xe4, 0x00, 0x6a, // x + 100
            0x20, 0x00, // local.get 0 (r)
            0xd5, 0x00, // br_on_null 0 ($is_null)
            // Fallthrough (non-null): stack = [999, x+100, non_null_r]
            0x21, 0x02, // local.set 2 = r
            0x1a, 0x1a, // drop x+100, drop 999
            // Inner block (type 3: () -> (i32, (ref 0))) testing br_on_non_null fallthrough + taken with MoveRange/MoveRefRange!
            0x02, 0x03, // block $got (type 3: () -> (i32, (ref 0)))
            0x41, 0x11, // dummy 17
            0x20, 0x01, // x
            0xd0, 0x00, // ref.null 0
            0xd6, 0x00, // br_on_non_null $got (NOT taken: consumes null, leaves [17, x])
            0x20, 0x02, // local.get 2 (non-null r!)
            0xd6, 0x00, // br_on_non_null $got (TAKEN: moves [x, r] over dummy 17!)
            0x00, // unreachable
            0x0b, // end $got -> stack = [x, (ref 0)]
            0x14, 0x00, // call_ref 0!
            0x0b, // end $is_null
            0x0b, // end func
        ]);
        let mut out = Vec::new();
        leb_u32(&mut out, p.len() as u32);
        out.extend_from_slice(&p);
        out
    };
    // body 3 (func 4 "tail_dispatch_ref"): return_call_ref 0
    let b3 = body(&[], &[0x20, 0x01, 0x20, 0x00, 0x15, 0x00]);
    // body 4 (func 5 "call_null_ref"): x; ref.null 0; call_ref 0
    let b4 = body(&[], &[0x20, 0x00, 0xd0, 0x00, 0x14, 0x00]);

    let mut code_sec = vec![5];
    for b in [&b0, &b1, &b2, &b3, &b4] {
        code_sec.extend_from_slice(b);
    }
    let wasm = wasm_mod(&[
        sec(1, &type_sec),
        sec(2, &imp_sec),
        sec(3, &func_sec),
        sec(7, &exp_sec),
        sec(9, &elem_sec),
        sec(10, &code_sec),
    ]);

    let run_case = |policy: ExecutionPolicy, fuel: Option<u64>| {
        let mut cfg = Config {
            features: FeatureSet::all_phase3_core(),
            ..Default::default()
        };
        cfg.limits.fuel = fuel;
        let eng = Engine::with_execution_policy(cfg, policy).unwrap();
        let m = eng.compile(&wasm).unwrap();
        if policy == ExecutionPolicy::Register {
            for b in 0..5 {
                assert!(is_admitted(&m, b), "body {b} must be admitted");
                let ff = get_or_compile_ref(&m, b).unwrap();
                assert!(
                    !ff.ops.iter().any(|op| matches!(op, RegOp::Bail { .. })),
                    "body {b} must compile with zero RegOp::Bail"
                );
            }
        }
        let mut st = Store::new(&eng);
        let host_inc = st
            .create_host_func(
                crate::FuncType::new(vec![ValType::I32], vec![ValType::I32]),
                |a| {
                    let Value::I32(v) = a[0] else {
                        return Err(trap("bad arg"));
                    };
                    Ok(vec![Value::I32(v + 1)])
                },
            )
            .unwrap();
        let mut lnk = Linker::new(&eng);
        lnk.define("env", "host_inc", External::Func(host_inc))
            .unwrap();
        let ins = lnk.instantiate(&mut st, &m).unwrap();
        let External::Func(f_mul3) = ins.export(&st, "guest_mul3").unwrap() else {
            panic!();
        };
        let External::Func(f_trap) = ins.export(&st, "guest_trap").unwrap() else {
            panic!();
        };
        let External::Func(f_disp) = ins.export(&st, "dispatch_ref").unwrap() else {
            panic!();
        };
        let External::Func(f_tail) = ins.export(&st, "tail_dispatch_ref").unwrap() else {
            panic!();
        };
        let External::Func(f_null) = ins.export(&st, "call_null_ref").unwrap() else {
            panic!();
        };
        let null_val = Value::Ref(RefValue::Null(crate::HeapType::Defined(crate::TypeIdx(0))));

        let r_null_br = st.invoke(f_disp, &[null_val, Value::I32(5)]);
        let fu1 = st.current_fuel;
        let r_guest_ref = st.invoke(f_disp, &[Value::Ref(RefValue::Func(f_mul3)), Value::I32(7)]);
        let fu2 = st.current_fuel;
        let r_host_ref = st.invoke(
            f_disp,
            &[Value::Ref(RefValue::Func(host_inc)), Value::I32(9)],
        );
        let fu3 = st.current_fuel;
        let r_trap_ref = st.invoke(f_disp, &[Value::Ref(RefValue::Func(f_trap)), Value::I32(1)]);
        let fu4 = st.current_fuel;
        let r_tail_guest = st.invoke(f_tail, &[Value::Ref(RefValue::Func(f_mul3)), Value::I32(8)]);
        let fu5 = st.current_fuel;
        let r_tail_host = st.invoke(
            f_tail,
            &[Value::Ref(RefValue::Func(host_inc)), Value::I32(41)],
        );
        let fu6 = st.current_fuel;
        let r_tail_trap = st.invoke(f_tail, &[Value::Ref(RefValue::Func(f_trap)), Value::I32(1)]);
        let r_call_null = st.invoke(f_null, &[Value::I32(3)]);

        vec![
            (r_null_br, fu1),
            (r_guest_ref, fu2),
            (r_host_ref, fu3),
            (r_trap_ref, fu4),
            (r_tail_guest, fu5),
            (r_tail_host, fu6),
            (r_tail_trap, None),
            (r_call_null, None),
        ]
    };

    let dec = run_case(ExecutionPolicy::Decoded, None);
    let reg = run_case(ExecutionPolicy::Register, None);
    assert_eq!(dec, reg);
    assert_eq!(
        dec[0].0.as_ref().unwrap(),
        &RunOutcome::Returned(vec![Value::I32(105)])
    );
    assert_eq!(
        dec[1].0.as_ref().unwrap(),
        &RunOutcome::Returned(vec![Value::I32(21)])
    );
    assert_eq!(
        dec[2].0.as_ref().unwrap(),
        &RunOutcome::Returned(vec![Value::I32(10)])
    );
    assert_eq!(
        dec[4].0.as_ref().unwrap(),
        &RunOutcome::Returned(vec![Value::I32(24)])
    );
    assert_eq!(
        dec[5].0.as_ref().unwrap(),
        &RunOutcome::Returned(vec![Value::I32(42)])
    );

    // Verify backtraces on fast-tier call_ref trap, return_call_ref trap, and null call_ref trap!
    let trap_bt = reg[3].0.as_ref().unwrap_err();
    assert_eq!(trap_bt.backtrace().len(), 2);
    assert_eq!(
        trap_bt.backtrace()[0].func_name.as_deref(),
        Some("guest_trap")
    );
    assert_eq!(
        trap_bt.backtrace()[1].func_name.as_deref(),
        Some("dispatch_ref")
    );

    let tail_bt = reg[6].0.as_ref().unwrap_err();
    assert_eq!(tail_bt.backtrace().len(), 1);
    assert_eq!(
        tail_bt.backtrace()[0].func_name.as_deref(),
        Some("guest_trap")
    );

    let null_bt = reg[7].0.as_ref().unwrap_err();
    assert_eq!(null_bt.trap_code, Some(crate::TrapCode::NullReference));
    assert_eq!(null_bt.backtrace().len(), 1);
    assert_eq!(
        null_bt.backtrace()[0].func_name.as_deref(),
        Some("call_null_ref")
    );

    // Exact source-level fuel parity across EVERY fuel budget 0..=30!
    for fuel in 0..=30u64 {
        assert_eq!(
            run_case(ExecutionPolicy::Decoded, Some(fuel)),
            run_case(ExecutionPolicy::Register, Some(fuel)),
            "fuel parity mismatch at fuel={fuel}"
        );
    }
}
