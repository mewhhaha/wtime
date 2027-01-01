"""Check ARM64 memory64 overflow and invalidation of prior bounds checks."""
from pathlib import Path
import subprocess
import tempfile


def main():
    cases = {
        "end wraps": "i64.const -2 i64.load offset=4 drop",
        "width increases": "local.get 0 i32.load8_u drop local.get 0 i32.load drop",
        "local changes": "local.get 0 i32.load8_u drop i64.const 65536 local.set 0 local.get 0 i32.load8_u drop",
        "join": "block br 0 local.get 0 i32.load drop end local.get 0 i32.load drop",
    }
    with tempfile.TemporaryDirectory() as work:
        root = Path(work)
        for name, body in cases.items():
            (root / "trap.wat").write_text(f'''(module (memory i64 1)
                (func (export "_start") (local i64)
                  i64.const 65535 local.set 0 {body}))''')
            subprocess.run(["wat2wasm", "--enable-all", root / "trap.wat", "-o", root / "trap.wasm"], check=True)
            subprocess.run(["build/wtime-aot", root / "trap.wasm", "--backend", "aarch64", "-o", root / "trap"], check=True)
            result = subprocess.run(["qemu-aarch64", root / "trap"], capture_output=True, timeout=10)
            assert result.returncode == 1 and b"out of bounds" in result.stderr, (name, result)
        # A declared maximum can exceed 64 GiB, and the last page is usable.
        (root / "large.wat").write_text("""(module (memory i64 1 2097152)
          (func (export "_start") (result i32)
            i64.const 2097151 memory.grow drop
            i64.const 137438953464 i64.const 42 i64.store
            i64.const 137438953464 i32.load8_u))""")
        subprocess.run(["wat2wasm", "--enable-all", root / "large.wat", "-o", root / "large.wasm"], check=True)
        subprocess.run(["build/wtime-aot", root / "large.wasm", "--backend", "aarch64", "-o", root / "large"], check=True)
        assert subprocess.run(["qemu-aarch64", root / "large"], timeout=10).returncode == 42
        # Exceed the conditional branch range and the parallel compilation threshold.
        reads = "local.get 0 i32.load local.set 0 " * 95000
        helpers = " ".join(f"(func $f{i} (result i32) i32.const {i})" for i in range(16))
        calls = " ".join(f"call $f{i} drop" for i in range(16))
        (root / "long.wat").write_text(
            f'(module (memory 1) {helpers} (func (export "_start") (local i32) {calls} {reads}))')
        subprocess.run(["wat2wasm", root / "long.wat", "-o", root / "long.wasm"], check=True)
        for jobs in ("0", "1"):
            image = root / f"long-{jobs}"
            subprocess.run(["build/wtime-aot", root / "long.wasm", "--backend", "aarch64",
                            "--jobs", jobs, "-o", image], check=True)
            subprocess.run(["qemu-aarch64", image], check=True, timeout=10)
        assert (root / "long-0").read_bytes() == (root / "long-1").read_bytes()
        # Preserve pinned locals across transitive guest calls to host imports (X15 is zeroed by a64_host_return).
        (root / "host_pin.wat").write_text("""(module
          (import "wasi_snapshot_preview1" "fd_write" (func $fd_write (param i32 i32 i32 i32) (result i32)))
          (memory (export "memory") 1)
          (func $poke (result i32)
            i32.const 1 i32.const 0 i32.const 0 i32.const 64 call $fd_write)
          (func (export "_start") (result i32)
            (local $a i32) (local $b i32) (local $c i32) (local $d i32) (local $e i32) (local $f i32)
            i32.const 10 local.set $a i32.const 20 local.set $b i32.const 30 local.set $c
            i32.const 40 local.set $d i32.const 50 local.set $e i32.const 7 local.set $f
            (loop $lp
              local.get $a local.get $b i32.add local.set $a
              local.get $b local.get $c i32.add local.set $b
              local.get $c local.get $d i32.add local.set $c
              local.get $d local.get $e i32.add local.set $d
              local.get $e i32.const 1 i32.add local.set $e
              call $poke drop
              local.get $f i32.const 1 i32.sub local.tee $f br_if $lp)
            local.get $a local.get $b i32.xor local.get $c i32.xor local.get $d i32.xor local.get $e i32.xor
            i32.const 127 i32.and))""")
        subprocess.run(["wat2wasm", root / "host_pin.wat", "-o", root / "host_pin.wasm"], check=True)
        subprocess.run(["build/wtime-aot", root / "host_pin.wasm", "--backend", "aarch64", "-o", root / "host_pin"], check=True)
        hp = subprocess.run(["qemu-aarch64", root / "host_pin"], capture_output=True, timeout=10)
        a, b, c, d, e = 10, 20, 30, 40, 50
        for _ in range(7):
            a = (a + b) & 0xFFFFFFFF; b = (b + c) & 0xFFFFFFFF; c = (c + d) & 0xFFFFFFFF; d = (d + e) & 0xFFFFFFFF; e = (e + 1) & 0xFFFFFFFF
        assert hp.returncode == ((a ^ b ^ c ^ d ^ e) & 127), (hp.returncode, hp.stderr)
    print(f"ARM64 trapped on all {len(cases)} out-of-bounds accesses")


if __name__ == "__main__":
    main()
