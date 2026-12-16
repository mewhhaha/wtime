"""Compare Goose .cwasm metadata with native Rust Store artifacts."""
import argparse
import hashlib
import os
from pathlib import Path
import re
import shutil
import struct
import subprocess
import tempfile
from unittest.mock import patch

from test import (ROOT, build_linux_test, build_test, check_aggregates, check_canonical_calls,
                  check_native_async, stream_inputs)

INPUTS = ROOT / "tests/fixtures/precompiled"


def check_async_inputs(tmp, host, libs):
    # Add byte comparisons to a temporary copy. Keep the upstream test
    # bodies, including all validation and execution assertions, intact.
    original = host.parent / "wtime-component/tests/component_async.rs"
    source = original.read_text()
    fixtures = {
        "end_to_end_interpreter_executes_async_component_builtins": "interp-builtins",
        "remediation_upstream_opcodes_reject_bad_bytes_and_execute_context_yield_backpressure": "interp-context",
        "remediation_max_flat_async_params_4_and_void_retptr": "interp-sum5",
        "remediation_is_async_validation_and_linker_matching": "interp-ping",
        "remediation_interpreter_callback_async_lift_blocked_read_commit_and_empty_poll_zero": "interp-event",
        "remediation_per_task_return_stack_double_return_and_missing_void_return": "task-void",
        "remediation_stream_write_and_async_lower_journaled_rollback_and_result_mismatch": "interp-badresult",
    }

    def compare(match):
        test = re.findall(r"^fn (\w+)\(", source[:match.start()], re.M)[-1]
        path = ROOT / "tests/fixtures/component/async" / (fixtures.pop(test) + ".wasm")
        return (f'assert_eq!({match[1]}.as_slice(), &include_bytes!(r#"{path}"#)[..]);\n    '
                + match[0])

    modified = re.sub(r"let (?:component|comp) = Component::from_binary\(&(\w+)\).unwrap\(\);", compare, source)
    if fixtures:
        raise AssertionError(f"unmatched original async inputs: {sorted(fixtures)}")
    src = tmp / "component_async.rs"
    src.write_text(modified)
    binary = tmp / "component_async_original"
    cmd = ["rustc", "--edition", "2024", "--test", src,
           "-L", f"dependency={libs['wtime_component'].parent}", "-o", binary]
    for name in ("wtime_runtime", "wtime_component", "wtime_types"):
        cmd += ["--extern", f"{name}={libs[name]}"]
    subprocess.run(cmd, check=True, cwd=host)
    subprocess.run([binary], check=True, timeout=60, cwd=original.parent.parent)


def capture_model_tests(tmp, host, libs):
    """Keep the original assertions, exporting the guest allocator, flat values and memory."""
    src = (host.parent / "wtime-component/tests/component_model.rs").read_text()
    start = src.index("fn canonical_abi_roundtrip_all_types_and_string_encodings()")
    end = src.index("\n#[test]", start)
    body = src[start:end]
    body = body.replace("engine.compile(&cm.finish())", """engine.compile(&{
        let wasm = cm.finish();
        fs::write("allocator.wasm", &wasm).unwrap();
        wasm
    })""")
    body = body.replace("    assert_eq!(lifted, sample);", """    assert_eq!(lifted, sample);
    let mut snapshot = store.read_memory(mem, 0, 2048).unwrap();
    for v in flat {
        let (tag, bits) = match v {
            Value::I32(x) => (0, x as u32 as u64),
            Value::I64(x) => (1, x as u64),
            Value::F32(x) => (2, x as u64),
            Value::F64(x) => (3, x),
            _ => panic!("unexpected flat slot"),
        };
        snapshot.push(tag);
        snapshot.extend_from_slice(&bits.to_le_bytes());
    }
    fs::write("canonical.bin", snapshot).unwrap();""")
    test = tmp / "component_model.rs"
    test.write_text(src[:start] + body + src[end:])
    binary = tmp / "model_tests"
    cmd = ["rustc", "--edition", "2024", "--test", test,
           "-L", f"dependency={libs['wtime_component'].parent}", "-o", binary]
    for name in ("wtime_runtime", "wtime_component", "wtime_types", "wtime_wasi"):
        cmd += ["--extern", f"{name}={libs[name]}"]
    subprocess.run(cmd, check=True, cwd=host)
    subprocess.run([binary, "canonical_abi_", "canon_overflowing_list_and_string_pointers"],
                   check=True, cwd=tmp, timeout=60)


def check_component_references(tmp, host, aggregates, canonical):
    from check_run_original import dependencies

    libs = dependencies(host)
    check_async_inputs(tmp, host, libs)
    capture_model_tests(tmp, host, libs)
    subprocess.run([canonical, "--allow-files", tmp, "--", "--model",
                    tmp / "allocator.wasm", tmp / "canonical.bin"], check=True, timeout=60)
    for name, source, inputs in [
        ("async_reference", "async/oracle.rs.in", stream_inputs(tmp)),
        ("aggregate_reference", "aggregate.rs.in", [aggregates, ROOT / "tests/fixtures/component/compact.wasm"]),
    ]:
        src = ROOT / "tests/fixtures/component" / source
        binary = tmp / name
        cmd = ["rustc", "--edition", "2024", "--crate-name", name, src,
               "-L", f"dependency={libs['wtime_aot_host'].parent}", "-o", binary]
        for dep in ("wtime_runtime", "wtime_component", "wtime_aot_host", "wtime_component_host"):
            cmd += ["--extern", f"{dep}={libs[dep]}"]
        subprocess.run(cmd, check=True, cwd=host)
        subprocess.run([binary, *inputs], check=True, timeout=60)


def nested_component():
    # Component section 4 contains a complete component. Include two siblings
    # so walking only the top-level module list or swapping the order fails.
    data = bytearray(b"\0asm\x0d\0\x01\0")
    for name in ("p2", "p3"):
        child = (INPUTS / f"{name}.wasm").read_bytes()
        assert 128 <= len(child) < 16384
        data.extend((4, 128 | (len(child) & 127), len(child) >> 7))
        data.extend(child)
    return data


def reference_build_id(debug):
    ids = {bytes(int(v, 16) for v in re.findall(r"0x([0-9a-f]{2})", p.read_text()))
           for p in (debug / "build").glob("wtime-aot-host-*/out/bundle_build_id.rs")}
    if len(ids) != 1 or len(next(iter(ids))) != 32:
        raise RuntimeError(f"expected a single Rust Store compiler build ID under {debug}")
    return ids.pop()


STORE_TARGETS = ("x86_64-linux", "aarch64-linux", "x86_64-macos", "aarch64-macos", "x86_64-windows")
KINDS = {"p1": "core", "p2": "component 2", "p3": "component 2", "nested": "component 4"}
PROFILES = ("", "fuel", "epoch", "spectre")


def capture_images(folder, debug, *, prefix=()):
    """Run on the source OS. Save the compiler identity independently of the test files."""
    rust = debug / ("wtime-run.exe" if os.name == "nt" else "wtime-run")
    folder.mkdir(exist_ok=True, parents=True)
    with tempfile.TemporaryDirectory() as td:
        nested = Path(td) / "nested.wasm"
        nested.write_bytes(nested_component())
        probe = Path(td) / "probe.cwasm"
        subprocess.run([*prefix, rust, "compile", INPUTS / "p1.wasm", "-o", probe], check=True, timeout=30)
        base = probe.read_bytes()
        assert base.endswith(b"WTMS0003")
        (folder / "config").write_bytes(reference_build_id(debug) + base[-24:-20])
        for name in KINDS:
            src = nested if name == "nested" else INPUTS / f"{name}.wasm"
            for option in PROFILES:
                flags = [f"--{option}"] if option else []
                image = folder / f"{name}-{option or 'default'}.cwasm"
                subprocess.run([*prefix, rust, "compile", *flags, src, "-o", image], check=True, timeout=30)


def check(tmp, debug, elf, target="x86_64-linux", *, prefix=()):
    folder = tmp / "local"
    capture_images(folder, debug, prefix=prefix)
    check_images(tmp, folder, elf, target, prefix=prefix, local_rust=debug / "wtime-run")


def check_images(tmp, folder, elf, target, *, prefix=(), local_rust=None):
    profile = tmp / "profile"
    profile.write_bytes((folder / "config").read_bytes())
    image = tmp / "input.cwasm"
    output = tmp / "output.cwasm"

    def inspect(data, option="", *, error=None, kind=None, expected=None, platform=target):
        image.write_bytes(data)
        output.unlink(missing_ok=True)
        result = subprocess.run([*prefix, elf, "--allow-files", tmp, "--", profile, option or "default",
                                 image, output, platform],
                                capture_output=True, timeout=15)
        if error:
            assert (result.returncode, result.stdout, result.stderr) == (1, b"", error.encode()), result
            assert not output.exists()
        else:
            assert (result.returncode, result.stdout, result.stderr) == (0, f"{kind}\n".encode(), b""), result
            if kind == "unrecognized":
                assert not output.exists()
            else:
                assert output.read_bytes() == (data if expected is None else expected)

    images = {}
    for name, kind in KINDS.items():
        for option in PROFILES:
            data = (folder / f"{name}-{option or 'default'}.cwasm").read_bytes()
            inspect(data, option, kind=kind)
            if not option:
                images[name] = data
                # Only execute byte-identical copies of the local compiler's two commands.
                if local_rust and name in ("p1", "p2"):
                    run = subprocess.run([*prefix, local_rust, "--allow-precompiled", output],
                                         capture_output=True, timeout=30)
                    assert (run.returncode, run.stdout, run.stderr) == (
                        7 if name == "p1" else 0, f"hello-cwasm-{name}\n".encode(), b""), run
    print(f"{target} reproduced 16 Rust .cwasm files byte for byte")
    if local_rust:
        print("Rust ran both rewritten commands")
    base = images["p1"]
    for foreign in STORE_TARGETS:
        if foreign != target:
            inspect(base, platform=foreign, error="serialized module version mismatch with Engine")
            inspect(images["p2"], platform=foreign,
                    error="precompiled component bundle compatibility hash mismatch with Engine")
    print("Both core and component metadata rejected for all four foreign targets")

    # Earlier versions did not carry an ISA requirement. Re-encoding
    # either legacy layout writes a v3 trailer with a zero ISA mask.
    _, version_len, size = struct.unpack_from("<IIQ", base, len(base) - 24)
    version = base[size:-24]
    assert len(version) == version_len
    canonical = base[:-24] + bytes(4) + base[-20:]
    v1 = b"WTMS0001" + struct.pack("<I", version_len) + version + struct.pack("<Q", size) + base[:size]
    v2 = base[:-24] + struct.pack("<IQ", version_len, size) + b"WTMS0002"
    inspect(v1, kind="core", expected=canonical)
    inspect(v2, kind="core", expected=canonical)
    print("WTMS0001 and WTMS0002 envelopes decoded and normalized to WTMS0003")

    # Exercise raw Wasm detection, an unrelated suffix, and genuine envelopes
    # with invalid metadata. Never pass modified native images to an executor.
    inspect((INPUTS / "p1.wasm").read_bytes(), kind="unrecognized")
    inspect(bytes(128) + base[-24:], kind="unrecognized")
    inspect(base[:-16] + bytes(8) + b"WTMS0003", kind="unrecognized")
    inspect(base, "fuel", error="serialized module version mismatch with Engine")
    bundle = images["p3"]
    inspect(bundle[:95], error="truncated or invalid precompiled component bundle header")
    inspect(bundle, "fuel", error="precompiled component bundle compatibility hash mismatch with Engine")
    inspect(bundle, "epoch", error="precompiled component bundle configuration fingerprint mismatch with Engine")
    inspect(bundle[:-1], error="precompiled component bundle SHA-256 integrity check failed")

    def change(data, error):
        data = bytearray(data)
        data[52:84] = hashlib.sha256(data[84:]).digest()
        inspect(data, error=error)

    change(bundle + b"x", "precompiled component bundle contains trailing bytes after last module entry")
    change(bundle[:-1], "precompiled component bundle truncated in module artifact payload")
    change(bundle[:92] + struct.pack("<I", 4097) + bundle[96:],
           "precompiled component bundle module count 4097 exceeds limit 4096")
    first = 96 + struct.unpack_from("<Q", bundle, 84)[0]
    change(bundle[:first], "precompiled component bundle truncated in module entry header")
    changed = bytearray(bundle)
    changed[first] ^= 1
    change(changed, "precompiled component bundle core Module artifact source Wasm SHA-256 mismatch with entry digest")
    second = first + 40 + struct.unpack_from("<Q", bundle, first + 32)[0]
    change(bundle[:first] + bundle[second:] + bundle[first:second],
           "precompiled component bundle core module SHA-256 mismatch against embedded Wasm binary")
    change(bundle[:92] + struct.pack("<I", 1) + bundle[96:second],
           "precompiled component bundle has fewer core modules than component binary")
    change(bundle[:92] + struct.pack("<I", 3) + bundle[96:] + bundle[first:second],
           "precompiled component bundle contains extra unused core modules")
    for pos, error in ((24, "configuration fingerprint mismatch with Engine"),
                       (-17, "SHA-256 integrity check failed")):
        flipped = bytearray(bundle)
        flipped[pos] ^= 1
        inspect(flipped, error="precompiled component bundle " + error)
    print("18 format, configuration, integrity, entry framing and source identity checks passed")


def compare_cli(tmp, rust, runner, conf, *, goose=False):
    """Only opt in for pristine images just built by a local compiler."""
    compiler = runner if goose else rust
    print(f"Comparing execution of artifacts generated by {compiler}")
    from check_run_limits import CASES, encode

    image = tmp / "module.bin"  # dispatch by content, not filename
    comparisons = 0

    def compile_image(wasm, *flags):
        image.unlink(missing_ok=True)
        subprocess.run([compiler, "compile", *flags, wasm, "-o", image], check=True, timeout=30)

    def compare(*args, expected=None):
        nonlocal comparisons

        def run(exe):
            p = subprocess.run([exe, *args], capture_output=True, timeout=15)
            return p.returncode, p.stdout, p.stderr

        oracle = run(rust)
        if expected is not None:
            assert oracle == expected, (args, oracle)
        actual = run(runner)
        assert oracle == actual, (args, oracle, actual)
        comparisons += 1

    trusted = "--allow-precompiled"
    hello = (7, b"hello-cwasm-p1\n", b"")
    for name in ("p1", "p2", "p3"):
        compile_image(INPUTS / f"{name}.wasm")
        compare(image)
        compare("serve", image)
        if name == "p1":
            compare("serve", trusted, image)
            compare(trusted, image, expected=hello)
            compare(trusted, "--fuel", "100", image)  # incompatible version
    p1 = INPUTS / "p1.wasm"
    compare(trusted, p1, expected=hello)
    compare("--spectre", p1, expected=hello)
    compile_image(p1, "--spectre")
    if goose:
        assert b"\x0f\xae\xe8" in image.read_bytes(), "missing lfence in Spectre profile"
    compare(trusted, "--spectre", image, expected=hello)
    compare(trusted, image)
    compile_image(p1, "--fuel")
    for fuel in (0, 1, 13, 14, 100000):
        compare(trusted, "--fuel", str(fuel), image, expected=hello if fuel >= 14 else None)
    # WASI must use the exported memory even when it is not index zero.
    compile_image(encode(conf, tmp,
                         '(import "wasi_snapshot_preview1" "args_sizes_get" (func $args (param i32 i32) (result i32))) '
                         '(import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32))) '
                         '(memory 1 1) (memory (export "memory") 1 2)',
                         'i32.const 1 memory.grow 1 i32.const 1 i32.ne if unreachable end '
                         'i32.const 65536 i32.const 65540 call $args if unreachable end '
                         'i32.const 65536 i32.load 1 call $exit'))
    compare(trusted, image, "--", "first", "second", expected=(3, b"", b""))
    print(f"{comparisons} CLI comparisons for trust, profiles and Preview 1 output, status and diagnostics")

    for name, (threshold, prefix, body) in CASES.items():
        compile_image(encode(conf, tmp, prefix, body), "--fuel")
        for fuel in (threshold - 1, threshold):
            compare(trusted, "--fuel", str(fuel), image,
                    expected=(0, b"", b"") if fuel == threshold else None)
    print(f"{len(CASES)} native fuel thresholds matched on both sides, including full backtraces")

    table = ("(type $ty (func (param i32) (result i32))) "
             "(func $double (type $ty) local.get 0 i32.const 2 i32.mul) (func $bad) "
             "(table 3 5 funcref) (elem (i32.const 1) $double $bad)")
    # The same image must report exactly the same trap, including its PC.
    for index in (0, 2, 3):  # null, wrong function type, past the end
        compile_image(encode(conf, tmp, table, f"i32.const 7 i32.const {index} call_indirect (type $ty) drop"))
        compare(trusted, image)
    compile_image(encode(conf, tmp, "(table 1 funcref) (elem (i32.const 2) func)", ""))
    compare(trusted, image, expected=(1, b"", b"wtime-run: failed to instantiate core module: out of bounds table access\n"))
    # The effective offset is u64::MAX. Adding the size of the segment
    # must trap, including when a wrapping sum would fit.
    for kind, prefix in (
        ("table", "(func $f) (table i64 1 funcref) (elem (i64.sub (i64.const 0) (i64.const 1)) $f)"),
        ("memory", '(memory i64 1 1) (data (i64.sub (i64.const 0) (i64.const 1)) "Z")'),
    ):
        compile_image(encode(conf, tmp, prefix, ""))
        error = f"wtime-run: failed to instantiate core module: out of bounds {kind} access\n"
        compare(trusted, image, expected=(1, b"", error.encode()))
    cases = [
        ('(memory (export "memory") 1 4)',
         'i32.const 2 memory.grow i32.const 1 i32.ne if unreachable end '
         'i32.const 2 memory.grow i32.const -1 i32.ne if unreachable end i32.const 65536 i32.const 8 i32.store'),
        ('(global $g (mut i32) (i32.const 0)) (func $init i32.const 1 global.set $g) (start $init)',
         'global.get $g i32.eqz if unreachable end'),
        ('', 'unreachable'),
        ('(global $g (mut i32) (i32.const 0))', 'i32.const 1 global.get $g i32.div_u global.set $g'),
        ('(memory 1)', 'i32.const 65540 i32.load drop'),
        ('', '(result i32) i32.const 7'),
        ('(import "env" "wrong" (func $wrong))', 'call $wrong'),
        ('(import "wasi_snapshot_preview1" "proc_exit" (func $exit))', 'call $exit'),
    ]
    for prefix, body in cases:
        compile_image(encode(conf, tmp, prefix, body))
        compare(trusted, image)
    # A host write on the second page must be visible after resuming native
    # execution. Use the resulting argument count as a second callback's exit.
    compile_image(encode(conf, tmp,
                         '(import "wasi_snapshot_preview1" "args_sizes_get" (func $args (param i32 i32) (result i32))) '
                         '(import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32))) '
                         '(memory (export "memory") 1 4)',
                         'i32.const 1 memory.grow drop i32.const 65536 i32.const 65540 call $args '
                         'if unreachable end i32.const 65536 i32.load call $exit'))
    compare(trusted, image, "--", "first", "second", expected=(3, b"", b""))
    print(f"{comparisons} CLI comparisons passed in total, including growth, start, callbacks, traps and linking")


def compare_command_bundles(tmp, rust, runner):
    """Keep the original diagnostic for the same image, including its return PC."""
    import gzip
    import json
    from check_component_commands import FIXTURE, REVISION

    data = json.loads(gzip.decompress(FIXTURE.read_bytes()))
    rows = data["commands"] + data["variations"]
    assert data["revision"] == REVISION and len(rows) == 18
    source, image = tmp / "command.wasm", tmp / "command.cwasm"
    # Both errors originate in the first defined function. Its function
    # and module offsets agree but change when fuel checks are emitted.
    frame = re.compile(rb"\nwasm backtrace:\n    0: module\[2\]\+0x([1-9a-f][0-9a-f]*) - func\[4\] `run`\+0x\1\n\n\Z")

    def invoke(tool, fuel):
        flags = ["--fuel", "10000"] if fuel else []
        proc = subprocess.run([tool, "--allow-precompiled", *flags, image],
                              capture_output=True, timeout=15)
        return proc.returncode, proc.stdout, proc.stderr

    for name, raw, expected in rows:
        source.write_bytes(bytes.fromhex(raw))
        traced = name in ("unaligned", "out-of-bounds")
        previous = {}
        for fuel in ([False, True] if traced else [False]):
            for compiler in (rust, runner):
                image.unlink(missing_ok=True)
                flags = ["--fuel"] if fuel else []
                subprocess.run([compiler, "compile", *flags, source, "-o", image],
                               check=True, timeout=30)
                if compiler == rust:
                    oracle = invoke(rust, fuel)
                    if not fuel:
                        assert oracle == (expected[0], bytes.fromhex(expected[1]), bytes.fromhex(expected[2])), name
                actual = invoke(runner, fuel)
                if compiler == rust or not traced:
                    assert actual == oracle, (name, compiler, oracle, actual)
                if compiler == runner:
                    raw_flags = ["--fuel", "10000"] if fuel else []
                    proc = subprocess.run([runner, *raw_flags, source], capture_output=True, timeout=15)
                    assert (proc.returncode, proc.stdout, proc.stderr) == actual, (name, fuel, proc, actual)
                if traced:
                    match = frame.search(actual[2])
                    assert match and actual[:2] == oracle[:2] and (
                        actual[2][:match.start()] == oracle[2].split(b"\nwasm backtrace:")[0]
                    ), (name, compiler, oracle, actual)
                    assert previous.get(compiler) != match[1], (name, compiler, actual)
                    previous[compiler] = match[1]
    print("18 original Preview 2 commands and 2 fuel variants matched exactly on Rust images")
    print("Goose images matched with compiler-specific return PCs for both callback failures")


def compare_components(tmp, rust, runner):
    import socket
    from check_http import server_process, shutdown_log

    image = tmp / "component.cwasm"

    def compile_image(name, *flags):
        image.unlink(missing_ok=True)
        subprocess.run([rust, "compile", *flags, INPUTS / f"{name}.wasm", "-o", image],
                       check=True, timeout=30)

    def call(exe, flags):
        result = subprocess.run([exe, "--allow-precompiled", *flags, image],
                                capture_output=True, timeout=15)
        return result.returncode, result.stdout, result.stderr

    count = 0
    for option in ("", "--spectre", "--fuel"):
        compile_image("p2", *([option] if option else []))
        cases = [(), ("--spectre",), ("--fuel", "100000")]
        if option == "--fuel":
            cases.extend([("--fuel", str(n)) for n in range(16)])
        for flags in cases:
            oracle = call(rust, flags)
            actual = call(runner, flags)
            if (flags[0] if flags else "") == option and (option != "--fuel" or flags[1] == "100000"):
                assert oracle == (0, b"hello-cwasm-p2\n", b""), oracle
            assert actual == oracle, (option, flags, oracle, actual)
            count += 1
    print(f"{count} native Preview 2 CLI results matched, including profiles and fuel boundaries")

    compile_image("p3")
    for h2 in (False, True):
        for exe in (rust, runner):
            flags = ("--allow-precompiled",)
            if h2:
                flags += ("--pooling", "--pooling-max-instances", "16", "--workers", "2",
                          "--shutdown-timeout-ms", "3000", "--access-log")
            with server_process(exe, image, flags=flags, http2=h2) as (addr, proc):
                with socket.create_connection(addr, timeout=10) as conn, conn.makefile("rb") as stream:
                    conn.sendall(b"GET /hello HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                    data = stream.read()
                    assert data.startswith(b"HTTP/1.1 200 OK\r\n") and data.endswith(b"hello-p3"), (exe, data)
                if h2:
                    subprocess.run(["node", Path(__file__).with_name("h2.mjs"), f"http://127.0.0.1:{addr[1]}", "3"],
                                   check=True, timeout=20)
                proc.terminate()
                log = shutdown_log(proc)
                if h2:
                    assert len(log) == 4, log
                    for event in (b"HTTP/1.1 method=GET path=/hello status=200", b"HTTP/2 method=GET path=/hello status=200",
                                  b"HTTP/2 method=GET path=/stream status=200", b"HTTP/2 method=POST path=/echo status=201"):
                        assert any(event in line for line in log), log
                else:
                    assert not log, log
    print("Native Preview 3 serving matched for HTTP/1.1, pooled multiplexed HTTP/2, trailers, access logs and shutdown")


def check_pool_resources(tmp, rust, runner):
    """Compare HTTP admission and module limits, including imports and repeated instances."""
    from check_http import GUESTS, framing_request, server_process

    raw = (GUESTS / "http-framing.wasm").read_bytes()
    source = tmp / "pool.wasm"
    image = tmp / "pool.cwasm"

    def serve(tool, guest, flags, limit, reject):
        options = ("--pooling-max-instances", str(limit), *flags)
        if reject:
            result = subprocess.run([tool, "serve", "--addr", "127.0.0.1:0", "--no-http2", *options, guest],
                                    capture_output=True, timeout=15)
            assert result.returncode == 1 and not result.stdout, result
            return result.stderr
        with server_process(tool, guest, flags=options) as (addr, proc):
            return framing_request(addr, b"/ok")

    def options(mode, name):
        if mode == "cached":
            return ("--cache-dir", tmp / f"pool-cache-{name}")
        return ("--spectre",) if mode == "spectre" else ()

    for kind, section, entry in (("memories", 5, b"\0\1"), ("tables", 4, b"\x70\0\1")):
        # The original component instantiates two modules and one memory.
        for defined, imported, instances, limit in (
            (4, False, 1, 3), (5, False, 1, 3), (4, True, 0, 4), (4, False, 0, 2),
            (3, False, 2, 4), (3, False, 2, 6 + (kind == "memories")),
        ):
            core = b"\0asm\1\0\0\0"
            if imported:
                field = b"\1\1a\1b" + bytes([section - 3]) + entry
                core += bytes([2, len(field)]) + field
            core += bytes([section, defined * len(entry) + 1, defined]) + entry * defined
            source.write_bytes(raw + bytes([1, len(core)]) + core + b"\2\4\1\0\2\0" * instances)
            reject = defined + imported > 4
            for compiler in (rust, runner):
                image.unlink(missing_ok=True)
                subprocess.run([compiler, "compile", source, "-o", image], check=True, timeout=30)
                flags = ("--allow-precompiled",)
                if compiler == rust:
                    expected = serve(rust, image, flags, limit, reject)
                    if reject:
                        assert expected.endswith(f"pool max_{kind}_per_module exceeded\n".encode()), expected
                    elif defined * instances + (kind == "memories") > limit:
                        assert expected.endswith(f"maximum concurrent {kind} limit of {limit} reached".encode()), expected
                    else:
                        assert expected.startswith(b"HTTP/1.1 200 OK") and expected.endswith(b"\r\n\r\nok"), expected
                actual = serve(runner, image, flags, limit, reject)
                assert actual == expected, (compiler, kind, defined, imported, instances, actual, expected)
            for mode in ("raw", "spectre", "cached"):
                reference = serve(rust, source, options(mode, "rust"), limit, reject)
                actual = serve(runner, source, options(mode, "goose"), limit, reject)
                assert actual == reference, (mode, kind, defined, imported, instances, actual, reference)
    print("60 HTTP memory and table pool comparisons passed across raw, Spectre, cache and both bundle producers")


def check_http_bridge(tmp, rust, runner):
    """The slow path needs a scratch memory for the clock and poll imports."""
    import socket
    from check_h2c import PREFACE, frame, post, read_frame
    from check_http import GUESTS, framing_request, server_process, shutdown_log

    raw = (GUESTS / "http-drain.wasm").read_bytes()
    core = b"\0asm\1\0\0\0\5\5\2\0\1\0\1"
    guest = tmp / "timer.wasm"
    guest.write_bytes(raw + bytes([1, len(core)]) + core + b"\2\4\1\0\2\0")
    image = tmp / "timer.cwasm"

    def request_h2(addr, path):
        with socket.create_connection(addr, timeout=5) as conn, conn.makefile("rb") as stream:
            conn.sendall(PREFACE + frame(4) + post(1, path, end=True))
            data = bytearray()
            while True:
                kind, flags, sid, body = read_frame(stream)
                if kind == 4 and not flags:
                    conn.sendall(frame(4, 1))
                if sid == 1 and kind == 0:
                    data.extend(body)
                if sid == 1 and flags & 1:
                    return bytes(data)

    def serve(tool, source, limit, path):
        flags = ["--pooling-max-instances", str(limit), "--workers", "2", "--access-log"]
        if source == image:
            flags.append("--allow-precompiled")
        replies = []
        for h2 in (False, True):
            with server_process(tool, source, flags=flags, http2=h2) as (addr, proc):
                response = request_h2(addr, path) if h2 else framing_request(addr, path)
                proc.terminate()
                log, = shutdown_log(proc)
                status = b"500" if limit == 3 and path == b"/slow" else b"200"
                assert b" status=" + status + b" " in log, log
                replies.append(response)
        assert replies[0].endswith(b"\r\n\r\n" + replies[1]), replies
        return replies

    for source in (guest, image):
        if source == image:
            subprocess.run([rust, "compile", guest, "-o", image], check=True, timeout=30)
        for limit in (3, 4):
            for path in (b"/slow", b"/fast"):
                expected = serve(rust, source, limit, path)
                actual = serve(runner, source, limit, path)
                assert actual == expected, (source, limit, path, actual, expected)
    print("16 HTTP/1.1 and HTTP/2 timer and memory limit comparisons passed with raw and native components")


def check_epoch(tmp, rust, runner, conf):
    from check_run_limits import encode, execute

    image = tmp / "epoch.cwasm"
    trusted = "--allow-precompiled"
    count = 0
    for compiler in (rust, runner):
        for flags in (["--epoch"], ["--epoch-ms"], ["--epoch-ms", "5"], ["--epoch-ms=10"]):
            image.unlink(missing_ok=True)
            subprocess.run([compiler, "compile", *flags, INPUTS / "p2.wasm", "-o", image],
                           check=True, timeout=30)
            result = execute(runner, image, trusted, "--epoch-ms=2000")
            assert result == (0, b"hello-cwasm-p2\n", b""), (compiler, flags, result)
            wrong = execute(runner, image, trusted)
            assert wrong[:2] == (1, b"") and b"fingerprint mismatch" in wrong[2], wrong
            count += 1

        # Both consumers can load the same native core images. Compare
        # complete failures including the trap location as well as success.
        for source in (INPUTS / "p1.wasm", encode(conf, tmp, "", "loop br 0 end")):
            image.unlink(missing_ok=True)
            subprocess.run([compiler, "compile", "--epoch", source, "-o", image],
                           check=True, timeout=30)
            command = (image, trusted, "--epoch-ms", "400")
            expected = execute(rust, *command)
            if source.name == "p1.wasm":
                assert expected == (7, b"hello-cwasm-p1\n", b""), expected
            else:
                assert expected[:2] == (1, b"") and b"execution interrupted" in expected[2], expected
            actual = execute(runner, *command)
            assert actual == expected, (compiler, source, expected, actual)
            count += 1
    print(f"{count} epoch profiles and core executions passed with both compilers")


def resume_command():
    return (
        '(import "wasi_snapshot_preview1" "args_sizes_get" (func $args (param i32 i32) (result i32))) '
        '(memory (export "memory") 1 2) '
        '(type $ft (func (result i32))) (type $ct (cont $ft)) '
        '(tag $pause) (global $saved (mut (ref null $ct)) (ref.null $ct)) '
        '(func $worker (type $ft) (suspend $pause) '
        'i32.const 1 memory.grow i32.const 1 i32.ne if unreachable end '
        'i32.const 65536 i32.const 65540 call $args if unreachable end i32.const 65536 i32.load) '
        '(elem declare func $worker) '
        '(func $init (block $on_pause (result (ref $ct)) '
        '(resume $ct (on $pause $on_pause) (cont.new $ct (ref.func $worker))) unreachable) '
        'global.set $saved) (start $init)',
        '(resume $ct (global.get $saved)) i32.const 1 i32.ne if unreachable end')


def check_generator(tmp, rust, runner, conf):
    """Compile the same Wasm with both CLIs and run each artifact on both hosts."""
    from check_run_limits import encode, execute

    # Spill both classes of register. A second call grows the operand
    # stack past the saved frame pointer and return address.
    kinds = ("i32", "f64", "i64", "f32") * 5
    types = " ".join(kinds)
    values = " ".join(f"{kind}.const {-7-i}" for i, kind in enumerate(kinds))
    locals_ = " ".join(f"local.get {i}" for i in range(len(kinds)))
    checks = " ".join(f"{kind}.const {-7-i} {kind}.ne if unreachable end"
                      for i, kind in reversed(list(enumerate(kinds))))
    cases = {
        "resume from module start into WASI": resume_command(),
        "typed function references in managed fields": (
            "(type $parent (sub (func (result i32)))) (type $child (sub $parent (func (result i32)))) "
            "(type $holder (struct (field i8) (field (ref $parent)) (field i32))) "
            "(type $list (array (ref $parent))) (func $f (type $child) i32.const 77) "
            "(elem declare func $f) (table 1 (ref null $parent))",
            "(local $v (ref null $holder)) i32.const 5 ref.func $f i32.const 13 struct.new $holder local.set $v "
            "local.get $v struct.get $holder 2 i32.const 13 i32.ne if unreachable end "
            "i32.const 0 local.get $v struct.get $holder 1 i32.const 3 array.new $list "
            "i32.const 1 array.get $list table.set 0 "
            "i32.const 0 call_indirect (type $parent) i32.const 77 i32.ne if unreachable end"),
        "deep subtype display and external identity": (
            "(type $s0 (sub (struct))) "
            + " ".join(f"(type $s{i} (sub $s{i-1} (struct)))" for i in range(1, 13))
            + " (func $deep (param anyref) (result i32) local.get 0 ref.test (ref $s10))",
            "(local $v (ref null $s12)) struct.new_default $s12 local.tee $v "
            "call $deep i32.eqz if unreachable end "
            "struct.new_default $s9 call $deep if unreachable end "
            "local.get $v extern.convert_any any.convert_extern ref.cast (ref $s10) "
            "local.get $v ref.eq i32.eqz if unreachable end "
            "i32.const -123 ref.i31 extern.convert_any any.convert_extern ref.cast (ref i31) "
            "i31.get_s i32.const -123 i32.ne if unreachable end"),
        "loop parameters and overlapping block results": (
            "(type $pair (func (param i32 i32) (result i32 i32)))",
            "(local $n i32) i32.const 5 i32.const 8 i32.const 3 loop (type $pair) "
            "local.set $n i32.const 2 i32.add local.get $n i32.const 1 i32.sub "
            "local.tee $n local.get $n br_if 0 end "
            "drop i32.const 14 i32.ne if unreachable end i32.const 9 i32.const 7 block (type $pair) drop i32.const 17 i32.const 19 br 0 end "
            "i32.const 19 i32.ne if unreachable end i32.const 17 i32.ne if unreachable end "
            "i32.const 5 i32.ne if unreachable end"),
        "mixed struct fields and nested references": (
            "(type $item (struct (field i8) (field i64) (field (mut i16)) (field f64))) "
            "(type $pair (struct (field i32) (field (ref $item)) (field arrayref))) "
            "(type $buffer (array i32))",
            "(local $v (ref null $pair)) "
            "i32.const 5 i32.const 255 i64.const -999 i32.const 37 f64.const 7.5 struct.new $item "
            "i32.const 23 array.new_default $buffer struct.new $pair local.set $v "
            "local.get $v struct.get $pair 1 struct.get_s $item 0 i32.const -1 i32.ne if unreachable end "
            "local.get $v struct.get $pair 1 struct.get $item 1 i64.const -999 i64.ne if unreachable end "
            "local.get $v struct.get $pair 1 i32.const -1 struct.set $item 2 "
            "local.get $v struct.get $pair 1 struct.get_u $item 2 i32.const 65535 i32.ne if unreachable end "
            "local.get $v struct.get $pair 1 struct.get $item 3 f64.const 7.5 f64.ne if unreachable end "
            "local.get $v struct.get $pair 2 array.len i32.const 23 i32.ne if unreachable end"),
        "compressed external references and adjacent array": (
            "(type $a (array (mut externref))) (type $b (array i32)) "
            "(elem $e externref (ref.null extern) (ref.null extern) (ref.null extern))",
            "(local $v (ref null $a)) (local $w (ref null $b)) "
            "i32.const 3 array.new_default $a local.set $v "
            "i32.const 9 array.new_default $b local.set $w "
            "local.get $v i32.const 0 i32.const 0 i32.const 3 array.init_elem $a $e "
            "local.get $v i32.const 2 array.get $a ref.is_null i32.eqz if unreachable end "
            "local.get $w array.len i32.const 9 i32.ne if unreachable end"),
        "signed i31 fill": (
            "(type $a (array (mut i31ref)))",
            "(local $v (ref null $a)) i32.const 2 array.new_default $a local.set $v "
            "local.get $v i32.const 0 i32.const -9 ref.i31 i32.const 2 array.fill $a "
            "local.get $v i32.const 1 array.get $a i31.get_s i32.const -9 i32.ne if unreachable end"),
        "array references in table64": (
            "(type $arr (array (mut i16))) (table $t i64 2 arrayref) "
            "(elem $e arrayref (item (array.new $arr (i32.const 77) (i32.const 3))))",
            "i64.const 0 i32.const 0 i32.const 1 table.init $t $e "
            "i64.const 1 i32.const 0 i32.const 1 table.init $t $e elem.drop $e "
            "i64.const 0 table.get $t i64.const 1 table.get $t ref.eq i32.eqz if unreachable end "
            "i64.const 1 table.get $t array.len i32.const 3 i32.ne if unreachable end"),
        "packed arrays": (
            "(type $a (array (mut i8)))",
            "(local $v (ref null $a)) i32.const 8 array.new_default $a local.set $v "
            "local.get $v i32.const 7 i32.const 255 array.set $a "
            "local.get $v i32.const 7 array.get_s $a i32.const -1 i32.ne if unreachable end"),
        "mixed spilled arguments and results": (
            f"(type $many (func (param {types}) (result {types}))) "
            f"(type $grow (func (result {types}))) "
            f"(func $id (type $many) {locals_}) (func $make (type $grow) {values}) "
            "(table 2 funcref) (elem (i32.const 0) $id $make)",
            f"{values} i32.const 0 call_indirect (type $many) {checks} "
            f"i32.const 1 call_indirect (type $grow) {checks}"),
        "discard operands on branch": ("", "i32.const 5 block (result i32) i32.const 3 i32.const 7 br 0 end "
                                       "i32.add i32.const 12 i32.ne if unreachable end"),
        "tail calls with argument growth": (
            "(func $sum (param i32 i32 i32) (result i32) local.get 0 local.get 1 i32.add local.get 2 i32.add) "
            "(func $f (param i32) (result i32) local.get 0 i32.const 2 i32.const 4 return_call $sum)",
            "i32.const 5 call $f i32.const 11 i32.ne if unreachable end"),
        "tail recursion": (
            "(func $f (param i32) local.get 0 if local.get 0 i32.const 1 i32.sub return_call $f end)",
            "i32.const 100000 call $f"),
        "nested scalar result": (
            "(func $pick (param i32) (result i64) local.get 0 if (result i64) i64.const -1 else i64.const 2 end)",
            "i32.const 0 call $pick i64.const 2 i64.ne if unreachable end"),
        "negative division": ("", "i32.const -27 i32.const 4 i32.div_s i32.const -6 i32.ne if unreachable end"),
        "signed zero and ties": (
            "", "f32.const -0.5 f32.nearest i32.reinterpret_f32 i32.const 0x80000000 i32.ne if unreachable end "
            "f64.const -1.5 f64.nearest f64.const -2 f64.ne if unreachable end"),
        "unsigned conversions": (
            "", "i64.const -1 f64.convert_i64_u i64.trunc_sat_f64_u i64.const -1 i64.ne if unreachable end "
            "f64.const 0x1.0000000000001p63 i64.trunc_f64_u i64.const 0x8000000000000800 i64.ne if unreachable end"),
        "table calls and growth": (
            "(type $ty (func (param i32) (result i32))) "
            "(func $double (type $ty) local.get 0 i32.const 2 i32.mul) "
            "(table 3 5 funcref) (elem (i32.const 1) $double)",
            "i32.const 0 table.get 0 ref.is_null i32.eqz if unreachable end "
            "i32.const 0 i32.const 1 table.get 0 table.set 0 "
            "i32.const 9 i32.const 0 call_indirect (type $ty) i32.const 18 i32.ne if unreachable end "
            "ref.func $double i32.const 2 table.grow 0 i32.const 3 i32.ne if unreachable end "
            "ref.null func i32.const 1 table.grow 0 i32.const -1 i32.ne if unreachable end "
            "table.size 0 i32.const 5 i32.ne if unreachable end "
            "i32.const 7 i32.const 4 call_indirect (type $ty) i32.const 14 i32.ne if unreachable end"),
        "passive elements and fill": (
            "(type $ty (func (result i32))) (table 5 funcref) "
            "(func $f (type $ty) i32.const 77) (elem $e funcref (ref.func $f) (ref.null func))",
            "i32.const 1 ref.func $f i32.const 3 table.fill 0 "
            "i32.const 2 i32.const 0 i32.const 2 table.init $e "
            "elem.drop $e elem.drop $e "
            "i32.const 5 i32.const 0 i32.const 0 table.init $e "
            "i32.const 0 table.get 0 ref.is_null i32.eqz if unreachable end "
            "i32.const 1 call_indirect (type $ty) i32.const 77 i32.ne if unreachable end "
            "i32.const 2 call_indirect (type $ty) i32.const 77 i32.ne if unreachable end "
            "i32.const 3 table.get 0 ref.is_null i32.eqz if unreachable end"),
        "mixed table32 and table64": (
            "(type $ty (func (result i32))) (table $src 1 funcref) (table $dst i64 3 3 funcref) "
            "(func $f (type $ty) i32.const 77) (elem $e func $f)",
            "i32.const 0 i32.const 0 i32.const 1 table.init $src $e "
            "i64.const 2 i32.const 0 i32.const 1 table.copy $dst $src "
            "i64.const 2 call_indirect $dst (type $ty) i32.const 77 i32.ne if unreachable end "
            "i64.const 0 ref.func $f i64.const 2 table.fill $dst "
            "i64.const 0 i64.const 1 i64.const 2 table.copy $dst $dst "
            "i64.const 0 call_indirect $dst (type $ty) i32.const 77 i32.ne if unreachable end"),
        "indirect spilled arguments": (
            "(type $ty (func (param i32 i32 i32 i32 i32 i32 i32 i32) (result i32))) "
            "(func $pick (type $ty) local.get 1 local.get 7 i32.add) "
            "(table 1 funcref) (elem (i32.const 0) $pick)",
            "i32.const 1 i32.const 2 i32.const 3 i32.const 4 i32.const 5 i32.const 6 i32.const 7 i32.const 8 "
            "i32.const 0 call_indirect (type $ty) i32.const 10 i32.ne if unreachable end"),
        "extended i32 global": (
            "(global i32 (i32.add (i32.sub (i32.mul (i32.const 20) (i32.const 2)) "
            "(i32.const 2)) (i32.const 4)))",
            "global.get 0 i32.const 42 i32.ne if unreachable end"),
        "extended i64 global": (
            "(global i64 (i64.const -1)) (global i64 (i64.add (global.get 0) (i64.const 43)))",
            "global.get 1 i64.const 42 i64.ne if unreachable end"),
        "extended data offset": (
            '(memory 1) (data (i32.add (i32.const -1) (i32.const 3)) "Z")',
            "i32.const 2 i32.load8_u i32.const 90 i32.ne if unreachable end"),
        "extended memory64 offset": (
            '(memory i64 1 1) (data (i64.mul (i64.const 2) (i64.const 3)) "Z")',
            "i64.const 6 i32.load8_u i32.const 90 i32.ne if unreachable end"),
        "extended element offset": (
            "(type $ty (func (result i32))) (func $f (type $ty) i32.const 17) "
            "(table 4 funcref) (elem (i32.sub (i32.const 5) (i32.const 2)) $f)",
            "i32.const 3 call_indirect (type $ty) i32.const 17 i32.ne if unreachable end"),
        "extended table64 offset": (
            "(type $ty (func (result i32))) (func $f (type $ty) i32.const 17) "
            "(table i64 4 funcref) (elem (i64.add (i64.const 1) (i64.const 2)) $f)",
            "i64.const 3 call_indirect (type $ty) i32.const 17 i32.ne if unreachable end"),
        "arithmetic inside a struct initializer": (
            "(type $t (struct (field i32))) (global (ref $t) "
            "(struct.new $t (i32.mul (i32.const 6) (i32.const 7))))",
            "global.get 0 struct.get $t 0 i32.const 42 i32.ne if unreachable end"),
        "overlapping memory": (
            '(memory 1) (data (i32.const 0) "ABCDE")',
            "i32.const 1 i32.const 0 i32.const 4 memory.copy "
            "i32.const 1 i32.load i32.const 0x44434241 i32.ne if unreachable end"),
        "data initialization": ('(memory 1) (data (i32.const 23) "ABC")',
                                "i32.const 24 i32.load8_u i32.const 66 i32.ne if unreachable end"),
    }
    image = tmp / "compiled.cwasm"
    cases["large custom section"] = ("", "i32.const 0 if unreachable end")
    for name, (prefix, body) in cases.items():
        src = encode(conf, tmp, prefix, body)
        if name == "large custom section":
            # Match the input pressure of Scriptw without the external files.
            # A 40 MiB custom section with an empty name and zero padding.
            with src.open("ab") as out:
                out.write(b"\x00\x80\x80\x80\x14")
                out.truncate(out.tell() + (40 << 20))
        for compiler in (rust, runner):
            image.unlink(missing_ok=True)
            subprocess.run([compiler, "compile", src, f"--output={image}"], check=True, timeout=30)
            for host in (rust, runner):
                result = execute(host, image, "--allow-precompiled")
                assert result == (0, b"", b""), (name, compiler, host, result)
    print(f"{len(cases)} generated programs passed all four compiler and runner combinations")

    # Failed compilation must not replace an earlier file. Do not execute
    # either the invalid inputs or any output from this check.
    before = image.read_bytes()
    invalid = tmp / "invalid.wasm"
    invalid.write_bytes(b"\0asm\x01\0\0\0\x01\x05")
    for path in (invalid, image):
        result = subprocess.run([runner, "compile", path, "-o", image], capture_output=True, timeout=30)
        assert result.returncode == 1 and not result.stdout and result.stderr, result
        assert image.read_bytes() == before
    print("Both invalid input and recompilation of native code preserved the destination")


# Smallest successful native budget on Rust 2fe6f48. Test success and
# exhaustion separately so a guest failing to run cannot look like a win.
LINKED_FUEL = {
    "arith": 9, "float": 19, "shared": 23, "wide": 22, "vector": 22, "memories": 9, "gc": 27, "gc-call": 19,
    "gc-table": 28, "gc-global": 14, "gc-start": 26, "gc-grow": 9, "gc-vector": 13, "gc-moving": 2426,
}


def check_linked_component(tmp, rust, runner, name):
    """Exercise native core links in both directions across a component."""
    from check_run_limits import execute

    source = INPUTS / f"{name}.wasm"
    image = tmp / f"{name}.cwasm"
    entries = {}
    for compiler in (rust, runner):
        # The raw heap stress command visits 38.4 million array elements.
        raw = execute(compiler, source, timeout=60 if name == "gc-moving" else 5)
        assert raw == (0, b"", b""), (compiler, raw)
        image.unlink(missing_ok=True)
        subprocess.run([compiler, "compile", source, "-o", image], check=True, timeout=30)
        for host in ((rust, runner) if compiler == rust else (runner,)):
            actual = execute(host, image, "--allow-precompiled")
            assert actual == raw, (compiler, host, actual)
        bundle = image.read_bytes()
        length, count = struct.unpack_from("<QI", bundle, 84)
        assert count == 2 and bundle[96:96+length] == source.read_bytes()
        first = 96 + length
        second = first + 40 + struct.unpack_from("<Q", bundle, first + 32)[0]
        entries[compiler] = (bundle[first:second], bundle[second:])

    # In a whole-bundle round trip both ends of a call use the same
    # compiler. Link one fresh image from each producer on the Goose
    # host to exercise the actual inter-module ABI in both directions.
    for lib, app in ((rust, runner), (runner, rust)):
        payload = bundle[84:first] + entries[lib][0] + entries[app][1]
        image.write_bytes(bundle[:52] + hashlib.sha256(payload).digest() + payload)
        actual = execute(runner, image, "--allow-precompiled")
        assert actual == raw, (name, lib, app, actual)
    limit = LINKED_FUEL[name]
    for compiler in (rust, runner):
        image.unlink()
        subprocess.run([compiler, "compile", "--fuel", source, "-o", image], check=True, timeout=30)
        for host in ((rust, runner) if compiler == rust else (runner,)):
            success = execute(host, image, "--allow-precompiled", "--fuel", str(limit))
            assert success == raw, (name, compiler, host, limit, success)
            failure = execute(host, image, "--allow-precompiled", "--fuel", str(limit-1))
            if host == rust:
                oracle = failure
                assert failure[:2] == (1, b"") and b"out of fuel" in failure[2], (name, failure)
            elif compiler == rust:
                assert failure == oracle, (name, failure, oracle)
            else:
                # The native entry PC depends on the compiler's code layout.
                def normalized(result):
                    return result[:2] + (re.sub(rb"(module\[\d+\]\+)0x[0-9a-f]+", rb"\1PC", result[2]),)
                assert normalized(failure) == normalized(oracle), (name, failure, oracle)
    print(f"Preview 2 {name} passed raw, both producers, mixed modules and fuel {limit-1}/{limit}")


def check_wide_calls(tmp, rust, runner, conf):
    """Call across the old 64-value boundary, through both Store adapters."""
    from check_bindings import uleb
    from check_run_limits import encode, execute

    def encode_section(tag, data):
        return bytes([tag]) + uleb(len(data)) + data

    # Keep the canonical lift, wiring and CLI exports from wide.wasm.
    # Only replace the provider and consumer core sections.
    template = (INPUTS / "wide.wasm").read_bytes()

    def component(provider, consumer):
        parts = iter((provider, consumer))
        out = bytearray(template[:8])
        pos = 8
        while pos < len(template):
            section = template[pos]
            pos += 1
            length = shift = 0
            while True:
                byte = template[pos]
                pos += 1
                length |= (byte & 127) << shift
                if byte < 128:
                    break
                shift += 7
            data = next(parts) if section == 1 else template[pos:pos+length]
            out.extend(encode_section(section, data))
            pos += length
        assert pos == len(template) and next(parts, None) is None
        return out

    def check(name, data, linked):
        source = tmp / f"{name}.wasm"
        image = source.with_suffix(".cwasm")
        source.write_bytes(data)
        for compiler in (rust, runner):
            image.unlink(missing_ok=True)
            subprocess.run([compiler, "compile", source, "-o", image], check=True, timeout=30)
            # Rust requires its own bundle fingerprint for components.
            for host in ((runner,) if linked and compiler == runner else (rust, runner)):
                actual = execute(host, image, "--allow-precompiled")
                assert actual == (0, b"", b""), (name, compiler, host, actual)

    widths = (64, 65, 129, 257, 512, 1024, 1025, 2048, 4096, 4097, 8192)
    for width in widths:
        types = "i32 " * width
        signature = f"(param {types}) (result {types})"
        body = " ".join(f"local.get {i}" for i in range(width))
        args = " ".join(f"i32.const {i+3}" for i in range(width))
        verify = " ".join(f"i32.const {i+3} i32.ne if unreachable end" for i in reversed(range(width)))
        provider = f'(func $mix (export "mix") {signature} {body})'
        call = f"{args} call $mix {verify}"
        core = encode(conf, tmp, provider, call).read_bytes()
        check(f"core-{width}", core, False)
        consumer = (f'(import "num" "mix" (func $mix {signature})) '
                    f'(func (export "run") (result i32) {call} i32.const 0)')
        app = encode(conf, tmp, consumer, "").read_bytes()
        check(f"linked-{width}", component(core, app), True)
    # The command has no wide signature. Its active Store still needs
    # space for the provider's wide indirect tail call.
    width = 513
    params = "i64 " * width
    args = " ".join(f"i64.const {i}" for i in range(width))
    verify = " ".join(f"local.get {i} i64.const {i} i64.ne if unreachable end" for i in range(width))
    provider = f"""(type $ty (func (param {params}) (result i32)))
        (table 1 funcref) (elem (i32.const 0) $check)
        (func $check (type $ty) {verify} i32.const 0)
        (func (export "mix") (result i32) {args} i32.const 0 return_call_indirect (type $ty))"""
    consumer = """(import "num" "mix" (func $mix (result i32)))
        (func (export "run") (result i32) call $mix)"""
    lib = encode(conf, tmp, provider, "").read_bytes()
    app = encode(conf, tmp, consumer, "").read_bytes()
    check("linked-tail", component(lib, app), True)
    # One type, referenced by 1,001 imports, expands to 16,016,000
    # parameters without creating a huge input or running the guest.
    source = tmp / "expanded.wasm"
    image = source.with_suffix(".cwasm")
    signature = b"\x01\x60" + uleb(16000) + b"\x7f" * 16000 + b"\0"
    imports = uleb(1001) + b"\x01m\x01f\0\0" * 1001
    source.write_bytes(b"\0asm\1\0\0\0" + encode_section(1, signature) + encode_section(2, imports))
    expected = (f"wtime-run: failed to compile `{source}`: wtime-aot x64 compile failed: "
                "x64: module expanded signature arity exceeds cap 16000000\n").encode()
    for host in (rust, runner):
        result = subprocess.run([host, "compile", source, "-o", image], capture_output=True, timeout=30)
        assert (result.returncode, result.stdout, result.stderr) == (1, b"", expected), result
        assert not image.exists()
    print(f"Wide calls passed at {len(widths)} widths through {max(widths):,} inputs and results plus a linked tail call")



def check_segment_offsets(tmp, rust, runner):
    """Distinguish folded offsets from those that depend on the importing instance."""
    from check_run_limits import execute

    original = (INPUTS / "arith.wasm").read_bytes()
    # Replace i32.const 5 with global.get 0 (import) or global.get 1
    # (defined as 5 + 1). Equal-width instructions preserve section sizes.
    define = b"\x41\x05\x41\x01\x6a"
    elem = b"\x41\x05\x41\x01\x6b"
    data = b"\x41\x05\x41\x02\x6c"
    for expr in (define, elem, data):
        assert original.count(expr) == 1
    imported = b"\x23\x00"
    defined = b"\x23\x01"
    late = original.replace(define, imported + define[2:])
    cases = {
        "data": (original.replace(data, imported + data[2:]), "data"),
        "element": (original.replace(elem, imported + elem[2:]), "element"),
        "both": (original.replace(elem, imported + elem[2:]).replace(data, imported + data[2:]), "element"),
        "indirect-data": (late.replace(data, defined + data[2:]), "data"),
        "indirect-element": (late.replace(elem, defined + elem[2:]), "element"),
        # 6 - 2 = 4, so the existing indirect call should still reach $read.
        "folded": (original.replace(elem, defined + b"\x41\x02\x6b"), None),
    }
    for name, (payload, kind) in cases.items():
        source = tmp / f"offset-{name}.wasm"
        image = source.with_suffix(".cwasm")
        source.write_bytes(payload)
        for index, host in enumerate((rust, runner)):
            expected = (0, b"", b"")
            if kind:
                message = (f"wtime-run: failed to compile `{source}`: wtime-aot x64 compile failed: "
                           f"x64: active {kind} offset must be constant\n")
                expected = (1, b"", message.encode())
            for flags in ((), ("--cache-dir", tmp / f"offset-cache-{index}"), ("--spectre",)):
                actual = execute(host, source, *flags)
                assert actual == expected, (host, name, flags, actual, expected)
            image.write_bytes(b"previous output")
            result = subprocess.run([host, "compile", source, "-o", image], capture_output=True, timeout=30)
            assert (result.returncode, result.stdout, result.stderr) == expected, (host, name, result)
            if kind:
                assert image.read_bytes() == b"previous output"
            else:
                assert execute(host, image, "--allow-precompiled") == expected
    print("Active offsets matched for both segment kinds, import chains, error order and folded globals")


def check_incompatible_components(tmp, rust, runner):
    """Report the first incompatible core import in declaration order."""
    from check_run_limits import execute

    for kind in ("gc-call", "gc-global", "gc-start", "memory", "position"):
        source = INPUTS / f"wrong-{kind}.wasm"
        image = tmp / f"wrong-{kind}.cwasm"
        expected = execute(rust, source)
        assert expected[:2] == (1, b"") and b"incompatible" in expected[2], (kind, expected)
        raw = execute(runner, source)
        assert raw == expected, (kind, raw, expected)
        for compiler in (rust, runner):
            image.unlink(missing_ok=True)
            subprocess.run([compiler, "compile", source, "-o", image], check=True, timeout=30)
            for host in ((rust, runner) if compiler == rust else (runner,)):
                actual = execute(host, image, "--allow-precompiled")
                assert actual == expected, (kind, compiler, host, actual, expected)
    print("Five incompatible core imports matched Rust diagnostics with raw and native components")


def check_consumer(tmp, rust, runner, consumer):
    """Run the original multi-module inputs in a standalone Goose embedding."""
    original = INPUTS / "multi.wasm"
    raw = original.read_bytes()
    # precompile_cwasm.rs appends a valid custom section whose last 20
    # bytes also meet the length and magic checks for an old module image.
    mimic = tmp / "mimic.wasm"
    mimic.write_bytes(raw + b"\0\x16\x01t" + struct.pack("<IQ", 4, len(raw)) + b"WTMS0002")
    image = tmp / "multi.cwasm"
    for compiler in (rust, runner):
        for source in (original, mimic, INPUTS / 'nested.wasm'):
            image.unlink(missing_ok=True)
            subprocess.run([compiler, "compile", source, "-o", image], check=True, timeout=30)
            result = subprocess.run([consumer, "--allow-files", tmp, "--", "--allow-precompiled", image],
                                    capture_output=True, timeout=20)
            assert (result.returncode, result.stdout, result.stderr) == (0, b"ok\n", b""), result
    print("Both producers passed engine, profile, limit, reserialization and fresh Store checks")


def check_bundle_builds(tmp, rust, bin_dir, consumer, goosew, bootstrap):
    """Check independent builds and a deliberate producer compatibility boundary."""
    import build

    # A relocation or an unrelated entrypoint edit must not split the
    # producer and the standalone consumer. A compiler edit must split them.
    checkout = tmp / "relocated"
    shutil.copytree(ROOT / "src", checkout / "src")
    current = build.bundle_build_id()
    with patch.object(build, "ROOT", checkout):
        (checkout / "src/wtime_run.goose").write_text("// different embedding")
        assert build.bundle_build_id() == current
        with (checkout / "src/aot/store_compile.goose").open("a") as f:
            f.write("\n// changed compiler revision\n")
        assert build.bundle_build_id() != current

    # Build a second producer and consumer. Do not edit any native bytes.
    source = tmp / "source.wasm"
    shutil.copyfile(INPUTS / "multi.wasm", source)
    private = tmp / "private"
    private.mkdir()
    with patch.dict(os.environ, WTIME_AOT_BUILD_SALT="test-application-v1"):
        wasm = private / "producer.wasm"
        producer = private / "producer.elf"
        build.build_host(goosew, ["--target", "wasm-direct", "--wasm-memory64", "--wasm-max-pages",
                                  "262144", "-O1", "-o", str(wasm)], "wtime_run.goose", linux=False)
        subprocess.run([bootstrap, wasm, "--backend", "x64", "-o", producer], check=True, timeout=180)
        producer.chmod(0o700)
        salted = build_linux_test(private, "bundle_consumer", goosew, bootstrap)
    runs = ([rust], [bin_dir / "wtime-run"], [bin_dir / "wtime-run.elf", "--allow-files", tmp, "--"],
            [producer, "--allow-files", tmp, "--"])
    artifacts = []
    for i, cmd in enumerate(runs):
        image = tmp / f"producer-{i}.cwasm"
        subprocess.run([*cmd, "compile", source, "-o", image], check=True, timeout=30)
        artifacts.append(image.read_bytes())
        for reader in (consumer, salted):
            result = subprocess.run([reader, "--allow-files", tmp, "--", "--allow-precompiled", image],
                                    capture_output=True, timeout=30)
            if (i == 3) == (reader == salted):
                assert (result.returncode, result.stdout, result.stderr) == (0, b"ok\n", b""), result
            else:
                assert result.returncode == 1 and b"fingerprint mismatch" in result.stderr, result
    _, linux, direct, isolated = artifacts
    assert linux == direct
    assert isolated[20:52] != direct[20:52]
    assert isolated[:20] == direct[:20] and isolated[52:] == direct[52:]
    print("4 producers x 2 consumers matched build compatibility, including a separate application salt")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("rust_checkout", type=Path)
    parser.add_argument("--goosew", default=os.environ.get("GOOSEW", "goosew"))
    parser.add_argument("--wtime-aot", default=os.environ.get("WTIME_AOT_BIN", "wtime-aot"))
    parser.add_argument("--bin-dir", type=Path, help="also run newly compiled trusted images on the Linux x64 CLI")
    parser.add_argument("--arm64-reader", type=Path, help="use a cross-built reader with a native Linux ARM64 Rust host")
    args = parser.parse_args()
    if args.arm64_reader and args.bin_dir:
        parser.error("--bin-dir requires the Linux x64 host")
    debug = args.rust_checkout.resolve() / "tools/wtime-component-host/target/debug"
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        if args.arm64_reader:
            check(tmp, debug, args.arm64_reader, "aarch64-linux")
        else:
            check(tmp, debug, build_test(tmp, "serialized", args.goosew, args.wtime_aot))
        if args.bin_dir:
            compare_cli(tmp, debug / "wtime-run", args.bin_dir / "wtime-run", args.bin_dir / "wtime-conformance")
            compare_components(tmp, debug / "wtime-run", args.bin_dir / "wtime-run")
            compare_command_bundles(tmp, debug / "wtime-run", args.bin_dir / "wtime-run")
            compare_cli(tmp, debug / "wtime-run", args.bin_dir / "wtime-run", args.bin_dir / "wtime-conformance", goose=True)
            from check_http import check_concurrent_command
            aggregates = check_aggregates(tmp, args.goosew, args.wtime_aot, args.bin_dir / "wtime-conformance",
                                          debug / "wtime-run")
            canonical = check_canonical_calls(tmp, args.goosew, args.wtime_aot, debug / "wtime-run")
            check_component_references(tmp, debug.parent.parent, aggregates, canonical)
            from check_component_chains import check_chains
            check_chains(debug.parent.parent, tmp, args.bin_dir / "wtime-run", args.goosew, args.wtime_aot)
            check_native_async(tmp, build_linux_test(tmp, "component_async", args.goosew, args.wtime_aot),
                               debug / "wtime-run")
            check_concurrent_command(build_linux_test(tmp, "preview2_concurrent", args.goosew, args.wtime_aot),
                                     debug / "wtime-run")
            check_pool_resources(tmp, debug / "wtime-run", args.bin_dir / "wtime-run")
            check_http_bridge(tmp, debug / "wtime-run", args.bin_dir / "wtime-run")
            check_epoch(tmp, debug / "wtime-run", args.bin_dir / "wtime-run", args.bin_dir / "wtime-conformance")
            check_generator(tmp, debug / "wtime-run", args.bin_dir / "wtime-run", args.bin_dir / "wtime-conformance")
            for name in LINKED_FUEL:
                check_linked_component(tmp, debug / "wtime-run", args.bin_dir / "wtime-run", name)
            check_wide_calls(tmp, debug / "wtime-run", args.bin_dir / "wtime-run", args.bin_dir / "wtime-conformance")
            check_segment_offsets(tmp, debug / "wtime-run", args.bin_dir / "wtime-run")
            check_incompatible_components(tmp, debug / "wtime-run", args.bin_dir / "wtime-run")
            consumer = build_linux_test(tmp, "bundle_consumer", args.goosew, args.wtime_aot)
            check_consumer(tmp, debug / "wtime-run", args.bin_dir / "wtime-run", consumer)
            check_bundle_builds(tmp, debug / "wtime-run", args.bin_dir, consumer, args.goosew, args.wtime_aot)
            from check_bundle_interop import check as check_interop
            check_interop(debug.parent.parent, args.bin_dir / "wtime-run", consumer, tmp)
            from check_run_original import original_tests
            original_tests(debug.parent.parent, args.bin_dir / "wtime-run", ["v070_integration"], tmp)
