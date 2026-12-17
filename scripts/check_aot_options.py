"""Compare public wtime-aot options, status, stdout and stderr with main."""
import argparse
import ctypes
import os
from pathlib import Path
import platform
import re
import shutil
import subprocess
import tempfile


def commands():
    for flags in ([], ["-h"], ["--help"], ["--version"], ["-V"], ["sample.wasm"],
                  ["--unknown"], ["--blot-cdylib"], ["--cache", "out"], ["--toolchain", "x"],
                  ["-o", "out"], ["--backend"], ["--jobs"], ["--time-limit"], ["--c-opt"],
                  ["--target-cpu"], ["--pgo-gen"], ["--pgo-use"], ["--pgo-gen", ""],
                  ["--pgo-use", ""], ["--backend", "rust", "--opt-size", "sample.wasm", "-o", "out"],
                  ["--backend", "c", "--debug-info", "sample.wasm", "-o", "out"]):
        yield flags
    for flags in ([], ["--help"], ["--backend"], ["--backend", "invalid"], ["--cache"],
                  ["--rt"], ["--toolchain"], ["--module-path"], ["-o"], ["--debug-info"],
                  ["--opt-size"], ["--name"], ["--flat-memory64"], ["--baseline"],
                  ["--jobs"], ["--target-cpu"], ["--time-limit"], ["--c-opt"],
                  ["--pgo-gen"], ["--pgo-use"], ["--incremental"], ["--pgo-gen", "", "--backend", "x64"]):
        yield ["build", *flags]
    for build in (False, True):
        # A missing input catches accidental admission without launching a compiler.
        base = ["build", "absent", "--cache", "cache"] if build else ["absent", "-o", "out"]
        for flags in (["second"], ["--unknown"], ["--backend", "wat"], ["--backend", 'a"b\nc'],
                      ["--jobs", "-1"], ["--jobs", "4294967296"], ["--jobs", "1.5"], ["--jobs", ""],
                      ["--time-limit", "0"], ["--time-limit", "-3"], ["--time-limit", "nan"],
                      ["--time-limit", "inf"], ["--time-limit", "1e90"], ["--time-limit", "1e-2"],
                      ["--time-limit", "0.5"], ["--time-limit", "1..0"], ["--target-cpu", ""],
                      ["--target-cpu", "-slow"], ["--target-cpu", "a;z"], ["--c-opt", "O3"],
                      ["--backend", "x64", "--target-cpu", "unknown"], ["--jobs", "0"],
                      ["--backend", "x64", "--jobs", "4294967295"], ["--backend", "rust", "--guard-pages"],
                      ["--backend", "c", "--guard-pages"], ["--backend", "c", "--guard-pages", "--spectre-mitigations"],
                      ["--backend", "rust", "--spectre-mitigations"],
                      ["--backend", "x64", "--guard-pages", "--spectre-mitigations"],
                      ["--backend", "x64", "--pgo-gen", "a", "--pgo-use", "b"],
                      ["--backend", "x64", "--pgo-gen", "a"*4096], ["--backend", "x64", "--pgo-use", "absent"],
                      ["--backend", "x64", "--pgo-use", "empty"], ["--backend", "x64", "--pgo-use", "bad"],
                      ["--backend", "rust", "--pgo-gen", "a"], ["--backend", "c", "--pgo-use", "b"],
                      ["--backend", "aarch64", "--baseline"], ["--backend", "c", "--baseline"],
                      ["--backend", "rust", "--baseline"], ["--backend", "c"],
                      ["--backend", "x64", "--c-opt", "auto"], ["--backend", "rust", "--c-opt", "2"]):
            yield [*base, *flags]
        for backend in ("x64", "aarch64", "c"):
            yield [*base, "--backend", backend, "--cdylib", *(["--train", "arg"] if build else ["--flat-memory64"])]
    for flags in (["--incremental"], ["--incremental", "--baseline", "--spectre-mitigations"],
                  ["--incremental", "--baseline", "--pgo-gen", "a"]):
        yield ["build", "absent", "--cache", "cache", "--backend", "x64", *flags]


def run(compiler, flags, cwd):
    p = subprocess.run([compiler, *flags], cwd=cwd, capture_output=True, timeout=30)
    return p.returncode, p.stdout, p.stderr


def compare(oracle, goose, tmp):
    (tmp / "empty").write_bytes(b"")
    (tmp / "bad").write_bytes(b"!" * 48)
    count = failures = 0
    for args in commands():
        reference = run(oracle, args, tmp)
        actual = run(goose, args, tmp)
        count += 1
        if reference != actual:
            failures += 1
            def summary(result):
                rc, out, err = result
                return rc, out[-80:], err[-125:]
            print(str(args)[:140], summary(reference), summary(actual))
    print(f"Matched {count-failures}/{count} AOT option checks", flush=True)
    if failures:
        raise AssertionError(f"{failures} different results")


def mitigation_options(oracle, goose, tmp):
    """Compare option admission on a valid input usable by either output kind."""
    source = tmp / "modes.wat"
    source.write_text('(module (memory 1 1) (func (export "_start")) '
                      '(func (export "result") (result i32) i32.const 42))')
    subprocess.run(["wat2wasm", source], cwd=tmp, check=True)
    modes = ([], ["--guard-pages"], ["--baseline"], ["--pgo-gen", "profile"])
    accepted = rejected = 0
    for cached in (False, True):
        flags = ["build", "modes.wasm", "--cache", "cache"] if cached else ["modes.wasm", "-o", "out"]
        variations = (*modes, ["--baseline", "--incremental"]) if cached else modes
        for backend in ("rust", "c", "x64", "aarch64"):
            for output in ([], ["--cdylib"]):
                for extra in variations:
                    cmd = [*flags, "--backend", backend, "--spectre-mitigations", *output, *extra]
                    outcomes = []
                    for index, compiler in enumerate((oracle, goose)):
                        folder = tmp / f"mode-{accepted + rejected}-{index}"
                        folder.mkdir()
                        (folder / "modes.wasm").write_bytes((tmp / "modes.wasm").read_bytes())
                        rc, stdout, stderr = run(compiler, cmd, folder)
                        if rc == 0:
                            if cached:
                                # Each compiler has its own cache layout.
                                artifact = folder / os.fsdecode(stdout).strip()
                                assert artifact.is_file() and artifact.stat().st_size, (compiler, cmd, stdout)
                                stdout = b""
                            else:
                                assert (folder / "out").exists(), (compiler, cmd)
                        else:
                            assert not (folder / "out").exists(), (compiler, cmd)
                        outcomes.append((rc, stdout, stderr))
                    if outcomes[0] != outcomes[1]:
                        raise AssertionError((cmd, outcomes))
                    if outcomes[0][0]:
                        rejected += 1
                    else:
                        accepted += 1
    print(f"Matched {accepted} accepted and {rejected} rejected mitigation combinations")


def validation_errors(oracle, goose, tmp):
    # Exercise decode, validation and admission errors independently of the
    # standalone x64 corpus. No guest code should be generated in these cases.
    prefix = bytes.fromhex("0061736d01000000 010401600000 03020100")
    modules = (b"", prefix + bytes.fromhex("0a050103001a0b"),  # drop on an empty stack
               prefix + bytes.fromhex("0a08010601d186037f0b"))  # 50,001 locals
    count = 0
    for i, raw in enumerate(modules):
        source = f"invalid-{i}.wasm"
        (tmp / source).write_bytes(raw)
        for backend in ("x64", "aarch64", "c", "rust"):
            for base in ([source, "-o", "invalid-out"], ["build", source, "--cache", "invalid-cache"]):
                flags = [*base, "--backend", backend, "--cdylib"]
                expected = run(oracle, flags, tmp)
                actual = run(goose, flags, tmp)
                if not expected[0] or not expected[2] or actual != expected or (tmp / "invalid-out").exists():
                    raise AssertionError((flags, expected, actual))
                count += 1
    print(f"Matched {count} direct and cached module errors across four backends", flush=True)


def native_admission(oracle, goose, tmp):
    # Keep alternate encodings that the text encoders normalize differently.
    cases = {
        "result-tag": "0105016000017f 0d03010000",
        "imported-tag": "0105016000017f 0206010000040000",
        "forward-descriptor": "0109024d015f004c005f00",
        "continuation-result": "01050160000168",
        "continuation-null": "010401600000 03020100 0a07010500d0681a0b",
        "imported-memory": "020801016d0167020001",
        "suspend": "010401600000 03020100 0d03010000 0a06010400e2000b",
        "continuation-global": "0606016800d0680b",
        "element-ref-func": "04050170010202 090c010441000b02d2000bd2000b",
    }
    count = 0
    for name, sections in cases.items():
        source = name + ".wasm"
        (tmp / source).write_bytes(bytes.fromhex("0061736d01000000 " + sections))
        for backend in ("x64", "aarch64"):
            for library in (False, True):
                for cached in (False, True):
                    results = []
                    for i, compiler in enumerate((oracle, goose)):
                        flags = (["build", source, "--cache", f"admission-cache-{i}"] if cached
                                 else [source, "-o", "invalid-out"])
                        flags.extend(["--backend", backend])
                        if library:
                            flags.append("--cdylib")
                        results.append(run(compiler, flags, tmp))
                    status = 1 if name == "element-ref-func" else 4
                    if results[0] != results[1] or results[0][0] != status or (tmp / "invalid-out").exists():
                        raise AssertionError((flags, results))
                    count += 1
    print(f"Matched {count} native executable and library admission diagnostics", flush=True)


def callbacks(oracle, goose, tmp):
    forms = ["(param i64)", "(param f64)", "(param externref i64)", "(param i32 i32)",
             "(param externref externref i64)", "(result i32 i64)", "(param v128)", "(result v128)"]
    count = 0
    for i, params in enumerate(forms):
        wat = tmp / "callback.wat"
        wat.write_text(f'(module (import "env" "cb" (func {params})) (memory 1 4))')
        subprocess.run(["wat2wasm", wat], cwd=tmp, check=True)
        for backend in ("x64", "aarch64", "rust", "c"):
            valid = i == 2 or (i < 2 and backend != "rust")
            expected = 0 if valid else 4 if backend in ("x64", "aarch64") else 1
            base = ["callback.wasm", "--cdylib", "--backend", backend]
            # Each source generator needs its own fresh output directory.
            for build in ([False] if valid else [False, True]):
                results = []
                for n, compiler in enumerate((oracle, goose)):
                    if build:
                        flags = ["build", *base, "--cache", f"cb-cache-{n}"]
                    else:
                        flags = [*base, "-o", f"out-{i}-{backend}-{n}"]
                    results.append(run(compiler, flags, tmp))
                assert results[0] == results[1] and results[0][0] == expected, (params, backend, results)
                count += 1
    print(f"Matched {count} callback admission and diagnostic checks across all four backends")


def debug_ranges(path, backend):
    output = subprocess.run(["readelf", "-W", "-S", "-wf", "-wL", path], text=True,
                            env={**os.environ, "LC_ALL": "C"}, check=True, capture_output=True)
    assert not output.stderr, (path, output.stderr)
    info = output.stdout
    column = 16 if backend == "x64" else 30
    assert f"Return address column: {column}" in info, path
    text = re.search(r"\.text\s+PROGBITS\s+(\w+)\s+\w+\s+(\w+)", info)
    start, size = (int(value, 16) for value in text.groups())
    ranges = re.findall(r"FDE cie=\w+ pc=(\w+)\.\.(\w+)", info)
    rows = re.findall(r"^module\.wasm\s+(\d+)\s+(0x\w+)", info, re.M)
    assert len(ranges) == 3 and rows, (path, ranges, rows)
    first_pc = {}
    for line, address in rows:
        first_pc.setdefault(int(line), int(address, 16))
    assert len(first_pc) == 3, (path, rows)
    for begin, end in ranges:
        pc = int(begin, 16)
        assert start <= pc < int(end, 16) <= start + size and pc in first_pc.values(), (path, ranges, rows)
    return set(first_pc)


def entries(oracle, goose, tmp, qemu):
    # Test admission before either compiler can publish a cached executable.
    modules = [
        ("", None), ('(func (export "main") (result i32) i32.const 5)', None),
        ('(import "env" "cb" (func (param i32) (result i32)))', None),
        ('(func (export "_start") (param i32))', None),
        ('(func (export "_start") (result i64) i64.const 7)', None),
        ('(memory (export "_start") 1)', None),
        ('(global (export "_start") i32 (i32.const 42))', None),
        ('(func (export "_start") (result i32) i32.const 42)', 42),
        ('(func (export "main") (result i32) i32.const 5) (func (export "_start") (result i32) i32.const 7)', 7),
        ('(func $s) (start $s) (func (export "main") (result i32) i32.const 7)', 0),
        ("""(global (mut i32) (i32.const 0)) (func $s (export "_start")
              (global.set 0 (i32.add (global.get 0) (i32.const 1)))
              (if (i32.ne (global.get 0) (i32.const 1)) (then unreachable)))
              (start $s)""", 1),
    ]
    # The standalone signature check precedes entry selection. An invalid
    # callback must never be treated as a successful no-op, even when unused.
    for group, name, signature in (
        ("env", "cb", "(param i32) (result i32)"),
        ("env", "gs_os_time_ns", "(param i64)"),
        ("env", "gs_os_write_file", "(param i32 i64 i32) (result i32)"),
        ("env", "gs_f64_digits", "(param f32 i32 i64) (result i32)"),
        ("env", "bench_barrier", "(param f64) (result i64)"),
        ("env", "wt_view_spawn", ""),
        ("goose", "print_i64", "(param f64)"),
        ("goose", "format_f32", "(param i32 i32) (result i32)"),
        ("wasi_snapshot_preview1", "fd_write", "(param f32)"),
        ("wasi_snapshot_preview1", "proc_exit", "(param i32) (result i32)"),
    ):
        modules.append((f'(import "{group}" "{name}" (func {signature})) (func (export "_start"))', None))
    for instruction in ("i32.const 0 i32.const 0 i32.div_s drop",
                        "i32.const -2147483648 i32.const -1 i32.div_s drop",
                        "i32.const 65535 i32.load drop", "i32.const 1 table.get 0 drop",
                        "i32.const 0 i32.const 1 i32.const 65537 memory.fill"):
        modules.append((f'(memory 1) (table 1 funcref) (func (export "_start") {instruction})', 1))

    count = 0
    for body, expected in modules:
        source = tmp / "entry.wat"
        source.write_text(f"(module {body})")
        subprocess.run(["wat2wasm", source], cwd=tmp, check=True)
        for backend in ("x64", "aarch64"):
            native = platform.machine() == ("x86_64" if backend == "x64" else "aarch64")
            if not native and not (backend == "aarch64" and qemu):
                continue
            for build in (False, True):
                results = []
                for n, compiler in enumerate((oracle, goose)):
                    flags = ["entry.wasm", "--backend", backend]
                    path = tmp / f"entry-{n}"
                    if build:
                        flags = ["build", *flags, "--cache", tmp / f"entry-cache-{n}"]
                    else:
                        flags.extend(["-o", path])
                    result = run(compiler, flags, tmp)
                    if expected is None:
                        assert result[0] == 4, (compiler, flags, body, result)
                    else:
                        assert result[0] == 0, (compiler, flags, body, result)
                        if build:
                            path = Path(os.fsdecode(result[1]).strip())
                        result = run(path if native else qemu, [] if native else [path], tmp)
                        assert result[0] == expected, (compiler, flags, body, result)
                    results.append(result)
                assert results[0] == results[1], (backend, build, body, results)
                count += 1
    print(f"Matched {count} entry-point and trap checks on direct and cached builds")


def numeric_imports(oracle, goose, tmp, qemu):
    # parse_flt in the compiler itself uses both host calls. Check bit
    # patterns, including signed zero and the smallest subnormal.
    help_text = subprocess.check_output(["wat2wasm", "--help"], text=True)
    features = ["--enable-memory64"] if "--enable-memory64" in help_text else []
    for width in (32, 64):
        source = tmp / "scale.wat"
        addr = f"i{width}"
        wat = [f"""(module
            (import "env" "frexp" (func $split (param f64 {addr}) (result f64)))
            (import "env" "ldexp" (func $scale (param f64 i32) (result f64)))
            (memory {"i64 " if width == 64 else ""}1)
            (func (export "_start")"""]
        for bits, mantissa, power in (
            (0, 0, 0), (1 << 63, 1 << 63, 0),
            (1, 0x3FE0000000000000, -1073),
            (0xC028000000000000, 0xBFE8000000000000, 4),
            (0x7FEFFFFFFFFFFFFF, 0x3FEFFFFFFFFFFFFF, 1024),
            (0x7FF0000000000000, 0x7FF0000000000000, 0),
            (0x7FF8123456789ABC, 0x7FF8123456789ABC, 0),
        ):
            wat.append(f"""
                {addr}.const 65532 i32.const 77 i32.store
                i64.const {bits} f64.reinterpret_i64 {addr}.const 65532 call $split
                i64.reinterpret_f64 i64.const {mantissa} i64.ne if unreachable end
                {addr}.const 65532 i32.load i32.const {power} i32.ne if unreachable end
                i64.const {mantissa} f64.reinterpret_i64 i32.const {power} call $scale
                i64.reinterpret_f64 i64.const {bits} i64.ne if unreachable end""")
        for size in (32, 64):
            for precision in (32, 64):
                for sign, value in (("s", "-1"), ("u", "4294967295" if size == 32 else "18446744073709551616")):
                    wat.append(f"""
                        i{size}.const -1 f{precision}.convert_i{size}_{sign}
                        i{precision}.reinterpret_f{precision}
                        f{precision}.const {value} i{precision}.reinterpret_f{precision}
                        i{precision}.ne if unreachable end""")
        source.write_text(" ".join(wat) + "))")
        subprocess.run(["wat2wasm", *features, source], cwd=tmp, check=True)
        for backend in ("x64", "aarch64"):
            native = platform.machine() == ("x86_64" if backend == "x64" else "aarch64")
            if not native and not (backend == "aarch64" and qemu):
                continue
            for compiler in (oracle, goose):
                path = tmp / "scale"
                subprocess.run([compiler, "scale.wasm", "--backend", backend, "-o", path],
                               cwd=tmp, check=True, timeout=30)
                result = run(path if native else qemu, [] if native else [path], tmp)
                assert result == (0, b"", b""), (compiler, width, backend, result)
    print("Passed frexp, ldexp and integer conversions for memory32 and memory64")


def debug_outputs(oracle, goose, tmp, qemu):
    # Force execution to depend on a relocated data segment and two calls.
    source = tmp / "debug.wat"
    source.write_text(r"""(module (memory 1 4) (data (i32.const 16) "\2a")
        (func $double (param i32) (result i32) local.get 0 i32.const 2 i32.mul)
        (func $pick (param i32) (result i32)
          local.get 0 if (result i32) local.get 0 call $double else i32.const 2 end)
        (func (export "_start")
          i32.const 16 i32.load8_u call $pick i32.const 84 i32.ne if unreachable end))""")
    subprocess.run(["wat2wasm", source], cwd=tmp, check=True)
    for backend in ("x64", "aarch64"):
        native = platform.machine() == ("x86_64" if backend == "x64" else "aarch64")
        if not native and backend == "x64":
            continue
        for library in (False, True):
            flags = ["debug.wasm", "--backend", backend, "--debug-info"]
            if library:
                flags.append("--cdylib")
            offsets = []
            for n, compiler in enumerate((oracle, goose)):
                for small in (False, True):
                    path = tmp / f"debug-{backend}-{library}-{n}-{small}"
                    subprocess.run([compiler, *flags, *(["--opt-size"] if small else []), "-o", path],
                                   cwd=tmp, check=True, timeout=30)
                    offsets.append(debug_ranges(path, backend))
                    if not small:
                        normal_size = path.stat().st_size
                    elif compiler == goose:
                        assert path.stat().st_size < normal_size, path
                    if native and library:
                        assert ctypes.CDLL(str(path)).wtime_aot_abi_version() == 1
                    if not library and (native or (backend == "aarch64" and qemu)):
                        assert run(path if native else qemu, [] if native else [path], tmp) == (0, b"", b"")
            assert all(value == offsets[0] for value in offsets), offsets
    print("Matched DWARF line offsets and checked native unwind ranges")


def deadlines(oracle, goose, tmp):
    # Use a duration shorter than the first clock check. Larger limits
    # depend on host load and can expire at a different compilation phase.
    count = 0
    for backend in ("x64", "aarch64", "rust", "c"):
        for budget in ("1e-10", "0.000000001", "0.0000000035"):
            flags = ["sample.wasm", "--backend", backend, "--time-limit", budget, "--cdylib"]
            for args in ([*flags, "-o", "untouched"], ["build", *flags, "--cache", "late-cache"]):
                reference = run(oracle, args, tmp)
                actual = run(goose, args, tmp)
                assert actual == reference and actual[0] == 1, (args, reference, actual)
                count += 1
    assert not (tmp / "untouched").exists()
    assert not (tmp / "late-cache").exists()
    print(f"Matched {count} expired deadline checks on all four backends")

    # Stall after writing the actual artifact but before returning control
    # to the launcher. Cancellation must discard even a complete staged output.
    slow = tmp / "slow-native"
    slow.mkdir()
    # Wrap the timed command, so the exact installed tool is exercised
    # whether the launcher and compiler are packaged together or separate.
    timer = slow / "timeout"
    timer.write_text("""#!/bin/sh
for arg do
    if [ "$arg" = --host-publish ]; then
        options=$1 limit=$2
        shift 2
        exec "$REAL_TIMER" "$options" "$limit" sh -c '
            "$@" || exit $?
            touch emitted
            exec sleep 30
        ' slow-emitter "$@"
    fi
done
exec "$REAL_TIMER" "$@"
""")
    timer.chmod(0o755)
    env = {**os.environ, "PATH": f"{slow}:{os.environ['PATH']}", "REAL_TIMER": shutil.which("timeout")}
    for backend in ("x64", "aarch64", "c", "rust"):
        project = backend in ("c", "rust")
        destination = slow / (backend + " output\n")
        previous = destination
        if project:
            destination.mkdir()
            (destination / "keep").write_bytes(b"untouched")
            previous = destination / ("sc0.c" if backend == "c" else "Cargo.toml")
        previous.write_bytes(b"previous")
        flags = [tmp / ("library.wasm" if project else "sample.wasm"), "--backend", backend,
                 "-o", slow / "unused", "-o", destination]
        if project:
            flags.append("--cdylib")
        proc = subprocess.run([goose, *flags, "--time-limit", "2"], cwd=slow,
                              env=env, capture_output=True, timeout=10)
        assert (slow / "emitted").exists() and proc.returncode == 1, proc
        (slow / "emitted").unlink()
        phase = {"c": "cgen", "rust": "rust codegen"}.get(backend)
        error = (f"{phase} function emission: exceeded build time limit" if project
                 else "x64: compilation time limit exceeded")
        assert proc.stderr == f"wtime-aot: {error}\n".encode(), proc
        assert not proc.stdout and previous.read_bytes() == b"previous"
        assert not (slow / "unused").exists() and not list(slow.rglob("*.stage-*"))
        if project:
            assert set(destination.iterdir()) == {previous, destination / "keep"}
        result = run(goose, [*flags, "--time-limit", "60"], slow)
        assert result == (0, b"", b""), result
        if project:
            assert previous.read_bytes() != b"previous" and (destination / "keep").read_bytes() == b"untouched"
        else:
            assert destination.read_bytes().startswith(b"\x7fELF")
    print("Interrupted all four emitters after staging, preserved previous outputs and retried")

    # A slow compiler probe must consume the same budget as linking.
    # This process would sleep past the outer test timeout without a timer.
    fake = tmp / "bin"
    fake.mkdir()
    cc = fake / "cc"
    cc.write_text("#!/bin/sh\ntouch started\nexec sleep 30\n")
    cc.chmod(0o755)
    cache = tmp / "slow-cache"
    command = [goose, "build", "library.wasm", "--backend", "c", "--cdylib",
               "--cache", cache, "--time-limit", "1.25"]
    proc = subprocess.run(command, env={**os.environ, "PATH": f"{fake}:{os.environ['PATH']}"},
                          capture_output=True, timeout=10, cwd=tmp)
    assert (tmp / "started").exists() and proc.returncode == 1, proc
    assert not proc.stdout and b"exceeded its time limit of 1.25s" in proc.stderr, proc
    assert not list(cache.rglob("library.so")), proc
    assert not list(cache.rglob("*.stage-*")), proc
    # Reuse the same destination with a real toolchain and a sufficient budget.
    success = run(goose, [*command[1:-1], "60"], tmp)
    assert success[0] == 0 and Path(os.fsdecode(success[1]).strip()).is_file(), success
    print("Interrupted a slow C toolchain probe and rebuilt successfully in the same cache")



def defaults(compiler, tmp):
    project = tmp / "output"
    subprocess.run([compiler, "sample.wasm", "-o", project], cwd=tmp, check=True, timeout=30)
    manifest = project / "Cargo.toml"
    assert 'name = "aot-sample"' in manifest.read_text(), manifest
    assert (project / "src/main.rs").is_file()
    target = tmp / "target"
    subprocess.run(["cargo", "build", "--quiet", "--offline", "--target-dir", target,
                    "--manifest-path", manifest], check=True, cwd=tmp, timeout=120)
    assert run(target / "debug/aot-sample", [], tmp) == (0, b"42\n", b"")
    for library in (False, True):
        common = ["build", "library.wasm" if library else "sample.wasm", "--cache", tmp / "cache"]
        if library:
            common.append("--cdylib")
        implicit = run(compiler, common, tmp)
        explicit = run(compiler, [*common, "--backend", "rust"], tmp)
        assert implicit[0] == 0 and implicit == explicit, (implicit, explicit)
        path = Path(os.fsdecode(implicit[1]).strip())
        assert path.name == ("library.so" if library else "program"), path
        if not library:
            assert run(path, [], tmp) == (0, b"42\n", b"")
    print(f"{compiler} generated and ran a default Rust project and reused both explicit Rust cache entries")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--oracle", type=Path, required=True)
    parser.add_argument("--aot", type=Path, required=True)
    parser.add_argument("--qemu", type=Path)
    parser.add_argument("--native-only", action="store_true")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as work:
        tmp = Path(work).resolve()
        debug_outputs(args.oracle.resolve(), args.aot.resolve(), tmp, args.qemu)
        entries(args.oracle.resolve(), args.aot.resolve(), tmp, args.qemu)
        numeric_imports(args.oracle.resolve(), args.aot.resolve(), tmp, args.qemu)
        if args.native_only:
            return
        validation_errors(args.oracle.resolve(), args.aot.resolve(), tmp)
        native_admission(args.oracle.resolve(), args.aot.resolve(), tmp)
        callbacks(args.oracle.resolve(), args.aot.resolve(), tmp)
        source = tmp / "sample.wat"
        source.write_text("""(module
          (import "goose" "print_i64" (func $print (param i64)))
          (import "goose" "newline" (func $nl))
          (func (export "_start") i64.const 42 call $print call $nl))""")
        subprocess.run(["wat2wasm", source], cwd=tmp, check=True)
        compare(args.oracle.resolve(), args.aot.resolve(), tmp)
        mitigation_options(args.oracle.resolve(), args.aot.resolve(), tmp)
        library = tmp / "library.wat"
        library.write_text('(module (memory 1 1) (func (export "result") (result i32) i32.const 42))')
        subprocess.run(["wat2wasm", library], cwd=tmp, check=True)
        deadlines(args.oracle.resolve(), args.aot.resolve(), tmp)
        for i, compiler in enumerate((args.oracle, args.aot)):
            folder = tmp / str(i)
            folder.mkdir()
            (folder / "sample.wasm").write_bytes((tmp / "sample.wasm").read_bytes())
            (folder / "library.wasm").write_bytes((tmp / "library.wasm").read_bytes())
            defaults(compiler.resolve(), folder)


if __name__ == "__main__":
    main()
