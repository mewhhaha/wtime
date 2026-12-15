"""Replay guest modules from Rust's wasi_threads.rs through both command hosts.

The CLI cannot call arbitrary exports or inspect guest memory after return.
Add a _start driver and move post-join assertions into the module. This
exercises the original guest code, not the Rust embedding API.
"""
import argparse
from pathlib import Path
import re
import subprocess
import tempfile

from check_run_limits import execute
from check_wasi_threads import SPAWN
import build
from test import build_linux_test

OK = (0, b"", b"")
# The original fixtures use offsets through 399. Keep the completion word
# outside their data and notify on every normal return, including nested work.
WORKER = """
(func (export "wasi_thread_start") (param i32 i32)
    local.get 0 local.get 1 call $worker
    i32.const 512 i32.const 1 i32.atomic.rmw.add drop
    i32.const 512 i32.const 1 memory.atomic.notify drop)
(func $await (param i32) (local i32)
    loop
        i32.const 512 i32.atomic.load local.tee 1 local.get 0 i32.ge_u if return end
        i32.const 512 local.get 1 i64.const -1 memory.atomic.wait32 drop
        br 0
    end)
"""


def word(offset, expected, memory=0):
    return f"i32.const {offset} i32.atomic.load {memory} i32.const {expected} i32.ne if unreachable end\n"


def original_module(source, prefix, index=0):
    tests = dict(re.findall(r"^fn wasi_threads_(\w+)\(\) \{(.*?)^\}", source, re.M | re.S))
    assert len(tests) == 13, tests.keys()
    body, = [v for k, v in tests.items() if k.startswith(prefix)]
    wat = re.findall(r'r#"(.*?)"#', body, re.S)[index].strip()
    for key, value in re.findall(r"const (\w+): \w+ = ([\d_]+);", body):
        wat = wat.replace("{" + key + "}", str(int(value)))
    return wat


def cases(source, tmp):
    def module(prefix, index=0, *, join=True):
        wat = original_module(source, prefix, index)
        assert wat.startswith("(module") and wat.endswith(")")
        wat = wat[:-1]
        if join:
            assert '(func (export "wasi_thread_start")' in wat
            wat = wat.replace('(func (export "wasi_thread_start")', '(func $worker') + WORKER
        return re.sub(r'\(func \(export "(\w+)"\)', r'(func $\1 (export "\1")', wat)

    positive = "i32.const 0 i32.le_s if unreachable end"
    tids = ""
    for i in range(4):
        load = f"i32.const {128+4*i} i32.atomic.load"
        tids += f"{load} {positive} {load} i32.const {256+4*i} i32.atomic.load i32.ne if unreachable end\n"
        for j in range(i):
            tids += f"{load} i32.const {128+4*j} i32.atomic.load i32.eq if unreachable end\n"
    yield ("rmw", module("four_concurrent"),
           "call $spawn_workers i32.const 4 i32.ne if unreachable end i32.const 4 call $await "
           + word(0, 40000) + word(4, 4) + tids, [], OK)
    yield ("pair", module("producer_consumer"),
           "call $start_pair i32.eqz if unreachable end i32.const 2 call $await "
           + word(0, 32) + word(12, 16) + word(16, sum(i*300+7 for i in range(1, 17))), [], OK)
    yield ("cap", module("max_threads"),
           f"i32.const 0 call $spawn_one {positive} i32.const 0 call $spawn_one {positive} "
           "call $wait_ready_two i32.const 0 call $spawn_one i32.const -1 i32.ne if unreachable end "
           "call $release_all i32.const 2 call $await " + word(8, 2)
           + "loop i32.const 1 call $spawn_one i32.const -1 i32.eq br_if 0 end "
           "i32.const 3 call $await " + word(8, 3), ["--max-threads=2"], OK)
    yield ("trap", module("child_trap", join=False), "call $run_until_terminated drop", [],
           (1, b"", b"wtime-run: WASI thread 3 trapped: unreachable\n"))
    for status in (0, 42):
        yield (f"exit-{status}", module("child_proc", join=False),
               f"i32.const {status} call $start_and_wait", [], (status, b"", b""))
    yield ("writer", module("combined_preview1", join=False), f"call $spawn_writer {positive}", [],
           (0, b"hello-from-thread\n", b""))
    error = b"wtime-run: failed to register wasi:threads imports: "
    # Request registration explicitly. The source fixture calls add_to_linker
    # directly, even when the guest has no thread-spawn import.
    for i, message in enumerate([b"wasi-threads module does not export function 'wasi_thread_start'",
                                 b"export 'wasi_thread_start' must have signature (i32, i32) -> ()"]):
        wat = module("rejects_missing", i, join=False).replace("(module", "(module " + SPAWN)
        yield (f"signature-{i}", wat, "", [], (1, b"", error + message + b"\n"))
    yield ("startup", module("synchronous_startup"),
           f"i32.const 777 call $spawn_one {positive} i32.const 1 call $await " + word(0, 777), [], OK)
    yield ("init-trap", module("synchronous_startup", 1, join=False),
           "call $spawn_one i32.const -1 i32.ne if unreachable end " * 2, ["--max-threads=1"], OK)
    yield ("multi", module("multi_memory"), f"call $spawn_one {positive} i32.const 1 call $await "
           + word(0, 0xaaaa) + word(0, 0xbbbb, 1), [], OK)
    yield ("nested", module("no_arc"), f"call $spawn_root {positive} i32.const 2 call $await "
           + word(0, 1) + word(4, 1), [], OK)
    yield ("fuel", module("fuel_metered"), f"i32.const 50 call $spawn_work {positive} i32.const 1 call $await "
           + word(0, 50), ["--fuel", "100000"], OK)
    payload = b"shared-fd-table-works!"
    (tmp / "hello.txt").write_bytes(payload)
    contents = "".join(f"i32.const {256+i} i32.load8_u i32.const {b} i32.ne if unreachable end\n"
                       for i, b in enumerate(payload))
    yield ("files", module("shared_preview1"), f"call $open_and_spawn {positive} i32.const 1 call $await "
           + word(12, len(payload)) + contents + "call $read_after_child_close i32.const 8 i32.ne if unreachable end",
           ["--ro-dir", f"{tmp}::/work"], OK)


def embedding(args, tmp, source):
    # Keep the guest modules unmodified. The host calls guest exports
    # directly and supplies env.child_join, Store initialization and fuel.
    host = build_linux_test(tmp, "wasi_joins", build.find_goosew(args.goosew),
                            build.find_prev_wtime_aot(args.wtime_aot), memory_views=True)
    # Replica of the host library allocation test, plus real workers
    # recording the IDs in shared memory before the parent joins them.
    text = tmp / "ids.wat"
    wasm = text.with_suffix(".wasm")
    text.write_text("""(module
  (import "env" "memory" (memory 1 2 shared))
  (export "memory" (memory 0))
  (func (export "wasi_thread_start") (param i32 i32)
    local.get 1 local.get 0 i32.atomic.store
    i32.const 0 i32.const 0 i64.const -1 memory.atomic.wait32 drop))""")
    subprocess.run([args.conf, "encode", text, "-o", wasm], check=True)
    subprocess.run([host, "--allow-files", "/", "--", wasm, "--wrap"], check=True, timeout=15)
    (tmp / "hello.txt").write_bytes(b"shared-fd-table-works!")
    modes = {
        "rejects_missing": ["--missing", "--bad-type"],
        "shared_preview1": ["--files"],
        "serialized_join": [None],
        "synchronous_startup": ["--retry", "--start-trap"],
        "fuel_metered": ["--fuel", "--tiny-fuel", "--init-fuel"],
        "child_trap": ["--trap"],
        "child_proc": ["--exit-0", "--exit-42"],
        "multi_memory": ["--multi"],
        "four_concurrent": ["--rmw"],
        "producer_consumer": ["--pair"],
        "max_threads": ["--cap"],
        "no_arc": ["--nested"],
        "combined_preview1": ["--writer"],
    }
    for prefix, flags in modes.items():
        text = tmp / f"{prefix}.wat"
        wasm = text.with_suffix(".wasm")
        for flag in flags:
            text.write_text(original_module(source, prefix, int(flag in ("--bad-type", "--start-trap"))))
            subprocess.run([args.conf, "encode", text, "-o", wasm], check=True)
            cmd = [host, "--allow-files", tmp, "--", wasm]
            if flag:
                cmd.append(flag)
            if flag == "--files":
                cmd.append(tmp)
            result = subprocess.run(cmd, check=True, stdout=subprocess.PIPE, timeout=15)
            if flag == "--writer":
                assert result.stdout.startswith(b"hello-from-thread\n"), result
            print(result.stdout.decode().strip())
    print(f"Embedding ran {sum(map(len, modes.values()))} cases from {len(modes)}/13 original tests")


def run(args, tmp):
    source = (args.checkout / "tools/wtime-wasi-host/tests/wasi_threads.rs").read_text()
    hosts = [args.oracle, args.runner]
    count = 0
    for name, wat, body, flags, expected in cases(source, tmp):
        text = tmp / f"{name}.wat"
        text.write_text(f'{wat}\n(func (export "_start") {body}))\n')
        wasm = text.with_suffix(".wasm")
        subprocess.run([args.conf, "encode", text, "-o", wasm], check=True)
        for producer in [None, *hosts]:
            path = wasm
            options = flags
            if producer:
                path = text.with_suffix(".cwasm")
                profile = ["--fuel"] if "--fuel" in flags else []
                subprocess.run([producer, "compile", *profile, wasm, "-o", path], timeout=15, check=True)
                options = ["--allow-precompiled", *flags]
            for host in hosts:
                actual = execute(host, path, *options, timeout=15)
                assert actual == expected, (name, host, producer, actual, expected)
        count += 1
    print(f"{count} guest cases from 12/13 Rust WASI thread tests passed on both hosts with source and both images")
    embedding(args, tmp, source)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("checkout", type=Path)
    parser.add_argument("--runner", type=Path, default=Path("build/wtime-run"))
    parser.add_argument("--conf", type=Path, default=Path("build/wtime-conformance"))
    parser.add_argument("--oracle", type=Path, required=True)
    parser.add_argument("--goosew")
    parser.add_argument("--wtime-aot")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as folder:
        run(args, Path(folder))
