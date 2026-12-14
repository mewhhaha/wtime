"""Run locked stack-switching scripts through both compilers on both x64 Stores."""
import argparse
from collections import Counter
from contextlib import ExitStack
import ctypes as c
from hashlib import sha256
import json
from pathlib import Path
import re
import struct
import subprocess
import tempfile

from test import build_linux_test
from check_native_descriptors import encode_script
from check_native_scalars import KINDS, ROOT, Bytes, Val, bindings, build_store_client, message, serialize


def encode(cache, tmp, conf):
    lock = json.loads((ROOT / "docs/architecture/corpus-lock.json").read_text())
    counts = Counter()
    cases = {}
    for entry in lock["files"]:
        if not entry["path"].startswith("stack-switching/test/core/stack-switching/"):
            continue
        path = cache / entry["path"]
        data = path.read_bytes()
        assert sha256(data).hexdigest() == entry["sha256"]
        # Remove the one inline function index comment before splitting forms.
        cases[path.stem] = encode_script(path, data.replace(b"(;2;)", b"     "), tmp, conf, counts)
    assert len(cases) == 4 and counts == Counter(module=47, assert_invalid=65, register=3,
        assert_return=26, assert_exception=5, assert_suspension=5, assert_trap=11), counts
    fixture = tmp / "spectest.wast"
    fixture.write_text('(module (func (export "print_i32") (param i32)) (func (export "print_i64") (param i64)))')
    spec = encode_script(fixture, fixture.read_bytes(), tmp, conf, counts)
    # Reserve a separate Store for each independent group. The scheduler,
    # generator and their clients share tags, a mutable global and a table.
    # Reserving that table's maximum capacity for every unrelated instance
    # would exceed the Goose client's data region.
    fixture = spec + [(0, "register", '(register "spectest")', None)]
    script = cases.pop("cont")
    for lo, hi in [(0, 358), (358, 644), (644, 860), (860, 1003), (1003, 10000)]:
        group = [item for item in script if lo <= item[0] < hi]
        if any('import "spectest"' in form for _, _, form, _ in group):
            group = fixture + group
        cases[f"cont-{lo}"] = group
    return cases


def original_examples(root, tmp, conf):
    # Replay calls from the original Rust tests. Pool metrics, host API
    # assertions and async behavior are outside this synchronous comparison.
    source = (root / "tools/wtime-aot/host/tests/stack_switching.rs").read_text()
    examples = {
        "cont_new_resume_scalar_multivalue_and_v128": """
(assert_return (invoke "run_scalar" (i32.const 5) (i64.const 42)) (i64.const 425))
(assert_return (invoke "run_multi" (i32.const 9) (f64.const 1.25)) (i32.const 16) (i64.const 900) (f64.const 3.75))
(assert_return (invoke "run_v128" (i32.const 10) (i32.const 4)) (i32.const 14) (i32.const 14) (i32.const 14) (i32.const 14) (i32.const 12))
""",
        "coroutine_generator_multiple_yields_and_replies": """
(assert_return (invoke "drive" (i32.const 10)) (i32.const 605))
(assert_return (invoke "drive" (i32.const 0)) (i32.const 0))
""",
        "nested_resume_bubbling_inner_and_outer_tags": """
(assert_return (invoke "run") (i32.const 1180))
""",
        "resume_throw_and_resume_throw_ref_caught_uncaught_and_unstarted": """
(assert_return (invoke "throw_caught" (i32.const 42)) (i32.const 1042))
(assert_return (invoke "throw_ref_caught" (i32.const 88)) (i32.const 1088))
(assert_return (invoke "throw_uncaught_caught_by_resumer" (i32.const 73)) (i32.const 5073))
(assert_exception (invoke "throw_escapes_to_host" (i32.const 19)))
(assert_return (invoke "throw_unstarted" (i32.const 55)) (i32.const 55))
(assert_trap (invoke "throw_ref_null") "null reference")
""",
        "switch_ping_pong_cooperative_continuations": """
(assert_return (invoke "run" (i32.const 0)) (i32.const 501))
""",
        "linearity_and_null_and_unhandled_traps": """
(assert_trap (invoke "resume_twice") "continuation already consumed")
(assert_trap (invoke "cont_new_null") "null reference")
(assert_trap (invoke "cont_bind_null") "null reference")
(assert_trap (invoke "cont_bind_consumed") "continuation already consumed")
(assert_trap (invoke "resume_null") "null reference")
(assert_suspension (invoke "unhandled_suspend_top"))
(assert_suspension (invoke "unhandled_suspend_in_resume"))
""",
        "suspend_skips_switch_prompt_switch_bubbles_and_switch_traps": """
(assert_return (invoke "suspend_skips_switch") (i32.const 77))
(assert_return (invoke "switch_bubbles" (i32.const 5)) (i32.const 130))
(assert_trap (invoke "switch_null") "null reference")
(assert_trap (invoke "switch_consumed") "continuation already consumed")
(assert_suspension (invoke "switch_unhandled"))
""",
        "cont_inline_buf_overflow_large_signature_and_many_handlers": """
(assert_return (invoke "run_big") (i64.const 363))
""",
        "cont_stack_size_high_frequency_yield_loop_reuses_compact_pooled_stack": """
(assert_return (invoke "drive" (i32.const 1000)) (i32.const 500500))
(assert_return (invoke "drive" (i32.const 1000)) (i32.const 500500))
""",
    }
    counts = Counter()
    cases = {}
    for name, calls in examples.items():
        test = source.split(f"fn {name}() {{", 1)[1].split("#[test]", 1)[0]
        wat, = re.findall(r'r#"(.*?)"#', test, re.S)
        cases["original-" + name] = encode_script(tmp / f"{name}.wast", (wat + calls).encode(), tmp, conf, counts)
    assert counts == Counter(module=9, assert_return=16, assert_trap=8, assert_suspension=3, assert_exception=1), counts
    return cases


def compile_images(libpath, scripts, fixtures):
    lib = bindings(libpath)
    err = c.c_void_p()
    engine = lib.wtime_engine_new(None, c.byref(err))
    assert engine, message(lib, err)
    counts = Counter()
    try:
        extra = [(0, "module", "", file) for file in fixtures.values()]
        for script in [*scripts.values(), extra]:
            for line, op, form, file in script:
                if not file:
                    continue
                raw = file.read_bytes()
                mod = lib.wtime_module_new(engine, raw, len(raw), c.byref(err))
                try:
                    if op == "assert_invalid":
                        assert not mod and message(lib, err), file.name
                    else:
                        assert mod, (file.name, message(lib, err))
                        file.with_suffix(".cwasm").write_bytes(serialize(lib, mod))
                    counts[op] += 1
                finally:
                    lib.wtime_module_delete(mod)
    finally:
        lib.wtime_engine_delete(engine)
    assert counts == Counter(module=75, assert_invalid=65)
    print(f"{libpath}: 47 locked modules, one provider and 27 supplemental modules compiled, 65 invalid binaries rejected")


def values(text):
    result = []
    for kind, value in re.findall(r"\((i32\.const|i64\.const|f64\.const|ref\.extern) ([^() ]+)\)", text):
        if kind == "ref.extern":
            result.append(f"externref:{value}")
        elif kind == "f64.const":
            result.append(f"f64:{int.from_bytes(struct.pack('<d', float(value)), 'little')}")
        else:
            width = int(kind[1:3])
            result.append(f"i{width}:{int(value, 0) % (1 << width)}")
    return result


def plan(script, original):
    commands, expected = [], []
    for line, op, form, file in script:
        if op == "assert_invalid":
            continue
        if file:
            command = "instantiate\t" + str(file.with_suffix(".cwasm"))
            want = "ok"
        elif op == "register":
            commands.append("register\t" + form.split('"')[1])
            continue
        else:
            form = " ".join(form.split())
            match = re.fullmatch(r'\(assert_\w+ \(invoke "([^"]+)"((?: \([^()]*\))*)\)(.*)\)', form)
            assert match, form
            name, args, suffix = match.groups()
            result = values(suffix)
            # The original Rust trap cases all call functions with one
            # result. The locked traps exercise zero-result exports.
            arity = 1 if original and op != "assert_return" else len(result)
            command = "\t".join(["invoke", name, str(arity), *values(args)])
            if op == "assert_return":
                want = " ".join(["ok", *result])
            elif op == "assert_exception":
                want = "trap uncaught wasm exception"
            elif op == "assert_suspension":
                # The synchronous Store reports an unhandled prompt as a
                # trap. It has no resumable outcome in this calling mode.
                want = "trap unhandled exception"
            else:
                assert op == "assert_trap"
                reason = json.loads(suffix)
                if reason in ("null continuation reference", "null function reference"):
                    reason = "null reference"
                want = "trap " + reason
        commands.append(command)
        expected.append((line, op, want))
    return commands, expected


def replay(client, cases):
    counts = Counter()
    failures = []
    goose = client.suffix == '.elf'
    for name, script in cases.items():
        commands, expected = plan(script, name.startswith("original-"))
        if goose:
            commands = [c.replace("invoke", "inspect", 1) if "externref:" in c else c for c in commands]
            args, data = [client, "--allow-files", client.parent, "--", "--allow-precompiled", *commands], None
        else:
            args, data = [client], "\n".join(commands) + "\n"
        p = subprocess.run(args, input=data, timeout=30, capture_output=True, text=True)
        results = p.stdout.splitlines()
        if p.returncode or len(results) != len(expected):
            failures.append((name, p.returncode, len(results), len(expected), p.stderr[:300],
                             expected[len(results):len(results)+1]))
        for actual, (line, op, want) in zip(results, expected):
            if op == "assert_exception" and re.fullmatch(r"trap uncaught wasm exception \(0x[1-9a-f][0-9a-f]*\)", actual):
                actual = "trap uncaught wasm exception"
            if actual != want:
                failures.append((name, line, want, actual))
            else:
                counts[op] += 1
    assert not failures, (counts, failures[:12])
    assert counts == Counter(module=59, assert_return=42, assert_trap=19, assert_exception=6, assert_suspension=8)
    print(f"{'Goose' if goose else 'Rust'} Store passed {dict(counts)}")


def c_calls(library, cases):
    """The nine scalar-exporting Rust examples use no imported state."""
    lib = bindings(library)
    err = c.c_void_p()
    engine = lib.wtime_engine_new(None, c.byref(err))
    assert engine, message(lib, err)
    passed = 0
    failures = []
    try:
        for name, script in cases.items():
            if not name.startswith("original-"):
                continue
            commands, expected = plan(script, True)
            store = lib.wtime_store_new(engine, c.byref(err))
            assert store, message(lib, err)
            mod = instance = None
            try:
                raw = Path(commands[0].split("\t")[1]).read_bytes()
                mod = lib.wtime_module_deserialize(engine, raw, len(raw), c.byref(err))
                assert mod, message(lib, err)
                instance = lib.wtime_instance_new(store, mod, c.byref(err))
                if not instance:
                    failures.append((name, message(lib, err)))
                    continue
                for command, (_, op, want) in zip(commands[1:], expected[1:], strict=True):
                    _, export, arity, *inputs = command.split("\t")
                    values = [Val(KINDS.index(k), int(v)) for k, v in (arg.split(":") for arg in inputs)]
                    args = (Val * len(values))(*values)
                    results = (Val * int(arity))()
                    status = lib.wtime_instance_call(store, instance, export.encode(), args, len(args), results, len(results))
                    if status:
                        actual = "trap " + message(lib, status)
                        if op == "assert_exception" and re.fullmatch(r"trap uncaught wasm exception \(0x[1-9a-f][0-9a-f]*\)", actual):
                            actual = "trap uncaught wasm exception"
                    else:
                        actual = " ".join(["ok", *(f"{KINDS[v.kind]}:{v.bits}" for v in results)])
                    if actual != want:
                        failures.append((export, want, actual))
                    else:
                        passed += 1
            finally:
                lib.wtime_instance_delete(instance)
                lib.wtime_module_delete(mod)
                lib.wtime_store_delete(store)
    finally:
        lib.wtime_engine_delete(engine)
    assert passed == 28 and not failures, (library, passed, failures)
    print(f"{library}: {passed}/28 calls from nine original fixtures")


def callback_fixtures(root, tmp, conf):
    source = (root / "tools/wtime-aot/host/tests/stack_switching.rs").read_text()
    fixtures = {key: ROOT / f"tests/fixtures/c-api/continuation-{key}.wat" for key in ("lifetime", "bound", "nested", "tables")}
    fixtures["graph"] = ROOT / "tests/fixtures/c-api/snapshot-graph.wat"
    fixtures["functions"] = ROOT / "tests/fixtures/c-api/core.wat"
    for keys, name in (
        (("chained",), "cont_bind_chained_with_gc_structs_and_v128"),
        (("callback",), "cont_bind_on_suspended_and_host_func_in_cont_new_and_gc_throw"),
        (("managed",), "snapshot_preserves_unstarted_continuations_with_bound_refs_and_cross_engine_wire"),
        (("typed",), "snapshot_wire_rejects_forged_future_generation_or_mismatched_contref"),
        (("restore",), "restore_snapshot_rejects_store_with_live_continuations_without_corrupting_state"),
        (("pool",), "pooling_total_stacks_enforced_and_reclaimed_on_abandoned_drop_and_snapshot_guard"),
        (("reclaim",), "discarded_continuations_are_reclaimed_by_top_level_gc_while_reachable_ones_survive"),
        (("relocation",), "gc_relocation_across_suspended_continuation_and_bound_args"),
        (("callee", "caller"), "cross_module_gc_caller_into_cont_only_module_preserves_gc_roots_and_externref"),
    ):
        test = source.split(f"fn {name}() {{", 1)[1].split("#[test]", 1)[0]
        for key, wat in zip(keys, re.findall(r'r#"(.*?)"#', test, re.S), strict=True):
            if key == "managed":
                # C has no host ExternRef codec. Carry the original 50 as an
                # externalized i31 and consume it inside the guest instead.
                wat = wat.replace('(import "env" "read_ext" (func $read_ext (param externref) (result i32)))', '')
                wat = wat.replace('(func (export "setup") (param $ext externref)', """
                  (func $read_ext (param externref) (result i32)
                    (i31.get_s (ref.cast (ref i31) (any.convert_extern (local.get 0)))))
                  (func (export "setup")
                    (call $setup (extern.convert_any (ref.i31 (i32.const 50)))))
                  (func (export "churn") (param i32)
                    (loop $again
                      (drop (struct.new $box (local.get 0)))
                      (br_if $again (local.tee 0 (i32.sub (local.get 0) (i32.const 1))))))
                  (func $setup (param $ext externref)""")
            fixtures[key] = tmp / f"{key}.wat"
            fixtures[key].write_text(wat)
    binaries = {}
    for key, source in fixtures.items():
        binaries[key] = tmp / f"{key}.wasm"
        subprocess.run([conf, "encode", source, "-o", binaries[key]], check=True)
    return binaries


def forced_collections(client, fixtures, other=None):
    """Run the original guests with full collection from a parked host callback."""
    def instantiate(name):
        return f"instantiate\t{fixtures[name].with_suffix('.cwasm')}"

    def check(commands, expected):
        p = subprocess.run([client, "--allow-files", client.parent, "--", "--allow-precompiled",
                            *commands, "gc-count"], timeout=30, capture_output=True, text=True)
        assert p.returncode == 0 and p.stdout.splitlines() == expected, (commands, p.returncode, p.stdout, p.stderr)

    check(["gc-import\tgc_and_churn", instantiate("relocation"), "invoke\trun\t1\ti32:5"],
          ["ok", "ok i32:860", "collections 4"])
    check(["gc-import\tgc", instantiate("chained"), "invoke\trun\t1\ti32:11\ti32:22\ti32:33\ti32:44"],
          ["ok", "ok i32:110", "collections 2"])
    check(["gc-import\tgc", "add-import", instantiate("callback"),
           "invoke\tbind_suspended\t1\ti32:123\ti32:45", "invoke\thost_cont\t1\ti32:7\ti32:8",
           "invoke\tthrow_gc_box\t1\ti32:999"],
          ["ok", "ok i32:168", "ok i32:78", "ok i32:999", "collections 2"])
    def cross_module(callee, caller):
        check(["gc-import\ttrigger_gc", callee, "register\tb", caller,
               *(f"invoke\tentry\t1\ti32:{42+i}\ti32:{99+i}" for i in range(16))],
              ["ok", "ok", *(f"ok i32:{141+2*i}" for i in range(16)), "collections 16"])

    cross_module(instantiate("callee"), instantiate("caller"))
    print(f"{client}: 21 calls and 24 forced collections across four original continuation tests")
    if other:
        cross_module(other["callee"], instantiate("caller"))
        cross_module(instantiate("callee"), other["caller"])
        print(f"{client}: 32 calls and 32 forced collections across mixed compiler images")


def c_callbacks(library, fixtures):
    """Check the scalar C callbacks. The C API has no explicit collection hook."""
    lib = bindings(library)
    callback = c.CFUNCTYPE(c.c_void_p, c.c_void_p, c.POINTER(Val), c.c_size_t, c.POINTER(Val), c.c_size_t)
    events = []

    @callback
    def host_add(user, args, np, results, nr):
        events.append(("host_add", np, nr))
        if (np, nr) == (2, 1):
            results[0] = Val(0, args[0].bits * 10 + args[1].bits)

    @callback
    def observe(user, args, np, results, nr):
        events.append(("gc", np, nr))

    err = c.c_void_p()
    engine = lib.wtime_engine_new(None, c.byref(err))
    assert engine, message(lib, err)
    linker = lib.wtime_linker_new(engine, c.byref(err))
    assert linker, message(lib, err)
    try:
        for name, np, nr, func in ((b"host_add", 2, 1, host_add), (b"gc", 0, 0, observe)):
            params, results = (c.c_uint8 * np)(), (c.c_uint8 * nr)()
            status = lib.wtime_linker_define_func(linker, b"env", name, params, np, results, nr, func, None, None)
            assert not status, message(lib, status)
        for key, calls in (("chained", [(b"run", (11, 22, 33, 44), 110)]),
                           ("callback", [(b"bind_suspended", (123, 45), 168),
                                         (b"host_cont", (7, 8), 78), (b"throw_gc_box", (999,), 999)])):
            image = fixtures[key].with_suffix(".cwasm").read_bytes()
            mod = lib.wtime_module_deserialize(engine, image, len(image), c.byref(err))
            assert mod, message(lib, err)
            store = lib.wtime_store_new(engine, c.byref(err))
            assert store, message(lib, err)
            inst = lib.wtime_linker_instantiate(linker, store, mod, c.byref(err))
            try:
                assert inst, (key, message(lib, err))
                for export, inputs, want in calls:
                    args = (Val * len(inputs))(*(Val(0, i) for i in inputs))
                    out = Val()
                    status = lib.wtime_instance_call(store, inst, export, args, len(args), c.byref(out), 1)
                    assert not status, (key, export, message(lib, status))
                    assert (out.kind, out.bits) == (0, want), (export, out.kind, out.bits, want)
            finally:
                lib.wtime_instance_delete(inst)
                lib.wtime_store_delete(store)
                lib.wtime_module_delete(mod)
    finally:
        lib.wtime_linker_delete(linker)
        lib.wtime_engine_delete(engine)
    assert events == [("gc", 0, 0)] * 3 + [("host_add", 2, 1), ("gc", 0, 0)], events
    print(f"{library}: 4 calls and 5 callback events matched, no forced collection")


def stack_lifetime(client, fixtures, cases):
    """Use the original guests for discard, reachable roots and two nested workers."""
    def check(module, commands, expected):
        path = module.with_suffix(".cwasm")
        p = subprocess.run([client, "--allow-files", client.parent, "--", "--allow-precompiled",
                            f"instantiate\t{path}", *commands], timeout=30, capture_output=True, text=True)
        assert p.returncode == 0 and p.stdout.splitlines() == ["ok", *expected], (path, p.returncode, p.stdout, p.stderr)

    discard = "invoke\tpark_and_discard\t1"
    check(fixtures["reclaim"], ["stack-budget\t2", *([discard, "collect", "stacks"] * 8)],
          ["ok i32:1", "stacks 0"] * 8)
    check(fixtures["reclaim"], ["stack-budget\t6", "invoke\tpark_into_global\t0", "invoke\tpark_into_table\t0",
                      "inspect\tpark_into_struct\t1\tpin", "invoke\tpark_bound_in_cont\t0",
                      discard, discard, "stacks", "collect", "stacks", "collect", "stacks",
                      discard, discard, "stacks", "collect", "stacks",
                      "invoke\tresume_global\t1", "invoke\tresume_table\t1",
                      "inspect\tresume_from_struct\t1\tpinned", "invoke\tresume_bound_outer\t1", "stacks"],
          ["ok", "ok", "ok structref:nonnull", "ok", "ok i32:1", "ok i32:1", "stacks 6", "stacks 4", "stacks 4",
           "ok i32:1", "ok i32:1", "stacks 6", "stacks 4", "ok i32:101", "ok i32:202", "ok i32:303", "ok i32:404",
           "stacks 0"])
    check(fixtures["pool"], ["stack-budget\t2", "invoke\texceed_three_fibers\t1", "stacks",
                   "invoke\tpark_two_fibers\t1", "collect", "stacks", "invoke\tfinish_parked\t1", "stacks"],
          ["trap maximum concurrent stacks limit of 2 reached", "stacks 0", "ok i32:1", "stacks 2",
           "ok i32:42", "stacks 0"])
    loop = cases["original-cont_stack_size_high_frequency_yield_loop_reuses_compact_pooled_stack"]
    module = next(file for _, op, _, file in loop if op == "module")
    check(module, ["stack-budget\t4", "stack-size\t65536",
                   *(["invoke\tdrive\t1\ti32:1000", "stacks", "warm-stacks"] * 2)],
          ["ok i32:500500", "stacks 0", "warm 1"] * 2)
    print(f"{client}: idle collection preserved global, table, struct, bound and nested continuation roots")
    print(f"{client}: two 1,000-yield calls left one scrubbed 64 KiB stack and no active stacks")


def c_snapshots(libraries, image, case):
    """Exchange original bytes across independent Engines and verify one-shot handles."""
    counter = case == "restore"
    with ExitStack() as cleanup:
        clients = []
        for path in libraries:
            lib = bindings(path)
            ptr = c.c_void_p
            for name, result, *args in (
                ("store_capture_snapshot", ptr, ptr, c.POINTER(ptr)),
                ("snapshot_to_bytes", ptr, ptr, c.POINTER(Bytes)),
                ("snapshot_from_bytes", ptr, c.c_char_p, c.c_size_t, c.POINTER(ptr)),
                ("snapshot_delete", None, ptr),
                ("store_restore_snapshot", ptr, ptr, ptr),
            ):
                fn = getattr(lib, "wtime_" + name)
                fn.argtypes, fn.restype = args, result
            err = ptr()
            engine = lib.wtime_engine_new(None, c.byref(err))
            assert engine, message(lib, err)
            cleanup.callback(lib.wtime_engine_delete, engine)
            mod = lib.wtime_module_deserialize(engine, image, len(image), c.byref(err))
            assert mod, message(lib, err)
            cleanup.callback(lib.wtime_module_delete, mod)
            store = lib.wtime_store_new(engine, c.byref(err))
            assert store, message(lib, err)
            cleanup.callback(lib.wtime_store_delete, store)
            instance = lib.wtime_instance_new(store, mod, c.byref(err))
            assert instance, message(lib, err)
            cleanup.callback(lib.wtime_instance_delete, instance)
            clients.append((lib, store, instance))

        def capture(lib, store):
            snap = lib.wtime_store_capture_snapshot(store, c.byref(err))
            assert snap, message(lib, err)
            cleanup.callback(lib.wtime_snapshot_delete, snap)
            data = Bytes()
            status = lib.wtime_snapshot_to_bytes(snap, c.byref(data))
            assert not status, message(lib, status)
            raw = c.string_at(data.data, data.len)
            lib.wtime_bytes_delete(c.byref(data))
            assert sha256(raw[:-32]).digest() == raw[-32:]
            if case == "pool":
                assert len(raw) == 4065
            return raw

        def content(raw):
            # Empty heap. The producer's old-space base can vary between collections.
            assert raw[25:33] == bytes(8)
            return raw[:17] + raw[25:-32]

        def call(lib, store, instance, name, want=None, arg=None):
            value, out = Val(0, arg or 0), Val()
            status = lib.wtime_instance_call(store, instance, name, c.byref(value), int(arg is not None),
                                             c.byref(out), int(want is not None))
            if isinstance(want, str):
                assert message(lib, status) == want
                return
            assert not status, message(lib, status)
            if want is not None:
                assert (out.kind, out.bits) == (0, want), (name, out.bits, want)

        def restore(client, raw):
            lib, store, _ = client
            snap = lib.wtime_snapshot_from_bytes(raw, len(raw), c.byref(err))
            assert snap, message(lib, err)
            cleanup.callback(lib.wtime_snapshot_delete, snap)
            return message(lib, lib.wtime_store_restore_snapshot(store, snap))

        if case == "graph":
            empty = [capture(*client[:2]) for client in clients]
            for client in clients:
                call(*client, b"build", arg=30)
            wires = [capture(*client[:2]) for client in clients]
            for client, before, wire in zip(clients, reversed(empty), reversed(wires)):
                size = struct.unpack_from("<I", wire, 25)[0]
                assert size == 2104, size
                call(*client, b"build", arg=100)
                # Recompute the digest so both readers check the card index.
                payload = bytearray(wire[:-32])
                payload[33 + size] ^= 8
                reason = restore(client, bytes(payload) + sha256(payload).digest())
                assert "card index" in reason, reason
                call(*client, b"bump", 108, 1)
                problem = restore(client, wire)
                assert problem is None, problem
                call(*client, b"bump", 42, 5)
                assert restore(client, before) is None
                assert content(capture(*client[:2])) == content(before)
                assert restore(client, wire) is None
                call(*client, b"bump", 38, 1)
            print("Both hosts restored a cyclic graph with 520 aliases and rejected a mismatched card index")
            return

        if case == "managed":
            for client in clients:
                call(*client, b"setup")
            wires = [capture(*client[:2]) for client in clients]
            for client, wire in zip(clients, reversed(wires)):
                assert struct.unpack_from("<I", wire, 25)[0] == 112
                call(*client, b"bump_box", 101, 100)
                problem = restore(client, wire)
                assert problem is None, problem
                call(*client, b"bump_box", 2, 1)
                # Allocate more than the Goose native heap before resuming.
                call(*client, b"churn", arg=600000)
                call(*client, b"run_all", 1598, 10)
                call(*client, b"resume_consumed", "continuation already consumed")
                problem = restore(client, wire)
                assert problem is None, problem
                call(*client, b"bump_box", 3, 2)
                call(*client, b"run_all", 1638, 20)
            print("Both hosts restored bound heap objects, nested handles and four independent roots")
            return

        if case == "functions":
            initial = [capture(*client[:2]) for client in clients]
            for client in clients:
                call(*client, b"extend", 1)
                call(*client, b"indirect", 42)
            grown = [capture(*client[:2]) for client in clients]
            assert content(initial[0]) == content(initial[1])
            assert content(grown[0]) == content(grown[1])
            for client, before, after in zip(clients, reversed(initial), reversed(grown)):
                assert restore(client, before) is None
                assert content(capture(*client[:2])) == content(before)
                assert restore(client, after) is None
                call(*client, b"indirect", 42)
            print("Both hosts exchanged a grown function table and restored its original length")
            return

        if case in ("bound", "nested", "tables"):
            for client in clients:
                call(*client, b"bind", arg=10)
            bound = [capture(lib, store) for lib, store, _ in clients]
            assert content(bound[0]) == content(bound[1]), case
            consumed = []
            for client, wire in zip(clients, reversed(bound)):
                call(*client, b"bind", arg=99)
                assert restore(client, wire) is None
                assert restore(client, wire) is None
                call(*client, b"finish", 42, 9)
                consumed.append(capture(*client[:2]))
            assert content(consumed[0]) == content(consumed[1]), case
            for client, before, after in zip(clients, reversed(bound), reversed(consumed)):
                assert restore(client, before) is None
                assert restore(client, after) is None
                call(*client, b"finish", "continuation already consumed", 9)
                assert restore(client, before) is None
                call(*client, b"finish", 43, 10)
            print(f"{case}: both hosts restored bound and consumed handles, including repeated restore")
            return

        if case == "typed":
            for client in clients:
                call(*client, b"init")
            wires = [capture(lib, store) for lib, store, _ in clients]
            assert content(wires[0]) == content(wires[1])
            for client, peer in zip(clients, reversed(wires)):
                assert restore(client, peer) is None
                # Replay the two type and generation checks from stack_switching.rs.
                pos = peer.index(struct.pack("<Q", (1 << 32) | 1))
                for key, reason in (((1 << 32) | 2, "mismatch"), ((2 << 32) | 1, "outside arena")):
                    payload = bytearray(peer[:-32])
                    struct.pack_into("<Q", payload, pos, key)
                    assert reason in restore(client, bytes(payload) + sha256(payload).digest())
                    assert content(capture(*client[:2])) == content(peer)
            print("Both hosts rejected mismatched and future-generation handles before mutation")
            return

        # The C ABI exposes scalar globals but cannot publish the Rust
        # test's separate Rooted<EqRef>. Check the counter before and after.
        if counter:
            for client in clients:
                call(*client, b"set_counter", arg=999)
        wires = [capture(lib, store) for lib, store, _ in clients]
        assert content(wires[0]) == content(wires[1])
        for client, peer in zip(clients, reversed(wires)):
            lib, store, instance = client
            if counter:
                call(*client, b"set_counter", arg=10)
            snap = lib.wtime_snapshot_from_bytes(peer, len(peer), c.byref(err))
            assert snap, message(lib, err)
            cleanup.callback(lib.wtime_snapshot_delete, snap)
            call(*client, b"park_cont" if counter else b"park_two_fibers", 1)
            suffix = " StoreSnapshot while live suspended stack-switching continuation fibers exist"
            assert not lib.wtime_store_capture_snapshot(store, c.byref(err))
            assert message(lib, err) == "cannot capture" + suffix
            assert message(lib, lib.wtime_store_restore_snapshot(store, snap)) == "cannot restore" + suffix
            if counter:
                call(*client, b"get_counter", 10)
            call(*client, b"resume_cont" if counter else b"finish_parked", 42)
            status = lib.wtime_store_restore_snapshot(store, snap)
            assert not status, message(lib, status)
            if counter:
                call(*client, b"get_counter", 999)
            assert content(capture(lib, store)) == content(peer)
        print("Both C hosts rejected live suspended snapshots and restored each other's idle snapshots")


def c_pool(library, image):
    """The stack budget belongs to the Engine, including parked stacks in other Stores."""
    lib = bindings(library)
    for name, result, *args in (("new", c.c_void_p), ("delete", None, c.c_void_p),
                                ("pooling", None, c.c_void_p, c.c_bool, c.c_uint32),
                                ("cont_stack_size", None, c.c_void_p, c.c_size_t)):
        fn = getattr(lib, "wtime_config_" + name)
        fn.argtypes, fn.restype = args, result
    err = c.c_void_p()
    cfg = lib.wtime_config_new()
    lib.wtime_config_pooling(cfg, True, 2)
    lib.wtime_config_cont_stack_size(cfg, 256 * 1024)
    engine = lib.wtime_engine_new(cfg, c.byref(err))
    lib.wtime_config_delete(cfg)
    assert engine, message(lib, err)
    stores, instances = [], []
    mod = None
    limit = "maximum concurrent stacks limit of 2 reached"

    def call(i, name, want):
        out = Val()
        status = lib.wtime_instance_call(stores[i], instances[i], name.encode(), None, 0, c.byref(out), 1)
        actual = message(lib, status) if status else out.bits
        assert actual == want, (library, i, name, actual, want)

    try:
        mod = lib.wtime_module_deserialize(engine, image, len(image), c.byref(err))
        assert mod, message(lib, err)
        for _ in range(2):
            stores.append(lib.wtime_store_new(engine, c.byref(err)))
            assert stores[-1], message(lib, err)
            instances.append(lib.wtime_instance_new(stores[-1], mod, c.byref(err)))
            assert instances[-1], message(lib, err)
        call(0, "exceed_three_fibers", limit)
        call(0, "park_two_fibers", 1)
        call(1, "park_two_fibers", limit)
        call(0, "finish_parked", 42)
        call(1, "park_two_fibers", 1)
        lib.wtime_instance_delete(instances.pop())
        lib.wtime_store_delete(stores.pop())
        call(0, "park_two_fibers", 1)
        call(0, "finish_parked", 42)
    finally:
        for instance in instances:
            lib.wtime_instance_delete(instance)
        for store in stores:
            lib.wtime_store_delete(store)
        lib.wtime_module_delete(mod)
        lib.wtime_engine_delete(engine)
    print(f"{library}: shared stack limit, unwind, resume and abandonment passed")


def c_lifetime(library, image):
    """Interleave two Stores, rebind a suspended handle and abandon a live stack."""
    lib = bindings(library)
    err = c.c_void_p()
    engine = lib.wtime_engine_new(None, c.byref(err))
    assert engine, message(lib, err)
    mod = None
    stores = []
    instances = []

    def call(i, name, arg=None, result=None, trap=None):
        value = Val(0, arg or 0)
        out = Val()
        status = lib.wtime_instance_call(stores[i], instances[i], name.encode(),
                                         c.byref(value), int(arg is not None), c.byref(out), int(name == "finish"))
        text = message(lib, status)
        assert text == trap, (library, i, name, text, trap)
        if result is not None:
            assert (out.kind, out.bits) == (0, result), (library, i, name, out.kind, out.bits, result)

    try:
        mod = lib.wtime_module_deserialize(engine, image, len(image), c.byref(err))
        assert mod, message(lib, err)
        for _ in range(2):
            stores.append(lib.wtime_store_new(engine, c.byref(err)))
            assert stores[-1], message(lib, err)
            instances.append(lib.wtime_instance_new(stores[-1], mod, c.byref(err)))
            assert instances[-1], message(lib, err)
        call(0, "park", 37)
        call(1, "park", 9)
        call(1, "bind", 123)
        call(0, "bind", 5)
        call(0, "finish", result=42)
        call(0, "finish", trap="continuation already consumed")
        call(0, "park", 99)
        call(0, "bind", 8)
        lib.wtime_instance_delete(instances[0])
        instances[0] = None
        lib.wtime_store_delete(stores[0])
        stores[0] = None
        call(1, "finish", result=132)
    finally:
        for instance in instances:
            lib.wtime_instance_delete(instance)
        for store in stores:
            lib.wtime_store_delete(store)
        lib.wtime_module_delete(mod)
        lib.wtime_engine_delete(engine)
    print(f"{library}: suspended and bound continuations survived interleaved calls and Store teardown")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rust-store", type=Path, required=True)
    parser.add_argument("--cache", type=Path, default=ROOT / ".cache")
    parser.add_argument("--conformance", type=Path, default=ROOT / "build/wtime-conformance")
    parser.add_argument("--library", type=Path, default=ROOT / "build/libwtime_c_api.so")
    parser.add_argument("--goosew", default="goosew")
    parser.add_argument("--wtime-aot", required=True)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as work:
        tmp = Path(work)
        rust = build_store_client(args.rust_store, tmp, "simd")
        goose = build_linux_test(tmp, "memory_links", args.goosew, args.wtime_aot)
        cases = encode(args.cache, tmp, args.conformance)
        cases.update(original_examples(args.rust_store, tmp, args.conformance))
        fixtures = callback_fixtures(args.rust_store, tmp, args.conformance)
        libraries = (args.rust_store / "tools/wtime-c-api/target/debug/libwtime_c_api.so", args.library)
        other = {}
        for lib in libraries:
            compile_images(lib, cases, fixtures)
            replay(rust, cases)
            replay(goose, cases)
            forced_collections(goose, fixtures, other)
            stack_lifetime(goose, fixtures, cases)
            for case in ("pool", "restore", "bound", "nested", "tables", "functions", "typed", "managed", "graph"):
                c_snapshots(libraries, fixtures[case].with_suffix(".cwasm").read_bytes(), case)
            if not other:
                for key in ("callee", "caller"):
                    image = fixtures[key].with_suffix(".cwasm")
                    saved = image.with_suffix(".rust.cwasm")
                    image.rename(saved)
                    other[key] = f"instantiate\t{saved}"
            for library in libraries:
                c_calls(library, cases)
                c_lifetime(library, fixtures["lifetime"].with_suffix(".cwasm").read_bytes())
                c_callbacks(library, fixtures)
                c_pool(library, fixtures["pool"].with_suffix(".cwasm").read_bytes())
