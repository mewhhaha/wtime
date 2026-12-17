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
    for stream in (False, True):
        kind = "stream" if stream else "future"
        for name, prefix, field, ptr, ret in [
            ("tuple", b"\x6f\x02\x79\x79", b"\0", 16, "i32.const 32 i32.load"),
            ("string", b"", b"\x73", 16, "i32.const 32 i32.load i32.load"),
            ("bytes", b"\x70\x7d", b"\0", 16, "i32.const 32 i32.load i32.load"),
            ("optional", b"\x6b\x73", b"\0", 12, "i32.const 36 i32.load i32.load"),
        ]:
            for delayed in (False, True):
                path = tmp / f"{kind}-{name}-{int(delayed)}.wasm"
                path.write_bytes(channel_input(module, memory, prefix, field, ptr, ret, delayed, stream))
                paths.append(path)
    return paths


def channel_input(module, memory, prefix, field, ptr, ret, delayed, stream):
    """Overwrite the source after write and require the reader to recover the original value."""
    count = "i32.const 1" if stream else ""
    param = "i32" if stream else ""
    status = "i32.const 16 i32.ne" if stream else ""
    read = f"local.get $r i32.const 32 {count} call $read"
    if delayed:
        before = f"""local.get $r call $set local.tee $s call $join
          {read} i32.const -1 i32.ne if unreachable end"""
        after = f"""local.get $s i32.const 48 call $poll i32.const {2 if stream else 4} i32.ne if unreachable end
          local.get $r i32.const 0 call $join local.get $s call $drop"""
    else:
        before = ""
        after = f"{read} {status} if unreachable end"
    wrapper = module(f"""(module
      (import "e" "m" (memory 1))
      (import "e" "n" (func $new (result i64)))
      (import "e" "w" (func $write (param i32 i32 {param}) (result i32)))
      (import "e" "r" (func $read (param i32 i32 {param}) (result i32)))
      (import "e" "a" (func $a (param i32)))
      (import "e" "b" (func $b (param i32)))
      (import "e" "s" (func $set (result i32)))
      (import "e" "j" (func $join (param i32 i32)))
      (import "e" "p" (func $poll (param i32 i32) (result i32)))
      (import "e" "d" (func $drop (param i32)))
      (func (export "run") (result i32) (local $r i32) (local $w i32) (local $ids i64) (local $s i32)
         call $new local.tee $ids i32.wrap_i64 local.set $r
         local.get $ids i64.const 32 i64.shr_u i32.wrap_i64 local.set $w
         {before}
         i32.const 12 i32.const 1 i32.store
         i32.const 16 i32.const 64 i32.store
         i32.const 20 i32.const 4 i32.store
         i32.const 64 i32.const 0x64636261 i32.store
         local.get $w i32.const {ptr} {count} call $write {status} if unreachable end
         i32.const 16 i32.const 99 i32.store
         i32.const 64 i32.const 0 i32.store
         {after}
         local.get $r call $a local.get $w call $b {ret}))""")
    k = int(bool(prefix))
    # Only the read has a realloc. A poll must use the saved read options.
    op = 14 if stream else 21
    ops = (bytes([op, k, op+2, k]) + b"\x01\x03\0"
           + bytes([op+1, k]) + b"\x02\x03\0\x04\0"
           + bytes([op+5, k, op+6, k]) + b"\x1f\x23\x21\x00\x00\x22")
    imports = b"\x01m\x02\0" + b"".join(bytes([1, name, 0, i]) for i, name in enumerate(b"nwrabsjpd", 1))
    return (
        b"\0asm\x0d\0\x01\0"
        + section(7, bytes([k+2]) + prefix + bytes([0x66 if stream else 0x65, 1]) + field + b"\x40\0\0\x79")
        + memory
        + section(2, b"\x01\0\0\0")
        + section(6, b"\x02\0\x02\x01\0\x01m\0\0\x01\0\x01r")
        + section(8, b"\x09" + ops)
        + section(2, b"\x01\x01\x0a" + imports)
        + wrapper
        + section(2, b"\x01\0\x01\x01\x01e\x12\x01")
        + section(6, b"\x01\0\0\x01\x02\x03run")
        + section(8, b"\x01\0\0\x0a\0" + bytes([k+1]))
        + section(11, b"\x01\0\x03run\x01\x00\0")
    )
