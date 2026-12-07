//! Native AOT Differential Fuzzer across 7 deep WebAssembly 3.0 feature families.
//!
//! For every deterministic-seeded random module, asserts 100% bit-exact parity (with Wasm
//! canonical NaN equivalence on `f32`/`f64`) across:
//! - `wtime-runtime` `ExecutionPolicy::Decoded` (ground-truth spec oracle)
//! - `wtime-runtime` `ExecutionPolicy::Register` (`--features experimental-executors`)
//! - `wtime-aot-host` native `StoreCdylib` across `OptLevel::None`, `OptLevel::Speed`,
//!   `OptLevel::SpeedAndSize`, incremental GC (`incremental_gc_marking(true)`), and
//!   `WTPGO2` polymorphic devirtualization (`PgoProfile::from_v2`)
//! - `wtime-aot` AArch64 `StoreCdylib` compilation + SSA IR verifier (`verify: true`)
//!
//! Also provides `#[ignore] fn aot_diff_fuzz_batch_driver()` used by `tools/checks/fuzz_aot.py`.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, OnceLock};

use wtime_aot::aarch64::{A64CompileOptions, compile_wasm_to_aarch64_so};
use wtime_aot::x64::module::X64Target;
use wtime_aot_host::{
    CiSiteProfile, Collector, Config, Engine, ExternType, FieldType, Instance, Module, Mutability,
    OptLevel, PgoProfile, RootScope, StorageType, Store, StructRef, StructRefPre, StructType, Trap,
    Val, ValType, pgo_module_hash_lo,
};

// =========================================================================
// Deterministic PRNG & Binary Wasm Encoder Helpers
// =========================================================================

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed ^ 0x9e37_79b9_7f4a_7c15)
    }

    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn pick(&mut self, bound: usize) -> usize {
        (self.next() as usize) % bound
    }

    fn range_i32(&mut self, lo: i32, hi: i32) -> i32 {
        let span = (i64::from(hi) - i64::from(lo)) as u64;
        (i64::from(lo) + (self.next() % span) as i64) as i32
    }

    fn small_i32(&mut self) -> i32 {
        self.range_i32(-120, 121)
    }

    fn dyadic_f32(&mut self) -> f32 {
        (self.range_i32(-32, 33) as f32) * 0.25
    }

    fn dyadic_f64(&mut self) -> f64 {
        (self.range_i32(-32, 33) as f64) * 0.25
    }
}

fn uleb(mut n: u64, out: &mut Vec<u8>) {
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
}

fn sleb(mut n: i64, out: &mut Vec<u8>) {
    loop {
        let b = (n & 0x7f) as u8;
        n >>= 7;
        let done = (n == 0 && (b & 0x40) == 0) || (n == -1 && (b & 0x40) != 0);
        out.push(if done { b } else { b | 0x80 });
        if done {
            break;
        }
    }
}

fn sec(id: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + 6);
    out.push(id);
    uleb(payload.len() as u64, &mut out);
    out.extend_from_slice(payload);
    out
}

fn wasm_mod(secs: &[Vec<u8>]) -> Vec<u8> {
    let mut out = b"\x00asm\x01\x00\x00\x00".to_vec();
    for s in secs {
        out.extend_from_slice(s);
    }
    out
}

fn func_body(locals: &[(u32, &[u8])], code: &[u8]) -> Vec<u8> {
    let mut p = Vec::new();
    uleb(locals.len() as u64, &mut p);
    for &(cnt, ty) in locals {
        uleb(cnt as u64, &mut p);
        p.extend_from_slice(ty);
    }
    p.extend_from_slice(code);
    p.push(0x0b);
    let mut out = Vec::with_capacity(p.len() + 5);
    uleb(p.len() as u64, &mut out);
    out.extend_from_slice(&p);
    out
}

fn push_export(out: &mut Vec<u8>, name: &str, kind: u8, idx: u32) {
    uleb(name.len() as u64, out);
    out.extend_from_slice(name.as_bytes());
    out.push(kind);
    uleb(idx as u64, out);
}

fn emit_i32(out: &mut Vec<u8>, v: i32) {
    out.push(0x41);
    sleb(i64::from(v), out);
}

fn emit_i64(out: &mut Vec<u8>, v: i64) {
    out.push(0x42);
    sleb(v, out);
}

fn emit_f32(out: &mut Vec<u8>, v: f32) {
    out.push(0x43);
    out.extend_from_slice(&v.to_bits().to_le_bytes());
}

fn emit_f64(out: &mut Vec<u8>, v: f64) {
    out.push(0x44);
    out.extend_from_slice(&v.to_bits().to_le_bytes());
}

fn emit_memarg(out: &mut Vec<u8>, mem: u32, align: u8, offset: u64) {
    if mem == 0 {
        out.push(align);
        uleb(offset, out);
    } else {
        out.push(align | 0x40);
        uleb(mem as u64, out);
        uleb(offset, out);
    }
}

fn emit_gc(out: &mut Vec<u8>, sub: u32) {
    out.push(0xfb);
    uleb(sub as u64, out);
}

fn emit_simd(out: &mut Vec<u8>, sub: u32) {
    out.push(0xfd);
    uleb(sub as u64, out);
}

fn emit_atomic(out: &mut Vec<u8>, sub: u32) {
    out.push(0xfe);
    uleb(sub as u64, out);
}

fn emit_mix_i64(out: &mut Vec<u8>, acc_local: u32) {
    // Expects an i64 on the stack; folds into acc_local via FNV-like mixing.
    out.push(0x20);
    uleb(acc_local as u64, out);
    emit_i64(out, 0x0000_0100_0000_01b3);
    out.push(0x7e); // i64.mul
    out.push(0x85); // i64.xor
    out.push(0x21);
    uleb(acc_local as u64, out);
}

/// Emits an in-Wasm FNV-1a checksum loop over `[0 .. byte_len)` of memory `mem` (word-aligned
/// `i64.load`), mixing into `acc_local` so the `Decoded` oracle verifies memory state too!
fn emit_mem_checksum(
    out: &mut Vec<u8>,
    mem: u32,
    is64: bool,
    byte_len: u32,
    idx_local: u32,
    acc_local: u32,
) {
    if is64 {
        emit_i64(out, 0);
    } else {
        emit_i32(out, 0);
    }
    out.push(0x21);
    uleb(idx_local as u64, out);
    out.extend_from_slice(&[0x02, 0x40, 0x03, 0x40]); // block { loop {
    out.push(0x20);
    uleb(idx_local as u64, out);
    if is64 {
        emit_i64(out, i64::from(byte_len));
        out.push(0x56); // i64.ge_u
    } else {
        emit_i32(out, byte_len as i32);
        out.push(0x4f); // i32.ge_u
    }
    out.extend_from_slice(&[0x0d, 1]); // br_if 1
    out.push(0x20);
    uleb(idx_local as u64, out);
    out.push(0x29); // i64.load
    emit_memarg(out, mem, 0, 0);
    emit_mix_i64(out, acc_local);
    out.push(0x20);
    uleb(idx_local as u64, out);
    if is64 {
        emit_i64(out, 8);
        out.push(0x7c); // i64.add
    } else {
        emit_i32(out, 8);
        out.push(0x6a); // i32.add
    }
    out.push(0x21);
    uleb(idx_local as u64, out);
    out.extend_from_slice(&[0x0c, 0, 0x0b, 0x0b]); // br 0 } }
}

// =========================================================================
// 7 Deep Seeded Module Generators
// =========================================================================

/// Family 1: High-register-pressure scalar ALU (16 live locals forcing spills!), loops, `br_table`,
/// `select`, `i64`/`f32`/`f64`, `wide-arithmetic` (`0xfc13..=0xfc16`), and `tail_call`
/// (`return_call`, `return_call_indirect`).
fn gen_scalar_module(rng: &mut Rng) -> Vec<u8> {
    let mut types = vec![3];
    // type 0: () -> (i64, f32, f64)
    types.extend_from_slice(&[0x60, 0, 3, 0x7e, 0x7d, 0x7c]);
    // type 1: (i64, i64, i64) -> i64
    types.extend_from_slice(&[0x60, 3, 0x7e, 0x7e, 0x7e, 1, 0x7e]);
    // type 2: (i32, i64, i64) -> i64 (tail-call targets)
    types.extend_from_slice(&[0x60, 3, 0x7f, 0x7e, 0x7e, 1, 0x7e]);

    let funcs = vec![4, 0, 1, 2, 2];
    let tables = vec![1, 0x70, 0x01, 2, 2]; // funcref [2..2]
    let elems = vec![1, 0x00, 0x41, 0, 0x0b, 2, 2, 3]; // table[0]=f2, table[1]=f3

    let mut globals = vec![3];
    // g0: mut i64 = 0, g1: mut f32 = 1.5, g2: mut f64 = -2.25
    globals.extend_from_slice(&[0x7e, 1, 0x42, 0, 0x0b]);
    globals.extend_from_slice(&[0x7d, 1]);
    emit_f32(&mut globals, 1.5);
    globals.push(0x0b);
    globals.extend_from_slice(&[0x7c, 1]);
    emit_f64(&mut globals, -2.25);
    globals.push(0x0b);

    let mut exps = vec![4];
    push_export(&mut exps, "run", 0, 0);
    push_export(&mut exps, "g_out", 3, 0);
    push_export(&mut exps, "g_f32", 3, 1);
    push_export(&mut exps, "g_f64", 3, 2);

    // func 0 locals:
    //   0..10: 10 x i64 live registers (forces GPR spills!)
    //  10..13:  3 x f32 live registers
    //  13..16:  3 x f64 live registers
    //  16..18:  2 x i32 loop/scratch
    let mut b0 = Vec::new();
    for i in 0..10u32 {
        emit_i64(&mut b0, (rng.next() as i64) >> 17);
        b0.push(0x21);
        uleb(i as u64, &mut b0);
    }
    for i in 10..13u32 {
        emit_f32(&mut b0, rng.dyadic_f32());
        b0.push(0x21);
        uleb(i as u64, &mut b0);
    }
    for i in 13..16u32 {
        emit_f64(&mut b0, rng.dyadic_f64());
        b0.push(0x21);
        uleb(i as u64, &mut b0);
    }

    let i64_binops: &[u8] = &[
        0x7c, 0x7d, 0x7e, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a,
    ];
    let f32_binops: &[u8] = &[0x92, 0x93, 0x94, 0x96, 0x97, 0x98];
    let f64_binops: &[u8] = &[0xa0, 0xa1, 0xa2, 0xa4, 0xa5, 0xa6];

    let steps = 16 + rng.pick(12);
    for _ in 0..steps {
        match rng.pick(9) {
            0 => {
                // High-pressure i64 ALU across arbitrary locals 0..10 + sign-extension ops (`0xc0..=0xc4`)
                let dst = rng.pick(10) as u8;
                let a = rng.pick(10) as u8;
                let b = rng.pick(10) as u8;
                let op = i64_binops[rng.pick(i64_binops.len())];
                b0.extend_from_slice(&[0x20, a, 0x20, b, op]);
                if rng.pick(3) == 0 {
                    // i64.extend8_s (0xc2), i64.extend16_s (0xc3), i64.extend32_s (0xc4)
                    b0.push([0xc2, 0xc3, 0xc4][rng.pick(3)]);
                }
                b0.extend_from_slice(&[0x21, dst]);
            }
            1 => {
                // Wide arithmetic (`0xfc13..=0xfc16`): i64.add128, sub128, mul_wide_s, mul_wide_u!
                let kind = rng.pick(4) as u8;
                let a = rng.pick(10) as u8;
                let b = rng.pick(10) as u8;
                let c = rng.pick(10) as u8;
                let d = rng.pick(10) as u8;
                if kind < 2 {
                    b0.extend_from_slice(&[0x20, a, 0x20, b, 0x20, c, 0x20, d, 0xfc, 0x13 + kind]);
                } else {
                    b0.extend_from_slice(&[0x20, a, 0x20, b, 0xfc, 0x13 + kind]);
                }
                // Stack now has (lo, hi); store hi into c, lo into a!
                b0.extend_from_slice(&[0x21, c, 0x21, a]);
            }
            2 => {
                // Counted loop mutating multiple live locals across backedge
                let iters = 3 + rng.pick(6) as i32;
                let a = rng.pick(10) as u8;
                let b = rng.pick(10) as u8;
                emit_i32(&mut b0, iters);
                b0.extend_from_slice(&[
                    0x21, 16, 0x03, 0x40, // loop {
                    0x20, a, 0x20, b, 0x7c, 0x20, 16, 0xac, 0x85, 0x21, a, 0x20, b, 0x42, 7, 0x7e,
                    0x42, 13, 0x7c, 0x21, b, 0x20, 16, 0x41, 1, 0x6b, 0x22, 16, 0x0d, 0,
                    0x0b, // }
                ]);
            }
            3 => {
                // 4-way br_table updating different locals
                let dst = rng.pick(10) as u8;
                let sel = rng.pick(10) as u8;
                b0.extend_from_slice(&[
                    0x02, 0x7e, // block (result i64)
                    0x02, 0x40, 0x02, 0x40, 0x02, 0x40, // 3 inner blocks
                    0x20, sel, 0xa7, 0x41, 3, 0x71, // (local[sel] as i32) & 3
                    0x0e, 3, 0, 1, 2, 1, // br_table [0, 1, 2] default 1
                    0x0b, 0x20, 0, 0x42, 17, 0x7c, 0x0c, 2, // arm 0
                    0x0b, 0x20, 1, 0x42, 29, 0x85, 0x0c, 1, // arm 1
                    0x0b, 0x20, 2, 0x42, 5, 0x7e, // arm 2
                    0x0b, 0x21, dst,
                ]);
            }
            4 => {
                // f32 & f64 arithmetic + select across all 6 FP locals
                let fd = 10 + rng.pick(3) as u8;
                let fa = 10 + rng.pick(3) as u8;
                let fb = 10 + rng.pick(3) as u8;
                let fop = f32_binops[rng.pick(f32_binops.len())];
                b0.extend_from_slice(&[0x20, fa, 0x20, fb, fop, 0x21, fd]);
                let dd = 13 + rng.pick(3) as u8;
                let da = 13 + rng.pick(3) as u8;
                let db = 13 + rng.pick(3) as u8;
                let dop = f64_binops[rng.pick(f64_binops.len())];
                b0.extend_from_slice(&[0x20, da, 0x20, db, dop, 0x21, dd]);
                // select on i64 and f64
                let s0 = rng.pick(10) as u8;
                let s1 = rng.pick(10) as u8;
                b0.extend_from_slice(&[
                    0x20, s0, 0x20, s1, 0x20, s0, 0xa7, 0x41, 1, 0x71, 0x1b, 0x21, s0,
                ]);
                b0.extend_from_slice(&[
                    0x20, da, 0x20, db, 0x20, s1, 0xa7, 0x41, 1, 0x71, 0x1b, 0x21, dd,
                ]);
            }
            5 => {
                // Direct call to helper (preserves all 16 live locals across call!)
                let a = rng.pick(10) as u8;
                let b = rng.pick(10) as u8;
                let c = rng.pick(10) as u8;
                b0.extend_from_slice(&[0x20, a, 0x20, b, 0x20, c, 0x10, 1, 0x21, a]);
            }
            6 => {
                // Tail-call recursion (`return_call` + `return_call_indirect`)!
                let depth = 4 + rng.pick(8) as i32;
                let a = rng.pick(10) as u8;
                let b = rng.pick(10) as u8;
                emit_i32(&mut b0, depth);
                b0.extend_from_slice(&[0x20, a, 0x20, b, 0x10, 2, 0x21, a]);
            }
            7 => {
                // Saturating float-to-int truncations (`0xfc00..=0xfc07`) on edge floats (NaN/Inf/huge/normal)
                let dst = rng.pick(10) as u8;
                let edge_idx = rng.pick(4);
                let trunc_op = rng.pick(8) as u8;
                if trunc_op < 4 {
                    let f = match edge_idx {
                        0 => f32::NAN,
                        1 => f32::INFINITY,
                        2 => -1e20f32,
                        _ => rng.dyadic_f32() * 100.0,
                    };
                    if trunc_op < 2 {
                        emit_f32(&mut b0, f);
                        b0.extend_from_slice(&[0xfc, trunc_op, 0xac]); // i32.trunc_sat_f32_s/u -> i64
                    } else {
                        emit_f64(&mut b0, f64::from(f));
                        b0.extend_from_slice(&[0xfc, trunc_op, 0xac]); // i32.trunc_sat_f64_s/u -> i64
                    }
                } else {
                    let d = match edge_idx {
                        0 => f64::NAN,
                        1 => f64::NEG_INFINITY,
                        2 => 1e30f64,
                        _ => rng.dyadic_f64() * 1000.0,
                    };
                    if trunc_op < 6 {
                        emit_f32(&mut b0, d as f32);
                        b0.extend_from_slice(&[0xfc, trunc_op]); // i64.trunc_sat_f32_s/u
                    } else {
                        emit_f64(&mut b0, d);
                        b0.extend_from_slice(&[0xfc, trunc_op]); // i64.trunc_sat_f64_s/u
                    }
                }
                b0.extend_from_slice(&[0x20, dst, 0x85, 0x21, dst]);
            }
            _ => {
                // Occasional canonical NaN generation OR rare div-by-zero trap
                let sub = rng.pick(14);
                if sub == 0 {
                    // Rare deliberate trap: div by 0
                    let a = rng.pick(10) as u8;
                    b0.extend_from_slice(&[0x20, a, 0x42, 0, 0x7f, 0x21, a]);
                } else if sub == 1 {
                    // Canonical NaN via 0.0 / 0.0 (f32) and sqrt(-1.0) (f64)
                    emit_f32(&mut b0, 0.0);
                    emit_f32(&mut b0, 0.0);
                    b0.extend_from_slice(&[0x95, 0x21, 12]);
                    emit_f64(&mut b0, -1.0);
                    b0.extend_from_slice(&[0x9f, 0x21, 15]);
                } else {
                    // Safe i64.div_s / i64.rem_u with non-zero divisor
                    let a = rng.pick(10) as u8;
                    let d = 1 + rng.pick(19) as i64;
                    b0.extend_from_slice(&[0x20, a]);
                    emit_i64(&mut b0, d);
                    b0.extend_from_slice(&[if sub & 1 == 0 { 0x7f } else { 0x82 }, 0x21, a]);
                }
            }
        }
    }

    // Fold ALL 10 i64 locals + 3 f32 locals + 3 f64 locals into results & exported globals!
    emit_i64(&mut b0, 0x1234_5678_9abc_def0u64 as i64);
    b0.extend_from_slice(&[0x24, 0]); // g0 = seed
    for i in 0..10u8 {
        b0.extend_from_slice(&[0x23, 0, 0x42, 31, 0x7e, 0x20, i, 0x85, 0x24, 0]);
    }
    // Fold f32 locals 10, 11, 12 -> g1; f64 locals 13, 14, 15 -> g2
    b0.extend_from_slice(&[0x20, 10, 0x20, 11, 0x92, 0x20, 12, 0x92, 0x24, 1]);
    b0.extend_from_slice(&[0x20, 13, 0x20, 14, 0xa0, 0x20, 15, 0xa0, 0x24, 2]);
    // Return (g0, g1, g2)
    b0.extend_from_slice(&[0x23, 0, 0x23, 1, 0x23, 2]);

    // func 1: helper(a, b, c) -> (a * 33 ^ rotl(b, 7)) + c
    let b1 = vec![
        0x20, 0, 0x42, 33, 0x7e, 0x20, 1, 0x42, 7, 0x89, 0x85, 0x20, 2, 0x7c,
    ];
    // func 2: tail_a(n, acc, k) -> if n <= 0 return acc else return_call_indirect type 2 table 0 (n & 1)
    let b2 = vec![
        0x20, 0, 0x41, 0, 0x4c, 0x04, 0x40, 0x20, 1, 0x0f, 0x0b, // if n <= 0 return acc
        0x20, 0, 0x41, 1, 0x6b, // n - 1
        0x20, 1, 0x42, 31, 0x7e, 0x20, 2, 0x7c, // acc * 31 + k
        0x20, 2, 0x20, 0, 0xac, 0x85, // k ^ n
        0x20, 0, 0x41, 1, 0x71, // target = n & 1
        0x13, 2, 0, // return_call_indirect type 2 table 0
    ];
    // func 3: tail_b(n, acc, k) -> if n <= 0 return acc ^ k else return_call 2
    let b3 = vec![
        0x20, 0, 0x41, 0, 0x4c, 0x04, 0x40, 0x20, 1, 0x20, 2, 0x85, 0x0f, 0x0b, 0x20, 0, 0x41, 1,
        0x6b, // n - 1
        0x20, 1, 0x20, 2, 0x7c, 0x42, 7, 0x7c, // acc + k + 7
        0x20, 2, 0x42, 3, 0x7e, // k * 3
        0x12, 2, // return_call 2
    ];

    let mut code = vec![4];
    code.extend_from_slice(&func_body(
        &[(10, &[0x7e]), (3, &[0x7d]), (3, &[0x7c]), (2, &[0x7f])],
        &b0,
    ));
    code.extend_from_slice(&func_body(&[], &b1));
    code.extend_from_slice(&func_body(&[], &b2));
    code.extend_from_slice(&func_body(&[], &b3));

    wasm_mod(&[
        sec(1, &types),
        sec(3, &funcs),
        sec(4, &tables),
        sec(6, &globals),
        sec(7, &exps),
        sec(9, &elems),
        sec(10, &code),
    ])
}

/// Family 2: Multi-memory + `memory64` + `custom-page-sizes` (1-byte pages!) + bulk
/// `memory.copy`/`fill`/`init`/`data.drop` + aligned & unaligned loads/stores + memory grow + OOB.
fn gen_multi_memory_module(rng: &mut Rng) -> Vec<u8> {
    let types = vec![1, 0x60, 0, 1, 0x7e]; // () -> i64
    let funcs = vec![1, 0];

    // 4 memories:
    //   m0: mem32 (min=1, max=3)
    //   m1: mem64 (min=1, max=3)
    //   m2: mem32 custom-page-size=1 (min=1024, max=4096)
    //   m3: mem64 custom-page-size=1 (min=1024, max=4096)
    let mut mems = vec![4];
    mems.extend_from_slice(&[0x01, 1, 3]); // m0
    mems.extend_from_slice(&[0x05, 1, 3]); // m1
    mems.push(0x09); // m2: has_max | custom_page_size
    uleb(1024, &mut mems);
    uleb(4096, &mut mems);
    uleb(0, &mut mems); // log2 = 0 (1-byte pages)
    mems.push(0x0d); // m3: has_max | mem64 | custom_page_size
    uleb(1024, &mut mems);
    uleb(4096, &mut mems);
    uleb(0, &mut mems);

    let globals = vec![1, 0x7e, 1, 0x42, 0, 0x0b]; // g_out
    let mut exps = vec![6];
    push_export(&mut exps, "run", 0, 0);
    push_export(&mut exps, "m0", 2, 0);
    push_export(&mut exps, "m1", 2, 1);
    push_export(&mut exps, "m2", 2, 2);
    push_export(&mut exps, "m3", 2, 3);
    push_export(&mut exps, "g_out", 3, 0);

    let datacount = vec![1];
    let mut data_sec = vec![1, 0x01]; // passive data segment 0 of 64 bytes
    uleb(64, &mut data_sec);
    for _ in 0..64 {
        data_sec.push((rng.next() & 0xff) as u8);
    }

    // locals: 0: i64 ($acc), 1: i32 ($idx32), 2: i64 ($idx64)
    let mut b0 = Vec::new();
    let mut seg0_dropped = false;
    let steps = 14 + rng.pick(12);
    for _ in 0..steps {
        let m = rng.pick(4) as u32;
        let is64 = m == 1 || m == 3;
        let max_safe = if m >= 2 { 900 } else { 4000 };
        let push_addr = |out: &mut Vec<u8>, v: u64| {
            if is64 {
                emit_i64(out, v as i64);
            } else {
                emit_i32(out, v as i32);
            }
        };

        match rng.pick(7) {
            0 => {
                // Random aligned or UNALIGNED i64 store + load with non-zero memarg offset!
                let base = rng.pick(max_safe) as u64;
                let off = rng.pick(32) as u64;
                let val = rng.next() as i64;
                push_addr(&mut b0, base);
                emit_i64(&mut b0, val);
                b0.push(0x37); // i64.store
                emit_memarg(&mut b0, m, 0, off);
                push_addr(&mut b0, base);
                b0.push(0x29); // i64.load
                emit_memarg(&mut b0, m, 0, off);
                emit_mix_i64(&mut b0, 0);
            }
            1 => {
                // Narrow unaligned i32.store16 / i32.store8 + sign/zero-extending loads
                let base = rng.pick(max_safe) as u64;
                let off = rng.pick(16) as u64;
                let val = rng.next() as i32;
                push_addr(&mut b0, base);
                emit_i32(&mut b0, val);
                b0.push(0x3b); // i32.store16
                emit_memarg(&mut b0, m, 0, off);
                push_addr(&mut b0, base);
                b0.push([0x2c, 0x2d, 0x2e, 0x2f][rng.pick(4)]); // load8_s/u, load16_s/u
                emit_memarg(&mut b0, m, 0, off);
                b0.push(0xac); // i64.extend_i32_s
                emit_mix_i64(&mut b0, 0);
            }
            2 => {
                // memory.fill
                let dst = rng.pick(512) as u64;
                let len = (1 + rng.pick(48)) as u64;
                let byte = (rng.next() & 0xff) as i32;
                push_addr(&mut b0, dst);
                emit_i32(&mut b0, byte);
                push_addr(&mut b0, len);
                b0.extend_from_slice(&[0xfc, 0x0b]);
                uleb(m as u64, &mut b0);
            }
            3 => {
                // memory.copy (intra-memory overlapping OR cross-memory!)
                let dst_m = rng.pick(4) as u32;
                let src_m = rng.pick(4) as u32;
                let dst64 = dst_m == 1 || dst_m == 3;
                let src64 = src_m == 1 || src_m == 3;
                let len64 = dst64 && src64;
                let dst = rng.pick(400) as u64;
                let src = rng.pick(400) as u64;
                let len = (1 + rng.pick(40)) as u64;
                if dst64 {
                    emit_i64(&mut b0, dst as i64);
                } else {
                    emit_i32(&mut b0, dst as i32);
                }
                if src64 {
                    emit_i64(&mut b0, src as i64);
                } else {
                    emit_i32(&mut b0, src as i32);
                }
                if len64 {
                    emit_i64(&mut b0, len as i64);
                } else {
                    emit_i32(&mut b0, len as i32);
                }
                b0.extend_from_slice(&[0xfc, 0x0a]);
                uleb(dst_m as u64, &mut b0);
                uleb(src_m as u64, &mut b0);
            }
            4 => {
                // memory.init from passive segment 0 (and occasionally data.drop!)
                if !seg0_dropped {
                    let dst = rng.pick(400) as u64;
                    let src = rng.pick(32) as i32;
                    let len = (1 + rng.pick(24)) as i32;
                    push_addr(&mut b0, dst);
                    emit_i32(&mut b0, src);
                    emit_i32(&mut b0, len);
                    b0.extend_from_slice(&[0xfc, 0x08, 0]);
                    uleb(m as u64, &mut b0);
                    if rng.pick(8) == 0 {
                        b0.extend_from_slice(&[0xfc, 0x09, 0]); // data.drop 0
                        seg0_dropped = true;
                    }
                }
            }
            5 => {
                // memory.grow + memory.size (works on both 64KiB and 1-byte custom-page memories!)
                let delta = if m >= 2 { 64 } else { 1 };
                push_addr(&mut b0, delta);
                b0.push(0x40);
                uleb(m as u64, &mut b0);
                if !is64 {
                    b0.push(0xac);
                }
                emit_mix_i64(&mut b0, 0);
                b0.push(0x3f);
                uleb(m as u64, &mut b0);
                if !is64 {
                    b0.push(0xad);
                }
                emit_mix_i64(&mut b0, 0);
            }
            _ => {
                // Occasional deliberate OOB trap (~1 in 12)
                if rng.pick(12) == 0 {
                    let oob = if m >= 2 { 8192 } else { 4 * 65536 };
                    push_addr(&mut b0, oob);
                    b0.push(0x28);
                    emit_memarg(&mut b0, m, 0, 0);
                    b0.push(0xad);
                    emit_mix_i64(&mut b0, 0);
                }
            }
        }
    }

    // Checksum touched prefix of all 4 linear memories into acc_local 0!
    emit_mem_checksum(&mut b0, 0, false, 1024, 1, 0);
    emit_mem_checksum(&mut b0, 1, true, 1024, 2, 0);
    emit_mem_checksum(&mut b0, 2, false, 1024, 1, 0);
    emit_mem_checksum(&mut b0, 3, true, 1024, 2, 0);
    b0.extend_from_slice(&[0x20, 0, 0x24, 0, 0x20, 0]); // g_out = acc; return acc

    let mut code = vec![1];
    code.extend_from_slice(&func_body(&[(1, &[0x7e]), (1, &[0x7f]), (1, &[0x7e])], &b0));

    wasm_mod(&[
        sec(1, &types),
        sec(3, &funcs),
        sec(5, &mems),
        sec(6, &globals),
        sec(7, &exps),
        sec(12, &datacount),
        sec(10, &code),
        sec(11, &data_sec),
    ])
}

/// Family 3: 128-bit SIMD + `relaxed-simd` (arithmetic, shuffles, swizzles, lane extract/replace,
/// splats, saturating/widening ops, bitselect, relaxed FMA/min/max, SIMD loads/stores).
fn gen_simd_module(rng: &mut Rng) -> Vec<u8> {
    let types = vec![1, 0x60, 0, 1, 0x7e];
    let funcs = vec![1, 0];
    let mems = vec![1, 0x01, 1, 2];
    let globals = vec![1, 0x7e, 1, 0x42, 0, 0x0b];
    let mut exps = vec![3];
    push_export(&mut exps, "run", 0, 0);
    push_export(&mut exps, "m0", 2, 0);
    push_export(&mut exps, "g_out", 3, 0);

    // locals: 0: i64 ($acc), 1: i32 ($idx), 2..6: 4 x v128
    let mut b0 = Vec::new();
    // Initialize integer vectors (locals 2, 3) and exact-dyadic float vectors (locals 4, 5)
    for loc in 2..=3u8 {
        emit_simd(&mut b0, 0x0c);
        for _ in 0..16 {
            b0.push((rng.next() & 0xff) as u8);
        }
        b0.extend_from_slice(&[0x21, loc]);
    }
    // local 4: f32x4 of exact dyadic floats; local 5: f64x2 of exact dyadic floats
    emit_simd(&mut b0, 0x0c);
    for _ in 0..4 {
        b0.extend_from_slice(&rng.dyadic_f32().to_bits().to_le_bytes());
    }
    b0.extend_from_slice(&[0x21, 4]);
    emit_simd(&mut b0, 0x0c);
    for _ in 0..2 {
        b0.extend_from_slice(&rng.dyadic_f64().to_bits().to_le_bytes());
    }
    b0.extend_from_slice(&[0x21, 5]);

    // Integer SIMD binops including saturating & widening & dot ops!
    let int_binops: &[u32] = &[
        0x4e, 0x50, 0x51, // v128.and/or/xor
        0x6e, 0x6f, 0x70, 0x71, 0x72, 0x73, // i8x16.add/add_sat_s/u/sub/sub_sat_s/u
        0x76, 0x77, 0x78, 0x79, 0x7b, // i8x16.min/max/avgr_u
        0x8e, 0x8f, 0x90, 0x91, 0x92, 0x93, 0x95, 0x9c, 0x9d, 0x9e,
        0x9f, // i16x8 add/sat/mul/extmul
        0x99, 0xba, // i16x8.q15mulr_sat_s, i32x4.dot_i16x8_s
        0xae, 0xb1, 0xb5, 0xbc, 0xbd, 0xbe, 0xbf, // i32x4 add/sub/mul/extmul
        0xce, 0xd1, 0xd5, // i64x2 add/sub/mul
    ];

    let steps = 14 + rng.pick(12);
    for _ in 0..steps {
        match rng.pick(8) {
            0 => {
                // Integer vector arithmetic / saturating / widening
                let op = int_binops[rng.pick(int_binops.len())];
                let dst = 2 + rng.pick(2) as u8;
                let a = 2 + rng.pick(2) as u8;
                let b = 2 + rng.pick(2) as u8;
                b0.extend_from_slice(&[0x20, a, 0x20, b]);
                emit_simd(&mut b0, op);
                b0.extend_from_slice(&[0x21, dst]);
            }
            1 => {
                // Shuffle (`i8x16.shuffle`) + swizzle (`i8x16.swizzle`)
                if rng.pick(2) == 0 {
                    b0.extend_from_slice(&[0x20, 2, 0x20, 3]);
                    emit_simd(&mut b0, 0x0d);
                    for _ in 0..16 {
                        b0.push(rng.pick(32) as u8);
                    }
                    b0.extend_from_slice(&[0x21, 2]);
                } else {
                    b0.extend_from_slice(&[0x20, 2, 0x20, 3]);
                    emit_simd(&mut b0, 0x0e);
                    b0.extend_from_slice(&[0x21, 3]);
                }
            }
            2 => {
                // Splat + lane extract + lane replace
                let v = rng.small_i32();
                emit_i32(&mut b0, v);
                emit_simd(&mut b0, 0x11); // i32x4.splat
                let lane = rng.pick(4) as u8;
                emit_i32(&mut b0, rng.small_i32());
                emit_simd(&mut b0, 0x1c); // i32x4.replace_lane
                b0.push(lane);
                b0.extend_from_slice(&[0x20, 2]);
                emit_simd(&mut b0, 0x51); // v128.xor
                b0.extend_from_slice(&[0x22, 2]);
                emit_simd(&mut b0, 0x1b); // i32x4.extract_lane
                b0.push(lane);
                b0.push(0xac);
                emit_mix_i64(&mut b0, 0);
            }
            3 => {
                // v128.bitselect + i8x16.relaxed_laneselect / i32x4.relaxed_laneselect
                let op = [0x52u32, 0x109, 0x10b][rng.pick(3)];
                b0.extend_from_slice(&[0x20, 2, 0x20, 3]);
                // Mask with 0x00 or 0xff per byte so relaxed_laneselect is 100% spec-deterministic!
                emit_simd(&mut b0, 0x0c);
                for _ in 0..4 {
                    let m = if rng.pick(2) == 0 { 0u32 } else { u32::MAX };
                    b0.extend_from_slice(&m.to_le_bytes());
                }
                emit_simd(&mut b0, op);
                b0.extend_from_slice(&[0x21, 2]);
            }
            4 => {
                // Relaxed FMA (`f32x4.relaxed_madd`/`nmadd` & `f64x2.relaxed_madd`/`nmadd`)
                // using exact small dyadic floats (identical under fused FMA3 and SSE2 fallback!)
                let is64 = rng.pick(2) == 1;
                let op = match (is64, rng.pick(2) == 1) {
                    (false, false) => 0x105,
                    (false, true) => 0x106,
                    (true, false) => 0x107,
                    (true, true) => 0x108,
                };
                // Push fresh bounded dyadic vectors a, b, c so values never overflow/round!
                for _ in 0..3 {
                    emit_simd(&mut b0, 0x0c);
                    if is64 {
                        for _ in 0..2 {
                            b0.extend_from_slice(&rng.dyadic_f64().to_bits().to_le_bytes());
                        }
                    } else {
                        for _ in 0..4 {
                            b0.extend_from_slice(&rng.dyadic_f32().to_bits().to_le_bytes());
                        }
                    }
                }
                emit_simd(&mut b0, op);
                b0.extend_from_slice(&[0x22, if is64 { 5 } else { 4 }]);
                emit_simd(&mut b0, 0x1d); // i64x2.extract_lane 0
                b0.push(0);
                emit_mix_i64(&mut b0, 0);
            }
            5 => {
                // Relaxed min/max on distinct finite non-zero floats + relaxed_dot_i8x16_i7x16!
                if rng.pick(2) == 0 {
                    let is64 = rng.pick(2) == 1;
                    let op = match (is64, rng.pick(2) == 1) {
                        (false, false) => 0x10d,
                        (false, true) => 0x10e,
                        (true, false) => 0x10f,
                        (true, true) => 0x110,
                    };
                    for side in 0..2 {
                        emit_simd(&mut b0, 0x0c);
                        if is64 {
                            for _ in 0..2 {
                                let v = (rng.range_i32(1, 30) as f64) + (side as f64) * 0.5;
                                b0.extend_from_slice(&v.to_bits().to_le_bytes());
                            }
                        } else {
                            for _ in 0..4 {
                                let v = (rng.range_i32(1, 30) as f32) + (side as f32) * 0.5;
                                b0.extend_from_slice(&v.to_bits().to_le_bytes());
                            }
                        }
                    }
                    emit_simd(&mut b0, op);
                    emit_simd(&mut b0, 0x1d);
                    b0.push(0);
                    emit_mix_i64(&mut b0, 0);
                } else {
                    // i32x4.relaxed_dot_i8x16_i7x16_add_s (b lanes in 0..=127 for determinism!)
                    b0.extend_from_slice(&[0x20, 2]);
                    emit_simd(&mut b0, 0x0c);
                    for _ in 0..16 {
                        b0.push((rng.next() & 0x7f) as u8);
                    }
                    b0.extend_from_slice(&[0x20, 3]);
                    emit_simd(&mut b0, 0x113);
                    b0.extend_from_slice(&[0x21, 3]);
                }
            }
            6 => {
                // SIMD memory store, load, splat-load, lane-load/store
                let off = (rng.pick(128) * 16) as i32;
                emit_i32(&mut b0, off);
                b0.extend_from_slice(&[0x20, 2]);
                emit_simd(&mut b0, 0x0b); // v128.store
                emit_memarg(&mut b0, 0, 0, 0);
                emit_i32(&mut b0, off);
                let load_op = [0x00u32, 0x01, 0x04, 0x09, 0x5c, 0x5d][rng.pick(6)];
                emit_simd(&mut b0, load_op);
                emit_memarg(&mut b0, 0, 0, 0);
                b0.extend_from_slice(&[0x21, 3]);
                // v128.load32_lane
                emit_i32(&mut b0, off + 4);
                b0.extend_from_slice(&[0x20, 2]);
                emit_simd(&mut b0, 0x56);
                emit_memarg(&mut b0, 0, 0, 0);
                b0.push(rng.pick(4) as u8);
                b0.extend_from_slice(&[0x21, 2]);
            }
            _ => {
                // Unary ops: i16x8.extadd_pairwise_i8x16_s, v128.any_true, i32x4.bitmask
                b0.extend_from_slice(&[0x20, 2]);
                emit_simd(&mut b0, 0x7c);
                b0.extend_from_slice(&[0x21, 2]);
                b0.extend_from_slice(&[0x20, 2]);
                emit_simd(&mut b0, 0x53); // v128.any_true
                b0.extend_from_slice(&[0x20, 3]);
                emit_simd(&mut b0, 0xa4); // i32x4.bitmask
                b0.extend_from_slice(&[0x6a, 0xac]);
                emit_mix_i64(&mut b0, 0);
            }
        }
        // Mix vector lanes into accumulator
        b0.extend_from_slice(&[0x20, 2]);
        emit_simd(&mut b0, 0x1d);
        b0.push(0);
        emit_mix_i64(&mut b0, 0);
        b0.extend_from_slice(&[0x20, 2]);
        emit_simd(&mut b0, 0x1d);
        b0.push(1);
        emit_mix_i64(&mut b0, 0);
    }

    emit_mem_checksum(&mut b0, 0, false, 2048, 1, 0);
    b0.extend_from_slice(&[0x20, 0, 0x24, 0, 0x20, 0]);

    let mut code = vec![1];
    code.extend_from_slice(&func_body(&[(1, &[0x7e]), (1, &[0x7f]), (4, &[0x7b])], &b0));

    wasm_mod(&[
        sec(1, &types),
        sec(3, &funcs),
        sec(5, &mems),
        sec(6, &globals),
        sec(7, &exps),
        sec(10, &code),
    ])
}

/// Family 4: WasmGC + `custom_descriptors` (struct hierarchies, packed `i8`/`i16` fields,
/// `ref.i31`, `struct.new_desc`, `ref.get_desc`, `ref.cast_desc_eq`, `br_on_cast_desc_eq`,
/// `array.new`/`fill`/`copy`, plus deliberate GC pressure triggering Minor & Major GC!).
fn gen_gc_descriptors_module(rng: &mut Rng) -> Vec<u8> {
    // Type section (2 entries: rec group of 6 GC types [0..5] + func type 6):
    //   0: sub () (struct (mut i32) (mut i64) (mut i8) (mut i16))
    //   1: sub (0) (struct (mut i32) (mut i64) (mut i8) (mut i16) (mut (ref null any)))
    //   2: array (mut i8)
    //   3: array (mut i16)
    //   4: sub (descriptor 5) (struct (mut i32) (mut (ref null 0)))
    //   5: sub (describes 4) (struct (i64))
    //   6: () -> i64
    let types = vec![
        2, // 2 top-level entries
        0x4e, 6, // rec group of 6 types (indices 0..5)
        // type 0: base struct { mut i32, mut i64, mut i8, mut i16 }
        0x50, 0, 0x5f, 4, 0x7f, 1, 0x7e, 1, 0x78, 1, 0x77, 1,
        // type 1: sub (0) struct { mut i32, mut i64, mut i8, mut i16, mut anyref }
        0x50, 1, 0, 0x5f, 5, 0x7f, 1, 0x7e, 1, 0x78, 1, 0x77, 1, 0x6e, 1,
        // type 2: array (mut i8)
        0x5e, 0x78, 1, // type 3: array (mut i16)
        0x5e, 0x77, 1, // type 4: sub (descriptor 5) struct { mut i32, mut (ref null 0) }
        0x50, 0, 0x4d, 5, 0x5f, 2, 0x7f, 1, 0x63, 0, 1,
        // type 5: sub (describes 4) struct { i64 }
        0x50, 0, 0x4c, 4, 0x5f, 1, 0x7e, 0, // type 6: () -> i64
        0x60, 0, 1, 0x7e,
    ];
    let funcs = vec![1, 6];
    let globals = vec![1, 0x7e, 1, 0x42, 0, 0x0b];
    let mut exps = vec![2];
    push_export(&mut exps, "run", 0, 0);
    push_export(&mut exps, "g_out", 3, 0);
    let datacount = vec![1];
    let mut data_sec = vec![1, 0x01, 32];
    for _ in 0..32 {
        data_sec.push((rng.next() & 0xff) as u8);
    }

    // locals:
    //   0: i64 ($acc)
    //   1: i32 ($loop_i)
    //   2: (ref null 0) ($base_root)
    //   3: (ref null 2) ($arr8)
    //   4: (ref null 3) ($arr16)
    //   5: (ref null (exact 5)) ($desc_a)
    //   6: (ref null (exact 5)) ($desc_b)
    //   7: (ref null 4) ($described)
    //   8: anyref ($any)
    let mut b0 = Vec::new();
    // Create desc_a and desc_b
    emit_i64(&mut b0, (rng.next() as i64) >> 12);
    emit_gc(&mut b0, 0x00);
    b0.extend_from_slice(&[5, 0x21, 5]);
    emit_i64(&mut b0, (rng.next() as i64) >> 12);
    emit_gc(&mut b0, 0x00);
    b0.extend_from_slice(&[5, 0x21, 6]);
    // Create base struct (type 1 subtype of 0) with packed i8/i16 values
    emit_i32(&mut b0, rng.small_i32());
    emit_i64(&mut b0, rng.next() as i64);
    emit_i32(&mut b0, rng.range_i32(-128, 128));
    emit_i32(&mut b0, rng.range_i32(-32768, 32768));
    emit_i32(&mut b0, rng.small_i32());
    emit_gc(&mut b0, 0x1c); // ref.i31
    emit_gc(&mut b0, 0x00);
    b0.extend_from_slice(&[1, 0x21, 2]);
    // Create described struct (type 4) with desc_a
    emit_i32(&mut b0, rng.small_i32());
    b0.extend_from_slice(&[0x20, 2, 0x20, 5, 0xd4]);
    emit_gc(&mut b0, 0x20); // struct.new_desc 4
    b0.extend_from_slice(&[4, 0x21, 7]);
    // Create packed arrays via array.new_data & array.new
    emit_i32(&mut b0, 0);
    emit_i32(&mut b0, 16);
    emit_gc(&mut b0, 0x09); // array.new_data type 2 seg 0
    b0.extend_from_slice(&[2, 0, 0x21, 3]);
    emit_i32(&mut b0, rng.range_i32(-20000, 20000));
    emit_i32(&mut b0, 12);
    emit_gc(&mut b0, 0x06); // array.new type 3
    b0.extend_from_slice(&[3, 0x21, 4]);

    let steps = 10 + rng.pick(8);
    for _ in 0..steps {
        match rng.pick(6) {
            0 => {
                // Packed i8/i16 struct.get_s/u & struct.set + subtype ref.test/ref.cast + ref.i31
                b0.extend_from_slice(&[0x20, 2]);
                emit_i32(&mut b0, rng.range_i32(-200, 200));
                emit_gc(&mut b0, 0x05); // struct.set 0 2 (i8)
                b0.extend_from_slice(&[0, 2]);
                b0.extend_from_slice(&[0x20, 2]);
                emit_gc(&mut b0, if rng.pick(2) == 0 { 0x03 } else { 0x04 }); // struct.get_s/u 0 2
                b0.extend_from_slice(&[0, 2, 0xac]);
                emit_mix_i64(&mut b0, 0);
                b0.extend_from_slice(&[0x20, 2]);
                emit_gc(&mut b0, if rng.pick(2) == 0 { 0x03 } else { 0x04 }); // struct.get_s/u 0 3 (i16)
                b0.extend_from_slice(&[0, 3, 0xac]);
                emit_mix_i64(&mut b0, 0);
                // ref.test subtype 1 + i31 roundtrip
                b0.extend_from_slice(&[0x20, 2]);
                emit_gc(&mut b0, 0x17); // ref.cast 1
                b0.push(1);
                emit_gc(&mut b0, 0x02); // struct.get 1 4 (anyref -> i31)
                b0.extend_from_slice(&[1, 4]);
                emit_gc(&mut b0, 0x17); // ref.cast i31 (0x6c)
                b0.push(0x6c);
                emit_gc(&mut b0, if rng.pick(2) == 0 { 0x1d } else { 0x1e }); // i31.get_s/u
                b0.push(0xac);
                emit_mix_i64(&mut b0, 0);
            }
            1 => {
                // array.fill + array.copy + array.get_s/u + array.len on packed i8 & i16 arrays
                let at = rng.pick(6) as i32;
                let len = (1 + rng.pick(5)) as i32;
                b0.extend_from_slice(&[0x20, 3]);
                emit_i32(&mut b0, at);
                emit_i32(&mut b0, rng.range_i32(-128, 128));
                emit_i32(&mut b0, len);
                emit_gc(&mut b0, 0x10); // array.fill 2
                b0.push(2);
                b0.extend_from_slice(&[0x20, 3]);
                emit_i32(&mut b0, 2);
                b0.extend_from_slice(&[0x20, 3]);
                emit_i32(&mut b0, 0);
                emit_i32(&mut b0, 8);
                emit_gc(&mut b0, 0x11); // array.copy 2 2
                b0.extend_from_slice(&[2, 2]);
                b0.extend_from_slice(&[0x20, 3]);
                emit_i32(&mut b0, rng.pick(16) as i32);
                emit_gc(&mut b0, if rng.pick(2) == 0 { 0x0c } else { 0x0d }); // array.get_s/u 2
                b0.extend_from_slice(&[2, 0xac]);
                emit_mix_i64(&mut b0, 0);
                b0.extend_from_slice(&[0x20, 4]);
                emit_i32(&mut b0, rng.pick(12) as i32);
                emit_gc(&mut b0, if rng.pick(2) == 0 { 0x0c } else { 0x0d }); // array.get_s/u 3
                b0.extend_from_slice(&[3, 0xac]);
                emit_mix_i64(&mut b0, 0);
            }
            2 => {
                // custom_descriptors: br_on_cast_desc_eq (both matching desc_a and mismatching desc_b!)
                let d_loc = if rng.pick(2) == 0 { 5u8 } else { 6u8 };
                // block (result (ref 4)) { local.get 7; local.get d_loc; br_on_cast_desc_eq flags=1 lbl=0 any -> 4; drop; local.get 7; ref.as_non_null }
                b0.extend_from_slice(&[0x02, 0x64, 4, 0x20, 7, 0x20, d_loc]);
                emit_gc(&mut b0, 0x25); // br_on_cast_desc_eq
                b0.extend_from_slice(&[1, 0, 0x6e, 4, 0x1a, 0x20, 7, 0xd4, 0x0b]);
                emit_gc(&mut b0, 0x02); // struct.get 4 0
                b0.extend_from_slice(&[4, 0, 0xac]);
                emit_mix_i64(&mut b0, 0);
            }
            3 => {
                // custom_descriptors: ref.get_desc + ref.cast_desc_eq (succeeding, or rare failing trap)
                b0.extend_from_slice(&[0x20, 7]);
                emit_gc(&mut b0, 0x22); // ref.get_desc 4
                b0.push(4);
                emit_gc(&mut b0, 0x02); // struct.get 5 0 (i64)
                b0.extend_from_slice(&[5, 0]);
                emit_mix_i64(&mut b0, 0);
                let trap_cast = rng.pick(16) == 0;
                b0.extend_from_slice(&[0x20, 7, 0x20, if trap_cast { 6 } else { 5 }]);
                emit_gc(&mut b0, 0x23); // ref.cast_desc_eq 4
                b0.push(4);
                emit_gc(&mut b0, 0x02); // struct.get 4 0
                b0.extend_from_slice(&[4, 0, 0xac]);
                emit_mix_i64(&mut b0, 0);
            }
            4 => {
                // GC pressure churn loop! Allocates 2,500 temporary structs + arrays while
                // keeping live described struct (local 7), base struct (local 2), arrays (3, 4),
                // and descriptors (5, 6) rooted across Minor & Major GC collections!
                emit_i32(&mut b0, 2500);
                b0.extend_from_slice(&[
                    0x21, 1, 0x03, 0x40, // loop {
                    0x20, 1, 0x42, 7, 0x20, 1, 0x20, 1, 0x20, 2,
                ]);
                emit_gc(&mut b0, 0x00); // struct.new 1
                b0.extend_from_slice(&[1, 0x21, 8]); // $any = tmp struct
                emit_i32(&mut b0, 40);
                emit_gc(&mut b0, 0x07); // array.new_default 2 (40B)
                b0.extend_from_slice(&[2, 0x1a]);
                b0.extend_from_slice(&[0x20, 1, 0x41, 1, 0x6b, 0x22, 1, 0x0d, 0, 0x0b]);
            }
            _ => {
                // Allocate fresh described struct referencing existing base struct + check desc
                emit_i32(&mut b0, rng.small_i32());
                b0.extend_from_slice(&[0x20, 2, 0x20, 5, 0xd4]);
                emit_gc(&mut b0, 0x20); // struct.new_desc 4
                b0.extend_from_slice(&[4, 0x22, 7]);
                emit_gc(&mut b0, 0x02); // struct.get 4 1 -> base struct
                b0.extend_from_slice(&[4, 1]);
                emit_gc(&mut b0, 0x02); // struct.get 0 1 (i64)
                b0.extend_from_slice(&[0, 1]);
                emit_mix_i64(&mut b0, 0);
            }
        }
    }

    // Final verification read of all live GC roots after churn!
    b0.extend_from_slice(&[0x20, 7]);
    emit_gc(&mut b0, 0x22);
    b0.push(4);
    emit_gc(&mut b0, 0x02);
    b0.extend_from_slice(&[5, 0]);
    emit_mix_i64(&mut b0, 0);
    b0.extend_from_slice(&[0x20, 0, 0x24, 0, 0x20, 0]);

    let mut code = vec![1];
    code.extend_from_slice(&func_body(
        &[
            (1, &[0x7e]),
            (1, &[0x7f]),
            (1, &[0x63, 0]),
            (1, &[0x63, 2]),
            (1, &[0x63, 3]),
            (2, &[0x63, 0x62, 5]),
            (1, &[0x63, 4]),
            (1, &[0x6e]),
        ],
        &b0,
    ));

    wasm_mod(&[
        sec(1, &types),
        sec(3, &funcs),
        sec(6, &globals),
        sec(7, &exps),
        sec(12, &datacount),
        sec(10, &code),
        sec(11, &data_sec),
    ])
}

/// Family 5: Exception Handling (`try_table`, `throw`, `throw_ref`) with nested `catch`,
/// `catch_ref`, `catch_all`, `catch_all_ref`, cross-function throws, traps NOT caught by
/// `catch_all`, and live WasmGC structs across catch blocks & inside exception payloads!
fn gen_exceptions_module(rng: &mut Rng) -> Vec<u8> {
    // Types:
    //   0: struct { mut i32, mut i64 } ($box)
    //   1: () -> i64
    //   2: (i32) -> ()                      (tag 0)
    //   3: (i32, i64, (ref null 0)) -> ()   (tag 1 & cross-func thrower)
    //   4: () -> (i32, exnref)              (block type for catch_ref tag 0)
    //   5: () -> (i32, i64, (ref null 0), exnref) (block type for catch_ref tag 1)
    let mut types = vec![6];
    types.extend_from_slice(&[0x5f, 2, 0x7f, 1, 0x7e, 1]); // 0: $box
    types.extend_from_slice(&[0x60, 0, 1, 0x7e]); // 1: () -> i64
    types.extend_from_slice(&[0x60, 1, 0x7f, 0]); // 2: (i32) -> ()
    types.extend_from_slice(&[0x60, 3, 0x7f, 0x7e, 0x63, 0, 0]); // 3: (i32, i64, (ref null 0)) -> ()
    types.extend_from_slice(&[0x60, 0, 2, 0x7f, 0x69]); // 4: () -> (i32, exnref)
    types.extend_from_slice(&[0x60, 0, 4, 0x7f, 0x7e, 0x63, 0, 0x69]); // 5

    let funcs = vec![3, 1, 3, 3]; // f0=run, f1=thrower, f2=outer_thrower (tail calls f1)
    let tags = vec![2, 0x00, 2, 0x00, 3]; // tag 0: (i32), tag 1: (i32, i64, (ref null 0))
    let globals = vec![1, 0x7e, 1, 0x42, 0, 0x0b];
    let mut exps = vec![2];
    push_export(&mut exps, "run", 0, 0);
    push_export(&mut exps, "g_out", 3, 0);

    // f1(code: i32, val: i64, bx: (ref null 0)):
    //   churns a few GC structs, then if (code & 1) == 0 throws tag 0 (code + 7)
    //   else throws tag 1 (code * 3, val ^ 0x55, bx)!
    let mut b1 = Vec::new();
    // Minor GC churn inside throwing callee: allocate 120 temp boxes!
    emit_i32(&mut b1, 120);
    b1.extend_from_slice(&[0x21, 3, 0x03, 0x40, 0x20, 3, 0x20, 1]);
    emit_gc(&mut b1, 0x00);
    b1.extend_from_slice(&[0, 0x1a, 0x20, 3, 0x41, 1, 0x6b, 0x22, 3, 0x0d, 0, 0x0b]);
    // Branch on (code & 1)
    b1.extend_from_slice(&[
        0x20, 0, 0x41, 1, 0x71, 0x45, 0x04, 0x40, // if (code & 1) == 0
        0x20, 0, 0x41, 7, 0x6a, 0x08, 0,    // throw tag 0
        0x0b, // end if
        0x20, 0, 0x41, 3, 0x6c, 0x20, 1, 0x42, 0x55, 0x85, 0x20, 2, 0x08, 1, // throw tag 1
    ]);

    // f2: tail-calls f1 via return_call!
    let b2 = vec![0x20, 0, 0x20, 1, 0x20, 2, 0x12, 1];

    // f0 ("run"): locals: 0: i64 ($acc), 1: exnref ($ex), 2: (ref null 0) ($live_box), 3: (ref null 0) ($caught_box)
    let mut b0 = Vec::new();
    // Create live GC struct $live_box kept live across ALL catch blocks!
    emit_i32(&mut b0, rng.small_i32());
    emit_i64(&mut b0, rng.next() as i64);
    emit_gc(&mut b0, 0x00);
    b0.extend_from_slice(&[0, 0x21, 2]);

    let steps = 8 + rng.pick(8);
    for _ in 0..steps {
        let v = rng.small_i32();
        let k = rng.next() as i64;
        match rng.pick(6) {
            0 => {
                // Cross-function throw of tag 0 caught by `catch`
                b0.extend_from_slice(&[0x02, 0x7f, 0x1f, 0x40, 1, 0x00, 0, 0]);
                emit_i32(&mut b0, v & !1);
                emit_i64(&mut b0, k);
                b0.extend_from_slice(&[0x20, 2, 0x10, 2, 0x0b, 0x00, 0x0b, 0xac]);
                emit_mix_i64(&mut b0, 0);
            }
            1 => {
                // Nested try_table: inner `catch_ref tag 1` carrying GC box -> save exn -> `throw_ref` -> outer `catch tag 1`!
                b0.extend_from_slice(&[
                    0x02, 0x7e, // outer block (result i64)
                    0x1f, 0x40, 1, 0x02,
                    0, // outer try_table (catch_all -> 0? No, use catch_ref tag 1!)
                ]);
                // Replace with clean nested catch_ref -> throw_ref -> catch_all_ref -> catch!
                b0.truncate(b0.len() - 7);
                b0.extend_from_slice(&[
                    0x02, 0x7f, // outer block (result i32)
                    0x1f, 0x40, 1, 0x00, 0, 0, // outer try_table (catch tag 0 -> 0)
                    0x02, 4, // inner block (result i32 exnref)
                    0x1f, 0x40, 1, 0x01, 0, 0, // inner try_table (catch_ref tag 0 -> 0)
                ]);
                emit_i32(&mut b0, v & !1);
                emit_i64(&mut b0, k);
                b0.extend_from_slice(&[
                    0x20, 2, 0x10, 2, // call f2 -> throws tag 0!
                    0x0b, 0x00,
                    0x0b, // end try_table, unreachable, end inner block -> (i32, exnref)
                    0x21, 1,    // save exnref in local 1
                    0xac, // i64.extend_i32_s
                ]);
                emit_mix_i64(&mut b0, 0);
                b0.extend_from_slice(&[
                    0x20, 1, 0x0a, // throw_ref local 1 -> caught by outer catch tag 0!
                    0x0b, 0x00,
                    0x0b, // end outer try_table, unreachable, end outer block -> i32
                    0xac,
                ]);
                emit_mix_i64(&mut b0, 0);
            }
            2 => {
                // Catch tag 1 with live GC struct payload via `catch_ref tag 1`, inspect GC struct, rethrow via `catch_all_ref`!
                b0.extend_from_slice(&[
                    0x02, 0x69, // outer block (result exnref)
                    0x1f, 0x40, 1, 0x03, 0, // outer try_table (catch_all_ref -> 0)
                    0x02, 5, // inner block (result i32, i64, (ref null 0), exnref)
                    0x1f, 0x40, 1, 0x01, 1, 0, // inner try_table (catch_ref tag 1 -> 0)
                ]);
                emit_i32(&mut b0, v | 1);
                emit_i64(&mut b0, k);
                b0.extend_from_slice(&[
                    0x20, 2, 0x10, 1, // call f1 -> throws tag 1 with $live_box!
                    0x0b, 0x00, 0x0b, // end inner -> stack: (i32, i64, (ref null 0), exnref)
                    0x21, 1, // exnref -> local 1
                    0x21, 3, // box -> local 3
                ]);
                emit_mix_i64(&mut b0, 0); // mix i64
                b0.push(0xac);
                emit_mix_i64(&mut b0, 0); // mix i32
                // Read fields from caught GC box!
                b0.extend_from_slice(&[0x20, 3]);
                emit_gc(&mut b0, 0x02);
                b0.extend_from_slice(&[0, 1]);
                emit_mix_i64(&mut b0, 0);
                // Re-throw into outer catch_all_ref!
                b0.extend_from_slice(&[0x20, 1, 0x0a, 0x0b, 0x00, 0x0b, 0x1a]);
            }
            3 => {
                // Nested catch_all swallowing tag 1 while live GC box survives!
                b0.extend_from_slice(&[0x02, 0x40, 0x1f, 0x40, 1, 0x02, 0]);
                emit_i32(&mut b0, v | 1);
                emit_i64(&mut b0, k);
                b0.extend_from_slice(&[0x20, 2, 0x10, 2, 0x0b, 0x0b]);
                b0.extend_from_slice(&[0x20, 2]);
                emit_gc(&mut b0, 0x02);
                b0.extend_from_slice(&[0, 0, 0xac]);
                emit_mix_i64(&mut b0, 0);
            }
            4 => {
                // Mutate $live_box across a catch block to verify live GC ref integrity!
                b0.extend_from_slice(&[0x20, 2]);
                emit_i32(&mut b0, v);
                emit_gc(&mut b0, 0x05);
                b0.extend_from_slice(&[0, 0]);
            }
            _ => {
                // Rare: trap inside `try_table (catch_all)` (MUST NOT be caught!) OR uncaught throw!
                let sub = rng.pick(12);
                if sub == 0 {
                    // Trap (div by zero) inside try_table (catch_all) -> MUST propagate as Trap!
                    b0.extend_from_slice(&[
                        0x02, 0x40, 0x1f, 0x40, 1, 0x02, 0, 0x41, 1, 0x41, 0, 0x6d, 0x1a, 0x0b,
                        0x0b,
                    ]);
                } else if sub == 1 {
                    // Uncaught throw escaping `run` -> MUST report Exception!
                    emit_i32(&mut b0, v);
                    b0.extend_from_slice(&[0x08, 0]);
                } else {
                    emit_i64(&mut b0, k);
                    emit_mix_i64(&mut b0, 0);
                }
            }
        }
    }

    // Read $live_box after all catches & churn
    b0.extend_from_slice(&[0x20, 2]);
    emit_gc(&mut b0, 0x02);
    b0.extend_from_slice(&[0, 1]);
    emit_mix_i64(&mut b0, 0);
    b0.extend_from_slice(&[0x20, 0, 0x24, 0, 0x20, 0]);

    let mut code = vec![3];
    code.extend_from_slice(&func_body(
        &[(1, &[0x7e]), (1, &[0x69]), (2, &[0x63, 0])],
        &b0,
    ));
    code.extend_from_slice(&func_body(&[(1, &[0x7f])], &b1));
    code.extend_from_slice(&func_body(&[], &b2));

    wasm_mod(&[
        sec(1, &types),
        sec(3, &funcs),
        sec(13, &tags),
        sec(6, &globals),
        sec(7, &exps),
        sec(10, &code),
    ])
}

/// Family 6: Shared-Memory Atomics (`0xfe00..=0xfe4e`) across `i32`/`i64` (8/16/32/64-bit widths),
/// `memory32` (shared & unshared) and `memory64` (shared), plus `fence`, `notify`, `wait32`/`wait64`.
fn gen_atomics_module(rng: &mut Rng) -> Vec<u8> {
    let types = vec![1, 0x60, 0, 1, 0x7e];
    let funcs = vec![1, 0];
    // m0: shared mem32 [1..2], m1: unshared mem32 [1..2], m2: shared mem64 [1..2]
    let mems = vec![3, 0x03, 1, 2, 0x01, 1, 2, 0x07, 1, 2];
    let globals = vec![1, 0x7e, 1, 0x42, 0, 0x0b];
    let mut exps = vec![5];
    push_export(&mut exps, "run", 0, 0);
    push_export(&mut exps, "m0", 2, 0);
    push_export(&mut exps, "m1", 2, 1);
    push_export(&mut exps, "m2", 2, 2);
    push_export(&mut exps, "g_out", 3, 0);

    // (align_log2, width_bytes, is_i64)
    let lane_meta: &[(u8, u32, bool)] = &[
        (2, 4, false), // i32.atomic.*
        (3, 8, true),  // i64.atomic.*
        (0, 1, false), // i32.atomic.*8_u
        (1, 2, false), // i32.atomic.*16_u
        (0, 1, true),  // i64.atomic.*8_u
        (1, 2, true),  // i64.atomic.*16_u
        (2, 4, true),  // i64.atomic.*32_u
    ];

    // locals: 0: i64 ($acc), 1: i32 ($idx32), 2: i64 ($idx64)
    let mut b0 = Vec::new();
    let steps = 14 + rng.pick(12);
    for _ in 0..steps {
        let m = rng.pick(3) as u32;
        let is64 = m == 2;
        let push_a = |out: &mut Vec<u8>, addr: u64| {
            if is64 {
                emit_i64(out, addr as i64);
            } else {
                emit_i32(out, addr as i32);
            }
        };
        match rng.pick(5) {
            0 | 1 => {
                // Full matrix: 9 groups (load, store, add, sub, and, or, xor, xchg, cmpxchg) x 7 widths!
                let lane = rng.pick(7);
                let (align, width, wide) = lane_meta[lane];
                let misalign = u64::from(rng.pick(24) == 0 && width > 1);
                let addr = (rng.pick(128) as u64) * 8 + misalign;
                let group = rng.pick(9);
                push_a(&mut b0, addr);
                if group >= 1 {
                    if wide {
                        emit_i64(&mut b0, rng.next() as i64);
                    } else {
                        emit_i32(&mut b0, rng.next() as i32);
                    }
                }
                if group == 8 {
                    if wide {
                        emit_i64(&mut b0, rng.next() as i64);
                    } else {
                        emit_i32(&mut b0, rng.next() as i32);
                    }
                }
                emit_atomic(&mut b0, (0x10 + group * 7 + lane) as u32);
                emit_memarg(&mut b0, m, align, 0);
                if group != 1 {
                    if !wide {
                        b0.push(0xad);
                    }
                    emit_mix_i64(&mut b0, 0);
                }
            }
            2 => {
                // atomic.fence
                emit_atomic(&mut b0, 0x03);
                b0.push(0);
            }
            3 => {
                // memory.atomic.notify
                push_a(&mut b0, (rng.pick(64) as u64) * 4);
                emit_i32(&mut b0, 1);
                emit_atomic(&mut b0, 0x00);
                emit_memarg(&mut b0, m, 2, 0);
                b0.push(0xad);
                emit_mix_i64(&mut b0, 0);
            }
            _ => {
                // memory.atomic.wait32 / wait64 (timeout = 0 so never blocks; occasionally traps on unshared m1!)
                if m != 1 || rng.pick(10) == 0 {
                    let is_w64 = rng.pick(2) == 1;
                    push_a(&mut b0, (rng.pick(64) as u64) * 8);
                    if is_w64 {
                        emit_i64(&mut b0, rng.small_i32() as i64);
                    } else {
                        emit_i32(&mut b0, rng.small_i32());
                    }
                    emit_i64(&mut b0, 0); // timeout = 0ns
                    emit_atomic(&mut b0, if is_w64 { 0x02 } else { 0x01 });
                    emit_memarg(&mut b0, m, if is_w64 { 3 } else { 2 }, 0);
                    b0.push(0xad);
                    emit_mix_i64(&mut b0, 0);
                }
            }
        }
    }

    emit_mem_checksum(&mut b0, 0, false, 1024, 1, 0);
    emit_mem_checksum(&mut b0, 1, false, 1024, 1, 0);
    emit_mem_checksum(&mut b0, 2, true, 1024, 2, 0);
    b0.extend_from_slice(&[0x20, 0, 0x24, 0, 0x20, 0]);

    let mut code = vec![1];
    code.extend_from_slice(&func_body(&[(1, &[0x7e]), (1, &[0x7f]), (1, &[0x7e])], &b0));

    wasm_mod(&[
        sec(1, &types),
        sec(3, &funcs),
        sec(5, &mems),
        sec(6, &globals),
        sec(7, &exps),
        sec(10, &code),
    ])
}

/// Family 7: Polymorphic `call_indirect` + `call_ref` + `table64` + `WTPGO2` PGO + full
/// `stack-switching` (`0xe0..=0xe6`: `cont.new`, `cont.bind`, `resume`, `suspend`, `resume_throw`,
/// `switch`) carrying live values & WasmGC structs across suspend/resume boundaries!
fn gen_indirect_cont_module(rng: &mut Rng) -> Vec<u8> {
    // Types:
    //   0: struct { mut i32, mut i64 } ($box)
    //   1: (i64, (ref $box)) -> i64             ($ic_fn: polymorphic call_indirect & call_ref)
    //   2: (i32, (ref $box)) -> i64             ($w_full: worker before cont.bind)
    //   3: ((ref $box)) -> i64                  ($w_bound: worker after cont.bind of i32)
    //   4: cont 2                               ($c_full)
    //   5: cont 3                               ($c_bound)
    //   6: (i64, (ref $box)) -> (ref $box)      ($yield_tag: returns (ref $box) so k2 has type $c_bound!)
    //   7: (i32) -> ()                          ($boom_tag: exception tag for resume_throw)
    //   8: () -> i64                            ($run_ty & $peer_a_fn)
    //   9: () -> (i64, (ref $box), (ref $c_bound)) ($on_yield_blk)
    //  10: cont 8                               ($c_unit: () -> i64)
    //  11: (i64, (ref $box), (ref 10)) -> i64   ($peer_b_fn: receives peer_a's continuation!)
    //  12: cont 11                              ($c_peer_b)
    //  13: () -> i64                            ($sw_tag: switch tag returning i64)
    let mut types = vec![14];
    types.extend_from_slice(&[0x5f, 2, 0x7f, 1, 0x7e, 1]); // 0: $box
    types.extend_from_slice(&[0x60, 2, 0x7e, 0x64, 0, 1, 0x7e]); // 1: $ic_fn
    types.extend_from_slice(&[0x60, 2, 0x7f, 0x64, 0, 1, 0x7e]); // 2: $w_full
    types.extend_from_slice(&[0x60, 1, 0x64, 0, 1, 0x7e]); // 3: $w_bound
    types.extend_from_slice(&[0x5d, 2]); // 4: cont 2 ($c_full)
    types.extend_from_slice(&[0x5d, 3]); // 5: cont 3 ($c_bound)
    types.extend_from_slice(&[0x60, 2, 0x7e, 0x64, 0, 1, 0x64, 0]); // 6: $yield_tag -> (ref $box)
    types.extend_from_slice(&[0x60, 1, 0x7f, 0]); // 7: $boom_tag
    types.extend_from_slice(&[0x60, 0, 1, 0x7e]); // 8: () -> i64
    types.extend_from_slice(&[0x60, 0, 3, 0x7e, 0x64, 0, 0x64, 5]); // 9: $on_yield_blk
    types.extend_from_slice(&[0x5d, 8]); // 10: cont 8 ($c_unit)
    types.extend_from_slice(&[0x60, 3, 0x7e, 0x64, 0, 0x64, 10, 1, 0x7e]); // 11: $peer_b_fn
    types.extend_from_slice(&[0x5d, 11]); // 12: cont 11 ($c_peer_b)
    types.extend_from_slice(&[0x60, 0, 1, 0x7e]); // 13: $sw_tag

    // Functions (0..8):
    //   0..3: 4 polymorphic targets of type 1 ($ic_fn)
    //   4: worker_suspend (type 2: $w_full) -> suspends twice with GC $box + catches resume_throw!
    //   5: peer_a (type 8: () -> i64) -> switches to peer_b under $sw_tag carrying GC $box!
    //   6: peer_b (type 11: $peer_b_fn) -> reads GC $box, resumes peer_a, returns i64!
    //   7: run (type 8: () -> i64)
    let funcs = vec![8, 1, 1, 1, 1, 2, 8, 11, 8];

    // Tables:
    //   t0: funcref table32 [4..8]
    //   t1: funcref table64 [4..8] (flags=0x05!)
    let tables = vec![
        2, // 2 tables
        0x70, 0x01, 4, 8, // t0: table32
        0x70, 0x05, 4, 8, // t1: table64
    ];

    // Tags:
    //   tag 0: $yield_tag (type 6)
    //   tag 1: $boom_tag  (type 7)
    //   tag 2: $sw_tag    (type 13)
    let tags = vec![3, 0x00, 6, 0x00, 7, 0x00, 13];

    let globals = vec![
        2, // 2 globals: 0 = exported i64 g_out, 1 = private GC churn sink (ref null $box)
        0x7e, 1, 0x42, 0, 0x0b, // g0: (mut i64) = 0
        0x63, 0, 1, 0xd0, 0, 0x0b, // g1: (mut (ref null 0)) = ref.null 0
    ];
    let mut exps = vec![2];
    push_export(&mut exps, "run", 0, 7);
    push_export(&mut exps, "g_out", 3, 0);

    // Elements:
    //   seg 0: active t0 @ 0 = [0, 1, 2, 3]
    //   seg 1: active t1 (table64!) @ 0i64 = [3, 2, 1, 0]
    //   seg 2: declarative func [4, 5, 6] so ref.func 4/5/6 are valid!
    let elems = vec![
        3, // 3 segments
        0x00, 0x41, 0, 0x0b, 4, 0, 1, 2, 3, // active t0
        0x02, 1, 0x42, 0, 0x0b, 0x00, 4, 3, 2, 1, 0, // active t1 (table64!)
        0x03, 0x00, 3, 4, 5, 6, // declarative for workers
    ];

    let k0 = rng.small_i32() as i64;
    let k1 = rng.small_i32() as i64;
    let k2 = rng.small_i32() as i64;
    let k3 = rng.small_i32() as i64;

    // 4 polymorphic targets (type 1: (x: i64, bx: (ref $box)) -> i64):
    let mut f0 = Vec::new();
    f0.extend_from_slice(&[0x20, 0]);
    emit_i64(&mut f0, k0 | 1);
    f0.extend_from_slice(&[0x7c, 0x20, 1]);
    emit_gc(&mut f0, 0x02);
    f0.extend_from_slice(&[0, 1, 0x7c]);

    let mut f1 = Vec::new();
    f1.extend_from_slice(&[0x20, 0]);
    emit_i64(&mut f1, k1 | 3);
    f1.extend_from_slice(&[0x7e, 0x20, 1]);
    emit_gc(&mut f1, 0x02);
    f1.extend_from_slice(&[0, 0, 0xac, 0x85]);

    let mut f2 = Vec::new();
    f2.extend_from_slice(&[0x20, 0]);
    emit_i64(&mut f2, k2);
    f2.extend_from_slice(&[0x7d, 0x20, 1]);
    emit_gc(&mut f2, 0x02);
    f2.extend_from_slice(&[0, 1, 0x85]);

    let mut f3 = Vec::new();
    f3.extend_from_slice(&[0x20, 0, 0x42, 5, 0x89]);
    emit_i64(&mut f3, k3);
    f3.extend_from_slice(&[0x7c, 0x20, 1]);
    emit_gc(&mut f3, 0x02);
    f3.extend_from_slice(&[0, 0, 0xac, 0x7c]);

    // f4: worker_suspend(tag_mode: i32, bx: (ref $box)) -> i64
    //   locals: 2: (ref null $box) ($r1), 3: (ref null $box) ($fresh)
    let mut f4 = Vec::new();
    f4.extend_from_slice(&[0x20, 0, 0x41, 17, 0x6a, 0x20, 1]);
    emit_gc(&mut f4, 0x02);
    f4.extend_from_slice(&[0, 1]);
    emit_i64(&mut f4, 0x1234);
    f4.push(0x85);
    emit_gc(&mut f4, 0x00);
    f4.extend_from_slice(&[0, 0x21, 3]); // local 3 = fresh $box
    // First suspend -> receives $r1: (ref $box)
    f4.extend_from_slice(&[0x20, 1]);
    emit_gc(&mut f4, 0x02);
    f4.extend_from_slice(&[0, 1, 0x20, 0, 0xac, 0x7c, 0x20, 1, 0xe2, 0, 0x21, 2]);
    // GC allocation churn INSIDE the continuation between suspend 1 and suspend 2!
    // Allocate enough escaping `$box` structs (9000 * 24B = 216 KiB) to guarantee multiple Minor
    // GCs fire while suspended continuation roots are live, advancing incremental marking + sweep.
    emit_i32(&mut f4, 9000);
    f4.extend_from_slice(&[0x21, 4, 0x03, 0x40, 0x20, 4, 0x42, 9]);
    emit_gc(&mut f4, 0x00);
    f4.extend_from_slice(&[0, 0x24, 1, 0x20, 4, 0x41, 1, 0x6b, 0x22, 4, 0x0d, 0, 0x0b]);
    // Second suspend inside try_table (catch $boom_tag -> block (result i32)):
    f4.extend_from_slice(&[
        0x02, 0x7f, // block (result i32)
        0x1f, 0x40, 1, 0x00, 1, 0, // try_table (catch tag 1 -> 0)
        0x20, 2,
    ]);
    emit_gc(&mut f4, 0x02);
    f4.extend_from_slice(&[0, 1, 0x20, 3, 0xd4, 0xe2, 0]); // suspend 0 -> reply_box: (ref $box)
    emit_gc(&mut f4, 0x02);
    f4.extend_from_slice(&[0, 1, 0x20, 3]);
    emit_gc(&mut f4, 0x02);
    f4.extend_from_slice(&[0, 1, 0x7c, 0x0f]); // return reply_box.f1 + fresh.f1
    f4.extend_from_slice(&[0x0b, 0x00, 0x0b]); // end try_table, unreachable, end block -> i32
    f4.extend_from_slice(&[0xac, 0x20, 2]);
    emit_gc(&mut f4, 0x02);
    f4.extend_from_slice(&[0, 1, 0x85, 0x20, 3]);
    emit_gc(&mut f4, 0x02);
    f4.extend_from_slice(&[0, 1, 0x7c]);

    // f5: peer_a () -> i64 (type 8):
    //   allocates GC $box, switches to `cont.new $c_peer_b (ref.func 6)` via `switch $c_peer_b $sw_tag`
    //   passing `(seed_i64, bx)`! When resumed by peer_b, returns 0x7777!
    let mut f5 = Vec::new();
    emit_i64(&mut f5, (rng.next() as i64) >> 10);
    emit_i32(&mut f5, rng.small_i32());
    emit_i64(&mut f5, (rng.next() as i64) >> 11);
    emit_gc(&mut f5, 0x00);
    f5.push(0); // $box
    f5.extend_from_slice(&[0xd2, 6, 0xe0, 12]); // cont.new 12 (ref.func 6)
    f5.extend_from_slice(&[0xe6, 12, 2]); // switch $c_peer_b (12) $sw_tag (2) -> returns ()!
    emit_i64(&mut f5, 0x7777);

    // f6: peer_b (x: i64, bx: (ref $box), back: (ref $c_unit)) -> i64 (type 11):
    //   reads bx.f0 & bx.f1, resumes `back` via `resume $c_unit` (with `(on $sw_tag switch)`), adds x!
    let mut f6 = Vec::new();
    f6.extend_from_slice(&[0x20, 0, 0x20, 1]);
    emit_gc(&mut f6, 0x02);
    f6.extend_from_slice(&[0, 1, 0x7c, 0x20, 1]);
    emit_gc(&mut f6, 0x02);
    f6.extend_from_slice(&[0, 0, 0xac, 0x85]);
    f6.extend_from_slice(&[0x20, 2, 0xe3, 10, 1, 0x01, 2]); // resume $c_unit (on $sw_tag switch) -> i64
    f6.push(0x7c);

    let iters = 12 + rng.pick(12) as i32;
    let use_resume_throw = rng.pick(2) == 1;
    let seed_tag = rng.small_i32();

    // f7 ("run"): locals: 0: i64 ($acc), 1: i32 ($i), 2: (ref null 0) ($bx), 3: (ref null 5) ($k)
    let mut b7 = Vec::new();
    emit_i32(&mut b7, rng.small_i32());
    emit_i64(&mut b7, (rng.next() as i64) >> 9);
    emit_gc(&mut b7, 0x00);
    b7.extend_from_slice(&[0, 0x21, 2]); // local 2 = $bx

    // 1. Polymorphic call_indirect (table32 + table64) + call_ref + table.grow & table.fill!
    // Grow table32 (t0) by 2 with (ref.func 0), fill t0[4..6] with (ref.func 1)!
    b7.extend_from_slice(&[
        0xd2, 0, 0x41, 2, 0xfc, 0x0f, 0, 0xac, // table.grow t0 -> old=4
    ]);
    emit_mix_i64(&mut b7, 0);
    b7.extend_from_slice(&[0x41, 4, 0xd2, 1, 0x41, 2, 0xfc, 0x11, 0]); // table.fill t0 [4..6] = f1
    // Grow table64 (t1) by 2 with (ref.func 2), fill t1[4..6] with (ref.func 3)!
    b7.extend_from_slice(&[
        0xd2, 2, 0x42, 2, 0xfc, 0x0f, 1, // table.grow t1 (table64) -> old=4i64
    ]);
    emit_mix_i64(&mut b7, 0);
    b7.extend_from_slice(&[0x42, 4, 0xd2, 3, 0x42, 2, 0xfc, 0x11, 1]); // table.fill t1 [4..6] = f3

    emit_i32(&mut b7, iters);
    b7.extend_from_slice(&[0x21, 1, 0x03, 0x40]);
    b7.extend_from_slice(&[
        0x20, 0, 0x20, 2, 0xd4, 0x20, 1, 0x41, 5, 0x70, 0x11, 1,
        0, // idx = i % 5 (hits grown slot 4!)
    ]);
    emit_mix_i64(&mut b7, 0);
    b7.extend_from_slice(&[
        0x20, 0, 0x20, 2, 0xd4, 0x20, 1, 0x41, 5, 0x70, 0xad, 0x11, 1, 1,
    ]);
    emit_mix_i64(&mut b7, 0);
    b7.extend_from_slice(&[
        0x20, 0, 0x20, 2, 0xd4, 0x20, 1, 0x41, 5, 0x70, 0xad, 0x25, 1,
    ]);
    emit_gc(&mut b7, 0x17);
    b7.extend_from_slice(&[1, 0x14, 1]);
    emit_mix_i64(&mut b7, 0);
    b7.extend_from_slice(&[0x20, 1, 0x41, 1, 0x6b, 0x22, 1, 0x0d, 0, 0x0b]);

    // 2. cont.new + cont.bind + resume + suspend + resume_throw (carrying GC $box)!
    emit_i32(&mut b7, seed_tag);
    b7.extend_from_slice(&[0xd2, 4, 0xe0, 4, 0xe1, 4, 5, 0x21, 3]);
    // Resume 1 (catches suspend 1 -> k2)
    b7.extend_from_slice(&[
        0x02, 9, 0x20, 2, 0xd4, 0x20, 3, 0xe3, 5, 1, 0x00, 0, 0, 0x1a, 0x00, 0x0b, 0x21, 3, 0x21, 2,
    ]);
    emit_mix_i64(&mut b7, 0);
    // Resume 2 (passes fresh GC $box back into k2, catches suspend 2 -> k3)
    emit_i32(&mut b7, rng.small_i32());
    emit_i64(&mut b7, (rng.next() as i64) >> 8);
    emit_gc(&mut b7, 0x00);
    b7.extend_from_slice(&[0, 0x21, 2]);
    b7.extend_from_slice(&[
        0x02, 9, 0x20, 2, 0xd4, 0x20, 3, 0xe3, 5, 1, 0x00, 0, 0, 0x1a, 0x00, 0x0b, 0x21, 3, 0x21, 2,
    ]);
    emit_mix_i64(&mut b7, 0);
    // Resume 3: either normal `resume` with GC $box OR `resume_throw $boom_tag`!
    if use_resume_throw {
        emit_i32(&mut b7, rng.small_i32());
        b7.extend_from_slice(&[0x20, 3, 0xe4, 5, 1, 0]); // resume_throw $c_bound $boom_tag (0 handlers) -> i64
    } else {
        b7.extend_from_slice(&[0x20, 2, 0xd4, 0x20, 3, 0xe3, 5, 0]); // resume $c_bound (0 handlers) -> i64
    }
    emit_mix_i64(&mut b7, 0);

    // 3. `switch` between peer_a (func 5) and peer_b (func 6) under `(on $sw_tag switch)`!
    b7.extend_from_slice(&[0xd2, 5, 0xe0, 10, 0xe3, 10, 1, 0x01, 2]); // resume $c_unit (on $sw_tag switch) -> i64
    emit_mix_i64(&mut b7, 0);

    b7.extend_from_slice(&[0x20, 0, 0x24, 0, 0x20, 0]);

    let mut code = vec![8];
    code.extend_from_slice(&func_body(&[], &f0));
    code.extend_from_slice(&func_body(&[], &f1));
    code.extend_from_slice(&func_body(&[], &f2));
    code.extend_from_slice(&func_body(&[], &f3));
    code.extend_from_slice(&func_body(&[(2, &[0x63, 0]), (1, &[0x7f])], &f4));
    code.extend_from_slice(&func_body(&[], &f5));
    code.extend_from_slice(&func_body(&[], &f6));
    code.extend_from_slice(&func_body(
        &[(1, &[0x7e]), (1, &[0x7f]), (1, &[0x63, 0]), (1, &[0x63, 5])],
        &b7,
    ));

    wasm_mod(&[
        sec(1, &types),
        sec(3, &funcs),
        sec(4, &tables),
        sec(13, &tags),
        sec(6, &globals),
        sec(7, &exps),
        sec(9, &elems),
        sec(10, &code),
    ])
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Family {
    Scalar,
    MultiMemory,
    Simd,
    GcDescriptors,
    Exceptions,
    Atomics,
    IndirectCont,
}

impl Family {
    fn name(self) -> &'static str {
        match self {
            Self::Scalar => "scalar",
            Self::MultiMemory => "multi_memory",
            Self::Simd => "simd",
            Self::GcDescriptors => "gc_descriptors",
            Self::Exceptions => "exceptions",
            Self::Atomics => "atomics",
            Self::IndirectCont => "indirect_cont",
        }
    }

    fn uses_gc_stress(self) -> bool {
        matches!(
            self,
            Self::GcDescriptors | Self::Exceptions | Self::IndirectCont
        )
    }

    fn generate(self, rng: &mut Rng) -> Vec<u8> {
        match self {
            Self::Scalar => gen_scalar_module(rng),
            Self::MultiMemory => gen_multi_memory_module(rng),
            Self::Simd => gen_simd_module(rng),
            Self::GcDescriptors => gen_gc_descriptors_module(rng),
            Self::Exceptions => gen_exceptions_module(rng),
            Self::Atomics => gen_atomics_module(rng),
            Self::IndirectCont => gen_indirect_cont_module(rng),
        }
    }
}

// =========================================================================
// Oracle (`wtime-runtime` Decoded + Register via `tier_runner --batch`)
// =========================================================================

#[derive(Clone, Debug, PartialEq, Eq)]
enum ScalarVal {
    I32(i32),
    I64(i64),
    F32(u32),
    F64(u64),
    V128(u128),
    I31(i32),
    RefNull,
    RefGc,
    RefFunc,
    RefExn,
    RefExtern,
    Other(String),
}

impl ScalarVal {
    fn from_host(store: &Store<()>, v: Val) -> Self {
        match v {
            Val::I32(n) => Self::I32(n),
            Val::I64(n) => Self::I64(n),
            Val::F32(b) => Self::F32(b),
            Val::F64(b) => Self::F64(b),
            Val::V128(u) => Self::V128(u),
            Val::AnyRef(None) | Val::FuncRef(None) | Val::ExnRef(None) | Val::ExternRef(None) => {
                Self::RefNull
            }
            Val::AnyRef(Some(r)) => match r.as_i31(store) {
                Ok(Some(i31)) => Self::I31(i31.get_i32()),
                _ => Self::RefGc,
            },
            Val::FuncRef(Some(_)) => Self::RefFunc,
            Val::ExnRef(Some(_)) => Self::RefExn,
            Val::ExternRef(Some(_)) => Self::RefExtern,
            other => Self::Other(format!("{other:?}")),
        }
    }

    fn from_oracle_str(s: &str) -> Self {
        if let Some(rest) = s.strip_prefix("i32:")
            && let Ok(n) = rest.parse::<i32>()
        {
            return Self::I32(n);
        }
        if let Some(rest) = s.strip_prefix("i64:")
            && let Ok(n) = rest.parse::<i64>()
        {
            return Self::I64(n);
        }
        if let Some(rest) = s.strip_prefix("f32:0x")
            && let Ok(b) = u32::from_str_radix(rest, 16)
        {
            return Self::F32(b);
        }
        if let Some(rest) = s.strip_prefix("f64:0x")
            && let Ok(b) = u64::from_str_radix(rest, 16)
        {
            return Self::F64(b);
        }
        if let Some(rest) = s.strip_prefix("v128:0x")
            && rest.len() == 32
        {
            let mut bytes = [0u8; 16];
            let mut ok = true;
            for i in 0..16 {
                if let Ok(b) = u8::from_str_radix(&rest[i * 2..i * 2 + 2], 16) {
                    bytes[i] = b;
                } else {
                    ok = false;
                    break;
                }
            }
            if ok {
                return Self::V128(u128::from_le_bytes(bytes));
            }
        }
        if let Some(rest) = s.strip_prefix("i31:")
            && let Ok(n) = rest.parse::<i32>()
        {
            return Self::I31(n);
        }
        if s.starts_with("null:") {
            return Self::RefNull;
        }
        match s {
            "gc" | "int_extern" => return Self::RefGc,
            "func" => return Self::RefFunc,
            "exn" => return Self::RefExn,
            "extern" | "ext_gc" => return Self::RefExtern,
            _ if s.starts_with("ext_i31:") => return Self::RefExtern,
            _ => {}
        }
        Self::Other(s.to_string())
    }

    /// Wasm-spec scalar equality: exact bit equality for integers, v128, finite/infinite/zero
    /// floats, and signaling NaNs; arithmetic quiet-NaN equivalence ONLY when BOTH operands have
    /// the IEEE 754 quiet-NaN bit set (`0x0040_0000` for f32, `0x0008_0000_0000_0000` for f64).
    fn wasm_eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::I32(a), Self::I32(b)) => a == b,
            (Self::I64(a), Self::I64(b)) => a == b,
            (Self::V128(a), Self::V128(b)) => a == b,
            (Self::I31(a), Self::I31(b)) => a == b,
            (Self::RefNull, Self::RefNull)
            | (Self::RefGc, Self::RefGc)
            | (Self::RefFunc, Self::RefFunc)
            | (Self::RefExn, Self::RefExn)
            | (Self::RefExtern, Self::RefExtern) => true,
            (Self::F32(a), Self::F32(b)) => {
                let a_qnan = (a & 0x7fc0_0000) == 0x7fc0_0000;
                let b_qnan = (b & 0x7fc0_0000) == 0x7fc0_0000;
                if a_qnan && b_qnan { true } else { a == b }
            }
            (Self::F64(a), Self::F64(b)) => {
                let a_qnan = (a & 0x7ff8_0000_0000_0000) == 0x7ff8_0000_0000_0000;
                let b_qnan = (b & 0x7ff8_0000_0000_0000) == 0x7ff8_0000_0000_0000;
                if a_qnan && b_qnan { true } else { a == b }
            }
            (Self::Other(a), Self::Other(b)) => a == b,
            _ => false,
        }
    }
}

/// Normalized WebAssembly trap category aligned across `wtime-runtime` `TrapCode` and
/// `wtime-aot-host` cdylib ABI 8 `Trap`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrapKind {
    /// `unreachable` or `memory.atomic.wait` on non-shared memory (both emit `TRAP_UNREACHABLE`
    /// in wtime-aot cdylib ABI 8).
    UnreachableOrNonSharedWait,
    MemoryOrArrayOutOfBounds,
    TableOutOfBounds,
    IntegerDivisionByZero,
    IntegerOverflow,
    InvalidConversionToInteger,
    UnalignedAtomic,
    /// Indirect call type mismatch, null reference dereference/call, or `ref.cast` failure
    /// (all share `TRAP_INDIRECT_CALL` in wtime-aot cdylib ABI 8).
    NullRefCastOrIndirectCall,
    StackOverflow,
    AllocationTooLarge,
    ContinuationAlreadyConsumed,
    UnhandledTag,
    Other,
}

impl TrapKind {
    fn from_host_error(err: &wtime_aot_host::Error) -> Self {
        if let Some(&trap) = err.downcast_ref::<Trap>() {
            return match trap {
                Trap::UnreachableCodeReached | Trap::AtomicWaitNonSharedMemory => {
                    Self::UnreachableOrNonSharedWait
                }
                Trap::MemoryOutOfBounds | Trap::ArrayOutOfBounds => Self::MemoryOrArrayOutOfBounds,
                Trap::TableOutOfBounds => Self::TableOutOfBounds,
                Trap::IntegerDivisionByZero => Self::IntegerDivisionByZero,
                Trap::IntegerOverflow => Self::IntegerOverflow,
                Trap::BadConversionToInteger => Self::InvalidConversionToInteger,
                Trap::HeapMisaligned => Self::UnalignedAtomic,
                Trap::BadSignature
                | Trap::IndirectCallToNull
                | Trap::NullReference
                | Trap::CastFailure => Self::NullRefCastOrIndirectCall,
                Trap::StackOverflow => Self::StackOverflow,
                Trap::AllocationTooLarge => Self::AllocationTooLarge,
                Trap::ContinuationAlreadyConsumed => Self::ContinuationAlreadyConsumed,
                Trap::UnhandledTag => Self::UnhandledTag,
                _ => Self::Other,
            };
        }
        Self::Other
    }

    fn from_oracle(
        err_kind: Option<&str>,
        trap_code: Option<&str>,
        msg: Option<&str>,
    ) -> Option<Self> {
        if !matches!(err_kind, Some("Trap") | Some("ResourceLimit")) {
            return None;
        }
        if let Some(code) = trap_code {
            match code {
                "Unreachable" => return Some(Self::UnreachableOrNonSharedWait),
                "MemoryOutOfBounds" => return Some(Self::MemoryOrArrayOutOfBounds),
                "TableOutOfBounds" => return Some(Self::TableOutOfBounds),
                "IntegerDivisionByZero" => return Some(Self::IntegerDivisionByZero),
                "IntegerOverflow" => return Some(Self::IntegerOverflow),
                "InvalidConversionToInteger" => return Some(Self::InvalidConversionToInteger),
                "UnalignedAtomic" => return Some(Self::UnalignedAtomic),
                "IndirectCallTypeMismatch" | "NullReference" => {
                    return Some(Self::NullRefCastOrIndirectCall);
                }
                "Other" => {}
                _ => return Some(Self::Other),
            }
        }
        let lower = msg.unwrap_or_default().to_ascii_lowercase();
        if lower.contains("atomic wait") && lower.contains("shared memory") {
            Some(Self::UnreachableOrNonSharedWait)
        } else if lower.contains("cast") {
            Some(Self::NullRefCastOrIndirectCall)
        } else if lower.contains("continuation") && lower.contains("consumed") {
            Some(Self::ContinuationAlreadyConsumed)
        } else if lower.contains("unhandled") {
            Some(Self::UnhandledTag)
        } else if lower.contains("call stack")
            || lower.contains("stack overflow")
            || lower.contains("stack depth")
        {
            Some(Self::StackOverflow)
        } else if lower.contains("allocation") || lower.contains("too large") {
            Some(Self::AllocationTooLarge)
        } else {
            Some(Self::Other)
        }
    }
}

#[derive(Clone, Debug)]
enum ExecOutcome {
    Returned(Vec<ScalarVal>),
    Exception(Vec<ScalarVal>),
    Trap(TrapKind, String),
    Unexpected(String),
}

impl ExecOutcome {
    fn matches(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Returned(a), Self::Returned(b)) => {
                a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.wasm_eq(y))
            }
            (Self::Exception(a), Self::Exception(b)) => {
                a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.wasm_eq(y))
            }
            (Self::Trap(ka, _), Self::Trap(kb, _)) => ka == kb,
            (Self::Unexpected(_), _) | (_, Self::Unexpected(_)) => false,
            _ => false,
        }
    }

    fn summary(&self) -> String {
        match self {
            Self::Returned(vs) => format!("returned({vs:?})"),
            Self::Exception(vs) => format!("exception({vs:?})"),
            Self::Trap(kind, msg) => format!("trap({kind:?}: {msg})"),
            Self::Unexpected(msg) => format!("unexpected({msg})"),
        }
    }
}

#[derive(Clone, Debug)]
struct HostSnapshot {
    outcome: ExecOutcome,
    memory_hashes: Vec<(String, usize, u64)>,
    global_vals: Vec<(String, ScalarVal)>,
    inc_gc_slices_during_call: u64,
    inc_gc_sweep_slices_during_call: u64,
    inc_gc_total_slices: u64,
    inc_gc_total_sweep_slices: u64,
}

impl HostSnapshot {
    fn state_matches(&self, other: &Self) -> bool {
        self.outcome.matches(&other.outcome)
            && self.memory_hashes == other.memory_hashes
            && self.global_vals.len() == other.global_vals.len()
            && self
                .global_vals
                .iter()
                .zip(&other.global_vals)
                .all(|((n1, v1), (n2, v2))| n1 == n2 && v1.wasm_eq(v2))
    }
}

#[derive(Debug)]
struct OracleBatchEntry {
    status: String,
    tiers: Vec<String>,
    decoded: HostSnapshot,
    raw_line: String,
}

fn repo_root() -> PathBuf {
    // CARGO_MANIFEST_DIR is `<repo>/tools/wtime-aot/host`
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(3)
        .expect("repo root")
        .to_path_buf()
}

fn parse_cargo_artifact_executable(stdout: &str, target_name: &str) -> Option<PathBuf> {
    let mut found = None;
    for line in stdout.lines() {
        if json_extract_str(line, "reason").as_deref() != Some("compiler-artifact") {
            continue;
        }
        let Some(target_obj) = json_extract_object(line, "target") else {
            continue;
        };
        if json_extract_str(target_obj, "name").as_deref() != Some(target_name) {
            continue;
        }
        if let Some(exe) = json_extract_str(line, "executable") {
            let pb = PathBuf::from(exe);
            if pb.is_file() {
                found = Some(pb);
            }
        }
    }
    found
}

fn tier_runner_path() -> &'static PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        if let Ok(p) = env::var("WTIME_TIER_RUNNER") {
            let pb = PathBuf::from(p);
            if pb.is_file() {
                return pb;
            }
        }
        let root = repo_root();
        let output = Command::new("cargo")
            .args([
                "build",
                "--locked",
                "-p",
                "wtime-runtime",
                "--example",
                "tier_runner",
                "--features",
                "register-executor",
                "--message-format=json",
            ])
            .current_dir(&root)
            .output()
            .expect("spawn cargo build for tier_runner");
        assert!(
            output.status.success(),
            "building tier_runner failed (rc={:?}): {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        parse_cargo_artifact_executable(&stdout, "tier_runner").unwrap_or_else(|| {
            panic!(
                "failed to resolve tier_runner executable from cargo --message-format=json output"
            )
        })
    })
}

fn json_parse_string_at(s: &str, open_quote: usize) -> Option<(String, usize)> {
    let bytes = s.as_bytes();
    if bytes.get(open_quote) != Some(&b'"') {
        return None;
    }
    let mut out = String::new();
    let mut i = open_quote + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => return Some((out, i + 1)),
            b'\\' => {
                i += 1;
                if i >= bytes.len() {
                    return None;
                }
                match bytes[i] {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000c}'),
                    b'u' if i + 4 < bytes.len() => {
                        let hex = &s[i + 1..i + 5];
                        if let Ok(code) = u32::from_str_radix(hex, 16)
                            && let Some(ch) = char::from_u32(code)
                        {
                            out.push(ch);
                        }
                        i += 4;
                    }
                    other => out.push(other as char),
                }
                i += 1;
            }
            _ => {
                let ch = s[i..].chars().next()?;
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    None
}

fn json_find_value_start(s: &str, key: &str) -> Option<usize> {
    let needle = format!("\"{key}\":");
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let mut depth = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                if depth <= 1 && s[i..].starts_with(&needle) {
                    let mut val_start = i + needle.len();
                    while val_start < bytes.len() && bytes[val_start].is_ascii_whitespace() {
                        val_start += 1;
                    }
                    return Some(val_start);
                }
                let (_, next) = json_parse_string_at(s, i)?;
                i = next;
            }
            b'{' | b'[' => {
                depth += 1;
                i += 1;
            }
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

fn json_slice_balanced(s: &str, start: usize, open: u8, close: u8) -> Option<&str> {
    let bytes = s.as_bytes();
    if bytes.get(start) != Some(&open) {
        return None;
    }
    let mut depth = 0usize;
    let mut i = start;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => {
                let (_, next) = json_parse_string_at(s, i)?;
                i = next;
            }
            b if b == open => {
                depth += 1;
                i += 1;
            }
            b if b == close => {
                depth -= 1;
                i += 1;
                if depth == 0 {
                    return Some(&s[start..i]);
                }
            }
            _ => i += 1,
        }
    }
    None
}

fn json_extract_object<'a>(s: &'a str, key: &str) -> Option<&'a str> {
    let start = json_find_value_start(s, key)?;
    json_slice_balanced(s, start, b'{', b'}')
}

fn json_extract_array<'a>(s: &'a str, key: &str) -> Option<&'a str> {
    let start = json_find_value_start(s, key)?;
    json_slice_balanced(s, start, b'[', b']')
}

fn json_extract_str(s: &str, key: &str) -> Option<String> {
    let start = json_find_value_start(s, key)?;
    if s.as_bytes().get(start) != Some(&b'"') {
        return None;
    }
    json_parse_string_at(s, start).map(|(v, _)| v)
}

fn json_extract_usize(s: &str, key: &str) -> Option<usize> {
    let start = json_find_value_start(s, key)?;
    let rest = &s[start..];
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    rest[..end].parse::<usize>().ok()
}

fn json_extract_str_array(s: &str, key: &str) -> Vec<String> {
    let Some(arr) = json_extract_array(s, key) else {
        return Vec::new();
    };
    let mut vals = Vec::new();
    let bytes = arr.as_bytes();
    let mut i = 1usize;
    while i + 1 < bytes.len() {
        if bytes[i] == b'"' {
            if let Some((v, next)) = json_parse_string_at(arr, i) {
                vals.push(v);
                i = next;
                continue;
            }
            break;
        }
        i += 1;
    }
    vals
}

fn json_extract_obj_array<'a>(s: &'a str, key: &str) -> Vec<&'a str> {
    let Some(arr) = json_extract_array(s, key) else {
        return Vec::new();
    };
    let mut objs = Vec::new();
    let bytes = arr.as_bytes();
    let mut i = 1usize;
    while i + 1 < bytes.len() {
        match bytes[i] {
            b'"' => {
                let Some((_, next)) = json_parse_string_at(arr, i) else {
                    break;
                };
                i = next;
            }
            b'{' => {
                let Some(obj) = json_slice_balanced(arr, i, b'{', b'}') else {
                    break;
                };
                objs.push(obj);
                i += obj.len();
            }
            _ => i += 1,
        }
    }
    objs
}

fn parse_tier_runner_line(line: &str) -> OracleBatchEntry {
    let status = json_extract_str(line, "status").unwrap_or_else(|| "parse-error".to_string());
    let tiers = json_extract_str_array(line, "tiers");
    let decoded_obj = json_extract_object(line, "decoded").unwrap_or("");
    let kind = json_extract_str(decoded_obj, "kind").unwrap_or_default();
    let outcome = match kind.as_str() {
        "returned" => {
            let vals = json_extract_str_array(decoded_obj, "values")
                .into_iter()
                .map(|s| ScalarVal::from_oracle_str(&s))
                .collect();
            ExecOutcome::Returned(vals)
        }
        "exception" => {
            let vals = json_extract_str_array(decoded_obj, "values")
                .into_iter()
                .map(|s| ScalarVal::from_oracle_str(&s))
                .collect();
            ExecOutcome::Exception(vals)
        }
        "error" => {
            let err_kind = json_extract_str(decoded_obj, "err_kind");
            let trap_code = json_extract_str(decoded_obj, "trap_code");
            let msg = json_extract_str(decoded_obj, "message");
            if let Some(tk) =
                TrapKind::from_oracle(err_kind.as_deref(), trap_code.as_deref(), msg.as_deref())
            {
                ExecOutcome::Trap(tk, msg.unwrap_or_else(|| format!("{tk:?}")))
            } else {
                ExecOutcome::Unexpected(format!(
                    "oracle non-trap error (err_kind={err_kind:?}, trap_code={trap_code:?}, msg={msg:?})"
                ))
            }
        }
        other => {
            let msg = json_extract_str(decoded_obj, "message");
            ExecOutcome::Unexpected(format!(
                "unexpected oracle outcome kind `{other}` (msg={msg:?})"
            ))
        }
    };

    let mut memory_hashes = Vec::new();
    for obj in json_extract_obj_array(decoded_obj, "memories") {
        if let (Some(name), Some(len), Some(hash_str)) = (
            json_extract_str(obj, "name"),
            json_extract_usize(obj, "len"),
            json_extract_str(obj, "hash"),
        ) && let Some(hex) = hash_str.strip_prefix("0x")
            && let Ok(hash) = u64::from_str_radix(hex, 16)
        {
            memory_hashes.push((name, len, hash));
        }
    }
    memory_hashes.sort_by(|a, b| a.0.cmp(&b.0));

    let mut global_vals = Vec::new();
    for obj in json_extract_obj_array(decoded_obj, "globals") {
        if let (Some(name), Some(val_str)) = (
            json_extract_str(obj, "name"),
            json_extract_str(obj, "value"),
        ) {
            global_vals.push((name, ScalarVal::from_oracle_str(&val_str)));
        }
    }
    global_vals.sort_by(|a, b| a.0.cmp(&b.0));

    OracleBatchEntry {
        status,
        tiers,
        decoded: HostSnapshot {
            outcome,
            memory_hashes,
            global_vals,
            inc_gc_slices_during_call: 0,
            inc_gc_sweep_slices_during_call: 0,
            inc_gc_total_slices: 0,
            inc_gc_total_sweep_slices: 0,
        },
        raw_line: line.to_string(),
    }
}

fn verify_oracle_tiers(tiers: &[String], raw_line: &str) -> Result<(), String> {
    let has_decoded = tiers.iter().any(|t| t == "decoded");
    let has_register = tiers.iter().any(|t| t == "register");
    if !has_decoded || !has_register {
        return Err(format!(
            "oracle tier_runner must run both `decoded` and `register` tiers, got {tiers:?} (raw: {raw_line})"
        ));
    }
    Ok(())
}

fn run_oracle_batch(wasm_paths: &[PathBuf]) -> Vec<OracleBatchEntry> {
    let runner = tier_runner_path();
    let mut child = Command::new(runner)
        .arg("--batch")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn tier_runner --batch");
    let mut stdin = child.stdin.take().expect("tier_runner stdin");
    let batch_input: String = wasm_paths
        .iter()
        .map(|p| format!("{}\trun\tnone\n", p.display()))
        .collect();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(batch_input.as_bytes());
    });
    let output = child.wait_with_output().expect("wait tier_runner");
    let _ = writer.join();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let entries: Vec<OracleBatchEntry> = stdout
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(parse_tier_runner_line)
        .collect();
    assert_eq!(
        entries.len(),
        wasm_paths.len(),
        "tier_runner line count mismatch (rc={:?}, stderr={})",
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    entries
}

// =========================================================================
// Native `wtime-aot-host` + PGO + Incremental GC + AArch64 Verifier Harness
// =========================================================================

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

fn build_pgo_profile_for_wasm(wasm: &[u8]) -> Option<Arc<PgoProfile>> {
    let features = wtime_types::FeatureSet::all_phase3_core();
    let limits = wtime_types::ResourceLimits::default();
    let validated = wtime_validate::validate(wasm, &features, &limits).ok()?;
    let decoded = validated.decoded();
    let n_defs = decoded.functions.len();
    let n_ci_sites = wtime_aot::pgo::count_wasm_ci_sites(decoded).ok()? as usize;
    if n_defs == 0 || n_ci_sites == 0 {
        return None;
    }
    let func_counts: Vec<u64> = (0..n_defs)
        .map(|i| {
            if i < 2 {
                620
            } else if i + 1 == n_defs {
                1000
            } else {
                100
            }
        })
        .collect();
    let ci_sites: Vec<CiSiteProfile> = (0..n_ci_sites)
        .map(|i| {
            if i % 2 == 0 {
                CiSiteProfile::polymorphic(1000, &[(0, 620), (1, 380)])
            } else {
                CiSiteProfile::polymorphic(1000, &[(2, 700), (3, 300)])
            }
        })
        .collect();
    let mut edges = BTreeMap::new();
    edges.insert(((n_defs - 1) as u32, 0u32, 1u32), 1000u64);
    PgoProfile::from_v2(pgo_module_hash_lo(wasm), func_counts, ci_sites, edges)
        .ok()
        .map(Arc::new)
}

fn build_host_config(opt: OptLevel, incremental_gc: bool, pgo: Option<Arc<PgoProfile>>) -> Config {
    let mut cfg = Config::new();
    cfg.collector(Collector::Copying)
        .opt_level(opt)
        .wasm_gc(true)
        .wasm_function_references(true)
        .wasm_reference_types(true)
        .wasm_exceptions(true)
        .wasm_threads(true)
        .shared_memory(true)
        .wasm_multi_memory(true)
        .wasm_memory64(true)
        .wasm_custom_page_sizes(true)
        .wasm_custom_descriptors(true)
        .wasm_relaxed_simd(true)
        .wasm_tail_call(true)
        .wasm_stack_switching(true)
        .pgo_profile(pgo);
    if incremental_gc {
        cfg.gc_heap_initial_size(128 * 1024)
            .incremental_gc_marking(true)
            .incremental_gc_mark_slice_objects(4);
    }
    cfg
}

fn run_aot_host(
    wasm: &[u8],
    opt: OptLevel,
    incremental_gc: bool,
    pgo: Option<Arc<PgoProfile>>,
) -> Result<HostSnapshot, String> {
    let cfg = build_host_config(opt, incremental_gc, pgo);
    let engine = Engine::new(&cfg).map_err(|e| format!("engine: {e}"))?;
    let module = Module::new(&engine, wasm).map_err(|e| format!("compile({opt:?}): {e}"))?;
    let mut store = Store::new(&engine, ());
    let inst = Instance::new(&mut store, &module, &[])
        .map_err(|e| format!("instantiate({opt:?}): {e}"))?;
    let run = inst
        .get_func(&mut store, "run")
        .ok_or_else(|| "missing export `run`".to_string())?;
    // When testing incremental GC, seed Old Space with a live 12-node linked list plus 12 dead
    // sibling structs and kick off an initial incremental mark slice BEFORE invoking guest Wasm
    // so every Minor GC during guest execution (including inside suspended continuations and
    // exception catch blocks) drives REAL incremental marking, STW Remark, and incremental sweep
    // slices while guest roots are live!
    let mut seeded_chain = None;
    let mut slices_before_call = 0u64;
    let mut sweep_slices_before_call = 0u64;
    if incremental_gc {
        let node_ty = StructType::new(
            &engine,
            [
                FieldType::new(Mutability::Var, StorageType::ValType(ValType::I64)),
                FieldType::new(Mutability::Var, StorageType::ValType(ValType::ANYREF)),
            ],
        )
        .map_err(|e| format!("seed StructType: {e}"))?;
        let node_pre = StructRefPre::new(&store, node_ty);
        let head = {
            let mut scope = RootScope::new(&mut store);
            let mut cur_val = Val::AnyRef(None);
            let mut dead_keepers = Vec::new();
            for i in (0..12i64).rev() {
                let n = StructRef::new(&mut scope, &node_pre, &[Val::I64(i), cur_val])
                    .map_err(|e| format!("seed live node: {e}"))?;
                cur_val = n.to_anyref().into();
                let d = StructRef::new(
                    &mut scope,
                    &node_pre,
                    &[Val::I64(1000 + i), Val::AnyRef(None)],
                )
                .map_err(|e| format!("seed dead node: {e}"))?;
                dead_keepers.push(
                    d.to_owned_rooted(&mut scope)
                        .map_err(|e| format!("root dead node: {e}"))?,
                );
            }
            let head = match cur_val {
                Val::AnyRef(Some(r)) => r
                    .as_struct(&scope)
                    .map_err(|e| format!("as_struct: {e}"))?
                    .ok_or_else(|| "seed head not struct".to_string())?
                    .to_owned_rooted(&mut scope)
                    .map_err(|e| format!("root head: {e}"))?,
                _ => return Err("seed head missing".to_string()),
            };
            drop(scope);
            // Promote both live chain and dead siblings into Old Space, then drop dead siblings.
            store.gc(None).map_err(|e| format!("seed gc: {e}"))?;
            drop(dead_keepers);
            head
        };
        let done = store
            .gc_incremental_step(4)
            .map_err(|e| format!("initial gc_incremental_step: {e}"))?;
        if done || !store.gc_incremental_active() {
            return Err(
                "expected initial gc_incremental_step(4) to leave marking active".to_string(),
            );
        }
        slices_before_call = store.gc_incremental_slices();
        sweep_slices_before_call = store.gc_incremental_sweep_slices();
        seeded_chain = Some(head);
    }

    let res_len = run.ty(&store).results().len();
    let mut results = vec![Val::I32(0); res_len];
    let outcome = match run.call(&mut store, &[], &mut results) {
        Ok(()) => ExecOutcome::Returned(
            results
                .into_iter()
                .map(|v| ScalarVal::from_host(&store, v))
                .collect(),
        ),
        Err(e) => {
            if let Some(exn) = store.take_pending_exception() {
                let tag = exn.tag(&store).map_err(|e| format!("exn.tag: {e}"))?;
                let n_fields = tag.ty(&store).params().len();
                let mut payload = Vec::with_capacity(n_fields);
                for idx in 0..n_fields {
                    let v = exn
                        .field(&mut store, idx)
                        .map_err(|e| format!("exn.field({idx}): {e}"))?;
                    payload.push(ScalarVal::from_host(&store, v));
                }
                ExecOutcome::Exception(payload)
            } else {
                ExecOutcome::Trap(TrapKind::from_host_error(&e), e.to_string())
            }
        }
    };

    let inc_gc_slices_during_call = store
        .gc_incremental_slices()
        .saturating_sub(slices_before_call);
    let inc_gc_sweep_slices_during_call = store
        .gc_incremental_sweep_slices()
        .saturating_sub(sweep_slices_before_call);

    // If incremental GC was enabled, finish any active mark/sweep cycle cleanly and verify the
    // seeded live chain survived both guest execution and incremental sweep intact!
    if incremental_gc {
        let mut steps = 0usize;
        while store.gc_incremental_active() {
            store
                .gc_incremental_step(4)
                .map_err(|e| format!("gc_incremental_step: {e}"))?;
            steps += 1;
            if steps > 10_000 {
                return Err("incremental GC failed to terminate".to_string());
            }
        }
        if let Some(head) = seeded_chain {
            let mut scope = RootScope::new(&mut store);
            let mut cur = head.to_rooted(&mut scope);
            for expected in 0..12i64 {
                let got = cur
                    .field(&mut scope, 0)
                    .map_err(|e| format!("verify seed node {expected}: {e}"))?
                    .i64();
                if got != Some(expected) {
                    return Err(format!(
                        "seeded GC chain corrupted at node {expected}: got {got:?}"
                    ));
                }
                if expected < 11 {
                    cur = cur
                        .field(&mut scope, 1)
                        .map_err(|e| format!("verify seed next {expected}: {e}"))?
                        .unwrap_anyref()
                        .ok_or_else(|| format!("missing seed next at {expected}"))?
                        .as_struct(&scope)
                        .map_err(|e| format!("as_struct next {expected}: {e}"))?
                        .ok_or_else(|| format!("seed next not struct at {expected}"))?;
                }
            }
        }
    }

    let inc_gc_total_slices = store.gc_incremental_slices();
    let inc_gc_total_sweep_slices = store.gc_incremental_sweep_slices();

    let mut memory_hashes = Vec::new();
    let mut global_vals = Vec::new();
    let exports: Vec<(String, bool, bool)> = module
        .exports()
        .map(|ex| {
            let is_mem = matches!(ex.ty(), ExternType::Memory(_));
            let is_glob = matches!(ex.ty(), ExternType::Global(_));
            (ex.name().to_string(), is_mem, is_glob)
        })
        .collect();
    for (name, is_mem, is_glob) in exports {
        if is_mem {
            if let Some(mem) = inst.get_memory(&mut store, &name) {
                let data = mem.data(&store);
                memory_hashes.push((name, data.len(), fnv1a64(data)));
            } else if let Some(smem) = inst.get_shared_memory(&mut store, &name) {
                let cells = smem.data();
                let mut h = 0xcbf2_9ce4_8422_2325u64;
                for cell in cells {
                    let b = unsafe { *cell.get() };
                    h ^= u64::from(b);
                    h = h.wrapping_mul(0x0000_0100_0000_01b3);
                }
                memory_hashes.push((name, cells.len(), h));
            }
        } else if is_glob && let Some(g) = inst.get_global(&mut store, &name) {
            let v = g.get(&mut store);
            global_vals.push((name, ScalarVal::from_host(&store, v)));
        }
    }
    memory_hashes.sort_by(|a, b| a.0.cmp(&b.0));
    global_vals.sort_by(|a, b| a.0.cmp(&b.0));

    Ok(HostSnapshot {
        outcome,
        memory_hashes,
        global_vals,
        inc_gc_slices_during_call,
        inc_gc_sweep_slices_during_call,
        inc_gc_total_slices,
        inc_gc_total_sweep_slices,
    })
}

fn verify_aarch64_compile(wasm: &[u8], pgo: Option<Arc<PgoProfile>>) -> Result<(), String> {
    for (opt, size, p) in [(true, false, None), (true, true, None), (true, false, pgo)] {
        if size && p.is_some() {
            continue;
        }
        let opts = A64CompileOptions {
            target: X64Target::StoreCdylib,
            optimize: opt,
            optimize_for_size: size,
            verify: true,
            jobs: 1,
            pgo_profile: p,
            ..Default::default()
        };
        let elf = compile_wasm_to_aarch64_so(wasm, &opts)
            .map_err(|e| format!("aarch64 compile(opt={opt}, size={size}): {e:?}"))?;
        if !elf.starts_with(b"\x7fELF") {
            return Err("aarch64 output missing ELF header".to_string());
        }
    }
    Ok(())
}

fn evaluate_case(
    label: &str,
    wasm: &[u8],
    oracle: &OracleBatchEntry,
    run_inc_gc: bool,
) -> Result<(), String> {
    verify_oracle_tiers(&oracle.tiers, &oracle.raw_line)?;
    if oracle.status != "ok" {
        return Err(format!(
            "[{label}] oracle (Decoded vs Register) failed: {}",
            oracle.raw_line
        ));
    }
    if let ExecOutcome::Unexpected(ref reason) = oracle.decoded.outcome {
        return Err(format!(
            "[{label}] unexpected oracle outcome: {reason} (raw: {})",
            oracle.raw_line
        ));
    }

    let pgo = build_pgo_profile_for_wasm(wasm);

    let snap_none = run_aot_host(wasm, OptLevel::None, false, None)?;
    if !snap_none.state_matches(&oracle.decoded) {
        return Err(format!(
            "[{label}] mismatch Decoded vs AOT(None): decoded={:?} aot={:?}",
            oracle.decoded, snap_none
        ));
    }

    let snap_speed = run_aot_host(wasm, OptLevel::Speed, false, None)?;
    if !snap_speed.state_matches(&snap_none) {
        return Err(format!(
            "[{label}] mismatch AOT(None) vs AOT(Speed): none={snap_none:?} speed={snap_speed:?}"
        ));
    }

    let snap_size = run_aot_host(wasm, OptLevel::SpeedAndSize, false, None)?;
    if !snap_size.state_matches(&snap_none) {
        return Err(format!(
            "[{label}] mismatch AOT(None) vs AOT(SpeedAndSize): none={snap_none:?} size={snap_size:?}"
        ));
    }

    if run_inc_gc {
        let snap_inc = run_aot_host(wasm, OptLevel::Speed, true, None)?;
        if snap_inc.inc_gc_total_slices == 0 || snap_inc.inc_gc_total_sweep_slices == 0 {
            return Err(format!(
                "[{label}] incremental GC did not execute mark+sweep slices (total={}, sweep={})",
                snap_inc.inc_gc_total_slices, snap_inc.inc_gc_total_sweep_slices
            ));
        }
        if label.starts_with("indirect_cont:")
            && (snap_inc.inc_gc_slices_during_call == 0
                || snap_inc.inc_gc_sweep_slices_during_call == 0)
        {
            return Err(format!(
                "[{label}] continuation fuzz run did not execute incremental mark+sweep slices during suspended execution (during_call={}, sweep_during_call={})",
                snap_inc.inc_gc_slices_during_call, snap_inc.inc_gc_sweep_slices_during_call
            ));
        }
        if !snap_inc.state_matches(&snap_none) {
            return Err(format!(
                "[{label}] mismatch AOT(None) vs AOT(IncrementalGC): none={snap_none:?} inc={snap_inc:?}"
            ));
        }
    }

    if let Some(ref prof) = pgo {
        let snap_pgo = run_aot_host(wasm, OptLevel::Speed, false, Some(Arc::clone(prof)))?;
        if !snap_pgo.state_matches(&snap_none) {
            return Err(format!(
                "[{label}] mismatch AOT(None) vs AOT(WTPGO2): none={snap_none:?} pgo={snap_pgo:?}"
            ));
        }
    }

    verify_aarch64_compile(wasm, pgo)?;
    Ok(())
}

fn run_family_suite(family: Family, base_seed: u64, rounds: usize) {
    let mut rng = Rng::new(base_seed);
    let tmp_dir = env::temp_dir().join(format!(
        "wtime-aot-diff-{}-{}-{}",
        family.name(),
        base_seed,
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&tmp_dir);
    fs::create_dir_all(&tmp_dir).expect("create temp dir");

    let mut cases = Vec::with_capacity(rounds);
    let mut paths = Vec::with_capacity(rounds);
    for r in 0..rounds {
        let wasm = family.generate(&mut rng);
        let p = tmp_dir.join(format!("{}_{r:03}.wasm", family.name()));
        fs::write(&p, &wasm).expect("write wasm");
        cases.push((r, wasm));
        paths.push(p);
    }

    let oracle_entries = run_oracle_batch(&paths);
    let mut failures = Vec::new();
    for ((r, wasm), oracle) in cases.iter().zip(&oracle_entries) {
        let label = format!("{}:seed={base_seed}:round={r}", family.name());
        if let Err(msg) = evaluate_case(&label, wasm, oracle, family.uses_gc_stress()) {
            failures.push(msg);
        }
    }
    let _ = fs::remove_dir_all(&tmp_dir);
    assert!(
        failures.is_empty(),
        "AOT differential fuzz mismatches in {}:\n{}",
        family.name(),
        failures.join("\n")
    );
}

// =========================================================================
// Integration Tests (All 7 Families)
// =========================================================================

#[test]
fn aot_diff_fuzz_family1_scalar_wide_tail_spill() {
    run_family_suite(Family::Scalar, 0x1001, 8);
}

#[test]
fn aot_diff_fuzz_family2_multi_memory_mem64_custom_page_bulk() {
    run_family_suite(Family::MultiMemory, 0x2002, 8);
}

#[test]
fn aot_diff_fuzz_family3_simd_and_relaxed_simd() {
    run_family_suite(Family::Simd, 0x3003, 8);
}

#[test]
fn aot_diff_fuzz_family4_wasmgc_custom_descriptors_incremental_gc() {
    run_family_suite(Family::GcDescriptors, 0x4004, 8);
}

#[test]
fn aot_diff_fuzz_family5_exceptions_try_table_live_gc_refs() {
    run_family_suite(Family::Exceptions, 0x5005, 8);
}

#[test]
fn aot_diff_fuzz_family6_shared_memory_atomics_and_mem64() {
    run_family_suite(Family::Atomics, 0x6006, 8);
}

#[test]
fn aot_diff_fuzz_family7_polymorphic_pgo_table64_stack_switching() {
    run_family_suite(Family::IndirectCont, 0x7007, 8);
}

/// Findings 6, 9, 10 regression: unit tests for quiet-NaN comparator rules, normalized trap
/// categories, uncaught exception payload matching, unexpected oracle kind rejection, Cargo JSON
/// artifact resolution, and required oracle tier verification.
#[test]
fn aot_diff_fuzz_comparator_quiet_nan_traps_exceptions_and_oracle_tiers() {
    // Finding 10: Wasm quiet-NaN bit enforcement (sNaN MUST NOT equal qNaN!).
    assert!(ScalarVal::F32(0x7fc0_0000).wasm_eq(&ScalarVal::F32(0xffc0_0001)));
    assert!(!ScalarVal::F32(0x7f80_0001).wasm_eq(&ScalarVal::F32(0x7fc0_0000)));
    assert!(!ScalarVal::F32(0x7f80_0001).wasm_eq(&ScalarVal::F32(0x7f80_0002)));
    assert!(ScalarVal::F32(0x7f80_0001).wasm_eq(&ScalarVal::F32(0x7f80_0001)));
    assert!(!ScalarVal::F32(0x0000_0000).wasm_eq(&ScalarVal::F32(0x8000_0000)));

    assert!(ScalarVal::F64(0x7ff8_0000_0000_0000).wasm_eq(&ScalarVal::F64(0xfff8_0000_0000_0007)));
    assert!(!ScalarVal::F64(0x7ff0_0000_0000_0001).wasm_eq(&ScalarVal::F64(0x7ff8_0000_0000_0000)));
    assert!(!ScalarVal::F64(0x7ff0_0000_0000_0001).wasm_eq(&ScalarVal::F64(0x7ff0_0000_0000_0002)));
    assert!(ScalarVal::F64(0x7ff0_0000_0000_0001).wasm_eq(&ScalarVal::F64(0x7ff0_0000_0000_0001)));

    // Finding 6: Normalized trap categories and uncaught exception payload equality.
    assert!(
        ExecOutcome::Trap(TrapKind::IntegerDivisionByZero, "div0".into()).matches(
            &ExecOutcome::Trap(TrapKind::IntegerDivisionByZero, "other".into())
        )
    );
    assert!(
        !ExecOutcome::Trap(TrapKind::IntegerDivisionByZero, "div0".into()).matches(
            &ExecOutcome::Trap(TrapKind::MemoryOrArrayOutOfBounds, "oob".into())
        )
    );
    assert!(
        ExecOutcome::Exception(vec![ScalarVal::I32(42), ScalarVal::RefGc]).matches(
            &ExecOutcome::Exception(vec![ScalarVal::I32(42), ScalarVal::RefGc])
        )
    );
    assert!(
        !ExecOutcome::Exception(vec![ScalarVal::I32(42)])
            .matches(&ExecOutcome::Exception(vec![ScalarVal::I32(99)]))
    );
    assert!(
        !ExecOutcome::Exception(vec![ScalarVal::I32(42)]).matches(&ExecOutcome::Exception(vec![]))
    );

    // Finding 6: Unexpected oracle outcome kinds MUST NOT be silently treated as Trap!
    for bad_kind in [
        "compile-error",
        "instantiate-error",
        "missing-export",
        "suspended",
    ] {
        let line = format!(
            "{{\"status\":\"ok\",\"tiers\":[\"decoded\",\"register\"],\"decoded\":{{\"kind\":\"{bad_kind}\",\"values\":[],\"err_kind\":\"Host\",\"trap_code\":null,\"message\":\"boom\",\"backtrace\":[],\"memories\":[],\"globals\":[]}},\"mismatches\":[]}}"
        );
        let entry = parse_tier_runner_line(&line);
        assert!(
            matches!(entry.decoded.outcome, ExecOutcome::Unexpected(_)),
            "oracle kind `{bad_kind}` must parse as Unexpected, got {:?}",
            entry.decoded.outcome
        );
        assert!(
            !entry
                .decoded
                .outcome
                .matches(&ExecOutcome::Trap(TrapKind::Other, "boom".into()))
        );
    }

    // Finding 9: Oracle must report both `decoded` and `register` tiers.
    assert!(verify_oracle_tiers(&["decoded".into(), "register".into()], "").is_ok());
    assert!(verify_oracle_tiers(&["decoded".into()], "").is_err());
    assert!(verify_oracle_tiers(&["register".into()], "").is_err());
}

/// Findings 6 & 7 end-to-end regression: verifies exported memory hashes, scalar globals,
/// normalized trap categories (with pre-trap memory/global mutations), and uncaught exception
/// payloads are compared directly against `Decoded` via `tier_runner`.
#[test]
fn aot_diff_fuzz_verifies_memory_globals_traps_and_exception_payloads_against_decoded() {
    // 1. Module mutating exported memory + globals before returning normally.
    let mod_return = {
        let types = vec![1, 0x60, 0, 1, 0x7e];
        let funcs = vec![1, 0];
        let mems = vec![1, 0x00, 1];
        let globals = vec![1, 0x7e, 1, 0x42, 0, 0x0b];
        let mut exps = vec![3];
        push_export(&mut exps, "run", 0, 0);
        push_export(&mut exps, "mem0", 2, 0);
        push_export(&mut exps, "g_out", 3, 0);
        let mut body = Vec::new();
        // mem0[16] = 0x1122334455667788; g_out = 12345; return 12345
        emit_i32(&mut body, 16);
        emit_i64(&mut body, 0x1122_3344_5566_7788u64 as i64);
        body.extend_from_slice(&[0x37, 3, 0]);
        emit_i64(&mut body, 12_345);
        body.extend_from_slice(&[0x24, 0]);
        emit_i64(&mut body, 12_345);
        let mut code = vec![1];
        code.extend_from_slice(&func_body(&[], &body));
        wasm_mod(&[
            sec(1, &types),
            sec(3, &funcs),
            sec(5, &mems),
            sec(6, &globals),
            sec(7, &exps),
            sec(10, &code),
        ])
    };

    // 2. Module mutating exported memory + global BEFORE trapping with `IntegerDivisionByZero`.
    let mod_trap = {
        let types = vec![1, 0x60, 0, 1, 0x7e];
        let funcs = vec![1, 0];
        let mems = vec![1, 0x00, 1];
        let globals = vec![1, 0x7e, 1, 0x42, 0, 0x0b];
        let mut exps = vec![3];
        push_export(&mut exps, "run", 0, 0);
        push_export(&mut exps, "mem0", 2, 0);
        push_export(&mut exps, "g_out", 3, 0);
        let mut body = Vec::new();
        emit_i32(&mut body, 32);
        emit_i64(&mut body, 0x55aa_55aa_1234_5678u64 as i64);
        body.extend_from_slice(&[0x37, 3, 0]);
        emit_i64(&mut body, 777);
        body.extend_from_slice(&[0x24, 0]);
        // i64.div_s(1, 0) -> IntegerDivisionByZero
        body.extend_from_slice(&[0x42, 1, 0x42, 0, 0x7f]);
        let mut code = vec![1];
        code.extend_from_slice(&func_body(&[], &body));
        wasm_mod(&[
            sec(1, &types),
            sec(3, &funcs),
            sec(5, &mems),
            sec(6, &globals),
            sec(7, &exps),
            sec(10, &code),
        ])
    };

    // 3. Module mutating exported global BEFORE throwing an uncaught exception with (i32, i64).
    let mod_exn = {
        let types = vec![2, 0x60, 0, 1, 0x7e, 0x60, 2, 0x7f, 0x7e, 0];
        let funcs = vec![1, 0];
        let tags = vec![1, 0x00, 1];
        let globals = vec![1, 0x7e, 1, 0x42, 0, 0x0b];
        let mut exps = vec![2];
        push_export(&mut exps, "run", 0, 0);
        push_export(&mut exps, "g_out", 3, 0);
        let mut body = Vec::new();
        emit_i64(&mut body, 555);
        body.extend_from_slice(&[0x24, 0]);
        emit_i32(&mut body, -42);
        emit_i64(&mut body, 987_654_321);
        body.extend_from_slice(&[0x08, 0, 0x42, 0]);
        let mut code = vec![1];
        code.extend_from_slice(&func_body(&[], &body));
        wasm_mod(&[
            sec(1, &types),
            sec(3, &funcs),
            sec(13, &tags),
            sec(6, &globals),
            sec(7, &exps),
            sec(10, &code),
        ])
    };

    let tmp_dir = env::temp_dir().join(format!("wtime-aot-diff-state-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp_dir);
    fs::create_dir_all(&tmp_dir).unwrap();
    let p_ret = tmp_dir.join("ret.wasm");
    let p_trap = tmp_dir.join("trap.wasm");
    let p_exn = tmp_dir.join("exn.wasm");
    fs::write(&p_ret, &mod_return).unwrap();
    fs::write(&p_trap, &mod_trap).unwrap();
    fs::write(&p_exn, &mod_exn).unwrap();

    let mut entries = run_oracle_batch(&[p_ret, p_trap, p_exn]);
    let _ = fs::remove_dir_all(&tmp_dir);

    // 1. Normal return matches Decoded on return value, memory hash, AND global!
    assert_eq!(entries[0].decoded.memory_hashes.len(), 1);
    assert_eq!(entries[0].decoded.memory_hashes[0].0, "mem0");
    assert_eq!(entries[0].decoded.memory_hashes[0].1, 65_536);
    assert_eq!(
        entries[0].decoded.global_vals,
        vec![("g_out".to_string(), ScalarVal::I64(12_345))]
    );
    evaluate_case("state_return", &mod_return, &entries[0], false).unwrap();

    // Corrupting oracle memory hash MUST be detected by `evaluate_case`!
    let mut bad_mem = OracleBatchEntry {
        status: entries[0].status.clone(),
        tiers: entries[0].tiers.clone(),
        decoded: entries[0].decoded.clone(),
        raw_line: entries[0].raw_line.clone(),
    };
    bad_mem.decoded.memory_hashes[0].2 ^= 1;
    assert!(
        evaluate_case("state_return_bad_mem", &mod_return, &bad_mem, false).is_err(),
        "corrupted memory hash vs Decoded must fail evaluate_case"
    );

    // Corrupting oracle global value MUST be detected by `evaluate_case`!
    let mut bad_glob = OracleBatchEntry {
        status: entries[0].status.clone(),
        tiers: entries[0].tiers.clone(),
        decoded: entries[0].decoded.clone(),
        raw_line: entries[0].raw_line.clone(),
    };
    bad_glob.decoded.global_vals[0].1 = ScalarVal::I64(99_999);
    assert!(
        evaluate_case("state_return_bad_glob", &mod_return, &bad_glob, false).is_err(),
        "corrupted global value vs Decoded must fail evaluate_case"
    );

    // 2. Trap matches Decoded on normalized trap category AND pre-trap memory/global state!
    assert!(matches!(
        entries[1].decoded.outcome,
        ExecOutcome::Trap(TrapKind::IntegerDivisionByZero, _)
    ));
    assert_eq!(entries[1].decoded.memory_hashes.len(), 1);
    assert_eq!(
        entries[1].decoded.global_vals,
        vec![("g_out".to_string(), ScalarVal::I64(777))]
    );
    evaluate_case("state_trap", &mod_trap, &entries[1], false).unwrap();

    // Wrong trap category MUST fail `evaluate_case`!
    entries[1].decoded.outcome =
        ExecOutcome::Trap(TrapKind::MemoryOrArrayOutOfBounds, "fake".into());
    assert!(
        evaluate_case("state_trap_wrong_code", &mod_trap, &entries[1], false).is_err(),
        "mismatched trap category vs Decoded must fail evaluate_case"
    );

    // 3. Uncaught exception matches Decoded on exact payload values AND pre-throw global!
    assert!(matches!(
        &entries[2].decoded.outcome,
        ExecOutcome::Exception(vals)
            if vals == &[ScalarVal::I32(-42), ScalarVal::I64(987_654_321)]
    ));
    assert_eq!(
        entries[2].decoded.global_vals,
        vec![("g_out".to_string(), ScalarVal::I64(555))]
    );
    evaluate_case("state_exn", &mod_exn, &entries[2], false).unwrap();

    // Wrong uncaught exception payload MUST fail `evaluate_case`!
    entries[2].decoded.outcome =
        ExecOutcome::Exception(vec![ScalarVal::I32(-42), ScalarVal::I64(0)]);
    assert!(
        evaluate_case("state_exn_wrong_payload", &mod_exn, &entries[2], false).is_err(),
        "mismatched uncaught exception payload vs Decoded must fail evaluate_case"
    );
}

// =========================================================================
// CLI Batch Driver for `tools/checks/fuzz_aot.py`
// =========================================================================

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Invoked by `tools/checks/fuzz_aot.py` with:
/// - `WTIME_AOT_FUZZ_BATCH`: path to TSV file `<family>\t<wasm_path>\t<inc_gc:0|1>` per line
/// - `WTIME_AOT_FUZZ_JSON_OUT`: path to write JSON-lines results
#[test]
#[ignore]
fn aot_diff_fuzz_batch_driver() {
    let batch_path = env::var("WTIME_AOT_FUZZ_BATCH")
        .expect("WTIME_AOT_FUZZ_BATCH must be set when running batch driver");
    let out_path = env::var("WTIME_AOT_FUZZ_JSON_OUT")
        .expect("WTIME_AOT_FUZZ_JSON_OUT must be set when running batch driver");

    let text = fs::read_to_string(&batch_path).expect("read batch manifest");
    let mut rows: Vec<(String, PathBuf, bool)> = Vec::new();
    let mut paths: Vec<PathBuf> = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parts: Vec<&str> = trimmed.split('\t').collect();
        if parts.len() < 2 {
            continue;
        }
        let family = parts[0].to_string();
        let path = PathBuf::from(parts[1]);
        let inc_gc = parts.get(2).copied().unwrap_or("0") == "1";
        paths.push(path.clone());
        rows.push((family, path, inc_gc));
    }

    let oracle_entries = run_oracle_batch(&paths);
    let mut out_lines = String::new();
    for ((family, path, inc_gc), oracle) in rows.iter().zip(&oracle_entries) {
        let wasm = match fs::read(path) {
            Ok(b) => b,
            Err(e) => {
                out_lines.push_str(&format!(
                    "{{\"status\":\"io-error\",\"family\":{},\"error\":{}}}\n",
                    json_escape(family),
                    json_escape(&e.to_string())
                ));
                continue;
            }
        };
        let label = format!("{family}:{}", path.display());
        match evaluate_case(&label, &wasm, oracle, *inc_gc) {
            Ok(()) => {
                out_lines.push_str(&format!(
                    "{{\"status\":\"ok\",\"family\":{},\"decoded\":{}}}\n",
                    json_escape(family),
                    json_escape(&oracle.decoded.outcome.summary())
                ));
            }
            Err(msg) => {
                let status = if msg.contains("compile(") || msg.contains("aarch64 compile") {
                    "compile-error"
                } else {
                    "mismatch"
                };
                out_lines.push_str(&format!(
                    "{{\"status\":{},\"family\":{},\"decoded\":{},\"error\":{}}}\n",
                    json_escape(status),
                    json_escape(family),
                    json_escape(&oracle.decoded.outcome.summary()),
                    json_escape(&msg)
                ));
            }
        }
    }
    fs::write(&out_path, out_lines).expect("write json output");
}
