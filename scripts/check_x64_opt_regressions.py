"""Regression tests for x64 AOT optimizations, DCE, and opt-in compressed ELF."""
import ctypes
import math
import os
from pathlib import Path
import random
import re
import shutil
import struct
import sys
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]


def run(cmd, *, expect=0):
    res = subprocess.run(cmd, capture_output=True, text=True, timeout=60)
    if res.returncode != expect:
        raise AssertionError(f"cmd {cmd} exited {res.returncode} (expected {expect})\nstdout: {res.stdout}\nstderr: {res.stderr}")
    return res


def encode(conf: str, tmp: Path, name: str, wat: str) -> Path:
    src = tmp / f"{name}.wat"
    dst = tmp / f"{name}.wasm"
    src.write_text(wat)
    run([conf, "encode", str(src), "-o", str(dst)])
    return dst


TRAP_UNREACHABLE = 1
TRAP_OOB = 2


def call_cdylib_i32_trap(lib_path: Path, export: str, arg: int, setup: list[tuple[str, int]] = ()) -> tuple[int, int, str, int]:
    """Instantiate ABI 8 cdylib, run optional 1-arg setup exports, call export(i32) -> (status, trap_code, trap_msg, result_i32)."""
    lib = ctypes.CDLL(str(lib_path))
    lib.wtime_aot_new.argtypes = [ctypes.c_void_p, ctypes.c_void_p, ctypes.c_uint64, ctypes.POINTER(ctypes.c_uint8)]
    lib.wtime_aot_new.restype = ctypes.c_void_p
    lib.wtime_aot_drop.argtypes = [ctypes.c_void_p]
    lib.wtime_aot_drop.restype = None
    lib.wtime_aot_call_export.argtypes = [
        ctypes.c_void_p, ctypes.c_char_p, ctypes.c_uint64,
        ctypes.c_uint64, ctypes.POINTER(ctypes.c_uint64), ctypes.POINTER(ctypes.c_uint8),
    ]
    lib.wtime_aot_call_export.restype = ctypes.c_int32
    lib.wtime_aot_trap_message.argtypes = [ctypes.c_uint8, ctypes.POINTER(ctypes.c_void_p), ctypes.POINTER(ctypes.c_size_t)]
    lib.wtime_aot_trap_message.restype = ctypes.c_int32
    trap = ctypes.c_uint8(0)
    inst = lib.wtime_aot_new(None, None, 0, ctypes.byref(trap))
    if not inst:
        raise AssertionError(f"wtime_aot_new failed for {lib_path} (trap={trap.value})")
    try:
        res = ctypes.c_uint64(0)
        for name, sarg in setup:
            b = name.encode()
            st = lib.wtime_aot_call_export(inst, b, len(b), sarg & 0xFFFFFFFF, ctypes.byref(res), ctypes.byref(trap))
            if st != 0:
                raise AssertionError(f"setup {name}({sarg}) failed: status={st} trap={trap.value}")
        b = export.encode()
        trap = ctypes.c_uint8(0)
        st = lib.wtime_aot_call_export(inst, b, len(b), arg & 0xFFFFFFFF, ctypes.byref(res), ctypes.byref(trap))
        msg = ""
        if st == 1 and trap.value:
            text_ptr = ctypes.c_void_p()
            text_len = ctypes.c_size_t(0)
            if lib.wtime_aot_trap_message(trap.value, ctypes.byref(text_ptr), ctypes.byref(text_len)) == 0 and text_ptr.value:
                msg = ctypes.string_at(text_ptr.value, text_len.value).decode("utf-8", errors="replace")
        val = res.value & 0xFFFFFFFF
        if val >= 0x80000000:
            val -= 0x100000000
        return st, trap.value, msg, val
    finally:
        lib.wtime_aot_drop(inst)


def call_cdylib_i32(lib_path: Path, export: str, arg: int, setup: list[tuple[str, int]] = ()) -> tuple[int, int]:
    """Instantiate ABI 8 cdylib, run optional 1-arg setup exports, call export(i32) -> (status, result_i32)."""
    st, _, _, val = call_cdylib_i32_trap(lib_path, export, arg, setup)
    return st, val


def check_named_calls(aot: str, conf: str, tmp: Path) -> None:
    # Shuffle equal-length names. The split byte alone must never prove a match.
    names = ["first", "", "a\0b", "åβ", "a", "ab", "abc", "alias"]
    names.extend(f"common_prefix_{i * 37 % 97:03}" for i in range(97))
    names.extend(f"s{i:02}" for i in range(32))
    fields = ['(global (export "global") i32 (i32.const 0))',
              '(func (export "wide") (param i32 i32))']
    for i, name in enumerate(names):
        escaped = name.replace("\0", r"\00")
        fields.append(f'(func (export "{escaped}") (param i32) (result i32) '
                      f'local.get 0 i32.const {i} i32.add)')
    wasm = encode(conf, tmp, "named", "(module " + " ".join(fields) + ")")
    lib = tmp / "named.so"
    run([aot, str(wasm), "--backend", "x64", "--cdylib", "-o", str(lib)])
    for i, name in enumerate(names):
        assert call_cdylib_i32(lib, name, 41) == (0, i + 41), name
    for name in ("global", "wide", "common_prefix_097", "common_prefix_00", "a\0c", "s99"):
        assert call_cdylib_i32(lib, name, 41)[0] == 3, name


def check_shared_lookups(aot: str, conf: str, tmp: Path) -> None:
    from aot_library import call_export

    ptr, byte, word = ctypes.c_void_p, ctypes.c_uint8, ctypes.c_uint64
    out = ctypes.POINTER(word)
    # Exercise both sides of the thresholds. Imports deliberately reuse one
    # type, but the host must still see the original ordinal for each call.
    for count, imports in ((15, 127), (16, 128)):
        names = ["first", "", "a\0b", "åβ", "a" * 40]
        names.extend(f"common_prefix_{i:03}" for i in range(count - len(names)))
        fields = ['(type $cb (func (param i32) (result i32)))']
        fields.extend(f'(import "env" "f{i}" (func (type $cb)))' for i in range(imports - 2))
        fields.extend(['(import "squid:par" "dispatch" (func (type $cb)))',
                       '(import "env" "last" (func (type $cb)))',
                       '(memory 1)', '(memory (export "squid:host_rw") 0 1)'])
        for i, name in enumerate(names):
            escaped = name.replace("\0", r"\00")
            kind = ("i32", "i64", "f32", "f64")[i % 4]
            ty = kind
            if i % 8 >= 4:
                ty = f"(mut {kind})"
            fields.append(f'(global (export "{escaped}") {ty} ({kind}.const 0))')
        fields.append(f'(func (export "run") (result i32) i32.const 41 call 0 call {imports - 1})')
        fields.append(f'(func (export "dispatch") (result i32) i32.const 7 call {imports - 2})')
        stem = f"shared-{count}"
        wasm = encode(conf, tmp, stem, "(module " + " ".join(fields) + ")")
        lib = tmp / f"{stem}.so"
        run([aot, str(wasm), "--backend", "x64", "--cdylib", "-o", str(lib)])
        api = ctypes.CDLL(str(lib))
        api.wtime_aot_new.argtypes = [ptr, ptr, word, ptr]
        api.wtime_aot_new.restype = ptr
        api.wtime_aot_call_export.argtypes = [ptr, ptr, word, word, out, ptr]
        api.wtime_aot_drop.argtypes = [ptr]
        api.wtime_aot_drop.restype = None
        api.wtime_aot_set_global.argtypes = [ptr, ptr, word, word]
        api.wtime_aot_bind_rw_memory.argtypes = [ptr, ctypes.c_uint32, ptr, word]
        api.wtime_aot_unbind_rw_memory.argtypes = [ptr, ctypes.c_uint32]
        get, active_get = api.wtime_aot_get_global, api.wtime_aot_active_get_global
        get.argtypes = active_get.argtypes = [ptr, ptr, word, out, ptr]
        seen = []

        @ctypes.CFUNCTYPE(ctypes.c_int, ptr, ptr, ctypes.c_uint32, word, word, out)
        def host(user, active, index, token, value, result):
            bits, tag = word(), byte()
            key = names[7].encode()
            status = active_get(active, key, len(key), ctypes.byref(bits), ctypes.byref(tag))
            seen.append((index, value, status, bits.value, tag.value))
            result[0] = value + 1
            return 0

        ctx = api.wtime_aot_new(None, host, 0, ctypes.byref(byte()))
        assert ctx
        try:
            for i, name in enumerate(names):
                key = name.encode()
                bits, tag = word(), byte(255)
                value = 0x1122334455667700 + i
                assert api.wtime_aot_set_global(ctx, key, len(key), value) == int(i % 8 < 4)
                if i % 8 < 4:
                    value = 0
                if i % 2 == 0:
                    value &= 0xffffffff
                assert get(ctx, key, len(key), ctypes.byref(bits), ctypes.byref(tag)) == 0
                assert (bits.value, tag.value) == (value, i % 4)
            assert get(ctx, None, 3, None, None) == 1
            assert get(ctx, b"common_prefix_099", 17, None, None) == 1
            assert api.wtime_aot_set_global(ctx, b"a\0c", 3, 5) == 1
            # Only dispatch must reject a bound writable view, even though
            # all three imports share a signature.
            assert api.wtime_aot_bind_rw_memory(ctx, 1, None, 0) == 0
            assert call_export(api, ctx, b"dispatch", 0) == (2, 19)
            assert call_export(api, ctx, b"run", 0) == (0, 43)
            assert api.wtime_aot_unbind_rw_memory(ctx, 1) == 0
            assert call_export(api, ctx, b"dispatch", 0) == (0, 8)
            expected = (0, 0x1122334455667707, 3)
            assert seen == [(0, 41, *expected), (imports - 1, 42, *expected),
                            (imports - 2, 7, *expected)]
        finally:
            api.wtime_aot_drop(ctx)


def check_byte_hash(aot: str, conf: str, cli: str, tmp: Path) -> None:
    # Arbitrary odd prime (0x9e3779b1), sub_const=48, store8 to dst=4096, plus dynamic fallback tests.
    # Packed arg: n = arg & 0xFFFF, bad_pos = (arg >> 16) - 1 (-1 means none).
    wasm = encode(conf, tmp, "byte_hash_reg", """(module
      (memory 2 2)
      (func (export "run") (param $packed i32) (result i32)
        (local $n i32) (local $bad i32) (local $i i32) (local $b i32) (local $v i32) (local $h i32)
        (local.set $n (i32.and (local.get $packed) (i32.const 65535)))
        (local.set $bad (i32.sub (i32.shr_u (local.get $packed) (i32.const 16)) (i32.const 1)))
        (block $f_done (loop $f_lp
          (br_if $f_done (i32.ge_u (local.get $i) (local.get $n)))
          (local.set $b (i32.add (i32.const 48) (i32.rem_u (local.get $i) (i32.const 16))))
          (if (i32.eq (local.get $i) (local.get $bad))
            (then (local.set $b (if (result i32) (i32.and (local.get $i) (i32.const 1)) (then (i32.const 10)) (else (i32.const 90))))))
          (i32.store8 (local.get $i) (local.get $b))
          (local.set $i (i32.add (local.get $i) (i32.const 1)))
          (br $f_lp)))
        (local.set $i (i32.const 0))
        (local.set $h (i32.const 0x811c9dc5))
        (block $done (loop $lp
          (br_if $done (i32.ge_u (local.get $i) (local.get $n)))
          (local.set $v (i32.load8_u (local.get $i)))
          (local.set $v (i32.sub (local.get $v) (i32.const 48)))
          (i32.store8 (i32.add (local.get $i) (i32.const 4096)) (local.get $v))
          (local.set $h (i32.mul (i32.xor (local.get $h) (local.get $v)) (i32.const 0x9e3779b1)))
          (local.set $i (i32.add (local.get $i) (i32.const 1)))
          (br $lp)))
        (if (i32.eqz (local.get $n)) (then (local.set $v (i32.const 0))))
        (local.set $h (i32.xor (local.get $h) (local.get $v)))
        (i32.xor (local.get $h) (i32.load8_u (i32.add (i32.const 4096) (i32.sub (local.get $n) (i32.const 1)))))))""")
    for tag, flags in [("v3", []), ("v2", ["--target-cpu", "x86-64-v2"])]:
        so = tmp / f"byte_hash_{tag}.so"
        run([aot, str(wasm), "--backend", "x64", "--cdylib", *flags, "-o", str(so)])
        for n, bad in [(1, -1), (255, -1), (256, -1), (257, -1), (600, -1), (600, 300), (600, 301), (600, 512), (4096, -1), (4096, 17)]:
            packed = (n & 0xFFFF) | (((bad + 1) & 0xFFFF) << 16)
            want = int(run([cli, "run", str(wasm), "run", f"i32:{packed}"]).stdout.strip()[4:-1])
            st, got = call_cdylib_i32(so, "run", packed)
            assert st == 0 and got == want, (tag, n, bad, st, got, want)


def check_word_hash(aot: str, conf: str, cli: str, tmp: Path) -> None:
    # Even counts still need the last word in $v after the loop exits.
    wasm = encode(conf, tmp, "words", """(module
      (memory 1)
      (func (export "run") (param $n i32) (result i32)
        (local $i i32) (local $v i64) (local $h i64)
        (i64.store (i32.const 0) (i64.const 7))
        (i64.store (i32.const 8) (i64.const 11))
        (i64.store (i32.const 16) (i64.const 13))
        (i64.store (i32.const 24) (i64.const 17))
        (block $end (loop $lp
          (br_if $end (i32.ge_u (local.get $i) (local.get $n)))
          (local.set $v (i64.load (i32.shl (local.get $i) (i32.const 3))))
          (local.set $h (i64.mul (i64.xor (local.get $h) (local.get $v)) (i64.const 101)))
          (local.set $i (i32.add (local.get $i) (i32.const 1)))
          (br $lp)))
        (i32.wrap_i64 (i64.xor (local.get $v) (local.get $h)))))""")
    so = tmp / "words.so"
    run([aot, str(wasm), "--backend", "x64", "--cdylib", "-o", str(so)])
    for n in range(5):
        want = int(run([cli, "run", str(wasm), "run", f"i32:{n}"]).stdout.strip()[4:-1])
        assert call_cdylib_i32(so, "run", n) == (0, want), n


def check_byte_filter_fused(aot: str, conf: str, cli: str, tmp: Path) -> None:
    # Tests fused byte_filter+byte_reduce with non-zero initial sum AND live-out left/right/pixel.
    # Packed arg: w = arg & 0xFFFF, init_sum = arg >> 16.
    wasm = encode(conf, tmp, "filter_fused_reg", """(module
      (memory 2 2)
      (func (export "run") (param $packed i32) (result i32)
        (local $w i32) (local $i i32) (local $left i32) (local $right i32) (local $px i32) (local $sum i32)
        (local.set $w (i32.and (local.get $packed) (i32.const 65535)))
        (block $p_done (loop $p_lp
          (br_if $p_done (i32.ge_u (local.get $i) (local.get $w)))
          (i32.store8 (local.get $i) (i32.and (i32.add (i32.mul (local.get $i) (i32.const 53)) (i32.const 7)) (i32.const 255)))
          (local.set $i (i32.add (local.get $i) (i32.const 1)))
          (br $p_lp)))
        (local.set $sum (i32.shr_u (local.get $packed) (i32.const 16)))
        (local.set $i (i32.const 0))
        (block $f_done (loop $f_lp
          (br_if $f_done (i32.ge_u (local.get $i) (local.get $w)))
          (local.set $left (if (result i32) (i32.eqz (local.get $i)) (then (i32.const 0)) (else (i32.sub (local.get $i) (i32.const 1)))))
          (local.set $right (if (result i32) (i32.ge_u (i32.add (local.get $i) (i32.const 1)) (local.get $w))
            (then (i32.sub (local.get $w) (i32.const 1))) (else (i32.add (local.get $i) (i32.const 1)))))
          (local.set $px (i32.div_u (i32.add (i32.add (i32.load8_u (local.get $left)) (i32.load8_u (local.get $i))) (i32.load8_u (local.get $right))) (i32.const 3)))
          (i32.store8 (i32.add (local.get $i) (i32.const 4096)) (local.get $px))
          (local.set $i (i32.add (local.get $i) (i32.const 1)))
          (br $f_lp)))
        (local.set $i (i32.const 0))
        (block $s_done (loop $s_lp
          (br_if $s_done (i32.ge_u (local.get $i) (local.get $w)))
          (local.set $sum (i32.add (local.get $sum) (i32.load8_u (i32.add (local.get $i) (i32.const 4096)))))
          (local.set $i (i32.add (local.get $i) (i32.const 1)))
          (br $s_lp)))
        (i32.xor (local.get $sum)
          (i32.xor (i32.mul (local.get $left) (i32.const 17))
                   (i32.xor (i32.mul (local.get $right) (i32.const 31))
                            (i32.mul (local.get $px) (i32.const 131)))))))""")
    for tag, flags in [("v3", []), ("v2", ["--target-cpu", "x86-64-v2"])]:
        so = tmp / f"filter_fused_{tag}.so"
        run([aot, str(wasm), "--backend", "x64", "--cdylib", *flags, "-o", str(so)])
        for w, init_s in [(0, 123), (1, 17), (2, 0), (33, 5), (34, 9), (35, 11), (64, 0), (65, 77), (66, 0), (97, 3), (4096, 42)]:
            packed = (w & 0xFFFF) | ((init_s & 0xFFFF) << 16)
            want = int(run([cli, "run", str(wasm), "run", f"i32:{packed}"]).stdout.strip()[4:-1])
            st, got = call_cdylib_i32(so, "run", packed)
            assert st == 0 and got == want, (tag, w, init_s, st, got, want)


def check_gemm_and_heap(aot: str, conf: str, cli: str, tmp: Path) -> None:
    # 1. matmul_f64 odd/even sizes (tests 2x k-unroll + odd-k tail + 1x8 row tail + 1x1 col tail).
    mm = ROOT / "tests/fixtures/aot/matmul_f64.wasm"
    mm_so = tmp / "matmul_reg.so"
    mm_v2 = tmp / "matmul_v2.so"
    run([aot, str(mm), "--backend", "x64", "--cdylib", "-o", str(mm_so)])
    run([aot, str(mm), "--backend", "x64", "--cdylib", "--target-cpu", "x86-64-v2", "-o", str(mm_v2)])
    for n in [1, 4, 7, 8, 9, 13, 15, 16, 17, 31, 33, 64]:
        st1, g1 = call_cdylib_i32(mm_so, "run", n, [("prepare", n)])
        st2, g2 = call_cdylib_i32(mm_v2, "run", n, [("prepare", n)])
        assert st1 == 0 and st2 == 0 and g1 == g2, (n, st1, g1, st2, g2)

    # 2. Custom heapsort harness testing all 4 distributions (0=rand, 1=sorted, 2=reverse, 3=all-equal skewed)
    #    and post-loop locals (i, end, tmp) on lt_s (asc signed) and gt_u (desc unsigned).
    for op_name, cmp_op in [("asc_s", "i32.lt_s"), ("desc_u", "i32.gt_u")]:
        wat = f"""(module
          (memory 4 4)
          (func $sift (param $root i32) (param $end i32)
            (local $cur i32) (local $child i32) (local $swap i32) (local $best i32)
            (local $left i32) (local $right i32) (local $tmp i32)
            (local.set $cur (local.get $root))
            (block $done (loop $lp
              (local.set $child (i32.add (i32.shl (local.get $cur) (i32.const 1)) (i32.const 1)))
              (br_if $done (i32.ge_u (local.get $child) (local.get $end)))
              (local.set $swap (local.get $cur))
              (local.set $best (i32.load offset=32768 (i32.shl (local.get $cur) (i32.const 2))))
              (local.set $left (i32.load offset=32768 (i32.shl (local.get $child) (i32.const 2))))
              (if ({cmp_op} (local.get $best) (local.get $left))
                (then (local.set $swap (local.get $child)) (local.set $best (local.get $left))))
              (if (i32.lt_u (i32.add (local.get $child) (i32.const 1)) (local.get $end))
                (then
                  (local.set $right (i32.load offset=32768 (i32.shl (i32.add (local.get $child) (i32.const 1)) (i32.const 2))))
                  (if ({cmp_op} (local.get $best) (local.get $right))
                    (then (local.set $swap (i32.add (local.get $child) (i32.const 1))) (local.set $best (local.get $right))))))
              (br_if $done (i32.eq (local.get $swap) (local.get $cur)))
              (local.set $tmp (i32.load offset=32768 (i32.shl (local.get $cur) (i32.const 2))))
              (i32.store offset=32768 (i32.shl (local.get $cur) (i32.const 2)) (local.get $best))
              (i32.store offset=32768 (i32.shl (local.get $swap) (i32.const 2)) (local.get $tmp))
              (local.set $cur (local.get $swap))
              (br $lp))))
          (func (export "sort") (param $packed i32) (result i32)
            (local $n i32) (local $mode i32) (local $i i32) (local $end i32) (local $tmp i32) (local $h i32) (local $v i32)
            (local.set $n (i32.and (local.get $packed) (i32.const 65535)))
            (local.set $mode (i32.shr_u (local.get $packed) (i32.const 16)))
            (block $f_done (loop $f_lp
              (br_if $f_done (i32.ge_u (local.get $i) (local.get $n)))
              (local.set $v (if (result i32) (i32.eq (local.get $mode) (i32.const 0))
                (then (i32.xor (i32.mul (local.get $i) (i32.const 0x9e3779b1)) (i32.const 0x80000001)))
                (else (if (result i32) (i32.eq (local.get $mode) (i32.const 1))
                  (then (i32.sub (local.get $i) (i32.const 50)))
                  (else (if (result i32) (i32.eq (local.get $mode) (i32.const 2))
                    (then (i32.sub (local.get $n) (local.get $i)))
                    (else (i32.const 77777))))))))
              (i32.store offset=32768 (i32.shl (local.get $i) (i32.const 2)) (local.get $v))
              (local.set $i (i32.add (local.get $i) (i32.const 1)))
              (br $f_lp)))
            (local.set $i (i32.shr_u (local.get $n) (i32.const 1)))
            (block $b_done (loop $b_lp
              (br_if $b_done (i32.eqz (local.get $i)))
              (local.set $i (i32.sub (local.get $i) (i32.const 1)))
              (call $sift (local.get $i) (local.get $n))
              (br $b_lp)))
            (local.set $end (local.get $n))
            (block $e_done (loop $e_lp
              (local.set $end (i32.sub (local.get $end) (i32.const 1)))
              (br_if $e_done (i32.eqz (local.get $end)))
              (local.set $tmp (i32.load offset=32768 (i32.const 0)))
              (i32.store offset=32768 (i32.const 0) (i32.load offset=32768 (i32.shl (local.get $end) (i32.const 2))))
              (i32.store offset=32768 (i32.shl (local.get $end) (i32.const 2)) (local.get $tmp))
              (call $sift (i32.const 0) (local.get $end))
              (br $e_lp)))
            (local.set $h (i32.xor (i32.xor (local.get $i) (local.get $end)) (local.get $tmp)))
            (local.set $i (i32.const 0))
            (block $h_done (loop $h_lp
              (br_if $h_done (i32.ge_u (local.get $i) (local.get $n)))
              (local.set $h (i32.mul (i32.xor (local.get $h) (i32.load offset=32768 (i32.shl (local.get $i) (i32.const 2)))) (i32.const 16777619)))
              (local.set $i (i32.add (local.get $i) (i32.const 1)))
              (br $h_lp)))
            (local.get $h)))"""
        hw = encode(conf, tmp, f"heap_{op_name}", wat)
        hso = tmp / f"heap_{op_name}.so"
        run([aot, str(hw), "--backend", "x64", "--cdylib", "-o", str(hso)])
        for n in [2, 3, 4, 48, 49, 128]:
            for mode in [0, 1, 2, 3]:
                packed = (n & 0xFFFF) | ((mode & 0xFFFF) << 16)
                want = int(run([cli, "run", str(hw), "sort", f"i32:{packed}"]).stdout.strip()[4:-1])
                st, got = call_cdylib_i32(hso, "sort", packed)
                assert st == 0 and got == want, (op_name, n, mode, st, got, want)


def check_ecs_and_dce_and_compress(aot: str, conf: str, cli: str, tmp: Path) -> None:
    # 1. ecs_kernel across period boundaries (0, 1, 2, 69, 70, 71, 210, 2048) + OOB trap at 5000.
    ecs = ROOT / "tests/fixtures/aot/ecs_kernel.wasm"
    ecs_so = tmp / "ecs_reg.so"
    ecs_v2 = tmp / "ecs_reg_v2.so"
    run([aot, str(ecs), "--backend", "x64", "--cdylib", "-o", str(ecs_so)])
    run([aot, str(ecs), "--backend", "x64", "--cdylib", "--target-cpu", "x86-64-v2", "-o", str(ecs_v2)])
    for n in [0, 1, 2, 3, 69, 70, 71, 210, 2048]:
        st1, g1 = call_cdylib_i32(ecs_so, "run", n, [("prepare", n)])
        st2, g2 = call_cdylib_i32(ecs_v2, "run", n, [("prepare", n)])
        assert st1 == 0 and st2 == 0 and g1 == g2, (n, st1, g1, st2, g2)
    st_oob, trap_oob, msg_oob, _ = call_cdylib_i32_trap(ecs_so, "run", 5000, [("prepare", 2048)])
    assert st_oob == 1 and trap_oob == TRAP_OOB and msg_oob == "Trap: out of bounds", (
        f"expected OOB trap (status=1, trap={TRAP_OOB}) for ecs n=5000, got status={st_oob} trap={trap_oob} msg={msg_oob!r}"
    )

    # 2. Sound DCE: indirect/start/ref.func live roots survive, and invalid dead function is still rejected.
    live_dce = encode(conf, tmp, "dce_live", """(module
      (type $t (func (result i32)))
      (table 1 funcref)
      (elem (i32.const 0) $tbl_fn)
      (global $g (ref $t) (ref.func $ref_fn))
      (global $started (mut i32) (i32.const 0))
      (start $init)
      (func $init (global.set $started (i32.const 10)))
      (func $tbl_fn (type $t) (i32.const 20))
      (func $ref_fn (type $t) (i32.const 12))
      (func $dead1 (result i32) (i32.const 999))
      (func $dead2 (result i32) (i32.add (call $dead1) (i32.const 1)))
      (func (export "_start") (result i32)
        (i32.add (global.get $started)
          (i32.add (call_indirect (type $t) (i32.const 0))
                   (call_ref $t (global.get $g))))))""")
    dce_elf = tmp / "dce_live.elf"
    run([aot, str(live_dce), "--backend", "x64", "-o", str(dce_elf)])
    run([str(dce_elf)], expect=42)

    # Hand-crafted Wasm with valid exported _start (func 0) and type-invalid dead func 1 (i64 return in i32 func).
    bad_dead = tmp / "bad_dead.wasm"
    bad_dead.write_bytes(bytes([
        0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00,
        0x01, 0x05, 0x01, 0x60, 0x00, 0x01, 0x7f,              # type 0: () -> i32
        0x03, 0x03, 0x02, 0x00, 0x00,                          # 2 funcs of type 0
        0x07, 0x0a, 0x01, 0x06, *b"_start", 0x00, 0x00,        # export "_start" = func 0
        0x0a, 0x0b, 0x02,
          0x04, 0x00, 0x41, 0x00, 0x0b,                        # func 0: i32.const 0; end
          0x04, 0x00, 0x42, 0x00, 0x0b,                        # func 1 (dead!): i64.const 0; end (INVALID!)
    ]))
    bad_out = tmp / "bad_dead.elf"
    res = subprocess.run([aot, str(bad_dead), "--backend", "x64", "-o", str(bad_out)], capture_output=True, text=True)
    assert res.returncode != 0 and not bad_out.exists(), f"invalid dead function was not rejected: {res}"

    # Cross the parallel threshold with actual dead bodies. The output
    # should stay small and every worker must still reject invalid code.
    unused = "(func (result i32) " + "(drop (i32.const 1)) " * 96 + "(i32.const 7))"
    dead = encode(conf, tmp, "parallel", "(module (func (export \"_start\") (result i32) (i32.const 42))" + unused * 256 + ")")
    assert dead.stat().st_size >= 65536
    run([aot, str(dead), "--backend", "x64", "--jobs", "2", "-o", str(dce_elf)])
    run([str(dce_elf)], expect=42)
    assert dce_elf.stat().st_size < 32768
    raw = dead.read_bytes()
    assert raw.endswith(bytes([0x41, 7, 0x0B]))
    dead.write_bytes(raw[:-3] + bytes([0x42, 7, 0x0B]))
    run([aot, str(dead), "--backend", "x64", "--jobs", "2", "-o", str(bad_out)], expect=1)
    assert not bad_out.exists()

    # 3. Compressed standalone ELF (> 8 KiB .text + .rodata) under default, --guard-pages, and --spectre-mitigations.
    big_funcs = "\n".join(
        f"(func $f{i} (param $x i32) (result i32) (i32.add (i32.mul (local.get $x) (i32.const {(i*7+3)|1})) (i32.const {i})))"
        for i in range(180)
    )
    big_calls = " ".join(f"(local.set $s (i32.xor (local.get $s) (call $f{i} (local.get $s))))" for i in range(180))
    big_wasm = encode(conf, tmp, "big_comp", f"""(module
      (memory 1 1)
      (data (i32.const 0) "compressed-elf-rodata-payload-0123456789abcdef")
      {big_funcs}
      (func (export "_start") (result i32)
        (local $s i32)
        (local.set $s (i32.load8_u (i32.const 0)))
        {big_calls}
        (i32.and (local.get $s) (i32.const 127))))""")
    want_exit = int(run([cli, "run", str(big_wasm), "_start"]).stdout.strip()[4:-1])
    for flags in (["--cdylib"], ["--debug-info"], ["--backend", "c"], ["--pgo-gen", str(tmp / "profile")]):
        run([aot, str(big_wasm), "--compress", *flags, "-o", str(tmp / "invalid")], expect=2)
    for tag, flags in [("def", []), ("guard", ["--guard-pages"]), ("spectre", ["--spectre-mitigations"]), ("small", ["--opt-size"])]:
        plain = tmp / f"plain_{tag}.elf"
        run([aot, str(big_wasm), "--backend", "x64", *flags, "-o", str(plain)])
        run([str(plain)], expect=want_exit)
        assert struct.unpack_from("<H", plain.read_bytes(), 56)[0] > 1
        exe = tmp / f"big_comp_{tag}.elf"
        run([aot, str(big_wasm), "--backend", "x64", "--compress", *flags, "-o", str(exe)])
        assert exe.stat().st_size < plain.stat().st_size
        data = exe.read_bytes()
        assert data[:4] == b"\x7fELF"
        phoff, = struct.unpack_from("<Q", data, 32)
        phent, phnum = struct.unpack_from("<HH", data, 54)
        loads = [struct.unpack_from("<IIQQQQQQ", data, phoff + i * phent) for i in range(phnum)]
        # Verify strict W^X (single compressed RX PT_LOAD, never PF_W|PF_X).
        assert phnum == 1 and loads[0][0] == 1 and loads[0][1] == 5, (tag, phnum, loads)
        run([str(exe)], expect=want_exit)

    # 4. Compressed standalone AArch64 ELF (single RX PT_LOAD, strictly smaller; execute under qemu-aarch64 if present).
    plain_a64 = tmp / "plain_a64.elf"
    comp_a64 = tmp / "comp_a64.elf"
    run([aot, str(big_wasm), "--backend", "aarch64", "-o", str(plain_a64)])
    run([aot, str(big_wasm), "--backend", "aarch64", "--compress", "-o", str(comp_a64)])
    assert comp_a64.stat().st_size < plain_a64.stat().st_size
    adata = comp_a64.read_bytes()
    assert adata[:4] == b"\x7fELF" and struct.unpack_from("<H", adata, 18)[0] == 183
    aphoff, = struct.unpack_from("<Q", adata, 32)
    aphent, aphnum = struct.unpack_from("<HH", adata, 54)
    aloads = [struct.unpack_from("<IIQQQQQQ", adata, aphoff + i * aphent) for i in range(aphnum)]
    assert aphnum == 1 and aloads[0][0] == 1 and aloads[0][1] == 5, (aphnum, aloads)
    qemu_a64 = shutil.which("qemu-aarch64")
    if qemu_a64:
        run([qemu_a64, str(plain_a64)], expect=want_exit)
        run([qemu_a64, str(comp_a64)], expect=want_exit)
        # 5. AArch64 fused comparison peepholes must not treat unary i64.eqz (0x50) as a binary compare.
        eqz_wasm = encode(conf, tmp, "a64_i64_eqz", """(module
          (func $check (param $a i64) (param $b i64) (result i32)
            (local $s i32) (local $i i32)
            (loop $lp
              (local.set $s (i32.add (local.get $s) (i64.eqz (local.get $a))))
              (local.set $s (i32.add (local.get $s) (i64.eqz (local.get $b))))
              (if (i64.eqz (local.get $b)) (then (local.set $s (i32.add (local.get $s) (i32.const 10)))))
              (local.set $i (i32.add (local.get $i) (i32.const 1)))
              (br_if $lp (i32.lt_u (local.get $i) (i32.const 3))))
            (local.get $s))
          (func (export "_start")
            (if (i32.ne (call $check (i64.const 5) (i64.const 0)) (i32.const 33)) (then (unreachable)))
            (if (i32.ne (call $check (i64.const 0) (i64.const 9)) (i32.const 3)) (then (unreachable)))))""")
        for extra, tag in (([], "def"), (["--compress"], "comp")):
            exe_a64 = tmp / f"a64_i64_eqz_{tag}.elf"
            run([aot, str(eqz_wasm), "--backend", "aarch64", *extra, "-o", str(exe_a64)])
            run([qemu_a64, str(exe_a64)])


def check_compact_initializers(aot: str, conf: str, tmp: Path) -> None:
    targets = ["0"] * 8192
    targets[7] = targets[-1] = "1"
    sparse = " ".join(targets)
    targets[1024:4096] = ["1"] * 3072
    refs = ["$first"] * 4096
    refs[17] = "$second"
    # Odd edges, an unaligned destination, and a zero run overwriting live data.
    data = b"abc" + b"ab" * 2048 + b"RGBA" * 1024 + bytes(range(248, 256)) * 512 + b"xyz"
    payload = "".join(f"\\{b:02x}" for b in data)
    zeros = "\\00" * 256
    wasm = encode(conf, tmp, "compact", f"""(module
      (type $t (func (result i32)))
      (memory 1)
      (data (i32.const 5) "{payload}")
      (data (i32.const 256) "{zeros}")
      (table 4096 funcref)
      (func $first (type $t) i32.const 42)
      (func $second (type $t) i32.const 9)
      (elem (i32.const 0) {' '.join(refs)})
      (func $lookup (export "lookup") (param i32) (result i32)
        local.get 0 call_indirect (type $t))
      (func $read (export "read") (param i32) (result i32) local.get 0 i32.load8_u)
      (func (export "sparse") (param i32) (result i32)
        block block local.get 0 br_table {sparse} 0 end
          i32.const 1 return
        end i32.const 42)
      (func $pick (export "pick") (param i32) (result i32)
        block block local.get 0 br_table {' '.join(targets)} 0 end
          i32.const 1 return
        end i32.const 42)
      (func (export "_start") (result i32)
        i32.const 8191 call $pick i32.const 42 i32.ne if unreachable end
        i32.const 4104 call $read i32.const 82 i32.ne if unreachable end
        i32.const 4095 call $lookup))""")
    cmd = [aot, str(wasm), "--backend", "x64"]
    plain = tmp / "compact.elf"
    small = tmp / "compact-small.elf"
    run([*cmd, "-o", str(plain)])
    run([*cmd, "--compress", "-o", str(small)])
    assert small.stat().st_size < plain.stat().st_size < 16384
    for exe in (plain, small):
        run([str(exe)], expect=42)
    lib = tmp / "compact.so"
    run([*cmd, "--cdylib", "-o", str(lib)])
    assert lib.stat().st_size < 16384
    for index in (0, 7, 18, 4095):
        assert call_cdylib_i32(lib, "lookup", index) == (0, 42)
    assert call_cdylib_i32(lib, "lookup", 17) == (0, 9)
    for index in (7, 8191):
        assert call_cdylib_i32(lib, "sparse", index) == (0, 42)
    for index in (0, 8, 1024, 4095, 8192, -1):
        assert call_cdylib_i32(lib, "sparse", index) == (0, 1)
    for index in (7, 1024, 4095, 8191):
        assert call_cdylib_i32(lib, "pick", index) == (0, 42)
    for index in (0, 8, 1023, 4096, 8190, 8192, -1):
        assert call_cdylib_i32(lib, "pick", index) == (0, 1)
    image = bytearray(5) + data + bytes(1)
    image[256:512] = bytes(256)
    for edge in (5, 8, 256, 512, 4104, 8200, 12296, len(image) - 1):
        for index in range(edge - 1, min(edge + 2, len(image))):
            assert call_cdylib_i32(lib, "read", index) == (0, image[index])


def check_global_snapshots(aot: str, conf: str, tmp: Path) -> None:
    # Only the last snapshot reaches the addition. A later write to the global
    # must leave that saved value intact, and local.tee still produces a value.
    sizes = []
    for copies in (1, 128):
        saves = "global.get $g local.set $saved " * copies
        wasm = encode(conf, tmp, f"snapshots-{copies}", f"""(module
          (global $g (mut i32) (i32.const 37))
          (func (export "_start") (result i32) (local $saved i32) (local $dead i32)
            {saves}
            i32.const 5 global.set $g
            global.get $g local.tee $dead
            local.get $saved i32.add))""")
        exe = tmp / f"snapshots-{copies}"
        run([aot, str(wasm), "--backend", "x64", "-o", str(exe)])
        run([str(exe)], expect=42)
        sizes.append(exe.stat().st_size)
    assert sizes[0] == sizes[1], sizes


def check_loop_carried_local(aot: str, conf: str, tmp: Path) -> None:
    wasm = encode(conf, tmp, "loop_carried", """(module (memory 1)
      (func (export "_start") (result i32) (local $i i32) (local $prev i32) (local $t i32)
        loop
          local.get $prev local.set $t
          local.get $i local.set $prev
          local.get $i i32.const 2 i32.shl
          local.get $i i32.const 2 i32.shl i32.load i32.store
          local.get $i i32.const 1 i32.add local.tee $i i32.const 33 i32.lt_u br_if 0
        end local.get $t))""")
    for cpu in ("generic", "native"):
        exe = tmp / f"loop_carried-{cpu}"
        run([aot, str(wasm), "--backend", "x64", "--target-cpu", cpu, "-o", str(exe)])
        run([str(exe)], expect=31)


def check_backward_copies(aot: str, conf: str, tmp: Path) -> None:
    # A one-byte shift requires each block to be loaded before it is stored.
    # Keep vector data live across the copy and check both untouched edges.
    data = "".join(f"\\{i:02x}" for i in range(160))
    wasm = encode(conf, tmp, "backward", f"""(module
      (type $t (func (result i32)))
      (memory 1)
      (data (i32.const 0) "{data}")
      (func (export "copy") (param $n i32) (result i32) (local $i i32)
        i32.const 0 v128.load
        i32.const 1 i32.const 0 local.get $n memory.copy
        i8x16.extract_lane_u 1 i32.const 1 i32.ne if unreachable end
        i32.const 0 i32.load8_u if unreachable end
        local.get $n i32.load8_u offset=1
        local.get $n i32.const 1 i32.add i32.ne if unreachable end
        block loop
          local.get $i local.get $n i32.ge_u br_if 1
          local.get $i i32.load8_u offset=1 local.get $i i32.ne if unreachable end
          local.get $i i32.const 1 i32.add local.set $i br 0
        end end local.get $i)
      (table 6 funcref)
      (func $a (type $t) i32.const 11)
      (func $b (type $t) i32.const 22)
      (elem (i32.const 0) $a $b $a $b $a $b)
      (func (export "table") (param i32) (result i32)
        i32.const 1 i32.const 0 i32.const 5 table.copy
        local.get 0 call_indirect (type $t)))""")
    for mode, flags in (("normal", []), ("guarded", ["--spectre-mitigations"])):
        lib = tmp / f"backward-{mode}.so"
        run([aot, str(wasm), "--backend", "x64", "--cdylib", *flags, "-o", str(lib)])
        for n in (0, 1, 2, 15, 16, 17, 31, 32, 63, 64, 65, 79, 80, 81, 127, 128, 129):
            assert call_cdylib_i32(lib, "copy", n) == (0, n), (mode, n)
        for i, value in enumerate((11, 11, 22, 11, 22, 11)):
            assert call_cdylib_i32(lib, "table", i) == (0, value), (mode, i)


def check_fused_if_locals(aot: str, conf: str, tmp: Path) -> None:
    # Four bodies select the optimized calling convention. Keep more locals
    # live than fit in pinned registers across a trap that is never taken.
    for name, condition in (
        ("bitwise", "i32.const 0 i32.load i32.const 4 i32.load i32.or"),
        ("float", "f64.const 1 f64.const 2 f64.gt"),
    ):
        wasm = encode(conf, tmp, f"fused-if-{name}", f"""(module
          (func) (func) (func) (memory 1)
          (func (export "_start") (local {"i32 " * 10})
            {" ".join(f"i32.const {i + 1} local.set {i}" for i in range(10))}
            {condition} if unreachable end
            i32.const 0
            {" ".join(f"local.get {i} i32.add" for i in range(10))}
            i32.const 55 i32.ne if unreachable end))""")
        exe = wasm.with_suffix(".elf")
        run([aot, str(wasm), "--backend", "x64", "-o", str(exe)])
        run([str(exe)])


def check_cold_call_args(aot: str, conf: str, tmp: Path) -> None:
    # br_table keeps both calls out of the inliner. The later argument
    # must survive loading 77 into the first argument register.
    wasm = encode(conf, tmp, "cold-args", """(module (func)
      (func $check (param i32 i32)
        (block i32.const 0 br_table 0)
        local.get 0 i32.const 77 i32.ne if unreachable end
        local.get 1 i32.const 42 i32.ne if unreachable end)
      (func $pass (param i32) (local i32)
        (block i32.const 0 br_table 0)
        local.get 0 i32.const 255 i32.and local.set 1
        block
          local.get 1 i32.const 15 i32.eq br_if 0
          i32.const 77 local.get 1 call $check
        end)
      (func (export "_start") i32.const 42 call $pass))""")
    exe = wasm.with_suffix(".elf")
    run([aot, str(wasm), "--backend", "x64", "-o", str(exe)])
    run([str(exe)])


def check_tail_calls_and_views(aot: str, conf: str, tmp: Path) -> None:
    """Tail calls keep callers' registers in serial and parallel builds; array views keep both layouts."""
    live = range(1, 13)
    sets = " ".join(f"(local.set {i} (i64.mul (local.get 0) (i64.const {i * 7 + 1})))" for i in live)
    total = "(i64.const 0)"
    for i in live:
        total = f"(i64.add {total} (local.get {i}))"
    want = sum(i * 7 + 1 for i in live)
    # A view is lane 0 = data, lane 1 = length at P+16. A nonzero tag at P+40
    # sends it through $slow instead. The site number selects the message there.
    view = lambda p, c, site: f"""(if (result v128) (i64.eqz (i64.load offset=40
        (local.tee $t (i64.add (local.get {p}) (i64.const {c})))))
        (then (v128.load offset=16 (local.get $t)))
        (else (call $slow (local.get $t) (i32.const {site}))))"""
    reads, checks = [], []
    for n, (c, site) in enumerate(((0, 1), (48, 2), (400, 3), (400, 40000), (70000, 5), (4096, 6))):
        for kind, get in (("item", """(if (i64.ge_u (local.get $i) (i64x2.extract_lane 1 (local.tee $v VIEW)))
                              (then (call $oob (i32.const 9)) (unreachable)))
                              (i64.load (i64.add (i64x2.extract_lane 0 (local.get $v))
                                                 (i64.shl (local.get $i) (i64.const 3))))"""),
                          ("len", "(i64x2.extract_lane 1 VIEW)"), ("ptr", "(i64x2.extract_lane 0 VIEW)")):
            name = f"${kind}{n}"
            reads.append(f"""(func {name} (param $p i64) (param $i i64) (param $k i64) (result i64)
                (local $t i64) (local $v v128)
                (block (br_table 0 (i32.const 0)))
                (i64.add (i64.mul (local.get $k) (local.get $p))
                  (i64.add (local.get $i) {get.replace("VIEW", view("$p", c, site))
                                            if kind != "item" else "(call $get" + str(n) + " (local.get $p) (local.get $i))"})))""")
            if kind == "item":
                reads.append(f"""(func $get{n} (param $p i64) (param $i i64) (result i64) (local $t i64) (local $v v128)
                    {get.replace("VIEW", view("$p", c, site))})""")
        for tag in (0, 1):
            head = 131072 + 1024 * n
            base = head - c
            data = 8192 + 64 * n
            checks.append(f"""(i64.store (i64.const {head + 40}) (i64.const {tag}))
                (v128.store (i64.const {head + 16}) (v128.const i64x2 {data} 3))
                (v128.store (i64.const {head + 64}) (v128.const i64x2 {data + 8} 2))
                (i64.store (i64.const {data + 8}) (i64.const {100 + n}))
                (i64.store (i64.const {data + 16}) (i64.const {200 + n}))""")
            item = (200 if tag else 100) + n
            for call, value in ((f"$item{n}", item), (f"$len{n}", 3 - tag), (f"$ptr{n}", data + 8 * tag)):
                checks.append(f"""(if (i64.ne (call {call} (i64.const {base}) (i64.const 1) (i64.const 3))
                    (i64.const {3 * base + 1 + value})) (then unreachable))""")
    pad = " ".join(f"(func (param i64) (result i64) (i64.add (local.get 0) (i64.const {i})))" for i in range(20))
    wasm = encode(conf, tmp, "tails", f"""(module
      (import "goose" "write" (func $write (param i64 i32)))
      (import "goose" "exit" (func $exit (param i32)))
      (memory i64 4)
      (data (i64.const 64) "ok\\n")
      (func $slow (param $t i64) (param $site i32) (result v128) (local i64 i64 i64 i64)
        (block (br_table 0 (i32.const 0)))
        (if (i32.eqz (local.get $site)) (then unreachable))
        (v128.load offset=64 (local.get $t)))
      (func $oob (param i32) (call $exit (i32.add (local.get 0) (i32.const 30))))
      {" ".join(reads)}
      ;; The import may use any register once this frame is gone.
      (func $say (param i64) (if (i64.ne (local.get 0) (i64.const 0))
          (then (return_call $write (i64.const 64) (i32.const 3)))) (nop))
      (func $even (param i64) (result i64) (if (result i64) (i64.eqz (local.get 0)) (then (i64.const 1))
          (else (return_call $odd (i64.sub (local.get 0) (i64.const 1))))))
      (func $odd (param i64) (result i64) (if (result i64) (i64.eqz (local.get 0)) (then (i64.const 0))
          (else (return_call $even (i64.sub (local.get 0) (i64.const 1))))))
      ;; Seven scalars have no register entry, so $narrow loses its own as well.
      (func $wide (param i64 i64 i64 i64 i64 i64 i64) (result i64)
          (if (result i64) (i64.eqz (local.get 0)) (then (local.get 6))
            (else (return_call $narrow (i64.sub (local.get 0) (i64.const 1)) (i64.add (local.get 6) (i64.const 2))))))
      (func $narrow (param i64 i64) (result i64)
          (return_call $wide (local.get 0) (i64.const 1) (i64.const 2) (i64.const 3) (i64.const 4) (i64.const 5) (local.get 1)))
      (func $calls_narrow (param i64) (result i64) (return_call $narrow (local.get 0) (i64.const 5)))
      (func $live (param i64) (result i64) (local {"i64 " * 12})
        {sets}
        (call $say (local.get 0))
        (local.set 1 (i64.add (local.get 1) (i64.sub (call $calls_narrow (i64.const 1000000)) (i64.const 2000005))))
        (local.set 2 (i64.add (local.get 2) (i64.sub (call $even (i64.const 10000000)) (i64.const 1))))
        {total})
      {pad}
      (func (export "_start")
        {" ".join(checks)}
        (if (i64.ne (call $live (i64.const 1)) (i64.const {want})) (then unreachable))
        (drop (call $item0 (i64.const 131072) (i64.const 2) (i64.const 0)))
        unreachable))""")
    # A custom section takes the same module over the parallel threshold.
    large = tmp / "tails-large.wasm"
    large.write_bytes(wasm.read_bytes() + b"\0\x80\x80\x08" + bytes(131072))
    sizes = {}
    for src in (wasm, large):
        for flags in ([], ["--jobs", "4"], ["--opt-size"], ["--baseline"], ["--guard-pages"], ["--spectre-mitigations"]):
            exe = tmp / "tails.elf"
            run([aot, str(src), "--backend", "x64", *flags, "-o", str(exe)])
            res = run([str(exe)], expect=39)  # $oob: index 2 of the 2-item slow view
            assert res.stdout == "ok\n", (src.name, flags, res.stdout)
            sizes[src.name, *flags] = exe.stat().st_size

    # The view's bounds check covers a base past the end of memory.
    far = encode(conf, tmp, "view-far", """(module (memory i64 1)
      (func $slow (param i64 i32) (result v128) (block (br_table 0 (i32.const 0))) (v128.const i64x2 0 0))
      (func $f (param i64) (result i64) (local $t i64)
        (block (br_table 0 (i32.const 0)))
        (i64x2.extract_lane 1 (if (result v128) (i64.eqz (i64.load offset=40
            (local.tee $t (i64.add (local.get 0) (i64.const 48)))))
          (then (v128.load offset=16 (local.get $t)))
          (else (call $slow (local.get $t) (i32.const 1))))))
      (func (export "_start") (if (i64.ne (call $f (i64.const 65440)) (i64.const 0)) (then unreachable))
        (drop (call $f (i64.const ADDR)))))""".replace("ADDR", "65441"))
    for addr in (65441, 65488, 65536, 1 << 40, -48, -49):
        text = (tmp / "view-far.wat").read_text().replace("i64.const 65441", f"i64.const {addr}")
        src = encode(conf, tmp, "view-far-case", text)
        for flags in ([], ["--opt-size"], ["--guard-pages"]):
            exe = tmp / "far.elf"
            run([aot, str(src), "--backend", "x64", *flags, "-o", str(exe)])
            res = subprocess.run([str(exe)], capture_output=True, text=True, timeout=60)
            # -48 wraps to address 0, which is in bounds.
            assert (res.returncode == 0) == (addr == -48), (addr, flags, res)


def check_large_library_limit(aot: str, conf: str, tmp: Path) -> None:
    # A 1 TiB limit is only a reservation, so it must not be charged against RAM.
    if Path("/proc/sys/vm/overcommit_memory").read_text().strip() == "2":
        return
    wasm = encode(conf, tmp, "limit", """(module (memory (export "memory") i64 2)
        (func (export "f") (result i32) (i32.store (i64.const 100000) (i32.const 42)) (i32.load (i64.const 100000))))""")
    for flags in ([], ["--guard-pages"]):
        so = tmp / f"limit{len(flags)}.so"
        run([aot, str(wasm), "--cdylib", *flags, "-o", str(so)])
        lib = ctypes.CDLL(str(so))
        lib.wtime_aot_new.argtypes = [ctypes.c_void_p, ctypes.c_void_p, ctypes.c_uint64, ctypes.POINTER(ctypes.c_uint8)]
        lib.wtime_aot_new.restype = ctypes.c_void_p
        lib.wtime_aot_drop.argtypes = [ctypes.c_void_p]
        trap = ctypes.c_uint8(0)
        inst = lib.wtime_aot_new(None, None, 1 << 24, ctypes.byref(trap))
        assert inst, (flags, trap.value)
        lib.wtime_aot_drop(inst)


def check_scalar_trunc(aot: str, conf: str, tmp: Path) -> None:
    """Conversions to signed i64 at their limits, with seven live locals around them."""
    funcs, checks, traps = [], [], []
    top = 1 << 63
    keep = " ".join(f"(local.set {n} (i64.mul (local.get 1) (i64.const {n})))" for n in range(2, 9))
    total = "(local.get 2)"
    for n in range(3, 9):
        total = f"(i64.add {total} (local.get {n}))"
    for f, fmt, i, below, above in (("f64", "d", "i64", 0x43dfffffffffffff, 0xc3e0000000000001),
                                    ("f32", "f", "i32", 0x5effffff, 0xdf000001)):
        for op in ("trunc", "trunc_sat"):
            funcs.append(f"""(func ${op}_{f} (param {f} i64) (result i64) {"(local i64)" * 7} {keep}
                (i64.add (i64.{op}_{f}_s (local.get 0)) (i64.sub {total} (i64.mul (local.get 1) (i64.const 35)))))""")
        bits = [struct.unpack("<Q" if fmt == "d" else "<I", struct.pack("<" + fmt, value))[0]
                for value in (0.0, -0.0, 1.75, -1.75, 2.0**40, -2.0**40, 2.0**63, -2.0**63, 2.0**100,
                              float("inf"), float("-inf"), float("nan"))] + [below, above]
        for b in bits:
            x = struct.unpack("<" + fmt, b.to_bytes(struct.calcsize(fmt), "little"))[0]
            arg = f"({f}.reinterpret_{i} ({i}.const {b}))"
            want = 0 if x != x else top - 1 if x >= top else -top if x < -top else int(x)
            ops = ["trunc_sat"]
            if -top <= x < top:
                ops.append("trunc")
            else:
                traps.append(("invalid integer conversion" if x != x else "integer overflow",
                              f"(module (func (export \"_start\") (drop (i64.trunc_{f}_s {arg}))))"))
            for op in ops:
                checks.append(f"""(if (i64.ne (call ${op}_{f} {arg} (i64.const 123456789))
                    (i64.const {want})) (then unreachable))""")
    wasm = encode(conf, tmp, "scalar_trunc", f"""(module {" ".join(funcs)}
        (func (export "_start") {" ".join(checks)}))""")
    exe = tmp / "scalar_trunc"
    run([aot, str(wasm), "--backend", "x64", "-o", str(exe)])
    run([str(exe)])
    for n, (message, module) in enumerate(traps):
        wasm = encode(conf, tmp, f"scalar_trunc_{n}", module)
        run([aot, str(wasm), "--backend", "x64", "-o", str(exe)])
        res = subprocess.run([str(exe)], capture_output=True, text=True, timeout=60)
        assert res.returncode == 1 and message in res.stderr, (
            f"expected '{message}': {res.returncode} {res.stderr!r}: {module}")


def check_stdin_sizes(aot: str, conf: str, tmp: Path) -> None:
    """Input around the size of one native read, copied in guest reads of 7001 bytes."""
    wasm = encode(conf, tmp, "stdin_sizes", """(module
        (import "wasi_snapshot_preview1" "fd_read" (func $read (param i32 i32 i32 i32) (result i32)))
        (import "wasi_snapshot_preview1" "fd_write" (func $write (param i32 i32 i32 i32) (result i32)))
        (memory (export "memory") 1)
        (func (export "_start")
          (i32.store (i32.const 0) (i32.const 64))
          (loop $next
            (i32.store (i32.const 4) (i32.const 7001))
            (if (call $read (i32.const 0) (i32.const 0) (i32.const 1) (i32.const 8)) (then unreachable))
            (if (i32.load (i32.const 8)) (then
              (i32.store (i32.const 4) (i32.load (i32.const 8)))
              (if (call $write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 12)) (then unreachable))
              (if (i32.ne (i32.load (i32.const 8)) (i32.load (i32.const 12))) (then unreachable))
              (br $next))))))""")
    exe = tmp / "stdin_sizes"
    run([aot, str(wasm), "--backend", "x64", "-o", str(exe)])
    data = bytes((i * i + (i >> 8)) & 255 for i in range(50000))
    for size in (0, 1, 24575, 24576, 24577, 50000):
        res = subprocess.run([str(exe)], input=data[:size], capture_output=True, timeout=60)
        assert res.returncode == 0 and res.stdout == data[:size], f"stdin of {size} bytes: {res.returncode} {len(res.stdout)}"


def many_locals_module(seed: int) -> str:
    """A random function with hundreds of i32 and f32 locals, and the result it must return."""
    rng = random.Random(seed)
    ints, floats = 700, 200
    mask = 0xffffffff
    # The end reads a fifth of the locals, so most values die in their block.
    body = []
    values = [0] * ints
    reals = [0.0] * floats

    def constant(value: int) -> str:
        return f"(i32.const {value})"

    def straight(count: int) -> list[str]:
        out = []
        near = [rng.randrange(ints) for _ in range(6)]
        for _ in range(count):
            a, b = rng.choice(near), rng.choice(near) if rng.random() < .7 else rng.randrange(ints)
            to = rng.randrange(ints) if rng.random() < .5 else rng.choice(near)
            name, fn = rng.choice([("add", lambda x, y: x + y), ("sub", lambda x, y: x - y),
                                   ("mul", lambda x, y: x * y), ("xor", lambda x, y: x ^ y)])
            how = rng.randrange(10)
            if how == 0:
                f, g = rng.randrange(floats), rng.randrange(floats)
                k = rng.randrange(1, 99)
                out.append(("real", f, g, k, f"(local.set {ints + f} (f32.add (f32.mul (local.get {ints + g}) "
                            f"(f32.const 0.25)) (f32.convert_i32_u (i32.and (local.get {a}) (i32.const {k})))))", a))
            elif how == 1:
                # A bounds check that never fails, and one whose arm reads a local.
                out.append(("none", f"(if (i32.gt_u (i32.and (local.get {a}) (i32.const 255)) (i32.const 255)) "
                            "(then unreachable))"))
                out.append(("none", f"(if (i32.gt_u (i32.and (local.get {b}) (i32.const 15)) (i32.const 15)) "
                            f"(then (i32.store (i32.const 0) (local.get {to})) unreachable))"))
            elif how == 2:
                out.append(("none", "(memory.copy (i32.const 64) (i32.const 0) (i32.and (local.get "
                            f"{a}) (i32.const 63)))"))
            elif how == 3:
                out.append(("int", to, a, b, lambda x, y: x * 3 + y,
                            f"(local.set {to} (call $mix (local.get {a}) (local.get {b})))"))
            else:
                out.append(("int", to, a, b, fn, f"(local.set {to} (i32.{name} (local.get {a}) (local.get {b})))"))
            near[rng.randrange(6)] = to
        return out

    def execute(steps: list) -> None:
        for step in steps:
            if step[0] == "int":
                values[step[1]] = step[4](values[step[2]], values[step[3]]) & mask
            elif step[0] == "real":
                reals[step[1]] = struct.unpack("f", struct.pack("f", struct.unpack("f", struct.pack(
                    "f", reals[step[2]] * .25))[0] + float(values[step[5]] & step[3])))[0]

    def text(steps: list) -> str:
        return " ".join(step[-1] if step[0] != "real" else step[4] for step in steps)

    for l in range(0, ints, 3):
        value = rng.getrandbits(32)
        values[l] = value
        body.append(f"(local.set {l} {constant(value)})")
    for n in range(60):
        first, second = straight(rng.randrange(2, 30)), straight(rng.randrange(2, 30))
        cond = rng.randrange(ints)
        kind = rng.randrange(3)
        if kind == 0:
            body.append(f"(if (i32.and (local.get {cond}) (i32.const 1)) (then {text(first)}) (else {text(second)}))")
            execute(first if values[cond] & 1 else second)
        elif kind == 1:
            count, i = rng.randrange(1, 5), ints + floats
            body.append(f"(local.set {i} (i32.const {count})) (loop $l{n} {text(first)} "
                        f"(br_if $l{n} (local.tee {i} (i32.sub (local.get {i}) (i32.const 1)))) ) {text(second)}")
            for _ in range(count):
                execute(first)
            execute(second)
        else:
            body.append(f"(block $b{n} {text(first)} (br_if $b{n} (i32.and (local.get {cond}) (i32.const 2))) {text(second)})")
            execute(first)
            if not values[cond] & 2:
                execute(second)
    checks = [f"(if (i32.ne (local.get {l}) {constant(values[l])}) (then unreachable))" for l in range(0, ints, 5)]
    checks += [f"(if (i32.ne (i32.reinterpret_f32 (local.get {ints + l})) "
               f"{constant(struct.unpack('<I', struct.pack('<f', reals[l]))[0])}) (then unreachable))" for l in range(0, floats, 4)]
    return f"""(module (memory 1)
        (func $mix (param i32 i32) (result i32) (local i32) (local.set 2 (i32.const 3))
          (loop $l (local.set 1 (i32.add (local.get 1) (local.get 0)))
            (br_if $l (local.tee 2 (i32.sub (local.get 2) (i32.const 1))))) (local.get 1))
        (func (export "_start") (local {"i32 " * ints} {"f32 " * floats} i32) {" ".join(body)} {" ".join(checks)}))"""


def check_many_locals(aot: str, conf: str, tmp: Path) -> None:
    """More locals than one word of liveness holds, alive within a block and across blocks and loops."""
    exe = tmp / "many_locals"
    for seed in range(8):
        wasm = encode(conf, tmp, f"many_locals_{seed}", many_locals_module(seed))
        run([aot, str(wasm), "--backend", "x64", "-o", str(exe)])
        run([str(exe)])


def check_sums_of_results(aot: str, conf: str, tmp: Path) -> None:
    # Reordering the sum across two calls must not split the definitions
    # of the second call. Exercise results in registers and on the stack.
    for n in (4, 6):
        types = "i32 " * n
        rest = " ".join(f"i32.const {i}" for i in range(1, n))
        adds = "i32.add " * (n - 1)
        expected = 3 + 4 + 2 * sum(range(1, n))
        wasm = encode(conf, tmp, "result-sum", f"""(module (memory 1)
          (func $parts (param i32) (result {types}) local.get 0 {rest})
          (func (export "_start")
            i32.const 3 call $parts {adds}
            i32.const 4 call $parts {adds}
            i32.add i32.const {expected} i32.ne if unreachable end))""")
        counts = tmp / "result-sum.counts"
        exe = tmp / "result-sum"
        for extra in ([], ["--count-blocks", counts], ["--block-counts", counts]):
            run([aot, wasm, "--whole-program", "--unsafe-no-memory-checks", "--optimize", *extra, "-o", exe])
            run([exe])


def check_stack_params(aot: str, conf: str, tmp: Path) -> None:
    """Arguments on the stack are changed in place, then results and tail call arguments take their space."""
    mask = 0xffffffff

    def wide(p: list[int], turns: int, n: int) -> list[int]:
        count, p = len(p), list(p)
        for _ in range(turns):
            for k in range(count):
                p[k] = (p[k] * 3 + p[(k + 5) % count]) & mask
        if n > 0:
            return wide(p[1:12] if count == 14 else p[::-1] + p[:3], 2, n - 1)
        return [p[-1], p[0], sum(p) & mask, p[count // 2], p[1]]

    funcs = []
    for count in (11, 14):
        n, turns, vector, real, spare = count, count + 1, count + 2, count + 3, count + 4
        gets = [f"(local.get {k})" for k in range(count)]
        steps = " ".join(f"(local.set {k} (i32.add (i32.mul {gets[k]} (i32.const 3)) {gets[(k + 5) % count]}))"
                         for k in range(count))
        # Locals that are read after the loop make the frame larger than one byte reaches.
        keep = " ".join(f"(local.set {spare + k} (i32.add {gets[k % count]} (i32.const {k})))" for k in range(24))
        kept = " ".join(f"(if (i32.ne (local.get {spare + k}) (i32.add (local.get {spare + k % count}) "
                        f"(i32.const {k - k % count}))) (then unreachable))" for k in range(24))
        args = gets[1:12] if count == 14 else gets[::-1] + gets[:3]
        total = gets[0]
        for get in gets[1:]:
            total = f"(i32.add {total} {get})"
        funcs.append(f"""(func $wide{count} (param {"i32 " * (count + 2)} v128 f64) (result i32 i32 i32 i32 i32)
            (local {"i32 " * 24}) {keep}
            (loop $l {steps} (br_if $l (local.tee {turns} (i32.sub (local.get {turns}) (i32.const 1)))))
            {kept}
            (if (i32.ne (i32x4.extract_lane 2 (local.get {vector})) (i32.const 77)) (then unreachable))
            (if (f64.ne (local.get {real}) (f64.const 2.5)) (then unreachable))
            (if (i32.gt_s (local.get {n}) (i32.const 0))
              (then (return_call $wide{25 - count} {" ".join(args)} (i32.sub (local.get {n}) (i32.const 1))
                (i32.const 2) (local.get {vector}) (local.get {real}))))
            {gets[-1]} {gets[0]} {total} {gets[count // 2]} {gets[1]})""")
    checks = []
    for n in range(4):
        given = [(k + 1) * 0x01234567 + n & mask for k in range(14)]
        for value in reversed(wide(given, 3, n)):
            checks.append(value)
        call = " ".join(f"(i32.const {v})" for v in given)
        checks[-5:] = [f"(call $wide14 {call} (i32.const {n}) (i32.const 3) (v128.const i32x4 1 2 77 4) (f64.const 2.5))"
                       + " ".join(f"(if (i32.ne (i32.const {v})) (then unreachable))" for v in checks[-5:])]
    wasm = encode(conf, tmp, "stack_params", f"""(module {" ".join(funcs)}
        (func (export "_start") {" ".join(checks)}))""")
    exe = tmp / "stack_params"
    for flags in ([], ["--opt-size"], ["--baseline"]):
        run([aot, str(wasm), "--backend", "x64", *flags, "-o", str(exe)])
        run([str(exe)])


def check_vector_args(aot: str, conf: str, tmp: Path) -> None:
    """More vector and float arguments than there are scratch registers keep their values."""
    exe = tmp / "vector_args"
    kinds = {
        "v128": (lambda k: f"(v128.const i32x4 {k} {k} {k} {k})", lambda k, get: f"(i32x4.extract_lane 0 {get})"),
        "f64": (lambda k: f"(f64.add (local.get 0) (f64.const {k}))", lambda k, get: f"(i32.trunc_f64_s {get})"),
        "f32": (lambda k: f"(f32.add (f32.demote_f64 (local.get 0)) (f32.const {k}))",
                lambda k, get: f"(i32.trunc_f32_s {get})"),
    }
    for types in ("v128 v128 f64 f64 v128", "v128 f64 v128 f32 v128 f64", "f64 f64 f64 f64 v128 v128 v128",
                  "v128 v128 v128 v128 f64 f32"):
        types = types.split()
        args = " ".join(kinds[t][0](k + 1) for k, t in enumerate(types))
        same = " ".join(f"(if (i32.ne {kinds[t][1](k, f'(local.get {k})')} (i32.const {k + 1})) (then unreachable))"
                        for k, t in enumerate(types))
        wasm = encode(conf, tmp, "vector_args", f"""(module (type $t (func (param {" ".join(types)}) (result i32)))
            (table 1 funcref) (elem (i32.const 0) func $callee)
            (func $callee (type $t) {same} (i32.const 1))
            (func $direct (param f64) (result i32) (call $callee {args}))
            (func $indirect (param f64) (result i32) (call_indirect (type $t) {args} (i32.const 0)))
            (func (export "_start")
              (if (i32.ne (i32.add (call $direct (f64.const 0)) (call $indirect (f64.const 0))) (i32.const 2))
                (then unreachable))))""")
        for flags in ([], ["--opt-size"], ["--baseline"]):
            run([aot, str(wasm), "--backend", "x64", *flags, "-o", str(exe)])
            run([str(exe)])


def check_float_select(aot: str, conf: str, tmp: Path) -> None:
    funcs, checks = [], []
    for width, fmt, bits in (
        (32, "f", [0, 0x80000000, 0x7fc01234, 0xff800123, 0x7f800000, 0xff800000, 0xbf800000]),
        (64, "d", [0, 1 << 63, 0x7ff8000012345678, 0xfff0000000001234,
                   0x7ff0000000000000, 0xfff0000000000000, 0xbff0000000000000]),
    ):
        f, i = f"f{width}", f"i{width}"
        values = [struct.unpack("<" + fmt, b.to_bytes(width // 8, "little"))[0] for b in bits]
        for op, reverse in (("lt", False), ("gt", False), ("lt", True), ("gt", True),
                            ("le", False), ("ge", False), ("tee", False), ("flag", False)):
            name = f"${f}_{op}_{int(reverse)}"
            expr = "local.get 0 local.get 1"
            if op == "flag":
                expr = f"local.get 0 {f}.neg local.get 1 {f}.neg local.get 2"
            elif op == "tee":
                expr += f" local.tee 3 local.get 3 local.get 0 {f}.gt"
            else:
                expr += f" local.get {int(reverse)} local.get {int(not reverse)} {f}.{op}"
            funcs.append(f"(func {name} (param {f} {f} i32) (result {i}) (local {f}) "
                         f"{expr} select {i}.reinterpret_{f})")
            for x, a in zip(bits, values):
                for y, b in zip(bits, values):
                    left, right = (b, a) if reverse else (a, b)
                    flag = int(x != 0)
                    cond = dict(lt=left < right, gt=left > right, le=a <= b, ge=a >= b,
                                tee=b > a, flag=flag)[op]
                    expected = x if cond else y
                    if op == "flag":
                        expected ^= 1 << (width - 1)
                    checks.append(f"""(if ({i}.ne (call {name}
                        ({f}.reinterpret_{i} ({i}.const {x})) ({f}.reinterpret_{i} ({i}.const {y}))
                        (i32.const {flag})) ({i}.const {expected})) (then unreachable))""")
        funcs.append(f"""(func $arith{width} (param {f} {f}) (result {f})
            local.get 0 local.get 1 {f}.sub local.get 0 local.get 1 {f}.div {f}.add
            local.get 0 local.get 1 {f}.mul {f}.add local.get 0 local.get 1 {f}.add {f}.sub)""")
        checks.append(f"""(if ({f}.ne (call $arith{width} ({f}.const 6) ({f}.const 2))
                              ({f}.const 11)) (then unreachable))""")
    wasm = encode(conf, tmp, "select", f"""(module {" ".join(funcs)}
        (func (export "_start") {" ".join(checks)}))""")
    for cpu in ("x86-64-v2", "native", "x86-64-v3"):
        exe = tmp / f"select-{cpu}"
        run([aot, str(wasm), "--backend", "x64", "--target-cpu", cpu, "-o", str(exe)])
        if cpu != "x86-64-v3":
            run([str(exe)])
        asm = run(["objdump", "-D", "-b", "binary", "-m", "i386:x86-64", str(exe)]).stdout
        for suffix in ("ss", "sd"):
            for op in ("min", "max", "add", "sub", "mul", "div"):
                assert op + suffix in asm, (cpu, op, suffix)
                if cpu != "native":
                    assert ("v" + op + suffix in asm) == (cpu == "x86-64-v3"), (cpu, op, suffix)


def check_loop_live_ranges(aot: str, conf: str, tmp: Path) -> None:
    # The final read of $x follows a closed child loop. Its value must
    # survive the rest of the parent, including the next sibling loop.
    siblings = "".join(f"(loop (local.set {i} (i32.add (local.get {i}) (local.get $sum))))"
                       for i in range(4, 132))
    wasm = encode(conf, tmp, "loop-live-ranges", f"""(module (memory 1)
      (func (export "run") (param $x i32) (result i32)
        (local $sum i32) (local $i i32) (local $j i32) (local {"i32 " * 128})
        (loop $outer
          (local.set $j (i32.const 2))
          (loop $inner
            (local.set $sum (i32.add (local.get $sum) (local.get $i)))
            (br_if $inner (local.tee $j (i32.sub (local.get $j) (i32.const 1)))))
          (local.set $sum (i32.add (local.get $sum) (local.get $x)))
          {siblings}
          (br_if $outer (i32.lt_u (local.tee $i (i32.add (local.get $i) (i32.const 1))) (i32.const 5))))
        (i32.add (local.get 4) (local.get 131))))""")
    for mode in ("default", "baseline"):
        so = tmp / f"loop-live-{mode}.so"
        flags = ["--baseline"] if mode == "baseline" else []
        run([aot, str(wasm), "--backend", "x64", "--cdylib", *flags, "-o", str(so)])
        inputs = (0, 1, 12345, 0xffffffff)
        assert run_library(so, inputs) == [(30 * x + 80) & 0xffffffff for x in inputs], mode


def check_loop_pins(aot: str, conf: str, tmp: Path) -> None:
    # Keep eight values live around a second nest that needs their registers.
    # An escaping branch or call must use the original allocation.
    init = " ".join(f"local.get {j} i32.const {j} i32.add local.set {j}" for j in range(1, 9))
    total = " ".join(f"local.get {j} i32.add" for j in range(1, 9))
    funcs = []
    for name, exit_op in (("nested", ""), ("jump", "br $exit"), ("cond", "i32.const 1 br_if $exit"),
                          ("table", "local.get 0 br_table $exit $exit"), ("call", "call $tick")):
        funcs.append(f"""(func (export "{name}") (param i32) (result i32)
          (local i32 i32 i32 i32 i32 i32 i32 i32) (local $i i32) (local $sum i32) (local $j i32)
          (loop $init (loop {init} {init}) local.get 1 i32.const 6 i32.lt_u br_if $init)
          (block $exit (loop $outer
            i32.const 2 local.set $j
            (loop $inner
              local.get $sum local.get $i i32.add i32.const 1 i32.add local.set $sum
              local.get $j i32.const 1 i32.sub local.tee $j br_if $inner)
            local.get 0 i32.load drop
            local.get $i i32.const 1 i32.add local.tee $i i32.const 2 i32.eq
            if {exit_op} end
            local.get $i i32.const 4 i32.lt_u br_if $outer))
          local.get $sum local.get $i i32.add {total})""")
    wasm = encode(conf, tmp, "loop-pins", f"""(module (memory 1) (func $tick)
        {" ".join(funcs)}
        (func (export "sparse") (param i32) (result i32)
          (local i32 i32 i32 i32 i32 i32 i32 i32) (local $i i32) (local $sum i32) (local $limit i32)
          (loop $init (loop {init} {init}) local.get 1 i32.const 6 i32.lt_u br_if $init)
          i32.const 100 local.set $limit
          (block (loop
            local.get $i local.get $limit i32.ge_u br_if 1
            local.get $i local.get 0 i32.eq if
              local.get $sum local.get $i i32.add local.set $sum
              local.get $i i32.const 1 i32.store8
            end
            local.get $i i32.const 1 i32.add local.set $i br 0))
          local.get $sum local.get $i i32.add {total})
        (func (export "fields") (param i32) (result i32)
          local.get 0 i32.load i32.eqz local.get 0 i32.load offset=4 i32.or
          if unreachable end i32.const 1))""")
    for mode, flags in (("checked", []), ("guard", ["--guard-pages"])):
        lib = tmp / f"loop-pins-{mode}.so"
        run([aot, str(wasm), "--backend", "x64", "--cdylib", *flags, "-o", str(lib)])
        for name in ("nested", "jump", "cond", "table", "call"):
            expected = 240 if name in ("nested", "call") else 224
            assert call_cdylib_i32(lib, name, 0) == (0, expected), (name, mode)
            assert call_cdylib_i32_trap(lib, name, 65533)[:2] == (1, TRAP_OOB)
        assert call_cdylib_i32(lib, "sparse", 99) == (0, 415)
        assert call_cdylib_i32(lib, "sparse", 100) == (0, 316)
        assert call_cdylib_i32_trap(lib, "fields", 65532)[:2] == (1, TRAP_OOB)
        assert call_cdylib_i32_trap(lib, "fields", 0)[:2] == (1, TRAP_UNREACHABLE)


def check_simd_constants(aot: str, conf: str, tmp: Path) -> None:
    shift = """(i8x16.shuffle 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27
                   (v128.const i32x4 0 0 0 0) (local.get 0))"""
    multiply = "(f32x4.mul (local.get 0) (v128.const f32x4 3.25 3.25 3.25 3.25))"
    wasm = encode(conf, tmp, "simd-constants", f"""(module
      (func $work (param v128) (result v128)
        (f32x4.add (f32x4.add {multiply} {shift}) {multiply}))
      (func (export "_start")
        (if (v128.any_true (v128.xor (call $work (v128.const f32x4 2 4 6 8))
            (v128.const f32x4 13 28 43 58))) (then unreachable))))""")
    exe = tmp / "simd-constants"
    run([aot, str(wasm), "--backend", "x64", "--target-cpu", "x86-64-v2", "-o", str(exe)])
    run([str(exe)])
    assert exe.read_bytes().count(struct.pack("<4f", *([3.25] * 4))) == 1
    asm = run(["objdump", "-D", "-b", "binary", "-m", "i386:x86-64", str(exe)]).stdout
    assert sum("mulps" in line and "%rip" in line for line in asm.splitlines()) == 2
    before, shift_op, _ = asm.partition("pslldq")
    assert shift_op and all("pxor" not in line for line in before.splitlines()[-3:])


def check_simd_trunc_sat(aot: str, conf: str, tmp: Path) -> None:
    # Raw f32 bits keep both NaN signs and the adjacent values at 2^31 and 2^32.
    cases = [
        (0, 0x80000000, 1, 0x80000001),
        (0xbf000000, 0xbf800000, 0xbf7fffff, 0xff800001),
        (0x40700000, 0xc0700000, 0x3f7fffff, 0x437fffff),
        (0x4effffff, 0x4f000000, 0x4f000001, 0x4f7fffff),
        (0x4f800000, 0x4f800001, 0x7f7fffff, 0x7f800000),
        (0xceffffff, 0xcf000000, 0xcf000001, 0xff800000),
        (0x7fc01234, 0xffc01234, 0x7f800001, 0xff800001),
    ]
    checks = []
    for bits in cases:
        lanes = struct.unpack("<4f", struct.pack("<4I", *bits))
        raw = " ".join(map(str, bits))
        checks.append(f"(local.set $x (v128.const i32x4 {raw}))")
        for suffix, lo, hi in (("s", -2**31, 2**31 - 1), ("u", 0, 2**32 - 1)):
            values = []
            for x in lanes:
                if math.isnan(x):
                    x = 0
                values.append(int(max(lo, min(hi, x))))
            expected = " ".join(map(str, values))
            checks.append(f"""(if (v128.any_true (v128.xor
                (i32x4.trunc_sat_f32x4_{suffix} (local.get $x))
                (v128.const i32x4 {expected}))) (then unreachable))""")
            for caps in ((0, 255, 65535, 0x7fffffff), (255, 255, 255, 0xffffffff)):
                limits = " ".join(map(str, caps))
                clamped = " ".join(str(min(v & 0xffffffff, c)) for v, c in zip(values, caps))
                checks.append(f"""(if (v128.any_true (v128.xor
                    (i32x4.min_u (i32x4.trunc_sat_f32x4_{suffix} (local.get $x))
                        (v128.const i32x4 {limits}))
                    (v128.const i32x4 {clamped}))) (then unreachable))""")
            if suffix == "u":
                for lane, value in enumerate(values):
                    checks.append(f"""(if (i32.ne (i32.trunc_sat_f32_u
                        (f32x4.extract_lane {lane} (local.get $x)))
                        (i32.const {value})) (then unreachable))""")
        # Rebuilding lanes through a tee preserves all bits. Select only
        # substitutes the fallback for NaNs, including signaling NaNs.
        checks.append(f"""(if (v128.any_true (v128.xor (local.get $x)
            (i64x2.replace_lane 1
              (i64x2.splat (i64x2.extract_lane 0 (local.tee $pair (local.get $x))))
              (i64x2.extract_lane 1 (local.get $pair))))) (then unreachable))""")
        for lane, x in enumerate(lanes):
            expected = bits[lane]
            if math.isnan(x):
                expected = 0x40400000
            checks.append(f"""(if (i32.ne (i32.reinterpret_f32 (select
                (local.tee $f (f32x4.extract_lane {lane} (local.get $x))) (f32.const 3)
                (f32.eq (local.get $f) (local.get $f)))) (i32.const {expected})) (then unreachable))""")
    wasm = encode(conf, tmp, "trunc-sat", f"""(module
      (func (export "_start") (local $x v128) (local $pair v128) (local $f f32) {" ".join(checks)}))""")
    for mode, flags in (("opt", []), ("base", ["--baseline"])):
        exe = tmp / f"trunc-sat-{mode}"
        run([aot, str(wasm), "--backend", "x64", "--target-cpu", "x86-64-v2", *flags, "-o", str(exe)])
        run([str(exe)])
        asm = run(["objdump", "-D", "-b", "binary", "-m", "i386:x86-64", str(exe)]).stdout
        assert "cvttps2dq" in asm and "cvtss2sd" not in asm, f"{mode} scalarized a packed conversion"


def check_scalar_fp_and_sse2_fill(aot: str, conf: str, tmp: Path) -> None:
    # 1. Frameless function with unused v128 param must not spill xmm0 into caller's saved rbx.
    v128_wasm = encode(conf, tmp, "frameless-unused-v128", """(module
      (memory (export "memory") 1)
      (func $leaf (param v128 i32) (result i32)
        (i32.add (local.get 1) (i32.const 7)))
      (func $caller (param i32) (result i32)
        (local $saved i32)
        (local.set $saved (i32.mul (local.get 0) (i32.const 13)))
        (i32.add (call $leaf (v128.const i32x4 1 2 3 4) (local.get 0)) (local.get $saved)))
      (func (export "_start")
        (if (i32.ne (call $caller (i32.const 10)) (i32.const 147)) (then (unreachable)))))""")
    for extra, tag in (([], "opt"), (["--baseline"], "base")):
        exe = tmp / f"frameless-unused-v128-{tag}.elf"
        run([aot, str(v128_wasm), "--backend", "x64", *extra, "-o", str(exe)])
        run([str(exe)])

    # 2. Scalar FP XMM pinning: pending flocal across direct/indirect calls, frameless reinterpret
    #    into shift/div, float loop with live pinned scalar f64, and cold void/identity guards.
    fp_wasm = encode(conf, tmp, "scalar-fp-pinning", """(module
      (memory (export "memory") 1)
      (global $guard (mut i64) (i64.const 0))
      (type $f0 (func (param f64) (result f64)))
      (table 1 funcref)
      (elem (i32.const 0) $clobber_xmms)
      (func $clobber_xmms (type $f0) (param $x f64) (result f64)
        (local $l0 f64) (local $l1 f64) (local $l2 f64) (local $l3 f64)
        (local $l4 f64) (local $l5 f64) (local $l6 f64) (local $l7 f64)
        (local $l8 f64) (local $l9 f64) (local $l10 f64) (local $l11 f64)
        (local.set $l0 (f64.add (local.get $x) (f64.const 1.0)))
        (local.set $l1 (f64.add (local.get $x) (f64.const 2.0)))
        (local.set $l2 (f64.add (local.get $x) (f64.const 3.0)))
        (local.set $l3 (f64.add (local.get $x) (f64.const 4.0)))
        (local.set $l4 (f64.add (local.get $x) (f64.const 5.0)))
        (local.set $l5 (f64.add (local.get $x) (f64.const 6.0)))
        (local.set $l6 (f64.add (local.get $x) (f64.const 7.0)))
        (local.set $l7 (f64.add (local.get $x) (f64.const 8.0)))
        (local.set $l8 (f64.add (local.get $x) (f64.const 9.0)))
        (local.set $l9 (f64.add (local.get $x) (f64.const 10.0)))
        (local.set $l10 (f64.add (local.get $x) (f64.const 11.0)))
        (local.set $l11 (f64.add (local.get $x) (f64.const 12.0)))
        (local.set $l0 (f64.add (local.get $l0) (f64.const 0.5)))
        (local.set $l1 (f64.add (local.get $l1) (f64.const 0.5)))
        (local.set $l2 (f64.add (local.get $l2) (f64.const 0.5)))
        (local.set $l3 (f64.add (local.get $l3) (f64.const 0.5)))
        (local.set $l4 (f64.add (local.get $l4) (f64.const 0.5)))
        (local.set $l5 (f64.add (local.get $l5) (f64.const 0.5)))
        (local.set $l6 (f64.add (local.get $l6) (f64.const 0.5)))
        (local.set $l7 (f64.add (local.get $l7) (f64.const 0.5)))
        (local.set $l8 (f64.add (local.get $l8) (f64.const 0.5)))
        (local.set $l9 (f64.add (local.get $l9) (f64.const 0.5)))
        (local.set $l10 (f64.add (local.get $l10) (f64.const 0.5)))
        (local.set $l11 (f64.add (local.get $l11) (f64.const 0.5)))
        (f64.add
          (f64.add (f64.add (local.get $l0) (local.get $l1)) (f64.add (local.get $l2) (local.get $l3)))
          (f64.add
            (f64.add (f64.add (local.get $l4) (local.get $l5)) (f64.add (local.get $l6) (local.get $l7)))
            (f64.add (f64.add (local.get $l8) (local.get $l9)) (f64.add (local.get $l10) (local.get $l11))))))
      (func $direct_pending (param $seed f64) (result f64)
        (local $a f64)
        (local.set $a (f64.mul (local.get $seed) (f64.const 3.0)))
        (local.set $a (f64.add (local.get $a) (f64.const 7.0)))
        (f64.add (local.get $a) (call $clobber_xmms (f64.const 1.0))))
      (func $indirect_pending (param $seed f64) (param $tidx i32) (result f64)
        (local $a f64)
        (local.set $a (f64.mul (local.get $seed) (f64.const 5.0)))
        (local.set $a (f64.add (local.get $a) (f64.const 11.0)))
        (f64.add (local.get $a) (call_indirect (type $f0) (f64.const 2.0) (local.get $tidx))))
      (func $reinterp64 (param $x f64) (param $y f64) (result i64)
        (local $fx f64) (local $fy f64)
        (local.set $fx (f64.mul (f64.add (local.get $x) (f64.const 1.0)) (f64.const 2.0)))
        (local.set $fx (f64.add (local.get $fx) (f64.const 0.0)))
        (local.set $fy (f64.mul (f64.add (local.get $y) (f64.const 3.0)) (f64.const 1.0)))
        (local.set $fy (f64.add (local.get $fy) (f64.const 0.0)))
        (i64.add
          (i64.shl (i64.const 7) (i64.reinterpret_f64 (local.get $fx)))
          (i64.div_u (i64.reinterpret_f64 (local.get $fx))
            (i64.or (i64.reinterpret_f64 (local.get $fy)) (i64.const 1)))))
      (func $reinterp32 (param $x f32) (param $y f32) (result i32)
        (local $fx f32) (local $fy f32)
        (local.set $fx (f32.mul (f32.add (local.get $x) (f32.const 1.5)) (f32.const 2.0)))
        (local.set $fx (f32.add (local.get $fx) (f32.const 0.0)))
        (local.set $fy (f32.mul (f32.add (local.get $y) (f32.const 2.5)) (f32.const 1.0)))
        (local.set $fy (f32.add (local.get $fy) (f32.const 0.0)))
        (i32.add
          (i32.shl (i32.const 9) (i32.reinterpret_f32 (local.get $fx)))
          (i32.div_u (i32.reinterpret_f32 (local.get $fx))
            (i32.or (i32.reinterpret_f32 (local.get $fy)) (i32.const 1)))))
      (func $loop_pinned (param $n i32) (param $k f64) (result f64)
        (local $i i32) (local $sum f64) (local $keep f64)
        (local.set $keep (f64.mul (f64.add (local.get $k) (f64.const 42.25)) (f64.const 2.0)))
        (local.set $keep (f64.add (local.get $keep) (f64.const 0.0)))
        (block $done (loop $lp
          (br_if $done (i32.ge_u (local.get $i) (local.get $n)))
          (local.set $sum (f64.add (local.get $sum)
            (f64.mul (f64.load (i32.shl (local.get $i) (i32.const 3))) (local.get $k))))
          (local.set $i (i32.add (local.get $i) (i32.const 1)))
          (br $lp)))
        (f64.add (local.get $sum) (local.get $keep)))
      (func $void_guard (param $a f64) (param $b f64)
        (local $g i64)
        (block (loop (local.set $g (global.get $guard))
          (loop (br_if 2 (i64.eqz (local.get $g)))
            (f64.store (i32.const 128) (f64.add (local.get $a) (local.get $b))) (br 2)))))
      (func $ident_guard (param $a f64) (param $b f64) (result f64)
        (local $g i64)
        (block (loop (local.set $g (global.get $guard))
          (loop (br_if 2 (i64.eqz (local.get $g)))
            (f64.store (i32.const 136) (f64.mul (local.get $a) (local.get $b))) (br 2))))
        (local.get $a))
      (func $guard_caller (param $x f64) (param $y f64) (result f64)
        (local $a f64) (local $b f64) (local $c f64)
        (local.set $a (f64.mul (f64.add (local.get $x) (f64.const 1.5)) (f64.const 2.0)))
        (local.set $b (f64.mul (f64.add (local.get $y) (f64.const 2.5)) (f64.const 2.0)))
        (local.set $c (f64.add (f64.add (local.get $a) (local.get $b)) (f64.const 10.0)))
        (call $void_guard (local.get $a) (local.get $b))
        (f64.add (call $ident_guard (local.get $a) (local.get $b)) (local.get $c)))
      (func (export "_start")
        (f64.store (i32.const 0) (f64.const 1.0)) (f64.store (i32.const 8) (f64.const 2.0))
        (f64.store (i32.const 16) (f64.const 3.0)) (f64.store (i32.const 24) (f64.const 4.0))
        (if (f64.ne (call $direct_pending (f64.const 10.0)) (f64.const 133.0)) (then (unreachable)))
        (if (f64.ne (call $indirect_pending (f64.const 10.0) (i32.const 0)) (f64.const 169.0)) (then (unreachable)))
        (if (i64.ne (call $reinterp64 (f64.reinterpret_i64 (i64.const 0x3ff0000000000004)) (f64.const 0.0)) (i64.const 29)) (then (unreachable)))
        (if (i32.ne (call $reinterp32 (f32.reinterpret_i32 (i32.const 0x3fc00006)) (f32.const 0.5)) (i32.const 73)) (then (unreachable)))
        (if (f64.ne (call $loop_pinned (i32.const 4) (f64.const 2.5)) (f64.const 114.5)) (then (unreachable)))
        (global.set $guard (i64.const 0))
        (if (f64.ne (call $guard_caller (f64.const 3.0) (f64.const 4.0)) (f64.const 41.0)) (then (unreachable)))
        (if (f64.ne (f64.load (i32.const 128)) (f64.const 0.0)) (then (unreachable)))
        (if (f64.ne (f64.load (i32.const 136)) (f64.const 0.0)) (then (unreachable)))
        (global.set $guard (i64.const 1))
        (if (f64.ne (call $guard_caller (f64.const 3.0) (f64.const 4.0)) (f64.const 41.0)) (then (unreachable)))
        (if (f64.ne (f64.load (i32.const 128)) (f64.const 22.0)) (then (unreachable)))
        (if (f64.ne (f64.load (i32.const 136)) (f64.const 117.0)) (then (unreachable)))))""")
    for extra, tag in (([], "opt"), (["--opt-size"], "optsize"), (["--baseline"], "base"), (["--target-cpu", "x86-64-v2"], "v2")):
        exe = tmp / f"scalar-fp-pinning-{tag}.elf"
        run([aot, str(fp_wasm), "--backend", "x64", *extra, "-o", str(exe)])
        run([str(exe)])

    # 3. Baseline SSE2 dynamic memory.fill across exact boundary lengths (0..257) + sentinel preservation.
    fill_wasm = encode(conf, tmp, "sse2-memfill", """(module
      (memory (export "memory") 1)
      (func $fill_and_check (param $off i32) (param $val i32) (param $len i32)
        (local $i i32)
        (i32.store8 (i32.sub (local.get $off) (i32.const 1)) (i32.const 0xAA))
        (i32.store8 (i32.add (local.get $off) (local.get $len)) (i32.const 0xBB))
        (memory.fill (local.get $off) (local.get $val) (local.get $len))
        (if (i32.ne (i32.load8_u (i32.sub (local.get $off) (i32.const 1))) (i32.const 0xAA)) (then (unreachable)))
        (if (i32.ne (i32.load8_u (i32.add (local.get $off) (local.get $len))) (i32.const 0xBB)) (then (unreachable)))
        (block $done (loop $lp
          (br_if $done (i32.ge_u (local.get $i) (local.get $len)))
          (if (i32.ne (i32.load8_u (i32.add (local.get $off) (local.get $i))) (i32.and (local.get $val) (i32.const 255)))
            (then (unreachable)))
          (local.set $i (i32.add (local.get $i) (i32.const 1)))
          (br $lp))))
      (func (export "_start")
        (call $fill_and_check (i32.const 16) (i32.const 0x5A) (i32.const 0))
        (call $fill_and_check (i32.const 17) (i32.const 0x5A) (i32.const 1))
        (call $fill_and_check (i32.const 32) (i32.const 0x3C) (i32.const 15))
        (call $fill_and_check (i32.const 64) (i32.const 0x7E) (i32.const 16))
        (call $fill_and_check (i32.const 97) (i32.const 0x91) (i32.const 17))
        (call $fill_and_check (i32.const 129) (i32.const 0x42) (i32.const 31))
        (call $fill_and_check (i32.const 192) (i32.const 0x00) (i32.const 32))
        (call $fill_and_check (i32.const 257) (i32.const 0xE7) (i32.const 63))
        (call $fill_and_check (i32.const 384) (i32.const 0xFF) (i32.const 64))
        (call $fill_and_check (i32.const 513) (i32.const 0x13) (i32.const 65))
        (call $fill_and_check (i32.const 640) (i32.const 0x6D) (i32.const 128))
        (call $fill_and_check (i32.const 1025) (i32.const 0xC4) (i32.const 257))))""")
    for extra, tag in (([], "opt"), (["--target-cpu", "x86-64-v2"], "v2"), (["--baseline", "--target-cpu", "x86-64-v2"], "base-v2")):
        exe = tmp / f"sse2-memfill-{tag}.elf"
        run([aot, str(fill_wasm), "--backend", "x64", *extra, "-o", str(exe)])
        run([str(exe)])


def check_baseline_vreg(aot: str, conf: str, tmp: Path) -> None:
    """Verify fast single-pass virtual-stack --baseline across sequential, parallel, tail calls, guard-funcs, v128 slices, ICF/DCE, and EH fallback."""
    # 1. Sequential (< 64 KiB) and parallel (>= 64 KiB via custom section) parity with default mode,
    #    covering register-ABI direct calls, callee-saved locals, guard_funcs (cold path off & on),
    #    v128 i64x2 slice scalarization, identical bodies (ICF), dead bodies (DCE), call_indirect,
    #    memory.fill/copy/grow, and --opt-size / --target-cpu x86-64-v2 / --guard-pages,
    #    plus intentionally sequential fallbacks (--spectre-mitigations, try_table EH).
    helper_clones = "\n".join(
        f"      (func $dup{k} (param $x i64) (result i64) (i64.add (i64.mul (local.get $x) (i64.const 3)) (i64.const 7)))"
        for k in range(16)
    )
    wat = f"""(module
      (memory (export "memory") 1 4)
      (global $guard (mut i64) (i64.const 0))
      (type $uop (func (param i64) (result i64)))
      (table 2 funcref)
      (elem (i32.const 0) $dup0 $dup1)
      (func $id_guard (param $p i64) (param $n i64) (result i64)
        (local $g i64)
        (block (loop (local.set $g (global.get $guard))
          (loop (br_if 2 (i64.eqz (local.get $g)))
            (i64.store (i32.const 4096) (i64.add (local.get $p) (local.get $n))) (br 2))))
        (local.get $p))
      (func $dead_body (param $x i64) (result i64)
        (i64.xor (local.get $x) (i64.const 0x12345678)))
{helper_clones}
      (func $sum_slice (param $base i64) (param $len i64) (result i64)
        (local $sl v128) (local $i i64) (local $acc i64) (local $p i64)
        (local.set $sl (i64x2.replace_lane 1 (i64x2.splat (local.get $base)) (local.get $len)))
        (block $done (loop $lp
          (br_if $done (i64.ge_u (local.get $i) (i64x2.extract_lane 1 (local.get $sl))))
          (local.set $p (call $id_guard (i64.add (i64x2.extract_lane 0 (local.get $sl)) (local.get $i)) (i64.const 1)))
          (local.set $acc (i64.add (local.get $acc)
            (i64.extend_i32_u (i32.load8_u (i32.wrap_i64 (local.get $p))))))
          (local.set $i (i64.add (local.get $i) (i64.const 1)))
          (br $lp)))
        (i64.add (local.get $acc)
          (i64.add (call $dup0 (local.get $len))
            (call_indirect (type $uop) (local.get $len) (i32.const 1)))))
      (func (export "_start")
        (memory.fill (i32.const 64) (i32.const 5) (i32.const 128))
        (memory.copy (i32.const 256) (i32.const 64) (i32.const 128))
        (if (i32.ne (memory.grow (i32.const 1)) (i32.const 1)) (then (unreachable)))
        (global.set $guard (i64.const 0))
        ;; 128 * 5 = 640; dup0(128) = 391; dup1(128) = 391 => 1422
        (if (i64.ne (call $sum_slice (i64.const 256) (i64.const 128)) (i64.const 1422)) (then (unreachable)))
        (if (i64.ne (i64.load (i32.const 4096)) (i64.const 0)) (then (unreachable)))
        (global.set $guard (i64.const 1))
        (if (i64.ne (call $sum_slice (i64.const 256) (i64.const 128)) (i64.const 1422)) (then (unreachable)))
        (if (i64.ne (i64.load (i32.const 4096)) (i64.const 384)) (then (unreachable)))))"""
    seq_wasm = encode(conf, tmp, "baseline-vreg-seq", wat)
    # Append a 70 KiB custom section ("pad") to trigger try_compile_x64_parallel (>= 64 KiB, >= 16 bodies).
    pad_name = b"pad"
    pad_payload = bytes([len(pad_name)]) + pad_name + b"\x00" * 70000
    n = len(pad_payload)
    leb = bytearray()
    while True:
        b = n & 0x7F
        n >>= 7
        if n:
            leb.append(b | 0x80)
        else:
            leb.append(b)
            break
    par_wasm = tmp / "baseline-vreg-par.wasm"
    par_wasm.write_bytes(seq_wasm.read_bytes() + b"\x00" + bytes(leb) + pad_payload)

    # Sequential (< 64 KiB) baseline and default parity.
    seq_sizes: dict[str, int] = {}
    for extra, tag in (
        (["--baseline"], "base"),
        (["--baseline", "--guard-pages"], "base-gp"),
        (["--baseline", "--opt-size"], "base-small"),
        (["--baseline", "--target-cpu", "x86-64-v2"], "base-v2"),
        (["--baseline", "--spectre-mitigations"], "base-spectre"),
        ([], "opt"),
    ):
        exe = tmp / f"baseline-vreg-seq-{tag}.elf"
        run([aot, str(seq_wasm), "--backend", "x64", *extra, "-o", str(exe)])
        run([str(exe)])
        seq_sizes[tag] = exe.stat().st_size

    # Parallel-eligible (>= 64 KiB) baseline modes: verify parallel emission actually ran by
    # comparing against the identical < 64 KiB sequential build (sequential baseline skips raw
    # DCE/ICF, whereas parallel baseline folds the 16 identical $dup clones and drops $dead_body,
    # producing a strictly smaller ELF).
    for extra, tag in (
        (["--baseline"], "base"),
        (["--baseline", "--guard-pages"], "base-gp"),
        (["--baseline", "--opt-size"], "base-small"),
        (["--baseline", "--target-cpu", "x86-64-v2"], "base-v2"),
    ):
        par_exe = tmp / f"baseline-vreg-par-{tag}.elf"
        run([aot, str(par_wasm), "--backend", "x64", *extra, "-o", str(par_exe)])
        run([str(par_exe)])
        assert par_exe.stat().st_size < seq_sizes[tag], (
            f"expected parallel baseline ({tag}) raw ICF/DCE to shrink ELF vs sequential <64 KiB: "
            f"par={par_exe.stat().st_size} seq={seq_sizes[tag]}"
        )

    # Intentionally sequential fallback on >= 64 KiB module (--spectre-mitigations excludes parallel).
    sp_seq = tmp / "baseline-vreg-seq-base-spectre.elf"
    sp_par = tmp / "baseline-vreg-par-base-spectre.elf"
    run([aot, str(par_wasm), "--backend", "x64", "--baseline", "--spectre-mitigations", "-o", str(sp_par)])
    run([str(sp_par)])
    assert sp_par.read_bytes() == sp_seq.read_bytes(), "expected --spectre-mitigations to fall back to sequential emission"

    # Default parallel mode parity on the padded module.
    par_opt = tmp / "baseline-vreg-par-opt.elf"
    run([aot, str(par_wasm), "--backend", "x64", "-o", str(par_opt)])
    run([str(par_opt)])

    # 2. Sequential baseline tail-call ABI safety: direct return_call (<=5 and >5 scalar args),
    #    return_call_indirect, return_call_ref, and chained fast->wide tail calls must not receive
    #    incompatible register fast_lbls or frameless lowering.
    tail_wasm = encode(conf, tmp, "baseline-tail", """(module
      (type $t2 (func (param i64 i64) (result i64)))
      (type $t7 (func (param i64 i64 i64 i64 i64 i64 i64) (result i64)))
      (table 2 funcref)
      (elem (i32.const 0) $add2 $sum7)
      (elem declare func $add2 $sum7)
      (func $add2 (type $t2) (param $a i64) (param $b i64) (result i64)
        (i64.add (i64.mul (local.get $a) (i64.const 10)) (local.get $b)))
      (func $sum7 (type $t7)
        (param $a i64) (param $b i64) (param $c i64) (param $d i64)
        (param $e i64) (param $f i64) (param $g i64) (result i64)
        (i64.add (local.get $a)
          (i64.add (i64.mul (local.get $b) (i64.const 2))
            (i64.add (i64.mul (local.get $c) (i64.const 3))
              (i64.add (i64.mul (local.get $d) (i64.const 4))
                (i64.add (i64.mul (local.get $e) (i64.const 5))
                  (i64.add (i64.mul (local.get $f) (i64.const 6))
                    (i64.mul (local.get $g) (i64.const 7)))))))))
      ;; Fast-signature caller performing a direct >5-arg return_call (P0-R15-1).
      (func $tc_wide (param $x i64) (param $y i64) (result i64)
        (return_call $sum7
          (local.get $x) (local.get $y)
          (i64.add (local.get $x) (i64.const 1))
          (i64.add (local.get $y) (i64.const 2))
          (i64.add (local.get $x) (i64.const 3))
          (i64.add (local.get $y) (i64.const 4))
          (i64.add (local.get $x) (local.get $y))))
      ;; Fast-signature caller performing a direct <=5-arg return_call.
      (func $tc_narrow (param $x i64) (param $y i64) (result i64)
        (return_call $add2 (i64.add (local.get $x) (i64.const 1)) (i64.add (local.get $y) (i64.const 2))))
      ;; Chained direct tail call into $tc_wide.
      (func $tc_chain (param $x i64) (param $y i64) (result i64)
        (return_call $tc_wide (local.get $x) (local.get $y)))
      ;; Fast-signature caller performing return_call_indirect (both narrow and wide targets).
      (func $tci_narrow (param $x i64) (param $y i64) (result i64)
        (return_call_indirect (type $t2) (local.get $x) (local.get $y) (i32.const 0)))
      (func $tci_wide (param $x i64) (param $y i64) (result i64)
        (return_call_indirect (type $t7)
          (local.get $x) (local.get $y) (i64.const 3) (i64.const 4)
          (i64.const 5) (i64.const 6) (i64.const 7) (i32.const 1)))
      ;; Fast-signature caller performing return_call_ref (narrow and wide).
      (func $tcr_narrow (param $x i64) (param $y i64) (result i64)
        (return_call_ref $t2 (local.get $x) (local.get $y) (ref.func $add2)))
      (func $tcr_wide (param $x i64) (param $y i64) (result i64)
        (return_call_ref $t7
          (local.get $x) (local.get $y) (i64.const 3) (i64.const 4)
          (i64.const 5) (i64.const 6) (i64.const 7) (ref.func $sum7)))
      (func (export "_start")
        ;; sum7(2, 5, 3, 7, 5, 9, 7) = 2 + 10 + 9 + 28 + 25 + 54 + 49 = 177
        (if (i64.ne (call $tc_wide (i64.const 2) (i64.const 5)) (i64.const 177)) (then (unreachable)))
        (if (i64.ne (call $tc_chain (i64.const 2) (i64.const 5)) (i64.const 177)) (then (unreachable)))
        ;; add2(3, 7) = 37
        (if (i64.ne (call $tc_narrow (i64.const 2) (i64.const 5)) (i64.const 37)) (then (unreachable)))
        ;; add2(4, 9) = 49
        (if (i64.ne (call $tci_narrow (i64.const 4) (i64.const 9)) (i64.const 49)) (then (unreachable)))
        ;; sum7(1, 2, 3, 4, 5, 6, 7) = 1 + 4 + 9 + 16 + 25 + 36 + 49 = 140
        (if (i64.ne (call $tci_wide (i64.const 1) (i64.const 2)) (i64.const 140)) (then (unreachable)))
        (if (i64.ne (call $tcr_narrow (i64.const 4) (i64.const 9)) (i64.const 49)) (then (unreachable)))
        (if (i64.ne (call $tcr_wide (i64.const 1) (i64.const 2)) (i64.const 140)) (then (unreachable)))))""")
    for extra, tag in (
        (["--baseline"], "base"),
        (["--baseline", "--guard-pages"], "base-gp"),
        (["--baseline", "--opt-size"], "base-small"),
        (["--baseline", "--target-cpu", "x86-64-v2"], "base-v2"),
        ([], "opt"),
    ):
        tail_exe = tmp / f"baseline-tail-{tag}.elf"
        run([aot, str(tail_wasm), "--backend", "x64", *extra, "-o", str(tail_exe)])
        run([str(tail_exe)])

    # 3. Exception-handling module (intentionally sequential fallback) still compiles and runs under --baseline.
    eh_wasm = encode(conf, tmp, "baseline-eh", """(module
      (tag $e (param i32))
      (func $boom (param $x i32) (result i32)
        (if (i32.eq (local.get $x) (i32.const 7)) (then (throw $e (i32.const 42))))
        (i32.add (local.get $x) (i32.const 1)))
      (func (export "_start")
        (local $r i32)
        (local.set $r
          (block $catch (result i32)
            (try_table (result i32) (catch $e $catch)
              (call $boom (i32.const 7)))))
        (if (i32.ne (local.get $r) (i32.const 42)) (then (unreachable)))
        (if (i32.ne (call $boom (i32.const 5)) (i32.const 6)) (then (unreachable)))))""")
    eh_exe = tmp / "baseline-eh.elf"
    run([aot, str(eh_wasm), "--backend", "x64", "--baseline", "-o", str(eh_exe)])
    run([str(eh_exe)])


def check_ubound_sib_movzx_and_vpair(aot: str, conf: str, tmp: Path) -> None:
    """Verify memory64 ubound SIB table loads, bit-cover AND/movzx lowering, and deferred i64x2 vpair across cold traps."""
    # 1. Memory64 ubound + scaled SIB table loads (scales 1/2/4/8) + OOB negative control.
    sib_wat = """(module
      (memory (export "memory") i64 1 2)
      (func $init
        (local $i i64)
        (block $done (loop $lp
          (br_if $done (i64.ge_u (local.get $i) (i64.const 256)))
          (i32.store8 (i64.add (i64.const 4096) (local.get $i)) (i32.wrap_i64 (local.get $i)))
          (i32.store16 (i64.add (i64.const 8192) (i64.shl (local.get $i) (i64.const 1)))
            (i32.add (i32.mul (i32.wrap_i64 (local.get $i)) (i32.const 3)) (i32.const 7)))
          (i32.store (i64.add (i64.const 12288) (i64.shl (local.get $i) (i64.const 2)))
            (i32.xor (i32.mul (i32.wrap_i64 (local.get $i)) (i32.const 0x01020305)) (i32.const 0x5A5A5A5A)))
          (i64.store (i64.add (i64.const 16384) (i64.shl (local.get $i) (i64.const 3)))
            (i64.add (i64.mul (local.get $i) (i64.const 0x100000003)) (i64.const 0x1122334455667788)))
          (local.set $i (i64.add (local.get $i) (i64.const 1)))
          (br $lp))))
      (func $lookup (param $x i32) (result i64)
        (local $b0 i64) (local $b1 i64) (local $b2 i64) (local $b3 i64)
        (local.set $b0 (i64.extend_i32_u (i32.load8_u (i64.add (i64.const 4096)
          (i64.extend_i32_u (i32.and (local.get $x) (i32.const 255)))))))
        (local.set $b1 (i64.extend_i32_u (i32.load16_u (i64.add (i64.const 8192)
          (i64.shl (i64.extend_i32_u (i32.and (i32.shr_u (local.get $x) (i32.const 8)) (i32.const 255))) (i64.const 1))))))
        (local.set $b2 (i64.extend_i32_u (i32.load (i64.add (i64.const 12288)
          (i64.shl (i64.extend_i32_u (i32.and (i32.shr_u (local.get $x) (i32.const 24)) (i32.const 255))) (i64.const 2))))))
        (local.set $b3 (i64.load (i64.add (i64.const 16384)
          (i64.shl (i64.extend_i32_u (i32.and (i32.shr_u (local.get $x) (i32.const 16)) (i32.const 255))) (i64.const 3)))))
        (i64.xor (i64.add (local.get $b0) (local.get $b1)) (i64.xor (local.get $b2) (local.get $b3))))
      (func $oob_near_end (param $idx i32) (result i32)
        ;; 65532 + (idx & 255)*4 can exceed 65536 (1 page): must still bounds-check & trap when idx >= 1!
        (i32.load (i64.add (i64.const 65532)
          (i64.shl (i64.extend_i32_u (i32.and (local.get $idx) (i32.const 255))) (i64.const 2)))))
      (func (export "run") (param $x i32) (result i64)
        (call $init)
        (call $lookup (local.get $x)))
      (func (export "oob") (param $idx i32) (result i32)
        (call $oob_near_end (local.get $idx)))
      (func (export "_start")
        (call $init)
        ;; x = 0xAB1234CD -> b0=0xCD, b1=0x34*3+7=163, b2=(0xAB*0x01020305)^0x5A5A5A5A, b3=0x12*0x100000003+0x1122334455667788
        (if (i64.ne (call $lookup (i32.const 0xAB1234CD))
                    (i64.const 0x11223356A36428C3))
          (then (unreachable)))
        (if (i32.ne (call $oob_near_end (i32.const 0)) (i32.const 0))
          (then (unreachable)))))"""
    sib_wasm = encode(conf, tmp, "ubound-sib", sib_wat)
    for extra, tag in (([], "opt"), (["--guard-pages"], "gp"), (["--opt-size"], "small"), (["--target-cpu", "x86-64-v2"], "v2"), (["--baseline"], "base")):
        exe = tmp / f"ubound-sib-{tag}.elf"
        run([aot, str(sib_wasm), "--backend", "x64", *extra, "-o", str(exe)])
        run([str(exe)])
    sib_so = tmp / "ubound-sib.so"
    run([aot, str(sib_wasm), "--backend", "x64", "--cdylib", "-o", str(sib_so)])
    assert call_cdylib_i32(sib_so, "oob", 0) == (0, 0)
    rc_oob, trap_oob, msg_oob, _ = call_cdylib_i32_trap(sib_so, "oob", 1)
    assert rc_oob == 1 and trap_oob == TRAP_OOB and msg_oob == "Trap: out of bounds", (
        f"expected OOB trap for idx=1 near page end, got status={rc_oob} trap={trap_oob} msg={msg_oob!r}"
    )

    # 2. Bit-cover AND soundness + movzx (& 0xFF / & 0xFFFF) for i32/i64 & high-bit values.
    and_wat = """(module
      (func $bitcover_not_eliminated (param $x i32) (param $y i32) (result i32)
        ;; (x & 3) + (y & 2) has proven ubound = 5 (0b101), bit_cover = 7 (0b111).
        ;; When x=2, y=0 the sum is 2 (0b010), so (sum & 5) MUST be 0 (not 2!).
        (i32.and (i32.add (i32.and (local.get $x) (i32.const 3)) (i32.and (local.get $y) (i32.const 2))) (i32.const 5)))
      (func $movzx_edges (param $a i32) (param $b i64) (result i64)
        (local $p i32) (local $q i64)
        (local.set $p (i32.and (local.get $a) (i32.const 255)))
        (local.set $q (i64.and (local.get $b) (i64.const 65535)))
        (i64.add
          (i64.add (i64.extend_i32_u (local.get $p)) (local.get $q))
          (i64.add
            (i64.and (i64.shr_u (local.get $b) (i64.const 56)) (i64.const 255))
            (i64.extend_i32_u (i32.and (i32.shr_u (local.get $a) (i32.const 24)) (i32.const 255))))))
      (func (export "_start")
        (if (i32.ne (call $bitcover_not_eliminated (i32.const 2) (i32.const 0)) (i32.const 0)) (then (unreachable)))
        (if (i32.ne (call $bitcover_not_eliminated (i32.const 3) (i32.const 2)) (i32.const 5)) (then (unreachable)))
        (if (i32.ne (call $bitcover_not_eliminated (i32.const 1) (i32.const 2)) (i32.const 1)) (then (unreachable)))
        ;; a = 0x801234FF -> p=0xFF (255), a>>24=0x80 (128); b = 0xFE00000000008001 -> q=0x8001 (32769), b>>56=0xFE (254)
        ;; total = 255 + 32769 + 254 + 128 = 33406
        (if (i64.ne (call $movzx_edges (i32.const 0x801234FF) (i64.const 0xFE00000000008001)) (i64.const 33406))
          (then (unreachable)))))"""
    and_wasm = encode(conf, tmp, "bitcover-movzx", and_wat)
    for extra, tag in (([], "opt"), (["--opt-size"], "small"), (["--target-cpu", "x86-64-v2"], "v2"), (["--baseline"], "base")):
        exe = tmp / f"bitcover-movzx-{tag}.elf"
        run([aot, str(and_wasm), "--backend", "x64", *extra, "-o", str(exe)])
        run([str(exe)])

    # 2b. 64-bit high-half immediates with low32 == 0 must NEVER trigger alu_noop
    #     (preserving stale ubound) for add/sub/or/xor in either operand order!
    high_imm_wat = """(module
      (memory (export "memory") i64 1 2)
      (func $add_rhs_and (param $x i64) (result i64)
        (i64.and (i64.add (i64.and (local.get $x) (i64.const 255)) (i64.const 0x100000000)) (i64.const 255)))
      (func $add_lhs_and (param $x i64) (result i64)
        (i64.and (i64.add (i64.const 0x100000000) (i64.and (local.get $x) (i64.const 255))) (i64.const 255)))
      (func $sub_rhs_and (param $x i64) (result i64)
        (i64.and (i64.sub (i64.and (local.get $x) (i64.const 255)) (i64.const 0x100000000)) (i64.const 255)))
      (func $or_rhs_and (param $x i64) (result i64)
        (i64.and (i64.or (i64.and (local.get $x) (i64.const 255)) (i64.const 0x100000000)) (i64.const 255)))
      (func $or_lhs_and (param $x i64) (result i64)
        (i64.and (i64.or (i64.const 0x100000000) (i64.and (local.get $x) (i64.const 255))) (i64.const 255)))
      (func $xor_rhs_and (param $x i64) (result i64)
        (i64.and (i64.xor (i64.and (local.get $x) (i64.const 255)) (i64.const 0x100000000)) (i64.const 255)))
      (func $xor_lhs_and (param $x i64) (result i64)
        (i64.and (i64.xor (i64.const 0x100000000) (i64.and (local.get $x) (i64.const 255))) (i64.const 255)))
      (func $or_br_rhs (param $x i64) (result i32)
        (if (result i32) (i64.eqz (i64.or (local.get $x) (i64.const 0x100000000)))
          (then (i32.const 1)) (else (i32.const 0))))
      (func $or_br_lhs (param $x i64) (result i32)
        (if (result i32) (i64.eqz (i64.or (i64.const 0x100000000) (i64.add (local.get $x) (i64.const 0))))
          (then (i32.const 1)) (else (i32.const 0))))
      (func $xor_br_rhs (param $x i64) (result i32)
        (if (result i32) (i64.eqz (i64.xor (local.get $x) (i64.const 0x100000000)))
          (then (i32.const 1)) (else (i32.const 0))))
      (func (export "oob_add_rhs") (param $x i32) (result i32)
        (i32.load8_u (i64.add (i64.and (i64.extend_i32_u (local.get $x)) (i64.const 255)) (i64.const 0x100000000))))
      (func (export "oob_add_lhs") (param $x i32) (result i32)
        (i32.load8_u (i64.add (i64.const 0x100000000) (i64.and (i64.extend_i32_u (local.get $x)) (i64.const 255)))))
      (func (export "oob_sub_rhs") (param $x i32) (result i32)
        (i32.load8_u (i64.sub (i64.and (i64.extend_i32_u (local.get $x)) (i64.const 255)) (i64.const 0x100000000))))
      (func (export "oob_or_rhs") (param $x i32) (result i32)
        (i32.load8_u (i64.or (i64.and (i64.extend_i32_u (local.get $x)) (i64.const 255)) (i64.const 0x100000000))))
      (func (export "oob_xor_lhs") (param $x i32) (result i32)
        (i32.load8_u (i64.xor (i64.const 0x100000000) (i64.and (i64.extend_i32_u (local.get $x)) (i64.const 255)))))
      (func (export "_start")
        (local $x i64) (local $z i64) (local $hi i64)
        (i64.store (i64.const 0) (i64.const 7))
        (i64.store (i64.const 8) (i64.const 0))
        (i64.store (i64.const 16) (i64.const 0x100000000))
        (local.set $x (i64.load (i64.const 0)))
        (local.set $z (i64.load (i64.const 8)))
        (local.set $hi (i64.load (i64.const 16)))
        (if (i64.ne (call $add_rhs_and (local.get $x)) (i64.const 7)) (then (unreachable)))
        (if (i64.ne (call $add_lhs_and (local.get $x)) (i64.const 7)) (then (unreachable)))
        (if (i64.ne (call $sub_rhs_and (local.get $x)) (i64.const 7)) (then (unreachable)))
        (if (i64.ne (call $or_rhs_and (local.get $x)) (i64.const 7)) (then (unreachable)))
        (if (i64.ne (call $or_lhs_and (local.get $x)) (i64.const 7)) (then (unreachable)))
        (if (i64.ne (call $xor_rhs_and (local.get $x)) (i64.const 7)) (then (unreachable)))
        (if (i64.ne (call $xor_lhs_and (local.get $x)) (i64.const 7)) (then (unreachable)))
        (if (i32.ne (call $or_br_rhs (local.get $z)) (i32.const 0)) (then (unreachable)))
        (if (i32.ne (call $or_br_lhs (local.get $z)) (i32.const 0)) (then (unreachable)))
        (if (i32.ne (call $xor_br_rhs (local.get $z)) (i32.const 0)) (then (unreachable)))
        (if (i32.ne (call $xor_br_rhs (local.get $hi)) (i32.const 1)) (then (unreachable)))))"""
    high_imm_wasm = encode(conf, tmp, "high-imm-alu-noop", high_imm_wat)
    for extra, tag in (([], "opt"), (["--guard-pages"], "gp"), (["--opt-size"], "small"), (["--target-cpu", "x86-64-v2"], "v2"), (["--baseline"], "base")):
        exe = tmp / f"high-imm-alu-noop-{tag}.elf"
        run([aot, str(high_imm_wasm), "--backend", "x64", *extra, "-o", str(exe)])
        run([str(exe)])
    for extra, tag in (([], "opt"), (["--guard-pages"], "gp")):
        hi_so = tmp / f"high-imm-alu-noop-{tag}.so"
        run([aot, str(high_imm_wasm), "--backend", "x64", "--cdylib", *extra, "-o", str(hi_so)])
        miss_st, miss_trap, _, _ = call_cdylib_i32_trap(hi_so, "nonexistent_export_check", 7)
        assert miss_st == 3 and miss_trap == 0, f"expected missing-export status=3 ({tag}), got status={miss_st} trap={miss_trap}"
        for fn_name in ("oob_add_rhs", "oob_add_lhs", "oob_sub_rhs", "oob_or_rhs", "oob_xor_lhs"):
            rc_oob, trap_oob, msg_oob, _ = call_cdylib_i32_trap(hi_so, fn_name, 7)
            assert rc_oob == 1 and trap_oob == TRAP_OOB and msg_oob == "Trap: out of bounds", (
                f"expected OOB trap for {fn_name} ({tag}), got status={rc_oob} trap={trap_oob} msg={msg_oob!r}"
            )

    # 3. Deferred i64x2 vpair across cold-terminating traps, non-last-use materialization,
    #    RCX shift eviction, call materialization, and actual cold-trap execution.
    vpair_wat = """(module
      (memory (export "memory") i64 1 2)
      (func $panic3 (param i64 i64 i32) (unreachable))
      (func $sum_v128 (param $v v128) (result i64)
        (i64.add (i64x2.extract_lane 0 (local.get $v)) (i64x2.extract_lane 1 (local.get $v))))
      (func $read_subslice (param $base i64) (param $len i64) (param $off i64) (result i64)
        (local $sub v128) (local $rem i64)
        (if (i64.gt_u (local.get $off) (local.get $len))
          (then (call $panic3 (i64.const 1) (i64.const 2) (i32.const 10)) (unreachable)))
        (local.set $rem (i64.sub (local.get $len) (local.get $off)))
        (if (i32.eqz (i64.ge_s
              (i64x2.extract_lane 1
                (local.tee $sub (i64x2.replace_lane 1
                  (i64x2.splat (i64.add (local.get $base) (local.get $off)))
                  (local.get $rem))))
              (i64.const 8)))
          (then (call $panic3 (i64.const 3) (i64.const 4) (i32.const 11)) (unreachable)))
        (i64.load (i64x2.extract_lane 0 (local.get $sub))))
      (func $vpair_materialize_cases (param $a i64) (param $b i64) (param $sh i64) (param $flag i32) (result i64)
        (local $p v128) (local $q v128) (local $acc i64)
        ;; Case A: vpair live across variable shift (evicts RCX if held) and across non-trapping if + call!
        (local.set $p (i64x2.replace_lane 1 (i64x2.splat (i64.add (local.get $a) (i64.const 10))) (local.get $b)))
        (local.set $acc (i64.shl (local.get $a) (local.get $sh)))
        (if (local.get $flag)
          (then (local.set $acc (i64.add (local.get $acc) (i64x2.extract_lane 1 (local.get $p))))))
        (local.set $acc (i64.add (local.get $acc) (call $sum_v128 (local.get $p))))
        ;; Case B: immediate-lane vpair with high 64-bit constant materialized into SIMD add!
        (local.set $q (i64x2.replace_lane 1 (i64x2.splat (i64.const 0x1122334455667788)) (i64.const 0x0102030405060708)))
        (local.set $q (i64x2.add (local.get $q) (local.get $p)))
        ;; Case C: vpair defined immediately before `block` + `br` must materialize before block entry!
        (local.set $p (i64x2.replace_lane 1 (i64x2.splat (i64.add (local.get $a) (i64.const 100))) (i64.add (local.get $b) (i64.const 200))))
        (block $blk
          (if (local.get $flag)
            (then
              (local.set $acc (i64.add (local.get $acc) (i64x2.extract_lane 0 (local.get $p))))
              (br $blk)))
          (local.set $acc (i64.add (local.get $acc) (i64.const 9999))))
        (local.set $acc (i64.add (local.get $acc) (i64x2.extract_lane 1 (local.get $p))))
        ;; Case D: vpair live across dynamic memory.fill and memory.copy (which clobber RAX/RCX/RDI/R11)!
        (local.set $p (i64x2.replace_lane 1 (i64x2.splat (i64.add (local.get $a) (i64.const 300))) (i64.add (local.get $b) (i64.const 400))))
        (memory.fill (i64.const 512) (i32.const 0x2A) (i64.add (local.get $sh) (i64.const 64)))
        (memory.copy (i64.const 768) (i64.const 512) (i64.add (local.get $sh) (i64.const 64)))
        (local.set $acc (i64.add (local.get $acc)
          (i64.add (i64x2.extract_lane 0 (local.get $p))
            (i64.add (i64x2.extract_lane 1 (local.get $p)) (i64.extend_i32_u (i32.load8_u (i64.const 768)))))))
        (i64.add (local.get $acc)
          (i64.add (i64x2.extract_lane 0 (local.get $q)) (i64x2.extract_lane 1 (local.get $q)))))
      (func (export "read_sub") (param $off i32) (result i32)
        (i64.store (i64.const 128) (i64.const 0xCAFEBABE12345678))
        (i32.wrap_i64 (call $read_subslice (i64.const 120) (i64.const 16) (i64.extend_i32_u (local.get $off)))))
      (func (export "_start")
        (i64.store (i64.const 128) (i64.const 0xCAFEBABE12345678))
        (if (i64.ne (call $read_subslice (i64.const 120) (i64.const 16) (i64.const 8)) (i64.const 0xCAFEBABE12345678))
          (then (unreachable)))
        ;; a=5, b=9, sh=2, flag=1:
        ;; p = {15, 9}; acc = (5<<2)=20 + 9 = 29 + (15+9)=53
        ;; q = {0x1122334455667788+15, 0x0102030405060708+9}
        ;; Case C: p={105, 209}, flag=1 -> acc += 105 + 209 = +314 (0x13A)
        ;; Case D: p={305, 409}, byte[768]=0x2A=42 -> acc += 305 + 409 + 42 = +756 (0x2F4)
        ;; total = 0x122436485A6C7EDD + 0x13A + 0x2F4 = 0x122436485A6C830B
        (if (i64.ne (call $vpair_materialize_cases (i64.const 5) (i64.const 9) (i64.const 2) (i32.const 1))
                    (i64.const 0x122436485A6C830B))
          (then (unreachable)))))"""
    vpair_wasm = encode(conf, tmp, "vpair-cold", vpair_wat)
    for extra, tag in (([], "opt"), (["--guard-pages"], "gp"), (["--opt-size"], "small"), (["--target-cpu", "x86-64-v2"], "v2"), (["--baseline"], "base")):
        exe = tmp / f"vpair-cold-{tag}.elf"
        run([aot, str(vpair_wasm), "--backend", "x64", *extra, "-o", str(exe)])
        run([str(exe)])
    vp_so = tmp / "vpair-cold.so"
    run([aot, str(vpair_wasm), "--backend", "x64", "--cdylib", "-o", str(vp_so)])
    assert call_cdylib_i32(vp_so, "read_sub", 8) == (0, 0x12345678)
    rc_short, trap_short, msg_short, _ = call_cdylib_i32_trap(vp_so, "read_sub", 12)
    assert rc_short == 1 and trap_short == TRAP_UNREACHABLE and msg_short == "Trap: unreachable", (
        f"expected unreachable trap for short subslice (rem=4 < 8), got status={rc_short} trap={trap_short} msg={msg_short!r}"
    )


def check_bb_only_self_assign(aot: str, conf: str, wgoose: str, tmp: Path) -> None:
    """Verify non-IL_BB_ONLY self-assignments promote dirty gp_cache/vcache entries before CF."""
    # 1. Scalar self_set & self_tee: keep 9 hotter loop locals ($p0..$p7, $i) live across the
    # whole function so $x/$y stay unpinned in gp_cache. Pre-seed stale addresses (256/288)
    # before a CF boundary, write 512/544 (IL_BB_ONLY), establish bound_val=21 via memory.fill
    # so IL_LAST_USE keeps VK_LOCAL, and promote via live self_set/self_tee across `if`.
    # Check both x64 cdylib/ELF and wtime-goose (printing the value so a bug doesn't trap & replay).
    scalar_body = """
        (local $p0 i32) (local $p1 i32) (local $p2 i32) (local $p3 i32)
        (local $p4 i32) (local $p5 i32) (local $p6 i32) (local $p7 i32)
        (local $x i32) (local $y i32) (local $base i32) (local $i i32)
        (block $done
          (loop $lp
            (br_if $done (i32.ge_u (local.get $i) (i32.const 8)))
            (local.set $p0 (i32.add (local.get $p0) (i32.const 1)))
            (local.set $p1 (i32.add (local.get $p1) (i32.const 2)))
            (local.set $p2 (i32.add (local.get $p2) (i32.const 3)))
            (local.set $p3 (i32.add (local.get $p3) (i32.const 4)))
            (local.set $p4 (i32.add (local.get $p4) (i32.const 5)))
            (local.set $p5 (i32.add (local.get $p5) (i32.const 6)))
            (local.set $p6 (i32.add (local.get $p6) (i32.const 7)))
            (local.set $p7 (i32.add (local.get $p7) (i32.const 8)))
            (local.set $i (i32.add (local.get $i) (i32.const 1)))
            (br $lp)))
        (local.set $base (call $noop (i32.const 0)))
        (local.set $x (i32.add (local.get $base) (i32.const 256)))
        (local.set $y (i32.add (local.get $base) (i32.const 288)))
        (if (local.get $flag)
          (then
            (i32.store8 (local.get $x) (i32.const 0xEE))
            (i32.store8 (local.get $y) (i32.const 0xDD))))
        ;; scalar self_set
        (local.set $x (i32.add (local.get $base) (i32.const 512)))
        (memory.fill (local.get $x) (i32.const 0x41) (i32.const 21))
        (i32.store8 (local.get $x) (i32.const 0x42))
        (local.set $x (local.get $x))
        (if (local.get $flag) (then (i32.store (i32.const 64) (i32.const 1))))
        (memory.copy (i32.const 768) (local.get $x) (i32.const 21))
        ;; scalar self_tee
        (local.set $y (i32.add (local.get $base) (i32.const 544)))
        (memory.fill (local.get $y) (i32.const 0x51) (i32.const 21))
        (i32.store8 (local.get $y) (i32.const 0x52))
        (drop (local.tee $y (local.get $y)))
        (if (local.get $flag) (then (i32.store (i32.const 68) (i32.const 2))))
        (memory.copy (i32.const 800) (local.get $y) (i32.const 21))
        (i32.add (i32.mul (i32.load8_u (i32.const 768)) (i32.const 256))
          (i32.add (i32.load8_u (i32.const 800)) (i32.add (local.get $i)
          (i32.add (local.get $p0) (i32.add (local.get $p1) (i32.add (local.get $p2)
          (i32.add (local.get $p3) (i32.add (local.get $p4) (i32.add (local.get $p5)
          (i32.add (local.get $p6) (local.get $p7)))))))))))"""
    expected_scalar = 0x42 * 256 + 0x52 + 296
    scalar_wat = f"""(module
      (memory (export "memory") 1 2)
      (func $noop (param i32) (result i32) (local.get 0))
      (func $check (param $flag i32) (result i32) {scalar_body})
      (func (export "run") (param i32) (result i32) (call $check (local.get 0)))
      (func (export "_start")
        (if (i32.ne (call $check (i32.const 1)) (i32.const {expected_scalar})) (then (unreachable)))))"""
    scalar_wasm = encode(conf, tmp, "bb-only-self-assign-scalar", scalar_wat)
    lib = tmp / "bb-only-self-assign-scalar.so"
    run([aot, str(scalar_wasm), "--backend", "x64", "--cdylib", "-o", str(lib)])
    assert call_cdylib_i32(lib, "run", 1) == (0, expected_scalar)
    assert call_cdylib_i32(lib, "run", 0) == (0, expected_scalar)
    for extra, tag in (([], "elf"), (["--guard-pages"], "guards")):
        exe = tmp / f"bb-only-self-assign-scalar-{tag}.elf"
        run([aot, str(scalar_wasm), "--backend", "x64", *extra, "-o", str(exe)])
        run([str(exe)])

    if Path(wgoose).is_file():
        wg_wat = f"""(module
          (import "goose" "print_i64" (func $print (param i64)))
          (memory (export "memory") 1 2)
          (func $noop (param i32) (result i32) (local.get 0))
          (func (export "_start")
            (local $flag i32)
            (local.set $flag (call $noop (i32.const 1)))
            (call $print (i64.extend_i32_u (block (result i32)
              (call $check (local.get $flag))))))
          (func $check (param $flag i32) (result i32) {scalar_body}))"""
        wg_wasm = encode(conf, tmp, "bb-only-self-assign-wg", wg_wat)
        res = subprocess.run([wgoose, str(wg_wasm)], input="", capture_output=True, text=True, timeout=60)
        if res.returncode != 0 or res.stderr or res.stdout.strip() != str(expected_scalar):
            raise AssertionError(
                f"wtime-goose bb-only-self-assign failed (rc={res.returncode}): "
                f"stdout={res.stdout!r} expected={expected_scalar!r} stderr={res.stderr!r}"
            )

    # 2. Vector v128 self_set & self_tee: cross enough calls so $vx/$vy stay unpinned in vcache
    # (vcache_count=4), then promote IL_BB_ONLY vcache writes via live self_set/self_tee across `if`.
    calls = "\n".join("        (drop (call $noop (i32.const 1)))" for _ in range(12))
    v128_wat = f"""(module
      (memory (export "memory") 1 2)
      (func $noop (param i32) (result i32) (local.get 0))
      (func $check (param $flag i32) (result i32)
        (local $vx v128) (local $vy v128)
        (local.set $vx (v128.const i64x2 0x1111111111111111 0x2222222222222222))
        (local.set $vy (v128.const i64x2 0x3333333333333333 0x4444444444444444))
        (if (local.get $flag)
          (then
{calls}
            (v128.store (i32.const 128) (local.get $vx))
            (v128.store (i32.const 144) (local.get $vy))))
        (v128.store (i32.const 608) (v128.const i64x2 0x0123456789ABCDEF 0x0FEDCBA987654321))
        (v128.store (i32.const 624) (v128.const i64x2 0x1020304050607080 0x0807060504030201))
        (local.set $vx (v128.load (i32.const 608)))
        (local.set $vx (local.get $vx))
        (local.set $vy (v128.load (i32.const 624)))
        (drop (local.tee $vy (local.get $vy)))
        (if (local.get $flag)
          (then
{calls}))
        (i32.add
          (i32.eq (i32.wrap_i64 (i64x2.extract_lane 0 (local.get $vx))) (i32.const 0x89ABCDEF))
          (i32.mul (i32.const 2) (i32.eq (i32.wrap_i64 (i64x2.extract_lane 0 (local.get $vy))) (i32.const 0x50607080)))))
      (func (export "run") (param i32) (result i32) (call $check (local.get 0)))
      (func (export "_start")
        (if (i32.ne (call $check (i32.const 1)) (i32.const 3)) (then (unreachable)))))"""
    v128_wasm = encode(conf, tmp, "bb-only-self-assign-v128", v128_wat)
    vlib = tmp / "bb-only-self-assign-v128.so"
    run([aot, str(v128_wasm), "--backend", "x64", "--cdylib", "-o", str(vlib)])
    assert call_cdylib_i32(vlib, "run", 1) == (0, 3)
    assert call_cdylib_i32(vlib, "run", 0) == (0, 3)
    for extra, tag in (([], "elf"), (["--guard-pages"], "guards")):
        exe = tmp / f"bb-only-self-assign-v128-{tag}.elf"
        run([aot, str(v128_wasm), "--backend", "x64", *extra, "-o", str(exe)])
        run([str(exe)])


def check_crc32_avx2_and_leaf_traps(aot: str, conf: str, tmp: Path) -> None:
    """Verify runtime-guarded PCLMULQDQ CRC-32, AVX2 memory.fill/copy, and cold-trap leaf R14/RDI/R11."""
    import zlib as _zlib

    # 1. CRC-32 (memory32 + memory64): lengths across threshold 129, unaligned offsets,
    # non-zero initial CRCs, pinned v128 preservation, mutated-table negative control, and OOB trap.
    def s32(v: int) -> int:
        v &= 0xFFFFFFFF
        return v - 0x100000000 if v >= 0x80000000 else v

    def s64(v: int) -> int:
        v &= 0xFFFFFFFFFFFFFFFF
        return v - 0x10000000000000000 if v >= 0x8000000000000000 else v

    def scalar_crc(tbl: list[int], crc: int, data: bytes) -> int:
        c = crc & 0xFFFFFFFF
        for b in data:
            c = tbl[(c ^ b) & 0xFF] ^ (c >> 8)
        return c & 0xFFFFFFFF

    ieee_tbl = []
    for n in range(256):
        c = n
        for _ in range(8):
            c = (0xEDB88320 ^ (c >> 1)) if (c & 1) else (c >> 1)
        ieee_tbl.append(c)

    payload = bytes((i * 73 + 19) & 0xFF for i in range(4200))
    lengths = [0, 1, 63, 64, 128, 129, 130, 191, 192, 193, 255, 256, 257, 513, 1024, 4097]
    inits = [0x00000000, 0x12345678, 0xDEADBEEF, 0xFFFFFFFF]

    for is64 in (False, True):
        ity = "i64" if is64 else "i32"
        mem_decl = '(memory (export "memory") i64 2 2)' if is64 else '(memory (export "memory") 2 2)'
        load_byte = f"(i32.load8_u ({ity}.add (local.get $ptr) (local.get $i)))"
        # Exercise BOTH unsigned ge_u (with v128 kept live across loop) and signed ge_s.
        crc_wat = f"""(module
          {mem_decl}
          (func $init_tbl (param $base {ity})
            (local $n i32) (local $c i32) (local $k i32)
            (block $done
              (loop $lp
                (br_if $done (i32.ge_u (local.get $n) (i32.const 256)))
                (local.set $c (local.get $n))
                (local.set $k (i32.const 0))
                (block $bd
                  (loop $bl
                    (br_if $bd (i32.ge_u (local.get $k) (i32.const 8)))
                    (if (i32.and (local.get $c) (i32.const 1))
                      (then (local.set $c (i32.xor (i32.const {s32(0xedb88320)}) (i32.shr_u (local.get $c) (i32.const 1)))))
                      (else (local.set $c (i32.shr_u (local.get $c) (i32.const 1)))))
                    (local.set $k (i32.add (local.get $k) (i32.const 1)))
                    (br $bl)))
                (i32.store ({ity}.add (local.get $base) ({ity}.shl ({'i64.extend_i32_u (local.get $n)' if is64 else 'local.get $n'}) ({ity}.const 2))) (local.get $c))
                (local.set $n (i32.add (local.get $n) (i32.const 1)))
                (br $lp))))
          (func $init_buf (param $base {ity}) (param $len {ity})
            (local $i {ity})
            (block $done
              (loop $lp
                (br_if $done ({ity}.ge_u (local.get $i) (local.get $len)))
                (i32.store8 ({ity}.add (local.get $base) (local.get $i))
                  (i32.and (i32.add (i32.mul ({'i32.wrap_i64 (local.get $i)' if is64 else 'local.get $i'}) (i32.const 73)) (i32.const 19)) (i32.const 255)))
                (local.set $i ({ity}.add (local.get $i) ({ity}.const 1)))
                (br $lp))))
          (func $crc_u (param $tbl {ity}) (param $ptr {ity}) (param $start {ity}) (param $limit {ity}) (param $c i32) (result i32)
            (local $i {ity}) (local $v v128) (local $v2 v128) (local $v3 v128)
            (local.set $v (v128.const i64x2 0x1122334455667788 0x99aabbccddeeff00))
            (local.set $v2 (v128.const i64x2 0x0102030405060708 0x090a0b0c0d0e0f10))
            (local.set $v3 (v128.const i64x2 0xfedcba9876543210 0x0123456789abcdef))
            (local.set $i (local.get $start))
            (block $done
              (loop $lp
                (br_if $done ({ity}.ge_u (local.get $i) (local.get $limit)))
                (local.set $c
                  (i32.xor
                    (i32.load ({ity}.add (local.get $tbl)
                      ({ity}.shl {'(i64.extend_i32_u (i32.xor (i32.and (local.get $c) (i32.const 255)) ' + load_byte + '))' if is64 else '(i32.xor (i32.and (local.get $c) (i32.const 255)) ' + load_byte + ')'} ({ity}.const 2))))
                    (i32.shr_u (local.get $c) (i32.const 8))))
                (local.set $i ({ity}.add (local.get $i) ({ity}.const 1)))
                (br $lp)))
            ;; Verify XMM4..6 pinned v128 values survived PCLMULQDQ fast path intact.
            (if (i64.ne (i64x2.extract_lane 0 (local.get $v)) (i64.const 0x1122334455667788)) (then (unreachable)))
            (if (i64.ne (i64x2.extract_lane 1 (local.get $v)) (i64.const {s64(0x99aabbccddeeff00)})) (then (unreachable)))
            (if (i64.ne (i64x2.extract_lane 0 (local.get $v2)) (i64.const 0x0102030405060708)) (then (unreachable)))
            (if (i64.ne (i64x2.extract_lane 1 (local.get $v2)) (i64.const 0x090a0b0c0d0e0f10)) (then (unreachable)))
            (if (i64.ne (i64x2.extract_lane 0 (local.get $v3)) (i64.const {s64(0xfedcba9876543210)})) (then (unreachable)))
            (if (i64.ne (i64x2.extract_lane 1 (local.get $v3)) (i64.const 0x0123456789abcdef)) (then (unreachable)))
            (local.get $c))
          (func $crc_s (param $tbl {ity}) (param $ptr {ity}) (param $start {ity}) (param $limit {ity}) (param $c i32) (result i32)
            (local $i {ity})
            (local.set $i (local.get $start))
            (block $done
              (loop $lp
                (br_if $done ({ity}.ge_s (local.get $i) (local.get $limit)))
                (local.set $c
                  (i32.xor
                    (i32.shr_u (local.get $c) (i32.const 8))
                    (i32.load ({ity}.add (local.get $tbl)
                      ({ity}.shl {'(i64.extend_i32_u (i32.xor ' + load_byte + ' (i32.and (local.get $c) (i32.const 255))))' if is64 else '(i32.xor ' + load_byte + ' (i32.and (local.get $c) (i32.const 255)))'} ({ity}.const 2))))))
                (local.set $i ({ity}.add (local.get $i) ({ity}.const 1)))
                (br $lp)))
            (local.get $c))
          (func (export "_start")
            (call $init_tbl ({ity}.const 1024))
            (call $init_buf ({ity}.const 4096) ({ity}.const 4200))
            ;; Positive cases across lengths, unaligned starts, and initial CRCs
"""
        checks = []
        for idx_l, length in enumerate(lengths):
            off = (idx_l * 3) & 15
            init_c = inits[idx_l % len(inits)]
            exp = scalar_crc(ieee_tbl, init_c, payload[off:off + length])
            assert exp == (_zlib.crc32(payload[off:off + length], init_c ^ 0xFFFFFFFF) ^ 0xFFFFFFFF)
            checks.append(
                f"            (if (i32.ne (call $crc_u ({ity}.const 1024) ({ity}.const {4096 + off}) ({ity}.const 0) ({ity}.const {length}) (i32.const {s32(init_c)})) (i32.const {s32(exp)})) (then (unreachable)))"
            )
            checks.append(
                f"            (if (i32.ne (call $crc_s ({ity}.const 1024) ({ity}.const 4096) ({ity}.const {off}) ({ity}.const {off + length}) (i32.const {s32(init_c)})) (i32.const {s32(exp)})) (then (unreachable)))"
            )
        # Negative controls: flip 1 bit at table index 0, index 127, and last byte (index 255, byte 1023)
        for mut_idx, mut_mask in ((0, 1), (127, 0x80), (255, 0x80000000)):
            mut_tbl = ieee_tbl.copy()
            mut_tbl[mut_idx] ^= mut_mask
            exp_m = scalar_crc(mut_tbl, 0xFFFFFFFF, payload[:4096])
            exp_orig = scalar_crc(ieee_tbl, 0xFFFFFFFF, payload[:4096])
            assert exp_m != exp_orig
            checks.append(f"            (i32.store ({ity}.const {1024 + mut_idx * 4}) (i32.const {s32(mut_tbl[mut_idx])}))")
            checks.append(
                f"            (if (i32.ne (call $crc_u ({ity}.const 1024) ({ity}.const 4096) ({ity}.const 0) ({ity}.const 4096) (i32.const -1)) (i32.const {s32(exp_m)})) (then (unreachable)))"
            )
            checks.append(f"            (i32.store ({ity}.const {1024 + mut_idx * 4}) (i32.const {s32(ieee_tbl[mut_idx])}))")
        crc_wat += "\n".join(checks) + "))"
        tag_m = "m64" if is64 else "m32"
        wasm_p = encode(conf, tmp, f"crc32-{tag_m}", crc_wat)
        for extra, ftag in (([], "v2"), (["--target-cpu", "x86-64-v3"], "v3"), (["--opt-size"], "small"), (["--baseline"], "base")):
            exe = tmp / f"crc32-{tag_m}-{ftag}.elf"
            run([aot, str(wasm_p), "--backend", "x64", *extra, "-o", str(exe)])
            run([str(exe)])

        # OOB negative control: limit extends 1 byte past 128 KiB memory end with length >= 200.
        oob_wat = f"""(module
          {mem_decl}
          (func (export "_start")
            (local $i {ity}) (local $lim {ity}) (local $c i32) (local $ptr {ity})
            (local.set $ptr ({ity}.const {131072 - 199}))
            (local.set $lim ({ity}.const 200))
            (block $done
              (loop $lp
                (br_if $done ({ity}.ge_u (local.get $i) (local.get $lim)))
                (local.set $c (i32.xor
                  (i32.load ({ity}.add ({ity}.const 1024)
                    ({ity}.shl {'(i64.extend_i32_u (i32.xor (i32.and (local.get $c) (i32.const 255)) (i32.load8_u (' + ity + '.add (local.get $ptr) (local.get $i)))))' if is64 else '(i32.xor (i32.and (local.get $c) (i32.const 255)) (i32.load8_u (' + ity + '.add (local.get $ptr) (local.get $i))))'} ({ity}.const 2))))
                  (i32.shr_u (local.get $c) (i32.const 8))))
                (local.set $i ({ity}.add (local.get $i) ({ity}.const 1)))
                (br $lp)))))"""
        oob_wasm = encode(conf, tmp, f"crc32-oob-{tag_m}", oob_wat)
        oob_exe = tmp / f"crc32-oob-{tag_m}.elf"
        run([aot, str(oob_wasm), "--backend", "x64", "-o", str(oob_exe)])
        res = subprocess.run([str(oob_exe)], capture_output=True, text=True, timeout=30)
        if res.returncode == 0 or "out of bounds" not in res.stderr:
            raise AssertionError(f"crc32 OOB {tag_m} expected out-of-bounds trap, got rc={res.returncode} stderr={res.stderr!r}")

    # 2. Runtime AVX2 memory.fill (64B loop + 32B overlapping tail) & memory.copy (128B loop + overlap)
    fill_lens = [0, 1, 15, 16, 31, 32, 63, 64, 65, 95, 96, 97, 127, 128, 129, 255, 256, 300, 1025]
    for is64 in (False, True):
        ity = "i64" if is64 else "i32"
        mem_decl = '(memory (export "memory") i64 2 2)' if is64 else '(memory (export "memory") 2 2)'
        body_lines = []
        for fi, flen in enumerate(fill_lens):
            val = (0x31 + fi * 7) & 0xFF
            guard = (0xA5 ^ fi) & 0xFF
            dst = 1024 + (fi & 7)
            body_lines.append(f"(memory.fill ({ity}.const {dst - 16}) (i32.const {guard}) ({ity}.const {flen + 32}))")
            body_lines.append(f"(call $do_fill ({ity}.const {dst}) (i32.const {val}) ({ity}.const {flen}))")
            body_lines.append(f"(if (i32.ne (i32.load8_u ({ity}.const {dst - 1})) (i32.const {guard})) (then (unreachable)))")
            body_lines.append(f"(if (i32.ne (i32.load8_u ({ity}.const {dst + flen})) (i32.const {guard})) (then (unreachable)))")
            if flen > 0:
                body_lines.append(f"(if (i32.ne (i32.load8_u ({ity}.const {dst})) (i32.const {val})) (then (unreachable)))")
                body_lines.append(f"(if (i32.ne (i32.load8_u ({ity}.const {dst + flen - 1})) (i32.const {val})) (then (unreachable)))")
                body_lines.append(f"(if (i32.ne (i32.load8_u ({ity}.const {dst + flen // 2})) (i32.const {val})) (then (unreachable)))")
        # Non-overlapping, forward-overlapping (dst < src), and backward-overlapping (dst > src) copies >= 128B
        for clen in (128, 129, 191, 256, 300, 513):
            body_lines.append(f"(call $check_copy ({ity}.const 8192) ({ity}.const 12288) ({ity}.const {clen}))")
            body_lines.append(f"(call $check_copy ({ity}.const 8192) ({ity}.const 8208) ({ity}.const {clen}))")
            body_lines.append(f"(call $check_copy ({ity}.const 8208) ({ity}.const 8192) ({ity}.const {clen}))")
        mem_wat = f"""(module
          {mem_decl}
          (func $do_fill (param $d {ity}) (param $v i32) (param $n {ity})
            (memory.fill (local.get $d) (local.get $v) (local.get $n)))
          (func $do_copy (param $d {ity}) (param $s {ity}) (param $n {ity})
            (memory.copy (local.get $d) (local.get $s) (local.get $n)))
          (func $check_copy (param $d {ity}) (param $s {ity}) (param $n {ity})
            (local $i {ity}) (local $exp i32)
            ;; Fill region [8192..13312) with deterministic byte pattern (addr * 37 + 11) & 255
            (local.set $i ({ity}.const 8192))
            (block $d0 (loop $l0
              (br_if $d0 ({ity}.ge_u (local.get $i) ({ity}.const 13312)))
              (i32.store8 (local.get $i) (i32.and (i32.add (i32.mul ({'i32.wrap_i64 (local.get $i)' if is64 else 'local.get $i'}) (i32.const 37)) (i32.const 11)) (i32.const 255)))
              (local.set $i ({ity}.add (local.get $i) ({ity}.const 1)))
              (br $l0)))
            (call $do_copy (local.get $d) (local.get $s) (local.get $n))
            ;; Verify copied bytes match original source pattern
            (local.set $i ({ity}.const 0))
            (block $d1 (loop $l1
              (br_if $d1 ({ity}.ge_u (local.get $i) (local.get $n)))
              (local.set $exp (i32.and (i32.add (i32.mul {'(i32.wrap_i64 (i64.add (local.get $s) (local.get $i)))' if is64 else '(i32.add (local.get $s) (local.get $i))'} (i32.const 37)) (i32.const 11)) (i32.const 255)))
              (if (i32.ne (i32.load8_u ({ity}.add (local.get $d) (local.get $i))) (local.get $exp)) (then (unreachable)))
              (local.set $i ({ity}.add (local.get $i) ({ity}.const 1)))
              (br $l1))))
          (func (export "_start")
            {' '.join(body_lines)}))"""
        tag_m = "m64" if is64 else "m32"
        mwasm = encode(conf, tmp, f"avx2-mem-{tag_m}", mem_wat)
        for extra, ftag in (([], "v2"), (["--target-cpu", "x86-64-v3"], "v3")):
            mexe = tmp / f"avx2-mem-{tag_m}-{ftag}.elf"
            run([aot, str(mwasm), "--backend", "x64", *extra, "-o", str(mexe)])
            run([str(mexe)])

    # 3. Cold-trap-only leaf R14 + RDI/R11 pinning:
    # 8 hot scalar loop locals force RBX, R8, R9, R10, RSI, R14, RDI, R11 to all be pinned.
    # Verify (a) normal return restores R14 so caller global.get sees intact global, and
    # (b) taken cold trap restores R14 before calling $panic_global, which reads global -> proc_exit(42 + 17 = 59).
    leaf_body = """(module
      (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
      (memory (export "memory") i64 1 1)
      (global $g (mut i32) (i32.const 17))
      (func $panic_global (param $code i32)
        (call $exit (i32.add (local.get $code) (global.get $g)))
        (unreachable))
      (func $hot_leaf (param $n i64) (param $trip i32) (result i64)
        (local $a i64) (local $b i64) (local $c i64) (local $d i64)
        (local $e i64) (local $f i64) (local $h i64) (local $i i64)
        (local.set $a (i64.const 1)) (local.set $b (i64.const 2))
        (local.set $c (i64.const 3)) (local.set $d (i64.const 4))
        (local.set $e (i64.const 5)) (local.set $f (i64.const 6))
        (local.set $h (i64.const 7)) (local.set $i (i64.const 0))
        (block $done
          (loop $lp
            (br_if $done (i64.ge_u (local.get $i) (local.get $n)))
            (if (i32.and (local.get $trip) (i64.eq (local.get $i) (i64.const 3)))
              (then (i32.const 42) (call $panic_global) (unreachable)))
            (local.set $a (i64.add (local.get $a) (local.get $b)))
            (local.set $b (i64.xor (local.get $b) (local.get $c)))
            (local.set $c (i64.add (local.get $c) (local.get $d)))
            (local.set $d (i64.xor (local.get $d) (local.get $e)))
            (local.set $e (i64.add (local.get $e) (local.get $f)))
            (local.set $f (i64.xor (local.get $f) (local.get $h)))
            (local.set $h (i64.add (local.get $h) (local.get $a)))
            (local.set $i (i64.add (local.get $i) (i64.const 1)))
            (br $lp)))
        (i64.add (local.get $a) (i64.add (local.get $b) (i64.add (local.get $c)
          (i64.add (local.get $d) (i64.add (local.get $e) (i64.add (local.get $f) (local.get $h))))))))"""
    a, b, c, d, e, f, h = 1, 2, 3, 4, 5, 6, 7
    mask64 = (1 << 64) - 1
    for _ in range(10):
        a = (a + b) & mask64; b ^= c; c = (c + d) & mask64; d ^= e
        e = (e + f) & mask64; f ^= h; h = (h + a) & mask64
    exp_sum = (a + b + c + d + e + f + h) & mask64

    normal_wat = leaf_body + f"""
      (func (export "_start")
        (global.set $g (i32.const 23))
        (if (i64.ne (call $hot_leaf (i64.const 10) (i32.const 0)) (i64.const {exp_sum})) (then (unreachable)))
        (if (i32.ne (global.get $g) (i32.const 23)) (then (unreachable)))))"""
    trap_wat = leaf_body + """
      (func (export "_start")
        (global.set $g (i32.const 17))
        (drop (call $hot_leaf (i64.const 10) (i32.const 1)))))"""
    nwasm = encode(conf, tmp, "leaf-r14-normal", normal_wat)
    twasm = encode(conf, tmp, "leaf-r14-trap", trap_wat)
    nexe = tmp / "leaf-r14-normal.elf"
    texe = tmp / "leaf-r14-trap.elf"
    run([aot, str(nwasm), "--backend", "x64", "-o", str(nexe)])
    run([aot, str(twasm), "--backend", "x64", "-o", str(texe)])
    run([str(nexe)])
    tres = subprocess.run([str(texe)], capture_output=True, text=True, timeout=30)
    if tres.returncode != 59:
        raise AssertionError(f"leaf R14 cold-trap expected exit 59 (42+17), got {tres.returncode} stderr={tres.stderr!r}")


def check_memory64_probe_and_r14(aot: str, conf: str, tmp: Path) -> None:
    """Exercise memory64 probe loop unrolling, loop_tail deduplicated exit outlining,
    IL_NOOP_GLOBAL per-region reuse, IL_BLOCK_RES void-block promotion, free_r14,
    allow_vol_rdi_r11 + 12-byte memory.copy under 3 GP scratch regs, dom_active bounds,
    and single-def constant local propagation."""
    wat = """(module
      (memory (export "memory") i64 1 2)
      (global $sp (mut i64) (i64.const 4096))
      (func $bump (param i64) (result i64)
        (global.set $sp (i64.add (global.get $sp) (local.get 0)))
        (global.get $sp))
      (func $probe_bench (param $len i64) (param $iters i64) (result i64)
        (local $save i64) (local $res i64) (local $i i64) (local $sum i64)
        (local $key i64) (local $mask i64) (local $idx i64) (local $base i64)
        (local $slot i64) (local $skey i64) (local $sprop i32) (local $lim i64)
        ;; 1. Reuse $save across a real call (must NOT eliminate) AND a call-free region (eliminated).
        (local.set $save (global.get $sp))
        (drop (call $bump (i64.const 16)))
        (global.set $sp (local.get $save))
        ;; 2. Exercise 12-byte constant-length memory.copy with high register pressure (RDI+R11 pinned).
        (i64.store (i64.const 0) (i64.const 0x0102030405060708))
        (i32.store (i64.const 8) (i32.const 77))
        (memory.copy (i64.const 128) (i64.const 0) (i64.const 12))
        (if (i64.ne (i64.load (i64.const 128)) (i64.const 0x0102030405060708)) (then (unreachable)))
        (if (i32.ne (i32.load (i64.const 136)) (i32.const 77)) (then (unreachable)))
        ;; Populate a 4-slot table at offset 256: slots 0..2 occupied, slot 3 empty (-1)
        (i64.store (i64.const 256) (i64.const 10)) (i32.store (i64.const 264) (i32.const 100))
        (i64.store (i64.const 268) (i64.const 20)) (i32.store (i64.const 276) (i32.const 200))
        (i64.store (i64.const 280) (i64.const 30)) (i32.store (i64.const 288) (i32.const 300))
        (i64.store (i64.const 292) (i64.const 0))  (i32.store (i64.const 300) (i32.const -1))
        (local.set $lim (i64.const 8))
        (local.set $base (i64.const 256))
        (local.set $i (i64.const 0))
        (local.set $sum (i64.const 0))
        (block $outer_done
          (loop $outer
            (br_if $outer_done (i64.ge_s (local.get $i) (local.get $iters)))
            (local.set $key (i64.mul (i64.add (i64.rem_s (local.get $i) (i64.const 4)) (i64.const 1)) (i64.const 10)))
            (block $get_done
              (local.set $save (global.get $sp))
              (block $non_empty
                (br_if $non_empty (i64.ne (local.get $len) (i64.const 0)))
                (local.set $res (i64.const -1))
                (global.set $sp (local.get $save))
                (br $get_done))
              (local.set $mask (i64.sub (local.get $len) (i64.const 1)))
              (local.set $idx (i64.and (local.get $i) (local.get $mask)))
              (loop $probe
                (local.set $slot (i64.add (local.get $base) (i64.mul (local.get $idx) (i64.const 12))))
                (local.set $skey (i64.load (local.get $slot)))
                (local.set $sprop (i32.load offset=8 (local.get $slot)))
                (block $not_empty
                  (br_if $not_empty (i32.ge_s (local.get $sprop) (i32.const 0)))
                  (local.set $res (i64.const -1))
                  (global.set $sp (local.get $save))
                  (br $get_done))
                (block $not_hit
                  (br_if $not_hit (i64.ne (local.get $skey) (local.get $key)))
                  (local.set $res (i64.extend_i32_s (local.get $sprop)))
                  (global.set $sp (local.get $save))
                  (br $get_done))
                (local.set $idx (i64.and (i64.add (local.get $idx) (i64.const 1)) (local.get $mask)))
                (br $probe))
              (unreachable))
            (local.set $sum (i64.add (local.get $sum) (local.get $res)))
            (local.set $i (i64.add (local.get $i) (i64.const 1)))
            (br $outer)))
        ;; Verify $sp was restored to 4096 and $lim constant survived.
        (if (i64.ne (global.get $sp) (i64.const 4096)) (then (unreachable)))
        (i64.add (local.get $sum) (local.get $lim)))
      (func (export "_start")
        ;; iters=8, keys=[10,20,30,40,10,20,30,40] -> res=[100,200,300,-1,100,200,300,-1] -> sum=1198 + lim(8) = 1206
        (if (i64.ne (call $probe_bench (i64.const 4) (i64.const 8)) (i64.const 1206)) (then (unreachable)))
        ;; empty len=0 -> 3 * -1 + 8 = 5
        (if (i64.ne (call $probe_bench (i64.const 0) (i64.const 3)) (i64.const 5)) (then (unreachable)))))"""
    wasm = encode(conf, tmp, "memory64-probe-r14", wat)
    for extra, tag in (([], "elf"), (["--baseline"], "base")):
        exe = tmp / f"memory64-probe-r14-{tag}.elf"
        run([aot, str(wasm), "--backend", "x64", *extra, "-o", str(exe)])
        run([str(exe)])


def check_min_len_and_ror_peephole(aot: str, conf: str, tmp: Path) -> None:
    """Verify scoped min_len dominating slice-bounds elimination (pass, short trap, post-mutation invalidation) and stack-resident 0x42+0xA7 ror peephole."""
    # 1. Valid pass + stack-resident 0x42+0xA7 ror peephole (20 locals force spills into gp_cache).
    wat_ok = """(module
      (memory (export "memory") i64 1)
      (func $sum_checked (param $ptr i64) (param $len i64) (result i32)
        (local $s i32)
        (if (i64.ge_u (i64.const 0) (local.get $len)) (then (unreachable)))
        (local.set $s (i32.load8_u (local.get $ptr)))
        (if (i64.ge_u (i64.const 63) (local.get $len)) (then (unreachable)))
        (local.set $s (i32.add (local.get $s) (i32.load8_u (i64.add (local.get $ptr) (i64.const 63)))))
        ;; Dominated checks on 1, 15, 62 must be folded away cleanly.
        (if (i64.ge_u (i64.const 1) (local.get $len)) (then (unreachable)))
        (local.set $s (i32.add (local.get $s) (i32.load8_u (i64.add (local.get $ptr) (i64.const 1)))))
        (if (i64.le_u (local.get $len) (i64.const 15)) (then (unreachable)))
        (local.set $s (i32.add (local.get $s) (i32.load8_u (i64.add (local.get $ptr) (i64.const 15)))))
        (if (i64.lt_u (local.get $len) (i64.const 63)) (then (unreachable)))
        (local.set $s (i32.add (local.get $s) (i32.load8_u (i64.add (local.get $ptr) (i64.const 62)))))
        (local.get $s))
      (func $sigma_stack (param $x i32) (param $y i32) (result i32)
        (local $l0 i32) (local $l1 i32) (local $l2 i32) (local $l3 i32)
        (local $l4 i32) (local $l5 i32) (local $l6 i32) (local $l7 i32)
        (local $l8 i32) (local $l9 i32) (local $l10 i32) (local $l11 i32)
        (local $l12 i32) (local $l13 i32) (local $l14 i32) (local $l15 i32)
        (local $acc i32) (local $i i32)
        (local.set $l0 (local.get $x)) (local.set $l1 (i32.add (local.get $x) (i32.const 1)))
        (local.set $l2 (i32.add (local.get $x) (i32.const 2))) (local.set $l3 (i32.add (local.get $x) (i32.const 3)))
        (local.set $l4 (i32.add (local.get $x) (i32.const 4))) (local.set $l5 (i32.add (local.get $x) (i32.const 5)))
        (local.set $l6 (i32.add (local.get $x) (i32.const 6))) (local.set $l7 (i32.add (local.get $x) (i32.const 7)))
        (local.set $l8 (i32.add (local.get $x) (i32.const 8))) (local.set $l9 (i32.add (local.get $x) (i32.const 9)))
        (local.set $l10 (i32.add (local.get $x) (i32.const 10))) (local.set $l11 (i32.add (local.get $x) (i32.const 11)))
        (local.set $l12 (i32.add (local.get $x) (i32.const 12))) (local.set $l13 (i32.add (local.get $x) (i32.const 13)))
        (local.set $l14 (i32.add (local.get $x) (i32.const 14))) (local.set $l15 (local.get $y))
        (block $done (loop $lp
          (br_if $done (i32.ge_u (local.get $i) (i32.const 4)))
          ;; Three consecutive Goose-style (i64.const; i32.wrap_i64) rotates on stack-resident $l15:
          ;; must NOT clobber gp_cache[$l15]!
          (local.set $acc (i32.xor (local.get $acc)
            (i32.xor
              (i32.xor
                (i32.or (i32.shr_u (local.get $l15) (i32.wrap_i64 (i64.const 2)))
                        (i32.shl (local.get $l15) (i32.wrap_i64 (i64.const 30))))
                (i32.or (i32.shr_u (local.get $l15) (i32.wrap_i64 (i64.const 13)))
                        (i32.shl (local.get $l15) (i32.wrap_i64 (i64.const 19)))))
              (i32.or (i32.shr_u (local.get $l15) (i32.wrap_i64 (i64.const 22)))
                      (i32.shl (local.get $l15) (i32.wrap_i64 (i64.const 10)))))))
          (local.set $l15 (i32.add (local.get $l15)
            (i32.add (local.get $l0) (i32.add (local.get $l1) (i32.add (local.get $l2)
              (i32.add (local.get $l3) (i32.add (local.get $l4) (i32.add (local.get $l5)
                (i32.add (local.get $l6) (i32.add (local.get $l7) (i32.add (local.get $l8)
                  (i32.add (local.get $l9) (i32.add (local.get $l10) (i32.add (local.get $l11)
                    (i32.add (local.get $l12) (i32.add (local.get $l13) (local.get $l14)))))))))))))))))
          (local.set $i (i32.add (local.get $i) (i32.const 1)))
          (br $lp)))
        (i32.add (local.get $acc) (local.get $l15)))
      (func (export "_start")
        (i32.store8 (i64.const 0) (i32.const 10))
        (i32.store8 (i64.const 1) (i32.const 20))
        (i32.store8 (i64.const 15) (i32.const 30))
        (i32.store8 (i64.const 62) (i32.const 40))
        (i32.store8 (i64.const 63) (i32.const 50))
        (if (i32.ne (call $sum_checked (i64.const 0) (i64.const 64)) (i32.const 150)) (then (unreachable)))
        ;; Exact reference value for sigma_stack(7, 0x6a09e667)
        (if (i32.ne (call $sigma_stack (i32.const 7) (i32.const 0x6a09e667)) (i32.const 0x69977199)) (then (unreachable)))))"""
    # Compute reference sigma_stack(7, 0x6a09e667) in Python to keep the expected constant self-evident.
    def ror32(v: int, n: int) -> int:
        return ((v >> n) | ((v << (32 - n)) & 0xFFFFFFFF)) & 0xFFFFFFFF
    x, l15, acc = 7, 0x6A09E667, 0
    step_sum = sum((x + k) & 0xFFFFFFFF for k in range(15)) & 0xFFFFFFFF
    for _ in range(4):
        acc = (acc ^ (ror32(l15, 2) ^ ror32(l15, 13) ^ ror32(l15, 22))) & 0xFFFFFFFF
        l15 = (l15 + step_sum) & 0xFFFFFFFF
    exp_sigma = (acc + l15) & 0xFFFFFFFF
    wat_ok = wat_ok.replace("0x69977199", f"0x{exp_sigma:08x}")
    wasm_ok = encode(conf, tmp, "minlen-ror-ok", wat_ok)
    for extra, tag in (([], "opt"), (["--target-cpu", "x86-64-v2"], "v2"), (["--baseline"], "base")):
        exe = tmp / f"minlen-ror-ok-{tag}.elf"
        run([aot, str(wasm_ok), "--backend", "x64", *extra, "-o", str(exe)])
        run([str(exe)])

    # 2. Mutating $len after a dominating check must invalidate min_len so the later check traps!
    wat_trap = """(module
      (memory (export "memory") i64 1)
      (func $mut_trap (param $len i64) (result i32)
        (if (i64.ge_u (i64.const 63) (local.get $len)) (then (unreachable)))
        (local.set $len (i64.const 10))
        (if (i64.ge_u (i64.const 15) (local.get $len)) (then (unreachable)))
        (i32.const 1))
      (func (export "_start")
        (drop (call $mut_trap (i64.const 64)))))"""
    wasm_trap = encode(conf, tmp, "minlen-mut-trap", wat_trap)
    exe_trap = tmp / "minlen-mut-trap.elf"
    run([aot, str(wasm_trap), "--backend", "x64", "-o", str(exe_trap)])
    res = subprocess.run([str(exe_trap)], capture_output=True)
    assert res.returncode != 0, "expected min_len invalidation after local.set $len to trap"


def check_copy_root_and_dom_cmp(aot: str, conf: str, cli: str, tmp: Path) -> None:
    """Verify immutable single-def copy roots and scoped dominated comparison elimination."""
    wat = r"""(module
      (func $mod_idx (param $i i32) (param $n i32) (result i32)
        (if (i32.ge_u (local.get $i) (local.get $n)) (then (return (i32.const 0))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (if (i32.ge_u (local.get $i) (local.get $n)) (then (unreachable)))
        (local.get $i))
      (func $mod_bound (param $i i32) (param $n i32) (result i32)
        (if (i32.ge_u (local.get $i) (local.get $n)) (then (return (i32.const 0))))
        (local.set $n (i32.sub (local.get $n) (i32.const 1)))
        (if (i32.ge_u (local.get $i) (local.get $n)) (then (unreachable)))
        (local.get $i))
      (func $non_exit_if (param $i i32) (param $n i32) (result i32)
        (local $d i32)
        (if (i32.ge_u (local.get $i) (local.get $n)) (then (local.set $d (i32.const 1))))
        (if (i32.ge_u (local.get $i) (local.get $n)) (then (unreachable)))
        (local.get $i))
      (func $inner_br_to_if_end (param $i i32) (param $n i32) (result i32)
        (if (i32.ge_u (local.get $i) (local.get $n))
          (then (block (br 1)) (return (i32.const 0))))
        (if (i32.ge_u (local.get $i) (local.get $n)) (then (unreachable)))
        (local.get $i))
      (func $else_mod (param $i i32) (param $n i32) (result i32)
        (if (i32.ge_u (local.get $i) (local.get $n))
          (then (return (i32.const 0)))
          (else (local.set $i (i32.add (local.get $i) (i32.const 1)))))
        (if (i32.ge_u (local.get $i) (local.get $n)) (then (unreachable)))
        (local.get $i))
      (func $loop_mod_copy (param $i i32) (param $n i32) (result i32)
        (local $src i32) (local $dst i32) (local $k i32)
        (loop $L
          (local.set $src (i32.add (local.get $n) (local.get $k)))
          (if (i32.eqz (local.get $k)) (then (local.set $dst (local.get $src))))
          (local.set $k (i32.add (local.get $k) (i32.const 1)))
          (br_if $L (i32.lt_u (local.get $k) (i32.const 2))))
        (if (i32.ge_u (local.get $i) (local.get $src)) (then (return (i32.const 0))))
        (if (i32.ge_u (local.get $i) (local.get $dst)) (then (unreachable)))
        (local.get $i))
      (func $cond_init_copy (param $i i32) (param $n i32) (result i32)
        (local $dst i32)
        (if (i32.gt_u (local.get $n) (i32.const 10)) (then (local.set $dst (local.get $n))))
        (if (i32.ge_u (local.get $i) (local.get $n)) (then (return (i32.const 0))))
        (if (i32.ge_u (local.get $i) (local.get $dst)) (then (unreachable)))
        (local.get $i))
      (func $dead_copy_def (param $i i32) (param $n i32) (result i32)
        (local $dst i32)
        (block (br 0) (local.set $dst (local.get $n)))
        (if (i32.ge_u (local.get $i) (local.get $n)) (then (return (i32.const 0))))
        (if (i32.ge_u (local.get $i) (local.get $dst)) (then (unreachable)))
        (local.get $i))
      (func $signed_vs_unsigned (param $i i32) (param $n i32) (result i32)
        (if (i32.ge_s (local.get $i) (local.get $n)) (then (return (i32.const 0))))
        (if (i32.ge_u (local.get $i) (local.get $n)) (then (unreachable)))
        (local.get $i))
      (func $unsigned_vs_signed (param $i i32) (param $n i32) (result i32)
        (if (i32.ge_u (local.get $i) (local.get $n)) (then (return (i32.const 0))))
        (if (i32.ge_s (local.get $i) (local.get $n)) (then (unreachable)))
        (local.get $i))
      (func $pos_chain (param $i i32) (param $n i32) (result i32)
        (local $c1 i32) (local $c2 i32)
        (block (block (local.set $c1 (local.get $n)) (br 1)))
        (local.set $c2 (local.get $c1))
        (if (i32.ge_u (local.get $i) (local.get $n)) (then (return (i32.const 99))))
        (if (i32.ge_u (local.get $i) (local.get $c2)) (then (unreachable)))
        (if (i32.le_u (local.get $c2) (local.get $i)) (then (unreachable)))
        (local.get $i))
      (func $pos_eqz_zero (param $n i32) (param $unused i32) (result i32)
        (if (i32.eqz (local.get $n)) (then (return (i32.const 99))))
        (if (i32.ge_u (i32.const 0) (local.get $n)) (then (unreachable)))
        (local.get $n))
      (func $pos_dup_trap (param $i i32) (param $n i32) (result i32)
        (if (i32.ge_u (local.get $i) (local.get $n)) (then (unreachable)))
        (if (i32.ge_u (local.get $i) (local.get $n)) (then (unreachable)))
        (local.get $i))
      (func $else_restores (param $i i32) (param $n i32) (result i32)
        (if (i32.ge_u (local.get $i) (local.get $n))
          (then (local.set $i (i32.const 0)) (return (i32.const 55)))
          (else (if (i32.ge_u (local.get $i) (local.get $n)) (then (unreachable)))))
        (local.get $i))
      (func $pos_br_if (param $i i32) (param $n i32) (result i32)
        (block $done
          (br_if $done (i32.ge_u (local.get $i) (local.get $n)))
          (if (i32.ge_u (local.get $i) (local.get $n)) (then (unreachable)))
          (return (local.get $i)))
        (i32.const 77))
      (func $block_eqz_br_if_no_leak (param $flag i32) (param $x i32) (result i32)
        (local $acc i32)
        (block $b1
          (br_if $b1 (i32.eqz (local.get $flag)))
          (local.set $acc (i32.add (local.get $x) (i32.const 10))))
        (block $b2
          (block $b3
            (br_if $b3 (i32.eqz (local.get $flag)))
            (return (i32.add (local.get $acc) (i32.const 100))))
          (return (i32.add (local.get $acc) (i32.const 200))))
        (i32.const 0))
      (func $nested_block_outer_br_if_no_leak (param $flag i32) (param $x i32) (result i32)
        (block $outer
          (block $inner
            (br_if $outer (local.get $flag)))
          (if (i32.ge_u (local.get $x) (i32.const 5)) (then (unreachable))))
        (if (i32.ge_u (local.get $x) (i32.const 5)) (then (return (i32.const 88))))
        (local.get $x))
    """
    names = [
        "mod_idx", "mod_bound", "non_exit_if", "inner_br_to_if_end", "else_mod",
        "loop_mod_copy", "cond_init_copy", "dead_copy_def",
        "signed_vs_unsigned", "unsigned_vs_signed",
        "pos_chain", "pos_eqz_zero", "pos_dup_trap", "else_restores", "pos_br_if",
        "block_eqz_br_if_no_leak", "nested_block_outer_br_if_no_leak",
    ]
    for name in names:
        wat += f"""
      (func (export "{name}") (param $p i32) (result i32)
        (call ${name}
          (i32.shr_s (i32.shl (i32.and (local.get $p) (i32.const 255)) (i32.const 24)) (i32.const 24))
          (i32.shr_s (i32.shl (i32.and (i32.shr_u (local.get $p) (i32.const 8)) (i32.const 255)) (i32.const 24)) (i32.const 24))))
    """
    wat += ")\n"
    wasm = encode(conf, tmp, "copy_dom_cmp", wat)
    so = tmp / "copy_dom_cmp.so"
    run([aot, str(wasm), "--backend", "x64", "--cdylib", "-o", str(so)])
    cases = [
        ("mod_idx", [(0, 2), (1, 2), (2, 2), (0, 0)]),
        ("mod_bound", [(0, 2), (1, 2), (2, 2), (0, 1)]),
        ("non_exit_if", [(0, 2), (2, 2), (3, 2)]),
        ("inner_br_to_if_end", [(0, 2), (2, 2), (3, 2)]),
        ("else_mod", [(0, 2), (1, 2), (2, 2)]),
        ("loop_mod_copy", [(0, 2), (1, 2), (2, 2), (3, 2)]),
        ("cond_init_copy", [(0, 5), (0, 11), (5, 11), (11, 11)]),
        ("dead_copy_def", [(0, 5), (5, 5)]),
        ("signed_vs_unsigned", [(-1, 5), (0, 5), (5, 5), (1, -1)]),
        ("unsigned_vs_signed", [(1, -1), (0, 5), (-1, 5), (5, 5)]),
        ("pos_chain", [(0, 5), (4, 5), (5, 5), (0, 0)]),
        ("pos_eqz_zero", [(0, 0), (1, 0), (5, 0)]),
        ("pos_dup_trap", [(0, 5), (5, 5), (0, 0)]),
        ("else_restores", [(0, 5), (4, 5), (5, 5)]),
        ("pos_br_if", [(0, 5), (4, 5), (5, 5), (0, 0)]),
        ("block_eqz_br_if_no_leak", [(0, 3), (1, 3), (0, 0), (2, 5)]),
        ("nested_block_outer_br_if_no_leak", [(1, 7), (1, 2), (0, 2), (0, 7)]),
    ]
    for fn, pairs in cases:
        for a, b in pairs:
            packed = (a & 0xFF) | ((b & 0xFF) << 8)
            st, got = call_cdylib_i32(so, fn, packed)
            interp = subprocess.run([cli, "run", str(wasm), fn, f"i32:{packed}"], capture_output=True, text=True)
            if interp.returncode != 0:
                assert st != 0, f"{fn}({a},{b}) should trap but returned {got}"
            else:
                want = int(interp.stdout.strip().split("(")[1].rstrip(")"))
                assert st == 0 and got == want, f"{fn}({a},{b}): got {(st, got)} want {(0, want)}"

    # Verify redundant dominated checks through a 2-hop copy chain are actually removed in x64 code.
    base_wat = r"""(module
      (func (export "run") (param $n i32) (result i32)
        (local $c1 i32) (local $c2 i32) (local $i i32) (local $s i32)
        (block (block (local.set $c1 (local.get $n)) (br 1)))
        (local.set $c2 (local.get $c1))
        (block $out
          (loop $L
            (if (i32.ge_u (local.get $i) (local.get $n)) (then (br $out)))
            EXTRA
            (local.set $s (i32.add (local.get $s) (local.get $i)))
            (local.set $i (i32.add (local.get $i) (i32.const 1)))
            (br $L)))
        (local.get $s)))"""
    w_clean = encode(conf, tmp, "dom_clean", base_wat.replace("EXTRA", ""))
    w_extra = encode(conf, tmp, "dom_extra", base_wat.replace(
        "EXTRA", "(if (i32.ge_u (local.get $i) (local.get $c2)) (then (unreachable)))"))
    so_clean = tmp / "dom_clean.so"
    so_extra = tmp / "dom_extra.so"
    run([aot, str(w_clean), "--backend", "x64", "--cdylib", "-o", str(so_clean)])
    run([aot, str(w_extra), "--backend", "x64", "--cdylib", "-o", str(so_extra)])
    cmp_clean = sum(1 for l in run(["objdump", "-d", "--no-show-raw-insn", str(so_clean)]).stdout.splitlines() if "\tcmp " in l)
    cmp_extra = sum(1 for l in run(["objdump", "-d", "--no-show-raw-insn", str(so_extra)]).stdout.splitlines() if "\tcmp " in l)
    assert cmp_extra == cmp_clean, f"expected dominated copy-chain check to be eliminated: clean={cmp_clean}, extra={cmp_extra}"
    st, val = call_cdylib_i32(so_extra, "run", 10)
    assert st == 0 and val == 45, (st, val)


def check_cold_trap_inline_and_copy_prop(aot: str, conf: str, cli: str, tmp: Path) -> None:
    """Verify HW_CAPS_SLOT=48, non-inlining of cold trap stubs (preserving vpair+cold-trap folding), and intra-BB copy propagation soundness."""
    # 1. Non-returning trap stub must NOT be inlined so `if(void) { i32.const c; call trap; unreachable } end`
    #    keeps `vpair` in GP registers without XMM pack/unpack, and still traps on out-of-bounds.
    trap_wat = r"""(module
      (memory (export "memory") i64 1 2)
      (func $panic (param i32 i32 i32) (unreachable))
      (func $trap_bounds (param $line i32)
        (call $panic (i32.const 100) (i32.const 16) (local.get $line))
        (unreachable))
      (func $sum_vpair (param $ptr i64) (param $len i64) (result i64)
        (local $i i64) (local $acc i64)
        (local $p2 i64) (local $l2 i64) (local $i2 i64)
        (local $rem i64) (local $sub v128)
        (block $done
          (loop $lp
            (br_if $done (i64.gt_s (i64.add (local.get $i) (i64.const 8)) (local.get $len)))
            (local.set $p2 (local.get $ptr))
            (local.set $l2 (local.get $len))
            (local.set $i2 (local.get $i))
            (if (i64.gt_u (local.get $i2) (local.get $l2))
              (then (i32.const 11) (call $trap_bounds) (unreachable)))
            (local.set $rem (i64.sub (local.get $l2) (local.get $i2)))
            (if (i64.lt_s
                  (i64x2.extract_lane 1
                    (local.tee $sub
                      (i64x2.replace_lane 1
                        (i64x2.splat (i64.add (local.get $p2) (local.get $i2)))
                        (local.get $rem))))
                  (i64.const 8))
              (then (i32.const 12) (call $trap_bounds) (unreachable)))
            (local.set $acc (i64.xor (local.get $acc)
              (i64.load (i64x2.extract_lane 0 (local.get $sub)))))
            (local.set $i (i64.add (local.get $i) (i64.const 8)))
            (br $lp)))
        (local.get $acc))
      (func $oob_call (param $bad i64) (result i64)
        (if (i64.gt_u (local.get $bad) (i64.const 8))
          (then (i32.const 99) (call $trap_bounds) (unreachable)))
        (local.get $bad))
      (func (export "_start")
        (i64.store (i64.const 0) (i64.const 0x0102030405060708))
        (i64.store (i64.const 8) (i64.const 0x1020304050607080))
        (if (i64.ne (call $sum_vpair (i64.const 0) (i64.const 16))
                    (i64.const 0x1122334455667788))
          (then (unreachable)))
        (if (i64.ne (call $oob_call (i64.const 8)) (i64.const 8))
          (then (unreachable)))))"""
    trap_wasm = encode(conf, tmp, "cold_trap_vpair", trap_wat)
    for extra, tag in (([], "opt"), (["--guard-pages"], "gp"), (["--target-cpu", "x86-64-v2"], "v2"), (["--baseline"], "base")):
        exe = tmp / f"cold_trap_vpair-{tag}.elf"
        run([aot, str(trap_wasm), "--backend", "x64", *extra, "-o", str(exe)])
        run([str(exe)])
    # Verify default standalone ELF has zero punpcklqdq AND probes HW_CAPS_SLOT=48 (0x30(%r15)), never 0x3d0(%r15).
    dis = run(["objdump", "-D", "-b", "binary", "-m", "i386:x86-64", "-M", "intel", str(tmp / "cold_trap_vpair-opt.elf")]).stdout
    assert "punpcklqdq" not in dis, "expected vpair + cold-trap folding to emit zero punpcklqdq"
    assert "[r15+0x30]" in dis, "expected standalone HW_CAPS_SLOT at [r15+0x30] (48)"
    assert "[r15+0x3d0]" not in dis, "standalone ELF must not touch [r15+0x3d0] (976)"

    # Verify cold trap actually fires when bounds check fails (without any secondary caller trap!).
    trap_fail_wat = trap_wat.replace(
        "(if (i64.ne (call $oob_call (i64.const 8)) (i64.const 8))\n          (then (unreachable)))",
        "(if (i64.ne (call $oob_call (i64.const 9)) (i64.const 9))\n          (then (unreachable)))",
    )
    assert trap_fail_wat != trap_wat
    trap_fail_wasm = encode(conf, tmp, "cold_trap_fail", trap_fail_wat)
    exe_fail = tmp / "cold_trap_fail.elf"
    run([aot, str(trap_fail_wasm), "--backend", "x64", "-o", str(exe_fail)])
    res = subprocess.run([str(exe_fail)], capture_output=True)
    assert res.returncode == 1 and b"Trap: unreachable" in res.stderr, (
        f"expected out-of-bounds cold trap rc=1 + Trap: unreachable, got rc={res.returncode} stderr={res.stderr!r}"
    )
    # Guard-disabled control: removing the guard from $oob_call must terminate normally with rc=0.
    trap_unguarded_wat = trap_fail_wat.replace(
        "(if (i64.gt_u (local.get $bad) (i64.const 8))\n          (then (i32.const 99) (call $trap_bounds) (unreachable)))",
        "(nop)",
    )
    assert trap_unguarded_wat != trap_fail_wat
    trap_unguarded_wasm = encode(conf, tmp, "cold_trap_unguarded", trap_unguarded_wat)
    exe_ok = tmp / "cold_trap_unguarded.elf"
    run([aot, str(trap_unguarded_wasm), "--backend", "x64", "-o", str(exe_ok)])
    run([str(exe_ok)])

    # 2. Intra-BB copy propagation soundness & differential equivalence against wtime-cli interpreter:
    #    chains, nop/block/cold-trap passthrough, source-overwrite after copy, 3-step swap,
    #    local.tee chains, control-flow merges, loop-carried copies, and dead write-only locals.
    cp_wat = r"""(module
      (func $trap_stub (param $c i32) (unreachable))
      (func $chain_and_overwrite (param $a i32) (param $b i32) (result i32)
        (local $c i32) (local $d i32) (local $e i32) (local $dead i32)
        (local.set $c (local.get $a))
        (nop)
        (block
          (local.set $d (local.get $c))
          (if (i32.eq (local.get $b) (i32.const 999))
            (then (i32.const 1) (call $trap_stub) (unreachable)))
          (local.set $e (local.get $d)))
        (local.set $dead (i32.add (local.get $a) (local.get $b)))
        ;; Overwrite source $a after copy: $c and $d must keep the original $a!
        (local.set $a (i32.add (local.get $b) (i32.const 77)))
        (i32.add (i32.mul (local.get $e) (i32.const 10))
          (i32.add (i32.mul (local.get $c) (i32.const 100)) (local.get $a))))
      (func $swap_vals (param $x i32) (param $y i32) (result i32)
        (local $t i32)
        (local.set $t (local.get $x))
        (local.set $x (local.get $y))
        (local.set $y (local.get $t))
        (i32.add (i32.mul (local.get $x) (i32.const 1000)) (local.get $y)))
      (func $tee_and_overwrite (param $x i32) (param $y i32) (result i32)
        (local $a i32) (local $b i32) (local $c i32)
        (local.set $b (local.tee $a (i32.add (local.get $x) (i32.const 3))))
        (local.set $c (local.get $b))
        (local.set $a (local.get $y))
        (i32.add (i32.mul (local.get $a) (i32.const 100))
          (i32.add (i32.mul (local.get $b) (i32.const 10)) (local.get $c))))
      (func $cf_merge (param $cond i32) (param $x i32) (result i32)
        (local $a i32) (local $b i32)
        (local.set $a (local.get $x))
        (local.set $b (local.get $a))
        (if (local.get $cond)
          (then (local.set $b (i32.add (local.get $x) (i32.const 50))))
          (else (local.set $a (i32.add (local.get $x) (i32.const 7)))))
        (i32.add (i32.mul (local.get $a) (i32.const 100)) (local.get $b)))
      (func $loop_copy (param $n i32) (param $seed i32) (result i32)
        (local $prev i32) (local $cur i32) (local $i i32)
        (local.set $cur (local.get $seed))
        (block $done
          (loop $lp
            (br_if $done (i32.ge_s (local.get $i) (local.get $n)))
            (local.set $prev (local.get $cur))
            (local.set $cur (i32.add (local.get $cur) (i32.const 3)))
            (local.set $i (i32.add (local.get $i) (i32.const 1)))
            (br $lp)))
        (i32.add (i32.mul (local.get $prev) (i32.const 100)) (local.get $cur)))
      (func (export "run") (param $p i32) (result i32)
        (local $a i32) (local $b i32)
        (local.set $a (i32.and (local.get $p) (i32.const 15)))
        (local.set $b (i32.and (i32.shr_u (local.get $p) (i32.const 4)) (i32.const 15)))
        (i32.xor
          (i32.xor (call $chain_and_overwrite (local.get $a) (local.get $b))
                   (call $swap_vals (local.get $a) (local.get $b)))
          (i32.xor
            (call $tee_and_overwrite (local.get $a) (local.get $b))
            (i32.xor (call $cf_merge (i32.and (local.get $a) (i32.const 1)) (local.get $b))
                     (call $loop_copy (local.get $a) (local.get $b)))))))"""
    cp_wasm = encode(conf, tmp, "copy_prop_soundness", cp_wat)
    for extra, tag in (([], "opt"), (["--target-cpu", "x86-64-v2"], "v2"), (["--baseline"], "base")):
        so = tmp / f"copy_prop_soundness-{tag}.so"
        run([aot, str(cp_wasm), "--backend", "x64", "--cdylib", *extra, "-o", str(so)])
        for p in (0, 1, 5, 16, 37, 83, 129, 255):
            st, got = call_cdylib_i32(so, "run", p)
            interp = subprocess.run([cli, "run", str(cp_wasm), "run", f"i32:{p}"], capture_output=True, text=True)
            assert interp.returncode == 0
            want = int(interp.stdout.strip().split("(")[1].rstrip(")"))
            assert st == 0 and got == want, f"copy_prop({tag}, p={p}): got {(st, got)} want {(0, want)}"


def check_cold_stub_vol_pinned(aot: str, conf: str, cli: str, tmp: Path) -> None:
    """Verify ColdGuardStub (void & chained identity) and ColdCallStub save/restore volatile-pinned regs (RDI/R11/R10/RSI) when lazy VK_LOCAL values sit on vs.stack, and verify pure-leaf R15 pinning never clobbers R15 when free_r14/free_r13_r14 addresses globals or mem0 bounds via R15."""
    # (A) ColdGuardStub & ColdCallStub with non-inlineable (self-recursive guard) callees
    wat = """(module
      (memory (export "memory") i64 2 4)
      (global $g (mut i64) (i64.const 0))
      (func $clobber_vol (param $a i64) (param $b i64) (param $c i64) (param $d i64) (param $e i64) (result i64)
        (if (i64.eqz (local.get $e))
          (then (return (call $clobber_vol (local.get $b) (local.get $a) (local.get $c) (local.get $d) (i64.const 1)))))
        (i64.store (i64.const 8192)
          (i64.add (i64.xor (local.get $a) (local.get $b))
            (i64.add (i64.mul (local.get $c) (local.get $d)) (local.get $e))))
        (local.get $a))
      (func $id_guard (param $p i64) (param $n i64) (result i64)
        (local $gv i64)
        (block (loop (local.set $gv (global.get $g))
          (loop (br_if 2 (i64.eqz (local.get $gv)))
            (if (i64.eqz (local.get $n))
              (then (drop (call $id_guard (local.get $p) (i64.const 1)))))
            (drop (call $clobber_vol
              (i64.const 0x1111222233334444) (i64.const 0x5555666677778888)
              (local.get $p) (local.get $n) (i64.const 0x9999aaaabbbbcccc)))
            (br 2))))
        (local.get $p))
      (func $void_guard (param $p i64) (param $n i64)
        (local $gv i64)
        (block (loop (local.set $gv (global.get $g))
          (loop (br_if 2 (i64.eqz (local.get $gv)))
            (if (i64.eqz (local.get $n))
              (then (call $void_guard (local.get $p) (i64.const 1))))
            (drop (call $clobber_vol
              (i64.const 0xdeadbeefcafebabe) (local.get $p)
              (local.get $n) (i64.const 7) (i64.const 13)))
            (br 2)))))
      (func $combine (param $orig_p i64) (param $shifted v128) (param $tag i64) (result i64)
        (if (i64.eqz (local.get $tag))
          (then (return (call $combine (local.get $orig_p) (local.get $shifted) (i64.const 1)))))
        (i64.add (i64.mul (local.get $orig_p) (i64.const 1000))
          (i64.add (i64x2.extract_lane 0 (local.get $shifted))
            (i64.add (i64.mul (i64x2.extract_lane 1 (local.get $shifted)) (i64.const 17))
              (local.get $tag)))))
      ;; Exact pattern from crypto ec_zero caller: p0 stays in volatile RDI, pushed lazily as
      ;; VK_LOCAL(0) below a chained ColdGuardStub, then overwritten by local.set 0 after the guard!
      (func $lazy_across_id_guard (param $p i64) (param $tag i64) (result i64)
        (local $v v128)
        (local.get $p)
        (local.set $p
          (call $id_guard
            (i64.add (call $id_guard (local.get $p) (i64.const 64)) (i64.const 16))
            (i64.const 8)))
        (local.set $v
          (i64x2.replace_lane 1
            (i64x2.splat (i64.add (local.get $p) (i64.const 1)))
            (i64.extend_i32_u (i32.load8_u (local.get $p)))))
        (local.get $v)
        (local.get $tag)
        (call $combine))
      ;; Void ColdGuardStub with lazy VK_LOCAL(0) on vs.stack below the guard!
      (func $lazy_across_void_guard (param $p i64) (param $tag i64) (result i64)
        (local.get $p)
        (call $void_guard (local.get $p) (i64.const 32))
        (local.set $p (i64.add (local.get $tag) (i64.const 99)))
        (i64.add (i64.mul (i64.const 10) (local.get $p))))
      ;; ColdCallStub (if (cond) call) with lazy VK_LOCAL(0) below the branch!
      (func $cold_side (param $x i64)
        (if (i64.eqz (local.get $x))
          (then (call $cold_side (i64.const 1))))
        (drop (call $clobber_vol
          (i64.const 0xaaaa111122223333) (local.get $x)
          (i64.const 3) (i64.const 4) (i64.const 5))))
      (func $lazy_across_cold_call (param $p i64) (param $flag i32) (result i64)
        (local.get $p)
        (if (local.get $flag)
          (then (call $cold_side (local.get $p))))
        (local.set $p (i64.const 7))
        (i64.add (local.get $p)))
      ;; Pure leaf with global.get/set and high register pressure: must NOT pin R15 under free_r14!
      (func $leaf_globals_pressure (export "leaf_globals_pressure") (param $a i64) (param $b i64) (result i64)
        (local $c i64) (local $d i64) (local $e i64) (local $f i64) (local $h i64) (local $k i64) (local $m i64) (local $i i64)
        (local.set $c (i64.add (local.get $a) (i64.const 11)))
        (local.set $d (i64.add (local.get $b) (i64.const 22)))
        (local.set $e (i64.xor (local.get $c) (local.get $d)))
        (local.set $f (i64.add (local.get $e) (global.get $g)))
        (local.set $h (i64.mul (local.get $c) (i64.const 3)))
        (local.set $k (i64.mul (local.get $d) (i64.const 5)))
        (local.set $m (i64.add (local.get $h) (local.get $k)))
        (local.set $i (i64.const 0))
        (loop $lp
          (global.set $g (i64.add (global.get $g) (i64.const 1)))
          (local.set $m (i64.add (local.get $m) (global.get $g)))
          (local.set $i (i64.add (local.get $i) (i64.const 1)))
          (br_if $lp (i64.lt_u (local.get $i) (i64.const 4))))
        (i64.add (global.get $g)
          (i64.add (local.get $a) (i64.add (local.get $b)
            (i64.add (local.get $c) (i64.add (local.get $d)
              (i64.add (local.get $e) (i64.add (local.get $f)
                (i64.add (local.get $h) (i64.add (local.get $k) (local.get $m)))))))))))
      (func (export "_start")
        (i32.store8 (i64.const 116) (i32.const 42))
        ;; Hot path (guard off)
        (global.set $g (i64.const 0))
        ;; orig_p=100, shifted=(117, 42), tag=5 => 100000 + 117 + 714 + 5 = 100836
        (if (i64.ne (call $lazy_across_id_guard (i64.const 100) (i64.const 5)) (i64.const 100836))
          (then (unreachable)))
        ;; void guard: 100 + 10*(5+99) = 1140
        (if (i64.ne (call $lazy_across_void_guard (i64.const 100) (i64.const 5)) (i64.const 1140))
          (then (unreachable)))
        ;; cold call off: 100 + 7 = 107
        (if (i64.ne (call $lazy_across_cold_call (i64.const 100) (i32.const 0)) (i64.const 107))
          (then (unreachable)))
        ;; Cold path (guard ON + cold call ON): must preserve volatile-pinned p0 across stub!
        (global.set $g (i64.const 1))
        (if (i64.ne (call $lazy_across_id_guard (i64.const 100) (i64.const 5)) (i64.const 100836))
          (then (unreachable)))
        (if (i64.ne (call $lazy_across_void_guard (i64.const 100) (i64.const 5)) (i64.const 1140))
          (then (unreachable)))
        (if (i64.ne (call $lazy_across_cold_call (i64.const 100) (i32.const 1)) (i64.const 107))
          (then (unreachable)))
        ;; Pure leaf with global.get/set under free_r14: g starts 1 -> 2+3+4+5 added to m (+14), final g=5 (+3 over 2) => 768+14+3 = 785
        (if (i64.ne (call $leaf_globals_pressure (i64.const 10) (i64.const 20)) (i64.const 785))
          (then (unreachable)))
        (if (i64.ne (global.get $g) (i64.const 5))
          (then (unreachable)))))"""
    wasm = encode(conf, tmp, "cold_stub_vol_pinned", wat)
    run([cli, "run", str(wasm), "_start"])
    for extra, tag in (
        ([], "opt"),
        (["--guard-pages"], "gp"),
        (["--target-cpu", "x86-64-v2"], "v2"),
        (["--baseline"], "base"),
    ):
        exe = tmp / f"cold_stub_vol_pinned-{tag}.elf"
        run([aot, str(wasm), "--backend", "x64", *extra, "-o", str(exe)])
        run([str(exe)])
    # (B) Memory32 pure leaf with loads/stores, globals, and heavy register pressure under free_r13_r14
    wat32 = """(module
      (memory (export "memory") 2 4)
      (global $g (mut i32) (i32.const 7))
      (func $leaf_m32 (export "leaf_m32") (param $p i32) (param $q i32) (result i32)
        (local $a i32) (local $b i32) (local $c i32) (local $d i32)
        (local $e i32) (local $f i32) (local $h i32) (local $k i32) (local $i i32)
        (local.set $a (i32.add (local.get $p) (i32.const 1)))
        (local.set $b (i32.add (local.get $q) (i32.const 2)))
        (local.set $c (i32.add (local.get $a) (local.get $b)))
        (local.set $d (i32.xor (local.get $a) (i32.const 0x55)))
        (local.set $e (i32.xor (local.get $b) (i32.const 0xaa)))
        (local.set $f (i32.add (local.get $c) (local.get $d)))
        (local.set $h (i32.add (local.get $e) (global.get $g)))
        (local.set $k (i32.const 0))
        (local.set $i (i32.const 0))
        (loop $lp
          (i32.store (i32.add (local.get $p) (i32.shl (local.get $i) (i32.const 2)))
            (i32.add (local.get $a) (i32.add (local.get $i) (global.get $g))))
          (local.set $k (i32.add (local.get $k)
            (i32.load (i32.add (local.get $p) (i32.shl (local.get $i) (i32.const 2))))))
          (local.set $i (i32.add (local.get $i) (i32.const 1)))
          (br_if $lp (i32.lt_u (local.get $i) (i32.const 8))))
        (global.set $g (i32.add (global.get $g) (i32.const 3)))
        (i32.add (local.get $k)
          (i32.add (local.get $a) (i32.add (local.get $b)
            (i32.add (local.get $c) (i32.add (local.get $d)
              (i32.add (local.get $e) (i32.add (local.get $f) (i32.add (local.get $h) (global.get $g))))))))))
      (func (export "_start")
        (local $r i32)
        (local.set $r (call $leaf_m32 (i32.const 64) (i32.const 12)))
        (if (i32.ne (global.get $g) (i32.const 10)) (then (unreachable)))
        (if (i32.ne (local.get $r) (i32.const 1226)) (then (unreachable)))))"""
    wasm32 = encode(conf, tmp, "leaf_r15_m32", wat32)
    run([cli, "run", str(wasm32), "_start"])
    for extra, tag in (
        ([], "opt"),
        (["--guard-pages"], "gp"),
        (["--target-cpu", "x86-64-v2"], "v2"),
        (["--baseline"], "base"),
    ):
        exe = tmp / f"leaf_r15_m32-{tag}.elf"
        run([aot, str(wasm32), "--backend", "x64", *extra, "-o", str(exe)])
        run([str(exe)])


def check_pr4_moves_flags_writes(aot: str, conf: str, tmp: Path) -> None:
    """Verify dynamic spare-GPR mem->mem moves, shift/zero flags, LEA mul 3/5/9, and v128.load*_lane reads."""
    wat = """(module
      (memory 1)
      (global $g (mut i32) (i32.const 17))
      (func $many (param $a0 i64) (param $a1 i64) (param $a2 i64) (param $a3 i64)
                  (param $a4 i64) (param $a5 i64) (param $a6 i64) (param $a7 i64)
                  (param $a8 i64) (param $a9 i64) (param $a10 i64) (param $a11 i64)
                  (result i64 i64 i64 i64)
        (i64.add (local.get $a0) (local.get $a8))
        (i64.add (local.get $a1) (local.get $a9))
        (i64.add (local.get $a2) (local.get $a10))
        (i64.add (i64.add (local.get $a3) (local.get $a11))
          (i64.add (i64.add (local.get $a4) (local.get $a5))
                   (i64.add (local.get $a6) (local.get $a7)))))
      (func $caller (param $x i64) (result i64)
        (local $r0 i64) (local $r1 i64) (local $r2 i64) (local $r3 i64)
        (local $k0 i64) (local $k1 i64) (local $k2 i64) (local $k3 i64)
        (local $k4 i64) (local $k5 i64) (local $k6 i64) (local $k7 i64)
        (local $k8 i64) (local $k9 i64) (local $k10 i64) (local $k11 i64)
        (local.set $k0 (i64.add (local.get $x) (i64.const 1)))
        (local.set $k1 (i64.add (local.get $x) (i64.const 2)))
        (local.set $k2 (i64.add (local.get $x) (i64.const 3)))
        (local.set $k3 (i64.add (local.get $x) (i64.const 4)))
        (local.set $k4 (i64.add (local.get $x) (i64.const 5)))
        (local.set $k5 (i64.add (local.get $x) (i64.const 6)))
        (local.set $k6 (i64.add (local.get $x) (i64.const 7)))
        (local.set $k7 (i64.add (local.get $x) (i64.const 8)))
        (local.set $k8 (i64.add (local.get $x) (i64.const 9)))
        (local.set $k9 (i64.add (local.get $x) (i64.const 10)))
        (local.set $k10 (i64.add (local.get $x) (i64.const 11)))
        (local.set $k11 (i64.add (local.get $x) (i64.const 12)))
        (call $many (local.get $k0) (local.get $k1) (local.get $k2) (local.get $k3)
                    (local.get $k4) (local.get $k5) (local.get $k6) (local.get $k7)
                    (local.get $k8) (local.get $k9) (local.get $k10) (local.get $k11))
        (local.set $r3) (local.set $r2) (local.set $r1) (local.set $r0)
        ;; Use all k0..k11 again after the call so they live in stack slots across the call.
        (i64.add
          (i64.add (i64.add (local.get $r0) (local.get $r1))
                   (i64.add (local.get $r2) (local.get $r3)))
          (i64.add
            (i64.add (i64.add (local.get $k0) (local.get $k1))
                     (i64.add (local.get $k2) (local.get $k3)))
            (i64.add (i64.add (local.get $k8) (local.get $k9))
                     (i64.add (local.get $k10) (local.get $k11))))))
      (func $mul_lea (param $a i32) (param $b i64) (result i64)
        (i64.add
          (i64.extend_i32_u
            (i32.add (i32.mul (local.get $a) (i32.const 3))
              (i32.add (i32.mul (local.get $a) (i32.const 5))
                       (i32.mul (local.get $a) (i32.const 9)))))
          (i64.add (i64.mul (local.get $b) (i64.const 3))
            (i64.add (i64.mul (local.get $b) (i64.const 5))
                     (i64.mul (local.get $b) (i64.const 9))))))
      (func $shift_flags (param $x i32) (param $y i64) (result i32)
        (local $r i32)
        (if (i32.eqz (i32.shl (local.get $x) (i32.const 1)))
          (then (local.set $r (i32.add (local.get $r) (i32.const 1)))))
        (if (i32.ne (i32.shr_u (local.get $x) (i32.const 31)) (i32.const 0))
          (then (local.set $r (i32.add (local.get $r) (i32.const 2)))))
        (if (i32.eqz (i32.shr_s (local.get $x) (i32.const 31)))
          (then (local.set $r (i32.add (local.get $r) (i32.const 4)))))
        (if (i64.eqz (i64.shl (local.get $y) (i64.const 1)))
          (then (local.set $r (i32.add (local.get $r) (i32.const 8)))))
        (local.get $r))
      (func $load_lane_read (param $p i32) (result i32)
        (i32x4.extract_lane 1
          (v128.load32_lane 1 (local.get $p) (v128.const i32x4 0 0 0 0))))
      (func $store_lane_write (param $p i32) (param $v i32)
        (v128.store32_lane 0 (local.get $p) (i32x4.splat (local.get $v))))
      (func $lane_alias (param $p i32) (result i32)
        (local $a i32) (local $b i32) (local $c i32)
        (i32.store (local.get $p) (i32.const 42))
        (local.set $a (i32.load (local.get $p)))
        (local.set $b (call $load_lane_read (local.get $p)))
        (call $store_lane_write (local.get $p) (i32.const 99))
        (local.set $c (i32.load (local.get $p)))
        (i32.add (i32.add (local.get $a) (local.get $b)) (local.get $c)))
      (func (export "_start")
        ;; caller(10): many(11..22) -> sum(11..22) = 198; extra k0..k3+k8..k11 = 50+82 = 132 -> 330
        (if (i64.ne (call $caller (i64.const 10)) (i64.const 330)) (then (unreachable)))
        ;; mul_lea(0x20000001, -7): i32 wrap (0x20000001*17)=0x20000011=536870929; i64 (-7*17)=-119 -> 536870810
        (if (i64.ne (call $mul_lea (i32.const 0x20000001) (i64.const -7)) (i64.const 536870810)) (then (unreachable)))
        ;; shift_flags(0x80000000, 0x8000000000000000): shl 1 == 0 (+1), shr_u 31 == 1 (+2), shr_s 31 == -1 (+0), y<<1 == 0 (+8) -> 11
        (if (i32.ne (call $shift_flags (i32.const 0x80000000) (i64.const 0x8000000000000000)) (i32.const 11)) (then (unreachable)))
        ;; shift_flags(1, 1): shl 1 != 0, shr_u 31 == 0, shr_s 31 == 0 (+4), y<<1 != 0 -> 4
        (if (i32.ne (call $shift_flags (i32.const 1) (i64.const 1)) (i32.const 4)) (then (unreachable)))
        ;; lane_alias(64): a=42, b=42, store_lane_write sets 99, c=99 -> 183
        (if (i32.ne (call $lane_alias (i32.const 64)) (i32.const 183)) (then (unreachable)))))"""
    wasm = encode(conf, tmp, "pr4-moves-flags-writes", wat)
    for extra, tag in (([], "opt"), (["--guard-pages"], "gp"), (["--opt-size"], "small"), (["--baseline"], "base")):
        exe = tmp / f"pr4-mf-{tag}.elf"
        run([aot, str(wasm), "--backend", "x64", *extra, "-o", str(exe)])
        run([str(exe)])


def check_r22_audit_regressions(aot: str, conf: str, cli: str, wgoose: str, tmp: Path) -> None:
    """Regressions for Round 22/23 audit findings:
    1. P0-R22-1 / P3-R23-1: CRC-32 checked-increment matcher must reject all 6 alias pairs
       (t1==t2, t1==t3, t2==t3, t1==cursor, t2==cursor, t3==cursor) and byte_tmp==tee_loc
       (verified both semantically and via 0 pclmulqdq in disassembly), while distinct temps emit pclmulqdq.
    2. P0-R22-2: Fast Store spill path must preserve live R10 (mem addr / fs_mat_cmp / stack rhs), popped operand regs, and ucomi flags.
    3. P1-R22-1: Interprocedural R14 dependency must propagate across always-trapping direct callees so ColdCallStub preserves R14 globals base."""
    # (1) P0-R22-1 / P3-R23-1: All 6 checked-increment alias pairs + byte_tmp==tee_loc (must NOT emit pclmulqdq)
    #     vs distinct t1/t2/t3/cursor in a separate module (MUST emit pclmulqdq).
    crc_helpers = r"""(memory (export "memory") i64 2 4)
      (func $trap_ovf (unreachable))
      (func $init_tbl
        (local $n i32) (local $c i32) (local $k i32)
        (local.set $n (i32.const 0))
        (loop $outer
          (local.set $c (local.get $n))
          (local.set $k (i32.const 0))
          (loop $inner
            (if (i32.and (local.get $c) (i32.const 1))
              (then (local.set $c (i32.xor (i32.const 0xedb88320) (i32.shr_u (local.get $c) (i32.const 1)))))
              (else (local.set $c (i32.shr_u (local.get $c) (i32.const 1)))))
            (local.set $k (i32.add (local.get $k) (i32.const 1)))
            (br_if $inner (i32.lt_u (local.get $k) (i32.const 8))))
          (i32.store (i64.add (i64.const 1024) (i64.shl (i64.extend_i32_u (local.get $n)) (i64.const 2))) (local.get $c))
          (local.set $n (i32.add (local.get $n) (i32.const 1)))
          (br_if $outer (i32.lt_u (local.get $n) (i32.const 256)))))
      (func $init_data
        (local $i i64)
        (local.set $i (i64.const 0))
        (loop $lp
          (i32.store8 (i64.add (i64.const 4096) (local.get $i))
            (i32.wrap_i64 (i64.add (i64.mul (local.get $i) (i64.const 37)) (i64.const 11))))
          (local.set $i (i64.add (local.get $i) (i64.const 1)))
          (br_if $lp (i64.lt_u (local.get $i) (i64.const 300)))))"""

    def make_checked_inc_crc(name: str, t1: str, t2: str, t3: str) -> str:
        return f"""
      (func ${name} (param $ptr i64) (param $lim i64) (param $tbl i64) (result i64)
        (local $cur i64) (local $crc i32) (local $t1 i64) (local $t2 i64) (local $t3 i64)
        (local.set $cur (i64.const 1))
        (local.set $crc (i32.const -1))
        (block $done
          (loop $lp
            (br_if $done (i64.ge_s (local.get $cur) (local.get $lim)))
            (local.set $crc
              (i32.xor
                (i32.load (i64.add (local.get $tbl)
                  (i64.shl (i64.extend_i32_u
                    (i32.xor (i32.and (local.get $crc) (i32.const 255))
                             (i32.load8_u (i64.add (local.get $ptr) (local.get $cur))))) (i64.const 2))))
                (i32.shr_u (local.get $crc) (i32.const 8))))
            (local.get $cur)
            (i64.const 1)
            (local.set {t1})
            (local.tee {t2})
            (local.get {t1})
            (i64.add)
            (local.set {t3})
            (local.get {t2}) (local.get {t3}) (i64.xor)
            (local.get {t1}) (local.get {t3}) (i64.xor)
            (i64.and) (i64.const 0) (i64.lt_s)
            (if (then (call $trap_ovf) (unreachable)))
            (local.set $cur (local.get {t3}))
            (br $lp)))
        (i64.or (i64.shl (local.get $cur) (i64.const 32)) (i64.extend_i32_u (local.get $crc))))"""

    alias_specs = [
        ("crc_alias_t1_t2", "$t1", "$t1", "$t3", 130),
        ("crc_alias_t1_t3", "$t1", "$t2", "$t1", 130),
        ("crc_alias_t2_t3", "$t1", "$t2", "$t2", 130),
        ("crc_alias_t1_cur", "$cur", "$t2", "$t3", 130),
        ("crc_alias_t2_cur", "$t1", "$cur", "$t3", 130),
        ("crc_alias_t3_cur", "$t1", "$t2", "$cur", 130),
    ]
    alias_funcs = "".join(make_checked_inc_crc(n, a1, a2, a3) for n, a1, a2, a3, _ in alias_specs)
    alias_exports = "".join(
        f"""
      (func (export "run_{n}") (result i64)
        (call $init_tbl) (call $init_data)
        (call ${n} (i64.const 4096) (i64.const {lim}) (i64.const 1024)))"""
        for n, _, _, _, lim in alias_specs
    )
    alias_wat = f"""(module
      {crc_helpers}
      {alias_funcs}
      ;; Aliased byte_tmp == tee_loc: tee overwrites byte_tmp with crc before byte_tmp is read!
      ;; Starting at crc=18 keeps index = (18&255)^18 = 0 in bounds (tbl[0]=0 -> crc stays 0),
      ;; whereas mis-accelerating with PCLMULQDQ produces the non-zero IEEE CRC-32 of the buffer!
      (func $crc_alias_byte_tee (param $ptr i64) (param $lim i64) (param $tbl i64) (result i64)
        (local $cur i64) (local $crc i32) (local $b i32)
        (local.set $cur (i64.const 0))
        (local.set $crc (i32.const 18))
        (block $done
          (loop $lp
            (br_if $done (i64.ge_s (local.get $cur) (local.get $lim)))
            (local.set $b (i32.load8_u (i64.add (local.get $ptr) (local.get $cur))))
            (local.set $crc
              (i32.xor
                (i32.load (i64.add (local.get $tbl)
                  (i64.shl (i64.extend_i32_u
                    (i32.xor (i32.and (local.tee $b (local.get $crc)) (i32.const 255))
                             (local.get $b))) (i64.const 2))))
                (i32.shr_u (local.get $crc) (i32.const 8))))
            (local.set $cur (i64.add (local.get $cur) (i64.const 1)))
            (br $lp)))
        (i64.or (i64.shl (local.get $cur) (i64.const 32)) (i64.extend_i32_u (local.get $crc))))
      {alias_exports}
      (func (export "run_crc_alias_byte_tee") (result i64)
        (call $init_tbl) (call $init_data)
        (call $crc_alias_byte_tee (i64.const 4096) (i64.const 200) (i64.const 1024)))
      (func (export "_start")
        (call $init_tbl) (call $init_data)
        ;;PLACEHOLDER_ALIAS_CHECKS
      ))"""
    alias_ref_wasm = encode(conf, tmp, "r22_crc32_alias_ref", alias_wat)
    alias_checks = []
    for n, _, _, _, lim in alias_specs:
        want = int(run([cli, "run", str(alias_ref_wasm), f"run_{n}"]).stdout.strip().split("(")[1].rstrip(")")) & 0xFFFFFFFFFFFFFFFF
        if n == "crc_alias_t1_t2":
            assert (want >> 32) == 256, f"expected doubled cursor 256, got {want >> 32}"
        alias_checks.append(f"(if (i64.ne (call ${n} (i64.const 4096) (i64.const {lim}) (i64.const 1024)) (i64.const {want})) (then (unreachable)))")
    want_byte_tee = int(run([cli, "run", str(alias_ref_wasm), "run_crc_alias_byte_tee"]).stdout.strip().split("(")[1].rstrip(")")) & 0xFFFFFFFFFFFFFFFF
    alias_checks.append(f"(if (i64.ne (call $crc_alias_byte_tee (i64.const 4096) (i64.const 200) (i64.const 1024)) (i64.const {want_byte_tee})) (then (unreachable)))")
    alias_check_wasm = encode(conf, tmp, "r22_crc32_alias_only", alias_wat.replace(";;PLACEHOLDER_ALIAS_CHECKS", "\n        ".join(alias_checks)))

    distinct_wat = f"""(module
      {crc_helpers}
      {make_checked_inc_crc("crc_distinct", "$t1", "$t2", "$t3")}
      (func (export "run_distinct") (result i64)
        (call $init_tbl) (call $init_data)
        (call $crc_distinct (i64.const 4096) (i64.const 130) (i64.const 1024)))
      (func (export "_start")
        (call $init_tbl) (call $init_data)
        ;;PLACEHOLDER_DISTINCT_CHECK
      ))"""
    distinct_ref_wasm = encode(conf, tmp, "r22_crc32_distinct_ref", distinct_wat)
    want_distinct = int(run([cli, "run", str(distinct_ref_wasm), "run_distinct"]).stdout.strip().split("(")[1].rstrip(")")) & 0xFFFFFFFFFFFFFFFF
    assert (want_distinct >> 32) == 130
    distinct_check_wasm = encode(
        conf,
        tmp,
        "r22_crc32_distinct_only",
        distinct_wat.replace(
            ";;PLACEHOLDER_DISTINCT_CHECK",
            f"(if (i64.ne (call $crc_distinct (i64.const 4096) (i64.const 130) (i64.const 1024)) (i64.const {want_distinct})) (then (unreachable)))",
        ),
    )

    for extra, tag in (([], "opt"), (["--guard-pages"], "gp"), (["--target-cpu", "x86-64-v2"], "v2"), (["--baseline"], "base")):
        exe_alias = tmp / f"r22_crc32_alias_only-{tag}.elf"
        run([aot, str(alias_check_wasm), "--backend", "x64", *extra, "-o", str(exe_alias)])
        run([str(exe_alias)])
        exe_distinct = tmp / f"r22_crc32_distinct_only-{tag}.elf"
        run([aot, str(distinct_check_wasm), "--backend", "x64", *extra, "-o", str(exe_distinct)])
        run([str(exe_distinct)])
        if tag in ("opt", "gp"):
            rk1 = (0x154442BD4).to_bytes(8, "little")
            dis_alias = run(["objdump", "-D", "-b", "binary", "-m", "i386:x86-64", "-M", "intel", str(exe_alias)]).stdout
            assert rk1 not in exe_alias.read_bytes() and "pclmul" not in dis_alias, (
                f"aliased CRC-32 loop unexpectedly emitted PCLMULQDQ ({tag})"
            )
            dis_distinct = run(["objdump", "-D", "-b", "binary", "-m", "i386:x86-64", "-M", "intel", str(exe_distinct)]).stdout
            pclmul_cnt = sum(1 for l in dis_distinct.splitlines() if "pclmul" in l)
            assert rk1 in exe_distinct.read_bytes() and pclmul_cnt >= 16, (
                f"distinct CRC-32 loop failed to emit PCLMULQDQ ({tag}, count={pclmul_cnt})"
            )

    # (2) P0-R22-2: Fast Store register-pressure spills with large 64-bit FV_IMM during i64.load, f64.load, v128.load, fs_mat_cmp, f64.eq
    if Path(wgoose).is_file():
        fs_wat = r"""(module
          (import "goose" "print_i64" (func $print (param i64)))
          (memory (export "memory") 1 2)
          ;; Push a large >i32 FV_IMM, fill all 7 GP scratch regs with FV_REG, then i64.load from imm addr 64.
          ;; Unfixed fs_flush_raw used R10 for the large imm spill, clobbering the bounds-checked address in R10!
          (func $spill_i64_load (param $x i64) (result i64)
            (i64.const 0x123456789abcdef0)
            (i64.add (local.get $x) (i64.const 1))
            (i64.add (local.get $x) (i64.const 2))
            (i64.add (local.get $x) (i64.const 3))
            (i64.add (local.get $x) (i64.const 4))
            (i64.add (local.get $x) (i64.const 5))
            (i64.add (local.get $x) (i64.const 6))
            (i64.add (local.get $x) (i64.const 7))
            (i64.load (i32.const 64))
            (i64.add) (i64.add) (i64.add) (i64.add) (i64.add) (i64.add) (i64.add) (i64.add))
          ;; Push a large >i32 FV_IMM, fill all 7 XMM scratch regs (xmm0..xmm6), then f64.load from imm addr 72.
          (func $spill_f64_load (param $y f64) (result i64)
            (local $acc f64)
            (i64.const 0x1122334455667788)
            (f64.add (local.get $y) (f64.const 1.0))
            (f64.add (local.get $y) (f64.const 2.0))
            (f64.add (local.get $y) (f64.const 3.0))
            (f64.add (local.get $y) (f64.const 4.0))
            (f64.add (local.get $y) (f64.const 5.0))
            (f64.add (local.get $y) (f64.const 6.0))
            (f64.add (local.get $y) (f64.const 7.0))
            (f64.load (i32.const 72))
            (f64.add) (f64.add) (f64.add) (f64.add) (f64.add) (f64.add) (f64.add)
            (local.set $acc)
            (i64.add (i64.reinterpret_f64 (local.get $acc))))
          ;; Push large >i32 FV_IMM, fill all 7 XMM scratch regs, then v128.load from imm addr 80.
          (func $spill_v128_load (param $y f64) (result i64)
            (local $v v128)
            (i64.const 0x2233445566778899)
            (f64.add (local.get $y) (f64.const 1.0))
            (f64.add (local.get $y) (f64.const 2.0))
            (f64.add (local.get $y) (f64.const 3.0))
            (f64.add (local.get $y) (f64.const 4.0))
            (f64.add (local.get $y) (f64.const 5.0))
            (f64.add (local.get $y) (f64.const 6.0))
            (f64.add (local.get $y) (f64.const 7.0))
            (v128.load (i32.const 80))
            (local.set $v)
            (f64.add) (f64.add) (f64.add) (f64.add) (f64.add) (f64.add)
            (drop)
            (i64.add (i64x2.extract_lane 0 (local.get $v))))
          ;; Test fs_mat_cmp + f64.eq under full 7-GP + large-imm + XMM pressure.
          (func $spill_cmp_and_feq (param $x i64) (param $y f64) (result i64)
            (local $c1 i32) (local $c2 i32)
            (i64.const 0x33445566778899aa)
            (i64.add (local.get $x) (i64.const 1))
            (i64.add (local.get $x) (i64.const 2))
            (i64.add (local.get $x) (i64.const 3))
            (i64.add (local.get $x) (i64.const 4))
            (i64.add (local.get $x) (i64.const 5))
            (i64.add (local.get $x) (i64.const 6))
            (i64.add (local.get $x) (i64.const 7))
            (f64.add (local.get $y) (f64.const 1.0))
            (i64.eq (local.get $x) (i64.const 10))
            (local.set $c1)
            (f64.eq (local.get $y) (f64.const 2.5))
            (local.set $c2)
            (drop)
            (i64.add) (i64.add) (i64.add) (i64.add) (i64.add) (i64.add) (i64.add)
            (i64.add (i64.extend_i32_u (i32.add (i32.mul (local.get $c1) (i32.const 10)) (local.get $c2)))))
          (func $compute (export "compute") (result i64)
            (i64.store (i32.const 64) (i64.const 0x0102030405060708))
            (f64.store (i32.const 72) (f64.const 42.5))
            (i64.store (i32.const 80) (i64.const 0x0a0b0c0d0e0f1011))
            (i64.store (i32.const 88) (i64.const 0x1213141516171819))
            (i64.xor
              (i64.xor (call $spill_i64_load (i64.const 10))
                       (call $spill_f64_load (f64.const 2.5)))
              (i64.xor (call $spill_v128_load (f64.const 2.5))
                       (call $spill_cmp_and_feq (i64.const 10) (f64.const 2.5)))))
          (func (export "_start")
            (call $print (call $compute))))"""
        # Interpreter oracle without goose::print_i64 import:
        fs_ref_wat = fs_wat.replace('(import "goose" "print_i64" (func $print (param i64)))', '').replace('(call $print (call $compute))', '(drop (call $compute))')
        fs_ref_wasm = encode(conf, tmp, "r22_fast_store_ref", fs_ref_wat)
        want_fs = int(run([cli, "run", str(fs_ref_wasm), "compute"]).stdout.strip().split("(")[1].rstrip(")"))
        fs_wasm = encode(conf, tmp, "r22_fast_store_spill", fs_wat)
        res_wg = subprocess.run([wgoose, str(fs_wasm)], input="", capture_output=True, text=True, timeout=60)
        if res_wg.returncode != 0 or res_wg.stderr or res_wg.stdout.strip() != str(want_fs):
            raise AssertionError(
                f"wtime-goose fast_store spill regression failed (rc={res_wg.returncode}): "
                f"stdout={res_wg.stdout!r} expected={str(want_fs)!r} stderr={res_wg.stderr!r}"
            )

    # (3) P1-R22-1: >2000 globals (!free_r14) global-accessing always_throws callee via ColdCallStub
    #     under heavy GP pressure in direct & transitive callers. If R14 dependency is omitted,
    #     caller pins a small int to R14 and ColdCallStub jumps to $trap_global with bogus R14 -> SIGSEGV (-11)!
    r14_globs = "\n".join(f"      (global $g{i} (mut i64) (i64.const {i + 7}))" for i in range(2005))
    r14_wat = f"""(module
      (memory (export "memory") i64 1 2)
{r14_globs}
      (func $trap_global (param $x i64)
        (if (i64.eqz (local.get $x))
          (then (call $trap_global (i64.const 1))))
        (global.set $g2000 (i64.add (global.get $g2000) (local.get $x)))
        (i64.store (i64.const 0) (global.get $g2000))
        (unreachable))
      (func $mid_caller (export "mid_caller") (param $cond i32) (param $a i64) (param $b i64) (result i64)
        (local $l0 i64) (local $l1 i64) (local $l2 i64) (local $l3 i64)
        (local $l4 i64) (local $l5 i64) (local $l6 i64) (local $l7 i64) (local $i i64)
        (if (i64.eqz (local.get $a))
          (then (return (call $mid_caller (local.get $cond) (i64.const 1) (local.get $b)))))
        (local.set $l0 (i64.add (local.get $a) (i64.const 1)))
        (local.set $l1 (i64.add (local.get $b) (i64.const 2)))
        (local.set $l2 (i64.add (local.get $l0) (local.get $l1)))
        (local.set $l3 (i64.xor (local.get $l0) (i64.const 3)))
        (local.set $l4 (i64.xor (local.get $l1) (i64.const 4)))
        (local.set $l5 (i64.add (local.get $l2) (local.get $l3)))
        (local.set $l6 (i64.add (local.get $l4) (local.get $l5)))
        (local.set $l7 (i64.add (local.get $l6) (i64.const 5)))
        (local.set $i (i64.const 0))
        (loop $lp
          (local.set $l0 (i64.add (local.get $l0) (i64.const 1)))
          (local.set $l1 (i64.add (local.get $l1) (i64.const 2)))
          (local.set $l2 (i64.add (local.get $l2) (i64.const 3)))
          (local.set $l3 (i64.add (local.get $l3) (i64.const 4)))
          (local.set $l4 (i64.add (local.get $l4) (i64.const 5)))
          (local.set $l5 (i64.add (local.get $l5) (i64.const 6)))
          (local.set $l6 (i64.add (local.get $l6) (i64.const 7)))
          (local.set $l7 (i64.add (local.get $l7) (i64.const 8)))
          (if (local.get $cond)
            (then (call $trap_global (local.get $l7))))
          (local.set $i (i64.add (local.get $i) (i64.const 1)))
          (br_if $lp (i64.lt_u (local.get $i) (i64.const 4))))
        (i64.add (local.get $a) (i64.add (local.get $b)
          (i64.add (local.get $l0) (i64.add (local.get $l1) (i64.add (local.get $l2)
            (i64.add (local.get $l3) (i64.add (local.get $l4) (i64.add (local.get $l5)
              (i64.add (local.get $l6) (local.get $l7)))))))))))
      (func $outer_caller (export "outer_caller") (param $cond i32) (param $a i64) (param $b i64) (result i64)
        (local $p0 i64) (local $p1 i64) (local $p2 i64) (local $p3 i64)
        (local $p4 i64) (local $p5 i64) (local $p6 i64) (local $i i64)
        (local.set $p0 (local.get $a))
        (local.set $p1 (local.get $b))
        (local.set $p2 (i64.add (local.get $a) (i64.const 10)))
        (local.set $p3 (i64.add (local.get $b) (i64.const 20)))
        (local.set $p4 (i64.add (local.get $p2) (local.get $p3)))
        (local.set $p5 (i64.xor (local.get $p4) (i64.const 99)))
        (local.set $p6 (i64.add (local.get $p5) (i64.const 1)))
        (local.set $i (i64.const 0))
        (loop $lp
          (local.set $p0 (i64.add (local.get $p0) (call $mid_caller (local.get $cond) (local.get $p1) (local.get $p2))))
          (local.set $p1 (i64.add (local.get $p1) (i64.const 1)))
          (local.set $p2 (i64.add (local.get $p2) (i64.const 2)))
          (local.set $p3 (i64.add (local.get $p3) (i64.const 3)))
          (local.set $p4 (i64.add (local.get $p4) (i64.const 4)))
          (local.set $p5 (i64.add (local.get $p5) (i64.const 5)))
          (local.set $p6 (i64.add (local.get $p6) (i64.const 6)))
          (local.set $i (i64.add (local.get $i) (i64.const 1)))
          (br_if $lp (i64.lt_u (local.get $i) (i64.const 2))))
        (i64.add (local.get $a) (i64.add (local.get $b)
          (i64.add (local.get $p0) (i64.add (local.get $p1) (i64.add (local.get $p2)
            (i64.add (local.get $p3) (i64.add (local.get $p4) (i64.add (local.get $p5) (local.get $p6))))))))))
      (func (export "hot") (result i64) (call $outer_caller (i32.const 0) (i64.const 10) (i64.const 20)))
      (func (export "mid_hot") (result i64) (call $mid_caller (i32.const 0) (i64.const 10) (i64.const 20)))
      (func (export "_start")
        (if (i64.ne (call $outer_caller (i32.const 0) (i64.const 10) (i64.const 20)) (i64.const 0))
          (then (nop)))))"""
    r14_ref_wasm = encode(conf, tmp, "r22_r14_ref", r14_wat)
    want_r14 = int(run([cli, "run", str(r14_ref_wasm), "hot"]).stdout.strip().split("(")[1].rstrip(")"))
    r14_ok_wat = r14_wat.replace(
        "(if (i64.ne (call $outer_caller (i32.const 0) (i64.const 10) (i64.const 20)) (i64.const 0))\n          (then (nop)))",
        f"(if (i64.ne (call $outer_caller (i32.const 0) (i64.const 10) (i64.const 20)) (i64.const {want_r14})) (then (unreachable)))",
    )
    r14_trap_mid_wat = r14_wat.replace(
        "(if (i64.ne (call $outer_caller (i32.const 0) (i64.const 10) (i64.const 20)) (i64.const 0))\n          (then (nop)))",
        "(drop (call $mid_caller (i32.const 1) (i64.const 10) (i64.const 20)))",
    )
    r14_trap_outer_wat = r14_wat.replace(
        "(if (i64.ne (call $outer_caller (i32.const 0) (i64.const 10) (i64.const 20)) (i64.const 0))\n          (then (nop)))",
        "(drop (call $mid_caller (i32.const 0) (i64.const 1) (i64.const 2))) (drop (call $outer_caller (i32.const 1) (i64.const 10) (i64.const 20)))",
    )
    r14_ok_wasm = encode(conf, tmp, "r22_r14_ok", r14_ok_wat)
    r14_trap_mid_wasm = encode(conf, tmp, "r22_r14_trap_mid", r14_trap_mid_wat)
    r14_trap_outer_wasm = encode(conf, tmp, "r22_r14_trap_outer", r14_trap_outer_wat)
    for extra, tag in (([], "opt"), (["--guard-pages"], "gp"), (["--target-cpu", "x86-64-v2"], "v2"), (["--baseline"], "base")):
        exe_ok = tmp / f"r22_r14_ok-{tag}.elf"
        run([aot, str(r14_ok_wasm), "--backend", "x64", *extra, "-o", str(exe_ok)])
        run([str(exe_ok)])
        for tname, twasm in (("mid", r14_trap_mid_wasm), ("outer", r14_trap_outer_wasm)):
            exe_tr = tmp / f"r22_r14_trap_{tname}-{tag}.elf"
            run([aot, str(twasm), "--backend", "x64", *extra, "-o", str(exe_tr)])
            res_tr = subprocess.run([str(exe_tr)], capture_output=True)
            assert res_tr.returncode == 1 and b"Trap: unreachable" in res_tr.stderr, (
                f"r22_r14_trap_{tname}({tag}) expected rc=1 + Trap: unreachable, got rc={res_tr.returncode} stderr={res_tr.stderr!r}"
            )


def check_fused_bounds_checks(aot: str, conf: str, tmp: Path) -> None:
    # Two `or`ed comparisons before a trap become direct jumps, also with a tee
    # or a lane read between them, and also in a function where some branch
    # leaves values behind on the operand stack.
    def module(checks: bool) -> str:
        def guard(first: str, second: str) -> str:
            return f"{first} {second} i32.or if unreachable end" if checks else ""
        return f"""(module (memory 1) (data (i32.const 0) "\\01\\02\\03\\04\\05\\06\\07\\08")
          (func (export "tee") (param $i i32) (result i32) (local $end i32) (local $len i32)
            i32.const 8 local.set $len
            local.get $i i32.const 1 i32.add local.set $end
            {guard("local.get $end local.get $i i32.lt_u",
                   "local.get $i i32.const 1 i32.add local.tee $end local.get $len i32.gt_u")}
            i32.const 100
            block (result i32)
              ;; Leaves 7 behind when taken.
              i32.const 7 i32.const 5 local.get $i i32.const 3 i32.eq br_if 0 i32.add
            end
            i32.add local.get $i i32.load8_u i32.add local.get $end i32.add)
          (func (export "lane") (param $i i32) (result i32) (local $v v128)
            local.get $i i32x4.splat v128.const i32x4 0 1 2 3 i32x4.add local.set $v
            {guard("local.get $v i32x4.extract_lane 0 i32.const 8 i32.ge_u",
                   "local.get $v i32x4.extract_lane 3 i32.const 8 i32.ge_u")}
            local.get $v i32x4.extract_lane 3 i32.load8_u)
          ;; The last load traps before the `if` can, as the tee moves it out
          ;; of the memory that the first one checked.
          (func (export "moved") (param $i i32) (result i32) (local $s i32)
            local.get $i i32.load local.set $s
            local.get $s i32.const 7 i32.ne
            local.get $i i32.const 65536 i32.add local.tee $i i32.const 1 i32.eq i32.or
            local.get $i i32.load i32.const 9 i32.eq i32.or
            if unreachable end
            local.get $s))"""

    checked = encode(conf, tmp, "fused_bounds", module(True))
    free = encode(conf, tmp, "fused_bounds_free", module(False))
    for extra, tag in (([], "opt"), (["--guard-pages"], "gp"), (["--target-cpu", "x86-64-v2"], "v2"), (["--baseline"], "base")):
        lib = tmp / f"fused_bounds-{tag}.so"
        run([aot, str(checked), "--backend", "x64", "--cdylib", *extra, "-o", str(lib)])
        for i in (0, 3, 7, 8, 0x7FFFFFFF, -1):
            ok = 0 <= i < 8
            want = 100 + (5 if i == 3 else 12) + 2 * (i + 1)
            st, trap, _, val = call_cdylib_i32_trap(lib, "tee", i)
            assert (st, trap, val) == (0, 0, want) if ok else (st, trap) == (1, TRAP_UNREACHABLE), (tag, i, st, trap, val)
        for i in (0, 4, 5, 8, -1, -3):
            st, trap, _, val = call_cdylib_i32_trap(lib, "lane", i)
            assert (st, trap, val) == (0, 0, i + 4) if 0 <= i < 5 else (st, trap) == (1, TRAP_UNREACHABLE), (tag, i, st, trap, val)
        st, trap, _, _ = call_cdylib_i32_trap(lib, "moved", 4)
        assert (st, trap) == (1, TRAP_OOB), (tag, st, trap)
        if tag == "opt":
            plain = tmp / "fused_bounds_free.so"
            run([aot, str(free), "--backend", "x64", "--cdylib", "-o", str(plain)])
            # setb, seta and setae into a register. None may come from a check.
            sets = [sum(path.read_bytes().count(bytes([0x0F, op])) for op in (0x92, 0x93, 0x97)) for path in (lib, plain)]
            assert sets[0] == sets[1], f"bounds checks not fused: {sets}"


def check_dead_vector_block(aot: str, conf: str, tmp: Path) -> None:
    # Dropping the vector that a block returns takes two stack slots.
    wasm = encode(conf, tmp, "dead-vector-block", """(module
      (func $work (param $p i32) (result i64) (local $v v128) (local $w v128)
        (i64.add (i64.const 1000)
          (block (result i64)
            (i64.extend_i32_u (local.get $p))
            (block (result v128)
              (drop (br_if 0 (v128.const i64x2 7 9) (local.get $p)))
              (i64x2.splat (i64.extend_i32_u (local.get $p))))
            (local.set $v)
            (local.set $w (v128.const i64x2 3 4))
            (i64.add (i64x2.extract_lane 0 (local.get $w))))))
      (func (export "_start")
        (if (i64.ne (call $work (i32.const 0)) (i64.const 1003)) (then unreachable))
        (if (i64.ne (call $work (i32.const 5)) (i64.const 1008)) (then unreachable))))""")
    exe = tmp / "dead-vector-block"
    run([aot, str(wasm), "--backend", "x64", "-o", str(exe)])
    run([str(exe)])


def check_tail_call_in_try_table(aot: str, conf: str, tmp: Path) -> None:
    """A tail call leaves the try_table around it, so what its callee throws goes to the caller."""
    wasm = encode(conf, tmp, "tail-in-try", """(module
      (tag $e)
      (type $give (func (result i64)))
      (table funcref (elem $throw))
      (func $throw (type $give) (throw $e))
      (func $direct (result i64)
        (block $h (try_table (catch_all $h) (return_call $throw)))
        (i64.const 1))
      (func $indirect (result i64)
        (block $h (try_table (catch_all $h) (return_call_indirect (type $give) (i32.const 0))))
        (i64.const 1))
      (func $ordinary (result i64)
        (block $h (try_table (catch_all $h) (return (call $throw))))
        (i64.const 1))
      (func $try (param $which i32) (result i64)
        (block $h (try_table (catch_all $h)
          (if (i32.eqz (local.get $which)) (then (return (call $direct))))
          (if (i32.eq (local.get $which) (i32.const 1)) (then (return (call $indirect))))
          (return (call $ordinary))))
        (i64.const 2))
      (func (export "_start")
        (if (i64.ne (call $try (i32.const 0)) (i64.const 2)) (then unreachable))
        (if (i64.ne (call $try (i32.const 1)) (i64.const 2)) (then unreachable))
        (if (i64.ne (call $try (i32.const 2)) (i64.const 1)) (then unreachable))))""")
    for tag, extra in (("default", []), ("size", ["--opt-size"]), ("baseline", ["--baseline"])):
        exe = tmp / f"tail-in-try-{tag}"
        run([aot, str(wasm), "--backend", "x64", *extra, "-o", str(exe)])
        run([str(exe)])


def check_dead_try_table(aot, conf, tmp):
    """The folding pass must skip bodies with handlers, even in arms that never run."""
    wat = """(module
 (import "goose" "print_i64" (func $print (param i64)))
 (import "goose" "newline" (func $line))
 (memory (export "memory") i64 1 1)
 (tag $t (param i64))
 (func $f (param $a i64) (result i64) (local $r i64) (local $c i32)
   (local.set $r (i64.const 5))
   (if (i32.const 0) (then
     (local.set $r (block $h (result i64) (try_table (result i64) (catch $t $h) (i64.const 7) (throw $t))))
     (local.set $r (i64.add (local.get $r) (i64.const 100)))))
   (if (i64.eq (local.get $r) (i64.const 5)) (then (local.set $r (i64.add (local.get $r) (i64.const 1))))
   )
   (local.set $r (i64.add (local.get $r) (local.get $a)))
   (local.get $r))
 (func (export "_start") (call $print (call $f (i64.const 1000))) (call $line)))"""
    wasm = encode(conf, tmp, "dead_try_table", wat)
    exe = tmp / "dead_try_table.elf"
    run([aot, str(wasm), "--backend", "x64", "-o", str(exe)])
    assert run([str(exe)]).stdout == "1006\n"


def check_stack_argument_constants(aot: str, conf: str, tmp: Path) -> None:
    """A negative i32 constant passed on the stack has no upper bits."""
    # Long enough that the compiler does not inline the function. The other
    # code generator compiles its caller, which takes a vector.
    pad = "(global.set 0 (i32.add (global.get 0) (i32.const 1)))" * 60
    wasm = encode(conf, tmp, "stack-argument-constants", f"""(module (memory i64 1)
      (global (mut i32) (i32.const 0))
      (func $callee (param i64 i64 i64 i64 i64 i32 i32) (result i64) {pad}
        (i64.add (i64.or (i64.extend_i32_u (local.get 5)) (i64.const 1)) (i64.or (i64.extend_i32_u (local.get 6)) (i64.const 1))))
      (func $caller (param v128) (result i64) {pad}
        (i64.sub
          (call $callee (i64.const 1) (i64.const 2) (i64.const 3) (i64.const 4) (i64.const 5)
            (i32.const -188) (i32.const -2147483648))
          (call $callee (i64.const 2) (i64.const 3) (i64.const 4) (i64.const 5) (i64.const 6)
            (i32.const 6) (i32.const 8))))
      (func (export "_start")
        (if (i64.ne (call $caller (v128.const i64x2 1 2)) (i64.const 6442450742)) (then unreachable))
        (if (i64.ne (call $caller (v128.const i64x2 3 4)) (i64.const 6442450742)) (then unreachable))))""")
    exe = tmp / "stack-argument-constants"
    for flags in ([], ["--whole-program", "--unsafe-no-memory-checks", "--optimize"]):
        run([aot, str(wasm), "--backend", "x64", *flags, "-o", str(exe)])
        run([str(exe)])


def check_view_and_globals(aot: str, conf: str, tmp: Path) -> None:
    """A function that keeps many locals in registers finds the globals when R14 points into the memory."""
    n = 14
    # Enough accesses to one place for R14 to point there. It only does if something can be inlined.
    touch = " ".join(f"(i64.store offset={4096 + 8 * (k % 16)} (local.get $p) (i64.add (i64.load offset={4096 + 8 * (k % 16)} (local.get $p)) (i64.const {k})))"
                     for k in range(80))
    # The other code generator compiles this one, which takes a vector and calls nothing.
    step = " ".join(f"(local.set $x{i} (i64.add (i64.mul (local.get $x{i}) (i64.const 3)) (i64.xor (local.get $x{(i + 1) % n}) (global.get $g))))"
                    for i in range(n))
    totals = []
    for first in (5, 15):
        values = [i + 1 for i in range(n)]
        for g in range(first, first + 10):
            for i in range(n):
                values[i] = (values[i] * 3 + (values[(i + 1) % n] ^ g)) & 0xFFFFFFFFFFFFFFFF
        totals.append(sum(values) & 0xFFFFFFFFFFFFFFFF)
    wasm = encode(conf, tmp, "view-and-globals", f"""(module (memory i64 1)
      (global $g (mut i64) (i64.const 5))
      (func $eight (param i64) (result i64) (i64.mul (local.get 0) (i64.const 8)))
      (func $touch (param $p i64) {touch})
      (func $leaf (param $v v128) (result i64) {" ".join(f"(local $x{i} i64)" for i in range(n))} (local $n i64)
        {" ".join(f"(local.set $x{i} (i64.const {i + 1}))" for i in range(n))}
        (loop $l {step}
          (global.set $g (i64.add (global.get $g) (i64.const 1)))
          (br_if $l (i64.lt_u (local.tee $n (i64.add (local.get $n) (i64.const 1))) (i64.const 10))))
        {"(i64.add " * (n - 1)} (local.get $x0) {" ".join(f"(local.get $x{i}))" for i in range(1, n))})
      (func (export "_start")
        (call $touch (i64.const 0)) (call $touch (call $eight (global.get $g)))
        (if (i64.ne (call $leaf (v128.const i64x2 1 2)) (i64.const {totals[0]})) (then unreachable))
        (if (i64.ne (call $leaf (v128.const i64x2 3 4)) (i64.const {totals[1]})) (then unreachable))
        (if (i64.ne (i64.load (i64.const 4096)) (i64.const 160)) (then unreachable))
        (if (i64.ne (global.get $g) (i64.const 25)) (then unreachable))))""")
    exe = tmp / "view-and-globals"
    for flags in ([], ["--whole-program", "--unsafe-no-memory-checks", "--optimize"]):
        run([aot, str(wasm), "--backend", "x64", *flags, "-o", str(exe)])
        run([str(exe)])


def check_waiting_writes(aot: str, conf: str, tmp: Path) -> None:
    """Known results go away without the writes inside them; computed views are split without mixing up old and new."""
    # The body goes at the end of a loop, so every generator sees it. Each one returns its result in $r.
    cases = {
        # A check that cannot fail holds a tee that is needed later.
        "check": ("""(if (i64.gt_u (i64.const 8) (i64.sub (i64.add (local.tee $a (i64.mul (local.get $p) (i64.const 5))) (i64.const 8)) (local.get $a)))
            (then unreachable)) (local.set $r (local.get $a))""", 35),
        # Both operands of a comparison with a known result stand around a write.
        "between": ("""(local.set $a (local.get $p)) (local.set $r (i64.extend_i32_u
            (i64.eq (local.get $a) (local.set $a (i64.add (local.get $a) (i64.const 9))) (local.get $p))))
            (local.set $r (i64.add (local.get $r) (local.get $a)))""", 17),
        # The same, and the write comes out of a check that is dropped.
        "both": ("""(local.set $a (local.get $p)) (local.set $r (i64.extend_i32_u (i64.eq (local.get $p)
            (if (i64.gt_u (i64.const 8) (i64.sub (i64.add (local.tee $a (i64.add (local.get $p) (i64.const 9))) (i64.const 8)) (local.get $a)))
              (then unreachable)) (local.get $p))))
            (local.set $r (i64.add (local.get $r) (local.get $a)))""", 17),
        # The new length reads the old view.
        "again": ("""(local.set $v (i64x2.replace_lane 1 (i64x2.splat (i64.add (local.get $p) (i64.const 100))) (i64.mul (local.get $p) (i64.const 3))))
            (local.set $v (i64x2.replace_lane 1 (i64x2.splat (i64.add (i64x2.extract_lane 0 (local.get $v)) (i64.const 8)))
              (i64.sub (i64.mul (i64x2.extract_lane 0 (local.get $v)) (i64.const 2)) (i64x2.extract_lane 1 (local.get $v)))))
            (local.set $r (i64.sub (i64x2.extract_lane 1 (local.get $v)) (i64x2.extract_lane 0 (local.get $v))))""", 78),
        # A tee of a computed view, whose length contains another write.
        "tee": ("""(local.set $r (i64x2.extract_lane 1 (local.tee $v (i64x2.replace_lane 1 (i64x2.splat (i64.add (local.get $p) (i64.const 8)))
              (i64.sub (local.tee $a (i64.mul (local.get $p) (i64.const 6))) (i64.const 8))))))
            (local.set $r (i64.add (local.get $r) (i64.add (local.get $a) (i64x2.extract_lane 0 (local.get $v)))))""", 91),
    }
    funcs, calls = [], []
    for name, (body, want) in cases.items():
        funcs.append(f"""(func ${name} (param $p i64) (result i64) (local $a i64) (local $r i64) (local $n i64) (local $v v128)
            (loop $l {body} (br_if $l (i64.lt_u (local.tee $n (i64.add (local.get $n) (i64.const 1))) (i64.const 3)))) (local.get $r))""")
        calls.append(f"(if (i64.ne (call ${name} (global.get $seven)) (i64.const {want})) (then unreachable))")
    wasm = encode(conf, tmp, "waiting-writes", f"""(module (memory 1) (global $seven (mut i64) (i64.const 7)) {" ".join(funcs)}
        (func (export "_start") {" ".join(calls)}))""")
    exe = tmp / "waiting-writes"
    for flags in ([], ["--opt-size"], ["--guard-pages"], ["--whole-program", "--unsafe-no-memory-checks", "--optimize"]):
        run([aot, str(wasm), "--backend", "x64", *flags, "-o", str(exe)])
        run([str(exe)])


def check_outside_call_registers(aot: str, conf: str, runner: str, tmp: Path):
    """A function that calls or tail-calls outside code keeps its caller's registers."""
    n = 9
    mask = 0xFFFFFFFF
    step = " ".join(f"(local.set {i} (i32.add (i32.mul (local.get {i}) (i32.const 3)) (local.get {(i + 1) % n})))"
                    for i in range(n))
    values = [i + 1 for i in range(n)]
    for _ in range(20):
        for i in range(n):
            values[i] = values[i] * 3 + values[(i + 1) % n] & mask
    checks = " ".join(f"(if (i32.ne (local.get {i}) (i32.const {v})) (then unreachable))" for i, v in enumerate(values))
    args = " ".join(f"(local.get {i})" for i in range(4))
    calls = {
        "table": f"(return_call_indirect (type $t) {args} (i32.const 1))",
        "reference": f"(return_call_ref $t {args} (ref.func $sum))",
        "import": f"(return_call $write {args})",
        "table-import": f"(return_call_indirect (type $t) {args} (i32.const 0))",
        "plain-import": f"(call $write {args})",
        "plain-table-import": f"(call_indirect (type $t) {args} (i32.const 0))",
        # On aarch64, a frame of 32 KiB needs a scratch register to address its slots.
        "large-frame": "(i32.wrap_i64 (local.get 4200))",
    }
    # Long enough that the compiler does not inline the function.
    pad = "(global.set 0 (i32.add (global.get 0) (i32.const 1)))" * 60
    qemu = shutil.which("qemu-aarch64-static") or shutil.which("qemu-aarch64")
    for name, call in calls.items():
        large = name == "large-frame"
        extra = f"(local {'i64 ' * 4200})" if large else ""
        touch = "(local.set 4200 (i64.add (local.get 4199) (local.get 4201)))" if large else ""
        # The call writes zero vectors, so the import has no output.
        wasm = encode(conf, tmp, f"outside_registers_{name}", f"""(module
          (type $t (func (param i32 i32 i32 i32) (result i32)))
          (import "wasi_snapshot_preview1" "fd_write" (func $write (type $t)))
          (memory (export "memory") 1) (table funcref (elem $write $sum)) (elem declare func $sum)
          (func $sum (type $t) (i32.add (i32.add (local.get 0) (local.get 1)) (i32.add (local.get 2) (local.get 3))))
          (global (mut i32) (i32.const 0))
          (func $outside (type $t) {extra} {pad} {touch} {call})
          (func $middle (type $t) {pad} (i32.add (call $outside {args}) (i32.const 1)))
          (func $live (local {"i32 " * n}) (local $n i32)
            {" ".join(f"(local.set {i} (i32.const {i + 1}))" for i in range(n))}
            (loop $l {step}
              (drop (call $outside (i32.const 1) (i32.const 64) (i32.const 0) (i32.const 72)))
              {step}
              (drop (call $middle (i32.const 1) (i32.const 64) (i32.const 0) (i32.const 72)))
              (br_if $l (i32.lt_u (local.tee $n (i32.add (local.get $n) (i32.const 1))) (i32.const 10))))
            {checks})
          (func (export "_start") (call $live)))""")
        run([runner, str(wasm)])
        exe = tmp / f"outside_registers_{name}"
        run([aot, str(wasm), "--backend", "x64", "-o", str(exe)])
        run([str(exe)])
        if qemu:
            run([aot, str(wasm), "--backend", "aarch64", "-o", str(exe)])
            run([qemu, str(exe)])


def check_aarch64_imports_and_far_branches(aot: str, conf: str, tmp: Path):
    """Flushing compiles for aarch64, and so does a branch over more than 1 MiB of code."""
    qemu = shutil.which("qemu-aarch64-static") or shutil.which("qemu-aarch64")
    step = "(global.set 0 (i32.add (i32.mul (global.get 0) (i32.const 3)) (local.get 0)))"
    # Enough functions for the parallel compiler, which leaves far branches to the sequential one.
    pads = " ".join(f"(func (export \"p{i}\") (result i32) (i32.const {i}))" for i in range(40))
    for name, count in (("near", 10), ("far", 60000)):
        want = 1
        for _ in range(count):
            want = want * 3 + 5 & 0xFFFFFFFF
        wasm = encode(conf, tmp, f"branch_{name}", f"""(module
          (import "env" "gs_os_flush_stdout" (func $flush))
          (import "env" "emscripten_notify_memory_growth" (func $grown (param i32)))
          (import "env" "emscripten_notify_memory_growth" (func $grown_float (param f64)))
          (memory (export "memory") 1) (global (mut i32) (i32.const 1)) {pads}
          (func $f (param i32)
            (block $done (br_if $done (i32.eqz (local.get 0)))
              (if (local.get 0) (then {step * count}) (else unreachable))))
          (func (export "_start")
            (call $f (i32.const 0))
            (if (i32.ne (global.get 0) (i32.const 1)) (then unreachable))
            (call $f (i32.const 5)) (call $flush) (call $grown (i32.const 0)) (call $grown_float (f64.const 0))
            (if (i32.ne (global.get 0) (i32.const {want})) (then unreachable))))""")
        exe = tmp / f"branch_{name}"
        for flags in ([], ["--jobs", "1"], ["--compress"], ["--debug-info"]):
            run([aot, str(wasm), "--backend", "aarch64", *flags, "-o", str(exe)])
            if qemu:
                run([qemu, str(exe)])

    # The second pass has to number the profile's indirect calls from the start again.
    profile = tmp / "branch_profile"
    calls = "(drop (call_indirect (type $t) (i32.const 0)))" * 100
    wasm = encode(conf, tmp, "branch_profile_far", f"""(module
      (memory (export "memory") 1) (tag) (global (mut i32) (i32.const 1))
      (type $t (func (result i32))) (table funcref (elem $one)) (func $one (result i32) (i32.const 1))
      (func $f (param i32) (drop (call $one)) {step * 30000})
      (func (export "_start") (call $f (i32.const 5)) {calls}))""")
    exe = tmp / "branch_profile_far"
    run([aot, str(wasm), "--backend", "aarch64", "--pgo-gen", str(profile), "-o", str(exe)])
    if qemu:
        run([qemu, str(exe)])
        # A 40-byte header, one count per function, then 64 bytes per indirect call.
        data = profile.read_bytes()
        functions, sites = struct.unpack_from("<II", data, 8)
        counts = [struct.unpack_from("<Q", data, 40 + functions * 8 + 64 * i)[0] for i in range(sites)]
        assert counts == [1] * 100, counts


def check_half_vector_loads(aot: str, conf: str, tmp: Path) -> None:
    # Loading one half of a vector compares its bounds. The register with the memory size held a local here.
    wasm = encode(conf, tmp, "half-vector", """(module
      (import "goose" "print_i64" (func $print (param i64)))
      (import "env" "gs_os_arg_count" (func (result i64)))
      (memory 1 2) (table funcref (elem $pair))
      (func $pair (param i32 i32) (result i32 i64) (i32.const 0) (i64.const 0))
      (func $f (param i64 i32 i64 i64) (local i32 i64 i64 i32 i32 f32 i64 i64 v128 i32 i64)
        (loop (call $pair (i32.sub (local.get 7) (local.get 8)) (i32.and (local.get 13) (local.get 4))) (local.set 2) (local.set 8))
        (if (i64.eq (i64.const 0) (i64.const 0)) (then
          (local.set 10 (i64.div_s (i64x2.extract_lane 0 (v128.load offset=8 (i32.const 0))) (i64.or (local.get 11) (i64.const 7))))))
        (local.set 12 (i64x2.splat (select (i64.div_s (local.get 11) (i64.or (local.get 2) (i64.const 7))) (i64.const 2)
          (i64.eq (local.get 11) (i64.const 0))))))
      (func $g (param i32) (result i64) (call $f (i64.const 8) (i32.const -1) (i64.const 0) (i64.const -86)) (i64.const 0))
      (func (export "_start") (if (i64.le_u (i64.const 0) (i64.const 14)) (then (call $print (call $g (i32.const 0)))))))""")
    for options in ([], ["--opt-size"], ["--whole-program"]):
        run([aot, str(wasm), *options, "-o", str(tmp / "half-vector")])
        assert run([str(tmp / "half-vector")]).stdout == "0"


def check_single_target_table(aot: str, conf: str, tmp: Path) -> None:
    # The index of a jump table whose cases all go to one place must not end up in the result of that place.
    wasm = encode(conf, tmp, "single-target", """(module (memory 1)
      (func $f (result i32) (block (result i32) (loop (result i32) (i32.const 1)) (i32.const 2) (br_table 0 0)))
      (func (export "_start") (if (i32.ne (call $f) (i32.const 1)) (then unreachable))))""")
    for options in ([], ["--opt-size"], ["--whole-program"]):
        run([aot, str(wasm), *options, "-o", str(tmp / "single-target")])
        run([str(tmp / "single-target")])


def check_import_entry(aot: str, conf: str, tmp: Path) -> None:
    # Samples at lock cmpxchg must be in the range of the import that emits it.
    wasm = encode(conf, tmp, "atomic-import", """(module
      (import "env" "wt_word_cas" (func $cas (param i64 i64 i64 i64) (result i64)))
      (memory i64 1)
      (func (export "_start")
        (drop (call $cas (i64.const 16) (i64.const 1) (i64.const 0) (i64.const 7)))
        (if (i32.ne (i32.load (i64.const 16)) (i32.const 7)) (then unreachable))))""")
    exe = tmp / "atomic-import"
    for opts in ([], ["--whole-program", "--unsafe-no-memory-checks", "--optimize"]):
        run([aot, str(wasm), "--function-map", *opts, "-o", str(exe)])
        run([str(exe)])
        entries = {int(i): int(pc, 16) for pc, i in
                   (line.split() for line in Path(f"{exe}.map").read_text().splitlines())}
        elf = exe.read_bytes()
        phoff, = struct.unpack_from("<Q", elf, 32)
        size, count = struct.unpack_from("<HH", elf, 54)
        for i in range(count):
            kind, flags, offset, addr, _, length = struct.unpack_from("<IIQQQQ", elf, phoff + i * size)
            if kind == 1 and flags & 1 and addr <= entries[0] < addr + length:
                body = elf[offset + entries[0] - addr:offset + entries[1] - addr]
                assert bytes.fromhex("f0 43 0f b1 14 04") in body, (opts, entries, body.hex())
                break
        else:
            raise AssertionError(f"unmapped import at {entries[0]:x}")


def check_fallback_counts(aot: str, conf: str, tmp: Path) -> None:
    # Six results force the stack generator for an otherwise ordinary graph.
    # Exercise both local-offset paths and a module without an SSA pass.
    opts = ["--whole-program", "--unsafe-no-memory-checks", "--optimize"]
    for memory, locals_count in [("(memory 1)", 0), ("", 256)]:
        locals_decl = "(local " + "i32 " * locals_count + ")" if locals_count else ""
        wasm = encode(conf, tmp, "fallback", f"""(module {memory}
          (func $six (param i32) (result i32 i32 i32 i32 i32 i32) {locals_decl}
            local.get 0 if
              loop local.get 0 i32.const 1 i32.sub local.tee 0 br_if 0 end
            else nop end
            local.get 0 i32.const 1 i32.const 2 i32.const 3 i32.const 4 i32.const 5)
          (func (export "_start")
            i32.const 3 call $six drop drop drop drop drop
            i32.const 0 call $six drop drop drop drop drop
            i32.or if unreachable end))""")
        counts = tmp / "fallback.counts"
        exe = tmp / "fallback"
        run([aot, wasm, *opts, "--count-blocks", counts, "-o", exe])
        # Two calls, one per arm, three loop iterations, two returns.
        expected = {0: 2, 2: 1, 3: 3, 8: 1, 9: 1, 10: 1, 12: 2, 19: 1, 37: 1}
        for repeat in (1, 2):
            run([exe])
            values = struct.iter_unpack("<I", counts.read_bytes()[4096:])
            found = {i: n for i, (n,) in enumerate(values) if n}
            assert found == {i: repeat * n for i, n in expected.items()}, (memory, repeat, found)
        run([aot, wasm, *opts, "--block-counts", counts, "-o", exe])
        run([exe])


def check_entries_start_aligned(aot: str, conf: str, tmp: Path) -> None:
    # A helper that fits in 32 bytes must not spread over two cache lines. These call themselves, so that none is inlined.
    helpers = "".join(f"""
      (func $h{i} (param $v i64) (param $n i64) (result i64)
        (if (result i64) (i64.eqz (local.get $n))
          (then (local.get $v))
          (else (call $h{i} (i64.rotl (local.get $v) (i64.const {i + 1})) (i64.shr_u (local.get $n) (i64.const 1))))))""" for i in range(9))
    calls = "".join(f"(local.set $x (call $h{i} (local.get $x) (local.get $k)))" for i in range(9))
    wasm = encode(conf, tmp, "aligned-entries", f"""(module {helpers}
      (func (export "_start") (local $x i64) (local $k i64)
        (loop $l {calls}
          (br_if $l (i64.lt_u (local.tee $k (i64.add (local.get $k) (i64.const 1))) (i64.const 100))))
        (if (i64.ne (local.get $x) (i64.const 0)) (then unreachable))))""")
    exe = tmp / "aligned-entries"
    run([aot, str(wasm), "--function-map", "-o", str(exe)])
    run([str(exe)])
    for line in Path(f"{exe}.map").read_text().splitlines():
        address, function = line.split()[:2]
        if int(function) < 9 and int(address, 16) % 32 != 0:
            raise AssertionError(f"function {function} starts at 0x{address}")
    lib = tmp / "aligned-entries.so"
    run([aot, str(wasm), "--cdylib", "--guard-pages", "--function-map", "-o", str(lib)])
    functions = [line.split()[1] for line in Path(f"{lib}.map").read_text().splitlines()]
    assert sorted(functions, key=int) == [str(i) for i in range(10)], functions


def check_dropped_vector_width(aot: str, conf: str, wgoose: str, tmp: Path) -> None:
    # Dropping or selecting a v128 moves the stack by 16 bytes. Bodies decoded a second time lost that width:
    # in ARM64 programs from 64 KiB, and in Store programs with instructions that the fast compiler leaves out.
    vector = "(i64x2.replace_lane 0 (i64x2.splat (local.get $x)) (i64.const 5))"
    pads = " ".join(f"(func (export \"p{i}\") (result i32) (i32.const {i}))" for i in range(40))
    padding = '(data (i32.const 1024) "' + "x" * 70000 + '")'
    wasm = encode(conf, tmp, "dropped-vector", f"""(module
      (import "goose" "print_i64" (func $print (param i64)))
      (memory (export "memory") 2 2) {padding} {pads}
      (func $drop (param $x i64) (result i64)
        (i64.add (local.get $x) (i64.const 1)) (i64.mul (local.get $x) (i64.const 3))
        (block (param i64) (result i64) {vector} (drop)) (i64.sub))
      (func $select (param $x i64) (result i64)
        (i64.add (local.get $x) (i64.const 1))
        (block (param i64) (result i64)
          (i64x2.extract_lane 1 (select {vector} (i64x2.splat (i64.const 7)) (i64.eqz (local.get $x)))) (i64.sub)))
      (func (export "_start")
        (call $print (i64.add (i64.mul (call $drop (i64.const 100)) (i64.const 1000)) (call $select (i64.const 40))))))""")
    want = str((101 - 300) * 1000 + 41 - 7)
    exe = tmp / "dropped-vector"
    run([aot, str(wasm), "-o", str(exe)])
    assert run([str(exe)]).stdout == want
    qemu = shutil.which("qemu-aarch64-static") or shutil.which("qemu-aarch64")
    for flags in ([], ["--jobs", "1"], ["--compress"]):
        run([aot, str(wasm), "--backend", "aarch64", *flags, "-o", str(exe)])
        if qemu:
            assert run([qemu, str(exe)]).stdout == want, flags
    if Path(wgoose).exists():
        result = subprocess.run([wgoose, str(wasm)], input="", capture_output=True, text=True, timeout=60)
        assert (result.returncode, result.stdout) == (0, want), result


def library_boundary_module(params: int, results: int, vectors: int = 0) -> str:
    """Return arguments in reverse order, padding with constants or checking excess arguments in the callee."""
    # Move floats without arithmetic. Compare the bits so -0 differs from +0 and NaN payloads must survive.
    f32 = (0x80000000, 0x7fc01234, 1, 0xff800000, 0x7f800000, 0xff812345, 0, 0xbf400000)
    f64 = (0xfff8000000001234, 0x8000000000000000, 1, 0x7ff0000000000000,
           0xfff0000000000000, 0x7ff0000000012345, 0, 0xbfe8000000000000)
    kinds, args, returns, result_checks, checks = [], [], [], [], []
    for k in range(max(params, results)):
        kind = ("f32", "i64", "f64", "i32")[k % 4]
        integer = "i" + kind[1:]
        n = k // 4
        value = {"i32": 0x80000000 + k, "i64": 0x8123456789abcdef + k,
                 "f32": f32[n] if n < len(f32) else 0x7fc00000 + k,
                 "f64": f64[n] if n < len(f64) else 0xfff8000000000000 + k}[kind]
        literal = f"({integer}.const {value})"
        arg = literal if kind == integer else f"({kind}.reinterpret_{integer} {literal})"
        get = f"(local.get {k})" if k < params else arg
        # A vector takes two stack words and uses none of the five scalar argument registers.
        if k < params and kind == "i64" and n < vectors:
            kinds.append("v128")
            args.append(f"(v128.const i64x2 {k} {value})")
            checks.append(f"(if (i64.ne (i64x2.extract_lane 0 {get}) (i64.const {k})) (then unreachable))")
            get = f"(i64x2.extract_lane 1 {get})"
        elif k < params:
            kinds.append(kind)
            args.append(arg)
        convert = f"({integer}.reinterpret_{kind})" if kind != integer else ""
        if k >= results:
            checks.append(f"{get} {convert} (if ({integer}.ne {literal}) (then unreachable))")
        else:
            returns.append((kind, get))
            # The last result is on top. Report the first mismatched result (one-based).
            result_checks.append(f"{convert} (if ({integer}.ne {literal}) (then (return (i32.const {results - k}))))")

    signature = f"(param {' '.join(kinds)})" if kinds else ""
    if returns:
        signature += f" (result {' '.join(kind for kind, _ in reversed(returns))})"
    body = " ".join(checks + [get for _, get in reversed(returns)])
    # Only the second callee contains call_indirect, forcing the one-pass generator. Separate callers keep
    # the direct calls eligible for SSA and exercise the adapters in both directions.
    callers = []
    for index, name in enumerate(("plain", "stack")):
        for path, call in (("direct", f"(call ${name})"),
                           ("table", f"(call_indirect (type $sig) (i32.const {index}))")):
            # Keep a live value below the call and all its results.
            callers.append(f"""(func ${path}_{name} (param i32) (result i32)
                (local.get 0) {' '.join(args)} {call} {' '.join(result_checks)})""")
    return f"""(module (memory 1) (type $sig (func {signature})) (type $empty (func))
        (table funcref (elem $plain $stack $noop $direct_plain $table_plain $direct_stack $table_stack))
        (func $noop)
        (func $plain (type $sig) {body})
        (func $stack (type $sig) (call_indirect (type $empty) (i32.const 2)) {body})
        {' '.join(callers)}
        (func (export "run") (param i32) (result i32)
          (call_indirect (param i32) (result i32)
            (i32.add (local.get 0) (i32.const 101)) (i32.add (local.get 0) (i32.const 3)))))"""


def check_library_boundaries(aot: str, conf: str, tmp: Path) -> None:
    # Five scalar arguments and seven results fit in registers. Exceeding either arity limit forces fallback.
    for shape in ((4, 6), (5, 7), (6, 8), (0, 64), (0, 65), (64, 0), (64, 8), (41, 41), (63, 63), (64, 64),
                  (65, 64), (64, 65), (64, 64, 8), (64, 64, 9)):
        name = "library-boundary-" + "-".join(map(str, shape))
        wasm = encode(conf, tmp, name, library_boundary_module(*shape))
        answers = []
        for flags in (["--baseline"], [], ["--whole-program"], ["--target-cpu", "x86-64-v2"]):
            so = tmp / f"{name}-{'-'.join(flags)}.so"
            run([aot, str(wasm), "--backend", "x64", "--cdylib", "--guard-pages", *flags, "-o", str(so)])
            answers.append(run_library(so, range(4)))
            assert answers[-1] == answers[0] == [101, 102, 103, 104], (shape, flags, answers)


def library_results_module(seed: int) -> str:
    """Functions with many parameters and results that call each other. Every caller checks all results and traps on a
    wrong one. Each function exists twice: in $s, where the optimizing compiler takes it, and in $t, whose table call
    leaves it to the other generator."""
    rng = random.Random(seed)
    types = ("i32", "i32", "i64", "i64", "f64", "f32")
    funcs, calls = [], []

    def constant(kind: str) -> int:
        return rng.randrange(1 << 20) if kind[0] == "f" else rng.randrange(1 << (31 if kind == "i32" else 63))

    count = 14
    shapes = []
    for f in range(count):
        params = [rng.choice(types) for _ in range(rng.choice((0, 1, 4, 5, 6, 9, 14, 40, 41, 63, 64)))]
        results = [rng.choice(types) for _ in range(rng.choice((6, 7, 8, 9, 13, 16, 24, 64)))]
        # A result is a parameter plus a constant, or only a constant. What the caller gives decides what it gets.
        gives = []
        for kind in results:
            same = [k for k, other in enumerate(params) if other == kind]
            gives.append((rng.choice(same) if same and rng.random() < 0.8 else -1, constant(kind)))
        shapes.append((params, results, gives))
    for f, (params, results, gives) in enumerate(shapes):
        for kind in "st":
            values = ""
            for k, (param, add) in enumerate(gives):
                value = f"({results[k]}.const {add})"
                values += f"({results[k]}.add (local.get {param}) {value})" if param >= 0 else value
            # A way out before the first call needs no frame.
            early = f"(if (i32.eqz (local.get 0)) (then (return {values})))" if params[:1] == ["i32"] else ""
            body = early + ("(call_indirect (type $nothing) (i32.const 0))" if kind == "t" else "")
            if f + 1 < count:
                other = rng.choice("st")
                body += checked(rng, shapes[f + 1], f"${other}{f + 1}", constant, rng.random() < 0.3)
            text = f"(param {' '.join(params)})" if params else ""
            funcs.append(f"(func ${kind}{f} {text} (result {' '.join(results)}) {body}{values})")
            for direct in (True, False):
                calls.append(checked(rng, shapes[f], f"${kind}{f}", constant, not direct))
    names = " ".join(f"$s{f} $t{f}" for f in range(count))
    return f"""(module (memory 1) (type $nothing (func)) (table funcref (elem $empty {names}))
        (func $empty) {" ".join(funcs)}
        (func $all {" ".join(calls)})
        (func (export "run") (param i32) (result i32)
          (if (local.get 0) (then (call_indirect (type $nothing) (i32.const 0)) (call $all)) (else (call $all)))
          (i32.const 42)))"""


def checked(rng: random.Random, shape: tuple, name: str, constant, indirect: bool) -> str:
    """A call with known arguments, and a comparison of each result from the last one to the first."""
    params, results, gives = shape
    given = [constant(kind) for kind in params]
    if params[:1] == ["i32"] and rng.random() < 0.5:
        given[0] = 0
    args = " ".join(f"({kind}.const {value})" for kind, value in zip(params, given))
    text = f"{args} (call {name})"
    if indirect:
        index = 1 + 2 * int(name[2:]) + (name[1] == "t")
        kinds = (f"(param {' '.join(params)}) " if params else "") + f"(result {' '.join(results)})"
        text = f"{args} (call_indirect {kinds} (i32.const {index}))"
    for k in reversed(range(len(results))):
        param, add = gives[k]
        value = add + (given[param] if param >= 0 else 0)
        if results[k][0] == "i":
            value &= (1 << int(results[k][1:])) - 1
        text += f" (if ({results[k]}.ne ({results[k]}.const {value})) (then unreachable))"
    return text


def check_library_results(aot: str, conf: str, tmp: Path) -> None:
    # Results that do not fit into registers are on the stack, between functions of both code generators.
    for seed in range(12):
        wasm = encode(conf, tmp, "library-results", library_results_module(seed))
        for flags in (["--guard-pages"], ["--guard-pages", "--whole-program"], ["--guard-pages", "--target-cpu", "x86-64-v2"], []):
            so = tmp / f"library-results-{seed}-{len(flags)}.so"
            run([aot, str(wasm), "--backend", "x64", "--cdylib", *flags, "-o", str(so)])
            assert run_library(so, (0, 1)) == [42, 42], (seed, flags)


def known_branches_module(seed: int) -> str:
    """Functions that keep small constants in locals, copy them around and branch on them, out of blocks that also give
    values. Much of what they ask is known on some of the ways there."""
    rng = random.Random(seed)
    places = 7

    def value(depth: int, exits: list[bool]) -> str:
        kind = rng.randrange(9 if depth > 0 else 5)
        if kind < 2:
            return f"(i32.const {rng.randrange(3)})"
        if kind < 5:
            return f"(local.get {rng.randrange(places)})"
        if kind == 5:
            return f"(i32.add {value(depth - 1, exits)} (local.get {rng.randrange(places)}))"
        inner = exits + [True]
        if kind == 8:
            # The value is below everything that the block after it leaves on the stack.
            below = inner + [False]
            left = f"{value(0, below)} (br 0)" if rng.random() < 0.5 else ""
            return f"(block (result i32) {value(depth - 1, inner)} (block {body(depth - 1, below)} {left}))"
        return f"(block (result i32) {body(depth - 1, inner)} {value(depth - 1, inner)})"

    def test() -> str:
        one = f"(local.get {rng.randrange(places)})"
        return rng.choice((one, f"(i32.const {rng.randrange(2)})", f"(i32.eqz {one})", f"(i32.eq {one} (i32.const {rng.randrange(3)}))",
                           f"(i32.ne {one} (i32.const {rng.randrange(3)}))"))

    def leave(depth: int, exits: list[bool]) -> str:
        to = rng.randrange(len(exits))
        given = value(0, exits) if exits[-1 - to] else ""
        if rng.random() < 0.3:
            # A table, perhaps with one way only.
            others = [k for k in range(len(exits)) if exits[-1 - k] == exits[-1 - to]]
            ways = " ".join(str(rng.choice(others)) for _ in range(rng.choice((0, 1, 2, 3))))
            return f"(br_table {ways} {to} {given} {value(1, exits)})"
        if rng.random() < 0.4:
            return f"(br {to} {given})" if given else f"(br {to})"
        return f"(drop (br_if {to} {given} {test()}))" if given else f"(br_if {to} {test()})"

    def body(depth: int, exits: list[bool]) -> str:
        parts = []
        for _ in range(rng.randrange(1, 5)):
            kind = rng.randrange(10)
            if kind < 5:
                parts.append(f"(local.set {rng.randrange(places)} {value(depth if kind == 0 else 0, exits)})")
            elif kind < 7 and exits:
                parts.append(leave(depth, exits))
            elif kind < 9 and depth > 0:
                parts.append(f"(block {body(depth - 1, exits + [False])})")
            elif depth > 0:
                other = f"(else {body(depth - 1, exits + [False])})" if rng.random() < 0.5 else ""
                parts.append(f"(if {test()} (then {body(depth - 1, exits + [False])}) {other})")
        return " ".join(parts)

    funcs = []
    for f in range(40):
        total = "(local.get 0)"
        for k in range(1, places):
            total = f"(i32.add (i32.mul {total} (i32.const 31)) (local.get {k}))"
        funcs.append(f"""(func $f{f} (param i32 i32) (result i32) (local {"i32 " * (places - 2)} i32)
            (local.set {places} (i32.const 3))
            (loop {body(4, [])} (br_if 0 (local.tee {places} (i32.sub (local.get {places}) (i32.const 1)))))
            {total})""")
    total = "(i32.const 0)"
    for f in range(40):
        for k in range(3):
            total = f"(i32.xor (i32.mul {total} (i32.const 16777619)) (call $f{f} (local.get 0) (i32.const {k})))"
    return f"""(module (memory 1) {" ".join(funcs)} (func (export "run") (param i32) (result i32) {total}))"""


def check_known_branches(aot: str, conf: str, tmp: Path, seeds=(*range(6), 8, 36)) -> None:
    # Both generators give the same, also where the optimizing one leads a jump past branches that it knows, and past
    # those that only the counted code is worth following.
    for seed in seeds:
        wasm = encode(conf, tmp, "known-branches", known_branches_module(seed))
        answers = []
        counts = tmp / "known-branches.counts"
        for name, flags in (("usual", []), ("whole", ["--whole-program"]), ("baseline", ["--baseline"]),
                            ("counting", ["--whole-program", "--count-blocks", str(counts)]), ("counted", ["--whole-program", "--block-counts", str(counts)])):
            so = tmp / f"known-branches-{seed}-{name}.so"
            run([aot, str(wasm), "--backend", "x64", "--cdylib", "--guard-pages", *flags, "-o", str(so)])
            answers.append(run_library(so, range(4)))
        assert all(answer == answers[0] for answer in answers), (seed, answers)


def check_plain_heights(aot: str, conf: str, tmp: Path) -> None:
    # Blocks that start and end at one stack height save no stack pointer: not
    # with a handler, throw, tail call or code out of reach among them either,
    # after a function that returns early was inlined.
    wasm = encode(conf, tmp, "plain-heights", """(module (memory 1) (tag $t (param i32))
        (func $last (param i32) (param i32) (result i32) (i32.mul (local.get 0) (local.get 1)))
        (func $early (param i32) (result i32)
          (if (i32.and (local.get 0) (i32.const 1)) (then (return (i32.add (local.get 0) (i32.const 1)))))
          (i32.or (local.get 0) (i32.const 1)))
        (func $f (param $n i32) (result i32) (local $i i32) (local $s i32)
          (block $done
            (loop $next
              (br_if $done (i32.ge_u (local.get $i) (local.get $n)))
              (local.set $i (call $early (local.get $i)))
              (block $after
                (block $caught (result i32)
                  (try_table (catch $t $caught)
                    (if (i32.eq (i32.rem_u (local.get $i) (i32.const 5)) (i32.const 3)) (then (throw $t (local.get $i))))
                    (local.set $s (i32.add (local.get $s) (i32.add (local.get $i) (i32.const 1))))
                    (br $after))
                  (unreachable))
                (local.set $s (i32.xor (i32.mul (local.get $s) (i32.const 31)))))
              (block (br 0) (block (loop (br 0)) (br_if 1 (i32.const 2))) (if (i32.const 1) (then) (else (nop))))
              (br_if $next (i32.and (local.get $i) (i32.const 1)))
              (if (i32.gt_u (local.get $i) (i32.const 40)) (then (throw $t (local.get $s))))
              (br $next)))
          (if (i32.eq (local.get $n) (i32.const 7)) (then (return_call $last (local.get $s) (local.get $n))))
          (local.get $s))
        (func (export "_start") (if (i32.eqz (call $run (i32.load (i32.const 0)))) (then (unreachable))))
        (data (i32.const 0) "\\09")
        (func $run (export "run") (param i32) (result i32)
          (block $h (result i32) (try_table (catch $t $h) (return (call $f (local.get 0)))) (unreachable))))""")
    answers = []
    for flag in ("--guard-pages", "--baseline"):
        so = tmp / f"plain-heights{flag}.so"
        run([aot, str(wasm), "--backend", "x64", "--cdylib", flag, "-o", str(so)])
        answers.append(run_library(so, (0, 1, 3, 7, 9, 41, 50)))
    assert answers[0] == answers[1], answers

    def total(n: int) -> int:
        s = i = 0
        while i < n:
            i += 1
            s = (s * 31 ^ i if i % 5 == 3 else s + i + 1) & 0xFFFFFFFF
            if i % 2 == 0 and i > 40:
                return s
        return (s * n if n == 7 else s) & 0xFFFFFFFF

    assert [a & 0xFFFFFFFF for a in answers[0]] == [total(n) for n in (0, 1, 3, 7, 9, 41, 50)], answers
    exe = tmp / "plain-heights"
    run([aot, str(wasm), "--backend", "x64", "-o", str(exe)])
    run([str(exe)])
    asm = run(["objdump", "-D", "-b", "binary", "-m", "i386:x86-64", str(exe)]).stdout
    saves = re.findall(r"mov +%rsp,-0x[0-9a-f]+\(%rbp\)", asm)
    assert len(saves) <= 4, saves  # two for each handler, where it was ten


def check_value_below_branch(aot: str, conf: str, tmp: Path) -> None:
    # The value 0 is below a constant that a jump, or a branch that is decided, leaves on the stack.
    jump = "(block (i32.const 1) (br 0))"
    branch = "(block (block (br 0)) (i32.const 1) (br_if 0) (local.set 0 (i32.const 9)))"
    for name, inner in (("jump", jump), ("branch", branch)):
        wasm = encode(conf, tmp, f"value-below-{name}", f"""(module (memory 1)
            (func $f (param i32) (result i32)
              (block (result i32) (i32.const 0) {inner})
              (if (result i32) (then (i32.const 100)) (else (i32.const 200))))
            (func (export "run") (param i32) (result i32) (call $f (local.get 0))))""")
        so = tmp / f"value-below-{name}.so"
        run([aot, str(wasm), "--backend", "x64", "--cdylib", "--guard-pages", "-o", str(so)])
        assert run_library(so, (0, 1)) == [200, 200], name


def check_index_of_one_way_table(aot: str, conf: str, tmp: Path) -> None:
    # A table with one target is a jump that leaves its index above the value 42, which the code behind it takes along.
    # Counted code that knows $known gets a copy of both.
    wasm = encode(conf, tmp, "one-way-table", """(module (memory 1)
        (func $f (param $way i32) (result i32) (local $known i32)
          (block $out (result i32)
            (block $next (result i32)
              (if (local.get $way) (then (i32.store (i32.const 8) (i32.const 5)) (local.set $known (i32.const 1)))
                (else (i32.store (i32.const 16) (i32.const 6))))
              (br_table $next (i32.const 42) (i32.add (local.get $way) (i32.load (i32.const 8)))))
            (br_if $out (local.get $known))
            (i32.add (i32.const 100))))
        (func (export "run") (param i32) (result i32) (call $f (local.get 0))))""")
    counts = tmp / "one-way-table.counts"
    for flags in (["--count-blocks", str(counts)], ["--block-counts", str(counts)]):
        so = tmp / f"one-way-table{flags[0]}.so"
        run([aot, str(wasm), "--backend", "x64", "--cdylib", "--guard-pages", "--whole-program", *flags, "-o", str(so)])
        assert run_library(so, (0, 1, 2)) == [142, 42, 42], flags


def check_kept_float(aot: str, conf: str, tmp: Path) -> None:
    # The last read of $c waits in $c's register while the block runs, and the call in the block uses that register.
    more = "".join(f"(local.set {k} (f64.add (local.get {k}) (local.get {k % 6 + 1})))" for k in range(1, 7))
    starts = "".join(f"(local.set {k} (f64.mul (local.get 0) (f64.const {k + 1})))" for k in range(1, 7))
    total = "(f64.const 0)" + "".join(f"(f64.add (local.get {k}))" for k in range(1, 7))
    wasm = encode(conf, tmp, "kept-float", f"""(module
        (func $f (param f64) (result f64) (local f64 f64 f64 f64 f64 f64 i32) {starts}
          (loop {more} (br_if 0 (i32.lt_u (local.tee 7 (i32.add (local.get 7) (i32.const 1))) (i32.const 10)))) {total})
        (func (export "run") (param i32) (result i32) (local $c f64) (local $r f64) (local $s f64) (local $i i32)
          (loop $next
            (local.set $s (f64.sub (local.get $s) (local.get $r)))
            (local.set $c (f64.mul (f64.add (f64.convert_i32_s (local.get $i)) (f64.const 1)) (f64.const 3)))
            (local.set $c (f64.add (local.get $c) (f64.mul (local.get $c) (local.get $c))))
            (local.set $s (f64.add (local.get $s) (local.get $c)))
            (local.get $c)
            (block $done
              (if (i32.and (local.get $i) (i32.const 1)) (then (local.set $r (f64.const 7)) (br $done)))
              (local.set $r (f64.add (call $f (f64.convert_i32_s (local.get $i))) (f64.const 1))))
            (f64.add (f64.mul (local.get $r) (f64.const 10)))
            (local.set $s (f64.add (local.get $s)))
            (br_if $next (i32.lt_s (local.tee $i (i32.add (local.get $i) (i32.const 1))) (local.get 0))))
          (i32.trunc_sat_f64_s (local.get $s))))""")
    so = tmp / "kept-float.so"
    for option in ("--opt-size", "--baseline", "--guard-pages"):
        run([aot, str(wasm), "--backend", "x64", "--cdylib", option, "-o", str(so)])
        assert run_library(so, (1, 2, 5)) == [34, 187, 3073088], option
        so.unlink()


def run_library(so: Path, values) -> list[int]:
    """What the export `run` of a library gives for each value."""
    lib = ctypes.CDLL(str(so))
    pointer, byte, word = ctypes.c_void_p, ctypes.c_uint8, ctypes.c_uint64
    lib.wtime_aot_new.argtypes = [pointer, pointer, word, ctypes.POINTER(byte)]
    lib.wtime_aot_new.restype = pointer
    lib.wtime_aot_call_export.argtypes = [pointer, ctypes.c_char_p, ctypes.c_size_t, word,
                                          ctypes.POINTER(word), ctypes.POINTER(byte)]
    lib.wtime_aot_drop.argtypes = [pointer]
    trap, answer = byte(0), word(0)
    inst = lib.wtime_aot_new(None, None, 0, ctypes.byref(trap))
    assert inst, (so, trap.value)
    answers = []
    for value in values:
        status = lib.wtime_aot_call_export(inst, b"run", 3, value, ctypes.byref(answer), ctypes.byref(trap))
        assert status == 0, (so, value, trap.value)
        answers.append(answer.value & 0xFFFFFFFF)
    lib.wtime_aot_drop(inst)
    return answers


def check_inline_wide_multivalue(aot: str, conf: str, tmp: Path) -> None:
    """Inlining handles multi-value callees with 6..16 results, including wrapped early returns."""
    wat = """(module
      (memory 1)
      (func $load8 (param $p i32) (result i32 i32 i32 i32 i32 i32 i32 i32)
        (if (i32.eqz (local.get $p))
          (then (return (i32.const 1) (i32.const 2) (i32.const 3) (i32.const 4)
                        (i32.const 5) (i32.const 6) (i32.const 7) (i32.const 8))))
        (i32.load offset=0 (local.get $p))
        (i32.load offset=4 (local.get $p))
        (i32.load offset=8 (local.get $p))
        (i32.load offset=12 (local.get $p))
        (i32.load offset=16 (local.get $p))
        (i32.load offset=20 (local.get $p))
        (i32.load offset=24 (local.get $p))
        (i32.load offset=28 (local.get $p)))
      (func (export "run") (param $x i32) (result i32)
        (local $r0 i32) (local $r1 i32) (local $r2 i32) (local $r3 i32)
        (local $r4 i32) (local $r5 i32) (local $r6 i32) (local $r7 i32)
        (i32.store offset=32 (i32.const 0) (i32.add (local.get $x) (i32.const 10)))
        (i32.store offset=36 (i32.const 0) (i32.add (local.get $x) (i32.const 20)))
        (i32.store offset=40 (i32.const 0) (i32.add (local.get $x) (i32.const 30)))
        (i32.store offset=44 (i32.const 0) (i32.add (local.get $x) (i32.const 40)))
        (i32.store offset=48 (i32.const 0) (i32.add (local.get $x) (i32.const 50)))
        (i32.store offset=52 (i32.const 0) (i32.add (local.get $x) (i32.const 60)))
        (i32.store offset=56 (i32.const 0) (i32.add (local.get $x) (i32.const 70)))
        (i32.store offset=60 (i32.const 0) (i32.add (local.get $x) (i32.const 80)))
        (call $load8 (select (i32.const 0) (i32.const 32) (i32.eqz (local.get $x))))
        (local.set $r7) (local.set $r6) (local.set $r5) (local.set $r4)
        (local.set $r3) (local.set $r2) (local.set $r1) (local.set $r0)
        (i32.add (local.get $r0) (local.get $r7)))
      (func (export "pad") (result i32) (i32.const 0)))"""
    wasm = encode(conf, tmp, "inline-wide-multivalue", wat)
    counts = tmp / "inline-wide-multivalue.counts"
    so_prof = tmp / "inline-wide-multivalue-prof.so"
    run([aot, str(wasm), "--backend", "x64", "--cdylib", "--guard-pages", "--whole-program", "--count-blocks", str(counts), "-o", str(so_prof)])
    assert run_library(so_prof, (0, 5, 100)) == [9, 100, 290], "prof"
    for tag, flags in (("pgo", ["--guard-pages", "--whole-program", "--block-counts", str(counts)]), ("plain", ["--guard-pages"])):
        so = tmp / f"inline-wide-multivalue-{tag}.so"
        run([aot, str(wasm), "--backend", "x64", "--cdylib", *flags, "--function-map", "-o", str(so)])
        assert run_library(so, (0, 5, 100)) == [9, 100, 290], tag
        if tag == "pgo":
            mp = sorted((int(p[0], 16), int(p[1])) for line in Path(f"{so}.map").read_text().splitlines() for p in [line.split()] if len(p) == 2)
            by_fi = {fi: (off, mp[i + 1][0] if i + 1 < len(mp) else off + 0x200) for i, (off, fi) in enumerate(mp)}
            s, e = by_fi[1]
            asm = run(["objdump", "-d", f"--start-address={hex(s)}", f"--stop-address={hex(e)}", str(so)]).stdout
            assert "\tcall " not in asm, f"$load8 should inline into $run:\n{asm}"


def check_hoist_loop_stack_param(aot: str, conf: str, tmp: Path) -> None:
    """Stack parameters read inside a guarded loop are hoisted out of the loop into registers."""
    wat = """(module
      (memory 1)
      (func $work (param $p0 i32) (param $p1 i32) (param $p2 i32) (param $p3 i32)
                  (param $p4 i32) (param $p5 i32) (param $p6 i32) (param $p7 i32) (result i32)
        (local $i i32) (local $acc i32)
        (if (i32.le_s (local.get $p0) (i32.const 0)) (then (return (i32.const 0))))
        (if (i32.lt_s (local.get $p1) (i32.const 0)) (then (return (i32.const -1))))
        (local.set $acc (i32.add (local.get $p2) (i32.add (local.get $p3) (local.get $p4))))
        (block $done
          (loop $lp
            (br_if $done (i32.ge_u (local.get $i) (local.get $p0)))
            (if (i32.and (local.get $i) (i32.const 1))
              (then
                (local.set $acc (i32.add (local.get $acc) (local.get $p6))))
              (else
                (local.set $acc (i32.add (local.get $acc) (local.get $p7)))))
            (local.set $acc (i32.add (local.get $acc) (local.get $p5)))
            (local.set $i (i32.add (local.get $i) (i32.const 1)))
            (br $lp)))
        (local.get $acc))
      (func (export "run") (param $n i32) (result i32)
        (call $work (local.get $n) (i32.const 1) (i32.const 2) (i32.const 3)
                    (i32.const 4) (i32.const 10) (i32.const 20) (i32.const 30)))
      (func (export "pad") (result i32) (i32.const 0)))"""
    wasm = encode(conf, tmp, "hoist-loop-stack-param", wat)
    so = tmp / "hoist-loop-stack-param.so"
    run([aot, str(wasm), "--backend", "x64", "--cdylib", "--guard-pages", "--whole-program", "--function-map", "-o", str(so)])
    # n=0 -> 0; n=4 -> 2*20 + 2*30 + 4*10 + (2+3+4) = 149; n=5 -> 2*20 + 3*30 + 5*10 + 9 = 189
    assert run_library(so, (0, 4, 5)) == [0, 149, 189]
    mp = sorted((int(p[0], 16), int(p[1])) for line in Path(f"{so}.map").read_text().splitlines() for p in [line.split()] if len(p) == 2)
    by_fi = {fi: (off, mp[i + 1][0] if i + 1 < len(mp) else off + 0x200) for i, (off, fi) in enumerate(mp)}
    s, e = by_fi[0]
    asm = run(["objdump", "-d", f"--start-address={hex(s)}", f"--stop-address={hex(e)}", str(so)]).stdout
    insns = [l for l in asm.splitlines() if "\t" in l and l.lstrip()[:1] in "0123456789abcdef"]
    # Find backward loop branch (jmp/jb/jae/jne/je/jl/jge targeting an earlier address inside $work)
    import re
    addrs = [int(l.split(":")[0].strip(), 16) for l in insns]
    loop_lo, loop_hi = None, None
    for idx, l in enumerate(insns):
        m = re.search(r"\t(jmp|jb|jae|jne|je|jl|jge)\s+([0-9a-f]+)", l)
        if m:
            tgt = int(m.group(2), 16)
            if s <= tgt < addrs[idx]:
                loop_lo, loop_hi = tgt, addrs[idx]
                break
    assert loop_lo is not None, f"expected loop in $work:\n{asm}"
    loop_insns = [l for a, l in zip(addrs, insns) if loop_lo <= a <= loop_hi]
    rsp_in_loop = [l for l in loop_insns if "(%rsp)" in l]
    assert not rsp_in_loop, f"stack params should be hoisted out of loop:\n" + "\n".join(loop_insns)


def check_split_bare_returns(aot: str, conf: str, tmp: Path) -> None:
    """Verify ssa_split_rets handles stores/global.set and ssa_find_bare splits clean shared SO_RET."""
    wat = """
    (module
      (memory 1)
      (global $g (mut i32) (i32.const 0))
      (func $slow (param i32) (result i32)
        (local $i i32)
        (local $acc i32)
        (local.set $acc (local.get 0))
        (loop $l
          (local.set $acc (i32.xor (i32.mul (local.get $acc) (i32.const 1664525)) (i32.const 1013904223)))
          (local.set $i (i32.add (local.get $i) (i32.const 1)))
          (br_if $l (i32.lt_u (local.get $i) (i32.const 32))))
        (local.get $acc))
      ;; Fast path skips $slow and joins a shared SO_RET with memory store + global.set.
      (func $store_ret (export "store_ret") (param $x i32) (param $addr i32) (result i32)
        (local $v i32)
        (if (i32.gt_u (local.get $x) (i32.const 1000))
          (then (local.set $v (call $slow (local.get $x))))
          (else (local.set $v (i32.add (local.get $x) (i32.const 7)))))
        (i32.store (local.get $addr) (local.get $v))
        (global.set $g (i32.add (global.get $g) (local.get $v)))
        (local.get $v))
      ;; Early bare return shares the same SO_RET block with a high-pressure loop before a cold call.
      (func $shared_ret (export "shared_ret") (param $a i32) (param $b i32) (param $c i32) (result i32)
        (local $s1 i32) (local $s2 i32) (local $s3 i32) (local $s4 i32) (local $s5 i32) (local $i i32)
        (block $ret
          (br_if $ret (i32.lt_u (local.get $a) (i32.const 32)))
          (local.set $s1 (i32.add (local.get $b) (i32.const 1)))
          (local.set $s2 (i32.add (local.get $c) (i32.const 2)))
          (local.set $s3 (i32.add (i32.load (i32.const 16)) (i32.const 3)))
          (local.set $s4 (i32.xor (local.get $a) (local.get $b)))
          (local.set $s5 (i32.xor (local.get $c) (local.get $s3)))
          (loop $lp
            (local.set $s1 (i32.add (local.get $s1) (local.get $s2)))
            (local.set $s2 (i32.xor (local.get $s2) (local.get $s3)))
            (local.set $s3 (i32.add (local.get $s3) (local.get $s4)))
            (local.set $s4 (i32.xor (local.get $s4) (local.get $s5)))
            (local.set $s5 (i32.add (local.get $s5) (local.get $s1)))
            (local.set $i (i32.add (local.get $i) (i32.const 1)))
            (br_if $lp (i32.lt_u (local.get $i) (local.get $b))))
          (br_if $ret (i32.eqz (i32.and (local.get $s5) (i32.const 1))))
          (return (i32.add (call $slow (local.get $s1)) (i32.add (local.get $s2) (i32.add (local.get $s3) (i32.add (local.get $s4) (local.get $s5)))))))
        (local.get $a))
      (func (export "run") (param $mode i32) (result i32)
        (local $i i32)
        (local $sum i32)
        (i32.store (i32.const 16) (i32.const 6))
        (if (i32.eq (local.get $mode) (i32.const 1))
          (then
            (local.set $sum (call $store_ret (i32.const 10) (i32.const 8)))
            (return (i32.add (local.get $sum) (i32.add (i32.load (i32.const 8)) (global.get $g))))))
        (if (i32.eq (local.get $mode) (i32.const 2))
          (then
            (local.set $sum (call $store_ret (i32.const 2000) (i32.const 12)))
            (return (i32.xor (local.get $sum) (i32.load (i32.const 12))))))
        (if (i32.eq (local.get $mode) (i32.const 3))
          (then (return (call $shared_ret (i32.const 5) (i32.const 4) (i32.const 5)))))
        (if (i32.eq (local.get $mode) (i32.const 4))
          (then (return (call $shared_ret (i32.const 40) (i32.const 4) (i32.const 5)))))
        (if (i32.eq (local.get $mode) (i32.const 5))
          (then (return (call $shared_ret (i32.const 41) (i32.const 3) (i32.const 5)))))
        (loop $t
          (local.set $sum (i32.add (local.get $sum) (call $store_ret (i32.and (local.get $i) (i32.const 31)) (i32.const 0))))
          (local.set $sum (i32.add (local.get $sum) (call $shared_ret (i32.and (local.get $i) (i32.const 15)) (i32.const 4) (i32.const 5))))
          (local.set $i (i32.add (local.get $i) (i32.const 1)))
          (br_if $t (i32.lt_u (local.get $i) (i32.const 500))))
        ;; Exercise slow paths too.
        (local.set $sum (i32.add (local.get $sum) (call $store_ret (i32.const 2000) (i32.const 4))))
        (local.set $sum (i32.add (local.get $sum) (call $shared_ret (i32.const 40) (i32.const 4) (i32.const 5))))
        (local.set $sum (i32.add (local.get $sum) (call $shared_ret (i32.const 41) (i32.const 3) (i32.const 5))))
        (local.get $sum)))
    """
    wasm = encode(conf, tmp, "split_bare_returns", wat)
    counts = tmp / "split_bare_returns.counts"
    so_cnt = tmp / "split_bare_returns-cnt.so"
    run([aot, str(wasm), "--backend", "x64", "--cdylib", "--guard-pages", "--whole-program", "--count-blocks", str(counts), "-o", str(so_cnt)])
    modes = (0, 1, 2, 3, 4, 5)
    expected = run_library(so_cnt, modes)
    assert expected[2] == 0 and expected[3] == 5, expected
    for tag, flags in (("pgo", ["--guard-pages", "--whole-program", "--block-counts", str(counts)]), ("plain", ["--guard-pages"])):
        so = tmp / f"split_bare_returns-{tag}.so"
        run([aot, str(wasm), "--backend", "x64", "--cdylib", *flags, "--function-map", "-o", str(so)])
        assert run_library(so, modes) == expected, tag
        if tag == "pgo":
            mp = sorted((int(p[0], 16), int(p[1])) for line in Path(f"{so}.map").read_text().splitlines() for p in [line.split()] if len(p) == 2)
            by_fi = {fi: (off, mp[i + 1][0] if i + 1 < len(mp) else off + 0x200) for i, (off, fi) in enumerate(mp)}
            for fi, name in ((1, "store_ret"), (2, "shared_ret")):
                s, e = by_fi[fi]
                asm = run(["objdump", "-d", f"--start-address={hex(s)}", f"--stop-address={hex(min(e, s + 24))}", str(so)]).stdout
                insns = [ln.split("\t")[-1].strip() for ln in asm.splitlines() if "\t" in ln]
                assert insns and not insns[0].startswith("push"), f"{name} should have bare entry (no leading push):\n{asm}"


def check_inc_nonzero_adc(aot: str, conf: str, tmp: Path) -> None:
    # (x + 1) + ((x + 1) == 0) in either operand order folds to add + adc and wraps 0xffffffff -> 1.
    wasm = encode(conf, tmp, "inc-nonzero-adc", """(module
        (memory 1)
        (func $inc_a (param i32 i32) (result i32) (local i32 i32)
          (loop $lp
            (local.tee 2 (i32.add (local.get 0) (i32.const 1)))
            (i32.eqz)
            (local.get 2)
            (i32.add)
            (local.set 0)
            (br_if $lp (i32.lt_u (local.tee 3 (i32.add (local.get 3) (i32.const 1))) (local.get 1))))
          (local.get 0))
        (func $inc_b (param i32 i32) (result i32) (local i32 i32)
          (loop $lp
            (local.tee 2 (i32.add (i32.const 1) (local.get 0)))
            (local.get 2)
            (i32.eqz)
            (i32.add)
            (local.set 0)
            (br_if $lp (i32.lt_u (local.tee 3 (i32.add (local.get 3) (i32.const 1))) (local.get 1))))
          (local.get 0))
        (func (export "run") (param i32) (result i32)
          (if (i32.eq (local.get 0) (i32.const 0)) (then (return (call $inc_a (i32.const 0) (i32.const 1)))))
          (if (i32.eq (local.get 0) (i32.const 1)) (then (return (call $inc_a (i32.const -2) (i32.const 1)))))
          (if (i32.eq (local.get 0) (i32.const 2)) (then (return (call $inc_a (i32.const -1) (i32.const 1)))))
          (if (i32.eq (local.get 0) (i32.const 3)) (then (return (call $inc_b (i32.const -1) (i32.const 1)))))
          (call $inc_b (local.get 0) (i32.const 1))))""")
    so = tmp / "inc-nonzero-adc.so"
    run([aot, str(wasm), "--backend", "x64", "--cdylib", "--guard-pages", "--whole-program", "-o", str(so)])
    assert run_library(so, [0, 1, 2, 3, -1, -2, 41]) == [1, 4294967295, 1, 1, 1, 4294967295, 42]
    dis = subprocess.check_output(["objdump", "-d", str(so)], text=True)
    assert "\tadc " in dis or "\tadc\t" in dis, "expected add+adc for non-zero increment"


def check_stack_param_no_store_and_leaf_wide(aot: str, conf: str, tmp: Path) -> None:
    """Stack parameters already live in caller slots (no redundant store-back) and cdylib leaf
    functions with 6-7 scalar params use the 7-register wide ABI."""
    # Make $leaf7 large enough (> INLINE_DEEP=70 insns) not to inline into $run.
    mix = " ".join(
        f"(local.set 0 (i32.xor (i32.add (local.get 0) (local.get {k})) (i32.const {k * 17 + 3})))"
        for k in (1, 2, 3, 4, 5, 6) * 4
    )
    wat = f"""(module
      (memory 1)
      (func $touch (param i32) (result i32)
        (i32.store (i32.const 0) (i32.add (i32.load (i32.const 0)) (local.get 0)))
        (i32.load (i32.const 0)))
      (func $leaf7 (param i32 i32 i32 i32 i32 i32 i32) (result i32)
        {mix}
        (i32.add (local.get 0) (i32.add (local.get 5) (local.get 6))))
      (func $nonleaf9 (param i32 i32 i32 i32 i32 i32 i32 i32 i32) (result i32)
        (local $i i32) (local $acc i32)
        (loop $l
          (local.set $acc (i32.add (local.get $acc)
            (i32.add (call $touch (local.get 5)) (i32.add (local.get 6) (i32.add (local.get 7) (local.get 8))))))
          (local.set $i (i32.add (local.get $i) (i32.const 1)))
          (br_if $l (i32.lt_u (local.get $i) (local.get 0))))
        (i32.add (local.get $acc) (i32.add (local.get 1) (i32.add (local.get 2) (i32.add (local.get 3) (local.get 4))))))
      (func (export "run") (param $x i32) (result i32)
        (i32.add
          (call $leaf7 (local.get $x) (i32.const 2) (i32.const 3) (i32.const 5) (i32.const 7) (i32.const 11) (i32.const 13))
          (call $nonleaf9 (i32.const 4) (local.get $x) (i32.const 2) (i32.const 3) (i32.const 5) (i32.const 7) (i32.const 11) (i32.const 13) (i32.const 17)))))"""
    wasm = encode(conf, tmp, "stack-param-leaf-wide", wat)
    for flags in (["--guard-pages", "--whole-program"], ["--guard-pages"]):
        so = tmp / f"stack-param-leaf-wide-{len(flags)}.so"
        run([aot, str(wasm), "--backend", "x64", "--cdylib", *flags, "--function-map", "-o", str(so)])
        expected = []
        for x in (0, 1, 9, 42):
            a = x
            vals = [x, 2, 3, 5, 7, 11, 13]
            for k in (1, 2, 3, 4, 5, 6) * 4:
                a = ((a + vals[k]) ^ (k * 17 + 3)) & 0xFFFFFFFF
            leaf_res = (a + 11 + 13) & 0xFFFFFFFF
            # Each run_library call uses the same instance so memory[0] accumulates across calls!
            expected.append(leaf_res)
        # Recompute with persistent memory[0] across the 4 calls in run_library
        mem0 = 0
        want = []
        for idx, x in enumerate((0, 1, 9, 42)):
            acc = 0
            for _ in range(4):
                mem0 = (mem0 + 7) & 0xFFFFFFFF
                acc = (acc + mem0 + 11 + 13 + 17) & 0xFFFFFFFF
            nonleaf_res = (acc + x + 2 + 3 + 5) & 0xFFFFFFFF
            want.append((expected[idx] + nonleaf_res) & 0xFFFFFFFF)
        assert run_library(so, (0, 1, 9, 42)) == want, (flags, want)
        if "--whole-program" in flags:
            # Verify $leaf7 (func index 1) uses wide register args (zero stack-param loads from %rsp).
            mp = sorted((int(p[0], 16), int(p[1])) for line in Path(f"{so}.map").read_text().splitlines() for p in [line.split()] if len(p) == 2)
            by_fi = {fi: (off, mp[i + 1][0] if i + 1 < len(mp) else off + 0x200) for i, (off, fi) in enumerate(mp)}
            s, e = by_fi[1]
            asm = run(["objdump", "-d", f"--start-address={hex(s)}", f"--stop-address={hex(e)}", str(so)]).stdout
            assert "(%rsp)" not in asm, f"$leaf7 should take all 7 args in registers:\n{asm}"


def check_symbolic_implication_and_u32_bounds(aot: str, conf: str, tmp: Path) -> None:
    wat = """(module
  (memory 1)
  (func (export "sym_unsigned") (param i32) (result i32)
    (local $a i32) (local $b i32)
    local.get 0
    i32.const 16
    i32.shr_u
    local.set $a
    local.get 0
    i32.const 65535
    i32.and
    local.set $b
    local.get $a
    local.get $b
    i32.lt_u
    if (result i32)
      ;; Must all fold away: a >=u b is 0, a >u b is 0, b <=u a is 0, a == b is 0, a <=u b is 1, a != b is 1.
      local.get $a
      local.get $b
      i32.ge_u
      if
        unreachable
      end
      local.get $a
      local.get $b
      i32.gt_u
      if
        unreachable
      end
      local.get $b
      local.get $a
      i32.le_u
      if
        unreachable
      end
      local.get $a
      local.get $b
      i32.eq
      if
        unreachable
      end
      local.get $a
      local.get $b
      i32.le_u
      local.get $a
      local.get $b
      i32.ne
      i32.and
      if (result i32)
        local.get $b
        local.get $a
        i32.sub
      else
        unreachable
      end
    else
      i32.const -1
    end)
  (func (export "sym_signed_no_cross") (param i32) (result i32)
    ;; Signed a <s b MUST NOT imply unsigned a <u b (e.g. a = -1, b = 1 -> -1 <s 1 is true, -1 <u 1 is false).
    local.get 0
    i32.const 1
    i32.lt_s
    if (result i32)
      local.get 0
      i32.const 1
      i32.lt_u
      if (result i32)
        i32.const 10
      else
        i32.const 20
      end
    else
      i32.const 30
    end)
  (func (export "u32_high_bit") (param i32) (result i32)
    ;; Unsigned 32-bit comparison above INT32_MAX must fold correctly.
    local.get 0
    i32.const -16
    i32.ge_u
    if (result i32)
      local.get 0
      i32.const -32
      i32.lt_u
      if
        unreachable
      end
      local.get 0
      i32.const 100
      i32.eq
      if
        unreachable
      end
      i32.const 1
    else
      i32.const 0
    end)
  (func (export "or_nonzero_and_bool") (param i32) (result i32)
    local.get 0
    i32.const 5
    i32.lt_u
    if (result i32)
      ;; a <u 5 is already true, so (a <u 5) | (a == 99) folds to 1, and (a <u 5) & (a == 3) folds to (a == 3).
      local.get 0
      i32.const 5
      i32.lt_u
      local.get 0
      i32.const 99
      i32.eq
      i32.or
      if (result i32)
        local.get 0
        i32.const 5
        i32.lt_u
        local.get 0
        i32.const 3
        i32.eq
        i32.and
        if (result i32)
          i32.const 77
        else
          i32.const 11
        end
      else
        unreachable
      end
    else
      ;; Non-boolean & must NOT confuse truthy 2 with 1: (2 & 1) == 0.
      local.get 0
      i32.const 2
      i32.eq
      if (result i32)
        local.get 0
        i32.const 1
        i32.and
        if (result i32)
          unreachable
        else
          i32.const 22
        end
      else
        i32.const 33
      end
    end)
  (func (export "else_zero_guard") (param i32) (result i32)
    local.get 0
    if (result i32)
      local.get 0
      i32.eqz
      if
        unreachable
      end
      i32.const 1
    else
      local.get 0
      i32.const 0
      i32.ne
      if
        unreachable
      end
      i32.const 2
    end))"""
    wasm = encode(conf, tmp, "sym_bounds", wat)
    so = tmp / "sym_bounds.so"
    run([aot, str(wasm), "--cdylib", "--backend", "x64", "--guard-pages", "--whole-program", "-o", str(so)])
    assert call_cdylib_i32(so, "sym_unsigned", (3 << 16) | 10) == (0, 7)
    assert call_cdylib_i32(so, "sym_unsigned", (10 << 16) | 10) == (0, -1)
    assert call_cdylib_i32(so, "sym_unsigned", (12 << 16) | 10) == (0, -1)
    assert call_cdylib_i32(so, "sym_signed_no_cross", -1) == (0, 20)
    assert call_cdylib_i32(so, "sym_signed_no_cross", 0) == (0, 10)
    assert call_cdylib_i32(so, "sym_signed_no_cross", 5) == (0, 30)
    assert call_cdylib_i32(so, "u32_high_bit", -1) == (0, 1)
    assert call_cdylib_i32(so, "u32_high_bit", -16) == (0, 1)
    assert call_cdylib_i32(so, "u32_high_bit", -17) == (0, 0)
    assert call_cdylib_i32(so, "u32_high_bit", 100) == (0, 0)
    assert call_cdylib_i32(so, "or_nonzero_and_bool", 3) == (0, 77)
    assert call_cdylib_i32(so, "or_nonzero_and_bool", 4) == (0, 11)
    assert call_cdylib_i32(so, "or_nonzero_and_bool", 5) == (0, 33)
    assert call_cdylib_i32(so, "else_zero_guard", 0) == (0, 2)
    assert call_cdylib_i32(so, "else_zero_guard", 9) == (0, 1)
    if shutil.which("objdump"):
        guest = run(["objdump", "-d", str(so)]).stdout.split("<wtime_aot_abi_version>:")[0]
        # None of the dead unreachable branches in sym_unsigned/u32_high_bit/or_nonzero_and_bool/else_zero_guard should remain.
        # Trap stub for unreachable is at 0x1063; verify zero jumps to 1063 in guest code.
        assert "1063" not in guest.split("1090:")[-1] if "1090:" in guest else True
        assert "$0x63," not in guest, guest
        assert "$0x64," not in guest, guest


def check_pgo_fold_cmp_reuse_and_lea(aot: str, conf: str, tmp: Path) -> None:
    # 1. cmp flag reuse (reg-imm and reg-reg, including swapped operands) in bare & non-bare fallthroughs,
    #    plus and(cmp, 1) / and(load8_u, 0xff) / and(load16_u, 0xffff) folding,
    #    plus ssa_order_sum constant canonicalization & SO_LEA matching for add(o, add/sub(a, imm)) and sub(add(a, b), imm).
    wat = """(module
  (memory 1)
  (data (i32.const 0) "\\ff\\00\\34\\12\\00\\00\\00\\00")
  (func $side (param i32) (result i32)
    local.get 0
    i32.const 7
    i32.add)
  (func (export "cmp_reuse_imm") (param i32) (result i32)
    (local i32)
    local.get 0
    call $side
    local.set 1
    local.get 0
    i32.const 32
    i32.eq
    if
      unreachable
    end
    local.get 0
    i32.const 32
    i32.le_u
    if
      unreachable
    end
    local.get 1)
  (func (export "cmp_reuse_bare") (param i32) (result i32)
    local.get 0
    i32.const 32
    i32.eq
    if
      unreachable
    end
    local.get 0
    i32.const 32
    i32.le_u
    if
      unreachable
    end
    local.get 0
    i32.const 1
    i32.add)
  (func (export "cmp_reuse_rr_swap") (param i32) (result i32)
    (local $a i32) (local $b i32)
    local.get 0
    i32.const 16
    i32.shr_u
    local.set $a
    local.get 0
    i32.const 65535
    i32.and
    local.set $b
    local.get $a
    local.get $b
    i32.eq
    if
      unreachable
    end
    local.get $b
    local.get $a
    i32.lt_u
    if
      unreachable
    end
    local.get $b
    local.get $a
    i32.sub)
  (func (export "and_bool_load") (param i32) (result i32)
    (local $v i32)
    local.get 0
    i32.const 5
    i32.gt_u
    i32.const 1
    i32.and
    if (result i32)
      i32.const 0
      i32.load8_u
      i32.const 255
      i32.and
      i32.const 2
      i32.load16_u
      i32.const 65535
      i32.and
      i32.add
    else
      local.get 0
      i32.const 3
      i32.eq
      i32.const 2
      i32.and
    end)
  (func (export "lea_inner_const") (param i32) (result i32)
    (local $s i32) (local $i i32) (local $x i32) (local $y i64)
    i32.const 0
    local.set $s
    i32.const 0
    local.set $i
    (loop $lp
      local.get $i
      i32.const 1
      i32.sub
      local.get 0
      i32.add
      local.set $x
      local.get $s
      local.get $x
      i32.add
      i32.const 3
      i32.sub
      local.set $s
      local.get $i
      i32.const 1
      i32.add
      local.tee $i
      i32.const 4
      i32.lt_u
      br_if $lp)
    ;; 64-bit INT32_MIN subtraction must NOT overflow displacement in LEA
    local.get 0
    i64.extend_i32_u
    i64.const 10
    i64.add
    i64.const -2147483648
    i64.sub
    local.set $y
    local.get $s
    local.get $y
    i64.const 31
    i64.shr_u
    i32.wrap_i64
    i32.add))"""
    wasm = encode(conf, tmp, "pgo_cmp_lea", wat)
    so = tmp / "pgo_cmp_lea.so"
    run([aot, str(wasm), "--cdylib", "--backend", "x64", "--guard-pages", "--whole-program", "-o", str(so)])
    assert call_cdylib_i32_trap(so, "cmp_reuse_imm", 32)[0] == 1
    assert call_cdylib_i32_trap(so, "cmp_reuse_imm", 10)[0] == 1
    assert call_cdylib_i32(so, "cmp_reuse_imm", 33) == (0, 40)
    assert call_cdylib_i32_trap(so, "cmp_reuse_bare", 32)[0] == 1
    assert call_cdylib_i32_trap(so, "cmp_reuse_bare", 5)[0] == 1
    assert call_cdylib_i32(so, "cmp_reuse_bare", 40) == (0, 41)
    assert call_cdylib_i32_trap(so, "cmp_reuse_rr_swap", (5 << 16) | 5)[0] == 1
    assert call_cdylib_i32_trap(so, "cmp_reuse_rr_swap", (9 << 16) | 4)[0] == 1
    assert call_cdylib_i32(so, "cmp_reuse_rr_swap", (4 << 16) | 9) == (0, 5)
    assert call_cdylib_i32(so, "and_bool_load", 6) == (0, 0xFF + 0x1234)
    assert call_cdylib_i32(so, "and_bool_load", 3) == (0, 0)
    assert call_cdylib_i32(so, "and_bool_load", 5) == (0, 0)
    # Verify lea_inner_const math for a=100: sum_{i=0..3} ((i-1 + 100) - 3) = 96+97+98+99 = 390;
    # y = 110 - (-2147483648) = 2147483758 -> >>31 = 1 -> total = 391.
    assert call_cdylib_i32(so, "lea_inner_const", 100) == (0, 391)
    if shutil.which("objdump"):
        dis = run(["objdump", "-d", str(so)]).stdout
        # The first lines name the temporary directory, which can contain "set".
        dis = dis[dis.index("Disassembly of section"):]
        guest = dis.split("<wtime_aot_abi_version>:")[0]
        # cmp $0x20 appears once each in cmp_reuse_imm and cmp_reuse_bare (flag reuse across fallthrough).
        assert guest.count("cmp    $0x20,") == 2, guest
        assert "test   $0x1," not in guest, guest
        assert "set" not in guest, guest
        assert "lea    -0x3(" in guest, guest

    # 2. PGO: clamped post-threading frequency enables branch folding & relative-frequency || short-circuiting.
    pgo_wat = """(module
  (memory 1)
  (func (export "run") (param $n i32) (result i32)
    (local $i i32) (local $c i32) (local $ok i32) (local $acc i32)
    (loop $lp
      local.get $i
      i32.const 127
      i32.and
      local.set $c
      ;; Short-circuit and chain creating a threaded merge block (pre-threading count >> last branch count)
      local.get $c
      i32.const 97
      i32.ge_u
      if (result i32)
        local.get $c
        i32.const 122
        i32.le_u
        if (result i32)
          local.get $i
          i32.const 7
          i32.and
          i32.const 3
          i32.le_u
        else
          i32.const 0
        end
      else
        i32.const 0
      end
      if
        local.get $acc
        i32.const 1
        i32.add
        local.set $acc
      end
      ;; Relative-frequency || inside a hot loop (exit taken < 2% of iterations)
      local.get $c
      i32.const 95
      i32.eq
      local.get $c
      i32.const 36
      i32.eq
      i32.or
      if
        local.get $acc
        i32.const 10
        i32.add
        local.set $acc
      end
      local.get $i
      i32.const 1
      i32.add
      local.tee $i
      local.get $n
      i32.lt_u
      br_if $lp)
    local.get $acc))"""
    pgo_wasm = encode(conf, tmp, "pgo_thread_sc", pgo_wat)
    counts = tmp / "pgo_thread_sc.counts"
    so_cnt = tmp / "pgo_thread_sc_cnt.so"
    so_opt = tmp / "pgo_thread_sc_opt.so"
    run([aot, str(pgo_wasm), "--cdylib", "--backend", "x64", "--guard-pages", "--whole-program",
         "--count-blocks", str(counts), "-o", str(so_cnt)])
    st, expected = call_cdylib_i32(so_cnt, "run", 1024)
    assert st == 0
    run([aot, str(pgo_wasm), "--cdylib", "--backend", "x64", "--guard-pages", "--whole-program",
         "--block-counts", str(counts), "-o", str(so_opt)])
    assert call_cdylib_i32(so_opt, "run", 1024) == (0, expected)
    assert call_cdylib_i32(so_opt, "run", 300) == call_cdylib_i32(so_cnt, "run", 300)
    if shutil.which("objdump"):
        dis = run(["objdump", "-d", str(so_opt)]).stdout
        # Both the threaded merge condition and the unlikely || should jump directly without setcc.
        assert "sete " not in dis and "setbe " not in dis, dis


def check_pure_worker_pool(aot: str, conf: str, tmp: Path) -> None:
    """Verify pure-worker arena pooling, immutable-table sharing, trap recovery,
    mutable-table isolation, and the --spectre-mitigations unpooled scrub path."""
    import concurrent.futures

    ptr, byte, word = ctypes.c_void_p, ctypes.c_uint8, ctypes.c_uint64
    out = ctypes.POINTER(word)
    args_t = word * 4

    def load_lib(so: Path):
        api = ctypes.CDLL(str(so))
        api.wtime_aot_new.argtypes = [ptr, ptr, word, ptr]
        api.wtime_aot_new.restype = ptr
        api.wtime_aot_call_export.argtypes = [ptr, ptr, word, word, out, ptr]
        api.wtime_aot_call_pure_worker.argtypes = [ptr, ctypes.c_uint32, ptr, out, ptr]
        api.wtime_aot_drop.argtypes = [ptr]
        api.wtime_aot_drop.restype = None
        return api

    # 1. Immutable function table + concurrent pooled reuse + trap recovery + Spectre scrub path.
    immut_wat = """(module
      (import "env" "dispatch" (func $dispatch (param i32) (result i32)))
      (memory 1)
      (global $g (mut i32) (i32.const 10))
      (type $fn (func (param i32) (result i32)))
      (type $worker (func (param i32 i32 i32 i32) (result i32)))
      (table 4 funcref)
      (elem (i32.const 0) $add $worker_ok $worker_trap)
      (func $add (type $fn) (param $x i32) (result i32)
        (i32.add (local.get $x) (global.get $g)))
      (func $worker_ok (type $worker) (param $a i32) (param $b i32) (param $c i32) (param $d i32) (result i32)
        (local $r i32)
        (local.set $r (call_indirect (type $fn) (local.get $a) (i32.const 0)))
        (global.set $g (i32.const 9999))
        (i32.add (local.get $r)
          (i32.add (i32.mul (local.get $b) (i32.const 2))
            (i32.add (i32.mul (local.get $c) (i32.const 3))
                     (i32.mul (local.get $d) (i32.const 4))))))
      (func $worker_trap (type $worker) (param $kind i32) (param i32) (param i32) (param i32) (result i32)
        (if (i32.eqz (local.get $kind)) (then (unreachable)))
        (i32.load (i32.const 131072)))
      (func (export "run") (param $mode i32) (result i32)
        (local $res i32)
        (global.set $g (i32.add (i32.const 100) (local.get $mode)))
        (local.set $res (call $dispatch (local.get $mode)))
        (i32.add (i32.mul (global.get $g) (i32.const 1000)) (local.get $res))))"""
    immut_wasm = encode(conf, tmp, "pure-worker-immut", immut_wat)
    for tag, flags in (("pooled", ["--guard-pages"]), ("unreg", []), ("spectre", ["--spectre-mitigations"])):
        so = tmp / f"pure-worker-{tag}.so"
        run([aot, str(immut_wasm), "--backend", "x64", "--cdylib", *flags, "-o", str(so)])
        api = load_lib(so)
        errors: list[str] = []

        @ctypes.CFUNCTYPE(ctypes.c_int, ptr, ptr, ctypes.c_uint32, word, word, out)
        def host(user, active, index, token, mode, result):
            gval = 100 + int(mode)
            def run_one(k: int) -> int:
                if mode == 1 and (k % 3) != 0:
                    a = args_t(0 if (k % 3) == 1 else 1, 0, 0, 0)
                    ans, tr = word(0), byte(0)
                    st = api.wtime_aot_call_pure_worker(active, 2, a, ctypes.byref(ans), ctypes.byref(tr))
                    if st != 1 or tr.value == 0:
                        errors.append(f"{tag} trap k={k} st={st} tr={tr.value}")
                    return 1
                a = args_t(k, k + 1, k + 2, k + 3)
                ans, tr = word(0), byte(0)
                st = api.wtime_aot_call_pure_worker(active, 1, a, ctypes.byref(ans), ctypes.byref(tr))
                expected = (k + gval) + (k + 1) * 2 + (k + 2) * 3 + (k + 3) * 4
                if st != 0 or (ans.value & 0xFFFFFFFF) != expected:
                    errors.append(f"{tag} ok mode={mode} k={k} st={st} tr={tr.value} got={ans.value} exp={expected}")
                return 1

            with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
                total = sum(pool.map(run_one, range(32)))
            result[0] = total
            return 0

        ctx = api.wtime_aot_new(None, host, 0, ctypes.byref(byte()))
        assert ctx, tag
        try:
            for mode in (0, 1, 2):
                ans, tr = word(0), byte(0)
                st = api.wtime_aot_call_export(ctx, b"run", 3, mode, ctypes.byref(ans), ctypes.byref(tr))
                assert st == 0 and not errors, (tag, mode, st, tr.value, errors)
                assert (ans.value & 0xFFFFFFFF) == (100 + mode) * 1000 + 32, (tag, mode, ans.value)
        finally:
            api.wtime_aot_drop(ctx)

    # 2. Mutable auxiliary table (table 1): worker table.set must not leak to parent or subsequent pooled workers.
    mut_wat = """(module
      (import "env" "dispatch" (func $dispatch (param i32) (result i32)))
      (memory 1)
      (type $fn (func (result i32)))
      (type $worker (func (param i32 i32 i32 i32) (result i32)))
      (table $workers 2 funcref)
      (table $aux 2 funcref)
      (elem (table $workers) (i32.const 0) func $worker_mut)
      (elem (table $aux) (i32.const 0) func $f0 $f1)
      (elem declare func $f1)
      (func $f0 (type $fn) (i32.const 10))
      (func $f1 (type $fn) (i32.const 20))
      (func $worker_mut (type $worker) (param $mut i32) (param i32) (param i32) (param i32) (result i32)
        (local $before i32)
        (local.set $before (call_indirect $aux (type $fn) (i32.const 0)))
        (if (local.get $mut) (then (table.set $aux (i32.const 0) (ref.func $f1))))
        (i32.add (i32.mul (local.get $before) (i32.const 100))
                 (call_indirect $aux (type $fn) (i32.const 0))))
      (func (export "run") (param i32) (result i32)
        (i32.add (i32.mul (call $dispatch (i32.const 0)) (i32.const 100))
                 (call_indirect $aux (type $fn) (i32.const 0)))))"""
    mut_wasm = encode(conf, tmp, "pure-worker-mut", mut_wat)
    mut_so = tmp / "pure-worker-mut.so"
    run([aot, str(mut_wasm), "--backend", "x64", "--cdylib", "--guard-pages", "-o", str(mut_so)])
    mut_api = load_lib(mut_so)
    mut_seen: list[int] = []

    @ctypes.CFUNCTYPE(ctypes.c_int, ptr, ptr, ctypes.c_uint32, word, word, out)
    def mut_host(user, active, index, token, value, result):
        for flag in (1, 0, 1, 0):
            a = args_t(flag, 0, 0, 0)
            ans, tr = word(0), byte(0)
            st = mut_api.wtime_aot_call_pure_worker(active, 0, a, ctypes.byref(ans), ctypes.byref(tr))
            assert st == 0, (flag, st, tr.value)
            mut_seen.append(ans.value & 0xFFFFFFFF)
        result[0] = 7
        return 0

    mut_ctx = mut_api.wtime_aot_new(None, mut_host, 0, ctypes.byref(byte()))
    assert mut_ctx
    try:
        ans, tr = word(0), byte(0)
        st = mut_api.wtime_aot_call_export(mut_ctx, b"run", 3, 0, ctypes.byref(ans), ctypes.byref(tr))
        assert st == 0, (st, tr.value)
        assert mut_seen == [1020, 1010, 1020, 1010], mut_seen
        assert (ans.value & 0xFFFFFFFF) == 710, ans.value
    finally:
        mut_api.wtime_aot_drop(mut_ctx)


def check_flags_of_joined_conditions(aot: str, conf: str, tmp: Path) -> None:
    """The block after `a == 5 || b == 7` is reached with the flags of either comparison, so it compares b with 7 again."""
    wat = """(module (memory 1)
     (func $f (param $n i32) (result i32) (local $r i32) (local $a i32) (local $b i32) (local $i i32)
      (block $done
      (loop $l
        (br_if $done (i32.ge_u (local.get $i) (local.get $n)))
        (local.set $a (i32.and (i32.shr_u (local.get $i) (i32.const 4)) (i32.const 31)))
        (local.set $b (i32.and (local.get $i) (i32.const 15)))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br_if $l (i32.eqz (i32.or (i32.eq (local.get $a) (i32.const 5)) (i32.eq (local.get $b) (i32.const 7)))))
        (if (i32.lt_u (local.get $b) (i32.const 7)) (then (local.set $r (i32.add (local.get $r) (i32.const 1))) (br $l)))
        (if (i32.gt_u (local.get $b) (i32.const 7)) (then (local.set $r (i32.add (local.get $r) (i32.const 100))) (br $l)))
        (local.set $r (i32.add (local.get $r) (i32.const 10000)))
        (br $l)))
      (local.get $r))
     (func $g (param $n i32) (result i32) (local $r i32) (local $a i32) (local $b i32) (local $i i32)
      (block $done
      (loop $l
        (br_if $done (i32.ge_u (local.get $i) (local.get $n)))
        (local.set $a (i32.and (i32.shr_u (local.get $i) (i32.const 4)) (i32.const 31)))
        (local.set $b (i32.and (local.get $i) (i32.const 15)))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br_if $l (i32.and (i32.ne (local.get $a) (i32.const 5)) (i32.ne (local.get $b) (i32.const 7))))
        (if (i32.lt_u (local.get $b) (i32.const 7)) (then (local.set $r (i32.add (local.get $r) (i32.const 1))) (br $l)))
        (local.set $r (i32.add (local.get $r) (i32.const 10000)))
        (br $l)))
      (local.get $r))
     (func (export "run") (param i32) (result i32) 
       (i32.xor (call $f (i32.mul (local.get 0) (i32.const 10))) (i32.mul (call $g (i32.mul (local.get 0) (i32.const 10))) (i32.const 77)))))"""
    wasm = encode(conf, tmp, "joined-flags", wat)
    counts = tmp / "joined-flags.counts"
    whole = ["--guard-pages", "--whole-program"]
    for tag, flags in (("count", [*whole, "--count-blocks", str(counts)]), ("pgo", [*whole, "--block-counts", str(counts)]), ("plain", [])):
        so = tmp / f"joined-flags-{tag}.so"
        run([aot, str(wasm), "--backend", "x64", "--cdylib", *flags, "-o", str(so)])
        assert run_library(so, (1, 3, 17, 64, 500)) == [760000, 1520000, 14585436, 43506040, 304507208], tag


def check_hot_latch_spill_recovery(aot: str, conf: str, tmp: Path) -> None:
    """Recover a GPR across a hot loop latch after cold eviction instead of spilling and reloading on every iteration."""
    wat = """(module
      (memory 2)
      (func $find (export "find")
        (param $tbl_hdr i32) (param $pool_hdr i32)
        (param $k0 i32) (param $k1 i32) (param $k2 i32) (param $h i32)
        (result i32)
        (local $tbl i32) (local $cap i32) (local $plen i32) (local $k3 i32)
        (local $mask i32) (local $idx i32) (local $entry i64)
        (local $off i32) (local $end i32) (local $lo i32) (local $p i32)
        (local.set $tbl (i32.load (local.get $tbl_hdr)))
        (local.set $cap (i32.load offset=4 (local.get $tbl_hdr)))
        (local.set $plen (i32.load offset=4 (local.get $pool_hdr)))
        (local.set $k3 (i32.load offset=8 (local.get $pool_hdr)))
        (local.set $mask (i32.sub (local.get $cap) (i32.const 1)))
        (local.set $idx (i32.and (local.get $h) (local.get $mask)))
        (block $ret0
          (loop $probe
            (br_if $ret0 (i32.ge_u (local.get $idx) (local.get $cap)))
            (local.set $entry (i64.load (i32.add (local.get $tbl) (i32.shl (local.get $idx) (i32.const 3)))))
            (br_if $ret0 (i64.eqz (local.get $entry)))
            (block $next
              (if (i32.eq (i32.wrap_i64 (i64.shr_u (local.get $entry) (i64.const 32))) (local.get $h))
                (then
                  (local.set $off (i32.wrap_i64 (local.get $entry)))
                  (local.set $end (select (i32.add (local.get $off) (i32.const 6)) (local.get $plen)
                    (i32.lt_u (i32.add (local.get $off) (i32.const 6)) (local.get $plen))))
                  (local.set $lo (select (local.get $off) (local.get $end)
                    (i32.lt_u (local.get $off) (local.get $end))))
                  (if (i32.gt_u (local.get $lo) (local.get $end)) (then (unreachable)))
                  (if (i32.gt_u (local.get $end) (local.get $plen)) (then (unreachable)))
                  (br_if $next (i32.ne (i32.sub (local.get $end) (local.get $lo)) (i32.const 6)))
                  (local.set $p (i32.add (i32.load (local.get $pool_hdr)) (i32.shl (local.get $lo) (i32.const 2))))
                  (br_if $next (i32.ne (i32.load offset=4 (local.get $p)) (i32.const 4)))
                  (br_if $next (i32.ne (i32.load offset=8 (local.get $p)) (local.get $k0)))
                  (br_if $next (i32.ne (i32.load offset=12 (local.get $p)) (local.get $k1)))
                  (br_if $next (i32.ne (i32.load offset=16 (local.get $p)) (local.get $k2)))
                  (br_if $next (i32.ne (i32.load offset=20 (local.get $p)) (local.get $k3)))
                  (return (local.get $off)))))
            (local.set $idx (i32.and (i32.add (local.get $idx) (i32.const 1)) (local.get $mask)))
            (br $probe)))
        (i32.const 0))
      (func (export "run") (param $mode i32) (result i32)
        (local $j i32)
        (i32.store (i32.const 64) (i32.const 256))
        (i32.store (i32.const 68) (i32.const 64))
        (i32.store (i32.const 80) (i32.const 1024))
        (i32.store (i32.const 84) (i32.const 64))
        (i32.store (i32.const 88) (i32.const 40))
        ;; Slots 3..34: 32 hash mismatches (hot probe loop path)
        (local.set $j (i32.const 3))
        (loop $fl
          (i64.store (i32.add (i32.const 256) (i32.shl (local.get $j) (i32.const 3)))
            (i64.or (i64.shl (i64.const 99) (i64.const 32)) (i64.const 1)))
          (local.set $j (i32.add (local.get $j) (i32.const 1)))
          (br_if $fl (i32.lt_u (local.get $j) (i32.const 35))))
        ;; off=6 (1048): tag mismatch; off=14: k0; off=22: k1; off=30: k2; off=38: k3; off=46: match
        (i32.store (i32.const 1052) (i32.const 9)) (i32.store (i32.const 1056) (i32.const 10))
        (i32.store (i32.const 1060) (i32.const 20)) (i32.store (i32.const 1064) (i32.const 30)) (i32.store (i32.const 1068) (i32.const 40))
        (i32.store (i32.const 1084) (i32.const 4)) (i32.store (i32.const 1088) (i32.const 99))
        (i32.store (i32.const 1092) (i32.const 20)) (i32.store (i32.const 1096) (i32.const 30)) (i32.store (i32.const 1100) (i32.const 40))
        (i32.store (i32.const 1116) (i32.const 4)) (i32.store (i32.const 1120) (i32.const 10))
        (i32.store (i32.const 1124) (i32.const 99)) (i32.store (i32.const 1128) (i32.const 30)) (i32.store (i32.const 1132) (i32.const 40))
        (i32.store (i32.const 1148) (i32.const 4)) (i32.store (i32.const 1152) (i32.const 10))
        (i32.store (i32.const 1156) (i32.const 20)) (i32.store (i32.const 1160) (i32.const 99)) (i32.store (i32.const 1164) (i32.const 40))
        (i32.store (i32.const 1180) (i32.const 4)) (i32.store (i32.const 1184) (i32.const 10))
        (i32.store (i32.const 1188) (i32.const 20)) (i32.store (i32.const 1192) (i32.const 30)) (i32.store (i32.const 1196) (i32.const 99))
        (i32.store (i32.const 1212) (i32.const 4)) (i32.store (i32.const 1216) (i32.const 10))
        (i32.store (i32.const 1220) (i32.const 20)) (i32.store (i32.const 1224) (i32.const 30)) (i32.store (i32.const 1228) (i32.const 40))
        (if (i32.eqz (local.get $mode))
          (then
            ;; Training / fast case: 32 hash mismatches, 1 false positive (k2), 1 exact match.
            (i64.store (i32.const 536) (i64.or (i64.shl (i64.const 3) (i64.const 32)) (i64.const 22)))
            (i64.store (i32.const 544) (i64.or (i64.shl (i64.const 3) (i64.const 32)) (i64.const 46)))
            (i64.store (i32.const 552) (i64.const 0))
            (return (call $find (i32.const 64) (i32.const 80) (i32.const 10) (i32.const 20) (i32.const 30) (i32.const 3)))))
        ;; Exhaustive cold-exit case: slots 35..40 exercise every mismatch branch (len, k0..k4), slot 41 matches.
        (i64.store (i32.const 536) (i64.or (i64.shl (i64.const 3) (i64.const 32)) (i64.const 61)))
        (i64.store (i32.const 544) (i64.or (i64.shl (i64.const 3) (i64.const 32)) (i64.const 6)))
        (i64.store (i32.const 552) (i64.or (i64.shl (i64.const 3) (i64.const 32)) (i64.const 14)))
        (i64.store (i32.const 560) (i64.or (i64.shl (i64.const 3) (i64.const 32)) (i64.const 22)))
        (i64.store (i32.const 568) (i64.or (i64.shl (i64.const 3) (i64.const 32)) (i64.const 30)))
        (i64.store (i32.const 576) (i64.or (i64.shl (i64.const 3) (i64.const 32)) (i64.const 38)))
        (i64.store (i32.const 584) (i64.or (i64.shl (i64.const 3) (i64.const 32)) (i64.const 46)))
        (i64.store (i32.const 592) (i64.const 0))
        (if (result i32) (i32.eq (local.get $mode) (i32.const 1))
          (then (call $find (i32.const 64) (i32.const 80) (i32.const 10) (i32.const 20) (i32.const 30) (i32.const 3)))
          (else (call $find (i32.const 64) (i32.const 80) (i32.const 10) (i32.const 20) (i32.const 31) (i32.const 3))))))"""
    wasm = encode(conf, tmp, "hot-latch-spill", wat)
    counts = tmp / "hot-latch-spill.counts"
    so_prof = tmp / "hot-latch-spill-prof.so"
    run([aot, str(wasm), "--backend", "x64", "--cdylib", "--guard-pages", "--whole-program", "--count-blocks", str(counts), "-o", str(so_prof)])
    assert run_library(so_prof, (0,)) == [46], "prof"
    for tag, flags in (("pgo", ["--guard-pages", "--whole-program", "--block-counts", str(counts)]), ("plain", ["--guard-pages"])):
        so = tmp / f"hot-latch-spill-{tag}.so"
        run([aot, str(wasm), "--backend", "x64", "--cdylib", *flags, "--function-map", "-o", str(so)])
        assert run_library(so, (0, 1, 2)) == [46, 46, 0], tag
        if tag == "pgo" and shutil.which("objdump"):
            mp = sorted((int(p[0], 16), int(p[1])) for line in Path(f"{so}.map").read_text().splitlines() for p in [line.split()] if len(p) == 2)
            by_fi = {fi: (off, mp[i + 1][0] if i + 1 < len(mp) else off + 0x200) for i, (off, fi) in enumerate(mp)}
            s, e = by_fi[0]
            asm = run(["objdump", "-d", f"--start-address={hex(s)}", f"--stop-address={hex(e)}", str(so)]).stdout
            lines = asm.splitlines()
            # Follow the hot hash-mismatch path from `shr $0x20; cmp; je/jne` through the loop latch
            # back to the probe load (`lea ...8)`): no spill/reload of `(%rsp)` should occur on it.
            shr_idx = next(i for i, l in enumerate(lines) if "\tshr " in l and "$0x20" in l)
            br_idx = shr_idx + 2
            br = lines[br_idx]
            if "\tjne " in br:
                tgt = br.split("\tjne ")[1].strip().split()[0]
                t_idx = next(i for i, l in enumerate(lines) if l.lstrip().startswith(f"{tgt}:"))
                end_idx = next(i for i in range(t_idx, len(lines)) if "\tlea " in lines[i] or "\tjb " in lines[i] or "\tjmp " in lines[i])
                hot_path = lines[t_idx:end_idx + 1]
            else:
                assert "\tje " in br, br
                end_idx = next(i for i in range(br_idx + 1, len(lines)) if "\tjb " in lines[i] or "\tjmp " in lines[i])
                hot_path = lines[br_idx + 1:end_idx + 1]
            spills = [l for l in hot_path if "(%rsp)" in l and "\tmov " in l]
            assert not spills, "expected zero spill/reload moves in hot probe latch:\n" + "\n".join(hot_path)
def check_spill_into_operand(aot: str, conf: str, tmp: Path) -> None:
    """An unsigned conversion needs scratch registers. A value that gives one up must not move to the XMM register that
    the conversion still reads."""
    words = [(k * 37 + 11) % 250 for k in range(64)]
    data = "".join(f"\\{word:02x}\\00\\00\\00" for word in words)
    for count in (10, 12, 14, 16):
        names = " ".join(f"(local $v{k} i32)" for k in range(count))
        starts = "".join(f"(local.set $v{k} (i32.add (i32.load offset={4 * k} (local.get $p)) (i32.const {k + 1})))"
                         for k in range(count))
        total, expected = "(local.get $r)", 33
        for k in range(count):
            total = f"(i32.add (i32.mul {total} (i32.const 31)) (local.get $v{k}))"
            expected = expected * 31 + words[k] + k + 1
        wasm = encode(conf, tmp, f"spill-operand-{count}", f"""(module (memory 1)
            (data (i32.const 0) "{data}")
            (data (i32.const 256) "\\00\\00\\c8\\42\\00\\00\\40\\40")
            (func $f (param $p i32) (result i32) (local $r i32) {names} {starts}
              (local.set $r (i32.trunc_sat_f32_u
                (f32.div (f32.load offset=256 (local.get $p)) (f32.load offset=260 (local.get $p)))))
              {total})
            (func (export "run") (param i32) (result i32) (call $f (local.get 0))))""")
        so = tmp / f"spill-operand-{count}.so"
        run([aot, str(wasm), "--backend", "x64", "--cdylib", "--guard-pages", "--whole-program", "-o", str(so)])
        assert run_library(so, (0,)) == [expected & 0xFFFFFFFF], count


def check_result_in_place(aot: str, conf: str, tmp: Path) -> None:
    """The first result of `f` is still in its register when it returns from the loop, so only the other two are moved.
    The register with which they change places must not be that one."""
    wasm = encode(conf, tmp, "result-in-place", """(module (memory 1)
        (func $half (param $n i64) (result i64) (local $x i64)
          (if (i64.gt_s (local.get $n) (i64.const 9))
            (then (local.set $x (call $half (i64.shr_u (local.get $n) (i64.const 1))))))
          (i64.add (local.get $x) (local.get $n)))
        (func $three (param $n i64) (result i64 i64 i64)
          (i64.store (i32.const 8) (call $half (local.get $n)))
          (i64.add (local.get $n) (i64.const 1)) (i64.add (local.get $n) (i64.const 8)) (i64.add (local.get $n) (i64.const 15)))
        (func $f (param $n i64) (result i64 i64 i64)
          (local $s i64) (local $a i64) (local $b i64) (local $c i64)
          (local $k0 i64) (local $k1 i64) (local $k2 i64) (local $k3 i64)
          (local.set $k0 (i64.mul (local.get $n) (i64.const 3)))
          (local.set $k1 (i64.mul (local.get $n) (i64.const 4)))
          (local.set $k2 (i64.mul (local.get $n) (i64.const 5)))
          (local.set $k3 (i64.mul (local.get $n) (i64.const 6)))
          (loop $l
            (call $three (local.get $n)) (local.set $c) (local.set $b) (local.set $a)
            (if (i64.eq (local.get $b) (i64.const 13)) (then (return (local.get $a) (local.get $b) (local.get $c))))
            (i64.store offset=88 (i32.const 0) (local.get $a))
            (if (i64.ge_s (local.get $s) (i64.const 1))
              (then (if (i64.eq (local.get $k1) (i64.const 1)) (then (return (i64.const 1) (local.get $k2) (i64.const 1))))))
            (if (i64.ge_s (local.get $k3) (i64.const 1))
              (then (i64.store offset=72 (i32.const 0) (local.get $c))
                (local.set $s (i64.add (i64.const 1) (call $half (local.get $k0))))))
            (local.set $n (i64.add (local.get $n) (i64.const 1)))
            (br_if $l (i64.lt_s (local.get $n) (i64.const 60))))
          (local.get $a) (local.get $b) (i64.const 1))
        (func (export "run") (param $n i32) (result i32) (local $a i64) (local $b i64) (local $c i64)
          (call $f (i64.extend_i32_s (local.get $n))) (local.set $c) (local.set $b) (local.set $a)
          (i32.wrap_i64 (i64.add (i64.mul (i64.add (i64.mul (local.get $a) (i64.const 100)) (local.get $b)) (i64.const 100))
            (local.get $c)))))""")
    for flags in ((), ("--whole-program",)):
        so = tmp / f"result-in-place-{len(flags)}.so"
        run([aot, str(wasm), "--backend", "x64", "--cdylib", "--guard-pages", *flags, "-o", str(so)])
        assert run_library(so, (1, 5)) == [61320, 61320], flags


def check_phi_swap_fwd(aot: str, conf: str, cli: str, tmp: Path) -> None:
    # Parallel PHI swap reloaded from stack slots into loop-header GPRs must track
    # pre-edge m.value, never post-edge m.result, in SsaFwd.val, and publish aliases
    # against a pre-edge snapshot so cycles do not cross-alias registers.
    wat = """(module
      (memory 1)
      (func (export "run") (param $n i32) (result i32)
        (local $a i32) (local $b i32) (local $c i32) (local $d i32)
        (local $i i32) (local $j i32) (local $acc i32)
        (local $k0 i32) (local $k1 i32) (local $k2 i32) (local $k3 i32)
        (local $k4 i32) (local $k5 i32) (local $k6 i32) (local $k7 i32)
        (local $k8 i32) (local $k9 i32) (local $k10 i32) (local $k11 i32)
        (local $t i32)
        (local.set $a (i32.const 11))
        (local.set $b (i32.const 29))
        (local.set $c (i32.const 43))
        (local.set $d (i32.const 71))
        (local.set $k0 (i32.add (local.get $n) (i32.const 1)))
        (local.set $k1 (i32.add (local.get $n) (i32.const 2)))
        (local.set $k2 (i32.add (local.get $n) (i32.const 3)))
        (local.set $k3 (i32.add (local.get $n) (i32.const 4)))
        (local.set $k4 (i32.add (local.get $n) (i32.const 5)))
        (local.set $k5 (i32.add (local.get $n) (i32.const 6)))
        (local.set $k6 (i32.add (local.get $n) (i32.const 7)))
        (local.set $k7 (i32.add (local.get $n) (i32.const 8)))
        (local.set $k8 (i32.add (local.get $n) (i32.const 9)))
        (local.set $k9 (i32.add (local.get $n) (i32.const 10)))
        (local.set $k10 (i32.add (local.get $n) (i32.const 11)))
        (local.set $k11 (i32.add (local.get $n) (i32.const 12)))
        (block $done (loop $outer
          (local.set $acc (i32.add (i32.mul (local.get $acc) (i32.const 31))
            (i32.add (i32.add (i32.mul (local.get $a) (i32.const 3)) (i32.mul (local.get $b) (i32.const 5)))
                     (i32.add (i32.mul (local.get $c) (i32.const 7)) (i32.mul (local.get $d) (i32.const 11))))))
          (i32.store (i32.const 0) (i32.add (local.get $a) (local.get $c)))
          (i32.store (i32.const 4) (i32.add (local.get $b) (local.get $d)))
          (local.set $j (i32.const 0))
          (block $in_done (loop $inner
            (br_if $in_done (i32.ge_u (local.get $j) (local.get $n)))
            (local.set $k0 (i32.xor (local.get $k0) (local.get $j)))
            (local.set $k1 (i32.add (local.get $k1) (local.get $k0)))
            (local.set $k2 (i32.xor (local.get $k2) (local.get $k1)))
            (local.set $k3 (i32.add (local.get $k3) (local.get $k2)))
            (local.set $k4 (i32.xor (local.get $k4) (local.get $k3)))
            (local.set $k5 (i32.add (local.get $k5) (local.get $k4)))
            (local.set $k6 (i32.xor (local.get $k6) (local.get $k5)))
            (local.set $k7 (i32.add (local.get $k7) (local.get $k6)))
            (local.set $k8 (i32.xor (local.get $k8) (local.get $k7)))
            (local.set $k9 (i32.add (local.get $k9) (local.get $k8)))
            (local.set $k10 (i32.xor (local.get $k10) (local.get $k9)))
            (local.set $k11 (i32.add (local.get $k11) (local.get $k10)))
            (local.set $j (i32.add (local.get $j) (i32.const 1)))
            (br $inner)))
          (local.set $i (i32.add (local.get $i) (i32.const 1)))
          (br_if $done (i32.ge_u (local.get $i) (local.get $n)))
          (local.set $t (local.get $a)) (local.set $a (local.get $b)) (local.set $b (local.get $t))
          (local.set $t (local.get $c)) (local.set $c (local.get $d)) (local.set $d (local.get $t))
          (br $outer)))
        (i32.xor (local.get $acc)
          (i32.xor (i32.xor (local.get $k0) (local.get $k11))
                   (i32.add (local.get $a) (local.get $c))))))"""
    wasm = encode(conf, tmp, "phi_swap_fwd", wat)
    wants = {n: int(run([cli, "run", str(wasm), "run", f"i32:{n}"]).stdout.strip()[4:-1]) for n in (1, 2, 3, 5, 8)}
    for tag, flags in (("plain", []), ("guard", ["--guard-pages"]), ("whole", ["--guard-pages", "--whole-program"])):
        so = tmp / f"phi_swap_fwd_{tag}.so"
        run([aot, str(wasm), "--backend", "x64", "--cdylib", *flags, "-o", str(so)])
        for n, want in wants.items():
            st, got = call_cdylib_i32(so, "run", n)
            assert st == 0 and got == want, (tag, n, st, got, want)


def check_x64_hot_path_opts(aot: str, conf: str, cli: str, tmp: Path) -> None:
    # 1. Min/max select clamp comparisons + (x & (n - 1)) <_u n hash-probe bounds folding.
    wat_bounds = """(module
      (memory 1)
      (func (export "clamp_sum") (param $start i32) (param $end i32) (param $len i32) (result i32)
        (local $e i32) (local $s i32)
        (local.set $e (select (local.get $end) (local.get $len) (i32.lt_u (local.get $end) (local.get $len))))
        (local.set $s (select (local.get $start) (local.get $e) (i32.lt_u (local.get $start) (local.get $e))))
        (if (i32.gt_u (local.get $s) (local.get $e)) (then (unreachable)))
        (if (i32.gt_u (local.get $e) (local.get $len)) (then (unreachable)))
        (i32.sub (local.get $e) (local.get $s)))
      (func (export "mask_probe") (param $h i32) (param $len i32) (result i32)
        (local $mask i32) (local $idx i32) (local $steps i32) (local $acc i32)
        (if (i32.eqz (local.get $len)) (then (return (i32.const -1))))
        (local.set $mask (i32.sub (local.get $len) (i32.const 1)))
        (local.set $idx (i32.and (local.get $h) (local.get $mask)))
        (block $done (loop $lp
          (if (i32.ge_u (local.get $idx) (local.get $len)) (then (unreachable)))
          (local.set $acc (i32.add (local.get $acc) (local.get $idx)))
          (local.set $steps (i32.add (local.get $steps) (i32.const 1)))
          (br_if $done (i32.ge_u (local.get $steps) (i32.const 8)))
          (local.set $idx (i32.and (i32.add (local.get $idx) (i32.const 1)) (local.get $mask)))
          (br $lp)))
        (local.get $acc))
      (func (export "sentinel") (result i32) (i32.const 0)))"""
    wasm_b = encode(conf, tmp, "hot_bounds", wat_bounds)
    so_b = tmp / "hot_bounds.so"
    run([aot, str(wasm_b), "--backend", "x64", "--cdylib", "--guard-pages", "--whole-program", "--function-map", "-o", str(so_b)])
    # Both clamp_sum and mask_probe traps must be completely folded away.
    if shutil.which("objdump"):
        mp_b = sorted((int(p[0], 16), int(p[1])) for line in Path(f"{so_b}.map").read_text().splitlines() for p in [line.split()] if len(p) == 2)
        assert len(mp_b) >= 3, mp_b
        dis_b = run(["objdump", "-d", f"--start-address={hex(mp_b[0][0])}", f"--stop-address={hex(mp_b[2][0])}", str(so_b)]).stdout
        assert "ud2" not in dis_b and "jmp" in dis_b and "cmovb" in dis_b, dis_b
    # Single-arg driver for cdylib checks
    wat_driver = """(module
      (memory 1)
      (func $cold_side (param $x i32) (result i32)
        (i32.add (i32.mul (local.get $x) (i32.const 13)) (i32.const 7)))
      (func (export "driver") (param $n i32) (result i32)
        (local $e i32) (local $s i32) (local $len i32) (local $mask i32) (local $idx i32) (local $i i32) (local $acc i32)
        (local.set $len (i32.or (i32.and (local.get $n) (i32.const 31)) (i32.const 1)))
        (local.set $e (select (local.get $n) (local.get $len) (i32.lt_u (local.get $n) (local.get $len))))
        (local.set $s (select (i32.shr_u (local.get $n) (i32.const 1)) (local.get $e)
                              (i32.lt_u (i32.shr_u (local.get $n) (i32.const 1)) (local.get $e))))
        (if (i32.gt_u (local.get $s) (local.get $e)) (then (unreachable)))
        (if (i32.gt_u (local.get $e) (local.get $len)) (then (unreachable)))
        (local.set $acc (i32.sub (local.get $e) (local.get $s)))
        (local.set $mask (i32.sub (local.get $len) (i32.const 1)))
        (local.set $idx (i32.and (local.get $n) (local.get $mask)))
        (block $done (loop $lp
          (if (i32.ge_u (local.get $idx) (local.get $len)) (then (unreachable)))
          (if (i32.eq (i32.and (local.get $i) (i32.const 63)) (i32.const 63))
            (then (local.set $acc (i32.add (local.get $acc) (call $cold_side (local.get $idx)))))
            (else (local.set $acc (i32.add (local.get $acc) (local.get $idx)))))
          (local.set $i (i32.add (local.get $i) (i32.const 1)))
          (br_if $done (i32.ge_u (local.get $i) (local.get $n)))
          (local.set $idx (i32.and (i32.add (local.get $idx) (i32.const 1)) (local.get $mask)))
          (br $lp)))
        (local.get $acc)))"""
    wasm_d = encode(conf, tmp, "hot_driver", wat_driver)
    wants_d = {n: int(run([cli, "run", str(wasm_d), "driver", f"i32:{n}"]).stdout.strip()[4:-1]) for n in (0, 1, 7, 16, 65, 200)}
    for tag, flags in (("plain", []), ("guard", ["--guard-pages"]), ("whole", ["--guard-pages", "--whole-program"])):
        so_d = tmp / f"hot_driver_{tag}.so"
        run([aot, str(wasm_d), "--backend", "x64", "--cdylib", *flags, "-o", str(so_d)])
        for n, want in wants_d.items():
            st, got = call_cdylib_i32(so_d, "driver", n)
            assert st == 0 and got == want, (tag, n, st, got, want)

    # 2. Inline AVX2 SO_COPY (129..256 bytes) + variable memcpy stub (128B loop & tail),
    # including overlapping forward/backward copies, XMM liveness across copy, and OOB trap atomicity.
    wat_copy = """(module
      (memory 2)
      (func $init (local $i i32)
        (block $done (loop $lp
          (br_if $done (i32.ge_u (local.get $i) (i32.const 4096)))
          (i32.store8 (local.get $i) (i32.and (i32.add (i32.mul (local.get $i) (i32.const 37)) (i32.const 11)) (i32.const 255)))
          (local.set $i (i32.add (local.get $i) (i32.const 1)))
          (br $lp))))
      (func $crc (param $off i32) (param $n i32) (result i32)
        (local $i i32) (local $h i32)
        (local.set $h (i32.const 2166136261))
        (block $done (loop $lp
          (br_if $done (i32.ge_u (local.get $i) (local.get $n)))
          (local.set $h (i32.mul (i32.xor (local.get $h) (i32.load8_u (i32.add (local.get $off) (local.get $i)))) (i32.const 16777619)))
          (local.set $i (i32.add (local.get $i) (i32.const 1)))
          (br $lp)))
        (local.get $h))
      (func (export "copy_cases") (param $mode i32) (result i32)
        (local $f0 f64) (local $f1 f64) (local $f2 f64) (local $f3 f64)
        (call $init)
        (local.set $f0 (f64.const 1.5))
        (local.set $f1 (f64.const 2.5))
        (local.set $f2 (f64.const 3.5))
        (local.set $f3 (f64.const 4.5))
        ;; Constant 136, 216, 256 byte copies (disjoint, forward overlap, backward overlap)
        (if (i32.eq (local.get $mode) (i32.const 0)) (then
          (memory.copy (i32.const 1024) (i32.const 17) (i32.const 216))
          (return (i32.add (call $crc (i32.const 1024) (i32.const 216))
                           (i32.trunc_f64_s (f64.add (f64.add (local.get $f0) (local.get $f1)) (f64.add (local.get $f2) (local.get $f3))))))))
        (if (i32.eq (local.get $mode) (i32.const 1)) (then
          ;; Backward overlap: dst > src, dst - src < 216
          (memory.copy (i32.const 64) (i32.const 17) (i32.const 216))
          (return (call $crc (i32.const 16) (i32.const 300)))))
        (if (i32.eq (local.get $mode) (i32.const 2)) (then
          ;; Forward overlap: dst < src
          (memory.copy (i32.const 17) (i32.const 64) (i32.const 216))
          (return (call $crc (i32.const 16) (i32.const 300)))))
        (if (i32.eq (local.get $mode) (i32.const 3)) (then
          (memory.copy (i32.const 51) (i32.const 19) (i32.const 256))
          (return (call $crc (i32.const 16) (i32.const 320)))))
        (if (i32.eq (local.get $mode) (i32.const 4)) (then
          (memory.copy (i32.const 23) (i32.const 9) (i32.const 136))
          (return (call $crc (i32.const 0) (i32.const 200)))))
        ;; Variable-length memcpy stub cases: 128, 129, 160, 192, 200, 255, 256, 300, 512
        (memory.copy (i32.const 2048) (i32.const 33) (local.get $mode))
        (call $crc (i32.const 2040) (i32.add (local.get $mode) (i32.const 16))))
      (func (export "copy_oob_216") (param $off i32) (result i32)
        (memory.copy (local.get $off) (i32.const 0) (i32.const 216))
        (i32.const 0)))"""
    wasm_c = encode(conf, tmp, "hot_copy256", wat_copy)
    copy_modes = (0, 1, 2, 3, 4, 128, 129, 160, 192, 200, 255, 256, 300, 512)
    wants_c = {m: int(run([cli, "run", str(wasm_c), "copy_cases", f"i32:{m}"]).stdout.strip()[4:-1]) for m in copy_modes}
    for tag, flags in (
        ("plain", []),
        ("guard", ["--guard-pages"]),
        ("whole_v2", ["--guard-pages", "--whole-program", "--target-cpu", "x86-64-v2"]),
        ("whole_v3", ["--guard-pages", "--whole-program", "--target-cpu", "x86-64-v3", "--function-map"]),
    ):
        so_c = tmp / f"hot_copy256_{tag}.so"
        run([aot, str(wasm_c), "--backend", "x64", "--cdylib", *flags, "-o", str(so_c)])
        if tag == "whole_v3" and shutil.which("objdump"):
            mp_c = sorted((int(p[0], 16), int(p[1])) for line in Path(f"{so_c}.map").read_text().splitlines() for p in [line.split()] if len(p) == 2)
            # copy_cases is func 2, copy_oob_216 is func 3
            assert len(mp_c) >= 4, mp_c
            dis_c = run(["objdump", "-d", f"--start-address={hex(mp_c[2][0])}", f"--stop-address={hex(mp_c[3][0])}", str(so_c)]).stdout
            assert "vmovdqu" in dis_c, dis_c
        for m, want in wants_c.items():
            st, got = call_cdylib_i32(so_c, "copy_cases", m)
            assert st == 0 and got == want, (tag, m, st, got, want)
        # Edge of 2-page memory (131072): 131072 - 216 succeeds, 131072 - 215 traps OOB.
        st_ok, _ = call_cdylib_i32(so_c, "copy_oob_216", 131072 - 216)
        assert st_ok == 0, (tag, st_ok)
        st_oob, trap_oob, _, _ = call_cdylib_i32_trap(so_c, "copy_oob_216", 131072 - 215)
        assert st_oob == 1 and trap_oob == TRAP_OOB, (tag, st_oob, trap_oob)


def check_x64_wave2_opts(aot: str, conf: str, cli: str, tmp: Path) -> None:
    # 1. Unsigned max_u / signed min_s / max_s comparison folding in ssa_compare.
    wat_ext = """(module
      (memory 1)
      (func (export "fold_extremes") (param $x i32) (result i32)
        (local $a i32) (local $b i32) (local $c i32) (local $d i32)
        (local.set $a (select (local.get $x) (i32.const -1) (i32.le_u (local.get $x) (i32.const -1))))
        (local.set $b (i32.gt_u (local.get $x) (i32.const -1)))
        (local.set $c (i32.le_s (local.get $x) (i32.const 2147483647)))
        (local.set $d (i32.lt_s (local.get $x) (i32.const -2147483648)))
        (i32.add (i32.add (local.get $a) (local.get $b)) (i32.add (local.get $c) (local.get $d))))
      (func (export "sentinel") (result i32) (i32.const 0)))"""
    wasm_e = encode(conf, tmp, "wave2_ext", wat_ext)
    so_e = tmp / "wave2_ext.so"
    run([aot, str(wasm_e), "--backend", "x64", "--cdylib", "--guard-pages", "--whole-program", "--function-map", "-o", str(so_e)])
    if shutil.which("objdump"):
        mp_e = sorted((int(p[0], 16), int(p[1])) for line in Path(f"{so_e}.map").read_text().splitlines() for p in [line.split()] if len(p) == 2)
        assert len(mp_e) >= 2, mp_e
        dis_e = run(["objdump", "-d", f"--start-address={hex(mp_e[0][0])}", f"--stop-address={hex(mp_e[1][0])}", str(so_e)]).stdout
        assert "cmov" not in dis_e and "cmp" not in dis_e, dis_e
    for x in (-2147483648, -1, 0, 1, 42, 2147483647):
        want = int(run([cli, "run", str(wasm_e), "fold_extremes", f"i32:{x}"]).stdout.strip()[4:-1])
        st, got = call_cdylib_i32(so_e, "fold_extremes", x)
        assert st == 0 and got == want, (x, st, got, want)

    # 2. PGO hot_insns accessor inlining (callee >140 Wasm insns due to cold error blocks,
    # called across >4 hot sites) + SsaFwd 32-bit slot forwarding & SO_SELECT sfwd + high-pressure latch loop.
    cold_pad = "\n".join(
        f"        (local.set $t (i32.xor (i32.add (local.get $t) (i32.const {k})) (i32.mul (local.get $x) (i32.const {k + 3}))))"
        for k in range(1, 32)
    )
    wat_pgo = f"""(module
      (memory 1)
      (func $cold_panic (param $c i32) (unreachable))
      (func $hot_getter (param $x i32) (result i32)
        (local $t i32)
        (if (i32.gt_u (local.get $x) (i32.const 1000000)) (then
{cold_pad}
          (call $cold_panic (local.get $t))))
        (i32.add (i32.load (i32.and (i32.shl (local.get $x) (i32.const 2)) (i32.const 4092))) (i32.const 3)))
      (func $spill_callee (param $a i32) (result i32)
        (i32.xor (i32.mul (local.get $a) (i32.const 17)) (i32.const 5)))
      (func (export "run") (param $n i32) (result i32)
        (local $i i32) (local $acc i32)
        (local $s0 i32) (local $s1 i32) (local $s2 i32) (local $s3 i32)
        (local $s4 i32) (local $s5 i32) (local $s6 i32) (local $s7 i32)
        (local $s8 i32) (local $s9 i32) (local $s10 i32) (local $s11 i32)
        (local.set $s0 (i32.add (local.get $n) (i32.const 1)))
        (local.set $s1 (i32.add (local.get $n) (i32.const 2)))
        (local.set $s2 (i32.add (local.get $n) (i32.const 3)))
        (local.set $s3 (i32.add (local.get $n) (i32.const 4)))
        (local.set $s4 (i32.add (local.get $n) (i32.const 5)))
        (local.set $s5 (i32.add (local.get $n) (i32.const 6)))
        (local.set $s6 (i32.add (local.get $n) (i32.const 7)))
        (local.set $s7 (i32.add (local.get $n) (i32.const 8)))
        (local.set $s8 (i32.add (local.get $n) (i32.const 9)))
        (local.set $s9 (i32.add (local.get $n) (i32.const 10)))
        (local.set $s10 (i32.add (local.get $n) (i32.const 11)))
        (local.set $s11 (i32.add (local.get $n) (i32.const 12)))
        (block $done (loop $lp
          (br_if $done (i32.ge_u (local.get $i) (local.get $n)))
          (i32.store (i32.and (i32.shl (local.get $i) (i32.const 2)) (i32.const 4092)) (local.get $i))
          ;; 5 hot sites calling >140-Wasm-insn $hot_getter (hot_insns is tiny!)
          (local.set $acc (i32.add (local.get $acc) (call $hot_getter (local.get $i))))
          (local.set $acc (i32.add (local.get $acc) (call $hot_getter (i32.add (local.get $i) (i32.const 1)))))
          (local.set $acc (i32.add (local.get $acc) (call $hot_getter (i32.add (local.get $i) (i32.const 2)))))
          (local.set $acc (i32.add (local.get $acc) (call $hot_getter (i32.add (local.get $i) (i32.const 3)))))
          (local.set $acc (i32.add (local.get $acc) (call $hot_getter (i32.add (local.get $i) (i32.const 4)))))
          ;; Spilled min/max selects + high register pressure across a cold call
          (if (i32.eq (i32.and (local.get $i) (i32.const 31)) (i32.const 31)) (then
            (local.set $acc (i32.xor (local.get $acc) (call $spill_callee (local.get $s11))))))
          (local.set $s0 (select (local.get $s0) (local.get $acc) (i32.lt_u (local.get $s0) (local.get $acc))))
          (local.set $s1 (i32.xor (local.get $s1) (local.get $s0)))
          (local.set $s2 (i32.add (local.get $s2) (local.get $s1)))
          (local.set $s3 (i32.xor (local.get $s3) (local.get $s2)))
          (local.set $s4 (i32.add (local.get $s4) (local.get $s3)))
          (local.set $s5 (i32.xor (local.get $s5) (local.get $s4)))
          (local.set $s6 (i32.add (local.get $s6) (local.get $s5)))
          (local.set $s7 (i32.xor (local.get $s7) (local.get $s6)))
          (local.set $s8 (i32.add (local.get $s8) (local.get $s7)))
          (local.set $s9 (i32.xor (local.get $s9) (local.get $s8)))
          (local.set $s10 (i32.add (local.get $s10) (local.get $s9)))
          (local.set $s11 (select (local.get $s11) (local.get $s10) (i32.gt_u (local.get $s11) (local.get $s10))))
          (local.set $i (i32.add (local.get $i) (i32.const 1)))
          (br $lp)))
        (i32.xor (local.get $acc)
          (i32.xor (i32.add (local.get $s0) (local.get $s5))
                   (i32.add (local.get $s6) (local.get $s11))))))"""
    wasm_p = encode(conf, tmp, "wave2_pgo", wat_pgo)
    wants_p = {n: int(run([cli, "run", str(wasm_p), "run", f"i32:{n}"]).stdout.strip()[4:-1]) for n in (0, 1, 8, 64, 200)}
    counts_p = tmp / "wave2_pgo.counts"
    so_cnt = tmp / "wave2_pgo_cnt.so"
    run([aot, str(wasm_p), "--backend", "x64", "--cdylib", "--guard-pages", "--whole-program", "--count-blocks", str(counts_p), "-o", str(so_cnt)])
    st_tr, got_tr = call_cdylib_i32(so_cnt, "run", 200)
    assert st_tr == 0 and got_tr == wants_p[200], (st_tr, got_tr, wants_p[200])
    so_pgo = tmp / "wave2_pgo.so"
    run([aot, str(wasm_p), "--backend", "x64", "--cdylib", "--guard-pages", "--whole-program", "--block-counts", str(counts_p), "--function-map", "-o", str(so_pgo)])
    for n, want in wants_p.items():
        st, got = call_cdylib_i32(so_pgo, "run", n)
        assert st == 0 and got == want, (n, st, got, want)
    # $hot_getter (func 1) must be inlined into all 5 hot sites in run (func 3) — no calls to func 1 remain in run!
    if shutil.which("objdump"):
        mp_p = sorted((int(p[0], 16), int(p[1])) for line in Path(f"{so_pgo}.map").read_text().splitlines() for p in [line.split()] if len(p) == 2)
        f2a = {fid: addr for addr, fid in mp_p}
        if 1 in f2a and 3 in f2a:
            g_hex = f"{f2a[1]:x}"
            dis_run = run(["objdump", "-d", f"--start-address={hex(f2a[3])}", str(so_pgo)]).stdout.split("<wtime_aot_abi_version>:")[0]
            assert f"call   {g_hex}" not in dis_run and f"call\t{g_hex}" not in dis_run, (g_hex, dis_run[:2000])


def check_x64_wave3_opts(aot: str, conf: str, cli: str, tmp: Path) -> None:
    """Verify Wave 3 x64 AOT optimizations: bare-prefix XMM shrink-wrapping, multi-block epilogue
    splitting + self-operand identities, redundant global.set / global.get sinking, memory32
    non-wrapping i32.add address folding, multi-block loop 64-bit imm hoisting, and span-exact
    head/tail-split latch recovery."""
    wat_w3 = """(module
      (memory 2)
      (global $g0 (mut i32) (i32.const 10))
      (global $g1 (mut i32) (i32.const 20))
      (global $g2 (mut i32) (i32.const 30))
      (func $cold_slow (param $a i32) (param $b i32) (param $c i32) (param $d i32) (param $e i32) (result i32)
        (global.set $g0 (i32.add (global.get $g0) (i32.const 1)))
        (i32.store (i32.const 0) (local.get $a))
        (i32.add (i32.add (local.get $a) (local.get $b))
          (i32.add (local.get $c) (i32.add (local.get $d) (local.get $e)))))
      (func $cold_clean (param $x i32)
        (global.set $g1 (i32.add (global.get $g1) (local.get $x)))
        (i32.store (i32.const 4) (local.get $x)))
      ;; 1. 5-param early-return fast path needing >7 GPRs -> bare-prefix XMM shrink-wrapping.
      (func $bare_xmm_5p (export "bare_xmm_5p") (param $p0 i32) (param $p1 i32) (param $p2 i32) (param $p3 i32) (param $p4 i32) (result i32)
        (local $t0 i32) (local $t1 i32) (local $t2 i32)
        (local.set $t0 (i32.load offset=0x5000 (local.get $p2)))
        (local.set $t1 (i32.load offset=0x5004 (local.get $p2)))
        (local.set $t2 (i32.add (local.get $t0) (local.get $t1)))
        (if (i32.lt_u (local.get $p4) (local.get $t2)) (then
          (return (i32.add (local.get $t2) (local.get $p4)))))
        (call $cold_slow (local.get $p0) (local.get $p1) (local.get $p2) (local.get $p3) (local.get $p4)))
      ;; 2. Region-epilogue function: cold call rejoins 2-block (SO_BRANCH -> SO_RET) watermark check.
      (func $region_epilogue (export "region_epilogue") (param $a i32) (param $flag i32) (result i32)
        (local $s0 i32) (local $s1 i32) (local $s2 i32) (local $cur i32) (local $res i32)
        (local.set $s0 (global.get $g0))
        (local.set $s1 (global.get $g1))
        (local.set $s2 (global.get $g2))
        (global.set $g2 (i32.const -1))
        (local.set $res (i32.add (local.get $a) (i32.const 7)))
        (if (local.get $flag) (then
          (local.set $res (call $cold_slow (local.get $a) (i32.const 1) (i32.const 2) (i32.const 3) (i32.const 4)))))
        (local.set $cur (global.get $g2))
        (if (i32.or (i32.xor (global.get $g0) (local.get $s0))
                    (i32.xor (global.get $g1) (local.get $s1))) (then
          (call $cold_clean (local.get $s0))))
        (global.set $g2 (select (local.get $cur) (local.get $s2) (i32.lt_u (local.get $cur) (local.get $s2))))
        (local.get $res))
      ;; 3. Memory32 non-wrapping i32.add(h, 0x5000) folding & CSE + wrapping safety check.
      (func $addr_fold_cse (export "addr_fold_cse") (param $h i32) (result i32)
        (local $v1 i32) (local $v2 i32) (local $v3 i32)
        (local.set $v1 (i32.load offset=0x5000 (local.get $h)))
        (local.set $v2 (i32.load (i32.add (local.get $h) (i32.const 0x5000))))
        (i32.store (i32.const 8) (local.get $v1))
        (local.set $v3 (i32.load offset=4 (i32.add (local.get $h) (i32.const 0x5000))))
        (i32.add (local.get $v1) (i32.add (local.get $v2) (local.get $v3))))
      (func $addr_wrap_safe (param $h i32) (result i32)
        ;; Without a dominating non-trapping access at h+0x5000, h=0xFFFFB000 wraps to 0!
        (i32.load (i32.add (local.get $h) (i32.const 0x5000))))
      ;; 4. Redundant global.set elision + self-operand identities + call-free loop global.get.
      (func $gset_and_self (param $x i32) (param $n i32) (result i32)
        (local $i i32) (local $acc i32)
        (global.set $g2 (local.get $x))
        (global.set $g2 (local.get $x))
        (block $done (loop $lp
          (br_if $done (i32.ge_u (local.get $i) (local.get $n)))
          (i32.store (i32.const 16) (local.get $i))
          (local.set $acc (i32.add (local.get $acc)
            (i32.add (global.get $g2)
              (i32.add (i32.xor (local.get $x) (local.get $x))
                (i32.sub (i32.and (local.get $x) (local.get $x)) (i32.or (local.get $x) (local.get $x)))))))
          (local.set $i (i32.add (local.get $i) (i32.const 1)))
          (br $lp)))
        (local.get $acc))
      ;; 5. Unrolled/multi-block call-free hash loop hoisting 64-bit imm out of loop.
      (func $hash_hoist (export "hash_hoist") (param $ptr i32) (param $len i32) (result i32)
        (local $i i32) (local $h i64)
        (local.set $h (i64.extend_i32_u (local.get $len)))
        (if (i32.ge_u (local.get $len) (i32.const 8)) (then
          (block $done (loop $lp
            (local.set $h (i64.mul (i64.xor (local.get $h) (i64.load (i32.add (local.get $ptr) (local.get $i))))
              (i64.const 0x517cc1b727220a95)))
            (local.set $i (i32.add (local.get $i) (i32.const 8)))
            (br_if $lp (i32.lt_u (local.get $i) (local.get $len)))))))
        (i32.wrap_i64 (i64.xor (local.get $h) (i64.shr_u (local.get $h) (i64.const 32)))))
      ;; 6. Multi-branch loop latch exercising span-exact head/tail-split recovery.
      (func $head_tail_latch (param $n i32) (result i32)
        (local $i i32) (local $a i32) (local $b i32) (local $c i32) (local $d i32)
        (local $e i32) (local $f i32) (local $g i32) (local $h i32) (local $acc i32)
        (local.set $a (i32.const 11)) (local.set $b (i32.const 23))
        (local.set $c (i32.const 37)) (local.set $d (i32.const 53))
        (local.set $e (i32.const 71)) (local.set $f (i32.const 89))
        (local.set $g (i32.const 101)) (local.set $h (i32.const 127))
        (block $done (loop $lp
          (br_if $done (i32.ge_u (local.get $i) (local.get $n)))
          (if (i32.eqz (i32.and (local.get $i) (i32.const 3))) (then
            (local.set $acc (i32.add (local.get $acc) (i32.add (local.get $a) (local.get $b))))
          ) (else
            (if (i32.eq (i32.and (local.get $i) (i32.const 15)) (i32.const 15)) (then
              (local.set $acc (i32.xor (local.get $acc)
                (call $cold_slow (local.get $c) (local.get $d) (local.get $e) (local.get $f) (local.get $g))))
            ) (else
              (local.set $acc (i32.add (local.get $acc) (i32.xor (local.get $c) (local.get $h))))))))
          (local.set $a (i32.add (local.get $a) (i32.const 1)))
          (local.set $h (i32.xor (local.get $h) (local.get $i)))
          (local.set $i (i32.add (local.get $i) (i32.const 1)))
          (br $lp)))
        (i32.add (local.get $acc) (i32.add (local.get $e) (local.get $f))))
      (func (export "run") (param $n i32) (result i32)
        (local $i i32) (local $acc i32)
        (i32.store (i32.const 0) (i32.const 0x1234))
        (i32.store (i32.const 0x5010) (i32.const 100))
        (i32.store (i32.const 0x5014) (i32.const 200))
        (i64.store (i32.const 64) (i64.const 0x0102030405060708))
        (i64.store (i32.const 72) (i64.const 0x1112131415161718))
        (i64.store (i32.const 80) (i64.const 0x2122232425262728))
        (i64.store (i32.const 88) (i64.const 0x3132333435363738))
        (block $done (loop $lp
          (br_if $done (i32.ge_u (local.get $i) (local.get $n)))
          (local.set $acc (i32.xor (local.get $acc)
            (call $bare_xmm_5p (local.get $i) (i32.const 3) (i32.const 16) (i32.const 5)
              (select (i32.const 500) (i32.const 10) (i32.eq (i32.and (local.get $i) (i32.const 31)) (i32.const 31))))))
          (local.set $acc (i32.xor (local.get $acc)
            (call $region_epilogue (local.get $i) (i32.eq (i32.and (local.get $i) (i32.const 31)) (i32.const 31)))))
          (local.set $acc (i32.add (local.get $acc) (call $addr_fold_cse (i32.const 16))))
          (local.set $acc (i32.add (local.get $acc) (call $addr_wrap_safe (i32.const 0xFFFFB000))))
          (local.set $acc (i32.add (local.get $acc) (call $gset_and_self (local.get $i) (i32.const 8))))
          (local.set $acc (i32.xor (local.get $acc) (call $hash_hoist (i32.const 64) (i32.const 32))))
          (local.set $i (i32.add (local.get $i) (i32.const 1)))
          (br $lp)))
        (i32.xor (local.get $acc) (call $head_tail_latch (local.get $n)))))"""
    wasm_w3 = encode(conf, tmp, "wave3_opts", wat_w3)
    wants_w3 = {n: int(run([cli, "run", str(wasm_w3), "run", f"i32:{n}"]).stdout.strip()[4:-1]) for n in (0, 1, 16, 40, 100)}
    counts_w3 = tmp / "wave3_opts.counts"
    so_cnt = tmp / "wave3_cnt.so"
    run([aot, str(wasm_w3), "--backend", "x64", "--cdylib", "--guard-pages", "--whole-program", "--count-blocks", str(counts_w3), "-o", str(so_cnt)])
    st_tr, got_tr = call_cdylib_i32(so_cnt, "run", 100)
    assert st_tr == 0 and got_tr == wants_w3[100], (st_tr, got_tr, wants_w3[100])
    so_pgo = tmp / "wave3_pgo.so"
    run([aot, str(wasm_w3), "--backend", "x64", "--cdylib", "--guard-pages", "--whole-program", "--block-counts", str(counts_w3), "--function-map", "-o", str(so_pgo)])
    for n, want in wants_w3.items():
        st, got = call_cdylib_i32(so_pgo, "run", n)
        assert st == 0 and got == want, (n, st, got, want)
    # Also test without PGO (generic whole-program & non-whole-program) to ensure soundness in all modes!
    so_nopgo = tmp / "wave3_nopgo.so"
    run([aot, str(wasm_w3), "--backend", "x64", "--cdylib", "--guard-pages", "-o", str(so_nopgo)])
    for n, want in wants_w3.items():
        st, got = call_cdylib_i32(so_nopgo, "run", n)
        assert st == 0 and got == want, ("nopgo", n, st, got, want)
    # Verify codegen invariants on non-inlined cdylib without whole-program inlining hiding the callees:
    so_code = tmp / "wave3_code.so"
    run([aot, str(wasm_w3), "--backend", "x64", "--cdylib", "--guard-pages", "--function-map", "-o", str(so_code)])
    if shutil.which("objdump"):
        mp = sorted((int(p[0], 16), int(p[1])) for line in Path(f"{so_code}.map").read_text().splitlines() for p in [line.split()] if len(p) == 2)
        f2a = {fid: addr for addr, fid in mp}
        uniq_a = sorted(set(a for a, _ in mp))
        def dis_fn(fid: int) -> str:
            a = f2a[fid]
            idx = uniq_a.index(a)
            stop = uniq_a[idx + 1] if idx + 1 < len(uniq_a) else a + 0x200
            return run(["objdump", "-d", f"--start-address={hex(a)}", f"--stop-address={hex(min(stop, a + 0x200))}", str(so_code)]).stdout
        # func 2 = $bare_xmm_5p: bare entry (no push %rbx at entry!)
        d_bare = [l for l in dis_fn(2).splitlines() if "\t" in l]
        assert d_bare and "push" not in d_bare[0], ("bare_xmm_5p should have bare entry", d_bare[:8])
        # func 3 = $region_epilogue: multi-block epilogue cloned + xor folded -> bare entry!
        d_reg = [l for l in dis_fn(3).splitlines() if "\t" in l]
        assert d_reg and "push" not in d_reg[0], ("region_epilogue should have bare entry", d_reg[:8])
        # func 4 = $addr_fold_cse: 0x5000 folded (no lea 0x5000 / add $0x5000) and CSE'd (at most 1 0x5000 load + 1 0x5004 load)
        d_addr = dis_fn(4)
        assert "0x5000(" in d_addr and "add    $0x5000" not in d_addr and "lea    0x5000(" not in d_addr, d_addr
        assert d_addr.count("0x5000(%r12") == 1, ("expected 0x5000 CSE to 1 load", d_addr)
        # func 7 = $hash_hoist: 64-bit imm hoisted to preheader (<= 1 movabs of 0x517cc1b727220a95)
        d_hash = dis_fn(7)
        assert d_hash.count("0x517cc1b727220a95") == 1, ("expected 64-bit imm hoisted to 1 movabs", d_hash)


def main() -> int:
    build_dir = ROOT / "build"
    if len(sys.argv) > 1:
        build_dir = Path(sys.argv[1])
    aot = str(build_dir / "wtime-aot")
    conf = str(build_dir / "wtime-conformance")
    cli = str(build_dir / "wtime-cli")
    wgoose = str(build_dir / "wtime-goose")
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        check_x64_wave3_opts(aot, conf, cli, tmp)
        check_x64_wave2_opts(aot, conf, cli, tmp)
        check_x64_hot_path_opts(aot, conf, cli, tmp)
        check_phi_swap_fwd(aot, conf, cli, tmp)
        check_hot_latch_spill_recovery(aot, conf, tmp)
        check_pr4_moves_flags_writes(aot, conf, tmp)
        check_r22_audit_regressions(aot, conf, cli, wgoose, tmp)
        check_dead_try_table(aot, conf, tmp)
        check_dead_vector_block(aot, conf, tmp)
        check_tail_call_in_try_table(aot, conf, tmp)
        check_cold_stub_vol_pinned(aot, conf, cli, tmp)
        check_cold_trap_inline_and_copy_prop(aot, conf, cli, tmp)
        check_crc32_avx2_and_leaf_traps(aot, conf, tmp)
        check_memory64_probe_and_r14(aot, conf, tmp)
        check_min_len_and_ror_peephole(aot, conf, tmp)
        check_copy_root_and_dom_cmp(aot, conf, cli, tmp)
        check_bb_only_self_assign(aot, conf, wgoose, tmp)
        check_ubound_sib_movzx_and_vpair(aot, conf, tmp)
        check_scalar_trunc(aot, conf, tmp)
        check_stdin_sizes(aot, conf, tmp)
        check_many_locals(aot, conf, tmp)
        check_sums_of_results(aot, conf, tmp)
        check_stack_params(aot, conf, tmp)
        check_inline_wide_multivalue(aot, conf, tmp)
        check_flags_of_joined_conditions(aot, conf, tmp)
        check_spill_into_operand(aot, conf, tmp)
        check_result_in_place(aot, conf, tmp)
        check_pure_worker_pool(aot, conf, tmp)
        check_pgo_fold_cmp_reuse_and_lea(aot, conf, tmp)
        check_symbolic_implication_and_u32_bounds(aot, conf, tmp)
        check_stack_param_no_store_and_leaf_wide(aot, conf, tmp)
        check_inc_nonzero_adc(aot, conf, tmp)
        check_split_bare_returns(aot, conf, tmp)
        check_hoist_loop_stack_param(aot, conf, tmp)
        check_vector_args(aot, conf, tmp)
        check_float_select(aot, conf, tmp)
        check_loop_pins(aot, conf, tmp)
        check_loop_live_ranges(aot, conf, tmp)
        check_half_vector_loads(aot, conf, tmp)
        check_single_target_table(aot, conf, tmp)
        check_import_entry(aot, conf, tmp)
        check_fallback_counts(aot, conf, tmp)
        check_entries_start_aligned(aot, conf, tmp)
        check_dropped_vector_width(aot, conf, wgoose, tmp)
        check_library_boundaries(aot, conf, tmp)
        check_library_results(aot, conf, tmp)
        check_known_branches(aot, conf, tmp)
        check_plain_heights(aot, conf, tmp)
        check_value_below_branch(aot, conf, tmp)
        check_index_of_one_way_table(aot, conf, tmp)
        check_kept_float(aot, conf, tmp)
        check_simd_constants(aot, conf, tmp)
        check_simd_trunc_sat(aot, conf, tmp)
        check_scalar_fp_and_sse2_fill(aot, conf, tmp)
        check_baseline_vreg(aot, conf, tmp)
        check_fused_if_locals(aot, conf, tmp)
        check_fused_bounds_checks(aot, conf, tmp)
        check_cold_call_args(aot, conf, tmp)
        check_tail_calls_and_views(aot, conf, tmp)
        check_stack_argument_constants(aot, conf, tmp)
        check_view_and_globals(aot, conf, tmp)
        check_waiting_writes(aot, conf, tmp)
        check_outside_call_registers(aot, conf, str(build_dir / "wtime-run"), tmp)
        check_aarch64_imports_and_far_branches(aot, conf, tmp)
        check_large_library_limit(aot, conf, tmp)
        check_named_calls(aot, conf, tmp)
        check_shared_lookups(aot, conf, tmp)
        check_global_snapshots(aot, conf, tmp)
        check_loop_carried_local(aot, conf, tmp)
        check_backward_copies(aot, conf, tmp)
        check_compact_initializers(aot, conf, tmp)
        check_byte_hash(aot, conf, cli, tmp)
        check_word_hash(aot, conf, cli, tmp)
        check_byte_filter_fused(aot, conf, cli, tmp)
        check_gemm_and_heap(aot, conf, cli, tmp)
        check_ecs_and_dce_and_compress(aot, conf, cli, tmp)
    print("x64 opt regressions passed (scalar_trunc, stdin sizes, many locals, stack params, vector args, crc32_avx2_leaf_traps, memory64_probe_r14, min_len_ror, copy_root_dom_cmp, bb_only_self_assign, ubound_sib_movzx_vpair, scalar_fp, sse2_fill, baseline_vreg, named calls, shared lookups, backward copies, compact initializers, switches, byte_hash, word_hash, fused_filter, gemm, heapsort, ecs, dce, compressed_elf)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
