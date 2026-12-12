use super::helpers::{ArgSpec, OracleCall, RetMode, assert_oracle_matrix, c};
use super::{
    build_exception_handling_test_wasm, build_multi_memory_test_wasm,
    build_wide_arithmetic_test_wasm,
};
use crate::x64::tests_unit::{
    code_sec, enc_body, export_sec, func_sec, leb_i32, leb_i64, section, type_sec, wasm_module,
};

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_stage2_audit_regressions_magic64_rem_deep_blocks_and_dead_br_table() {
    // 1. f0: (i64)->(i64): `(x + 1) rem_u 10` where `x + 1` dies in Rax (clobbered by `mul`)!
    let b0 = vec![0x20, 0, 0x42, 1, 0x7c, 0x42, 10, 0x82];
    // 2. f1: (i64)->(i64): `(x + 1) rem_s -7` where `x + 1` dies in Rax (clobbered by `imul`)!
    let mut b1 = vec![0x20, 0, 0x42, 1, 0x7c, 0x42];
    leb_i64(&mut b1, -7);
    b1.push(0x81);
    // 3. f2: (i32)->(i32): 72 nested `(block (result i32) ...)` containing `(if (local.get 0) (then (nop)))`
    //    and returning `(i32.add (local.get 0) (i32.const 99))` -> >64-hop reverse merge chain!
    let mut b2 = Vec::new();
    for _ in 0..72 {
        b2.extend_from_slice(&[0x02, 0x7f]); // block (result i32)
    }
    b2.extend_from_slice(&[0x20, 0, 0x04, 0x40, 0x01, 0x0b]); // if (arg) { nop }
    b2.extend_from_slice(&[0x20, 0, 0x41]);
    leb_i32(&mut b2, 99);
    b2.push(0x6a); // arg + 99
    b2.extend(std::iter::repeat_n(0x0b, 72)); // end 72 blocks
    // 4. f3: helper(flag, x): if (flag) { x + 5 } else { x * 3 }
    let b3 = vec![
        0x20, 0, 0x04, 0x7f, 0x20, 1, 0x41, 5, 0x6a, 0x05, 0x20, 1, 0x41, 3, 0x6c, 0x0b,
    ];
    // 5. f4: (i32)->(i32): dead `if (0) { block { br_table 0 1 (arg) } }` (pruned in first rebuild)
    //    followed by `call f3(0, arg)` (inlined, folded dead -> triggers second rebuild_cfg_and_prune!).
    let b4 = vec![
        0x41, 0, 0x04, 0x40, // if (0)
        0x02, 0x40, // block
        0x20, 0, 0x0e, 1, 0, 1,    // br_table [0] default=1
        0x0b, // end block
        0x0b, // end if
        0x41, 0, 0x20, 0, 0x10, 3, // call f3(0, arg)
    ];

    let wasm = wasm_module(&[
        type_sec(&[
            (&[0x7e], &[0x7e]),       // 0: (i64)->(i64)
            (&[0x7f], &[0x7f]),       // 1: (i32)->(i32)
            (&[0x7f, 0x7f], &[0x7f]), // 2: (i32, i32)->(i32)
        ]),
        func_sec(&[0, 0, 1, 2, 1]),
        export_sec(&[
            ("rem_u64_rax", 0, 0),
            ("rem_s64_rax", 0, 1),
            ("deep72_blocks", 0, 2),
            ("dead_brt_double_rebuild", 0, 4),
        ]),
        code_sec(&[
            enc_body(&[], &b0),
            enc_body(&[], &b1),
            enc_body(&[], &b2),
            enc_body(&[], &b3),
            enc_body(&[], &b4),
        ]),
    ]);

    let calls = vec![
        c("rem_u64_rax", ArgSpec::I64(24)),
        c("rem_u64_rax", ArgSpec::I64(0)),
        c("rem_u64_rax", ArgSpec::I64(-2)),
        c("rem_u64_rax", ArgSpec::I64(i64::MAX - 1)),
        c("rem_s64_rax", ArgSpec::I64(24)),
        c("rem_s64_rax", ArgSpec::I64(-25)),
        c("rem_s64_rax", ArgSpec::I64(i64::MIN)),
        c("rem_s64_rax", ArgSpec::I64(i64::MAX - 1)),
        c("deep72_blocks", ArgSpec::I32(0)),
        c("deep72_blocks", ArgSpec::I32(17)),
        c("dead_brt_double_rebuild", ArgSpec::I32(0)),
        c("dead_brt_double_rebuild", ArgSpec::I32(11)),
    ];
    assert_oracle_matrix("stage2_audit_regressions", &wasm, &calls, &[], &[]);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_stage3_undo_if_forwarding_guarded_licm_bmi2_and_holes() {
    // f0(x: i32) -> i32: nested if/else, implicit else, loop-inside-if, unreachable-arm-in-if
    // exercising the O(writes) `local_undo` SSA builder across all local mutation opcodes.
    let mut b0 = Vec::new();
    // l1 = x * 3 + 1; l2 = x ^ 0x55; l3 = 7
    b0.extend_from_slice(&[0x20, 0, 0x41, 3, 0x6c, 0x41, 1, 0x6a, 0x21, 1]);
    b0.extend_from_slice(&[0x20, 0, 0x41]);
    leb_i32(&mut b0, 0x55);
    b0.extend_from_slice(&[0x73, 0x21, 2, 0x41, 7, 0x21, 3]);
    // Outer if (x & 1): mutate l1, nested if (x & 2) { mutate l2; loop 3 times } else { mutate l3 },
    // nested if (x == -999) { l1 = 99; unreachable } (no else!)
    b0.extend_from_slice(&[0x20, 0, 0x41, 1, 0x71, 0x04, 0x40]);
    b0.extend_from_slice(&[0x20, 1, 0x41, 10, 0x6a, 0x22, 1, 0x1a]); // local.tee 1
    b0.extend_from_slice(&[0x20, 0, 0x41, 2, 0x71, 0x04, 0x40]);
    b0.extend_from_slice(&[0x20, 2, 0x41, 17, 0x6a, 0x21, 2]);
    // loop inside if: l4 = 0; loop { l3 += l4; l4 += 1; br_if(l4 < 3) 0 }
    b0.extend_from_slice(&[
        0x41, 0, 0x21, 4, 0x03, 0x40, 0x20, 3, 0x20, 4, 0x6a, 0x21, 3, 0x20, 4, 0x41, 1, 0x6a,
        0x22, 4, 0x41, 3, 0x48, 0x0d, 0, 0x0b,
    ]);
    b0.extend_from_slice(&[0x05, 0x20, 3, 0x41, 33, 0x6b, 0x21, 3, 0x0b]);
    // implicit-else if with unreachable:
    b0.extend_from_slice(&[0x20, 0, 0x41]);
    leb_i32(&mut b0, -999);
    b0.extend_from_slice(&[0x46, 0x04, 0x40, 0x41, 99, 0x21, 1, 0x00, 0x0b]);
    // else of outer if: mutate only l2, leave l1 & l3 at entry values!
    b0.extend_from_slice(&[0x05, 0x20, 2, 0x41, 5, 0x6c, 0x21, 2, 0x0b]);
    // implicit-else outer if (x & 4): mutate l1 only!
    b0.extend_from_slice(&[
        0x20, 0, 0x41, 4, 0x71, 0x04, 0x40, 0x20, 1, 0x41, 13, 0x73, 0x21, 1, 0x0b,
    ]);
    // return l1 * 31 + l2 * 7 + l3
    b0.extend_from_slice(&[
        0x20, 1, 0x41, 31, 0x6c, 0x20, 2, 0x41, 7, 0x6c, 0x6a, 0x20, 3, 0x6a,
    ]);

    // f1(x: i32) -> i32: store-to-load forwarding, disjoint & overlapping stores, i8/i16 narrow forwarding,
    // and MemCopyConst with dominated src check.
    let mut b1 = Vec::new();
    // Store [0]=x, [4]=x^0x1234, reload [0] (disjoint forward!), overwrite [2]=0xab (partial overlap!), reload [0] (must NOT forward!)
    b1.extend_from_slice(&[0x41, 0, 0x20, 0, 0x36, 2, 0]);
    b1.extend_from_slice(&[0x41, 4, 0x20, 0, 0x41]);
    leb_i32(&mut b1, 0x1234);
    b1.extend_from_slice(&[0x73, 0x36, 2, 0]);
    b1.extend_from_slice(&[0x41, 0, 0x28, 2, 0, 0x21, 1]); // l1 = load[0] (forwarded)
    b1.extend_from_slice(&[0x41, 2, 0x41]);
    leb_i32(&mut b1, 0xab);
    b1.extend_from_slice(&[0x3a, 0, 0]); // store8 [2] = 0xab (overlaps [0..4]!)
    b1.extend_from_slice(&[0x41, 0, 0x28, 2, 0, 0x21, 2]); // l2 = load[0] (must see mutated byte 2!)
    // Masked vs unmasked i8 store -> load8_u + load8_s:
    b1.extend_from_slice(&[0x41, 8, 0x20, 0, 0x41]);
    leb_i32(&mut b1, 0xff);
    b1.extend_from_slice(&[0x71, 0x3a, 0, 0]); // store8 [8] = x & 0xff
    b1.extend_from_slice(&[0x41, 8, 0x2d, 0, 0]); // load8_u [8]
    b1.extend_from_slice(&[0x41, 8, 0x2c, 0, 0, 0x6a]); // + load8_s [8]
    b1.extend_from_slice(&[0x41, 12, 0x20, 0, 0x3a, 0, 0]); // store8 [12] = x (unbounded!)
    b1.extend_from_slice(&[0x41, 12, 0x2d, 0, 0, 0x6a]); // + load8_u [12] (must mask!)
    // Dominated src load + MemCopyConst(32, 0, 16) + load[32]
    b1.extend_from_slice(&[0x41, 12, 0x28, 2, 0, 0x1a]);
    b1.extend_from_slice(&[0x41, 32, 0x41, 0, 0x41, 16, 0xfc, 0x0a, 0x00, 0x00]);
    b1.extend_from_slice(&[0x41, 32, 0x28, 2, 0, 0x6a]);
    b1.extend_from_slice(&[0x20, 1, 0x6a, 0x20, 2, 0x73]);

    // f2(d: i32) -> i32: guarded LICM `DivU` & `RemU` with 0-iteration `d == 0` trap-safety!
    // for i in 0..d { sum = sum * 3 + (1000u / d) + (1000u % d) + (i * 5) + (i * 9) + (i << 1) }
    let mut b2 = Vec::new();
    b2.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]);
    b2.extend_from_slice(&[0x20, 1, 0x20, 0, 0x4f, 0x0d, 1]); // if i >=u d break
    b2.extend_from_slice(&[0x20, 2, 0x41, 3, 0x6c]); // sum * 3 (lea!)
    b2.push(0x41);
    leb_i32(&mut b2, 1000);
    b2.extend_from_slice(&[0x20, 0, 0x6e, 0x6a]); // + 1000u / d
    b2.push(0x41);
    leb_i32(&mut b2, 1000);
    b2.extend_from_slice(&[0x20, 0, 0x70, 0x6a]); // + 1000u % d
    b2.extend_from_slice(&[0x20, 1, 0x41, 5, 0x6c, 0x6a]); // + i * 5 (lea!)
    b2.extend_from_slice(&[0x20, 1, 0x41, 9, 0x6c, 0x6a]); // + i * 9 (lea!)
    b2.extend_from_slice(&[0x20, 1, 0x41, 1, 0x74, 0x6a, 0x21, 2]); // + (i << 1) (lea!)
    b2.extend_from_slice(&[
        0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b, 0x20, 2,
    ]);

    // f3(s: i32) -> i32: BMI2 variable shifts (i32 + i64) + constant rotates + live values across shifts
    // + multi-accumulator loop exercising live-range holes!
    let mut b3 = Vec::new();
    // a0..a3 live across all variable shifts so RCX gets allocated on BMI2!
    b3.extend_from_slice(&[0x20, 0, 0x41, 11, 0x6a, 0x21, 1]); // l1
    b3.extend_from_slice(&[0x20, 0, 0x41, 23, 0x6c, 0x21, 2]); // l2
    b3.extend_from_slice(&[0x20, 0, 0x41, 37, 0x73, 0x21, 3]); // l3
    b3.extend_from_slice(&[0x20, 0, 0x41, 53, 0x6b, 0x21, 4]); // l4
    // i32 shl/shr_s/shr_u with dynamic shift count s, plus const rotl 7 / rotr 13:
    b3.extend_from_slice(&[
        0x20, 1, 0x20, 0, 0x74, // l1 << s
        0x20, 2, 0x20, 0, 0x75, 0x73, // ^ (l2 >>s s)
        0x20, 3, 0x20, 0, 0x76, 0x6a, // + (l3 >>u s)
        0x20, 4, 0x41, 7, 0x77, 0x73, // ^ rotl(l4, 7)
        0x20, 1, 0x41, 13, 0x78, 0x6a, // + rotr(l1, 13)
        0x21, 5,
    ]);
    // i64 shl/shr_s/shr_u + const rotl 19 / rotr 41:
    b3.extend_from_slice(&[
        0x20, 2, 0xac, 0x42, 32, 0x86, 0x20, 3, 0xad, 0x84, 0x21, 6, // l6: i64
        0x20, 0, 0xac, 0x21, 7, // l7: i64 shift count
        0x20, 6, 0x20, 7, 0x86, // shl
        0x20, 6, 0x20, 7, 0x87, 0x85, // ^ shr_s
        0x20, 6, 0x20, 7, 0x88, 0x7c, // + shr_u
        0x20, 6, 0x42, 19, 0x89, 0x85, // ^ rotl 19
        0x20, 6, 0x42, 41, 0x8a, 0x7c, // + rotr 41
        0xa7, // i32.wrap_i64
        0x20, 5, 0x73, 0x20, 1, 0x6a, 0x20, 2, 0x6a, 0x20, 3, 0x6a, 0x20, 4, 0x6a,
    ]);

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0, 0, 0]),
        section(5, &[1, 0x01, 1, 2]),
        export_sec(&[
            ("wtime:memory", 2, 0),
            ("undo_if", 0, 0),
            ("mem_fwd", 0, 1),
            ("guarded_div", 0, 2),
            ("bmi2_shifts", 0, 3),
        ]),
        code_sec(&[
            enc_body(&[(4, 0x7f)], &b0),
            enc_body(&[(2, 0x7f)], &b1),
            enc_body(&[(2, 0x7f)], &b2),
            enc_body(&[(5, 0x7f), (2, 0x7e)], &b3),
        ]),
    ]);

    let mut calls = Vec::new();
    for x in [0, 1, 2, 3, 4, 5, 6, 7, -1, -999, i32::MIN, i32::MAX] {
        calls.push(c("undo_if", ArgSpec::I32(x)));
    }
    for x in [0, 1, -1, 0x1234_5678, -0x7654_3210, 0x80, 0xff, 0x180] {
        calls.push(c("mem_fwd", ArgSpec::I32(x)));
    }
    for d in [0, 1, 2, 7, 13, 100] {
        calls.push(c("guarded_div", ArgSpec::I32(d)));
    }
    for s in [0, 1, 7, 31, 32, 33, 63, 64, -1, i32::MIN, i32::MAX] {
        calls.push(c("bmi2_shifts", ArgSpec::I32(s)));
    }
    assert_oracle_matrix("stage3_features", &wasm, &calls, &[], &[(0, 48)]);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_stage3_council_round1_regressions() {
    // f0(x: i32) -> i32: conditional infinite self-loop (`if x == 0 { loop { br 0 } } else { x + 41 }`)
    let b0 = vec![
        0x20, 0, 0x45, 0x04, 0x40, 0x03, 0x40, 0x0c, 0, 0x0b, 0x0b, 0x20, 0, 0x41, 41, 0x6a,
    ];

    // f1(v64: i64) -> i32: i64.store32 with non-zero high 32 bits followed by i32.load
    // used in BOTH arithmetic AND as a linear memory address (catches dirty upper 32 bits!).
    let b1 = vec![
        // seed memory[16] = i32.wrap(v64 >> 32) ^ i32.wrap(v64)
        0x41, 16, 0x20, 0, 0x42, 32, 0x88, 0xa7, 0x20, 0, 0xa7, 0x73, 0x36, 2, 0,
        // i64.store32 [0], v64
        0x41, 0, 0x20, 0, 0x3e, 2, 0,
        // reload as i32 -> local 1 (must NOT forward Ty::I64 `v64`!)
        0x41, 0, 0x28, 2, 0, 0x22, 1, // tee local 1
        // use local 1 as address `(local1 & 12) + 4` to load + combine with local 1
        0x41, 12, 0x71, 0x28, 2, 4, // i32.load [(local1 & 12) + 4]
        0x20, 1, 0x6a,
    ];

    // f2(d: i32) -> i32: guarded-preheader LICM where `exit_bb` directly uses `hdr.params` (`i` and `x`)
    let mut b2 = vec![0x20, 0, 0x41, 7, 0x6c, 0x41, 3, 0x6a, 0x21, 2];
    b2.push(0x41);
    leb_i32(&mut b2, 0x1234);
    b2.extend_from_slice(&[0x21, 1, 0x02, 0x40, 0x03, 0x40]);
    b2.extend_from_slice(&[0x20, 1, 0x20, 0, 0x4f, 0x0d, 1]);
    b2.extend_from_slice(&[0x20, 2, 0x41]);
    leb_i32(&mut b2, 1000);
    b2.extend_from_slice(&[0x20, 0, 0x6e, 0x6a, 0x21, 2]);
    b2.extend_from_slice(&[0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b]);
    b2.extend_from_slice(&[0x20, 1, 0x41]);
    leb_i32(&mut b2, 1000);
    b2.extend_from_slice(&[0x6c, 0x20, 2, 0x6a]);

    // f3(packed: i32) -> i32: unpack d1 = packed & 0xff, d2 = (packed >> 8) & 0xff;
    // nested guarded-preheader LICM loops (`(10000u / d1) / d2`)
    let mut b3 = Vec::new();
    // local 1 = d1, local 2 = d2, local 3 = i2, local 4 = i1, local 5 = acc
    b3.extend_from_slice(&[0x20, 0, 0x41]);
    leb_i32(&mut b3, 0xff);
    b3.extend_from_slice(&[0x71, 0x21, 1]);
    b3.extend_from_slice(&[0x20, 0, 0x41, 8, 0x76, 0x41]);
    leb_i32(&mut b3, 0xff);
    b3.extend_from_slice(&[0x71, 0x21, 2]);
    b3.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]);
    b3.extend_from_slice(&[0x20, 3, 0x20, 2, 0x4f, 0x0d, 1]); // if i2 >=u d2 break outer
    b3.extend_from_slice(&[0x41, 0, 0x21, 4]); // i1 = 0
    b3.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]);
    b3.extend_from_slice(&[0x20, 4, 0x20, 1, 0x4f, 0x0d, 1]); // if i1 >=u d1 break inner
    b3.extend_from_slice(&[0x20, 5, 0x41]);
    leb_i32(&mut b3, 10000);
    b3.extend_from_slice(&[0x20, 1, 0x6e, 0x20, 2, 0x6e, 0x6a, 0x21, 5]);
    b3.extend_from_slice(&[0x20, 4, 0x41, 1, 0x6a, 0x21, 4, 0x0c, 0, 0x0b, 0x0b]);
    b3.extend_from_slice(&[0x20, 3, 0x41, 1, 0x6a, 0x21, 3, 0x0c, 0, 0x0b, 0x0b]);
    b3.extend_from_slice(&[0x20, 5]);

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f]), (&[0x7e], &[0x7f])]),
        func_sec(&[0, 1, 0, 0]),
        section(5, &[1, 0x01, 1, 2]),
        export_sec(&[
            ("wtime:memory", 2, 0),
            ("spin_if", 0, 0),
            ("store32_load32", 0, 1),
            ("licm_exit_hdr", 0, 2),
            ("licm_nested", 0, 3),
        ]),
        code_sec(&[
            enc_body(&[], &b0),
            enc_body(&[(1, 0x7f)], &b1),
            enc_body(&[(2, 0x7f)], &b2),
            enc_body(&[(5, 0x7f)], &b3),
        ]),
    ]);

    let mut calls = Vec::new();
    for x in [1, -1, 42, i32::MAX] {
        calls.push(c("spin_if", ArgSpec::I32(x)));
    }
    for v64 in [
        0i64,
        0x1234_5678_0000_000c,
        -1i64,
        (i32::MIN as i64) << 32 | 16,
        0x7fff_ffff_8000_000c,
    ] {
        calls.push(c("store32_load32", ArgSpec::I64(v64)));
    }
    for d in [0, 1, 0x1233, 0x1234, 0x1235, 0x1240] {
        calls.push(c("licm_exit_hdr", ArgSpec::I32(d)));
    }
    for (d1, d2) in [(0, 0), (0, 3), (3, 0), (1, 1), (3, 5), (7, 4)] {
        calls.push(c("licm_nested", ArgSpec::I32(d1 | (d2 << 8))));
    }
    assert_oracle_matrix("stage3_r1_regressions", &wasm, &calls, &[], &[(0, 32)]);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_wasm3_wide_arith_multi_mem_and_exceptions() {
    let c = |export: &str, arg: ArgSpec| OracleCall {
        export: export.into(),
        arg,
        ret_mode: RetMode::Exact,
    };

    // 1. Wasm 3.0 `wide-arithmetic` (0xfc13..=0xfc16)
    let wa_wasm = build_wide_arithmetic_test_wasm();
    let wa_inputs = [
        0i64,
        1,
        -1,
        7,
        -7,
        i64::MIN,
        i64::MAX,
        0x0123_4567_89ab_cdef,
    ];
    let mut wa_calls = Vec::new();
    for &x in &wa_inputs {
        for exp in ["add128", "sub128", "mul_wide_s", "mul_wide_u"] {
            wa_calls.push(c(exp, ArgSpec::I64(x)));
        }
    }
    assert_oracle_matrix("wasm3_wide_arithmetic", &wa_wasm, &wa_calls, &[], &[]);

    // 2. Wasm 3.0 `multi-memory` (3 memories: mem32 + mem32 + mem64, active data, SIMD lanes, grow, copy, fill, traps)
    let mm_wasm = build_multi_memory_test_wasm();
    assert_oracle_matrix(
        "wasm3_multi_memory",
        &mm_wasm,
        &[
            c("check_init", ArgSpec::I32(12345)),
            c("rw_and_simd", ArgSpec::I32(0x1357_9bdf)),
            c("grow_and_bulk", ArgSpec::I32(0x42)),
            c("oob_mem1", ArgSpec::I32(131068)), // in-bounds after grow to 2 pages
            c("oob_mem1", ArgSpec::I32(131072)), // OOB trap on mem 1
            c("oob_copy12", ArgSpec::I32(4)),    // ok
            c("oob_copy12", ArgSpec::I32(200_000)), // OOB trap on cross-mem copy
        ],
        &[],
        &[(0, 16), (256, 32)],
    );

    // 3. Wasm 3.0 `exception_handling` (try_table, throw, throw_ref, exnref, tail-call + EH, trap non-catch)
    let eh_wasm = build_exception_handling_test_wasm();
    let eh_calls: Vec<OracleCall> = (0..=13).map(|k| c("dispatch", ArgSpec::I32(k))).collect();
    assert_oracle_matrix("wasm3_exception_handling", &eh_wasm, &eh_calls, &[], &[]);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_try_table_call_catch_gvn_and_licm() {
    // Tests GVN and LICM invalidation across `Term::CallCatch`:
    //   global 0 (mut i32) = 1
    //   memory 0 (min 1, max 8)
    //   tag 0: () -> ()
    //   func 0 (mut_ok):    g0 += 10; mem[0] += 100; drop(memory.grow(1))
    //   func 1 (mut_throw): g0 += 20; mem[0] += 200; drop(memory.grow(1)); throw 0
    //   func 2 (gvn_ok):    reads (g0, mem[0], mem.size) BEFORE & AFTER try_table(call 0), returns delta
    //   func 3 (gvn_catch): reads (g0, mem[0], mem.size) BEFORE & AFTER try_table(catch 0 -> call 1), returns delta
    //   func 4 (licm_loop): loops `n` times reading g0 + mem.size and calling `try_table(call 0/1)`, returns sum
    let types = type_sec(&[(&[], &[]), (&[0x7f], &[0x7f])]);
    let mem = section(5, &[1, 0x01, 1, 8]);
    let tag = section(13, &[1, 0x00, 0]);
    let globals = section(6, &[1, 0x7f, 0x01, 0x41, 1, 0x0b]);

    let f0 = enc_body(
        &[],
        &[
            0x23, 0, 0x41, 10, 0x6a, 0x24, 0, // g0 += 10
            0x41, 0, 0x41, 0, 0x28, 2, 0, 0x41, 0xe4, 0x00, 0x6a, 0x36, 2, 0, // mem[0] += 100
            0x41, 1, 0x40, 0, 0x1a, // drop(memory.grow(1))
        ],
    );
    let f1 = enc_body(
        &[],
        &[
            0x23, 0, 0x41, 20, 0x6a, 0x24, 0, // g0 += 20
            0x41, 0, 0x41, 0, 0x28, 2, 0, 0x41, 0xc8, 0x01, 0x6a, 0x36, 2, 0, // mem[0] += 200
            0x41, 1, 0x40, 0, 0x1a, // drop(memory.grow(1))
            0x08, 0, // throw 0
        ],
    );
    // f2(x): before = g0 + mem[0] + mem.size*1000; block $c { try_table (catch 0 $c) { call 0 } }; after = g0 + mem[0] + mem.size*1000; return after - before
    let f2 = enc_body(
        &[(1, 0x7f)],
        &[
            0x23, 0, 0x41, 0, 0x28, 2, 0, 0x6a, 0x3f, 0, 0x41, 0xe8, 0x07, 0x6c, 0x6a, 0x21,
            1, // local 1 = before
            0x02, 0x40, // block $c
            0x1f, 0x40, 1, 0x00, 0, 0, // try_table () (catch 0 0)
            0x10, 0,    // call 0 (returns normally -> Term::CallCatch)
            0x0b, // end try_table
            0x0b, // end block
            0x23, 0, 0x41, 0, 0x28, 2, 0, 0x6a, 0x3f, 0, 0x41, 0xe8, 0x07, 0x6c, 0x6a, 0x20, 1,
            0x6b, // after - before
            0x20, 0, 0x6a, // + x
        ],
    );
    // f3(x): same but calls f1 which throws into $c!
    let f3 = enc_body(
        &[(1, 0x7f)],
        &[
            0x23, 0, 0x41, 0, 0x28, 2, 0, 0x6a, 0x3f, 0, 0x41, 0xe8, 0x07, 0x6c, 0x6a, 0x21, 1,
            0x02, 0x40, 0x1f, 0x40, 1, 0x00, 0, 0, 0x10, 1, 0x0b, 0x0b, 0x23, 0, 0x41, 0, 0x28, 2,
            0, 0x6a, 0x3f, 0, 0x41, 0xe8, 0x07, 0x6c, 0x6a, 0x20, 1, 0x6b, 0x20, 0, 0x6a,
        ],
    );
    // f4(n): block $done { loop $lp { if i >= n { br $done }; acc += g0 + mem.size*1000; try_table (catch 0) { call 1 }; i += 1; br $lp } }; return acc
    let f4 = enc_body(
        &[(2, 0x7f)],
        &[
            0x02, 0x40, // block $done
            0x03, 0x40, // loop $lp
            0x20, 1, 0x20, 0, 0x4e, 0x04, 0x40, 0x0c, 2, 0x0b, // if i >= n { br $done }
            0x20, 2, 0x23, 0, 0x3f, 0, 0x41, 0xe8, 0x07, 0x6c, 0x6a, 0x6a, 0x21,
            2, // acc += g0 + size*1000
            0x02, 0x40, 0x1f, 0x40, 1, 0x00, 0, 0, 0x10, 1, 0x0b, 0x0b, 0x20, 1, 0x41, 1, 0x6a,
            0x21, 1, 0x0c, 0,    // i += 1; br $lp
            0x0b, // end loop
            0x0b, // end block
            0x20, 2,
        ],
    );
    let wasm = wasm_module(&[
        types,
        func_sec(&[0, 0, 1, 1, 1]),
        mem,
        tag,
        globals,
        export_sec(&[("gvn_ok", 0, 2), ("gvn_catch", 0, 3), ("licm_loop", 0, 4)]),
        code_sec(&[f0, f1, f2, f3, f4]),
    ]);
    let c = |export: &str, arg: ArgSpec| OracleCall {
        export: export.into(),
        arg,
        ret_mode: RetMode::Exact,
    };
    assert_oracle_matrix(
        "try_table_call_catch_gvn_licm",
        &wasm,
        &[
            c("gvn_ok", ArgSpec::I32(5)),
            c("gvn_catch", ArgSpec::I32(7)),
            c("licm_loop", ArgSpec::I32(3)),
        ],
        &[],
        &[],
    );
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_nested_overflow_arguments_and_results() {
    // Both internal calls spill both args and results. The middle function must
    // save its own return pointer across a call that publishes another one.
    // Force the innermost function through SSA via i8x16.splat.
    let mut inner = vec![0x41, 0, 0xfd, 0x0f, 0x1a];
    let mut middle = Vec::new();
    let mut outer = Vec::new();
    for i in 0..9 {
        inner.extend([0x20, 8 - i]);
        middle.extend([0x20, i]);
        outer.extend([0x20, 0, 0x41, i, 0x6a]);
    }
    middle.extend([0x10, 0, 0x41, 5, 0x6c]);
    outer.extend([0x10, 1]);
    for _ in 1..9 {
        outer.extend([0x41, 3, 0x6c, 0x6a]);
    }
    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f; 9], &[0x7f; 9]), (&[0x7f], &[0x7f])]),
        func_sec(&[0, 0, 1]),
        export_sec(&[("nested", 0, 2)]),
        code_sec(&[
            enc_body(&[], &inner),
            enc_body(&[], &middle),
            enc_body(&[], &outer),
        ]),
    ]);
    assert_oracle_matrix(
        "nested_spills",
        &wasm,
        &[c("nested", ArgSpec::I32(-9)), c("nested", ArgSpec::I32(42))],
        &[],
        &[],
    );
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_deferred_local_write_and_overlapping_branch_results() {
    // The local read below local.tee must keep its old value. The taken
    // branch moves [old, new] down one slot. Fallthrough keeps the prefix.
    let body = [
        0x02, 1, // block (result i32 i32)
        0x41, 12, 0x20, 0, // prefix, old
        0x41, 7, 0x22, 0, // new
        0x20, 0, 0x41, 7, 0x47, 0x04, 0x40, 0, 0x0b, // trap if local != 7
        0x21, 1, 0x22, 2, 0x20, 1, 0x20, 2, // old, new, old
        0x0d, 0, 0x6a, 0x0b, 0x6b, // br_if 0, add, end, sub
    ];
    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f]), (&[], &[0x7f; 2])]),
        func_sec(&[0]),
        export_sec(&[("join", 0, 0)]),
        code_sec(&[enc_body(&[(2, 0x7f)], &body)]),
    ]);
    assert_oracle_matrix(
        "deferred_local",
        &wasm,
        &[c("join", ArgSpec::I32(0)), c("join", ArgSpec::I32(-13))],
        &[],
        &[],
    );
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_baseline_local_snapshots_and_conditional_writes() {
    // A copy must survive a later write to its source. A definition in
    // just one arm does not dominate the read after the join.
    let body = [
        0x20, 0, 0x21, 1, // saved = x
        0x41, 5, 0x21, 0, // x = 5
        0x20, 1, 0x41, 0, 0x4a, 0x04, 0x40, // if saved > 0
        0x41, 9, 0x21, 2, 0x0b, // conditional = 9
        0x20, 1, 0x20, 2, 0x6a, 0x21, 3, // temp = saved + conditional
        0x20, 3, 0x20, 0, 0x6a, // temp + x
        0x21, 4, 0x20, 1, 0x20, 4, 0x6b, // saved - (temp + x), order matters
        0x20, 0, 0x41, 3, 0x6c, 0x21, 5, // keep that result below another write
        0x20, 0, 0x20, 5, 0x6a, 0x73, // xor with x + 3*x
    ];
    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0]),
        export_sec(&[("snapshot", 0, 0)]),
        code_sec(&[enc_body(&[(5, 0x7f)], &body)]),
    ]);
    assert_oracle_matrix(
        "baseline_snapshots",
        &wasm,
        &[
            c("snapshot", ArgSpec::I32(-4)),
            c("snapshot", ArgSpec::I32(12)),
        ],
        &[],
        &[],
    );
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_baseline_memory_ranges_across_writes_and_joins() {
    // An earlier successful check may cover a smaller offset, but cannot
    // cover a larger offset, a different local value or a bypassed arm.
    let write = [
        0x20, 0, 0x28, 2, 4, 0x1a, 0x20, 0, 0x28, 2, 0, 0x1a, 0x20, 0, 0x41, 8, 0x6a, 0x21, 0,
        0x20, 0, 0x28, 2, 0,
    ];
    let join = [
        0x20, 0, 0x45, 0x04, 0x40, 0x20, 0, 0x28, 2, 4, 0x1a, 0x0b, 0x20, 0, 0x28, 2, 0,
    ];
    let larger = [0x20, 0, 0x28, 2, 0, 0x1a, 0x20, 0, 0x28, 2, 4];
    // Reading the last word replaces the address with zero. Checking the
    // second field against the old address would spuriously trap.
    let rebase = [0x20, 0, 0x28, 2, 0, 0x21, 0, 0x20, 0, 0x28, 2, 4];
    // The store must remain visible even if the following field traps.
    let partial = [0x20, 0, 0x41, 42, 0x36, 2, 0, 0x20, 0, 0x28, 2, 4];
    // A computed address stays live across the deferred value of a store.
    // The following two loads have different widths and share the new base.
    let fields = [
        0x20, 0, 0x41, 4, 0x6a, 0x41, 17, 0x36, 2, 0, 0x20, 0, 0x2d, 0, 0, 0x21, 1, 0x20, 0, 0x28,
        2, 4, 0x20, 1, 0x6a,
    ];
    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0, 0, 0, 0, 0]),
        section(5, &[1, 1, 1, 2]),
        export_sec(&[
            ("write", 0, 0),
            ("join", 0, 1),
            ("larger", 0, 2),
            ("rebase", 0, 3),
            ("partial", 0, 4),
            ("fields", 0, 5),
            ("wtime:memory", 2, 0),
        ]),
        code_sec(&[
            enc_body(&[], &write),
            enc_body(&[], &join),
            enc_body(&[], &larger),
            enc_body(&[], &rebase),
            enc_body(&[], &partial),
            enc_body(&[(1, 0x7f)], &fields),
        ]),
    ]);
    for guard_pages in [false, true] {
        super::helpers::assert_oracle_matrix_with_options(
            "baseline_ranges",
            &wasm,
            &[
                c("write", ArgSpec::I32(65524)),
                c("write", ArgSpec::I32(65528)),
                c("join", ArgSpec::I32(0)),
                c("join", ArgSpec::I32(65533)),
                c("larger", ArgSpec::I32(65532)),
                c("rebase", ArgSpec::I32(65532)),
                c("partial", ArgSpec::I32(65532)),
                c("fields", ArgSpec::I32(65524)),
            ],
            &[],
            &[(65524, 12)],
            crate::x64::X64CompileOptions {
                guard_pages,
                ..Default::default()
            },
            None,
        );
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_baseline_large_frame_reuse_across_loops_and_copies() {
    // A value defined before a loop stays live across backedges even if
    // its last lexical read precedes a new local's definition. An aliased
    // copy must also survive reuse of the source's physical slot.
    let body = [
        0x20, 0, 0x41, 7, 0x6a, 0x21, 1, // saved = x + 7
        0x03, 0x40, // loop
        0x20, 1, 0x20, 2, 0x6a, 0x21, 2, // sum += saved
        0x20, 0, 0x41, 1, 0x6b, 0x21, 3, // temp = x - 1
        0x02, 0x40, 0x0b, // force a memory home
        0x20, 3, 0x22, 0, 0x0d, 0, 0x0b, // x = temp, repeat while x != 0
        0x20, 2, 0x41, 3, 0x6a, 0x21, 4, 0x02, 0x40, 0x0b, 0x20, 4, 0x21, 5, // copy
        0x20, 2, 0x41, 4, 0x6a, 0x21, 6, 0x02, 0x40, 0x0b, 0x20, 5, 0x20, 6, 0x6a,
    ];
    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0]),
        export_sec(&[("reuse", 0, 0)]),
        code_sec(&[enc_body(&[(160, 0x7f)], &body)]),
    ]);
    assert_oracle_matrix(
        "large_local_reuse",
        &wasm,
        &[c("reuse", ArgSpec::I32(3)), c("reuse", ArgSpec::I32(11))],
        &[],
        &[],
    );
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_baseline_adjacent_local_copies() {
    fn copy(first: u8) -> Vec<u8> {
        let mut body = Vec::new();
        // Distinct values and a block boundary give the fields stable homes.
        for i in 1..=8 {
            body.extend([0x20, 0, 0x41, i, 0x6a, 0x21, i]);
        }
        body.extend([0x02, 0x40, 0x0b, 0x20, first]); // snapshot before assignment
        for i in 0..4 {
            body.extend([0x20, 1 + i, 0x21, first + i]);
        }
        // Hash in order. With overlap, every read after the first must
        // observe the preceding write, while the snapshot stays unchanged.
        for i in first..first + 4 {
            body.extend([0x41, 13, 0x6c, 0x20, i, 0x6a]);
        }
        enc_body(&[(8, 0x7f)], &body)
    }
    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0, 0]),
        export_sec(&[("disjoint", 0, 0), ("cascade", 0, 1), ("pairs", 0, 2)]),
        code_sec(&[copy(5), copy(2), copy(3)]),
    ]);
    assert_oracle_matrix(
        "baseline_adjacent_copies",
        &wasm,
        &[
            c("disjoint", ArgSpec::I32(-7)),
            c("cascade", ArgSpec::I32(33)),
            c("pairs", ArgSpec::I32(i32::MAX)),
        ],
        &[],
        &[],
    );
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_baseline_loop_locals_across_backedges_and_helpers() {
    fn sum(helper: bool) -> Vec<u8> {
        let mut body = vec![
            0x03, 0x40, // loop at instruction zero
            0x20, 1, 0x20, 0, 0x6a, 0x21, 1, // sum += n
        ];
        if helper {
            body.extend([0x41, 0, 0x40, 0, 0x1a]); // memory.grow 0
        }
        body.extend([
            0x20, 0, 0x41, 1, 0x6b, 0x22, 0, 0x0d, 0, 0x0b, // repeat while --n
            0x20, 1, 0x20, 0, 0x6a, 0x20, 1, 0x6a, // sum + n + sum
        ]);
        enc_body(&[(12, 0x7f)], &body)
    }
    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0, 0]),
        section(5, &[1, 1, 1, 2]),
        export_sec(&[("leaf", 0, 0), ("helper", 0, 1)]),
        code_sec(&[sum(false), sum(true)]),
    ]);
    assert_oracle_matrix(
        "baseline_loop_locals",
        &wasm,
        &[c("leaf", ArgSpec::I32(17)), c("helper", ArgSpec::I32(17))],
        &[],
        &[],
    );
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_baseline_select_preserves_ordered_and_unordered_flags() {
    // All-ones is a NaN as f32. Zero in either arm must not change the
    // comparison flags, including through an intervening i32.eqz.
    let mut body = Vec::new();
    for (a, b, cmp) in [(0, 7, 0x5b), (11, 0, 0x5c)] {
        body.extend([
            0x41, a, 0x41, b, 0x20, 0, 0xbe, 0x20, 0, 0xbe, cmp, 0x45, 0x1b,
        ]);
    }
    body.push(0x6a);
    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f])]),
        func_sec(&[0]),
        export_sec(&[("pick", 0, 0)]),
        code_sec(&[enc_body(&[], &body)]),
    ]);
    assert_oracle_matrix(
        "baseline_select_flags",
        &wasm,
        &[c("pick", ArgSpec::I32(-1)), c("pick", ArgSpec::I32(1))],
        &[],
        &[],
    );
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_baseline_nested_calls_and_mixed_result_assignments() {
    // Both caller and callee use their parameter across a call. Pass
    // different values so a missing callee-save restore changes the hash.
    let mut caller = vec![0x20, 0, 0x41, 5, 0x6a, 0x10, 1];
    let mut callee = vec![0x20, 0, 0x10, 2];
    for _ in 0..5 {
        callee.extend([0x20, 0, 0x6a]);
    }
    // Nine integers require both result registers and stack slots. The
    // eighth overwrites the ninth, in Wasm stack order. Also return a float.
    for i in 1..=8 {
        callee.extend([0x20, 0, 0x41, i, 0x6a]);
    }
    callee.extend([0x43, 0, 0, 0xc0, 0x3f]);
    for i in [9, 8, 8, 7, 6, 5, 4, 3, 2, 1] {
        caller.extend([0x21, i]);
    }
    caller.extend([0x20, 9, 0xbc]); // i32.reinterpret_f32
    for i in 1..=8 {
        caller.extend([0x41, 31, 0x6c, 0x20, i, 0x6a, 0x20, 0, 0x6a]);
    }
    let mut results = vec![0x7f; 9];
    results.push(0x7d);
    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f]), (&[0x7f], &results)]),
        func_sec(&[0, 1, 0]),
        export_sec(&[("run", 0, 0)]),
        code_sec(&[
            enc_body(&[(8, 0x7f), (1, 0x7d)], &caller),
            enc_body(&[], &callee),
            enc_body(&[], &[0x20, 0]),
        ]),
    ]);
    assert_oracle_matrix(
        "baseline_nested_results",
        &wasm,
        &[c("run", ArgSpec::I32(17)), c("run", ArgSpec::I32(i32::MAX))],
        &[],
        &[],
    );
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_baseline_overlapping_call_arguments() {
    // Preserve a value below the call and swap the two volatile locals
    // into argument registers. Include both signs of floating-point zero.
    let caller = [
        0x20, 0, 0x41, 5, 0x6a, 0x21, 1, // a = x + 5
        0x20, 0, 0x41, 7, 0x6b, 0x21, 2, // b = x - 7
        0x20, 1, 0x20, 1, 0x20, 2, // a, a, b
        0x43, 0, 0, 0, 0, 0x43, 0, 0, 0, 0x80, // +0, -0
        0x10, 1, 0x6a, // a + callee(a, b, +0, -0)
    ];
    let callee = [
        0x20, 0, 0x20, 1, 0x6b, // a - b
        0x20, 2, 0xbc, 0x73, 0x20, 3, 0xbc, 0x73, // xor both bit patterns
    ];
    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f]), (&[0x7f, 0x7f, 0x7d, 0x7d], &[0x7f])]),
        func_sec(&[0, 1]),
        export_sec(&[("run", 0, 0)]),
        code_sec(&[enc_body(&[(2, 0x7f)], &caller), enc_body(&[], &callee)]),
    ]);
    assert_oracle_matrix(
        "baseline_overlapping_args",
        &wasm,
        &[c("run", ArgSpec::I32(-19))],
        &[],
        &[],
    );
}
