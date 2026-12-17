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
# Self-contained scripts with private memories. The other 16 scripts
# require imported state, registration or instantiation assertions.
PRIVATE_MEMORY_SUITES = (
    "address0", "address1", "align0", "binary0", "data_drop0", "exports0",
    "float_exprs0", "float_exprs1", "float_memory0", "load0", "load2", "memory-multi",
    "memory_copy0", "memory_copy1", "memory_fill0", "memory_init0", "memory_size0",
    "memory_size1", "memory_size2", "memory_size3", "memory_trap0", "memory_trap1",
    "start0", "store0", "traps0",
)
SUITES = (
    "f32", "f64", "f32_cmp", "f64_cmp", "f32_bitwise", "f64_bitwise",
    "float_misc", "float_exprs", "float_literals", "float_memory", "conversions",
    "i32", "i64", "bulk-memory/memory_copy", "bulk-memory/memory_fill",
    "bulk-memory/memory_init", "memory64/memory_init64", "memory64/table_init64",
    "table_size", "bulk-memory/table_copy", "bulk-memory/table_init", "call_indirect", "table_grow",
    *(f"multi-memory/{name}" for name in PRIVATE_MEMORY_SUITES),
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
    if cmd["type"] == "assert_c_error":
        if text != cmd["text"]:
            return f'expected {cmd["text"]!r}, got {text!r}'
    elif trap:
        # Store ABI 5 combines some traps and reports private waits as unreachable.
        wanted = {
            "expected shared memory": "unreachable",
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
    # The locked table scripts register the same five pure () -> i32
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


def growth_commands(commands):
    # The C linker cannot import a table and wtime_val_t has no reference
    # kind. Keep the original argument list and omit dependent actions.
    name = None
    blocked = False
    for cmd in commands:
        op = cmd["type"]
        if op == "register":
            continue
        if op in ("assert_invalid", "assert_malformed"):
            yield cmd
            continue
        if op == "module":
            name = cmd.get("name")
            blocked = name in ("$Tgit1", "$Tgit2")
            if blocked:
                yield dict(cmd, type="compile_only")
        if blocked:
            continue
        if "action" in cmd:
            action = cmd["action"]
            if any(arg["type"] not in KINDS for arg in action["args"]):
                # The initial out-of-bounds set leaves the table unchanged.
                # After the first successful mutation we cannot reproduce
                # later observations without the missing reference.
                blocked = op != "assert_trap"
                continue
            if op != "assert_trap" and any(v["type"] not in KINDS for v in cmd["expected"]):
                continue
            if name:
                assert action["module"] == name == "$Tgt"
                del action["module"]
        yield cmd


def reference_cases(tmp, conformance):
    # The reference types share an i64 calling convention. Verify that
    # indirect calls still check the actual Wasm type, even after exchange.
    wasm = tmp / "references.wasm"
    subprocess.run(["wat2wasm", ROOT / "tests/fixtures/c-api/references.wat", "-o", wasm], check=True)
    cases = [{"type": "module", "filename": wasm.name, "line": 1}]

    def case(name, kind, value, result, want=None, error=None):
        op = "assert_return" if not error else "assert_c_error"
        cases.append({"type": op, "line": len(cases), "text": error,
                      "action": {"type": "invoke", "field": name, "args": [{"type": kind, "value": value}]},
                      "expected": [{"type": result, "value": want}]})

    for index, (name, kind, want) in enumerate((("f", "i32", 0), ("x", "i32", 1), ("n", "i64", 2**64-1))):
        for arg in range(4):
            error = "out of bounds table access" if arg == 3 else "indirect call type mismatch"
            case(name, "i32", arg, kind, want, None if arg == index else error)
    for name in ("id-func", "id-extern"):
        case(name, "i64", 0, "i64", error="host value does not match the Wasm type")
    case("get", "i32", 0, "funcref", error="unsupported non-scalar WebAssembly return value in C API")
    case("get", "i32", 3, "funcref", error="out of bounds table access")
    case("id-num", "i64", 2**63, "i64", 2**63)
    fixture = wasm.with_suffix(".json")
    wasm = tmp / "arrays.wasm"
    subprocess.run([conformance, "encode", ROOT / "tests/fixtures/c-api/arrays.wat", "-o", wasm], check=True)
    cases.append({"type": "module", "filename": wasm.name, "line": 1})
    bounds = "out of bounds memory access"
    for i, expected in enumerate((1, 0xffffffff, 4)):
        case("pack", "i32", i, "i32", expected)
    for i in (3, 0xffffffff):
        case("pack", "i32", i, "i32", error=bounds)
    for i, expected in enumerate((0xabcd, 0xabcd, 0xffff, 0xabcd)):
        case("word", "i32", i, "i32", expected)
    case("wide", "i32", 2, "i64", error=bounds)
    case("wide", "i32", 0, "i64", 0)
    case("wide", "i32", 1, "i64", 2**63 + 1)
    case("box", "i32", 0, "i32", error="indirect call type mismatch")
    case("box", "i32", 1, "i32", 31)
    case("distinct", "i32", 0xffffffff, "i32", error="allocation too large")
    case("distinct", "i32", 0, "i32", 0)
    # This body has just one live operand. Reserving control and vector
    # slots for every instruction would exhaust the 4 MiB native stack.
    wat = tmp / "shallow.wat"
    wat.write_text('(module (func (export "answer") (param i32) (result i32) '
                   + 'nop ' * 180000 + 'local.get 0))')
    wasm = wat.with_suffix(".wasm")
    subprocess.run(["wat2wasm", wat, "-o", wasm], check=True)
    cases.append({"type": "module", "filename": wasm.name, "line": 1})
    case("answer", "i32", 42, "i32", 42)
    # Exercise the C export trampoline itself. A no-argument _start that
    # calls a wide function internally never uses this flat-buffer ABI.
    for width in (64, 65, 257, 2048, 4097, 8192):
        types = "i32 " * width
        body = " ".join(f"local.get {i}" for i in reversed(range(width)))
        wat = tmp / f"reverse-{width}.wat"
        wat.write_text(f'(module (func (export "reverse") (param {types}) (result {types}) {body}))')
        wasm = wat.with_suffix(".wasm")
        subprocess.run(["wat2wasm", wat, "-o", wasm], check=True)
        values = [{"type": "i32", "value": (i * 991123) & 0xffffffff} for i in range(width)]
        cases.append({"type": "module", "filename": wasm.name, "line": 1})
        cases.append({"type": "assert_return", "line": len(cases),
                      "action": {"type": "invoke", "field": "reverse", "args": values},
                      "expected": values[::-1]})
    fixture.write_text(json.dumps({"commands": cases}))
    return fixture


def replay(lib, engine, file, images, *, load, rust_reference=False, call=invoke, diagnostics=None):
    mod = store = inst = linker = None
    err = c.c_void_p()
    counts = Counter()
    failures = Counter()
    first = None
    try:
        commands = json.loads(file.read_text())["commands"]
        if file.stem == "table_grow":
            commands = growth_commands(commands)
        for cmd in commands:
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
                if diagnostics is not None:
                    case = (file.stem, cmd["line"], cmd["filename"])
                    expected = diagnostics.setdefault(case, reason)
                    if reason != expected:
                        raise AssertionError((case, expected, reason))
                counts["invalid"] += 1
                if bad or not reason:
                    first = first or (cmd["line"], cmd["filename"], "expected rejection")
                    failures["failed to reject invalid module"] += 1
                else:
                    counts["rejected"] += 1
                continue
            if op in ("module", "compile_only"):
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
                if op == "compile_only":
                    if not mod:
                        raise RuntimeError((cmd, message(lib, err)))
                    counts["compile_only"] += 1
                    continue
                if mod:
                    store = lib.wtime_store_new(engine, c.byref(err))
                    if store and linker:
                        inst = lib.wtime_linker_instantiate(linker, store, mod, c.byref(err))
                    elif store:
                        inst = lib.wtime_instance_new(store, mod, c.byref(err))
                if not inst:
                    reason = message(lib, err)
                    # The Rust v0.15.0 C API has no memory cap setting.
                    # Keep these modules in the exchange and count the
                    # default-host failure separately. The client below
                    # must replay the entire file with a capped Store.
                    if (rust_reference and file.stem == "memory_init64" and mod and store
                            and reason == "failed to reserve virtual address space for linear memory"):
                        counts["reservation_errors"] += 1
                    else:
                        failures[reason] += 1
                        first = first or (cmd["line"], cmd["filename"], reason)
                counts["modules"] += 1
            elif op == "register":
                if linker or cmd["as"] != "a" or file.stem not in ("table_copy", "table_init", "table_init64"):
                    raise ValueError(cmd)
                linker = register_constants(lib, engine, store, inst)
            elif op in ("action", "assert_return", "assert_trap", "assert_exhaustion", "assert_c_error"):
                counts["actions"] += 1
                if not inst:
                    counts["blocked"] += 1
                    continue
                issue = call(lib, store, inst, cmd)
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


def check(path, cases, fixture, images, *, load=False, rust_library=None, diagnostics=None):
    lib = bindings(path)
    err = c.c_void_p()
    engine = lib.wtime_engine_new(None, c.byref(err))
    if not engine:
        raise SystemExit(message(lib, err))
    counts = Counter()
    try:
        for file in cases:
            counts.update(replay(lib, engine, file, images, load=load, rust_reference=path.resolve() == rust_library,
                                 diagnostics=diagnostics))
        extra = replay(lib, engine, fixture, images, load=load)
    finally:
        lib.wtime_engine_delete(engine)
    print(f'{counts["passed"]}/{counts["actions"]} actions in {counts["modules"]} modules, '
          f'{counts["blocked"]} blocked')
    if not load:
        print(f'{counts["rejected"]}/{counts["invalid"]} invalid binaries rejected, '
              f'{counts["excluded"]} text-only cases excluded')
    # A missing input or a change to the encoder must not reduce coverage.
    if (counts["actions"], counts["modules"], counts["compile_only"]) != (21993, 402, 2):
        raise SystemExit("unexpected native test count")
    if not load and (counts["invalid"], counts["excluded"]) != (610, 97):
        raise SystemExit("unexpected validation case count")
    reservations = counts["reservation_errors"]
    if reservations:
        print(f"Rust C host failed to reserve unbounded memory64 in {reservations} modules. "
              "See the separate 4 GiB Rust Store replay.")
    return (not counts["failures"] and (reservations, counts["blocked"]) in ((0, 0), (21, 22))
            and counts["passed"] + counts["blocked"] == counts["actions"]
            and not extra["failures"] and extra["passed"] == extra["actions"] == 40)


TABLE_SUITES = ("call_indirect", "table_grow", "table_size", "bulk-memory/table_copy", "bulk-memory/table_init")


def audit_tables(path, cases):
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


def build_store_client(root, tmp, fixture="table_growth"):
    from check_run_original import dependencies

    checkout = root.resolve() / "tools/wtime-c-api"
    host = dependencies(checkout)["wtime_aot_host"]
    deps = host.parent
    exe = tmp / fixture
    subprocess.run(["rustc", "--edition", "2024", "--crate-name", fixture, "-L", f"dependency={deps}",
                    "--extern", f"wtime_aot_host={host}", ROOT / f"tests/fixtures/c-api/{fixture}.rs.in",
                    "-o", exe], cwd=checkout, check=True)
    return exe


def check_store(exe, file, images):
    # The input comes from the same hash-locked script as the C comparison.
    # Run the entire sequence, including both registrations and every trap.
    def value(v):
        return f'{v["type"]}:{v["value"]}'

    lines = []
    for cmd in json.loads(file.read_text())["commands"]:
        op = cmd["type"]
        if op in ("module", "assert_unlinkable"):
            current = cmd.get("name")
            path = file.parent / cmd["filename"]
            image = path.with_suffix(".cwasm")
            image.write_bytes(images[path])
            lines.append(f"{op} {image.name}")
        elif op == "register":
            assert cmd["name"] == current
            lines.append(f'register {cmd["as"]}')
        elif op in ("action", "assert_trap", "assert_return"):
            action = cmd["action"]
            assert action["type"] == "invoke" and action.get("module") == current
            if op == "assert_trap":
                expected = cmd["text"].replace(" ", "_")
            else:
                expected = ",".join(map(value, cmd["expected"])) or "void"
            lines.append(" ".join(["invoke", action["field"], expected, str(len(cmd["expected"])),
                                   *map(value, action["args"])]))
        elif op != "assert_invalid":
            raise ValueError(cmd)
    subprocess.run([exe, file.stem], cwd=file.parent, input="\n".join(lines), text=True, timeout=30, check=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--library", type=Path, action="append", required=True)
    parser.add_argument("--rust-store", type=Path, help="run table_grow and memory_init64 with the Rust checkout's Store")
    parser.add_argument("--cache", type=Path, default=ROOT / ".cache")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--audit-tables", action="store_true", help="check valid table module creation only")
    parser.add_argument("--conformance", type=Path, default=ROOT / "build/wtime-conformance",
                        help="encode modules using Wasm GC")
    mode.add_argument("--exchange", action="store_true", help="also load every producer's images on every host")
    args = parser.parse_args()
    if args.rust_store and not args.exchange:
        parser.error("--rust-store requires --exchange")
    lock = json.loads((ROOT / "docs/architecture/corpus-lock.json").read_text())
    hashes = {f["path"]: f["sha256"] for f in lock["files"]}
    with tempfile.TemporaryDirectory() as tmp:
        cases = []
        for suite in (TABLE_SUITES if args.audit_tables else SUITES):
            name = f"spec/test/core/{suite}.wast"
            source = args.cache / name
            if sha256(source.read_bytes()).hexdigest() != hashes[name]:
                raise SystemExit(f"unlocked spec file {source}")
            out = Path(tmp) / (source.stem + ".json")
            if suite in ("bulk-memory/table_init", "memory64/table_init64"):
                # WABT cannot encode the final arrayref module. Keep the
                # original assertion and encode the module with Goose.
                raw = source.read_bytes()
                start = raw.rindex(b"(module")
                end = raw.index(b"(assert_return", start)
                if raw[end:].strip() != b'(assert_return (invoke "run") (i32.const 1))':
                    raise SystemExit("unexpected GC table_init assertion")
                prefix = out.with_suffix(".wast")
                prefix.write_bytes(raw[:start])
                subprocess.run(["wast2json", prefix, "-o", out], check=True)
                wat = out.with_suffix(".wat")
                wat.write_bytes(raw[start:end])
                wasm = out.with_suffix(".wasm")
                subprocess.run([args.conformance, "encode", wat, "-o", wasm], check=True)
                data = json.loads(out.read_text())
                data["commands"].extend([
                    {"type": "module", "filename": wasm.name, "line": raw[:start].count(b"\n") + 1},
                    {"type": "assert_return", "line": raw[:end].count(b"\n") + 1,
                     "action": {"type": "invoke", "field": "run", "args": []},
                     "expected": [{"type": "i32", "value": "1"}]},
                ])
                out.write_text(json.dumps(data))
            else:
                subprocess.run(["wast2json", source, "-o", out], check=True)
            cases.append(out)
        rust_library = None
        if args.rust_store:
            rust_library = (args.rust_store / "tools/wtime-c-api/target/debug/libwtime_c_api.so").resolve()
            client = build_store_client(args.rust_store, Path(tmp))
        if not args.audit_tables:
            fixture = reference_cases(Path(tmp), args.conformance)
            print("table_grow: C replay excludes 23/41 actions for reference values, dependent state or table imports")
        failed = False
        diagnostics = {}
        for path in args.library:
            print(f"Compiling with {path}")
            if args.audit_tables:
                if not audit_tables(path, cases):
                    failed = True
                continue
            images = {} if args.exchange else None
            if not check(path, cases, fixture, images, rust_library=rust_library, diagnostics=diagnostics):
                failed = True
                if args.exchange:
                    print("Skipping image exchange for this failed producer")
                continue
            if args.rust_store:
                for name in ("table_grow", "memory_init64"):
                    check_store(client, Path(tmp) / (name + ".json"), images)
            if args.exchange:
                for host in args.library:
                    print(f"Loading {path} images with {host}")
                    if not check(host, cases, fixture, images, load=True, rust_library=rust_library):
                        failed = True
        if not failed and not args.audit_tables and len(args.library) > 1:
            if len(diagnostics) != 610:
                raise AssertionError(f"unexpected diagnostic count {len(diagnostics)}")
            print(f"Matched {len(diagnostics)} invalid module diagnostics across all C libraries")
        return int(failed)


if __name__ == "__main__":
    raise SystemExit(main())
