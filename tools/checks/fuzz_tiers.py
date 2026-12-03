#!/usr/bin/env python3
"""Deterministic seeded multi-tier differential fuzzer across Decoded, Register, and Compact.

Generates valid seeded WebAssembly binaries across six feature families:
  - scalar        (ALU, loops, br_table, calls, div-by-zero traps)
  - simd          (v128 arithmetic, bitselect, memory loads/stores/lanes)
  - multi_memory  (memory32 + memory64 loads, stores, copy, fill, grow, OOB)
  - gc_descriptors (WasmGC structs/arrays, exact/subtype casts, custom_descriptors)
  - exceptions    (try_table catch/catch_ref/catch_all/catch_all_ref, throw, throw_ref)
  - atomics       (shared & unshared memory32/memory64 RMW/cmpxchg/notify/wait/fence)

Drives `wtime-runtime`'s `tier_runner` example (compiled with `--features experimental-executors`)
to verify 100% identical outputs, exceptions, traps, messages, and backtraces across all enabled
tiers both without fuel and under tight seeded fuel caps.
"""
from __future__ import annotations

import argparse
import hashlib
import json
from pathlib import Path
import random
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[2]
FAMILIES = (
    "scalar",
    "simd",
    "multi_memory",
    "gc_descriptors",
    "exceptions",
    "atomics",
)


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


def i32_const(v: int) -> bytes:
    return b"\x41" + sleb(v)


def i64_const(v: int) -> bytes:
    return b"\x42" + sleb(v)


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
    return b"\x20" + uleb(acc_local) + i64_const(131) + b"\x7e\x7c\x21" + uleb(acc_local)


def _i32_small(rng: random.Random) -> int:
    return rng.randrange(-125, 126)


def gen_scalar_module(rng: random.Random) -> bytes:
    types = bytes([2, 0x60, 0, 1, 0x7E, 0x60, 2, 0x7F, 0x7F, 1, 0x7F])
    funcs = bytes([2, 0, 1])
    exps = bytes([1, 3]) + b"run" + bytes([0, 0])
    bh = bytes([0x20, 0, 0x20, 1, 0x6A, 0x20, 0, 0x73, 0x41, 7, 0x6C])
    b0 = bytearray()
    b0.extend(i32_const(_i32_small(rng)) + b"\x21\x01")
    b0.extend(i32_const(_i32_small(rng)) + b"\x21\x02")
    alu_ops = (0x6A, 0x6B, 0x6C, 0x71, 0x72, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78)
    for _ in range(rng.randrange(8, 20)):
        kind = rng.randrange(5)
        if kind == 0:
            b0.extend(bytes([0x20, 1, 0x20, 2, rng.choice(alu_ops), 0x21, 1]))
        elif kind == 1:
            b0.extend(bytes([0x20, 1, 0x20, 2, 0x10, 1, 0x21, 2]))
        elif kind == 2:
            b0.extend(i32_const(rng.randrange(2, 7)) + b"\x21\x03\x03\x40")
            b0.extend(b"\x20\x01\x20\x03\x6a\x21\x01\x20\x03\x41\x01\x6b\x22\x03\x0d\x00\x0b")
        elif kind == 3:
            b0.extend(b"\x02\x7f\x02\x40\x02\x40\x20\x01\x41\x03\x71\x0e\x02\x00\x01\x00")
            b0.extend(b"\x0b\x41\x0d\x0c\x01\x0b\x41\x1d\x0b\x20\x02\x73\x21\x02")
        else:
            divisor = 0 if rng.randrange(6) == 0 else rng.randrange(1, 10)
            b0.extend(b"\x20\x01" + i32_const(divisor) + b"\x6d\x21\x01")
        b0.extend(b"\x20\x01\xad" + mix_i64(0))
    b0.extend(b"\x20\x00")
    code = bytes([2]) + func_body([(1, b"\x7e"), (3, b"\x7f")], bytes(b0)) + func_body([], bh)
    return wasm_mod([section(1, types), section(3, funcs), section(7, exps), section(10, code)])


def gen_simd_module(rng: random.Random) -> bytes:
    types = bytes([1, 0x60, 0, 1, 0x7E])
    funcs = bytes([1, 0])
    mems = bytes([1, 0x00, 1])
    exps = bytes([1, 3]) + b"run" + bytes([0, 0])
    b0 = bytearray()
    for loc in (1, 2):
        b0.extend(simd_op(0x0C) + bytes(rng.randrange(256) for _ in range(16)) + bytes([0x21, loc]))
    bin_ops = (
        0x4E, 0x50, 0x51, 0x6E, 0x71, 0x8E, 0x91, 0x95, 0xAE, 0xB1, 0xB5, 0xCE, 0xD1, 0xE4, 0xE5,
        0xE6, 0xF0, 0xF1, 0xF2,
    )
    for _ in range(rng.randrange(6, 16)):
        kind = rng.randrange(4)
        if kind == 0:
            b0.extend(b"\x20\x01\x20\x02" + simd_op(rng.choice(bin_ops)) + b"\x21\x01")
        elif kind == 1:
            off = rng.randrange(128) * 16
            b0.extend(i32_const(off) + b"\x20\x01" + simd_op(0x0B) + memarg(0, 0))
            b0.extend(i32_const(off) + simd_op(rng.choice((0x00, 0x01, 0x04, 0x09, 0x5C, 0x5D))) + memarg(0, 0) + b"\x21\x02")
        elif kind == 2:
            b0.extend(b"\x20\x01\x20\x02\x20\x01" + simd_op(0x52) + b"\x21\x01")
        else:
            addr = 65534 if rng.randrange(12) == 0 else rng.randrange(256) * 4
            b0.extend(i32_const(addr) + b"\x20\x01" + simd_op(0x56) + memarg(0, 0) + bytes([rng.randrange(4), 0x21, 1]))
        b0.extend(b"\x20\x01" + simd_op(0x1D) + b"\x00" + mix_i64(0))
        b0.extend(b"\x20\x01" + simd_op(0x1D) + b"\x01" + mix_i64(0))
    b0.extend(b"\x20\x00")
    code = bytes([1]) + func_body([(1, b"\x7e"), (2, b"\x7b")], bytes(b0))
    return wasm_mod([section(1, types), section(3, funcs), section(5, mems), section(7, exps), section(10, code)])


def gen_multi_mem_module(rng: random.Random) -> bytes:
    types = bytes([1, 0x60, 0, 1, 0x7E])
    funcs = bytes([1, 0])
    mems = bytes([2, 0x01, 1, 3, 0x05, 1, 3])
    exps = bytes([1, 3]) + b"run" + bytes([0, 0])
    b0 = bytearray()
    for _ in range(rng.randrange(8, 18)):
        m = rng.randrange(2)
        is64 = m == 1
        push_idx = i64_const if is64 else i32_const
        kind = rng.randrange(4)
        if kind == 0:
            off = rng.randrange(4096) * 8
            val = rng.randrange(-(1 << 63), 1 << 63)
            b0.extend(push_idx(off) + i64_const(val) + b"\x37" + memarg(m, 0))
            b0.extend(push_idx(off) + b"\x29" + memarg(m, 0) + mix_i64(0))
        elif kind == 1:
            dst = rng.randrange(256) * 8
            length = rng.randrange(1, 65)
            b0.extend(push_idx(dst) + i32_const(rng.randrange(256)) + push_idx(length) + b"\xfc\x0b" + uleb(m))
        elif kind == 2:
            dst = rng.randrange(256) * 4
            src = rng.randrange(256) * 4
            length = rng.randrange(1, 33)
            b0.extend(push_idx(dst) + push_idx(src) + push_idx(length) + b"\xfc\x0a" + uleb(m) + uleb(m))
        else:
            if rng.randrange(8) == 0:
                b0.extend((i64_const(1 << 32) if is64 else i32_const(262144)) + b"\x28" + memarg(m, 0) + b"\xad")
            else:
                b0.extend(push_idx(1) + b"\x40" + uleb(m) + (b"" if is64 else b"\xad"))
            b0.extend(mix_i64(0))
    b0.extend(b"\x20\x00")
    code = bytes([1]) + func_body([(1, b"\x7e")], bytes(b0))
    return wasm_mod([section(1, types), section(3, funcs), section(5, mems), section(7, exps), section(10, code)])


def gen_gc_descriptors_module(rng: random.Random) -> bytes:
    types = bytes([
        2,
        0x4E, 5,
        0x50, 0, 0x5F, 2, 0x7F, 1, 0x7E, 1,
        0x50, 1, 0, 0x5F, 3, 0x7F, 1, 0x7E, 1, 0x78, 1,
        0x5E, 0x77, 1,
        0x4D, 4, 0x5F, 1, 0x7F, 1,
        0x4C, 3, 0x5F, 1, 0x7F, 0,
        0x60, 0, 1, 0x7E,
    ])
    funcs = bytes([1, 5])
    exps = bytes([1, 3]) + b"run" + bytes([0, 0])
    datacount = bytes([1])
    data = bytes([1, 0x01, 16]) + bytes(rng.randrange(256) for _ in range(16))
    b0 = bytearray()
    b0.extend(i32_const(_i32_small(rng)) + gc_op(0x00) + b"\x04\x21\x03")
    b0.extend(i32_const(_i32_small(rng)) + gc_op(0x00) + b"\x04\x21\x04")
    b0.extend(i32_const(_i32_small(rng)) + b"\x20\x03" + gc_op(0x20) + b"\x03\x21\x05")
    b0.extend(i32_const(0) + i32_const(6) + gc_op(0x09) + b"\x02\x00\x21\x02")
    for _ in range(rng.randrange(6, 16)):
        kind = rng.randrange(6)
        if kind == 0:
            is_sub = rng.randrange(2) == 1
            b0.extend(i32_const(_i32_small(rng)) + i64_const(rng.randrange(-(1 << 63), 1 << 63)))
            if is_sub:
                b0.extend(i32_const(_i32_small(rng)) + gc_op(0x00) + b"\x01")
            else:
                b0.extend(gc_op(0x00) + b"\x00")
            b0.extend(gc_op(0x1B) + gc_op(0x1A) + b"\x22\x01" + gc_op(0x14) + b"\x62\x00\xad" + mix_i64(0))
            b0.extend(b"\x20\x01" + gc_op(0x14) + b"\x00\xad" + mix_i64(0))
        elif kind == 1:
            at = rng.randrange(3)
            length = rng.randrange(1, 4)
            b0.extend(b"\x20\x02" + i32_const(at) + i32_const(_i32_small(rng)) + i32_const(length) + gc_op(0x10) + b"\x02")
            b0.extend(b"\x20\x02" + i32_const(1) + b"\x20\x02" + i32_const(0) + i32_const(4) + gc_op(0x11) + b"\x02\x02")
            b0.extend(b"\x20\x02" + i32_const(rng.randrange(6)) + gc_op(0x0C) + b"\x02\xad" + mix_i64(0))
        elif kind == 2:
            d_loc = 3 if rng.randrange(2) == 0 else 4
            b0.extend(bytes([0x02, 0x64, 3, 0x20, 5, 0x20, d_loc]) + gc_op(0x25) + bytes([1, 0, 0x6E, 3]))
            b0.extend(b"\x1a\x20\x05\xd4\x0b" + gc_op(0x02) + b"\x03\x00\xad" + mix_i64(0))
        elif kind == 3:
            b0.extend(b"\x20\x05" + gc_op(0x22) + b"\x03" + gc_op(0x02) + b"\x04\x00\xad" + mix_i64(0))
        elif kind == 4:
            b0.extend(i32_const(_i32_small(rng)) + i32_const(_i32_small(rng)) + i32_const(_i32_small(rng)))
            b0.extend(gc_op(0x08) + b"\x02\x03" + gc_op(0x0F) + b"\xad" + mix_i64(0))
        else:
            if rng.randrange(6) == 0:
                b0.extend(b"\x20\x05\x20\x04" + gc_op(0x23) + b"\x03\x1a")
            else:
                b0.extend(b"\x20\x05\x20\x03" + gc_op(0x23) + b"\x03" + gc_op(0x02) + b"\x03\x00\xad" + mix_i64(0))
    b0.extend(b"\x20\x00")
    locals_spec = [
        (1, b"\x7e"),
        (1, b"\x6e"),
        (1, b"\x63\x02"),
        (2, b"\x63\x62\x04"),
        (1, b"\x63\x03"),
    ]
    code = bytes([1]) + func_body(locals_spec, bytes(b0))
    return wasm_mod([
        section(1, types),
        section(3, funcs),
        section(7, exps),
        section(12, datacount),
        section(10, code),
        section(11, data),
    ])


def gen_exceptions_module(rng: random.Random) -> bytes:
    types = bytes([
        3,
        0x60, 0, 1, 0x7E,
        0x60, 1, 0x7F, 0,
        0x60, 0, 2, 0x7F, 0x69,
    ])
    funcs = bytes([2, 0, 1])
    tags = bytes([2, 0x00, 1, 0x00, 1])
    exps = bytes([1, 3]) + b"run" + bytes([0, 0])
    bh = bytes([
        0x20, 0, 0x41, 1, 0x71, 0x45, 0x04, 0x40, 0x20, 0, 0x08, 0, 0x0B,
        0x20, 0, 0x41, 3, 0x6C, 0x08, 1,
    ])
    b0 = bytearray()
    for _ in range(rng.randrange(6, 16)):
        v = _i32_small(rng)
        kind = rng.randrange(5)
        if kind == 0:
            b0.extend(b"\x02\x7f\x1f\x40\x02\x00\x00\x00\x00\x01\x00" + i32_const(v) + b"\x10\x01\x0b\x00\x0b\xad" + mix_i64(0))
        elif kind == 1:
            b0.extend(b"\x02\x7f\x1f\x40\x01\x00\x00\x00\x02\x02\x1f\x40\x01\x01\x00\x00")
            b0.extend(i32_const(v & ~1) + b"\x10\x01\x0b\x00\x0b\x21\x01\xad" + mix_i64(0))
            b0.extend(b"\x20\x01\x0a\x0b\x00\x0b\xad" + mix_i64(0))
        elif kind == 2:
            b0.extend(b"\x02\x40\x1f\x40\x01\x02\x00\x02\x69\x1f\x40\x01\x03\x00")
            b0.extend(i32_const(v) + b"\x10\x01\x0b\x00\x0b\x0a\x0b\x00\x0b" + i64_const(v) + mix_i64(0))
        elif kind == 3:
            b0.extend(b"\x02\x7f\x1f\x40\x01\x00\x01\x00\x02\x7f\x1f\x40\x01\x00\x00\x00")
            b0.extend(i32_const(v | 1) + b"\x10\x01\x0b\x00\x0b\x1a\x0b\x00\x0b\xad" + mix_i64(0))
        else:
            sub = rng.randrange(8)
            if sub == 0:
                b0.extend(b"\xd0\x74\x0a")
            elif sub == 1:
                b0.extend(i32_const(v) + b"\x08\x00")
            else:
                b0.extend(i64_const(v) + mix_i64(0))
    b0.extend(b"\x20\x00")
    code = bytes([2]) + func_body([(1, b"\x7e"), (1, b"\x69")], bytes(b0)) + func_body([], bh)
    return wasm_mod([
        section(1, types),
        section(3, funcs),
        section(13, tags),
        section(7, exps),
        section(10, code),
    ])


def gen_atomics_module(rng: random.Random) -> bytes:
    types = bytes([1, 0x60, 0, 1, 0x7E])
    funcs = bytes([1, 0])
    mems = bytes([3, 0x03, 1, 2, 0x01, 1, 2, 0x07, 1, 2])
    exps = bytes([1, 3]) + b"run" + bytes([0, 0])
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
    for _ in range(rng.randrange(8, 20)):
        m = rng.randrange(3)
        is64 = m == 2
        push_a = i64_const if is64 else i32_const
        kind = rng.randrange(5)
        if kind == 0:
            lane = rng.randrange(7)
            align, width, wide = lane_meta[lane]
            misalign = 1 if (rng.randrange(16) == 0 and width > 1) else 0
            addr = rng.randrange(64) * 8 + misalign
            group = rng.randrange(9)
            push_v = i64_const if wide else i32_const
            b0.extend(push_a(addr))
            if group >= 1:
                b0.extend(push_v(_i32_small(rng)))
            if group == 8:
                b0.extend(push_v(_i32_small(rng)))
            b0.extend(atomic_op(0x10 + group * 7 + lane) + memarg(m, align))
            if group != 1:
                b0.extend((b"" if wide else b"\xad") + mix_i64(0))
        elif kind == 1:
            b0.extend(atomic_op(0x03) + b"\x00")
        elif kind == 2:
            b0.extend(push_a(rng.randrange(64) * 4) + i32_const(1) + atomic_op(0x00) + memarg(m, 2) + b"\xad" + mix_i64(0))
        elif kind == 3:
            if m != 1 or rng.randrange(6) == 0:
                is_w64 = rng.randrange(2) == 1
                b0.extend(push_a(rng.randrange(32) * 8))
                b0.extend((i64_const if is_w64 else i32_const)(_i32_small(rng)))
                b0.extend(i64_const(0) + atomic_op(0x02 if is_w64 else 0x01) + memarg(m, 3 if is_w64 else 2) + b"\xad" + mix_i64(0))
        else:
            b0.extend(push_a(rng.randrange(64) * 8) + i32_const(_i32_small(rng)) + b"\x36" + memarg(m, 2))
            b0.extend(b"\x3f" + uleb(m) + (b"" if is64 else b"\xad") + mix_i64(0))
    b0.extend(b"\x20\x00")
    code = bytes([1]) + func_body([(1, b"\x7e")], bytes(b0))
    return wasm_mod([
        section(1, types),
        section(3, funcs),
        section(5, mems),
        section(7, exps),
        section(10, code),
    ])


GENERATORS = {
    "scalar": gen_scalar_module,
    "simd": gen_simd_module,
    "multi_memory": gen_multi_mem_module,
    "gc_descriptors": gen_gc_descriptors_module,
    "exceptions": gen_exceptions_module,
    "atomics": gen_atomics_module,
}


def generate_module(family: str, rng: random.Random) -> bytes:
    if family not in GENERATORS:
        raise ValueError(f"unknown family: {family}")
    return GENERATORS[family](rng)


def default_runner_path() -> Path:
    for profile in ("debug", "release"):
        candidate = ROOT / "target" / profile / "examples" / "tier_runner"
        if candidate.is_file():
            return candidate
    return ROOT / "target" / "debug" / "examples" / "tier_runner"


def build_runner(release: bool = False) -> Path:
    cmd = [
        "cargo",
        "build",
        "--locked",
        "-p",
        "wtime-runtime",
        "--example",
        "tier_runner",
        "--features",
        "experimental-executors",
    ]
    if release:
        cmd.append("--release")
    subprocess.run(cmd, cwd=ROOT, check=True)
    return ROOT / "target" / ("release" if release else "debug") / "examples" / "tier_runner"


def save_mismatch(directory: Path, data: bytes, metadata: dict) -> dict:
    directory.mkdir(parents=True, exist_ok=True)
    digest = hashlib.sha256(data).hexdigest()
    wasm_path = directory / f"{digest}.wasm"
    wasm_path.write_bytes(data)
    record = {**metadata, "sha256": digest, "bytes": len(data), "wasm": str(wasm_path)}
    wasm_path.with_suffix(".json").write_text(json.dumps(record, indent=2) + "\n")
    return record


def run_batch(runner_cmd: list[str], jobs: list[tuple[Path, str, int | None]], timeout: float = 30.0) -> list[dict]:
    stdin_text = "".join(
        f"{path}\t{export}\t{'none' if fuel is None else fuel}\n"
        for path, export, fuel in jobs
    )
    try:
        proc = subprocess.run(
            [*runner_cmd, "--batch"],
            input=stdin_text,
            capture_output=True,
            text=True,
            timeout=timeout,
        )
    except subprocess.TimeoutExpired:
        return [{"status": "timeout"} for _ in jobs]
    if proc.returncode < 0:
        return [{"status": "signal", "signal": -proc.returncode, "stderr": proc.stderr[-2000:]} for _ in jobs]
    lines = [ln for ln in proc.stdout.splitlines() if ln.strip()]
    if len(lines) != len(jobs):
        return [
            {
                "status": "protocol-error",
                "returncode": proc.returncode,
                "expected_lines": len(jobs),
                "got_lines": len(lines),
                "stderr": proc.stderr[-2000:],
            }
        ]
    results = []
    for ln in lines:
        try:
            obj = json.loads(ln)
            if not isinstance(obj, dict) or "status" not in obj:
                raise ValueError("missing status")
            results.append(obj)
        except (ValueError, TypeError):
            results.append({"status": "protocol-error", "raw": ln[:500]})
    return results


def fuzz(
    seed: int,
    rounds: int,
    runner_cmd: list[str],
    out_dir: Path | None = None,
    families: tuple[str, ...] = FAMILIES,
    timeout: float = 30.0,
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
        "tiers": [],
        "failures": [],
    }
    with tempfile.TemporaryDirectory(prefix="wtime-fuzz-tiers-") as tmp:
        tmp_dir = Path(tmp)
        jobs: list[tuple[Path, str, int | None]] = []
        meta: list[tuple[int, str, int | None, bytes]] = []
        idx = 0
        for r in range(rounds):
            for family in families:
                data = generate_module(family, rng)
                tight_fuel = rng.randrange(3, 48)
                wasm_path = tmp_dir / f"case_{idx:05d}_{family}.wasm"
                wasm_path.write_bytes(data)
                idx += 1
                for fuel in (None, tight_fuel):
                    jobs.append((wasm_path, "run", fuel))
                    meta.append((r, family, fuel, data))
        results = run_batch(runner_cmd, jobs, timeout=timeout)
        if len(results) != len(jobs):
            report["cases"] = len(jobs)
            report["protocol_errors"] = len(jobs)
            report["failures"].append({"error": results[0] if results else "empty response"})
            return report
        for (r, family, fuel, data), res in zip(meta, results):
            report["cases"] += 1
            if not report["tiers"] and isinstance(res.get("tiers"), list):
                report["tiers"] = res["tiers"]
            status = res.get("status")
            if status == "ok":
                report["ok"] += 1
            elif status == "compile-error":
                report["compile_errors"] += 1
                rec = {"round": r, "family": family, "fuel": fuel, "result": res}
                if out_dir is not None:
                    rec = save_mismatch(out_dir, data, rec)
                report["failures"].append(rec)
            elif status == "mismatch":
                report["mismatches"] += 1
                rec = {"round": r, "family": family, "fuel": fuel, "result": res}
                if out_dir is not None:
                    rec = save_mismatch(out_dir, data, rec)
                report["failures"].append(rec)
            else:
                report["protocol_errors"] += 1
                rec = {"round": r, "family": family, "fuel": fuel, "result": res}
                if out_dir is not None:
                    rec = save_mismatch(out_dir, data, rec)
                report["failures"].append(rec)
    return report


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--seed", type=int, default=400, help="Deterministic RNG seed")
    parser.add_argument("--rounds", type=int, default=15, help="Rounds across all 6 families (2 fuel modes each)")
    parser.add_argument("--runner", type=Path, default=None, help="Path to compiled tier_runner binary")
    parser.add_argument("--build", action="store_true", help="Build tier_runner with experimental-executors first")
    parser.add_argument("--release", action="store_true", help="Use --release when --build is set")
    parser.add_argument("--out-dir", type=Path, default=None, help="Directory for saved mismatch repros")
    parser.add_argument("--timeout", type=float, default=30.0, help="Batch subprocess timeout in seconds")
    args = parser.parse_args(argv)

    if args.runner is not None:
        runner_path = args.runner
    elif args.build:
        runner_path = build_runner(release=args.release)
    else:
        runner_path = default_runner_path()
        if not runner_path.is_file():
            runner_path = build_runner(release=args.release)

    report = fuzz(
        seed=args.seed,
        rounds=args.rounds,
        runner_cmd=[str(runner_path)],
        out_dir=args.out_dir,
        timeout=args.timeout,
    )
    print(json.dumps(report, indent=2))
    failed = report["mismatches"] + report["compile_errors"] + report["protocol_errors"]
    return 0 if failed == 0 and report["ok"] == report["cases"] else 1


if __name__ == "__main__":
    raise SystemExit(main())
