#!/usr/bin/env python3
"""Compare function and aggregate subtyping on native Store images."""
import ctypes as c
from hashlib import sha256
import json
import re
import subprocess

from check_native_arrays import action
from check_native_scalars import ROOT, bindings, invoke, message


def encode(cache, tmp, conf):
    lock = json.loads((ROOT / "docs/architecture/corpus-lock.json").read_text())
    path = "spec/test/core/gc/type-subtyping.wast"
    entry = next(f for f in lock["files"] if f["path"] == path)
    raw = (cache / path).read_bytes()
    if sha256(raw).hexdigest() != entry["sha256"]:
        raise ValueError(f"unlocked spec file {path}")
    src = raw.decode()
    commands = []
    invalid = 0
    # In this pinned file top-level commands start in column 1.
    for match in re.finditer(r"^\(.*?(?=^\(|\Z)", src, re.M | re.S):
        part = re.sub(r";;[^\n]*", "", match.group()).strip()
        line = src.count("\n", 0, match.start()) + 1
        if part.startswith("(assert_invalid"):
            invalid += 1
            continue
        if part.startswith("(register"):
            commands.append({"type": "register", "name": None, "as": json.loads(part[10:-1])})
            continue
        if part.startswith(("(module", "(assert_unlinkable")):
            op = "module"
            module = part
            if part.startswith("(assert_unlinkable"):
                op = "assert_unlinkable"
                module = part[part.index("(module"):part.index('"incompatible import type"')].strip()
            wat = tmp / f"types-{line}.wat"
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
              for op in ("module", "assert_unlinkable", "register", "assert_return", "assert_trap")]
    if counts != [46, 8, 11, 17, 12] or invalid != 37:
        raise ValueError((counts, invalid))
    print("46 modules, 8 incompatible imports and 29 calls. The interpreter checks 37 invalid WAT cases.")
    full = tmp / "type-subtyping.json"
    full.write_text(json.dumps({"commands": commands}))
    return full


def goose_store(path, case, images):
    lib = bindings(path)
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
                issue = invoke(lib, store, instances[-1], cmd)
                if issue:
                    raise RuntimeError((cmd, issue))
                calls += 1
    finally:
        for inst in instances:
            lib.wtime_instance_delete(inst)
        lib.wtime_store_delete(store)
        lib.wtime_engine_delete(engine)
    if (len(instances), linked, rejected, calls) != (46, 7, 8, 29):
        raise RuntimeError((len(instances), linked, rejected, calls))
    print("Goose Store passed 29/29 subtype calls, 7/7 links and 8/8 incompatible imports")
