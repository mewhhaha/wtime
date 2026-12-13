"""Check shared-memory WASI command behavior against the Rust launcher."""
import argparse
from pathlib import Path
import subprocess
import tempfile

from check_run_limits import encode, execute

SPAWN = '(import "wasi" "thread-spawn" (func $spawn (param i32) (result i32)))'
SHARED = '(import "env" "memory" (memory 1 2 shared))'
EXIT = '(import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))'
EXPORT = '(export "memory" (memory 0))'
ENTRY = '(func (export "wasi_thread_start") (param i32 i32) '
LAUNCH = 'i32.const 37 call $spawn i32.const 0 i32.le_s if unreachable end'
WAIT = 'i32.const 0 i32.const 0 i64.const -1 memory.atomic.wait32 drop'
WAKE = 'i32.const 0 i32.const 1 i32.atomic.store i32.const 0 i32.const 1 memory.atomic.notify drop'
STATUS = 'i32.const 4 i32.atomic.load call $exit'


def check(runner, conf, tmp):
    def run(prefix, body, *flags):
        return execute(runner, encode(conf, tmp, prefix, body), *flags)

    def threads(child, main, *flags, extra=""):
        prefix = f"{SPAWN} {SHARED} {EXIT} {EXPORT} {extra} {ENTRY}{child})"
        return run(prefix, main, *flags)

    error = b"wtime-run: failed to register wasi:threads imports: "
    for export, detail in [
        ("", "wasi-threads module does not export function 'wasi_thread_start'"),
        ('(func (export "wasi_thread_start") (param i32))',
         "export 'wasi_thread_start' must have signature (i32, i32) -> ()"),
        ('(memory (export "wasi_thread_start") 1)', "export 'wasi_thread_start' must be a function"),
    ]:
        result = run(f"{SPAWN} {export}", "")
        assert result == (1, b"", error + detail.encode() + b"\n"), result

    # A worker sees its own initial globals, its tid and argument, and shared memory.
    child = "i32.const 4 local.get 0 local.get 1 i32.add global.get 0 i32.add i32.atomic.store"
    result = threads(f"{child} {WAKE}", f"i32.const 99 global.set 0 {LAUNCH} {WAIT} {STATUS}",
                     extra="(global (mut i32) (i32.const 4))")
    assert result == (42, b"", b""), result

    # Hold the only child until the parent has observed a full group.
    reject = "i32.const 0 call $spawn i32.const -1 i32.ne if unreachable end"
    assert threads("unreachable", reject, "--max-threads=0") == (0, b"", b"")
    assert threads(WAIT, f"{LAUNCH} {reject} {WAKE}", "--max-threads", "1") == (0, b"", b"")

    # A nested child can wake the main thread after its parent has returned.
    child = f"local.get 0 i32.const 1 i32.eq if {LAUNCH} else {WAKE} end"
    assert threads(child, f"{LAUNCH} {WAIT}", "--max-threads=2") == (0, b"", b"")
    # Child exit terminates the whole process, even with a parked parent.
    assert threads("local.get 1 call $exit", f"{LAUNCH} {WAIT}") == (37, b"", b"")
    assert threads(WAIT, f"{LAUNCH} i32.const 12 call $exit") == (12, b"", b"")

    # Normal return joins the children. The worker's finite wait must time out.
    finite = "i32.const 0 i32.const 0 i64.const 2000000 memory.atomic.wait32 call $exit"
    result = threads(finite, LAUNCH)
    assert result == (2, b"", b""), result
    # A busy worker must yield so its parent can signal it.
    spin = "loop i32.const 0 i32.atomic.load i32.eqz br_if 0 end"
    assert threads(spin, f"{LAUNCH} {WAKE}") == (0, b"", b"")
    # A trapping start section fails synchronously in the parent. A trap in
    # the worker entrypoint instead terminates the whole command.
    init = "(func $init i32.const 8 i32.const 1 i32.atomic.rmw.add if unreachable end) (start $init)"
    assert threads("", reject, extra=init) == (0, b"", b"")
    assert threads("unreachable", f"{LAUNCH} {WAIT}") == (
        1, b"", b"wtime-run: WASI thread 1 trapped: unreachable\n")
    for body, message in [
        ("", b"WASI module does not export function '_start'"),
        ("(param i32)", b"typed function arity mismatch"),
        ("(result i32) i32.const 1", b"typed function arity mismatch"),
    ]:
        path = encode(conf, tmp, SPAWN + SHARED + ENTRY + ")", body)
        if not body:
            source = path.with_suffix(".wat")
            source.write_text(source.read_text().replace('"_start"', '"other"'))
            subprocess.run([conf, "encode", source, "-o", path], check=True)
        assert execute(runner, path) == (1, b"", b"wtime-run: WASI Preview 1 execution failed: " + message + b"\n")
    print(f"16 WASI threads command checks passed with {runner}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--runner", type=Path, default=Path("build/wtime-run"))
    parser.add_argument("--conf", type=Path, default=Path("build/wtime-conformance"))
    parser.add_argument("--oracle", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as td:
        if args.oracle:
            check(args.oracle, args.conf, Path(td))
        check(args.runner, args.conf, Path(td))
