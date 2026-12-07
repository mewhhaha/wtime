#!/usr/bin/env python3
"""Deterministic seeded native AOT differential fuzzer across 7 WebAssembly 3.0 families.

Generates valid seeded WebAssembly binaries across seven deep feature families:
  - scalar        (16 live scalar locals forcing spills, loops, br_table, select,
                   f32/f64, wide-arithmetic 0xfc13..=0xfc16, return_call/return_call_indirect)
  - multi_memory  (memory32 + memory64 + custom-page-sizes, unaligned loads/stores,
                   memory.copy/fill/init/data.drop/grow, OOB traps, memory checksum)
  - simd          (128-bit SIMD + relaxed-simd FMA/min/max/laneselect/dot, shuffles,
                   swizzles, saturating/widening ops, lane extract/replace, SIMD memory)
  - gc_descriptors (WasmGC struct/array hierarchies, packed i8/i16, ref.i31,
                   custom_descriptors struct.new_desc/ref.get_desc/ref.cast_desc_eq/
                   br_on_cast_desc_eq, array.new/fill/copy, GC churn)
  - exceptions    (nested try_table catch/catch_ref/catch_all/catch_all_ref, throw,
                   throw_ref, cross-function throws, traps bypassing catch_all, live GC refs)
  - atomics       (shared & unshared memory32/memory64 atomic load/store/rmw/cmpxchg/
                   fence/notify/wait32/wait64 across 8/16/32/64-bit widths)
  - indirect_cont (polymorphic call_indirect + call_ref + table32/table64 + table.grow/fill +
                   WTPGO2 PGO devirtualization + stack-switching cont.new/cont.bind/resume/
                   suspend/resume_throw/switch with live GC structs)

Drives `tools/wtime-aot/host`'s `aot_diff_fuzz` native batch harness to verify 100% parity
across `wtime-runtime` (`Decoded` + `Register`), `wtime-aot-host` (`OptLevel::None`,
`OptLevel::Speed`, `OptLevel::SpeedAndSize`, `incremental_gc_marking(true)`, and `WTPGO2`
PGO), and `wtime-aot` AArch64 `StoreCdylib` compilation + SSA IR verification.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import random
import struct
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[2]
HOST_MANIFEST = ROOT / "tools" / "wtime-aot" / "host" / "Cargo.toml"
FAMILIES = (
    "scalar",
    "multi_memory",
    "simd",
    "gc_descriptors",
    "exceptions",
    "atomics",
    "indirect_cont",
)
GC_STRESS_FAMILIES = frozenset(("gc_descriptors", "exceptions", "indirect_cont"))


def uleb(n: int) -> bytes:
    out = bytearray()
    while True:
        b = n & 0x7F
        n >>= 7
        out.append(b | (0x80 if n else 0))
        if not n:
            return bytes(out)


def sleb(n: int) -> bytes:
    out = bytearray()
    while True:
        b = n & 0x7F
        n >>= 7
        done = (n == 0 and (b & 0x40) == 0) or (n == -1 and (b & 0x40) != 0)
        out.append(b | (0 if done else 0x80))
        if done:
            return bytes(out)


def section(sec_id: int, payload: bytes) -> bytes:
    return bytes([sec_id]) + uleb(len(payload)) + payload


def wasm_mod(secs: list[bytes]) -> bytes:
    return b"\x00asm\x01\x00\x00\x00" + b"".join(secs)


def func_body(locals_spec: list[tuple[int, bytes]], code: bytes) -> bytes:
    p = bytearray()
    p.extend(uleb(len(locals_spec)))
    for count, ty_bytes in locals_spec:
        p.extend(uleb(count))
        p.extend(ty_bytes)
    p.extend(code)
    p.append(0x0B)
    return uleb(len(p)) + bytes(p)


def export_entry(name: str, kind: int, idx: int) -> bytes:
    raw = name.encode("utf-8")
    return uleb(len(raw)) + raw + bytes([kind]) + uleb(idx)


def i32_const(v: int) -> bytes:
    return b"\x41" + sleb(v)


def i64_const(v: int) -> bytes:
    return b"\x42" + sleb(v)


def f32_const(v: float) -> bytes:
    return b"\x43" + struct.pack("<f", v)


def f64_const(v: float) -> bytes:
    return b"\x44" + struct.pack("<d", v)


def memarg(mem: int, align: int, offset: int = 0) -> bytes:
    if mem == 0:
        return bytes([align]) + uleb(offset)
    return bytes([align | 0x40]) + uleb(mem) + uleb(offset)


def gc_op(sub: int) -> bytes:
    return b"\xfb" + uleb(sub)


def simd_op(sub: int) -> bytes:
    return b"\xfd" + uleb(sub)


def atomic_op(sub: int) -> bytes:
    return b"\xfe" + uleb(sub)


def mix_i64(acc_local: int = 0) -> bytes:
    return b"\x20" + uleb(acc_local) + i64_const(0x00000100000001B3) + b"\x7e\x85\x21" + uleb(acc_local)


def _small(rng: random.Random) -> int:
    return rng.randrange(-120, 121)


def _dyadic(rng: random.Random) -> float:
    return rng.randrange(-32, 33) * 0.25


def mem_checksum(mem: int, is64: bool, byte_len: int, idx_local: int, acc_local: int = 0) -> bytes:
    out = bytearray()
    out.extend(i64_const(0) if is64 else i32_const(0))
    out.extend(b"\x21" + uleb(idx_local))
    out.extend(b"\x02\x40\x03\x40")
    out.extend(b"\x20" + uleb(idx_local))
    if is64:
        out.extend(i64_const(byte_len) + b"\x56")
    else:
        out.extend(i32_const(byte_len) + b"\x4f")
    out.extend(b"\x0d\x01\x20" + uleb(idx_local) + b"\x29" + memarg(mem, 0))
    out.extend(mix_i64(acc_local))
    out.extend(b"\x20" + uleb(idx_local))
    out.extend((i64_const(8) + b"\x7c") if is64 else (i32_const(8) + b"\x6a"))
    out.extend(b"\x21" + uleb(idx_local) + b"\x0c\x00\x0b\x0b")
    return bytes(out)


def gen_scalar_module(rng: random.Random) -> bytes:
    types = bytes([
        3,
        0x60, 0, 3, 0x7E, 0x7D, 0x7C,
        0x60, 3, 0x7E, 0x7E, 0x7E, 1, 0x7E,
        0x60, 3, 0x7F, 0x7E, 0x7E, 1, 0x7E,
    ])
    funcs = bytes([4, 0, 1, 2, 2])
    tables = bytes([1, 0x70, 0x01, 2, 2])
    elems = bytes([1, 0x00, 0x41, 0, 0x0B, 2, 2, 3])
    globs = (
        bytes([3, 0x7E, 1, 0x42, 0, 0x0B, 0x7D, 1])
        + f32_const(1.5)
        + b"\x0b\x7c\x01"
        + f64_const(-2.25)
        + b"\x0b"
    )
    exps = (
        bytes([4])
        + export_entry("run", 0, 0)
        + export_entry("g_out", 3, 0)
        + export_entry("g_f32", 3, 1)
        + export_entry("g_f64", 3, 2)
    )

    b0 = bytearray()
    for i in range(10):
        b0.extend(i64_const(rng.randrange(-(1 << 45), 1 << 45)) + bytes([0x21, i]))
    for i in range(10, 13):
        b0.extend(f32_const(_dyadic(rng)) + bytes([0x21, i]))
    for i in range(13, 16):
        b0.extend(f64_const(_dyadic(rng)) + bytes([0x21, i]))

    i64_ops = (0x7C, 0x7D, 0x7E, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8A)
    f32_ops = (0x92, 0x93, 0x94, 0x96, 0x97, 0x98)
    f64_ops = (0xA0, 0xA1, 0xA2, 0xA4, 0xA5, 0xA6)

    for _ in range(rng.randrange(14, 24)):
        kind = rng.randrange(8)
        if kind == 0:
            dst, a, b = rng.randrange(10), rng.randrange(10), rng.randrange(10)
            b0.extend(bytes([0x20, a, 0x20, b, rng.choice(i64_ops), 0x21, dst]))
        elif kind == 1:
            wk = rng.randrange(4)
            a, b, c, d = (rng.randrange(10) for _ in range(4))
            if wk < 2:
                b0.extend(bytes([0x20, a, 0x20, b, 0x20, c, 0x20, d, 0xFC, 0x13 + wk]))
            else:
                b0.extend(bytes([0x20, a, 0x20, b, 0xFC, 0x13 + wk]))
            b0.extend(bytes([0x21, c, 0x21, a]))
        elif kind == 2:
            a, b = rng.randrange(10), rng.randrange(10)
            b0.extend(i32_const(rng.randrange(3, 8)))
            b0.extend(bytes([
                0x21, 16, 0x03, 0x40,
                0x20, a, 0x20, b, 0x7C, 0x20, 16, 0xAC, 0x85, 0x21, a,
                0x20, b, 0x42, 7, 0x7E, 0x42, 13, 0x7C, 0x21, b,
                0x20, 16, 0x41, 1, 0x6B, 0x22, 16, 0x0D, 0, 0x0B,
            ]))
        elif kind == 3:
            dst, sel = rng.randrange(10), rng.randrange(10)
            b0.extend(bytes([
                0x02, 0x7E, 0x02, 0x40, 0x02, 0x40, 0x02, 0x40,
                0x20, sel, 0xA7, 0x41, 3, 0x71, 0x0E, 3, 0, 1, 2, 1,
                0x0B, 0x20, 0, 0x42, 17, 0x7C, 0x0C, 2,
                0x0B, 0x20, 1, 0x42, 29, 0x85, 0x0C, 1,
                0x0B, 0x20, 2, 0x42, 5, 0x7E, 0x0B, 0x21, dst,
            ]))
        elif kind == 4:
            fd, fa, fb = 10 + rng.randrange(3), 10 + rng.randrange(3), 10 + rng.randrange(3)
            dd, da, db = 13 + rng.randrange(3), 13 + rng.randrange(3), 13 + rng.randrange(3)
            b0.extend(bytes([0x20, fa, 0x20, fb, rng.choice(f32_ops), 0x21, fd]))
            b0.extend(bytes([0x20, da, 0x20, db, rng.choice(f64_ops), 0x21, dd]))
            s0, s1 = rng.randrange(10), rng.randrange(10)
            b0.extend(bytes([0x20, s0, 0x20, s1, 0x20, s0, 0xA7, 0x41, 1, 0x71, 0x1B, 0x21, s0]))
        elif kind == 5:
            a, b, c = rng.randrange(10), rng.randrange(10), rng.randrange(10)
            b0.extend(bytes([0x20, a, 0x20, b, 0x20, c, 0x10, 1, 0x21, a]))
        elif kind == 6:
            a, b = rng.randrange(10), rng.randrange(10)
            b0.extend(i32_const(rng.randrange(4, 10)) + bytes([0x20, a, 0x20, b, 0x10, 2, 0x21, a]))
        else:
            sub = rng.randrange(14)
            if sub == 0:
                a = rng.randrange(10)
                b0.extend(bytes([0x20, a, 0x42, 0, 0x7F, 0x21, a]))
            elif sub == 1:
                b0.extend(f32_const(0.0) + f32_const(0.0) + b"\x95\x21\x0c")
                b0.extend(f64_const(-1.0) + b"\x9f\x21\x0f")
            else:
                a = rng.randrange(10)
                b0.extend(bytes([0x20, a]) + i64_const(rng.randrange(1, 20)) + bytes([0x7F, 0x21, a]))

    b0.extend(i64_const(0x123456789ABCDEF0) + b"\x24\x00")
    for i in range(10):
        b0.extend(bytes([0x23, 0, 0x42, 31, 0x7E, 0x20, i, 0x85, 0x24, 0]))
    b0.extend(bytes([0x20, 10, 0x20, 11, 0x92, 0x20, 12, 0x92, 0x24, 1]))
    b0.extend(bytes([0x20, 13, 0x20, 14, 0xA0, 0x20, 15, 0xA0, 0x24, 2]))
    b0.extend(bytes([0x23, 0, 0x23, 1, 0x23, 2]))

    b1 = bytes([0x20, 0, 0x42, 33, 0x7E, 0x20, 1, 0x42, 7, 0x89, 0x85, 0x20, 2, 0x7C])
    b2 = bytes([
        0x20, 0, 0x41, 0, 0x4C, 0x04, 0x40, 0x20, 1, 0x0F, 0x0B,
        0x20, 0, 0x41, 1, 0x6B,
        0x20, 1, 0x42, 31, 0x7E, 0x20, 2, 0x7C,
        0x20, 2, 0x20, 0, 0xAC, 0x85,
        0x20, 0, 0x41, 1, 0x71, 0x13, 2, 0,
    ])
    b3 = bytes([
        0x20, 0, 0x41, 0, 0x4C, 0x04, 0x40, 0x20, 1, 0x20, 2, 0x85, 0x0F, 0x0B,
        0x20, 0, 0x41, 1, 0x6B,
        0x20, 1, 0x20, 2, 0x7C, 0x42, 7, 0x7C,
        0x20, 2, 0x42, 3, 0x7E, 0x12, 2,
    ])
    code = (
        bytes([4])
        + func_body([(10, b"\x7e"), (3, b"\x7d"), (3, b"\x7c"), (2, b"\x7f")], bytes(b0))
        + func_body([], b1)
        + func_body([], b2)
        + func_body([], b3)
    )
    return wasm_mod([
        section(1, types),
        section(3, funcs),
        section(4, tables),
        section(6, globs),
        section(7, exps),
        section(9, elems),
        section(10, code),
    ])


def gen_multi_memory_module(rng: random.Random) -> bytes:
    types = bytes([1, 0x60, 0, 1, 0x7E])
    funcs = bytes([1, 0])
    mems = (
        bytes([4, 0x01, 1, 3, 0x05, 1, 3, 0x09])
        + uleb(1024) + uleb(4096) + uleb(0)
        + bytes([0x0D])
        + uleb(1024) + uleb(4096) + uleb(0)
    )
    globs = bytes([1, 0x7E, 1, 0x42, 0, 0x0B])
    exps = (
        bytes([6])
        + export_entry("run", 0, 0)
        + export_entry("m0", 2, 0)
        + export_entry("m1", 2, 1)
        + export_entry("m2", 2, 2)
        + export_entry("m3", 2, 3)
        + export_entry("g_out", 3, 0)
    )
    datacount = bytes([1])
    data_sec = bytes([1, 0x01]) + uleb(64) + bytes(rng.randrange(256) for _ in range(64))

    b0 = bytearray()
    dropped = False
    for _ in range(rng.randrange(12, 22)):
        m = rng.randrange(4)
        is64 = m in (1, 3)
        push_a = i64_const if is64 else i32_const
        max_safe = 900 if m >= 2 else 4000
        kind = rng.randrange(7)
        if kind == 0:
            base = rng.randrange(max_safe)
            off = rng.randrange(32)
            val = rng.randrange(-(1 << 63), 1 << 63)
            b0.extend(push_a(base) + i64_const(val) + b"\x37" + memarg(m, 0, off))
            b0.extend(push_a(base) + b"\x29" + memarg(m, 0, off) + mix_i64(0))
        elif kind == 1:
            base = rng.randrange(max_safe)
            off = rng.randrange(16)
            b0.extend(push_a(base) + i32_const(rng.randrange(-32768, 32768)) + b"\x3b" + memarg(m, 0, off))
            b0.extend(push_a(base) + bytes([rng.choice((0x2C, 0x2D, 0x2E, 0x2F))]) + memarg(m, 0, off) + b"\xac" + mix_i64(0))
        elif kind == 2:
            b0.extend(push_a(rng.randrange(512)) + i32_const(rng.randrange(256)) + push_a(rng.randrange(1, 49)) + b"\xfc\x0b" + uleb(m))
        elif kind == 3:
            dm, sm = rng.randrange(4), rng.randrange(4)
            d64, s64 = dm in (1, 3), sm in (1, 3)
            b0.extend((i64_const if d64 else i32_const)(rng.randrange(400)))
            b0.extend((i64_const if s64 else i32_const)(rng.randrange(400)))
            b0.extend((i64_const if (d64 and s64) else i32_const)(rng.randrange(1, 41)))
            b0.extend(b"\xfc\x0a" + uleb(dm) + uleb(sm))
        elif kind == 4 and not dropped:
            b0.extend(push_a(rng.randrange(400)) + i32_const(rng.randrange(32)) + i32_const(rng.randrange(1, 25)) + b"\xfc\x08\x00" + uleb(m))
            if rng.randrange(8) == 0:
                b0.extend(b"\xfc\x09\x00")
                dropped = True
        elif kind == 5:
            delta = 64 if m >= 2 else 1
            b0.extend(push_a(delta) + b"\x40" + uleb(m) + (b"" if is64 else b"\xac") + mix_i64(0))
            b0.extend(b"\x3f" + uleb(m) + (b"" if is64 else b"\xad") + mix_i64(0))
        elif rng.randrange(12) == 0:
            oob = 8192 if m >= 2 else 4 * 65536
            b0.extend(push_a(oob) + b"\x28" + memarg(m, 0) + b"\xad" + mix_i64(0))

    b0.extend(mem_checksum(0, False, 1024, 1, 0))
    b0.extend(mem_checksum(1, True, 1024, 2, 0))
    b0.extend(mem_checksum(2, False, 1024, 1, 0))
    b0.extend(mem_checksum(3, True, 1024, 2, 0))
    b0.extend(b"\x20\x00\x24\x00\x20\x00")

    code = bytes([1]) + func_body([(1, b"\x7e"), (1, b"\x7f"), (1, b"\x7e")], bytes(b0))
    return wasm_mod([
        section(1, types),
        section(3, funcs),
        section(5, mems),
        section(6, globs),
        section(7, exps),
        section(12, datacount),
        section(10, code),
        section(11, data_sec),
    ])


def gen_simd_module(rng: random.Random) -> bytes:
    types = bytes([1, 0x60, 0, 1, 0x7E])
    funcs = bytes([1, 0])
    mems = bytes([1, 0x01, 1, 2])
    globs = bytes([1, 0x7E, 1, 0x42, 0, 0x0B])
    exps = (
        bytes([3])
        + export_entry("run", 0, 0)
        + export_entry("m0", 2, 0)
        + export_entry("g_out", 3, 0)
    )
    b0 = bytearray()
    for loc in (2, 3):
        b0.extend(simd_op(0x0C) + bytes(rng.randrange(256) for _ in range(16)) + bytes([0x21, loc]))
    b0.extend(simd_op(0x0C) + b"".join(struct.pack("<f", _dyadic(rng)) for _ in range(4)) + b"\x21\x04")
    b0.extend(simd_op(0x0C) + b"".join(struct.pack("<d", _dyadic(rng)) for _ in range(2)) + b"\x21\x05")

    int_binops = (
        0x4E, 0x50, 0x51, 0x6E, 0x6F, 0x70, 0x71, 0x72, 0x73, 0x76, 0x77, 0x78, 0x79, 0x7B,
        0x8E, 0x8F, 0x90, 0x91, 0x92, 0x93, 0x95, 0x99, 0x9C, 0x9D, 0x9E, 0x9F,
        0xAE, 0xB1, 0xB5, 0xBA, 0xBC, 0xBD, 0xBE, 0xBF, 0xCE, 0xD1, 0xD5,
    )
    for _ in range(rng.randrange(12, 22)):
        kind = rng.randrange(7)
        if kind == 0:
            dst, a, b = 2 + rng.randrange(2), 2 + rng.randrange(2), 2 + rng.randrange(2)
            b0.extend(bytes([0x20, a, 0x20, b]) + simd_op(rng.choice(int_binops)) + bytes([0x21, dst]))
        elif kind == 1:
            if rng.randrange(2) == 0:
                b0.extend(b"\x20\x02\x20\x03" + simd_op(0x0D) + bytes(rng.randrange(32) for _ in range(16)) + b"\x21\x02")
            else:
                b0.extend(b"\x20\x02\x20\x03" + simd_op(0x0E) + b"\x21\x03")
        elif kind == 2:
            lane = rng.randrange(4)
            b0.extend(i32_const(_small(rng)) + simd_op(0x11) + i32_const(_small(rng)) + simd_op(0x1C) + bytes([lane]))
            b0.extend(b"\x20\x02" + simd_op(0x51) + b"\x22\x02" + simd_op(0x1B) + bytes([lane, 0xAC]) + mix_i64(0))
        elif kind == 3:
            op = rng.choice((0x52, 0x109, 0x10B))
            mask = b"".join(struct.pack("<I", 0 if rng.randrange(2) == 0 else 0xFFFFFFFF) for _ in range(4))
            b0.extend(b"\x20\x02\x20\x03" + simd_op(0x0C) + mask + simd_op(op) + b"\x21\x02")
        elif kind == 4:
            is64 = rng.randrange(2) == 1
            op = (0x107 if rng.randrange(2) == 0 else 0x108) if is64 else (0x105 if rng.randrange(2) == 0 else 0x106)
            for _ in range(3):
                if is64:
                    b0.extend(simd_op(0x0C) + b"".join(struct.pack("<d", _dyadic(rng)) for _ in range(2)))
                else:
                    b0.extend(simd_op(0x0C) + b"".join(struct.pack("<f", _dyadic(rng)) for _ in range(4)))
            b0.extend(simd_op(op) + bytes([0x22, 5 if is64 else 4]) + simd_op(0x1D) + b"\x00" + mix_i64(0))
        elif kind == 5:
            if rng.randrange(2) == 0:
                is64 = rng.randrange(2) == 1
                op = (0x10F if rng.randrange(2) == 0 else 0x110) if is64 else (0x10D if rng.randrange(2) == 0 else 0x10E)
                for side in (0, 1):
                    if is64:
                        b0.extend(simd_op(0x0C) + b"".join(struct.pack("<d", rng.randrange(1, 30) + side * 0.5) for _ in range(2)))
                    else:
                        b0.extend(simd_op(0x0C) + b"".join(struct.pack("<f", rng.randrange(1, 30) + side * 0.5) for _ in range(4)))
                b0.extend(simd_op(op) + simd_op(0x1D) + b"\x00" + mix_i64(0))
            else:
                b0.extend(b"\x20\x02" + simd_op(0x0C) + bytes(rng.randrange(128) for _ in range(16)) + b"\x20\x03" + simd_op(0x113) + b"\x21\x03")
        else:
            off = rng.randrange(128) * 16
            b0.extend(i32_const(off) + b"\x20\x02" + simd_op(0x0B) + memarg(0, 0))
            b0.extend(i32_const(off) + simd_op(rng.choice((0x00, 0x01, 0x04, 0x09, 0x5C, 0x5D))) + memarg(0, 0) + b"\x21\x03")
            b0.extend(i32_const(off + 4) + b"\x20\x02" + simd_op(0x56) + memarg(0, 0) + bytes([rng.randrange(4), 0x21, 2]))
        b0.extend(b"\x20\x02" + simd_op(0x1D) + b"\x00" + mix_i64(0))
        b0.extend(b"\x20\x02" + simd_op(0x1D) + b"\x01" + mix_i64(0))

    b0.extend(mem_checksum(0, False, 2048, 1, 0))
    b0.extend(b"\x20\x00\x24\x00\x20\x00")
    code = bytes([1]) + func_body([(1, b"\x7e"), (1, b"\x7f"), (4, b"\x7b")], bytes(b0))
    return wasm_mod([
        section(1, types),
        section(3, funcs),
        section(5, mems),
        section(6, globs),
        section(7, exps),
        section(10, code),
    ])


def gen_gc_descriptors_module(rng: random.Random) -> bytes:
    types = bytes([
        2,
        0x4E, 6,
        0x50, 0, 0x5F, 4, 0x7F, 1, 0x7E, 1, 0x78, 1, 0x77, 1,
        0x50, 1, 0, 0x5F, 5, 0x7F, 1, 0x7E, 1, 0x78, 1, 0x77, 1, 0x6E, 1,
        0x5E, 0x78, 1,
        0x5E, 0x77, 1,
        0x50, 0, 0x4D, 5, 0x5F, 2, 0x7F, 1, 0x63, 0, 1,
        0x50, 0, 0x4C, 4, 0x5F, 1, 0x7E, 0,
        0x60, 0, 1, 0x7E,
    ])
    funcs = bytes([1, 6])
    globs = bytes([1, 0x7E, 1, 0x42, 0, 0x0B])
    exps = bytes([2]) + export_entry("run", 0, 0) + export_entry("g_out", 3, 0)
    datacount = bytes([1])
    data_sec = bytes([1, 0x01, 32]) + bytes(rng.randrange(256) for _ in range(32))

    b0 = bytearray()
    b0.extend(i64_const(rng.randrange(-(1 << 50), 1 << 50)) + gc_op(0x00) + b"\x05\x21\x05")
    b0.extend(i64_const(rng.randrange(-(1 << 50), 1 << 50)) + gc_op(0x00) + b"\x05\x21\x06")
    b0.extend(
        i32_const(_small(rng))
        + i64_const(rng.randrange(-(1 << 63), 1 << 63))
        + i32_const(rng.randrange(-128, 128))
        + i32_const(rng.randrange(-32768, 32768))
        + i32_const(_small(rng))
        + gc_op(0x1C)
        + gc_op(0x00)
        + b"\x01\x21\x02"
    )
    b0.extend(i32_const(_small(rng)) + b"\x20\x02\x20\x05\xd4" + gc_op(0x20) + b"\x04\x21\x07")
    b0.extend(i32_const(0) + i32_const(16) + gc_op(0x09) + b"\x02\x00\x21\x03")
    b0.extend(i32_const(rng.randrange(-20000, 20000)) + i32_const(12) + gc_op(0x06) + b"\x03\x21\x04")

    for _ in range(rng.randrange(8, 16)):
        kind = rng.randrange(6)
        if kind == 0:
            b0.extend(b"\x20\x02" + i32_const(rng.randrange(-200, 200)) + gc_op(0x05) + b"\x00\x02")
            b0.extend(b"\x20\x02" + gc_op(rng.choice((0x03, 0x04))) + b"\x00\x02\xac" + mix_i64(0))
            b0.extend(b"\x20\x02" + gc_op(rng.choice((0x03, 0x04))) + b"\x00\x03\xac" + mix_i64(0))
            b0.extend(b"\x20\x02" + gc_op(0x17) + b"\x01" + gc_op(0x02) + b"\x01\x04" + gc_op(0x17) + b"\x6c" + gc_op(rng.choice((0x1D, 0x1E))) + b"\xac" + mix_i64(0))
        elif kind == 1:
            b0.extend(b"\x20\x03" + i32_const(rng.randrange(6)) + i32_const(rng.randrange(-128, 128)) + i32_const(rng.randrange(1, 6)) + gc_op(0x10) + b"\x02")
            b0.extend(b"\x20\x03" + i32_const(2) + b"\x20\x03" + i32_const(0) + i32_const(8) + gc_op(0x11) + b"\x02\x02")
            b0.extend(b"\x20\x03" + i32_const(rng.randrange(16)) + gc_op(rng.choice((0x0C, 0x0D))) + b"\x02\xac" + mix_i64(0))
            b0.extend(b"\x20\x04" + i32_const(rng.randrange(12)) + gc_op(rng.choice((0x0C, 0x0D))) + b"\x03\xac" + mix_i64(0))
        elif kind == 2:
            d_loc = 5 if rng.randrange(2) == 0 else 6
            b0.extend(bytes([0x02, 0x64, 4, 0x20, 7, 0x20, d_loc]) + gc_op(0x25) + bytes([1, 0, 0x6E, 4, 0x1A, 0x20, 7, 0xD4, 0x0B]))
            b0.extend(gc_op(0x02) + b"\x04\x00\xac" + mix_i64(0))
        elif kind == 3:
            b0.extend(b"\x20\x07" + gc_op(0x22) + b"\x04" + gc_op(0x02) + b"\x05\x00" + mix_i64(0))
            d_loc = 6 if rng.randrange(16) == 0 else 5
            b0.extend(bytes([0x20, 7, 0x20, d_loc]) + gc_op(0x23) + b"\x04" + gc_op(0x02) + b"\x04\x00\xac" + mix_i64(0))
        elif kind == 4:
            b0.extend(i32_const(2000) + b"\x21\x01\x03\x40\x20\x01\x42\x07\x20\x01\x20\x01\x20\x02" + gc_op(0x00) + b"\x01\x21\x08")
            b0.extend(i32_const(40) + gc_op(0x07) + b"\x02\x1a\x20\x01\x41\x01\x6b\x22\x01\x0d\x00\x0b")
        else:
            b0.extend(i32_const(_small(rng)) + b"\x20\x02\x20\x05\xd4" + gc_op(0x20) + b"\x04\x22\x07" + gc_op(0x02) + b"\x04\x01" + gc_op(0x02) + b"\x00\x01" + mix_i64(0))

    b0.extend(b"\x20\x07" + gc_op(0x22) + b"\x04" + gc_op(0x02) + b"\x05\x00" + mix_i64(0))
    b0.extend(b"\x20\x00\x24\x00\x20\x00")

    locals_spec = [
        (1, b"\x7e"),
        (1, b"\x7f"),
        (1, b"\x63\x00"),
        (1, b"\x63\x02"),
        (1, b"\x63\x03"),
        (2, b"\x63\x62\x05"),
        (1, b"\x63\x04"),
        (1, b"\x6e"),
    ]
    code = bytes([1]) + func_body(locals_spec, bytes(b0))
    return wasm_mod([
        section(1, types),
        section(3, funcs),
        section(6, globs),
        section(7, exps),
        section(12, datacount),
        section(10, code),
        section(11, data_sec),
    ])


def gen_exceptions_module(rng: random.Random) -> bytes:
    types = bytes([
        6,
        0x5F, 2, 0x7F, 1, 0x7E, 1,
        0x60, 0, 1, 0x7E,
        0x60, 1, 0x7F, 0,
        0x60, 3, 0x7F, 0x7E, 0x63, 0, 0,
        0x60, 0, 2, 0x7F, 0x69,
        0x60, 0, 4, 0x7F, 0x7E, 0x63, 0, 0x69,
    ])
    funcs = bytes([3, 1, 3, 3])
    tags = bytes([2, 0x00, 2, 0x00, 3])
    globs = bytes([1, 0x7E, 1, 0x42, 0, 0x0B])
    exps = bytes([2]) + export_entry("run", 0, 0) + export_entry("g_out", 3, 0)

    b1 = (
        i32_const(120)
        + b"\x21\x03\x03\x40\x20\x03\x20\x01"
        + gc_op(0x00)
        + b"\x00\x1a\x20\x03\x41\x01\x6b\x22\x03\x0d\x00\x0b"
        + b"\x20\x00\x41\x01\x71\x45\x04\x40\x20\x00\x41\x07\x6a\x08\x00\x0b"
        + b"\x20\x00\x41\x03\x6c\x20\x01\x42\x55\x85\x20\x02\x08\x01"
    )
    b2 = bytes([0x20, 0, 0x20, 1, 0x20, 2, 0x12, 1])

    b0 = bytearray()
    b0.extend(i32_const(_small(rng)) + i64_const(rng.randrange(-(1 << 63), 1 << 63)) + gc_op(0x00) + b"\x00\x21\x02")
    for _ in range(rng.randrange(7, 15)):
        v = _small(rng)
        k = rng.randrange(-(1 << 63), 1 << 63)
        kind = rng.randrange(6)
        if kind == 0:
            b0.extend(b"\x02\x7f\x1f\x40\x01\x00\x00\x00" + i32_const(v & ~1) + i64_const(k) + b"\x20\x02\x10\x02\x0b\x00\x0b\xac" + mix_i64(0))
        elif kind == 1:
            b0.extend(b"\x02\x7f\x1f\x40\x01\x00\x00\x00\x02\x04\x1f\x40\x01\x01\x00\x00")
            b0.extend(i32_const(v & ~1) + i64_const(k) + b"\x20\x02\x10\x02\x0b\x00\x0b\x21\x01\xac" + mix_i64(0))
            b0.extend(b"\x20\x01\x0a\x0b\x00\x0b\xac" + mix_i64(0))
        elif kind == 2:
            b0.extend(b"\x02\x69\x1f\x40\x01\x03\x00\x02\x05\x1f\x40\x01\x01\x01\x00")
            b0.extend(i32_const(v | 1) + i64_const(k) + b"\x20\x02\x10\x01\x0b\x00\x0b\x21\x01\x21\x03" + mix_i64(0) + b"\xac" + mix_i64(0))
            b0.extend(b"\x20\x03" + gc_op(0x02) + b"\x00\x01" + mix_i64(0) + b"\x20\x01\x0a\x0b\x00\x0b\x1a")
        elif kind == 3:
            b0.extend(b"\x02\x40\x1f\x40\x01\x02\x00" + i32_const(v | 1) + i64_const(k) + b"\x20\x02\x10\x02\x0b\x0b")
            b0.extend(b"\x20\x02" + gc_op(0x02) + b"\x00\x00\xac" + mix_i64(0))
        elif kind == 4:
            b0.extend(b"\x20\x02" + i32_const(v) + gc_op(0x05) + b"\x00\x00")
        else:
            sub = rng.randrange(12)
            if sub == 0:
                b0.extend(b"\x02\x40\x1f\x40\x01\x02\x00\x41\x01\x41\x00\x6d\x1a\x0b\x0b")
            elif sub == 1:
                b0.extend(i32_const(v) + b"\x08\x00")
            else:
                b0.extend(i64_const(k) + mix_i64(0))

    b0.extend(b"\x20\x02" + gc_op(0x02) + b"\x00\x01" + mix_i64(0) + b"\x20\x00\x24\x00\x20\x00")
    code = (
        bytes([3])
        + func_body([(1, b"\x7e"), (1, b"\x69"), (2, b"\x63\x00")], bytes(b0))
        + func_body([(1, b"\x7f")], b1)
        + func_body([], b2)
    )
    return wasm_mod([
        section(1, types),
        section(3, funcs),
        section(13, tags),
        section(6, globs),
        section(7, exps),
        section(10, code),
    ])


def gen_atomics_module(rng: random.Random) -> bytes:
    types = bytes([1, 0x60, 0, 1, 0x7E])
    funcs = bytes([1, 0])
    mems = bytes([3, 0x03, 1, 2, 0x01, 1, 2, 0x07, 1, 2])
    globs = bytes([1, 0x7E, 1, 0x42, 0, 0x0B])
    exps = (
        bytes([5])
        + export_entry("run", 0, 0)
        + export_entry("m0", 2, 0)
        + export_entry("m1", 2, 1)
        + export_entry("m2", 2, 2)
        + export_entry("g_out", 3, 0)
    )
    lane_meta = (
        (2, 4, False),
        (3, 8, True),
        (0, 1, False),
        (1, 2, False),
        (0, 1, True),
        (1, 2, True),
        (2, 4, True),
    )
    b0 = bytearray()
    for _ in range(rng.randrange(12, 22)):
        m = rng.randrange(3)
        is64 = m == 2
        push_a = i64_const if is64 else i32_const
        kind = rng.randrange(5)
        if kind in (0, 1):
            lane = rng.randrange(7)
            align, width, wide = lane_meta[lane]
            misalign = 1 if (rng.randrange(24) == 0 and width > 1) else 0
            addr = rng.randrange(128) * 8 + misalign
            group = rng.randrange(9)
            b0.extend(push_a(addr))
            if group >= 1:
                b0.extend(i64_const(rng.randrange(-(1 << 63), 1 << 63)) if wide else i32_const(rng.randrange(-(1 << 31), 1 << 31)))
            if group == 8:
                b0.extend(i64_const(rng.randrange(-(1 << 63), 1 << 63)) if wide else i32_const(rng.randrange(-(1 << 31), 1 << 31)))
            b0.extend(atomic_op(0x10 + group * 7 + lane) + memarg(m, align))
            if group != 1:
                b0.extend((b"" if wide else b"\xad") + mix_i64(0))
        elif kind == 2:
            b0.extend(atomic_op(0x03) + b"\x00")
        elif kind == 3:
            b0.extend(push_a(rng.randrange(64) * 4) + i32_const(1) + atomic_op(0x00) + memarg(m, 2) + b"\xad" + mix_i64(0))
        elif m != 1 or rng.randrange(10) == 0:
            is_w64 = rng.randrange(2) == 1
            b0.extend(push_a(rng.randrange(64) * 8))
            b0.extend((i64_const if is_w64 else i32_const)(_small(rng)))
            b0.extend(i64_const(0) + atomic_op(0x02 if is_w64 else 0x01) + memarg(m, 3 if is_w64 else 2) + b"\xad" + mix_i64(0))

    b0.extend(mem_checksum(0, False, 1024, 1, 0))
    b0.extend(mem_checksum(1, False, 1024, 1, 0))
    b0.extend(mem_checksum(2, True, 1024, 2, 0))
    b0.extend(b"\x20\x00\x24\x00\x20\x00")
    code = bytes([1]) + func_body([(1, b"\x7e"), (1, b"\x7f"), (1, b"\x7e")], bytes(b0))
    return wasm_mod([
        section(1, types),
        section(3, funcs),
        section(5, mems),
        section(6, globs),
        section(7, exps),
        section(10, code),
    ])


def gen_indirect_cont_module(rng: random.Random) -> bytes:
    types = bytes([
        14,
        0x5F, 2, 0x7F, 1, 0x7E, 1,
        0x60, 2, 0x7E, 0x64, 0, 1, 0x7E,
        0x60, 2, 0x7F, 0x64, 0, 1, 0x7E,
        0x60, 1, 0x64, 0, 1, 0x7E,
        0x5D, 2,
        0x5D, 3,
        0x60, 2, 0x7E, 0x64, 0, 1, 0x64, 0,
        0x60, 1, 0x7F, 0,
        0x60, 0, 1, 0x7E,
        0x60, 0, 3, 0x7E, 0x64, 0, 0x64, 5,
        0x5D, 8,
        0x60, 3, 0x7E, 0x64, 0, 0x64, 10, 1, 0x7E,
        0x5D, 11,
        0x60, 0, 1, 0x7E,
    ])
    funcs = bytes([8, 1, 1, 1, 1, 2, 8, 11, 8])
    tables = bytes([2, 0x70, 0x01, 4, 8, 0x70, 0x05, 4, 8])
    tags = bytes([3, 0x00, 6, 0x00, 7, 0x00, 13])
    globs = bytes([2, 0x7E, 1, 0x42, 0, 0x0B, 0x63, 0, 1, 0xD0, 0, 0x0B])
    exps = bytes([2]) + export_entry("run", 0, 7) + export_entry("g_out", 3, 0)
    elems = bytes([
        3,
        0x00, 0x41, 0, 0x0B, 4, 0, 1, 2, 3,
        0x02, 1, 0x42, 0, 0x0B, 0x00, 4, 3, 2, 1, 0,
        0x03, 0x00, 3, 4, 5, 6,
    ])

    k0, k1, k2, k3 = (_small(rng) for _ in range(4))
    f0 = b"\x20\x00" + i64_const(k0 | 1) + b"\x7c\x20\x01" + gc_op(0x02) + b"\x00\x01\x7c"
    f1 = b"\x20\x00" + i64_const(k1 | 3) + b"\x7e\x20\x01" + gc_op(0x02) + b"\x00\x00\xac\x85"
    f2 = b"\x20\x00" + i64_const(k2) + b"\x7d\x20\x01" + gc_op(0x02) + b"\x00\x01\x85"
    f3 = b"\x20\x00\x42\x05\x89" + i64_const(k3) + b"\x7c\x20\x01" + gc_op(0x02) + b"\x00\x00\xac\x7c"

    f4 = (
        b"\x20\x00\x41\x11\x6a\x20\x01" + gc_op(0x02) + b"\x00\x01" + i64_const(0x1234) + b"\x85"
        + gc_op(0x00) + b"\x00\x21\x03"
        + b"\x20\x01" + gc_op(0x02) + b"\x00\x01\x20\x00\xac\x7c\x20\x01\xe2\x00\x21\x02"
        + i32_const(9000) + b"\x21\x04\x03\x40\x20\x04\x42\x09" + gc_op(0x00)
        + b"\x00\x24\x01\x20\x04\x41\x01\x6b\x22\x04\x0d\x00\x0b"
        + b"\x02\x7f\x1f\x40\x01\x00\x01\x00\x20\x02" + gc_op(0x02) + b"\x00\x01\x20\x03\xd4\xe2\x00"
        + gc_op(0x02) + b"\x00\x01\x20\x03" + gc_op(0x02) + b"\x00\x01\x7c\x0f\x0b\x00\x0b"
        + b"\xac\x20\x02" + gc_op(0x02) + b"\x00\x01\x85\x20\x03" + gc_op(0x02) + b"\x00\x01\x7c"
    )
    f5 = (
        i64_const(rng.randrange(-(1 << 50), 1 << 50))
        + i32_const(_small(rng))
        + i64_const(rng.randrange(-(1 << 50), 1 << 50))
        + gc_op(0x00) + b"\x00\xd2\x06\xe0\x0c\xe6\x0c\x02"
        + i64_const(0x7777)
    )
    f6 = (
        b"\x20\x00\x20\x01" + gc_op(0x02) + b"\x00\x01\x7c\x20\x01" + gc_op(0x02)
        + b"\x00\x00\xac\x85\x20\x02\xe3\x0a\x01\x01\x02\x7c"
    )

    iters = rng.randrange(12, 22)
    use_resume_throw = rng.randrange(2) == 1
    b7 = bytearray()
    b7.extend(i32_const(_small(rng)) + i64_const(rng.randrange(-(1 << 50), 1 << 50)) + gc_op(0x00) + b"\x00\x21\x02")
    b7.extend(b"\xd2\x00\x41\x02\xfc\x0f\x00\xac" + mix_i64(0))
    b7.extend(b"\x41\x04\xd2\x01\x41\x02\xfc\x11\x00")
    b7.extend(b"\xd2\x02\x42\x02\xfc\x0f\x01" + mix_i64(0))
    b7.extend(b"\x42\x04\xd2\x03\x42\x02\xfc\x11\x01")
    b7.extend(i32_const(iters) + b"\x21\x01\x03\x40")
    b7.extend(b"\x20\x00\x20\x02\xd4\x20\x01\x41\x05\x70\x11\x01\x00" + mix_i64(0))
    b7.extend(b"\x20\x00\x20\x02\xd4\x20\x01\x41\x05\x70\xad\x11\x01\x01" + mix_i64(0))
    b7.extend(b"\x20\x00\x20\x02\xd4\x20\x01\x41\x05\x70\xad\x25\x01" + gc_op(0x17) + b"\x01\x14\x01" + mix_i64(0))
    b7.extend(b"\x20\x01\x41\x01\x6b\x22\x01\x0d\x00\x0b")

    b7.extend(i32_const(_small(rng)) + b"\xd2\x04\xe0\x04\xe1\x04\x05\x21\x03")
    b7.extend(b"\x02\x09\x20\x02\xd4\x20\x03\xe3\x05\x01\x00\x00\x00\x1a\x00\x0b\x21\x03\x21\x02" + mix_i64(0))
    b7.extend(i32_const(_small(rng)) + i64_const(rng.randrange(-(1 << 50), 1 << 50)) + gc_op(0x00) + b"\x00\x21\x02")
    b7.extend(b"\x02\x09\x20\x02\xd4\x20\x03\xe3\x05\x01\x00\x00\x00\x1a\x00\x0b\x21\x03\x21\x02" + mix_i64(0))
    if use_resume_throw:
        b7.extend(i32_const(_small(rng)) + b"\x20\x03\xe4\x05\x01\x00")
    else:
        b7.extend(b"\x20\x02\xd4\x20\x03\xe3\x05\x00")
    b7.extend(mix_i64(0))
    b7.extend(b"\xd2\x05\xe0\x0a\xe3\x0a\x01\x01\x02" + mix_i64(0))
    b7.extend(b"\x20\x00\x24\x00\x20\x00")

    code = (
        bytes([8])
        + func_body([], f0)
        + func_body([], f1)
        + func_body([], f2)
        + func_body([], f3)
        + func_body([(2, b"\x63\x00"), (1, b"\x7f")], f4)
        + func_body([], f5)
        + func_body([], f6)
        + func_body([(1, b"\x7e"), (1, b"\x7f"), (1, b"\x63\x00"), (1, b"\x63\x05")], bytes(b7))
    )
    return wasm_mod([
        section(1, types),
        section(3, funcs),
        section(4, tables),
        section(13, tags),
        section(6, globs),
        section(7, exps),
        section(9, elems),
        section(10, code),
    ])


GENERATORS = {
    "scalar": gen_scalar_module,
    "multi_memory": gen_multi_memory_module,
    "simd": gen_simd_module,
    "gc_descriptors": gen_gc_descriptors_module,
    "exceptions": gen_exceptions_module,
    "atomics": gen_atomics_module,
    "indirect_cont": gen_indirect_cont_module,
}


def generate_module(family: str, rng: random.Random) -> bytes:
    if family not in GENERATORS:
        raise ValueError(f"unknown family: {family}")
    return GENERATORS[family](rng)


def parse_families(spec: str | None) -> tuple[str, ...]:
    if not spec or spec.strip().lower() == "all":
        return FAMILIES
    chosen: list[str] = []
    for item in spec.split(","):
        name = item.strip()
        if not name:
            continue
        if name not in GENERATORS:
            raise ValueError(f"unknown family `{name}`; valid: {', '.join(FAMILIES)}")
        if name not in chosen:
            chosen.append(name)
    if not chosen:
        raise ValueError("at least one family must be selected")
    return tuple(chosen)


LIBTEST_BATCH_ARGS = [
    "--ignored",
    "--exact",
    "aot_diff_fuzz_batch_driver",
    "--nocapture",
]


def runner_cmd_for(runner: Path) -> list[str]:
    return [str(runner), *LIBTEST_BATCH_ARGS]


def cargo_target_dir(default: Path) -> Path:
    raw = os.environ.get("CARGO_TARGET_DIR")
    if not raw:
        return default
    path = Path(raw)
    return path if path.is_absolute() else (ROOT / path)


def default_tier_runner_path() -> Path:
    env_path = os.environ.get("WTIME_TIER_RUNNER")
    if env_path:
        cand = Path(env_path)
        if cand.is_file():
            return cand
    suffix = ".exe" if sys.platform == "win32" else ""
    target_dir = cargo_target_dir(ROOT / "target")
    for profile in ("debug", "release"):
        cand = target_dir / profile / "examples" / f"tier_runner{suffix}"
        if cand.is_file():
            return cand
    return target_dir / "debug" / "examples" / f"tier_runner{suffix}"


def build_tier_runner() -> Path:
    proc = subprocess.run(
        [
            "cargo",
            "build",
            "--locked",
            "-p",
            "wtime-runtime",
            "--example",
            "tier_runner",
            "--features",
            "register-executor",
            "--message-format=json",
        ],
        cwd=ROOT,
        capture_output=True,
        text=True,
        check=True,
    )
    for line in proc.stdout.splitlines():
        try:
            msg = json.loads(line)
        except ValueError:
            continue
        if (
            msg.get("reason") == "compiler-artifact"
            and msg.get("target", {}).get("name") == "tier_runner"
            and msg.get("executable")
        ):
            return Path(msg["executable"])
    found = default_tier_runner_path()
    if found.is_file():
        return found
    raise RuntimeError("failed to locate compiled tier_runner executable")


def find_built_aot_test_binary() -> Path | None:
    deps_dir = cargo_target_dir(ROOT / "tools" / "wtime-aot" / "host" / "target") / "debug" / "deps"
    if not deps_dir.is_dir():
        return None
    suffix = ".exe" if sys.platform == "win32" else ""
    candidates = [
        p
        for p in deps_dir.glob(f"aot_diff_fuzz-*{suffix}")
        if p.is_file() and not p.name.endswith(".d") and os.access(p, os.X_OK)
    ]
    if not candidates:
        return None
    return max(candidates, key=lambda p: p.stat().st_mtime)


def build_aot_test_binary() -> Path:
    proc = subprocess.run(
        [
            "cargo",
            "test",
            "--locked",
            "--manifest-path",
            str(HOST_MANIFEST),
            "--test",
            "aot_diff_fuzz",
            "--no-run",
            "--message-format=json",
        ],
        cwd=ROOT,
        capture_output=True,
        text=True,
        check=True,
    )
    for line in proc.stdout.splitlines():
        try:
            msg = json.loads(line)
        except ValueError:
            continue
        if (
            msg.get("reason") == "compiler-artifact"
            and msg.get("target", {}).get("name") == "aot_diff_fuzz"
            and msg.get("executable")
        ):
            return Path(msg["executable"])
    found = find_built_aot_test_binary()
    if found is None:
        raise RuntimeError("failed to locate compiled aot_diff_fuzz test binary")
    return found


def save_mismatch(directory: Path, data: bytes, metadata: dict) -> dict:
    directory.mkdir(parents=True, exist_ok=True)
    digest = hashlib.sha256(data).hexdigest()
    wasm_path = directory / f"{digest}.wasm"
    wasm_path.write_bytes(data)
    record = {**metadata, "sha256": digest, "bytes": len(data), "wasm": str(wasm_path)}
    wasm_path.with_suffix(".json").write_text(json.dumps(record, indent=2) + "\n")
    return record


def _run_batch_with_status(
    runner_cmd: list[str],
    jobs: list[tuple[str, Path, bool]],
    timeout: float = 60.0,
    tier_runner: Path | None = None,
) -> tuple[list[dict], dict | None]:
    with tempfile.TemporaryDirectory(prefix="wtime-fuzz-aot-io-") as io_tmp:
        io_dir = Path(io_tmp)
        batch_path = io_dir / "batch.tsv"
        out_path = io_dir / "out.jsonl"
        batch_path.write_text(
            "".join(f"{family}\t{path}\t{1 if inc_gc else 0}\n" for family, path, inc_gc in jobs)
        )
        env = os.environ.copy()
        env["WTIME_AOT_FUZZ_BATCH"] = str(batch_path)
        env["WTIME_AOT_FUZZ_JSON_OUT"] = str(out_path)
        if tier_runner is not None:
            env["WTIME_TIER_RUNNER"] = str(tier_runner)
        try:
            proc = subprocess.run(
                runner_cmd,
                env=env,
                capture_output=True,
                text=True,
                timeout=timeout,
            )
        except subprocess.TimeoutExpired:
            return ([{"status": "timeout"} for _ in jobs], None)

        if out_path.is_file():
            raw_out = out_path.read_text()
        elif proc.returncode == 0:
            raw_out = proc.stdout
        else:
            raw_out = ""
        lines = [ln for ln in raw_out.splitlines() if ln.strip()]
        parsed: list[dict] = []
        for ln in lines[: len(jobs)]:
            try:
                obj = json.loads(ln)
                if not isinstance(obj, dict) or "status" not in obj:
                    raise ValueError("missing status")
                parsed.append(obj)
            except (ValueError, TypeError):
                parsed.append({"status": "protocol-error", "raw": ln[:500]})

        batch_error: dict | None = None
        if proc.returncode != 0:
            if proc.returncode < 0:
                batch_error = {
                    "status": "signal",
                    "signal": -proc.returncode,
                    "returncode": proc.returncode,
                    "completed_rows": len(parsed),
                    "expected_rows": len(jobs),
                    "stderr": proc.stderr[-2000:],
                }
            else:
                batch_error = {
                    "status": "exit-error",
                    "returncode": proc.returncode,
                    "completed_rows": len(parsed),
                    "expected_rows": len(jobs),
                    "stderr": proc.stderr[-2000:],
                }
        elif len(lines) != len(jobs):
            batch_error = {
                "status": "protocol-error",
                "returncode": proc.returncode,
                "expected_lines": len(jobs),
                "got_lines": len(lines),
                "stderr": proc.stderr[-2000:],
            }
        return (parsed, batch_error)


def run_batch(
    runner_cmd: list[str],
    jobs: list[tuple[str, Path, bool]],
    timeout: float = 60.0,
    tier_runner: Path | None = None,
) -> list[dict]:
    parsed, batch_error = _run_batch_with_status(
        runner_cmd, jobs, timeout=timeout, tier_runner=tier_runner
    )
    if batch_error is None:
        return parsed
    if len(parsed) < len(jobs):
        return parsed + [batch_error] * (len(jobs) - len(parsed))
    return parsed + [batch_error]


def fuzz(
    seed: int,
    rounds: int,
    runner_cmd: list[str],
    out_dir: Path | None = None,
    families: tuple[str, ...] = FAMILIES,
    timeout: float = 60.0,
    tier_runner: Path | None = None,
) -> dict:
    rng = random.Random(seed)
    report: dict = {
        "seed": seed,
        "rounds": rounds,
        "families": list(families),
        "cases": 0,
        "ok": 0,
        "mismatches": 0,
        "compile_errors": 0,
        "protocol_errors": 0,
        "failures": [],
    }
    with tempfile.TemporaryDirectory(prefix="wtime-fuzz-aot-") as tmp:
        tmp_dir = Path(tmp)
        jobs: list[tuple[str, Path, bool]] = []
        meta: list[tuple[int, str, bytes]] = []
        idx = 0
        for r in range(rounds):
            for family in families:
                data = generate_module(family, rng)
                wasm_path = tmp_dir / f"case_{idx:05d}_{family}.wasm"
                wasm_path.write_bytes(data)
                idx += 1
                jobs.append((family, wasm_path, family in GC_STRESS_FAMILIES))
                meta.append((r, family, data))
        parsed, batch_error = _run_batch_with_status(
            runner_cmd, jobs, timeout=timeout, tier_runner=tier_runner
        )
        for (r, family, data), res in zip(meta, parsed):
            report["cases"] += 1
            status = res.get("status")
            if status == "ok":
                report["ok"] += 1
            elif status == "compile-error":
                report["compile_errors"] += 1
                rec = {"round": r, "family": family, "result": res}
                if out_dir is not None:
                    rec = save_mismatch(out_dir, data, rec)
                report["failures"].append(rec)
            elif status == "mismatch":
                report["mismatches"] += 1
                rec = {"round": r, "family": family, "result": res}
                if out_dir is not None:
                    rec = save_mismatch(out_dir, data, rec)
                report["failures"].append(rec)
            else:
                report["protocol_errors"] += 1
                rec = {"round": r, "family": family, "result": res}
                if out_dir is not None:
                    rec = save_mismatch(out_dir, data, rec)
                report["failures"].append(rec)

        if len(parsed) < len(jobs):
            err_entry = batch_error or {
                "status": "protocol-error",
                "expected_lines": len(jobs),
                "got_lines": len(parsed),
            }
            for r, family, data in meta[len(parsed) :]:
                report["cases"] += 1
                report["protocol_errors"] += 1
                rec = {"round": r, "family": family, "result": err_entry}
                if out_dir is not None:
                    rec = save_mismatch(out_dir, data, rec)
                report["failures"].append(rec)
        elif batch_error is not None:
            report["protocol_errors"] += 1
            report["failures"].append({"error": batch_error})
    return report


def default_runner_cmd(force_build: bool = False) -> tuple[list[str], Path]:
    env_tier = os.environ.get("WTIME_TIER_RUNNER")
    if not force_build and env_tier and Path(env_tier).is_file():
        tier_runner = Path(env_tier)
    else:
        tier_runner = build_tier_runner()
    aot_bin = None if force_build else find_built_aot_test_binary()
    if aot_bin is None:
        aot_bin = build_aot_test_binary()
    return (runner_cmd_for(aot_bin), tier_runner)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--seed", type=int, default=500, help="Deterministic RNG seed")
    parser.add_argument("--rounds", type=int, default=5, help="Rounds across selected families")
    parser.add_argument(
        "--families",
        type=str,
        default="all",
        help=f"Comma-separated families ({','.join(FAMILIES)}) or 'all'",
    )
    parser.add_argument("--json", action="store_true", help="Emit structured JSON report")
    parser.add_argument("--build", action="store_true", help="Rebuild AOT harness and tier_runner")
    parser.add_argument("--runner", type=Path, default=None, help="Override path to aot_diff_fuzz binary")
    parser.add_argument("--out-dir", type=Path, default=None, help="Directory for saved mismatch repros")
    parser.add_argument("--timeout", type=float, default=60.0, help="Batch subprocess timeout in seconds")
    args = parser.parse_args(argv)

    if args.rounds < 1:
        parser.error("--rounds must be >= 1")
    try:
        families = parse_families(args.families)
    except ValueError as exc:
        parser.error(str(exc))

    if args.runner is not None:
        runner_cmd = runner_cmd_for(args.runner)
        cand_tier = default_tier_runner_path()
        tier_runner = cand_tier if cand_tier.is_file() else None
    else:
        runner_cmd, tier_runner = default_runner_cmd(force_build=args.build)

    report = fuzz(
        seed=args.seed,
        rounds=args.rounds,
        runner_cmd=runner_cmd,
        out_dir=args.out_dir,
        families=families,
        timeout=args.timeout,
        tier_runner=tier_runner,
    )
    print(json.dumps(report, indent=2))
    failed = report["mismatches"] + report["compile_errors"] + report["protocol_errors"]
    return 0 if failed == 0 and report["ok"] == report["cases"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
