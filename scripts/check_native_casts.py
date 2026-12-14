#!/usr/bin/env python3
"""Replay locked GC scripts through both native Stores, including managed results."""
import argparse
from collections import Counter
import ctypes as c
import json
from pathlib import Path
import tempfile

import check_native_subtypes as subtypes
from build import build_c_library
from check_native_arrays import encode
from check_native_scalars import ROOT, bindings, build_store_client, check_store, invoke, message, replay, serialize


def compile_images(path, cases):
    lib = bindings(path)
    err = c.c_void_p()
    engine = lib.wtime_engine_new(None, c.byref(err))
    if not engine:
        raise RuntimeError(message(lib, err))
    images = {}
    try:
        for case in cases:
            for cmd in json.loads(case.read_text())["commands"]:
                if cmd["type"] not in ("module", "assert_unlinkable"):
                    continue
                wasm = case.parent / cmd["filename"]
                data = wasm.read_bytes()
                mod = lib.wtime_module_new(engine, data, len(data), c.byref(err))
                if not mod:
                    print(wasm.name, message(lib, err))
                    continue
                images[wasm] = serialize(lib, mod)
                lib.wtime_module_delete(mod)
    finally:
        lib.wtime_engine_delete(engine)
    print(f"{path}: {len(images)} compiled")
    return images


def call(lib, store, inst, cmd):
    action = cmd["action"]
    args, expected = action["args"], cmd["expected"]
    if not any(v.get("type", "").endswith("ref") for v in args + expected):
        return invoke(lib, store, inst, cmd)
    kind = 0
    words = [0, 0]
    for i, arg in enumerate(args):
        if arg["value"] == "null":
            continue
        kind = {"i32": 0, "externref": 1, "hostref": 2}[arg["type"]]
        words[i] = int(arg["value"])
    result = (c.c_uint64 * 2)()
    err = lib.call_ref(store, inst, action["field"].encode(), kind, *words, result)
    if err:
        return message(lib, err)
    if not expected:
        return None
    tag, identity = result
    actual = ("null", "externref", "hostref", "extern_i31", "i31ref", "structref", "arrayref")[tag]
    want, value = expected[0]["type"], expected[0]["value"]
    if value == "null":
        ok = tag == 0
    elif value == "nonnull":
        ok = actual == want or (want == "externref" and tag in (1, 3, 5, 6)) or (
            want == "eqref" and tag in (4, 5, 6))
    else:
        ok = actual == want and identity == int(value)
    if not ok:
        return f"expected {want}:{value}, got {actual}:{identity}"
    return None


def goose_store(path, cases, images):
    lib = bindings(path)
    lib.call_ref.argtypes = [c.c_void_p, c.c_void_p, c.c_char_p, c.c_uint64, c.c_uint64, c.c_uint64,
                             c.POINTER(c.c_uint64)]
    lib.call_ref.restype = c.c_void_p
    err = c.c_void_p()
    engine = lib.wtime_engine_new(None, c.byref(err))
    if not engine:
        raise RuntimeError(message(lib, err))
    counts = Counter()
    try:
        for case in cases:
            counts.update(replay(lib, engine, case, images, load=True, call=call))
    finally:
        lib.wtime_engine_delete(engine)
    print(f'Goose Store passed {counts["passed"]}/497 GC actions')
    return counts["passed"] == 497 and not counts["failures"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cache", type=Path, default=ROOT / ".cache")
    parser.add_argument("--conformance", type=Path, default=ROOT / "build/wtime-conformance")
    parser.add_argument("--library", type=Path, default=ROOT / "build/libwtime_c_api.so")
    parser.add_argument("--rust-store", type=Path, required=True)
    parser.add_argument("--goosew", default="goosew")
    parser.add_argument("--wtime-aot", required=True)
    args = parser.parse_args()
    passed = True
    with tempfile.TemporaryDirectory() as work:
        tmp = Path(work)
        cases = encode(args.cache, tmp, args.conformance, native_refs=True)
        types = subtypes.encode(args.cache, tmp, args.conformance)
        client = build_store_client(args.rust_store, tmp)
        library = tmp / "goose-store.so"
        (tmp / "cache").mkdir()
        build_c_library(args.goosew, args.wtime_aot, "-O2", tmp / "cache", library,
                        entrypoint=str(ROOT / "tests/fixtures/c-api/casts.goose"))
        for path in (args.rust_store / "tools/wtime-c-api/target/debug/libwtime_c_api.so", args.library):
            images = compile_images(path, cases)
            if len(images) != 42:
                passed = False
                continue
            for case in cases:
                check_store(client, case, images)
            passed &= goose_store(library, cases, images)
            images = compile_images(path, [types])
            if len(images) != 54:
                passed = False
                continue
            check_store(client, types, images)
            subtypes.goose_store(library, types, images)
    return int(not passed)


if __name__ == "__main__":
    raise SystemExit(main())
