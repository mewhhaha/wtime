"""Replay small Preview 2 command binaries from the v0.15.0 TLS host capture."""
import argparse
import collections
import gzip
import hashlib
import json
import re
from pathlib import Path
import subprocess
import tempfile

from check_component import REVISION, ROOT, capture, read_records

FIXTURE = ROOT / "tests/fixtures/conformance/component-commands.json.gz"
# The original Rust regression test launches its subprocess with stdin
# open and empty. Its component is recorded under the subprocess name "main".
STDIN_SHA = "4d2156f7455a0546bb8a07d7453e77bacb758caa9e6514d229b213db99a13c50"
EXPECTED = {
    "cli_wtime_run_plug_compose_and_compile_end_to_end": 1,
    "main": 4,
    "native_wasi_p2_command_stdout_and_exit_modes": 4,
    "semver_interface_resolution_and_strict_rejection": 2,
}


def execute(tool, path, *flags):
    result = subprocess.run([tool, *flags, path], capture_output=True, timeout=15)
    return [result.returncode, result.stdout.hex(), result.stderr.hex()]


def variations(commands):
    """Exercise additional result, stream and error paths in the same guests."""
    for test, data, expected in commands:
        binary = bytes.fromhex(data)
        if test == "semver_interface_resolution_and_strict_rejection" and expected[0] == 0:
            yield "invalid-result", binary.replace(b"A\0\x0b\x02\x04", b"A\x02\x0b\x02\x04")
            yield "incompatible-interface", binary.replace(b"0.2.12", b"0.1.12")
        if test == "native_wasi_p2_command_stdout_and_exit_modes" and len(binary) == 692:
            # Replace the exit call's trailing constant with unreachable
            # instructions. Explicit exit must unwind without reaching them.
            status = expected[0]
            before = bytes([0x10, 3, 0x41, status, 0x0b])
            yield f"exit-before-trap-{status}", binary.replace(before, b"\x10\x03\0\0\x0b")
        if bytes.fromhex(expected[1]) == b"COMPONENT_WASI_P2_OK\n":
            yield "stderr", binary.replace(b"stdout", b"stderr")
            yield "unaligned", binary.replace(b"A\x80\x10\x10\x01", b"A\x81\x10\x10\x01")
            yield "out-of-bounds", binary.replace(b"A\xc0\x00A", b"A\xc0\x7fA")


def interpreter_trace(name, expected, actual):
    if name not in ("unaligned", "out-of-bounds") or expected[:2] != actual[:2]:
        return False
    marker = b"\nwasm backtrace:\n"
    message, _, native = bytes.fromhex(expected[2]).partition(marker)
    other, _, guest = bytes.fromhex(actual[2]).partition(marker)
    return (message == other and b"func[4] \x60run\x60" in native
            and guest == b"  0: run (func 4, instance 1)\n")


def native_trace(runner, path, expected, actual):
    """Check the real return PC against a separately compiled copy of this guest."""
    if actual[:2] != expected[:2]:
        return False
    marker = b"\nwasm backtrace:\n"
    message, _, frame = bytes.fromhex(actual[2]).partition(marker)
    original, _, reference = bytes.fromhex(expected[2]).partition(marker)
    pattern = rb"    0: module\[2\]\+0x([1-9a-f][0-9a-f]*) - func\[4\] \x60run\x60\+0x\1\n\n"
    if message != original or not re.fullmatch(pattern, reference) or not re.fullmatch(pattern, frame):
        return False
    image = path.with_suffix(".cwasm")
    subprocess.run([runner, "compile", path, "-o", image], check=True, timeout=30)
    return execute(runner, image, "--allow-precompiled") == actual


def frame_cases():
    """Keep the original P2 command live across many unequal core instances."""
    header = b"\0asm\1\0\0\0"
    command = (ROOT / "tests/fixtures/precompiled/p2.wasm").read_bytes()

    def module(body):
        data = header + body
        assert len(data) < 128
        return bytes([1, len(data)]) + data

    def tables(n):
        return module(bytes([4, 1 + 3*n, n]) + b"\x70\0\1" * n)

    # Instantiate core module 3 repeatedly, then optionally instantiate
    # module 2. Unused declarations must not inflate unrelated frames.
    instance = b"\2\4\1\0"
    exported = module(b"\1\4\1\x60\0\0\3\2\1\0\7\5\1\1f\0\0\x0a\4\1\2\0\x0b")
    for name, large, small, count, used in (
        ("unused", 24, module(b""), 16, False),
        ("empty", 4, module(b""), 90, True),
        ("tables", 4, tables(1), 60, True),
        ("exports", 4, exported, 60, True),
    ):
        data = command + tables(large) + small + (instance + b"\3\0") * count
        yield name, data + (instance + b"\2\0" if used else b"")


def check_frames(tmp, runner, oracle):
    expected = [0, b"hello-cwasm-p2\n".hex(), ""]
    source = tmp / "frames.wasm"
    image = tmp / "frames.cwasm"
    for name, data in frame_cases():
        source.write_bytes(data)
        for tool in (oracle, runner):
            if not tool:
                continue
            image.unlink(missing_ok=True)
            subprocess.run([tool, "compile", source, "-o", image], check=True, timeout=30)
            for result in (execute(tool, source), execute(runner, image, "--allow-precompiled")):
                if result != expected:
                    raise SystemExit(f"{name} frames ({tool}): {result} != {expected}")
    print("Matched unused, empty, table-only and callable module frame cases")


def check_selection(tmp, runner, oracle):
    # Append a second module after the command. Its declaration can change
    # the compilation outcome before any output from the command is visible.
    source = ROOT / "tests/fixtures/precompiled/p2.wasm"
    path = tmp / "selection.wasm"
    image = tmp / "selection.cwasm"
    good = [0, b"hello-cwasm-p2\n".hex(), ""]

    def size(n):
        assert n < 16384
        return bytes([n]) if n < 128 else bytes([128 | (n & 127), n >> 7])

    def module(section, payload):
        raw = b"\0asm\x01\0\0\0" + bytes([section]) + size(len(payload)) + payload
        return b"\x01" + size(len(raw)) + raw

    # A valid, unused 65-argument type exceeds the Goose native signature
    # limit. Discard earlier images and run once unless a later error wins.
    wide = module(1, b"\x01\x60\x41" + b"\x7f" * 65 + b"\0")
    limit = module(5, b"\x41" + b"\0\0" * 65)
    over = module(5, b"\x42" + b"\0\0" * 66)
    error = (f"wtime-run: failed to compile \x60{path}\x60: wtime-aot x64 compile failed: "
             "x64: memory count (66) exceeds cap 65\n")
    failure = [1, "", error.encode().hex()]
    for extra, expected in ((limit, good), (wide, good), (wide + over, failure), (over, failure)):
        path.write_bytes(source.read_bytes() + extra)
        for tool in (runner, oracle):
            if tool:
                result = execute(tool, path)
                if result != expected:
                    raise SystemExit(f"{tool} selection: {result!r} != {expected!r}")
    compiled = subprocess.run([runner, "compile", path, "-o", image],
                              capture_output=True, timeout=30)
    if (compiled.returncode, compiled.stdout, compiled.stderr) != (1, b"", error.encode()) or image.exists():
        raise SystemExit(f"unexpected compile result {compiled!r}")
    print("Matched the 65-memory boundary, hard failure before output and wide signature command")


def check_pipe(runner, path):
    for state, expected in (("open", b"OK0\n"), ("closed", b"BAD\n"), ("filled", b"BAD\n")):
        # communicate() would close an empty pipe, changing the assertion.
        with subprocess.Popen([runner, path], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE) as guest:
            try:
                if state == "closed":
                    guest.stdin.close()
                if state == "filled":
                    guest.stdin.write(b"hello")
                    guest.stdin.flush()
                guest.wait(timeout=5)
                got = (guest.returncode, guest.stdout.read(), guest.stderr.read())
            finally:
                if guest.poll() is None:
                    guest.kill()
            if got != (0, expected, b""):
                raise SystemExit(f"{runner} stdin {state}: {got!r}")


def regenerate(tmp, records, oracle):
    # The Rust CLI subprocesses that read a composed command are recorded
    # as "main". Keep the suite and subprocess captures together.
    rows = read_records(records) if records else capture(tmp, host=True)
    commands = {}
    pipe = None
    for test, _, data, _, result in rows:
        binary = bytes.fromhex(data)
        if hashlib.sha256(binary).hexdigest() == STDIN_SHA and result.startswith("valid "):
            pipe = data
        if len(binary) < 1000 and b"wasi:cli/run@0.2" in binary and result.startswith("valid "):
            if test != "main" or binary not in commands:
                commands[binary] = test
    output = []
    for binary, test in sorted(commands.items()):
        path = tmp / "command.wasm"
        path.write_bytes(binary)
        reference = execute(oracle, path)
        if reference[0] not in (0, 1):
            raise ValueError(f"{test} unexpected reference result {reference}")
        output.append([test, binary.hex(), reference])
    extra = []
    for name, binary in variations(output):
        path.write_bytes(binary)
        extra.append([name, binary.hex(), execute(oracle, path)])
    return {"revision": REVISION, "commands": output, "variations": extra, "pipe": pipe}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--capture", action="store_true", help="Regenerate fixtures from the Rust TLS host tests")
    parser.add_argument("--records", type=Path, help="Reuse an instrumented capture during regeneration")
    parser.add_argument("--oracle", type=Path, help="Run the original Rust wtime-run on the same binaries")
    parser.add_argument("--runner", type=Path, default=ROOT / "build/wtime-run")
    parser.add_argument("--strict-traces", action="store_true", help="Require native backtrace formatting and offsets too")
    parser.add_argument("--native", action="store_true", help="Require native frames and check them against freshly compiled images")
    args = parser.parse_args()
    native = args.native or args.runner.with_suffix(".host.elf").is_file()
    if args.capture and not args.oracle:
        parser.error("--capture requires --oracle")
    if args.oracle:
        # The CLI has no host get-str function. That fourth component
        # reaches its invalid allocator only in the embedding tests.
        for case in ("bad-alloc", "bad-lift", "bad-post", "bad-lower"):
            path = ROOT / "tests/fixtures/component" / f"{case}.wasm"
            expected = execute(args.oracle, path)
            actual = execute(args.runner, path)
            if expected[0] == 0 or actual != expected:
                raise SystemExit(f"{case} expected {expected}, got {actual}")
        print("Matched 4/4 component instantiation errors byte-for-byte")
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        if args.capture:
            data = regenerate(tmp, args.records, args.oracle)
        else:
            data = json.loads(gzip.decompress(FIXTURE.read_bytes()))
        commands = data["commands"]
        if (data["revision"] != REVISION or collections.Counter(row[0] for row in commands) != EXPECTED
                or len({row[1] for row in commands}) != sum(EXPECTED.values())):
            raise SystemExit("unexpected Preview 2 fixture coverage")
        extra = data["variations"]
        if (len(extra) != 7 or len({row[1] for row in commands + extra}) != 18
                or [(r[0], bytes.fromhex(r[1])) for r in extra] != list(variations(commands))):
            raise SystemExit("unexpected Preview 2 variation coverage")
        pipe = tmp / "stdin.wasm"
        raw = bytes.fromhex(data["pipe"])
        if hashlib.sha256(raw).hexdigest() != STDIN_SHA:
            raise SystemExit("unexpected stdin regression fixture")
        pipe.write_bytes(raw)
        if args.oracle:
            check_pipe(args.oracle, pipe)
        check_pipe(args.runner, pipe)
        print("Matched 3/3 nonblocking Preview 2 stdin cases")
        if args.capture:
            FIXTURE.write_bytes(gzip.compress(json.dumps(data).encode(), mtime=0))
        if native:
            check_selection(tmp, args.runner, args.oracle)
            check_frames(tmp, args.runner, args.oracle)
        matched = 0
        traces = []
        for i, (name, binary, expected) in enumerate(commands + extra):
            path = tmp / f"command-{i}.wasm"
            path.write_bytes(bytes.fromhex(binary))
            if args.oracle and execute(args.oracle, path) != expected:
                raise SystemExit(f"{i} {name} Rust reference changed")
            actual = execute(args.runner, path)
            if native and name in ("unaligned", "out-of-bounds"):
                if not native_trace(args.runner, path, expected, actual):
                    raise SystemExit(f"{name} source and native image disagree: {actual!r}")
                if actual == expected:
                    matched += 1
                else:
                    traces.append(name)
            elif actual == expected:
                matched += 1
            elif not native and interpreter_trace(name, expected, actual):
                traces.append(name)
            else:
                print(i, name, "expected", expected[0], "got", actual[0], bytes.fromhex(actual[1]), bytes.fromhex(actual[2]))
        print(f"Matched {matched}/18 Preview 2 command results byte-for-byte")
        if traces:
            detail = ("Native return offsets differ between compilers for " if native else
                      "Interpreter and native backtraces differ for ")
            print(detail + ", ".join(traces))
        if matched + len(traces) != 18 or (args.strict_traces and traces):
            raise SystemExit(1)


if __name__ == "__main__":
    main()
