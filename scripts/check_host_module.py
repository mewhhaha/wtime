#!/usr/bin/env python3
"""Check standalone x64 programs linked with a Goose host module."""

import argparse
import mmap
import os
from pathlib import Path
import struct
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
FAIL = "wtime-aot: "


def program(body, imports="", extra=""):
    return f"""(module
      (import "goose" "print_i64" (func $print (param i64)))
      (import "goose" "newline" (func $nl))
      (import "goose" "write" (func $write (param i64 i64)))
      (import "env" "page_map" (func $map (param i64) (result i64)))
      (import "env" "page_unmap" (func $unmap (param i64) (result i64)))
      (import "env" "page_read" (func $read (param i64 i64 i64)))
      (import "env" "page_add" (func $add (param i64 i64) (result i64)))
      (import "env" "page_check" (func $check (param i64) (result i64)))
      {imports}
      (memory (export "memory") i64 1 1)
      {extra}
      (func (export "_start") (local $at i64) (local $i i64)
        (local.set $at (call $map (i64.const 3)))
        {body}))"""


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--aot", default=str(ROOT / "build/wtime-aot"))
    parser.add_argument("--conformance", default=str(ROOT / "build/wtime-conformance"))
    parser.add_argument("--goosew", default=os.environ.get("GOOSEW", "goosew"))
    args = parser.parse_args()

    def run(cmd, expect=0, **kwargs):
        result = subprocess.run([str(c) for c in cmd], capture_output=True, text=True, timeout=120, **kwargs)
        assert result.returncode == expect, (cmd, result)
        return result

    with tempfile.TemporaryDirectory(prefix="wtime-host-module-") as directory:
        tmp = Path(directory)
        host = tmp / "host.wasm"

        def goose_host(source, dest):
            run([args.goosew, source, "--library", "--target", "wasm-direct", "--wasm-memory64",
                 "--wasm-max-pages", "32", "-O2", "-o", dest])

        def encode(name, wat):
            source, wasm = tmp / f"{name}.wat", tmp / f"{name}.wasm"
            source.write_text(wat)
            run([args.conformance, "encode", source, "-o", wasm])
            return wasm

        def build(name, wat, *flags):
            exe = tmp / name
            run([args.aot, encode(name, wat), "--backend", "x64", "--host", host, *flags, "-o", exe])
            return exe

        goose_host(ROOT / "tests/fixtures/aot/linux_host.goose", host)
        fd = os.memfd_create("page")
        os.ftruncate(fd, 4096)
        # The program's descriptor is always 3.
        launch = {"stdin": subprocess.DEVNULL, "pass_fds": [3]}
        if fd != 3:
            os.dup2(fd, 3)
        page = mmap.mmap(3, 4096)
        page[128:140] = b"shared page\n"

        # Enough unused code to take the parallel compiler in the second build.
        filler = "".join(f"(func (export \"f{i}\") (param i64) (result i64) local.get 0 " +
                         "i64.const 3 i64.mul i64.const 5 i64.xor " * 40 + ")" for i in range(400))
        for name, extra, flags in (("small", "", []), ("guards", "", ["--guard-pages"]),
                                   ("one-job", filler, ["--jobs", "1"]), ("parallel", filler, ["--jobs", "4"])):
            exe = build(name, program("""
                (call $print (call $check (local.get $at))) (call $nl)
                (call $read (i64.const 16) (i64.const 12) (i64.add (local.get $at) (i64.const 128)))
                (call $write (i64.const 16) (i64.const 12))
                (call $print (call $unmap (local.get $at))) (call $nl)""", extra=extra), *flags)
            assert run([exe], **launch).stdout == "0\nshared page\n0\n", name

        # Two processes increment one counter.
        count = build("count", program("""
            (loop $again
              (drop (call $add (local.get $at) (i64.const 1)))
              (local.set $i (i64.add (local.get $i) (i64.const 1)))
              (br_if $again (i64.lt_u (local.get $i) (i64.const 1000000))))"""))
        page[:4] = bytes(4)
        workers = [subprocess.Popen([count], **launch) for _ in range(2)]
        assert [w.wait(timeout=60) for w in workers] == [0, 0]
        assert struct.unpack("<I", page[:4]) == (2000000,)

        # The host rejects a span outside the program's memory before using it.
        for ptr, size in ((65530, 12), (-1, 12), (0, -1), (65537, 0)):
            exe = build("bounds", program(f"(call $read (i64.const {ptr}) (i64.const {size}) (local.get $at))"))
            assert run([exe], expect=1, **launch).stderr.startswith("Host: host failure"), (ptr, size)

        # A host export takes priority over the built-in function of that name.
        (tmp / "clock.goose").write_text("export fn gs_os_clock_ns() -> i64 { return 42; }\n")
        goose_host(tmp / "clock.goose", tmp / "clock.wasm")
        clock = encode("clock-program", """(module (import "goose" "print_i64" (func $print (param i64)))
            (import "env" "gs_os_clock_ns" (func $clock (result i64)))
            (func (export "_start") (call $print (call $clock))))""")
        run([args.aot, clock, "--backend", "x64", "--host", tmp / "clock.wasm", "-o", tmp / "clock"])
        assert run([tmp / "clock"]).stdout == "42"

        # Nothing changes without a host, and a host widens only its own names.
        plain = encode("plain", program(""))
        out = tmp / "refused"
        assert 'import "env"::"page_map"' in run([args.aot, plain, "--backend", "x64", "-o", out], expect=4).stderr
        raw = '(import "env" "host_syscall" (func (param i64 i64 i64 i64 i64 i64 i64) (result i64)))'
        kernel = encode("kernel", program("", imports=raw))
        assert 'import "env"::"host_syscall"' in run(
            [args.aot, kernel, "--backend", "x64", "--host", host, "-o", out], expect=4).stderr
        (tmp / "other.goose").write_text('extern fn sys_kill(a: i64, b: i64) -> i64;\n'
                                         'export fn page_map(fd: i64) -> i64 { return sys_kill(fd, 0); }\n')
        goose_host(tmp / "other.goose", tmp / "other.wasm")
        only_map = encode("only-map", """(module (import "env" "page_map" (func $map (param i64) (result i64)))
            (func (export "_start") (drop (call $map (i64.const 0)))))""")
        assert run([args.aot, only_map, "--backend", "x64", "--host", tmp / "other.wasm", "-o", out], expect=4
                   ).stderr == FAIL + "unknown import in the --host module\n"
        for flags in (["--backend", "x64", "--cdylib"], ["--backend", "aarch64"]):
            assert "--host needs" in run([args.aot, plain, "--host", host, *flags, "-o", out], expect=2).stderr
        assert "--host module" in run([args.aot, plain, "--host", tmp / "absent", "-o", out], expect=1).stderr
        assert not out.exists()
    print("host module checks passed")


if __name__ == "__main__":
    main()
