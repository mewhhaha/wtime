"""Exercise native memory, tail calls, atomics and wide arithmetic on both Store implementations."""
import argparse
from collections import Counter
import ctypes as c
from hashlib import sha256
import json
from pathlib import Path
import re
import subprocess
import sys
import tempfile

from check_native_descriptors import encode_script, forms
from check_native_scalars import ROOT, KINDS, Val, bindings, build_store_client, message, replay, serialize
from test import build_linux_test

# Rust v0.15.0's x64 compiler only accepts literal data offsets. These
# independent modules neither register exports nor have later invocations.
GLOBAL_OFFSETS = {("data0", line) for line in (52, 57, 63, 68)} | {("data1", 61)}
SPECTEST = """(module
  (memory (export "memory") 1 2)
  (global (export "global_i32") i32 (i32.const 666))
  (table (export "table") 10 20 funcref)
  (func (export "print"))
  (func (export "print_i32_f32") (param i32 f32))
  (func (export "print_i32") (param i32)))"""


SUITES = {
    # Locked path prefix, WABT options, file count, totals (valid including fixtures, invalid, text).
    "memory": ("spec/test/core/multi-memory/", [], 41, (120, 4, 0)),
    "tail": ("spec/test/core/return_call", ["--enable-all"], 3, (13, 46, 11)),
    "atomic": ("threads/test/core/threads/atomic.wast", ["--enable-threads"], 1, (5, 93, 0)),
    "wide": ("wide-arithmetic/test/core/wide-arithmetic.wast", None, 1, (2, 8, 0)),
    "pages": ("custom-page-sizes/test/core/custom-page-sizes/", None, 4, (23, 20, 4)),
}


def integer_commands(source, tmp, conf):
    """Translate the two integer-only proposals missing in WABT 1.0.42."""
    def values(text):
        return [{"type": "i"+width, "value": str(int(n, 0) % (1 << int(width)))}
                for width, n in re.findall(r'\(i(32|64)\.const ([^)]+)\)', text)]

    counts = Counter()
    for line, op, form, file in encode_script(source, source.read_bytes(), tmp, conf, counts):
        cmd = {"line": line, "type": op}
        if file:
            cmd.update(filename=file.name, module_type="binary")
            if form.startswith("(module definition"):
                cmd["type"] = "compile_only"
            if op == "assert_unlinkable":
                cmd["text"] = re.findall(r'"([^"]+)"', form)[-1]
        elif op == "register":
            cmd["as"] = form.split('"')[1]
        else:
            assert op in ("assert_return", "assert_trap")
            invoke = next(forms(form[1:-1]))[1]
            assert invoke.startswith('(invoke "')
            cmd["action"] = {"type": "invoke", "field": invoke.split('"')[1], "args": values(invoke)}
            cmd["expected"] = values(form.split(invoke, 1)[1])
            if op == "assert_trap":
                cmd["text"] = form.split('"')[-2]
                # All four traps in custom-page-sizes are single-result loads.
                assert cmd["action"]["field"] == "load"
                cmd["expected"] = [{"type": "i32"}]
        yield cmd
    for _ in range(counts["text"]):
        yield {"line": 0, "module_type": "text", "type": "assert_malformed"}


def cases(tmp, cache, suite, conf):
    prefix, flags, files, _ = SUITES[suite]
    lock = json.loads((ROOT / "docs/architecture/corpus-lock.json").read_text())
    out = {}
    for item in lock["files"]:
        if not item["path"].startswith(prefix):
            continue
        source = cache / item["path"]
        if sha256(source.read_bytes()).hexdigest() != item["sha256"]:
            raise ValueError(f"unlocked spec file {source}")
        if flags is None:
            out[source.stem] = list(integer_commands(source, tmp, conf))
            continue
        path = tmp / (source.stem + ".json")
        subprocess.run(["wast2json", *flags, source, "-o", path], check=True)
        out[source.stem] = json.loads(path.read_text())["commands"]
    assert len(out) == files
    if suite == "tail":
        fixture = ROOT / "tests/fixtures/c-api/tail-links.wast"
        path = tmp / "tail-links.json"
        subprocess.run(["wast2json", "--enable-all", fixture, "-o", path], check=True)
        commands = json.loads(path.read_text())["commands"]
        # WABT 1.0.42 writes the unindexed (ref.func) matcher as 0.
        assert '(assert_return (invoke "reference") (ref.func))' in fixture.read_text()
        assert commands[1]["expected"] == [{"type": "funcref", "value": "0"}]
        commands[1]["expected"][0]["value"] = "nonnull"
        out[fixture.stem] = commands
    wat = tmp / "spectest.wat"
    wat.write_text(SPECTEST)
    subprocess.run(["wat2wasm", wat, "-o", tmp / "spectest.wasm"], check=True)
    return out


def compile_images(tmp, scripts, path, rust, suite):
    lib = bindings(path)
    err = c.c_void_p()
    engine = lib.wtime_engine_new(None, c.byref(err))
    assert engine, message(lib, err)
    images = {}
    rejected = 0
    text_cases = 0
    blocked = set()
    try:
        for name, commands in [("fixture", [{"filename": "spectest.wasm", "line": 0, "type": "module"}]),
                               *scripts.items()]:
            for cmd in commands:
                if cmd.get("module_type") == "text":
                    assert cmd["type"] == "assert_malformed"
                    text_cases += 1
                    continue
                if "filename" not in cmd:
                    continue
                file = tmp / cmd["filename"]
                raw = file.read_bytes()
                mod = lib.wtime_module_new(engine, raw, len(raw), c.byref(err))
                try:
                    if cmd["type"] in ("assert_invalid", "assert_malformed"):
                        assert cmd["module_type"] == "binary" and not mod and message(lib, err), cmd
                        rejected += 1
                        continue
                    if not mod:
                        failure = message(lib, err)
                        where = (name, cmd["line"])
                        if where in {("memory_max_i64", 4), ("memory_max_i64", 9)}:
                            assert rust and "exceeds max (281474976710656)" in failure, failure
                        else:
                            assert rust and where in GLOBAL_OFFSETS and "active data offset must be constant" in failure, (
                                path, file, failure)
                        blocked.add(where)
                        continue
                    image = file.with_suffix(".cwasm")
                    image.write_bytes(serialize(lib, mod))
                    images[file.name] = image
                finally:
                    lib.wtime_module_delete(mod)
    finally:
        lib.wtime_engine_delete(engine)
    print(f"{path}: {len(images)-1} modules compiled, {rejected} invalid rejected, "
          f"{text_cases} text cases excluded, blocked {sorted(blocked)}")
    assert (len(images)-1 + len(blocked), rejected, text_cases) == SUITES[suite][3]
    return images, blocked


def plan(name, commands, images, blocked):
    lines = ["instantiate\t" + str(images["spectest.wasm"]), "register\tspectest"]
    expected = [{"type": "module", "line": 0}]
    names = {}
    index = 0
    current = None
    for cmd in commands:
        op = cmd["type"]
        if op in ("compile_only", "assert_invalid", "assert_malformed") or (name, cmd["line"]) in blocked:
            continue
        if op in ("module", "assert_uninstantiable", "assert_unlinkable"):
            index += 1
            lines.append("instantiate\t" + str(images[cmd["filename"]]))
            if op == "module":
                current = index
                if "name" in cmd:
                    names[cmd["name"]] = current
        elif op == "register":
            lines.append(f'select\t{names[cmd["name"]] if "name" in cmd else current}')
            lines.append("register\t" + cmd["as"])
            continue
        elif "action" in cmd:
            action = cmd["action"]
            assert action["type"] == "invoke"
            lines.append(f'select\t{names[action["module"]] if "module" in action else current}')
            args = [v["type"] + ":" + v["value"] for v in action["args"]]
            lines.append("\t".join(["invoke", action["field"], str(len(cmd["expected"])), *args]))
        else:
            raise ValueError(cmd)
        expected.append(cmd)
    return lines, expected


def check(cmd, actual):
    op = cmd["type"]
    if op == "assert_unlinkable":
        category = "unknown" if cmd["text"] == "unknown import" else "incompatible"
        return actual.startswith("error ") and (
            category in actual or (category == "incompatible" and "wrong extern kind" in actual))
    if op == "assert_uninstantiable":
        return actual == "error " + cmd["text"]
    if op == "assert_trap":
        text = cmd["text"]
        if text in ("uninitialized element", "null function reference"):
            text = "indirect call type mismatch"
        elif text == "expected shared memory":
            # Store ABI 5 has no distinct private-memory wait trap.
            text = "unreachable"
        elif text == "undefined element":
            text = "out of bounds table access"
        return actual == "trap " + text
    if op == "module":
        return actual == "ok"
    status, *values = actual.split()
    if status != "ok" or len(values) != len(cmd["expected"]):
        return False
    for value, expected in zip(values, cmd["expected"]):
        kind, bits = value.split(":")
        if kind == "funcref":
            if expected != {"type": kind, "value": bits}:
                return False
            continue
        if not Val(KINDS.index(kind), int(bits)).matches(expected):
            return False
    return True


def check_rollback(tmp, client, library, provider):
    """Fail after one reservation, then use the last free page on a new link."""
    wat = tmp / "two.wat"
    wasm = tmp / "two.wasm"
    image = tmp / "two.cwasm"
    wat.write_text("(module (memory 1) (memory 1))")
    subprocess.run(["wat2wasm", wat, "-o", wasm], check=True)
    lib = bindings(library)
    err = c.c_void_p()
    engine = lib.wtime_engine_new(None, c.byref(err))
    assert engine, message(lib, err)
    raw = wasm.read_bytes()
    mod = lib.wtime_module_new(engine, raw, len(raw), c.byref(err))
    try:
        assert mod, message(lib, err)
        image.write_bytes(serialize(lib, mod))
    finally:
        lib.wtime_module_delete(mod)
        lib.wtime_engine_delete(engine)
    p = subprocess.run([client, "--allow-files", tmp, "--", "--allow-precompiled",
                        "memory-budget\t131072", f"instantiate\t{provider}", f"instantiate\t{image}",
                        f"instantiate\t{provider}"], capture_output=True, text=True, timeout=30, check=True)
    assert p.stdout.splitlines() == ["ok", "error failed to allocate native memory", "ok"], p
    print("Goose Store recovered the last page after a partial allocation failed")


def run(tmp, cache, root, library, rust_client, goose_client, suite, conf):
    scripts = cases(tmp, cache, suite, conf)
    rust = root / "tools/wtime-c-api/target/debug/libwtime_c_api.so"
    for path in (rust, library):
        images, blocked = compile_images(tmp, scripts, path, path == rust, suite)
        if suite in ("atomic", "wide", "pages"):
            blobs = {tmp / file: image.read_bytes() for file, image in images.items()}
            if suite == "atomic":
                fixture, modules, actions = tmp / "atomic.json", 5, 274
            elif suite == "wide":
                fixture, modules, actions = tmp / "wide.json", 2, 99
                fixture.write_text(json.dumps({"commands": scripts["wide-arithmetic"]}))
            else:
                # The C API has no memory import linker. Replay every call
                # and leave the four import checks to the Store clients.
                fixture, modules, actions = tmp / "pages.json", 10, 31
                fixture.write_text(json.dumps({"commands": [
                    cmd for cmd in scripts["custom-page-sizes"] if cmd["type"] != "register"
                    and cmd["line"] not in (102, 106)]}))
            for client in (rust, library):
                lib = bindings(client)
                err = c.c_void_p()
                engine = lib.wtime_engine_new(None, c.byref(err))
                assert engine, message(lib, err)
                try:
                    counts = replay(lib, engine, fixture, blobs, load=True)
                    assert counts == Counter(modules=modules, passed=actions, actions=actions), (client, counts)
                finally:
                    lib.wtime_engine_delete(engine)
        diagnostics = {}
        for client in (rust_client, goose_client):
            counts = Counter()
            failures = []
            for name, commands in scripts.items():
                lines, expected = plan(name, commands, images, blocked)
                if client == rust_client:
                    args, data = [client], "\n".join(lines)+"\n"
                else:
                    args, data = [client, "--allow-files", tmp, "--", "--allow-precompiled", *lines], None
                p = subprocess.run(args, input=data, capture_output=True, text=True, timeout=30)
                results = p.stdout.splitlines()
                if p.returncode or len(results) != len(expected):
                    print(name, client.name, p.returncode, len(results), len(expected), p.stderr[:300])
                    failures.append(name)
                for cmd, actual in zip(expected, results):
                    if cmd["type"] == "assert_unlinkable":
                        key = (name, cmd["line"])
                        if client == rust_client:
                            diagnostics[key] = actual
                        elif diagnostics.get(key) != actual:
                            failures.append((key, diagnostics.get(key), actual))
                    if not check(cmd, actual):
                        failures.append((name, cmd["line"], cmd.get("text", cmd["type"]), actual))
                    elif cmd["line"]:
                        counts[cmd["type"]] += 1
            required = Counter(module=78, assert_unlinkable=22, assert_uninstantiable=20,
                               assert_return=484, action=49, assert_trap=238)
            if suite == "tail":
                required = Counter(module=13, assert_return=110, assert_trap=11)
            if suite == "atomic":
                required = Counter(module=5, assert_return=154, action=65, assert_trap=55)
            if suite == "wide":
                required = Counter(module=2, assert_return=99)
            if suite == "pages":
                required = Counter(module=13, assert_return=27, assert_trap=4, assert_unlinkable=2)
            for name, line in blocked:
                command = next(c for c in scripts[name] if c["line"] == line)
                if command["type"] != "compile_only":
                    required[command["type"]] -= 1
            if counts != required or failures:
                raise AssertionError((client.name, counts, failures[:10]))
            host = "Rust" if client == rust_client else "Goose"
            if suite in ("pages", "wide"):
                print(f"{host} Store passed {suite} {dict(counts)}")
                continue
            if suite == "tail":
                print(f"{host} Store passed 119 locked tail-call actions including 11 traps, "
                      "plus 2 linked fixture checks")
                continue
            if suite == "atomic":
                print(f"{host} Store passed 274 locked atomic actions including 55 traps")
                continue
            print(f"{host} Store passed 771 actions, {counts['module']} instantiations, "
                  f"22 link errors and {counts['assert_uninstantiable']} initialization traps")
        if path == library and suite == "memory":
            check_rollback(tmp, goose_client, library, images["spectest.wasm"])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cache", type=Path, default=ROOT / ".cache")
    parser.add_argument("--rust-store", type=Path, required=True)
    parser.add_argument("--library", type=Path, default=ROOT / "build/libwtime_c_api.so")
    parser.add_argument("--conformance", type=Path, default=ROOT / "build/wtime-conformance")
    parser.add_argument("--goosew", default="goosew")
    parser.add_argument("--wtime-aot", required=True)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as work:
        tmp = Path(work)
        rust = build_store_client(args.rust_store, tmp, "simd")
        goose = build_linux_test(tmp, "memory_links", args.goosew, args.wtime_aot)
        builder = build_linux_test(tmp, "store_wait", args.goosew, args.wtime_aot)
        queue = tmp / "queue.so"
        subprocess.run([builder, "--allow-files", tmp, "--", queue], check=True)
        for lib in (args.rust_store / "tools/wtime-c-api/target/debug/libwtime_c_api.so", args.library):
            # Bound a native worker loop even if neither worker makes progress.
            subprocess.run([sys.executable, "-B", ROOT / "scripts/check_store_wait.py", queue,
                            args.cache, lib], timeout=30, check=True)
        for suite in SUITES:
            run(tmp, args.cache, args.rust_store, args.library, rust, goose, suite, args.conformance)


if __name__ == "__main__":
    main()
