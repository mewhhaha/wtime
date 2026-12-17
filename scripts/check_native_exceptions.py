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


def payload_cases(root, tmp, conf):
    # Keep the original module unchanged. A native peer supplies the tag
    # and throwing import while the Goose host inspects uncaught payloads.
    suite = (root / "tools/wtime-aot/host/tests/store_suite.rs").read_text()
    original = suite.split("fn check_cross_module_exceptions(", 1)[1].split('r#"', 1)[1].split('"#', 1)[0]
    assert 'export "throw_to_host"' in original
    provider = """(module
      (type $box (struct (field i32)))
      (tag $other (param i32 (ref null $box)))
      (tag $err (export "err_tag") (param i32 (ref null $box)))
      (func (export "throw_from_host") (param i32)
        (throw $err (local.get 0) (struct.new $box (i32.mul (local.get 0) (i32.const 100)))))
      (func (export "read-box") (param (ref null $box)) (result i32)
        (struct.get $box 0 (local.get 0))))"""
    lifetime = (ROOT / "tests/fixtures/c-api/exception-lifetime.wast").read_text()
    vector = lifetime.replace('(func $raise (param', '(func $raise (export "raise") (param')
    vector = vector.replace('(tag $value (param', '(tag $value (export "value") (param')
    assert '(export "value")' in vector and '(export "raise")' in vector
    # Reading both halves through a different producer catches a reversed
    # V128 layout even when matching throw and catch bugs cancel out.
    catcher = """(module
      (import "peer" "value" (tag $value (param i64 v128 i32)))
      (import "peer" "raise" (func $raise (param i32)))
      (func (export "escape") (call $raise (i32.const 77)))
      (func (export "catch") (result i32) (local $v v128)
        (block $caught (result i64 v128 i32)
          (try_table (catch $value $caught) (call $raise (i32.const 5)))
          (unreachable))
        drop
        local.set $v
        drop
        (i32.add (i32.mul (i32x4.extract_lane 0 (local.get $v)) (i32.const 10))
                 (i32x4.extract_lane 3 (local.get $v)))))"""
    cases = {}
    weak = (ROOT / "tests/fixtures/c-api/gc-weak-table.wat").read_text()
    for name, wat in (("weak", weak), ("provider", provider), ("consumer", original), ("vector", vector), ("catcher", catcher)):
        cases[name] = encode_script(Path(name), wat.encode(), tmp, conf, Counter())[:1]
        assert cases[name][0][1] == "module"
    return cases


def compile_images(libpath, cases, directory, payloads):
    directory.mkdir()
    lib = bindings(libpath)
    err = c.c_void_p()
    engine = lib.wtime_engine_new(None, c.byref(err))
    assert engine, message(lib, err)
    counts = Counter()
    try:
        for script in (*cases.values(), *payloads.values()):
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
    assert counts == Counter(compiled=20, rejected=14, compatibility=2), counts
    print(f"{libpath}: 14 locked inputs and six fixture modules compiled, 14 rejected, 2 result tags accepted with stack switching")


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
            if op == "assert_exception":
                assert re.fullmatch(
                    r"trap uncaught wasm exception \(0x[1-9a-f][0-9a-f]*\)", actual
                ), (host, name, line, actual)
                actual = "trap uncaught wasm exception"
            if actual != want:
                failures.append((name, line, want, actual))
            else:
                counts["fixture" if name == "exception-lifetime" else op] += 1
    required = Counter(assert_return=50, assert_exception=18, assert_trap=2, module=12, assert_unlinkable=2, fixture=6)
    assert not failures and counts == required, (host, counts, failures[:12])
    print(f"{host} Store: 50 returns, 18 exceptions, 2 ordinary traps and 2 rejected links and lifetime fixture passed")


def check_payloads(client, directory, cases, payloads):
    def load(script):
        return "instantiate\t" + str(directory / script[0][3].with_suffix(".cwasm").name)

    def verify(*steps):
        args = [client, "--allow-files", directory, "--", "--allow-precompiled"]
        result = subprocess.run([*args, *(cmd for cmd, _ in steps)], capture_output=True, text=True, timeout=30)
        lines = result.stdout.splitlines()
        assert result.returncode == 0, (result.returncode, lines, result.stderr)
        expected = []
        for _, want in steps:
            if want is not None:
                expected.extend(want if isinstance(want, tuple) else (want,))
        assert len(lines) == len(expected), (lines, expected)
        for actual, want in zip(lines, expected):
            if want == "exception":
                assert re.fullmatch(r"trap uncaught wasm exception \(0x[1-9a-f][0-9a-f]*\)", actual), actual
            else:
                assert actual == want, (lines, expected)

    # Port the registered WeakMap from store_suite.rs and add a reverse
    # chain, a value pointing back to its key, and a live i31 key.
    def reads(values):
        return [(f"invoke\tread\t1\ti32:{i}", f"ok i32:{value}")
                for i, value in enumerate(values) if value is not None]

    live = [("collect", None), *reads([202, 30, 101, 202, 4294967295, 4294967295, None, 5])]
    verify((load(payloads["weak"]), "ok"), ("inspect\tmake\t1\tpin", "ok arrayref:nonnull"),
           ("weak-table", None), *(live*3), ("invoke\tdrop\t0", "ok"), ("collect", None),
           *reads([4294967295]*6 + [None, 5]))
    verify((load(cases["throw"]), "ok"), ("take", "none"),
           ("invoke\tthrow-param-f32\t0\tf32:1084227584", "exception"),
           ("take", "tag 2"), ("field\t0", "f32:1084227584"),
           ("invoke\tthrow-param-f64\t0\tf64:4617315517961601024", "exception"),
           ("invoke\tthrow-if\t1\ti32:0", "ok i32:0"), ("take", "tag 4"),
           ("field\t0", "f64:4617315517961601024"), ("field\t1", "absent"))
    verify((load(payloads["vector"]), "ok"), ("invoke\traise\t0\ti32:5", "exception"),
           ("take", "tag 0"), ("invoke\tchurn\t0\ti32:20000", "ok"),
           ("field\t0", "i64:40"), ("field\t1", "v128:8589934593:17179869187"),
           ("field\t2", "i32:5"), ("take", "none"))
    verify((load(payloads["provider"]), "ok"), ("register\thost", None),
           (load(payloads["consumer"]), "ok"), ("invoke\tcatch_host_throw\t1\ti32:7", "ok i32:707"),
           ("invoke\tcatch_guest_throw\t1\ti32:8", "ok i32:88"), ("take", "none"),
           ("invoke\tthrow_to_host\t0\ti32:9", "exception"), ("take", "tag 1"),
           ("field\t0", "i32:9"), ("collect", None), ("select\t0", None),
           ("inspect-field\t1\tread-box", "ok i32:90"), ("take", "none"))
    # Replace the guest functions with Goose callbacks. Match the original
    # host allocation and GC, then test rethrow and vector construction.
    verify((load(payloads["provider"]), "ok"), ("register\thost", None), ("boxed-import", None),
           (load(payloads["consumer"]), "ok"),
           ("invoke\tcatch_host_throw\t1\ti32:7", ("host boxed throw", "ok i32:707")),
           ("invoke\tcatch_guest_throw\t1\ti32:8", "ok i32:88"), ("take", "none"),
           ("invoke\tthrow_to_host\t0\ti32:9", "exception"), ("take", "tag 1"),
           ("field\t0", "i32:9"), ("select\t0", None),
           ("inspect-field\t1\tread-box", "ok i32:90"))
    verify((load(payloads["provider"]), "ok"), ("register\thost", None), ("throw-import", None),
           (load(payloads["consumer"]), "ok"),
           ("invoke\tcatch_host_throw\t1\ti32:7", ("host rethrow", "ok i32:707")),
           ("take", "none"))
    verify((load(payloads["vector"]), "ok"), ("register\tpeer", None), ("vector-import", None),
           (load(payloads["catcher"]), "ok"),
           ("invoke\tcatch\t1", ("host throw", "ok i32:14")), ("take", "none"),
           ("invoke\tescape\t0", ("host throw", "exception")), ("take", "tag 0"),
           ("field\t2", "i32:77"))
    # As in store_suite.rs, construct the tag from the import type before
    # binding the original guest, with no tag provider or helper exports.
    verify(("new-tag\thost\terr_tag", "new tag 0"), ("boxed-import", None),
           (load(payloads["consumer"]), "ok"),
           ("invoke\tcatch_host_throw\t1\ti32:7", ("host boxed throw", "ok i32:707")),
           ("invoke\tcatch_guest_throw\t1\ti32:8", "ok i32:88"), ("take", "none"),
           ("invoke\tthrow_to_host\t0\ti32:9", "exception"), ("take", "tag 0"),
           ("field\t0", "i32:9"), ("collect", None), ("inspect-field\t1\t", "box 90"))
    # Rebinding the same signature doesn't retarget the callback's tag.
    verify(("new-tag\tpeer\tvalue", "new tag 0"), ("vector-import", None),
           ("new-tag\tpeer\tvalue", "new tag 1"), (load(payloads["catcher"]), "ok"),
           ("invoke\tcatch\t1", ("host throw", "exception")), ("take", "tag 0"),
           ("field\t1", "v128:8589934593:17179869187"), ("field\t2", "i32:5"))
    print("Goose Store: host-created tags passed with boxed values and distinct vector identities")
    print("Goose Store: pending tag, scalar, vector and managed fields across GC, host throw and rethrow passed")


def check_cross_catch(tmp, clients, payloads):
    for throwing, catching in (("goose", "rust"), ("rust", "goose")):
        provider = tmp / throwing / payloads["vector"][0][3].with_suffix(".cwasm").name
        consumer = tmp / catching / payloads["catcher"][0][3].with_suffix(".cwasm").name
        commands = [f"instantiate\t{provider}", "register\tpeer", f"instantiate\t{consumer}", "invoke\tcatch\t1"]
        for client in clients:
            if client.suffix == ".elf":
                args, data = [client, "--allow-files", tmp, "--", "--allow-precompiled", *commands], None
            else:
                args, data = [client], "\n".join(commands) + "\n"
            p = subprocess.run(args, input=data, capture_output=True, timeout=30, text=True)
            assert p.returncode == 0 and p.stdout.splitlines() == ["ok", "ok", "ok i32:14"], (
                throwing, catching, client, p.returncode, p.stdout, p.stderr)
    print("Both Stores caught a vector in each mixed-compiler direction")


def check_callback_traces(client, directory, reference, conf, library):
    """Reuse the two original callback modules with and without stack maps."""
    source = (reference / "tools/wtime-aot/host/tests/security_host_boundary.rs").read_text()
    name = "wasm_backtrace_captures_signal_traps_host_errors_and_cooperative_traps"
    body = source.split(f"fn {name}()", 1)[1].split("\n}", 1)[0]
    modules = re.findall(r'r#"(.*?)"#', body, re.S)
    assert len(modules) == 2
    cases = [(modules[0], "outer_host", ["mid_host", "outer_host"]),
             (modules[1], "outer_plain", ["mid_plain", "outer_plain"])]
    # An indirect recursive call preserves every intermediate frame.
    for depth in (8, 70):
        wat = f"""(module
          (type $fn (func (param i32) (result i32)))
          (import "env" "fail" (func $fail (result i32)))
          (table (export "t") 1 funcref)
          (elem (i32.const 0) $rec)
          (func $rec (export "rec") (type $fn)
            (if (result i32) (local.get 0)
              (then (i32.add (i32.const 1)
                (call_indirect (type $fn) (i32.sub (local.get 0) (i32.const 1)) (i32.const 0))))
              (else (call $fail))))
          (func (export "deep") (result i32)
            (i32.add (i32.const 1) (call_indirect (type $fn) (i32.const {depth}) (i32.const 0))))
          (func (export "again") (result i32) (i32.const 42)))"""
        cases.append((wat, "deep", (["rec"]*(depth+1) + ["deep"])[:64]))
    lib = bindings(library)
    err = c.c_void_p()
    engine = lib.wtime_engine_new(None, c.byref(err))
    assert engine, message(lib, err)
    try:
        for i, (wat, export, expected) in enumerate(cases):
            source = directory / f"trace-{i}.wat"
            source.write_text(wat)
            wasm = source.with_suffix(".wasm")
            subprocess.run([conf, "encode", source, "-o", wasm], check=True)
            data = wasm.read_bytes()
            mod = lib.wtime_module_new(engine, data, len(data), c.byref(err))
            assert mod, message(lib, err)
            image = wasm.with_suffix(".cwasm")
            try:
                image.write_bytes(serialize(lib, mod))
            finally:
                lib.wtime_module_delete(mod)
            steps = ["trace-imports", f"instantiate\t{image}", f"invoke\t{export}\t1"]
            if export == "deep":
                steps.append("invoke\tagain\t1")
            steps.append(f"invoke\t{export}\t1")
            p = subprocess.run([client, "--allow-files", directory, "--", "--allow-precompiled", *steps],
                               capture_output=True, timeout=30, text=True, check=True)
            assert p.stdout.startswith("ok\n") and p.stdout.count("trap expected failure") == 2, p.stdout
            if export == "deep":
                assert p.stdout.count("ok i32:42") == 1, p.stdout
            traces = p.stdout.split("wasm backtrace:\n")[1:]
            assert len(traces) == 2, p.stdout
            for trace in traces:
                frames = re.findall(r"^ +(\d+): module\[1\]\+0x[0-9a-f]+ - func\[\d+\] `([^`]+)`\+0x[0-9a-f]+$", trace, re.M)
                assert frames == [(str(j), fn) for j, fn in enumerate(expected)], (export, frames, trace)
    finally:
        lib.wtime_engine_delete(engine)
    print(f"{library}: mapped and unmapped callbacks, 10 and 64 frames and post-trap reuse passed")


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
            (b"raise", [Val(0, 5)], 0, "exception"),
            (b"churn", [Val(0, 20000)], 0, None),
            (b"read", [], 1, None),
            (b"read", [], 1, None),
        ):
            args = (Val * len(params))(*params)
            results = (Val * count)()
            status = lib.wtime_instance_call(store, inst, name, args, len(args), results, count)
            actual = message(lib, status)
            if want == "exception":
                assert re.fullmatch(r"uncaught wasm exception \(0x[1-9a-f][0-9a-f]*\)", actual or ""), (library, actual)
                continue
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
        payloads = payload_cases(args.rust_store, tmp, args.conformance)
        clients = (build_store_client(args.rust_store, tmp, "simd"),
                   build_linux_test(tmp, "memory_links", args.goosew, args.wtime_aot))
        rust = args.rust_store / "tools/wtime-c-api/target/debug/libwtime_c_api.so"
        for name, library in (("rust", rust), ("goose", args.library)):
            directory = tmp / name
            compile_images(library, cases, directory, payloads)
            check_payloads(clients[1], directory, cases, payloads)
            check_callback_traces(clients[1], directory, args.rust_store, args.conformance, library)
            for client in clients:
                replay(directory, client, cases)
            for consumer in (rust, args.library):
                c_lifetime(consumer, directory / payloads["vector"][0][3].with_suffix(".cwasm").name)
        check_cross_catch(tmp, clients, payloads)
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
