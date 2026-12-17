#!/usr/bin/env python3
"""Replay the Rust WASI host tests and compare Linux Preview 1 command behavior."""
import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile

from release_versions import version_line

import build
from test import build_linux_test


def adapt_guests(host, tmp):
    """Keep the original WAT, rights constants and Rust memory assertions."""
    source = (host / "tests/wasi_host.rs").read_text()
    adapted = tmp / "guests.rs"
    exports = {
        "registers_all_46_preview1_imports_with_exact_signatures": None,
        "os_random_and_system_clock_work": "_start",
        "full_directory_and_file_lifecycle_including_symlink_set_times": "run_lifecycle",
        "fdstat_rights_truncate_allocate_link_renumber_and_readdir_pagination": "run",
    }
    for case, export in exports.items():
        start = source.index(f"fn {case}()")
        body = source.index("    let (engine, module) = compile_wat(", start)
        if export is None:
            end = source.index("\n}", body)
            driver = ('    let temp = TempDirGuard::new("signatures");\n'
                      '    assert!(run_command(&wat::parse_str(wat_src).unwrap(), temp.path()).is_empty());')
        else:
            marker = "    let data = mem.data(&store);"
            end = source.index(marker, body) + len(marker)
            driver = '    let temp = TempDirGuard::new("clock");\n' if export == "_start" else ""
            driver += f'    let data = run_snapshot(&wat_src, "{export}", temp.path());'
        if end > source.index("\n}", body):
            raise AssertionError(f"missing assertions for {case}")
        source = source[:body] + driver + source[end:]
    for case, mode, marker, functions in [
        ("fd_readdir_zero_len_and_paginated_streaming_cookies", "ro", "let read_used =", 2),
        ("sandbox_blocks_dotdot_absolute_symlinks_and_readonly_writes", "two", "let write_path =", 7),
        ("multithreaded_symlink_swap_stress_never_escapes_preopen", "single", "let rc = stress.", 1),
        ("trailing_dot_paths_target_named_directory_via_wasi_syscalls", "rw", "let write_path =", 6),
    ]:
        start = source.index(f"fn {case}()")
        body = source.index("    let (engine, module) = compile_wat(", start)
        end = source.index("    " + marker, body)
        stop = source.index("\n}", end)
        names = re.findall(r'let (\w+) = instance\s+\.get_export\(&mut store, "(\w+)"\)\s+'
                           r'\.unwrap\(\)\s+\.into_func\(\)\s+\.unwrap\(\)\s+'
                           r'\.typed::<(\([\w, ]+\)|i32), i32>', source[body:end])
        if len(names) != functions:
            raise AssertionError(f"unexpected exports for {case}: {names}")
        if mode == "two":
            mounts = '[(&jail, "/jail", "rw"), (&ro_dir, "/ro", "ro")]'
        elif mode == "single":
            mounts = '[(&jail, "/jail", "rw")]'
        else:
            mounts = f'[(temp.path(), "/work", "{mode}")]'
        driver = f'    let mut store = Guest::mounted(&wat_src, &{mounts});\n'
        if "let mem = instance" in source[body:end]:
            driver += "    let mem = Memory;\n"
        driver += "".join(f'    let {var} = Export::<{sig}>("{name}", std::marker::PhantomData);\n'
                          for var, name, sig in names)
        source = source[:body] + driver + source[end:stop].replace("Store<WasiHostCtx>", "Guest") + source[stop:]
        exports[case] = None
    case = "poll_oneoff_clocks_pipes_and_os_file"
    body = source.index("    let (engine, module) = compile_wat(", source.index(f"fn {case}()"))
    end = source.index("    assert_eq!(f1.call", body)
    second = source.index("    let f2 = instance", end)
    resume = source.index("    assert_eq!(f2.call", second)
    source = source[:body] + '''    let mut store = Guest::new(&wat_src, temp.path(), "ro");
    store.clock(1_000_000, 10_000_000, 1, 0);
    store.request(4, 0, b"abcde", 0);
    let mem = Memory;
    let f1 = Export::<()>("test_clock_poll", std::marker::PhantomData);
    let f2 = Export::<()>("test_stdin_and_file_poll", std::marker::PhantomData);
''' + source[end:second] + source[resume:]
    exports[case] = None
    case = "args_env_stdio_clocks_random_and_proc_exit"
    body = source.index("    let (engine, module) = compile_wat(", source.index(f"fn {case}()"))
    end = source.index("    assert_eq!(f_ae.call", body)
    stop = source.index("\n}", end)
    checks = source[end:source.index("    let ctx2 =", end)]
    checks = re.sub(r"    let f_(io|cr) = instance.*?\.typed::<\(\), i32>\(&store\)\s+\.unwrap\(\);\n",
                    "", checks, flags=re.DOTALL)
    checks = checks.replace("store.data().stdout_string()", "store.stream(1, 17)")
    checks = checks.replace("store.data().stderr_string()", "store.stream(2, 11)")
    source = source[:body] + '''    let temp = TempDirGuard::new("stdio");
    let mut store = Guest::new(wat_src, temp.path(), "ro");
    store.clock(1_700_000_000_000_000_000, 99_000_000, 500, 1000);
    for arg in ["prog","alpha","beta"] { store.request(6,0,arg.as_bytes(),0); }
    for env in ["K1V1","K2V2"] { store.request(5,2,env.as_bytes(),0); }
    store.request(4,0,b"hello from stdin!",0);
    let seed = 0x1234_5678_9abc_def0u64.to_le_bytes();
    store.request(7,0,&seed,0);
    let mem = Memory;
    let f_ae = Export::<()>("check_args_env", std::marker::PhantomData);
    let f_io = Export::<()>("echo_stdin_and_stderr", std::marker::PhantomData);
    let f_cr = Export::<()>("check_clock_random", std::marker::PhantomData);
''' + checks + '''    let mut store2 = Guest::new(wat_src, temp.path(), "ro");
    store2.request(7,0,&seed,0);
    assert_eq!(f_cr.call(&mut store2, ()).unwrap(), 0);
    assert_eq!(&mem.data(&store2)[736..752], rnd_a.as_slice());
    assert_eq!(store.request(9,0,b"_start",8), 42u64.to_le_bytes());
    assert_eq!(store.request(9,0,b"real_trap",8), u64::MAX.to_le_bytes());''' + source[stop:]
    exports[case] = None
    adapter = Path(__file__).resolve().parents[1] / "tests/fixtures/wasi/host_snapshot.rs.in"
    adapted.write_text(source + "\n" + adapter.read_text())
    return adapted, list(exports)


def original(host, runner, tmp, bootstrap):
    result = subprocess.check_output(
        ["cargo", "test", "--locked", "--lib", "--bin", "wtime-wasi-run", "--test", "wasi_host",
         "--message-format=json"], cwd=host, text=True, timeout=300)
    libs = {}
    for line in result.splitlines():
        if line.startswith("{"):
            record = json.loads(line)
            if record["reason"] == "compiler-artifact":
                for path in record["filenames"]:
                    if path.endswith(".rlib"):
                        libs[record["target"]["name"]] = Path(path)
    for count in (29, 3, 11):
        if f"{count} passed; 0 failed; 0 ignored;" not in result:
            raise AssertionError(result[-1500:])
    print("Rust reference passed 29 WASI host library, 3 CLI and 11 integration tests")
    # The other ten integration tests call Rust APIs directly. Only the CLI
    # consumer uses this executable path, supplied at Rust compile time.
    binary = tmp / "wasi_host"
    cmd = ["rustc", "--edition", "2024", "--test", "tests/wasi_host.rs",
           "-L", f"dependency={libs['wtime_aot_host'].parent}", "-o", binary]
    for lib in ("wtime_aot_host", "wtime_wasi_host", "wat"):
        cmd += ["--extern", f"{lib}={libs[lib]}"]
    env = {**os.environ, "CARGO_BIN_EXE_wtime-wasi-run": str(runner)}
    subprocess.run(cmd, check=True, cwd=host, env=env, timeout=120)
    output = subprocess.check_output(
        [binary, "--exact", "wtime_wasi_run_cli_executes_module_and_enforces_flags"],
        cwd=host, text=True, timeout=30)
    if "1 passed; 0 failed; 0 ignored;" not in output:
        raise AssertionError(output)
    print("Goose CLI replay: wtime_wasi_run_cli_executes_module_and_enforces_flags")
    adapted, names = adapt_guests(host, tmp)
    env["GOOSE_PREVIEW1_TEST"] = str(build_linux_test(tmp, "preview1_files", build.find_goosew(None),
                                                     build.find_prev_wtime_aot(bootstrap)))
    cmd[cmd.index("tests/wasi_host.rs")] = adapted
    # The adapted suite no longer uses the Rust Store and Linker helpers.
    cmd.extend(["-A", "unused-imports", "-A", "dead-code"])
    subprocess.run(cmd, check=True, cwd=host, env=env, timeout=120)
    output = subprocess.run([binary, "--exact", *names], cwd=host, text=True, env={**env, "TMPDIR": str(tmp)},
                            stdout=subprocess.PIPE, timeout=30)
    if output.returncode or f"{len(names)} passed; 0 failed; 0 ignored;" not in output.stdout:
        raise AssertionError(output.stdout)
    observed = sorted(re.findall(r"^test (\w+) \.\.\. ok$", output.stdout, re.M))
    if observed != sorted(names):
        raise AssertionError(output.stdout)
    for name in observed:
        print(f"Goose guest replay: {name}")
    print(f"Passed {len(names)} adapted WASI host tests through the native runner and Goose embedding")
    check_cursor(host, libs["wtime_wasi_host"], tmp, bootstrap)


def check_cursor(host, lib, tmp, bootstrap):
    driver = Path(__file__).resolve().parents[1] / "tests/fixtures/wasi/dir_cursor.rs.in"
    rust = tmp / "rust_cursor"
    subprocess.run(["rustc", "--edition", "2024", "--crate-name", "dir_cursor", driver,
                    "-L", f"dependency={lib.parent}", "--extern", f"wtime_wasi_host={lib}", "-o", rust],
                   check=True, cwd=host, timeout=120)
    goose = build_linux_test(tmp, "dir_cursor", build.find_goosew(None),
                             build.find_prev_wtime_aot(bootstrap))
    root = tmp / "cursor"
    root.mkdir()
    for i in range(55):
        (root / f"item_{i:03}_stream.txt").write_bytes(b"v")
    for mode in ("original", "mixed", "empty"):
        if mode == "mixed":
            for name in (b"bad-\xff.bin", b"tail-\xe2\x82", b"bad-\xe2\x82X"):
                (root / os.fsdecode(name)).touch()
            (root / "link").symlink_to("item_000_stream.txt")
            (root / "dir").mkdir()
        elif mode == "empty":
            root = tmp / "empty-cursor"
            root.mkdir()
        expected = subprocess.check_output([rust, root], timeout=10)
        actual = subprocess.check_output([goose, "--allow-files", root, "--", root], timeout=10)
        if expected != actual:
            raise AssertionError(f"{mode} directory batches differ\nRust {expected!r}\nGoose {actual!r}")
        if mode == "original":
            assert actual.count(b"4 item_") == 110 and actual.count(b"end\n") == 4
        if mode == "mixed":
            assert actual.count(b"\xef\xbf\xbd") == 6
    print("Both independent cursors matched Rust on 55 files, mixed names and empty input")


def invoke(exe, args):
    p = subprocess.run([exe, *args], capture_output=True, timeout=5)
    return p.returncode, p.stdout, p.stderr


def compare(reference, runner, encoder, tmp):
    cases = [[], ["--help"], ["-h"], ["--version"], ["-V"], ["--"], ["--unknown"],
             ["--fuel="], ["--fuel", "notanumber"], ["--epoch-ms=18446744073709551616"],
             ["--env", "MISSING_EQUALS"], ["--env==v"], ["--dir", "::foo"], ["--ro-dir=a::"],
             ["--dir="], ["--dir=abc", "-h"], ["--spectre=1"], ["--version", "unused"],
             [tmp / "missing"], ["--", "--missing"]]
    cases += [[flag] for flag in ("--fuel", "--epoch-ms", "--env", "--dir", "--ro-dir")]
    for name, body in {
        "empty": "",
        "start": '(func (export "_start"))',
        "typed": '(func (export "_start")(param i32))',
        "trap": '(func (export "_start") unreachable)',
        "unknown": '(import "a" "f" (func))',
        "mismatch": '(import "wasi_snapshot_preview1" "fd_close" (func))',
        "spin": '(func (export "_start")(loop (br 0)))',
    }.items():
        wat = tmp / f"{name}.wat"
        path = wat.with_suffix(".wasm")
        wat.write_text(f"(module {body})")
        subprocess.run([encoder, "encode", wat, "-o", path], check=True)
        cases.append(["--epoch-ms=50", path] if name == "spin" else [path])
    app = tmp / "start.wasm"
    bad = tmp / "invalid.wasm"
    bad.write_bytes(b"bad")
    cases += [[bad], ["--fuel=0", app], ["--fuel=+100", "--spectre", app],
              ["--", app, "--", "--help"], [app, "--unknown"],
              ["--dir", str(tmp) + "::/work", "--ro-dir=" + str(tmp) + "::/data", "--dir", ".", "--env", "FOO=bar=baz", "--spectre",
               "--fuel", "500", "--epoch-ms=250", app, "--", "--guest-flag", "hello"],
              ["--dir", r"C:\sandbox\work::/work", app], ["--ro-dir", r"D:\data::/data", app]]
    errors = []
    for args in cases:
        expected = invoke(reference, args)
        if args and args[0] in ("--version", "-V") and expected[0] == 0:
            expected = (0, version_line("wtime-wasi-run", expected[1]), expected[2])
        actual = invoke(runner, args)
        if expected != actual:
            errors.append(f"{args}\nRust {expected!r}\nGoose {actual!r}")
    if errors:
        raise AssertionError("\n".join(errors))
    print(f"WASI runner passed the original CLI integration test and {len(cases)} exact comparisons")


def poll_guest(tmp, encoder, items):
    subscriptions = []
    for i, (tag, fd) in enumerate(items):
        offset = i*48
        subscriptions.append(f"""
          (i64.store (i32.const {offset}) (i64.const {100+i}))
          (i32.store8 (i32.const {offset+8}) (i32.const {tag}))
          (i32.store (i32.const {offset+16}) (i32.const {fd}))
          (i64.store (i32.const {offset+24}) (i64.const 50000000))""")
    wat = tmp / "poll.wat"
    wasm = tmp / "poll.wasm"
    wat.write_text(f"""(module
      (import "wasi_snapshot_preview1" "poll_oneoff" (func $poll (param i32 i32 i32 i32) (result i32)))
      (import "wasi_snapshot_preview1" "fd_write" (func $write (param i32 i32 i32 i32) (result i32)))
      (memory (export "memory") 1)
      (func (export "_start")
        {''.join(subscriptions)}
        (if (call $poll (i32.const 0) (i32.const 256) (i32.const {len(items)}) (i32.const 252)) (then unreachable))
        (i32.store (i32.const 512) (i32.const 252))
        (i32.store (i32.const 516) (i32.add (i32.const 4) (i32.mul (i32.load (i32.const 252)) (i32.const 32))))
        (if (call $write (i32.const 1) (i32.const 512) (i32.const 1) (i32.const 520)) (then unreachable))))""")
    subprocess.run([encoder, "encode", wat, "-o", wasm], check=True)
    return wasm


def pipe_events(exe, wasm, data):
    # Keep the writer open for both data and timeout tests. Only None
    # sends an EOF. The event array is small enough to fit in one pipe.
    with subprocess.Popen([exe, wasm], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.PIPE) as p:
        try:
            if data is None:
                p.stdin.close()
            elif data:
                p.stdin.write(data)
                p.stdin.flush()
            p.wait(timeout=3)
            out = p.stdout.read()
            if p.returncode or len(out) < 4 or len(out) != 4 + 32*int.from_bytes(out[:4], "little"):
                raise AssertionError((exe, p.returncode, out, p.stderr.read()))
            return out
        finally:
            if p.poll() is None:
                p.kill()


def check_poll(reference, runner, encoder, tmp):
    count = 0
    for items, data in [
        ([(1, 0), (0, 1)], (b"", b"abcde", None)),
        ([(2, 1), (2, 2)], (b"",)),
        ([(1, 0), (1, 99), (2, 1)], (b"", b"abcde", None)),
    ]:
        wasm = poll_guest(tmp, encoder, items)
        for payload in data:
            expected = pipe_events(reference, wasm, payload)
            actual = pipe_events(runner, wasm, payload)
            if actual != expected:
                raise AssertionError((items, payload, expected.hex(), actual.hex()))
            count += 1
    print(f"Matched {count} inherited standard stream and clock polls")


def check_embedding(tmp, host, encoder):
    # The Rust documentation compiles this configuration without invoking
    # a guest. Read the actual strings and preopen rights in the Goose port.
    wat = tmp / "embedding.wat"
    wasm = tmp / "embedding.wasm"
    wat.write_text("""(module
      (import "wasi_snapshot_preview1" "args_get" (func $args (param i32 i32) (result i32)))
      (import "wasi_snapshot_preview1" "environ_get" (func $env (param i32 i32) (result i32)))
      (import "wasi_snapshot_preview1" "fd_prestat_dir_name" (func $name (param i32 i32 i32) (result i32)))
      (import "wasi_snapshot_preview1" "fd_fdstat_get" (func $stat (param i32 i32) (result i32)))
      (import "wasi_snapshot_preview1" "fd_write" (func $write (param i32 i32 i32 i32) (result i32)))
      (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
      (memory (export "memory") 1)
      (func (export "_start")
        (if (call $args (i32.const 16) (i32.const 128)) (then unreachable))
        (if (call $env (i32.const 32) (i32.const 140)) (then unreachable))
        (if (call $name (i32.const 3) (i32.const 153) (i32.const 5)) (then unreachable))
        (if (call $stat (i32.const 3) (i32.const 64)) (then unreachable))
        (if (i64.ne (i64.and (i64.load (i32.const 80)) (i64.const 66)) (i64.const 2)) (then unreachable))
        (i32.store (i32.const 0) (i32.const 128))
        (i32.store (i32.const 4) (i32.const 30))
        (if (call $write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 8)) (then unreachable))
        (call $exit (i32.const 23))))""")
    subprocess.run([encoder, "encode", wat, "-o", wasm], check=True)
    actual = invoke(host, ["--allow-files", tmp, "--", wasm, tmp])
    assert actual == (23, b"demo\0--flag\0MODE=sandbox\0/work", b""), actual
    print("Native WASI embedding example passed with captured output and read-only preopen")


def check_directory(reference, runner, encoder, tmp):
    directory = tmp / "entries"
    directory.mkdir()
    for i in reversed(range(260)):
        (directory / f"item_{i:03}_stream.txt").write_bytes(b"v")
    # Keep one invalid byte in a raw name of the same length.
    (directory / "item_000_stream.txt").rename(directory / os.fsdecode(b"item_00\xff_stream.txt"))
    # Include partial headers, partial names, forward skips, repeated
    # cookies, rewinds, beyond EOF and reads across getdents64 batches.
    queries = [(0, 0), (0, 51), (2, 17), (2, 87), (4, 125), (6, 43),
               (7, 86), (90, 5000), (206, 41), (206, 256), (999, 256),
               (259, 300), (2, 24), (0, 16384)]
    calls = []
    for cookie, size in queries:
        calls.append(f"""
          (if (call $read (i32.const 3) (i32.const 256) (i32.const {size})
                          (i64.const {cookie}) (i32.const 252)) (then unreachable))
          (i32.store (i32.const 4) (i32.add (i32.const 4) (i32.load (i32.const 252))))
          (if (call $write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 8)) (then unreachable))""")
    wat = tmp / "dir.wat"
    wasm = tmp / "dir.wasm"
    wat.write_text(f"""(module
      (import "wasi_snapshot_preview1" "fd_readdir"
        (func $read (param i32 i32 i32 i64 i32) (result i32)))
      (import "wasi_snapshot_preview1" "fd_write"
        (func $write (param i32 i32 i32 i32) (result i32)))
      (memory (export "memory") 1)
      (func (export "_start")
        (i32.store (i32.const 0) (i32.const 252))
        {''.join(calls)}))""")
    subprocess.run([encoder, "encode", wat, "-o", wasm], check=True)

    def pages(exe):
        data = subprocess.check_output([exe, "--dir", directory, wasm], timeout=10)
        result = []
        for _, limit in queries:
            n = int.from_bytes(data[:4], "little")
            assert n <= limit and len(data) >= 4 + n
            result.append(data[4:4+n])
            data = data[n+4:]
        assert not data and len(result[-1]) == 51 + 260*43
        assert b"item_00\xff_stream.txt" in result[-1]
        return result

    expected, actual = pages(reference), pages(runner)
    differences = [q for q, a, b in zip(queries, expected, actual) if a != b]
    if differences:
        raise AssertionError(f"fd_readdir differs for (cookie, buffer size) {differences}")
    print(f"Matched {len(queries)} directory pages with 260 child entries")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("--wtime-aot")
    parser.add_argument("--runner", type=Path, default=Path("build/wtime-wasi-run"))
    parser.add_argument("--encoder", type=Path, default=Path("build/wtime-conformance"))
    args = parser.parse_args()
    host = args.reference.resolve() / "tools/wtime-wasi-host"
    runner = args.runner.resolve(strict=True)
    with tempfile.TemporaryDirectory() as directory:
        tmp = Path(directory)
        original(host, runner, tmp, args.wtime_aot)
        reference = host / "target/debug/wtime-wasi-run"
        encoder = args.encoder.resolve(strict=True)
        compare(reference, runner, encoder, tmp)
        check_poll(reference, runner, encoder, tmp)
        check_directory(reference, runner, encoder, tmp)
        host = build_linux_test(tmp, "wasi_embedding", build.find_goosew(None),
                                build.find_prev_wtime_aot(args.wtime_aot))
        check_embedding(tmp, host, encoder)


if __name__ == "__main__":
    main()
