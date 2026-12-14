#!/usr/bin/env python3
"""Replay scalar spec actions through the public native Store C interface."""
import argparse
from collections import Counter
import ctypes as c
from hashlib import sha256
import json
from pathlib import Path
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
SUITES = (
    "f32", "f64", "f32_cmp", "f64_cmp", "f32_bitwise", "f64_bitwise",
    "float_misc", "float_exprs", "float_literals", "float_memory", "conversions",
    "i32", "i64", "bulk-memory/memory_copy", "bulk-memory/memory_fill",
)
KINDS = ("i32", "i64", "f32", "f64")


class Bytes(c.Structure):
    _fields_ = [("data", c.c_void_p), ("len", c.c_size_t)]


class Val(c.Structure):
    # Keep raw payloads intact, including signaling NaNs and signed zeros.
    _fields_ = [("kind", c.c_uint8), ("bits", c.c_uint64)]

    def matches(self, expected):
        if self.kind != KINDS.index(expected["type"]):
            return False
        width = 64 if self.kind & 1 else 32
        bits = self.bits & ((1 << width) - 1)
        value = expected["value"]
        if value in ("nan:arithmetic", "nan:canonical"):
            magnitude = bits & ((1 << (width - 1)) - 1)
            quiet = 0x7fc00000 if width == 32 else 0x7ff8000000000000
            return magnitude == quiet if value == "nan:canonical" else magnitude >= quiet
        return bits == int(value)


def bindings(path):
    lib = c.CDLL(str(path.resolve()))
    ptr = c.c_void_p
    size = c.c_size_t
    err = c.POINTER(ptr)
    for name, result, *args in (
        ("error_message", c.c_char_p, ptr),
        ("engine_new", ptr, ptr, err),
        ("store_new", ptr, ptr, err),
        ("module_new", ptr, ptr, c.c_char_p, size, err),
        ("module_serialize", ptr, ptr, c.POINTER(Bytes)),
        ("module_deserialize", ptr, ptr, c.c_char_p, size, err),
        ("bytes_delete", None, c.POINTER(Bytes)),
        ("instance_new", ptr, ptr, ptr, err),
        ("instance_call", ptr, ptr, ptr, c.c_char_p, ptr, size, ptr, size),
        *((name + "_delete", None, ptr) for name in ("error", "engine", "store", "module", "instance")),
    ):
        fn = getattr(lib, "wtime_" + name)
        fn.argtypes = args
        fn.restype = result
    return lib


def message(lib, err):
    if not err:
        return None
    text = lib.wtime_error_message(err).decode()
    lib.wtime_error_delete(err)
    return text


def invoke(lib, store, instance, cmd):
    action = cmd["action"]
    if action["type"] != "invoke" or "module" in action:
        raise ValueError(action)
    params = [Val(KINDS.index(a["type"]), int(a["value"])) for a in action["args"]]
    args = (Val * len(params))(*params)
    trap = cmd["type"] == "assert_trap"
    expected = cmd["expected"]
    results = (Val * len(expected))()
    err = lib.wtime_instance_call(store, instance, action["field"].encode(), args, len(args), results, len(results))
    text = message(lib, err)
    if trap:
        if text != cmd["text"]:
            return f'expected {cmd["text"]!r}, got {text!r}'
    elif text:
        return text
    elif not all(v.matches(e) for v, e in zip(results, expected)):
        return f"expected {expected}, got {[(v.kind, hex(v.bits)) for v in results]}"
    return None


def serialize(lib, mod):
    buf = Bytes()
    error = lib.wtime_module_serialize(mod, c.byref(buf))
    if error:
        raise RuntimeError(message(lib, error))
    try:
        return c.string_at(buf.data, buf.len)
    finally:
        lib.wtime_bytes_delete(c.byref(buf))


def replay(lib, engine, file, images, *, load):
    mod = store = inst = None
    err = c.c_void_p()
    counts = Counter()
    failures = Counter()
    first = None
    try:
        for cmd in json.loads(file.read_text())["commands"]:
            op = cmd["type"]
            if op in ("assert_invalid", "assert_malformed"):
                if load:
                    continue
                if cmd["module_type"] == "text":
                    # The C module loader accepts binary Wasm only.
                    counts["excluded"] += 1
                    continue
                raw = (file.parent / cmd["filename"]).read_bytes()
                bad = lib.wtime_module_new(engine, raw, len(raw), c.byref(err))
                reason = message(lib, err)
                lib.wtime_module_delete(bad)
                counts["invalid"] += 1
                if bad or not reason:
                    first = first or (cmd["line"], cmd["filename"], "expected rejection")
                    failures["failed to reject invalid module"] += 1
                else:
                    counts["rejected"] += 1
                continue
            if op == "module":
                lib.wtime_instance_delete(inst)
                lib.wtime_store_delete(store)
                lib.wtime_module_delete(mod)
                mod = store = inst = None
                path = file.parent / cmd["filename"]
                if load:
                    # Only use images just compiled in this process.
                    data = images[path]
                    mod = lib.wtime_module_deserialize(engine, data, len(data), c.byref(err))
                else:
                    raw = path.read_bytes()
                    mod = lib.wtime_module_new(engine, raw, len(raw), c.byref(err))
                    if mod and images is not None:
                        images[path] = serialize(lib, mod)
                if mod:
                    store = lib.wtime_store_new(engine, c.byref(err))
                    if store:
                        inst = lib.wtime_instance_new(store, mod, c.byref(err))
                if not inst:
                    reason = message(lib, err)
                    failures[reason] += 1
                    first = first or (cmd["line"], cmd["filename"], reason)
                counts["modules"] += 1
            elif op in ("action", "assert_return", "assert_trap"):
                counts["actions"] += 1
                if not inst:
                    counts["blocked"] += 1
                    continue
                issue = invoke(lib, store, inst, cmd)
                if issue:
                    first = first or (cmd["line"], cmd["action"]["field"], issue)
                    failures[issue] += 1
                else:
                    counts["passed"] += 1
            else:
                raise ValueError(cmd)
    finally:
        lib.wtime_instance_delete(inst)
        lib.wtime_store_delete(store)
        lib.wtime_module_delete(mod)
    print(f'{file.stem}: {counts["passed"]}/{counts["actions"]} actions in {counts["modules"]} module(s)')
    if failures:
        print(f"  first failure {first}, most common {failures.most_common(3)}")
        counts["failures"] = sum(failures.values())
    return counts


def check(path, cases, images, *, load=False):
    lib = bindings(path)
    err = c.c_void_p()
    engine = lib.wtime_engine_new(None, c.byref(err))
    if not engine:
        raise SystemExit(message(lib, err))
    counts = Counter()
    try:
        for file in cases:
            counts.update(replay(lib, engine, file, images, load=load))
    finally:
        lib.wtime_engine_delete(engine)
    print(f'{counts["passed"]}/{counts["actions"]} actions in {counts["modules"]} modules, '
          f'{counts["blocked"]} blocked')
    if not load:
        print(f'{counts["rejected"]}/{counts["invalid"]} invalid binaries rejected, '
              f'{counts["excluded"]} text-only cases excluded')
    # A missing input or a change to the encoder must not reduce coverage.
    if (counts["actions"], counts["modules"]) != (17731, 160):
        raise SystemExit("unexpected native test count")
    if not load and (counts["invalid"], counts["excluded"]) != (305, 86):
        raise SystemExit("unexpected validation case count")
    return not counts["failures"] and counts["passed"] == counts["actions"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--library", type=Path, action="append", required=True)
    parser.add_argument("--cache", type=Path, default=ROOT / ".cache")
    parser.add_argument("--exchange", action="store_true", help="also load every producer's images on every host")
    args = parser.parse_args()
    lock = json.loads((ROOT / "docs/architecture/corpus-lock.json").read_text())
    hashes = {f["path"]: f["sha256"] for f in lock["files"]}
    with tempfile.TemporaryDirectory() as tmp:
        cases = []
        for suite in SUITES:
            name = f"spec/test/core/{suite}.wast"
            source = args.cache / name
            if sha256(source.read_bytes()).hexdigest() != hashes[name]:
                raise SystemExit(f"unlocked spec file {source}")
            out = Path(tmp) / (source.stem + ".json")
            subprocess.run(["wast2json", source, "-o", out], check=True)
            cases.append(out)
        failed = False
        for path in args.library:
            print(f"Compiling with {path}")
            images = {} if args.exchange else None
            if not check(path, cases, images):
                failed = True
                if args.exchange:
                    print("Skipping image exchange for this failed producer")
                continue
            if args.exchange:
                for host in args.library:
                    print(f"Loading {path} images with {host}")
                    if not check(host, cases, images, load=True):
                        failed = True
        return int(failed)


if __name__ == "__main__":
    raise SystemExit(main())
