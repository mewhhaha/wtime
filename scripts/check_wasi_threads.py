"""Check shared-memory WASI command behavior against expected command results."""
import argparse
from pathlib import Path
import subprocess
import sys
import tempfile
import time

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


def atomic_widths():
    """Exercise each family with a full-width sentinel around the accessed bytes."""
    for bits in (32, 64):
        ty = f"i{bits}"
        for width in (8, 16, 32, 64):
            if width > bits:
                continue
            suffix = str(width) if width < bits else ""
            unsigned = "_u" if suffix else ""
            mask = (1 << width) - 1
            for op, result in (("load", -1), ("store", 3), ("add", 2), ("sub", -4),
                               ("and", 3), ("or", -1), ("xor", -4), ("xchg", 3), ("cmpxchg", 3)):
                yield "i32.const 0 i64.const -1 i64.store i32.const 0"
                if op == "cmpxchg":
                    yield f"{ty}.const -1"
                if op != "load":
                    yield f"{ty}.const 3"
                name = f"{op}{suffix}" if op in ("load", "store") else f"rmw{suffix}.{op}"
                yield f"{ty}.atomic.{name}{unsigned if op != 'store' else ''}"
                if op != "store":
                    yield f"{ty}.const {mask} {ty}.ne if unreachable end"
                expected = (result & mask) | (((1 << 64) - 1) ^ mask)
                yield f"i32.const 0 i64.load i64.const {expected} i64.ne if unreachable end"


def check(runner, conf, tmp, producers=()):
    raw_count = image_count = 0

    def replay(wasm, *flags):
        nonlocal raw_count, image_count
        expected = execute(runner, wasm, *flags)
        raw_count += 1
        for producer in producers:
            path = tmp / "thread.cwasm"
            profile = []
            if "--fuel" in flags:
                profile.append("--fuel")
            if "--epoch-ms" in flags:
                profile.append("--epoch")
            subprocess.run([producer, "compile", *profile, wasm, "-o", path], check=True, timeout=15)
            actual = execute(runner, path, "--allow-precompiled", *flags)
            assert actual == expected, (wasm.with_suffix(".wat").read_text(), producer, runner, actual, expected)
            image_count += 1
        return expected

    def run(prefix, body, *flags):
        return replay(encode(conf, tmp, prefix, body), *flags)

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

    assert threads("", " ".join(atomic_widths())) == (0, b"", b"")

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
        assert replay(path) == (1, b"", b"wtime-run: WASI Preview 1 execution failed: " + message + b"\n")

    grow = "i32.const 1 memory.grow i32.const 1 i32.ne if unreachable end"
    write = "i32.const 65536 i32.const 61 i32.atomic.store"
    read = "memory.size i32.const 2 i32.ne if unreachable end i32.const 65536 i32.atomic.load call $exit"
    assert threads(f"{grow} {write} {WAKE}", f"{LAUNCH} {WAIT} {read}") == (61, b"", b"")
    assert threads(read, f"{grow} {write} {LAUNCH}") == (61, b"", b"")
    # Distinct shared imports must retain separate descriptors across instantiation.
    second = '(import "env" "second" (memory 1 1 shared))'
    prefix = f"{SPAWN} {SHARED} {second} {EXIT} {EXPORT} {ENTRY}i32.const 4 i32.const 42 i32.store 1 {WAKE})"
    check_read = "i32.const 4 i32.load if unreachable end i32.const 4 i32.load 1 call $exit"
    assert run(prefix, f"{LAUNCH} {WAIT} {check_read}") == (42, b"", b"")
    # A worker inherits the command arguments and environment. These
    # host writes must update the mapping seen by the waiting parent.
    sizes = ('(import "wasi_snapshot_preview1" "args_sizes_get" (func $args (param i32 i32) (result i32))) '
             '(import "wasi_snapshot_preview1" "environ_sizes_get" (func $env (param i32 i32) (result i32)))')
    prefix = (f"{SPAWN} {SHARED} {EXIT} {sizes} {EXPORT} {ENTRY}"
              "i32.const 4 i32.const 8 call $args drop i32.const 12 i32.const 16 call $env drop "
              f"{WAKE})")
    combine = "i32.const 4 i32.load i32.const 12 i32.load i32.add call $exit"
    assert run(prefix, f"{LAUNCH} {WAIT} {combine}", "--env=K=v") == (2, b"", b"")
    # No imported memory is required for spawn. The child can still exit
    # the process and a start section can launch a child before _start.
    assert run(f"{SPAWN} {EXIT} {ENTRY}local.get 1 call $exit)", LAUNCH) == (37, b"", b"")
    init = ("(func $init i32.const 12 i32.const 1 i32.atomic.rmw.add i32.eqz if "
            f"{LAUNCH} end) (start $init)")
    assert threads(WAKE, WAIT, extra=init) == (0, b"", b"")
    preopen = '(import "wasi_snapshot_preview1" "fd_prestat_get" (func $pre (param i32 i32) (result i32)))'
    prefix = (f"{SPAWN} {SHARED} {EXIT} {preopen} {EXPORT} {ENTRY}"
              "i32.const 3 i32.const 12 call $pre if unreachable end i32.const 16 i32.load call $exit)")
    assert run(prefix, LAUNCH, "--dir", f"{tmp}::hello") == (5, b"", b"")
    # Change the descriptor after spawn. Exercise both directions to
    # distinguish a shared table from one copied at child startup.
    close = '(import "wasi_snapshot_preview1" "fd_close" (func $close (param i32) (result i32)))'
    move = '(import "wasi_snapshot_preview1" "fd_renumber" (func $move (param i32 i32) (result i32)))'
    prefix = f"{SPAWN} {SHARED} {EXIT} {preopen} {close} {move} {EXPORT} {ENTRY}"
    for action, query, result in [
        ("i32.const 3 call $close", "i32.const 3 i32.const 16 call $pre call $exit", 8),
        ("i32.const 3 i32.const 6 call $move",
         "i32.const 6 i32.const 16 call $pre if unreachable end i32.const 20 i32.load call $exit", 5),
    ]:
        publish = f"{action} if unreachable end {WAKE}"
        observe = f"{WAIT} {query}"
        for child, parent in [(publish, observe), (observe, publish)]:
            actual = run(f"{prefix}{child})", f"{LAUNCH} {parent}", "--dir", f"{tmp}::hello")
            assert actual == (result, b"", b""), actual
    # Reclaim the active slot as children finish. Retrying a refused
    # spawn is necessary when the worker is still returning.
    inc = "i32.const 4 i32.const 1 i32.atomic.rmw.add drop"
    repeat = ("loop i32.const 8 call $spawn drop i32.const 4 i32.atomic.load "
              "i32.const 24 i32.lt_u br_if 0 end")
    assert threads(inc, repeat, "--max-threads=1") == (0, b"", b"")
    assert threads("loop br 0 end", f"{LAUNCH} {WAIT}", "--fuel", "100") == (
        1, b"", b"wtime-run: WASI thread 1 trapped: out of fuel\n")
    assert threads("loop br 0 end", LAUNCH, "--epoch-ms", "250") == (
        1, b"", b"wtime-run: WASI thread 1 trapped: execution interrupted\n")
    # Expiry interrupts a Wasm loop at a poll point. A parked wait must
    # still distinguish timeout (2) from notification (0).
    timed = "i32.const 4 i32.const 0 i64.const 300000000 memory.atomic.wait32"
    epoch = ("--epoch-ms", "150")
    assert threads(f"{timed} call $exit", LAUNCH, *epoch) == (2, b"", b"")
    assert threads("", f"{LAUNCH} {timed} call $exit", *epoch) == (2, b"", b"")
    assert run(f'{EXIT} (memory (export "memory") 1 1 shared)', f"{timed} call $exit", *epoch) == (2, b"", b"")
    # Observe a real notification after the deadline on an indefinite
    # wait. The subprocess timeout bounds a missing notification.
    delayed = f"{timed} drop {WAKE}"
    assert threads(delayed, f"{LAUNCH} {WAIT} i32.const 0 i32.atomic.load call $exit", *epoch) == (1, b"", b"")

    print(f"{raw_count} raw and {image_count} precompiled WASI threads command checks passed with {runner}")
    wasm = encode(conf, tmp, f"{SPAWN} {SHARED} {EXIT} {EXPORT} {ENTRY}i32.const 4 local.get 1 i32.atomic.store {WAKE})",
                  f"{LAUNCH} {WAIT} {STATUS}")
    with tempfile.TemporaryDirectory(dir=tmp) as cache:
        for _ in range(2):
            assert execute(runner, wasm, "--cache-dir", cache) == (37, b"", b"")
    if sys.platform == "linux":
        observe_workers(runner, conf, tmp, producers)


def observe_workers(runner, conf, tmp, producers):
    # Two children wait for the parent while it blocks on a pipe. Check
    # the kernel task count before supplying a byte to release the group.
    read = '(import "wasi_snapshot_preview1" "fd_read" (func $read (param i32 i32 i32 i32) (result i32)))'
    prefix = f"{SPAWN} {SHARED} {read} {EXPORT} {ENTRY}{WAIT})"
    body = (f"{LAUNCH} {LAUNCH} "
            "i32.const 16 i32.const 32 i32.store i32.const 20 i32.const 1 i32.store "
            "i32.const 0 i32.const 16 i32.const 1 i32.const 24 call $read if unreachable end "
            "i32.const 32 i32.load8_u i32.const 42 i32.ne if unreachable end "
            "i32.const 0 i32.const 1 i32.atomic.store i32.const 0 i32.const 2 memory.atomic.notify drop")
    wasm = encode(conf, tmp, prefix, body)
    for producer in [None, *producers]:
        cmd = [runner, wasm]
        if producer:
            path = tmp / "blocking.cwasm"
            subprocess.run([producer, "compile", wasm, "-o", path], check=True, timeout=15)
            cmd = [runner, "--allow-precompiled", path]
        with subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as p:
            tasks = Path(f"/proc/{p.pid}/task")
            try:
                deadline = time.monotonic() + 5
                while p.poll() is None and len(list(tasks.iterdir())) < 3 and time.monotonic() < deadline:
                    time.sleep(.005)
                assert p.poll() is None and len(list(tasks.iterdir())) >= 3, cmd
                streams = p.communicate(b"*", timeout=5)
                assert p.returncode == 0 and streams == (b"", b""), (cmd, p.returncode, streams)
            finally:
                if p.poll() is None:
                    p.kill()
    print(f"Observed two Linux workers alongside the parent in {1 + len(producers)} commands")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--runner", type=Path, default=Path("build/wtime-run"))
    parser.add_argument("--conf", type=Path, default=Path("build/wtime-conformance"))
    parser.add_argument("--images", action="store_true", help="replay each command with each compiler's image")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as td:
        tools = [args.runner]
        for tool in tools:
            check(tool, args.conf, Path(td), tools if args.images else ())
