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
    "table_size", "bulk-memory/table_copy", "bulk-memory/table_init", "call_indirect",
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


@c.CFUNCTYPE(c.c_void_p, c.c_void_p, c.POINTER(Val), c.c_size_t, c.POINTER(Val), c.c_size_t)
def constant(data, args, nargs, results, nresults):
    results[0] = Val(0, data or 0)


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
        ("linker_new", ptr, ptr, err),
        ("linker_define_func", ptr, ptr, c.c_char_p, c.c_char_p, ptr, size, ptr, size, ptr, ptr, ptr),
        ("linker_instantiate", ptr, ptr, ptr, ptr, err),
        ("linker_delete", None, ptr),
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
    trap = cmd["type"] in ("assert_trap", "assert_exhaustion")
    expected = cmd["expected"]
    results = (Val * len(expected))()
    err = lib.wtime_instance_call(store, instance, action["field"].encode(), args, len(args), results, len(results))
    text = message(lib, err)
    if trap:
        # Store ABI 5 uses the same indirect-call trap for a null
        # table entry and for a signature mismatch.
        wanted = {
            "uninitialized element": "indirect call type mismatch",
            "undefined element": "out of bounds table access",
        }.get(cmd["text"], cmd["text"])
        if text != wanted:
            return f'expected {wanted!r}, got {text!r}'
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


def register_constants(lib, engine, store, inst):
    # Both locked table scripts register the same five pure () -> i32
    # exports. The C linker takes host callbacks, so read each value from
    # the original instance and bind it without re-entering the library.
    err = c.c_void_p()
    linker = lib.wtime_linker_new(engine, c.byref(err))
    if not linker:
        raise RuntimeError(message(lib, err))
    try:
        for i in range(5):
            name = f"ef{i}".encode()
            v = Val()
            error = lib.wtime_instance_call(store, inst, name, None, 0, c.byref(v), 1)
            if error or v.kind != 0 or v.bits != i:
                raise RuntimeError((name, message(lib, error), v.kind, v.bits))
            error = lib.wtime_linker_define_func(linker, b"a", name, None, 0, c.byref(c.c_uint8(0)), 1,
                                                 constant, v.bits, None)
            if error:
                raise RuntimeError(message(lib, error))
        return linker
    except BaseException:
        lib.wtime_linker_delete(linker)
        raise


def replay(lib, engine, file, images, *, load):
    mod = store = inst = linker = None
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
                    if store and linker:
                        inst = lib.wtime_linker_instantiate(linker, store, mod, c.byref(err))
                    elif store:
                        inst = lib.wtime_instance_new(store, mod, c.byref(err))
                if not inst:
                    reason = message(lib, err)
                    failures[reason] += 1
                    first = first or (cmd["line"], cmd["filename"], reason)
                counts["modules"] += 1
            elif op == "register":
                if linker or cmd["as"] != "a" or file.stem not in ("table_copy", "table_init"):
                    raise ValueError(cmd)
                linker = register_constants(lib, engine, store, inst)
            elif op in ("action", "assert_return", "assert_trap", "assert_exhaustion"):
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
        lib.wtime_linker_delete(linker)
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
    if (counts["actions"], counts["modules"]) != (20258, 256):
        raise SystemExit("unexpected native test count")
    if not load and (counts["invalid"], counts["excluded"]) != (398, 97):
        raise SystemExit("unexpected validation case count")
    return not counts["failures"] and counts["passed"] == counts["actions"]


TABLE_SUITES = ("call_indirect", "table_grow", "table_size", "bulk-memory/table_copy", "bulk-memory/table_init")


def audit_tables(path, cases, gc_module):
    """Count all original valid modules including unsupported C signatures."""
    lib = bindings(path)
    err = c.c_void_p()
    engine = lib.wtime_engine_new(None, c.byref(err))
    if not engine:
        raise SystemExit(message(lib, err))
    total = compiled = 0
    try:
        for file in cases:
            inputs = [(cmd["line"], file.parent / cmd["filename"])
                      for cmd in json.loads(file.read_text())["commands"] if cmd["type"] == "module"]
            if file.stem == "table_init":
                inputs.append(("GC array identity", gc_module))
            failures = []
            for line, wasm in inputs:
                raw = wasm.read_bytes()
                mod = lib.wtime_module_new(engine, raw, len(raw), c.byref(err))
                if not mod:
                    failures.append((line, message(lib, err)))
                else:
                    lib.wtime_module_delete(mod)
            total += len(inputs)
            compiled += len(inputs) - len(failures)
            print(f"{file.stem}: compiled {len(inputs)-len(failures)}/{len(inputs)}, failures {failures}")
    finally:
        lib.wtime_engine_delete(engine)
    print(f"{path}: compiled {compiled}/{total} valid table modules (module creation only)")
    return total == compiled == 105


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--library", type=Path, action="append", required=True)
    parser.add_argument("--cache", type=Path, default=ROOT / ".cache")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--audit-tables", action="store_true", help="check valid table module creation only")
    parser.add_argument("--conformance", type=Path, default=ROOT / "build/wtime-conformance",
                        help="encode the GC table module for --audit-tables")
    mode.add_argument("--exchange", action="store_true", help="also load every producer's images on every host")
    args = parser.parse_args()
    lock = json.loads((ROOT / "docs/architecture/corpus-lock.json").read_text())
    hashes = {f["path"]: f["sha256"] for f in lock["files"]}
    with tempfile.TemporaryDirectory() as tmp:
        cases = []
        gc_module = Path(tmp) / "array.wasm"
        for suite in (TABLE_SUITES if args.audit_tables else SUITES):
            name = f"spec/test/core/{suite}.wast"
            source = args.cache / name
            if sha256(source.read_bytes()).hexdigest() != hashes[name]:
                raise SystemExit(f"unlocked spec file {source}")
            if suite == "bulk-memory/table_init":
                # WABT cannot encode the final arrayref/array.new_default
                # module. Verify the complete file hash before splitting.
                prefix, marker, gc = source.read_bytes().partition(b";; Test that element segments are not re-evaluated")
                if not marker or gc.count(b"(module") != 1 or gc.count(b"(invoke") != 1:
                    raise SystemExit("unexpected GC table_init tail")
                source = Path(tmp) / source.name
                source.write_bytes(prefix)
                if args.audit_tables:
                    wat = gc_module.with_suffix(".wat")
                    wat.write_bytes(gc[gc.index(b"(module"):gc.index(b"(assert_return")])
                    subprocess.run([args.conformance, "encode", wat, "-o", gc_module], check=True)
                else:
                    print("table_init: 1 GC module and 1 array identity action excluded from native replay")
            out = Path(tmp) / (source.stem + ".json")
            subprocess.run(["wast2json", source, "-o", out], check=True)
            cases.append(out)
        failed = False
        for path in args.library:
            print(f"Compiling with {path}")
            if args.audit_tables:
                if not audit_tables(path, cases, gc_module):
                    failed = True
                continue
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
