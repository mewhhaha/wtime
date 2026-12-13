"""Replay small Preview 2 command binaries from the v0.15.0 TLS host capture."""
import argparse
import collections
import gzip
import hashlib
import json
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


def execute(tool, path):
    result = subprocess.run([tool, path], capture_output=True, timeout=15)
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
    args = parser.parse_args()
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
        matched = 0
        traces = []
        for i, (name, binary, expected) in enumerate(commands + extra):
            path = tmp / f"command-{i}.wasm"
            path.write_bytes(bytes.fromhex(binary))
            if args.oracle and execute(args.oracle, path) != expected:
                raise SystemExit(f"{i} {name} Rust reference changed")
            actual = execute(args.runner, path)
            if actual == expected:
                matched += 1
            elif interpreter_trace(name, expected, actual):
                traces.append(name)
            else:
                print(i, name, "expected", expected[0], "got", actual[0], bytes.fromhex(actual[1]), bytes.fromhex(actual[2]))
        print(f"Matched {matched}/18 Preview 2 command results byte-for-byte")
        if traces:
            print("Interpreter and native backtraces differ for " + ", ".join(traces))
        if matched + len(traces) != 18 or (args.strict_traces and traces):
            raise SystemExit(1)


if __name__ == "__main__":
    main()
