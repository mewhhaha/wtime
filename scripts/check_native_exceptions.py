"""Cross-check locked exception scripts with both Linux x64 Store compilers and hosts."""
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

from check_native_descriptors import encode_script
from check_native_scalars import ROOT, Val, bindings, build_store_client, message, serialize
from test import build_linux_test


def encode(cache, tmp, conf):
    lock = json.loads((ROOT / "docs/architecture/corpus-lock.json").read_text())
    counts = Counter()
    cases = {}
    for entry in lock["files"]:
        if not entry["path"].startswith("spec/test/core/exceptions/"):
            continue
        path = cache / entry["path"]
        data = path.read_bytes()
        assert sha256(data).hexdigest() == entry["sha256"]
        cases[path.stem] = encode_script(path, data, tmp, conf, counts)
    assert len(cases) == 4 and counts == Counter(module=12, register=3, assert_return=50,
        assert_exception=18, assert_trap=2, assert_invalid=16, assert_malformed=2,
        text=2, assert_unlinkable=2), counts
    print("Four locked exception scripts. Two text cases handled by the conformance runner.")
    fixture = ROOT / "tests/fixtures/c-api/exception-lifetime.wast"
    counts = Counter()
    cases[fixture.stem] = encode_script(fixture, fixture.read_bytes(), tmp, conf, counts)
    assert counts == Counter(module=1, assert_return=4, assert_trap=1)
    return cases


def compile_images(libpath, cases, directory):
    directory.mkdir()
    lib = bindings(libpath)
    err = c.c_void_p()
    engine = lib.wtime_engine_new(None, c.byref(err))
    assert engine, message(lib, err)
    counts = Counter()
    try:
        for script in cases.values():
            for line, op, form, file in script:
                if not file:
                    continue
                data = file.read_bytes()
                mod = lib.wtime_module_new(engine, data, len(data), c.byref(err))
                try:
                    # The default native engines also enable stack switching,
                    # which permits tags with results. Check both cases as
                    # explicit compatibility differences from Core.
                    if file.name in {"tag-18.wasm", "tag-22.wasm"}:
                        assert op == "assert_invalid" and mod, file.name
                        counts["compatibility"] += 1
                        continue
                    if op == "assert_invalid":
                        assert not mod and message(lib, err), file.name
                        counts["rejected"] += 1
                        continue
                    assert mod, (file.name, message(lib, err))
                    (directory / file.with_suffix(".cwasm").name).write_bytes(serialize(lib, mod))
                    counts["compiled"] += 1
                finally:
                    lib.wtime_module_delete(mod)
    finally:
        lib.wtime_engine_delete(engine)
    assert counts == Counter(compiled=15, rejected=14, compatibility=2), counts
    print(f"{libpath}: 14 locked inputs and one fixture compiled, 14 rejected, 2 result tags accepted with stack switching")


def values(text):
    if text == " (ref.func)":
        return ["funcref:nonnull"]
    result = []
    while text:
        m = re.match(r" \(([if](?:32|64))\.const ([^() ]+)\)", text)
        assert m, text
        kind, value = m.groups()
        if kind.startswith("i"):
            bits = int(value) % (1 << int(kind[1:]))
        else:
            packed = struct.pack("<f" if kind == "f32" else "<d", float(value))
            bits = int.from_bytes(packed, "little")
        result.append(f"{kind}:{bits}")
        text = text[m.end():]
    return result


def invocation(module, form, goose):
    m = re.fullmatch(r'\(assert_(return|trap|exception) \(invoke "([^"]+)"((?: \([^()]*\))*)\)(.*)\)', form)
    assert m, form
    assertion, name, args, result = m.groups()
    decl = next(line for line in module.splitlines() if f'(export "{name}")' in line)
    n = int("(result " in decl.split("(block", 1)[0])
    command = "inspect" if goose and result == " (ref.func)" else "invoke"
    line = "\t".join([command, name, str(n), *values(args)])
    if assertion == "exception":
        return line, "trap uncaught wasm exception"
    if assertion == "trap":
        reason = json.loads(result)
        if reason == "null exception reference":
            reason = "indirect call type mismatch"
        return line, "trap " + reason
    results = values(result)
    assert n == len(results), (form, decl)
    return line, " ".join(["ok", *results])


def replay(tmp, client, cases):
    goose = client.suffix == ".elf"
    host = "Goose" if goose else "Rust"
    counts = Counter()
    failures = []
    for name, script in cases.items():
        commands, expected = [], []
        for line, op, form, file in script:
            if op == "assert_invalid":
                continue
            if file:
                command = "instantiate\t" + str(tmp / file.with_suffix(".cwasm").name)
                if op == "assert_unlinkable":
                    assert '(import "M" "tag")' in form
                    want = "error incompatible tag import `M`::`tag`"
                else:
                    assert op == "module"
                    module, want = form, "ok"
            elif op == "register":
                commands.append("register\t" + json.loads(form[len("(register "):-1]))
                continue
            else:
                command, want = invocation(module, form, goose)
            commands.append(command)
            expected.append((line, op, want))
        if goose:
            args, data = [client, "--allow-files", tmp, "--", "--allow-precompiled", *commands], None
        else:
            args, data = [client], "\n".join(commands) + "\n"
        p = subprocess.run(args, input=data, timeout=30, capture_output=True, text=True)
        results = p.stdout.splitlines()
        if p.returncode or len(results) != len(expected):
            failures.append((name, p.returncode, len(results), len(expected), p.stderr[:300],
                             expected[len(results):len(results)+1]))
        for actual, (line, op, want) in zip(results, expected):
            if not goose and op == "assert_exception" and re.fullmatch(
                r"trap uncaught wasm exception \(0x[1-9a-f][0-9a-f]*\)", actual
            ):
                actual = "trap uncaught wasm exception"
            if actual != want:
                failures.append((name, line, want, actual))
            else:
                counts["fixture" if name == "exception-lifetime" else op] += 1
    required = Counter(assert_return=50, assert_exception=18, assert_trap=2, module=12, assert_unlinkable=2, fixture=6)
    assert not failures and counts == required, (host, counts, failures[:12])
    print(f"{host} Store: 50 returns, 18 exceptions, 2 ordinary traps and 2 rejected links and lifetime fixture passed")


def c_lifetime(library, image):
    lib = bindings(library)
    err = c.c_void_p()
    engine = lib.wtime_engine_new(None, c.byref(err))
    assert engine, message(lib, err)
    store = mod = inst = None
    try:
        data = image.read_bytes()
        mod = lib.wtime_module_deserialize(engine, data, len(data), c.byref(err))
        assert mod, message(lib, err)
        store = lib.wtime_store_new(engine, c.byref(err))
        assert store, message(lib, err)
        inst = lib.wtime_instance_new(store, mod, c.byref(err))
        assert inst, message(lib, err)
        for name, params, count, want in (
            (b"read", [], 1, "indirect call type mismatch"),
            (b"save", [], 0, None),
            (b"churn", [Val(0, 20000)], 0, None),
            (b"read", [], 1, None),
            (b"read", [], 1, None),
        ):
            args = (Val * len(params))(*params)
            results = (Val * count)()
            status = lib.wtime_instance_call(store, inst, name, args, len(args), results, count)
            actual = message(lib, status)
            assert actual == want, (library, name, actual)
            if count and not want:
                assert results[0].kind == 0 and results[0].bits == 49, name
    finally:
        lib.wtime_instance_delete(inst)
        lib.wtime_store_delete(store)
        lib.wtime_module_delete(mod)
        lib.wtime_engine_delete(engine)
    print(f"{library}: exception survived 20,000 throws and two rethrows")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cache", type=Path, default=ROOT / ".cache")
    parser.add_argument("--conformance", type=Path, default=ROOT / "build/wtime-conformance")
    parser.add_argument("--library", type=Path, default=ROOT / "build/libwtime_c_api.so")
    parser.add_argument("--rust-store", type=Path, required=True)
    parser.add_argument("--goosew", default="goosew")
    parser.add_argument("--wtime-aot", required=True)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as work:
        tmp = Path(work).resolve()
        cases = encode(args.cache, tmp, args.conformance)
        clients = (build_store_client(args.rust_store, tmp, "simd"),
                   build_linux_test(tmp, "memory_links", args.goosew, args.wtime_aot))
        rust = args.rust_store / "tools/wtime-c-api/target/debug/libwtime_c_api.so"
        for name, library in (("rust", rust), ("goose", args.library)):
            directory = tmp / name
            compile_images(library, cases, directory)
            for client in clients:
                replay(directory, client, cases)
            for consumer in (rust, args.library):
                c_lifetime(consumer, next(directory.glob("exception-lifetime-*.cwasm")))
        # Swap just the provider of the imported throwing function and
        # its aliased tag. Exercise mixed-compiler calls in both directions.
        provider = cases["try_table"][0][3].with_suffix(".cwasm").name
        first, second = tmp / "rust" / provider, tmp / "goose" / provider
        first_data, second_data = first.read_bytes(), second.read_bytes()
        first.write_bytes(second_data)
        second.write_bytes(first_data)
        for directory in (tmp / "rust", tmp / "goose"):
            print(f"Mixed images with {directory.name} caller")
            for client in clients:
                replay(directory, client, cases)


if __name__ == "__main__":
    main()
