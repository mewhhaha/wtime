#!/usr/bin/env python3
"""Check parallel body validation against the original Rust tests and CLI."""
import argparse
from pathlib import Path
import subprocess
import sys
import tempfile

import build
from test import build_linux_test

ROOT = Path(__file__).resolve().parents[1]


def leb(value):
    if value < 128:
        return bytes([value])
    return bytes([128 | (value & 127)]) + leb(value >> 7)


def field(payload):
    return leb(len(payload)) + payload


def module(bodies, *, truncated=False, tail=b""):
    count = len(bodies) + int(truncated)
    types = b"\x01\x04\x01\x60\x00\x00"
    functions = b"\x03" + field(leb(count) + bytes(count))
    exports = b"\x07" + field(b"\x01\x04last\0" + leb(count - 1))
    code = leb(count) + b"".join(field(body) for body in bodies)
    if truncated:
        code += b"\x7f"
    return b"\0asm\x01\0\0\0" + types + functions + exports + b"\x0a" + field(code) + tail


def cases():
    # Keep the active code above the 512 KiB threshold even when replacing
    # 32 function bodies. Distant errors can be in different worker batches.
    nop = b"\0" + b"\x01" * 1022 + b"\x0b"
    original = [nop] * 560
    yield "valid", module(original), 0
    for name, first, later in (
        ("type", b"\x6a", b"\x1a"), ("decode", b"\xff", b"\xfe"),
        ("mixed", b"\x6a", b"\xff"), ("order", b"\xff", b"\x6a"),
        ("reference", b"\xd0\x70\x1a", b"\x01"), ("data", b"\xfc\x09\x00", b"\x01"),
        ("index", b"\x20\x01", b"\x0c\x01"), ("stack", b"\x41\x00", b"\x00"),
        ("feature", b"\xd0\x70\x1a", b"\x01"), ("end", b"\x0b", b"\x01"),
    ):
        bodies = original.copy()
        bodies[1] = b"\0" + first + b"\x0b"
        bodies[400] = b"\0" + later + b"\x0b"
        yield name, module(bodies), 0 if name == "reference" else 2
        if name == "decode":
            yield "size", module(bodies, truncated=True), 2
    for total in (1_000_000, 1_000_001):
        bodies = original.copy()
        groups, remainder = divmod(total, 32)
        for i in range(32):
            bodies[2*i] = b"\x01" + leb(groups + (i < remainder)) + b"\x7f\x0b"
        yield f"locals-{total}", module(bodies), 0 if total == 1_000_000 else 5
    # A passive segment exists, but using data.drop requires a data count.
    bodies = original.copy()
    bodies[200] = b"\0\xfc\x09\x00\x0b"
    yield "data-count", module(bodies, tail=b"\x0b\x04\x01\x01\x01\x00"), 2


def compare(tmp, rust, goose):
    count = 0

    def check(args, status, data=None):
        nonlocal count

        def run(exe):
            p = subprocess.run([exe, *args], input=data, capture_output=True, timeout=120)
            return p.returncode, p.stdout, p.stderr

        expected, actual = run(rust), run(goose)
        if expected[0] != status or actual != expected:
            raise AssertionError(f"{args} expected status {status}, Rust {expected}, Goose {actual}")
        count += 1

    for label, blob, status in cases():
        path = tmp / f"{label}.wasm"
        path.write_bytes(blob)
        flags = ["--profile", "mvp"] if label == "feature" else []
        for cmd in ("check", "exports", "hints", "run"):
            check([*flags, cmd, path] + (["last"] if cmd == "run" else []), status)
        if label == "valid":
            # A worker reopening the file would read an already drained stream.
            check(["--profile", "stable-core", "exports", "/dev/stdin"], 0, blob)
            check(["--profile", "untrusted-worker", "check", path], 0)
    # The full decoder used to exhaust its instruction region well below
    # the module limit. The final end opcode counts as one instruction.
    path = tmp / "instructions.wasm"
    bodies = [b"\0" + b"\x01" * 9999 + b"\x0b"] * 1000
    path.write_bytes(module(bodies))
    check(["run", path, "last"], 0)
    bodies[-1] = bodies[-1][:-1] + b"\x01\x0b"
    path.write_bytes(module(bodies))
    check(["check", path], 5)
    check(["hints", path], 5)
    check(["hints", goose.parent / "wtime-run.host.wasm"], 0)
    print(f"Matched {count} large-module CLI comparisons")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("--build", type=Path, default=ROOT / "build")
    parser.add_argument("--goosew")
    parser.add_argument("--wtime-aot")
    args = parser.parse_args()
    root = args.reference.resolve()
    for package, name, count in (("wtime-types", "parallel::tests::", 1),
                                 ("wtime-validate", "parallel_bodies", 2)):
        p = subprocess.run(["cargo", "test", "--locked", "-p", package, "--lib", name],
                           cwd=root, stdout=subprocess.PIPE, text=True, check=True)
        print(p.stdout, end="")
        if f"{count} passed; 0 failed; 0 ignored;" not in p.stdout:
            raise AssertionError(f"unexpected number of Rust tests in {package}")
    with tempfile.TemporaryDirectory() as directory:
        tmp = Path(directory)
        goosew = build.find_goosew(args.goosew)
        bootstrap = build.find_prev_wtime_aot(args.wtime_aot)
        harness = build_linux_test(tmp, "parallel", goosew, bootstrap, parallel=True)
        subprocess.run([harness, "--"], check=True, timeout=30)
        # Run the recorded one- and four-thread Rust validator inputs
        # through a native host in addition to the portable bootstrap.
        frontend = build_linux_test(tmp, "frontend", goosew, bootstrap, parallel=True)
        subprocess.run([sys.executable, "-B", ROOT / "scripts/check_frontend.py",
                        "--harness", frontend], check=True)
        compare(tmp, root / "target/debug/wtime-cli", args.build / "wtime-cli")


if __name__ == "__main__":
    main()
