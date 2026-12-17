"""Run both original AArch64 artifact tests on Linux hardware or under qemu-user."""
import argparse
import os
from pathlib import Path
import platform
import re
import shlex
import subprocess
import tempfile

from check_store_targets import check_arm_pages
from aot_library import compare_rejection, extended_views, host_ro_inputs, library_probe, replay_host_ro, view_cases


def check_layout(compiler, tmp, qemu, selection):
    # Read a nonzero data byte so a broken ADRP on the compact layout
    # cannot accidentally pass by returning zero.
    source = tmp / "pages.wat"
    source.write_text("""(module
      (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
      (memory 1)
      (data (i32.const 123) "Q")
      (func (export "_start") (call $exit (i32.load8_u (i32.const 123)))))""")
    wasm = source.with_suffix(".wasm")
    subprocess.run(["wat2wasm", source, "-o", wasm], check=True)
    for mode in ("cdylib", "standalone"):
        if selection and selection != mode:
            continue
        flags = ["--cdylib"] if mode == "cdylib" else []
        image = tmp / f"pages-{mode}"
        for option in ([], ["--opt-size"], ["--debug-info"]):
            subprocess.run([compiler, wasm, "--backend", "aarch64", *flags, *option, "-o", image], check=True)
            code = check_arm_pages(image.read_bytes(), store=False)
            if option == ["--debug-info"]:
                frames = subprocess.check_output(["readelf", "-W", "-wF", image], text=True,
                                                 env=dict(os.environ, LC_ALL="C"))
                pcs = re.findall(r"FDE .*pc=([\da-f]+)\.\.([\da-f]+)", frames)
                assert pcs and all(any(lo <= int(a, 16) < int(b, 16) <= hi for lo, hi in code)
                                   for a, b in pcs), (code, pcs)
            if mode == "standalone":
                image.chmod(0o700)
                result = subprocess.run([*([qemu] if qemu else []), image], timeout=10)
                assert result.returncode == ord("Q"), (image, option, result)
        print(f"{mode} passed 4, 16 and 64 KiB layouts, compact output and debug addresses", flush=True)


def check_views(reference, tmp, env, compilers, qemu):
    rejected = view_cases(reference, tmp, arm=True, env=env)
    if len(rejected) != 18:
        raise RuntimeError("Unexpected original host view fixture count")
    for index, reason in rejected:
        compare_rejection(compilers, [tmp / f"bad-{index}.wasm", "--backend", "aarch64",
                          "--cdylib", "-o", tmp / "bad.so"], reason, 4)
    host_ro_inputs(reference, tmp, env)
    for compiler in compilers:
        extended_views(reference, tmp, compiler, 'aarch64', env=env, qemu=qemu)
        for case in ("ro", "rw", "worker"):
            for flags in ([], ["--spectre-mitigations"]):
                lib = tmp / f"{case}.so"
                subprocess.run([compiler, tmp / f"{case}.wasm", "--backend", "aarch64", "--cdylib",
                                *flags, "-o", lib], check=True, timeout=90)
                command = [tmp / case, lib, "aarch64"]
                if qemu:
                    command.insert(0, qemu)
                subprocess.run(command, env=env, check=True, timeout=60)
        for name in ("scan", "scan_join"):
            wasm = tmp / f"{name}.wasm"
            so = tmp / f"{name}.so"
            for flags in ([], ["--spectre-mitigations"]):
                subprocess.run([compiler, wasm, "--backend", "aarch64", "--cdylib", *flags, "-o", so],
                               check=True, timeout=90)
                replay_host_ro(tmp, wasm, so, qemu)
        print(f"{compiler} passed 18 admission, 6 view and worker checks and 4 scan transcripts on ARM64", flush=True)


def adapt(source, qemu):
    if source.count("#[test]") != 2:
        raise RuntimeError("Unexpected AArch64 test inventory")
    if not qemu:
        return source
    # Keep the original module builders, guest C caller and assertions.
    # Host rustc runs the harness. Only the five ARM executables need QEMU.
    guard, sep, body = source.partition("))]\n")
    if not sep or 'target_arch = "aarch64"' not in guard:
        raise RuntimeError("Unexpected architecture guard")
    for exe in ("drv_bin", "wasi_exe", "goose_exe", "trap_exe", "w3_exe"):
        call = f"Command::new(&{exe})"
        if body.count(call) != 1:
            raise RuntimeError(f"Unexpected execution count for {exe}")
        body = body.replace(call, f'Command::new(env!("WTIME_QEMU")).arg(&{exe})')
    return body


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("--aot", type=Path, default=Path("build/wtime-aot"))
    parser.add_argument("--oracle", type=Path, required=True)
    parser.add_argument("--qemu", help="qemu-aarch64 executable, set QEMU_LD_PREFIX for the C driver")
    parser.add_argument("--cc", help="compiler for the AArch64 C driver")
    parser.add_argument("--suite", choices=["standalone", "cdylib"], help="filter the two original tests")
    args = parser.parse_args()
    if platform.system() != "Linux" or (platform.machine() != "aarch64" and not args.qemu):
        parser.error("Linux AArch64 or --qemu is required")
    if args.qemu and not args.cc:
        parser.error("use --cc with an AArch64 cross compiler")
    original = args.reference / "tools/wtime-aot/tests/aarch64_native.rs"
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        source = tmp / original.name
        source.write_text(adapt(original.read_text(), args.qemu))
        env = dict(os.environ, WTIME_AOT_REQUIRE_NATIVE_TESTS="1", WTIME_QEMU=args.qemu or "")
        if args.cc:
            wrapper = tmp / "cc"
            wrapper.write_text("#!/bin/sh\nexec " + shlex.join(shlex.split(args.cc)) + ' "$@"\n')
            wrapper.chmod(0o755)
            env["PATH"] = f"{tmp}:{env['PATH']}"
        for label, compiler in (("Rust", args.oracle), ("Goose", args.aot)):
            print(label, "under QEMU" if args.qemu else "on AArch64", flush=True)
            check_layout(compiler.resolve(), tmp, args.qemu, args.suite)
            test = tmp / label
            subprocess.run(["rustc", "--edition=2024", "--test", source, "-o", test],
                           env={**env, "PATH": os.environ["PATH"], "CARGO_BIN_EXE_wtime-aot": str(compiler.resolve(strict=True))}, check=True)
            selection = [f"native_aarch64_{args.suite}_"] if args.suite else []
            expected = 1 if selection else 2
            result = subprocess.run([test, "--test-threads=1", *selection], env=env, timeout=180, stdout=subprocess.PIPE)
            print(result.stdout.decode(), flush=True)
            if result.returncode or f"{expected} passed; 0 failed; 0 ignored".encode() not in result.stdout:
                return 1
            if args.suite != "standalone":
                library_probe(tmp, env, compiler.resolve(), args.qemu)
        if args.suite != "standalone":
            check_views(args.reference, tmp, env, [args.oracle.resolve(), args.aot.resolve()], args.qemu)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
