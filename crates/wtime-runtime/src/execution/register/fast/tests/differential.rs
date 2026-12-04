use super::*;

#[test]
fn fast_register_deterministic_differential_fuzzer() {
    // Fixed-seed deterministic PRNG generating 80 valid random Wasm modules mixing:
    // scalar + v128 locals, nested block/if/else/loop/br/br_if/br_table with multivalue
    // (i32, v128, i64) results, memory loads/stores/copy/fill, SIMD + relaxed SIMD,
    // wide-arithmetic, direct calls, call_indirect, return_call, select, and traps.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
        fn pick(&mut self, n: usize) -> usize {
            (self.next() as usize) % n
        }
    }
    fn push_sleb(out: &mut Vec<u8>, mut v: i32) {
        loop {
            let b = (v & 0x7f) as u8;
            v >>= 7;
            if (v == 0 && (b & 0x40) == 0) || (v == -1 && (b & 0x40) != 0) {
                out.push(b);
                break;
            }
            out.push(b | 0x80);
        }
    }
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut features = FeatureSet::all_phase3_core();
    features.tail_call = true;
    features.relaxed_simd = true;
    features.wide_arithmetic = true;

    for seed_idx in 0..80usize {
        // Fixed module shape with random instruction sequences:
        // - type 0: (i32, i64) -> (i32)
        // - type 1: (i32, v128) -> (v128, i32)
        // - type 2: (i32) -> (i32)
        // - import 0: env::host_mix (i32) -> (i32)
        // - f1 (type 1): helper(a: i32, v: v128) -> (v128, i32)
        // - f2 (type 1): tail_helper(k: i32, v: v128) -> (v128, i32)
        // - f3 (type 0): main(x: i32, y: i64) -> i32  [locals: 2:i32, 3:i64, 4:v128, 5:v128, 6:f64]
        let types = vec![
            3, 0x60, 2, 0x7f, 0x7e, 1, 0x7f, // 0
            0x60, 2, 0x7f, 0x7b, 2, 0x7b, 0x7f, // 1
            0x60, 1, 0x7f, 1, 0x7f, // 2
        ];
        let mut imps = vec![1];
        for s in ["env", "host_mix"] {
            leb_u32(&mut imps, s.len() as u32);
            imps.extend_from_slice(s.as_bytes());
        }
        imps.extend_from_slice(&[0x00, 2]);
        let funcs = vec![3, 1, 1, 0];
        let tbl = vec![1, 0x70, 0x00, 2];
        let elem = vec![1, 0x00, 0x41, 0x00, 0x0b, 2, 1, 2];
        let mem = vec![1, 0x01, 2, 4];
        let mut globals = vec![2, 0x7f, 0x01, 0x41, 7, 0x0b, 0x7b, 0x01, 0xfd, 0x0c];
        for _ in 0..16 {
            globals.push(rng.next() as u8);
        }
        globals.push(0x0b);
        let mut exps = vec![2];
        for (name, kind, idx) in [("memory", 2u8, 0u32), ("main", 0, 3)] {
            leb_u32(&mut exps, name.len() as u32);
            exps.extend_from_slice(name.as_bytes());
            exps.push(kind);
            leb_u32(&mut exps, idx);
        }

        // f1: helper(a, v) -> (v op splat(a), a ^ lane0)
        let mut f1 = Vec::new();
        f1.extend_from_slice(&[0x20, 1, 0x20, 0, 0xfd, 0x11]); // v, splat(a)
        let vop = [0xfdae_u16, 0xfdb1, 0xfdb5, 0xfd4e, 0xfd50, 0xfd51][rng.pick(6)];
        f1.push(0xfd);
        leb_u32(&mut f1, u32::from(vop - 0xfd00));
        f1.extend_from_slice(&[0x22, 1, 0x20, 0, 0x20, 1, 0xfd, 0x1b, 0, 0x73]);

        // f2: tail_helper(k, v) -> if (k & 3) == 0 { return (v, k) } else { return_call f1(k - 1, v) }
        let mut f2 = Vec::new();
        f2.extend_from_slice(&[
            0x20, 0, 0x41, 3, 0x71, 0x45, 0x04, 0x40, 0x20, 1, 0x20, 0, 0x0f, 0x0b, 0x20, 0, 0x41,
            1, 0x6b, 0x20, 1, 0x12, 1,
        ]);

        // f3: main(x:0, y:1; locals: i32:2, i64:3, v128:4, v128:5, f64:6) -> i32
        let mut f3 = Vec::new();
        // Seed v128 locals 4 & 5 from params
        f3.extend_from_slice(&[0x20, 0, 0xfd, 0x11, 0x21, 4]);
        f3.extend_from_slice(&[0x20, 1, 0xfd, 0x12, 0x21, 5]);
        f3.extend_from_slice(&[0x20, 0, 0x21, 2, 0x20, 1, 0x21, 3]);
        f3.extend_from_slice(&[0x20, 0, 0xb7, 0x21, 6]);

        // Emit 14..24 random well-typed operations
        let steps = 14 + rng.pick(11);
        for _ in 0..steps {
            match rng.pick(15) {
                0 => {
                    // i32 ALU (including occasional div/rem that might trap if rhs==0)
                    f3.extend_from_slice(&[0x20, 2, 0x20, 0]);
                    let op = [
                        0x6a, 0x6b, 0x6c, 0x71, 0x72, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x6d,
                        0x70,
                    ][rng.pick(13)];
                    f3.push(op);
                    f3.extend_from_slice(&[0x21, 2]);
                }
                1 => {
                    // i64 wide-arithmetic (add128/sub128/mul_wide_s/mul_wide_u)
                    match rng.pick(4) {
                        0 | 1 => {
                            f3.extend_from_slice(&[0x20, 3, 0x20, 1, 0x20, 1, 0x20, 3]);
                            f3.extend_from_slice(&[
                                0xfc,
                                if rng.pick(2) == 0 { 0x13 } else { 0x14 },
                            ]);
                            f3.extend_from_slice(&[0x85, 0x21, 3]);
                        }
                        k => {
                            f3.extend_from_slice(&[0x20, 3, 0x20, 1, 0xfc, (0x15 + (k - 2)) as u8]);
                            f3.extend_from_slice(&[0x85, 0x21, 3]);
                        }
                    }
                }
                2 => {
                    // v128 binary / relaxed op into local 4 or 5
                    f3.extend_from_slice(&[0x20, 4, 0x20, 5]);
                    let ops = [
                        0xfd0eu16, 0xfd4e, 0xfd4f, 0xfd50, 0xfd51, 0xfd6e, 0xfd70, 0xfd82, 0xfdae,
                        0xfdb1, 0xfdb5, 0xfdce, 0xfde4, 0xfdf0, 0xfa00, 0xfa11, 0xfa12,
                    ];
                    let op = ops[rng.pick(ops.len())];
                    let sub = if op >= 0xfd00 {
                        u32::from(op - 0xfd00)
                    } else {
                        u32::from(op - 0xfa00 + 0x100)
                    };
                    f3.push(0xfd);
                    leb_u32(&mut f3, sub);
                    f3.extend_from_slice(&[0x21, if rng.pick(2) == 0 { 4 } else { 5 }]);
                }
                3 => {
                    // v128 ternary (bitselect / relaxed_madd / relaxed_dot_add)
                    f3.extend_from_slice(&[0x20, 4, 0x20, 5, 0x23, 1]);
                    let op = [0xfd52u16, 0xfa05, 0xfa07, 0xfa0a, 0xfa13][rng.pick(5)];
                    let sub = if op >= 0xfd00 {
                        u32::from(op - 0xfd00)
                    } else {
                        u32::from(op - 0xfa00 + 0x100)
                    };
                    f3.push(0xfd);
                    leb_u32(&mut f3, sub);
                    f3.extend_from_slice(&[0x21, 4]);
                }
                4 => {
                    // v128 shuffle with random 32-entry lane mask
                    f3.extend_from_slice(&[0x20, 4, 0x20, 5, 0xfd, 0x0d]);
                    for _ in 0..16 {
                        f3.push((rng.next() & 31) as u8);
                    }
                    f3.extend_from_slice(&[0x21, 5]);
                }
                5 => {
                    // v128.store + v128.load at bounded (or occasionally cross-page/OOB!) address
                    let base = if rng.pick(12) == 0 {
                        65530 // cross-page!
                    } else {
                        (rng.pick(64) * 16) as i32
                    };
                    f3.push(0x41);
                    push_sleb(&mut f3, base);
                    f3.extend_from_slice(&[0x20, 4, 0xfd, 0x0b, 0, 0]);
                    f3.push(0x41);
                    push_sleb(&mut f3, base);
                    f3.extend_from_slice(&[0xfd, 0x00, 0, 0, 0x21, 5]);
                }
                6 => {
                    // v128.load32_lane + v128.store32_lane
                    let off = (rng.pick(32) * 4) as i32;
                    let lane = rng.pick(4) as u8;
                    f3.push(0x41);
                    push_sleb(&mut f3, off);
                    f3.extend_from_slice(&[0x20, 4, 0xfd, 0x5a, 0, 0, lane]);
                    f3.push(0x41);
                    push_sleb(&mut f3, off);
                    f3.extend_from_slice(&[0x20, 5, 0xfd, 0x56, 0, 0, lane, 0x21, 5]);
                }
                7 => {
                    // Multivalue if/else producing (v128, i32) with mixed stack prefix!
                    f3.extend_from_slice(&[0x20, 2, 0x20, 4, 0x20, 2, 0x41, 1, 0x71]);
                    f3.extend_from_slice(&[0x04, 1]); // if (i32, v128)->(v128, i32)
                    f3.extend_from_slice(&[0x10, 1]); // direct call helper
                    f3.push(0x05);
                    f3.extend_from_slice(&[0x41, (rng.pick(2)) as u8, 0x11, 1, 0]); // call_indirect helper or tail_helper
                    f3.push(0x0b);
                    f3.extend_from_slice(&[0x21, 2, 0x21, 4]);
                }
                8 => {
                    // Counted loop mutating local 4 (v128) via global 0 trip counter
                    let trips = (1 + rng.pick(4)) as i32;
                    f3.push(0x41);
                    push_sleb(&mut f3, trips);
                    f3.extend_from_slice(&[
                        0x24, 0, // global 0 = trips
                        0x03, 0x40, 0x20, 4, 0x20, 5, 0xfd, 0xae, 0x01, 0x21, 4, 0x23, 0, 0x41, 1,
                        0x6b, 0x24, 0, 0x23, 0, 0x0d, 0, 0x0b,
                    ]);
                }
                9 => {
                    // br_table over 3 nested blocks returning v128!
                    f3.extend_from_slice(&[
                        0x02, 0x7b, 0x02, 0x7b, 0x02, 0x7b, 0x20, 4, 0x20, 2, 0x41, 3, 0x71, 0x0e,
                        2, 0, 1, 2, 0x0b, 0x20, 5, 0xfd, 0x51, 0x0b, 0x23, 1, 0xfd, 0x50, 0x0b,
                        0x21, 4,
                    ]);
                }
                10 => {
                    // select on v128 & i32 + global v128 update
                    f3.extend_from_slice(&[
                        0x20, 4, 0x20, 5, 0x20, 2, 0x41, 2, 0x71, 0x1b, 0x22, 4, 0x24, 1,
                    ]);
                }
                11 => {
                    // scalar memory load/store + memory.fill / memory.copy
                    let off = (rng.pick(32) * 4) as i32;
                    f3.push(0x41);
                    push_sleb(&mut f3, off);
                    f3.extend_from_slice(&[0x20, 2, 0x36, 2, 0]);
                    f3.push(0x41);
                    push_sleb(&mut f3, off + 64);
                    f3.push(0x41);
                    push_sleb(&mut f3, off);
                    f3.extend_from_slice(&[0x41, 8, 0xfc, 0x0a, 0, 0]);
                    f3.push(0x41);
                    push_sleb(&mut f3, off + 64);
                    f3.extend_from_slice(&[0x28, 2, 0, 0x20, 2, 0x73, 0x21, 2]);
                }
                12 => {
                    // Host call bail with live v128 on stack AND in locals!
                    f3.extend_from_slice(&[
                        0x20, 4, // live v128 on stack across host call!
                        0x20, 2, 0x10, 0, // call host_mix(l2) -> bail & resume!
                        0x21, 2, // l2 = res
                        0x21, 5, // l5 = live v128 from stack!
                    ]);
                }
                13 => {
                    // f64 arithmetic + compare
                    f3.extend_from_slice(&[
                        0x20, 6, 0x20, 3, 0xb9, 0xa0, 0x22, 6, 0x44, 0, 0, 0, 0, 0, 0, 0xf0, 0x3f,
                        0x63, 0x20, 2, 0x6a, 0x21, 2,
                    ]);
                }
                _ => {
                    // v128 unary + extract_lane -> mix into l2
                    f3.extend_from_slice(&[
                        0x20,
                        4,
                        0xfd,
                        0x4d,
                        0x22,
                        4,
                        0xfd,
                        0x1b,
                        (rng.pick(4)) as u8,
                        0x20,
                        2,
                        0x73,
                        0x21,
                        2,
                    ]);
                }
            }
        }
        // Final return: l2 ^ wrap(l3) ^ lane0(v4) ^ lane3(v5)
        f3.extend_from_slice(&[
            0x20, 2, 0x20, 3, 0xa7, 0x73, 0x20, 4, 0xfd, 0x1b, 0, 0x73, 0x20, 5, 0xfd, 0x1b, 3,
            0x73,
        ]);

        let mut code = vec![3];
        code.extend_from_slice(&body(&[], &f1));
        code.extend_from_slice(&body(&[], &f2));
        code.extend_from_slice(&body(&[(1, 0x7f), (1, 0x7e), (2, 0x7b), (1, 0x7c)], &f3));

        let wasm = wasm_mod(&[
            sec(1, &types),
            sec(2, &imps),
            sec(3, &funcs),
            sec(4, &tbl),
            sec(5, &mem),
            sec(6, &globals),
            sec(7, &exps),
            sec(9, &elem),
            sec(10, &code),
        ]);

        let x_in = rng.next() as i32;
        let y_in = rng.next() as i64;
        for fuel in [None, Some(1), Some(12), Some(45)] {
            let mut res = Vec::new();
            for policy in [ExecutionPolicy::Decoded, ExecutionPolicy::Register] {
                let mut cfg = Config {
                    features,
                    ..Config::default()
                };
                cfg.limits.fuel = fuel;
                let engine = Engine::with_execution_policy(cfg, policy).unwrap();
                let module = engine.compile(&wasm).unwrap();
                if policy == ExecutionPolicy::Register {
                    for bi in 0..3 {
                        assert!(is_admitted(&module, bi), "fuzz seed {seed_idx} body {bi}");
                    }
                }
                let mut store = Store::new(&engine);
                let mut linker = Linker::new(&engine);
                let hf = store
                    .create_host_func(
                        crate::FuncType {
                            params: vec![ValType::I32],
                            results: vec![ValType::I32],
                        },
                        |args| {
                            let Value::I32(v) = args[0] else { panic!() };
                            Ok(vec![Value::I32(v.wrapping_mul(17).wrapping_add(3))])
                        },
                    )
                    .unwrap();
                linker
                    .define("env", "host_mix", External::Func(hf))
                    .unwrap();
                let inst = linker.instantiate(&mut store, &module).unwrap();
                let External::Func(fm) = inst.export(&store, "main").unwrap() else {
                    panic!()
                };
                let External::Memory(mm) = inst.export(&store, "memory").unwrap() else {
                    panic!()
                };
                let out = store.invoke(fm, &[Value::I32(x_in), Value::I64(y_in)]);
                assert_eq!(store.active_local_slots, 0);
                let mem_snap = store.read_memory(mm, 0, 256).unwrap();
                let mem_cross = store.read_memory(mm, 65520, 32).unwrap();
                res.push((
                    out.map_err(|e| (e.kind, e.trap_code, e.message)),
                    store.current_fuel,
                    mem_snap,
                    mem_cross,
                ));
            }
            assert_eq!(
                res[0], res[1],
                "differential fuzz mismatch on seed {seed_idx} (fuel={fuel:?})"
            );
        }
    }
}

#[test]
fn fast_register_hardened_features_differential_fuzzer() {
    // Fixed-seed deterministic differential fuzzer over exception handling (`try_table`,
    // `throw`, `catch`, `catch_all`), multi-memory (mem0 32-bit, mem1 32-bit, mem2 64-bit),
    // passive `memory.init` / `data.drop`, tail calls (`return_call` / `return_call_indirect`),
    // bulk table ops (`table.size`, `table.init`, `elem.drop`, `table.copy`, `table.grow`,
    // `table.fill`), and large-slot (> 4,096 locals) functions against `Decoded`.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
        fn pick(&mut self, n: usize) -> usize {
            (self.next() as usize) % n
        }
    }
    fn push_sleb(out: &mut Vec<u8>, mut v: i32) {
        loop {
            let b = (v & 0x7f) as u8;
            v >>= 7;
            if (v == 0 && (b & 0x40) == 0) || (v == -1 && (b & 0x40) != 0) {
                out.push(b);
                break;
            }
            out.push(b | 0x80);
        }
    }
    let mut features = FeatureSet::all_phase3_core();
    features.tail_call = true;
    features.multi_memory = true;
    features.memory64 = true;
    features.exception_handling = true;

    // 1. Verify large-slot (> 4,096 locals) admission + exact `max_local_slots` enforcement!
    {
        let types = vec![1, 0x60, 1, 0x7f, 1, 0x7f];
        let funcs = vec![1, 0];
        let mut exps = vec![1];
        leb_u32(&mut exps, 4);
        exps.extend_from_slice(b"bigf");
        exps.extend_from_slice(&[0x00, 0]);
        // 5,000 i32 locals + optional recursive call:
        //   if p0 > 0 { return bigf(p0 - 1) + 1 } else { local[4999] = 18; return local[4999] * 3 }
        let mut bf = Vec::new();
        bf.extend_from_slice(&[
            0x20, 0, 0x41, 0, 0x4a, 0x04, 0x40, // if p0 > 0
            0x20, 0, 0x41, 1, 0x6b, 0x10, 0, 0x41, 1, 0x6a, 0x0f, // return bigf(p0 - 1) + 1
            0x0b, // end if
            0x41, 18, 0x22,
        ]);
        leb_u32(&mut bf, 4999);
        bf.extend_from_slice(&[0x41, 3, 0x6c]);
        let mut code = vec![1];
        code.extend_from_slice(&body(&[(5000, 0x7f)], &bf));
        let big_wasm = wasm_mod(&[
            sec(1, &types),
            sec(3, &funcs),
            sec(7, &exps),
            sec(10, &code),
        ]);
        // Call with depth=0 (5,001 slots -> succeeds) and depth=1 under max_total_locals=8000 (10,002 slots -> traps!).
        for (depth, max_slots_opt) in [(0i32, None), (1i32, Some(8_000usize))] {
            let mut outs = Vec::new();
            for policy in [ExecutionPolicy::Decoded, ExecutionPolicy::Register] {
                let mut cfg = Config {
                    features,
                    ..Config::default()
                };
                if let Some(lim) = max_slots_opt {
                    cfg.limits.max_locals = 6_000;
                    cfg.limits.max_total_locals = lim;
                }
                let engine = Engine::with_execution_policy(cfg, policy).unwrap();
                let module = engine.compile(&big_wasm).unwrap();
                if policy == ExecutionPolicy::Register && max_slots_opt.is_none() {
                    assert!(
                        is_admitted(&module, 0),
                        "5,000-local function must be admitted by raised MAX_FN_SLOTS"
                    );
                }
                let mut store = Store::new(&engine);
                let inst = Linker::new(&engine)
                    .instantiate(&mut store, &module)
                    .unwrap();
                let External::Func(f) = inst.export(&store, "bigf").unwrap() else {
                    panic!()
                };
                let r = store.invoke(f, &[Value::I32(depth)]);
                assert_eq!(store.active_local_slots, 0);
                outs.push(r.map_err(|e| (e.kind, e.trap_code, e.message)));
            }
            assert_eq!(outs[0], outs[1], "bigf mismatch (limit={max_slots_opt:?})");
            if max_slots_opt.is_none() {
                assert_eq!(
                    outs[0],
                    Ok(crate::RunOutcome::Returned(vec![Value::I32(54)]))
                );
            } else {
                assert!(outs[0].is_err());
            }
        }
    }

    // 2. Deterministic 60-seed differential fuzzing over EH, multi-memory+mem64, passive data,
    //    tail calls, and bulk table ops.
    let mut rng = Rng(0x243f_6a88_85a3_08d3);
    for seed_idx in 0..60usize {
        // Types:
        //   0: (i32) -> (i32)
        //   1: (i32) -> ()        (tag 0 payload: i32)
        //   2: (i32, i32) -> (i32)
        let types = vec![
            3, 0x60, 1, 0x7f, 1, 0x7f, // 0
            0x60, 1, 0x7f, 0, // 1 (tag 0)
            0x60, 2, 0x7f, 0x7f, 1, 0x7f, // 2
        ];
        let funcs = vec![6, 0, 0, 2, 0, 0, 0];
        // Tables: t0 funcref min=4 max=8, t1 funcref min=4 max=8
        let tbls = vec![2, 0x70, 0x01, 4, 8, 0x70, 0x01, 4, 8];
        // Memories: m0 (32-bit, min=1, max=2), m1 (32-bit, min=1, max=2), m2 (64-bit, min=1, max=2)
        let mems = vec![3, 0x01, 1, 2, 0x01, 1, 2, 0x05, 1, 2];
        // Tag 0: type 1 (i32)
        let tags = vec![1, 0x00, 1];
        let mut exps = vec![5];
        for (name, kind, idx) in [
            ("main", 0u8, 3u32),
            ("bulk_fast", 0, 4),
            ("m0", 2, 0),
            ("m1", 2, 1),
            ("m2", 2, 2),
        ] {
            leb_u32(&mut exps, name.len() as u32);
            exps.extend_from_slice(name.as_bytes());
            exps.push(kind);
            leb_u32(&mut exps, idx);
        }
        // Elem 0 (active on t0 @ 0): [f0, f5], Elem 1 (passive funcref): [f5, f0, f0, f5]
        // (Both f0 and f5 are non-recursive leaves so arbitrary table.init/copy/call_indirect never cycle!)
        let elems = vec![
            2, 0x00, 0x41, 0x00, 0x0b, 2, 0, 5, // active elem 0
            0x01, 0x00, 4, 5, 0, 0, 5, // passive elem 1
        ];
        let data_count = vec![1];
        // Passive data seg 0: 32 deterministic bytes
        let mut data_sec = vec![1, 0x01, 32];
        for _ in 0..32 {
            data_sec.push(rng.next() as u8);
        }

        // f0(x): if (x & 7) == 5 { throw 0 (x ^ 0x55) } else { return x * 3 + 1 }
        let f0 = vec![
            0x20, 0, 0x41, 7, 0x71, 0x41, 5, 0x46, 0x04, 0x40, 0x20, 0, 0x41, 0xd5, 0x00, 0x08, 0,
            0x0b, 0x20, 0, 0x41, 3, 0x6c, 0x41, 1, 0x6a,
        ];
        // f5(x): pure non-recursive leaf returning (x ^ 0x2a) + 5
        let f5 = vec![0x20, 0, 0x41, 0x2a, 0x73, 0x41, 5, 0x6a];
        // f1(x): return_call f2(x, 3)
        let f1 = vec![0x20, 0, 0x41, 3, 0x12, 2];
        // f2(x, k): if k == 0 { return_call_indirect t0 type 0 (x, slot = x & 1) }
        //           else { return_call f2(x + k, k - 1) }
        let f2 = vec![
            0x20, 1, 0x45, 0x04, 0x40, 0x20, 0, 0x20, 0, 0x41, 1, 0x71, 0x13, 0, 0, 0x0b, 0x20, 0,
            0x20, 1, 0x6a, 0x20, 1, 0x41, 1, 0x6b, 0x12, 2,
        ];

        // f4(x): 100% natively admitted fast-register function exercising memory.init, data.drop,
        //        multi-memory copy/fill/mem64, table.size, table.init, elem.drop, table.copy!
        let mut f4 = Vec::new();
        for _ in 0..(6 + rng.pick(5)) {
            match rng.pick(7) {
                0 => {
                    let mi = rng.pick(3) as u8;
                    let dst = (rng.pick(16) * 8) as i32;
                    let src = rng.pick(20) as i32;
                    let len = rng.pick(12) as i32;
                    if mi == 2 {
                        f4.push(0x42);
                        push_sleb(&mut f4, dst);
                    } else {
                        f4.push(0x41);
                        push_sleb(&mut f4, dst);
                    }
                    f4.push(0x41);
                    push_sleb(&mut f4, src);
                    f4.push(0x41);
                    push_sleb(&mut f4, len);
                    f4.extend_from_slice(&[0xfc, 0x08, 0, mi]);
                }
                1 => {
                    let dm = rng.pick(2) as u8;
                    let sm = 1 - dm;
                    let dst = (rng.pick(16) * 4) as i32;
                    let src = (rng.pick(16) * 4) as i32;
                    f4.push(0x41);
                    push_sleb(&mut f4, dst);
                    f4.push(0x41);
                    push_sleb(&mut f4, src);
                    f4.extend_from_slice(&[0x41, 8, 0xfc, 0x0a, dm, sm]);
                    f4.push(0x41);
                    push_sleb(&mut f4, dst);
                    f4.extend_from_slice(&[0x28, 0x42, dm, 0, 0x20, 0, 0x73, 0x21, 0]);
                }
                2 => {
                    let dst = (rng.pick(16) * 8) as i32;
                    f4.push(0x42);
                    push_sleb(&mut f4, dst);
                    f4.extend_from_slice(&[0x20, 0, 0x42, 8, 0xfc, 0x0b, 2]);
                    f4.push(0x42);
                    push_sleb(&mut f4, dst);
                    f4.extend_from_slice(&[0x28, 0x42, 2, 0, 0x20, 0, 0x6a, 0x21, 0]);
                }
                3 => {
                    if rng.pick(4) == 0 {
                        f4.extend_from_slice(&[0xfc, 0x09, 0]);
                    }
                }
                4 => {
                    f4.extend_from_slice(&[
                        0xfc, 0x10, 0, 0xfc, 0x10, 1, 0x6a, 0x20, 0, 0x6a, 0x21, 0,
                    ]);
                }
                5 => {
                    let ti = rng.pick(2) as u8;
                    let dst = rng.pick(3) as i32;
                    let src = rng.pick(2) as i32;
                    let len = rng.pick(3) as i32;
                    f4.push(0x41);
                    push_sleb(&mut f4, dst);
                    f4.push(0x41);
                    push_sleb(&mut f4, src);
                    f4.push(0x41);
                    push_sleb(&mut f4, len);
                    f4.extend_from_slice(&[0xfc, 0x0c, 1, ti]);
                }
                _ => {
                    let dt = rng.pick(2) as u8;
                    let st = rng.pick(2) as u8;
                    let dst = rng.pick(3) as i32;
                    let src = rng.pick(3) as i32;
                    let len = rng.pick(3) as i32;
                    f4.push(0x41);
                    push_sleb(&mut f4, dst);
                    f4.push(0x41);
                    push_sleb(&mut f4, src);
                    f4.push(0x41);
                    push_sleb(&mut f4, len);
                    f4.extend_from_slice(&[0xfc, 0x0e, dt, st]);
                    if rng.pick(5) == 0 {
                        f4.extend_from_slice(&[0xfc, 0x0d, 1]);
                    }
                }
            }
        }
        f4.extend_from_slice(&[0x20, 0]);

        // f3(x): mixes calls into fast f4, table.grow/fill, and try_table catch/catch_all across
        //        fast tail-call chains (f1 -> return_call f2 -> return_call_indirect f0 -> throw 0)!
        let mut f3 = Vec::new();
        let steps = 8 + rng.pick(6);
        for _ in 0..steps {
            match rng.pick(4) {
                0 => {
                    // Call natively-admitted bulk_fast (f4)
                    f3.extend_from_slice(&[0x20, 0, 0x10, 4, 0x21, 0]);
                }
                1 => {
                    // table.grow t1 (ref.null func, 1) + table.fill t1 (dst=0, ref.func 0, len=2)
                    f3.extend_from_slice(&[
                        0xd0, 0x70, 0x41, 1, 0xfc, 0x0f, 1, 0x20, 0, 0x6a, 0x21, 0, 0x41, 0, 0xd2,
                        0, 0x41, 2, 0xfc, 0x11, 1,
                    ]);
                }
                2 => {
                    // try_table catching tag 0 from f0 or f1 (which tail-calls f2 -> call_indirect!)
                    let target_fn = rng.pick(2) as u8;
                    f3.extend_from_slice(&[
                        0x02, 0x7f, // block (result i32)
                        0x1f, 0x7f, 1, 0x00, 0,
                        0, // try_table (result i32) (catch tag=0 label=0)
                        0x20, 0, 0x10, target_fn, // call f0 or f1 (may throw!)
                        0x0b,      // end try_table
                        0x0b,      // end block
                        0x21, 0,
                    ]);
                }
                _ => {
                    // Direct call_indirect through t0 or t1 inside try_table catch_all
                    let ti = rng.pick(2) as u8;
                    let slot = rng.pick(2) as u8;
                    f3.extend_from_slice(&[
                        0x02, 0x40, // block ()
                        0x1f, 0x40, 1, 0x02, 0, // try_table () (catch_all label=0)
                        0x20, 0, 0x41, slot, 0x11, 0, ti, // call_indirect type 0 table ti
                        0x21, 0, 0x0b, // end try_table
                        0x0b, // end block
                    ]);
                }
            }
        }
        f3.extend_from_slice(&[0x20, 0]);

        let mut code = vec![6];
        code.extend_from_slice(&body(&[], &f0));
        code.extend_from_slice(&body(&[], &f1));
        code.extend_from_slice(&body(&[], &f2));
        code.extend_from_slice(&body(&[], &f3));
        code.extend_from_slice(&body(&[], &f4));
        code.extend_from_slice(&body(&[], &f5));

        let wasm = wasm_mod(&[
            sec(1, &types),
            sec(3, &funcs),
            sec(4, &tbls),
            sec(5, &mems),
            sec(13, &tags),
            sec(7, &exps),
            sec(9, &elems),
            sec(12, &data_count),
            sec(10, &code),
            sec(11, &data_sec),
        ]);

        let x_in = (rng.next() as i32) & 0x7fff;
        for fuel in [None, Some(1), Some(9), Some(35), Some(90)] {
            let mut res = Vec::new();
            for policy in [ExecutionPolicy::Decoded, ExecutionPolicy::Register] {
                let mut cfg = Config {
                    features,
                    ..Config::default()
                };
                cfg.limits.fuel = fuel;
                let engine = Engine::with_execution_policy(cfg, policy).unwrap();
                let module = engine.compile(&wasm).unwrap();
                if policy == ExecutionPolicy::Register {
                    // f1, f2 (tail-call chain), f3 (table.grow/fill + try_table!), and f4 (bulk mem/table ops) MUST be natively admitted!
                    for bi in [1usize, 2, 3, 4] {
                        assert!(
                            is_admitted(&module, bi),
                            "hardened fuzz seed {seed_idx} body {bi} must be admitted"
                        );
                    }
                }
                let mut store = Store::new(&engine);
                let inst = Linker::new(&engine)
                    .instantiate(&mut store, &module)
                    .unwrap();
                let External::Func(fm) = inst.export(&store, "main").unwrap() else {
                    panic!()
                };
                let External::Memory(m0) = inst.export(&store, "m0").unwrap() else {
                    panic!()
                };
                let External::Memory(m1) = inst.export(&store, "m1").unwrap() else {
                    panic!()
                };
                let External::Memory(m2) = inst.export(&store, "m2").unwrap() else {
                    panic!()
                };
                let out = store.invoke(fm, &[Value::I32(x_in)]);
                assert_eq!(store.active_local_slots, 0);
                res.push((
                    out.map_err(|e| (e.kind, e.trap_code, e.message)),
                    store.current_fuel,
                    store.read_memory(m0, 0, 160).unwrap(),
                    store.read_memory(m1, 0, 160).unwrap(),
                    store.read_memory(m2, 0, 160).unwrap(),
                ));
            }
            assert_eq!(
                res[0], res[1],
                "hardened differential fuzz mismatch on seed {seed_idx} (fuel={fuel:?})"
            );
        }
    }
}
