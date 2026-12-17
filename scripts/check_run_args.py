"""Compare CLI options and file handling with the default Rust wtime-run."""
import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

from release_versions import version_line


def rejected(source):
    # Literal parse_args(s(&[...])) rejections, including multiline tests.
    pattern = r"assert!\(\s*parse_args\(s\(&\[([^\]]*)\]\)\)\s*\.is_err\(\)\s*\);"
    inputs = re.findall(pattern, source.read_text(), re.S)
    if len(inputs) != 36:
        raise RuntimeError(f"Expected 36 v0.15.0 parser rejections, found {len(inputs)}")
    return [json.loads("[" + case.strip().rstrip(",") + "]") for case in inputs]


def check_accepted(source, tmp, rust, runner, run):
    # The Rust unit tests inspect parsed structures. Replay their literal
    # arguments through both real programs, including the first file error.
    # No server binds and all cache and certificate paths stay in the fixture.
    pattern = r"parse_args\(s\(&\[([^\]]*)\]\)\)\s*\.unwrap\(\)"
    cases = re.findall(pattern, source.read_text(), re.S)
    if len(cases) != 22:
        raise RuntimeError(f"Expected 22 accepted command lines, found {len(cases)}")
    for case in cases:
        args = json.loads("[" + case.strip().rstrip(",") + "]")
        args = [x.replace("/tmp/", str(tmp) + "/").replace("/etc/ssl/", str(tmp) + "/") for x in args]
        expected = run(rust, *args)
        actual = run(runner, *args)
        assert expected[0] == (0 if "--help" in args else 1), (args, expected)
        assert actual == expected, (args, actual, expected)
    for flag, guest in (("--dir", "/data"), ("--ro-dir", "/ro")):
        args = ["serve", "--addr", "127.0.0.1:0", flag, f"missing::{guest}", "unused.wasm"]
        expected = run(rust, *args)
        assert expected[:2] == (1, b"") and b"failed to preopen" in expected[2] and guest.encode() in expected[2]
        actual = run(runner, *args)
        assert actual == expected, (args, actual, expected)
    print(f"Matched {len(cases)} accepted argument lists and two missing serve preopens")


def check(args, tmp):
    host = args.rust_checkout.resolve() / "tools/wtime-component-host"
    rust = host / "target/debug/wtime-run"
    runner = args.runner.resolve()

    def run(tool, *argv, data=None):
        p = subprocess.run([tool, *argv], cwd=tmp, input=data, capture_output=True, timeout=15)
        return p.returncode, p.stdout, p.stderr

    help_text = {}
    for tool in (runner, rust):
        code, stdout, stderr = run(tool, "--help")
        assert code == 0 and stdout and not stderr, (tool, code, stderr)
        help_text[tool] = stdout

    def option_help(text):
        sections = []
        for line in text.splitlines():
            if line.startswith(b"  -") and sections:
                sections[-1][1].append(re.split(rb"  +", line.strip(), maxsplit=1)[0])
            elif b"Options" in line and line.endswith(b":"):
                sections.append((line, []))
        assert len(sections) == 4 and sum(len(options) for _, options in sections) == 40
        return sections

    assert help_text[runner].split(b"\n\n")[0] == help_text[rust].split(b"\n\n")[0]
    assert option_help(help_text[runner]) == option_help(help_text[rust])
    for cmd in ([], ["serve"], ["compile"], ["compose"]):
        for flag in ("--help", "-h"):
            for tool in (rust, runner):
                assert run(tool, *cmd, flag) == (0, help_text[tool], b""), (tool, cmd, flag)
        for flag in ("--version", "-V"):
            code, out, err = run(rust, *cmd, flag)
            assert code == 0 and not err
            assert run(runner, *cmd, flag) == (0, version_line("wtime-run", out), b"")
    print("Matched four command forms, 40 option signatures and version output")

    inputs = rejected(host / "src/main.rs")
    complete = 0
    for argv in inputs:
        expected = run(rust, *argv)
        actual = run(runner, *argv)
        assert expected[:2] == actual[:2] == (2, b""), (argv, expected[:2], actual[:2])
        for tool, result in [(runner, actual), (rust, expected)]:
            first, split, usage = result[2].partition(b"\n\n")
            assert split and first and usage == help_text[tool] + b"\n", (tool, argv, result[2])
        assert actual[2].partition(b"\n\n")[0] == expected[2].partition(b"\n\n")[0], (argv, actual[2], expected[2])
        complete += actual == expected
    print(f"Matched status, stdout and diagnostic on {len(inputs)} rejected command lines. "
          f"{complete}/{len(inputs)} including the usage text.")
    if sys.platform == "linux":
        check_accepted(host / "src/main.rs", tmp, rust, runner, run)
        (tmp / "invalid").write_bytes(b"bad")
        (tmp / "component").write_bytes(b"\x00asm\x0d\0\x01\0")
        (tmp / "loop").symlink_to("loop")
        compared = 0
        for path in ("missing", "invalid/child", ".", "loop", "x" * 257, "invalid"):
            for argv in ([path], ["serve", path], ["compile", path, "-o", "dst"],
                         ["compose", path, "-o", "dst"], ["--plug", path, "component"],
                         ["compose", "--plug", path, "component", "-o", "dst"]):
                expected = run(rust, *argv)
                assert expected[0] == 1 and not (tmp / "dst").exists(), (argv, expected)
                actual = run(runner, *argv)
                assert actual == expected and not (tmp / "dst").exists(), (argv, actual, expected)
                compared += 1
        # A minimal command with an empty _start. Both descriptor paths
        # must work on a pipe whose fstat size is zero.
        command = bytes.fromhex("0061736d01000000 010401600000"
                                " 03020100 070a01065f73746172740000 0a040102000b")
        (tmp / "ok").write_bytes(command)
        (tmp / "alias").symlink_to("ok")
        for path in ("ok", "alias", "/dev/stdin", "/proc/self/fd/0", "missing/../ok", "/dev/null"):
            expected = run(rust, path, data=command)
            actual = run(runner, path, data=command)
            assert actual == expected, (path, actual, expected)
            assert expected[0] == int(path in ("missing/../ok", "/dev/null")), (path, expected)
            compared += 1
        print(f"Matched {compared} Linux command, component and plug input cases.")
        check_unix_args(tmp, rust, runner, run)
        check_output(tmp, rust, runner)
        check_certificates(tmp, rust, runner, run)
        check_options(tmp, rust, runner, run)
        check_scoped(tmp, runner, run)
    if args.strict_usage and (complete != len(inputs) or help_text[runner] != help_text[rust]):
        raise SystemExit(1)


def check_unix_args(tmp, rust, runner, run):
    # Exercise parses_non_utf8_unix_paths_without_panicking through a real
    # guest. args_sizes_get tells fd_write how many bytes args_get wrote.
    wat = tmp / "argv.wat"
    wat.write_text("""(module
      (import "wasi_snapshot_preview1" "args_sizes_get" (func $sizes (param i32 i32) (result i32)))
      (import "wasi_snapshot_preview1" "args_get" (func $args (param i32 i32) (result i32)))
      (import "wasi_snapshot_preview1" "fd_write" (func $write (param i32 i32 i32 i32) (result i32)))
      (memory (export "memory") 1)
      (func (export "_start")
        (if (call $sizes (i32.const 12) (i32.const 4)) (then unreachable))
        (if (call $args (i32.const 16) (i32.const 256)) (then unreachable))
        (i32.store (i32.const 0) (i32.const 256))
        (if (call $write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 8)) (then unreachable))))""")
    module = b"mod_\xff_test.wasm"
    subprocess.run([runner.with_name("wtime-conformance"), "encode", wat, "-o", "argv.wasm"],
                   check=True, cwd=tmp)
    (tmp / "argv.wasm").rename(tmp / os.fsdecode(module))
    (tmp / "rw_\udcfe").mkdir()
    (tmp / "ro_\udcfd").mkdir()
    (tmp / "bad_\udce2\udc80").write_bytes(b"bad")
    (tmp / "\udcff=plug").write_bytes(b"bad")
    cases = [
        ["--dir", b"rw_\xfe::/work", b"--ro-dir=ro_\xfd::/data", module, "--", "ok-arg"],
        ["--dir", b"rw_\xfe", module], ["--env", b"K=\xff", module],
        ["--fuel", b"10\xff", module], [module, b"bad_arg_\xff"],
        ["serve", "component", b"extra\xff"], ["serve", "--tls-ca-cert", b"ca\xff", "missing"],
        ["compile", "ok", "-o", b"missing\xff/out"], ["compose", "component", "-o", b"missing\xff/out"],
        ["--plug", b"\xff=plug", "component"], ["--plug", b"name=missing\xff", "component"],
    ]
    for cmd in ([], ["serve"], ["compile"], ["compose"]):
        tail = ["-o", "unused"] if cmd in (["compile"], ["compose"]) else []
        cases.extend([*cmd, name, *tail] for name in (b"missing\xff", b"bad_\xe2\x80", b"--bad\xe2\x80"))
        cases.extend([*cmd, "--plug", spec, "component", *tail]
                     for spec in (b"\xff=missing", b"\xff=", b"=\xff", b"-\xff"))
    for cmd, flags in (([], ["--fuel", "--epoch-ms", "--max-threads"]),
                       (["serve"], ["--fuel", "--epoch-ms", "--workers", "--pooling-max-instances",
                                    "--shutdown-timeout-ms"])):
        for flag in flags:
            cases.extend([[*cmd, flag, b"1\xff"], [*cmd, flag.encode() + b"=\xff"], [*cmd, flag, b"-\xff"]])
    cases.extend([["compile", b"--epoch-ms=\xff"], ["compile", b"--fuel=\xff"]])

    for index, argv in enumerate(cases):
        expected = run(rust, *argv)
        if index == 0:
            assert expected == (0, b"mod_\xef\xbf\xbd_test.wasm\0ok-arg\0", b""), expected
        else:
            assert expected[0] in (1, 2) and not expected[1], (argv, expected)
        actual = run(runner, *argv)
        assert actual == expected, (argv, actual, expected)
    print(f"Matched {len(cases)} Unix path and argument cases including guest argv and usage text")

    # Only serve, compile and compose are reserved first arguments. Flags
    # after a filename must arrive in guest memory without being re-parsed.
    dispatch = 0
    for name in ("run", "check", "inspect"):
        for present in (False, True):
            if present:
                (tmp / name).hardlink_to(tmp / os.fsdecode(module))
            for tail in ([], ["--version"], ["missing"], ["--", "--", "--help"]):
                expected = run(rust, name, *tail)
                if present:
                    args = tail[1:] if tail[:1] == ["--"] else tail
                    assert expected == (0, "\0".join([name, *args, ""]).encode(), b""), expected
                else:
                    assert expected[0] == 1 and b"failed to read" in expected[2], expected
                actual = run(runner, name, *tail)
                assert actual == expected, (name, tail, actual, expected)
                dispatch += 1
    print(f"Matched {dispatch} command dispatch and guest argument cases")


def check_scoped(tmp, runner, run):
    host = runner.with_name("wtime-run.host.elf")
    if not host.is_file():
        print("Skipped scoped paths because the private Linux host is absent")
        return
    directory = tmp / "directory"
    module = directory / "command.wasm"
    # A custom section with an empty name and 16 KiB payload forces
    # multiple reads while keeping the command's behavior unchanged.
    module.write_bytes((tmp / "ok").read_bytes() + b"\0\x81\x80\x01\0" + bytes(16384))
    flags = ["--allow-files", directory, "--"]
    for dest, code in ((directory, 0), (tmp, 1)):
        status, stdout, stderr = run(host, *flags, "--ro-dir", dest, module)
        assert status == code and not stdout and (b"failed to preopen" in stderr if code else not stderr)
        output = dest / "command.cwasm"
        status, stdout, stderr = run(host, *flags, "compile", module, "-o", output)
        assert status == code and not stdout and (b"failed to create" in stderr if code else not stderr)
        assert output.exists() == (code == 0)
    print("Verified multi-chunk reads, directory mounts and output under a scoped file grant")


def check_options(tmp, rust, runner, run):
    def compare(argv):
        expected = run(rust, *argv)
        if "--version" in argv and expected[0] == 0:
            expected = (0, version_line("wtime-run", expected[1]), expected[2])
        actual = run(runner, *argv)
        assert actual == expected, (argv, actual, expected)

    compared = 0
    for cmd, options in [
        ([], "--env --dir --ro-dir --max-threads --epoch-ms --fuel --plug --cache-dir"),
        (["serve"], "--env --dir --ro-dir --workers --epoch-ms --fuel --pooling-max-instances "
                    "--addr --shutdown-timeout-ms --plug"),
        (["compile"], "--output -o --epoch-ms --fuel --plug"),
        (["compose"], "--output -o --plug"),
    ]:
        for option in options.split():
            compare([*cmd, option])
            compared += 1
            for value in ("", "-1", "--no", "+2", "0", "1", "invalid", "18446744073709551616",
                          "a::b", "a=", "x=y"):
                compare([*cmd, option, value])
                compare([*cmd, f"{option}={value}"])
                compared += 2
    print(f"Matched {compared} option combinations including usage text")

    (tmp / "dir\udcff").mkdir()
    cases = []
    for spec in (b"missing", b"ok", b"ok/d", b"loop", b"missing/..", b"./::", b"::guest",
                 b"dir\xff::ok", b"dir\xff", b".::\xff", b"missing\xff::guest", b"."):
        cases.extend([["--dir", spec, "ok"], ["serve", "missing", b"--ro-dir=" + spec]])
    cases.extend([
        ["--dir", "missing", "invalid"], ["--ro-dir", "missing", "bundle"],
        ["serve", "--ro-dir", "missing", "--tls-ca-cert", "missing", "invalid"],
        ["serve", "missing", "extra"], ["serve", "missing", "--bad"],
        ["serve", "missing", "--addr", b"\xff"], ["--env", b"A=\xff", "ok"],
        ["ok", "--", b"\xe2\x80"], ["ok", b"\xff"], ["--dir", "missing", "--version"],
        ["--plug", "missing", "bundle"], ["serve", "--plug", "missing", "bundle"],
        ["serve", "ok", "--plug", "missing"], ["serve", "--cache-dir", "unused", "invalid"],
    ])
    for case in cases:
        compare(case)
    print(f"Matched {len(cases)} mount, argument encoding and error ordering cases including usage text")


def check_certificates(tmp, rust, runner, run):
    p2 = Path(__file__).resolve().parents[1] / "tests/fixtures/precompiled/p2.wasm"
    (tmp / "p2").write_bytes(p2.read_bytes())
    # Use the same trusted Rust bundle in both receivers. The successful
    # guest writes to stdout, making premature execution observable.
    assert run(rust, "compile", "p2", "-o", "bundle")[0] == 0
    cases = [
        "--tls-ca-cert missing ok",
        "--tls-ca-cert missing invalid",
        "--tls-ca-cert missing p2",
        "--tls-ca-cert invalid p2",
        "--tls-ca-cert invalid --tls-ca-cert missing p2",
        "serve --tls-ca-cert missing missing",
        "serve --tls-cert missing --tls-key missing missing",
        "serve --tls-cert invalid --tls-key missing missing",
        "serve --tls-cert invalid --tls-key invalid missing",
        "serve --tls-cert invalid --tls-key invalid --tls-ca-cert=. missing",
        "serve --tls-cert missing --tls-key invalid --tls-cert=invalid missing",
        "serve --tls-ca-cert=invalid missing",
        "--allow-precompiled --tls-ca-cert=missing bundle",
        "--allow-precompiled --tls-ca-cert=invalid bundle",
        "--tls-ca-cert missing bundle",
        "--allow-loopback --tls-ca-cert invalid --tls-ca-cert=p2 p2",
        "--tls-ca-cert=-ca.pem p2",
    ]
    for case in cases:
        expected = run(rust, *case.split())
        actual = run(runner, *case.split())
        assert actual == expected, (case, actual, expected)
    print(f"Matched {len(cases)} certificate path cases with the default non-TLS host")


def check_output(tmp, rust, runner):
    import resource
    import signal

    def limit_output():
        # Force a partial write followed by EFBIG in the child process.
        resource.setrlimit(resource.RLIMIT_FSIZE, (1, 1))
        signal.signal(signal.SIGXFSZ, signal.SIG_IGN)

    (tmp / "directory").mkdir()
    dst = tmp / "output"
    dst.write_bytes(b"old")
    paths = ("missing/new", "invalid/output", "directory", "loop/file", "x" * 257,
             "directory/", "new/", ".", "ok/../file", "missing/dir/new", "absent/../file")
    entries = set(tmp.iterdir())
    for cmd, src in (("compile", "ok"), ("compose", "component")):
        def run(tool, path, source=src, limited=False):
            p = subprocess.run([tool, cmd, source, "-o", path], cwd=tmp, capture_output=True,
                               preexec_fn=limit_output if limited else None, timeout=15)
            assert set(tmp.iterdir()) == entries and not list((tmp / "directory").iterdir())
            return p.returncode, p.stdout, p.stderr

        for path in paths:
            expected = run(rust, path)
            assert expected[0] == 1 and run(runner, path) == expected, (cmd, path, expected)
        expected = run(rust, dst.name, limited=True)
        assert expected[0] == 1 and b"failed to write" in expected[2]
        assert run(runner, dst.name, limited=True) == expected and dst.read_bytes() == b"old"
        for tool in (rust, runner):
            assert run(tool, dst.name, "invalid")[0] == 1 and dst.read_bytes() == b"old"
            with dst.open("rb") as old:
                assert run(tool, dst.name)[0] == 0
                assert old.read() == b"old" and dst.read_bytes() not in (b"", b"old")
            dst.write_bytes(b"old")
    print("Matched 24 Linux output failures and verified cleanup and atomic replacement")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("rust_checkout", type=Path)
    parser.add_argument("--runner", type=Path, default=Path("build/wtime-run"))
    parser.add_argument("--strict-usage", action="store_true", help="also require identical help text")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as td:
        check(args, Path(td))
