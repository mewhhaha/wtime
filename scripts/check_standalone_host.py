#!/usr/bin/env python3
"""Run standalone executables natively or under QEMU and check their host services and traps."""
import argparse
import os
from pathlib import Path
import subprocess
import sys
import tempfile

NAMES = [f"entry-{i:04d}" for i in range(600)] + ["a", "aa", ".hidden", "z" * 255]
EXPECTED = """arg first
arg --allow-files
arg two words
env allowed yes
visible
env hidden no
line yes
one line
stdin 300000 {sum}
write yes
append yes
one: 12 first
second
atomic yes
two: 6 atomic
replace yes
two: 8 replaced
rename yes
two no
three yes
mkdir yes
mkdir again yes
mkdir on file no
is dir yes
file is dir no
dir is file no
nested yes
full dir removed no
through link yes
dir/linked: 8 via link
chain: 12 first
second
up/leaf: 4 leaf
absolute: unreadable
escape: unreadable
write link no
append link no
write past file no
past/three: unreadable
absent/three: unreadable
slash: unreadable
escape write no
escape dir no
loop: unreadable
../secret: unreadable
missing: unreadable
unreadable exists yes
private: {private}
linked unreadable yes
escape exists no
missing exists no
link is dir yes
grant is dir yes
big write yes
big read yes
list yes
listed {listed}
list root yes
{root}
delete yes
rmdir yes
sleep yes
wall yes
random yes
spread yes
"""
OOB = b"out of bounds memory access\n"
# Bodies of _start with the exit status and the diagnostic they must produce.
TRAPS = {
    "memory32 end": ("(memory 1)", "i32.const 65533 i32.load drop", 1, OOB),
    "memory32 far": ("(memory 1)", "i32.const -1 i32.load8_u offset=0xffffffff drop", 1, OOB),
    "memory32 store": ("(memory 1)", "i32.const 0x7fffffff i32.const 1 i32.store", 1, OOB),
    "memory64 end": ("(memory i64 1)", "i64.const 65536 i32.load8_u drop", 1, b"Trap: out of bounds\n"),
    "memory64 wrap": ("(memory i64 1)", "i64.const -4 i64.load offset=8 drop", 1, b"Trap: out of bounds\n"),
    "after growth": ("(memory 1)", "i32.const 1 memory.grow drop i32.const 131068 i32.load drop "
                     "i32.const 131072 i32.load8_u drop", 1, OOB),
    "divide": ("", "i32.const 1 i32.const 0 i32.div_s drop", 1, b"Trap: integer divide by zero\n"),
    "overflow": ("", "i64.const 0x8000000000000000 i64.const -1 i64.div_s drop", 1, b"Trap: integer overflow\n"),
    "unreachable": ("", "unreachable", 1, b"Trap: unreachable\n"),
    "recursion": ("(func $f (param i64) (result i64) local.get 0 i64.const 1 i64.add call $f i64.const 3 i64.mul)",
                  "i64.const 0 call $f drop", 1, b"ResourceLimit: call depth exhausted\n"),
    "growth": ("(memory 1 40)", "(block (loop i32.const 3 memory.grow i32.const -1 i32.eq br_if 1 "
               "memory.size i32.const 65536 i32.mul i32.const 4 i32.sub i32.const 9 i32.store br 0)) "
               "memory.size i32.const 40 i32.ne if unreachable end", 0, b""),
}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--aot", type=Path, required=True)
    parser.add_argument("--encoder", type=Path, required=True, help="wtime-conformance")
    parser.add_argument("--program", type=Path, required=True, help="Wasm built from standalone_host.goose")
    parser.add_argument("--compiler", type=Path, help="wtime-aot.wasm, to compile and run the compiler itself")
    parser.add_argument("--backend", default="aarch64-macos")
    parser.add_argument("--qemu")
    parser.add_argument("--host", type=Path, help="Wasm built from macos_host.goose")
    args = parser.parse_args()
    prefix = [args.qemu] if args.qemu else []
    aot, encoder = args.aot.resolve(), args.encoder.resolve()

    def compile_wasm(wasm, exe, *flags):
        subprocess.run([aot, wasm, "--backend", args.backend, *flags, "-o", exe], check=True, timeout=120)
        if sys.platform == "darwin":
            subprocess.run(["codesign", "--verify", "--strict", "--verbose=2", exe], check=True)

    def run(exe, *flags, **options):
        return subprocess.run([*prefix, exe, *flags], capture_output=True, timeout=120, **options)

    with tempfile.TemporaryDirectory() as work:
        work = Path(work).resolve()
        for name, (fields, body, code, error) in TRAPS.items():
            wat, wasm, exe = work / "trap.wat", work / "trap.wasm", work / "trap"
            wat.write_text(f'(module {fields} (func (export "_start") {body}))')
            subprocess.run([encoder, "encode", wat, "-o", wasm], check=True)
            compile_wasm(wasm, exe)
            result = run(exe)
            assert result.returncode == code and (error is None or result.stderr == error), (name, result)

        for flags in ([], ["--opt-size"], ["--jobs", "1"], ["--spectre-mitigations"]):
            exe = work / "program"
            compile_wasm(args.program, exe, *flags)
            check_program(work / ("granted" + "".join(flags)), exe, run)

        if args.host:
            check_host(work, encoder, args.host.resolve(), compile_wasm, run)

        if args.compiler:
            exe, wasm = work / "compiler", args.program.resolve()
            compile_wasm(args.compiler, exe)
            direct, nested = work / "direct" / "x", work / "nested" / "x"
            for path in (direct, nested):
                path.parent.mkdir()
            compile_wasm(wasm, direct)
            result = run(exe, "--allow-files", "/", "--", wasm, "--backend", args.backend, "-o", nested)
            assert result.returncode == 0, result
            assert direct.read_bytes() == nested.read_bytes()
    print(f"{args.backend} passed {len(TRAPS)} trap cases and all host services")


def check_host(work, encoder, host, compile_wasm, run):
    wat, wasm, exe = work / "host.wat", work / "host.wasm", work / "host"
    wat.write_text("""(module
      (import "goose" "print_i64" (func $print (param i64)))
      (import "goose" "write" (func $write (param i64 i64)))
      (import "env" "mac_check" (func $check (param i64 i64) (result i64)))
      (memory (export "memory") i64 1 1)
      (func (export "_start")
        (call $print (call $check (i64.const 16) (i64.const 11)))
        (call $write (i64.const 16) (i64.const 11))
        (call $print (call $check (i64.const 16) (i64.const 11)))
        (drop (call $check (i64.const 65530) (i64.const 11)))
        (call $print (i64.const 9))))""")
    subprocess.run([encoder, "encode", wat, "-o", wasm], check=True)
    for flags in ([], ["--opt-size"], ["--jobs", "1"], ["--guard-pages"]):
        compile_wasm(wasm, exe, "--host", host, *flags)
        result = run(exe, cwd=work)
        assert (result.returncode, result.stdout) == (3, b"0module-file102"), (flags, result)


def check_program(root, exe, run):
    root.mkdir()
    (root.parent / "secret").write_text("secret")
    (root / "many").mkdir()
    for name in reversed(NAMES):
        (root / "many" / name).touch()
    (root / "private").write_text("private")
    (root / "private").chmod(0)
    for link, target in {"alias": "dir", "chain": "alias/../hop", "hop": "one", "up": "many/../dir",
                         "absolute": str(root / "one"), "escape": "../secret", "outside": "..", "loop": "loop",
                         "past": "one/..", "absent": "nothing/..", "slash": "one/",
                         "locked": "private"}.items():
        (root / link).symlink_to(target)
    data = bytes(range(256)) * 1171 + bytes(224)
    result = run(exe, "--allow-files", str(root), "--allow-env", "WT_ALLOWED", "--", "first", "--allow-files",
                 "two words", cwd=root, input=b"one line\r\n" + data,
                 env={**os.environ, "WT_ALLOWED": "visible", "WT_HIDDEN": "hidden"})
    listing = sorted([p.name for p in root.iterdir()] + ["dir"])
    expected = EXPECTED.format(sum=sum(data), listed=sum(len(n) + 1 for n in NAMES), root="\n".join(listing) + "\n",
                               private="7 private" if os.geteuid() == 0 else "unreadable")
    assert result.stdout.decode() == expected, diff(expected, result.stdout.decode())
    assert (result.returncode, result.stderr) == (7, b"to stderr\n"), result
    assert (root.parent / "secret").read_text() == "secret" and not (root.parent / "new").exists()
    assert (root / "one").read_text() == "first\nsecond"
    denied = run(exe, cwd=root, stdin=subprocess.DEVNULL).stdout
    assert b"write no\n" in denied and b"list root no\n" in denied, denied


def diff(expected, actual):
    import difflib
    return "\n" + "\n".join(difflib.unified_diff(expected.splitlines(), actual.splitlines(), "expected", "actual", lineterm=""))


if __name__ == "__main__":
    main()
