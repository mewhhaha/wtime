"""Compare the two Linux ARM64 Preview 1 hosts on independently compiled raw guests."""
import argparse
from pathlib import Path
import subprocess
import tempfile

from check_store_targets import FLAGS, INPUTS


# Write into the newly committed page. The first call passes a guest
# buffer to the host and the second consumes a host result in the guest.
GROW = """(module
  (import "wasi_snapshot_preview1" "fd_write" (func $write (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
  (memory (export "memory") 1 2)
  (func (export "_start")
    (if (i32.ne (memory.grow (i32.const 1)) (i32.const 1)) (then unreachable))
    (if (i32.ne (memory.grow (i32.const 1)) (i32.const -1)) (then unreachable))
    (i32.store (i32.const 0) (i32.const 65536))
    (i32.store (i32.const 4) (i32.const 4))
    (i32.store (i32.const 65536) (i32.const 0x0a6d7261))
    (if (call $write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 12)) (then unreachable))
    (call $exit (i32.load (i32.const 12)))))"""


SEGMENTS = """(module
  (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
  (type $t (func (result i32)))
  (memory (export "memory") 1)
  (table 1 4 funcref)
  (func $answer (type $t) i32.const 16 i32.load8_u)
  (elem $e func $answer)
  (data $d "*")
  (func (export "_start")
    i32.const 16 i32.const 0 i32.const 1 memory.init $d data.drop $d
    i32.const 0 i32.const 0 i32.const 1 table.init $e elem.drop $e
    i32.const 0 table.get 0 i32.const 3 table.grow 0 i32.const 1 i32.ne if unreachable end
    ref.null func i32.const 1 table.grow 0 i32.const -1 i32.ne if unreachable end
    i32.const 0 ref.null func i32.const 3 table.fill 0
    i32.const 3 call_indirect (type $t) call $exit))"""


TYPED = """(module
  (type $f (func (result i32)))
  (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
  (table 1 (ref null $f))
  (elem (table 0) (i32.const 0) (ref null $f) (ref.func $answer))
  (func $answer (type $f) i32.const 42)
  (func $read (result (ref null $f)) i32.const 0 table.get)
  (func (export "_start")
    call $read ref.as_non_null call_ref $f call $exit))"""

TAIL = """(module
  (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
  (type $next (func (param i32)))
  (table 1 funcref) (elem (i32.const 0) $step)
  (func $step (type $next)
    local.get 0 i32.eqz if i32.const 42 return_call $exit end
    local.get 0 i32.const 1 i32.sub i32.const 0 return_call_indirect (type $next))
  (func (export "_start") i32.const 50000 return_call $step))"""


ATOMIC = """(module
  (memory (export "memory") 1 1 shared)
  (func (export "_start")
    i32.const 0 i32.const 7 i32.atomic.store8
    i32.const 0 i64.const 263 i64.const 10 i64.atomic.rmw8.cmpxchg_u
    i64.const 7 i64.ne if unreachable end
    i32.const 0 i64.const 10 i64.const 1000000 memory.atomic.wait64
    i32.const 2 i32.ne if unreachable end
    i32.const 0 i32.const 7 i64.const -1 memory.atomic.wait32
    i32.const 1 i32.ne if unreachable end
    i32.const 0 i32.const -1 memory.atomic.notify if unreachable end
    i32.const 0 i32.atomic.load i32.const 10 i32.ne if unreachable end))"""


MOUNT = """(module
  (import "wasi_snapshot_preview1" "path_open"
    (func $open (param i32 i32 i32 i32 i32 i64 i64 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_filestat_get" (func $stat (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_read" (func $read (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_write" (func $write (param i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 1)
  (data (i32.const 16) "sample")
  (func (export "_start") (local $f i32)
    (if (call $open (i32.const 3) (i32.const 0) (i32.const 16) (i32.const 6)
        (i32.const 0) (i64.const 2097154) (i64.const 0) (i32.const 0) (i32.const 8)) (then unreachable))
    (local.set $f (i32.load (i32.const 8)))
    (if (call $stat (local.get $f) (i32.const 32)) (then unreachable))
    (if (i64.ne (i64.load (i32.const 56)) (i64.const 1)) (then unreachable))
    (if (i64.ne (i64.load (i32.const 64)) (i64.const 6)) (then unreachable))
    (i32.store (i32.const 0) (i32.const 128))
    (i32.store (i32.const 4) (i32.const 6))
    (if (call $read (local.get $f) (i32.const 0) (i32.const 1) (i32.const 4)) (then unreachable))
    (if (call $write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 12)) (then unreachable))))"""


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("host", type=Path)
    parser.add_argument("--qemu", type=Path)
    parser.add_argument("--sysroot", type=Path)
    args = parser.parse_args()
    rust = [args.reference.resolve()]
    goose = [args.host.resolve(), "--allow-files", "/", "--"]
    if args.qemu:
        rust = [args.qemu, "-L", args.sysroot, *rust]
        goose.insert(0, args.qemu)
    with tempfile.TemporaryDirectory() as td:
        help_text = subprocess.check_output(["wat2wasm", "--help"], text=True)
        tail_flags = ["--enable-tail-call"] if "--enable-tail-call" in help_text else []

        def check(name, flags, src, status, stdout=b"", diagnostic=None):
            if isinstance(src, str):
                wasm = Path(td) / f"{name}.wasm"
                subprocess.run(["wat2wasm", "--enable-threads", "--enable-function-references", *tail_flags, "-", "-o", wasm], input=src.encode(), check=True)
            else:
                wasm = src
            for host in (rust, goose):
                # Rust 6946bfe6 can miss the epoch at a tail transfer. Always
                # check Goose and report a reference timeout as a difference.
                try:
                    p = subprocess.run([*host, *flags, wasm], timeout=10 if name == "tail-epoch" else 45,
                                       capture_output=True)
                except subprocess.TimeoutExpired:
                    if name != "tail-epoch" or host != rust:
                        raise
                    print(f"{name} Rust host timed out, checking Goose independently")
                    continue
                actual = p.returncode, p.stdout, p.stderr
                assert (p.returncode, p.stdout) == (status, stdout), (name, host, actual)
                if diagnostic:
                    # Each compiler has its own instruction offsets.
                    assert diagnostic in p.stderr, (name, host, actual)
                else:
                    assert not p.stderr, (name, host, actual)
                print(f"{name} passed on {'Rust' if host == rust else 'Goose'} ARM64")

        (Path(td) / "sample").write_bytes(b"sample")
        check("read-only", ["--ro-dir", td], MOUNT, 0, b"sample")
        for name, flags in FLAGS.items():
            check(name, flags, INPUTS / "p1.wasm", 7, b"hello-cwasm-p1\n")
        check("fuel-limit", ["--fuel", "13"], INPUTS / "p1.wasm", 1, diagnostic=b"out of fuel")
        check("atomic", [], ATOMIC, 0)
        check("tail", [], TAIL, 42)
        check("tail-fuel", ["--fuel", "1000"], TAIL, 1, diagnostic=b"out of fuel")
        check("tail-epoch", ["--epoch-ms", "100"],
              '(module (func $f (export "_start") return_call $f))', 1, diagnostic=b"interrupted")
        check("typed-table", [], TYPED, 42)
        check("segments", [], SEGMENTS, 42)
        check("segments-fuel", ["--fuel", "1000"], SEGMENTS, 42)
        check("grow", [], GROW, 4, b"arm\n")
        check("epoch-loop", ["--epoch-ms", "100"], '(module (func (export "_start") (loop br 0)))',
              1, diagnostic=b"interrupted")
        check("stack", [], '(module (func $f (export "_start") call $f))', 1, diagnostic=b"stack")
        check("bounds", [], '(module (memory 1) (func (export "_start") i32.const 65536 i32.load drop))',
              1, diagnostic=b"out of bounds")


if __name__ == "__main__":
    main()
