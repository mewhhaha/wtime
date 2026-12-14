"""Compare Store-wide budgets with native x64 wtime-run at the fuel boundary."""
import argparse
import gzip
import json
from pathlib import Path
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
GLOBAL = "(global (mut i32) (i32.const 0))"
# Minimum successful --fuel from Rust 2fe6f48. Verify both sides of each
# boundary again with --oracle, including initialization and the first call.
GC_GLOBALS = ('(type $node (struct (field i32))) (global $flag (export "flag") (mut i32) (i32.const 0)) '
              '(global $keep (mut (ref null $node)) (ref.null $node))')
GC_LOCAL = '(local $p (ref null $node)) (local.set $p (struct.new $node (i32.const 42))) '
CASES = {
    "deferred": (3, GC_GLOBALS, GC_LOCAL + '(if (global.get $flag) (then unreachable)) (global.set $keep (local.get $p))'),
    "both-paths": (4, GC_GLOBALS, GC_LOCAL + '(if (global.get $flag) (then (global.set $keep (local.get $p)))) '
                   '(global.set $keep (local.get $p))'),
    "empty": (2, "", ""),
    "const": (2, "", "i32.const 2 drop i32.const 3 drop"),
    "nop": (2, "", "nop nop nop"),
    "loop": (2, "", "loop end"),
    "if": (2, "", "i32.const 3 if nop end"),
    "glob": (5, GLOBAL, "i32.const 42 global.set 0 i32.const 2 global.set 0"),
    "dup": (5, GLOBAL, "i32.const 42 global.set 0 i32.const 42 global.set 0"),
    "branch": (2, GLOBAL, "global.get 0 if global.get 0 i32.const 1 i32.add global.set 0 end"),
    "call": (2, "(func $f)", "call $f call $f"),
    "values": (4, GLOBAL, "global.get 0 i32.const 1 i32.add global.set 0"),
    "mul": (3, GLOBAL, "i32.const 4 i32.const 2 i32.mul global.set 0"),
    "memory": (5, "(memory 1)", "i32.const 0 i32.const 0 i32.load i32.store"),
    "load": (3, "(memory 1)", "i32.const 0 i32.load drop"),
    "loop10": (12, "", "(local i32) i32.const 10 local.set 0 loop local.get 0 "
                       "i32.const 1 i32.sub local.tee 0 br_if 0 end"),
    "alloc": (6, "(global (mut i32) (i32.const 8192)) (func $a (param i32 i32 i32 i32) "
                 "(result i32) (local i32) global.get 0 local.get 2 i32.const 1 i32.sub i32.add "
                 "local.get 2 i32.const 1 i32.sub i32.const -1 i32.xor i32.and local.tee 4 "
                 "local.get 3 i32.add global.set 0 local.get 4)",
              "i32.const 0 i32.const 0 i32.const 2 i32.const 8 call $a drop"),
    "handle": (2, "(memory 1) (func $f (param i32 i32))",
               "(local i32 i32 i32 i32 i32 i32 i32 i32) local.get 0 i32.const 1000 call $f "
               "i32.const 1000 i32.load offset=4 local.set 2 i32.const 1000 i32.load offset=8 "
               "local.set 3 i32.const 100 local.set 6 i32.const 7 local.set 7 "
               "local.get 3 i32.const 2 i32.ge_u if nop end"),
    "looponce": (3, GLOBAL, "loop i32.const 1 global.set 0 end"),
    "looptwice": (5, GLOBAL, "loop i32.const 1 global.set 0 i32.const 2 global.set 0 end"),
    "loopzero": (2, "", "loop i32.const 0 br_if 0 end"),
    "loopfirst": (32, "(global (mut i32) (i32.const 10))",
                  "loop global.get 0 i32.const 1 i32.sub global.set 0 global.get 0 br_if 0 end"),
    "emptyfunc": (2, "(func $f (param i32 i32))", "i32.const 1 i32.const 2 call $f"),
    "tailfunc": (2, "(func $f)", "return_call $f"),
    "write": (3, GLOBAL + " (func $f (param i32) local.get 0 global.set 0)", "i32.const 1 call $f"),
    "loopbranch": (2, GLOBAL, "loop global.get 0 br_if 0 end"),
    "loopget": (17, GLOBAL, "loop global.get 0 i32.const 1 i32.add global.set 0 global.get 0 "
                            "i32.const 5 i32.lt_u br_if 0 end"),
    "emptyif": (2, GLOBAL, "loop global.get 0 if nop end end"),
    "loop2": (2, GLOBAL, "loop global.get 0 i32.const 3 i32.ge_u br_if 0 end"),
    "exported": (3, GLOBAL + ' (export "g" (global 0))', "loop global.get 0 br_if 0 end"),
    "writable": (3, GLOBAL + ' (func $foo i32.const 3 global.set 0) (export "foo" (func $foo))',
                 "loop global.get 0 br_if 0 end"),
    "loadlocal": (3, "(memory 1)", "(local i32) i32.const 0 i32.load local.set 0"),
    "loadcall": (2, "(memory 1) (func $f)", "call $f i32.const 0 i32.load drop"),
    "loadcalls": (2, "(memory 1) (func $f)", "call $f i32.const 0 i32.load drop i32.const 100 i32.load drop"),
    "load1": (3, "(memory 1)", "i32.const 4 i32.load drop"),
    "load2": (5, "(memory 1)", "i32.const 4 i32.load drop i32.const 8 i32.load drop"),
    "loadif": (2, "(memory 1)", "i32.const 4 i32.load if nop end"),
    "constif": (2, "(memory 1)", "(local i32 i32) i32.const 2 local.set 0 i32.const 3 local.set 1 local.get 0 if nop end"),
    "write2": (4, GLOBAL + " (func $f (param i32) global.get 0 local.get 0 i32.add global.set 0)", "i32.const 1 call $f"),
}


def encode(conf, tmp, prefix, body):
    source = tmp / "test.wat"
    wasm = tmp / "test.wasm"
    source.write_text(f'(module {prefix} (func (export "_start") {body}))')
    subprocess.run([conf, "encode", source, "-o", wasm], check=True)
    return wasm


def execute(runner, path, *flags, timeout=5):
    p = subprocess.run([runner, *flags, path], capture_output=True, timeout=timeout)
    return p.returncode, p.stdout, p.stderr


def succeeds(runner, path, fuel):
    result = execute(runner, path, "--fuel", str(fuel))
    if result == (0, b"", b""):
        return True
    assert result[:2] == (1, b"") and result[2].startswith(
        b"wtime-run: WASI Preview 1 execution failed: out of fuel\nwasm backtrace:\n"), result
    return False


def check_commands(runner, conf, tmp):
    loop = encode(conf, tmp, "", "loop br 0 end")
    for flag, error in (("--epoch-ms=80", b"execution interrupted"), ("--fuel=50", b"out of fuel")):
        code, stdout, stderr = execute(runner, loop, flag)
        assert (code, stdout) == (1, b"") and stderr.startswith(
            b"wtime-run: WASI Preview 1 execution failed: " + error + b"\nwasm backtrace:\n"), stderr
    assert execute(runner, loop, "--fuel=0") == (
        1, b"", b"wtime-run: failed to instantiate core module: out of fuel\n")
    for prefix, cond in (("", "i32.const 1"), ("(global (mut i32) (i32.const 1))", "global.get 0")):
        path = encode(conf, tmp, prefix, f"loop {cond} br_if 0 end")
        assert not succeeds(runner, path, 50)
    commands = ROOT / "tests/fixtures/conformance/component-commands.json.gz"
    data = json.loads(gzip.decompress(commands.read_bytes()))
    output = b"COMPONENT_WASI_P2_OK\n"
    guest = tmp / "command.wasm"
    guest.write_bytes(next(bytes.fromhex(r[1]) for r in data["commands"] if r[2][1] == output.hex()))
    for n in (0, 1):
        assert execute(runner, guest, f"--fuel={n}") == (
            1, b"", b"wtime-run: failed to instantiate component: out of fuel\n")
    code, stdout, stderr = execute(runner, guest, "--fuel=8")
    assert (code, stdout) == (1, b"") and stderr.startswith(
        b"wtime-run: WASI Preview 2 execution failed: out of fuel\nwasm backtrace:\n"), stderr
    assert execute(runner, guest, "--fuel=9") == (0, output, b"")
    flags = ("--env=RUNNER=wtime-run", f"--ro-dir={tmp}::/ro", "--fuel=100000", "--epoch-ms=5000")
    assert execute(runner, guest, *flags) == (0, output, b"")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--oracle", type=Path)
    parser.add_argument("--runner", type=Path, default=ROOT / "build/wtime-run")
    parser.add_argument("--encoder", type=Path, default=ROOT / "build/wtime-conformance")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        for runner in filter(None, (args.oracle, args.runner)):
            check_commands(runner, args.encoder, tmp)
        for name, (reference, prefix, body) in CASES.items():
            path = encode(args.encoder, tmp, prefix, body)
            for runner in filter(None, (args.oracle, args.runner)):
                assert not succeeds(runner, path, reference - 1), (name, runner)
                assert succeeds(runner, path, reference), (name, runner)
        print(f"Matched {len(CASES)} core fuel boundaries and 10 command cases")


if __name__ == "__main__":
    main()
