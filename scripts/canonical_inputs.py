"""Small components that forward one argument and result through canon lower and lift."""
from pathlib import Path
import subprocess


def leb(n):
    return bytes([n]) if n < 128 else bytes([128 | (n & 127)]) + leb(n >> 7)


def section(kind, data):
    return bytes([kind]) + leb(len(data)) + data


def aggregate_inputs(tmp: Path, encoder: Path) -> list[Path]:
    def module(wat):
        src, dst = tmp / "wrapper.wat", tmp / "wrapper.wasm"
        src.write_text(wat)
        subprocess.run([encoder, "encode", src, "-o", dst], check=True)
        return section(1, dst.read_bytes())

    memory = module("""(module
      (memory (export "m") 1)
      (func (export "r") (param i32 i32 i32 i32) (result i32) i32.const 4096))""")
    cases = [("one-tuple", b"\x6f\x01\x75", "f64", 1),
             ("one-record", b"\x72\x01\x01x\x77", "i64", 1)]
    for count in (5, 32, 64, 65, 512, 513):
        labels = [f"f{i}".encode() for i in range(count)]
        ty = b"\x6e" + leb(count) + b"".join(leb(len(s)) + s for s in labels)
        cases.append((f"flags-{count}", ty, "i32", (count+31)//32))

    cases.extend([("error", b"\x64", "i32", 1),
             ("error-tuple", b"\x6f\x01\x64", "i32", 1),
             ("error-pair", b"\x6f\x02\x64\x64", "i32", 2)])
    cases.extend([("future", b"\x65\x01\x79", "i32", 1),
                  ("stream", b"\x66\x01\x79", "i32", 1)])
    paths = []
    for name, ty, kind, words in cases:
        # Arguments spill past 16 slots. A multi-word result uses a
        # pointer argument on lower and a pointer result on lift.
        n = words if words <= 16 else 1
        params = " ".join([kind]*n)
        args = " ".join(f"local.get {i}" for i in range(n))
        ret = "(param i32)" if words > 1 else f"(result {kind})"
        ptr = "i32.const 16" if words > 1 else ""
        wrapper = module(f"""(module
          (import "e" "f" (func $f (param {params}) {ret}))
          (func (export "run") (param {params}) (result {kind})
            {args} {ptr} call $f {ptr}))""")
        opts = b"\x02\x03\x00\x04\x00"  # memory 0 and realloc 0
        component = (
            b"\0asm\x0d\0\x01\0"
            + section(7, b"\x02" + ty + b"\x40\x01\x01x\x00\x00\x00")
            + section(10, b"\x01\x00\x04echo\x01\x01")
            + memory
            + section(2, b"\x01\x00\x00\x00")
            + section(6, b"\x02\x00\x02\x01\x00\x01m\x00\x00\x01\x00\x01r")
            + section(8, b"\x01\x01\x00\x00" + opts)
            + section(2, b"\x01\x01\x01\x01f\x00\x01")
            + wrapper
            + section(2, b"\x01\x00\x01\x01\x01e\x12\x01")
            + section(6, b"\x01\x00\x00\x01\x02\x03run")
            + section(8, b"\x01\x00\x00\x02" + opts + b"\x01")
            + section(11, b"\x01\x00\x03run\x01\x01\x00")
        )
        path = tmp / (name + ".wasm")
        path.write_bytes(component)
        paths.append(path)
    return paths
