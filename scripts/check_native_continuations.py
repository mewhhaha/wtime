"""Run locked stack-switching scripts through both compilers on the Rust x64 Store."""
import argparse
from collections import Counter
import ctypes as c
from hashlib import sha256
import json
from pathlib import Path
import re
import subprocess
import tempfile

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
    cases["cont"] = spec + [(0, "register", '(register "spectest")', None)] + cases["cont"]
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
    assert counts == Counter(module=48, assert_invalid=65)
    print(f"{libpath}: 47 modules and one fixture compiled, 65 invalid binaries rejected")


def values(text):
    result = []
    for kind, value in re.findall(r"\((i32\.const|i64\.const|ref\.extern) ([^() ]+)\)", text):
        if kind == "ref.extern":
            result.append(f"externref:{value}")
        else:
            width = int(kind[1:3])
            result.append(f"i{width}:{int(value, 0) % (1 << width)}")
    return result


def plan(script):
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
            command = "\t".join(["invoke", name, str(len(result)), *values(args)])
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
    for name, script in cases.items():
        commands, expected = plan(script)
        p = subprocess.run([client], input="\n".join(commands)+"\n", timeout=30, capture_output=True, text=True)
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
    assert counts == Counter(module=48, assert_return=26, assert_trap=11, assert_exception=5, assert_suspension=5)
    print(f"Rust Store passed {dict(counts)}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rust-store", type=Path, required=True)
    parser.add_argument("--cache", type=Path, default=ROOT / ".cache")
    parser.add_argument("--conformance", type=Path, default=ROOT / "build/wtime-conformance")
    parser.add_argument("--library", type=Path, default=ROOT / "build/libwtime_c_api.so")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as work:
        tmp = Path(work)
        rust = build_store_client(args.rust_store, tmp, "simd")
        cases = encode(args.cache, tmp, args.conformance)
        for lib in (args.rust_store / "tools/wtime-c-api/target/debug/libwtime_c_api.so", args.library):
            compile_images(lib, cases)
            replay(rust, cases)
