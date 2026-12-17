"""Check ARM64 target names, cache grouping and execution against the previous compiler."""
import argparse
from pathlib import Path
import shlex
import subprocess
import tempfile

from check_x64_cpu import DRIVER, WAT, execute, run


# the previous compiler accepts syntactically valid CPU names but has a single ARM64 profile.
# Exercise that contract with generic, vendor, foreign and unknown names.
TARGETS = ("native", "generic", "cortex-a53", "cortex-a76", "neoverse-n1",
           "apple-m2", "x86-64-v4", "unknown-cpu")


def compare(tmp, compiler, wasm, driver, runners):
    for library in (False, True):
        base = ["--backend", "aarch64"] + (["--cdylib"] if library else [])
        expected = None
        for cpu in TARGETS:
            flags = [*base, "--target-cpu", cpu]
            out = tmp / (cpu + (".so" if library else ".elf"))
            run(compiler, wasm, *flags, "-o", out)
            cached = Path(run(compiler, "build", wasm, *flags, "--cache", tmp / "cache").strip())
            if expected is None:
                expected = (out.read_bytes(), cached, cached.stat().st_mtime_ns)
            assert (out.read_bytes(), cached, cached.stat().st_mtime_ns) == expected, (compiler, flags)
            out.chmod(0o755)
            if library:
                for runner in runners:
                    execute(runner, tmp / (cpu + ".elf"), out, driver, True)
    print(f"{compiler} matched {len(TARGETS)} ARM64 CPU names on standalone and library builds")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bootstrap", type=Path, required=True)
    parser.add_argument("--aot", type=Path, default=Path("build/wtime-aot"))
    parser.add_argument("--cc", default="cc")
    parser.add_argument("--qemu", help="qemu-aarch64 for cross compilation")
    args = parser.parse_args()
    runners = [[args.qemu, "-cpu", cpu] for cpu in ("cortex-a53", "max")] if args.qemu else [[]]
    with tempfile.TemporaryDirectory() as work:
        root = Path(work)
        source = root / "driver.c"
        source.write_text(DRIVER)
        driver = root / "driver"
        run(*shlex.split(args.cc), source, "-o", driver, "-ldl")
        wat = root / "bits.wat"
        wat.write_text(WAT)
        wasm = wat.with_suffix(".wasm")
        run("wat2wasm", wat, "-o", wasm)
        for label, compiler in (("previous", args.bootstrap), ("goose", args.aot)):
            tmp = root / label
            tmp.mkdir()
            compare(tmp, compiler, wasm, driver, runners)
        for bad in ("", "-bad", "cpu name", "bad/target"):
            for cached in (False, True):
                flags = ["--backend", "aarch64", "--target-cpu", bad]
                command = ["build", wasm, "--cache", root / "bad"] if cached else [wasm, "-o", root / "bad"]
                results = []
                for compiler in (args.bootstrap, args.aot):
                    proc = subprocess.run([compiler, *command, *flags], capture_output=True, timeout=30)
                    results.append((proc.returncode, proc.stdout, proc.stderr))
                assert results[0] == results[1] and results[0][0] != 0, (bad, results)
                assert not (root / "bad").exists()
        print("Matched eight invalid ARM64 CPU diagnostics")


if __name__ == "__main__":
    main()
