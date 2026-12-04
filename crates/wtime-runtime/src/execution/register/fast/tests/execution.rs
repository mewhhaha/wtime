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

#[test]
fn fast_register_multi_memory_dense_promotion_aliasing_memory64_and_traps_parity() {
    fn memarg(out: &mut Vec<u8>, mem: u32, offset: u64) {
        if mem == 0 {
            out.push(0x00);
        } else {
            out.push(0x40);
            leb_u32(out, mem);
        }
        // LEB u64 offset
        let mut v = offset;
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

    // Imported memories:
    //   mem 0 ("env", "m0"): 32-bit, min=1, max=2
    //   mem 3 ("env", "m0_alias"): 32-bit, min=1, max=2 (aliased to same Memory handle as mem 0!)
    // Defined memories:
    //   mem 1: 32-bit, min=2, max=DENSE_MAX_BYTES/65536 + 16
    //   mem 2: 64-bit, min=2, max=DENSE_MAX_BYTES/65536 + 16
    // Wait: imports come before defined memories in Wasm index space!
    // So:
    //   mem 0 = import "env"."m0" (32-bit, 1 page)
    //   mem 1 = import "env"."m0_alias" (32-bit, 1 page — same Store handle as mem 0!)
    //   mem 2 = defined 32-bit (2 pages, max > DENSE_MAX_BYTES)
    //   mem 3 = defined 64-bit (2 pages, max > DENSE_MAX_BYTES)
    let max_pages = (crate::linear::DENSE_MAX_BYTES / 65536 + 16) as u32;
    let mut type_sec = vec![5];
    type_sec.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x7e]); // 0: (i32) -> i64 ("copy_and_hash")
    type_sec.extend_from_slice(&[0x60, 1, 0x7e, 1, 0x7f]); // 1: (i64) -> i32 ("mem3_rw_i64")
    type_sec.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x7f]); // 2: (i32) -> i32 ("alias_rw" / "trap_wrap" / "grow_m2")
    type_sec.extend_from_slice(&[0x60, 1, 0x7e, 1, 0x7e]); // 3: (i64) -> i64 ("mem3_trap_ovf")
    type_sec.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x7f]); // 4: (i32) -> i32 ("cancel_loop")

    let mut imp_sec = vec![2];
    for name in ["m0", "m0_alias"] {
        imp_sec.extend_from_slice(&[3, b'e', b'n', b'v', name.len() as u8]);
        imp_sec.extend_from_slice(name.as_bytes());
        imp_sec.extend_from_slice(&[0x02, 0x01, 1, 2]); // memory32 min=1 max=2
    }

    let func_sec = vec![8, 0, 1, 2, 2, 2, 3, 4, 2];

    let mut mem_sec = vec![2];
    mem_sec.push(0x01); // mem 2: memory32 with max
    leb_u32(&mut mem_sec, 2);
    leb_u32(&mut mem_sec, max_pages);
    mem_sec.push(0x05); // mem 3: memory64 with max
    leb_u32(&mut mem_sec, 2);
    leb_u32(&mut mem_sec, max_pages);

    let mut exp_sec = vec![10];
    for (name, kind, idx) in [
        ("mem2", 2u8, 2u32),
        ("mem3", 2, 3),
        ("copy_and_hash", 0, 0),
        ("mem3_rw_i64", 0, 1),
        ("alias_rw", 0, 2),
        ("trap_inner", 0, 3),
        ("trap_outer", 0, 4),
        ("mem3_trap_ovf", 0, 5),
        ("cancel_loop", 0, 6),
        ("grow_m2", 0, 7),
    ] {
        leb_u32(&mut exp_sec, name.len() as u32);
        exp_sec.extend_from_slice(name.as_bytes());
        exp_sec.push(kind);
        leb_u32(&mut exp_sec, idx);
    }

    // Body 0 ("copy_and_hash"): (n: i32) -> i64
    // Writes i32/i64/f32/f64/i8/i16/v128 into mem2 (32-bit) and mem3 (64-bit) in a loop,
    // reads them back (signed & unsigned, splat & lane), mixes into i64 accumulator!
    // Locals: 1:i32 (i), 2:i64 (acc), 3:v128 (vec)
    let mut b0 = Vec::new();
    b0.extend_from_slice(&[0x03, 0x40]); // loop
    // mem2[i*16] = i * 0x01020304 + 0x80 (i32.store mem2)
    b0.extend_from_slice(&[0x20, 1, 0x41, 4, 0x74]); // off = i << 4
    b0.extend_from_slice(&[
        0x20, 1, 0x41, 0x84, 0x86, 0x88, 0x08, 0x6c, 0x41, 0x80, 0x01, 0x6a,
    ]);
    b0.push(0x36);
    memarg(&mut b0, 2, 0);
    // mem2[i*16 + 4] = f32.convert_i32_s(i) (f32.store mem2)
    b0.extend_from_slice(&[0x20, 1, 0x41, 4, 0x74, 0x20, 1, 0xb2, 0x38]);
    memarg(&mut b0, 2, 4);
    // mem2[i*16 + 8] = f64.convert_i32_s(i - 5) (f64.store mem2)
    b0.extend_from_slice(&[0x20, 1, 0x41, 4, 0x74, 0x20, 1, 0x41, 5, 0x6b, 0xb7, 0x39]);
    memarg(&mut b0, 2, 8);
    // v128.load mem2[i*16] -> store into mem3[i*16] (i64 addr!)
    b0.extend_from_slice(&[0x20, 1, 0x41, 4, 0x74, 0xad]); // i64.extend_i32_u(off)
    b0.extend_from_slice(&[0x20, 1, 0x41, 4, 0x74]);
    simd_op(&mut b0, 0x00); // v128.load mem2
    memarg(&mut b0, 2, 0);
    simd_op(&mut b0, 0x0b); // v128.store mem3
    memarg(&mut b0, 3, 0);
    // Read back signed/unsigned narrow loads from mem2 & mem3 + v128.load32_splat + v128.load16_lane
    // acc += i64.load32_s mem3[off] + i64.extend_i32_s(i32.load8_s mem2[off]) + i64.extend_i32_s(i32.load16_s mem2[off+2])
    b0.extend_from_slice(&[0x20, 2]);
    b0.extend_from_slice(&[0x20, 1, 0x41, 4, 0x74, 0xad, 0x34]); // i64.load32_s mem3
    memarg(&mut b0, 3, 0);
    b0.push(0x7c);
    b0.extend_from_slice(&[0x20, 1, 0x41, 4, 0x74, 0x2c]); // i32.load8_s mem2
    memarg(&mut b0, 2, 0);
    b0.extend_from_slice(&[0xac, 0x7c]);
    b0.extend_from_slice(&[0x20, 1, 0x41, 4, 0x74, 0x2e]); // i32.load16_s mem2
    memarg(&mut b0, 2, 2);
    b0.extend_from_slice(&[0xac, 0x7c]);
    b0.extend_from_slice(&[0x20, 1, 0x41, 4, 0x74, 0xad, 0x29]); // i64.load mem3[off+8]
    memarg(&mut b0, 3, 8);
    b0.push(0x85); // xor
    // v128.load32_splat mem3[off] -> v128.load16_lane lane=5 mem2[off+4] -> i64x2.extract_lane 1
    b0.extend_from_slice(&[0x20, 1, 0x41, 4, 0x74]);
    b0.extend_from_slice(&[0x20, 1, 0x41, 4, 0x74, 0xad]);
    simd_op(&mut b0, 0x09); // v128.load32_splat mem3
    memarg(&mut b0, 3, 0);
    simd_op(&mut b0, 0x55); // v128.load16_lane mem2 lane 5
    memarg(&mut b0, 2, 4);
    b0.push(5);
    simd_op(&mut b0, 0x1d); // i64x2.extract_lane 1
    b0.push(1);
    b0.extend_from_slice(&[0x7c, 0x21, 2]); // acc += ...
    // i += 1; br_if (i < n)
    b0.extend_from_slice(&[
        0x20, 1, 0x41, 1, 0x6a, 0x22, 1, 0x20, 0, 0x49, 0x0d, 0, 0x0b,
    ]);
    b0.extend_from_slice(&[0x20, 2]);

    // Body 1 ("mem3_rw_i64"): (addr: i64) -> i32
    // Stores 0x55aa1234 at mem3[addr] and loads it back (tests 4GiB OOB on memory64 mem >= 1!)
    let mut b1 = Vec::new();
    b1.extend_from_slice(&[0x20, 0, 0x41, 0xb4, 0xa4, 0xa8, 0xad, 0x05, 0x36]);
    memarg(&mut b1, 3, 0);
    b1.extend_from_slice(&[0x20, 0, 0x28]);
    memarg(&mut b1, 3, 0);

    // Body 2 ("alias_rw"): (val: i32) -> i32
    // Writes val to mem0[16], reads from mem1 (alias of mem0)[16], writes val^0xff to mem1[20], reads mem0[20]
    let mut b2 = Vec::new();
    b2.extend_from_slice(&[0x41, 16, 0x20, 0, 0x36, 0, 0]); // mem0[16] = val
    b2.extend_from_slice(&[0x41, 20, 0x20, 0, 0x41, 0xff, 0x01, 0x73, 0x36]); // mem1[20] = val ^ 0xff
    memarg(&mut b2, 1, 0);
    b2.extend_from_slice(&[0x41, 16, 0x28]); // mem1[16]
    memarg(&mut b2, 1, 0);
    b2.extend_from_slice(&[0x41, 20, 0x28, 0, 0, 0x6a]); // + mem0[20]

    // Body 3 ("trap_inner"): (addr: i32) -> i32 -> i32.load mem2[addr]
    let mut b3 = Vec::new();
    b3.extend_from_slice(&[0x20, 0, 0x28]);
    memarg(&mut b3, 2, 0);

    // Body 4 ("trap_outer"): (addr: i32) -> i32 -> calls trap_inner(addr) + 1
    let b4 = vec![0x20, 0, 0x10, 3, 0x41, 1, 0x6a];

    // Body 5 ("mem3_trap_ovf"): (addr: i64) -> i64 -> i64.load mem3[addr + 8]
    let mut b5 = Vec::new();
    b5.extend_from_slice(&[0x20, 0, 0x29]);
    memarg(&mut b5, 3, 8);

    // Body 6 ("cancel_loop"): (iters: i32) -> i32 (touches mem2 in a loop for cancellation parity)
    let mut b6 = Vec::new();
    b6.extend_from_slice(&[0x03, 0x40]);
    b6.extend_from_slice(&[0x41, 0, 0x41, 0, 0x28]);
    memarg(&mut b6, 2, 0);
    b6.extend_from_slice(&[0x41, 1, 0x6a, 0x36]);
    memarg(&mut b6, 2, 0);
    b6.extend_from_slice(&[0x20, 0, 0x41, 1, 0x6b, 0x22, 0, 0x0d, 0, 0x0b]);
    b6.extend_from_slice(&[0x41, 0, 0x28]);
    memarg(&mut b6, 2, 0);

    // Body 7 ("grow_m2"): (pages: i32) -> i32 { memory.grow 2 }
    let b7 = vec![0x20, 0, 0x40, 2];

    let mut code_sec = vec![8];
    code_sec.extend_from_slice(&body(&[(1, 0x7f), (1, 0x7e), (1, 0x7b)], &b0));
    code_sec.extend_from_slice(&body(&[], &b1));
    code_sec.extend_from_slice(&body(&[], &b2));
    code_sec.extend_from_slice(&body(&[], &b3));
    code_sec.extend_from_slice(&body(&[], &b4));
    code_sec.extend_from_slice(&body(&[], &b5));
    code_sec.extend_from_slice(&body(&[], &b6));
    code_sec.extend_from_slice(&body(&[], &b7));

    let wasm = wasm_mod(&[
        sec(1, &type_sec),
        sec(2, &imp_sec),
        sec(3, &func_sec),
        sec(5, &mem_sec),
        sec(7, &exp_sec),
        sec(10, &code_sec),
    ]);

    let run_case = |policy: ExecutionPolicy, fuel: Option<u64>| {
        let mut cfg = Config {
            features: FeatureSet::all_phase3_core(),
            ..Default::default()
        };
        cfg.limits.max_memory_bytes = (crate::linear::DENSE_MAX_BYTES + (4 << 20)) as u64;
        cfg.limits.max_store_memory_bytes = (crate::linear::DENSE_MAX_BYTES + (8 << 20)) as u64;
        cfg.limits.fuel = fuel;
        let eng = Engine::with_execution_policy(cfg, policy).unwrap();
        let m = eng.compile(&wasm).unwrap();
        if policy == ExecutionPolicy::Register {
            for b in 0..8 {
                assert!(is_admitted(&m, b), "multi-mem body {b} must be admitted");
                let ff = get_or_compile_ref(&m, b).unwrap();
                assert!(
                    !ff.ops.iter().any(|op| matches!(op, RegOp::Bail { .. })),
                    "multi-mem body {b} must compile with zero RegOp::Bail"
                );
            }
        }
        let mut st = Store::new(&eng);
        let shared_m0 = st
            .create_memory(crate::MemoryType {
                limits: crate::Limits {
                    min: 1,
                    max: Some(2),
                },
                ..Default::default()
            })
            .unwrap();
        let mut lnk = Linker::new(&eng);
        lnk.define("env", "m0", External::Memory(shared_m0))
            .unwrap();
        lnk.define("env", "m0_alias", External::Memory(shared_m0))
            .unwrap();
        let ins = lnk.instantiate(&mut st, &m).unwrap();
        let External::Memory(m2) = ins.export(&st, "mem2").unwrap() else {
            panic!();
        };
        let External::Memory(m3) = ins.export(&st, "mem3").unwrap() else {
            panic!();
        };
        let External::Func(f_hash) = ins.export(&st, "copy_and_hash").unwrap() else {
            panic!();
        };
        let External::Func(f_m3) = ins.export(&st, "mem3_rw_i64").unwrap() else {
            panic!();
        };
        let External::Func(f_alias) = ins.export(&st, "alias_rw").unwrap() else {
            panic!();
        };
        let External::Func(f_trap) = ins.export(&st, "trap_outer").unwrap() else {
            panic!();
        };
        let External::Func(f_ovf) = ins.export(&st, "mem3_trap_ovf").unwrap() else {
            panic!();
        };
        let External::Func(f_grow_m2) = ins.export(&st, "grow_m2").unwrap() else {
            panic!();
        };

        // OOB trap on fresh sparse mem2 MUST NOT promote mem2 to dense!
        let r_oob_fresh = st.invoke(f_trap, &[Value::I32(131_072)]);
        let f_oob_fresh = st.current_fuel;
        if policy == ExecutionPolicy::Register {
            assert!(
                !st.mems[m2.0.index].bytes.is_dense(),
                "OOB trap on sparse mem2 must not promote it"
            );
        }

        // First in-bounds multi-memory loop promotes mem2 & mem3 to dense cleanly!
        let r_hash = st.invoke(f_hash, &[Value::I32(64)]);
        let f_hash_rem = st.current_fuel;
        if policy == ExecutionPolicy::Register && fuel.is_none() {
            assert!(
                st.mems[m2.0.index].bytes.is_dense(),
                "mem2 <= DENSE_MAX_BYTES must promote to dense"
            );
            assert!(
                st.mems[m3.0.index].bytes.is_dense(),
                "mem3 (memory64) <= DENSE_MAX_BYTES must promote to dense"
            );
        }

        // Aliased mem0/mem1 fast-path parity!
        let r_alias = st.invoke(f_alias, &[Value::I32(0x1234_5678)]);
        let f_alias_rem = st.current_fuel;

        // memory64 mem3: in-bounds edge + 4 GiB OOB + u64 overflow!
        let r_m3_ok = st.invoke(f_m3, &[Value::I64(131_068)]);
        let r_m3_4gib = st.invoke(f_m3, &[Value::I64(1i64 << 32)]);
        let r_m3_ovf = st.invoke(f_ovf, &[Value::I64((u64::MAX - 4) as i64)]);

        // Grow mem2 past DENSE_MAX_BYTES -> demotes cleanly to sparse and still matches Decoded!
        let r_after_demote = if fuel.is_none() {
            let grow_pages = (crate::linear::DENSE_MAX_BYTES / 65536) as i32;
            st.invoke(f_grow_m2, &[Value::I32(grow_pages)]).unwrap();
            if policy == ExecutionPolicy::Register {
                assert!(
                    !st.mems[m2.0.index].bytes.is_dense(),
                    "mem2 grown past DENSE_MAX_BYTES must demote cleanly to sparse"
                );
            }
            let high_addr = (crate::linear::DENSE_MAX_BYTES + 4096) as i32;
            st.invoke(f_trap, &[Value::I32(high_addr)])
        } else {
            Ok(RunOutcome::Returned(vec![]))
        };

        vec![
            (r_oob_fresh, f_oob_fresh),
            (r_hash, f_hash_rem),
            (r_alias, f_alias_rem),
            (r_m3_ok, None),
            (r_m3_4gib, None),
            (r_m3_ovf, None),
            (r_after_demote, None),
        ]
    };

    let dec = run_case(ExecutionPolicy::Decoded, None);
    let reg = run_case(ExecutionPolicy::Register, None);
    assert_eq!(dec, reg);

    // Check exact 2-frame trap backtrace on mem2 OOB trap!
    let oob_err = reg[0].0.as_ref().unwrap_err();
    assert_eq!(oob_err.trap_code, Some(crate::TrapCode::MemoryOutOfBounds));
    assert_eq!(oob_err.backtrace().len(), 2);
    assert_eq!(
        oob_err.backtrace()[0].func_name.as_deref(),
        Some("trap_inner")
    );
    assert_eq!(
        oob_err.backtrace()[1].func_name.as_deref(),
        Some("trap_outer")
    );
    assert_eq!(
        reg[4].0.as_ref().unwrap_err().trap_code,
        Some(crate::TrapCode::MemoryOutOfBounds)
    );
    assert_eq!(
        reg[5].0.as_ref().unwrap_err().trap_code,
        Some(crate::TrapCode::MemoryOutOfBounds)
    );

    // Step-by-step fuel parity across multi-memory execution and traps!
    for fuel in [0u64, 1, 2, 3, 4, 5, 10, 25, 50, 120, 500] {
        assert_eq!(
            run_case(ExecutionPolicy::Decoded, Some(fuel)),
            run_case(ExecutionPolicy::Register, Some(fuel)),
            "multi-memory fuel parity mismatch at fuel={fuel}"
        );
    }

    // Cancellation parity in multi-memory loop!
    for policy in [ExecutionPolicy::Decoded, ExecutionPolicy::Register] {
        let cfg = Config {
            features: FeatureSet::all_phase3_core(),
            ..Default::default()
        };
        let eng = Engine::with_execution_policy(cfg, policy).unwrap();
        let m = eng.compile(&wasm).unwrap();
        let mut st = Store::new(&eng);
        let shared_m0 = st
            .create_memory(crate::MemoryType {
                limits: crate::Limits {
                    min: 1,
                    max: Some(2),
                },
                ..Default::default()
            })
            .unwrap();
        let mut lnk = Linker::new(&eng);
        lnk.define("env", "m0", External::Memory(shared_m0))
            .unwrap();
        lnk.define("env", "m0_alias", External::Memory(shared_m0))
            .unwrap();
        let ins = lnk.instantiate(&mut st, &m).unwrap();
        let External::Func(f_cancel) = ins.export(&st, "cancel_loop").unwrap() else {
            panic!();
        };
        st.cancellation.cancel();
        let err = st.invoke(f_cancel, &[Value::I32(1000)]).unwrap_err();
        assert_eq!(err.kind, ErrorKind::ResourceLimit);
    }
}

#[test]
fn fast_register_wasmgc_i31_struct_array_roots_fuel_and_backtraces_parity() {
    // Type section:
    //   Rec group (type 0..=7):
    //     0: struct $node (
    //          0: (mut i32), 1: (mut i64), 2: (mut f32), 3: (mut f64),
    //          4: (mut v128), 5: (mut i8), 6: (mut i16),
    //          7: (mut (ref null 0)), 8: (mut (ref null i31))
    //        )
    //     1: array $arr_i8  (mut i8)
    //     2: array $arr_i16 (mut i16)
    //     3: array $arr_i32 (mut i32)
    //     4: array $arr_v128 (mut v128)
    //     5: array $arr_ref (mut (ref null 0))
    //   Functions (types 6..=15):
    //     6: () -> ()                             (host_gc)
    //     7: (i32) -> (ref 0)                     (make_list)
    //     8: (i32) -> (ref 1)                     (make_arr_i8)
    //     9: (i32) -> (ref 2)                     (make_arr_i16)
    //    10: (i32) -> (ref 3)                     (make_arr_i32)
    //    11: (i32) -> (ref 4)                     (make_arr_v128)
    //    12: (i32, (ref null 0)) -> (ref 5)       (make_arr_ref)
    //    13: (i32) -> i32                         (i31_edge_ops / trap_null_i31 / trap_null_struct)
    //    14: ((ref null 0)) -> i64                (walk_and_mutate_list)
    //    15: ((ref 1), (ref 2), (ref 3), (ref 4), (ref 5)) -> i64 (array_all_ops)
    //    16: ((ref null 3), i32) -> i32           (array_oob_inner / array_oob_outer)
    //    17: ((ref null 0)) -> i32                (struct_null_inner / struct_null_outer)
    let mut type_sec = Vec::new();
    leb_u32(&mut type_sec, 13); // 1 rec group (6 types) + 12 func types = 13 entries
    // Rec group of 6 GC types (indices 0..=5):
    type_sec.extend_from_slice(&[0x4e, 6]);
    // 0: struct $node (9 mutable fields)
    type_sec.extend_from_slice(&[
        0x5f, 9, // struct with 9 fields
        0x7f, 0x01, // 0: mut i32
        0x7e, 0x01, // 1: mut i64
        0x7d, 0x01, // 2: mut f32
        0x7c, 0x01, // 3: mut f64
        0x7b, 0x01, // 4: mut v128
        0x78, 0x01, // 5: mut i8
        0x77, 0x01, // 6: mut i16
        0x63, 0x00, 0x01, // 7: mut (ref null 0)
        0x63, 0x6c, 0x01, // 8: mut (ref null i31)
    ]);
    // 1: array (mut i8)
    type_sec.extend_from_slice(&[0x5e, 0x78, 0x01]);
    // 2: array (mut i16)
    type_sec.extend_from_slice(&[0x5e, 0x77, 0x01]);
    // 3: array (mut i32)
    type_sec.extend_from_slice(&[0x5e, 0x7f, 0x01]);
    // 4: array (mut v128)
    type_sec.extend_from_slice(&[0x5e, 0x7b, 0x01]);
    // 5: array (mut (ref null 0))
    type_sec.extend_from_slice(&[0x5e, 0x63, 0x00, 0x01]);
    // 6: () -> ()
    type_sec.extend_from_slice(&[0x60, 0, 0]);
    // 7: (i32) -> (ref 0)
    type_sec.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x64, 0]);
    // 8: (i32) -> (ref 1)
    type_sec.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x64, 1]);
    // 9: (i32) -> (ref 2)
    type_sec.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x64, 2]);
    // 10: (i32) -> (ref 3)
    type_sec.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x64, 3]);
    // 11: (i32) -> (ref 4)
    type_sec.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x64, 4]);
    // 12: (i32, (ref null 0)) -> (ref 5)
    type_sec.extend_from_slice(&[0x60, 2, 0x7f, 0x63, 0, 1, 0x64, 5]);
    // 13: (i32) -> i32
    type_sec.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x7f]);
    // 14: ((ref null 0)) -> i64
    type_sec.extend_from_slice(&[0x60, 1, 0x63, 0, 1, 0x7e]);
    // 15: ((ref 1), (ref 2), (ref 3), (ref 4), (ref 5)) -> i64
    type_sec.extend_from_slice(&[
        0x60, 5, 0x64, 1, 0x64, 2, 0x64, 3, 0x64, 4, 0x64, 5, 1, 0x7e,
    ]);
    // 16: ((ref null 3), i32) -> i32
    type_sec.extend_from_slice(&[0x60, 2, 0x63, 3, 0x7f, 1, 0x7f]);
    // 17: ((ref null 0)) -> i32
    type_sec.extend_from_slice(&[0x60, 1, 0x63, 0, 1, 0x7f]);

    // Import 0: env.host_gc : () -> () (type 6)
    let mut imp_sec = vec![1, 3, b'e', b'n', b'v', 7];
    imp_sec.extend_from_slice(b"host_gc");
    imp_sec.extend_from_slice(&[0x00, 6]);

    // Defined functions (indices 1..=14, bodies 0..=13):
    //   1 (b0, ty 7):  make_list(n) -> (ref 0)            [allocating -> Decoded]
    //   2 (b1, ty 8):  make_arr_i8(n) -> (ref 1)          [allocating -> Decoded]
    //   3 (b2, ty 9):  make_arr_i16(n) -> (ref 2)         [allocating -> Decoded]
    //   4 (b3, ty 10): make_arr_i32(n) -> (ref 3)         [allocating -> Decoded]
    //   5 (b4, ty 11): make_arr_v128(n) -> (ref 4)        [allocating -> Decoded]
    //   6 (b5, ty 12): make_arr_ref(n, node) -> (ref 5)   [allocating -> Decoded]
    //   7 (b6, ty 13): i31_edge_ops(x) -> i32             [FAST, zero bail]
    //   8 (b7, ty 13): trap_null_i31(signed) -> i32       [FAST, zero bail]
    //   9 (b8, ty 14): walk_and_mutate_list(head) -> i64  [FAST, zero bail]
    //  10 (b9, ty 15): array_all_ops(...) -> i64          [FAST, zero bail]
    //  11 (b10, ty 16): array_oob_inner(arr, idx) -> i32  [FAST, zero bail]
    //  12 (b11, ty 16): array_oob_outer(arr, idx) -> i32  [FAST, zero bail]
    //  13 (b12, ty 17): struct_null_inner(node) -> i32    [FAST, zero bail]
    //  14 (b13, ty 17): struct_null_outer(node) -> i32    [FAST, zero bail]
    let func_sec = vec![14, 7, 8, 9, 10, 11, 12, 13, 13, 14, 15, 16, 16, 17, 17];

    let mut exp_sec = vec![14];
    for (name, idx) in [
        ("make_list", 1u32),
        ("make_arr_i8", 2),
        ("make_arr_i16", 3),
        ("make_arr_i32", 4),
        ("make_arr_v128", 5),
        ("make_arr_ref", 6),
        ("i31_edge_ops", 7),
        ("trap_null_i31", 8),
        ("walk_and_mutate_list", 9),
        ("array_all_ops", 10),
        ("array_oob_inner", 11),
        ("array_oob_outer", 12),
        ("struct_null_inner", 13),
        ("struct_null_outer", 14),
    ] {
        leb_u32(&mut exp_sec, name.len() as u32);
        exp_sec.extend_from_slice(name.as_bytes());
        exp_sec.push(0x00);
        leb_u32(&mut exp_sec, idx);
    }

    // b0: make_list(n): builds linked list of n+1 nodes (tail -> ... -> head)
    // locals: 1: (ref null 0) head, 2: i32 i
    let b0 = {
        let mut p = Vec::new();
        p.push(2); // 2 local decls
        p.extend_from_slice(&[1, 0x63, 0]); // local 1: (ref null 0)
        p.extend_from_slice(&[1, 0x7f]); // local 2: i32
        p.extend_from_slice(&[0x03, 0x40]); // loop
        // push 9 fields for struct.new 0:
        p.extend_from_slice(&[0x20, 2]); // 0: i32 = i
        p.extend_from_slice(&[0x20, 2, 0xac, 0x42, 10, 0x7e]); // 1: i64 = i * 10
        p.extend_from_slice(&[0x20, 2, 0xb2]); // 2: f32 = f32(i)
        p.extend_from_slice(&[0x20, 2, 0xb7]); // 3: f64 = f64(i)
        p.extend_from_slice(&[0x20, 2]);
        simd_op(&mut p, 0x11); // 4: v128 = i32x4.splat(i)
        p.extend_from_slice(&[0x20, 2, 0x41, 0xfb, 0x00, 0x6a]); // 5: i8 = i + 123 (crosses 0x80!)
        p.extend_from_slice(&[0x20, 2, 0x41, 0xfe, 0xff, 0x01, 0x6a]); // 6: i16 = i + 32766 (crosses 0x8000!)
        p.extend_from_slice(&[0x20, 1]); // 7: next = head
        p.extend_from_slice(&[0x20, 2, 0x41, 0x7f, 0x6b, 0xfb, 0x1c]); // 8: i31 = ref.i31(i - 1)
        p.extend_from_slice(&[0xfb, 0x00, 0, 0x21, 1]); // head = struct.new 0
        p.extend_from_slice(&[
            0x20, 2, 0x41, 1, 0x6a, 0x22, 2, 0x20, 0, 0x49, 0x0d, 0, 0x0b,
        ]);
        p.extend_from_slice(&[0x20, 1, 0xd4, 0x0b]); // ref.as_non_null head; end
        let mut out = Vec::new();
        leb_u32(&mut out, p.len() as u32);
        out.extend_from_slice(&p);
        out
    };
    let b1 = body(&[], &[0x20, 0, 0xfb, 0x07, 1]); // array.new_default 1
    let b2 = body(&[], &[0x20, 0, 0xfb, 0x07, 2]); // array.new_default 2
    let b3 = body(&[], &[0x20, 0, 0xfb, 0x07, 3]); // array.new_default 3
    let b4 = body(&[], &[0x20, 0, 0xfb, 0x07, 4]); // array.new_default 4
    let b5 = body(&[], &[0x20, 1, 0x20, 0, 0xfb, 0x06, 5]); // array.new 5

    // b6 ("i31_edge_ops"): (x: i32) -> i32
    // local 1: (ref null i31)
    // r = ref.i31(x); return (i31.get_s(r) ^ (i31.get_u(r) << 1)) + ref.eq(r, ref.i31(x ^ 0x80000000))
    let b6 = {
        let mut p = Vec::new();
        p.extend_from_slice(&[1, 1, 0x63, 0x6c]); // local 1: (ref null i31)
        p.extend_from_slice(&[0x20, 0, 0xfb, 0x1c, 0x21, 1]); // local 1 = ref.i31(x)
        p.extend_from_slice(&[0x20, 1, 0xfb, 0x1d]); // i31.get_s
        p.extend_from_slice(&[0x20, 1, 0xfb, 0x1e, 0x41, 1, 0x74, 0x73]); // ^ (i31.get_u << 1)
        p.extend_from_slice(&[0x20, 1, 0x20, 0, 0x41, 0x80, 0x80, 0x80, 0x80, 0x78, 0x73]); // x ^ -2147483648
        p.extend_from_slice(&[0xfb, 0x1c, 0xd3, 0x6a, 0x0b]); // ref.i31; ref.eq; i32.add; end
        let mut out = Vec::new();
        leb_u32(&mut out, p.len() as u32);
        out.extend_from_slice(&p);
        out
    };

    // b7 ("trap_null_i31"): (signed: i32) -> i32
    let b7 = body(
        &[],
        &[
            0x20, 0, 0x04, 0x7f, // if (result i32)
            0xd0, 0x6c, 0xfb, 0x1d, // ref.null i31; i31.get_s
            0x05, // else
            0xd0, 0x6c, 0xfb, 0x1e, // ref.null i31; i31.get_u
            0x0b,
        ],
    );

    // b8 ("walk_and_mutate_list"): (head: (ref null 0)) -> i64
    // Traverses linked list, calls host_gc() every node (testing GC rooting of ref_bank!),
    // mutates every field type (i32, i64, f32, f64, v128, i8, i16, i31ref), reads them back
    // (including signed & unsigned packed i8/i16), and self-overwrites `head = head.next`!
    // locals: 1: i64 acc, 2: (ref null 0) cur
    let b8 = {
        let mut p = Vec::new();
        p.push(2);
        p.extend_from_slice(&[1, 0x7e]); // local 1: i64
        p.extend_from_slice(&[1, 0x63, 0]); // local 2: (ref null 0)
        p.extend_from_slice(&[0x20, 0, 0x21, 2]); // cur = head
        p.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]); // block $done { loop $lp {
        p.extend_from_slice(&[0x20, 2, 0xd1, 0x0d, 1]); // if ref.is_null(cur) br $done
        // Call host_gc() while `head` (local 0) and `cur` (local 2) are ONLY rooted in ref_bank!
        p.extend_from_slice(&[0x10, 0]);
        // Mutate packed i8 field 5: cur.f5 = cur.f5_u + 0x103 (tests packing mask & 0xff)
        p.extend_from_slice(&[
            0x20, 2, 0x20, 2, 0xfb, 0x04, 0, 5, 0x41, 0x83, 0x02, 0x6a, 0xfb, 0x05, 0, 5,
        ]);
        // Mutate packed i16 field 6: cur.f6 = cur.f6_u + 0x10005 (tests packing mask & 0xffff)
        p.extend_from_slice(&[
            0x20, 2, 0x20, 2, 0xfb, 0x04, 0, 6, 0x41, 0x85, 0x80, 0x04, 0x6a, 0xfb, 0x05, 0, 6,
        ]);
        // Mutate v128 field 4: cur.f4 = cur.f4 + splat(1)
        p.extend_from_slice(&[0x20, 2, 0x20, 2, 0xfb, 0x02, 0, 4, 0x41, 1]);
        simd_op(&mut p, 0x11);
        simd_op(&mut p, 0xae); // i32x4.add
        p.extend_from_slice(&[0xfb, 0x05, 0, 4]);
        // Mutate i31 field 8: cur.f8 = ref.i31(i31.get_s(cur.f8) - 2)
        p.extend_from_slice(&[
            0x20, 2, 0x20, 2, 0xfb, 0x02, 0, 8, 0xfb, 0x1d, 0x41, 2, 0x6b, 0xfb, 0x1c, 0xfb, 0x05,
            0, 8,
        ]);
        // Accumulate ALL fields into local 1:
        p.extend_from_slice(&[0x20, 1]);
        p.extend_from_slice(&[0x20, 2, 0xfb, 0x02, 0, 0, 0xac, 0x7c]); // + f0 (i32)
        p.extend_from_slice(&[0x20, 2, 0xfb, 0x02, 0, 1, 0x7c]); // + f1 (i64)
        p.extend_from_slice(&[0x20, 2, 0xfb, 0x02, 0, 2, 0xbc, 0xad, 0x7c]); // + f2 (f32 bits)
        p.extend_from_slice(&[0x20, 2, 0xfb, 0x02, 0, 3, 0xbd, 0x85]); // ^ f3 (f64 bits)
        p.extend_from_slice(&[0x20, 2, 0xfb, 0x02, 0, 4]);
        simd_op(&mut p, 0x1d); // i64x2.extract_lane 0
        p.extend_from_slice(&[0, 0x7c]);
        p.extend_from_slice(&[0x20, 2, 0xfb, 0x03, 0, 5, 0xac, 0x7c]); // + struct.get_s i8
        p.extend_from_slice(&[0x20, 2, 0xfb, 0x04, 0, 5, 0xad, 0x7c]); // + struct.get_u i8
        p.extend_from_slice(&[0x20, 2, 0xfb, 0x03, 0, 6, 0xac, 0x7c]); // + struct.get_s i16
        p.extend_from_slice(&[0x20, 2, 0xfb, 0x04, 0, 6, 0xad, 0x7c]); // + struct.get_u i16
        p.extend_from_slice(&[0x20, 2, 0xfb, 0x02, 0, 8, 0xfb, 0x1d, 0xac, 0x7c]); // + i31.get_s
        p.extend_from_slice(&[0x20, 2, 0xfb, 0x02, 0, 8, 0xfb, 0x1e, 0xad, 0x7c]); // + i31.get_u
        p.extend_from_slice(&[0x21, 1]);
        // Self-overwrite ref local: cur = cur.next (exercises dst == obj in StructGet!)
        p.extend_from_slice(&[0x20, 2, 0xfb, 0x02, 0, 7, 0x21, 2]);
        p.extend_from_slice(&[0x0c, 0, 0x0b, 0x0b]); // br $lp; end $lp; end $done
        p.extend_from_slice(&[0x20, 1, 0x0b]);
        let mut out = Vec::new();
        leb_u32(&mut out, p.len() as u32);
        out.extend_from_slice(&p);
        out
    };

    // b9 ("array_all_ops"): (a8: (ref 1), a16: (ref 2), a32: (ref 3), av: (ref 4), ar: (ref 5)) -> i64
    // Tests array.len, array.set, array.get, array.get_s, array.get_u across all 5 array types!
    // locals: 5: i32 i, 6: i32 n, 7: i64 acc
    let mut b9_code = Vec::new();
    b9_code.extend_from_slice(&[0x20, 0, 0xfb, 0x0f, 0x21, 6]); // n = array.len(a8)
    b9_code.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]); // block $done { loop $lp {
    b9_code.extend_from_slice(&[0x20, 5, 0x20, 6, 0x4f, 0x0d, 1]); // if i >=u n br $done
    // a8[i] = 0x17d + i (tests packing & signed/unsigned i8)
    b9_code.extend_from_slice(&[
        0x20, 0, 0x20, 5, 0x41, 0xfd, 0x02, 0x20, 5, 0x6a, 0xfb, 0x0e, 1,
    ]);
    // a16[i] = 0x17ffd + i (tests packing & signed/unsigned i16)
    b9_code.extend_from_slice(&[
        0x20, 1, 0x20, 5, 0x41, 0xfd, 0xff, 0x05, 0x20, 5, 0x6a, 0xfb, 0x0e, 2,
    ]);
    // a32[i] = i * 17 - 3
    b9_code.extend_from_slice(&[
        0x20, 2, 0x20, 5, 0x20, 5, 0x41, 17, 0x6c, 0x41, 3, 0x6b, 0xfb, 0x0e, 3,
    ]);
    // av[i] = i32x4.splat(i + 5)
    b9_code.extend_from_slice(&[0x20, 3, 0x20, 5, 0x20, 5, 0x41, 5, 0x6a]);
    simd_op(&mut b9_code, 0x11);
    b9_code.extend_from_slice(&[0xfb, 0x0e, 4]);
    // ar[i] = ar[i] (tests ref array.get + array.set!)
    b9_code.extend_from_slice(&[
        0x20, 4, 0x20, 5, 0x20, 4, 0x20, 5, 0xfb, 0x0b, 5, 0xfb, 0x0e, 5,
    ]);
    // Read back all 5 arrays and accumulate into local 7:
    b9_code.extend_from_slice(&[0x20, 7]);
    b9_code.extend_from_slice(&[0x20, 0, 0x20, 5, 0xfb, 0x0c, 1, 0xac, 0x7c]); // array.get_s i8
    b9_code.extend_from_slice(&[0x20, 0, 0x20, 5, 0xfb, 0x0d, 1, 0xad, 0x7c]); // array.get_u i8
    b9_code.extend_from_slice(&[0x20, 1, 0x20, 5, 0xfb, 0x0c, 2, 0xac, 0x7c]); // array.get_s i16
    b9_code.extend_from_slice(&[0x20, 1, 0x20, 5, 0xfb, 0x0d, 2, 0xad, 0x7c]); // array.get_u i16
    b9_code.extend_from_slice(&[0x20, 2, 0x20, 5, 0xfb, 0x0b, 3, 0xac, 0x7c]); // array.get i32
    b9_code.extend_from_slice(&[0x20, 3, 0x20, 5, 0xfb, 0x0b, 4]); // array.get v128
    simd_op(&mut b9_code, 0x1d); // i64x2.extract_lane 1
    b9_code.extend_from_slice(&[1, 0x7c]);
    b9_code.extend_from_slice(&[0x20, 4, 0x20, 5, 0xfb, 0x0b, 5, 0xd1, 0xad, 0x7c]); // ref.is_null(ar[i])
    b9_code.extend_from_slice(&[0x21, 7]);
    b9_code.extend_from_slice(&[0x20, 5, 0x41, 1, 0x6a, 0x21, 5, 0x0c, 0, 0x0b, 0x0b]);
    // Mix array.len of all arrays into result
    b9_code.extend_from_slice(&[
        0x20, 7, 0x20, 1, 0xfb, 0x0f, 0x20, 2, 0xfb, 0x0f, 0x6a, 0x20, 3, 0xfb, 0x0f, 0x6a, 0x20,
        4, 0xfb, 0x0f, 0x6a, 0xad, 0x7c,
    ]);
    let b9 = body(&[(2, 0x7f), (1, 0x7e)], &b9_code);

    // b10 ("array_oob_inner"): (arr: (ref null 3), idx: i32) -> i32 { array.get 3(arr, idx) }
    let b10 = body(&[], &[0x20, 0, 0x20, 1, 0xfb, 0x0b, 3]);
    // b11 ("array_oob_outer"): calls array_oob_inner(arr, idx) + 1
    let b11 = body(&[], &[0x20, 0, 0x20, 1, 0x10, 11, 0x41, 1, 0x6a]);
    // b12 ("struct_null_inner"): (node: (ref null 0)) -> i32 { struct.get 0 0(node) }
    let b12 = body(&[], &[0x20, 0, 0xfb, 0x02, 0, 0]);
    // b13 ("struct_null_outer"): calls struct_null_inner(node) + 1
    let b13 = body(&[], &[0x20, 0, 0x10, 13, 0x41, 1, 0x6a]);

    let mut code_sec = vec![14];
    for b in [
        &b0, &b1, &b2, &b3, &b4, &b5, &b6, &b7, &b8, &b9, &b10, &b11, &b12, &b13,
    ] {
        code_sec.extend_from_slice(b);
    }

    let wasm = wasm_mod(&[
        sec(1, &type_sec),
        sec(2, &imp_sec),
        sec(3, &func_sec),
        sec(7, &exp_sec),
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
            // All 8 non-allocating WasmGC hot bodies (6..=13) MUST compile with zero RegOp::Bail!
            for b in 6..=13 {
                assert!(is_admitted(&m, b), "GC body {b} must be admitted");
                let ff = get_or_compile_ref(&m, b).unwrap();
                assert!(
                    !ff.ops.iter().any(|op| matches!(op, RegOp::Bail { .. })),
                    "GC body {b} must compile with zero RegOp::Bail"
                );
            }
            let f_i31 = get_or_compile_ref(&m, 6).unwrap();
            assert!(
                f_i31
                    .ops
                    .iter()
                    .any(|op| matches!(op, RegOp::RefI31 { .. }))
            );
            assert!(
                f_i31
                    .ops
                    .iter()
                    .any(|op| matches!(op, RegOp::I31Get { .. }))
            );
            let f_walk = get_or_compile_ref(&m, 8).unwrap();
            assert!(
                f_walk
                    .ops
                    .iter()
                    .any(|op| matches!(op, RegOp::StructGet { .. }))
            );
            assert!(
                f_walk
                    .ops
                    .iter()
                    .any(|op| matches!(op, RegOp::StructSet { .. }))
            );
            let f_arr = get_or_compile_ref(&m, 9).unwrap();
            assert!(
                f_arr
                    .ops
                    .iter()
                    .any(|op| matches!(op, RegOp::ArrayLen { .. }))
            );
            assert!(
                f_arr
                    .ops
                    .iter()
                    .any(|op| matches!(op, RegOp::ArrayGet { .. }))
            );
            assert!(
                f_arr
                    .ops
                    .iter()
                    .any(|op| matches!(op, RegOp::ArraySet { .. }))
            );
        }

        let mut st = Store::new(&eng);
        let host_gc = st
            .create_host_func_with_caller(crate::FuncType::new(vec![], vec![]), |caller, _| {
                caller.collect()?;
                Ok(vec![])
            })
            .unwrap();
        let mut lnk = Linker::new(&eng);
        lnk.define("env", "host_gc", External::Func(host_gc))
            .unwrap();
        let ins = lnk.instantiate(&mut st, &m).unwrap();
        let f_make_list = match ins.export(&st, "make_list").unwrap() {
            External::Func(f) => f,
            _ => panic!(),
        };
        let f_make_a8 = match ins.export(&st, "make_arr_i8").unwrap() {
            External::Func(f) => f,
            _ => panic!(),
        };
        let f_make_a16 = match ins.export(&st, "make_arr_i16").unwrap() {
            External::Func(f) => f,
            _ => panic!(),
        };
        let f_make_a32 = match ins.export(&st, "make_arr_i32").unwrap() {
            External::Func(f) => f,
            _ => panic!(),
        };
        let f_make_av = match ins.export(&st, "make_arr_v128").unwrap() {
            External::Func(f) => f,
            _ => panic!(),
        };
        let f_make_ar = match ins.export(&st, "make_arr_ref").unwrap() {
            External::Func(f) => f,
            _ => panic!(),
        };
        let f_i31_ops = match ins.export(&st, "i31_edge_ops").unwrap() {
            External::Func(f) => f,
            _ => panic!(),
        };
        let f_trap_i31 = match ins.export(&st, "trap_null_i31").unwrap() {
            External::Func(f) => f,
            _ => panic!(),
        };
        let f_walk = match ins.export(&st, "walk_and_mutate_list").unwrap() {
            External::Func(f) => f,
            _ => panic!(),
        };
        let f_arr_all = match ins.export(&st, "array_all_ops").unwrap() {
            External::Func(f) => f,
            _ => panic!(),
        };
        let f_arr_oob = match ins.export(&st, "array_oob_outer").unwrap() {
            External::Func(f) => f,
            _ => panic!(),
        };
        let f_struct_null = match ins.export(&st, "struct_null_outer").unwrap() {
            External::Func(f) => f,
            _ => panic!(),
        };

        let mut out = Vec::new();
        // 1) i31 edge cases (zero heap allocation -> runs cleanly at every fuel 0..=N!)
        for x in [
            0i32,
            0x3fff_ffff,
            0x4000_0000,
            0x7fff_ffff,
            i32::MIN,
            -1,
            -42,
        ] {
            let r = st.invoke(f_i31_ops, &[Value::I32(x)]);
            out.push((r, st.current_fuel));
        }
        // 2) i31 null traps (signed & unsigned)
        for signed in [1i32, 0] {
            let r = st.invoke(f_trap_i31, &[Value::I32(signed)]);
            out.push((r, st.current_fuel));
        }
        // 3) Null array (with OOB index -> MUST trap NullReference, NOT OOB!) & null struct traps
        let null_arr = Value::Ref(RefValue::Null(crate::HeapType::Defined(crate::TypeIdx(3))));
        let null_node = Value::Ref(RefValue::Null(crate::HeapType::Defined(crate::TypeIdx(0))));
        let r_anull = st.invoke(f_arr_oob, &[null_arr, Value::I32(999)]);
        out.push((r_anull, st.current_fuel));
        let r_snull = st.invoke(f_struct_null, &[null_node]);
        out.push((r_snull, st.current_fuel));

        // 4) Heap-allocated struct list & arrays (tested at None + generous/tight fuel budgets!)
        let list_len = if fuel.is_some() { 3 } else { 8 };
        let arr_len = if fuel.is_some() { 4 } else { 12 };
        let list_res = st.invoke(f_make_list, &[Value::I32(list_len)]);
        let head_opt = match &list_res {
            Ok(RunOutcome::Returned(v)) => Some(v[0]),
            _ => None,
        };
        if let Some(head) = head_opt {
            let r_walk = st.invoke(f_walk, &[head]);
            out.push((r_walk, st.current_fuel));
        } else {
            out.push((list_res, st.current_fuel));
        }

        let r_a8 = st.invoke(f_make_a8, &[Value::I32(arr_len)]);
        let r_a16 = st.invoke(f_make_a16, &[Value::I32(arr_len)]);
        let r_a32 = st.invoke(f_make_a32, &[Value::I32(arr_len)]);
        let r_av = st.invoke(f_make_av, &[Value::I32(arr_len)]);
        let r_ar = st.invoke(
            f_make_ar,
            &[Value::I32(arr_len), head_opt.unwrap_or(null_node)],
        );
        let r_a32_empty = st.invoke(f_make_a32, &[Value::I32(0)]);
        if let (
            Ok(RunOutcome::Returned(a8)),
            Ok(RunOutcome::Returned(a16)),
            Ok(RunOutcome::Returned(a32)),
            Ok(RunOutcome::Returned(av)),
            Ok(RunOutcome::Returned(ar)),
            Ok(RunOutcome::Returned(a32_empty)),
        ) = (&r_a8, &r_a16, &r_a32, &r_av, &r_ar, &r_a32_empty)
        {
            let r_arr = st.invoke(f_arr_all, &[a8[0], a16[0], a32[0], av[0], ar[0]]);
            out.push((r_arr, st.current_fuel));
            for (arr_v, ix) in [(a32[0], arr_len), (a32[0], -1), (a32_empty[0], 0)] {
                let r = st.invoke(f_arr_oob, &[arr_v, Value::I32(ix)]);
                out.push((r, st.current_fuel));
            }
        } else {
            out.push((
                r_a8.map(|_| RunOutcome::Returned(vec![Value::I32(1)])),
                st.current_fuel,
            ));
            out.push((
                r_a32.map(|_| RunOutcome::Returned(vec![Value::I32(1)])),
                st.current_fuel,
            ));
        }
        out
    };

    let dec = run_case(ExecutionPolicy::Decoded, None);
    let reg = run_case(ExecutionPolicy::Register, None);
    assert_eq!(dec, reg);

    // Verify exact trap codes and 2-frame backtraces!
    let i31_null_s = reg[7].0.as_ref().unwrap_err();
    assert_eq!(i31_null_s.trap_code, Some(crate::TrapCode::NullReference));
    let i31_null_u = reg[8].0.as_ref().unwrap_err();
    assert_eq!(i31_null_u.trap_code, Some(crate::TrapCode::NullReference));

    // Null array with OOB index MUST trap NullReference (null check takes precedence!)
    let arr_null = reg[9].0.as_ref().unwrap_err();
    assert_eq!(arr_null.trap_code, Some(crate::TrapCode::NullReference));
    assert_eq!(arr_null.backtrace().len(), 2);

    // Null struct 2-frame backtrace
    let struct_null = reg[10].0.as_ref().unwrap_err();
    assert_eq!(struct_null.trap_code, Some(crate::TrapCode::NullReference));
    assert_eq!(struct_null.backtrace().len(), 2);
    assert_eq!(
        struct_null.backtrace()[0].func_name.as_deref(),
        Some("struct_null_inner")
    );
    assert_eq!(
        struct_null.backtrace()[1].func_name.as_deref(),
        Some("struct_null_outer")
    );

    // Array OOB 2-frame backtrace (index 13 = a32[12])
    let arr_oob = reg[13].0.as_ref().unwrap_err();
    assert_eq!(arr_oob.backtrace().len(), 2);
    assert_eq!(
        arr_oob.backtrace()[0].func_name.as_deref(),
        Some("array_oob_inner")
    );
    assert_eq!(
        arr_oob.backtrace()[1].func_name.as_deref(),
        Some("array_oob_outer")
    );

    // Exact source-level fuel sweep across all GC ops & traps!
    for fuel in [0u64, 1, 2, 3, 4, 5, 7, 10, 15, 30, 80, 150, 300, 600] {
        assert_eq!(
            run_case(ExecutionPolicy::Decoded, Some(fuel)),
            run_case(ExecutionPolicy::Register, Some(fuel)),
            "WasmGC fuel parity mismatch at fuel={fuel}"
        );
    }

    // Cancellation parity in WasmGC struct walk loop!
    for policy in [ExecutionPolicy::Decoded, ExecutionPolicy::Register] {
        let cfg = Config {
            features: FeatureSet::all_phase3_core(),
            ..Default::default()
        };
        let eng = Engine::with_execution_policy(cfg, policy).unwrap();
        let m = eng.compile(&wasm).unwrap();
        let mut st = Store::new(&eng);
        let host_gc = st
            .create_host_func_with_caller(crate::FuncType::new(vec![], vec![]), |caller, _| {
                caller.collect()?;
                Ok(vec![])
            })
            .unwrap();
        let mut lnk = Linker::new(&eng);
        lnk.define("env", "host_gc", External::Func(host_gc))
            .unwrap();
        let ins = lnk.instantiate(&mut st, &m).unwrap();
        let External::Func(f_make) = ins.export(&st, "make_list").unwrap() else {
            panic!();
        };
        let External::Func(f_walk) = ins.export(&st, "walk_and_mutate_list").unwrap() else {
            panic!();
        };
        let RunOutcome::Returned(list_out) = st.invoke(f_make, &[Value::I32(8)]).unwrap() else {
            panic!();
        };
        st.cancellation.cancel();
        let err = st.invoke(f_walk, &[list_out[0]]).unwrap_err();
        assert_eq!(err.kind, ErrorKind::ResourceLimit);
    }
}

#[test]
fn fast_register_unboxed_simd_splat_extend_lane_mem_parity() {
    fn memarg(out: &mut Vec<u8>, mem: u32, offset: u64) {
        if mem == 0 {
            out.push(0x00);
        } else {
            out.push(0x40);
            leb_u32(out, mem);
        }
        let mut v = offset;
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

    // Memories:
    //   mem 0: 32-bit, 2 pages (128 KiB — allows testing offset > 65535 on load_lane!)
    //   mem 1: 64-bit, 1 page (64 KiB — tests SimdMemGen dense path on memory64 mem >= 1!)
    let mut type_sec = vec![3];
    type_sec.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x7e]); // 0: (i32) -> i64 ("all_simd_mem_ops")
    type_sec.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x7f]); // 1: (i32) -> i32 ("oob_inner" / "oob_outer")
    type_sec.extend_from_slice(&[0x60, 1, 0x7e, 1, 0x7e]); // 2: (i64) -> i64 ("mem1_simd_oob")

    let func_sec = vec![4, 0, 1, 1, 2];
    let mem_sec = vec![2, 0x00, 2, 0x04, 1];
    let mut exp_sec = vec![4];
    for (name, idx) in [
        ("all_simd_mem_ops", 0u32),
        ("oob_inner", 1),
        ("oob_outer", 2),
        ("mem1_simd_oob", 3),
    ] {
        leb_u32(&mut exp_sec, name.len() as u32);
        exp_sec.extend_from_slice(name.as_bytes());
        exp_sec.push(0x00);
        leb_u32(&mut exp_sec, idx);
    }

    // Seed bytes containing signed/unsigned edge values (0x00, 0x7f, 0x80, 0xff, etc.) at mem0[0..16] and mem0[70000..70016]
    let seed: [u8; 16] = [
        0x00, 0x7f, 0x80, 0xff, 0x01, 0xfe, 0x12, 0x9a, 0x34, 0xbc, 0x56, 0xde, 0x78, 0xf0, 0xaa,
        0x55,
    ];
    let mut data_sec = vec![2];
    // Segment 0: mem0 at offset 0
    data_sec.extend_from_slice(&[0x00, 0x41, 0x00, 0x0b, 16]);
    data_sec.extend_from_slice(&seed);
    // Segment 1: mem0 at offset 70000 (tests LoadV128Lane offset > u16::MAX -> SimdMemGen dense!)
    data_sec.extend_from_slice(&[0x00, 0x41]);
    leb_u32(&mut data_sec, 70_000);
    data_sec.extend_from_slice(&[0x0b, 16]);
    data_sec.extend_from_slice(&seed);

    // Body 0 ("all_simd_mem_ops"): (base: i32) -> i64
    // Locals: 1: v128 acc_v, 2: i64 acc
    let mut b0 = Vec::new();
    // Copy seed into mem1[0..16] via v128.load mem0 + v128.store mem1
    b0.extend_from_slice(&[0x42, 0, 0x20, 0]);
    simd_op(&mut b0, 0x00);
    memarg(&mut b0, 0, 0);
    simd_op(&mut b0, 0x0b);
    memarg(&mut b0, 1, 0);

    let mix_v = |out: &mut Vec<u8>| {
        // Takes v128 on stack, mixes lo ^ (hi * 31) into local 2 (i64 acc), also updates local 1
        out.extend_from_slice(&[0x22, 1]); // local.tee 1
        simd_op(out, 0x1d); // i64x2.extract_lane 0
        out.push(0);
        out.extend_from_slice(&[0x20, 1]);
        simd_op(out, 0x1d); // i64x2.extract_lane 1
        out.push(1);
        out.extend_from_slice(&[0x42, 31, 0x7e, 0x85, 0x20, 2, 0x7c, 0x21, 2]);
    };

    // 1) All 12 splat / extend / zero loads on mem0 (emits LoadV128Kind!)
    for sub in [
        0x01u32, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x5c, 0x5d,
    ] {
        b0.extend_from_slice(&[0x20, 0]);
        simd_op(&mut b0, sub);
        memarg(&mut b0, 0, 0);
        mix_v(&mut b0);
    }
    // 2) Same 12 splat / extend / zero loads on mem1 (memory64 -> SimdMemGen dense path!)
    for sub in [
        0x01u32, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x5c, 0x5d,
    ] {
        b0.extend_from_slice(&[0x20, 0, 0xad]); // i64 addr
        simd_op(&mut b0, sub);
        memarg(&mut b0, 1, 0);
        mix_v(&mut b0);
    }
    // 3) All 4 load*_lane widths across word0/word1 boundary lanes on mem0 (emits LoadV128Lane!)
    //    AND self-overwrite local 1 (`dst == src_vec`)!
    for (sub, lanes) in [
        (0x54u32, &[0u8, 7, 8, 15][..]),
        (0x55, &[0, 3, 4, 7]),
        (0x56, &[0, 1, 2, 3]),
        (0x57, &[0, 1]),
    ] {
        for &lane in lanes {
            b0.extend_from_slice(&[0x20, 0, 0x20, 1]);
            simd_op(&mut b0, sub);
            memarg(&mut b0, 0, u64::from(lane));
            b0.push(lane);
            b0.extend_from_slice(&[0x21, 1]); // local.set 1 -> dst == src_vec!
            b0.extend_from_slice(&[0x20, 1]);
            mix_v(&mut b0);
        }
    }
    // 4) Load*_lane with offset > 65535 (70000) on mem0 (emits SimdMemGen dense!)
    b0.extend_from_slice(&[0x20, 0, 0x20, 1]);
    simd_op(&mut b0, 0x56);
    memarg(&mut b0, 0, 70_000);
    b0.push(2);
    mix_v(&mut b0);

    // 5) All 4 store*_lane widths across boundary lanes on mem0 (emits StoreV128Lane!) + mem1 (SimdMemGen!)
    let mut dst_off = 256u64;
    for (sub, lanes) in [
        (0x58u32, &[0u8, 7, 8, 15][..]),
        (0x59, &[0, 3, 4, 7]),
        (0x5a, &[0, 1, 2, 3]),
        (0x5b, &[0, 1]),
    ] {
        for &lane in lanes {
            // store*_lane to mem0[dst_off]
            b0.extend_from_slice(&[0x41, 0, 0x20, 1]);
            simd_op(&mut b0, sub);
            memarg(&mut b0, 0, dst_off);
            b0.push(lane);
            // store*_lane to mem1[dst_off]
            b0.extend_from_slice(&[0x42, 0, 0x20, 1]);
            simd_op(&mut b0, sub);
            memarg(&mut b0, 1, dst_off);
            b0.push(lane);
            dst_off += 8;
        }
    }
    // Hash written region from both mem0 and mem1 into acc!
    for off in (256u64..dst_off).step_by(8) {
        b0.extend_from_slice(&[0x20, 2, 0x41, 0, 0x29]);
        memarg(&mut b0, 0, off);
        b0.extend_from_slice(&[0x7c, 0x42, 0, 0x29]);
        memarg(&mut b0, 1, off);
        b0.extend_from_slice(&[0x85, 0x21, 2]);
    }
    b0.extend_from_slice(&[0x20, 2]);

    // Body 1 ("oob_inner"): (addr: i32) -> i32 { i32x4.extract_lane 0 (v128.load32_splat mem0[addr]) }
    let mut b1 = vec![0x20, 0];
    simd_op(&mut b1, 0x09);
    memarg(&mut b1, 0, 0);
    simd_op(&mut b1, 0x1b);
    b1.push(0);

    // Body 2 ("oob_outer"): calls oob_inner(addr) + 1
    let b2 = vec![0x20, 0, 0x10, 1, 0x41, 1, 0x6a];

    // Body 3 ("mem1_simd_oob"): (addr: i64) -> i64 { i64x2.extract_lane 0 (v128.load64_splat mem1[addr + 4]) }
    let mut b3 = vec![0x20, 0];
    simd_op(&mut b3, 0x0a);
    memarg(&mut b3, 1, 4);
    simd_op(&mut b3, 0x1d);
    b3.push(0);

    let mut code_sec = vec![4];
    code_sec.extend_from_slice(&body(&[(1, 0x7b), (1, 0x7e)], &b0));
    code_sec.extend_from_slice(&body(&[], &b1));
    code_sec.extend_from_slice(&body(&[], &b2));
    code_sec.extend_from_slice(&body(&[], &b3));

    let wasm = wasm_mod(&[
        sec(1, &type_sec),
        sec(3, &func_sec),
        sec(5, &mem_sec),
        sec(7, &exp_sec),
        sec(10, &code_sec),
        sec(11, &data_sec),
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
            for b in 0..4 {
                assert!(is_admitted(&m, b), "SIMD mem body {b} must be admitted");
                let ff = get_or_compile_ref(&m, b).unwrap();
                assert!(
                    !ff.ops.iter().any(|op| matches!(op, RegOp::Bail { .. })),
                    "SIMD mem body {b} must compile with zero RegOp::Bail"
                );
            }
            let f0 = get_or_compile_ref(&m, 0).unwrap();
            assert!(
                f0.ops
                    .iter()
                    .any(|op| matches!(op, RegOp::LoadV128Kind { .. }))
            );
            assert!(
                f0.ops
                    .iter()
                    .any(|op| matches!(op, RegOp::LoadV128Lane { .. }))
            );
            assert!(
                f0.ops
                    .iter()
                    .any(|op| matches!(op, RegOp::StoreV128Lane { .. }))
            );
            assert!(
                f0.ops
                    .iter()
                    .any(|op| matches!(op, RegOp::SimdMemGen { .. }))
            );
        }
        let mut st = Store::new(&eng);
        let ins = Linker::new(&eng).instantiate(&mut st, &m).unwrap();
        let f_all = match ins.export(&st, "all_simd_mem_ops").unwrap() {
            External::Func(f) => f,
            _ => panic!(),
        };
        let f_oob_outer = match ins.export(&st, "oob_outer").unwrap() {
            External::Func(f) => f,
            _ => panic!(),
        };
        let f_mem1_oob = match ins.export(&st, "mem1_simd_oob").unwrap() {
            External::Func(f) => f,
            _ => panic!(),
        };

        let mut out = Vec::new();
        st.current_fuel = fuel;
        let r_main = st.invoke(f_all, &[Value::I32(0)]);
        out.push((r_main, st.current_fuel));
        // Exact edge OOB on mem0 (131072 - 4 + 1 = 131069 traps!)
        st.current_fuel = fuel;
        let r_oob0 = st.invoke(f_oob_outer, &[Value::I32(131_069)]);
        out.push((r_oob0, st.current_fuel));
        // mem1 memory64 4 GiB OOB + u64 overflow trap!
        st.current_fuel = fuel;
        let r_oob1 = st.invoke(f_mem1_oob, &[Value::I64(1i64 << 32)]);
        out.push((r_oob1, st.current_fuel));
        st.current_fuel = fuel;
        let r_ovf1 = st.invoke(f_mem1_oob, &[Value::I64((u64::MAX - 2) as i64)]);
        out.push((r_ovf1, st.current_fuel));
        out
    };

    let dec = run_case(ExecutionPolicy::Decoded, None);
    let reg = run_case(ExecutionPolicy::Register, None);
    assert_eq!(dec, reg);

    // Verify 2-frame backtrace on SIMD LoadV128Kind OOB trap!
    let oob_err = reg[1].0.as_ref().unwrap_err();
    assert_eq!(oob_err.trap_code, Some(crate::TrapCode::MemoryOutOfBounds));
    assert_eq!(oob_err.backtrace().len(), 2);
    assert_eq!(
        oob_err.backtrace()[0].func_name.as_deref(),
        Some("oob_inner")
    );
    assert_eq!(
        oob_err.backtrace()[1].func_name.as_deref(),
        Some("oob_outer")
    );
    assert_eq!(
        reg[2].0.as_ref().unwrap_err().trap_code,
        Some(crate::TrapCode::MemoryOutOfBounds)
    );
    assert_eq!(
        reg[3].0.as_ref().unwrap_err().trap_code,
        Some(crate::TrapCode::MemoryOutOfBounds)
    );

    // Fuel sweep parity!
    for fuel in [0u64, 1, 2, 3, 5, 10, 25, 100, 400] {
        assert_eq!(
            run_case(ExecutionPolicy::Decoded, Some(fuel)),
            run_case(ExecutionPolicy::Register, Some(fuel)),
            "SIMD mem fuel parity mismatch at fuel={fuel}"
        );
    }
}

#[test]
fn fast_register_wasmgc_alloc_bulk_casts_and_custom_descriptors_full_parity() {
    fn gc_op(code: &mut Vec<u8>, sub: u32) {
        code.push(0xfb);
        leb_u32(code, sub);
    }

    // Type section:
    // Group 0 (rec 6 types):
    //   0: sub (struct (field (mut i8)) (field (mut i64)) (field (mut anyref)))
    //   1: sub 0 (struct (field (mut i8)) (field (mut i64)) (field (mut anyref)) (field (mut v128)))
    //   2: array (mut i16)
    //   3: array (mut anyref)
    //   4: sub final (descriptor 5) (struct (field (mut i32)) (field (mut anyref)))
    //   5: sub final (describes 4) (struct (field i32))
    // Group 1..5 (func types):
    //   6: () -> ()                  (import env.collect)
    //   7: (externref) -> i64        (main_gc_suite)
    //   8: (i32) -> i32              (cast_trap_inner / cast_trap_outer)
    //   9: (i32) -> i32              (desc_trap_inner / desc_trap_outer)
    //  10: (i32) -> i32              (alloc_many_arrays)
    //  11: (i32) -> i32              (br_cast_ret_depth)
    let mut type_sec = vec![7]; // 7 entries in type section (1 rec + 6 funcs)
    // Rec group of 6 GC types (indices 0..=5):
    type_sec.extend_from_slice(&[
        0x4e, 6, // rec 6
        // 0: sub (struct (mut i8) (mut i64) (mut anyref))
        0x50, 0, 0x5f, 3, 0x78, 1, 0x7e, 1, 0x6e, 1,
        // 1: sub 0 (struct (mut i8) (mut i64) (mut anyref) (mut v128))
        0x50, 1, 0, 0x5f, 4, 0x78, 1, 0x7e, 1, 0x6e, 1, 0x7b, 1, // 2: array (mut i16)
        0x5e, 0x77, 1, // 3: array (mut anyref)
        0x5e, 0x6e, 1, // 4: descriptor 5 (struct (mut i32) (mut anyref))
        0x4d, 5, 0x5f, 2, 0x7f, 1, 0x6e, 1, // 5: describes 4 (struct (imm i32))
        0x4c, 4, 0x5f, 1, 0x7f, 0,
    ]);
    // 6..=11 func types:
    type_sec.extend_from_slice(&[0x60, 0, 0]); // 6: () -> ()
    type_sec.extend_from_slice(&[0x60, 1, 0x6f, 1, 0x7e]); // 7: (externref) -> i64
    type_sec.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x7f]); // 8: (i32) -> i32
    type_sec.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x7f]); // 9: (i32) -> i32
    type_sec.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x7f]); // 10: (i32) -> i32
    type_sec.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x7f]); // 11: (i32) -> i32

    // Import func 0: env.collect (type 6)
    let mut imp_sec = vec![1];
    for s in ["env", "collect"] {
        leb_u32(&mut imp_sec, s.len() as u32);
        imp_sec.extend_from_slice(s.as_bytes());
    }
    imp_sec.extend_from_slice(&[0x00, 6]);

    // 7 defined functions (indices 1..=7):
    //   1: main_gc_suite (type 7)
    //   2: cast_trap_inner (type 8)
    //   3: cast_trap_outer (type 8)
    //   4: desc_trap_inner (type 9)
    //   5: desc_trap_outer (type 9)
    //   6: alloc_many_arrays (type 10)
    //   7: br_cast_ret_depth (type 11)
    let func_sec = vec![7, 7, 8, 8, 9, 9, 10, 11];

    let mut exp_sec = vec![5];
    for (name, idx) in [
        ("main_gc_suite", 1u32),
        ("cast_trap_outer", 3),
        ("desc_trap_outer", 5),
        ("alloc_many_arrays", 6),
        ("br_cast_ret_depth", 7),
    ] {
        leb_u32(&mut exp_sec, name.len() as u32);
        exp_sec.extend_from_slice(name.as_bytes());
        exp_sec.push(0x00);
        leb_u32(&mut exp_sec, idx);
    }

    // Passive element segment 0: 3 anyref items (i31(11), i31(22), null any)
    let mut elem_sec = vec![1];
    elem_sec.push(0x05); // passive with reftype + exprs
    elem_sec.push(0x6e); // anyref
    elem_sec.push(3); // 3 exprs
    // i31.new(11)
    elem_sec.extend_from_slice(&[0x41, 11, 0xfb, 0x1c, 0x0b]);
    // i31.new(22)
    elem_sec.extend_from_slice(&[0x41, 22, 0xfb, 0x1c, 0x0b]);
    // ref.null any
    elem_sec.extend_from_slice(&[0xd0, 0x6e, 0x0b]);

    // DataCount section (section 12) = 1 passive data segment (required for array.new_data/init_data!)
    let datacount_sec = vec![1];
    // Data section (section 11): 1 passive segment with 12 bytes (6 x i16 little-endian)
    let mut data_sec = vec![1, 0x01, 12];
    for v in [10i16, -20, 300, -400, 5000, -6000] {
        data_sec.extend_from_slice(&v.to_le_bytes());
    }

    // Body 0 (func 1: main_gc_suite): (param 0: externref) -> i64
    // Locals:
    //   1: i64 acc
    //   2: (ref null 0) s0
    //   3: (ref null 1) s1
    //   4: (ref null 2) a16
    //   5: (ref null 3) aref
    //   6: anyref any_tmp
    //   7: (ref null 5) d1
    //   8: (ref null 5) d2
    //   9: (ref null 4) sd1
    //  10: (ref null 4) sd2
    let mut b0 = Vec::new();
    let mix = |code: &mut Vec<u8>| {
        // stack has i64; acc = acc * 131 + val
        code.extend_from_slice(&[0x20, 1, 0x42, 0x83, 0x01, 0x7e, 0x7c, 0x21, 1]);
    };
    let mix_i32 = |code: &mut Vec<u8>| {
        code.push(0xad); // i64.extend_i32_u
        mix(code);
    };

    // (1) struct.new 0 + struct.new_default 0 + struct.new 1 (with v128!)
    b0.extend_from_slice(&[0x41, 0x7f, 0x42, 42, 0x41, 7]);
    gc_op(&mut b0, 0x1c); // ref.i31(7)
    gc_op(&mut b0, 0x00); // struct.new 0
    b0.push(0);
    b0.extend_from_slice(&[0x21, 2]); // local.set 2 (s0)

    gc_op(&mut b0, 0x01); // struct.new_default 0
    b0.push(0);
    gc_op(&mut b0, 0x02); // struct.get 0 1 (default i64 == 0)
    b0.extend_from_slice(&[0, 1]);
    mix(&mut b0);

    b0.extend_from_slice(&[0x41, 0x05, 0x42, 99, 0x20, 2]);
    simd_op(&mut b0, 0x0c); // v128.const
    b0.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16]);
    gc_op(&mut b0, 0x00); // struct.new 1
    b0.push(1);
    b0.extend_from_slice(&[0x21, 3]); // local.set 3 (s1)

    // Trigger host GC collect while s0 & s1 are ONLY live in fast register slots!
    b0.extend_from_slice(&[0x10, 0]);

    // Verify s1 fields survived collection (including packed i8 sign-ext + v128 + nested s0!)
    b0.extend_from_slice(&[0x20, 3]);
    gc_op(&mut b0, 0x03); // struct.get_s 1 0
    b0.extend_from_slice(&[1, 0]);
    mix_i32(&mut b0);
    b0.extend_from_slice(&[0x20, 3]);
    gc_op(&mut b0, 0x02); // struct.get 1 3 (v128)
    b0.extend_from_slice(&[1, 3]);
    simd_op(&mut b0, 0x1d); // i64x2.extract_lane 1
    b0.push(1);
    mix(&mut b0);

    // (2) array.new, array.new_default, array.new_fixed, array.new_data, array.fill, array.copy (overlap!), array.init_data
    b0.extend_from_slice(&[0x41, 0x33, 0x41, 6]);
    gc_op(&mut b0, 0x06); // array.new 2 (len 6, val 0x33)
    b0.push(2);
    b0.extend_from_slice(&[0x21, 4]); // a16

    // array.new_default 2 (len 4) -> array.fill(1, -77, 2) -> read element 2
    b0.extend_from_slice(&[0x41, 4]);
    gc_op(&mut b0, 0x07); // array.new_default 2
    b0.push(2);
    b0.extend_from_slice(&[0x22, 4, 0x41, 1, 0x41]);
    // -77 in signed LEB128 = 0x33 | 0x80? -77 + 128 = 51 -> 0xb3, 0x7f
    b0.extend_from_slice(&[0xb3, 0x7f, 0x41, 2]);
    gc_op(&mut b0, 0x10); // array.fill 2
    b0.push(2);
    b0.extend_from_slice(&[0x20, 4, 0x41, 2]);
    gc_op(&mut b0, 0x0c); // array.get_s 2
    b0.push(2);
    mix_i32(&mut b0);

    // array.new_fixed 2 len=4: [100, 200, 300, 400]
    b0.extend_from_slice(&[0x41, 100 & 0x7f]);
    b0.extend_from_slice(&[0x41, 0xc8, 0x01]);
    b0.extend_from_slice(&[0x41, 0xac, 0x02]);
    b0.extend_from_slice(&[0x41, 0x90, 0x03]);
    gc_op(&mut b0, 0x08); // array.new_fixed 2 4
    b0.extend_from_slice(&[2, 4]);
    b0.extend_from_slice(&[0x21, 4]);
    // Overlapping self-copy forward: a16[1..4] = a16[0..3] => [100, 100, 200, 300]
    b0.extend_from_slice(&[0x20, 4, 0x41, 1, 0x20, 4, 0x41, 0, 0x41, 3]);
    gc_op(&mut b0, 0x11); // array.copy 2 2
    b0.extend_from_slice(&[2, 2]);
    // Overlapping self-copy backward: a16[0..3] = a16[1..4] => [100, 200, 300, 300]
    b0.extend_from_slice(&[0x20, 4, 0x41, 0, 0x20, 4, 0x41, 1, 0x41, 3]);
    gc_op(&mut b0, 0x11); // array.copy 2 2
    b0.extend_from_slice(&[2, 2]);
    for i in 0u8..4 {
        b0.extend_from_slice(&[0x20, 4, 0x41, i]);
        gc_op(&mut b0, 0x0d); // array.get_u 2
        b0.push(2);
        mix_i32(&mut b0);
    }

    // array.new_data 2 seg=0 (from byte 2, len 4 -> [-20, 300, -400, 5000])
    b0.extend_from_slice(&[0x41, 2, 0x41, 4]);
    gc_op(&mut b0, 0x09); // array.new_data 2 0
    b0.extend_from_slice(&[2, 0]);
    b0.extend_from_slice(&[0x21, 4]);
    // array.init_data 2 seg=0 (dst=a16, dst_off=1, src_byte_off=0, len=2 -> [-20, 10, -20, 5000])
    b0.extend_from_slice(&[0x20, 4, 0x41, 1, 0x41, 0, 0x41, 2]);
    gc_op(&mut b0, 0x12); // array.init_data 2 0
    b0.extend_from_slice(&[2, 0]);
    for i in 0u8..4 {
        b0.extend_from_slice(&[0x20, 4, 0x41, i]);
        gc_op(&mut b0, 0x0c); // array.get_s 2
        b0.push(2);
        mix_i32(&mut b0);
    }

    // (3) array.new_elem + array.init_elem on type 3 (array anyref)
    b0.extend_from_slice(&[0x41, 0, 0x41, 3]);
    gc_op(&mut b0, 0x0a); // array.new_elem 3 0
    b0.extend_from_slice(&[3, 0]);
    b0.extend_from_slice(&[0x21, 5]); // aref = [i31(11), i31(22), null]
    // array.init_elem 3 0: aref[1..3] = elem[0..2] => [i31(11), i31(11), i31(22)]
    b0.extend_from_slice(&[0x20, 5, 0x41, 1, 0x41, 0, 0x41, 2]);
    gc_op(&mut b0, 0x13); // array.init_elem 3 0
    b0.extend_from_slice(&[3, 0]);
    for i in 0u8..3 {
        b0.extend_from_slice(&[0x20, 5, 0x41, i]);
        gc_op(&mut b0, 0x0b); // array.get 3
        b0.push(3);
        gc_op(&mut b0, 0x16); // ref.cast i31
        b0.push(0x6c);
        gc_op(&mut b0, 0x1d); // i31.get_s
        mix_i32(&mut b0);
    }

    // (4) any.convert_extern / extern.convert_any roundtrip on host externref (param 0), s0, i31, null!
    // param 0 (host externref) -> any.convert_extern -> ref.test any (1), ref.test eq (0), extern.convert_any -> ref.test extern (1)
    b0.extend_from_slice(&[0x20, 0]);
    gc_op(&mut b0, 0x1a); // any.convert_extern
    b0.extend_from_slice(&[0x22, 6]); // local.tee 6
    gc_op(&mut b0, 0x14); // ref.test any
    b0.push(0x6e);
    mix_i32(&mut b0);
    b0.extend_from_slice(&[0x20, 6]);
    gc_op(&mut b0, 0x14); // ref.test eq (must be 0 for internalized host extern!)
    b0.push(0x6d);
    mix_i32(&mut b0);
    b0.extend_from_slice(&[0x20, 6]);
    gc_op(&mut b0, 0x1b); // extern.convert_any
    gc_op(&mut b0, 0x14); // ref.test extern
    b0.push(0x6f);
    mix_i32(&mut b0);
    // GC struct -> extern.convert_any -> any.convert_extern -> ref.cast 0 -> read field 1 (42)!
    b0.extend_from_slice(&[0x20, 2]);
    gc_op(&mut b0, 0x1b); // extern.convert_any
    gc_op(&mut b0, 0x1a); // any.convert_extern
    gc_op(&mut b0, 0x16); // ref.cast 0
    b0.push(0);
    gc_op(&mut b0, 0x02); // struct.get 0 1
    b0.extend_from_slice(&[0, 1]);
    mix(&mut b0);
    // null extern -> any.convert_extern -> ref.test null any (1), ref.test any (0)
    b0.extend_from_slice(&[0xd0, 0x6f]);
    gc_op(&mut b0, 0x1a);
    b0.extend_from_slice(&[0x22, 6]);
    gc_op(&mut b0, 0x15); // ref.test null any
    b0.push(0x6e);
    mix_i32(&mut b0);
    b0.extend_from_slice(&[0x20, 6]);
    gc_op(&mut b0, 0x14); // ref.test any (non-null -> 0)
    b0.push(0x6e);
    mix_i32(&mut b0);

    // (5) ref.test / ref.test null / ref.cast / ref.cast null / exact heap types / br_on_cast / br_on_cast_fail
    // s1 (type 1 <: type 0):
    //   ref.test (ref 0) == 1
    //   ref.test (ref (exact 0)) == 0  (exact excludes proper subtype!)
    //   ref.test (ref (exact 1)) == 1
    //   ref.test (ref null 1) on s0 == 0
    //   ref.test (ref null 1) on (ref.null none) == 1
    b0.extend_from_slice(&[0x20, 3]);
    gc_op(&mut b0, 0x14);
    b0.push(0);
    mix_i32(&mut b0);

    b0.extend_from_slice(&[0x20, 3]);
    gc_op(&mut b0, 0x14);
    b0.extend_from_slice(&[0x62, 0]); // exact 0
    mix_i32(&mut b0);

    b0.extend_from_slice(&[0x20, 3]);
    gc_op(&mut b0, 0x14);
    b0.extend_from_slice(&[0x62, 1]); // exact 1
    mix_i32(&mut b0);

    b0.extend_from_slice(&[0x20, 2]);
    gc_op(&mut b0, 0x15);
    b0.push(1);
    mix_i32(&mut b0);

    b0.extend_from_slice(&[0xd0, 0x71]); // ref.null none
    gc_op(&mut b0, 0x17); // ref.cast null 1 (succeeds on null!)
    b0.push(1);
    b0.push(0xd1); // ref.is_null -> 1
    mix_i32(&mut b0);

    // br_on_cast (taken for s1 -> type 1; fallthrough for s0 -> type 1)
    for local_idx in [3u8, 2u8] {
        // (block $hit (result (ref 1))
        //   (local.get local_idx)
        //   (br_on_cast 0 (ref null any) (ref 1))
        //   drop
        //   (local.get 3) (ref.as_non_null)
        // ) -> get field 1
        b0.extend_from_slice(&[0x02, 0x64, 1]);
        b0.extend_from_slice(&[0x20, local_idx]);
        gc_op(&mut b0, 0x18); // br_on_cast flags=1 (from nullable, to non-null), depth=0, from=any, to=1
        b0.extend_from_slice(&[1, 0, 0x6e, 1]);
        b0.extend_from_slice(&[0x1a, 0x20, 2]); // fallthrough: drop, push s0? no, push s1 to satisfy result type (ref 1), mix flag!
        b0.pop();
        b0.pop();
        b0.extend_from_slice(&[0x41, 77]);
        mix_i32(&mut b0);
        b0.extend_from_slice(&[0x20, 3, 0xd4, 0x0b]);
        gc_op(&mut b0, 0x02); // struct.get 1 1
        b0.extend_from_slice(&[1, 1]);
        mix(&mut b0);
    }

    // br_on_cast_fail (taken for s0 -> type 1; fallthrough for s1 -> type 1)
    for local_idx in [2u8, 3u8] {
        // (block $miss (result anyref)
        //   (local.get local_idx)
        //   (br_on_cast_fail 0 (ref null any) (ref 1))
        //   ;; fallthrough: matched (ref 1)! mix 555 and return it as anyref
        //   ...
        // )
        b0.extend_from_slice(&[0x02, 0x6e]);
        b0.extend_from_slice(&[0x20, local_idx]);
        gc_op(&mut b0, 0x19); // br_on_cast_fail flags=1 (from nullable, to non-null), depth=0, from=any, to=1
        b0.extend_from_slice(&[1, 0, 0x6e, 1]);
        b0.extend_from_slice(&[0x21, 6, 0x41, 0xab, 0x04]); // fallthrough: save ref, mix 555
        mix_i32(&mut b0);
        b0.extend_from_slice(&[0x20, 6, 0x0b, 0x1a]); // end block, drop
    }

    // (6) custom_descriptors: struct.new_desc, struct.new_default_desc, ref.get_desc,
    //     ref.cast_desc_eq, ref.cast_desc_eq null, br_on_cast_desc_eq, br_on_cast_desc_eq_fail!
    // Create two distinct descriptors d1 (field=111) and d2 (field=222) of the SAME type 5!
    b0.extend_from_slice(&[0x41, 0xef, 0x00]); // 111
    gc_op(&mut b0, 0x00); // struct.new 5
    b0.push(5);
    b0.extend_from_slice(&[0x21, 7]); // d1

    b0.extend_from_slice(&[0x41, 0xde, 0x01]); // 222
    gc_op(&mut b0, 0x00); // struct.new 5
    b0.push(5);
    b0.extend_from_slice(&[0x21, 8]); // d2

    // sd1 = struct.new_desc 4 (field0=1234, field1=s0, desc=d1)
    b0.extend_from_slice(&[0x41, 0xd2, 0x09, 0x20, 2, 0x20, 7]);
    gc_op(&mut b0, 0x20); // struct.new_desc 4
    b0.push(4);
    b0.extend_from_slice(&[0x21, 9]); // sd1

    // sd2 = struct.new_default_desc 4 (desc=d2)
    b0.extend_from_slice(&[0x20, 8]);
    gc_op(&mut b0, 0x21); // struct.new_default_desc 4
    b0.push(4);
    b0.extend_from_slice(&[0x21, 10]); // sd2

    // Trigger host GC collect again with described objects + descriptors live ONLY in fast registers!
    b0.extend_from_slice(&[0x10, 0]);

    // ref.get_desc 4 on sd1 -> read desc field 0 (111) and ref.eq with d1 (1) and d2 (0)
    b0.extend_from_slice(&[0x20, 9]);
    gc_op(&mut b0, 0x22); // ref.get_desc 4
    b0.push(4);
    b0.extend_from_slice(&[0x22, 11]); // local.tee 11 : (ref null (exact 5))
    gc_op(&mut b0, 0x02); // struct.get 5 0
    b0.extend_from_slice(&[5, 0]);
    mix_i32(&mut b0);
    b0.extend_from_slice(&[0x20, 11, 0x20, 7, 0xd3]); // ref.eq(get_desc(sd1), d1) == 1
    mix_i32(&mut b0);
    b0.extend_from_slice(&[0x20, 11, 0x20, 8, 0xd3]); // ref.eq(get_desc(sd1), d2) == 0
    mix_i32(&mut b0);

    // ref.cast_desc_eq 4 (sd1 with d1 succeeds -> read field 0 = 1234!)
    b0.extend_from_slice(&[0x20, 9, 0x20, 7]);
    gc_op(&mut b0, 0x23); // ref.cast_desc_eq 4
    b0.push(4);
    gc_op(&mut b0, 0x02); // struct.get 4 0
    b0.extend_from_slice(&[4, 0]);
    mix_i32(&mut b0);

    // ref.cast_desc_eq null 4 on (ref.null any) with non-null d2 succeeds!
    b0.extend_from_slice(&[0xd0, 0x6e, 0x20, 8]);
    gc_op(&mut b0, 0x24); // ref.cast_desc_eq null 4
    b0.push(4);
    b0.push(0xd1); // ref.is_null == 1
    mix_i32(&mut b0);

    // br_on_cast_desc_eq:
    //   sd1 with d1 -> BRANCHES (descriptor matches!)
    //   sd1 with d2 -> FALLS THROUGH (distinct descriptor instance of same type!)
    for desc_local in [7u8, 8u8] {
        b0.extend_from_slice(&[0x02, 0x64, 4]);
        b0.extend_from_slice(&[0x20, 9, 0x20, desc_local]);
        gc_op(&mut b0, 0x25); // br_on_cast_desc_eq flags=1, depth=0, from=any, to=4
        b0.extend_from_slice(&[1, 0, 0x6e, 4]);
        // fallthrough
        b0.extend_from_slice(&[0x1a, 0x41, 33]);
        mix_i32(&mut b0);
        b0.extend_from_slice(&[0x20, 10, 0xd4, 0x0b]);
        gc_op(&mut b0, 0x02); // struct.get 4 0
        b0.extend_from_slice(&[4, 0]);
        mix_i32(&mut b0);
    }

    // br_on_cast_desc_eq_fail:
    //   sd1 with d2 -> BRANCHES (mismatch!)
    //   sd1 with d1 -> FALLS THROUGH (match!)
    for desc_local in [8u8, 7u8] {
        b0.extend_from_slice(&[0x02, 0x6e]);
        b0.extend_from_slice(&[0x20, 9, 0x20, desc_local]);
        gc_op(&mut b0, 0x26); // br_on_cast_desc_eq_fail flags=1, depth=0, from=any, to=4
        b0.extend_from_slice(&[1, 0, 0x6e, 4]);
        // fallthrough (matched!)
        b0.extend_from_slice(&[0x1a, 0x41, 44]);
        mix_i32(&mut b0);
        b0.extend_from_slice(&[0xd0, 0x6e, 0x0b, 0x1a]);
    }

    b0.extend_from_slice(&[0x20, 1]); // return acc

    // Body 1 (func 2: cast_trap_inner): (mode: i32) -> i32
    //   mode 0 => ref.cast 1 on s0 (fails with "reference cast failed")
    //   mode 1 => ref.cast_desc_eq 4 on sd1 with d2 (fails with "descriptor cast failed")
    //   mode 2 => ref.cast_desc_eq null 4 on null with NULL descriptor (fails with "null reference")
    //   mode 3 => br_on_cast_desc_eq on null with NULL descriptor (fails with "null descriptor")
    //   mode 4 => struct.new_default_desc 4 with NULL descriptor (fails with "null reference")
    let mut b1 = Vec::new();
    // if mode == 0
    b1.extend_from_slice(&[0x20, 0, 0x45, 0x04, 0x40]);
    gc_op(&mut b1, 0x01); // struct.new_default 0
    b1.push(0);
    gc_op(&mut b1, 0x16); // ref.cast 1
    b1.push(1);
    b1.extend_from_slice(&[0x1a, 0x0b]);
    // if mode == 1
    b1.extend_from_slice(&[0x20, 0, 0x41, 1, 0x46, 0x04, 0x40]);
    b1.extend_from_slice(&[0x41, 1]);
    gc_op(&mut b1, 0x00); // d1
    b1.push(5);
    gc_op(&mut b1, 0x21); // sd1 = struct.new_default_desc 4 (d1)
    b1.push(4);
    b1.extend_from_slice(&[0x41, 2]);
    gc_op(&mut b1, 0x00); // d2
    b1.push(5);
    gc_op(&mut b1, 0x23); // ref.cast_desc_eq 4 (sd1, d2) -> traps!
    b1.push(4);
    b1.extend_from_slice(&[0x1a, 0x0b]);
    // if mode == 2
    b1.extend_from_slice(&[0x20, 0, 0x41, 2, 0x46, 0x04, 0x40]);
    b1.extend_from_slice(&[0xd0, 0x6e, 0xd0, 0x62, 5]); // (null any, null (exact 5))
    gc_op(&mut b1, 0x24); // ref.cast_desc_eq null 4 -> traps "null reference"!
    b1.push(4);
    b1.extend_from_slice(&[0x1a, 0x0b]);
    // if mode == 3
    b1.extend_from_slice(&[0x20, 0, 0x41, 3, 0x46, 0x04, 0x40]);
    b1.extend_from_slice(&[0x02, 0x6e, 0xd0, 0x6e, 0xd0, 0x62, 5]);
    gc_op(&mut b1, 0x25); // br_on_cast_desc_eq flags=3, depth=0, from=any, to=4 -> traps "null descriptor"!
    b1.extend_from_slice(&[3, 0, 0x6e, 4]);
    b1.extend_from_slice(&[0x0b, 0x1a, 0x0b]);
    // if mode == 4
    b1.extend_from_slice(&[0x20, 0, 0x41, 4, 0x46, 0x04, 0x40]);
    b1.extend_from_slice(&[0xd0, 0x62, 5]); // null (exact 5) desc
    gc_op(&mut b1, 0x21); // struct.new_default_desc 4 -> traps "null reference" BEFORE object budget!
    b1.push(4);
    b1.extend_from_slice(&[0x1a, 0x0b]);
    b1.extend_from_slice(&[0x41, 0]);

    // Body 2 (func 3: cast_trap_outer): calls cast_trap_inner(mode) + 1
    let b2 = vec![0x20, 0, 0x10, 2, 0x41, 1, 0x6a];

    // Body 3 (func 4: desc_trap_inner): ref.get_desc on null -> traps "null reference"
    let mut b3 = vec![0xd0, 4];
    gc_op(&mut b3, 0x22);
    b3.push(4);
    b3.extend_from_slice(&[0x1a, 0x41, 0]);

    // Body 4 (func 5: desc_trap_outer): calls desc_trap_inner(mode) + 1
    let b4 = vec![0x20, 0, 0x10, 4, 0x41, 1, 0x6a];

    // Body 5 (func 6: alloc_many_arrays): (len: i32) -> i32 { array.len(array.new_default 2 len) }
    let mut b5 = vec![0x20, 0];
    gc_op(&mut b5, 0x07); // array.new_default 2
    b5.push(2);
    gc_op(&mut b5, 0x0f); // array.len

    // Body 6 (func 7: br_cast_ret_depth): tests br_on_cast targeting function return depth!
    // (x: i32) -> i32:
    //   inner helper via block / function return? Wait: function returns i32,
    //   so test br_on_cast with extra scalar result below the ref: push 99, push i31(x),
    //   block (result i32 (ref i31)) ... br_on_cast depth=0!
    //   AND test br_on_cast directly at depth=1 (function return) in a helper? Here we return i32,
    //   so let's check both taken and fallthrough with multi-value prefix (i32, ref)!
    let mut b6 = Vec::new();
    b6.extend_from_slice(&[0x02, 0x7f]); // block (result i32)
    b6.extend_from_slice(&[0x02, 0x64, 0x6c]); // block (result (ref i31))
    b6.extend_from_slice(&[0x20, 0, 0x45, 0x04, 0x6e]); // if x == 0 -> null any else i31(x)
    b6.extend_from_slice(&[0xd0, 0x6e, 0x05, 0x20, 0]);
    gc_op(&mut b6, 0x1c); // ref.i31
    b6.push(0x0b);
    gc_op(&mut b6, 0x18); // br_on_cast flags=1, depth=0, from=any, to=i31
    b6.extend_from_slice(&[1, 0, 0x6e, 0x6c]);
    // fallthrough (was null): drop, push -1, br 1
    b6.extend_from_slice(&[0x1a, 0x41, 0x7f, 0x0c, 1, 0x0b]);
    gc_op(&mut b6, 0x1d); // i31.get_s
    b6.push(0x0b);

    let mut code_sec = vec![7];
    // Locals for b0:
    // 1: i64, 2: (ref null 0), 3: (ref null 1), 4: (ref null 2), 5: (ref null 3),
    // 6: anyref, 7..8: 2x (ref null (exact 5)), 9..10: 2x (ref null 4), 11: (ref null (exact 5))
    let mut b0_body = Vec::new();
    leb_u32(&mut b0_body, 9);
    b0_body.extend_from_slice(&[1, 0x7e]);
    b0_body.extend_from_slice(&[1, 0x63, 0]);
    b0_body.extend_from_slice(&[1, 0x63, 1]);
    b0_body.extend_from_slice(&[1, 0x63, 2]);
    b0_body.extend_from_slice(&[1, 0x63, 3]);
    b0_body.extend_from_slice(&[1, 0x6e]);
    b0_body.extend_from_slice(&[2, 0x63, 0x62, 5]);
    b0_body.extend_from_slice(&[2, 0x63, 4]);
    b0_body.extend_from_slice(&[1, 0x63, 5]);
    b0_body.extend_from_slice(&b0);
    b0_body.push(0x0b);
    leb_u32(&mut code_sec, b0_body.len() as u32);
    code_sec.extend_from_slice(&b0_body);
    code_sec.extend_from_slice(&body(&[], &b1));
    code_sec.extend_from_slice(&body(&[], &b2));
    code_sec.extend_from_slice(&body(&[], &b3));
    code_sec.extend_from_slice(&body(&[], &b4));
    code_sec.extend_from_slice(&body(&[], &b5));
    code_sec.extend_from_slice(&body(&[], &b6));

    let wasm = wasm_mod(&[
        sec(1, &type_sec),
        sec(2, &imp_sec),
        sec(3, &func_sec),
        sec(7, &exp_sec),
        sec(9, &elem_sec),
        sec(12, &datacount_sec),
        sec(10, &code_sec),
        sec(11, &data_sec),
    ]);

    let run_case = |policy: ExecutionPolicy,
                    fuel: Option<u64>,
                    max_table_elements: u64,
                    max_store_objects: usize| {
        let mut cfg = Config {
            features: FeatureSet::all_phase3_core(),
            ..Default::default()
        };
        cfg.limits.fuel = fuel;
        cfg.limits.max_table_elements = max_table_elements;
        cfg.limits.max_store_objects = max_store_objects;
        let eng = Engine::with_execution_policy(cfg, policy).unwrap();
        let m = eng.compile(&wasm).unwrap();
        if policy == ExecutionPolicy::Register {
            for b in 0..7 {
                assert!(is_admitted(&m, b), "WasmGC body {b} must be admitted");
                let ff = get_or_compile_ref(&m, b).unwrap();
                assert!(
                    !ff.ops.iter().any(|op| matches!(op, RegOp::Bail { .. })),
                    "WasmGC body {b} must compile with zero RegOp::Bail"
                );
            }
            let f0 = get_or_compile_ref(&m, 0).unwrap();
            assert!(f0.ops.iter().any(|op| matches!(op, RegOp::GcAlloc { .. })));
            assert!(
                f0.ops
                    .iter()
                    .any(|op| matches!(op, RegOp::ExternConvert { .. }))
            );
            assert!(
                f0.ops
                    .iter()
                    .any(|op| matches!(op, RegOp::RefGetDesc { .. }))
            );
            assert!(
                f0.ops
                    .iter()
                    .any(|op| matches!(op, RegOp::RefCastOp { .. }))
            );
        }
        let mut st = Store::new(&eng);
        let host_collect = st
            .create_host_func_with_caller(crate::FuncType::new(vec![], vec![]), |caller, _| {
                let _ = caller.collect()?;
                Ok(vec![])
            })
            .unwrap();
        let mut linker = Linker::new(&eng);
        linker
            .define("env", "collect", External::Func(host_collect))
            .unwrap();
        let ins = linker.instantiate(&mut st, &m).unwrap();
        let get_fn = |name: &str| match ins.export(&st, name).unwrap() {
            External::Func(f) => f,
            _ => panic!(),
        };
        let f_main = get_fn("main_gc_suite");
        let f_cast_trap = get_fn("cast_trap_outer");
        let f_desc_trap = get_fn("desc_trap_outer");
        let f_alloc = get_fn("alloc_many_arrays");
        let f_br_ret = get_fn("br_cast_ret_depth");

        let host_ext = st.create_extern_ref(77).unwrap();
        let mut out = Vec::new();

        st.current_fuel = fuel;
        out.push((st.invoke(f_main, &[host_ext]), st.current_fuel));
        assert_eq!(st.active_local_slots, 0);

        for mode in 0..=4 {
            st.current_fuel = fuel;
            out.push((st.invoke(f_cast_trap, &[Value::I32(mode)]), st.current_fuel));
            assert_eq!(st.active_local_slots, 0);
        }

        st.current_fuel = fuel;
        out.push((st.invoke(f_desc_trap, &[Value::I32(0)]), st.current_fuel));
        assert_eq!(st.active_local_slots, 0);

        for len in [0i32, 8, 64] {
            st.current_fuel = fuel;
            out.push((st.invoke(f_alloc, &[Value::I32(len)]), st.current_fuel));
            assert_eq!(st.active_local_slots, 0);
        }

        for x in [0i32, 42] {
            st.current_fuel = fuel;
            out.push((st.invoke(f_br_ret, &[Value::I32(x)]), st.current_fuel));
            assert_eq!(st.active_local_slots, 0);
        }
        out
    };

    let dec = run_case(ExecutionPolicy::Decoded, None, 1024, 10_000);
    let reg = run_case(ExecutionPolicy::Register, None, 1024, 10_000);
    assert_eq!(dec, reg);

    // Verify main suite succeeded with non-trivial hash, and traps carry exact messages + 2-frame backtraces!
    assert!(matches!(reg[0].0, Ok(RunOutcome::Returned(ref v)) if v.len() == 1));
    let expected_msgs = [
        "reference cast failed",
        "descriptor cast failed",
        "null reference",
        "null descriptor",
        "null reference",
    ];
    for (i, msg) in expected_msgs.iter().enumerate() {
        let err = reg[1 + i].0.as_ref().unwrap_err();
        assert_eq!(err.message, *msg, "mode {i} trap message");
        assert_eq!(err.backtrace().len(), 2, "mode {i} backtrace len");
        assert_eq!(
            err.backtrace()[1].func_name.as_deref(),
            Some("cast_trap_outer")
        );
    }
    let desc_err = reg[6].0.as_ref().unwrap_err();
    assert_eq!(desc_err.message, "null reference");
    assert_eq!(desc_err.backtrace().len(), 2);
    assert_eq!(
        desc_err.backtrace()[1].func_name.as_deref(),
        Some("desc_trap_outer")
    );

    // Array length limit parity (len=64 exceeds max_table_elements=32):
    assert_eq!(
        run_case(ExecutionPolicy::Decoded, None, 32, 10_000),
        run_case(ExecutionPolicy::Register, None, 32, 10_000),
    );
    // Tight store object budget parity (also checks null-descriptor trap BEFORE object budget!):
    assert_eq!(
        run_case(ExecutionPolicy::Decoded, None, 1024, 24),
        run_case(ExecutionPolicy::Register, None, 1024, 24),
    );

    // Exact fuel sweep parity!
    for fuel in [0u64, 1, 2, 3, 5, 10, 20, 40, 80, 150, 300] {
        assert_eq!(
            run_case(ExecutionPolicy::Decoded, Some(fuel), 1024, 10_000),
            run_case(ExecutionPolicy::Register, Some(fuel), 1024, 10_000),
            "WasmGC + descriptors fuel parity mismatch at fuel={fuel}"
        );
    }
}

#[test]
fn fast_register_try_table_throw_throw_ref_full_parity() {
    fn gc_op(code: &mut Vec<u8>, sub: u32) {
        code.push(0xfb);
        leb_u32(code, sub);
    }

    // Module A (main): defines tags, struct, host imports, try_table handlers, throw/throw_ref, tail calls.
    // Types:
    //   0: struct (field (mut i32))
    //   1: () -> ()                                      (tag_empty / host_collect)
    //   2: (i32, i64, f32, f64, v128, anyref) -> ()      (tag_rich)
    //   3: (i32) -> ()                                   (tag_num, host_throw)
    //   4: (i32) -> i64                                  (suite / helpers)
    //   5: (i32) -> i32                                  (loop_catch / null_throw_ref / tail_caller)
    //   6: (i32) -> anyref                               (catch_to_func_ret)
    //   7: (i32) -> (i32, i64, f32, f64, v128, anyref)   (block type for rich catch)
    //   8: () -> (i32, exnref)                           (block type for catch_ref tag_num)
    let mut type_sec = vec![9];
    type_sec.extend_from_slice(&[0x5f, 1, 0x7f, 1]); // 0: struct (mut i32)
    type_sec.extend_from_slice(&[0x60, 0, 0]); // 1: () -> ()
    type_sec.extend_from_slice(&[0x60, 6, 0x7f, 0x7e, 0x7d, 0x7c, 0x7b, 0x6e, 0]); // 2: rich tag
    type_sec.extend_from_slice(&[0x60, 1, 0x7f, 0]); // 3: (i32) -> ()
    type_sec.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x7e]); // 4: (i32) -> i64
    type_sec.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x7f]); // 5: (i32) -> i32
    type_sec.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x6e]); // 6: (i32) -> anyref
    type_sec.extend_from_slice(&[0x60, 0, 6, 0x7f, 0x7e, 0x7d, 0x7c, 0x7b, 0x6e]); // 7: () -> rich
    type_sec.extend_from_slice(&[0x60, 0, 2, 0x7f, 0x69]); // 8: () -> (i32, exnref)

    // Imports:
    //   func 0: env.collect (type 1)
    //   func 1: env.host_throw (type 3)
    //   func 2: env.foreign_throw (type 3)  -- from module B, throws tag_num or foreign tag!
    //   tag  0: env.tag_num (type 3)
    let mut imp_sec = vec![4];
    for (name, kind, idx) in [
        ("collect", 0x00u8, 1u32),
        ("host_throw", 0x00, 3),
        ("foreign_throw", 0x00, 3),
    ] {
        leb_u32(&mut imp_sec, 3);
        imp_sec.extend_from_slice(b"env");
        leb_u32(&mut imp_sec, name.len() as u32);
        imp_sec.extend_from_slice(name.as_bytes());
        imp_sec.push(kind);
        leb_u32(&mut imp_sec, idx);
    }
    leb_u32(&mut imp_sec, 3);
    imp_sec.extend_from_slice(b"env");
    leb_u32(&mut imp_sec, 7);
    imp_sec.extend_from_slice(b"tag_num");
    imp_sec.extend_from_slice(&[0x04, 0x00, 3]); // tag attr=0, type=3

    // Defined tags:
    //   tag 1: tag_rich (type 2)
    //   tag 2: tag_empty (type 1)
    //   tag 3: tag_num_local (type 3) -- same sig as tag 0, distinct identity!
    let tag_sec = vec![3, 0x00, 2, 0x00, 1, 0x00, 3];

    // Defined functions (indices 3..=13):
    //   3: throw_rich_callee (type 3)
    //   4: throw_num_callee (type 3)
    //   5: main_eh_suite (type 4)
    //   6: loop_catch_sum (type 5)
    //   7: catch_to_func_ret (type 5)
    //   8: tail_call_unwraps_try (type 3)
    //   9: host_tail_call_unwraps_try (type 3)
    //  10: null_throw_ref_inner (type 5)
    //  11: null_throw_ref_outer (type 5)
    //  12: uncaught_thrower (type 5)
    //  13: infinite_throw_loop (type 5)
    let func_sec = vec![11, 3, 3, 4, 5, 5, 3, 3, 5, 5, 5, 5];

    // Table 0 (funcref, min 2) for call_indirect throw tests
    let tab_sec = vec![1, 0x70, 0x00, 2];

    let mut exp_sec = vec![9];
    for (name, idx) in [
        ("main_eh_suite", 5u32),
        ("loop_catch_sum", 6),
        ("catch_to_func_ret", 7),
        ("tail_call_unwraps_try", 8),
        ("host_tail_call_unwraps_try", 9),
        ("null_throw_ref_outer", 11),
        ("uncaught_thrower", 12),
        ("infinite_throw_loop", 13),
        ("throw_num_callee", 4),
    ] {
        leb_u32(&mut exp_sec, name.len() as u32);
        exp_sec.extend_from_slice(name.as_bytes());
        exp_sec.push(0x00);
        leb_u32(&mut exp_sec, idx);
    }

    // Elem section: table 0[0] = func 3 (throw_rich_callee), table 0[1] = func 4 (throw_num_callee)
    let elem_sec = vec![1, 0x00, 0x41, 0, 0x0b, 2, 3, 4];

    // Body 0 (func 3: throw_rich_callee): (x: i32) -> ()
    // Throws tag 1 with (x, x*1000, f32(x)+0.5, f64(x)-0.25, v128([x..]), struct(x+7))
    let mut b_throw_rich = Vec::new();
    b_throw_rich.extend_from_slice(&[0x20, 0]); // i32
    b_throw_rich.extend_from_slice(&[0x20, 0, 0xac, 0x42, 0xe8, 0x07, 0x7e]); // i64(x)*1000
    b_throw_rich.extend_from_slice(&[0x20, 0, 0xb2, 0x43]); // f32.convert_i32_s
    b_throw_rich.extend_from_slice(&0.5f32.to_le_bytes());
    b_throw_rich.push(0x92); // f32.add
    b_throw_rich.extend_from_slice(&[0x20, 0, 0xb7, 0x44]); // f64.convert_i32_s
    b_throw_rich.extend_from_slice(&0.25f64.to_le_bytes());
    b_throw_rich.push(0xa1); // f64.sub
    b_throw_rich.extend_from_slice(&[0x20, 0]);
    simd_op(&mut b_throw_rich, 0x11); // i32x4.splat
    b_throw_rich.extend_from_slice(&[0x20, 0, 0x41, 7, 0x6a]);
    gc_op(&mut b_throw_rich, 0x00); // struct.new 0
    b_throw_rich.push(0);
    b_throw_rich.extend_from_slice(&[0x08, 1]); // throw tag 1

    // Body 1 (func 4: throw_num_callee): (x: i32) -> () { throw tag 0 (x) }
    let b_throw_num = vec![0x20, 0, 0x08, 0];

    // Body 2 (func 5: main_eh_suite): (seed: i32) -> i64
    // Locals: 1: i64 acc, 2: exnref saved_exn, 3: anyref tmp_ref, 4: v128 tmp_v
    let mut b_main = Vec::new();
    let mix = |code: &mut Vec<u8>| {
        code.extend_from_slice(&[0x20, 1, 0x42, 0x83, 0x01, 0x7e, 0x7c, 0x21, 1]);
    };

    // (A) Catch rich payload (tag 1) thrown via call_indirect (table 0[0]) with a prefix value (999) on stack!
    b_main.extend_from_slice(&[0x42, 0xe7, 0x07]); // prefix i64(999) below block!
    b_main.extend_from_slice(&[0x02, 7]); // block (result i32 i64 f32 f64 v128 anyref)
    b_main.extend_from_slice(&[0x1f, 0x40, 1, 0x00, 1, 0]); // try_table (catch tag=1 label=0)
    b_main.extend_from_slice(&[0x20, 0, 0x41, 0, 0x11, 3, 0]); // call_indirect type 3 table 0 (idx 0 = throw_rich_callee)
    b_main.push(0x0b); // end try_table
    b_main.push(0x00); // unreachable if didn't throw
    b_main.push(0x0b); // end block -> stack now has [999i64, i32, i64, f32, f64, v128, anyref]
    b_main.extend_from_slice(&[0x21, 3, 0x21, 4]); // save anyref, v128
    b_main.push(0xbd); // f64.reinterpret_i64
    mix(&mut b_main);
    b_main.extend_from_slice(&[0xbc, 0xad]); // f32.reinterpret_i32 -> i64
    mix(&mut b_main);
    mix(&mut b_main); // i64
    b_main.push(0xad); // i32 -> i64
    mix(&mut b_main);
    mix(&mut b_main); // prefix 999i64 must still be intact!
    // Check v128 + GC struct ref survived (after host collect)!
    b_main.extend_from_slice(&[0x10, 0]); // host collect
    b_main.extend_from_slice(&[0x20, 4]);
    simd_op(&mut b_main, 0x1d); // i64x2.extract_lane 0
    b_main.push(0);
    mix(&mut b_main);
    b_main.extend_from_slice(&[0x20, 3]);
    gc_op(&mut b_main, 0x16); // ref.cast 0
    b_main.push(0);
    gc_op(&mut b_main, 0x02); // struct.get 0 0
    b_main.extend_from_slice(&[0, 0]);
    b_main.push(0xad);
    mix(&mut b_main);

    // (B) Nested try_table + catch_ref + throw_ref rethrow + distinct tag identity!
    // Outer catches tag 0 (catch_ref -> (i32, exnref)); inner tries catching tag 3 (distinct local tag!)
    // and throws tag 0 via call_ref -> inner skips tag 3, outer catches tag 0 with exnref,
    // then rethrows via throw_ref into a catch_all_ref block, then rethrows into catch tag 0!
    b_main.extend_from_slice(&[0x02, 0x7f]); // block $final (result i32)
    b_main.extend_from_slice(&[0x1f, 0x40, 1, 0x00, 0, 0]); // try_table (catch tag=0 -> $final)
    b_main.extend_from_slice(&[0x02, 0x69]); // block $allref (result exnref)
    b_main.extend_from_slice(&[0x1f, 0x40, 1, 0x03, 0]); // try_table (catch_all_ref -> $allref)
    b_main.extend_from_slice(&[0x02, 8]); // block $cref (result i32 exnref)
    b_main.extend_from_slice(&[0x1f, 0x40, 1, 0x01, 0, 0]); // try_table (catch_ref tag=0 -> $cref)
    b_main.extend_from_slice(&[0x02, 0x7f]); // block $wrongtag (result i32)
    b_main.extend_from_slice(&[0x1f, 0x40, 1, 0x00, 3, 0]); // try_table (catch tag=3 -> $wrongtag)
    // call_ref to func 4 (throw_num_callee) with (seed + 10)
    b_main.extend_from_slice(&[0x20, 0, 0x41, 10, 0x6a, 0xd2, 4, 0x14, 3]);
    b_main.extend_from_slice(&[0x0b, 0x00, 0x0b]); // end inner try, unreachable, end $wrongtag
    b_main.extend_from_slice(&[0x1a, 0x0b, 0x00, 0x0b]); // drop, end $cref try, unreachable, end $cref -> (i32, exnref)
    b_main.extend_from_slice(&[0x21, 2, 0xad]); // save exnref, mix caught i32
    mix(&mut b_main);
    b_main.extend_from_slice(&[0x20, 2, 0x0a]); // throw_ref saved_exn!
    b_main.extend_from_slice(&[0x0b, 0x00, 0x0b]); // end $allref try, unreachable, end $allref -> (exnref)
    b_main.push(0x0a); // throw_ref again!
    b_main.extend_from_slice(&[0x0b, 0x00, 0x0b]); // end $final try, unreachable, end $final -> (i32)
    b_main.push(0xad);
    mix(&mut b_main);

    // (C) Host callback throwing tag 0 caught inline + foreign instance throwing imported tag 0 caught inline
    //     + foreign instance throwing its own private tag caught by catch_all!
    // 1) host_throw(seed + 20) caught by tag 0:
    b_main.extend_from_slice(&[0x02, 0x7f, 0x1f, 0x40, 1, 0x00, 0, 0]);
    b_main.extend_from_slice(&[0x20, 0, 0x41, 20, 0x6a, 0x10, 1, 0x0b, 0x00, 0x0b]);
    b_main.push(0xad);
    mix(&mut b_main);
    // 2) foreign_throw(0) throws imported tag 0 -> caught by tag 0!
    b_main.extend_from_slice(&[0x02, 0x7f, 0x1f, 0x40, 1, 0x00, 0, 0]);
    b_main.extend_from_slice(&[0x41, 0, 0x10, 2, 0x0b, 0x00, 0x0b]);
    b_main.push(0xad);
    mix(&mut b_main);
    // 3) foreign_throw(1) throws module B's private tag -> NOT caught by tag 0, caught by catch_all!
    b_main.extend_from_slice(&[0x02, 0x40]); // block $all
    b_main.extend_from_slice(&[0x02, 0x7f]); // block $t0 (result i32)
    b_main.extend_from_slice(&[0x1f, 0x40, 2, 0x00, 0, 0, 0x02, 1]); // catch tag0->$t0, catch_all->$all
    b_main.extend_from_slice(&[0x41, 1, 0x10, 2, 0x0b, 0x00]); // call foreign_throw(1), end try, unreachable
    b_main.extend_from_slice(&[0x0b, 0x1a, 0x41, 0x7f, 0xad]); // unreachable if catch_all worked
    mix(&mut b_main);
    b_main.extend_from_slice(&[0x0b, 0x42, 55]); // after $all: mix 55
    mix(&mut b_main);

    b_main.extend_from_slice(&[0x20, 1]); // return acc

    // Body 3 (func 6: loop_catch_sum): (n: i32) -> i32
    // Tests catching directly into a `loop` label (carrying updated loop parameter)!
    // local 1: sum
    // block $done (result i32)
    //   local.get 0
    //   loop $lp (param i32)  -- type 3 is (i32) -> ()!
    //     local.tee 2 (cur)
    //     i32.eqz -> if (local.get 1; br $done)
    //     local.set 1 (sum + cur)
    //     try_table (catch tag=0 -> $lp)   -- label 0 is $lp!
    //       throw tag 0 (cur - 1)
    //     end
    //   end
    //   unreachable
    // end
    let mut b_loop = Vec::new();
    b_loop.extend_from_slice(&[0x02, 0x7f]); // block $done (result i32)
    b_loop.extend_from_slice(&[0x20, 0, 0x03, 3]); // push n; loop $lp (type 3: (i32)->())
    b_loop.extend_from_slice(&[0x22, 2, 0x45, 0x04, 0x40, 0x20, 1, 0x0c, 2, 0x0b]); // if cur==0 { br $done(sum) }
    b_loop.extend_from_slice(&[0x20, 1, 0x20, 2, 0x6a, 0x21, 1]); // sum += cur
    b_loop.extend_from_slice(&[0x1f, 0x40, 1, 0x00, 0, 0]); // try_table (catch tag=0 -> label 0 = $lp!)
    b_loop.extend_from_slice(&[0x20, 2, 0x41, 1, 0x6b, 0x08, 0]); // throw tag 0 (cur - 1)
    b_loop.extend_from_slice(&[0x0b, 0x0b, 0x00, 0x0b]); // end try, end loop, unreachable, end $done

    // Body 4 (func 7: catch_to_func_ret): (x: i32) -> anyref
    // Catch clause targets depth = labels.len() (direct function return!) carrying a newly allocated GC struct!
    // Uses tag 4? We have tag 1 (rich) or we can catch tag 2 (empty)? Let's use a block? Wait:
    // For catch directly targeting function return, function returns anyref, so catch_all_ref -> exnref?
    // Or simpler: function returns exnref? Wait: `anyref` != `exnref`. Let's catch `tag_num` or `catch_all_ref`!
    // Wait: if we want GC ref surviving catch to function return, have a helper returning `anyref`?
    // Even better: in `catch_to_func_ret` (type 6: (i32) -> anyref), allocate struct(x) into local 1,
    // call host collect inside try_table, throw tag 2 (empty), catch tag 2 -> block, return local 1;
    // AND let's ALSO test catch targeting depth = labels.len() (function return) in `tail_call_unwraps_try`?
    // Wait: `catch tag=0` has payload `(i32)`, which matches `(i32) -> i32` (type 5)!
    // So in `catch_to_func_ret` let's test direct catch to function return using `try_table (catch tag=0 -> label 0)`
    // in a type 5 function, OR keep type 6 with a block AND add direct-function-return catch in `loop_catch_sum`!
    // Actually let's make `catch_to_func_ret` type 5 (`(i32) -> i32`) that tests direct catch -> function return (depth=0 from top-level try_table!),
    // AND keep GC rooting test in `main_eh_suite` (which already calls `host collect` after catching GC struct in `tag_rich`!).
    let mut b_catch_ret = Vec::new();
    // top-level try_table: label 0 is the function itself!
    b_catch_ret.extend_from_slice(&[0x1f, 0x7f, 1, 0x00, 0, 0]); // try_table (result i32) (catch tag=0 -> func return!)
    b_catch_ret.extend_from_slice(&[0x20, 0, 0x41, 0xe4, 0x00, 0x6a, 0x10, 4, 0x41, 0, 0x0b]); // call throw_num_callee(x+100)

    // Body 5 (func 8: tail_call_unwraps_try): (x: i32) -> ()
    // return_call to throw_num_callee MUST pop this frame's try_table BEFORE calling, so the exception escapes!
    let mut b_tail = Vec::new();
    b_tail.extend_from_slice(&[0x02, 0x7f, 0x1f, 0x40, 1, 0x00, 0, 0]);
    b_tail.extend_from_slice(&[0x20, 0, 0x12, 4]); // return_call func 4 (throw_num_callee) -> MUST NOT be caught!
    b_tail.extend_from_slice(&[0x0b, 0x00, 0x0b, 0x1a]);

    // Body 6 (func 9: host_tail_call_unwraps_try): (x: i32) -> ()
    // return_call to host_throw MUST pop this frame's try_table BEFORE calling host!
    let mut b_host_tail = Vec::new();
    b_host_tail.extend_from_slice(&[0x02, 0x7f, 0x1f, 0x40, 1, 0x00, 0, 0]);
    b_host_tail.extend_from_slice(&[0x20, 0, 0x12, 1]); // return_call func 1 (host_throw) -> MUST NOT be caught!
    b_host_tail.extend_from_slice(&[0x0b, 0x00, 0x0b, 0x1a]); // drop i32 if somehow caught

    // Body 7 (func 10: null_throw_ref_inner): (x: i32) -> i32
    // Null throw_ref inside a catch_all MUST still trap NullReference (NOT be caught by catch_all)!
    let mut b_null_tr = Vec::new();
    b_null_tr.extend_from_slice(&[0x02, 0x40, 0x1f, 0x40, 1, 0x02, 0]);
    b_null_tr.extend_from_slice(&[0xd0, 0x74, 0x0a, 0x0b, 0x0b, 0x41, 0]); // ref.null noexn; throw_ref

    // Body 8 (func 11: null_throw_ref_outer): calls null_throw_ref_inner(x) + 1
    let b_null_tr_outer = vec![0x20, 0, 0x10, 10, 0x41, 1, 0x6a];

    // Body 9 (func 12: uncaught_thrower): (x: i32) -> i32 { call throw_num_callee(x); 0 }
    let b_uncaught = vec![0x20, 0, 0x10, 4, 0x41, 0];

    // Body 10 (func 13: infinite_throw_loop): (x: i32) -> i32
    // Infinite throw/catch loop to test cancellation!
    let mut b_inf = Vec::new();
    b_inf.extend_from_slice(&[0x03, 0x40]); // loop
    b_inf.extend_from_slice(&[0x02, 0x7f, 0x1f, 0x40, 1, 0x00, 0, 0]);
    b_inf.extend_from_slice(&[0x20, 0, 0x08, 0, 0x0b, 0x00, 0x0b, 0x1a]);
    b_inf.extend_from_slice(&[0x0c, 0, 0x0b, 0x41, 0]);

    let mut code_sec = vec![11];
    code_sec.extend_from_slice(&body(&[], &b_throw_rich));
    code_sec.extend_from_slice(&body(&[], &b_throw_num));
    code_sec.extend_from_slice(&body(
        &[(1, 0x7e), (1, 0x69), (1, 0x6e), (1, 0x7b)],
        &b_main,
    ));
    code_sec.extend_from_slice(&body(&[(2, 0x7f)], &b_loop));
    code_sec.extend_from_slice(&body(&[], &b_catch_ret));
    code_sec.extend_from_slice(&body(&[], &b_tail));
    code_sec.extend_from_slice(&body(&[], &b_host_tail));
    code_sec.extend_from_slice(&body(&[], &b_null_tr));
    code_sec.extend_from_slice(&body(&[], &b_null_tr_outer));
    code_sec.extend_from_slice(&body(&[], &b_uncaught));
    code_sec.extend_from_slice(&body(&[], &b_inf));

    let wasm_a = wasm_mod(&[
        sec(1, &type_sec),
        sec(2, &imp_sec),
        sec(3, &func_sec),
        sec(4, &tab_sec),
        sec(13, &tag_sec),
        sec(7, &exp_sec),
        sec(9, &elem_sec),
        sec(10, &code_sec),
    ]);

    // Module B (cross-instance thrower): imports env.tag_num (tag 0), defines private tag 1 (same sig!),
    // exports foreign_throw(mode: i32): mode==0 throws tag 0 (777), else throws tag 1 (888).
    let b_types = vec![1, 0x60, 1, 0x7f, 0];
    let mut b_imp = vec![1];
    leb_u32(&mut b_imp, 3);
    b_imp.extend_from_slice(b"env");
    leb_u32(&mut b_imp, 7);
    b_imp.extend_from_slice(b"tag_num");
    b_imp.extend_from_slice(&[0x04, 0x00, 0]);
    let b_funcs = vec![1, 0];
    let b_tags = vec![1, 0x00, 0];
    let mut b_exps = vec![1];
    leb_u32(&mut b_exps, 13);
    b_exps.extend_from_slice(b"foreign_throw");
    b_exps.extend_from_slice(&[0x00, 0]);
    let b_body = vec![
        0x20, 0, 0x45, 0x04, 0x40, 0x41, 0x89, 0x06, 0x08, 0,
        0x0b, // if mode==0: throw tag 0 (777)
        0x41, 0xf8, 0x06, 0x08, 1, // else: throw tag 1 (888)
    ];
    let mut b_code = vec![1];
    b_code.extend_from_slice(&body(&[], &b_body));
    let wasm_b = wasm_mod(&[
        sec(1, &b_types),
        sec(2, &b_imp),
        sec(3, &b_funcs),
        sec(13, &b_tags),
        sec(7, &b_exps),
        sec(10, &b_code),
    ]);

    let run_case = |policy: ExecutionPolicy, fuel: Option<u64>| {
        let mut cfg = Config {
            features: FeatureSet::all_phase3_core(),
            ..Default::default()
        };
        cfg.limits.fuel = fuel;
        let eng = Engine::with_execution_policy(cfg, policy).unwrap();
        let ma = eng.compile(&wasm_a).unwrap();
        let mb = eng.compile(&wasm_b).unwrap();
        if policy == ExecutionPolicy::Register {
            for b in 0..11 {
                assert!(is_admitted(&ma, b), "EH body {b} must be admitted");
                let ff = get_or_compile_ref(&ma, b).unwrap();
                assert!(
                    !ff.ops.iter().any(|op| matches!(op, RegOp::Bail { .. })),
                    "EH body {b} must compile with zero RegOp::Bail"
                );
            }
            assert!(is_admitted(&mb, 0));
            let f_main = get_or_compile_ref(&ma, 2).unwrap();
            assert!(!f_main.try_handlers.is_empty());
            assert!(
                f_main
                    .ops
                    .iter()
                    .any(|op| matches!(op, RegOp::ThrowRef { .. }))
            );
            let f_tr = get_or_compile_ref(&ma, 0).unwrap();
            assert!(f_tr.ops.iter().any(|op| matches!(op, RegOp::Throw { .. })));
        }
        let mut st = Store::new(&eng);
        let tag_num = st
            .create_tag(crate::FuncType::new(vec![ValType::I32], vec![]))
            .unwrap();
        let host_collect = st
            .create_host_func_with_caller(crate::FuncType::new(vec![], vec![]), |caller, _| {
                let _ = caller.collect()?;
                Ok(vec![])
            })
            .unwrap();
        let host_throw = st
            .create_host_func_with_outcome(
                crate::FuncType::new(vec![ValType::I32], vec![]),
                move |caller, args| {
                    let ex = caller.store().create_exception(tag_num, args)?;
                    Ok(RunOutcome::Exception(ex))
                },
            )
            .unwrap();
        let mut link_b = Linker::new(&eng);
        link_b
            .define("env", "tag_num", External::Tag(tag_num))
            .unwrap();
        let ins_b = link_b.instantiate(&mut st, &mb).unwrap();
        let f_foreign = ins_b.export(&st, "foreign_throw").unwrap();

        let mut link_a = Linker::new(&eng);
        link_a
            .define("env", "collect", External::Func(host_collect))
            .unwrap();
        link_a
            .define("env", "host_throw", External::Func(host_throw))
            .unwrap();
        link_a.define("env", "foreign_throw", f_foreign).unwrap();
        link_a
            .define("env", "tag_num", External::Tag(tag_num))
            .unwrap();
        let ins_a = link_a.instantiate(&mut st, &ma).unwrap();
        let get_fn = |st: &Store, name: &str| match ins_a.export(st, name).unwrap() {
            External::Func(f) => f,
            _ => panic!(),
        };
        let f_main = get_fn(&st, "main_eh_suite");
        let f_loop = get_fn(&st, "loop_catch_sum");
        let f_ret = get_fn(&st, "catch_to_func_ret");
        let f_tail = get_fn(&st, "tail_call_unwraps_try");
        let f_htail = get_fn(&st, "host_tail_call_unwraps_try");
        let f_null = get_fn(&st, "null_throw_ref_outer");
        let f_unc = get_fn(&st, "uncaught_thrower");

        // Normalize RunOutcome::Exception to its (tag == tag_num, payload) so handles across two stores compare bit-exact!
        let invoke_norm = |st: &mut Store, f: crate::Func, args: &[Value]| {
            st.current_fuel = fuel;
            let res = st.invoke(f, args).map(|o| match o {
                RunOutcome::Returned(v) => (0u8, v),
                RunOutcome::Exception(ex) => {
                    let payload = st.exception_payload(ex).unwrap().to_vec();
                    let same_tag = st.exception_tag(ex).unwrap() == tag_num;
                    (if same_tag { 1 } else { 2 }, payload)
                }
                RunOutcome::Suspended { .. } => (3, vec![]),
            });
            assert_eq!(st.active_local_slots, 0);
            (res, st.current_fuel)
        };

        vec![
            invoke_norm(&mut st, f_main, &[Value::I32(17)]),
            invoke_norm(&mut st, f_loop, &[Value::I32(10)]),
            invoke_norm(&mut st, f_ret, &[Value::I32(23)]),
            invoke_norm(&mut st, f_tail, &[Value::I32(41)]),
            invoke_norm(&mut st, f_htail, &[Value::I32(42)]),
            invoke_norm(&mut st, f_null, &[Value::I32(0)]),
            invoke_norm(&mut st, f_unc, &[Value::I32(99)]),
        ]
    };

    let dec = run_case(ExecutionPolicy::Decoded, None);
    let reg = run_case(ExecutionPolicy::Register, None);
    assert_eq!(dec, reg);

    // Check semantic expectations:
    assert_eq!(reg[1].0, Ok((0, vec![Value::I32(55)]))); // sum(1..=10) == 55
    assert_eq!(reg[2].0, Ok((0, vec![Value::I32(123)]))); // catch_to_func_ret(23) == 123
    assert_eq!(reg[3].0, Ok((1, vec![Value::I32(41)]))); // tail_call popped try_table -> uncaught tag_num(41)!
    assert_eq!(reg[4].0, Ok((1, vec![Value::I32(42)]))); // host tail_call popped try_table -> uncaught tag_num(42)!
    let null_err = reg[5].0.as_ref().unwrap_err();
    assert_eq!(null_err.trap_code, Some(crate::TrapCode::NullReference));
    assert_eq!(null_err.backtrace().len(), 2);
    assert_eq!(
        null_err.backtrace()[1].func_name.as_deref(),
        Some("null_throw_ref_outer")
    );
    assert_eq!(reg[6].0, Ok((1, vec![Value::I32(99)])));

    // Cancellation inside infinite throw/catch loop:
    for policy in [ExecutionPolicy::Decoded, ExecutionPolicy::Register] {
        let eng = Engine::with_execution_policy(
            Config {
                features: FeatureSet::all_phase3_core(),
                ..Default::default()
            },
            policy,
        )
        .unwrap();
        let ma = eng.compile(&wasm_a).unwrap();
        let mb = eng.compile(&wasm_b).unwrap();
        let mut st = Store::new(&eng);
        let tag_num = st
            .create_tag(crate::FuncType::new(vec![ValType::I32], vec![]))
            .unwrap();
        let host_nop = st
            .create_host_func_with_caller(crate::FuncType::new(vec![], vec![]), |_, _| Ok(vec![]))
            .unwrap();
        let host_nop1 = st
            .create_host_func_with_caller(
                crate::FuncType::new(vec![ValType::I32], vec![]),
                |_, _| Ok(vec![]),
            )
            .unwrap();
        let mut link_b = Linker::new(&eng);
        link_b
            .define("env", "tag_num", External::Tag(tag_num))
            .unwrap();
        let ins_b = link_b.instantiate(&mut st, &mb).unwrap();
        let mut link_a = Linker::new(&eng);
        link_a
            .define("env", "collect", External::Func(host_nop))
            .unwrap();
        link_a
            .define("env", "host_throw", External::Func(host_nop1))
            .unwrap();
        link_a
            .define(
                "env",
                "foreign_throw",
                ins_b.export(&st, "foreign_throw").unwrap(),
            )
            .unwrap();
        link_a
            .define("env", "tag_num", External::Tag(tag_num))
            .unwrap();
        let ins_a = link_a.instantiate(&mut st, &ma).unwrap();
        let f_inf = match ins_a.export(&st, "infinite_throw_loop").unwrap() {
            External::Func(f) => f,
            _ => panic!(),
        };
        let tok = st.cancellation_token();
        let cancel_thread = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(15));
            tok.cancel();
        });
        let err = st.invoke(f_inf, &[Value::I32(1)]).unwrap_err();
        cancel_thread.join().unwrap();
        assert_eq!(err.kind, ErrorKind::ResourceLimit);
        assert_eq!(err.message, "execution cancelled");
        assert_eq!(st.active_local_slots, 0);
    }

    // Exact fuel sweep parity!
    for fuel in [0u64, 1, 2, 3, 5, 8, 12, 20, 35, 60, 120, 250] {
        assert_eq!(
            run_case(ExecutionPolicy::Decoded, Some(fuel)),
            run_case(ExecutionPolicy::Register, Some(fuel)),
            "EH try_table/throw/throw_ref fuel parity mismatch at fuel={fuel}"
        );
    }
}

#[test]
fn fast_register_decoded_mixed_try_table_boundary_parity() {
    // Tests BOTH mixed-tier exception boundaries:
    // 1) Decoded caller (bailed via `cont.new` 0xe0) catching exception thrown by pure fast Register callee!
    // 2) Pure fast Register caller's `try_table` materialized across a callee that bails via `cont.new` and throws in Decoded!
    let mut type_sec = vec![3];
    type_sec.extend_from_slice(&[0x60, 1, 0x7f, 0]); // 0: (i32) -> () (tag 0 & thrower)
    type_sec.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x7f]); // 1: (i32) -> i32
    type_sec.extend_from_slice(&[0x5d, 0]); // 2: (cont 0)

    let func_sec = vec![4, 0, 0, 1, 1];
    let elem_sec = vec![1, 0x03, 0x00, 1, 0]; // declarative elem for `ref.func 0`
    let tag_sec = vec![1, 0x00, 0]; // tag 0: (i32) -> ()
    let mut exp_sec = vec![2];
    for (name, idx) in [
        ("decoded_catches_register", 2u32),
        ("register_catches_decoded", 3),
    ] {
        leb_u32(&mut exp_sec, name.len() as u32);
        exp_sec.extend_from_slice(name.as_bytes());
        exp_sec.push(0x00);
        leb_u32(&mut exp_sec, idx);
    }

    // func 0: pure fast Register thrower: (x: i32) -> () { throw tag 0 (x + 11) }
    let b0 = vec![0x20, 0, 0x41, 11, 0x6a, 0x08, 0];
    // func 1: Decoded thrower (bails via cont.new 2 before throwing tag 0 (x + 22))
    let b1 = vec![
        0xd2, 0, 0xe0, 2, 0x1a, // ref.func 0; cont.new 2; drop -> bails to Decoded!
        0x20, 0, 0x41, 22, 0x6a, 0x08, 0, // throw tag 0 in Decoded!
    ];
    // func 2: decoded_catches_register(x): bails via cont.new, then enters try_table in Decoded and calls fast func 0!
    let b2 = vec![
        0xd2, 0, 0xe0, 2, 0x1a, // force Decoded frame via continuation op
        0x02, 0x7f, 0x1f, 0x40, 1, 0x00, 0, 0, // block (i32) { try_table (catch tag 0 -> 0) {
        0x20, 0, 0x10, 0, // call fast func 0 (x)
        0x0b, 0x00, 0x0b, // } unreachable }
    ];
    // func 3: register_catches_decoded(x): pure fast Register try_table calling func 1 (which bails to Decoded and throws!)
    let b3 = vec![
        0x41,
        5, // prefix i32(5) below block to also verify prefix preservation across materialization!
        0x02, 0x7f, 0x1f, 0x40, 1, 0x00, 0, 0, // block (i32) { try_table (catch tag 0 -> 0) {
        0x20, 0, 0x10, 1, // call func 1 (x)
        0x0b, 0x00, 0x0b, // } unreachable }
        0x6a, // prefix 5 + caught value!
    ];

    let mut code_sec = vec![4];
    code_sec.extend_from_slice(&body(&[], &b0));
    code_sec.extend_from_slice(&body(&[], &b1));
    code_sec.extend_from_slice(&body(&[], &b2));
    code_sec.extend_from_slice(&body(&[], &b3));

    let wasm = wasm_mod(&[
        sec(1, &type_sec),
        sec(3, &func_sec),
        sec(13, &tag_sec),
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
            // func 0 and func 3 compile with zero Bail; func 1 and func 2 contain Bail at cont.new!
            assert!(
                !get_or_compile_ref(&m, 0)
                    .unwrap()
                    .ops
                    .iter()
                    .any(|o| matches!(o, RegOp::Bail { .. }))
            );
            assert!(
                !get_or_compile_ref(&m, 3)
                    .unwrap()
                    .ops
                    .iter()
                    .any(|o| matches!(o, RegOp::Bail { .. }))
            );
            assert!(
                get_or_compile_ref(&m, 1)
                    .unwrap()
                    .ops
                    .iter()
                    .any(|o| matches!(o, RegOp::Bail { .. }))
            );
            assert!(
                get_or_compile_ref(&m, 2)
                    .unwrap()
                    .ops
                    .iter()
                    .any(|o| matches!(o, RegOp::Bail { .. }))
            );
        }
        let mut st = Store::new(&eng);
        let ins = Linker::new(&eng).instantiate(&mut st, &m).unwrap();
        let f_dcr = match ins.export(&st, "decoded_catches_register").unwrap() {
            External::Func(f) => f,
            _ => panic!(),
        };
        let f_rcd = match ins.export(&st, "register_catches_decoded").unwrap() {
            External::Func(f) => f,
            _ => panic!(),
        };
        st.current_fuel = fuel;
        let r1 = st.invoke(f_dcr, &[Value::I32(100)]);
        let f1 = st.current_fuel;
        assert_eq!(st.active_local_slots, 0);
        st.current_fuel = fuel;
        let r2 = st.invoke(f_rcd, &[Value::I32(100)]);
        let f2 = st.current_fuel;
        assert_eq!(st.active_local_slots, 0);
        ((r1, f1), (r2, f2))
    };

    let dec = run_case(ExecutionPolicy::Decoded, None);
    let reg = run_case(ExecutionPolicy::Register, None);
    assert_eq!(dec, reg);
    assert_eq!(reg.0.0, Ok(RunOutcome::Returned(vec![Value::I32(111)])));
    assert_eq!(reg.1.0, Ok(RunOutcome::Returned(vec![Value::I32(127)])));

    for fuel in 0u64..=20 {
        assert_eq!(
            run_case(ExecutionPolicy::Decoded, Some(fuel)),
            run_case(ExecutionPolicy::Register, Some(fuel)),
            "mixed Decoded/Register EH fuel parity mismatch at fuel={fuel}"
        );
    }
}

#[test]
fn fast_register_shared_and_memory64_atomics_full_parity() {
    fn atomic_op(code: &mut Vec<u8>, sub: u32) {
        code.push(0xfe);
        leb_u32(code, sub);
    }
    fn memarg(code: &mut Vec<u8>, mem: u32, align: u8, offset: u64) {
        if mem == 0 {
            code.push(align);
        } else {
            code.push(align | 0x40);
            leb_u32(code, mem);
        }
        let mut v = offset;
        loop {
            let mut b = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            code.push(b);
            if v == 0 {
                break;
            }
        }
    }

    // 4 Memories:
    //   mem 0: shared memory32, min=1, max=4 (flags=0x03)
    //   mem 1: unshared memory32, min=1, max=4 (flags=0x01) -> tests lazy promotion + post-promotion size/grow/load/store!
    //   mem 2: shared memory64, min=1, max=4 (flags=0x07)
    //   mem 3: unshared memory64, min=1, max=4 (flags=0x05) -> tests lazy promotion + memory64 >4GiB OOB!
    let mem_sec = vec![
        4, // 4 memories
        0x03, 1, 4, // mem 0: shared m32
        0x01, 1, 4, // mem 1: unshared m32
        0x07, 1, 4, // mem 2: shared m64
        0x05, 1, 4, // mem 3: unshared m64
    ];

    // Types:
    //   0: () -> i64        (all_atomics_suite)
    //   1: (i32) -> i32     (trap_inner / trap_outer)
    //   2: (i32, i32, i64) -> i32  (wait32_mem0)
    //   3: (i32, i32) -> i32       (notify_mem0)
    let mut type_sec = vec![4];
    type_sec.extend_from_slice(&[0x60, 0, 1, 0x7e]); // 0
    type_sec.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x7f]); // 1
    type_sec.extend_from_slice(&[0x60, 3, 0x7f, 0x7f, 0x7e, 1, 0x7f]); // 2
    type_sec.extend_from_slice(&[0x60, 2, 0x7f, 0x7f, 1, 0x7f]); // 3

    let func_sec = vec![5, 0, 1, 1, 2, 3];
    let mut exp_sec = vec![5];
    for (name, kind, idx) in [
        ("mem0", 2u8, 0u32),
        ("all_atomics_suite", 0, 0),
        ("trap_outer", 0, 2),
        ("wait32_mem0", 0, 3),
        ("notify_mem0", 0, 4),
    ] {
        leb_u32(&mut exp_sec, name.len() as u32);
        exp_sec.extend_from_slice(name.as_bytes());
        exp_sec.push(kind);
        leb_u32(&mut exp_sec, idx);
    }

    // Body 0 (all_atomics_suite): () -> i64, local 0: i64 acc
    let mut b0 = Vec::new();
    let mix = |code: &mut Vec<u8>| {
        code.extend_from_slice(&[0x20, 0, 0x42, 0x83, 0x01, 0x7e, 0x7c, 0x21, 0]);
    };
    fn leb_i64(out: &mut Vec<u8>, mut v: i64) {
        loop {
            let mut b = (v & 0x7f) as u8;
            v >>= 7;
            let done = (v == 0 && (b & 0x40) == 0) || (v == -1 && (b & 0x40) != 0);
            if !done {
                b |= 0x80;
            }
            out.push(b);
            if done {
                break;
            }
        }
    }
    let push_addr = |code: &mut Vec<u8>, is64: bool, addr: u32| {
        if is64 {
            code.push(0x42);
        } else {
            code.push(0x41);
        }
        leb_i64(code, i64::from(addr));
    };

    // Write initial non-atomic value to mem 1 BEFORE lazy promotion to confirm written_pages migration!
    b0.extend_from_slice(&[0x41, 16, 0x41, 0xab, 0x01, 0x36]);
    memarg(&mut b0, 1, 2, 0); // mem1[16] = 171
    // Also write to mem 3 (unshared memory64) BEFORE lazy promotion!
    b0.extend_from_slice(&[0x42, 16, 0x42, 0xcd, 0x02, 0x37]);
    memarg(&mut b0, 3, 3, 0); // mem3[16] = 333

    // atomic.fence
    atomic_op(&mut b0, 0x03);
    b0.push(0x00);

    // Exercise ALL 7 lanes x 9 groups (63 opcodes: 0xfe10..=0xfe4e) across all 4 memories!
    for (mem_idx, is64) in [(0u32, false), (1, false), (2, true), (3, true)] {
        // First read back the pre-promotion value on mem 1 / mem 3 via atomic load!
        push_addr(&mut b0, is64, 16);
        atomic_op(&mut b0, if is64 { 0x11 } else { 0x10 });
        memarg(&mut b0, mem_idx, if is64 { 3 } else { 2 }, 0);
        if !is64 {
            b0.push(0xad);
        }
        mix(&mut b0);

        for lane in 0u32..7 {
            let (align, wide) = match lane {
                0 => (2u8, false), // i32 (4B)
                1 => (3, true),    // i64 (8B)
                2 => (0, false),   // i32 8u (1B)
                3 => (1, false),   // i32 16u (2B)
                4 => (0, true),    // i64 8u (1B)
                5 => (1, true),    // i64 16u (2B)
                _ => (2, true),    // i64 32u (4B)
            };
            let base = 64 + lane * 16;
            let push_v = |code: &mut Vec<u8>, val: u32| {
                if wide {
                    code.push(0x42);
                } else {
                    code.push(0x41);
                }
                leb_i64(code, i64::from(val));
            };
            // group 1: store (0x17 + lane)
            push_addr(&mut b0, is64, base);
            push_v(&mut b0, 0x55 + lane * 3);
            atomic_op(&mut b0, 0x17 + lane);
            memarg(&mut b0, mem_idx, align, 0);
            // group 0: load (0x10 + lane)
            push_addr(&mut b0, is64, base);
            atomic_op(&mut b0, 0x10 + lane);
            memarg(&mut b0, mem_idx, align, 0);
            if !wide {
                b0.push(0xad);
            }
            mix(&mut b0);
            // groups 2..=7: add, sub, and, or, xor, xchg
            for (g, v) in [
                (2u32, 0x13u32),
                (3, 0x05),
                (4, 0x7f),
                (5, 0x24),
                (6, 0x3a),
                (7, 0x42),
            ] {
                push_addr(&mut b0, is64, base);
                push_v(&mut b0, v);
                atomic_op(&mut b0, 0x10 + g * 7 + lane);
                memarg(&mut b0, mem_idx, align, 0);
                if !wide {
                    b0.push(0xad);
                }
                mix(&mut b0);
            }
            // group 8: cmpxchg success (expected 0x42 -> 0x67) then cmpxchg fail (expected 0x11 -> 0x22)
            push_addr(&mut b0, is64, base);
            push_v(&mut b0, 0x42);
            push_v(&mut b0, 0x67);
            atomic_op(&mut b0, 0x48 + lane);
            memarg(&mut b0, mem_idx, align, 0);
            if !wide {
                b0.push(0xad);
            }
            mix(&mut b0);

            push_addr(&mut b0, is64, base);
            push_v(&mut b0, 0x11);
            push_v(&mut b0, 0x22);
            atomic_op(&mut b0, 0x48 + lane);
            memarg(&mut b0, mem_idx, align, 0);
            if !wide {
                b0.push(0xad);
            }
            mix(&mut b0);

            // final load after cmpxchg
            push_addr(&mut b0, is64, base);
            atomic_op(&mut b0, 0x10 + lane);
            memarg(&mut b0, mem_idx, align, 0);
            if !wide {
                b0.push(0xad);
            }
            mix(&mut b0);
        }

        // memory.atomic.notify on BOTH shared (0, 2) and unshared (1, 3) memories -> returns 0!
        push_addr(&mut b0, is64, 0);
        b0.extend_from_slice(&[0x41, 1]);
        atomic_op(&mut b0, 0x00);
        memarg(&mut b0, mem_idx, 2, 0);
        b0.push(0xad);
        mix(&mut b0);

        // memory.atomic.wait32 & wait64 on shared memories (0, 2): mismatch (-> 1) AND timeout=0 (-> 2)!
        if mem_idx == 0 || mem_idx == 2 {
            // mem[0] == 0: wait32(0, expected=99, timeout=-1) -> 1 (not equal)
            push_addr(&mut b0, is64, 0);
            b0.extend_from_slice(&[0x41, 0xe3, 0x00, 0x42, 0x7f]);
            atomic_op(&mut b0, 0x01);
            memarg(&mut b0, mem_idx, 2, 0);
            b0.push(0xad);
            mix(&mut b0);
            // mem[0] == 0: wait32(0, expected=0, timeout=0) -> 2 (timed out)
            push_addr(&mut b0, is64, 0);
            b0.extend_from_slice(&[0x41, 0, 0x42, 0]);
            atomic_op(&mut b0, 0x01);
            memarg(&mut b0, mem_idx, 2, 0);
            b0.push(0xad);
            mix(&mut b0);
            // wait64(0, expected=99, timeout=-1) -> 1
            push_addr(&mut b0, is64, 0);
            b0.extend_from_slice(&[0x42, 0xe3, 0x00, 0x42, 0x7f]);
            atomic_op(&mut b0, 0x02);
            memarg(&mut b0, mem_idx, 3, 0);
            b0.push(0xad);
            mix(&mut b0);
            // wait64(0, expected=0, timeout=0) -> 2
            push_addr(&mut b0, is64, 0);
            b0.extend_from_slice(&[0x42, 0, 0x42, 0]);
            atomic_op(&mut b0, 0x02);
            memarg(&mut b0, mem_idx, 3, 0);
            b0.push(0xad);
            mix(&mut b0);
        }

        // Post-atomic non-atomic load, store, memory.size, memory.grow on every memory (shared & promoted)!
        push_addr(&mut b0, is64, 24);
        b0.extend_from_slice(&[0x41, 0x39, 0x36]);
        memarg(&mut b0, mem_idx, 2, 0);
        push_addr(&mut b0, is64, 24);
        b0.push(0x28);
        memarg(&mut b0, mem_idx, 2, 0);
        b0.push(0xad);
        mix(&mut b0);

        b0.push(0x3f); // memory.size mem_idx
        leb_u32(&mut b0, mem_idx);
        if !is64 {
            b0.push(0xad);
        }
        mix(&mut b0);

        push_addr(&mut b0, is64, 1); // delta = 1 page
        b0.push(0x40); // memory.grow mem_idx
        leb_u32(&mut b0, mem_idx);
        if !is64 {
            b0.push(0xad);
        }
        mix(&mut b0);

        b0.push(0x3f); // memory.size after grow == 2
        leb_u32(&mut b0, mem_idx);
        if !is64 {
            b0.push(0xad);
        }
        mix(&mut b0);
    }
    b0.extend_from_slice(&[0x20, 0]);

    // Body 1 (trap_inner): (mode: i32) -> i32
    //   mode 0: unaligned i32.atomic.load on shared mem0 (addr=2) -> UnalignedAtomic
    //   mode 1: unaligned AND OOB i64.atomic.load on shared mem0 (addr=65534) -> UnalignedAtomic (alignment BEFORE bounds!)
    //   mode 2: aligned OOB i32.atomic.load on shared mem0 (addr=65536) -> MemoryOutOfBounds
    //   mode 3: address overflow on shared mem2 (memory64: u64::MAX + offset 8) -> MemoryOutOfBounds
    //   mode 4: wait32 on UNSHARED mem1 with unaligned+OOB addr -> "atomic wait needs shared memory" (checked BEFORE align/OOB!)
    //   mode 5: notify on UNSHARED mem1 with unaligned addr=2 -> UnalignedAtomic
    //   mode 6: notify on UNSHARED mem1 with aligned OOB addr=65536 -> MemoryOutOfBounds
    //   mode 7: non-atomic OOB i32.load on shared mem0 -> "out of bounds memory access" (exact message parity!)
    //   mode 8: aligned >4GiB OOB i64.atomic.rmw.add on unshared mem3 (memory64) -> MemoryOutOfBounds
    let mut b1 = Vec::new();
    // mode 0
    b1.extend_from_slice(&[0x20, 0, 0x45, 0x04, 0x40, 0x41, 2]);
    atomic_op(&mut b1, 0x10);
    memarg(&mut b1, 0, 2, 0);
    b1.extend_from_slice(&[0x1a, 0x0b]);
    // mode 1
    b1.extend_from_slice(&[0x20, 0, 0x41, 1, 0x46, 0x04, 0x40, 0x41, 0xfe, 0xff, 0x03]); // 65534
    atomic_op(&mut b1, 0x11);
    memarg(&mut b1, 0, 3, 0);
    b1.extend_from_slice(&[0x1a, 0x0b]);
    // mode 2
    b1.extend_from_slice(&[0x20, 0, 0x41, 2, 0x46, 0x04, 0x40, 0x41, 0x80, 0x80, 0x04]); // 65536
    atomic_op(&mut b1, 0x10);
    memarg(&mut b1, 0, 2, 0);
    b1.extend_from_slice(&[0x1a, 0x0b]);
    // mode 3
    b1.extend_from_slice(&[0x20, 0, 0x41, 3, 0x46, 0x04, 0x40, 0x42, 0x7f]); // -1i64 = u64::MAX
    atomic_op(&mut b1, 0x11);
    memarg(&mut b1, 2, 3, 8);
    b1.extend_from_slice(&[0x1a, 0x0b]);
    // mode 4
    b1.extend_from_slice(&[
        0x20, 0, 0x41, 4, 0x46, 0x04, 0x40, 0x41, 0xff, 0xff, 0x07, 0x41, 0, 0x42, 0,
    ]);
    atomic_op(&mut b1, 0x01); // wait32 on unshared mem1
    memarg(&mut b1, 1, 2, 0);
    b1.extend_from_slice(&[0x1a, 0x0b]);
    // mode 5
    b1.extend_from_slice(&[0x20, 0, 0x41, 5, 0x46, 0x04, 0x40, 0x41, 2, 0x41, 1]);
    atomic_op(&mut b1, 0x00); // notify on unshared mem1 unaligned
    memarg(&mut b1, 1, 2, 0);
    b1.extend_from_slice(&[0x1a, 0x0b]);
    // mode 6
    b1.extend_from_slice(&[
        0x20, 0, 0x41, 6, 0x46, 0x04, 0x40, 0x41, 0x80, 0x80, 0x04, 0x41, 1,
    ]);
    atomic_op(&mut b1, 0x00); // notify on unshared mem1 OOB
    memarg(&mut b1, 1, 2, 0);
    b1.extend_from_slice(&[0x1a, 0x0b]);
    // mode 7
    b1.extend_from_slice(&[
        0x20, 0, 0x41, 7, 0x46, 0x04, 0x40, 0x41, 0x80, 0x80, 0x04, 0x28,
    ]);
    memarg(&mut b1, 0, 2, 0); // non-atomic i32.load OOB on shared mem0
    b1.extend_from_slice(&[0x1a, 0x0b]);
    // mode 8
    b1.extend_from_slice(&[
        0x20, 0, 0x41, 8, 0x46, 0x04, 0x40, 0x42, 0x80, 0x80, 0x80, 0x80, 0x10, 0x42, 1,
    ]); // 1 << 32
    atomic_op(&mut b1, 0x1f); // i64.atomic.rmw.add on mem3
    memarg(&mut b1, 3, 3, 0);
    b1.extend_from_slice(&[0x1a, 0x0b]);
    b1.extend_from_slice(&[0x41, 0]);

    // Body 2 (trap_outer): calls trap_inner(mode) + 1
    let b2 = vec![0x20, 0, 0x10, 1, 0x41, 1, 0x6a];

    // Body 3 (wait32_mem0): (addr, expected, timeout) -> i32
    let mut b3 = vec![0x20, 0, 0x20, 1, 0x20, 2];
    atomic_op(&mut b3, 0x01);
    memarg(&mut b3, 0, 2, 0);

    // Body 4 (notify_mem0): (addr, count) -> i32
    let mut b4 = vec![0x20, 0, 0x20, 1];
    atomic_op(&mut b4, 0x00);
    memarg(&mut b4, 0, 2, 0);

    let mut code_sec = vec![5];
    code_sec.extend_from_slice(&body(&[(1, 0x7e)], &b0));
    code_sec.extend_from_slice(&body(&[], &b1));
    code_sec.extend_from_slice(&body(&[], &b2));
    code_sec.extend_from_slice(&body(&[], &b3));
    code_sec.extend_from_slice(&body(&[], &b4));

    let wasm = wasm_mod(&[
        sec(1, &type_sec),
        sec(3, &func_sec),
        sec(5, &mem_sec),
        sec(7, &exp_sec),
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
                assert!(is_admitted(&m, b), "Atomic body {b} must be admitted");
                let ff = get_or_compile_ref(&m, b).unwrap();
                assert!(
                    !ff.ops.iter().any(|op| matches!(op, RegOp::Bail { .. })),
                    "Atomic body {b} must compile with zero RegOp::Bail"
                );
            }
            let f0 = get_or_compile_ref(&m, 0).unwrap();
            assert!(f0.ops.iter().any(|op| matches!(op, RegOp::AtomicOp { .. })));
        }
        let mut st = Store::new(&eng);
        let ins = Linker::new(&eng).instantiate(&mut st, &m).unwrap();
        let get_fn = |name: &str| match ins.export(&st, name).unwrap() {
            External::Func(f) => f,
            _ => panic!(),
        };
        let f_suite = get_fn("all_atomics_suite");
        let f_trap = get_fn("trap_outer");

        let mut out = Vec::new();
        // Run trap cases BEFORE suite grows the memories so page-boundary offsets (65534, 65536) hit exact 1-page limit!
        for mode in 0..=8 {
            st.current_fuel = fuel;
            out.push((st.invoke(f_trap, &[Value::I32(mode)]), st.current_fuel));
            assert_eq!(st.active_local_slots, 0);
        }
        st.current_fuel = fuel;
        out.push((st.invoke(f_suite, &[]), st.current_fuel));
        assert_eq!(st.active_local_slots, 0);
        out
    };

    let dec = run_case(ExecutionPolicy::Decoded, None);
    let reg = run_case(ExecutionPolicy::Register, None);
    assert_eq!(dec, reg);

    // Check trap codes + 2-frame backtraces on atomic traps!
    assert_eq!(
        reg[0].0.as_ref().unwrap_err().trap_code,
        Some(crate::TrapCode::UnalignedAtomic)
    );
    assert_eq!(reg[0].0.as_ref().unwrap_err().backtrace().len(), 2);
    assert_eq!(
        reg[1].0.as_ref().unwrap_err().trap_code,
        Some(crate::TrapCode::UnalignedAtomic)
    );
    assert_eq!(
        reg[2].0.as_ref().unwrap_err().trap_code,
        Some(crate::TrapCode::MemoryOutOfBounds)
    );
    assert_eq!(
        reg[3].0.as_ref().unwrap_err().trap_code,
        Some(crate::TrapCode::MemoryOutOfBounds)
    );
    assert_eq!(
        reg[4].0.as_ref().unwrap_err().message,
        "atomic wait needs shared memory"
    );
    assert_eq!(
        reg[5].0.as_ref().unwrap_err().trap_code,
        Some(crate::TrapCode::UnalignedAtomic)
    );
    assert_eq!(
        reg[6].0.as_ref().unwrap_err().trap_code,
        Some(crate::TrapCode::MemoryOutOfBounds)
    );
    assert_eq!(
        reg[7].0.as_ref().unwrap_err().trap_code,
        Some(crate::TrapCode::MemoryOutOfBounds)
    );
    assert_eq!(reg[7].0.as_ref().unwrap_err().message, "out of bounds");
    assert_eq!(
        reg[8].0.as_ref().unwrap_err().trap_code,
        Some(crate::TrapCode::MemoryOutOfBounds)
    );
    assert!(matches!(reg[9].0, Ok(RunOutcome::Returned(ref v)) if v.len() == 1));

    // Multi-threaded wait32 + notify wake + wait32 cancellation parity across Decoded and Register!
    // Build a tiny importer module that shares mem0 across two Stores on two threads.
    let mut imp_m = vec![1];
    leb_u32(&mut imp_m, 3);
    imp_m.extend_from_slice(b"env");
    leb_u32(&mut imp_m, 4);
    imp_m.extend_from_slice(b"mem0");
    imp_m.extend_from_slice(&[0x02, 0x03, 1, 4]); // shared mem32 min=1 max=4
    let mut w_types = vec![2];
    w_types.extend_from_slice(&[0x60, 3, 0x7f, 0x7f, 0x7e, 1, 0x7f]); // wait32
    w_types.extend_from_slice(&[0x60, 2, 0x7f, 0x7f, 1, 0x7f]); // notify
    let w_funcs = vec![2, 0, 1];
    let mut w_exps = vec![2];
    for (name, idx) in [("wait32", 0u32), ("notify", 1)] {
        leb_u32(&mut w_exps, name.len() as u32);
        w_exps.extend_from_slice(name.as_bytes());
        w_exps.push(0x00);
        leb_u32(&mut w_exps, idx);
    }
    let mut w_code = vec![2];
    w_code.extend_from_slice(&body(&[], &b3));
    w_code.extend_from_slice(&body(&[], &b4));
    let wasm_shared = wasm_mod(&[
        sec(1, &w_types),
        sec(2, &imp_m),
        sec(3, &w_funcs),
        sec(7, &w_exps),
        sec(10, &w_code),
    ]);

    for policy in [ExecutionPolicy::Decoded, ExecutionPolicy::Register] {
        let eng = Engine::with_execution_policy(
            Config {
                features: FeatureSet::all_phase3_core(),
                ..Default::default()
            },
            policy,
        )
        .unwrap();
        let m = eng.compile(&wasm_shared).unwrap();
        let mut st1 = Store::new(&eng);
        let mem1 = st1
            .create_memory(crate::MemoryType {
                limits: crate::Limits::new(1, Some(4)),
                shared: true,
                ..Default::default()
            })
            .unwrap();
        let shareable = st1.share_memory(mem1).unwrap();
        let mut st2 = Store::new(&eng);
        let shared2 = st2.import_shared_memory(&shareable).unwrap();

        let mut l1 = Linker::new(&eng);
        l1.define("env", "mem0", External::Memory(mem1)).unwrap();
        let ins1 = l1.instantiate(&mut st1, &m).unwrap();
        let f_wait = match ins1.export(&st1, "wait32").unwrap() {
            External::Func(f) => f,
            _ => panic!(),
        };

        let mut l2 = Linker::new(&eng);
        l2.define("env", "mem0", External::Memory(shared2)).unwrap();
        let ins2 = l2.instantiate(&mut st2, &m).unwrap();
        let f_notify = match ins2.export(&st2, "notify").unwrap() {
            External::Func(f) => f,
            _ => panic!(),
        };

        let notifier = std::thread::spawn(move || {
            for _ in 0..200 {
                let Ok(RunOutcome::Returned(v)) =
                    st2.invoke(f_notify, &[Value::I32(0), Value::I32(1)])
                else {
                    panic!();
                };
                if v == vec![Value::I32(1)] {
                    return 1i32;
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            0
        });
        let woke = st1
            .invoke(f_wait, &[Value::I32(0), Value::I32(0), Value::I64(-1)])
            .unwrap();
        assert_eq!(woke, RunOutcome::Returned(vec![Value::I32(0)]));
        assert_eq!(notifier.join().unwrap(), 1);

        // Cancellation waking blocked wait32!
        let tok = st1.cancellation_token();
        let canceller = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(10));
            tok.cancel();
        });
        let err = st1
            .invoke(f_wait, &[Value::I32(0), Value::I32(0), Value::I64(-1)])
            .unwrap_err();
        canceller.join().unwrap();
        assert_eq!(err.kind, ErrorKind::ResourceLimit);
        assert_eq!(err.message, "execution cancelled during atomic wait");
    }

    // Exact fuel sweep parity!
    for fuel in [0u64, 1, 2, 3, 5, 10, 25, 60, 150, 400] {
        assert_eq!(
            run_case(ExecutionPolicy::Decoded, Some(fuel)),
            run_case(ExecutionPolicy::Register, Some(fuel)),
            "Atomics fuel parity mismatch at fuel={fuel}"
        );
    }
}

#[test]
fn fast_register_array_new_and_array_fill_do_not_clobber_computed_val_slot() {
    // Regression test: when `val` is a computed `VVal::Slot` and `at`/`len` are `VVal::Imm32`,
    // materializing `len` must use `len_v.slot_off` rather than overwriting `val_v.slot_off`
    // (covering both 1-slot `i32` and 2-slot `v128` elements for `array.new` and `array.fill`).
    let mut types = vec![
        4, // 4 types:
        0x5e, 0x7f, 1, // type 0: array (mut i32)
        0x5e, 0x7b, 1, // type 1: array (mut v128)
        0x60, 1, 0x7f, 1, 0x7e, // type 2: (i32) -> i64
        0x60, 1, 0x7f, 1, 0x7e, // type 3: (i32) -> i64
    ];
    let _ = &mut types;
    let mut funcs = vec![2, 2, 3];
    let _ = &mut funcs;
    let mut exps = vec![2];
    exps.push(8);
    exps.extend_from_slice(b"test_i32");
    exps.extend_from_slice(&[0x00, 0]);
    exps.push(9);
    exps.extend_from_slice(b"test_v128");
    exps.extend_from_slice(&[0x00, 1]);

    // f0: test_i32(x) ->
    //   a = array.new 0 (x * 7 + 3, 16)         // computed val + imm len
    //   b = array.new_default 0 (16)
    //   array.fill 0 (b, 0, x * 11 + 5, 16)     // imm at + computed val + imm len
    //   return i64(a[0] + a[15] + b[0] + b[15])
    let mut c0 = vec![
        // a = array.new 0 (x * 7 + 3, 16)
        0x20, 0, 0x41, 7, 0x6c, 0x41, 3, 0x6a, 0x41, 16, 0xfb, 0x06, 0, 0x21, 1,
        // b = array.new_default 0 (16)
        0x41, 16, 0xfb, 0x07, 0, 0x21, 2, // array.fill 0 (b, 0, x * 11 + 5, 16)
        0x20, 2, 0x41, 0, 0x20, 0, 0x41, 11, 0x6c, 0x41, 5, 0x6a, 0x41, 16, 0xfb, 0x10, 0,
        // sum a[0] + a[15] + b[0] + b[15]
        0x20, 1, 0x41, 0, 0xfb, 0x0b, 0, 0x20, 1, 0x41, 15, 0xfb, 0x0b, 0, 0x6a, 0x20, 2, 0x41, 0,
        0xfb, 0x0b, 0, 0x6a, 0x20, 2, 0x41, 15, 0xfb, 0x0b, 0, 0x6a, 0xac,
    ];
    let mut b0 = vec![2, 1, 0x63, 0, 1, 0x63, 0];
    b0.append(&mut c0);
    b0.push(0x0b);
    let mut enc0 = Vec::new();
    leb_u32(&mut enc0, b0.len() as u32);
    enc0.extend_from_slice(&b0);

    // f1: test_v128(x) ->
    //   a = array.new 1 (i32x4.splat(x * 3 + 1), 8)
    //   b = array.new_default 1 (8)
    //   array.fill 1 (b, 0, i32x4.splat(x * 5 + 2), 8)
    //   return i64(lane0(a[7]) + lane3(b[7]))
    let mut c1 = vec![
        0x20, 0, 0x41, 3, 0x6c, 0x41, 1, 0x6a, 0xfd, 0x11, // i32x4.splat
        0x41, 8, 0xfb, 0x06, 1, 0x21, 1, 0x41, 8, 0xfb, 0x07, 1, 0x21, 2, 0x20, 2, 0x41, 0, 0x20,
        0, 0x41, 5, 0x6c, 0x41, 2, 0x6a, 0xfd, 0x11, // i32x4.splat
        0x41, 8, 0xfb, 0x10, 1, 0x20, 1, 0x41, 7, 0xfb, 0x0b, 1, 0xfd, 0x1b,
        0, // i32x4.extract_lane 0
        0x20, 2, 0x41, 7, 0xfb, 0x0b, 1, 0xfd, 0x1b, 3, // i32x4.extract_lane 3
        0x6a, 0xac,
    ];
    let mut b1 = vec![2, 1, 0x63, 1, 1, 0x63, 1];
    b1.append(&mut c1);
    b1.push(0x0b);
    let mut enc1 = Vec::new();
    leb_u32(&mut enc1, b1.len() as u32);
    enc1.extend_from_slice(&b1);

    let mut code = vec![2];
    code.extend_from_slice(&enc0);
    code.extend_from_slice(&enc1);
    let wasm = wasm_mod(&[
        sec(1, &types),
        sec(3, &funcs),
        sec(7, &exps),
        sec(10, &code),
    ]);

    let run = |policy: ExecutionPolicy| {
        let cfg = Config {
            features: FeatureSet::all_phase3_core(),
            ..Default::default()
        };
        let eng = Engine::with_execution_policy(cfg, policy).unwrap();
        let m = eng.compile(&wasm).unwrap();
        let mut st = Store::new(&eng);
        let ins = Linker::new(&eng).instantiate(&mut st, &m).unwrap();
        let External::Func(f0) = ins.export(&st, "test_i32").unwrap() else {
            panic!();
        };
        let External::Func(f1) = ins.export(&st, "test_v128").unwrap() else {
            panic!();
        };
        let r0 = st.invoke(f0, &[Value::I32(19)]).unwrap();
        let r1 = st.invoke(f1, &[Value::I32(19)]).unwrap();
        (r0, r1)
    };
    let dec = run(ExecutionPolicy::Decoded);
    let reg = run(ExecutionPolicy::Register);
    assert_eq!(dec, reg);
    assert_eq!(
        reg.0,
        RunOutcome::Returned(vec![Value::I64(2 * (19 * 7 + 3) + 2 * (19 * 11 + 5))])
    );
    assert_eq!(
        reg.1,
        RunOutcome::Returned(vec![Value::I64((19 * 3 + 1) + (19 * 5 + 2))])
    );
}

#[test]
fn fast_register_nested_try_table_active_label_limit_parity() {
    // Bug 1: 3 zero-local functions each entering one `try_table` and calling the next
    // with `max_locals = 2, max_total_locals = 2` (active control labels limit = 2).
    // Also checks a 2-function chain (succeeds), a tail-call chain that drops its label
    // before the callee enters (succeeds), and a tail-call chain whose callers hold 2
    // live labels (traps with active control labels limit).
    let types = vec![1, 0x60, 0, 0]; // type 0: () -> ()
    let funcs = vec![7, 0, 0, 0, 0, 0, 0, 0];
    let mut exps = vec![4];
    for (name, idx) in [
        ("chain3", 0u32),
        ("chain2", 1),
        ("tail_ok", 3),
        ("tail_limit", 4),
    ] {
        leb_u32(&mut exps, name.len() as u32);
        exps.extend_from_slice(name.as_bytes());
        exps.push(0x00);
        leb_u32(&mut exps, idx);
    }
    let mut code = vec![7];
    // f0 (chain3): try_table () { call f1 }
    code.extend_from_slice(&body(&[], &[0x1f, 0x40, 0x00, 0x10, 0x01, 0x0b]));
    // f1 (chain2): try_table () { call f2 }
    code.extend_from_slice(&body(&[], &[0x1f, 0x40, 0x00, 0x10, 0x02, 0x0b]));
    // f2 (leaf_try): try_table () { nop }
    code.extend_from_slice(&body(&[], &[0x1f, 0x40, 0x00, 0x01, 0x0b]));
    // f3 (tail_ok): try_table () { return_call f1 } -> drops f3's label, so f1(1)+f2(1)=2 <= 2
    code.extend_from_slice(&body(&[], &[0x1f, 0x40, 0x00, 0x12, 0x01, 0x0b]));
    // f4 (tail_limit): try_table () { call f5 }
    code.extend_from_slice(&body(&[], &[0x1f, 0x40, 0x00, 0x10, 0x05, 0x0b]));
    // f5: try_table () { call f6 }
    code.extend_from_slice(&body(&[], &[0x1f, 0x40, 0x00, 0x10, 0x06, 0x0b]));
    // f6: return_call f2 (0 labels in f6, but callers f4+f5 hold 2 labels, f2 enters 3rd!)
    code.extend_from_slice(&body(&[], &[0x12, 0x02]));

    let wasm = wasm_mod(&[
        sec(1, &types),
        sec(3, &funcs),
        sec(7, &exps),
        sec(10, &code),
    ]);

    let run = |policy: ExecutionPolicy, fuel: Option<u64>| {
        let mut cfg = Config {
            features: FeatureSet::all_phase3_core(),
            ..Default::default()
        };
        cfg.limits.max_locals = 2;
        cfg.limits.max_total_locals = 2;
        cfg.limits.fuel = fuel;
        let eng = Engine::with_execution_policy(cfg, policy).unwrap();
        let m = eng.compile(&wasm).unwrap();
        if policy == ExecutionPolicy::Register {
            for body_idx in 0..7 {
                assert!(
                    get_or_compile_ref(&m, body_idx).is_some(),
                    "body {body_idx} should compile on fast register tier"
                );
            }
        }
        let mut st = Store::new(&eng);
        let ins = Linker::new(&eng).instantiate(&mut st, &m).unwrap();
        let export_fn = |st: &Store, name: &str| match ins.export(st, name).unwrap() {
            External::Func(f) => f,
            _ => panic!(),
        };
        let f_chain3 = export_fn(&st, "chain3");
        let f_chain2 = export_fn(&st, "chain2");
        let f_tail_ok = export_fn(&st, "tail_ok");
        let f_tail_limit = export_fn(&st, "tail_limit");
        let r_chain3 = st.invoke(f_chain3, &[]);
        let fuel_chain3 = st.current_fuel;
        assert_eq!(st.active_labels, 0);
        assert_eq!(st.active_local_slots, 0);

        let r_chain2 = st.invoke(f_chain2, &[]);
        assert_eq!(st.active_labels, 0);

        let r_tail_ok = st.invoke(f_tail_ok, &[]);
        assert_eq!(st.active_labels, 0);

        let r_tail_limit = st.invoke(f_tail_limit, &[]);
        assert_eq!(st.active_labels, 0);
        assert_eq!(st.active_local_slots, 0);

        (r_chain3, fuel_chain3, r_chain2, r_tail_ok, r_tail_limit)
    };

    for fuel in [None, Some(100)] {
        let dec = run(ExecutionPolicy::Decoded, fuel);
        let reg = run(ExecutionPolicy::Register, fuel);
        let dec_err = dec.0.as_ref().unwrap_err();
        let reg_err = reg.0.as_ref().unwrap_err();
        assert_eq!(dec_err.kind, ErrorKind::ResourceLimit);
        assert_eq!(dec_err.message, "active control labels limit");
        assert_eq!(reg_err.kind, dec_err.kind);
        assert_eq!(reg_err.message, dec_err.message);
        assert_eq!(dec.1, reg.1, "fuel mismatch at fuel={fuel:?}");

        assert_eq!(dec.2, Ok(RunOutcome::Returned(vec![])));
        assert_eq!(reg.2, dec.2);

        assert_eq!(dec.3, Ok(RunOutcome::Returned(vec![])));
        assert_eq!(reg.3, dec.3);

        let dec_tl = dec.4.as_ref().unwrap_err();
        let reg_tl = reg.4.as_ref().unwrap_err();
        assert_eq!(dec_tl.kind, ErrorKind::ResourceLimit);
        assert_eq!(dec_tl.message, "active control labels limit");
        assert_eq!(reg_tl.kind, dec_tl.kind);
        assert_eq!(reg_tl.message, dec_tl.message);
    }
}

#[test]
fn fast_register_caught_host_exception_after_cancel_stops_before_handler_target() {
    // Bug 2: Host callback cancels Store and returns RunOutcome::Exception (and also
    // RunOutcome::Returned). Catching it with `catch_all` targeting an enclosing block
    // followed by `memory.atomic.wait32(0, 1, 0)` on zeroed shared memory MUST stop
    // with ResourceLimit("execution cancelled") instead of returning i32(1), on BOTH
    // regular HostCall and HostTailCall unwind paths!
    let mut types = vec![2];
    types.extend_from_slice(&[0x60, 0, 0]); // type 0: () -> ()
    types.extend_from_slice(&[0x60, 0, 1, 0x7f]); // type 1: () -> i32

    let mut imports = vec![2];
    for name in ["cancel_throw", "cancel_return"] {
        leb_u32(&mut imports, 3);
        imports.extend_from_slice(b"env");
        leb_u32(&mut imports, name.len() as u32);
        imports.extend_from_slice(name.as_bytes());
        imports.extend_from_slice(&[0x00, 0]); // func type 0
    }

    // Defined funcs (indices 2..=7):
    // 2: tail_throw_helper  () -> () : return_call 0
    // 3: tail_return_helper () -> () : return_call 1
    // 4: caught_call        () -> i32
    // 5: caught_tail_call   () -> i32
    // 6: returned_call      () -> i32
    // 7: returned_tail_call () -> i32
    let funcs = vec![6, 0, 0, 1, 1, 1, 1];
    // Shared memory 0: min=1, max=1, shared flag 0x03
    let mems = vec![1, 0x03, 1, 1];
    let mut exps = vec![4];
    for (name, idx) in [
        ("caught_call", 4u32),
        ("caught_tail_call", 5),
        ("returned_call", 6),
        ("returned_tail_call", 7),
    ] {
        leb_u32(&mut exps, name.len() as u32);
        exps.extend_from_slice(name.as_bytes());
        exps.push(0x00);
        leb_u32(&mut exps, idx);
    }

    // block ()
    //   try_table () (catch_all 0)
    //     call <callee>
    //   end
    //   i32.const 99; return
    // end
    // i32.const 0; i32.const 1; i64.const 0; memory.atomic.wait32 align=2 off=0
    let make_caught_body = |callee: u8| {
        body(
            &[],
            &[
                0x02, 0x40, // block ()
                0x1f, 0x40, 0x01, 0x02, 0x00, // try_table () (catch_all 0)
                0x10, callee, // call callee
                0x0b,   // end try_table
                0x41, 0x63, 0x0f, // i32.const 99; return (unreachable if threw)
                0x0b, // end block (catch_all target)
                0x41, 0x00, 0x41, 0x01, 0x42, 0x00, // addr=0, expected=1, timeout=0
                0xfe, 0x01, 0x02, 0x00, // memory.atomic.wait32 align=2 offset=0
            ],
        )
    };
    let make_returned_body = |callee: u8| {
        body(
            &[],
            &[
                0x10, callee, // call callee
                0x41, 0x00, 0x41, 0x01, 0x42, 0x00, // addr=0, expected=1, timeout=0
                0xfe, 0x01, 0x02, 0x00, // memory.atomic.wait32 align=2 offset=0
            ],
        )
    };

    let mut code = vec![6];
    code.extend_from_slice(&body(&[], &[0x12, 0x00])); // return_call cancel_throw
    code.extend_from_slice(&body(&[], &[0x12, 0x01])); // return_call cancel_return
    code.extend_from_slice(&make_caught_body(0));
    code.extend_from_slice(&make_caught_body(2));
    code.extend_from_slice(&make_returned_body(1));
    code.extend_from_slice(&make_returned_body(3));

    let wasm = wasm_mod(&[
        sec(1, &types),
        sec(2, &imports),
        sec(3, &funcs),
        sec(5, &mems),
        sec(7, &exps),
        sec(10, &code),
    ]);

    let run = |policy: ExecutionPolicy, export: &str| {
        let cfg = Config {
            features: FeatureSet::all_phase3_core(),
            ..Default::default()
        };
        let eng = Engine::with_execution_policy(cfg, policy).unwrap();
        let m = eng.compile(&wasm).unwrap();
        if policy == ExecutionPolicy::Register {
            for body_idx in 0..6 {
                assert!(
                    get_or_compile_ref(&m, body_idx).is_some(),
                    "body {body_idx} should compile on fast register tier"
                );
            }
        }
        let mut st = Store::new(&eng);
        let tag = st.create_tag(crate::FuncType::default()).unwrap();
        let ex = st.create_exception(tag, &[]).unwrap();
        let host_cancel_throw = st
            .create_host_func_with_outcome(crate::FuncType::default(), move |caller, _| {
                caller.store().cancellation_token().cancel();
                Ok(RunOutcome::Exception(ex))
            })
            .unwrap();
        let host_cancel_return = st
            .create_host_func_with_outcome(crate::FuncType::default(), |caller, _| {
                caller.store().cancellation_token().cancel();
                Ok(RunOutcome::Returned(vec![]))
            })
            .unwrap();
        let mut linker = Linker::new(&eng);
        linker
            .define("env", "cancel_throw", External::Func(host_cancel_throw))
            .unwrap();
        linker
            .define("env", "cancel_return", External::Func(host_cancel_return))
            .unwrap();
        let ins = linker.instantiate(&mut st, &m).unwrap();
        let External::Func(f) = ins.export(&st, export).unwrap() else {
            panic!();
        };
        let res = st.invoke(f, &[]);
        assert_eq!(st.active_labels, 0);
        assert_eq!(st.active_local_slots, 0);
        res
    };

    for export in [
        "caught_call",
        "caught_tail_call",
        "returned_call",
        "returned_tail_call",
    ] {
        let dec = run(ExecutionPolicy::Decoded, export).unwrap_err();
        let reg = run(ExecutionPolicy::Register, export).unwrap_err();
        assert_eq!(dec.kind, ErrorKind::ResourceLimit, "export={export}");
        assert_eq!(dec.message, "execution cancelled", "export={export}");
        assert_eq!(reg.kind, dec.kind, "export={export}");
        assert_eq!(reg.message, dec.message, "export={export}");
    }
}

#[test]
fn fast_register_cross_module_imported_tag_typed_null_throw_parity() {
    // Bug 3: Module A defines type 0 = func((ref null 1)), type 1 = struct $S.
    // Module B defines type 0 = struct $S, type 1 = func((ref null 0)), imports the tag,
    // and executes `ref.null 0; throw 0`. Both Decoded and Register MUST succeed identically
    // for both `create_module_tag` and module-exported tags!
    let mod_a = {
        let mut types = vec![3];
        types.extend_from_slice(&[0x60, 0, 0]); // type 0: () -> () (a func!)
        types.extend_from_slice(&[0x5f, 1, 0x7f, 0]); // type 1: (struct (field i32))
        types.extend_from_slice(&[0x60, 1, 0x63, 1, 0]); // type 2: (param (ref null 1)) -> ()
        let tags = vec![1, 0x00, 2]; // tag 0 of type 2
        let mut exps = vec![1];
        leb_u32(&mut exps, 1);
        exps.extend_from_slice(b"t");
        exps.extend_from_slice(&[0x04, 0]); // export tag 0 as "t"
        wasm_mod(&[sec(1, &types), sec(13, &tags), sec(7, &exps)])
    };
    let mod_b = {
        let mut types = vec![3];
        types.extend_from_slice(&[0x5f, 1, 0x7f, 0]); // type 0: (struct (field i32))
        types.extend_from_slice(&[0x60, 1, 0x63, 0, 0]); // type 1: (param (ref null 0)) -> ()
        types.extend_from_slice(&[0x60, 0, 1, 0x7f]); // type 2: () -> i32
        let mut imports = vec![1];
        leb_u32(&mut imports, 3);
        imports.extend_from_slice(b"env");
        leb_u32(&mut imports, 1);
        imports.extend_from_slice(b"t");
        imports.extend_from_slice(&[0x04, 0x00, 1]); // import tag of type 1
        let funcs = vec![2, 2, 2];
        let mut exps = vec![2];
        for (name, idx) in [("throw_null", 0u32), ("catch_null", 1)] {
            leb_u32(&mut exps, name.len() as u32);
            exps.extend_from_slice(name.as_bytes());
            exps.push(0x00);
            leb_u32(&mut exps, idx);
        }
        let mut code = vec![2];
        // f0 (throw_null): ref.null 0; throw 0
        code.extend_from_slice(&body(&[], &[0xd0, 0x00, 0x08, 0x00]));
        // f1 (catch_null):
        //   block (result (ref null 0))
        //     try_table () (catch 0 0)
        //       ref.null 0; throw 0
        //     end
        //     unreachable
        //   end
        //   ref.is_null
        code.extend_from_slice(&body(
            &[],
            &[
                0x02, 0x63, 0x00, // block (result (ref null 0))
                0x1f, 0x40, 0x01, 0x00, 0x00, 0x00, // try_table () (catch tag=0 label=0)
                0xd0, 0x00, 0x08, 0x00, // ref.null 0; throw 0
                0x0b, // end try_table
                0x00, // unreachable
                0x0b, // end block
                0xd1, // ref.is_null -> i32(1)
            ],
        ));
        wasm_mod(&[
            sec(1, &types),
            sec(2, &imports),
            sec(3, &funcs),
            sec(7, &exps),
            sec(10, &code),
        ])
    };

    for use_create_module_tag in [true, false] {
        let run = |policy: ExecutionPolicy| {
            let cfg = Config {
                features: FeatureSet::all_phase3_core(),
                ..Default::default()
            };
            let eng = Engine::with_execution_policy(cfg, policy).unwrap();
            let ma = eng.compile(&mod_a).unwrap();
            let mb = eng.compile(&mod_b).unwrap();
            if policy == ExecutionPolicy::Register {
                assert!(get_or_compile_ref(&mb, 0).is_some());
                assert!(get_or_compile_ref(&mb, 1).is_some());
            }
            let mut st = Store::new(&eng);
            let tag = if use_create_module_tag {
                st.create_module_tag(&ma, crate::TypeIdx(2)).unwrap()
            } else {
                let ins_a = Linker::new(&eng).instantiate(&mut st, &ma).unwrap();
                match ins_a.export(&st, "t").unwrap() {
                    External::Tag(t) => t,
                    _ => panic!(),
                }
            };
            // Sanity check: host passing a func null (type 0 in Module A!) must still be rejected.
            let bad = st
                .create_exception(
                    tag,
                    &[Value::Ref(RefValue::Null(crate::HeapType::Defined(
                        crate::TypeIdx(0),
                    )))],
                )
                .unwrap_err();
            assert_eq!(bad.kind, ErrorKind::Host);
            assert_eq!(bad.message, "exception payload type mismatch");

            let mut linker = Linker::new(&eng);
            linker.define("env", "t", External::Tag(tag)).unwrap();
            let ins_b = linker.instantiate(&mut st, &mb).unwrap();
            let External::Func(f_throw) = ins_b.export(&st, "throw_null").unwrap() else {
                panic!();
            };
            let External::Func(f_catch) = ins_b.export(&st, "catch_null").unwrap() else {
                panic!();
            };
            let caught = st.invoke(f_catch, &[]).unwrap();
            let thrown = st.invoke(f_throw, &[]).unwrap();
            let RunOutcome::Exception(ex) = thrown else {
                panic!("expected uncaught exception, got {thrown:?}");
            };
            let got_tag_ok = st.exception_tag(ex).unwrap() == tag;
            let got_payload = st.exception_payload(ex).unwrap().to_vec();
            (caught, got_tag_ok, got_payload)
        };

        let dec = run(ExecutionPolicy::Decoded);
        let reg = run(ExecutionPolicy::Register);
        assert_eq!(dec, reg, "use_create_module_tag={use_create_module_tag}");
        assert_eq!(dec.0, RunOutcome::Returned(vec![Value::I32(1)]));
        assert!(dec.1);
        assert_eq!(
            dec.2,
            vec![Value::Ref(RefValue::Null(crate::HeapType::Defined(
                crate::TypeIdx(0)
            )))]
        );
    }
}

#[test]
fn fast_register_host_tail_call_gc_roots_parity() {
    // Bug 4: With `max_table_elements = 1` (live guest heap budget = 1):
    // 1. Departing frame's dead operand stack struct (`struct.new_default 0; return_call $host`)
    //    is NOT rooted during `$host`, so `$host` calling `collect()` + re-entering `alloc_one`
    //    succeeds identically in Decoded and Register.
    // 2. Departing frame's dead local struct (`struct.new_default 0; local.set 0; return_call $host`)
    //    is ALSO NOT rooted during `$host`.
    // 3. Tail-call arguments ARE rooted during `$host` (surviving `collect()` and blocking a 2nd alloc).
    // 4. Surviving outer caller's roots ARE preserved across an inner frame's `return_call $host`.
    let mut types = vec![4];
    types.extend_from_slice(&[0x5f, 1, 0x7f, 1]); // type 0: (struct (field (mut i32)))
    types.extend_from_slice(&[0x60, 0, 0]); // type 1: () -> ()
    types.extend_from_slice(&[0x60, 1, 0x63, 0, 1, 0x7f]); // type 2: ((ref null 0)) -> i32
    types.extend_from_slice(&[0x60, 0, 1, 0x7f]); // type 3: () -> i32

    let mut imports = vec![3];
    for (name, ty) in [
        ("collect_and_alloc", 1u8),
        ("collect_read_arg", 2),
        ("collect_only", 1),
    ] {
        leb_u32(&mut imports, 3);
        imports.extend_from_slice(b"env");
        leb_u32(&mut imports, name.len() as u32);
        imports.extend_from_slice(name.as_bytes());
        imports.extend_from_slice(&[0x00, ty]);
    }

    // Defined funcs (indices 3..=9):
    // 3: alloc_one      () -> ()         : struct.new_default 0; drop
    // 4: read_field     ((ref null 0)) -> i32 : local.get 0; struct.get 0 0
    // 5: tail_op_root   () -> ()         : struct.new_default 0; return_call 0 (collect_and_alloc)
    // 6: tail_loc_root  () -> ()         : (local (ref null 0)) struct.new_default 0; local.set 0; return_call 0
    // 7: tail_keep_arg  () -> i32        : i32.const 42; struct.new 0; return_call 1 (collect_read_arg)
    // 8: tail_inner     () -> ()         : return_call 2 (collect_only)
    // 9: outer_keep     () -> i32        : (local (ref null 0)) i32.const 77; struct.new 0; local.set 0; call 8; local.get 0; struct.get 0 0
    let funcs = vec![7, 1, 2, 1, 1, 3, 1, 3];
    let mut exps = vec![6];
    for (name, idx) in [
        ("alloc_one", 3u32),
        ("read_field", 4),
        ("tail_op_root", 5),
        ("tail_loc_root", 6),
        ("tail_keep_arg", 7),
        ("outer_keep", 9),
    ] {
        leb_u32(&mut exps, name.len() as u32);
        exps.extend_from_slice(name.as_bytes());
        exps.push(0x00);
        leb_u32(&mut exps, idx);
    }

    let mut code = vec![7];
    // 3: alloc_one
    code.extend_from_slice(&body(&[], &[0xfb, 0x01, 0x00, 0x1a]));
    // 4: read_field
    code.extend_from_slice(&body(&[], &[0x20, 0x00, 0xfb, 0x02, 0x00, 0x00]));
    // 5: tail_op_root (dead struct left on departing operand stack)
    code.extend_from_slice(&body(&[], &[0xfb, 0x01, 0x00, 0x12, 0x00]));
    // 6: tail_loc_root (dead struct stored in departing frame local)
    let mut b6 = vec![1, 1, 0x63, 0x00]; // 1 local of (ref null 0)
    b6.extend_from_slice(&[0xfb, 0x01, 0x00, 0x21, 0x00, 0x12, 0x00, 0x0b]);
    let mut enc6 = Vec::new();
    leb_u32(&mut enc6, b6.len() as u32);
    enc6.extend_from_slice(&b6);
    code.extend_from_slice(&enc6);
    // 7: tail_keep_arg
    code.extend_from_slice(&body(&[], &[0x41, 42, 0xfb, 0x00, 0x00, 0x12, 0x01]));
    // 8: tail_inner
    code.extend_from_slice(&body(&[], &[0x12, 0x02]));
    // 9: outer_keep
    let mut b9 = vec![1, 1, 0x63, 0x00]; // 1 local of (ref null 0)
    b9.extend_from_slice(&[
        0x41, 0xcd, 0x00, // i32.const 77 (signed LEB128: 77 = 0x4d -> [0xcd, 0x00])
        0xfb, 0x00, 0x00, // struct.new 0
        0x21, 0x00, // local.set 0
        0x10, 0x08, // call tail_inner
        0x20, 0x00, // local.get 0
        0xfb, 0x02, 0x00, 0x00, // struct.get 0 0
        0x0b,
    ]);
    let mut enc9 = Vec::new();
    leb_u32(&mut enc9, b9.len() as u32);
    enc9.extend_from_slice(&b9);
    code.extend_from_slice(&enc9);

    let wasm = wasm_mod(&[
        sec(1, &types),
        sec(2, &imports),
        sec(3, &funcs),
        sec(7, &exps),
        sec(10, &code),
    ]);

    let run = |policy: ExecutionPolicy| {
        let mut cfg = Config {
            features: FeatureSet::all_phase3_core(),
            ..Default::default()
        };
        cfg.limits.max_table_elements = 1;
        let eng = Engine::with_execution_policy(cfg, policy).unwrap();
        let m = eng.compile(&wasm).unwrap();
        if policy == ExecutionPolicy::Register {
            for body_idx in 0..7 {
                assert!(
                    get_or_compile_ref(&m, body_idx).is_some(),
                    "body {body_idx} should compile on fast register tier"
                );
            }
        }
        let mut st = Store::new(&eng);
        let alloc_slot = std::sync::Arc::new(std::sync::Mutex::new(None::<crate::Func>));
        let read_slot = std::sync::Arc::new(std::sync::Mutex::new(None::<crate::Func>));
        let alloc_slot_cb = std::sync::Arc::clone(&alloc_slot);
        let alloc_slot_cb2 = std::sync::Arc::clone(&alloc_slot);
        let read_slot_cb = std::sync::Arc::clone(&read_slot);

        let host_collect_and_alloc = st
            .create_host_func_with_caller(crate::FuncType::default(), move |caller, _| {
                let stats = caller.store().collect()?;
                assert_eq!(
                    stats.live, 0,
                    "departing tail-caller struct must be collected"
                );
                let f = alloc_slot_cb.lock().unwrap().unwrap();
                let outcome = caller.store().invoke(f, &[])?;
                assert_eq!(outcome, RunOutcome::Returned(vec![]));
                Ok(vec![])
            })
            .unwrap();
        let host_collect_read_arg = st
            .create_module_host_func(&m, crate::TypeIdx(2), move |caller, args| {
                let stats = caller.store().collect()?;
                assert_eq!(
                    stats.live, 1,
                    "tail-call argument struct must remain rooted"
                );
                // With max_table_elements = 1 and arg rooted, a 2nd allocation must fail.
                let f_alloc = alloc_slot_cb2.lock().unwrap().unwrap();
                let err = caller.store().invoke(f_alloc, &[]).unwrap_err();
                assert_eq!(err.kind, ErrorKind::ResourceLimit);
                let f_read = read_slot_cb.lock().unwrap().unwrap();
                caller.store().invoke(f_read, args)
            })
            .unwrap();
        let host_collect_only = st
            .create_host_func_with_caller(crate::FuncType::default(), |caller, _| {
                let stats = caller.store().collect()?;
                assert_eq!(
                    stats.live, 1,
                    "surviving outer caller struct must remain rooted"
                );
                Ok(vec![])
            })
            .unwrap();

        let mut linker = Linker::new(&eng);
        linker
            .define(
                "env",
                "collect_and_alloc",
                External::Func(host_collect_and_alloc),
            )
            .unwrap();
        linker
            .define(
                "env",
                "collect_read_arg",
                External::Func(host_collect_read_arg),
            )
            .unwrap();
        linker
            .define("env", "collect_only", External::Func(host_collect_only))
            .unwrap();
        let ins = linker.instantiate(&mut st, &m).unwrap();
        let export_fn = |st: &Store, name: &str| match ins.export(st, name).unwrap() {
            External::Func(f) => f,
            _ => panic!(),
        };
        *alloc_slot.lock().unwrap() = Some(export_fn(&st, "alloc_one"));
        *read_slot.lock().unwrap() = Some(export_fn(&st, "read_field"));
        let f_op = export_fn(&st, "tail_op_root");
        let f_loc = export_fn(&st, "tail_loc_root");
        let f_arg = export_fn(&st, "tail_keep_arg");
        let f_outer = export_fn(&st, "outer_keep");

        let r_op = st.invoke(f_op, &[]).unwrap();
        st.collect().unwrap();
        let r_loc = st.invoke(f_loc, &[]).unwrap();
        st.collect().unwrap();
        let r_arg = st.invoke(f_arg, &[]).unwrap();
        st.collect().unwrap();
        let r_outer = st.invoke(f_outer, &[]).unwrap();
        st.collect().unwrap();
        assert_eq!(st.active_labels, 0);
        assert_eq!(st.active_local_slots, 0);
        (r_op, r_loc, r_arg, r_outer)
    };

    let dec = run(ExecutionPolicy::Decoded);
    let reg = run(ExecutionPolicy::Register);
    assert_eq!(dec, reg);
    assert_eq!(dec.0, RunOutcome::Returned(vec![]));
    assert_eq!(dec.1, RunOutcome::Returned(vec![]));
    assert_eq!(dec.2, RunOutcome::Returned(vec![Value::I32(42)]));
    assert_eq!(dec.3, RunOutcome::Returned(vec![Value::I32(77)]));
}

#[test]
fn fast_register_table_grow_and_fill_zero_bail_parity() {
    assert_eq!(std::mem::size_of::<RegOp>(), 12);

    // Types:
    //  0: () -> i32                      (target funcref)
    //  1: (struct (field i32))           (GC struct for anyref table)
    //  2: (externref) -> i32             (externref table grow/fill)
    //  3: () -> i64                      (table64 grow/fill)
    //  4: (i32, i32) -> ()               (table32 fill bounds tester)
    //  5: (i64, i64) -> ()               (table64 fill bounds tester)
    let mut type_sec = vec![6];
    type_sec.extend_from_slice(&[0x60, 0, 1, 0x7f]); // 0
    type_sec.extend_from_slice(&[0x5f, 1, 0x7f, 0]); // 1: struct { i32 }
    type_sec.extend_from_slice(&[0x60, 1, 0x6f, 1, 0x7f]); // 2
    type_sec.extend_from_slice(&[0x60, 0, 1, 0x7e]); // 3
    type_sec.extend_from_slice(&[0x60, 2, 0x7f, 0x7f, 0]); // 4
    type_sec.extend_from_slice(&[0x60, 2, 0x7e, 0x7e, 0]); // 5

    // Functions:
    //  0: helper () -> i32 = 42
    //  1: grow_fill_funcref () -> i32
    //  2: grow_fill_anyref () -> i32
    //  3: grow_fill_externref (externref) -> i32
    //  4: grow_fill_table64 () -> i64
    //  5: fill32_range (dst: i32, len: i32) -> ()
    //  6: fill64_range (dst: i64, len: i64) -> ()
    let func_sec = vec![7, 0, 0, 0, 2, 3, 4, 5];

    // Tables:
    //  0: funcref,   table32, min=1, max=4
    //  1: anyref,    table32, min=1, max=5
    //  2: externref, table32, min=0, max=3
    //  3: funcref,   table64, min=2, max=6 (flags=0x05: mem64/table64 + has_max)
    let tab_sec = vec![
        4, // count
        0x70, 0x01, 1, 4, // t0: funcref [1..4]
        0x6e, 0x01, 1, 5, // t1: anyref [1..5]
        0x6f, 0x01, 0, 3, // t2: externref [0..3]
        0x70, 0x05, 2, 6, // t3: funcref64 [2..6]
    ];

    // Declarative element segment so `ref.func 0` is valid.
    let elem_sec = vec![1, 0x03, 0x00, 1, 0];

    let mut exp_sec = vec![6];
    for (name, idx) in [
        ("funcref_ops", 1u32),
        ("anyref_ops", 2),
        ("externref_ops", 3),
        ("table64_ops", 4),
        ("fill32", 5),
        ("fill64", 6),
    ] {
        leb_u32(&mut exp_sec, name.len() as u32);
        exp_sec.extend_from_slice(name.as_bytes());
        exp_sec.push(0x00);
        leb_u32(&mut exp_sec, idx);
    }

    // func 0: () -> 42
    let f0 = vec![0x41, 42];

    // func 1: grow t0 by 2 with (ref.func 0) -> old=1; grow by 2 (exceeds max=4) -> -1;
    //         fill t0[0..2] with (ref.func 0); fill t0[3..3] (0-len at end) with null;
    //         call_indirect t0[2] (42) + old (1) + oom (-1) + table.size t0 (3) = 45.
    let f1 = vec![
        0xd2, 0, 0x41, 2, 0xfc, 0x0f, 0, // table.grow 0 (ref.func 0, 2) -> 1
        0x21, 0, // local 0 = 1
        0xd0, 0x70, 0x41, 2, 0xfc, 0x0f, 0, // table.grow 0 (null, 2) -> -1 (OOM max=4)
        0x21, 1, // local 1 = -1
        0x41, 0, 0xd2, 0, 0x41, 2, 0xfc, 0x11, 0, // table.fill 0 (dst=0, ref.func 0, len=2)
        0x41, 3, 0xd0, 0x70, 0x41, 0, 0xfc, 0x11, 0, // table.fill 0 (dst=3, null, len=0)
        0x41, 2, 0x11, 0, 0, // call_indirect type 0 table 0 idx 2 -> 42
        0x20, 0, 0x6a, // + 1
        0x20, 1, 0x6a, // + (-1)
        0xfc, 0x10, 0, 0x6a, // + table.size 0 (3)
    ];

    // func 2: anyref table with GcRef (struct 1) and i31!
    //         grow t1 by 2 with struct.new 1 (55) -> old=1;
    //         fill t1[0..2] with ref.i31(19);
    //         read struct field from t1[2] (55) + i31.get_s(t1[1]) (19) + old (1) = 75.
    let f2 = vec![
        0x41, 55, 0xfb, 0x00, 1, // struct.new 1 (55)
        0x41, 2, 0xfc, 0x0f, 1, // table.grow 1 -> 1
        0x21, 0, // local 0 = 1
        0x41, 0, 0x41, 19, 0xfb, 0x1c, 0x41, 2, 0xfc, 0x11, 1, // table.fill 1 (0, i31(19), 2)
        0x41, 2, 0x25, 1, 0xfb, 0x17, 1, 0xfb, 0x02, 1,
        0, // struct.get 1 0 (ref.cast 1 (table.get 1 2)) = 55
        0x41, 1, 0x25, 1, 0xfb, 0x17, 0x6c, 0xfb,
        0x1d, // i31.get_s (ref.cast i31 (table.get 1 1)) = 19
        0x6a, 0x20, 0, 0x6a, // + 1 = 75
    ];

    // func 3: (e: externref) -> i32:
    //         grow t2 by 2 with e -> 0; grow by 2 (exceeds max=3) -> -1;
    //         fill t2[0..1] with null; return (ref.is_null t2[0]) * 10 + (ref.is_null t2[1]) * 100 + old + oom
    let f3 = vec![
        0x20, 0, 0x41, 2, 0xfc, 0x0f, 2, // table.grow 2 (e, 2) -> 0
        0x21, 1, // local 1 = 0
        0x20, 0, 0x41, 2, 0xfc, 0x0f, 2, // table.grow 2 (e, 2) -> -1
        0x21, 2, // local 2 = -1
        0x41, 0, 0xd0, 0x6f, 0x41, 1, 0xfc, 0x11, 2, // table.fill 2 (0, null, 1)
        0x41, 0, 0x25, 2, 0xd1, 0x41, 10, 0x6c, // is_null(t2[0]) * 10 = 10
        0x41, 1, 0x25, 2, 0xd1, 0x41, 100, 0x6c, 0x6a, // + is_null(t2[1]) * 100 = 0
        0x20, 1, 0x6a, 0x20, 2, 0x6a, // + 0 + (-1) = 9
    ];

    // func 4: table64 grow & fill!
    //         grow t3 by 3 with ref.func 0 -> 2i64; grow by 2 (max=6) -> -1i64;
    //         fill t3[0..2] with ref.func 0; fill t3[5..5] (0-len at end) with null;
    //         call_indirect t3[4] (42) as i64 + old (2) + oom (-1) + table.size t3 (5) = 48i64.
    let f4 = vec![
        0xd2, 0, 0x42, 3, 0xfc, 0x0f, 3, // table.grow 3 (ref.func 0, 3i64) -> 2i64
        0x21, 0, // local 0 = 2
        0xd0, 0x70, 0x42, 2, 0xfc, 0x0f, 3, // table.grow 3 (null, 2i64) -> -1i64
        0x21, 1, // local 1 = -1
        0x42, 0, 0xd2, 0, 0x42, 2, 0xfc, 0x11, 3, // table.fill 3 (0i64, ref.func 0, 2i64)
        0x42, 5, 0xd0, 0x70, 0x42, 0, 0xfc, 0x11, 3, // table.fill 3 (5i64, null, 0i64)
        0x42, 4, 0x11, 0, 3,
        0xac, // i64.extend_i32_s(call_indirect type 0 table 3 idx 4) = 42
        0x20, 0, 0x7c, // + 2
        0x20, 1, 0x7c, // + (-1)
        0xfc, 0x10, 3, 0x7c, // + table.size 3 (5) = 48
    ];

    // func 5: fill32(dst: i32, len: i32) -> table.fill 0 (dst, null, len)
    let f5 = vec![0x20, 0, 0xd0, 0x70, 0x20, 1, 0xfc, 0x11, 0];

    // func 6: fill64(dst: i64, len: i64) -> table.fill 3 (dst, null, len)
    let f6 = vec![0x20, 0, 0xd0, 0x70, 0x20, 1, 0xfc, 0x11, 3];

    let mut code_sec = vec![7];
    code_sec.extend_from_slice(&body(&[], &f0));
    code_sec.extend_from_slice(&body(&[(2, 0x7f)], &f1));
    code_sec.extend_from_slice(&body(&[(1, 0x7f)], &f2));
    code_sec.extend_from_slice(&body(&[(2, 0x7f)], &f3));
    code_sec.extend_from_slice(&body(&[(2, 0x7e)], &f4));
    code_sec.extend_from_slice(&body(&[], &f5));
    code_sec.extend_from_slice(&body(&[], &f6));

    let wasm = wasm_mod(&[
        sec(1, &type_sec),
        sec(3, &func_sec),
        sec(4, &tab_sec),
        sec(7, &exp_sec),
        sec(9, &elem_sec),
        sec(10, &code_sec),
    ]);

    let run_case = |policy: ExecutionPolicy, fuel: Option<u64>, max_tab_elems: u64| {
        let mut cfg = Config {
            features: FeatureSet::all_phase3_core(),
            ..Default::default()
        };
        cfg.limits.fuel = fuel;
        cfg.limits.max_table_elements = max_tab_elems;
        let eng = Engine::with_execution_policy(cfg, policy).unwrap();
        let m = eng.compile(&wasm).unwrap();
        if policy == ExecutionPolicy::Register {
            for b in 0..7 {
                assert!(is_admitted(&m, b), "body {b} must be admitted");
                let ff = get_or_compile_ref(&m, b).unwrap();
                assert!(
                    !ff.ops.iter().any(|op| matches!(op, RegOp::Bail { .. })),
                    "table.grow / table.fill body {b} must compile with zero RegOp::Bail"
                );
            }
        }
        let mut st = Store::new(&eng);
        let ins = Linker::new(&eng).instantiate(&mut st, &m).unwrap();
        let ext_val = st.create_extern_ref(1234u32).unwrap();
        let get_fn = |st: &Store, name: &str| match ins.export(st, name).unwrap() {
            External::Func(f) => f,
            _ => panic!(),
        };
        let f_func = get_fn(&st, "funcref_ops");
        let f_any = get_fn(&st, "anyref_ops");
        let f_ext = get_fn(&st, "externref_ops");
        let f_t64 = get_fn(&st, "table64_ops");
        let f_fill32 = get_fn(&st, "fill32");
        let f_fill64 = get_fn(&st, "fill64");

        let norm = |r: crate::Result<RunOutcome>| match r {
            Ok(RunOutcome::Returned(v)) => Ok(v),
            Ok(_) => panic!("unexpected outcome"),
            Err(e) => Err((e.kind, e.trap_code, e.message)),
        };

        let r1 = norm(st.invoke(f_func, &[]));
        let r2 = norm(st.invoke(f_any, &[]));
        let r3 = norm(st.invoke(f_ext, &[ext_val]));
        let r4 = norm(st.invoke(f_t64, &[]));
        // 0-length fill at exact size (valid) vs OOB 0-length & non-zero fills (must trap!)
        let r5_ok0 = norm(st.invoke(f_fill32, &[Value::I32(3), Value::I32(0)]));
        let r5_oob0 = norm(st.invoke(f_fill32, &[Value::I32(4), Value::I32(0)]));
        let r5_oob = norm(st.invoke(f_fill32, &[Value::I32(2), Value::I32(2)]));
        let r6_ok0 = norm(st.invoke(f_fill64, &[Value::I64(5), Value::I64(0)]));
        let r6_oob0 = norm(st.invoke(f_fill64, &[Value::I64(6), Value::I64(0)]));
        let r6_oob = norm(st.invoke(f_fill64, &[Value::I64(4), Value::I64(3)]));
        let r6_huge = norm(st.invoke(f_fill64, &[Value::I64(0), Value::I64(-1)]));
        (
            r1,
            r2,
            r3,
            r4,
            r5_ok0,
            r5_oob0,
            r5_oob,
            r6_ok0,
            r6_oob0,
            r6_oob,
            r6_huge,
            st.current_fuel,
        )
    };

    // Unfueled normal run
    let dec = run_case(ExecutionPolicy::Decoded, None, 1024);
    let reg = run_case(ExecutionPolicy::Register, None, 1024);
    assert_eq!(dec, reg);
    assert_eq!(dec.0, Ok(vec![Value::I32(45)]));
    assert_eq!(dec.1, Ok(vec![Value::I32(75)]));
    assert_eq!(dec.2, Ok(vec![Value::I32(9)]));
    assert_eq!(dec.3, Ok(vec![Value::I64(48)]));
    assert_eq!(dec.4, Ok(vec![]));
    assert!(dec.5.is_err());
    assert!(dec.6.is_err());
    assert_eq!(dec.7, Ok(vec![]));
    assert!(dec.8.is_err());
    assert!(dec.9.is_err());
    assert!(dec.10.is_err());

    // Tight `max_table_elements` limit causes table.grow to return -1 cleanly
    let dec_lim = run_case(ExecutionPolicy::Decoded, None, 2);
    let reg_lim = run_case(ExecutionPolicy::Register, None, 2);
    assert_eq!(dec_lim, reg_lim);

    // Exact source-level fuel sweep parity across all instructions & traps!
    for fuel in [0u64, 1, 2, 3, 5, 8, 13, 21, 34, 55, 89, 144] {
        assert_eq!(
            run_case(ExecutionPolicy::Decoded, Some(fuel), 1024),
            run_case(ExecutionPolicy::Register, Some(fuel), 1024),
            "table.grow/table.fill fuel parity mismatch at fuel={fuel}"
        );
    }
}

/// Finding 5 regression: a 32-bit table with no declared maximum MUST enforce the Wasm `u32::MAX`
/// upper bound BEFORE attempting reservation in BOTH `Decoded` and `Register` tiers.
#[test]
fn table32_grow_enforces_u32_max_bound_in_decoded_and_register() {
    let mut wasm = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    let sec = |out: &mut Vec<u8>, id: u8, payload: &[u8]| {
        out.push(id);
        let mut n = payload.len();
        loop {
            let mut b = (n & 0x7f) as u8;
            n >>= 7;
            if n != 0 {
                b |= 0x80;
            }
            out.push(b);
            if n == 0 {
                break;
            }
        }
        out.extend_from_slice(payload);
    };
    // Type 0: (i32) -> i32, Type 1: () -> i32
    sec(&mut wasm, 1, &[2, 0x60, 1, 0x7f, 1, 0x7f, 0x60, 0, 1, 0x7f]);
    // Func 0: grow, Func 1: size
    sec(&mut wasm, 3, &[2, 0, 1]);
    // Table 0: funcref, table32 (flags=0x00), min=2, max=None (unbounded!)
    sec(&mut wasm, 4, &[1, 0x70, 0x00, 2]);
    // Exports: "grow" -> func 0, "size" -> func 1
    let mut exps = vec![2];
    exps.push(4);
    exps.extend_from_slice(b"grow");
    exps.extend_from_slice(&[0x00, 0]);
    exps.push(4);
    exps.extend_from_slice(b"size");
    exps.extend_from_slice(&[0x00, 1]);
    sec(&mut wasm, 7, &exps);
    // Code:
    //   f0: ref.null func; local.get 0; table.grow 0; end
    //   f1: table.size 0; end
    let f0 = [0x00, 0xd0, 0x70, 0x20, 0x00, 0xfc, 0x0f, 0x00, 0x0b];
    let f1 = [0x00, 0xfc, 0x10, 0x00, 0x0b];
    let mut code = vec![2];
    code.push(f0.len() as u8);
    code.extend_from_slice(&f0);
    code.push(f1.len() as u8);
    code.extend_from_slice(&f1);
    sec(&mut wasm, 10, &code);

    for policy in [ExecutionPolicy::Decoded, ExecutionPolicy::Register] {
        let mut cfg = Config {
            features: FeatureSet::all_phase3_core(),
            ..Default::default()
        };
        // Raise host limits above `u32::MAX` so ONLY the table32 `u32::MAX` spec cap blocks growth!
        cfg.limits.max_table_elements = u64::MAX;
        cfg.limits.max_store_table_elements = u64::MAX;
        let eng = Engine::with_execution_policy(cfg, policy).unwrap();
        let m = eng.compile(&wasm).unwrap();
        if policy == ExecutionPolicy::Register {
            for b in 0..2 {
                assert!(is_admitted(&m, b), "body {b} must be admitted");
                let ff = get_or_compile_ref(&m, b).unwrap();
                assert!(
                    !ff.ops.iter().any(|op| matches!(op, RegOp::Bail { .. })),
                    "table32 grow/size body {b} must not bail"
                );
            }
        }
        let mut st = Store::new(&eng);
        let ins = Linker::new(&eng).instantiate(&mut st, &m).unwrap();
        let f_grow = match ins.export(&st, "grow").unwrap() {
            External::Func(f) => f,
            _ => panic!(),
        };
        let f_size = match ins.export(&st, "size").unwrap() {
            External::Func(f) => f,
            _ => panic!(),
        };

        // Initial size is 2.
        assert_eq!(
            st.invoke(f_size, &[]).unwrap(),
            RunOutcome::Returned(vec![Value::I32(2)])
        );
        let initial_cap = st.tabs[0].values.capacity();

        // Growing by `u32::MAX` (2 + 4_294_967_295 = 4_294_967_297 > u32::MAX) MUST return -1!
        assert_eq!(
            st.invoke(f_grow, &[Value::I32(u32::MAX as i32)]).unwrap(),
            RunOutcome::Returned(vec![Value::I32(-1)]),
            "table32 grow by u32::MAX must fail under {policy:?}"
        );
        // Growing by `u32::MAX - 1` (2 + 4_294_967_294 = 2^32) MUST also return -1 without wrapping!
        assert_eq!(
            st.invoke(f_grow, &[Value::I32((u32::MAX - 1) as i32)])
                .unwrap(),
            RunOutcome::Returned(vec![Value::I32(-1)]),
            "table32 grow to 2^32 must fail under {policy:?}"
        );
        assert_eq!(
            st.invoke(f_size, &[]).unwrap(),
            RunOutcome::Returned(vec![Value::I32(2)])
        );
        assert_eq!(
            st.tabs[0].values.capacity(),
            initial_cap,
            "rejected table32 growth must not attempt host allocation"
        );

        // Small valid grow succeeds (2 -> 5), then growing by `u32::MAX - 4` (5 + u32::MAX - 4 = 2^32) fails!
        assert_eq!(
            st.invoke(f_grow, &[Value::I32(3)]).unwrap(),
            RunOutcome::Returned(vec![Value::I32(2)])
        );
        assert_eq!(
            st.invoke(f_size, &[]).unwrap(),
            RunOutcome::Returned(vec![Value::I32(5)])
        );
        assert_eq!(
            st.invoke(f_grow, &[Value::I32((u32::MAX - 4) as i32)])
                .unwrap(),
            RunOutcome::Returned(vec![Value::I32(-1)]),
            "table32 grow past u32::MAX from size 5 must fail under {policy:?}"
        );
        assert_eq!(
            st.invoke(f_size, &[]).unwrap(),
            RunOutcome::Returned(vec![Value::I32(5)])
        );
    }
}
