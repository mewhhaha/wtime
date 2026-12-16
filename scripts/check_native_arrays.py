#!/usr/bin/env python3
"""Measure Linux x64 Store support for locked array, struct and equality scripts."""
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

from check_native_snapshots import c_snapshots
from check_native_scalars import ROOT, bindings, message, replay

# These hash-locked scripts use a single-line invocation syntax. Restrict
# the parser to that subset and require an exact command count.
CONST = r"\((i32|f32)\.const (-?(?:0x[\da-f_]+|\d+))\)"
ACTION = re.compile(r'\((assert_return|assert_trap) \(invoke "([^"]+)"((?: \([^()]*\))*)\)(.*)\)$')


def values(text):
    result = []
    while text:
        m = re.match(" " + CONST, text)
        if not m:
            ref = re.match(r" \(ref\.(null|host|extern|array|struct|i31|eq)(?: (any|extern|\d+))?\)", text)
            if not ref:
                raise ValueError(text)
            kind, value = ref.groups()
            if kind == "null":
                kind, value = value, "null"
            result.append({"type": kind + "ref", "value": value or "nonnull"})
            text = text[ref.end():]
            continue
        kind, token = m.groups()
        n = int(token, 0)
        bits = n & 0xffffffff if kind == "i32" else int.from_bytes(struct.pack("<f", n), "little")
        result.append({"type": kind, "value": str(bits)})
        text = text[m.end():]
    return result


def action(line, number, module, native_refs):
    if line.startswith("(invoke "):
        m = re.fullmatch(r'\(invoke "([^"]+)"((?: \([^()]*\))*)\)', line)
        if not m:
            raise ValueError(line)
        return {"type": "action", "line": number, "expected": [],
                "action": {"type": "invoke", "field": m[1],
                           "args": values(m[2])}}
    op, field, args, expected = ACTION.fullmatch(line).groups()
    cmd = {"type": op, "line": number, "action": {"type": "invoke", "field": field, "args": values(args)}}
    if op == "assert_trap":
        # The C call needs a result buffer of the right size even for
        # traps. Each trapped function here returns zero or one value.
        decl = next(s for s in module.splitlines() if f'(export "{field}")' in s)
        cmd["expected"] = [{}] if "(result " in decl else []
        reason = json.loads(expected)
        # Rust ABI 5 reports bounds failures in array operations, including
        # element segment reads, as trap 2. Compare the C-visible text.
        cmd["text"] = {
            "uninitialized element": "indirect call type mismatch",
            "null i31 reference": "indirect call type mismatch",
            "null reference": "indirect call type mismatch",
            "cast failure": "indirect call type mismatch",
            "null structure reference": "indirect call type mismatch",
            "null array reference": "indirect call type mismatch",
            "out of bounds array access": "out of bounds memory access",
            "out of bounds table access": "out of bounds memory access",
        }.get(reason, reason)
    elif not native_refs and expected in (" (ref.array)", " (ref.eq)", " (ref.struct)"):
        # The C ABI cannot expose a managed reference. This checks only
        # the boundary error. The interpreter checks the returned value.
        cmd.update(type="assert_c_error", expected=[{}],
                   text="unsupported non-scalar WebAssembly return value in C API")
    else:
        cmd["expected"] = values(expected)
    return cmd


def encode(cache, tmp, conf, *, native_refs=False):
    lock = json.loads((ROOT / "docs/architecture/corpus-lock.json").read_text())
    cases = []
    counts = Counter()
    scripts = r"array\w*|struct|ref_eq"
    if native_refs:
        scripts += r"|ref_test|ref_cast|br_on_cast|br_on_cast_fail|extern"
    for entry in lock["files"]:
        if not re.fullmatch(rf"spec/test/core/gc/(?:{scripts})\.wast", entry["path"]):
            continue
        path = cache / entry["path"]
        raw = path.read_bytes()
        if sha256(raw).hexdigest() != entry["sha256"]:
            raise ValueError(f"unlocked spec file {path}")
        src = raw.decode()
        commands = []
        for match in re.finditer(r"^\((?:module\b.*?^\)|assert_(?:invalid|malformed)\b.*?^\)|(?:invoke|assert_return|assert_trap) [^\n]*)", src, re.M | re.S):
            part = match.group()
            line = src.count("\n", 0, match.start()) + 1
            if part.startswith("(assert_malformed"):
                counts["malformed"] += 1
                continue
            if part.startswith("(assert_invalid"):
                counts["invalid"] += 1
                continue
            if part.startswith("(module"):
                module = part
                wat = tmp / f"{path.stem}-{line}.wat"
                wat.write_text(module)
                wasm = wat.with_suffix(".wasm")
                subprocess.run([conf, "encode", wat, "-o", wasm], check=True)
                cmd = {"type": "module", "filename": wasm.name, "line": line}
            else:
                cmd = action(part, line, module, native_refs)
            counts[cmd["type"]] += 1
            commands.append(cmd)
        file = tmp / path.with_suffix(".json").name
        file.write_text(json.dumps({"commands": commands}))
        cases.append(file)
    if native_refs:
        expected = dict(module=42, action=12, assert_return=371, assert_trap=114, invalid=40, malformed=1)
        if len(cases) != 14 or counts != expected:
            raise ValueError(counts)
        print("497 invocations in 42 modules. 40 invalid and 1 malformed WAT cases checked by the interpreter.")
        return cases
    expected = dict(module=31, action=1, assert_return=205, assert_c_error=21, assert_trap=85,
                    invalid=28, malformed=1)
    if len(cases) != 9 or counts != expected:
        raise ValueError(counts)
    print("312 invocations include 21 C reference return errors. 28 invalid and 1 malformed WAT cases excluded.")
    return cases


def check(path, cases, images, load=False):
    lib = bindings(path)
    err = c.c_void_p()
    engine = lib.wtime_engine_new(None, c.byref(err))
    if not engine:
        raise RuntimeError(message(lib, err))
    counts = Counter()
    try:
        for file in cases:
            counts.update(replay(lib, engine, file, images, load=load))
    finally:
        lib.wtime_engine_delete(engine)
    print(f'{path}: {len(images)}/31 compiled, {counts["passed"]}/312 actions, {counts["blocked"]} blocked')
    return len(images) == 31 and counts["passed"] == 312 and not counts["failures"]


def check_collections(tmp, conf, libraries, growth_mib=None):
    """Run on a fresh instance, then reuse it after collection and a trap."""
    commands = []

    def invoke(field, args=(), expected=(), trap=False):
        commands.append({"line": len(commands)+1, "type": "assert_trap" if trap else "assert_return",
                         "action": {"type": "invoke", "field": field, "args": args},
                         "text": "allocation too large", "expected": expected})

    for name in ("gc-roots", "gc-moving", "gc-continuation", "gc-growth"):
        wasm = tmp / f"{name}.wasm"
        subprocess.run([conf, "encode", ROOT / "tests/fixtures/c-api" / f"{name}.wat", "-o", wasm], check=True)
        commands.append({"type": "module", "filename": wasm.name, "line": len(commands)+1})
        if name == "gc-roots":
            for n in (1200000, 20000):
                invoke("run", [{"type": "i32", "value": str(n)}], [{"type": "i32", "value": str(2*n+44)}])
        elif name == "gc-growth":
            sizes = [5 << 20, 10 << 20, 65536]
            if growth_mib:
                sizes.insert(0, growth_mib << 20)
            for size in sizes:
                invoke("grow", [{"type": "i32", "value": str(size)}], [{"type": "i32", "value": "42"}])
                invoke("oversized", trap=True)
                invoke("check", expected=[{"type": "i32", "value": "5"}])
        elif name == "gc-continuation":
            for a, b in ((37, 5), (9, 123)):
                invoke("park", [{"type": "i32", "value": str(a)}])
                invoke("collect")
                invoke("bind", [{"type": "i32", "value": str(b)}])
                invoke("collect")
                invoke("finish", expected=[{"type": "i32", "value": str(a+b)}])
        else:
            invoke("_start")
            invoke("oversized", trap=True)
            invoke("_start")
    file = tmp / "moving.json"
    file.write_text(json.dumps({"commands": commands}))

    def exercise(path, images, load):
        lib = bindings(path)
        err = c.c_void_p()
        engine = lib.wtime_engine_new(None, c.byref(err))
        assert engine, message(lib, err)
        try:
            counts = replay(lib, engine, file, images, load=load)
            assert counts["passed"] == (27 if growth_mib else 24) and not counts["failures"], (path, counts)
        finally:
            lib.wtime_engine_delete(engine)

    for compiler in libraries:
        images = {}
        exercise(compiler, images, False)
        for host in libraries:
            exercise(host, images, True)
        c_snapshots([libraries[0], libraries[-1]], images[tmp / "gc-growth.wasm"], "gc-growth")
    print("Moving GC passed for nested roots, exceptions, suspended stacks, bound arguments and allocation recovery")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cache", type=Path, default=ROOT / ".cache")
    parser.add_argument("--conformance", type=Path, default=ROOT / "build/wtime-conformance")
    parser.add_argument("--library", type=Path, action="append", required=True)
    parser.add_argument("--exchange", action="store_true")
    parser.add_argument("--growth-mib", type=int, choices=(140, 1088),
                        help="also retain two arrays of this many MiB during --exchange")
    args = parser.parse_args()
    if args.growth_mib and not args.exchange:
        parser.error("--growth-mib requires --exchange")
    passed = True
    with tempfile.TemporaryDirectory() as tmp:
        cases = encode(args.cache, Path(tmp), args.conformance)
        if args.exchange:
            check_collections(Path(tmp), args.conformance, args.library, args.growth_mib)
        for path in args.library:
            images = {}
            print(f"Compiling with {path}")
            passed &= check(path, cases, images)
            if args.exchange and len(images) == 31:
                for host in args.library:
                    print(f"Loading {path} images with {host}")
                    passed &= check(host, cases, images, load=True)
    return int(not passed)


if __name__ == "__main__":
    raise SystemExit(main())
