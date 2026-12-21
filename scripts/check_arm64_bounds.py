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
    print(f"ARM64 trapped on all {len(cases)} out-of-bounds accesses")


if __name__ == "__main__":
    main()
