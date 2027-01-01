#!/usr/bin/env python3
"""Compare Linux x64 standalone file and directory imports with the bootstrap runtime."""

import argparse
import os
from pathlib import Path
import subprocess
import tempfile


def compare(tmp: Path, build: Path, bootstrap: Path) -> None:
    root = tmp / "granted"
    root.mkdir()
    folder = root / "files"
    folder.mkdir()
    names = [f"entry-{i:04d}".encode() for i in range(600)]
    names.extend([b"a", b"aa", b".hidden", b"\xff", b"z" * 255])
    for name in [*reversed(names), b"skip\nline"]:
        (folder / os.fsdecode(name)).touch()
    listing = b"".join(name + b"\n" for name in sorted(names))
    wat = tmp / "files.wat"
    wasm = wat.with_suffix(".wasm")
    # Print the slice from the callback's single allocation. The payload
    # crosses the original page boundary and forces reserve to grow memory.
    wat.write_text("""(module
      (import "env" "gs_os_read_file" (func $read (param i64 i64 i64) (result i32)))
      (import "env" "gs_os_list_dir" (func $list (param i64 i64 i64) (result i32)))
      (import "goose" "write" (func $write (param i64 i32)))
      (memory 1 8)
      (data (i32.const 16) "inputfiles")
      (global $size (mut i32) (i32.const 0))
      (func (export "goose.reserve") (param i64 i64) (result i64)
        local.get 1 i32.wrap_i64 global.set $size
        i32.const 3 memory.grow drop
        i64.const 65536)
      (func (export "_start")
        i64.const 16 i64.const 5 i64.const 0 call $read
        if i64.const 65536 global.get $size call $write end
        i64.const 21 i64.const 5 i64.const 0 call $list
        if i64.const 65536 global.get $size call $write end))""")
    subprocess.run([build / "wtime-conformance", "encode", wat, "-o", wasm], check=True)
    executables = []
    for name, compiler in [("bootstrap", bootstrap), ("goose", build / "wtime-aot")]:
        exe = tmp / name
        subprocess.run([compiler, wasm, "--backend", "x64", "-o", exe], check=True)
        executables.append(exe)
    cases = 0
    for size in (0, 4095, 4096, 4097, 131073):
        content = (bytes(range(256)) * (size // 256 + 1))[:size]
        (root / "input").write_bytes(content)
        for limit in (None, 4096, 131073):
            flags = [] if limit is None else ["--allow-files", str(root), "--output-limit", str(limit)]
            expected = (content if limit and size <= limit else b"") + (
                listing if limit and len(listing) <= limit else b"")
            for exe in executables:
                out = subprocess.run([exe, *flags], cwd=root, capture_output=True, timeout=15, check=True)
                if out.stdout != expected or out.stderr:
                    raise AssertionError((exe.name, size, limit, len(out.stdout), len(expected), out.stderr))
            cases += 1
    print(f"Matched {cases} file and listing cases with memory growth, grants and byte limits")


def compare_writes(tmp, build, bootstrap, backend="x64", prefix=()):
    # Scriptw emits packed memory32 slices. A value live across both calls
    # detects a host that pops two slots for a one-argument import.
    for memory, params, offset, first, second in (
        ("1", "i64", "i32", "i64.const 0x300000010", "i64.const 0x200000013"),
        ("1", "i32 i64", "i32", "i32.const 16 i64.const 3", "i32.const 19 i64.const 2"),
        ("i64 1", "i64 i64", "i64", "i64.const 16 i64.const 3", "i64.const 19 i64.const 2"),
    ):
        for result in ("", "i32", "i64"):
            status = f"(result {result})" if result else ""
            verify = f"{result}.eqz if else unreachable end" if result else ""
            wat, wasm = tmp / "slice.wat", tmp / "slice.wasm"
            wat.write_text(f"""(module
              (import "env" "gs_os_write_stdout" (func $out (param {params}) {status}))
              (import "env" "gs_os_write_stderr" (func $err (param {params}) {status}))
              (memory {memory})
              (data ({offset}.const 16) "abcde")
              (func (export "_start")
                i64.const 99
                {first} call $out {verify}
                {second} call $err {verify}
                i64.const 99 i64.ne if unreachable end))""")
            subprocess.run([build / "wtime-conformance", "encode", wat, "-o", wasm], check=True)
            exe = tmp / "writer"
            for compiler in (bootstrap, build / "wtime-aot"):
                subprocess.run([compiler, wasm, "--backend", backend, "-o", exe], check=True)
                exe.chmod(0o700)
                r = subprocess.run([*prefix, exe], capture_output=True, timeout=15)
                if (r.returncode, r.stdout, r.stderr) != (0, b"abc", b"de"):
                    raise AssertionError((compiler, memory, params, result, r))
    print(f"Matched 9 {backend} packed and separate stdout/stderr cases")


def compare_paths(tmp: Path, build: Path, bootstrap: Path) -> None:
    root = tmp / "paths"
    root.mkdir()
    (root / "file").touch()
    (root / "link").symlink_to("file")
    cwd = os.fsencode(root)
    target = os.fsencode(root / "file")
    wat, wasm = tmp / "paths.wat", tmp / "paths.wasm"
    for memory, ptr, params, args in (
        ("1", "i32", "i64 i64", "i64.const 0x400000010 i64.const 0x100000002000"),
        ("i64 1", "i64", "i64 i64 i64 i64", "i64.const 16 i64.const 4 i64.const 8192 i64.const 4096"),
    ):
        wat.write_text(f"""(module
          (import "env" "getcwd" (func $cwd (param {ptr} i64) (result i64)))
          (import "env" "gs_os_realpath" (func $real (param {params}) (result i64)))
          (import "goose" "write" (func $write (param i64 i32)))
          (memory {memory})
          (data ({ptr}.const 16) "link")
          (func (export "_start") (local $n i64)
            {ptr}.const 128 i64.const 1 call $cwd i64.eqz if else unreachable end
            {ptr}.const 128 i64.const 4096 call $cwd i64.const 128 i64.eq
            if i64.const 128 i32.const {len(cwd) + 1} call $write end
            {args} call $real local.tee $n i64.const -1 i64.ne
            if i64.const 8192 local.get $n i32.wrap_i64 call $write end))""")
        subprocess.run([build / "wtime-conformance", "encode", wat, "-o", wasm], check=True)
        for compiler in (bootstrap, build / "wtime-aot"):
            exe = tmp / "paths-exe"
            subprocess.run([compiler, wasm, "--backend", "x64", "-o", exe], check=True)
            for flags, expected in (([], b""), (["--allow-files", str(root)], cwd + b"\0" + target)):
                out = subprocess.run([exe, *flags], cwd=root, capture_output=True, timeout=15, check=True)
                if out.stdout != expected or out.stderr:
                    raise AssertionError((compiler, memory, flags, expected, out.stdout, out.stderr))
    print("Matched x64 cwd and canonical paths for memory32 and memory64 with and without grants")


def compare_names(tmp: Path, build: Path, bootstrap: Path) -> None:
    """Resolve names with dots and slashes at each position in a word, with a grant of the root and of one directory."""
    root = tmp / "names"
    paths, expected = [], []
    for pad in range(1, 18):
        folder = root / ("d" * pad)
        for name in (".store/a.b", "..data", ".x", "file"):
            (folder / name).parent.mkdir(parents=True, exist_ok=True)
            (folder / name).write_text("")
        base = os.fsencode(folder)
        for good in (b"/.store/a.b", b"/.store", b"/..data", b"/.x", b"/file"):
            paths.append(base + good)
            expected.append(base + good)
        for equal in (b"//file", b"/./file", b"/.//file"):
            paths.append(base + equal)
            expected.append(base + b"/file")
        for bad in (b"/fil", b"/.y", b"/.store/../file", b"/.."):
            paths.append(base + bad)
            expected.append(b"-")
    # A zero byte stops the program.
    paths.append(base + b"/fi\0e")
    data = b"".join(len(path).to_bytes(4, "little") + path for path in paths) + bytes(4)
    wat, wasm = tmp / "names.wat", tmp / "names.wasm"
    text = "".join(f"\\{byte:02x}" for byte in data)
    wat.write_text(f"""(module
      (import "env" "gs_os_realpath" (func $real (param i64 i64 i64 i64) (result i64)))
      (import "goose" "write" (func $write (param i64 i32)))
      (memory i64 8)
      (data (i64.const 0) "-\\0a")
      (data (i64.const 8192) "{text}")
      (func (export "_start") (local $at i64) (local $size i64) (local $n i64)
        i64.const 8192 local.set $at
        loop $next
          local.get $at i64.load32_u local.tee $size i64.eqz if return end
          local.get $at i64.const 4 i64.add local.get $size i64.const 2 i64.const 4096 call $real local.tee $n
          i64.const 0 i64.gt_s
          if
            local.get $n i64.const 2 i64.add i32.const 10 i32.store8
            i64.const 2 local.get $n i32.wrap_i64 i32.const 1 i32.add call $write
          else
            i64.const 0 i32.const 2 call $write
          end
          local.get $at i64.const 4 i64.add local.get $size i64.add local.set $at
          br $next
        end))""")
    subprocess.run([build / "wtime-conformance", "encode", wat, "-o", wasm], check=True)
    for compiler in (bootstrap, build / "wtime-aot"):
        exe = tmp / "names-exe"
        subprocess.run([compiler, wasm, "--backend", "x64", "-o", exe], check=True)
        for grant in ("/", str(root)):
            out = subprocess.run([exe, "--allow-files", grant], capture_output=True, timeout=15)
            for path, want, got in zip(paths, expected, out.stdout.split(b"\n"), strict=False):
                if want != got:
                    raise AssertionError((compiler, grant, path, want, got))
            if out.returncode != 1 or out.stdout.count(b"\n") != len(expected) or out.stderr != b"Host: host failure\n":
                raise AssertionError((compiler, grant, out.returncode, len(out.stdout), out.stderr))
    print(f"Resolved {len(paths)} names with grants of the root and of one directory")


def compare_tools(tmp: Path, build: Path) -> None:
    """Run the compilers without their launchers, which grant the whole file system."""
    root = tmp / "tools"
    root.mkdir()
    wat, wasm = root / "tool.wat", root / "tool.wasm"
    wat.write_text('(module (func (export "_start")))')
    subprocess.run([build / "wtime-conformance", "encode", wat, "-o", wasm], check=True)
    cases = [("wtime-aot", [wasm, "--backend", backend, "-o"]) for backend in ("x64", "aarch64")]
    cases.append(("wtime-run", ["compile", wasm, "-o"]))
    for tool, command in cases:
        expected, actual = root / "expected", root / "actual"
        subprocess.run([build / tool, *command, expected], check=True)
        result = subprocess.run([build / f"{tool}.host.elf", "--allow-files", root, "--", *command, actual],
                                capture_output=True, timeout=60)
        if result.returncode or actual.read_bytes() != expected.read_bytes():
            raise AssertionError((tool, command, result))
        actual.unlink()
    print(f"Matched {len(cases)} compilations with access to one directory only")


def check_optimized_callback(tmp: Path, build: Path) -> None:
    # With --optimize, R14 points to the fields that a program reads most, here
    # near 512. goose.reserve needs that too when an import calls it.
    wat, wasm, exe = tmp / "callback.wat", tmp / "callback.wasm", tmp / "callback"
    fields = " ".join(f"i64.const 0 i64.load offset={512 + i % 16 * 8} i64.add" for i in range(80))
    wat.write_text(f"""(module
      (import "env" "gs_os_read_file" (func $read (param i64 i64 i64) (result i64)))
      (import "goose" "write" (func $write (param i64 i32)))
      (memory (export "memory") i64 2 2)
      (data (i64.const 16) "input")
      (func $sum (result i64) i64.const 0 {fields})
      (func (export "goose.reserve") (param i64 i64) (result i64)
        i64.const 0 local.get 1 i64.store offset=520
        i64.const 65536 call $sum i64.const 5 i64.div_u local.get 1 i64.sub i64.add)
      (func (export "_start")
        i64.const 16 i64.const 5 i64.const 0 call $read drop
        i64.const 65536 i64.const 0 i64.load32_u offset=520 i32.wrap_i64 call $write))""")
    subprocess.run([build / "wtime-conformance", "encode", wat, "-o", wasm], check=True)
    subprocess.run([build / "wtime-aot", wasm, "--backend", "x64", "--optimize", "--whole-program",
                    "--unsafe-no-memory-checks", "-o", exe], check=True)
    (tmp / "input").write_bytes(b"from a callback")
    out = subprocess.run([exe, "--allow-files", str(tmp)], cwd=tmp, capture_output=True, timeout=15)
    if (out.returncode, out.stdout, out.stderr) != (0, b"from a callback", b""):
        raise AssertionError(out)
    print("goose.reserve runs with --optimize when an import calls it")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bootstrap", type=Path, required=True, help="bootstrap wtime-aot binary")
    parser.add_argument("--build", type=Path, default=Path("build"))
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        compare(Path(tmp).resolve(), args.build, args.bootstrap)
        compare_paths(Path(tmp).resolve(), args.build, args.bootstrap)
        compare_names(Path(tmp).resolve(), args.build, args.bootstrap)
        compare_writes(Path(tmp).resolve(), args.build, args.bootstrap)
        compare_tools(Path(tmp).resolve(), args.build)
        check_optimized_callback(Path(tmp).resolve(), args.build)


if __name__ == "__main__":
    main()
