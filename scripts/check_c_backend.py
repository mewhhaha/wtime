"""Replay main's C emitter fixtures and native callers through the public CLI."""
import argparse
import ctypes
import hashlib
import os
from pathlib import Path
import re
import shutil
import stat
import struct
import subprocess
import tempfile

from aot_library import between, check_protocol, source_library_probe


def fixtures(reference, tmp):
    directory = reference / "tools/wtime-aot/src"
    tests = (directory / "cgen/tests.rs").read_text()
    helpers = (directory / "x64/tests_unit/helpers.rs").read_text()
    pieces = [between(tests, "fn leb_u32(", "#[test]"), "mod shared {",
              helpers[:helpers.index("pub(crate) fn spectre_bulk_and_scrub_wasm")], "}", "fn main() {",
              'std::fs::write("semantics.wasm",sample_c_backend_wasm()).unwrap();',
              'std::fs::write("barriers.wasm",shared::spectre_mitigations_wasm()).unwrap();']
    drivers = {"driver": between(tests, 'r#"\n#include <stdio.h>', '"#,')[3:]}
    # Use the actual binaries and dlopen clients from the same reference
    # revision as the compiler. Each test has its own local variable names.
    cases = {
        "guard_pages": ("let build_mem_wasm", "let gen_off", {"guard0": "wasm0", "guard1": "wasm1"}),
        "host_range_direct": ("let mut wasm", "let generated", {"host_range_var": "wasm"}),
        "vector_v128": ("let mut wasm", "let generated", {"vec_inbounds": "wasm"}),
    }
    for case, (first, last, inputs) in cases.items():
        test = tests[tests.index("fn c_backend_" + case):].split("\n#[test]", 1)[0]
        pieces += ["{", between(test, first, last)]
        for name, variable in inputs.items():
            pieces.append(f'std::fs::write("{name}.wasm", {variable}).unwrap();')
        pieces.append("}")
        drivers[case] = between(test, 'r#"', '"#,')[3:]
    pieces.append("}")
    source = tmp / "builders.rs"
    source.write_text("\n".join(pieces))
    subprocess.run(["rustc", "--edition=2024", "-Adead_code", source, "-o", tmp / "builders"], check=True, timeout=60)
    subprocess.run([tmp / "builders"], cwd=tmp, check=True, timeout=30)

    # Keep the additional 64 round trips and two masks alongside the
    # unchanged upstream vector driver.
    extra = r"""
    for (uint64_t i = 0; i < 64; i++) {
        uint64_t val = (i * 0x0101010101010101ULL) ^ 0xdeadbeefULL;
        if (f_call(h, (const uint8_t *)"inbounds", 8, val, &res, &trap) != 0 || res != val) return 62;
    }
    if (f_call(h, (const uint8_t *)"oob", 3, 0, &res, &trap) != 1 || trap != 2) return 63;
    if (f_call(h, (const uint8_t *)"simd_ops", 8, 0x12345678ULL, &res, &trap) != 0 || res != 0x04080c11ULL) return 64;
    if (f_call(h, (const uint8_t *)"simd_ops", 8, 0ULL, &res, &trap) != 0 || res != 0ULL) return 65;
"""
    vector = drivers["vector_v128"]
    pos = vector.index("    f_drop(h);")
    drivers["vector_extra"] = vector[:pos] + extra + vector[pos:]
    for name, code in drivers.items():
        driver = tmp / (name + ".c")
        driver.write_text(code)
        subprocess.run(["cc", "-O1", "-o", tmp / name, driver, "-ldl", "-pthread"],
                       check=True, timeout=60)
    names = tmp / "names.wat"
    names.write_text(r'(module (func (export "\01a") (export "\017") (export "a??=b") (export "éf")))')
    subprocess.run(["wat2wasm", names, "-o", tmp / "names.wasm"], check=True, timeout=30)


def artifact(path):
    side = Path(str(path) + ".sha256")
    data = path.read_bytes()
    if stat.S_IMODE(path.stat().st_mode) != (0o444 if path.suffix == ".o" else 0o555):
        raise AssertionError(f"unexpected mode for {path}")
    if stat.S_IMODE(side.stat().st_mode) != 0o444:
        raise AssertionError(f"writable digest {side}")
    if len(data) <= 262144:
        if side.read_text().strip() != hashlib.sha256(data).hexdigest():
            raise AssertionError(f"wrong digest for {path}")
    elif not side.read_text().startswith("merkle256k:"):
        raise AssertionError(f"missing Merkle digest for {path}")
    return data


def check(compiler, tmp, goose):
    project = tmp / "generated"
    cache = tmp / "cache with spaces"
    common = ["--backend", "c", "--cdylib"]
    build = [compiler, "build", tmp / "semantics.wasm", *common, "--jobs", "2", "--cache", cache]
    subprocess.run([compiler, tmp / "semantics.wasm", *common, "-o", project], check=True, timeout=60)
    if not (project / "f10_st.h").is_file():
        raise AssertionError("missing outlined function state")
    library = Path(subprocess.check_output(build, text=True, timeout=120).strip())
    check_protocol(library)
    image = artifact(library)
    subprocess.run([tmp / "driver", library], check=True, timeout=60)
    objects = list((cache / "c-obj").glob("*.o"))
    if not objects:
        raise AssertionError("missing immutable object cache")
    for obj in objects:
        artifact(obj)
    mapped = tmp / "mapped.so"
    subprocess.run(["cc", "-O2", "-shared", "-fPIC", "-ffp-contract=off", "-DWT_LINEAR_MEMORY_NO_THP",
                    "-o", mapped, *sorted(project.glob("*.c")), "-lm", "-pthread"], check=True, timeout=120)
    subprocess.run([tmp / "driver", mapped, "check-mapping"], check=True, timeout=60)

    probe = subprocess.run(["cc", "-fcf-protection=return", "-Werror", "-x", "c", "-c",
                            "/dev/null", "-o", "/dev/null"], capture_output=True)
    if os.uname().machine == "x86_64" and probe.returncode == 0:
        notes = subprocess.check_output(["readelf", "-n", library], text=True, env=dict(os.environ, LC_ALL="C"))
        if "SHSTK" not in notes:
            raise AssertionError("missing SHSTK property")

    if goose:
        # Force an object cache lookup after invalidating the final artifact.
        old = artifact(objects[0])
        for damaged in (objects[0], library):
            damaged.unlink()
            damaged.write_bytes(b"corrupt")
        rebuilt = Path(subprocess.check_output(build, text=True, timeout=120).strip())
        if rebuilt != library or artifact(rebuilt) != image or artifact(objects[0]) != old:
            raise AssertionError("failed to restore a damaged object or library")

    for enabled in (False, True):
        flags = ["--spectre-mitigations"] if enabled else []
        out = tmp / f"barriers-{enabled}"
        subprocess.run([compiler, tmp / "barriers.wasm", *common, *flags, "-o", out], check=True, timeout=60)
        header = (out / "wtime_aot_rt.h").read_text()
        if header.startswith("#define WT_SPECTRE_MITIGATIONS 1\n") != enabled:
            raise AssertionError("wrong mitigation selection")
        if '#error "WT_SPECTRE_MITIGATIONS requires x86-64 or AArch64 hardware speculation barriers"' not in header:
            raise AssertionError("missing unsupported architecture diagnostic")
        if '#define WT_SPEC_BARRIER() __asm__ __volatile__("" ::: "memory")' in header:
            raise AssertionError("empty mitigation barrier")
        if enabled:
            hardened = subprocess.check_output([compiler, "build", tmp / "barriers.wasm", *common,
                                                *flags, "--cache", cache], text=True, timeout=120)
            artifact(Path(hardened.strip()))

    names = tmp / "names"
    subprocess.run([compiler, tmp / "names.wasm", *common, "-o", names], check=True, timeout=60)
    text = (names / "rt_exports.c").read_text()
    for escaped in [r'"\001a"', r'"\0017"', r'"a\?\?=b"', r'"\303\251f"']:
        if escaped not in text:
            raise AssertionError(f"missing C escape {escaped}")

    # Verify WT_MEM0_MIN_BYTES, --guard-pages, cache key isolation, and variable-step host_range.
    gp_off = tmp / "guard1-off"
    gp_on = tmp / "guard1-on"
    subprocess.run([compiler, tmp / "guard1.wasm", *common, "-o", gp_off], check=True, timeout=60)
    subprocess.run([compiler, tmp / "guard1.wasm", *common, "--guard-pages", "-o", gp_on], check=True, timeout=60)
    h_off = (gp_off / "wtime_aot_rt.h").read_text()
    h_on = (gp_on / "wtime_aot_rt.h").read_text()
    if "#define WT_MEM0_MIN_BYTES 65536ULL\n" not in h_off or "#define WT_GUARD_PAGES 1\n" in h_off:
        raise AssertionError("unexpected default guard header")
    if "#define WT_MEM0_MIN_BYTES 65536ULL\n" not in h_on or "#define WT_GUARD_PAGES 1\n" not in h_on:
        raise AssertionError("missing WT_GUARD_PAGES / WT_MEM0_MIN_BYTES in guard header")

    hr_src_dir = tmp / "hr-src"
    subprocess.run([compiler, tmp / "host_range_var.wasm", *common, "--guard-pages", "-o", hr_src_dir], check=True, timeout=60)
    hr_c = "".join(p.read_text() for p in sorted(hr_src_dir.glob("*.c")))
    if "+24ULL<=n1" not in hr_c and "+ 24ULL <= wt_ro_len_1" not in hr_c:
        raise AssertionError("missing direct-limit +24 host_ro range guard in generated C")

    if goose:
        # Only count direct reads from the view. A memcpy in the checked
        # fallback is insufficient and temporary slot numbers can change.
        for kind, width in (("sv", 16), ("su", 8)):
            if not re.search(rf"p=m1\+[^;]+;\s*memcpy\(&{kind}\d+,p,{width}\);", hr_c):
                raise AssertionError(f"missing direct {width}-byte host view load")
    elif not all(op in hr_c for op in ("memcpy(&wt_span_v128, wt_ro_ptr_1", "memcpy(&tm64, wt_ro_ptr_1")):
        raise AssertionError("missing direct vector or scalar host view load")

    g1_def = Path(subprocess.check_output([compiler, "build", tmp / "guard1.wasm", *common, "--cache", cache], text=True, timeout=120).strip())
    g1_gp = Path(subprocess.check_output([compiler, "build", tmp / "guard1.wasm", *common, "--guard-pages", "--cache", cache], text=True, timeout=120).strip())
    if g1_def == g1_gp or artifact(g1_def) == artifact(g1_gp):
        raise AssertionError("C --guard-pages must produce a distinct cached artifact")
    g0_gp = Path(subprocess.check_output([compiler, "build", tmp / "guard0.wasm", *common, "--guard-pages", "--cache", cache], text=True, timeout=120).strip())
    hr_gp = Path(subprocess.check_output([compiler, "build", tmp / "host_range_var.wasm", *common, "--guard-pages", "--cache", cache], text=True, timeout=120).strip())
    artifact(g0_gp)
    artifact(hr_gp)

    subprocess.run([tmp / "guard_pages", g1_gp, g0_gp], check=True, timeout=60)
    subprocess.run([tmp / "host_range_direct", hr_gp], check=True, timeout=60)

    for mode, flags in (("default", []), ("guard", ["--guard-pages"]), ("hardened", ["--spectre-mitigations"])):
        vi_src_dir = tmp / f"vi-{mode}"
        wasm = tmp / "vec_inbounds.wasm"
        subprocess.run([compiler, wasm, *common, *flags, "-o", vi_src_dir], check=True, timeout=60)
        vi_c = "".join(p.read_text() for p in sorted(vi_src_dir.glob("*.c")))
        prefix = "WT_M0_" if goose else "WT_"
        if any(prefix + op + "_INBOUNDS(" not in vi_c for op in ("L", "S")):
            raise AssertionError(f"missing static mem0 INBOUNDS macros in {mode} generated C")
        header = (vi_src_dir / "wtime_aot_rt.h").read_text()
        if mode == "hardened":
            if not header.startswith("#define WT_SPECTRE_MITIGATIONS 1\n") or "#define WT_GUARD_PAGES 1\n" in header:
                raise AssertionError("wrong hardened vector build policy")
            if goose and vi_c.count("WT_SPEC_BARRIER();") < vi_c.count("_INBOUNDS("):
                raise AssertionError("missing barriers on hardened memory accesses")
        if "vector_size(16)" not in header:
            raise AssertionError("missing vector wt_v128 typedef in wtime_aot_rt.h")
        lib = Path(subprocess.check_output([compiler, "build", wasm, *common, *flags, "--cache", cache],
                                           text=True, timeout=120).strip())
        artifact(lib)
        for driver in ("vector_v128", "vector_extra"):
            subprocess.run([tmp / driver, lib], check=True, timeout=60)
    print(f"{compiler} passed four original C drivers, outlining, names, cache, guard-pages, host_range, static-inbounds, vector-v128 and header checks", flush=True)


def check_workers(compiler, tmp):
    # Keep the first compiler wave at a barrier until all its peers start.
    # This tests the job limit without inferring parallelism from build times.
    wrapper = tmp / "cc"
    wrapper.write_text("""#!/usr/bin/env python3
import fcntl
import os
from pathlib import Path
import subprocess
import sys
import time

real = os.environ["REAL_CC"]
work = Path(os.environ["EVENTS"])
if "-shared" in sys.argv:
    if os.environ.get("FAIL_LINK") == "timeout":
        (work.parent / "linking").touch()
        time.sleep(60)
    if os.environ.get("FAIL_LINK") == "error":
        sys.exit(12)
if "-c" in sys.argv and any(arg.endswith(".i") for arg in sys.argv):
    marker = work / str(os.getpid())
    limit = int(os.environ["LANES"])
    ready = work.parent / "ready"
    with (work.parent / "lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        marker.touch()
        active = len(list(work.iterdir()))
        if active > limit:
            sys.exit(14)
        if active == limit:
            ready.touch()
    deadline = time.monotonic() + 10
    while not ready.exists():
        if time.monotonic() >= deadline:
            sys.exit(13)
        time.sleep(0.01)
    result = subprocess.run([real, *sys.argv[1:]])
    marker.unlink()
    sys.exit(result.returncode)
os.execv(real, [real, *sys.argv[1:]])
""")
    wrapper.chmod(0o755)
    for jobs in (1, 2, 3):
        root = tmp / f"workers-{jobs}"
        events = root / "events"
        events.mkdir(parents=True)
        cache = root / "cache"
        env = dict(os.environ, PATH=f"{tmp}:{os.environ['PATH']}", REAL_CC=shutil.which("cc"),
                   EVENTS=str(events), LANES=str(jobs))
        cmd = [compiler, "build", tmp / "barriers.wasm", "--backend", "c", "--cdylib",
               "--jobs", str(jobs), "--cache", cache]
        result = subprocess.run(cmd, env=dict(env, FAIL_LINK="error"), capture_output=True, timeout=60)
        assert result.returncode == 12 and not result.stdout, result
        assert (root / "ready").exists()
        assert not list(cache.rglob("*.o")) and not list(cache.rglob("*.stage-*"))
        assert not list(cache.rglob("library.so"))
        if jobs == 2:
            stalled = subprocess.run([*cmd, "--time-limit", "10"], env=dict(env, FAIL_LINK="timeout"),
                                     capture_output=True, timeout=30)
            assert (root / "linking").exists() and stalled.returncode == 1, stalled
            assert not stalled.stdout and b"exceeded its time limit of 10s" in stalled.stderr, stalled
            assert not list(cache.rglob("*.o")) and not list(cache.rglob("*.stage-*"))
            assert not list(cache.rglob("library.so"))
            lib = Path(subprocess.check_output(cmd, env=env, text=True, timeout=90).strip())
            artifact(lib)
            assert len(list(cache.rglob("*.o"))) == 3
    print("C workers honored jobs 1/2/3 and discarded private objects after link failures and cancellation")


def compile_numeric(compiler, tmp, stem, source):
    src = tmp / (stem + ".wat")
    wasm = tmp / (stem + ".wasm")
    src.write_text(source)
    subprocess.run(["wat2wasm", src, "-o", wasm], check=True)
    lib = subprocess.check_output([compiler, "build", wasm, "--backend", "c", "--cdylib",
                                   "--cache", tmp / "numeric-cache"], text=True, timeout=120).strip()
    api = ctypes.CDLL(lib)
    ptr, byte, word = ctypes.c_void_p, ctypes.c_uint8, ctypes.c_uint64
    api.wtime_aot_new.argtypes = [ptr, ptr, word, ctypes.POINTER(byte)]
    api.wtime_aot_new.restype = ptr
    api.wtime_aot_call_export.argtypes = [ptr, ctypes.c_char_p, ctypes.c_size_t, word,
                                          ctypes.POINTER(word), ctypes.POINTER(byte)]
    api.wtime_aot_drop.argtypes = [ptr]
    api.wtime_aot_drop.restype = None
    return api


def call_export(api, ctx, name, value):
    answer, trap = ctypes.c_uint64(), ctypes.c_uint8()
    status = api.wtime_aot_call_export(ctx, name, len(name), value,
                                       ctypes.byref(answer), ctypes.byref(trap))
    return status, trap.value if status else answer.value


def check_large_units(compiler, tmp):
    # Keep a large body between two small callees. Calls prevent the
    # straight-line outliner from moving the body into helper files.
    steps = 13000
    source = """(module
      (func $inc (param i32) (result i32) local.get 0 i32.const 1 i32.add)
      (func $large (param i32) (result i32) local.get 0 if nop end local.get 0 STEPS)
      (func (export "invoke") (param i32) (result i32) local.get 0 call $large call $inc))
    """.replace("STEPS", "call $inc " * steps)
    api = compile_numeric(compiler, tmp, "large", source)
    trap = ctypes.c_uint8()
    ctx = api.wtime_aot_new(None, None, 0, ctypes.byref(trap))
    assert ctx and not trap.value
    try:
        assert call_export(api, ctx, b"invoke", 7) == (0, 7 + steps + 1)
    finally:
        api.wtime_aot_drop(ctx)
    cache = tmp / "numeric-cache"
    objects = list((cache / "c-obj").glob("*.o"))
    assert len(objects) >= 4
    for obj in objects:
        artifact(obj)
    library = Path(api._name)
    original = artifact(library)
    library.unlink()
    again = subprocess.check_output([compiler, "build", tmp / "large.wasm", "--backend", "c",
                                     "--cdylib", "--jobs", "1", "--cache", cache], text=True, timeout=120)
    assert artifact(Path(again.strip())) == original
    # Editing the preceding callee must leave the large function's
    # internal branch labels (and its object cache key) unchanged.
    changed = source.replace("i32.const 1 i32.add", "nop i32.const 2 i32.add")
    revised = compile_numeric(compiler, tmp, "changed", changed)
    ctx = revised.wtime_aot_new(None, None, 0, ctypes.byref(trap))
    assert ctx and not trap.value
    try:
        assert call_export(revised, ctx, b"invoke", 7) == (0, 7 + 2 * (steps + 1))
    finally:
        revised.wtime_aot_drop(ctx)
    assert len(set((cache / "c-obj").glob("*.o")) - set(objects)) == 1
    print("Large C function linked across units, executed and reused after a callee edit")


def check_tables(compiler, tmp):
    """Fixed externrefs and a separate, immutable indirect-call table."""
    source = """(module
      (type $t (func (param i64) (result i64)))
      (memory 1)
      (table $ref 2 2 externref)
      (table $fun 3 3 funcref)
      (table $ref2 1 1 externref)
      (table $empty 0 0 externref)
      (table $fun2 1 1 funcref)
      (func $f (type $t) local.get 0 i64.const 10 i64.add)
      (func $wrong (param i64) (result i32) i32.const 5)
      (elem (table $fun) (i32.const 1) func $f $wrong)
      (elem (table $fun2) (i32.const 0) func $f)
      (func (export "second") (param i32) (result i64)
        i64.const 29 local.get 0 call_indirect $fun2 (type $t))
      (func (export "empty") (param i32) (result externref)
        local.get 0 table.get $empty)
      (func (export "put") (param externref)
        i32.const 0 local.get 0 table.set $ref)
      (func (export "copy") (param i32)
        i32.const 0 local.get 0 table.get $ref table.set $ref2)
      (func (export "get") (param i32) (result externref)
        local.get 0 table.get $ref2)
      (func (export "clear") (param i32)
        local.get 0 ref.null extern table.set $ref2)
      (func (export "indirect") (param i32) (result i64)
        i64.const 17 local.get 0 call_indirect $fun (type $t))
      (func (export "outlined") (param i32) (result i64)
        PAD
        i32.const 0 i32.const 0 table.get $ref table.set $ref2
        i64.const 17 local.get 0 call_indirect $fun (type $t)))"""
    api = compile_numeric(compiler, tmp, "tables", source.replace("PAD", "i32.const 0 drop " * 1500))
    token = 0xfedcba9876543210

    def call(ctx, name, value, expected=0, trap_code=0):
        status, actual = call_export(api, ctx, name, value)
        if (status, actual) != (int(bool(trap_code)), trap_code or expected):
            raise AssertionError((name, value, status, actual, expected, trap_code))

    first = api.wtime_aot_new(None, None, 65536, None)
    other = api.wtime_aot_new(None, None, 65536, None)
    if not first or not other:
        raise RuntimeError("C table module failed to instantiate")
    try:
        call(first, b"empty", 0, trap_code=3)
        call(first, b"second", 0, 39)
        call(first, b"second", 1, trap_code=3)
        call(first, b"put", token)
        call(first, b"get", 0)
        call(first, b"copy", 0)
        call(first, b"get", 0, token)
        call(other, b"copy", 0)
        call(other, b"get", 0)
        call(first, b"copy", 2, trap_code=3)
        call(first, b"clear", 1, trap_code=3)
        call(first, b"get", 0, token)
        for name in (b"indirect", b"outlined"):
            call(first, b"clear", 0)
            call(first, b"get", 0)
            call(first, name, 0, trap_code=4)
            call(first, name, 2, trap_code=4)
            call(first, name, 3, trap_code=3)
            call(first, name, 1, 27)
        call(first, b"get", 0, token)
    finally:
        api.wtime_aot_drop(first)
        api.wtime_aot_drop(other)
    print("C externref isolation, indirect calls and post-trap table values passed")


def scalar_floats(compiler, tmp):
    """Use raw bits across ABI 8, including after a trapping conversion."""
    funcs = []
    calls = []
    for bits, fmt in ((32, "<f"), (64, "<d")):
        values = [float("nan"), -float("inf"), float("inf"), -0.0, 0.0,
                  -1.0, -0.5, 0.5, 1.5, 2.5, -2.5, -2147483648.75]
        for n in (31, 32, 63, 64):
            for sign in (-1, 1):
                edge = float(sign * (1 << n))
                step = 2.0 ** (n - (23 if bits == 32 else 52))
                values.extend((edge - step, edge, edge + step))
        inputs = sorted({int.from_bytes(struct.pack(fmt, v), "little") for v in values})
        read = "local.get 0 " + ("i32.wrap_i64 " if bits == 32 else "") + f"f{bits}.reinterpret_i{bits}"

        def add(op, expr, width, large=False):
            name = op + ("_large" if large else "")
            pad = "i32.const 0 drop " * 1500 if large else ""
            extend = "i64.extend_i32_u" if width == 32 else ""
            funcs.append(f'(func (export "{name}") (param i64) (result i64) {pad}{read} {expr} {extend})')
            calls.extend((name.encode(), v) for v in inputs)

        for out in (32, 64):
            for sign in ("s", "u"):
                for kind in ("trunc", "trunc_sat"):
                    op = f"i{out}.{kind}_f{bits}_{sign}"
                    add(op, op, out)
                    if bits == 64 and out == 32 and sign == "s":
                        add(op, op, out, large=True)
        for action in ("abs", "neg", "ceil", "floor", "trunc", "nearest", "sqrt", "min", "max", "copysign"):
            op = f"f{bits}.{action}"
            rhs = f"f{bits}.const -0 " if action in ("min", "max", "copysign") else ""
            add(op, f"{rhs}{op} i{bits}.reinterpret_f{bits}", bits)
    api = compile_numeric(compiler, tmp, "scalar", "(module (memory 1) " + "\n".join(funcs) + ")")
    ctx = api.wtime_aot_new(None, None, 65536, None)
    if not ctx:
        raise RuntimeError("C scalar module failed to instantiate")
    results = {}
    try:
        for name, value in calls:
            status, result = call_export(api, ctx, name, value)
            if status and (status != 1 or result not in (6, 7)):
                raise AssertionError((name, value, status, result))
            results[name, value] = (status, result)
    finally:
        api.wtime_aot_drop(ctx)
    return results


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("--oracle", type=Path, required=True)
    parser.add_argument("--aot", type=Path, required=True)
    args = parser.parse_args()
    for compiler in (args.oracle, args.aot):
        with tempfile.TemporaryDirectory() as work:
            tmp = Path(work)
            check_tables(compiler.resolve(), tmp)
            numeric = scalar_floats(compiler.resolve(), tmp)
            if compiler == args.oracle:
                expected = numeric
            else:
                for key, result in numeric.items():
                    if result != expected[key]:
                        raise AssertionError((key, result, expected[key]))
                print(f"C scalar floats matched {len(numeric)} results and traps")
            fixtures(args.reference, tmp)
            check(compiler.resolve(), tmp, compiler == args.aot)
            source_library_probe(tmp, compiler.resolve(), "c", args.reference.resolve(), compiler == args.aot)
            if compiler == args.aot:
                check_workers(compiler.resolve(), tmp)
                with tempfile.TemporaryDirectory() as work:
                    check_large_units(compiler.resolve(), Path(work))


if __name__ == "__main__":
    main()
