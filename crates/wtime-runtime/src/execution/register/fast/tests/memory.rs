use super::*;

#[test]
fn fast_register_fused_loop_load_store_superinstructions_parity() {
    // Types:
    //  0: (i32, i32) -> i32      ("loop_ne": I32IncNeBrIf + StoreI32Imm + StoreI32_8Imm + LoadI32Add + LoadI32Shl2AddAcc)
    //  1: (i32) -> i32           ("loop_countdown": I32IncBrIfNonZero + I32IncCmpImmBrIf)
    //  2: (i32, i32, f32) -> f32 ("f32_load_add": LoadF32Add + F32MulAdd, including OOB & NaN)
    //  3: (i32, i32, f64) -> f64 ("f64_shl3_add": LoadF64Shl3AddAcc, including OOB & NaN)
    //  4: (f32, f32, f32) -> f32 ("f32_fma_leaf": F32MulAdd pure_leaf)
    let mut type_sec = vec![5];
    type_sec.extend_from_slice(&[0x60, 2, 0x7f, 0x7f, 1, 0x7f]); // 0
    type_sec.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x7f]); // 1
    type_sec.extend_from_slice(&[0x60, 3, 0x7f, 0x7f, 0x7d, 1, 0x7d]); // 2
    type_sec.extend_from_slice(&[0x60, 3, 0x7f, 0x7f, 0x7c, 1, 0x7c]); // 3
    type_sec.extend_from_slice(&[0x60, 3, 0x7d, 0x7d, 0x7d, 1, 0x7d]); // 4

    let func_sec = vec![5, 0, 1, 2, 3, 4];
    let mem_sec = vec![1, 0x00, 1]; // 1 page (64 KiB)
    let data_sec = vec![1, 0x00, 0x41, 0x00, 0x0b, 4, 0x10, 0x20, 0x30, 0x40];

    let mut exp_sec = vec![5];
    for (idx, name) in [
        "loop_ne",
        "loop_countdown",
        "f32_load_add",
        "f64_shl3_add",
        "f32_fma_leaf",
    ]
    .iter()
    .enumerate()
    {
        exp_sec.push(name.len() as u8);
        exp_sec.extend_from_slice(name.as_bytes());
        exp_sec.push(0x00);
        exp_sec.push(idx as u8);
    }

    // Body 0 ("loop_ne"): (base: i32, count: i32) -> i32
    // Locals: local 2 = i, local 3 = sum, local 4 = ptr
    let b0 = body(
        &[(3, 0x7f)],
        &[
            // StoreI32Imm (const 0) at base+0 and StoreI32Imm (const 77) at base+4
            0x20, 0x00, 0x41, 0x00, 0x36, 0x02, 0x00, // mem[base+0] = 0
            0x20, 0x00, 0x41, 0xcd, 0x00, 0x36, 0x02, 0x04, // mem[base+4] = 77
            // StoreI32_8Imm at base+8 = 0x5a
            0x20, 0x00, 0x41, 0xda, 0x00, 0x3a, 0x00, 0x08, // mem8[base+8] = 0x5a
            // Loop 1: for (i = 0; i != count; i += 1) { sum += mem32[base + (i << 2)]; }
            // Exercises LoadI32Shl2AddAcc + I32IncNeBrIf!
            0x41, 0x00, 0x21, 0x02, // i = 0
            0x03, 0x40, // loop
            0x20, 0x03, 0x20, 0x00, 0x20, 0x02, 0x41, 0x02, 0x74, 0x6a, 0x28, 0x02, 0x00, 0x6a,
            0x21, 0x03, // sum += mem32[base + (i << 2)]
            0x20, 0x02, 0x41, 0x01, 0x6a, 0x22, 0x02, 0x20, 0x01, 0x47, 0x0d,
            0x00, // i += 1; br_if (i != count)
            0x0b, // end loop
            // Direct LoadI32Add: sum += mem32[base + 4]
            0x20, 0x00, 0x21, 0x04, // ptr = base
            0x20, 0x03, 0x20, 0x04, 0x28, 0x02, 0x04, 0x6a, 0x21,
            0x03, // sum += mem32[ptr + 4]
            0x20, 0x03,
        ],
    );

    // Body 1 ("loop_countdown"): (n: i32) -> i32
    // Locals: local 1 = acc, local 2 = i
    // Loop 1: countdown `n -= 1; br_if $loop` -> I32IncBrIfNonZero!
    // Loop 2: constant-bound `i += 2; i <u 12; br_if $loop` -> I32IncCmpImmBrIf!
    // Loop 3: signed constant-bound `i -= 1; i >=s -3; br_if $loop` -> I32IncCmpImmBrIf (signed)!
    let b1 = body(
        &[(2, 0x7f)],
        &[
            0x03, 0x40, // loop 1
            0x20, 0x01, 0x20, 0x00, 0x6a, 0x21, 0x01, // acc += n
            0x20, 0x00, 0x41, 0x01, 0x6b, 0x22, 0x00, 0x0d, 0x00, // n -= 1; br_if n
            0x0b, // end loop 1
            0x41, 0x00, 0x21, 0x02, // i = 0
            0x03, 0x40, // loop 2
            0x20, 0x01, 0x20, 0x02, 0x6a, 0x21, 0x01, // acc += i
            0x20, 0x02, 0x41, 0x02, 0x6a, 0x22, 0x02, 0x41, 0x0c, 0x49, 0x0d,
            0x00, // i += 2; br_if (i <u 12)
            0x0b, // end loop 2
            0x41, 0x02, 0x21, 0x02, // i = 2
            0x03, 0x40, // loop 3
            0x20, 0x01, 0x20, 0x02, 0x6a, 0x21, 0x01, // acc += i
            0x20, 0x02, 0x41, 0x01, 0x6b, 0x22, 0x02, 0x41, 0x7d, 0x4e, 0x0d,
            0x00, // i -= 1; br_if (i >=s -3)
            0x0b, // end loop 3
            0x20, 0x01,
        ],
    );

    // Body 2 ("f32_load_add"): (addr: i32, store_bits: i32, acc: f32) -> f32
    // Writes store_bits at addr (unless addr is OOB), then `acc = acc + f32.load(addr)` (LoadF32Add)!
    let b2 = body(
        &[],
        &[
            0x20, 0x00, 0x20, 0x01, 0x36, 0x02, 0x00, // i32.store(addr, store_bits)
            0x20, 0x02, 0x20, 0x00, 0x2a, 0x02, 0x00, 0x92, 0x21,
            0x02, // acc += f32.load(addr)
            0x20, 0x02,
        ],
    );

    // Body 3 ("f64_shl3_add"): (base: i32, idx: i32, acc: f64) -> f64
    // Writes 2.5_f64 at base + (idx << 3) (when in bounds), then `acc += f64.load(base + (idx << 3))`!
    let mut f64_code = vec![0x20, 0x00, 0x20, 0x01, 0x41, 0x03, 0x74, 0x6a, 0x44];
    f64_code.extend_from_slice(&2.5_f64.to_bits().to_le_bytes());
    f64_code.extend_from_slice(&[
        0x39, 0x03, 0x00, // f64.store
        0x20, 0x02, 0x20, 0x00, 0x20, 0x01, 0x41, 0x03, 0x74, 0x6a, 0x2b, 0x03, 0x00, 0xa0, 0x21,
        0x02, // acc += f64.load(base + (idx << 3))
        0x20, 0x02,
    ]);
    let b3 = body(&[], &f64_code);

    // Body 4 ("f32_fma_leaf"): (acc: f32, a: f32, b: f32) -> f32 (F32MulAdd + pure_leaf)
    let b4 = body(&[], &[0x20, 0x00, 0x20, 0x01, 0x20, 0x02, 0x94, 0x92]);

    let mut code_sec = vec![5];
    for b in [&b0, &b1, &b2, &b3, &b4] {
        code_sec.extend_from_slice(b);
    }

    let wasm = wasm_mod(&[
        sec(1, &type_sec),
        sec(3, &func_sec),
        sec(5, &mem_sec),
        sec(7, &exp_sec),
        sec(10, &code_sec),
        sec(11, &data_sec),
    ]);

    // 1) Verify every new fused superinstruction is actually emitted!
    let reg_eng =
        Engine::with_execution_policy(Config::default(), ExecutionPolicy::Register).unwrap();
    let reg_mod = reg_eng.compile(&wasm).unwrap();
    let f0 = get_or_compile_ref(&reg_mod, 0).expect("loop_ne admitted");
    assert!(
        f0.ops
            .iter()
            .any(|op| matches!(op, RegOp::StoreI32Imm { .. }))
    );
    assert!(
        f0.ops
            .iter()
            .any(|op| matches!(op, RegOp::StoreI32_8Imm { .. }))
    );
    assert!(
        f0.ops
            .iter()
            .any(|op| matches!(op, RegOp::LoadI32Shl2AddAcc { .. }))
    );
    assert!(
        f0.ops
            .iter()
            .any(|op| matches!(op, RegOp::I32IncNeBrIf { .. }))
    );
    assert!(
        f0.ops
            .iter()
            .any(|op| matches!(op, RegOp::LoadI32Add { .. }))
    );
    let f1 = get_or_compile_ref(&reg_mod, 1).expect("loop_countdown admitted");
    assert!(
        f1.ops
            .iter()
            .any(|op| matches!(op, RegOp::I32IncBrIfNonZero { .. }))
    );
    assert!(
        f1.ops
            .iter()
            .any(|op| matches!(op, RegOp::I32IncCmpImmBrIf { .. }))
    );
    let f2 = get_or_compile_ref(&reg_mod, 2).expect("f32_load_add admitted");
    assert!(
        f2.ops
            .iter()
            .any(|op| matches!(op, RegOp::LoadF32Add { .. }))
    );
    let f3 = get_or_compile_ref(&reg_mod, 3).expect("f64_shl3_add admitted");
    assert!(
        f3.ops
            .iter()
            .any(|op| matches!(op, RegOp::LoadF64Shl3AddAcc { .. }))
    );
    let f4 = get_or_compile_ref(&reg_mod, 4).expect("f32_fma_leaf admitted");
    assert!(f4.pure_leaf);
    assert!(
        f4.ops
            .iter()
            .any(|op| matches!(op, RegOp::F32MulAdd { .. }))
    );

    // 2) Exhaustive fuel-prefix parity across normal + OOB trap + dual-NaN cases!
    for (base, count) in [(16i32, 4i32), (65532i32, 2i32), (65536i32, 1i32)] {
        for fuel in 0u64..=90 {
            let mut pair = Vec::with_capacity(2);
            for policy in [ExecutionPolicy::Decoded, ExecutionPolicy::Register] {
                let mut c = Config::default();
                c.limits.fuel = Some(fuel);
                let eng = Engine::with_execution_policy(c, policy).unwrap();
                let m = eng.compile(&wasm).unwrap();
                let mut st = Store::new(&eng);
                let ins = Linker::new(&eng).instantiate(&mut st, &m).unwrap();
                let External::Func(f) = ins.export(&st, "loop_ne").unwrap() else {
                    panic!()
                };
                let res = st
                    .invoke(f, &[Value::I32(base), Value::I32(count)])
                    .map_err(|e| (e.kind, e.trap_code, e.message));
                pair.push((res, st.current_fuel));
            }
            assert_eq!(
                pair[0], pair[1],
                "loop_ne parity mismatch for base={base}, count={count}, fuel={fuel}"
            );
        }
    }

    // Countdown + constant-bound loops with fuel sweep!
    for fuel in 0u64..=120 {
        let mut pair = Vec::with_capacity(2);
        for policy in [ExecutionPolicy::Decoded, ExecutionPolicy::Register] {
            let mut c = Config::default();
            c.limits.fuel = Some(fuel);
            let eng = Engine::with_execution_policy(c, policy).unwrap();
            let m = eng.compile(&wasm).unwrap();
            let mut st = Store::new(&eng);
            let ins = Linker::new(&eng).instantiate(&mut st, &m).unwrap();
            let External::Func(f) = ins.export(&st, "loop_countdown").unwrap() else {
                panic!()
            };
            let res = st
                .invoke(f, &[Value::I32(5)])
                .map_err(|e| (e.kind, e.trap_code, e.message));
            pair.push((res, st.current_fuel));
        }
        assert_eq!(
            pair[0], pair[1],
            "loop_countdown parity mismatch for fuel={fuel}"
        );
    }

    // LoadF32Add + LoadF64Shl3AddAcc: dual-NaN payload order + OOB trap + fuel sweep!
    for (addr, bits, acc_f32) in [
        (32i32, 1.25_f32.to_bits() as i32, 2.5_f32.to_bits()),
        (32i32, 0x7fc0_0002_u32 as i32, 0x7fc0_0001_u32), // dual-NaN LHS payload
        (65534i32, 0, 1.0_f32.to_bits()),                 // OOB trap
    ] {
        for fuel in 0u64..=20 {
            let mut pair = Vec::with_capacity(2);
            for policy in [ExecutionPolicy::Decoded, ExecutionPolicy::Register] {
                let mut c = Config::default();
                c.limits.fuel = Some(fuel);
                let eng = Engine::with_execution_policy(c, policy).unwrap();
                let m = eng.compile(&wasm).unwrap();
                let mut st = Store::new(&eng);
                let ins = Linker::new(&eng).instantiate(&mut st, &m).unwrap();
                let External::Func(f) = ins.export(&st, "f32_load_add").unwrap() else {
                    panic!()
                };
                let res = st
                    .invoke(
                        f,
                        &[Value::I32(addr), Value::I32(bits), Value::F32(acc_f32)],
                    )
                    .map_err(|e| (e.kind, e.trap_code, e.message));
                pair.push((res, st.current_fuel));
            }
            assert_eq!(
                pair[0], pair[1],
                "f32_load_add parity mismatch for addr={addr}, fuel={fuel}"
            );
        }
    }

    for (base, idx, acc_f64) in [
        (64i32, 3i32, 1.5_f64.to_bits()),
        (64i32, 3i32, 0x7ff8_0000_0000_0009_u64),
        (65536i32, 1i32, 1.0_f64.to_bits()), // OOB trap
    ] {
        for fuel in 0u64..=25 {
            let mut pair = Vec::with_capacity(2);
            for policy in [ExecutionPolicy::Decoded, ExecutionPolicy::Register] {
                let mut c = Config::default();
                c.limits.fuel = Some(fuel);
                let eng = Engine::with_execution_policy(c, policy).unwrap();
                let m = eng.compile(&wasm).unwrap();
                let mut st = Store::new(&eng);
                let ins = Linker::new(&eng).instantiate(&mut st, &m).unwrap();
                let External::Func(f) = ins.export(&st, "f64_shl3_add").unwrap() else {
                    panic!()
                };
                let res = st
                    .invoke(f, &[Value::I32(base), Value::I32(idx), Value::F64(acc_f64)])
                    .map_err(|e| (e.kind, e.trap_code, e.message));
                pair.push((res, st.current_fuel));
            }
            assert_eq!(
                pair[0], pair[1],
                "f64_shl3_add parity mismatch for base={base}, idx={idx}, fuel={fuel}"
            );
        }
    }

    // F32MulAdd two-rounding IEEE-754 + dual-NaN parity on pure_leaf!
    let f32_p = f32::from_bits(1.0_f32.to_bits() + 1).to_bits();
    let f32_m = f32::from_bits(1.0_f32.to_bits() - 1).to_bits();
    for (acc, a, b) in [
        ((-1.0_f32).to_bits(), f32_p, f32_m),
        (0x7fc0_0001, 0x7fc0_0002, 1.0_f32.to_bits()),
        (
            (-0.0_f32).to_bits(),
            (-0.0_f32).to_bits(),
            1.0_f32.to_bits(),
        ),
    ] {
        let mut pair = Vec::with_capacity(2);
        for policy in [ExecutionPolicy::Decoded, ExecutionPolicy::Register] {
            let eng = Engine::with_execution_policy(Config::default(), policy).unwrap();
            let m = eng.compile(&wasm).unwrap();
            let mut st = Store::new(&eng);
            let ins = Linker::new(&eng).instantiate(&mut st, &m).unwrap();
            let External::Func(f) = ins.export(&st, "f32_fma_leaf").unwrap() else {
                panic!()
            };
            pair.push(
                st.invoke(f, &[Value::F32(acc), Value::F32(a), Value::F32(b)])
                    .unwrap(),
            );
        }
        assert_eq!(pair[0], pair[1], "f32_fma_leaf parity mismatch");
    }
}

#[test]
fn fast_register_dense_mem0_hoisting_across_grow_and_cross_instance_parity() {
    // Module B: own 1-page dense mem0 (active data "BBBB" at 0).
    // Exports:
    //  - "mem_b": memory 0
    //  - "grow_and_rw": (grow_pages: i32, v: i32) -> i32
    //      Reads i32 at 0, grows mem0 by `grow_pages`, writes `v` as i32 + v128 at 65536 (new page!),
    //      reads back both, and returns sum.
    //  - "tail_b": (x: i32) -> i32
    //      Reads i32 at 0 of B's mem0, adds `x`, returns.
    let mut b_type = vec![2];
    b_type.extend_from_slice(&[0x60, 2, 0x7f, 0x7f, 1, 0x7f]); // 0
    b_type.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x7f]); // 1
    let b_func = vec![2, 0, 1];
    let b_mem = vec![1, 0x00, 1]; // 1 page
    let b_data = vec![1, 0x00, 0x41, 0x00, 0x0b, 4, 0x02, 0x00, 0x00, 0x00]; // mem_b[0] = 2
    let mut b_exp = vec![3];
    for (name, kind, idx) in [
        ("mem_b", 0x02u8, 0u8),
        ("grow_and_rw", 0x00, 0),
        ("tail_b", 0x00, 1),
    ] {
        b_exp.push(name.len() as u8);
        b_exp.extend_from_slice(name.as_bytes());
        b_exp.push(kind);
        b_exp.push(idx);
    }
    let mut b_body0_code = Vec::new();
    // local 2 = mem_b[0]
    b_body0_code.extend_from_slice(&[0x41, 0x00, 0x28, 0x02, 0x00, 0x21, 0x02]);
    // old_pages = memory.grow(grow_pages); drop
    b_body0_code.extend_from_slice(&[0x20, 0x00, 0x40, 0x00, 0x1a]);
    // mem_b[65536] = v (i32.store at new page!)
    b_body0_code.extend_from_slice(&[0x41, 0x80, 0x80, 0x04, 0x20, 0x01, 0x36, 0x02, 0x00]);
    // mem_b[65552] = i32x4.splat(v + 1) (v128.store at new page!)
    b_body0_code.extend_from_slice(&[0x41, 0x90, 0x80, 0x04, 0x20, 0x01, 0x41, 0x01, 0x6a]);
    simd_op(&mut b_body0_code, 17); // i32x4.splat
    b_body0_code.extend_from_slice(&[0xfd, 0x0b, 0x00, 0x00]); // v128.store
    // return local 2 + mem_b[65536] + i32x4.extract_lane 3 (v128.load 65552)
    b_body0_code.extend_from_slice(&[0x20, 0x02]);
    b_body0_code.extend_from_slice(&[0x41, 0x80, 0x80, 0x04, 0x28, 0x02, 0x00, 0x6a]);
    b_body0_code.extend_from_slice(&[0x41, 0x90, 0x80, 0x04, 0xfd, 0x00, 0x00, 0x00]);
    simd_op(&mut b_body0_code, 27); // i32x4.extract_lane
    b_body0_code.push(3);
    b_body0_code.push(0x6a);
    let b_body0 = body(&[(1, 0x7f)], &b_body0_code);
    let b_body1 = body(&[], &[0x41, 0x00, 0x28, 0x02, 0x00, 0x20, 0x00, 0x6a]);
    let mut b_code = vec![2];
    b_code.extend_from_slice(&b_body0);
    b_code.extend_from_slice(&b_body1);
    let wasm_b = wasm_mod(&[
        sec(1, &b_type),
        sec(3, &b_func),
        sec(5, &b_mem),
        sec(7, &b_exp),
        sec(10, &b_code),
        sec(11, &b_data),
    ]);

    // Module A: own 1-page dense mem0 (active data: mem_a[0] = 100).
    // Imports: b.grow_and_rw (func 0), b.tail_b (func 1).
    // Exports: "mem_a", "run_a": (grow_a: i32, grow_b: i32, v: i32) -> i32, "tail_to_b": (x: i32) -> i32
    let mut a_type = vec![3];
    a_type.extend_from_slice(&[0x60, 2, 0x7f, 0x7f, 1, 0x7f]); // 0: (i32, i32) -> i32
    a_type.extend_from_slice(&[0x60, 1, 0x7f, 1, 0x7f]); // 1: (i32) -> i32
    a_type.extend_from_slice(&[0x60, 3, 0x7f, 0x7f, 0x7f, 1, 0x7f]); // 2: (i32, i32, i32) -> i32
    let mut a_imp = vec![2];
    a_imp.extend_from_slice(&[
        1, b'b', 11, b'g', b'r', b'o', b'w', b'_', b'a', b'n', b'd', b'_', b'r', b'w', 0x00, 0,
    ]);
    a_imp.extend_from_slice(&[1, b'b', 6, b't', b'a', b'i', b'l', b'_', b'b', 0x00, 1]);
    let a_func = vec![2, 2, 1];
    let a_mem = vec![1, 0x00, 1];
    let a_data = vec![1, 0x00, 0x41, 0x00, 0x0b, 4, 100, 0, 0, 0]; // mem_a[0] = 100
    let mut a_exp = vec![3];
    for (name, kind, idx) in [
        ("mem_a", 0x02u8, 0u8),
        ("run_a", 0x00, 2),
        ("tail_to_b", 0x00, 3),
    ] {
        a_exp.push(name.len() as u8);
        a_exp.extend_from_slice(name.as_bytes());
        a_exp.push(kind);
        a_exp.push(idx);
    }
    // run_a(grow_a, grow_b, v):
    //  1) write mem_a[16] = v * 2
    //  2) r_b = call b.grow_and_rw(grow_b, v) (cross-instance call + grow in B + SwitchInst back to A!)
    //  3) verify mem_a[0] is still 100 and mem_a[16] is still v * 2!
    //  4) grow mem_a by `grow_a` pages; write i32(v * 3) at mem_a[65536] and read back!
    //  5) return mem_a[0] + mem_a[16] + r_b + mem_a[65536]
    let a_body0 = body(
        &[(1, 0x7f)],
        &[
            // mem_a[16] = v * 2
            0x41, 0x10, 0x20, 0x02, 0x41, 0x02, 0x6c, 0x36, 0x02, 0x00,
            // local 3 = call b.grow_and_rw(grow_b, v)
            0x20, 0x01, 0x20, 0x02, 0x10, 0x00, 0x21, 0x03, // memory.grow(grow_a); drop
            0x20, 0x00, 0x40, 0x00, 0x1a, // mem_a[65536] = v * 3
            0x41, 0x80, 0x80, 0x04, 0x20, 0x02, 0x41, 0x03, 0x6c, 0x36, 0x02, 0x00,
            // return mem_a[0] + mem_a[16] + local 3 + mem_a[65536]
            0x41, 0x00, 0x28, 0x02, 0x00, 0x41, 0x10, 0x28, 0x02, 0x00, 0x6a, 0x20, 0x03, 0x6a,
            0x41, 0x80, 0x80, 0x04, 0x28, 0x02, 0x00, 0x6a,
        ],
    );
    // tail_to_b(x): reads mem_a[0], adds x, then return_call b.tail_b!
    let a_body1 = body(
        &[],
        &[0x41, 0x00, 0x28, 0x02, 0x00, 0x20, 0x00, 0x6a, 0x12, 0x01],
    );
    let mut a_code = vec![2];
    a_code.extend_from_slice(&a_body0);
    a_code.extend_from_slice(&a_body1);
    let wasm_a = wasm_mod(&[
        sec(1, &a_type),
        sec(2, &a_imp),
        sec(3, &a_func),
        sec(5, &a_mem),
        sec(7, &a_exp),
        sec(10, &a_code),
        sec(11, &a_data),
    ]);

    // 1) Cross-instance grow + dense slice refresh + cross-instance tail call across fuel sweep!
    for fuel in [
        None,
        Some(0),
        Some(1),
        Some(5),
        Some(15),
        Some(25),
        Some(40),
        Some(80),
    ] {
        let mut pair = Vec::with_capacity(2);
        for policy in [ExecutionPolicy::Decoded, ExecutionPolicy::Register] {
            let mut cfg = Config::default();
            cfg.features.simd = true;
            cfg.features.tail_call = true;
            cfg.limits.fuel = fuel;
            let eng = Engine::with_execution_policy(cfg, policy).unwrap();
            let mb = eng.compile(&wasm_b).unwrap();
            let ma = eng.compile(&wasm_a).unwrap();
            let mut st = Store::new(&eng);
            let ins_b = Linker::new(&eng).instantiate(&mut st, &mb).unwrap();
            let mut lnk = Linker::new(&eng);
            lnk.define(
                "b",
                "grow_and_rw",
                ins_b.export(&st, "grow_and_rw").unwrap(),
            )
            .unwrap();
            lnk.define("b", "tail_b", ins_b.export(&st, "tail_b").unwrap())
                .unwrap();
            let ins_a = lnk.instantiate(&mut st, &ma).unwrap();
            let External::Func(f_run_a) = ins_a.export(&st, "run_a").unwrap() else {
                panic!()
            };
            let External::Func(f_tail) = ins_a.export(&st, "tail_to_b").unwrap() else {
                panic!()
            };
            let r1 = st
                .invoke(f_run_a, &[Value::I32(2), Value::I32(1), Value::I32(10)])
                .map_err(|e| (e.kind, e.trap_code, e.message));
            let f1 = st.current_fuel;
            if fuel.is_none() && policy == ExecutionPolicy::Register {
                let External::Memory(ma_h) = ins_a.export(&st, "mem_a").unwrap() else {
                    panic!()
                };
                let External::Memory(mb_h) = ins_b.export(&st, "mem_b").unwrap() else {
                    panic!()
                };
                assert!(
                    st.mems[ma_h.0.index].bytes.is_dense(),
                    "mem_a must stay dense after growing to 3 pages"
                );
                assert!(
                    st.mems[mb_h.0.index].bytes.is_dense(),
                    "mem_b must stay dense after growing to 2 pages"
                );
                assert_eq!(r1, Ok(RunOutcome::Returned(vec![Value::I32(173)])));
            }
            let r2 = st
                .invoke(f_tail, &[Value::I32(7)])
                .map_err(|e| (e.kind, e.trap_code, e.message));
            let f2 = st.current_fuel;
            if fuel.is_none() {
                // mem_a[0] (100) + 7 = 107 -> tail_b adds mem_b[0] (2) -> 109!
                assert_eq!(r2, Ok(RunOutcome::Returned(vec![Value::I32(109)])));
            }
            pair.push((r1, f1, r2, f2));
        }
        assert_eq!(
            pair[0], pair[1],
            "cross-instance dense grow parity mismatch for fuel={fuel:?}"
        );
    }

    // 2) Grow dense mem0 past DENSE_MAX_BYTES mid-function (demotion from dense -> sparse)!
    let demote_pages = (crate::linear::DENSE_MAX_BYTES / 65536) as i32 + 2;
    let mut pair = Vec::with_capacity(2);
    for policy in [ExecutionPolicy::Decoded, ExecutionPolicy::Register] {
        let mut cfg = Config::default();
        cfg.features.simd = true;
        cfg.features.tail_call = true;
        cfg.limits.max_memory_pages = (demote_pages + 8) as u64;
        cfg.limits.max_memory_bytes = ((demote_pages + 8) as u64) * 65536;
        cfg.limits.max_store_memory_bytes = cfg.limits.max_memory_bytes * 2;
        let eng = Engine::with_execution_policy(cfg, policy).unwrap();
        let mb = eng.compile(&wasm_b).unwrap();
        let ma = eng.compile(&wasm_a).unwrap();
        let mut st = Store::new(&eng);
        let ins_b = Linker::new(&eng).instantiate(&mut st, &mb).unwrap();
        let mut lnk = Linker::new(&eng);
        lnk.define(
            "b",
            "grow_and_rw",
            ins_b.export(&st, "grow_and_rw").unwrap(),
        )
        .unwrap();
        lnk.define("b", "tail_b", ins_b.export(&st, "tail_b").unwrap())
            .unwrap();
        let ins_a = lnk.instantiate(&mut st, &ma).unwrap();
        let External::Func(f_run_a) = ins_a.export(&st, "run_a").unwrap() else {
            panic!()
        };
        let res = st
            .invoke(
                f_run_a,
                &[Value::I32(demote_pages), Value::I32(1), Value::I32(11)],
            )
            .unwrap();
        if policy == ExecutionPolicy::Register {
            let External::Memory(ma_h) = ins_a.export(&st, "mem_a").unwrap() else {
                panic!()
            };
            assert!(
                !st.mems[ma_h.0.index].bytes.is_dense(),
                "mem_a must demote cleanly to sparse when grown past DENSE_MAX_BYTES"
            );
        }
        pair.push(res);
    }
    assert_eq!(pair[0], pair[1]);
}

#[test]
fn register_sparse_empty_mem_zero_len_bulk_oob_traps() {
    // `(memory 0)` stays sparse (`p0_slice`/`p1_slice` empty, `p1_base = 65536`);
    // zero-length `memory.fill(65536, 0, 0)` and `memory.copy(65536, 65536, 0)` MUST trap OOB!
    let fill_body = body(
        &[],
        &[0x41, 0x80, 0x80, 0x04, 0x41, 0, 0x41, 0, 0xfc, 11, 0],
    );
    let copy_body = body(
        &[],
        &[
            0x41, 0x80, 0x80, 0x04, 0x41, 0x80, 0x80, 0x04, 0x41, 0, 0xfc, 10, 0, 0,
        ],
    );
    let mut code = vec![2];
    code.extend_from_slice(&fill_body);
    code.extend_from_slice(&copy_body);

    let wasm = wasm_mod(&[
        sec(1, &[1, 0x60, 0, 0]),
        sec(3, &[2, 0, 0]),
        sec(5, &[1, 0x00, 0]),
        sec(
            7,
            &[
                2, 4, b'f', b'i', b'l', b'l', 0, 0, 4, b'c', b'o', b'p', b'y', 0, 1,
            ],
        ),
        sec(10, &code),
    ]);
    for policy in [ExecutionPolicy::Decoded, ExecutionPolicy::Register] {
        let eng = Engine::with_execution_policy(Config::default(), policy).unwrap();
        let module = eng.compile(&wasm).unwrap();
        let mut st = Store::new(&eng);
        let ins = Linker::new(&eng).instantiate(&mut st, &module).unwrap();
        for name in ["fill", "copy"] {
            let External::Func(f) = ins.export(&st, name).unwrap() else {
                panic!()
            };
            let err = st.invoke(f, &[]).expect_err("expected OOB trap");
            assert_eq!(
                err.trap_code,
                Some(wtime_types::TrapCode::MemoryOutOfBounds),
                "{name} policy={policy:?} got {err:?}"
            );
        }
    }
}
