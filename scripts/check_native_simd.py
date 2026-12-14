"""Replay the locked SIMD scripts with native ABI 5 value buffers."""
import argparse
from collections import Counter
import ctypes as c
from hashlib import sha256
import json
from pathlib import Path
import subprocess
import tempfile

from build import build_c_library
from check_native_scalars import ROOT, KINDS, Val, bindings, build_store_client, message, replay, serialize

TYPES = (*KINDS, "v128")


def simd_bindings(path):
    lib = bindings(path)
    lib.call_simd.argtypes = [c.c_void_p, c.c_void_p, c.c_char_p, c.c_char_p,
                              c.c_uint64, c.c_uint64, c.c_void_p, c.c_void_p]
    lib.call_simd.restype = c.c_void_p
    lib.link_vectors.argtypes = [c.c_void_p, c.c_void_p, c.POINTER(c.c_void_p), c.c_void_p, c.c_char_p]
    lib.link_vectors.restype = c.c_void_p
    return lib


def pack(val):
    if val["type"] != "v128":
        return int(val["value"]).to_bytes(8, "little")
    width = int(val["lane_type"][1:]) // 8
    return b"".join(int(x).to_bytes(width, "little") for x in val["value"])


def matches(raw, expected):
    kind = expected["type"]
    if kind != "v128":
        return Val(KINDS.index(kind), int.from_bytes(raw, "little")).matches(expected)
    lane = expected["lane_type"]
    width = int(lane[1:]) // 8
    for i, wanted in enumerate(expected["value"]):
        bits = int.from_bytes(raw[i*width:(i+1)*width], "little")
        if lane.startswith("f"):
            if not Val(KINDS.index(lane), bits).matches({"type": lane, "value": wanted}):
                return False
        elif bits != int(wanted):
            return False
    return True


def expected_results(cmd):
    # WABT lists alternate complete vectors for relaxed instructions.
    if "either" in cmd:
        return [cmd["either"][0]]
    return cmd["expected"]


def check_value(cmd, raw, value):
    return any(matches(raw, v) for v in cmd.get("either", [value]))


def invoke(lib, store, inst, cmd):
    action = cmd["action"]
    params = action["args"]
    expected = expected_results(cmd)
    signature = bytes(TYPES.index(v["type"]) for v in params + expected)
    args = b"".join(pack(v) for v in params)
    output = c.create_string_buffer(16*len(expected) + 1)
    err = lib.call_simd(store, inst, action["field"].encode(), signature,
                        len(params), len(expected), args, output)
    issue = message(lib, err)
    if cmd["type"] == "assert_trap":
        if issue != cmd["text"]:
            return f'expected {cmd["text"]!r}, got {issue!r}'
    elif issue:
        return issue
    else:
        pos = 0
        for value in expected:
            end = pos + (16 if value["type"] == "v128" else 8)
            raw = output.raw[pos:end]
            if not check_value(cmd, raw, value):
                return f"expected {value}, got {raw.hex()}"
            pos = end


def encode(cache, tmp, suite="simd"):
    lock = json.loads((ROOT / "docs/architecture/corpus-lock.json").read_text())
    cases = []
    for item in lock["files"]:
        if not item["path"].startswith(f"spec/test/core/{suite}/"):
            continue
        source = cache / item["path"]
        if sha256(source.read_bytes()).hexdigest() != item["sha256"]:
            raise ValueError(f"unlocked spec file {source}")
        out = tmp / (source.stem + ".json")
        subprocess.run(["wast2json", "--enable-all", source, "-o", out], check=True)
        cases.append(out)
    assert len(cases) == (59 if suite == "simd" else 7)
    return cases


def compile_images(path, cases):
    lib = bindings(path)
    err = c.c_void_p()
    engine = lib.wtime_engine_new(None, c.byref(err))
    assert engine, message(lib, err)
    images = {}
    rejected = Counter()
    try:
        for case in cases:
            for cmd in json.loads(case.read_text())["commands"]:
                if cmd["type"] not in ("module", "assert_invalid", "assert_malformed"):
                    continue
                if cmd.get("module_type") == "text":
                    rejected["text excluded"] += 1
                    continue
                wasm = case.parent / cmd["filename"]
                raw = wasm.read_bytes()
                mod = lib.wtime_module_new(engine, raw, len(raw), c.byref(err))
                try:
                    if cmd["type"] != "module":
                        assert not mod and message(lib, err), (path, cmd)
                        rejected["invalid"] += 1
                    else:
                        assert mod, (path, cmd, message(lib, err))
                        images[wasm] = serialize(lib, mod)
                finally:
                    lib.wtime_module_delete(mod)
    finally:
        lib.wtime_engine_delete(engine)
    print(f"{path} compiled {len(images)} modules, rejected {rejected['invalid']} binaries, "
          f"excluded {rejected['text excluded']} text cases")
    return images, rejected


def rust_replay(client, case, images):
    lines = []
    actions = []
    for cmd in json.loads(case.read_text())["commands"]:
        if cmd["type"] == "module":
            path = case.parent / cmd["filename"]
            dest = path.with_suffix(".cwasm")
            dest.write_bytes(images[path])
            lines.append("module\t" + dest.name)
        elif cmd["type"] == "register":
            lines.append("register\t" + cmd["as"])
        elif "action" in cmd:
            action = cmd["action"]
            args = [v["type"] + ":" + str(int.from_bytes(pack(v), "little")) for v in action["args"]]
            lines.append("\t".join(["invoke", action["field"], str(len(expected_results(cmd))), *args]))
            actions.append(cmd)
    p = subprocess.run([client], cwd=case.parent, input="\n".join(lines)+"\n", text=True,
                       stdout=subprocess.PIPE, check=True, timeout=60)
    for result, cmd in zip(p.stdout.splitlines(), actions, strict=True):
        if cmd["type"] == "assert_trap":
            assert result == "trap " + cmd["text"], (case.name, cmd["line"], result)
            continue
        ok, *values = result.split()
        assert ok == "ok", (case.name, cmd["line"], result)
        for word, value in zip(values, expected_results(cmd), strict=True):
            kind, bits = word.split(":")
            raw = int(bits).to_bytes(16 if kind == "v128" else 8, "little")
            assert kind == value["type"] and check_value(cmd, raw, value), (case.name, cmd["line"], word, value)
    return len(actions)


def link_globals(lib, engine, case, images):
    err = c.c_void_p()
    store = lib.wtime_store_new(engine, c.byref(err))
    instances = []
    modules = []
    try:
        for cmd in json.loads(case.read_text())["commands"]:
            if cmd["type"] == "register":
                group = cmd["as"].encode()
                continue
            data = images[case.parent / cmd["filename"]]
            mod = lib.wtime_module_deserialize(engine, data, len(data), c.byref(err))
            assert mod, message(lib, err)
            modules.append(mod)
            if not instances:
                inst = lib.wtime_instance_new(store, mod, c.byref(err))
            else:
                inst = lib.link_vectors(store, mod, c.byref(err), instances[0], group)
            assert inst, message(lib, err)
            instances.append(inst)
        assert len(instances) == 2
    finally:
        for inst in instances:
            lib.wtime_instance_delete(inst)
        for mod in modules:
            lib.wtime_module_delete(mod)
        lib.wtime_store_delete(store)


def exchange(lib, client, cases, images):
    err = c.c_void_p()
    engine = lib.wtime_engine_new(None, c.byref(err))
    counts = Counter()
    reference = 0
    try:
        for case in cases:
            reference += rust_replay(client, case, images)
            if case.stem == "simd_linking":
                link_globals(lib, engine, case, images)
                counts["modules"] += 2
            else:
                counts.update(replay(lib, engine, case, images, load=True, call=invoke))
    finally:
        lib.wtime_engine_delete(engine)
    print(f"Rust Store passed {reference} actions. Goose Store passed {counts['passed']} "
          f"of {counts['actions']} with {counts['modules']} modules.")
    assert counts["modules"] == len(images) and not counts["failures"]
    assert counts["passed"] == counts["actions"] == reference
    return reference


def named_memories(path, data):
    """Use public C exports to distinguish two independent memory descriptors."""
    lib = bindings(path)
    for fn in (lib.wtime_instance_memory_read, lib.wtime_instance_memory_write):
        fn.argtypes = [c.c_void_p, c.c_void_p, c.c_char_p, c.c_size_t, c.c_void_p, c.c_size_t]
        fn.restype = c.c_void_p
    err = c.c_void_p()
    engine = lib.wtime_engine_new(None, c.byref(err))
    assert engine, message(lib, err)
    store = lib.wtime_store_new(engine, c.byref(err))
    mod = lib.wtime_module_deserialize(engine, data, len(data), c.byref(err))
    assert mod, message(lib, err)
    inst = lib.wtime_instance_new(store, mod, c.byref(err))
    assert inst, message(lib, err)
    try:
        error = lib.wtime_instance_memory_write(store, inst, b"second", 0, b"\x7f", 1)
        assert not error, message(lib, error)
        for name, value in ((b"first", 9), (b"second", 127)):
            byte = c.c_uint8()
            error = lib.wtime_instance_memory_read(store, inst, name, 0, c.byref(byte), 1)
            assert not error, message(lib, error)
            assert byte.value == value, (name, value, byte.value)
        result = Val()
        error = lib.wtime_instance_call(store, inst, b"read", None, 0, c.byref(result), 1)
        assert message(lib, error) == "unsupported non-scalar WebAssembly return value in C API"
        print(f"{path} passed named memories and the public vector result error")
    finally:
        lib.wtime_instance_delete(inst)
        lib.wtime_store_delete(store)
        lib.wtime_module_delete(mod)
        lib.wtime_engine_delete(engine)


def standalone(tmp, compilers):
    wasm = tmp / "vector-start.wasm"
    subprocess.run(["wat2wasm", ROOT / "tests/fixtures/c-api/vector-start.wat", "-o", wasm], check=True)
    for i, compiler in enumerate(compilers):
        out = tmp / f"vector-{i}.elf"
        subprocess.run([compiler, wasm, "--backend", "x64", "-o", out], check=True, timeout=30)
        out.chmod(0o700)
        subprocess.run([out], check=True, timeout=15)
        print(f"{compiler} passed standalone vector and scalar globals")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cache", type=Path, default=ROOT / ".cache")
    parser.add_argument("--rust-store", type=Path, required=True)
    parser.add_argument("--library", type=Path, default=ROOT / "build/libwtime_c_api.so")
    parser.add_argument("--goosew", default="goosew")
    parser.add_argument("--wtime-aot", required=True)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as work:
        tmp = Path(work)
        standalone(tmp, (args.wtime_aot, args.library.parent / "wtime-aot"))
        cases = encode(args.cache, tmp)
        relaxed = encode(args.cache, tmp, "relaxed-simd")
        extra = tmp / "additional.json"
        subprocess.run(["wast2json", "--enable-all", ROOT / "tests/fixtures/c-api/simd.wast",
                        "-o", extra], check=True)
        client = build_store_client(args.rust_store, tmp, "simd")
        bridge = tmp / "simd.so"
        (tmp / "cache").mkdir()
        build_c_library(args.goosew, args.wtime_aot, "-O2", tmp / "cache", bridge,
                        entrypoint=str(ROOT / "tests/fixtures/c-api/simd.goose"))
        lib = simd_bindings(bridge)
        rust = args.rust_store / "tools/wtime-c-api/target/debug/libwtime_c_api.so"
        for producer in (rust, args.library):
            images, rejected = compile_images(producer, cases)
            assert len(images) == 474 and rejected == {"invalid": 669, "text excluded": 511}
            passed = exchange(lib, client, cases, images)
            assert passed == 24335
            images, _ = compile_images(producer, relaxed)
            passed = exchange(lib, client, relaxed, images)
            assert len(images) == 8 and passed == 70
            images, _ = compile_images(producer, [extra])
            passed = exchange(lib, client, [extra], images)
            assert len(images) == 3 and passed == 12
            for host in (rust, args.library):
                named_memories(host, images[tmp / "additional.0.wasm"])


if __name__ == "__main__":
    main()
