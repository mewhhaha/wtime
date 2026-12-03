#![forbid(unsafe_code)]
//! Fast deterministic multi-tier differential fuzz suite across `Decoded`, `Register`,
//! `Compact`, and `Reference` execution policies.
//!
//! Generates seeded random WebAssembly modules covering scalar/control-flow, SIMD,
//! multi-memory (`memory32` + `memory64`), WasmGC + `custom_descriptors`,
//! `try_table` / `throw` / `throw_ref` exceptions, and shared/unshared atomics,
//! asserting 100% bit-exact parity across all enabled execution tiers.

use wtime_runtime::{
    Config, Engine, ErrorKind, ExecutionPolicy, External, FeatureSet, Linker, RefValue, RunOutcome,
    Store, TrapCode, Value,
};

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed ^ 0x9e37_79b9_7f4a_7c15)
    }
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn range(&mut self, upper: usize) -> usize {
        (self.next_u64() as usize) % upper
    }
    fn i32_small(&mut self) -> i32 {
        (self.next_u64() % 251) as i32 - 125
    }
}

fn leb_u32(out: &mut Vec<u8>, mut v: u32) {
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

fn sec(id: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![id];
    leb_u32(&mut out, payload.len() as u32);
    out.extend_from_slice(payload);
    out
}

fn body_with_locals(locals: &[(u32, &[u8])], code: &[u8]) -> Vec<u8> {
    let mut p = Vec::new();
    leb_u32(&mut p, locals.len() as u32);
    for &(count, ty_bytes) in locals {
        leb_u32(&mut p, count);
        p.extend_from_slice(ty_bytes);
    }
    p.extend_from_slice(code);
    p.push(0x0b);
    let mut out = Vec::new();
    leb_u32(&mut out, p.len() as u32);
    out.extend_from_slice(&p);
    out
}

fn wasm_mod(secs: &[Vec<u8>]) -> Vec<u8> {
    let mut out = b"\x00asm\x01\x00\x00\x00".to_vec();
    for s in secs {
        out.extend_from_slice(s);
    }
    out
}

fn i32_const(code: &mut Vec<u8>, v: i32) {
    code.push(0x41);
    leb_i64(code, i64::from(v));
}

fn i64_const(code: &mut Vec<u8>, v: i64) {
    code.push(0x42);
    leb_i64(code, v);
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

fn gc_op(code: &mut Vec<u8>, sub: u32) {
    code.push(0xfb);
    leb_u32(code, sub);
}

fn simd_op(code: &mut Vec<u8>, sub: u32) {
    code.push(0xfd);
    leb_u32(code, sub);
}

fn atomic_op(code: &mut Vec<u8>, sub: u32) {
    code.push(0xfe);
    leb_u32(code, sub);
}

fn mix_i64(code: &mut Vec<u8>, acc_local: u32) {
    code.push(0x20);
    leb_u32(code, acc_local);
    i64_const(code, 131);
    code.extend_from_slice(&[0x7e, 0x7c, 0x21]);
    leb_u32(code, acc_local);
}

/// Family 0: Scalar ALU, control flow (loops, br_table, calls, return_call), optional trap.
fn gen_scalar_module(rng: &mut Rng) -> Vec<u8> {
    let mut types = vec![2];
    types.extend_from_slice(&[0x60, 0, 1, 0x7e]); // 0: () -> i64 ("run")
    types.extend_from_slice(&[0x60, 2, 0x7f, 0x7f, 1, 0x7f]); // 1: (i32, i32) -> i32 ("helper")
    let funcs = vec![2, 0, 1];
    let exps = vec![1, 3, b'r', b'u', b'n', 0, 0];

    // Helper: recursive/tail arithmetic mix
    let mut bh = Vec::new();
    bh.extend_from_slice(&[0x20, 0, 0x20, 1, 0x6a, 0x20, 0, 0x73, 0x41, 7, 0x6c]);
    let mut b0 = Vec::new();
    let steps = 8 + rng.range(12);
    let init_a = rng.i32_small();
    let init_b = rng.i32_small();
    i32_const(&mut b0, init_a);
    b0.extend_from_slice(&[0x21, 1]);
    i32_const(&mut b0, init_b);
    b0.extend_from_slice(&[0x21, 2]);
    let ops = [
        0x6au8, 0x6b, 0x6c, 0x71, 0x72, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78,
    ];
    for _ in 0..steps {
        match rng.range(5) {
            0 => {
                // ALU op on locals 1, 2 -> local 1
                let op = ops[rng.range(ops.len())];
                b0.extend_from_slice(&[0x20, 1, 0x20, 2, op, 0x21, 1]);
            }
            1 => {
                // Call helper
                b0.extend_from_slice(&[0x20, 1, 0x20, 2, 0x10, 1, 0x21, 2]);
            }
            2 => {
                // Short bounded loop
                let iters = 2 + (rng.range(5) as i32);
                i32_const(&mut b0, iters);
                b0.extend_from_slice(&[0x21, 3, 0x03, 0x40]);
                b0.extend_from_slice(&[0x20, 1, 0x20, 3, 0x6a, 0x21, 1]);
                b0.extend_from_slice(&[0x20, 3, 0x41, 1, 0x6b, 0x22, 3, 0x0d, 0, 0x0b]);
            }
            3 => {
                // br_table dispatch
                b0.extend_from_slice(&[0x02, 0x7f, 0x02, 0x40, 0x02, 0x40]);
                b0.extend_from_slice(&[0x20, 1, 0x41, 3, 0x71, 0x0e, 2, 0, 1, 0]);
                b0.extend_from_slice(&[0x0b, 0x41, 13, 0x0c, 1, 0x0b, 0x41, 29, 0x0b]);
                b0.extend_from_slice(&[0x20, 2, 0x73, 0x21, 2]);
            }
            _ => {
                // Division with occasional intentional div-by-zero trap (~1/6 chance)
                let d = if rng.range(6) == 0 {
                    0
                } else {
                    (rng.range(9) as i32) + 1
                };
                b0.extend_from_slice(&[0x20, 1]);
                i32_const(&mut b0, d);
                b0.extend_from_slice(&[0x6d, 0x21, 1]);
            }
        }
        b0.extend_from_slice(&[0x20, 1, 0xad]);
        mix_i64(&mut b0, 0);
    }
    b0.extend_from_slice(&[0x20, 0]);

    let mut code = vec![2];
    code.extend_from_slice(&body_with_locals(&[(1, &[0x7e]), (3, &[0x7f])], &b0));
    code.extend_from_slice(&body_with_locals(&[], &bh));
    wasm_mod(&[
        sec(1, &types),
        sec(3, &funcs),
        sec(7, &exps),
        sec(10, &code),
    ])
}

/// Family 1: SIMD & Relaxed SIMD arithmetic + SIMD memory lane loads/stores.
fn gen_simd_module(rng: &mut Rng) -> Vec<u8> {
    let types = vec![1, 0x60, 0, 1, 0x7e];
    let funcs = vec![1, 0];
    let mems = vec![1, 0x00, 1];
    let exps = vec![1, 3, b'r', b'u', b'n', 0, 0];

    let mut b0 = Vec::new();
    // Seed v128 locals 1 and 2
    for l in [1u8, 2] {
        simd_op(&mut b0, 0x0c);
        for _ in 0..16 {
            b0.push((rng.next_u64() & 0xff) as u8);
        }
        b0.extend_from_slice(&[0x21, l]);
    }
    let bin_ops: &[u32] = &[
        0x4e, 0x50, 0x51, 0x6e, 0x71, 0x8e, 0x91, 0x95, 0xae, 0xb1, 0xb5, 0xce, 0xd1, 0xe4, 0xe5,
        0xe6, 0xf0, 0xf1, 0xf2,
    ];
    let steps = 6 + rng.range(10);
    for _ in 0..steps {
        match rng.range(4) {
            0 => {
                let op = bin_ops[rng.range(bin_ops.len())];
                b0.extend_from_slice(&[0x20, 1, 0x20, 2]);
                simd_op(&mut b0, op);
                b0.extend_from_slice(&[0x21, 1]);
            }
            1 => {
                // Store v128 to mem[off] and load back with splat/extend
                let off = (rng.range(128) * 16) as u32;
                i32_const(&mut b0, off as i32);
                b0.extend_from_slice(&[0x20, 1]);
                simd_op(&mut b0, 0x0b);
                memarg(&mut b0, 0, 0, 0);
                i32_const(&mut b0, off as i32);
                let load_op = [0x00u32, 0x01, 0x04, 0x09, 0x5c, 0x5d][rng.range(6)];
                simd_op(&mut b0, load_op);
                memarg(&mut b0, 0, 0, 0);
                b0.extend_from_slice(&[0x21, 2]);
            }
            2 => {
                // v128.bitselect
                b0.extend_from_slice(&[0x20, 1, 0x20, 2, 0x20, 1]);
                simd_op(&mut b0, 0x52);
                b0.extend_from_slice(&[0x21, 1]);
            }
            _ => {
                // load32_lane (with occasional OOB trap)
                let addr = if rng.range(12) == 0 {
                    65534i32
                } else {
                    (rng.range(256) * 4) as i32
                };
                i32_const(&mut b0, addr);
                b0.extend_from_slice(&[0x20, 1]);
                simd_op(&mut b0, 0x56);
                memarg(&mut b0, 0, 0, 0);
                b0.push((rng.range(4)) as u8);
                b0.extend_from_slice(&[0x21, 1]);
            }
        }
        b0.extend_from_slice(&[0x20, 1]);
        simd_op(&mut b0, 0x1d);
        b0.push(0);
        mix_i64(&mut b0, 0);
        b0.extend_from_slice(&[0x20, 1]);
        simd_op(&mut b0, 0x1d);
        b0.push(1);
        mix_i64(&mut b0, 0);
    }
    b0.extend_from_slice(&[0x20, 0]);

    let mut code = vec![1];
    code.extend_from_slice(&body_with_locals(&[(1, &[0x7e]), (2, &[0x7b])], &b0));
    wasm_mod(&[
        sec(1, &types),
        sec(3, &funcs),
        sec(5, &mems),
        sec(7, &exps),
        sec(10, &code),
    ])
}

/// Family 2: Multi-memory (`memory32` + `memory64`) loads, stores, copy, fill, grow.
fn gen_multi_mem_module(rng: &mut Rng) -> Vec<u8> {
    let types = vec![1, 0x60, 0, 1, 0x7e];
    let funcs = vec![1, 0];
    // mem 0: m32 min=1 max=3, mem 1: m64 min=1 max=3
    let mems = vec![2, 0x01, 1, 3, 0x05, 1, 3];
    let exps = vec![1, 3, b'r', b'u', b'n', 0, 0];

    let mut b0 = Vec::new();
    let steps = 8 + rng.range(10);
    for _ in 0..steps {
        let m = rng.range(2) as u32;
        let is64 = m == 1;
        match rng.range(4) {
            0 => {
                // store + load
                let off = (rng.range(4096) * 8) as i64;
                if is64 {
                    i64_const(&mut b0, off);
                } else {
                    i32_const(&mut b0, off as i32);
                }
                i64_const(&mut b0, rng.next_u64() as i64);
                b0.push(0x37); // i64.store
                memarg(&mut b0, m, 0, 0);
                if is64 {
                    i64_const(&mut b0, off);
                } else {
                    i32_const(&mut b0, off as i32);
                }
                b0.push(0x29); // i64.load
                memarg(&mut b0, m, 0, 0);
                mix_i64(&mut b0, 0);
            }
            1 => {
                // memory.fill
                let dst = (rng.range(256) * 8) as i64;
                let len = (1 + rng.range(64)) as i64;
                let val = (rng.next_u64() & 0xff) as i32;
                if is64 {
                    i64_const(&mut b0, dst);
                    i32_const(&mut b0, val);
                    i64_const(&mut b0, len);
                } else {
                    i32_const(&mut b0, dst as i32);
                    i32_const(&mut b0, val);
                    i32_const(&mut b0, len as i32);
                }
                b0.extend_from_slice(&[0xfc, 0x0b]);
                leb_u32(&mut b0, m);
            }
            2 => {
                // memory.copy (same memory)
                let dst = (rng.range(256) * 4) as i64;
                let src = (rng.range(256) * 4) as i64;
                let len = (1 + rng.range(32)) as i64;
                if is64 {
                    i64_const(&mut b0, dst);
                    i64_const(&mut b0, src);
                    i64_const(&mut b0, len);
                } else {
                    i32_const(&mut b0, dst as i32);
                    i32_const(&mut b0, src as i32);
                    i32_const(&mut b0, len as i32);
                }
                b0.extend_from_slice(&[0xfc, 0x0a]);
                leb_u32(&mut b0, m);
                leb_u32(&mut b0, m);
            }
            _ => {
                // memory.grow + memory.size (or occasional OOB load)
                if rng.range(8) == 0 {
                    if is64 {
                        i64_const(&mut b0, 1i64 << 32);
                    } else {
                        i32_const(&mut b0, 262_144);
                    }
                    b0.push(0x28);
                    memarg(&mut b0, m, 0, 0);
                    b0.push(0xad);
                } else {
                    if is64 {
                        i64_const(&mut b0, 1);
                    } else {
                        i32_const(&mut b0, 1);
                    }
                    b0.push(0x40);
                    leb_u32(&mut b0, m);
                    if !is64 {
                        b0.push(0xad);
                    }
                }
                mix_i64(&mut b0, 0);
            }
        }
    }
    b0.extend_from_slice(&[0x20, 0]);

    let mut code = vec![1];
    code.extend_from_slice(&body_with_locals(&[(1, &[0x7e])], &b0));
    wasm_mod(&[
        sec(1, &types),
        sec(3, &funcs),
        sec(5, &mems),
        sec(7, &exps),
        sec(10, &code),
    ])
}

/// Family 3: WasmGC structs, packed arrays, casts, & `custom_descriptors`.
fn gen_gc_descriptors_module(rng: &mut Rng) -> Vec<u8> {
    // rec group:
    //   0: sub (struct (mut i32) (mut i64))
    //   1: sub 0 (struct (mut i32) (mut i64) (mut i8))
    //   2: array (mut i16)
    //   3: descriptor 4 (struct (mut i32))
    //   4: describes 3 (struct (imm i32))
    // func type 5: () -> i64
    let mut types = vec![2];
    types.extend_from_slice(&[
        0x4e, 5, // rec 5
        0x50, 0, 0x5f, 2, 0x7f, 1, 0x7e, 1, // 0
        0x50, 1, 0, 0x5f, 3, 0x7f, 1, 0x7e, 1, 0x78, 1, // 1
        0x5e, 0x77, 1, // 2: array (mut i16)
        0x4d, 4, 0x5f, 1, 0x7f, 1, // 3: described struct
        0x4c, 3, 0x5f, 1, 0x7f, 0, // 4: descriptor struct
    ]);
    types.extend_from_slice(&[0x60, 0, 1, 0x7e]); // 5: () -> i64

    let funcs = vec![1, 5];
    let exps = vec![1, 3, b'r', b'u', b'n', 0, 0];
    let datacount = vec![1];
    let mut data = vec![1, 0x01, 16];
    for _ in 0..16 {
        data.push((rng.next_u64() & 0xff) as u8);
    }

    // Locals:
    //  0: i64 acc
    //  1: anyref r0
    //  2: (ref null 2) arr
    //  3: (ref null (exact 4)) d1
    //  4: (ref null (exact 4)) d2
    //  5: (ref null 3) sd
    let mut b0 = Vec::new();
    // Init d1, d2, sd, arr
    i32_const(&mut b0, rng.i32_small());
    gc_op(&mut b0, 0x00);
    b0.push(4);
    b0.extend_from_slice(&[0x21, 3]);
    i32_const(&mut b0, rng.i32_small());
    gc_op(&mut b0, 0x00);
    b0.push(4);
    b0.extend_from_slice(&[0x21, 4]);
    i32_const(&mut b0, rng.i32_small());
    b0.extend_from_slice(&[0x20, 3]);
    gc_op(&mut b0, 0x20); // struct.new_desc 3
    b0.push(3);
    b0.extend_from_slice(&[0x21, 5]);
    i32_const(&mut b0, 0);
    i32_const(&mut b0, 6);
    gc_op(&mut b0, 0x09); // array.new_data 2 0
    b0.extend_from_slice(&[2, 0]);
    b0.extend_from_slice(&[0x21, 2]);

    let steps = 6 + rng.range(10);
    for _ in 0..steps {
        match rng.range(6) {
            0 => {
                // struct.new 0 or 1 + ref.test exact/non-exact + extern convert roundtrip
                let is_sub = rng.range(2) == 1;
                i32_const(&mut b0, rng.i32_small());
                i64_const(&mut b0, rng.next_u64() as i64);
                if is_sub {
                    i32_const(&mut b0, rng.i32_small());
                    gc_op(&mut b0, 0x00);
                    b0.push(1);
                } else {
                    gc_op(&mut b0, 0x00);
                    b0.push(0);
                }
                gc_op(&mut b0, 0x1b); // extern.convert_any
                gc_op(&mut b0, 0x1a); // any.convert_extern
                b0.extend_from_slice(&[0x22, 1]);
                gc_op(&mut b0, 0x14); // ref.test (exact 0)
                b0.extend_from_slice(&[0x62, 0]);
                b0.push(0xad);
                mix_i64(&mut b0, 0);
                b0.extend_from_slice(&[0x20, 1]);
                gc_op(&mut b0, 0x14); // ref.test 0
                b0.push(0);
                b0.push(0xad);
                mix_i64(&mut b0, 0);
            }
            1 => {
                // array.fill + array.copy (overlap) + array.get_s
                let at = rng.range(3) as i32;
                let len = (1 + rng.range(3)) as i32;
                b0.extend_from_slice(&[0x20, 2]);
                i32_const(&mut b0, at);
                i32_const(&mut b0, rng.i32_small());
                i32_const(&mut b0, len);
                gc_op(&mut b0, 0x10); // array.fill 2
                b0.push(2);
                b0.extend_from_slice(&[0x20, 2]);
                i32_const(&mut b0, 1);
                b0.extend_from_slice(&[0x20, 2]);
                i32_const(&mut b0, 0);
                i32_const(&mut b0, 4);
                gc_op(&mut b0, 0x11); // array.copy 2 2
                b0.extend_from_slice(&[2, 2]);
                b0.extend_from_slice(&[0x20, 2]);
                i32_const(&mut b0, rng.range(6) as i32);
                gc_op(&mut b0, 0x0c); // array.get_s 2
                b0.push(2);
                b0.push(0xad);
                mix_i64(&mut b0, 0);
            }
            2 => {
                // br_on_cast_desc_eq with d1 or d2
                let d_local = if rng.range(2) == 0 { 3u8 } else { 4u8 };
                b0.extend_from_slice(&[0x02, 0x64, 3, 0x20, 5, 0x20, d_local]);
                gc_op(&mut b0, 0x25);
                b0.extend_from_slice(&[1, 0, 0x6e, 3]);
                b0.extend_from_slice(&[0x1a, 0x20, 5, 0xd4, 0x0b]);
                gc_op(&mut b0, 0x02);
                b0.extend_from_slice(&[3, 0]);
                b0.push(0xad);
                mix_i64(&mut b0, 0);
            }
            3 => {
                // ref.get_desc 3 -> struct.get 4 0
                b0.extend_from_slice(&[0x20, 5]);
                gc_op(&mut b0, 0x22);
                b0.push(3);
                gc_op(&mut b0, 0x02);
                b0.extend_from_slice(&[4, 0]);
                b0.push(0xad);
                mix_i64(&mut b0, 0);
            }
            4 => {
                // array.new_fixed + array.len
                i32_const(&mut b0, rng.i32_small());
                i32_const(&mut b0, rng.i32_small());
                i32_const(&mut b0, rng.i32_small());
                gc_op(&mut b0, 0x08);
                b0.extend_from_slice(&[2, 3]);
                gc_op(&mut b0, 0x0f);
                b0.push(0xad);
                mix_i64(&mut b0, 0);
            }
            _ => {
                // Occasional intentional descriptor cast / null descriptor trap (~1/6 chance)
                if rng.range(6) == 0 {
                    b0.extend_from_slice(&[0x20, 5, 0x20, 4]); // sd has d1, cast against d2 -> trap!
                    gc_op(&mut b0, 0x23);
                    b0.push(3);
                    b0.push(0x1a);
                } else {
                    b0.extend_from_slice(&[0x20, 5, 0x20, 3]);
                    gc_op(&mut b0, 0x23);
                    b0.push(3);
                    gc_op(&mut b0, 0x02);
                    b0.extend_from_slice(&[3, 0]);
                    b0.push(0xad);
                    mix_i64(&mut b0, 0);
                }
            }
        }
    }
    b0.extend_from_slice(&[0x20, 0]);

    let mut code = vec![1];
    code.extend_from_slice(&body_with_locals(
        &[
            (1, &[0x7e]),
            (1, &[0x6e]),
            (1, &[0x63, 2]),
            (2, &[0x63, 0x62, 4]),
            (1, &[0x63, 3]),
        ],
        &b0,
    ));
    wasm_mod(&[
        sec(1, &types),
        sec(3, &funcs),
        sec(7, &exps),
        sec(12, &datacount),
        sec(10, &code),
        sec(11, &data),
    ])
}

/// Family 4: Exceptions (`try_table` all 4 catch kinds, `throw`, `throw_ref`, cross-call).
fn gen_exceptions_module(rng: &mut Rng) -> Vec<u8> {
    // Types:
    //   0: () -> i64
    //   1: (i32) -> ()        (tag 0, tag 1, helper)
    //   2: () -> (i32, exnref) (block type for catch_ref)
    let mut types = vec![3];
    types.extend_from_slice(&[0x60, 0, 1, 0x7e]);
    types.extend_from_slice(&[0x60, 1, 0x7f, 0]);
    types.extend_from_slice(&[0x60, 0, 2, 0x7f, 0x69]);

    let funcs = vec![2, 0, 1];
    let tags = vec![2, 0x00, 1, 0x00, 1]; // tag 0, tag 1
    let exps = vec![1, 3, b'r', b'u', b'n', 0, 0];

    // func 1: if arg & 1 == 0 throw tag 0 (arg) else throw tag 1 (arg * 3)
    let bh = vec![
        0x20, 0, 0x41, 1, 0x71, 0x45, 0x04, 0x40, 0x20, 0, 0x08, 0, 0x0b, 0x20, 0, 0x41, 3, 0x6c,
        0x08, 1,
    ];

    let mut b0 = Vec::new();
    let steps = 6 + rng.range(10);
    for _ in 0..steps {
        let v = rng.i32_small();
        match rng.range(5) {
            0 => {
                // catch tag 0 or catch tag 1 via callee
                b0.extend_from_slice(&[0x02, 0x7f, 0x1f, 0x40, 2, 0x00, 0, 0, 0x00, 1, 0]);
                i32_const(&mut b0, v);
                b0.extend_from_slice(&[0x10, 1, 0x0b, 0x00, 0x0b, 0xad]);
                mix_i64(&mut b0, 0);
            }
            1 => {
                // catch_ref + throw_ref rethrow into outer catch
                b0.extend_from_slice(&[0x02, 0x7f, 0x1f, 0x40, 1, 0x00, 0, 0]);
                b0.extend_from_slice(&[0x02, 2, 0x1f, 0x40, 1, 0x01, 0, 0]);
                i32_const(&mut b0, v & !1);
                b0.extend_from_slice(&[0x10, 1, 0x0b, 0x00, 0x0b]);
                b0.extend_from_slice(&[0x21, 1, 0xad]); // save exnref in local 1
                mix_i64(&mut b0, 0);
                b0.extend_from_slice(&[0x20, 1, 0x0a, 0x0b, 0x00, 0x0b, 0xad]);
                mix_i64(&mut b0, 0);
            }
            2 => {
                // catch_all_ref -> throw_ref -> catch_all
                b0.extend_from_slice(&[0x02, 0x40, 0x1f, 0x40, 1, 0x02, 0]);
                b0.extend_from_slice(&[0x02, 0x69, 0x1f, 0x40, 1, 0x03, 0]);
                i32_const(&mut b0, v);
                b0.extend_from_slice(&[0x10, 1, 0x0b, 0x00, 0x0b, 0x0a, 0x0b, 0x00, 0x0b]);
                i64_const(&mut b0, i64::from(v));
                mix_i64(&mut b0, 0);
            }
            3 => {
                // Nested try_table where inner doesn't match tag 1, outer catches tag 1
                b0.extend_from_slice(&[0x02, 0x7f, 0x1f, 0x40, 1, 0x00, 1, 0]);
                b0.extend_from_slice(&[0x02, 0x7f, 0x1f, 0x40, 1, 0x00, 0, 0]);
                i32_const(&mut b0, v | 1);
                b0.extend_from_slice(&[0x10, 1, 0x0b, 0x00, 0x0b, 0x1a, 0x0b, 0x00, 0x0b, 0xad]);
                mix_i64(&mut b0, 0);
            }
            _ => {
                // Occasional uncaught exception or null throw_ref trap
                match rng.range(8) {
                    0 => {
                        b0.extend_from_slice(&[0xd0, 0x74, 0x0a]); // null throw_ref trap
                    }
                    1 => {
                        i32_const(&mut b0, v);
                        b0.extend_from_slice(&[0x08, 0]); // uncaught exception
                    }
                    _ => {
                        i64_const(&mut b0, i64::from(v));
                        mix_i64(&mut b0, 0);
                    }
                }
            }
        }
    }
    b0.extend_from_slice(&[0x20, 0]);

    let mut code = vec![2];
    code.extend_from_slice(&body_with_locals(&[(1, &[0x7e]), (1, &[0x69])], &b0));
    code.extend_from_slice(&body_with_locals(&[], &bh));
    wasm_mod(&[
        sec(1, &types),
        sec(3, &funcs),
        sec(13, &tags),
        sec(7, &exps),
        sec(10, &code),
    ])
}

/// Family 5: Shared & unshared `memory32` / `memory64` atomics (all RMW/cmpxchg/wait/notify/fence).
fn gen_atomics_module(rng: &mut Rng) -> Vec<u8> {
    let types = vec![1, 0x60, 0, 1, 0x7e];
    let funcs = vec![1, 0];
    // mem 0: shared m32, mem 1: unshared m32, mem 2: shared m64
    let mems = vec![3, 0x03, 1, 2, 0x01, 1, 2, 0x07, 1, 2];
    let exps = vec![1, 3, b'r', b'u', b'n', 0, 0];

    let mut b0 = Vec::new();
    let steps = 8 + rng.range(12);
    for _ in 0..steps {
        let m = rng.range(3) as u32;
        let is64 = m == 2;
        let push_a = |code: &mut Vec<u8>, addr: u32| {
            if is64 {
                i64_const(code, i64::from(addr));
            } else {
                i32_const(code, addr as i32);
            }
        };
        match rng.range(5) {
            0 => {
                // Random atomic load/store/rmw/cmpxchg across all 7 lanes
                let lane = rng.range(7) as u32;
                let (align, width, wide) = match lane {
                    0 => (2u8, 4u32, false),
                    1 => (3, 8, true),
                    2 => (0, 1, false),
                    3 => (1, 2, false),
                    4 => (0, 1, true),
                    5 => (1, 2, true),
                    _ => (2, 4, true),
                };
                let misalign = rng.range(16) == 0 && width > 1;
                let addr = (rng.range(64) as u32) * 8 + u32::from(misalign);
                let group = rng.range(9) as u32;
                push_a(&mut b0, addr);
                let push_v = |code: &mut Vec<u8>, v: i32| {
                    if wide {
                        i64_const(code, i64::from(v));
                    } else {
                        i32_const(code, v);
                    }
                };
                if group >= 1 {
                    push_v(&mut b0, rng.i32_small());
                }
                if group == 8 {
                    push_v(&mut b0, rng.i32_small());
                }
                atomic_op(&mut b0, 0x10 + group * 7 + lane);
                memarg(&mut b0, m, align, 0);
                if group != 1 {
                    if !wide {
                        b0.push(0xad);
                    }
                    mix_i64(&mut b0, 0);
                }
            }
            1 => {
                // atomic.fence
                atomic_op(&mut b0, 0x03);
                b0.push(0x00);
            }
            2 => {
                // notify
                let addr = (rng.range(64) as u32) * 4;
                push_a(&mut b0, addr);
                i32_const(&mut b0, 1);
                atomic_op(&mut b0, 0x00);
                memarg(&mut b0, m, 2, 0);
                b0.push(0xad);
                mix_i64(&mut b0, 0);
            }
            3 => {
                // wait32 / wait64 (non-blocking timeout=0; on unshared mem 1 triggers deterministic trap!)
                if m != 1 || rng.range(6) == 0 {
                    let is_w64 = rng.range(2) == 1;
                    let addr = (rng.range(32) as u32) * 8;
                    push_a(&mut b0, addr);
                    if is_w64 {
                        i64_const(&mut b0, i64::from(rng.i32_small()));
                    } else {
                        i32_const(&mut b0, rng.i32_small());
                    }
                    i64_const(&mut b0, 0); // timeout = 0 (never blocks!)
                    atomic_op(&mut b0, if is_w64 { 0x02 } else { 0x01 });
                    memarg(&mut b0, m, if is_w64 { 3 } else { 2 }, 0);
                    b0.push(0xad);
                    mix_i64(&mut b0, 0);
                }
            }
            _ => {
                // Non-atomic store/load mixed with atomics + memory.size
                let addr = (rng.range(64) as u32) * 8;
                push_a(&mut b0, addr);
                i32_const(&mut b0, rng.i32_small());
                b0.push(0x36);
                memarg(&mut b0, m, 2, 0);
                b0.push(0x3f);
                leb_u32(&mut b0, m);
                if !is64 {
                    b0.push(0xad);
                }
                mix_i64(&mut b0, 0);
            }
        }
    }
    b0.extend_from_slice(&[0x20, 0]);

    let mut code = vec![1];
    code.extend_from_slice(&body_with_locals(&[(1, &[0x7e])], &b0));
    wasm_mod(&[
        sec(1, &types),
        sec(3, &funcs),
        sec(5, &mems),
        sec(7, &exps),
        sec(10, &code),
    ])
}

#[derive(Debug, PartialEq, Eq)]
enum NormOutcome {
    Returned(Vec<String>),
    Exception(Vec<String>),
    Error(ErrorKind, Option<TrapCode>, String, Vec<String>),
}

fn format_val(v: &Value) -> String {
    match *v {
        Value::I32(n) => format!("i32:{n}"),
        Value::I64(n) => format!("i64:{n}"),
        Value::F32(b) => format!("f32:{b:#010x}"),
        Value::F64(b) => format!("f64:{b:#018x}"),
        Value::V128(raw) => format!("v128:{:?}", raw.0),
        Value::Ref(r) => match r {
            RefValue::Null(h) => format!("null:{h:?}"),
            RefValue::I31(n) => format!("i31:{n}"),
            RefValue::ExternI31(n) => format!("ext_i31:{n}"),
            RefValue::Gc(_) => "gc".to_string(),
            RefValue::ExternGc(_) => "ext_gc".to_string(),
            RefValue::Func(_) => "func".to_string(),
            RefValue::Exn(_) => "exn".to_string(),
            RefValue::Extern(_) => "extern".to_string(),
            RefValue::InternalExtern(_) => "int_extern".to_string(),
        },
    }
}

fn eval_policy(policy: ExecutionPolicy, wasm: &[u8], fuel: Option<u64>) -> NormOutcome {
    let mut cfg = Config {
        features: FeatureSet::all_phase3_core(),
        ..Default::default()
    };
    cfg.limits.fuel = fuel;
    let engine = Engine::with_execution_policy(cfg, policy).unwrap();
    let module = engine.compile(wasm).expect("generated wasm must validate");
    let mut store = Store::new(&engine);
    let inst = Linker::new(&engine)
        .instantiate(&mut store, &module)
        .expect("generated wasm must instantiate");
    let External::Func(func) = inst.export(&store, "run").unwrap() else {
        panic!("missing export `run`");
    };
    match store.invoke(func, &[]) {
        Ok(RunOutcome::Returned(vals)) => {
            NormOutcome::Returned(vals.iter().map(format_val).collect())
        }
        Ok(RunOutcome::Exception(ex)) => {
            let payload = store
                .exception_payload(ex)
                .unwrap()
                .iter()
                .map(format_val)
                .collect();
            NormOutcome::Exception(payload)
        }
        Ok(RunOutcome::Suspended { .. }) => panic!("unexpected suspension"),
        Err(e) => {
            let bt = e
                .backtrace()
                .iter()
                .map(|f| {
                    f.func_name
                        .clone()
                        .unwrap_or_else(|| format!("#{}", f.func_index))
                })
                .collect();
            NormOutcome::Error(e.kind, e.trap_code, e.message, bt)
        }
    }
}

#[test]
fn deterministic_multi_tier_differential_fuzz_all_feature_families() {
    type Generator = fn(&mut Rng) -> Vec<u8>;
    #[allow(unused_mut)]
    let mut policies = Vec::from([("Decoded", ExecutionPolicy::Decoded)]);
    #[cfg(feature = "register-executor")]
    policies.push(("Register", ExecutionPolicy::Register));
    #[cfg(feature = "compact-executor")]
    policies.push(("Compact", ExecutionPolicy::Compact));
    #[cfg(feature = "execution-reference")]
    policies.push(("Reference", ExecutionPolicy::Reference));

    let families: [(&str, Generator); 6] = [
        ("scalar", gen_scalar_module),
        ("simd", gen_simd_module),
        ("multi_memory", gen_multi_mem_module),
        ("gc_descriptors", gen_gc_descriptors_module),
        ("exceptions", gen_exceptions_module),
        ("atomics", gen_atomics_module),
    ];

    let mut rng = Rng::new(0x0400_5eed_cafe_beef);
    let mut executed = 0usize;
    let mut traps_seen = 0usize;
    let mut exceptions_seen = 0usize;

    for round in 0..20usize {
        for &(family_name, generator) in &families {
            let wasm = generator(&mut rng);
            let tight_fuel = 3 + (rng.next_u64() % 45);
            for fuel in [None, Some(tight_fuel)] {
                let expected = eval_policy(ExecutionPolicy::Decoded, &wasm, fuel);
                match expected {
                    NormOutcome::Error(_, _, _, _) => traps_seen += 1,
                    NormOutcome::Exception(_) => exceptions_seen += 1,
                    NormOutcome::Returned(_) => {}
                }
                for &(tier_name, policy) in &policies[1..] {
                    let got = eval_policy(policy, &wasm, fuel);
                    assert_eq!(
                        got, expected,
                        "tier mismatch: family={family_name} round={round} tier={tier_name} fuel={fuel:?}"
                    );
                }
                executed += 1;
            }
        }
    }
    assert_eq!(executed, 240);
    assert!(traps_seen > 0, "fuzzer must cover trap parity paths");
    assert!(
        exceptions_seen > 0,
        "fuzzer must cover uncaught exception parity paths"
    );
}
