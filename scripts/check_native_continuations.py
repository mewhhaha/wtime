"""Run locked stack-switching scripts through both compilers on both x64 Stores."""
import argparse
from collections import Counter
import ctypes as c
from hashlib import sha256
import json
from pathlib import Path
import re
import struct
import subprocess
import tempfile

from test import build_linux_test
from check_native_descriptors import encode_script
from check_native_scalars import ROOT, bindings, build_store_client, message, serialize


def encode(cache, tmp, conf):
    lock = json.loads((ROOT / "docs/architecture/corpus-lock.json").read_text())
    counts = Counter()
    cases = {}
    for entry in lock["files"]:
        if not entry["path"].startswith("stack-switching/test/core/stack-switching/"):
            continue
        path = cache / entry["path"]
        data = path.read_bytes()
        assert sha256(data).hexdigest() == entry["sha256"]
        # Remove the one inline function index comment before splitting forms.
        cases[path.stem] = encode_script(path, data.replace(b"(;2;)", b"     "), tmp, conf, counts)
    assert len(cases) == 4 and counts == Counter(module=47, assert_invalid=65, register=3,
        assert_return=26, assert_exception=5, assert_suspension=5, assert_trap=11), counts
    fixture = tmp / "spectest.wast"
    fixture.write_text('(module (func (export "print_i32") (param i32)) (func (export "print_i64") (param i64)))')
    spec = encode_script(fixture, fixture.read_bytes(), tmp, conf, counts)
    # Reserve a separate Store for each independent group. The scheduler,
    # generator and their clients share tags, a mutable global and a table.
    # Reserving that table's maximum capacity for every unrelated instance
    # would exceed the Goose client's data region.
    fixture = spec + [(0, "register", '(register "spectest")', None)]
    script = cases.pop("cont")
    for lo, hi in [(0, 358), (358, 644), (644, 860), (860, 1003), (1003, 10000)]:
        group = [item for item in script if lo <= item[0] < hi]
        if any('import "spectest"' in form for _, _, form, _ in group):
            group = fixture + group
        cases[f"cont-{lo}"] = group
    return cases


def original_examples(root, tmp, conf):
    # Replay calls from the original Rust tests. Pool metrics, host API
    # assertions and async behavior are outside this synchronous comparison.
    source = (root / "tools/wtime-aot/host/tests/stack_switching.rs").read_text()
    examples = {
        "cont_new_resume_scalar_multivalue_and_v128": """
(assert_return (invoke "run_scalar" (i32.const 5) (i64.const 42)) (i64.const 425))
(assert_return (invoke "run_multi" (i32.const 9) (f64.const 1.25)) (i32.const 16) (i64.const 900) (f64.const 3.75))
(assert_return (invoke "run_v128" (i32.const 10) (i32.const 4)) (i32.const 14) (i32.const 14) (i32.const 14) (i32.const 14) (i32.const 12))
""",
        "coroutine_generator_multiple_yields_and_replies": """
(assert_return (invoke "drive" (i32.const 10)) (i32.const 605))
(assert_return (invoke "drive" (i32.const 0)) (i32.const 0))
""",
        "nested_resume_bubbling_inner_and_outer_tags": """
(assert_return (invoke "run") (i32.const 1180))
""",
        "resume_throw_and_resume_throw_ref_caught_uncaught_and_unstarted": """
(assert_return (invoke "throw_caught" (i32.const 42)) (i32.const 1042))
(assert_return (invoke "throw_ref_caught" (i32.const 88)) (i32.const 1088))
(assert_return (invoke "throw_uncaught_caught_by_resumer" (i32.const 73)) (i32.const 5073))
(assert_exception (invoke "throw_escapes_to_host" (i32.const 19)))
(assert_return (invoke "throw_unstarted" (i32.const 55)) (i32.const 55))
(assert_trap (invoke "throw_ref_null") "null reference")
""",
        "switch_ping_pong_cooperative_continuations": """
(assert_return (invoke "run" (i32.const 0)) (i32.const 501))
""",
        "linearity_and_null_and_unhandled_traps": """
(assert_trap (invoke "resume_twice") "continuation already consumed")
(assert_trap (invoke "cont_new_null") "null reference")
(assert_trap (invoke "cont_bind_null") "null reference")
(assert_trap (invoke "cont_bind_consumed") "continuation already consumed")
(assert_trap (invoke "resume_null") "null reference")
(assert_suspension (invoke "unhandled_suspend_top"))
(assert_suspension (invoke "unhandled_suspend_in_resume"))
""",
        "suspend_skips_switch_prompt_switch_bubbles_and_switch_traps": """
(assert_return (invoke "suspend_skips_switch") (i32.const 77))
(assert_return (invoke "switch_bubbles" (i32.const 5)) (i32.const 130))
(assert_trap (invoke "switch_null") "null reference")
(assert_trap (invoke "switch_consumed") "continuation already consumed")
(assert_suspension (invoke "switch_unhandled"))
""",
        "cont_inline_buf_overflow_large_signature_and_many_handlers": """
(assert_return (invoke "run_big") (i64.const 363))
""",
        "cont_stack_size_high_frequency_yield_loop_reuses_compact_pooled_stack": """
(assert_return (invoke "drive" (i32.const 1000)) (i32.const 500500))
(assert_return (invoke "drive" (i32.const 1000)) (i32.const 500500))
""",
    }
    counts = Counter()
    cases = {}
    for name, calls in examples.items():
        test = source.split(f"fn {name}() {{", 1)[1].split("#[test]", 1)[0]
        wat, = re.findall(r'r#"(.*?)"#', test, re.S)
        cases["original-" + name] = encode_script(tmp / f"{name}.wast", (wat + calls).encode(), tmp, conf, counts)
    assert counts == Counter(module=9, assert_return=16, assert_trap=8, assert_suspension=3, assert_exception=1), counts
    return cases


def compile_images(libpath, scripts):
    lib = bindings(libpath)
    err = c.c_void_p()
    engine = lib.wtime_engine_new(None, c.byref(err))
    assert engine, message(lib, err)
    counts = Counter()
    try:
        for script in scripts.values():
            for line, op, form, file in script:
                if not file:
                    continue
                raw = file.read_bytes()
                mod = lib.wtime_module_new(engine, raw, len(raw), c.byref(err))
                try:
                    if op == "assert_invalid":
                        assert not mod and message(lib, err), file.name
                    else:
                        assert mod, (file.name, message(lib, err))
                        file.with_suffix(".cwasm").write_bytes(serialize(lib, mod))
                    counts[op] += 1
                finally:
                    lib.wtime_module_delete(mod)
    finally:
        lib.wtime_engine_delete(engine)
    assert counts == Counter(module=59, assert_invalid=65)
    print(f"{libpath}: 47 locked modules, one provider and nine original examples compiled, 65 invalid binaries rejected")


def values(text):
    result = []
    for kind, value in re.findall(r"\((i32\.const|i64\.const|f64\.const|ref\.extern) ([^() ]+)\)", text):
        if kind == "ref.extern":
            result.append(f"externref:{value}")
        elif kind == "f64.const":
            result.append(f"f64:{int.from_bytes(struct.pack('<d', float(value)), 'little')}")
        else:
            width = int(kind[1:3])
            result.append(f"i{width}:{int(value, 0) % (1 << width)}")
    return result


def plan(script, original):
    commands, expected = [], []
    for line, op, form, file in script:
        if op == "assert_invalid":
            continue
        if file:
            command = "instantiate\t" + str(file.with_suffix(".cwasm"))
            want = "ok"
        elif op == "register":
            commands.append("register\t" + form.split('"')[1])
            continue
        else:
            form = " ".join(form.split())
            match = re.fullmatch(r'\(assert_\w+ \(invoke "([^"]+)"((?: \([^()]*\))*)\)(.*)\)', form)
            assert match, form
            name, args, suffix = match.groups()
            result = values(suffix)
            # The original Rust trap cases all call functions with one
            # result. The locked traps exercise zero-result exports.
            arity = 1 if original and op != "assert_return" else len(result)
            command = "\t".join(["invoke", name, str(arity), *values(args)])
            if op == "assert_return":
                want = " ".join(["ok", *result])
            elif op == "assert_exception":
                want = "trap uncaught wasm exception"
            elif op == "assert_suspension":
                # The synchronous Store reports an unhandled prompt as a
                # trap. It has no resumable outcome in this calling mode.
                want = "trap unhandled exception"
            else:
                assert op == "assert_trap"
                reason = json.loads(suffix)
                if reason in ("null continuation reference", "null function reference"):
                    reason = "null reference"
                want = "trap " + reason
        commands.append(command)
        expected.append((line, op, want))
    return commands, expected


def replay(client, cases):
    counts = Counter()
    failures = []
    goose = client.suffix == '.elf'
    for name, script in cases.items():
        commands, expected = plan(script, name.startswith("original-"))
        if goose:
            commands = [c.replace("invoke", "inspect", 1) if "externref:" in c else c for c in commands]
            args, data = [client, "--allow-files", client.parent, "--", "--allow-precompiled", *commands], None
        else:
            args, data = [client], "\n".join(commands) + "\n"
        p = subprocess.run(args, input=data, timeout=30, capture_output=True, text=True)
        results = p.stdout.splitlines()
        if p.returncode or len(results) != len(expected):
            failures.append((name, p.returncode, len(results), len(expected), p.stderr[:300],
                             expected[len(results):len(results)+1]))
        for actual, (line, op, want) in zip(results, expected):
            if op == "assert_exception" and re.fullmatch(r"trap uncaught wasm exception \(0x[1-9a-f][0-9a-f]*\)", actual):
                actual = "trap uncaught wasm exception"
            if actual != want:
                failures.append((name, line, want, actual))
            else:
                counts[op] += 1
    assert not failures, (counts, failures[:12])
    assert counts == Counter(module=59, assert_return=42, assert_trap=19, assert_exception=6, assert_suspension=8)
    print(f"{'Goose' if goose else 'Rust'} Store passed {dict(counts)}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rust-store", type=Path, required=True)
    parser.add_argument("--cache", type=Path, default=ROOT / ".cache")
    parser.add_argument("--conformance", type=Path, default=ROOT / "build/wtime-conformance")
    parser.add_argument("--library", type=Path, default=ROOT / "build/libwtime_c_api.so")
    parser.add_argument("--goosew", default="goosew")
    parser.add_argument("--wtime-aot", required=True)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as work:
        tmp = Path(work)
        rust = build_store_client(args.rust_store, tmp, "simd")
        goose = build_linux_test(tmp, "memory_links", args.goosew, args.wtime_aot)
        cases = encode(args.cache, tmp, args.conformance)
        cases.update(original_examples(args.rust_store, tmp, args.conformance))
        for lib in (args.rust_store / "tools/wtime-c-api/target/debug/libwtime_c_api.so", args.library):
            compile_images(lib, cases)
            replay(rust, cases)
            replay(goose, cases)
