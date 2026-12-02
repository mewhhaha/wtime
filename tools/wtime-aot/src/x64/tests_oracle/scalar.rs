use super::helpers::{ArgSpec, OracleCall, RetMode, assert_oracle_matrix, c};
use crate::x64::tests_unit::{
    code_sec, enc_body, enc_str, export_sec, func_sec, leb_i32, leb_i64, leb_u32, section,
    type_sec, wasm_module,
};

// ---- Suite 1: Integer arithmetic, bit ops, shifts/rotates (RCX dying + spilled), div/rem, sign-ext ----

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_int_arith_bits_shifts_div_rem_and_sign_ext() {
    // f0: i32 bitops (clz, ctz, popcnt, extend8_s, extend16_s) -> packed checksum
    let mut b0 = Vec::new();
    // (clz(x) * 31 + ctz(x)) ^ (popcnt(x) << 8) ^ extend8_s(x) ^ extend16_s(x)
    b0.extend_from_slice(&[0x20, 0, 0x67, 0x41, 31, 0x6c, 0x20, 0, 0x68, 0x6a]);
    b0.extend_from_slice(&[0x20, 0, 0x69, 0x41, 8, 0x74, 0x73]);
    b0.extend_from_slice(&[0x20, 0, 0xc0, 0x73, 0x20, 0, 0xc1, 0x73]);

    // f1: i64 bitops (clz, ctz, popcnt, extend8_s, extend16_s, extend32_s)
    let mut b1 = Vec::new();
    b1.extend_from_slice(&[0x20, 0, 0x79, 0x20, 0, 0x7a, 0x7c, 0x20, 0, 0x7b, 0x85]);
    b1.extend_from_slice(&[
        0x20, 0, 0xc2, 0x85, 0x20, 0, 0xc3, 0x85, 0x20, 0, 0xc4, 0x85,
    ]);

    // f2: variable shifts/rotates under high GP register pressure (forces RCX reuse & spilled shift count!)
    let mut b2 = Vec::new();
    // Compute 12 live temps to force spills, then shift/rotate each with variable counts.
    for i in 1..=12i32 {
        b2.push(0x20);
        b2.push(0);
        b2.push(0x41);
        leb_i32(&mut b2, i * 17);
        b2.push(0x6a);
        b2.push(0x21);
        leb_u32(&mut b2, i as u32);
    }
    // Combine shl, shr_s, shr_u, rotl, rotr using local[i] as value and local[13 - i] as shift count.
    b2.extend_from_slice(&[0x41, 0]); // acc = 0
    for i in 1..=10u32 {
        b2.push(0x20);
        leb_u32(&mut b2, i);
        b2.push(0x20);
        leb_u32(&mut b2, 13 - i);
        let shift_op = match i % 5 {
            0 => 0x74, // shl
            1 => 0x75, // shr_s
            2 => 0x76, // shr_u
            3 => 0x77, // rotl
            _ => 0x78, // rotr
        };
        b2.push(shift_op);
        b2.push(0x73); // xor into acc
    }
    // Also exercise 64-bit shift/rotate with value dying right at the shift op:
    b2.extend_from_slice(&[0x20, 11, 0xac, 0x20, 12, 0xad, 0x89, 0xa7, 0x73]); // rotl64 -> wrap -> xor

    // f3: i32.div_s(x, d) via x packed: hi16 = mode (0=div_s,1=rem_s,2=div_u,3=rem_u,4=div_s_min,5=rem_s_min)
    let mut b3 = Vec::new();
    // mode = x & 7; if mode == 0: i32.div_s(i32::MIN, -1) [trap 6]
    // mode == 1: i32.rem_s(i32::MIN, -1) [0!]
    // mode == 2: i32.div_s(42, 0) [trap 5]
    // mode == 3: i32.div_u(0xffff_ffff, 3)
    // mode == 4: i32.rem_u(0xffff_ffff, 7)
    // else: i64.rem_s(i64::MIN, -1) -> wrap [0!]
    b3.extend_from_slice(&[0x20, 0, 0x41, 0, 0x46, 0x04, 0x7f]);
    b3.push(0x41);
    leb_i32(&mut b3, i32::MIN);
    b3.push(0x41);
    leb_i32(&mut b3, -1);
    b3.push(0x6d);
    b3.extend_from_slice(&[0x05, 0x20, 0, 0x41, 1, 0x46, 0x04, 0x7f]);
    b3.push(0x41);
    leb_i32(&mut b3, i32::MIN);
    b3.push(0x41);
    leb_i32(&mut b3, -1);
    b3.push(0x6f);
    b3.extend_from_slice(&[0x05, 0x20, 0, 0x41, 2, 0x46, 0x04, 0x7f]);
    b3.extend_from_slice(&[0x41, 42, 0x41, 0, 0x6d]);
    b3.extend_from_slice(&[0x05, 0x20, 0, 0x41, 3, 0x46, 0x04, 0x7f]);
    b3.push(0x41);
    leb_i32(&mut b3, -1);
    b3.extend_from_slice(&[0x41, 3, 0x6e]);
    b3.extend_from_slice(&[0x05, 0x20, 0, 0x41, 4, 0x46, 0x04, 0x7f]);
    b3.push(0x41);
    leb_i32(&mut b3, -1);
    b3.extend_from_slice(&[0x41, 7, 0x70]);
    b3.extend_from_slice(&[0x05]);
    b3.push(0x42);
    leb_i64(&mut b3, i64::MIN);
    b3.push(0x42);
    leb_i64(&mut b3, -1);
    b3.extend_from_slice(&[0x81, 0xa7]);
    b3.extend_from_slice(&[0x0b, 0x0b, 0x0b, 0x0b, 0x0b]);

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f]), (&[0x7e], &[0x7e])]),
        func_sec(&[0, 1, 0, 0]),
        export_sec(&[
            ("bits32", 0, 0),
            ("bits64", 0, 1),
            ("shifts", 0, 2),
            ("divrem", 0, 3),
        ]),
        code_sec(&[
            enc_body(&[], &b0),
            enc_body(&[], &b1),
            enc_body(&[(12, 0x7f)], &b2),
            enc_body(&[], &b3),
        ]),
    ]);

    let calls = vec![
        c("bits32", ArgSpec::I32(0)),
        c("bits32", ArgSpec::I32(1)),
        c("bits32", ArgSpec::I32(i32::MIN)),
        c("bits32", ArgSpec::I32(-1)),
        c("bits32", ArgSpec::I32(0x1234_80ff)),
        c("bits64", ArgSpec::I64(0)),
        c("bits64", ArgSpec::I64(1)),
        c("bits64", ArgSpec::I64(i64::MIN)),
        c("bits64", ArgSpec::I64(-1)),
        c("bits64", ArgSpec::I64(0x0102_0304_80ff_0010)),
        c("shifts", ArgSpec::I32(0x1357_9bdf)),
        c("shifts", ArgSpec::I32(-777)),
        c("divrem", ArgSpec::I32(0)), // trap 6 (INT_MIN / -1)
        c("divrem", ArgSpec::I32(1)), // 0 (INT_MIN % -1)
        c("divrem", ArgSpec::I32(2)), // trap 5 (div0)
        c("divrem", ArgSpec::I32(3)), // div_u
        c("divrem", ArgSpec::I32(4)), // rem_u
        c("divrem", ArgSpec::I32(5)), // i64.rem_s(MIN, -1) == 0
    ];
    assert_oracle_matrix("int_ops", &wasm, &calls, &[], &[]);
}

// ---- Suite 2: All 16 float-to-int truncations + spilled u64->fp + FP min/max/cmp + NaN sets ----

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_all_16_truncs_spilled_u64_to_fp_and_nan_semantics() {
    let mut sigs: Vec<(&[u8], &[u8])> = vec![
        (&[0x7d], &[0x7f]), // 0: f32 -> i32
        (&[0x7c], &[0x7f]), // 1: f64 -> i32
        (&[0x7d], &[0x7e]), // 2: f32 -> i64
        (&[0x7c], &[0x7e]), // 3: f64 -> i64
        (&[0x7e], &[0x7d]), // 4: i64 -> f32
        (&[0x7e], &[0x7c]), // 5: i64 -> f64
        (&[0x7d], &[0x7d]), // 6: f32 -> f32
        (&[0x7c], &[0x7c]), // 7: f64 -> f64
    ];
    let _ = &mut sigs;

    let trunc_specs: [(&str, u32, &[u8]); 16] = [
        ("t_i32_f32_s", 0, &[0x20, 0, 0xa8]),
        ("t_i32_f32_u", 0, &[0x20, 0, 0xa9]),
        ("t_i32_f64_s", 1, &[0x20, 0, 0xaa]),
        ("t_i32_f64_u", 1, &[0x20, 0, 0xab]),
        ("t_i64_f32_s", 2, &[0x20, 0, 0xae]),
        ("t_i64_f32_u", 2, &[0x20, 0, 0xaf]),
        ("t_i64_f64_s", 3, &[0x20, 0, 0xb0]),
        ("t_i64_f64_u", 3, &[0x20, 0, 0xb1]),
        ("t_i32_f32_ss", 0, &[0x20, 0, 0xfc, 0x00]),
        ("t_i32_f32_su", 0, &[0x20, 0, 0xfc, 0x01]),
        ("t_i32_f64_ss", 1, &[0x20, 0, 0xfc, 0x02]),
        ("t_i32_f64_su", 1, &[0x20, 0, 0xfc, 0x03]),
        ("t_i64_f32_ss", 2, &[0x20, 0, 0xfc, 0x04]),
        ("t_i64_f32_su", 2, &[0x20, 0, 0xfc, 0x05]),
        ("t_i64_f64_ss", 3, &[0x20, 0, 0xfc, 0x06]),
        ("t_i64_f64_su", 3, &[0x20, 0, 0xfc, 0x07]),
    ];

    let mut ftypes: Vec<u32> = trunc_specs.iter().map(|s| s.1).collect();
    let mut exports: Vec<(&str, u8, u32)> = trunc_specs
        .iter()
        .enumerate()
        .map(|(i, s)| (s.0, 0, i as u32))
        .collect();
    let mut bodies: Vec<Vec<u8>> = trunc_specs.iter().map(|s| enc_body(&[], s.2)).collect();

    // f16: spilled f32.convert_i64_u under GP register pressure (specifically tests sticky-bit capture!)
    let mut b_sp_f32 = Vec::new();
    for i in 1..=11u32 {
        b_sp_f32.push(0x20);
        b_sp_f32.push(0);
        b_sp_f32.push(0x42);
        leb_i64(&mut b_sp_f32, i as i64);
        b_sp_f32.push(0x7c);
        b_sp_f32.push(0x21);
        leb_u32(&mut b_sp_f32, i);
    }
    // Convert local 0 (live across 11 live GP locals -> forced spill!), then add (sum_of_11 & 0) as f32.
    b_sp_f32.extend_from_slice(&[0x20, 0, 0xb5]);
    b_sp_f32.extend_from_slice(&[0x20, 1]);
    for i in 2..=11u32 {
        b_sp_f32.push(0x20);
        leb_u32(&mut b_sp_f32, i);
        b_sp_f32.push(0x85); // xor
    }
    b_sp_f32.extend_from_slice(&[0x42, 0, 0x83, 0xb4, 0x92]); // & 0 -> convert -> f32.add (preserves exact bits!)
    ftypes.push(4);
    exports.push(("spilled_u64_f32", 0, bodies.len() as u32));
    bodies.push(enc_body(&[(11, 0x7e)], &b_sp_f32));

    // f17: spilled f64.convert_i64_u
    let mut b_sp_f64 = Vec::new();
    for i in 1..=11u32 {
        b_sp_f64.push(0x20);
        b_sp_f64.push(0);
        b_sp_f64.push(0x42);
        leb_i64(&mut b_sp_f64, i as i64);
        b_sp_f64.push(0x7c);
        b_sp_f64.push(0x21);
        leb_u32(&mut b_sp_f64, i);
    }
    b_sp_f64.extend_from_slice(&[0x20, 0, 0xba]); // f64.convert_i64_u
    b_sp_f64.extend_from_slice(&[0x20, 1]);
    for i in 2..=11u32 {
        b_sp_f64.push(0x20);
        leb_u32(&mut b_sp_f64, i);
        b_sp_f64.push(0x85);
    }
    b_sp_f64.extend_from_slice(&[0x42, 0, 0x83, 0xb9, 0xa0]);
    ftypes.push(5);
    exports.push(("spilled_u64_f64", 0, bodies.len() as u32));
    bodies.push(enc_body(&[(11, 0x7e)], &b_sp_f64));

    // f18: f32.min(x, +0.0) and f19: f32.max(x, -0.0) (tests -0.0/+0.0 AND NaN propagation!)
    let mut b_min32 = vec![0x20, 0, 0x43];
    b_min32.extend_from_slice(&0.0f32.to_bits().to_le_bytes());
    b_min32.push(0x96); // f32.min
    ftypes.push(6);
    exports.push(("min32_p0", 0, bodies.len() as u32));
    bodies.push(enc_body(&[], &b_min32));

    let mut b_max32 = vec![0x20, 0, 0x43];
    b_max32.extend_from_slice(&(-0.0f32).to_bits().to_le_bytes());
    b_max32.push(0x97); // f32.max
    ftypes.push(6);
    exports.push(("max32_n0", 0, bodies.len() as u32));
    bodies.push(enc_body(&[], &b_max32));

    // f20: f64.min(x, +0.0) and f21: f64.add(x, 1.0) (arithmetic NaN suite)
    let mut b_min64 = vec![0x20, 0, 0x44];
    b_min64.extend_from_slice(&0.0f64.to_bits().to_le_bytes());
    b_min64.push(0xa4);
    ftypes.push(7);
    exports.push(("min64_p0", 0, bodies.len() as u32));
    bodies.push(enc_body(&[], &b_min64));

    let mut b_add64 = vec![0x20, 0, 0x44];
    b_add64.extend_from_slice(&1.0f64.to_bits().to_le_bytes());
    b_add64.push(0xa0);
    ftypes.push(7);
    exports.push(("add64_1", 0, bodies.len() as u32));
    bodies.push(enc_body(&[], &b_add64));

    // f22: exact sign-bit ops (f32.abs/neg/copysign) preserve NaN payloads deterministically!
    let mut b_sign32 = vec![0x20, 0, 0x8c, 0x43]; // f32.neg(x)
    b_sign32.extend_from_slice(&(-1.0f32).to_bits().to_le_bytes());
    b_sign32.push(0x98); // copysign(neg(x), -1.0)
    b_sign32.push(0x8b); // abs
    ftypes.push(6);
    exports.push(("sign32_exact", 0, bodies.len() as u32));
    bodies.push(enc_body(&[], &b_sign32));

    // f23: unordered f64 comparisons packed into 6-bit mask (eq|ne|lt|gt|le|ge with 1.0)
    let mut b_fcmp = Vec::new();
    for (bit, op) in [0x61u8, 0x62, 0x63, 0x64, 0x65, 0x66]
        .into_iter()
        .enumerate()
    {
        b_fcmp.push(0x20);
        b_fcmp.push(0);
        b_fcmp.push(0x44);
        b_fcmp.extend_from_slice(&1.0f64.to_bits().to_le_bytes());
        b_fcmp.push(op);
        if bit > 0 {
            b_fcmp.extend_from_slice(&[0x41, bit as u8, 0x74, 0x72]); // << bit | acc
        }
    }
    ftypes.push(1);
    exports.push(("fcmp64_mask", 0, bodies.len() as u32));
    bodies.push(enc_body(&[], &b_fcmp));

    let wasm = wasm_module(&[
        type_sec(&sigs),
        func_sec(&ftypes),
        export_sec(&exports),
        code_sec(&bodies),
    ]);

    let f32_cases: [u32; 16] = [
        0.0f32.to_bits(),
        (-0.0f32).to_bits(),
        (-0.5f32).to_bits(),
        (-0.99999994f32).to_bits(),
        (-1.0f32).to_bits(),
        1.5f32.to_bits(),
        f32::from_bits(1).to_bits(), // subnormal
        (-2147483648.0f32).to_bits(),
        (-2147483904.0f32).to_bits(),
        2147483520.0f32.to_bits(),
        2147483648.0f32.to_bits(),
        4294967296.0f32.to_bits(),
        (-9223372036854775808.0f32).to_bits(),
        9223372036854775808.0f32.to_bits(),
        18446744073709551616.0f32.to_bits(),
        0x7f80_0001, // sNaN
    ];
    let f64_cases: [u64; 18] = [
        0.0f64.to_bits(),
        (-0.0f64).to_bits(),
        (-0.5f64).to_bits(),
        (-0.9999999999f64).to_bits(),
        (-1.0f64).to_bits(),
        (-2147483648.5f64).to_bits(), // MUST -> INT32_MIN for I32F64S!
        (-2147483649.0f64).to_bits(), // MUST trap 6 for I32F64S!
        2147483647.9f64.to_bits(),
        2147483648.0f64.to_bits(),
        4294967295.9f64.to_bits(),
        4294967296.0f64.to_bits(),
        (-9223372036854775808.0f64).to_bits(),
        (-9223372036854777856.0f64).to_bits(),
        9223372036854774784.0f64.to_bits(),
        9223372036854775808.0f64.to_bits(),
        18446744073709549568.0f64.to_bits(),
        18446744073709551616.0f64.to_bits(),
        0x7ff0_0000_0000_0001, // sNaN
    ];

    let mut calls = Vec::new();
    for &(name, sig, _) in &trunc_specs {
        if sig == 0 || sig == 2 {
            for &b in &f32_cases {
                calls.push(c(name, ArgSpec::F32(b)));
            }
            calls.push(c(name, ArgSpec::F32(f32::INFINITY.to_bits())));
            calls.push(c(name, ArgSpec::F32(f32::NEG_INFINITY.to_bits())));
            calls.push(c(name, ArgSpec::F32(0x7fc0_1234))); // qNaN
        } else {
            for &b in &f64_cases {
                calls.push(c(name, ArgSpec::F64(b)));
            }
            calls.push(c(name, ArgSpec::F64(f64::INFINITY.to_bits())));
            calls.push(c(name, ArgSpec::F64(f64::NEG_INFINITY.to_bits())));
            calls.push(c(name, ArgSpec::F64(0x7ff8_1234_5678_9abc))); // qNaN
        }
    }

    // Spilled u64 -> fp sticky-bit cases from §4.3.4:
    calls.push(c(
        "spilled_u64_f32",
        ArgSpec::I64(0x8000_0080_0000_0001u64 as i64),
    ));
    calls.push(c(
        "spilled_u64_f32",
        ArgSpec::I64(0x8000_0080_0000_0000u64 as i64),
    ));
    calls.push(c(
        "spilled_u64_f64",
        ArgSpec::I64(0x8000_0000_0000_0401u64 as i64),
    ));
    calls.push(c(
        "spilled_u64_f64",
        ArgSpec::I64(0x8000_0000_0000_0400u64 as i64),
    ));

    // -0.0 / +0.0 exact min/max + arithmetic NaN outcome set checks:
    calls.push(c("min32_p0", ArgSpec::F32((-0.0f32).to_bits())));
    calls.push(c("max32_n0", ArgSpec::F32(0.0f32.to_bits())));
    calls.push(OracleCall {
        export: "min32_p0".into(),
        arg: ArgSpec::F32(0x7f80_0001),
        ret_mode: RetMode::ArithNanF32,
    });
    calls.push(OracleCall {
        export: "max32_n0".into(),
        arg: ArgSpec::F32(0x7fc1_2345),
        ret_mode: RetMode::ArithNanF32,
    });
    calls.push(OracleCall {
        export: "min64_p0".into(),
        arg: ArgSpec::F64(0x7ff0_0000_0000_0001),
        ret_mode: RetMode::ArithNanF64,
    });
    calls.push(OracleCall {
        export: "add64_1".into(),
        arg: ArgSpec::F64(0x7ff0_0000_0000_0005),
        ret_mode: RetMode::ArithNanF64,
    });
    calls.push(c("sign32_exact", ArgSpec::F32(0xffc1_2345))); // payload preserved bit-for-bit!
    calls.push(c("fcmp64_mask", ArgSpec::F64(0x7ff8_0000_0000_0000))); // NaN -> only NE bit set (0b000010 = 2)
    calls.push(c("fcmp64_mask", ArgSpec::F64(1.0f64.to_bits())));

    assert_oracle_matrix("trunc_fp", &wasm, &calls, &[], &[]);
}

// ---- Suite 6: Stage 2 optimizations differential oracle (magic div/rem, inline <=64B copy/fill,
//               CmpSelect GP+FP+NaN, 10 live f64 across direct + host calls, inlining, wrap safety) ----

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_stage2_magic_div_inline_copy_fill_cmpselect_callee_xmm_and_wrap() {
    // Host import 0: env::bump(i32) -> (i32) (returns arg + 10 via oracle harness)
    let mut imp_p = vec![1];
    enc_str(&mut imp_p, "env");
    enc_str(&mut imp_p, "bump");
    imp_p.push(0);
    leb_u32(&mut imp_p, 0);

    // f1 (type 0: (i32)->(i32)): internal pure small leaf helper (inlined + elided!)
    let b1 = vec![0x20, 0, 0x41, 7, 0x6c, 0x41, 13, 0x6a];

    // f2 (type 0: (i32)->(i32)): magic const div_s/div_u/rem_s/rem_u across non-pow2 & pow2 & negative divisors
    let mut b2 = vec![0x41, 0]; // acc
    for (op, d) in [
        (0x6du8, 3i32),
        (0x6d, -3),
        (0x6d, 5),
        (0x6d, -7),
        (0x6d, 10),
        (0x6d, -100),
        (0x6d, 0x4000_0001),
        (0x6e, 3),
        (0x6e, 5),
        (0x6e, 7),
        (0x6e, 10),
        (0x6e, 100),
        (0x6e, 0x4000_0001),
        (0x6f, 3),
        (0x6f, -3),
        (0x6f, 7),
        (0x6f, -10),
        (0x6f, -1),
        (0x6f, 0x4000_0001),
        (0x70, 3),
        (0x70, 7),
        (0x70, 10),
        (0x70, 100),
        (0x70, 0x4000_0001),
    ] {
        b2.push(0x41);
        leb_i32(&mut b2, 31);
        b2.push(0x6c); // acc *= 31
        b2.extend_from_slice(&[0x20, 0, 0x41]);
        leb_i32(&mut b2, d);
        b2.push(op);
        b2.push(0x73); // acc ^= res
    }
    // Also chain inlined f1!
    b2.extend_from_slice(&[0x20, 0, 0x10, 1, 0x73]);

    // f3 (type 1: (i64)->(i64)): 64-bit magic const div/rem across positive/negative/large divisors
    let mut b3 = vec![0x42, 0];
    for (op, d) in [
        (0x7fu8, 3i64),
        (0x7f, -3),
        (0x7f, 7),
        (0x7f, -10),
        (0x7f, 100),
        (0x80, 3),
        (0x80, 7),
        (0x80, 10),
        (0x80, 1000),
        (0x81, 3),
        (0x81, -7),
        (0x81, -1),
        (0x81, 100),
        (0x82, 3),
        (0x82, 7),
        (0x82, 10),
        (0x82, 1000),
    ] {
        b3.push(0x42);
        leb_i64(&mut b3, 31);
        b3.push(0x7e);
        b3.extend_from_slice(&[0x20, 0, 0x42]);
        leb_i64(&mut b3, d);
        b3.push(op);
        b3.push(0x85);
    }

    // f4 (type 0: (i32)->(i32)): inline <=64B memory.copy (all sizes 0..=64, forward & backward overlaps!) + memory.fill!
    let mut b4 = Vec::new();
    // Fill 0..256 with deterministic bytes `i*3+1`, run overlapping copy & fill per `arg` length class, hash 0..256!
    b4.extend_from_slice(&[0x41, 0, 0x21, 1]); // i = 0
    b4.extend_from_slice(&[0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x41]);
    leb_i32(&mut b4, 256);
    b4.extend_from_slice(&[
        0x4f, 0x0d, 1, 0x20, 1, 0x20, 1, 0x41, 3, 0x6c, 0x20, 0, 0x6a, 0x3a, 0, 0, 0x20, 1, 0x41,
        1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b,
    ]);
    // Run every tricky inline length (both backward overlap dst=src+shift and forward overlap dst=src-shift) + fill!
    for &(len, bwd_shift, fwd_shift) in &[
        (0i32, 0i32, 0i32),
        (1, 1, 1),
        (2, 1, 1),
        (3, 1, 2),
        (4, 2, 1),
        (5, 3, 2),
        (7, 3, 4),
        (8, 4, 3),
        (9, 5, 4),
        (15, 7, 6),
        (16, 8, 7),
        (17, 9, 8),
        (24, 7, 9),
        (31, 15, 11),
        (32, 16, 15),
        (33, 5, 7),
        (40, 13, 11),
        (48, 17, 15),
        (49, 19, 13),
        (57, 23, 17),
        (64, 15, 19),
    ] {
        // Backward overlap: dst = 64 + bwd_shift, src = 64, len
        b4.push(0x41);
        leb_i32(&mut b4, 64 + bwd_shift);
        b4.push(0x41);
        leb_i32(&mut b4, 64);
        b4.push(0x41);
        leb_i32(&mut b4, len);
        b4.extend_from_slice(&[0xfc, 0x0a, 0, 0]);
        // Forward overlap: dst = 64 - fwd_shift, src = 64, len
        b4.push(0x41);
        leb_i32(&mut b4, 64 - fwd_shift);
        b4.push(0x41);
        leb_i32(&mut b4, 64);
        b4.push(0x41);
        leb_i32(&mut b4, len);
        b4.extend_from_slice(&[0xfc, 0x0a, 0, 0]);
        // Inline fill at 160 with value `(len ^ arg)`
        b4.push(0x41);
        leb_i32(&mut b4, 160);
        b4.push(0x20);
        b4.push(0);
        b4.push(0x41);
        leb_i32(&mut b4, len);
        b4.push(0x73);
        b4.push(0x41);
        leb_i32(&mut b4, len);
        b4.extend_from_slice(&[0xfc, 0x0b, 0]);
    }
    // Hash mem[0..256] into i32 result!
    b4.extend_from_slice(&[0x41, 0, 0x21, 1, 0x41, 0, 0x21, 2]);
    b4.extend_from_slice(&[0x02, 0x40, 0x03, 0x40, 0x20, 1, 0x41]);
    leb_i32(&mut b4, 256);
    b4.extend_from_slice(&[
        0x4f, 0x0d, 1, 0x20, 2, 0x41, 31, 0x6c, 0x20, 1, 0x2d, 0, 0, 0x6a, 0x21, 2, 0x20, 1, 0x41,
        1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b, 0x20, 2,
    ]);

    // f5 (type 2: (f64)->(i32)): CmpSelect for ALL 6 FP comparisons (including unordered NaN!) with BOTH GP & FP select!
    let mut b5 = vec![0x41, 0]; // acc = 0
    for (bit, op) in [0x61u8, 0x62, 0x63, 0x64, 0x65, 0x66]
        .into_iter()
        .enumerate()
    {
        // GP CmpSelect: select(10 + bit, 20 + bit, f64.cmp(x, 1.5))
        b5.push(0x41);
        leb_i32(&mut b5, 10 + bit as i32);
        b5.push(0x41);
        leb_i32(&mut b5, 20 + bit as i32);
        b5.push(0x20);
        b5.push(0);
        b5.push(0x44);
        b5.extend_from_slice(&1.5f64.to_bits().to_le_bytes());
        b5.push(op);
        b5.push(0x1b); // select
        b5.extend_from_slice(&[0x41, (bit * 3) as u8, 0x74, 0x73]); // (sel << bit*3) ^ acc
        // FP CmpSelect: select(3.0, -5.0, f64.cmp(x, 1.5)) -> trunc_sat_s -> xor
        b5.push(0x44);
        b5.extend_from_slice(&3.0f64.to_bits().to_le_bytes());
        b5.push(0x44);
        b5.extend_from_slice(&(-5.0f64).to_bits().to_le_bytes());
        b5.push(0x20);
        b5.push(0);
        b5.push(0x44);
        b5.extend_from_slice(&1.5f64.to_bits().to_le_bytes());
        b5.push(op);
        b5.push(0x1b); // select f64
        b5.extend_from_slice(&[0xfc, 0x02, 0x73]); // i32.trunc_sat_f64_s ^ acc
    }

    // f6 (type 3: (f64)->(f64)): 10 live f64 values surviving BOTH a direct Wasm call (f7) AND host import 0!
    // f7 (type 3: (f64)->(f64)): non-inlined FP callee clobbering Xmm0..Xmm13 (computes 14 live f64s!)
    let mut b7 = Vec::new();
    for i in 1..=14u32 {
        b7.push(0x20);
        b7.push(0);
        b7.push(0x44);
        b7.extend_from_slice(&(i as f64 * 1.125).to_bits().to_le_bytes());
        b7.push(0xa0); // f64.add
        b7.push(0x21);
        leb_u32(&mut b7, i);
    }
    b7.push(0x20);
    b7.push(1);
    for i in 2..=14u32 {
        b7.push(0x20);
        leb_u32(&mut b7, i);
        b7.push(0xa0);
    }
    // Pad to >50 insts so f7 is NOT inlined (actually exercises callee-saved Xmm8..Xmm13 across a real call!).
    for _ in 0..10 {
        b7.push(0x44);
        b7.extend_from_slice(&0.5f64.to_bits().to_le_bytes());
        b7.push(0xa0);
    }

    let mut b6 = Vec::new();
    for i in 1..=10u32 {
        b6.push(0x20);
        b6.push(0);
        b6.push(0x44);
        b6.extend_from_slice(&(i as f64 * 0.25 + 1.0).to_bits().to_le_bytes());
        b6.push(0xa2); // f64.mul
        b6.push(0x21);
        leb_u32(&mut b6, i);
    }
    // Call direct f7 (clobbering caller+callee XMM regs!) AND host import 0 (HELPER_HOST_CALL sub rsp, 120!)
    b6.extend_from_slice(&[0x20, 0, 0x10, 7, 0x21, 11]); // r_dir = f7(x)
    b6.extend_from_slice(&[0x41, 5, 0x10, 0, 0xb7, 0x20, 11, 0xa0, 0x21, 11]); // r_dir += f64(bump(5))
    // Now sum all 10 live f64 locals + r_dir!
    b6.extend_from_slice(&[0x20, 11]);
    for i in 1..=10u32 {
        b6.push(0x20);
        leb_u32(&mut b6, i);
        b6.push(0xa0);
    }

    // f8 (type 0: (i32)->(i32)): wrap-around addressing check in unbounded 4 GiB memory!
    // Stores 0x55667788 at offset 8, then loads (arg + 16) with memarg offset 0; for arg = -8 (0xffff_fff8),
    // u32 wrap gives 8 -> MUST return 0x55667788, NOT trap OOB!
    let mut b8 = vec![0x41, 8, 0x41];
    leb_i32(&mut b8, 0x5566_7788);
    b8.extend_from_slice(&[0x36, 2, 0]);
    // Dominating load at offset 0 (not using arg, or conditional) + load(arg + 16):
    b8.extend_from_slice(&[0x20, 0, 0x41, 16, 0x6a, 0x28, 2, 0]);

    let wasm = wasm_module(&[
        type_sec(&[
            (&[0x7f], &[0x7f]), // 0
            (&[0x7e], &[0x7e]), // 1
            (&[0x7c], &[0x7f]), // 2
            (&[0x7c], &[0x7c]), // 3
        ]),
        section(2, &imp_p),
        func_sec(&[0, 0, 1, 0, 2, 3, 3, 0]), // f1..f8
        section(5, &[1, 0x00, 1]),           // unbounded 4 GiB max memory!
        export_sec(&[
            ("wtime:memory", 2, 0),
            ("magic32", 0, 2),
            ("magic64", 0, 3),
            ("copyfill", 0, 4),
            ("cmpselect_fp", 0, 5),
            ("live_xmm10", 0, 6),
            ("wrap_load", 0, 8),
        ]),
        code_sec(&[
            enc_body(&[], &b1),
            enc_body(&[], &b2),
            enc_body(&[], &b3),
            enc_body(&[(2, 0x7f)], &b4),
            enc_body(&[], &b5),
            enc_body(&[(11, 0x7c)], &b6),
            enc_body(&[(14, 0x7c)], &b7),
            enc_body(&[], &b8),
        ]),
    ]);

    let calls = vec![
        c("magic32", ArgSpec::I32(0)),
        c("magic32", ArgSpec::I32(1)),
        c("magic32", ArgSpec::I32(-1)),
        c("magic32", ArgSpec::I32(1234567)),
        c("magic32", ArgSpec::I32(-1234567)),
        c("magic32", ArgSpec::I32(i32::MIN)),
        c("magic32", ArgSpec::I32(i32::MAX)),
        c("magic64", ArgSpec::I64(0)),
        c("magic64", ArgSpec::I64(-1)),
        c("magic64", ArgSpec::I64(i64::MIN)),
        c("magic64", ArgSpec::I64(i64::MAX)),
        c("magic64", ArgSpec::I64(-9_876_543_210)),
        c("copyfill", ArgSpec::I32(7)),
        c("copyfill", ArgSpec::I32(131)),
        c("cmpselect_fp", ArgSpec::F64(0.0f64.to_bits())),
        c("cmpselect_fp", ArgSpec::F64((-0.0f64).to_bits())),
        c("cmpselect_fp", ArgSpec::F64(1.5f64.to_bits())),
        c("cmpselect_fp", ArgSpec::F64(2.5f64.to_bits())),
        c("cmpselect_fp", ArgSpec::F64(f64::NAN.to_bits())),
        c("cmpselect_fp", ArgSpec::F64(0x7ff0_0000_0000_0001)), // sNaN
        c("live_xmm10", ArgSpec::F64(3.5f64.to_bits())),
        c("live_xmm10", ArgSpec::F64((-7.25f64).to_bits())),
        c("wrap_load", ArgSpec::I32(-8)), // 0xffff_fff8 + 16 wraps u32 -> 8!
        c("wrap_load", ArgSpec::I32(-16)), // wraps u32 -> 0
    ];
    assert_oracle_matrix("stage2_opt", &wasm, &calls, &[], &[(0, 256)]);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_stage6_narrow_eq_loops_mul_strength_and_upper32_zero() {
    // 1. `narrow_equality_filtered_loops` exhaustive edge-case matrix:
    //    - f0(packed): 1-key loop `for v in init..limit { if v == k1 { acc = acc * 31 + v + 7; mem[64 + v] = v + 1 } }`
    //      where init = packed & 0xff, limit = (packed >> 8) & 0xff, k1 = (packed >> 16) & 0xff.
    //    - f1(packed): 2-key loop `for v in init..limit { if v == k1 || v == k2 { acc = acc * 131 + v + 3; mem[320 + cnt] = v; cnt += 1 } }`
    //      where init = packed & 0xf, limit = (packed >> 4) & 0xf, k1 = (packed >> 8) & 0xf, k2 = (packed >> 12) & 0xf.
    //      Strictly tests ascending visit order (`k1 > k2`), deduplication (`k1 == k2`), out-of-range keys (`< init` or `>= limit`),
    //      empty range (`limit <= init`), and 1-element range (`limit == init + 1`)!
    //    - f2(packed): `do-while` loop (NO entry guard!) `v = init; do { if v == k1 { acc += v + 100 }; v += 1 } while v <u limit`
    //      with `init >= limit` (must STILL execute iteration `v = init` when `k1 == init`, MUST NOT be mis-narrowed!).
    //    - f3(packed): side-effecting + trapping 2-key loop writing `mem[65530 + v] = 0x55`:
    //      when `k1 = 8` (OOB!) and `k2 = 2` (in bounds!), ascending order MUST write `mem[65532] = 0x55` first then trap on `v = 8`;
    //      when `k1 = 2` and `k2 = 8`, same exact partial write + OOB trap!
    // 2. Strength-reduced constant multiplies (`emit_mul_imm`) for all 24 small constants in both i32 and i64.
    // 3. `val_upper32_zero` elision safety on `i32.wrap_i64` / `i64.extend_i32_u` with both clean & dirty upper 32 bits.

    // f0(packed: i32) -> i32: 1-key filtered loop
    let mut b0 = Vec::new();
    // l1=init, l2=limit, l3=k1, l4=v, l5=acc
    b0.extend_from_slice(&[0x20, 0, 0x41]);
    leb_i32(&mut b0, 0xff);
    b0.extend_from_slice(&[0x71, 0x22, 1, 0x21, 4]); // init = v = packed & 0xff
    b0.extend_from_slice(&[0x20, 0, 0x41, 8, 0x76, 0x41]);
    leb_i32(&mut b0, 0xff);
    b0.extend_from_slice(&[0x71, 0x21, 2]); // limit
    b0.extend_from_slice(&[0x20, 0, 0x41, 16, 0x76, 0x41]);
    leb_i32(&mut b0, 0xff);
    b0.extend_from_slice(&[0x71, 0x21, 3]); // k1
    b0.extend_from_slice(&[0x41, 1, 0x21, 5]); // acc = 1
    b0.extend_from_slice(&[
        0x02, 0x40, 0x03, 0x40, 0x20, 4, 0x20, 2, 0x4f, 0x0d, 1, // if v >=u limit break
        0x20, 4, 0x20, 3, 0x46, 0x04, 0x40, // if v == k1
        0x20, 5, 0x41, 31, 0x6c, 0x20, 4, 0x6a, 0x41, 7, 0x6a, 0x21,
        5, // acc = acc*31 + v + 7
        0x20, 4, 0x41, 64, 0x6a, 0x20, 4, 0x41, 1, 0x6a, 0x3a, 0, 0,    // mem[64+v] = v+1
        0x0b, // end if
        0x20, 4, 0x41, 1, 0x6a, 0x21, 4, 0x0c, 0, 0x0b, 0x0b, 0x20, 5,
    ]);

    // f1(packed: i32) -> i32: 2-key filtered loop
    let mut b1 = Vec::new();
    // l1=init, l2=limit, l3=k1, l4=k2, l5=v, l6=acc, l7=cnt
    b1.extend_from_slice(&[
        0x20, 0, 0x41, 15, 0x71, 0x22, 1, 0x21, 5, // init = v
        0x20, 0, 0x41, 4, 0x76, 0x41, 15, 0x71, 0x21, 2, // limit
        0x20, 0, 0x41, 8, 0x76, 0x41, 15, 0x71, 0x21, 3, // k1
        0x20, 0, 0x41, 12, 0x76, 0x41, 15, 0x71, 0x21, 4, // k2
        0x41, 5, 0x21, 6, // acc = 5
        0x41, 0, 0x21, 7, // cnt = 0
        0x02, 0x40, 0x03, 0x40, 0x20, 5, 0x20, 2, 0x4f, 0x0d, 1, // if v >=u limit break
        0x20, 5, 0x20, 3, 0x46, 0x20, 5, 0x20, 4, 0x46, 0x72, // (v == k1) | (v == k2)
        0x04, 0x40, // if
        0x20, 6, 0x41,
    ]);
    leb_i32(&mut b1, 131);
    b1.extend_from_slice(&[0x6c, 0x20, 5, 0x6a, 0x41, 3, 0x6a, 0x21, 6]); // acc = acc*131 + v + 3
    b1.extend_from_slice(&[0x20, 7, 0x41]);
    leb_i32(&mut b1, 320);
    b1.extend_from_slice(&[0x6a, 0x20, 5, 0x3a, 0, 0]); // mem[320 + cnt] = v
    b1.extend_from_slice(&[
        0x20, 7, 0x41, 1, 0x6a, 0x21, 7,    // cnt += 1
        0x0b, // end if
        0x20, 5, 0x41, 1, 0x6a, 0x21, 5, 0x0c, 0, 0x0b, 0x0b, 0x20, 6, 0x20, 7, 0x41, 24, 0x74,
        0x73,
    ]);

    // f2(packed: i32) -> i32: unguarded do-while loop (init = packed & 0xf, limit = (packed>>4)&0xf, k1 = (packed>>8)&0xf)
    let b2 = vec![
        0x20, 0, 0x41, 15, 0x71, 0x21, 1, // v = init
        0x20, 0, 0x41, 4, 0x76, 0x41, 15, 0x71, 0x21, 2, // limit
        0x20, 0, 0x41, 8, 0x76, 0x41, 15, 0x71, 0x21, 3, // k1
        0x41, 0, 0x21, 4, // acc = 0
        0x03, 0x40, // loop (do-while: body runs BEFORE check!)
        0x20, 1, 0x20, 3, 0x46, 0x04, 0x40, 0x20, 4, 0x20, 1, 0x6a, 0x41, 0xe4, 0x00, 0x6a, 0x21,
        4, // acc += v + 100
        0x0b, 0x20, 1, 0x41, 1, 0x6a, 0x22, 1, 0x20, 2, 0x49, 0x0d, 0, // br_if (v <u limit) 0
        0x0b, 0x20, 4,
    ];

    // f3(packed: i32) -> i32: 2-key loop writing mem[65530 + v] = v + 0x50 (traps OOB for v >= 6!)
    // k1 = packed & 0xf, k2 = (packed >> 4) & 0xf, limit = 12
    let mut b3 = vec![
        0x20, 0, 0x41, 15, 0x71, 0x21, 1, // k1
        0x20, 0, 0x41, 4, 0x76, 0x41, 15, 0x71, 0x21, 2, // k2
        0x41, 0, 0x21, 3, // v = 0
        0x41, 0, 0x21, 4, // acc = 0
        0x02, 0x40, 0x03, 0x40, 0x20, 3, 0x41, 12, 0x4f, 0x0d, 1, // if v >=u 12 break
        0x20, 3, 0x20, 1, 0x46, 0x20, 3, 0x20, 2, 0x46, 0x72, // v == k1 || v == k2
        0x04, 0x40, 0x20, 3, 0x41,
    ];
    leb_i32(&mut b3, 65530);
    b3.extend_from_slice(&[0x6a, 0x20, 3, 0x41]);
    leb_i32(&mut b3, 0x50);
    b3.extend_from_slice(&[0x6a, 0x3a, 0, 0]); // mem[65530 + v] = v + 0x50
    b3.extend_from_slice(&[
        0x20, 4, 0x41, 17, 0x6c, 0x20, 3, 0x6a, 0x21, 4, 0x0b, 0x20, 3, 0x41, 1, 0x6a, 0x21, 3,
        0x0c, 0, 0x0b, 0x0b, 0x20, 4,
    ]);

    // f4(x: i32) -> i32: strength-reduced constant i32 multiplies across all 24 small multipliers
    // (both `dst == src` chain and `dst != src` from live `x`)
    let mults = [
        3i32, 5, 6, 7, 9, 10, 12, 15, 17, 18, 20, 24, 25, 27, 31, 33, 36, 40, 45, 48, 63, 65, 72,
        81,
    ];
    let mut b4 = vec![0x20, 0, 0x21, 1]; // acc = x
    for &m in &mults {
        // acc = (acc * m) ^ (x * m)
        b4.extend_from_slice(&[0x20, 1, 0x41]);
        leb_i32(&mut b4, m);
        b4.extend_from_slice(&[0x6c, 0x20, 0, 0x41]);
        leb_i32(&mut b4, m);
        b4.extend_from_slice(&[0x6c, 0x73, 0x21, 1]);
    }
    b4.extend_from_slice(&[0x20, 1]);

    // f5(x: i64) -> i64: strength-reduced constant i64 multiplies + `val_upper32_zero` wrap/extend checks!
    // Tests:
    //  a) all 24 small i64 multipliers with wraparound;
    //  b) `i64.extend_i32_u(i32.wrap_i64(x))` where `x` has dirty high 32 bits (MUST zero upper 32 bits!);
    //  c) `i64.extend_i32_u(i32.wrap_i64(x >>u 32))` where input IS already upper32_zero (elidable!);
    //  d) `i64.extend_i32_u(i32.load[0])` + `i32.wrap_i64(i64.extend_i32_u(y))` used as address.
    let mut b5 = vec![0x20, 0, 0x21, 1]; // acc = x
    for &m in &mults {
        b5.extend_from_slice(&[0x20, 1, 0x42]);
        leb_i32(&mut b5, m);
        b5.extend_from_slice(&[0x7e, 0x20, 0, 0x42]);
        leb_i32(&mut b5, m);
        b5.extend_from_slice(&[0x7e, 0x85, 0x21, 1]);
    }
    // b) dirty high bits wrap -> extend_u (must clear high 32 bits!)
    b5.extend_from_slice(&[0x20, 1, 0x20, 0, 0xa7, 0xad, 0x85, 0x21, 1]);
    // c) clean upper32_zero (`x >>u 32`) wrap -> extend_u
    b5.extend_from_slice(&[0x20, 1, 0x20, 0, 0x42, 32, 0x88, 0xa7, 0xad, 0x7c, 0x21, 1]);
    // d) negative i32 sign-extended to i64 (`0xffff_ffff_8000_0001`), wrapped then extended_u (MUST NOT elide!)
    b5.extend_from_slice(&[
        0x20, 1, 0x20, 0, 0xa7,
        0xac, // i64.extend_i32_s -> dirty upper 32 bits if bit 31 set!
        0xa7, // i32.wrap_i64
        0xad, // i64.extend_i32_u -> upper 32 bits MUST be 0!
        0x85, 0x21, 1, 0x20, 1,
    ]);

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f]), (&[0x7e], &[0x7e])]),
        func_sec(&[0, 0, 0, 0, 0, 1]),
        section(5, &[1, 0x01, 1, 1]),
        export_sec(&[
            ("wtime:memory", 2, 0),
            ("narrow_1k", 0, 0),
            ("narrow_2k", 0, 1),
            ("dowhile_1k", 0, 2),
            ("narrow_2k_trap", 0, 3),
            ("mul_i32", 0, 4),
            ("mul_and_u32z_i64", 0, 5),
        ]),
        code_sec(&[
            enc_body(&[(5, 0x7f)], &b0),
            enc_body(&[(7, 0x7f)], &b1),
            enc_body(&[(4, 0x7f)], &b2),
            enc_body(&[(4, 0x7f)], &b3),
            enc_body(&[(1, 0x7f)], &b4),
            enc_body(&[(1, 0x7e)], &b5),
        ]),
    ]);

    let mut calls = Vec::new();
    // f0: (init, limit, k1)
    for (init, limit, k1) in [
        (0, 0, 0),
        (0, 1, 0),
        (0, 1, 1),
        (0, 10, 0),
        (0, 10, 5),
        (0, 10, 9),
        (0, 10, 10),
        (5, 12, 4),
        (5, 12, 5),
        (5, 12, 8),
        (5, 12, 11),
        (5, 12, 12),
        (10, 5, 10),
    ] {
        calls.push(c(
            "narrow_1k",
            ArgSpec::I32(init | (limit << 8) | (k1 << 16)),
        ));
    }
    // f1: (init, limit, k1, k2)
    for (init, limit, k1, k2) in [
        (0, 0, 0, 0),
        (0, 1, 0, 0),
        (0, 1, 0, 1),
        (0, 10, 2, 7),  // k1 < k2
        (0, 10, 7, 2),  // k1 > k2 (ascending order!)
        (0, 10, 5, 5),  // k1 == k2 (dedup!)
        (3, 10, 1, 8),  // k1 < init, k2 in range
        (3, 10, 8, 1),  // k1 in range, k2 < init
        (3, 10, 4, 12), // k1 in range, k2 >= limit
        (3, 10, 12, 4), // k1 >= limit, k2 in range
        (3, 10, 1, 12), // both out of range
        (3, 10, 3, 9),  // both exact boundaries
        (3, 10, 9, 3),  // reversed exact boundaries
        (8, 3, 8, 9),   // init > limit -> 0 iters
    ] {
        calls.push(c(
            "narrow_2k",
            ArgSpec::I32(init | (limit << 4) | (k1 << 8) | (k2 << 12)),
        ));
    }
    // f2: unguarded do-while with init >= limit AND init < limit
    for (init, limit, k1) in [
        (5, 0, 5),
        (5, 3, 5),
        (5, 5, 5),
        (5, 5, 4),
        (2, 7, 4),
        (2, 7, 2),
    ] {
        calls.push(c(
            "dowhile_1k",
            ArgSpec::I32(init | (limit << 4) | (k1 << 8)),
        ));
    }
    // f3: trapping 2-key ordering (`k1 > k2` where larger traps -> smaller MUST commit first!)
    for (k1, k2) in [(1, 4), (4, 1), (3, 3), (8, 2), (2, 8), (9, 7)] {
        calls.push(c("narrow_2k_trap", ArgSpec::I32(k1 | (k2 << 4))));
    }
    // f4: i32 multiplies
    for x in [0, 1, -1, 7, -13, 0x1234_5678, i32::MIN, i32::MAX] {
        calls.push(c("mul_i32", ArgSpec::I32(x)));
    }
    // f5: i64 multiplies + upper32_zero wrap/extend
    for x in [
        0i64,
        1,
        -1,
        0x1234_5678_9abc_def0,
        (1i64 << 32) | 0x8000_0001,
        i64::MIN,
        i64::MAX,
    ] {
        calls.push(c("mul_and_u32z_i64", ArgSpec::I64(x)));
    }
    assert_oracle_matrix(
        "stage6_narrow_mul_u32z",
        &wasm,
        &calls,
        &[],
        &[(64, 32), (320, 16), (65530, 6)],
    );

    // Also verify `fixtures/graph_bfs.wasm` end-to-end against `wtime_runtime` interpreter on
    // BOTH cold initial memory (full BFS) and repeated calls!
    let bfs_wasm = std::fs::read(
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/graph_bfs.wasm"),
    )
    .expect("read fixtures/graph_bfs.wasm");
    let bfs_calls = vec![
        c("run", ArgSpec::I32(0)),
        c("run", ArgSpec::I32(1)),
        c("run", ArgSpec::I32(16)),
        c("run", ArgSpec::I32(64)),
        c("run", ArgSpec::I32(128)),
        c("run", ArgSpec::I32(1024)),
        c("run", ArgSpec::I32(1024)),
    ];
    assert_oracle_matrix("stage6_graph_bfs_fixture", &bfs_wasm, &bfs_calls, &[], &[]);
}
