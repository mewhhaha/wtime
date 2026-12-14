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

from check_native_scalars import ROOT, bindings, message, replay

# These hash-locked scripts use a single-line invocation syntax. Restrict
# the parser to that subset and require an exact command count.
CONST = r"\((i32|f32)\.const (-?(?:0x[\da-f]+|\d+))\)"
ACTION = re.compile(r'\((assert_return|assert_trap) \(invoke "([^"]+)"((?: \([^()]*\))*)\)(.*)\)$')


def values(text):
    result = []
    while text:
        m = re.match(" " + CONST, text)
        if not m:
            raise ValueError(text)
        kind, token = m.groups()
        n = int(token, 0)
        bits = n & 0xffffffff if kind == "i32" else int.from_bytes(struct.pack("<f", n), "little")
        result.append({"type": kind, "value": str(bits)})
        text = text[m.end():]
    return result


def action(line, number, module):
    if line.startswith("(invoke "):
        # The equality script initializes its table before the assertions.
        if line != '(invoke "init")':
            raise ValueError(line)
        return {"type": "action", "line": number, "expected": [],
                "action": {"type": "invoke", "field": "init", "args": []}}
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
            "null structure reference": "indirect call type mismatch",
            "null array reference": "indirect call type mismatch",
            "out of bounds array access": "out of bounds memory access",
            "out of bounds table access": "out of bounds memory access",
        }.get(reason, reason)
    elif expected in (" (ref.array)", " (ref.eq)", " (ref.struct)"):
        # The C ABI cannot expose a managed reference. This checks only
        # the boundary error. The interpreter checks the returned value.
        cmd.update(type="assert_c_error", expected=[{}],
                   text="unsupported non-scalar WebAssembly return value in C API")
    else:
        cmd["expected"] = values(expected)
    return cmd


def encode(cache, tmp, conf):
    lock = json.loads((ROOT / "docs/architecture/corpus-lock.json").read_text())
    cases = []
    counts = Counter()
    for entry in lock["files"]:
        if not re.fullmatch(r"spec/test/core/gc/(?:array\w*|struct|ref_eq)\.wast", entry["path"]):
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
                cmd = action(part, line, module)
            counts[cmd["type"]] += 1
            commands.append(cmd)
        file = tmp / path.with_suffix(".json").name
        file.write_text(json.dumps({"commands": commands}))
        cases.append(file)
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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cache", type=Path, default=ROOT / ".cache")
    parser.add_argument("--conformance", type=Path, default=ROOT / "build/wtime-conformance")
    parser.add_argument("--library", type=Path, action="append", required=True)
    parser.add_argument("--exchange", action="store_true")
    args = parser.parse_args()
    passed = True
    with tempfile.TemporaryDirectory() as tmp:
        cases = encode(args.cache, Path(tmp), args.conformance)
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
