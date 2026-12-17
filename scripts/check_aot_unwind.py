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


MULTI = """(module
  (func $sum (param i32) (result i32 i32)
    local.get 0 if (result i32 i32)
      local.get 0 i32.const 1 i32.sub call $sum drop
      local.get 0 i32.add i32.const 42
    else i32.const 0 i32.const 42 end)
  (func (export "_start")
    i32.const 10 call $sum i32.const 42 i32.ne if unreachable end
    i32.const 55 i32.ne if unreachable end))"""


def trace(tmp, pc, qemu, skip=4):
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
        for cmd in (f"break *{pc:#x}", f"ignore 1 {skip}", "continue" if qemu else "run",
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


def instructions(tmp, first, end):
    cmd = ["gdb", "-nx", "--batch", "-iex", "set debuginfod enabled off",
           "-ex", f"disassemble {first:#x},{end:#x}", "./guest"]
    result = subprocess.check_output(cmd, cwd=tmp, text=True, timeout=30)
    return [(int(a, 16), op) for a, op in re.findall(r"^\s*(0x\w+):\s+(\w+)", result, re.M)]


def check(tmp, compiler, backend, qemu, *, goose=False, variant="scalar"):
    guest = tmp / "guest"
    subprocess.run([compiler, tmp / "guest.wasm", "--backend", backend, "--debug-info", "-o", guest],
                   check=True, timeout=30)
    guest.chmod(0o755)
    info = subprocess.check_output(["readelf", "-W", "-wf", "-wL", guest],
                                   env=dict(os.environ, LC_ALL="C"), text=True)
    ranges = [(int(a, 16), int(b, 16)) for a, b in re.findall(r"FDE cie=\w+ pc=(\w+)\.\.(\w+)", info)]
    rows = [(int(line), int(at, 16)) for line, at in re.findall(r"^module\.wasm\s+(\d+)\s+(0x\w+)", info, re.M)]
    lines = sorted({line for line, _ in rows})
    # the previous compiler may give an ARM64 epilogue a separate frame description.
    assert len(lines) == 2 and len(ranges) >= 2, (compiler, ranges, rows)
    sites = sorted({pc for line, pc in rows if line == lines[0]})
    assert len(sites) >= 2, rows
    def verify(pc, skip):
        frames = trace(tmp, pc, qemu, skip)
        assert len(frames) == 6 and frames[0] == pc, (compiler, backend, pc, frames)
        for frame, at in enumerate(frames):
            owners = [start for start, end in ranges if start <= at < end]
            expected_line = lines[int(frame == 5)]
            assert len(owners) == 1 and (expected_line, owners[0]) in rows, (compiler, frame, at, frames, ranges, rows)

    for pc in sites[:2]:
        verify(pc, 4)
    if goose:
        # All eleven invocations share one normal exit. Skip the six
        # deepest returns to reach five remaining calls and _start.
        ops = instructions(tmp, sites[0], min(pc for line, pc in rows if line == lines[1]))
        assert ops[-1][1] == "ret", ops[-6:]
        if backend == "x64":
            cut = next((i for i, (_, op) in enumerate(ops) if op == "leave"), len(ops)-10)
            tail = ops[cut-1:]
        else:
            tail = ops[-(5 if variant == "split" else 4):]
        for pc, _ in tail:
            verify(pc, 6)
        print(f"{compiler} {backend} {variant} checked {len(tail)} return instructions")
    elif variant == "scalar":
        # Reference code can have distinct base, recursive and trap exits.
        # Report its first normal return independently from the entry gate.
        ops = instructions(tmp, sites[0], min(pc for line, pc in rows if line == lines[1]))
        pc = next(pc for pc, op in ops if op == "ret")
        frames = trace(tmp, pc, qemu, 5 if backend == "aarch64" else 6)
        print(f"Reference {backend} first return at {pc:#x}, frames {list(map(hex, frames))}")
    print(f"{compiler} {backend} unwound five recursive frames and _start at entry and after the prologue")
    return lines


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bootstrap", type=Path, required=True)
    parser.add_argument("--aot", type=Path, default=Path("build/wtime-aot"))
    parser.add_argument("--qemu", type=Path, help="also check ARM64 with qemu-aarch64 and multiarch GDB")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as work:
        tmp = Path(work)
        source = tmp / "guest.wat"
        targets = [("aarch64" if platform.machine() == "aarch64" else "x64", None)]
        if args.qemu:
            targets.append(("aarch64", args.qemu.resolve()))
        for backend, qemu in targets:
            variants = {"scalar": MODULE, "multi": MULTI}
            if backend == "aarch64":
                variants["split"] = MODULE.replace("    local.get 0 if", "    (local " + "i64 "*520 + ") local.get 0 if")
            for variant, wat in variants.items():
                source.write_text(wat)
                subprocess.run(["wat2wasm", source], cwd=tmp, check=True)
                reference = check(tmp, args.bootstrap, backend, qemu, variant=variant)
                assert check(tmp, args.aot, backend, qemu, goose=True, variant=variant) == reference


if __name__ == "__main__":
    main()
