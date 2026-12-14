#!/usr/bin/env python3
"""Replay locked GC scripts that import other native Store instances."""
import ctypes as c
from hashlib import sha256
import json
import re
import subprocess

from check_native_arrays import action
from check_native_scalars import ROOT, bindings, invoke, message


def locked(cache, name):
    lock = json.loads((ROOT / "docs/architecture/corpus-lock.json").read_text())
    path = f"spec/test/core/gc/{name}.wast"
    entry = next(f for f in lock["files"] if f["path"] == path)
    raw = (cache / path).read_bytes()
    if sha256(raw).hexdigest() != entry["sha256"]:
        raise ValueError(f"unlocked spec file {path}")
    return raw.decode()


def malformed(cache):
    src = locked(cache, "binary-gc")
    body = src.split("(module binary", 1)[1].split(")", 1)[0]
    data = "".join(re.findall(r'"([^"]*)"', body))
    return re.sub(rb"\\([\da-f]{2})", lambda m: bytes([int(m[1], 16)]), data.encode())


def encode(cache, tmp, conf, name="type-subtyping"):
    if name == "global-links":
        src = (ROOT / "tests/fixtures/c-api/global-links.wast").read_text()
    else:
        src = locked(cache, name)
    commands = []
    invalid = 0
    # In these files top-level commands start in column 1.
    for match in re.finditer(r"^\(.*?(?=^\(|\Z)", src, re.M | re.S):
        part = re.sub(r";;[^\n]*", "", match.group()).strip()
        line = src.count("\n", 0, match.start()) + 1
        if part.startswith("(assert_invalid"):
            invalid += 1
            continue
        if part.startswith("(register"):
            commands.append({"type": "register", "line": line, "name": None, "as": json.loads(part[10:-1])})
            continue
        if part.startswith(("(module", "(assert_unlinkable")):
            op = "module"
            module = part
            if part.startswith("(assert_unlinkable"):
                op = "assert_unlinkable"
                module = part[part.index("(module"):part.index('"incompatible import type"')].strip()
            wat = tmp / f"{name}-{line}.wat"
            wat.write_text(module)
            wasm = wat.with_suffix(".wasm")
            subprocess.run([conf, "encode", wat, "-o", wasm], check=True)
            cmd = {"type": op, "filename": wasm.name, "line": line}
            groups = set(re.findall(r'\(import "([^"]+)"', module))
            if groups:
                cmd["group"], = groups
        else:
            cmd = action(" ".join(part.split()).replace(" )", ")"), line, module, True)
        commands.append(cmd)
    counts = [sum(cmd["type"] == op for cmd in commands)
              for op in ("module", "assert_unlinkable", "register", "assert_return", "assert_trap", "action")]
    if name == "type-subtyping":
        if counts != [46, 8, 11, 17, 12, 0] or invalid != 37:
            raise ValueError((counts, invalid))
        print("46 modules, 8 incompatible imports and 29 calls. The interpreter checks 37 invalid WAT cases.")
    elif name == "global-links":
        if counts != [4, 2, 2, 3, 0, 0] or invalid:
            raise ValueError((counts, invalid))
    elif counts != [7, 0, 1, 55, 2, 8] or invalid:
        raise ValueError((counts, invalid))
    full = tmp / f"{name}.json"
    full.write_text(json.dumps({"commands": commands}))
    return full


class CallMismatch(RuntimeError):
    def __init__(self, cmd, issue):
        super().__init__(cmd, issue)
        self.field = cmd["action"]["field"]
        self.issue = issue


def goose_store(lib, case, images, call=invoke):
    ptr = c.c_void_p
    lib.link_instance.argtypes = [ptr, ptr, c.POINTER(ptr), ptr, c.c_char_p]
    lib.link_instance.restype = ptr
    err = ptr()
    engine = lib.wtime_engine_new(None, c.byref(err))
    if not engine:
        raise RuntimeError(message(lib, err))
    instances = []
    registered = {}
    store = None
    linked = rejected = calls = 0
    try:
        store = lib.wtime_store_new(engine, c.byref(err))
        if not store:
            raise RuntimeError(message(lib, err))
        for cmd in json.loads(case.read_text())["commands"]:
            op = cmd["type"]
            if op == "register":
                registered[cmd["as"]] = instances[-1]
            elif op in ("module", "assert_unlinkable"):
                data = images[case.parent / cmd["filename"]]
                mod = lib.wtime_module_deserialize(engine, data, len(data), c.byref(err))
                if not mod:
                    raise RuntimeError((cmd, message(lib, err)))
                try:
                    if "group" in cmd:
                        group = cmd["group"]
                        inst = lib.link_instance(store, mod, c.byref(err), registered[group], group.encode())
                    else:
                        inst = lib.wtime_instance_new(store, mod, c.byref(err))
                finally:
                    lib.wtime_module_delete(mod)
                if inst:
                    instances.append(inst)
                if op == "assert_unlinkable":
                    reason = message(lib, err)
                    if inst or reason != "incompatible import type":
                        raise RuntimeError((cmd, reason))
                    rejected += 1
                elif not inst:
                    raise RuntimeError((cmd, message(lib, err)))
                elif "group" in cmd:
                    linked += 1
            else:
                issue = call(lib, store, instances[-1], cmd)
                if issue:
                    raise CallMismatch(cmd, issue)
                calls += 1
    finally:
        for inst in instances:
            lib.wtime_instance_delete(inst)
        lib.wtime_store_delete(store)
        lib.wtime_engine_delete(engine)
    expected = {"type-subtyping": (46, 7, 8, 29), "i31": (7, 2, 0, 65), "i31-rust": (6, 1, 0, 62),
                "global-links": (4, 3, 2, 3)}
    got = len(instances), linked, rejected, calls
    if got != expected[case.stem]:
        raise RuntimeError((got, expected[case.stem]))
    print(f"Goose Store passed {calls}/{calls} {case.stem} calls, {linked} links and {rejected} incompatible imports")


def rust_subset(case):
    # The reference compiler cannot lower the table initializer on line
    # 128. Only omit this module for its own images, never for Goose.
    commands = json.loads(case.read_text())["commands"]
    at = next(i for i, cmd in enumerate(commands) if cmd["line"] == 128)
    if [cmd["type"] for cmd in commands[at:at+5]] != ["module"] + ["assert_return"]*3 + ["module"]:
        raise ValueError("unexpected i31 module boundary")
    del commands[at:at+4]
    subset = case.with_name("i31-rust.json")
    subset.write_text(json.dumps({"commands": commands}))
    return subset
