"""Check Store metadata and cross-compiled images against native Rust hosts."""
import argparse
from pathlib import Path
import platform
import struct
import subprocess
import tempfile

from check_precompiled import INPUTS, STORE_TARGETS, capture_images, check_images


X64 = tuple(target for target in STORE_TARGETS if target.startswith("x86_64-"))
FLAGS = {"default": [], "spectre": ["--spectre"], "fuel": ["--fuel", "14"], "epoch": ["--epoch-ms", "2000"]}


def check_arm_pages(data, *, store=True):
    # The Rust loader maps the three PT_LOAD ranges on separate host pages.
    # Check every supported granule even on the 4 KiB build machine.
    phoff, = struct.unpack_from("<Q", data, 32)
    width, count = struct.unpack_from("<HH", data, 54)
    loads = []
    for i in range(count):
        kind, flags, offset, address, _, length, size, align = struct.unpack_from("<IIQQQQQQ", data, phoff + width*i)
        if kind == 1:
            assert length <= size and offset + length <= len(data)
            if not store:
                assert align == 65536, (offset, address, align)
            loads.append((offset, address, size, flags))
    assert len(loads) == 3 if store else len(loads) >= 2
    for page in (4096, 16384, 65536):
        end = 0
        for offset, address, size, _ in loads:
            assert address % page == offset % page and address // page >= end, (page, loads)
            end = (address + size + page - 1) // page

    return [(v, v + n) for _, v, n, flags in loads if flags & 1]


def compile_images(compiler, folder, arm=False):
    folder.mkdir(exist_ok=True, parents=True)
    for target in STORE_TARGETS:
        for option in FLAGS:
            if arm and target in X64:
                continue
            dst = folder / f"{target}-{option}.cwasm"
            if not arm and target not in X64:
                dst = dst.with_suffix(".invalid")
            dst.unlink(missing_ok=True)
            result = subprocess.run([compiler, "--allow-files", "/", "--", INPUTS / "p1.wasm",
                                     dst, *([] if arm else ["--target"]), target, option], capture_output=True, timeout=30)
            if arm or target in X64:
                assert result.returncode == 0 and dst.is_file(), (target, option, result)
                if arm:
                    check_arm_pages(dst.read_bytes())
            else:
                assert result.returncode == 1 and not dst.exists(), (target, option, result)
                assert b"x64 Store compiler requires an x86_64 target" in result.stderr


def version(image):
    data = image.read_bytes()
    assert data.endswith(b"WTMS0003")
    start = int.from_bytes(data[-16:-8], "little")
    assert start + int.from_bytes(data[-20:-16], "little") == len(data) - 24
    return data[start:-24]  # engine version and source identity, excluding host ISA


def compare_versions(folder, reference, target):
    for option in FLAGS:
        assert version(folder / f"{target}-{option}.cwasm") == version(reference / f"p1-{option}.cwasm"), option
    print(f"{target} matched all four native engine versions and source identities")


def execute_images(runner, folder, target):
    # Only use images produced by the trusted companion job in this workflow.
    def invoke(*args):
        p = subprocess.run([runner, *args], capture_output=True, timeout=30)
        return p.returncode, p.stdout, p.stderr

    src = INPUTS / "p1.wasm"
    with tempfile.TemporaryDirectory() as td:
        for option, flags in FLAGS.items():
            reference = Path(td) / f"p1-{option}.cwasm"
            compile_flags = [] if option == "default" else [f"--{option}"]
            subprocess.run([runner, "compile", *compile_flags, src, "-o", reference], check=True, timeout=30)
            expected = invoke(*flags, src)
            assert expected == (7, b"hello-cwasm-p1\n", b""), expected
            assert invoke("--allow-precompiled", *flags, reference) == expected
            for other in STORE_TARGETS:
                image = folder / f"{other}-{option}.cwasm"
                actual = invoke("--allow-precompiled", *flags, image)
                if other != target:
                    assert actual[0] == 1 and not actual[1] and b"version mismatch" in actual[2], actual
                    continue
                assert actual == expected, (image, actual)
                if option == "fuel":
                    for artifact in (reference, image):
                        failure = invoke("--allow-precompiled", "--fuel", "13", artifact)
                        assert failure[0] == 1 and not failure[1] and b"out of fuel" in failure[2], failure
        compare_versions(folder, Path(td), target)
    print(f"{target} passed four native executions, fuel exhaustion and 16 foreign image rejections")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--capture", type=Path, help="directory containing the local Rust wtime-run")
    mode.add_argument("--reader", type=Path, help="local Goose metadata reader ELF")
    mode.add_argument("--compile", type=Path, help="Goose test_store_compile ELF on Linux x64")
    mode.add_argument("--arm-compiler", type=Path, help="Goose test_arm_store compiler on Linux x64")
    mode.add_argument("--execute", type=Path, help="native Rust wtime-run, trusted build outputs only")
    parser.add_argument("target", choices=STORE_TARGETS)
    parser.add_argument("folder", type=Path)
    args = parser.parse_args()
    if not args.reader:
        machine = platform.machine().lower()
        arch = {"amd64": "x86_64", "arm64": "aarch64"}.get(machine, machine)
        system = platform.system().lower()
        if system == "darwin":
            system = "macos"
        if args.target != f"{arch}-{system}":
            parser.error(f"producer is running on {arch}-{system}")
        if args.capture:
            capture_images(args.folder, args.capture.resolve())
        elif args.compile and args.target == "x86_64-linux":
            compile_images(args.compile.resolve(), args.folder)
        elif args.arm_compiler and args.target == "x86_64-linux":
            compile_images(args.arm_compiler.resolve(), args.folder, True)
        elif args.execute:
            execute_images(args.execute.resolve(), args.folder, args.target)
        else:
            parser.error("cross-compilation requires Linux x64")
    else:
        # A foreign artifact is data only. Never invoke a compiler or loader on it.
        with tempfile.TemporaryDirectory() as td:
            check_images(Path(td), args.folder, args.reader.resolve(), args.target)


if __name__ == "__main__":
    main()
