"""Replay the locked custom descriptor scripts on both Linux x64 Stores."""
import argparse
from collections import Counter
import ctypes as c
from hashlib import sha256
import json
from pathlib import Path
import re
import subprocess
import tempfile

from check_native_scalars import ROOT, bindings, build_store_client, message, serialize
from test import build_linux_test


# ABI 5 has no encoding for an exact function import. These six inputs
# include two definitions, three positive links and one negative link.
EXACT_IMPORTS = {("exact-func-import", i) for i in (1, 76, 83, 128, 147, 219)}


def forms(text):
    # The locked files use line comments and escaped strings for binary data.
    assert "(;" not in text
    depth = 0
    for m in re.finditer(r';;[^\n]*|"(?:[^"\\]|\\.)*"|[()]', text):
        if m[0] == "(":
            if depth == 0:
                start = m.start()
            depth += 1
        elif m[0] == ")":
            depth -= 1
            if depth == 0:
                yield text.count("\n", 0, start)+1, text[start:m.end()]
    assert depth == 0


def encode_script(path, data, tmp, conf, counts):
    script = []
    for line, form in forms(data.decode()):
        op = form.split()[0][1:]
        counts[op] += 1
        body = form
        if op in ("assert_invalid", "assert_malformed", "assert_unlinkable") or form.startswith("(assert_trap\n"):
            body = next(forms(form[1:-1]))[1]
        file = None
        if body.startswith("(module"):
            wat = tmp / f"{path.stem}-{line}.wat"
            wat.write_text(body)
            file = wat.with_suffix(".wasm")
            p = subprocess.run([conf, "encode", wat, "-o", file], capture_output=True, text=True)
            if p.returncode:
                assert p.returncode == 1 and p.stderr and op in ("assert_invalid", "assert_malformed"), (wat.name, p.stderr)
                counts["text"] += 1
                continue
        script.append((line, op, form, file))
    return script


def encode(cache, tmp, conf):
    lock = json.loads((ROOT / "docs/architecture/corpus-lock.json").read_text())
    counts = Counter()
    cases = {}
    for entry in lock["files"]:
        if not entry["path"].startswith("custom-descs/test/core/custom-descriptors/"):
            continue
        path = cache / entry["path"]
        data = path.read_bytes()
        assert sha256(data).hexdigest() == entry["sha256"]
        cases[path.stem] = encode_script(path, data, tmp, conf, counts)
    assert len(cases) == 11 and counts == Counter(module=64, register=6, assert_return=221,
        assert_trap=216, assert_invalid=153, assert_malformed=22, text=16, assert_unlinkable=1), counts
    print("11 locked custom descriptor scripts. 16 text cases handled by the conformance runner.")
    fixture = ROOT / "tests/fixtures/c-api/exact-links.wast"
    counts = Counter()
    cases[fixture.stem] = encode_script(fixture, fixture.read_bytes(), tmp, conf, counts)
    assert counts == Counter(module=2, register=1, assert_unlinkable=5)
    return cases


def compile_images(libpath, cases, directory, matrix):
    directory.mkdir()
    blocked = {}
    lib = bindings(libpath)
    err = c.c_void_p()
    engine = lib.wtime_engine_new(None, c.byref(err))
    assert engine, message(lib, err)
    counts = Counter()
    try:
        for name, script in [*cases.items(), ("oracle", [(0, "module", "", matrix)])]:
            for line, op, form, file in script:
                if not file:
                    continue
                data = file.read_bytes()
                mod = lib.wtime_module_new(engine, data, len(data), c.byref(err))
                try:
                    if op in ("assert_invalid", "assert_malformed"):
                        assert not mod and message(lib, err), file.name
                        counts["rejected"] += 1
                        continue
                    if (name, line) in EXACT_IMPORTS:
                        assert not mod, file.name
                        error = message(lib, err)
                        assert "only plain function imports are supported" in error, error
                        blocked[name, line] = error
                        continue
                    assert mod, (file.name, message(lib, err))
                    (directory / file.with_suffix(".cwasm").name).write_bytes(serialize(lib, mod))
                    counts["link" if name == "exact-links" else "compiled"] += 1
                finally:
                    lib.wtime_module_delete(mod)
    finally:
        lib.wtime_engine_delete(engine)
    assert counts == Counter(compiled=63, rejected=159, link=7) and blocked.keys() == EXACT_IMPORTS, (counts, blocked)
    print(f"{libpath}: 62 locked inputs, 7 link inputs and one oracle compiled, 159 rejected, 6 exact imports unsupported")
    return blocked


def invocation(module, form, goose):
    m = re.fullmatch(r'\(assert_(return|trap) \((get|invoke) "([^"]+)"( \(ref.null none\))?\)(.*)\)', form)
    assert m, form
    assertion, op, name, arg, result = m.groups()
    if op == "get":
        assert result == " (ref.struct)"
        return f"get\t{name}", "ok structref:nonnull"
    decl = next(line for line in module.splitlines() if f'(export "{name}")' in line)
    n = int("(result " in decl)
    command = "inspect" if goose and n and "(result i32)" not in decl else "invoke"
    line = f"{command}\t{name}\t{n}"
    if arg:
        line += "\tanyref:null"
    if assertion == "trap":
        text = json.loads(result)
        if text in ("descriptor cast failure", "null descriptor reference", "cast failure", "null reference"):
            text = "indirect call type mismatch"
        return line, "trap " + text
    assert n == int(bool(result)), (form, decl)
    if result.startswith(" (i32.const "):
        return line, f"ok i32:{int(result.split()[1][:-1]) & 0xffffffff}"
    return line, {
        "": "ok",
        " (ref.array)": "ok arrayref:nonnull",
        " (ref.struct)": "ok structref:nonnull",
        " (ref.func)": "ok funcref:nonnull",
        " (ref.null none)": "ok anyref:null",
        " (ref.null nofunc)": "ok funcref:null",
    }[result]


def replay(tmp, client, cases):
    goose = client.suffix == ".elf"
    host = "Goose" if goose else "Rust"
    counts = Counter()
    failures = []
    for name, script in cases.items():
        commands, expected = [], []
        for line, op, form, file in script:
            if op in ("assert_invalid", "assert_malformed"):
                continue
            if file:
                if (name, line) in EXACT_IMPORTS:
                    continue
                if form.startswith("(module definition"):
                    counts["definition"] += 1
                    continue
                command = "instantiate\t" + str(tmp / file.with_suffix(".cwasm").name)
                module = form
                if op == "assert_trap":
                    op, want = "init_trap", "error indirect call type mismatch"
                elif op == "assert_unlinkable":
                    imp = re.search(r'\(import "p" "([^"]+)" \((global|table) ', form)
                    assert imp, form
                    want = f"error incompatible {imp[2]} import `p`::`{imp[1]}`"
                else:
                    assert op == "module"
                    if name == "exact-links":
                        op = "link"
                    want = "ok"
            elif op == "register":
                commands.append("register\t" + json.loads(form[len("(register "):-1]))
                continue
            else:
                command, want = invocation(module, form, goose)
            commands.append(command)
            expected.append((line, op, want))
        if not commands:
            continue
        if goose:
            args, data = [client, "--allow-files", tmp, "--", "--allow-precompiled", *commands], None
        else:
            args, data = [client], "\n".join(commands) + "\n"
        p = subprocess.run(args, input=data, timeout=30, capture_output=True, text=True)
        results = p.stdout.splitlines()
        if p.returncode or len(results) != len(expected):
            print(name, client.name, p.returncode, len(results), len(expected), p.stderr[:300],
                  expected[len(results):len(results)+1])
            failures.append(name)
        for actual, (line, op, want) in zip(results, expected):
            if actual != want:
                failures.append((name, line, want, actual))
            else:
                counts[op] += 1
    required = Counter(assert_return=221, assert_trap=213, module=58, init_trap=3, definition=1,
                       link=2, assert_unlinkable=5)
    assert not failures and counts == required, (client.name, counts, failures[:12])
    print(f"{host} Store: 221 returns, 213 runtime traps and 3 initializer traps passed. Link fixture passed.")


def oracle(tmp, root):
    # Compile the original binary fixture builder and its encoder helpers
    # directly from the reference checkout. Keep its GC/descriptor bytes.
    x64 = root / "tools/wtime-aot/src/x64"
    src = (x64 / "tests_oracle/fixtures.rs").read_text()
    start = src.index("pub(crate) fn build_custom_descriptors_test_wasm()")
    end = src.index("\n}", start) + 2
    helpers = (x64 / "tests_unit/helpers.rs").read_text()
    path = tmp / "oracle.rs"
    path.write_text(helpers[:helpers.index("pub(crate) fn spectre")] + src[start:end] + """
fn main() {
    std::fs::write(std::env::args().nth(1).unwrap(), build_custom_descriptors_test_wasm()).unwrap();
}
""")
    binary = tmp / "oracle"
    wasm = tmp / "oracle.wasm"
    subprocess.run(["rustc", "--edition", "2024", path, "-o", binary], check=True)
    subprocess.run([binary, wasm], check=True)
    subprocess.run(["cargo", "build", "--locked", "-p", "wtime-cli"], cwd=root, check=True)
    cli = root / "target/debug/wtime-cli"
    # The original matrix has 33 calls. Repeat its relocation test at
    # 20,000 iterations to force collection with the public Store API.
    calls = {
        "const_desc_check": [None], "new_and_get": [12, 13],
        "default_desc_and_traps": range(5), "cast_desc_eq_matrix": range(9),
        "br_on_cast_desc_eq_matrix": range(9), "exact_heap_cast_matrix": range(6),
        "gc_relocate_desc_stress": [180, 20000],
    }
    commands, results = [], []
    for name, args in calls.items():
        for arg in args:
            params = [] if arg is None else [f"i32:{arg}"]
            commands.append("\t".join(["invoke", name, "1", *params]))
            p = subprocess.run([cli, "run", wasm, name, *params], capture_output=True, text=True, timeout=15)
            if p.returncode:
                assert p.returncode == 3 and p.stderr.splitlines()[0] in (
                    "wtime-cli: Trap: null reference", "wtime-cli: Trap: null descriptor",
                    "wtime-cli: Trap: reference cast failed", "wtime-cli: Trap: descriptor cast failed",
                ), (name, arg, p)
                results.append("trap indirect call type mismatch")
            else:
                value = re.fullmatch(r"I32\((-?\d+)\)", p.stdout.strip())
                assert value, p
                results.append(f"ok i32:{int(value[1]) & 0xffffffff}")
    assert len(commands) == 34 and results[-1] == "ok i32:1888777"
    return wasm, commands, results


def check_matrix(tmp, client, commands, expected):
    lines = ["instantiate\t" + str(tmp / "oracle.cwasm"), *commands]
    if client.suffix == ".elf":
        args, data = [client, "--allow-files", tmp, "--", "--allow-precompiled", *lines], None
    else:
        args, data = [client, "--gc"], "\n".join(lines)+"\n"
    p = subprocess.run(args, input=data, timeout=30, capture_output=True, text=True, check=True)
    results = p.stdout.splitlines()
    assert len(results) == len(lines), p
    for cmd, want, actual in zip(lines, ["ok", *expected], results):
        assert actual == want, (client.name, cmd, want, actual)
    host = "Goose" if client.suffix == ".elf" else "Rust"
    print(f"{host} Store: all 33 original descriptor calls and 20,000-iteration stress matched Rust")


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
        matrix, commands, results = oracle(tmp, args.rust_store.resolve())
        clients = (build_store_client(args.rust_store, tmp, "simd"),
                   build_linux_test(tmp, "memory_links", args.goosew, args.wtime_aot))
        rust = args.rust_store / "tools/wtime-c-api/target/debug/libwtime_c_api.so"
        diagnostics = []
        for name, library in (("rust", rust), ("goose", args.library)):
            directory = tmp / name
            diagnostics.append(compile_images(library, cases, directory, matrix))
            for client in clients:
                replay(directory, client, cases)
                check_matrix(directory, client, commands, results)
        assert diagnostics[0] == diagnostics[1], diagnostics


if __name__ == "__main__":
    main()
