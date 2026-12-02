use std::fs;
use std::io::Write as _;
use std::process::{Command, Stdio};

use super::helpers::{
    ArgSpec, OracleCall, Outcome, RetMode, assert_oracle_matrix, assert_oracle_matrix_with_options,
    c, run_wtime_oracle,
};
use super::{build_stage9_loop_opt_test_wasm, get_oracle_driver};
use crate::x64::tests_unit::{
    code_sec, enc_body, export_sec, func_sec, leb_i32, leb_u32, section, type_sec, wasm_module,
};
use crate::x64::{X64CompileOptions, compile_wasm_to_x64_so};

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_stage4_hills_minmax_short_circuit_and_loop_bce() {
    // f0(bits_a: i64, bits_b: i64) -> i64: tests bit-exact FP `CmpSelect` lowering across:
    //  1) strict `f64.lt` / `f64.gt` (SSE2 `minsd`/`maxsd`, including ±0.0 & distinct NaN payloads)
    //  2) non-strict `f64.ge` / `f64.le` against non-zero constants `-100.0` / `100.0` (SSE2 clamp)
    //  3) non-strict `f64.ge` / `f64.le` against `+0.0` / `-0.0` (must NOT lose sign of zero!)
    //  4) `f32` strict & non-strict equivalents (reinterpreted as bits and mixed into return value).
    // Packed as 1-arg wrapper via memory[0..16] so `assert_oracle_matrix` can drive arbitrary pairs.
    let mut b_seed = Vec::new(); // f0(idx: i32) -> i64
    // Read (a: f64 @ [0], b: f64 @ [8]) set by caller via `store_pair`, OR derive directly from `idx`!
    // Even cleaner: derive 10 edge-case f64/f32 bit patterns from a selector `idx = 0..100` (a_idx = idx / 10, b_idx = idx % 10)
    // stored into memory[0..80] in `init_fp`.
    b_seed.extend_from_slice(&[
        // local 1 = a (f64), local 2 = b (f64), local 3 = acc (i64), local 4 = fa (f32), local 5 = fb (f32)
        // a = f64.load[(idx / 10) * 8]
        0x20, 0, 0x41, 10, 0x6e, 0x41, 3, 0x74, 0x2b, 3, 0, 0x21, 1,
        // b = f64.load[(idx % 10) * 8]
        0x20, 0, 0x41, 10, 0x70, 0x41, 3, 0x74, 0x2b, 3, 0, 0x21, 2,
        // fa = f32.load[128 + (idx / 10) * 4]
        0x20, 0, 0x41, 10, 0x6e, 0x41, 2, 0x74, 0x2a, 2, 0x80, 0x01, 0x21, 4,
        // fb = f32.load[128 + (idx % 10) * 4]
        0x20, 0, 0x41, 10, 0x70, 0x41, 2, 0x74, 0x2a, 2, 0x80, 0x01, 0x21, 5,
    ]);
    let push_mix_f64 = |v: &mut Vec<u8>| {
        // acc = rotl(acc, 7) ^ i64.reinterpret_f64(top)
        v.extend_from_slice(&[0xbd, 0x20, 3, 0x42, 7, 0x89, 0x85, 0x21, 3]);
    };
    let push_mix_f32 = |v: &mut Vec<u8>| {
        // acc = rotl(acc, 5) ^ i64.extend_i32_u(i32.reinterpret_f32(top))
        v.extend_from_slice(&[0xbc, 0xad, 0x20, 3, 0x42, 5, 0x89, 0x85, 0x21, 3]);
    };
    // 1. select(a, b, a < b), select(a, b, b > a), select(a, b, a > b), select(a, b, b < a)
    for (op, swap_cmp) in [(0x63u8, false), (0x64, true), (0x64, false), (0x63, true)] {
        b_seed.extend_from_slice(&[0x20, 1, 0x20, 2]);
        if swap_cmp {
            b_seed.extend_from_slice(&[0x20, 2, 0x20, 1, op, 0x1b]);
        } else {
            b_seed.extend_from_slice(&[0x20, 1, 0x20, 2, op, 0x1b]);
        }
        push_mix_f64(&mut b_seed);
    }
    // 2. select(a, -100.0, a >= -100.0), select(a, 100.0, a <= 100.0), and swapped operand order
    b_seed.extend_from_slice(&[0x20, 1, 0x44]);
    b_seed.extend_from_slice(&(-100.0f64).to_le_bytes());
    b_seed.extend_from_slice(&[0x20, 1, 0x44]);
    b_seed.extend_from_slice(&(-100.0f64).to_le_bytes());
    b_seed.extend_from_slice(&[0x66, 0x1b]); // f64.ge
    push_mix_f64(&mut b_seed);
    b_seed.extend_from_slice(&[0x20, 1, 0x44]);
    b_seed.extend_from_slice(&(100.0f64).to_le_bytes());
    b_seed.extend_from_slice(&[0x20, 1, 0x44]);
    b_seed.extend_from_slice(&(100.0f64).to_le_bytes());
    b_seed.extend_from_slice(&[0x65, 0x1b]); // f64.le
    push_mix_f64(&mut b_seed);
    // 3. Non-strict `a >= +0.0` and `a <= -0.0` (must preserve exact `-0.0` vs `+0.0` sign bit!)
    b_seed.extend_from_slice(&[0x20, 1, 0x44]);
    b_seed.extend_from_slice(&(0.0f64).to_le_bytes());
    b_seed.extend_from_slice(&[0x20, 1, 0x44]);
    b_seed.extend_from_slice(&(0.0f64).to_le_bytes());
    b_seed.extend_from_slice(&[0x66, 0x1b]); // f64.ge
    push_mix_f64(&mut b_seed);
    b_seed.extend_from_slice(&[0x20, 1, 0x44]);
    b_seed.extend_from_slice(&(-0.0f64).to_le_bytes());
    b_seed.extend_from_slice(&[0x20, 1, 0x44]);
    b_seed.extend_from_slice(&(-0.0f64).to_le_bytes());
    b_seed.extend_from_slice(&[0x65, 0x1b]); // f64.le
    push_mix_f64(&mut b_seed);
    // 4. Same for f32: strict lt/gt + clamp [-100.0f32, 100.0f32] + non-strict zero
    for op in [0x5du8, 0x5e] {
        b_seed.extend_from_slice(&[0x20, 4, 0x20, 5, 0x20, 4, 0x20, 5, op, 0x1b]);
        push_mix_f32(&mut b_seed);
    }
    b_seed.extend_from_slice(&[0x20, 4, 0x43]);
    b_seed.extend_from_slice(&(-100.0f32).to_le_bytes());
    b_seed.extend_from_slice(&[0x20, 4, 0x43]);
    b_seed.extend_from_slice(&(-100.0f32).to_le_bytes());
    b_seed.extend_from_slice(&[0x60, 0x1b]); // f32.ge
    push_mix_f32(&mut b_seed);
    b_seed.extend_from_slice(&[0x20, 4, 0x43]);
    b_seed.extend_from_slice(&(0.0f32).to_le_bytes());
    b_seed.extend_from_slice(&[0x20, 4, 0x43]);
    b_seed.extend_from_slice(&(0.0f32).to_le_bytes());
    b_seed.extend_from_slice(&[0x60, 0x1b]); // f32.ge against +0.0
    push_mix_f32(&mut b_seed);
    b_seed.extend_from_slice(&[0x20, 3]);

    // f1(packed: i32) -> i32: short-circuit `Or`/`And` on pure boolean cmps AND non-bool bitwise `And`
    // a = packed & 0xf, b = (packed >> 4) & 0xf
    // acc += ((a == 3 || b == 7) ? 1 : 0) + ((a == 3 && b == 7) ? 2 : 0) + (((a & b) != 0) ? 4 : 0)
    let mut b_sc = Vec::new();
    b_sc.extend_from_slice(&[
        0x20, 0, 0x41, 15, 0x71, 0x21, 1, // a
        0x20, 0, 0x41, 4, 0x76, 0x41, 15, 0x71, 0x21, 2, // b
        // if (a == 3 || b == 7) acc += 1
        0x20, 1, 0x41, 3, 0x46, 0x20, 2, 0x41, 7, 0x46, 0x72, 0x04, 0x40, 0x20, 3, 0x41, 1, 0x6a,
        0x21, 3, 0x0b, // if (a == 3 && b == 7) acc += 2
        0x20, 1, 0x41, 3, 0x46, 0x20, 2, 0x41, 7, 0x46, 0x71, 0x04, 0x40, 0x20, 3, 0x41, 2, 0x6a,
        0x21, 3, 0x0b, // if (a & b) acc += 4  (MUST NOT be mis-split when a=1, b=2!)
        0x20, 1, 0x20, 2, 0x71, 0x04, 0x40, 0x20, 3, 0x41, 4, 0x6a, 0x21, 3, 0x0b, 0x20, 3,
    ]);

    // f2(n: i32) -> i32: unsigned counted loop writing `mem[i + 4096] = (i * 3 + 1) & 0xff` and returning sum.
    // On 1-page (65536 B) memory, `max_safe_limit = 61440`:
    //   n = 0 -> 0 iters; n = 61440 -> fast path exact boundary; n = 61441 -> slow path writes 0..61440 then traps OOB!
    let mut b_u32 = Vec::new();
    b_u32.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]);
    b_u32.extend_from_slice(&[0x20, 1, 0x20, 0, 0x4f, 0x0d, 1]); // if i >=u n break
    b_u32.extend_from_slice(&[0x20, 1, 0x41]);
    leb_i32(&mut b_u32, 4096);
    b_u32.extend_from_slice(&[
        0x6a, 0x20, 1, 0x41, 3, 0x6c, 0x41, 1, 0x6a, 0x22, 3, 0x3a, 0, 0,
    ]);
    b_u32.extend_from_slice(&[0x20, 2, 0x20, 3, 0x41]);
    leb_i32(&mut b_u32, 0xff);
    b_u32.extend_from_slice(&[0x71, 0x6a, 0x21, 2]);
    b_u32.extend_from_slice(&[
        0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b, 0x20, 2,
    ]);

    // f3(n: i32) -> i32: signed counted loop `for (i = 0; i <s n; i++)` reading `mem[i + 4096]` + writing `mem[i + 512]`.
    let mut b_s32 = Vec::new();
    b_s32.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]);
    b_s32.extend_from_slice(&[0x20, 1, 0x20, 0, 0x4e, 0x0d, 1]); // if i >=s n break
    b_s32.extend_from_slice(&[0x20, 1, 0x41]);
    leb_i32(&mut b_s32, 4096);
    b_s32.extend_from_slice(&[0x6a, 0x2d, 0, 0, 0x22, 3, 0x20, 2, 0x6a, 0x21, 2]);
    b_s32.extend_from_slice(&[0x20, 1, 0x41]);
    leb_i32(&mut b_s32, 512);
    b_s32.extend_from_slice(&[0x6a, 0x20, 3, 0x3a, 0, 0]);
    b_s32.extend_from_slice(&[
        0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b, 0x20, 2,
    ]);

    // f4(n: i32) -> i32: 3-tap clamped stencil (`left = i==0?0:i-1`, `right = i+1>=n?n-1:i+1`)
    // + 32-byte SIB `memory.copy` at `(i << 5) + 32768 <- (i << 5)` (capped at `n <= 1024`).
    let mut b_sten = Vec::new();
    b_sten.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]);
    b_sten.extend_from_slice(&[0x20, 1, 0x20, 0, 0x4f, 0x0d, 1]);
    // left
    b_sten.extend_from_slice(&[
        0x20, 1, 0x45, 0x04, 0x7f, 0x41, 0, 0x05, 0x20, 1, 0x41, 1, 0x6b, 0x0b, 0x21, 3,
    ]);
    // right
    b_sten.extend_from_slice(&[
        0x20, 1, 0x41, 1, 0x6a, 0x20, 0, 0x4f, 0x04, 0x7f, 0x20, 0, 0x41, 1, 0x6b, 0x05, 0x20, 1,
        0x41, 1, 0x6a, 0x0b, 0x21, 4,
    ]);
    // acc += load8_u[left] + load8_u[i] + load8_u[right]
    b_sten.extend_from_slice(&[
        0x20, 2, 0x20, 3, 0x2d, 0, 0, 0x20, 1, 0x2d, 0, 0, 0x6a, 0x20, 4, 0x2d, 0, 0, 0x6a, 0x6a,
        0x21, 2,
    ]);
    // mem.copy dst=(i<<5)+32768, src=(i<<5), len=32
    b_sten.extend_from_slice(&[0x20, 1, 0x41, 5, 0x74, 0x22, 5, 0x41]);
    leb_i32(&mut b_sten, 32768);
    b_sten.extend_from_slice(&[0x6a, 0x20, 5, 0x41, 32, 0xfc, 0x0a, 0, 0]);
    b_sten.extend_from_slice(&[
        0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b, 0x20, 2,
    ]);

    // Active data segment seeding 10 edge-case f64s at [0..80] and 10 edge-case f32s at [128..168].
    let f64_vals: [u64; 10] = [
        0.0f64.to_bits(),
        (-0.0f64).to_bits(),
        1.0f64.to_bits(),
        (-100.0f64).to_bits(),
        100.0f64.to_bits(),
        f64::INFINITY.to_bits(),
        f64::NEG_INFINITY.to_bits(),
        0x7ff8_0000_0000_0001, // qNaN payload 1
        0x7ff8_0000_0000_0042, // qNaN payload 0x42
        0x7ff0_0000_0000_0007, // sNaN payload 7
    ];
    let f32_vals: [u32; 10] = [
        0.0f32.to_bits(),
        (-0.0f32).to_bits(),
        1.0f32.to_bits(),
        (-100.0f32).to_bits(),
        100.0f32.to_bits(),
        f32::INFINITY.to_bits(),
        f32::NEG_INFINITY.to_bits(),
        0x7fc0_0001, // qNaN payload 1
        0x7fc0_0042, // qNaN payload 0x42
        0x7f80_0007, // sNaN payload 7
    ];
    let mut d64 = Vec::with_capacity(80);
    for bits in f64_vals {
        d64.extend_from_slice(&bits.to_le_bytes());
    }
    let mut d32 = Vec::with_capacity(40);
    for bits in f32_vals {
        d32.extend_from_slice(&bits.to_le_bytes());
    }
    let mut data_sec = vec![2u8]; // 2 active segments
    data_sec.extend_from_slice(&[0x00, 0x41, 0, 0x0b]);
    leb_u32(&mut data_sec, d64.len() as u32);
    data_sec.extend_from_slice(&d64);
    data_sec.extend_from_slice(&[0x00, 0x41]);
    leb_i32(&mut data_sec, 128);
    data_sec.push(0x0b);
    leb_u32(&mut data_sec, d32.len() as u32);
    data_sec.extend_from_slice(&d32);

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7e]), (&[0x7f], &[0x7f])]),
        func_sec(&[0, 1, 1, 1, 1]),
        section(5, &[1, 0x01, 1, 1]), // fixed 64 KiB memory
        export_sec(&[
            ("wtime:memory", 2, 0),
            ("fp_minmax", 0, 0),
            ("sc_or_and", 0, 1),
            ("loop_ver_u32", 0, 2),
            ("loop_ver_s32", 0, 3),
            ("loop_ver_stencil", 0, 4),
        ]),
        code_sec(&[
            enc_body(&[(2, 0x7c), (1, 0x7e), (2, 0x7d)], &b_seed),
            enc_body(&[(3, 0x7f)], &b_sc),
            enc_body(&[(3, 0x7f)], &b_u32),
            enc_body(&[(3, 0x7f)], &b_s32),
            enc_body(&[(5, 0x7f)], &b_sten),
        ]),
        section(11, &data_sec),
    ]);

    let mut calls = Vec::new();
    // Exhaustive 10x10 = 100 FP pairs (including +0/-0, ±100, ±inf, qNaN1, qNaN2, sNaN)!
    for idx in 0..100 {
        calls.push(c("fp_minmax", ArgSpec::I32(idx)));
    }
    for (a, b) in [(0, 0), (1, 2), (3, 0), (0, 7), (3, 7), (3, 2), (5, 7)] {
        calls.push(c("sc_or_and", ArgSpec::I32(a | (b << 4))));
    }
    for n in [0, 1, 16, 61440, 61441] {
        calls.push(c("loop_ver_u32", ArgSpec::I32(n)));
    }
    for n in [-5, -1, 0, 1, 32, 61440, 61441] {
        calls.push(c("loop_ver_s32", ArgSpec::I32(n)));
    }
    for n in [0, 1, 2, 16, 1024, 1025] {
        calls.push(c("loop_ver_stencil", ArgSpec::I32(n)));
    }
    // Verify exact memory state across both in-bounds fast paths AND post-trap partial writes!
    assert_oracle_matrix(
        "stage4_hills",
        &wasm,
        &calls,
        &[],
        &[(512, 64), (4096, 64), (32768, 128), (65472, 64)],
    );
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_stage5_wave2_rotation_memcopy_forward_and_layout() {
    // f0(n: i32) -> i32: rotated loop with escaping accumulator (`sum = sum_0^n-1 (i * 7 + 3)`).
    // Tests 0-iteration guard bypass, 1-iteration, and multi-iteration rotated latches.
    let mut b_acc = Vec::new();
    b_acc.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]);
    b_acc.extend_from_slice(&[0x20, 1, 0x20, 0, 0x4f, 0x0d, 1]); // if i >=u n break
    b_acc.extend_from_slice(&[
        0x20, 2, 0x20, 1, 0x41, 7, 0x6c, 0x41, 3, 0x6a, 0x6a, 0x21, 2, // sum += i*7 + 3
        0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b, 0x20, 2,
    ]);

    // f1(n: i32) -> i32: rotated loop with parallel-copy backedge swap (`a, b = b, a + b`).
    let mut b_swap = Vec::new();
    b_swap.extend_from_slice(&[0x41, 0, 0x21, 2, 0x41, 1, 0x21, 3]); // a=0, b=1
    b_swap.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]);
    b_swap.extend_from_slice(&[0x20, 1, 0x20, 0, 0x4f, 0x0d, 1]); // if i >=u n break
    b_swap.extend_from_slice(&[
        0x20, 2, 0x20, 3, 0x6a, 0x21, 4, // tmp = a + b
        0x20, 3, 0x21, 2, // a = b
        0x20, 4, 0x21, 3, // b = tmp
        0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b, 0x20, 2,
    ]);

    // f2(n: i32) -> i32: rotated loop writing `mem[65530 + i] = i + 1` (traps OOB cleanly at iter 6
    // when n > 6, or succeeds when n <= 6, verifying exact partial writes before trap!).
    let mut b_trap = Vec::new();
    b_trap.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]);
    b_trap.extend_from_slice(&[0x20, 1, 0x20, 0, 0x4f, 0x0d, 1]);
    b_trap.extend_from_slice(&[0x20, 1, 0x41]);
    leb_i32(&mut b_trap, 65530);
    b_trap.extend_from_slice(&[0x6a, 0x20, 1, 0x41, 1, 0x6a, 0x3a, 0, 0]);
    b_trap.extend_from_slice(&[
        0x20, 1, 0x41, 1, 0x6a, 0x21, 1, 0x0c, 0, 0x0b, 0x0b, 0x20, 1,
    ]);

    // f3(packed: i64) -> i64: unpacks `dst = packed as i32`, `src = (packed >> 32) as i32`,
    // loads 4 f64 lanes from `[src + 0/8/16/24]` (including sNaN and -0.0!), stores updated
    // `[src + 0/8]`, then `memory.copy(dst, src, 32)` (forwarded to BoundsCheck + 4 checked f64 stores!).
    let mut b_mc32 = Vec::new();
    b_mc32.extend_from_slice(&[
        0x20, 0, 0xa7, 0x21, 1, // local 1 = dst
        0x20, 0, 0x42, 32, 0x88, 0xa7, 0x21, 2, // local 2 = src
        0x20, 2, 0x2b, 3, 0, 0x21, 3, // f0
        0x20, 2, 0x2b, 3, 8, 0x21, 4, // f1
        0x20, 2, 0x2b, 3, 16, 0x21, 5, // f2 (sNaN preserved bit-exact!)
        0x20, 2, 0x2b, 3, 24, 0x21, 6, // f3 (-0.0 preserved bit-exact!)
        0x20, 2, 0x20, 3, 0x44,
    ]);
    b_mc32.extend_from_slice(&(1.5f64).to_le_bytes());
    b_mc32.extend_from_slice(&[
        0xa0, 0x39, 3, 0, // store [src+0]
        0x20, 2, 0x20, 4, 0x39, 3, 8, // store [src+8]
        0x20, 1, 0x20, 2, 0x41, 32, 0xfc, 0x0a, 0, 0, // memory.copy(dst, src, 32)
        0x20, 1, 0x29, 3, 0, 0x20, 1, 0x29, 3, 8, 0x85, 0x20, 1, 0x29, 3, 16, 0x85, 0x20, 1, 0x29,
        3, 24, 0x85,
    ]);

    // f4(packed: i64) -> i32: mixed 8B i64 + 4B i32 + 4B f32 `memory.copy(dst, src, 16)`.
    let b_mc16 = vec![
        0x20, 0, 0xa7, 0x21, 1, // local 1 = dst
        0x20, 0, 0x42, 32, 0x88, 0xa7, 0x21, 2, // local 2 = src
        0x20, 2, 0x29, 3, 0, 0x21, 3, // local 3 = i64 at +0
        0x20, 2, 0x28, 2, 8, 0x21, 4, // local 4 = i32 at +8
        0x20, 2, 0x2a, 2, 12, 0x21, 5, // local 5 = f32 at +12
        0x20, 2, 0x20, 3, 0x42, 1, 0x7c, 0x37, 3, 0, // store [src+0] = i64 + 1
        0x20, 2, 0x20, 4, 0x41, 5, 0x6a, 0x36, 2, 8, // store [src+8] = i32 + 5
        0x20, 2, 0x20, 5, 0x38, 2, 12, // store [src+12] = f32
        0x20, 1, 0x20, 2, 0x41, 16, 0xfc, 0x0a, 0, 0, // memory.copy(dst, src, 16)
        0x20, 1, 0x28, 2, 0, 0x20, 1, 0x28, 2, 4, 0x73, 0x20, 1, 0x28, 2, 8, 0x73, 0x20, 1, 0x28,
        2, 12, 0x73,
    ];

    // Seed initial data at [64..128] (including sNaN payload 7 and -0.0!) and [65504..65536]
    // (sentinel bytes to prove OOB `memory.copy` writes ZERO bytes before trapping!).
    let seed_lanes: [u64; 8] = [
        2.25f64.to_bits(),
        (-42.5f64).to_bits(),
        0x7ff0_0000_0000_0007, // sNaN payload 7
        (-0.0f64).to_bits(),
        0x0123_4567_89ab_cdef,
        0xdead_beef_cafe_babe,
        0x7f80_0003_1122_3344, // f32 sNaN in upper 32 bits
        0x5566_7788_99aa_bbcc,
    ];
    let mut seed_bytes = Vec::with_capacity(64);
    for w in seed_lanes {
        seed_bytes.extend_from_slice(&w.to_le_bytes());
    }
    let sentinel = [0xA5u8; 32];
    let mut data_sec = vec![2u8];
    data_sec.extend_from_slice(&[0x00, 0x41]);
    leb_i32(&mut data_sec, 64);
    data_sec.push(0x0b);
    leb_u32(&mut data_sec, seed_bytes.len() as u32);
    data_sec.extend_from_slice(&seed_bytes);
    data_sec.extend_from_slice(&[0x00, 0x41]);
    leb_i32(&mut data_sec, 65504);
    data_sec.push(0x0b);
    leb_u32(&mut data_sec, sentinel.len() as u32);
    data_sec.extend_from_slice(&sentinel);

    let wasm = wasm_module(&[
        type_sec(&[(&[0x7f], &[0x7f]), (&[0x7e], &[0x7e]), (&[0x7e], &[0x7f])]),
        func_sec(&[0, 0, 0, 1, 2]),
        section(5, &[1, 0x01, 1, 1]), // fixed 64 KiB memory
        export_sec(&[
            ("wtime:memory", 2, 0),
            ("rot_acc", 0, 0),
            ("rot_swap", 0, 1),
            ("rot_trap", 0, 2),
            ("memcpy_fwd_32", 0, 3),
            ("memcpy_fwd_16", 0, 4),
        ]),
        code_sec(&[
            enc_body(&[(2, 0x7f)], &b_acc),
            enc_body(&[(4, 0x7f)], &b_swap),
            enc_body(&[(1, 0x7f)], &b_trap),
            enc_body(&[(2, 0x7f), (4, 0x7c)], &b_mc32),
            enc_body(&[(2, 0x7f), (1, 0x7e), (1, 0x7f), (1, 0x7d)], &b_mc16),
        ]),
        section(11, &data_sec),
    ]);

    let pack = |dst: i32, src: i32| -> ArgSpec {
        ArgSpec::I64((u64::from(dst as u32) | (u64::from(src as u32) << 32)) as i64)
    };
    let mut calls = Vec::new();
    for n in [0, 1, 2, 17, 100] {
        calls.push(c("rot_acc", ArgSpec::I32(n)));
    }
    for n in [0, 1, 2, 10, 25] {
        calls.push(c("rot_swap", ArgSpec::I32(n)));
    }
    for (dst, src) in [
        (256, 64),     // disjoint
        (72, 64),      // overlap dst > src (+8)
        (80, 64),      // overlap dst > src (+16)
        (56, 64),      // overlap dst < src (-8)
        (48, 64),      // overlap dst < src (-16)
        (64, 64),      // exact self-overlap
        (65504, 64),   // exact in-bounds end boundary (65504 + 32 == 65536)
        (65520, 64),   // OOB dst -> MUST trap with ZERO bytes modified at [65520..65536]!
        (1024, 65520), // OOB src -> MUST trap with ZERO bytes modified at [1024..1056]!
    ] {
        calls.push(c("memcpy_fwd_32", pack(dst, src)));
    }
    for (dst, src) in [
        (512, 96),
        (104, 96),
        (88, 96),
        (96, 96),
        (65520, 96),
        (65528, 96),
    ] {
        calls.push(c("memcpy_fwd_16", pack(dst, src)));
    }
    for n in [0, 1, 6, 10] {
        calls.push(c("rot_trap", ArgSpec::I32(n)));
    }
    assert_oracle_matrix(
        "stage5_wave2",
        &wasm,
        &calls,
        &[],
        &[(48, 80), (256, 32), (512, 16), (1024, 32), (65504, 32)],
    );
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_stage9_euclid_rem_bool_mask_and_loop_unroll() {
    let c = |export: &str, arg: ArgSpec| OracleCall {
        export: export.into(),
        arg,
        ret_mode: RetMode::Exact,
    };
    let wasm = build_stage9_loop_opt_test_wasm();
    let mut calls = Vec::new();
    for x in [
        0,
        1,
        -1,
        2,
        -2,
        7,
        63,
        64,
        65,
        -63,
        -64,
        -65,
        -128,
        i32::MIN,
        i32::MAX,
    ] {
        calls.push(c("euclid32", ArgSpec::I32(x)));
    }
    for x in [0i64, 1, -1, 31, 32, -32, -33, 64, -64, i64::MIN, i64::MAX] {
        calls.push(c("euclid64", ArgSpec::I64(x)));
    }
    for seed in [0, 1, 31, 63, 12345, -777] {
        calls.push(c("stencil3x3", ArgSpec::I32(seed)));
    }
    for x in [-1, 0, 1, 2, 3, 4, 99] {
        calls.push(c("unroll_edge", ArgSpec::I32(x)));
    }
    assert_oracle_matrix("stage9_loop_opt", &wasm, &calls, &[], &[]);
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_x64_size_gc_simd_module() {
    let wasm = super::tests_unit::size_gc_simd_wasm(96, 2);
    let calls: Vec<_> = (0..96)
        .cycle()
        .take(288)
        .enumerate()
        .map(|(i, f)| c(&format!("f{f}"), ArgSpec::I32((i as i32 % 31) - 15)))
        .collect();
    if let Some(sizes) = assert_oracle_matrix_with_options(
        "gc_simd",
        &wasm,
        &calls,
        &[],
        &[],
        X64CompileOptions {
            gc_initial_heap_bytes: 4096,
            ..Default::default()
        },
        None,
    ) {
        for [speed, size] in sizes {
            if speed != 0 {
                assert!(
                    size * 100 < speed * 90,
                    "Cdylib .text Speed={speed}, Size={size}"
                );
            }
        }
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn oracle_x64_size_store_allocations() {
    use std::fmt::Write as _;

    let Some(driver) = get_oracle_driver() else {
        return;
    };
    let wasm = super::tests_unit::size_gc_simd_wasm(96, 2);
    let ordinals: Vec<_> = (0..96).cycle().take(288).collect();
    let calls: Vec<_> = ordinals
        .iter()
        .enumerate()
        .map(|(i, f)| c(&format!("f{f}"), ArgSpec::I32(i as i32 - 40)))
        .collect();
    let expected = run_wtime_oracle(&wasm, &calls, &[], &[]);
    let mut script = String::new();
    for (&ordinal, call) in ordinals.iter().zip(&calls) {
        // Function zero is the non-exported helper.
        writeln!(script, "{} {:x}", ordinal + 1, call.arg.to_u64()).unwrap();
    }
    let root = crate::build::create_fresh_test_root("wtime-aot-x64-store-size-oracle");
    let mut sizes = [(0, 0); 2];
    for (mode, opt, optimize_for_size) in [
        ("unoptimized", false, false),
        ("speed", true, false),
        ("size", true, true),
    ] {
        let image = compile_wasm_to_x64_so(
            &wasm,
            &X64CompileOptions {
                target: super::module::X64Target::StoreCdylib,
                store_context_restore: super::StoreContextRestore::Shared,
                opt,
                optimize_for_size,
                verify: true,
                jobs: 2,
                ..Default::default()
            },
        )
        .unwrap();
        let path = root.0.join(format!("{mode}.so"));
        fs::write(&path, &image).unwrap();
        let mut child = Command::new(driver)
            .arg(path)
            .arg("--store")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(script.as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "Store driver failed in {mode}: {:?}",
            output.status
        );
        let stdout = std::str::from_utf8(&output.stdout).unwrap();
        let mut lines = stdout.lines();
        let text: usize = lines
            .next()
            .unwrap()
            .strip_prefix("TEXT ")
            .unwrap()
            .parse()
            .unwrap();
        if opt {
            sizes[usize::from(optimize_for_size)] =
                (text, super::tests_unit::x64_elf_text(&image).len());
        }
        let outcomes: Vec<_> = lines
            .map(|line| {
                let (trap, result) = line.split_once(' ').unwrap();
                let trap: u8 = trap.parse().unwrap();
                let result = u64::from_str_radix(result, 16).unwrap();
                if trap == 0 {
                    Outcome::Ok(result)
                } else {
                    Outcome::Trap(trap)
                }
            })
            .collect();
        assert_eq!(outcomes.len(), calls.len());
        for (i, ((want, _), actual)) in expected.outcomes.iter().zip(&outcomes).enumerate() {
            assert_eq!(want, actual, "Store {mode} call {i}");
        }
    }
    let [(speed_guest, speed_text), (size_guest, size_text)] = sizes;
    eprintln!(
        "Store GC+SIMD guest .text {speed_guest} -> {size_guest}, ELF .text {speed_text} -> {size_text}"
    );
    assert!(size_guest * 100 < speed_guest * 85);
    assert!(size_text * 100 < speed_text * 85);
}
