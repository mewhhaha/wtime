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
from test import build_linux_test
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


def store_replay(client, case, images):
    goose = client.suffix == ".elf"
    lines = []
    actions = []
    for cmd in json.loads(case.read_text())["commands"]:
        if cmd["type"] == "module":
            path = case.parent / cmd["filename"]
            dest = path.with_suffix(".cwasm")
            dest.write_bytes(images[path])
            if goose:
                lines.append("instantiate\t" + str(dest))
                actions.append(None)
            else:
                lines.append("module\t" + dest.name)
        elif cmd["type"] == "register":
            lines.append("register\t" + cmd["as"])
        elif "action" in cmd:
            action = cmd["action"]
            args = []
            for v in action["args"]:
                bits = int.from_bytes(pack(v), "little")
                if goose and v["type"] == "v128":
                    args.append(f"v128:{bits % (1 << 64)}:{bits >> 64}")
                else:
                    args.append(f'{v["type"]}:{bits}')
            lines.append("\t".join(["invoke", action["field"], str(len(expected_results(cmd))), *args]))
            actions.append(cmd)
    data = "\n".join(lines)+"\n"
    if goose:
        script = case.with_suffix(".commands")
        script.write_text(data)
        argv = [client, "--allow-files", case.parent, "--", "--allow-precompiled", "--script", script]
        data = None
    else:
        argv = [client]
    p = subprocess.run(argv, cwd=case.parent, input=data, text=True, capture_output=True, timeout=60)
    assert p.returncode == 0, (case.name, p.returncode, p.stderr, p.stdout[-200:])
    for result, cmd in zip(p.stdout.splitlines(), actions, strict=True):
        if cmd is None:
            assert result == "ok", (case.name, result)
            continue
        if cmd["type"] == "assert_trap":
            assert result == "trap " + cmd["text"], (case.name, cmd["line"], result)
            continue
        ok, *values = result.split()
        assert ok == "ok", (case.name, cmd["line"], result)
        for word, value in zip(values, expected_results(cmd), strict=True):
            kind, bits = word.split(":", 1)
            if goose and kind == "v128":
                low, high = map(int, bits.split(":"))
                raw = low.to_bytes(8, "little") + high.to_bytes(8, "little")
            else:
                raw = int(bits).to_bytes(16 if kind == "v128" else 8, "little")
            assert kind == value["type"] and check_value(cmd, raw, value), (case.name, cmd["line"], word, value)
    return len(actions) - actions.count(None)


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


def exchange(lib, client, direct, cases, images):
    err = c.c_void_p()
    engine = lib.wtime_engine_new(None, c.byref(err))
    counts = Counter()
    reference = 0
    try:
        for case in cases:
            n = store_replay(client, case, images)
            direct_count = store_replay(direct, case, images)
            assert direct_count == n
            reference += n
            if case.stem == "simd_linking":
                link_globals(lib, engine, case, images)
                counts["modules"] += 2
            else:
                counts.update(replay(lib, engine, case, images, load=True, call=invoke))
    finally:
        lib.wtime_engine_delete(engine)
    print(f"Rust and Goose Stores passed {reference} actions each. Goose C bridge passed {counts['passed']} "
          f"of {counts['actions']} with {counts['modules']} modules.")
    assert counts["modules"] == len(images) and not counts["failures"]
    assert counts["passed"] == counts["actions"] == reference
    return reference


def callback_image(tmp, producer, conf, name, source):
    wat = tmp / f"{name}.wat"
    wasm = wat.with_suffix(".wasm")
    wat.write_text(source)
    subprocess.run([conf, "encode", wat, "-o", wasm], check=True)
    case = wat.with_suffix(".json")
    case.write_text(json.dumps({"commands": [{"type": "module", "filename": wasm.name}]}))
    images, _ = compile_images(producer, [case])
    image = wat.with_suffix(".cwasm")
    image.write_bytes(images[wasm])
    return image


def wide_callback(tmp, producer, client, conf):
    # Reuse the nine-argument/five-result case from store_suite.rs through
    # a native import and export. The ninth vector spills to the stack.
    params = " ".join(["v128"]*9)
    results = " ".join(["v128"]*5)
    loads = " ".join(f"local.get {i}" for i in range(9))
    source = f"""(module
      (type $sig (func (param {params}) (result {results})))
      (import "host" "wide" (func $callback (type $sig)))
      (func (export "wide") (type $sig) {loads} call $callback))"""
    image = callback_image(tmp, producer, conf, "wide", source)
    args = [f"v128:{i}:{(i+1) << 8}" for i in range(9)]
    bad = "\t".join(["invoke", "wide", "5"] + ["v128:0:0"]*9)
    good = "\t".join(["invoke", "wide", "5", *args])
    p = subprocess.run([client, "--allow-files", tmp, "--", "--allow-precompiled",
                        "wide-import", f"instantiate\t{image}", *([bad, good]*3)],
                       text=True, capture_output=True, timeout=30)
    expected = ["ok"] + ["trap test host trap", "ok " + " ".join(args[4:])]*3
    assert not p.returncode and p.stdout.splitlines() == expected, (p.returncode, p.stdout, p.stderr)
    print("Native v128 host callback recovered after all three traps")


def window_callback(tmp, producer, client, conf):
    # A child stack needs copies in both directions. The i64 prefix
    # places a vector across the 512-byte transfer window.
    signature = "i64" + " v128"*33
    vectors = " ".join(f"(v128.const i64x2 {i} {i+100})" for i in range(33))
    source = f"""(module
      (type $func (func (result {signature})))
      (type $cont (cont $func))
      (import "host" "echo" (func $echo (param {signature}) (result {signature})))
      (elem declare func $child)
      (func $child (type $func) (result {signature})
        (call $echo (i64.const 99) {vectors}))
      (func (export "run") (result {signature})
        (cont.new $cont (ref.func $child)) (resume $cont)))"""
    image = callback_image(tmp, producer, conf, "window", source)
    p = subprocess.run([client, "--allow-files", tmp, "--", "--allow-precompiled",
                        "window-import", f"instantiate\t{image}", "invoke\trun\t34"],
                       text=True, capture_output=True, timeout=30)
    expected = "ok i64:99" + "".join(f" v128:{i}:{i+100}" for i in range(33))
    assert not p.returncode and p.stdout.splitlines() == ["ok", expected], (p.returncode, p.stdout, p.stderr)
    print("Child stack preserved all 536 bytes through the host callback")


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
        direct = build_linux_test(tmp, "memory_links", args.goosew, args.wtime_aot)
        bridge = tmp / "simd.so"
        (tmp / "cache").mkdir(exist_ok=True)
        build_c_library(args.goosew, args.wtime_aot, "-O2", tmp / "cache", bridge,
                        entrypoint=str(ROOT / "tests/fixtures/c-api/simd.goose"))
        lib = simd_bindings(bridge)
        rust = args.rust_store / "tools/wtime-c-api/target/debug/libwtime_c_api.so"
        for producer in (rust, args.library):
            wide_callback(tmp, producer, direct, args.library.parent / "wtime-conformance")
            window_callback(tmp, producer, direct, args.library.parent / "wtime-conformance")
            images, rejected = compile_images(producer, cases)
            assert len(images) == 474 and rejected == {"invalid": 669, "text excluded": 511}
            passed = exchange(lib, client, direct, cases, images)
            assert passed == 24335
            images, _ = compile_images(producer, relaxed)
            passed = exchange(lib, client, direct, relaxed, images)
            assert len(images) == 8 and passed == 70
            images, _ = compile_images(producer, [extra])
            passed = exchange(lib, client, direct, [extra], images)
            assert len(images) == 3 and passed == 12
            for host in (rust, args.library):
                named_memories(host, images[tmp / "additional.0.wasm"])


if __name__ == "__main__":
    main()
