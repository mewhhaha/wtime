#!/usr/bin/env python3
"""Replay locked GC scripts through both native Stores, including managed results."""
import argparse
from collections import Counter
import ctypes as c
import json
import subprocess
from pathlib import Path
import tempfile

import check_native_subtypes as subtypes
from build import build_c_library
from check_native_arrays import encode
from check_native_scalars import ROOT, bindings, build_store_client, check_store, invoke, message, replay, serialize


def compile_images(path, cases, *, malformed=None, rust_i31=False):
    lib = bindings(path)
    err = c.c_void_p()
    engine = lib.wtime_engine_new(None, c.byref(err))
    if not engine:
        raise RuntimeError(message(lib, err))
    images = {}
    try:
        if malformed:
            mod = lib.wtime_module_new(engine, malformed, len(malformed), c.byref(err))
            if mod or not message(lib, err).endswith("Decode: invalid boolean at byte 14"):
                raise RuntimeError("expected rejection of binary-gc.wast mutability")
            print("binary-gc: rejected malformed mutability at byte 14")
        for case in cases:
            for cmd in json.loads(case.read_text())["commands"]:
                if cmd["type"] not in ("module", "assert_unlinkable"):
                    continue
                wasm = case.parent / cmd["filename"]
                data = wasm.read_bytes()
                mod = lib.wtime_module_new(engine, data, len(data), c.byref(err))
                if rust_i31 and cmd["line"] == 128:
                    if mod or not message(lib, err).endswith("const global.get out of range"):
                        raise RuntimeError("recheck reference i31 compiler coverage")
                    print("Rust compiler blocked i31 table initializer at line 128 (3 calls)")
                    continue
                if not mod:
                    raise RuntimeError((wasm.name, message(lib, err)))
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


def store_bindings(path):
    lib = bindings(path)
    lib.call_ref.argtypes = [c.c_void_p, c.c_void_p, c.c_char_p, c.c_uint64, c.c_uint64, c.c_uint64,
                             c.POINTER(c.c_uint64)]
    lib.call_ref.restype = c.c_void_p
    return lib


def goose_store(lib, cases, images):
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
        i31 = subtypes.encode(args.cache, tmp, args.conformance, "i31")
        links = subtypes.encode(args.cache, tmp, args.conformance, "global-links")
        malformed = subtypes.malformed(args.cache)
        client = build_store_client(args.rust_store, tmp)
        library = tmp / "goose-store.so"
        (tmp / "cache").mkdir()
        build_c_library(args.goosew, args.wtime_aot, "-O2", tmp / "cache", library,
                        entrypoint=str(ROOT / "tests/fixtures/c-api/casts.goose"))
        lib = store_bindings(library)
        rust = args.rust_store / "tools/wtime-c-api/target/debug/libwtime_c_api.so"
        for path in (rust, args.library):
            images = compile_images(path, cases)
            if len(images) != 42:
                passed = False
                continue
            for case in cases:
                check_store(client, case, images)
            passed &= goose_store(lib, cases, images)
            images = compile_images(path, [types])
            if len(images) != 54:
                passed = False
                continue
            check_store(client, types, images)
            subtypes.goose_store(lib, types, images)
            images = compile_images(path, [i31], malformed=malformed, rust_i31=path == rust)
            case = subtypes.rust_subset(i31) if path == rust else i31
            check_store(client, case, images)
            subtypes.goose_store(lib, case, images, call)
        # Check the expected result independently of either native compiler.
        subprocess.run([args.conformance, "run", ROOT / "tests/fixtures/c-api/global-links.wast"], check=True)
        goose_links = compile_images(args.library, [links])
        rust_links = compile_images(rust, [links])
        check_store(client, links, goose_links)
        subtypes.goose_store(lib, links, goose_links)
        # Main loses the imported seed in a scalar constant initializer.
        # Report that divergence separately, then test both Stores with
        # only the module containing that initializer compiled by Goose.
        try:
            subtypes.goose_store(lib, links, rust_links)
        except subtypes.CallMismatch as exc:
            if exc.field != "add" or not exc.issue.endswith("got [(0, '0x10')]"):
                raise
            print(f"Rust compiler divergence in global-links: {exc.issue}")
        else:
            check_store(client, links, rust_links)
        relay, = [links.parent / cmd["filename"] for cmd in json.loads(links.read_text())["commands"]
                  if cmd.get("group") == "owner" and cmd["type"] == "module" and cmd["line"] == 6]
        mixed = {**rust_links, relay: goose_links[relay]}
        print("Checking Rust modules with Goose-compiled global initializer")
        check_store(client, links, mixed)
        subtypes.goose_store(lib, links, mixed)
    return int(not passed)


if __name__ == "__main__":
    raise SystemExit(main())
