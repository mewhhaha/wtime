"""Stop a recursive native Wasm function in GDB and check the guest frames."""
import argparse
import os
from pathlib import Path
import platform
import re
import subprocess
import tempfile
import time


MODULE = """(module
  (func $sum (param i32) (result i32)
    local.get 0 if (result i32)
      local.get 0 i32.const 1 i32.sub call $sum local.get 0 i32.add
    else i32.const 0 end)
  (func (export "_start")
    i32.const 10 call $sum i32.const 55 i32.ne if unreachable end))"""


def trace(tmp, pc, qemu):
    sock = tmp / "guest.sock"
    sock.unlink(missing_ok=True)
    child = None
    try:
        gdb = ["gdb", "-nx", "--batch", "-iex", "set debuginfod enabled off", "./guest"]
        if qemu:
            # Use a private socket inside the working directory. Keeping this
            # path relative also works in a deeply nested build directory.
            child = subprocess.Popen([qemu, "-g", "./guest.sock", "./guest"], cwd=tmp)
            deadline = time.monotonic() + 10
            while not sock.is_socket():
                assert child.poll() is None and time.monotonic() < deadline
                time.sleep(0.01)
            gdb.extend(["-ex", "target remote ./guest.sock"])
        for cmd in (f"break *{pc:#x}", "ignore 1 4", "continue" if qemu else "run",
                    "bt 6", "disable 1", "continue"):
            gdb.extend(["-ex", cmd])
        result = subprocess.run(gdb, cwd=tmp, env=dict(os.environ, LC_ALL="C"), timeout=30,
                                text=True, capture_output=True)
        assert result.returncode == 0 and "exited normally" in result.stdout, result
        if child:
            assert child.wait(timeout=5) == 0
        return [int(x, 16) for x in re.findall(r"^#\d+\s+(0x\w+)", result.stdout, re.M)]
    finally:
        if child and child.poll() is None:
            child.kill()
            child.wait()


def check(tmp, compiler, backend, qemu):
    guest = tmp / "guest"
    subprocess.run([compiler, tmp / "guest.wasm", "--backend", backend, "--debug-info", "-o", guest],
                   check=True, timeout=30)
    guest.chmod(0o755)
    info = subprocess.check_output(["readelf", "-W", "-wf", "-wL", guest],
                                   env=dict(os.environ, LC_ALL="C"), text=True)
    ranges = [(int(a, 16), int(b, 16)) for a, b in re.findall(r"FDE cie=\w+ pc=(\w+)\.\.(\w+)", info)]
    rows = [(int(line), int(at, 16)) for line, at in re.findall(r"^module\.wasm\s+(\d+)\s+(0x\w+)", info, re.M)]
    lines = sorted({line for line, _ in rows})
    # Rust may give an ARM64 epilogue a separate frame description.
    assert len(lines) == 2 and len(ranges) >= 2, (compiler, ranges, rows)
    sites = sorted({pc for line, pc in rows if line == lines[0]})
    assert len(sites) >= 2, rows
    for pc in (sites[0], sites[1]):
        frames = trace(tmp, pc, qemu)
        assert len(frames) == 6 and frames[0] == pc, (compiler, backend, frames)
        for frame, at in enumerate(frames):
            owners = [start for start, end in ranges if start <= at < end]
            expected_line = lines[int(frame == 5)]
            assert len(owners) == 1 and (expected_line, owners[0]) in rows, (compiler, frame, at, ranges, rows)
    print(f"{compiler} {backend} unwound five recursive frames and _start at entry and after the prologue")
    return lines


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--oracle", type=Path, required=True)
    parser.add_argument("--aot", type=Path, default=Path("build/wtime-aot"))
    parser.add_argument("--qemu", type=Path, help="also check ARM64 with qemu-aarch64 and multiarch GDB")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as work:
        tmp = Path(work)
        source = tmp / "guest.wat"
        source.write_text(MODULE)
        subprocess.run(["wat2wasm", source], cwd=tmp, check=True)
        targets = [("aarch64" if platform.machine() == "aarch64" else "x64", None)]
        if args.qemu:
            targets.append(("aarch64", args.qemu.resolve()))
        for backend, qemu in targets:
            reference = check(tmp, args.oracle, backend, qemu)
            assert check(tmp, args.aot, backend, qemu) == reference


if __name__ == "__main__":
    main()
