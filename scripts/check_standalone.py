"""Replay locked scalar and control-flow invocations in standalone x64 executables."""
import argparse
from collections import Counter
import hashlib
from io import BytesIO
import json
from pathlib import Path
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
SUITES = (
    "i32", "i64", "conversions", "f32", "f64", "f32_cmp", "f64_cmp",
    "f32_bitwise", "f64_bitwise", "float_misc", "float_exprs", "float_literals",
    "float_memory", "br", "br_if", "br_table", "block", "loop", "if", "call",
    "local_get", "local_set", "local_tee", "select",
)


def number(stream):
    value = 0
    for shift in range(0, 35, 7):
        byte, = stream.read(1)
        value |= (byte & 127) << shift
        if byte < 128:
            return value
    raise ValueError("invalid u32")


def leb(value, signed=False):
    if not signed and value < 0:
        raise ValueError(value)
    data = bytearray()
    while True:
        byte = value & 127
        value >>= 7
        if value == (-1 if signed and byte & 64 else 0):
            data.append(byte)
            return bytes(data)
        data.append(byte | 128)


def vector(data):
    return leb(len(data)) + data


def integer(bits, width):
    if bits >= 1 << (width - 1):
        bits -= 1 << width
    return (b"\x41" if width == 32 else b"\x42") + leb(bits, signed=True)


def constant(arg):
    kind = arg["type"]
    if kind == "funcref" and arg["value"] == "null":
        return b"\xd0\x70"
    bits = int(arg["value"])
    if kind == "externref":
        # These cases only compare identity. Give each non-null token a
        # distinct i31 payload and convert it to extern inside the guest.
        assert 0 <= bits < 1 << 31
        return integer(bits, 32) + b"\xfb\x1c\xfb\x1b"
    if kind == "f32":
        return b"\x43" + bits.to_bytes(4, "little")
    if kind == "f64":
        return b"\x44" + bits.to_bytes(8, "little")
    return integer(bits, {"i32": 32, "i64": 64}[kind])


def check_value(expected):
    # Reinterpret floating results before comparing, preserving both signs of zero.
    kind = expected["type"]
    if kind == "funcref":
        # These assertions use (ref.func) without an index, or (ref.null).
        return b"\xd1" + (b"\x45" if expected["value"] == "null" else b"") + b"\x04\x40\x00\x0b"
    if kind == "externref":
        # any.convert_extern, ref.cast (ref i31), i31.get_u
        return b"\xfb\x1a\xfb\x16\x6c\xfb\x1e" + check_value(dict(expected, type="i32"))
    width = int(kind[1:])
    code = {"i32": b"", "i64": b"", "f32": b"\xbc", "f64": b"\xbd"}[kind]
    value = expected["value"]
    if value in ("nan:arithmetic", "nan:canonical"):
        code += integer((1 << (width - 1)) - 1, width)
        code += b"\x71" if width == 32 else b"\x83"  # and
        code += integer(0x7fc00000 if width == 32 else 0x7ff8000000000000, width)
        if value == "nan:arithmetic":
            code += b"\x49" if width == 32 else b"\x54"  # lt_u
            return code + b"\x04\x40\x00\x0b"  # if unreachable end
    else:
        code += integer(int(value), width)
    code += b"\x47" if width == 32 else b"\x52"  # ne
    return code + b"\x04\x40\x00\x0b"


def executable(raw, commands):
    """Append a no-argument driver. Original function indices and bodies stay intact."""
    stream = BytesIO(raw)
    header = stream.read(8)
    sections = {}
    while tag := stream.read(1):
        data = stream.read(number(stream))
        if tag != b"\0":
            sections[tag[0]] = data
    if 2 in sections or 8 in sections:
        raise ValueError("standalone driver requires a module without imports or start")
    exports = {}
    names = BytesIO(sections[7])
    for _ in range(number(names)):
        name = names.read(number(names)).decode()
        kind = names.read(1)
        index = number(names)
        if kind == b"\0":
            exports[name] = index
    if "_start" in exports:
        raise ValueError("module already exports _start")
    body = bytearray(b"\0")  # no local declarations
    for cmd in commands:
        action = cmd["action"]
        if action["type"] != "invoke" or "module" in action:
            raise ValueError(action)
        for arg in action["args"]:
            body.extend(constant(arg))
        body.extend(b"\x10" + leb(exports[action["field"]]))
        for result in reversed(cmd["expected"]):
            body.extend(check_value(result) if cmd["type"] == "assert_return" else b"\x1a")
    body.append(11)

    def append(section, item):
        data = BytesIO(sections[section])
        count = number(data)
        sections[section] = leb(count + 1) + data.read() + item
        return count

    signature = append(1, b"\x60\0\0")
    func = append(3, leb(signature))
    append(7, vector(b"_start") + b"\0" + leb(func))
    append(10, vector(body))
    return header + b"".join(bytes([key]) + vector(data) for key, data in sections.items())


def cases(commands, counts):
    module = None
    batch = []
    for cmd in commands:
        kind = cmd["type"]
        counts[kind] += 1
        if kind == "module":
            if batch:
                yield module, batch
            module = cmd["filename"]
            batch = []
        elif kind in ("assert_return", "action"):
            if any(arg["type"] == "externref" for arg in cmd["action"]["args"]):
                # Isolate these pure cases so the extra GC instructions do
                # not change the emitter used for the scalar batch.
                yield module, [cmd]
            else:
                batch.append(cmd)
        elif kind == "assert_trap":
            # A native trap terminates its executable. These scalar traps
            # have no dependency on writes by previous invocations.
            yield module, [cmd]
        elif kind not in ("assert_invalid", "assert_malformed", "assert_exhaustion"):
            raise ValueError(cmd)
    if batch:
        yield module, batch


def run_case(tmp, compilers, module, commands):
    wasm = tmp / "driver.wasm"
    wasm.write_bytes(executable((tmp / module).read_bytes(), commands))
    expected = (0, b"", b"")
    if commands[0]["type"] == "assert_trap":
        message = commands[0]["text"]
        if message == "undefined element":
            message = "table out of bounds"
        elif message == "invalid conversion to integer":
            message = "invalid integer conversion"
        expected = (1, b"", f"Trap: {message}\n".encode())
    for i, compiler in enumerate(compilers):
        binary = tmp / f"native-{i}"
        binary.unlink(missing_ok=True)
        subprocess.run([compiler, wasm, "--backend", "x64", "-o", binary], check=True, timeout=60)
        binary.chmod(0o700)
        proc = subprocess.run([binary], capture_output=True, timeout=10)
        actual = proc.returncode, proc.stdout, proc.stderr
        if actual != expected:
            raise AssertionError((module, commands[0]["line"], commands[-1]["line"], compiler, expected, actual))


def check_invalid(tmp, compilers, clis, cmd):
    if cmd["module_type"] != "binary":
        raise ValueError(cmd)
    wasm = tmp / cmd["filename"]
    binary = tmp / "invalid-output"
    expected = None
    for compiler in compilers:
        binary.unlink(missing_ok=True)
        proc = subprocess.run([compiler, wasm, "--backend", "x64", "-o", binary],
                              capture_output=True, timeout=30)
        if proc.returncode != 1 or proc.stdout or not proc.stderr or binary.exists():
            raise AssertionError((wasm.name, compiler, proc.returncode, proc.stdout, proc.stderr, binary.exists()))
        if expected is not None and proc.stderr != expected:
            raise AssertionError((wasm.name, cmd["line"], compiler, expected, proc.stderr))
        expected = proc.stderr
    expected = None
    for cli in clis:
        proc = subprocess.run([cli, "check", wasm], capture_output=True, timeout=30)
        if proc.returncode != 2 or proc.stdout or not proc.stderr:
            raise AssertionError((wasm.name, cli, proc.returncode, proc.stdout, proc.stderr))
        if expected is not None and proc.stderr != expected:
            raise AssertionError((wasm.name, cmd["line"], cli, expected, proc.stderr))
        expected = proc.stderr


def check_guard_calls(tmp, compilers):
    """Run repeated guarded calls on both sides of a mutable global change."""
    wat, wasm = tmp / "guards.wat", tmp / "guards.wasm"
    # Same call signatures at distinct return sites. Keep a value live across
    # the returning helper and interleave a void helper with a visible effect.
    calls = "".join(f"""
        local.get 0 i64.const {i} i64.add
        local.get 0 i64.const {i % 3} call $add i64.add local.set 0
        local.get 0 i64.const {i % 5} call $record
    """ for i in range(32))
    wat.write_text(f"""(module
      (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
      (memory (export "memory") 1)
      (global $enabled (mut i32) (i32.const 0))
      (global $sum (mut i64) (i64.const 0))
      (func $add (param i64 i64) (result i64) (local i32)
        block loop global.get $enabled local.set 2 loop
          local.get 2 i32.eqz br_if 2
          local.get 0 local.get 1 i64.add return
        end end end local.get 0)
      (func $record (param i64 i64) (local i32)
        block loop global.get $enabled local.set 2 loop
          local.get 2 i32.eqz br_if 2
          global.get $sum local.get 0 local.get 1 i64.xor i64.add global.set $sum
        end end end)
      (func $batch (param i64) (result i64) {calls} local.get 0)
      (func (export "_start")
        i64.const 7 call $batch
        i32.const 1 global.set $enabled
        call $batch global.get $sum i64.xor i32.wrap_i64 i32.const 127 i32.and call $exit))""")
    subprocess.run(["wat2wasm", wat, "-o", wasm], check=True)
    value, total = 7, 0
    for enabled in (False, True):
        for i in range(32):
            value = (2 * value + i + (i % 3 if enabled else 0)) % (1 << 64)
            if enabled:
                total += value ^ (i % 5)
    for i, compiler in enumerate(compilers):
        exe = tmp / f"guard-{i}"
        subprocess.run([compiler, wasm, "--backend", "x64", "-o", exe], check=True)
        status = subprocess.run([exe], timeout=10).returncode
        assert status == ((value ^ total) & 127), (compiler, status, value, total)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--aot", type=Path, default=ROOT / "build/wtime-aot")
    parser.add_argument("--oracle", type=Path, required=True)
    parser.add_argument("--cli", type=Path, default=ROOT / "build/wtime-cli")
    parser.add_argument("--oracle-cli", type=Path, required=True)
    parser.add_argument("--cache", type=Path, default=ROOT / ".cache")
    args = parser.parse_args()
    lock = json.loads((ROOT / "docs/architecture/corpus-lock.json").read_text())
    hashes = {f["path"]: f["sha256"] for f in lock["files"]}
    total = Counter()
    compilers = args.oracle, args.aot
    with tempfile.TemporaryDirectory() as directory:
        tmp = Path(directory)
        check_guard_calls(tmp, compilers)
        for suite in SUITES:
            name = f"spec/test/core/{suite}.wast"
            source = args.cache / name
            if hashlib.sha256(source.read_bytes()).hexdigest() != hashes[name]:
                raise SystemExit(f"unlocked spec file {source}")
            out = tmp / f"{suite}.json"
            subprocess.run(["wast2json", "--enable-all", source, "-o", out], check=True)
            counts = Counter()
            passed = 0
            commands = json.loads(out.read_text())["commands"]
            for cmd in commands:
                if cmd["type"] == "assert_invalid":
                    check_invalid(tmp, compilers, (args.oracle_cli, args.cli), cmd)
                elif cmd["type"] == "assert_malformed" and cmd["module_type"] != "text":
                    raise ValueError(cmd)
            for module, batch in cases(commands, counts):
                run_case(tmp, compilers, module, batch)
                passed += len(batch)
            assert passed == counts["action"] + counts["assert_return"] + counts["assert_trap"]
            print(f"{suite} matched {passed} invocations and {counts['assert_invalid']} rejections")
            total.update(counts)
    expected = dict(assert_return=14090, action=34, assert_trap=95, assert_invalid=664,
                    assert_malformed=140, assert_exhaustion=2)
    if any(total[key] != count for key, count in expected.items()):
        raise AssertionError((expected, total))
    print(f"Matched {total['assert_return']} returns, {total['action']} setup actions and "
          f"{total['assert_trap']} traps on both native compilers")
    print(f"Matched {total['assert_invalid']} invalid module diagnostics byte-for-byte in both check and AOT")
    print(f"Excluded {total['assert_malformed']} malformed text and {total['assert_exhaustion']} exhaustion assertions")


if __name__ == "__main__":
    main()
