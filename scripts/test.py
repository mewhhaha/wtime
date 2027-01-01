#!/usr/bin/env python3
"""End-to-end verification suite for the Goose rewrite of wtime."""

from __future__ import annotations

import argparse
import ctypes
import gzip
import hashlib
import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def run(cmd: list[str], cwd: Path = ROOT, expect: int | None = 0) -> subprocess.CompletedProcess[str]:
    proc = subprocess.run(cmd, cwd=cwd, text=True, capture_output=True)
    if expect is not None and proc.returncode != expect:
        raise AssertionError(
            f"command failed: {' '.join(cmd)}\n"
            f"expected exit {expect}, got {proc.returncode}\n"
            f"stdout:\n{proc.stdout}\nstderr:\n{proc.stderr}"
        )
    return proc


def build_test(tmp: Path, name: str, goosew: str, bootstrap: str) -> Path:
    wasm = tmp / f"{name}.wasm"
    elf = tmp / f"{name}.elf"
    # Preview 3 exercises six concurrent timer instances and eight other
    # Stores in one process. Give their Goose arenas more virtual space.
    # The linked Scriptw runtime needs a larger data region in the Store compiler.
    pages = {"preview3": "524288", "store_compile": "1048576"}.get(name, "262144")
    run([goosew, f"src/test_{name}.goose", "--target", "wasm-direct", "--wasm-memory64",
         "--wasm-fixed-regions", "--wasm-max-pages", pages, "-O2", "-o", str(wasm)])
    run([bootstrap, str(wasm), "--backend", "x64", "-o", str(elf)])
    elf.chmod(elf.stat().st_mode | stat.S_IXUSR)
    return elf


def build_linux_test(tmp: Path, name: str, goosew: str, bootstrap: str, *,
                     memory_views: bool = False, parallel: bool = False, system_tls: bool = False) -> Path:
    import build

    wasm = tmp / f"{name}.wasm"
    elf = wasm.with_suffix(".elf")
    # The linker can hold many independent 4 MiB stacks plus the GC
    # directories. Reserve more virtual space per Goose allocation region.
    pages = "1048576" if name == "memory_links" else "262144"
    build.build_linux_host(goosew, ["--target", "wasm-direct", "--wasm-memory64",
                           "--wasm-fixed-regions", "--wasm-max-pages", pages, "-O2", "-o", str(wasm)], f"test_{name}.goose",
                           memory_views=memory_views, parallel=parallel, system_tls=system_tls)
    cache = tmp / "cache"
    cache.mkdir(exist_ok=True)
    build.link_linux_host(goosew, bootstrap, build.tool_digest(bootstrap), cache, "-O2", wasm, elf, system_tls=system_tls)
    return elf


ASYNC_COMPONENTS = [
    ROOT / "tests/fixtures/component/async" / f"{name}.wasm"
    for name in ("builtins", "callback", "rollback", "realloc", "nested", "wait", "double-inc")
] + [ROOT / "tests/fixtures/wasi/p3-task.wasm"] + [
    ROOT / "tests/fixtures/component/async" / name
    for name in ("task-void.wasm", "task-cancel.wasm", "callback-wait.wasm", "callback-yield.wasm")
] + [
    ROOT / "tests/fixtures/component/async" / f"interp-{name}.wasm"
    for name in ("context", "sum5", "ping", "event", "badresult", "builtins")
]


def stream_inputs(tmp: Path) -> list[Path]:
    """Vary the stream in the original interpreter builtins guest."""
    original = ASYNC_COMPONENTS[-1].read_bytes()
    paths = []
    for name, tag in (("unit", 0), ("bool", 0x7f), ("char", 0x74),
                      ("f32", 0x76), ("f64", 0x75), ("bad-char", 0x74)):
        data = original

        def replace(old: str, new: str) -> None:
            nonlocal data
            if data.count(bytes.fromhex(old)) != 1:
                raise ValueError(f"expected a unique {old} in interp-builtins")
            data = data.replace(bytes.fromhex(old), bytes.fromhex(new))

        if tag:
            replace("66 01 79", f"66 01 {tag:02x}")
        else:
            # Remove the element and both memory options, adjusting the
            # enclosing type and canonical section sizes.
            replace("07 18 04 65 01 79 66 01 79", "07 17 04 65 01 79 66 00")
            replace("08 40 14 15 00", "08 3c 14 15 00")
            replace("10 01 01 03 00 0f 01 01 03 00", "10 01 00 0f 01 00")
        if name in ("bad-char", "f32", "f64"):
            # Store -1 in the second word to give an invalid scalar or
            # a NaN with a noncanonical payload in either float width.
            replace("41 24 41 04 36 02 00", "41 24 41 7f 36 02 00")
        if name == "f32":
            # 36 is four-byte aligned only. Read the NaN and a zero.
            replace("20 03 41 20 41 02 10 06", "20 03 41 24 41 02 10 06")
        path = tmp / f"stream-{name}.wasm"
        path.write_bytes(data)
        paths.append(path)
    return paths


def check_raw_async(tmp: Path, harness: Path) -> None:
    guests = [shutil.copyfile(src, tmp / src.name) for src in ASYNC_COMPONENTS]
    run([str(harness), "--allow-files", str(tmp), "--", *map(str, guests + stream_inputs(tmp))])


def check_native_async(tmp: Path, harness: Path, runner: Path) -> None:
    bundles = []
    for guest in ASYNC_COMPONENTS + stream_inputs(tmp):
        bundle = tmp / f"async-{guest.stem}.cwasm"
        run([str(runner), "compile", str(guest), "-o", str(bundle)])
        bundles.append(str(bundle))
    run([str(harness), "--allow-files", str(tmp), "--", "--allow-precompiled", *bundles])
    print(f"  [PASS] Native async calls, waitable sets, cancellation and rollback on {len(bundles)} bundles from {runner}")
    metered = []
    for name in ("double-inc", "builtins"):
        guest = ROOT / f"tests/fixtures/component/async/{name}.wasm"
        bundle = tmp / f"metered-{name}.cwasm"
        run([str(runner), "compile", "--fuel", str(guest), "-o", str(bundle)])
        metered.append(str(bundle))
    run([str(harness), "--allow-files", str(tmp), "--", "--metered", *metered])
    print("  [PASS] Native sync and async fuel wakeups, cancellation and exact debits")


def test_preview2_http(tmp: Path, goosew: str, bootstrap: str, runner: Path) -> None:
    import socket

    import check_h2c
    import check_http

    elf = build_linux_test(tmp, "preview2_http", goosew, bootstrap)
    subprocess.run([elf, "--allow-files", "/", "--", "wire"], check=True)
    check_h2c.check_configured_server(elf)
    check_http.check_prelink(elf)
    check_http.check_prelink(elf, "missing-p3")
    check_http.check_options(elf)
    check_http.check_upload_limits(elf)
    check_http.check_metrics(elf)
    check_http.check_contexts(elf)
    check_http.check_many_clients(elf)
    check_http.check_client(elf)
    check_http.check_output_flush(build_linux_test(tmp, "http_flush", goosew, bootstrap))
    concurrent = build_linux_test(tmp, "preview2_concurrent", goosew, bootstrap)
    check_http.check_concurrent_command(concurrent)
    check_http.check_concurrent_command(concurrent, runner)
    root = ROOT / "tests/fixtures/wasi"
    cases = {
        "/plain": b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\nhello-plain",
        "/chunked": (b"HTTP/1.1 202 Accepted\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n"
                     b"7\r\nchunked\r\n8\r\n-body-ok\r\n0\r\nx-trailer: verified\r\n\r\n"),
        "/smuggle": b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
        "/allowlist": b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\nallowed",
    }
    with socket.socket() as server:
        server.bind(("127.0.0.1", 0))
        server.listen()
        server.settimeout(10)
        port = server.getsockname()[1]
        cmd = [elf, "--allow-files", root, "--", root / "http-incoming.wasm",
               root / "http-outgoing.wasm", f"127.0.0.1:{port}", str(port)]
        with subprocess.Popen(cmd) as proc:
            try:
                for path, response in cases.items():
                    with server.accept()[0] as conn:
                        conn.settimeout(5)
                        request = bytearray()
                        while b"\r\n\r\n" not in request:
                            chunk = conn.recv(4096)
                            assert chunk and len(request) < 65536, request
                            request.extend(chunk)
                        assert request.startswith(f"GET {path} HTTP/1.1\r\n".encode()), request
                        assert b"\r\nx-req-test: wtime\r\n" in request.lower(), request
                        conn.sendall(response)
                assert proc.wait(timeout=10) == 0
            finally:
                if proc.poll() is None:
                    proc.kill()
    print("  [PASS] Preview 2 HTTP incoming handler, policy, headers, chunked trailers and framing")


def test_resolver(elf: Path) -> None:
    import socket
    import struct

    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as server, socket.socket() as tcp:
        tcp.bind(("127.0.0.1", 0))
        tcp.listen()
        tcp.settimeout(3)
        server.bind(tcp.getsockname())
        server.settimeout(4)
        with subprocess.Popen([elf, "--", str(server.getsockname()[1])]) as proc:
            try:
                for name in (b"service", b"retrial", b"partial", b"absent", b"stalled"):
                    for kind in (1, 28):
                        query, peer = server.recvfrom(512)
                        question = bytes([len(name)]) + name + b"\x04test\0" + struct.pack("!HH", kind, 1)
                        assert query[12:] == question
                        if name == b"absent":
                            server.sendto(query[:2] + b"\x81\x83" + query[4:], peer)
                            continue
                        # CNAME service.test -> node.test. Use compressed owner names,
                        # several distinct addresses, and one duplicate.
                        alias = b"\x04node\xc0\x14"
                        pointer = struct.pack("!H", 0xc000 | (len(query) + 12))
                        records = [b"\xc0\x0c" + struct.pack("!HHIH", 5, 1, 60, len(alias)) + alias]
                        addresses = [b"\x7f\0\0\x05", b"\x7f\0\0\x06"] if kind == 1 else [bytes(15) + b"\1"]
                        for addr in [*addresses, addresses[0]]:
                            records.append(pointer + struct.pack("!HHIH", kind, 1, 60, len(addr)) + addr)
                        header = query[:2] + struct.pack("!HHHHH", 0x8180, 1, len(records), 0, 0)
                        response = header + question + b"".join(records)
                        truncated = query[:2] + b"\x83\x80" + query[4:]
                        if name == b"service":
                            # An unrelated question must not trigger a TCP retry.
                            server.sendto(truncated[:-4] + struct.pack("!HH", 15, 1), peer)
                            server.sendto(response, peer)
                            continue
                        server.sendto(truncated, peer)
                        stream, _ = tcp.accept()
                        with stream:
                            stream.settimeout(2)
                            with stream.makefile("rb") as incoming:
                                assert incoming.read(2) == struct.pack("!H", len(query))
                                assert incoming.read(len(query)) == query
                            size = struct.pack("!H", len(response))
                            stream.sendall(size[:1])
                            if name == b"stalled":
                                assert stream.recv(1) == b""
                                break
                            if name == b"partial" and kind == 1:
                                continue
                            stream.sendall(size[1:] + response[:8])
                            if name == b"retrial":
                                stream.sendall(response[8:])
                # Linux resolver order with ndots:2. An absolute name
                # skips search and an NXDOMAIN tries the next suffix.
                for host, found in (("api.missing.test", False), ("api.second.test", True),
                                    ("api.team.missing.test", False), ("api.team.second.test", True),
                                    ("api.team.test", True), ("api", False),
                                    ("missing.missing.test", False), ("missing.second.test", False),
                                    ("missing", True), ("host.last.test", True)):
                    labels = b"".join(bytes([len(s)]) + s.encode() for s in host.split("."))
                    for kind in (1, 28):
                        query, peer = server.recvfrom(512)
                        assert query[12:] == labels + struct.pack("!BHH", 0, kind, 1), (host, query)
                        header = struct.pack("!HHHHH", 0x8180 if found else 0x8183, 1, int(found and kind == 1), 0, 0)
                        answer = bytes.fromhex("c00c000100010000003c00047f000001") if found and kind == 1 else b""
                        server.sendto(query[:2] + header + query[12:] + answer, peer)
                assert proc.wait(timeout=5) == 0
            finally:
                if proc.poll() is None:
                    proc.kill()
    print("  [PASS] Host aliases, lookup grants, loopback DNS A, AAAA, CNAME, duplicates, TCP fallback, short frames, search suffixes, ndots and NXDOMAIN")


def test_preview2_network(tmp: Path, goosew: str, bootstrap: str) -> None:
    from check_desktop_network import async_dns, preview2
    elf = build_linux_test(tmp, "preview2_network", goosew, bootstrap)
    async_dns([elf, "--"])
    root = ROOT / "tests/fixtures/wasi"
    preview2([elf, "--allow-files", root, "--"], root)


def test_preview3_network(tmp: Path, goosew: str, bootstrap: str) -> None:
    from check_desktop_network import preview3
    elf = build_linux_test(tmp, "preview3_network", goosew, bootstrap)
    root = ROOT / "tests/fixtures/wasi"
    preview3([elf, "--allow-files", root, "--"], root)


def test_preview3_files(tmp: Path, goosew: str, bootstrap: str) -> None:
    elf = build_linux_test(tmp, "preview3_files", goosew, bootstrap)
    root = tmp / "preview3-fs"
    work = root / "work"
    many = root / "ro/many"
    work.mkdir(parents=True)
    many.mkdir(parents=True)
    (root / "rw").mkdir()
    for name in ("p3-files.wasm", "p3-readonly.wasm", "p3-writers.wasm"):
        shutil.copyfile(ROOT / "tests/fixtures/wasi" / name, root / name)
    # The guest's ../outside.txt must fail even when the file exists.
    outside = root / "outside.txt"
    outside.write_bytes(b"untouched")
    (many.parent / "hello.txt").write_bytes(b"read-only-content")
    (many.parent / "link.txt").symlink_to("hello.txt")
    (many.parent / "big.bin").write_bytes(bytes(i % 251 for i in range(150_000)))
    for i in range(140):
        (many / f"f_{i:03}.txt").write_bytes(b"x")
    (many / os.fsdecode(b"bad-\xff.bin")).touch()
    output = run([str(elf), "--allow-files", str(root), "--", str(root)])
    assert output.stdout == "chunk-1-chunk-2" and not output.stderr
    assert (root / "rw/streamed.txt").read_bytes() == b"hello-async-appended!"
    assert not list(work.iterdir()) and outside.read_bytes() == b"untouched"
    assert (many.parent / "hello.txt").read_bytes() == b"read-only-content"
    print("  [PASS] Preview 3 file streams, directory confinement, read-only access and 141 entries")


def test_preview2_files(tmp: Path, goosew: str, bootstrap: str) -> list[str]:
    import resource

    root = tmp / "mount"
    (root / "sub").mkdir(parents=True)
    (root / "a.txt").write_bytes(b"Hello, refcounted stream!")
    (root / "orig.txt").write_bytes(b"hardlink-data")
    (root / "absolute").symlink_to(root / "orig.txt")
    shutil.copyfile(ROOT / "tests/fixtures/wasi/filesystem.wasm", root / "filesystem.wasm")
    shutil.copyfile(ROOT / "tests/fixtures/wasi/open-return.wasm", root / "open-return.wasm")
    for name in ("one.txt", "two.txt"):
        (root / "sub" / name).touch()
    (root / "sub" / os.fsdecode(b"bad-\xff.bin")).touch()
    elf = build_linux_test(tmp, "preview2_files", goosew, bootstrap)

    def limit_descriptors():
        # Ten leaked opens would exhaust this process before it could
        # create the derived streams, even if the table count is correct.
        resource.setrlimit(resource.RLIMIT_NOFILE, (12, 12))

    proc = subprocess.run([elf, "--allow-files", root, "--", root], text=True, stdout=subprocess.PIPE,
                          preexec_fn=limit_descriptors, timeout=30)
    if proc.returncode:
        raise AssertionError(f"Preview 2 embedding failed ({proc.returncode})\n{proc.stdout}")
    assert (root / "out.txt").read_bytes() == b"first-second"
    assert (root / "zeroes.bin").read_bytes() == bytes(70000)
    assert (root / "linked.txt").read_bytes() == b"harXYZnk-data"
    assert (root / "orig.txt").samefile(root / "via") and not (root / "via").is_symlink()
    assert (root / "sym").readlink() == Path("orig.txt")
    assert not (tmp / "escape_link.txt").exists()
    lines = proc.stdout.splitlines()
    count = len({line for line in lines if line.startswith("called ")})
    assert count == 30, f"only {count} Preview 2 filesystem functions exercised"
    print(f"  [PASS] {count} Preview 2 filesystem functions, descriptor lifetimes, positional IO, links and timestamps")
    return lines


def test_debug_history(tmp: Path, goosew: str, bootstrap: str, encoder: Path) -> None:
    """Supply v2 metadata independently of the companion compiler checkout."""
    guest = tmp / "debug-loop.wasm"
    template = (ROOT / "tests/fixtures/debug-history.wat").read_text()
    wat = tmp / "debug-loop.wat"

    def name(text: str) -> bytes:
        data = text.encode("ascii")
        assert len(data) < 128
        return bytes([len(data)]) + data

    section = name("goose.debug.v2")
    for line in (1, 2, 3):
        # Function index 3 after three imports, local slot 0, i64, symbol 1.
        section += name("job") + bytes([line, 3]) + name("run") + bytes([line == 1]) + name("job")
        section += bytes([1]) + name("i") + bytes([5, 1, 0])
    assert len(section) < 128
    tool = build_test(tmp, "debug_history", goosew, bootstrap)
    # Exercise both the dense memory fast path and sparse page restoration.
    for pages in (1, 256):
        wat.write_text(template.replace("(memory 1 4)", f"(memory {pages} {pages + 3})"))
        run([str(encoder), "encode", str(wat), "-o", str(guest)])
        data = guest.read_bytes() + bytes([0, len(section)]) + section
        result = subprocess.run([tool, "--"], input=data, capture_output=True, timeout=30)
        if result.returncode or b"checkpoint and trap history passed" not in result.stdout:
            raise AssertionError(f"worker history failed: {result.stdout!r} {result.stderr!r}")
    print("  [PASS] worker checkpoints, deterministic trap replay and reopening a portable recording")


def test_schedule(tmp: Path, goosew: str, bootstrap: str, encoder: Path) -> None:
    """Supply v2 metadata for tests/fixtures/debug-schedule.wat."""
    guest = tmp / "schedule.wasm"
    template = (ROOT / "tests/fixtures/debug-schedule.wat").read_text()
    wat = tmp / "schedule.wat"
    section = b"\x0egoose.debug.v2"
    for line in (1, 2, 3, 4):
        # Nine imports, _start, packet allocator, worker. Local 3 is i64.
        section += b"\x01f" + bytes([line, 9 if line == 1 else 11])
        section += b"\x01w" + bytes([line <= 2]) + b"\x01x"
        if line != 1:
            section += b"\x04\x04seen\x05\x01"
        section += b"\x00"
    assert len(section) < 128
    tool = build_test(tmp, "schedule", goosew, bootstrap)
    for pages in (1, 17):
        wat.write_text(template.replace("(memory 1 4)", f"(memory {pages} {pages})"))
        run([str(encoder), "encode", str(wat), "-o", str(guest)])
        data = guest.read_bytes() + bytes([0, len(section)]) + section
        result = subprocess.run([tool, "--"], input=data, capture_output=True, timeout=30)
        if result.returncode or b"worker schedule and replay passed" not in result.stdout:
            raise AssertionError(f"worker schedule failed: {result.stdout!r} {result.stderr!r}")
    print("  [PASS] scheduler, vector clocks, terminal state, group budgets and portable replay")


def test_validation_access(tmp: Path, goosew: str) -> None:
    """Check the three ValidatedModule compile-fail contracts at the Goose callback boundary."""
    source = tmp / "validation_access.goose"
    for folder in ("types", "decode", "validate"):
        (tmp / folder).symlink_to(ROOT / "src" / folder, target_is_directory=True)
    valid = """import std;
import types.features;
import decode.module;
import validate.validator;
fn inspect(m: wdec::Module&, cfg: wtype::Config&, bounds: const wval::FunctionBounds[:]) {
    print(m.functions.len);
}
fn main() {
    let bytes: u8[8] = [0,97,115,109,1,0,0,0];
    let cfg = wtype::config_all_phase3();
    var unchecked = wdec::Module {};
    let e = wval::with_validated_module(bytes, cfg, inspect);
    print(e.has_offset);
}
"""
    source.write_text(valid)
    cmd = [goosew, "--check", str(source)]
    run(cmd)
    for before, after, diagnostic in [
        ("print(m.functions.len);", "cfg.features.simd128 = false;", "read-only storage"),
        ("print(m.functions.len);", "m.functions.clear();", "requires writable storage"),
        ("module(bytes, cfg", "module(unchecked, cfg", "no overload matches"),
    ]:
        source.write_text(valid.replace(before, after))
        result = run(cmd, expect=1)
        if diagnostic not in result.stderr:
            raise AssertionError(f"unexpected compile failure for {after}\n{result.stderr}")


def decoder_keys():
    ledger = json.loads((ROOT / "docs/architecture/opcodes.json").read_bytes())
    assigned = [row["encoding"] for row in ledger["instructions"]]
    reserved = []
    for group in ledger["reserved"]:
        prefix = group["prefix"]
        # Match main's explicit entries and endpoints of reserved ranges.
        for value in [*group["values"], *(v for pair in group.get("ranges", []) for v in pair)]:
            reserved.append(f"{value:02x}" if prefix is None else f"{prefix:02x}:{value}")
    return assigned, reserved


def test_decoder(build_dir: Path, tmp: Path, goosew: str, bootstrap: str, *, modules=None) -> None:
    assigned, reserved = decoder_keys()
    keys = assigned + reserved
    records = bytearray()
    for i, key in enumerate(keys):
        first, _, sub = key.partition(":")
        data = bytearray.fromhex(first)
        if sub:
            n = int(sub)
            while n >= 128:
                data.append(128 | (n & 127))
                n >>= 7
            data.append(n)
        data.extend(bytes(64))
        records.extend([int(i < len(assigned)), len(data)])
        records.extend(data)
    cases = tmp / "dispatch.bin"
    cases.write_bytes(records)
    elf = build_test(tmp, "decoder", goosew, bootstrap)
    if modules is None:
        modules = sorted(build_dir.glob("wtime-*.wasm"))
    result = run([str(elf), "--allow-files", "/", "--", str(cases), *map(str, modules)], expect=None)
    if result.returncode:
        failures = [keys[int(i)] for i in re.findall(r"opcode mismatch (\d+)", result.stdout)]
        raise AssertionError(f"decoder audit failed for {failures}\n{result.stdout}{result.stderr}")
    print(f"  [PASS] decoder ({len(assigned)} assigned, {len(reserved)} reserved, {len(modules)} modules)")


def test_probe(build_dir: Path, tmp: Path) -> None:
    wat = tmp / "probe.wat"
    wasm = tmp / "probe.wasm"
    wat.write_text("""(module
  (memory (export "mem") 1)
  (global $n (mut i32) (i32.const 0))
  (func (export "inc") (result i32)
    global.get $n i32.const 1 i32.add global.set $n global.get $n)
  (func (export "values") (result i32 i64 f32 f64 v128 funcref externref)
    i32.const -1 i64.const -1 f32.const -0 f64.const -0
    v128.const i64x2 -1 -1 ref.func 0 ref.null extern)
  (func (export "trap") unreachable))""")
    run([str(build_dir / "wtime-conformance"), "encode", str(wat), "-o", str(wasm)])

    def probe(names: str, mode: str = "decoded") -> dict:
        return json.loads(run([str(build_dir / "wtime-probe"), "stable-core", str(wasm),
                               names, "--mode", mode]).stdout)

    values = [
        ("i32", 2**32 - 1), ("i64", 2**64 - 1), ("f32", 2**31), ("f64", 2**63),
        ("v128", 2**128 - 1), ("ref", "nonnull"), ("ref", "null"),
    ]
    for mode in ("decoded", "compact", "portable", "reference"):
        assert probe("inc,inc,values", mode) == {
            "execution_mode": mode, "status": "returned",
            "results": [
                {"name": "inc", "values": [{"type": "i32", "bits": "1"}]},
                {"name": "inc", "values": [{"type": "i32", "bits": "2"}]},
                {"name": "values", "values": [{"type": k, "bits": str(v)} for k, v in values]},
            ],
        }
    assert probe("trap")["trap"] == "Unreachable"
    assert probe("inc,missing")["status"] == "link-error"
    assert probe("mem")["status"] == "host-error"
    assert probe("inc", "unknown")["message"] == "Host: unknown execution mode"
    print("  [PASS] wtime-probe (shared state, bits, mode labels and errors)")


def test_wtime_cli(build_dir: Path, tmp: Path) -> None:
    cli = str(build_dir / "wtime-cli")
    conf = str(build_dir / "wtime-conformance")

    # Help & version
    r = run([cli, "--version"])
    assert r.stdout == "wtime-cli 0.18.60\n", r.stdout
    r = run([cli, "--help"])
    assert "Commands:" in r.stdout, r.stdout

    # Encode CLI .wat fixtures to .wasm using our Goose wtime-conformance encoder!
    add_wasm = tmp / "add.wasm"
    trap_wasm = tmp / "trap.wasm"
    import_wasm = tmp / "import.wasm"
    run([conf, "encode", str(ROOT / "tests/fixtures/cli/add.wat"), "-o", str(add_wasm)])
    run([conf, "encode", str(ROOT / "tests/fixtures/cli/trap.wat"), "-o", str(trap_wasm)])
    run([conf, "encode", str(ROOT / "tests/fixtures/cli/import.wat"), "-o", str(import_wasm)])

    # Check / exports / run on existing CLI fixtures (all export "run")
    assert run([cli, "check", str(add_wasm)]).stdout.strip() == "valid"
    assert run([cli, "exports", str(add_wasm)]).stdout.strip() == "run\tFunc(0)"
    assert run([cli, "run", str(add_wasm), "run"]).stdout.strip() == "I32(42)"

    # Mixed imports retain declaration order while each kind has its own indices.
    mixed = tmp / "mixed.wat"
    mixed.write_text("""(module
      (import "h" "g" (global i64))
      (import "h" "f" (func (param i64)))
      (import "h" "m" (memory 1))
      (import "h" "e" (tag (param i32)))
      (import "h" "t" (table 1 funcref))
      (import "h" "r" (func (result i32)))
      (import "h" "v" (global i32))
      (func (export "run")
        global.get 0 call 0 call 1 table.get 0 drop
        global.get 1 i32.load drop memory.size throw 0))""")
    mixed_wasm = str(mixed.with_suffix(".wasm"))
    run([conf, "encode", str(mixed), "-o", mixed_wasm])
    assert run([cli, "check", mixed_wasm]).stdout.strip() == "valid"
    assert "missing import h.g" in run([cli, "run", mixed_wasm, "run"], expect=1).stderr

    # Report the earliest error in source order and list valid exports by name.
    names = tmp / "names.wat"
    module = tmp / "names.wasm"
    for indices in (range(32), reversed(range(32))):
        aliases = "".join(f'(export "x{i:02}" (func 0))' for i in indices)
        for suffix, error in [
            ("", ""),
            ('(export "x31" (func 1))', "duplicate export"),
            ('(export "bad" (func 1)) (export "x02" (func 0))', "export index out of bounds"),
        ]:
            names.write_text(f"(module (func) {aliases} {suffix})")
            run([conf, "encode", str(names), "-o", str(module)])
            if error:
                assert error in run([cli, "check", str(module)], expect=2).stderr
            else:
                listing = run([cli, "exports", str(module)]).stdout.splitlines()
                assert listing == [f"x{i:02}\tFunc(0)" for i in range(32)]

    # Numeric CLI display preserves the exact bits and the reference decimal tie rule.
    numbers = tmp / "numbers.wat"
    numbers.write_text("""(module
      (func (export "f32") (param f32) (result f32) local.get 0)
      (func (export "f64") (param f64) (result f64) local.get 0)
      (func (export "fail") (result i32) i32.const 5 call 3)
      (func (param i32) (result i32) local.get 0 i32.const 0 i32.div_u))""")
    binary = str(numbers.with_suffix(".wasm"))
    run([conf, "encode", str(numbers), "-o", binary])
    for arg, expected in [
        ("f32:4096193.25", "F32(4096193.3 [0x4a7a0305])"),
        ("f32:-0", "F32(-0 [0x80000000])"),
        ("f64:NaN", "F64(NaN [0x7ff8000000000000])"),
        ("f64:1e-14", "F64(0.00000000000001 [0x3d06849b86a12b9b])"),
    ]:
        assert run([cli, "run", binary, arg[:3], arg]).stdout == expected + "\n"
    for flags in ([], ["--fuel", "100"]):
        err = run([cli, *flags, "run", binary, "fail"], expect=3).stderr
        assert err.endswith("wasm backtrace:\n  0: func[3] (instance 0)\n  1: fail (func 2, instance 0)\n"), err

    # Parameterized 2-arg add(i32, i32) -> i32 module
    add2_wat = tmp / "add2.wat"
    add2_wat.write_text(
        '(module (func (export "add") (param i32 i32) (result i32) local.get 0 local.get 1 i32.add))\n',
        encoding="utf-8",
    )
    add2_wasm = tmp / "add2.wasm"
    run([conf, "encode", str(add2_wat), "-o", str(add2_wasm)])
    assert run([cli, "run", str(add2_wasm), "add", "i32:20", "i32:22"]).stdout.strip() == "I32(42)"

    # Memory64 & table64 example
    mem64 = str(ROOT / "examples/memory64-table64.wasm")
    assert run([cli, "check", mem64]).stdout.strip() == "valid"
    assert run([cli, "exports", mem64]).stdout.strip() == "memory_roundtrip\tFunc(0)\ntable_size\tFunc(1)"
    assert run([cli, "run", mem64, "memory_roundtrip"]).stdout.strip() == "I32(42)"
    assert run([cli, "run", mem64, "table_size"]).stdout.strip() == "I64(1)"

    # Feature profile enforcement: MVP rejects memory64 with exit code 2
    run([cli, "--profile", "mvp", "check", mem64], expect=2)

    # Fuel exhaustion: exit code 5
    run([cli, "--fuel", "1", "run", mem64, "memory_roundtrip"], expect=5)

    # Trap exit code 3
    run([cli, "run", str(trap_wasm), "run"], expect=3)

    # Unlinked import exit code 1 on run, exit code 0 on check/exports
    assert run([cli, "check", str(import_wasm)]).stdout.strip() == "valid"
    run([cli, "run", str(import_wasm), "run"], expect=1)

    # Malformed binary exit code 2
    bad_wasm = tmp / "bad.wasm"
    bad_wasm.write_bytes(b"\x00\x61\x73\x6d\x09\x00\x00\x00")
    run([cli, "check", str(bad_wasm)], expect=2)

    # Branch hints inspection
    hint_wasm = tmp / "hints.wasm"
    # Module: type ()->(), func 0, custom metadata.code.branch_hint (fn 0, off 3, likely), code body
    name = b"metadata.code.branch_hint"
    h_payload = bytes([len(name)]) + name + bytes([1, 0, 1, 3, 1, 1])
    hint_bytes = (
        bytes([0, 97, 115, 109, 1, 0, 0, 0, 1, 4, 1, 96, 0, 0, 3, 2, 1, 0, 0, len(h_payload)])
        + h_payload
        + bytes([10, 10, 1, 8, 0, 65, 0, 4, 64, 1, 11, 11])
    )
    hint_wasm.write_bytes(hint_bytes)
    hr = run([cli, "hints", str(hint_wasm)])
    assert "function=0 offset=3 Likely" in hr.stdout, hr.stdout

    print("  [PASS] wtime-cli")


def test_optimized_execution(build_dir: Path, tmp: Path) -> None:
    cli = str(build_dir / "wtime-cli")
    conf = str(build_dir / "wtime-conformance")
    aot = str(build_dir / "wtime-aot")

    def encode(name: str, wat: str) -> str:
        src = tmp / f"{name}.wat"
        dst = tmp / f"{name}.wasm"
        src.write_text(wat)
        run([conf, "encode", str(src), "-o", str(dst)])
        return str(dst)

    def verify(wasm: str, result: int) -> None:
        run([cli, "check", wasm])
        args = ["run", wasm, "_start"]
        expected = f"I32({result})"
        assert run([cli, *args]).stdout.strip() == expected
        # Metered calls must count individual source instructions.
        assert run([cli, "--fuel", "100000", *args]).stdout.strip() == expected
        run([cli, "--fuel", "3", *args], expect=5)

    # Swap live arguments under a surplus operand and a nested label. Each
    # transfer costs ten instructions and the final invocation costs nine.
    flip = encode("flip", """(module
      (type $step (func (param i32 i32 i32) (result i32)))
      (global $next (mut (ref null $step)) (ref.func $flip))
      (elem declare func $flip)
      (func $flip (export "flip") (type $step)
        local.get 0 if
          i32.const 77
          local.get 0 i32.const 1 i32.sub
          local.get 2 local.get 1
          global.get $next return_call_ref $step
        end
        local.get 1 i32.const 10 i32.mul local.get 2 i32.add)
      (func (export "null") (result i32)
        ref.null $step global.set $next
        i32.const 1 i32.const 2 i32.const 3 call $flip))""")
    args = ["run", flip, "flip", "i32:3", "i32:2", "i32:3"]
    assert run([cli, "--fuel", "39", *args]).stdout.strip() == "I32(32)"
    run([cli, "--fuel", "38", *args], expect=5)
    run([cli, "--fuel", "100", "run", flip, "null"], expect=3)

    # A branch keeps the target arguments and discards intermediate values.
    # Test the taken and untaken paths with a value below the target block.
    for taken, result in [(0, 35), (1, 21)]:
        verify(encode(f"branch_height{taken}", f"""(module
          (func (export "_start") (result i32)
            i32.const 16
            block (result i32)
              i32.const 14 i32.const 5 i32.const {taken} br_if 0
              i32.add
            end
            i32.add))"""), result)

    # The table entries leave different numbers of intermediate operands
    # behind. Include the default path and both ends of the jump table.
    for index, result in [(0, 33), (5, 16), (6, 16)]:
        verify(encode(f"table_height{index}", f"""(module
          (func (export "_start") (result i32) (local i32)
            i32.const 16
            block
              i32.const 17
              block
                i32.const 35 i32.const {index} br_table 0 1 0 1 0 1 1
              end
              local.set 0
            end
            local.get 0 i32.add))"""), result)

    # A constant with nonzero upper bits must survive spilling while all
    # scratch registers hold other values.
    verify(encode("wide_spill", """(module
      (global i64 (i64.const 7))
      (func (export "_start") (result i32)
        i64.const 4294967327
        global.get 0 global.get 0 global.get 0 global.get 0 global.get 0
        block end
        i64.add i64.add i64.add i64.add i64.add
        i64.const 4294967362 i64.eq))"""), 1)

    # The guard writes its condition into a parameter. Returning that
    # parameter is an identity only if it was not overwritten.
    for slot, flag, result in [(0, 0, 0), (1, 0, 37), (1, 1, 52)]:
        verify(encode(f"guard{slot}_{flag}", f"""(module
          (global i32 (i32.const {flag}))
          (func $f (param i32 i32) (result i32)
            block loop
              global.get 0 local.set {slot}
              loop
                local.get {slot} i32.eqz br_if 2
                i32.const 52 return
              end
            end end
            local.get 0)
          (func (export "_start") (result i32)
            i32.const 37 i32.const 5 call $f))"""), result)

    # Both parameters stay live across the branch and the indirect return
    # from a host function. Exercise both paths with the same calculation.
    for boundary, imports, code in [
        ("if", "", "local.get 0 if i32.const 77 i32.const 1 br_if 0 drop end"),
        ("tail", """
          (import "wasi_snapshot_preview1" "args_sizes_get" (func $args (param i32 i32) (result i32)))
          (memory 1)
          (func $wrapper (result i32) i32.const 0 i32.const 4 return_call $args)
        """, "call $wrapper drop"),
    ]:
        wasm = encode(f"live_params_{boundary}", f"""(module {imports}
          (func $f (param i32 i32) (result i32)
            {code}
            local.get 0 local.get 0 i32.add local.get 0 i32.add
            local.get 1 local.get 1 i32.add local.get 1 i32.add i32.add)
          (func (export "_start") (result i32)
            i32.const 1 i32.const 5 call $f))""")
        if not imports:
            verify(wasm, 18)
        else:
            native = tmp / "tail_host.elf"
            run([aot, wasm, "--backend", "x64", "-o", str(native)])
            run([str(native)], expect=18)

    # Read the induction variable on both sides of its update. Cover even
    # and odd trip counts, first-step wrap, overshoot, and a single iteration.
    for width, start, stride, bound in [(32, 1, 3, 14), (64, 4, 2, 15), (64, -1, 1, 4), (32, 9, 2, 4)]:
        index, before, after = start, 0, 0
        while True:
            before += index
            index = (index + stride) % (1 << width)
            after -= index
            if index >= bound:
                break
        t = f"i{width}"
        wasm = encode(f"steps{width}_{bound}", f"""(module
          (func (export "_start") (result i32)
            (local $i {t}) (local $before {t}) (local $after {t})
            (local.set $i ({t}.const {start}))
            (loop $again
              (local.set $before ({t}.add (local.get $before) (local.get $i)))
              (local.set $i ({t}.add (local.get $i) ({t}.const {stride})))
              (local.set $after ({t}.sub (local.get $after) (local.get $i)))
              (br_if $again ({t}.lt_u (local.get $i) ({t}.const {bound}))))
            (i32.and ({t}.eq (local.get $i) ({t}.const {index}))
              (i32.and ({t}.eq (local.get $before) ({t}.const {before}))
                       ({t}.eq (local.get $after) ({t}.const {after}))))))""")
        verify(wasm, 1)

    verify(encode("recursion", """(module
      (func $choose (param $n i32) (result i32)
        (if (result i32) (i32.le_s (local.get $n) (i32.const 0))
          (then (i32.const 1))
          (else (i32.add (call $choose (i32.sub (local.get $n) (i32.const 2)))
                         (call $choose (i32.sub (local.get $n) (i32.const 3)))))))
      (func (export "_start") (result i32) (call $choose (i32.const 8))))"""), 12)

    # Unaligned accesses overlap two words. An unsupported callee reached
    # transitively must force fallback before guest side effects begin.
    verify(encode("memory", """(module (memory 1)
      (func $roundtrip (param $i i32) (result i32)
        (i32.store (local.get $i) (i32.add (local.get $i) (i32.const 27)))
        (i32.add (i32.const 12) (i32.load (local.get $i))))
      (func (export "_start") (result i32) (call $roundtrip (i32.const 3))))"""), 42)
    verify(encode("fallback", """(module (memory 1)
      (func (export "_start") (result i32) (call $a))
      (func $a (result i32) (call $b))
      (func $b (result i32) (memory.size)))"""), 1)
    grow = encode("grow", """(module (memory 1)
      (func (export "grow") (result i32)
        (i32.store (i32.const 3) (i32.const 42))
        (drop (memory.grow (i32.const 16)))
        (i32.load (i32.const 3))))""")
    assert run([cli, "run", grow, "grow"]).stdout.strip() == "I32(42)"

    # memory.size prevents whole-function lowering. A fuel limit reached
    # inside the loop must not be bypassed by its cached register code.
    region = encode("region", """(module (memory 1)
      (func (export "sum") (result i32) (local $i i32)
        (local.set $i (memory.size))
        (block $done (loop $again
          (br_if $done (i32.ge_u (local.get $i) (i32.const 100)))
          (local.set $i (i32.add (local.get $i) (i32.const 1)))
          (br $again)))
        (local.get $i)))""")
    for flags in ([], ["--fuel", "10000"]):
        assert run([cli, *flags, "run", region, "sum"]).stdout.strip() == "I32(100)"
    run([cli, "--fuel", "30", "run", region, "sum"], expect=5)

    # Non-divisible ranges, both counter updates, and every opener/end.
    for wrapped in (False, True):
        for tee in (False, True):
            update = "local.set $i local.get $i"
            if tee:
                update = "local.tee $i"
            body = f"""loop
              local.get $s local.get $i i32.add local.set $s
              local.get $i i32.const 3 i32.add {update}
              i32.const 11 i32.lt_u br_if 0
            end"""
            if wrapped:
                body = f"block {body} end"
            counted = encode(f"counted_{wrapped}_{tee}", f"""(module (memory 1)
              (func (export "sum") (result i32) (local $i i32) (local $s i32)
                memory.size local.set $i {body} local.get $s))""")
            cost = 6 + 2 * wrapped + 4 * (12 - tee)
            args = ["run", counted, "sum"]
            for flags in ([], ["--fuel", str(cost)]):
                assert run([cli, *flags, *args]).stdout.strip() == "I32(22)"
            run([cli, "--fuel", str(cost - 1), *args], expect=5)

    # Clang uses both a decrementing count and bound != (index += step).
    # In either case the memory pointer advances independently.
    clang = encode("clang_loops", """(module (memory 1)
      (data (i32.const 0) "\\01\\00\\00\\00\\02\\00\\00\\00\\03\\00\\00\\00\\04\\00\\00\\00\\05\\00\\00\\00\\06")
      (func (export "paint") (param $p i32) (param $n i32) (result i32)
        loop
          local.get $p i32.const 37 i32.store
          local.get $p i32.const 4 i32.add local.set $p
          local.get $n i32.const 1 i32.sub local.tee $n br_if 0
        end i32.const 8 i32.load)
      (func (export "sum") (param $n i32) (result i32) (local $i i32) (local $p i32) (local $s i32)
        loop
          local.get $p i32.load local.get $p i32.const 4 i32.add i32.load
          i32.add local.get $s i32.add local.set $s
          local.get $p i32.const 8 i32.add local.set $p
          local.get $n local.get $i i32.const 2 i32.add local.tee $i i32.ne br_if 0
        end local.get $s)
      (func (export "changing") (param $n i32) (result i32) (local $i i32)
        loop
          i32.const 2 local.set $n
          local.get $n local.get $i i32.const 2 i32.add local.tee $i i32.ne br_if 0
        end local.get $i))""")
    for args, cost, result in [
        (["paint", "i32:0", "i32:3"], 5 + 3 * 12, 37),
        (["sum", "i32:6"], 4 + 3 * 21, 21),
        (["changing", "i32:6"], 4 + 9, 2),
    ]:
        call = ["run", clang, *args]
        assert run([cli, "--fuel", str(cost), *call]).stdout.strip() == f"I32({result})"
        run([cli, "--fuel", str(cost - 1), *call], expect=5)
    trap = ["run", clang, "paint", "i32:65532", "i32:2"]
    run([cli, "--fuel", "15", *trap], expect=5)
    run([cli, "--fuel", "16", *trap], expect=3)
    run([cli, "--fuel", "100", "run", clang, "sum", "i32:5"], expect=5)

    # Read populated chunks on either side of a hole. memory.size keeps
    # whole-function lowering out of this local loop test.
    scan = encode("sparse_scan", """(module (memory 17)
      (func (export "sum") (result i32) (local $i i32) (local $s i32)
        memory.size drop
        i32.const 0 i32.const 29 i32.store
        i32.const 131072 i32.const 13 i32.store
        loop
          local.get $s local.get $i i32.load i32.add local.set $s
          local.get $i i32.const 4 i32.add local.set $i
          local.get $i i32.const 131073 i32.lt_u br_if 0
        end local.get $s))""")
    cost = 12 + 32769 * 13
    for flags in ([], ["--fuel", str(cost)]):
        assert run([cli, *flags, "run", scan, "sum"]).stdout.strip() == "I32(42)"
    run([cli, "--fuel", str(cost - 1), "run", scan, "sum"], expect=5)

    # The store address comes from below its value on the operand stack.
    # An extra write to the counter invalidates the fixed trip count.
    for extra, steps, result in [("", 4, 17), ("local.get 0 i32.const 4 i32.add local.set 0", 2, 0)]:
        stores = encode(f"stored_{steps}", f"""(module (memory 1)
          (func (export "run") (result i32) (local i32)
            loop
              local.get 0 local.get 0 i32.const 5 i32.add i32.store
              {extra}
              local.get 0 i32.const 4 i32.add local.set 0
              local.get 0 i32.const 16 i32.lt_u br_if 0
            end i32.const 12 i32.load))""")
        cost = 5 + steps * (13 + 4 * bool(extra))
        args = ["run", stores, "run"]
        assert run([cli, "--fuel", str(cost), *args]).stdout.strip() == f"I32({result})"
        run([cli, "--fuel", str(cost - 1), *args], expect=5)

    # An out-of-bounds second load must trap only if its own fuel is paid.
    oob = encode("bounded_scan", """(module (memory 1)
      (func (export "sum") (result i32) (local $i i32) (local $s i32)
        i32.const 65532 local.set $i
        loop
          local.get $s local.get $i i32.load i32.add local.set $s
          local.get $i i32.const 4 i32.add local.set $i
          local.get $i i32.const 65540 i32.lt_u br_if 0
        end local.get $s))""")
    run([cli, "--fuel", "18", "run", oob, "sum"], expect=5)
    run([cli, "--fuel", "19", "run", oob, "sum"], expect=3)

    # Reject malformed bodies in both streaming metadata commands and full decode.
    invalid = encode("bad_types", """(module (func (result i64) (i32.const 42)))""")
    for command in ["check", "exports", "hints"]:
        run([cli, command, invalid], expect=2)
    print("  [PASS] optimized CLI, source interpreter and native x64 execution")


def test_wtime_conformance(build_dir: Path, tmp: Path) -> None:
    conf = str(build_dir / "wtime-conformance")
    r = run(
        [
            conf,
            "run",
            str(ROOT / "tests/fixtures/conformance/scalar.wast"),
            str(ROOT / "tests/fixtures/conformance/core_suite.wast"),
            str(ROOT / "tests/fixtures/conformance/store_calls.wast"),
            str(ROOT / "tests/fixtures/conformance/thread.wast"),
            str(ROOT / "tests/fixtures/conformance/worker_notify.wast"),
            str(ROOT / "tests/fixtures/conformance/literals.wast"),
            str(ROOT / "tests/fixtures/conformance/vectors_tables.wast"),
            str(ROOT / "tests/fixtures/conformance/type_identity.wast"),
            str(ROOT / "tests/fixtures/conformance/instances_arrays.wast"),
            str(ROOT / "tests/fixtures/interactions/exact-compact.wast"),
            str(ROOT / "tests/fixtures/interactions/captured-descriptor.wast"),
            str(ROOT / "tests/fixtures/interactions/shared-wide-simd.wast"),
            str(ROOT / "tests/fixtures/interactions/opcode-coverage.wast"),
        ]
    )
    assert "failed=0 unsupported=0" in r.stdout, r.stdout
    # Force indexed lookup, partial replacement in reverse order and a late miss.
    script = tmp / "link-batches.wast"
    modules = []
    expected = {}
    for group, names, base in (("x", range(96), 0), ("y", range(96), 100), ("x", range(120, 23, -1), 200)):
        fields = []
        for i in names:
            expected[group, i] = base + i
            fields.append(f'(func (export "f{i}") (result i32) i32.const {base + i})')
        modules.append("(module " + "".join(fields) + f')(register "{group}")')
    imports = "".join(f'(import "{g}" "f{i}" (func (result i32)))' for g, i in expected)
    exports = "".join(f'(export "g{i}" (func {i}))' for i in range(len(expected)))
    modules.append(f"(module {imports}{exports})")
    for i, value in enumerate(expected.values()):
        modules.append(f'(assert_return (invoke "g{i}") (i32.const {value}))')
    modules.append(f'(assert_unlinkable (module {imports}(import "y" "f120" (func))) "unknown import")')
    script.write_text("\n".join(modules))
    result = run([conf, "run", str(script)])
    assert f"passed={len(expected) + 1} failed=0 unsupported=0" in result.stdout, result.stdout

    # Worker failures must be merged even without an explicit join.
    worker = tmp / "failed_worker.wast"
    worker.write_text("""(module)
      (thread $t (module (func (export "x") (result i32) i32.const 1))
        (assert_return (invoke "x") (i32.const 2)))
    """)
    result = run([conf, "run", str(worker)], expect=1)
    assert "total: passed=0 failed=1 unsupported=0" in result.stdout, result.stdout
    # MVP index-form elements are legal even though explicit ref.func is
    # unavailable. Only the historical corpus enables mutable exports.
    strict = tmp / "strict.wast"
    strict.write_text("""(module
      (type $f (func (result i32)))
      (func $answer (type $f) i32.const 42)
      (table funcref (elem $answer))
      (func (export "call") (result i32) i32.const 0 call_indirect (type $f)))
    (assert_return (invoke "call") (i32.const 42))
    (module (global (export "g") (mut i32) (i32.const 0)))
    """)
    result = run([conf, "run", "--profile", "mvp", str(strict)], expect=1)
    assert "total: passed=1 failed=1 unsupported=0 setup=1" in result.stdout, result.stdout
    assert "FAIL line 7: compile module: DisabledFeature: instruction feature disabled" in result.stderr, result.stderr
    historical = tmp / "mvp" / "historical.wast"
    historical.parent.mkdir()
    historical.write_text(strict.read_text() + """
    (module (func (export "nan") (result f32) (f32.const nan)))
    (assert_return_canonical_nan (invoke "nan"))
    (assert_trap (invoke "nan") "unreachable")
    (assert_invalid (module (func)) "type mismatch")
    """)
    result = run([conf, "run", "--profile", "mvp", str(historical)], expect=1)
    assert "total: passed=2 failed=2 unsupported=0 setup=3" in result.stdout, result.stdout
    assert "compatibility_assertions" not in result.stdout
    # The harness itself must reject false positives, especially when
    # the encoder fails before a validation assertion reaches the engine.
    negative = tmp / "wrong_expectations.wast"
    negative.write_text("""(module
      (func (export "trap") unreachable)
      (func (export "identity") (param externref) (result externref) local.get 0)
      (func (export "vector") (result v128) v128.const f64x2 nan:0x8000000000001 -0)
      (func (export "signal") (result f32) (f32.const nan:0x1)))
    (assert_return (invoke "identity" (ref.extern 2)) (ref.extern 3))
    (assert_return (invoke "vector") (v128.const f64x2 nan:canonical -0))
    (assert_return (invoke "vector") (v128.const f64x2 nan:arithmetic 0))
    (assert_trap (invoke "trap") "integer overflow")
    (assert_return (invoke "signal") (f32.const nan:arithmetic))
    (assert_invalid (module binary "\\00") "type mismatch")
    (assert_malformed (module (func (result i32))) "bad binary")
    (unknown_directive)
    """)
    rejected = run([conf, "run", str(negative)], expect=1)
    assert "total: passed=0 failed=7 unsupported=1 setup=1" in rejected.stdout, rejected.stdout
    # Array destinations and data sources can produce the same public
    # error. Only assertions naming the failing operand should pass.
    bounds = tmp / "array_bounds.wast"
    bounds.write_text("""(module
      (type $a (array (mut i8)))
      (data $d "x")
      (func (export "init") (param i32 i32)
        (array.init_data $a $d (array.new_default $a (i32.const 1))
          (local.get 0) (local.get 1) (i32.const 1))))
    (assert_trap (invoke "init" (i32.const 1) (i32.const 0)) "out of bounds array access")
    (assert_trap (invoke "init" (i32.const 0) (i32.const 1)) "out of bounds memory access")
    """)
    result = run([conf, "run", str(bounds)])
    assert "total: passed=2 failed=0 unsupported=0 setup=1" in result.stdout, result.stdout
    bounds.write_text(bounds.read_text().replace("(local.get 0) (local.get 1)", "(local.get 1) (local.get 0)"))
    result = run([conf, "run", str(bounds)], expect=1)
    assert "total: passed=0 failed=2 unsupported=0 setup=1" in result.stdout, result.stdout
    print(f"  [PASS] wtime-conformance ({r.stdout.strip().splitlines()[-1]})")


def test_typed_callbacks(aot: str, conf: str, tmp: Path) -> None:
    wasm = tmp / "typed-callbacks.wasm"
    run([conf, "encode", str(ROOT / "tests/fixtures/aot/typed-callbacks.wat"), "-o", str(wasm)])
    lib = tmp / "typed.so"
    args = [aot, str(wasm), "--backend", "x64", "-o", str(lib)]
    assert "mix" in run(args, expect=4).stderr
    assert "write" in run([*args, "--cdylib"], expect=4).stderr
    run([*args, "--typed-callbacks"], expect=2)
    run(["env", "WTIME_AOT_DIRECT_EXPORTS=1", *args, "--cdylib", "--typed-callbacks"], expect=2)
    for backend in ("aarch64", "c"):
        run([aot, str(wasm), "--backend", backend, "--cdylib", "--typed-callbacks", "-o", str(lib)], expect=2)
    assert not lib.exists()
    run([*args, "--cdylib", "--typed-callbacks"])
    api = ctypes.CDLL(lib)
    assert not hasattr(api, "wtime_aot_new")
    ptr, byte, word = ctypes.c_void_p, ctypes.c_uint8, ctypes.c_uint64
    out = ctypes.POINTER(word)
    error = ctypes.POINTER(byte)
    api.wtime_aot_import_manifest_v1.argtypes = [ctypes.POINTER(ptr)]
    api.wtime_aot_import_manifest_v1.restype = ctypes.c_size_t
    manifest = b"5:goose5:writeIi>;3:env3:mixIIIIIIII>I;3:env5:scalefFi>F;"
    data = ptr()
    size = api.wtime_aot_import_manifest_v1(ctypes.byref(data))
    assert ctypes.string_at(data, size) == manifest
    api.wtime_aot_new_typed_v1.argtypes = [ptr, ptr, word, error, ptr, word]
    api.wtime_aot_new_typed_v1.restype = ptr
    api.wtime_aot_active_mem_data.argtypes = [ptr, ctypes.POINTER(ptr), out]
    api.wtime_aot_active_mem_data.restype = None
    api.wtime_aot_active_reserve_v1.argtypes = [ptr, word, word, out, error]
    api.wtime_aot_call_export.argtypes = [ptr, ptr, word, word, out, error]
    api.wtime_aot_drop.argtypes = [ptr]
    api.wtime_aot_drop.restype = None
    seen = []
    reject = False

    @ctypes.CFUNCTYPE(ctypes.c_int, ptr, ptr, ctypes.c_uint32, out, word, out)
    def host(user, active, index, args, count, result):
        seen.append((user, index, args[:count]))
        if index == 0:
            addr, length, offset, trap = ptr(), word(), word(), byte()
            status = api.wtime_aot_active_reserve_v1(active, 1 << 33, 17, ctypes.byref(offset), ctypes.byref(trap))
            api.wtime_aot_active_mem_data(active, ctypes.byref(addr), ctypes.byref(length))
            seen.append((status, offset.value, length.value, ctypes.string_at(addr.value + 42, 5)))
        result[0] = 0xFEDCBA9876543210
        return int(reject)

    trap = byte()
    for fn, expected in [(None, manifest), (host, None), (host, manifest[:-1]),
                         (host, manifest.replace(b"mix", b"foo")), (host, manifest.replace(b"Ii", b"II"))]:
        trap.value = 0
        assert not api.wtime_aot_new_typed_v1(7, fn, 2, ctypes.byref(trap), expected, len(expected or manifest))
        assert trap.value == 19 and not seen
    ctx = api.wtime_aot_new_typed_v1(7, host, 2, ctypes.byref(trap), manifest, size)
    assert ctx and seen == [(7, 0, [42, 5]), (0, (1 << 33) + 17, 131072, b"hello")], seen
    from aot_library import call_export
    reject = True
    assert call_export(api, ctx, b"mix", 1) == (2, 19)
    reject = False
    assert call_export(api, ctx, b"mix", 1 << 60) == (0, 0xFEDCBA9876543210)
    assert seen[-1] == (7, 1, [1 << 60, 2, 3, 4, 5, 6, 7, (1 << 64) - 1])
    assert call_export(api, ctx, b"scale", 0) == (0, 0xFEDCBA9876543210)
    assert seen[-1] == (7, 2, [0x80000000, 0x3FF8000000000000, 0xFFFFFFFF])
    api.wtime_aot_drop(ctx)
    # A legacy cache hit must never supply a library with a different constructor.
    source = tmp / "scalar-import.wat"
    source.write_text('(module (import "env" "f" (func (param i64))) (memory 1))')
    run([conf, "encode", str(source), "-o", str(wasm)])
    build = [aot, "build", str(wasm), "--cache", str(tmp / "typed-cache"), "--backend", "x64", "--cdylib"]
    legacy = run(build).stdout.strip()
    typed = run([*build, "--typed-callbacks"]).stdout.strip()
    assert legacy != typed and run([*build, "--typed-callbacks"]).stdout.strip() == typed
    assert hasattr(ctypes.CDLL(legacy), "wtime_aot_new")
    assert hasattr(ctypes.CDLL(typed), "wtime_aot_new_typed_v1")
    for signature in ("(param externref)", "(param v128)", "(result i32 i64)", "(param " + "i64 " * 65 + ")"):
        source.write_text(f'(module (import "env" "f" (func {signature})))')
        run([conf, "encode", str(source), "-o", str(wasm)])
        assert "unsupported signature" in run([*args, "--cdylib", "--typed-callbacks"], expect=4).stderr
    print("  [PASS] typed x64 callbacks, binding validation, memory64 reserve and trap recovery")


def test_wtime_aot(build_dir: Path, tmp: Path) -> None:
    aot = str(build_dir / "wtime-aot")
    conf = str(build_dir / "wtime-conformance")

    test_typed_callbacks(aot, conf, tmp)

    # The example is a library. Give the roundtrip function a command
    # export to exercise the same memory64 code in a standalone program.
    mem64_elf = tmp / "mem64_native"
    example = ROOT / "examples/memory64-table64.wasm"
    rejection = run([aot, str(example), "--backend", "x64", "-o", str(mem64_elf)], expect=4)
    assert "requires an exported `_start` function or start section" in rejection.stderr
    source = tmp / "command-memory64.wat"
    source.write_text(example.with_suffix(".wat").read_text().replace(
        '(export "memory_roundtrip")', '(export "memory_roundtrip") (export "_start")'))
    module = source.with_suffix(".wasm")
    run([conf, "encode", str(source), "-o", str(module)])
    run([aot, str(module), "--backend", "x64", "-o", str(mem64_elf)])
    run([str(mem64_elf)], expect=42)

    # 2. Compile a looping Fibonacci Wasm module -> native x86-64 ELF and execute it natively!
    fib_wat = tmp / "fib.wat"
    fib_wat.write_text(
        """(module
  (func $fib (param $n i32) (result i32)
    (local $a i32) (local $b i32) (local $tmp i32)
    (local.set $a (i32.const 0))
    (local.set $b (i32.const 1))
    (block $done
      (loop $lp
        (br_if $done (i32.eqz (local.get $n)))
        (local.set $tmp (i32.add (local.get $a) (local.get $b)))
        (local.set $a (local.get $b))
        (local.set $b (local.get $tmp))
        (local.set $n (i32.sub (local.get $n) (i32.const 1)))
        (br $lp)))
    (local.get $a))
  (func (export "_start") (result i32)
    (call $fib (i32.const 10))))
""",
        encoding="utf-8",
    )
    fib_wasm = tmp / "fib.wasm"
    fib_elf = tmp / "fib_native"
    run([conf, "encode", str(fib_wat), "-o", str(fib_wasm)])
    run([aot, str(fib_wasm), "--backend", "x64", "-o", str(fib_elf)])
    run([str(fib_elf)], expect=55)

    # Keep a live accumulator across normal calls, then unwind through the
    # same loop to an outer handler. A lost exception or local changes the exit.
    tagged = tmp / "tagged.wat"
    tagged.write_text("""(module
      (tag $done (param i32))
      (func $step (param i32) (result i32)
        local.get 0 i32.const 5 i32.eq
        if i32.const 12 throw $done end
        local.get 0 i32.const 3 i32.mul)
      (func $sum (param i32) (result i32) (local i32)
        loop $again
          local.get 1 local.get 0 call $step i32.add local.set 1
          local.get 0 i32.const 1 i32.sub local.tee 0 br_if $again
        end
        local.get 1)
      (func (export "_start") (result i32)
        i32.const 4 call $sum
        (block $caught (result i32)
          (try_table (catch $done $caught) (drop (call $sum (i32.const 5))))
          unreachable)
        i32.add))""", encoding="utf-8")
    tagged_wasm = tagged.with_suffix(".wasm")
    tagged_elf = tagged.with_suffix("")
    run([conf, "encode", str(tagged), "-o", str(tagged_wasm)])
    run([aot, str(tagged_wasm), "--backend", "x64", "-o", str(tagged_elf)])
    run([str(tagged_elf)], expect=42)

    # The caller and callee both use a hot vector local. A throw skips the
    # normal register reload, but the caller must still see its last writes.
    # Stack values 5 and 3 survive only when below the chosen catch target.
    nested = tmp / "nested-handlers.wat"
    nested.write_text("""(module
      (type $step (func (param i32) (result i32)))
      (tag $inner (param i32))
      (tag $outer (param i32))
      (table 1 funcref)
      (elem (i32.const 0) $step)
      (func $step (type $step) (local $v v128)
        i32.const 21 i32x4.splat local.set $v
        local.get 0 i32.const 1 i32.eq
        if local.get $v i32x4.extract_lane 1 throw $inner end
        local.get 0 i32.const 2 i32.eq
        if local.get $v i32x4.extract_lane 2 throw $outer end
        i32.const 1)
      (func $probe (param $mode i32) (result i32) (local $i i32) (local $v v128)
        i32.const 5
        block $outside (result i32)
          try_table (result i32) (catch $outer $outside)
            i32.const 3
            block $inside (result i32)
              try_table (result i32) (catch $inner $inside)
                loop $again
                  local.get $v i32.const 3 i32x4.splat i32x4.add local.set $v
                  local.get $i i32.const 1 i32.add local.tee $i
                  i32.const 4 i32.lt_u br_if $again
                end
                i32.const 7
                local.get $mode i32.const 2 i32.eq
                if (result i32)
                  local.get $mode i32.const 0 call_indirect (type $step)
                else
                  local.get $mode call $step
                end
                i32.add
              end
            end
            i32.add
          end
        end
        i32.add local.get $i i32.add local.get $v i32x4.extract_lane 3 i32.add)
      (func (export "_start") (result i32)
        i32.const 0 call $probe i32.const 32 i32.ne if unreachable end
        i32.const 1 call $probe i32.const 45 i32.ne if unreachable end
        i32.const 2 call $probe))""", encoding="utf-8")
    nested_wasm = nested.with_suffix(".wasm")
    nested_elf = nested.with_suffix("")
    run([conf, "encode", str(nested), "-o", str(nested_wasm)])
    run([aot, str(nested_wasm), "--backend", "x64", "-o", str(nested_elf)])
    run([str(nested_elf)], expect=42)

    # Reuse the cross-architecture fixtures for repeated throws, mixed
    # vector payloads, indirect calls and catch_all_ref followed by throw_ref.
    for name in ("exception-slabs", "exception-rethrow"):
        module = ROOT / "tests/fixtures/precompiled" / f"{name}.wasm"
        run([aot, str(module), "--backend", "x64", "-o", str(tmp / name)])
        run([str(tmp / name)], expect=42)

    # A rejected constructor jumps into the shared drop body after its
    # public entry checks. Shortened branches must move that target too.
    limited = tmp / "limited.wat"
    limited.write_text("(module (memory 2) (tag (param i32)))", encoding="utf-8")
    limited_wasm = limited.with_suffix(".wasm")
    limited_so = limited.with_suffix(".so")
    run([conf, "encode", str(limited), "-o", str(limited_wasm)])
    run([aot, str(limited_wasm), "--backend", "x64", "--cdylib", "-o", str(limited_so)])
    create = ctypes.CDLL(str(limited_so)).wtime_aot_new
    create.argtypes = [ctypes.c_void_p, ctypes.c_void_p, ctypes.c_uint64, ctypes.POINTER(ctypes.c_uint8)]
    create.restype = ctypes.c_void_p
    trap = ctypes.c_uint8()
    assert create(None, None, 1, ctypes.byref(trap)) is None and trap.value == 11

    # 3. Compile a WASI fd_write hello-world module -> native x86-64 ELF and execute it natively!
    wasi_wat = tmp / "wasi_hello.wat"
    wasi_wat.write_text(
        """(module
  (import "wasi_snapshot_preview1" "fd_write" (func $fd_write (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "proc_exit" (func $proc_exit (param i32)))
  (memory (export "memory") 1)
  (data (i32.const 16) "hello from goose wtime-aot!\\n")
  (func (export "_start")
    (i32.store (i32.const 0) (i32.const 16))
    (i32.store (i32.const 4) (i32.const 28))
    (drop (call $fd_write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 8)))
    (call $proc_exit (i32.const 0))))
""",
        encoding="utf-8",
    )
    wasi_wasm = tmp / "wasi_hello.wasm"
    wasi_elf = tmp / "wasi_hello_native"
    run([conf, "encode", str(wasi_wat), "-o", str(wasi_wasm)])
    run([aot, str(wasi_wasm), "--backend", "x64", "-o", str(wasi_elf)])
    r_hello = run([str(wasi_elf)], expect=0)
    assert r_hello.stdout == "hello from goose wtime-aot!\n", repr(r_hello.stdout)

    # Verify a standalone cached executable, including both conversion
    # trap kinds. The copy must preserve the overlapping source bytes.
    from check_run_limits import encode
    for value, reason in (("nan", "invalid integer conversion"), ("inf", "integer overflow")):
        scalar = encode(conf, tmp, '(memory 1) (data (i32.const 0) "ABCDE")',
                        "i32.const 1 i32.const 0 i32.const 4 memory.copy "
                        "i32.const 1 i32.load i32.const 0x44434241 i32.ne if unreachable end "
                        "f32.const -0.5 f32.nearest i32.reinterpret_f32 i32.const 0x80000000 i32.ne if unreachable end "
                        f"f64.const {value} i64.trunc_f64_u drop")
        path = run([aot, "build", str(scalar), "--backend", "x64", "--cache", str(tmp / "scalar-cache")]).stdout.strip()
        result = run([path], expect=1)
        assert result.stderr == f"Trap: {reason}\n", result

    # Only the temporary C API linker resolves its native operations.
    # Standalone builds reject private imports. The compatibility
    # library wrapper still gets the ordinary unknown-import stub.
    private = tmp / "private"
    private_wat = tmp / "private.wat"
    private_wasm = tmp / "private.wasm"
    private_so = tmp / "private.so"
    private_wat.write_text("""(module
      (import "env" "wt_c_alloc" (func $alloc (param i64) (result i64)))
      (func (export "_start") (result i32)
        (i64.ne (call $alloc (i64.const 64)) (i64.const 0))))""")
    run([conf, "encode", str(private_wat), "-o", str(private_wasm)])
    refused = run([aot, str(private_wasm), "--backend", "x64", "-o", str(private)], expect=4)
    assert 'standalone executable import "env"::"wt_c_alloc"' in refused.stderr
    assert not private.exists()
    direct = ["env", "WTIME_AOT_DIRECT_EXPORTS=1", aot]
    run([*direct, str(private_wasm), "--backend", "x64", "--cdylib", "-o", str(private_so)])
    assert ctypes.CDLL(str(private_so))._start() == 0

    # A vector crosses a Wasm call, local slots and a three-slot return.
    # Trap exit must flush timing data even when guest clocks are denied.
    standalone_wat = tmp / "standalone.wat"
    standalone_wasm = tmp / "standalone.wasm"
    standalone = tmp / "standalone"
    timing = tmp / "timing data.json"
    standalone_wat.write_text("""(module
      (import "goose" "print_i64" (func $print (param i64)))
      (import "goose" "newline" (func $nl))
      (import "env" "gs_os_clock_ns" (func $clock (result i64)))
      (func $sum (param i64 v128 i64) (result v128 i64)
        (local v128)
        local.get 1 local.get 2 i64x2.splat i64x2.add local.set 3
        local.get 3 local.get 0)
      (func (export "_start")
        i64.const -1 v128.const i64x2 11 31 i64.const 11 call $sum
        call $print call $nl
        i64x2.extract_lane 1 call $print call $nl
        call $clock call $print call $nl
        i32.const 5 i32.const 0 i32.div_u drop))""")
    run([conf, "encode", str(standalone_wat), "-o", str(standalone_wasm)])
    run([aot, str(standalone_wasm), "--backend", "x64", "-o", str(standalone)])
    result = run([str(standalone), "--no-clock", "--timing-json", str(timing)], expect=1)
    assert result.stdout == "-1\n42\n0\n", result.stdout
    assert result.stderr == "Trap: integer divide by zero\n", result.stderr
    report = json.loads(timing.read_text())
    assert report["engine_total_ns"] == report["compile_instantiate_ns"] + report["start_function_ns"]

    # A byte-sized memory can end in the middle of a host page.
    guest = ROOT / "tests/fixtures/c-api/byte-pages.wat"
    run([conf, "encode", str(guest), "-o", str(standalone_wasm)])
    for flags in ([], ["--guard-pages"]):
        run([aot, str(standalone_wasm), "--backend", "x64", *flags, "-o", str(standalone)])
        result = run([str(standalone)], expect=1)
        assert result.stderr == "Trap: out of bounds\n", result.stderr

    # A narrow atomic needs only its access alignment. Report misalignment
    # separately from an aligned access beyond the last byte.
    for address, error in [(2, ""), (1, "Trap: unaligned atomic\n"), (65536, "Trap: out of bounds\n")]:
        standalone_wat.write_text(f"""(module (memory 1 1 shared)
          (func (export "_start") i32.const {address} i64.atomic.load16_u drop))""")
        run([conf, "encode", str(standalone_wat), "-o", str(standalone_wasm)])
        run([aot, str(standalone_wasm), "--backend", "x64", "-o", str(standalone)])
        result = run([str(standalone)], expect=1 if error else 0)
        assert result.stderr == error, (address, result.stderr)

    # 4. Compile --backend x64 --cdylib (.so) and dlopen it in-process with ctypes!
    # Also verifies persistent globals, linear memory, and active data segments across calls.
    add_so_wat = tmp / "add_so.wat"
    add_so_wat.write_text(
        """(module
  (memory 1 2)
  (func (export "grow") (param i32) (result i32) local.get 0 memory.grow)
  (func (export "last") (result i32)
    i32.const 131068 i32.const 42 i32.store
    i32.const 131068 i32.load)
  (data (i32.const 0) "Hi")
  (global $acc (mut i32) (i32.const 10))
  (func (export "wide") (param i64 i64 i64 i64 i64 i64 i64 i64 i64 i64) (result i64)
    local.get 0
    local.get 1 i64.const 2 i64.mul i64.add
    local.get 2 i64.const 3 i64.mul i64.add
    local.get 3 i64.const 4 i64.mul i64.add
    local.get 4 i64.const 5 i64.mul i64.add
    local.get 5 i64.const 6 i64.mul i64.add
    local.get 6 i64.const 7 i64.mul i64.add
    local.get 7 i64.const 8 i64.mul i64.add
    local.get 8 i64.const 9 i64.mul i64.add
    local.get 9 i64.const 10 i64.mul i64.add)
  (func (export "add") (param i32 i32) (result i32)
    local.get 0 local.get 1 i32.add)
  (func (export "bump") (param i32) (result i32)
    global.get $acc local.get 0 i32.add
    global.set $acc
    i32.const 8 global.get $acc i32.store
    i32.const 8 i32.load)
  (func (export "read_hi") (result i32)
    i32.const 0 i32.load16_u))
""",
        encoding="utf-8",
    )
    add_wasm = tmp / "add_so.wasm"
    add_so = tmp / "libadd_aot.so"
    run([conf, "encode", str(add_so_wat), "-o", str(add_wasm)])
    run([*direct, str(add_wasm), "--backend", "x64", "--cdylib", "-o", str(add_so)])
    from aot_library import check_protocol
    cache_args = ["build", str(add_wasm), "--backend", "x64", "--cdylib", "--cache", str(tmp / "shared")]
    legacy = run([*direct, *cache_args]).stdout.strip()
    protocol = run([aot, *cache_args]).stdout.strip()
    assert legacy != protocol and ctypes.CDLL(legacy).add(20, 22) == 42
    check_protocol(Path(protocol))
    lib = ctypes.CDLL(str(add_so))
    lib.wtime_aot_abi_version.restype = ctypes.c_uint32
    assert lib.wtime_aot_abi_version() == 1  # Library Protocol v1 under ABI 8
    lib.add.argtypes = [ctypes.c_int32, ctypes.c_int32]
    lib.add.restype = ctypes.c_int32
    assert lib.add(20, 22) == 42
    lib.bump.argtypes = [ctypes.c_int32]
    lib.bump.restype = ctypes.c_int32
    assert lib.bump(5) == 15
    assert lib.bump(27) == 42
    lib.read_hi.restype = ctypes.c_int32
    assert lib.read_hi() == (ord("H") | (ord("i") << 8))

    # dlopen only needs program headers. A normal C link also needs the
    # section table, including the relation between .dynsym and .dynstr.
    consumer = tmp / "linked.c"
    consumer.write_text("""#include <stdint.h>
extern uint32_t wtime_aot_abi_version(void);
extern int32_t add(int32_t, int32_t);
extern int32_t bump(int32_t);
extern int32_t read_hi(void);
extern int64_t wide(int64_t, int64_t, int64_t, int64_t, int64_t,
                    int64_t, int64_t, int64_t, int64_t, int64_t);
int main(void) {
    /* Check all six integer registers and four stack arguments during
       lazy initialization and after the library is ready. */
    return wide(1,2,3,4,5,6,7,8,9,10) != 385 ||
           wide(10,9,8,7,6,5,4,3,2,1) != 220 ||
           wtime_aot_abi_version() != 1 || add(20, 22) != 42 ||
           bump(5) != 15 || bump(27) != 42 || read_hi() != 0x6948;
}
""", encoding="utf-8")
    linked = tmp / "linked"
    run(["cc", "-std=c99", str(consumer), "-L", str(tmp), "-ladd_aot",
         "-Wl,-rpath,$ORIGIN", "-o", str(linked)])
    run([str(linked)])

    fixtures = ROOT / "tests/fixtures/aot/c"
    driver = tmp / "guard_pages"
    run(["cc", "-O1", str(fixtures / "guard_pages.c"), "-ldl", "-pthread", "-o", str(driver)])
    libraries = []
    for n in (0, 1):
        output = tmp / f"guard{n}.so"
        run([aot, str(fixtures / f"guard{n}.wasm"), "--backend", "x64", "--cdylib",
             "--guard-pages", "--jobs", str(n + 1), "-o", str(output)])
        libraries.append(str(output))
    run([str(driver), libraries[1], libraries[0], "--nodelete"])

    guarded = tmp / "guarded library.so"
    run([*direct, str(add_wasm), "--backend", "x64", "--cdylib", "--guard-pages", "-o", str(guarded)])
    guarded_lib = ctypes.CDLL(str(guarded))
    assert guarded_lib.read_hi() == lib.read_hi()
    assert guarded_lib.grow(0) == 1
    assert guarded_lib.grow(2) == -1
    assert guarded_lib.grow(1) == 1
    assert guarded_lib.last() == 42
    assert guarded_lib.grow(1) == -1
    assert guarded_lib.grow(0) == 2

    # 5. Cache build (`wtime-aot build --cache`)
    cache_dir = tmp / "aot-cache"
    r1 = run([aot, "build", str(fib_wasm), "--cache", str(cache_dir), "--backend", "x64"])
    r2 = run([aot, "build", str(fib_wasm), "--cache", str(cache_dir), "--backend", "x64"])
    assert r1.stdout.strip() == r2.stdout.strip()
    # The compiler keys the baseline separately even for identical guest code.
    legacy = run([aot, "build", str(fib_wasm), "--backend", "x64", "--cache", str(cache_dir), "--baseline"])
    assert legacy.stdout != r1.stdout
    run([legacy.stdout.strip()], expect=55)
    cached = Path(r1.stdout.strip())
    digest = Path(str(cached) + ".sha256")
    assert stat.S_IMODE(cached.stat().st_mode) == 0o555
    assert stat.S_IMODE(digest.stat().st_mode) == 0o444
    assert digest.read_text().strip() == hashlib.sha256(fib_elf.read_bytes()).hexdigest()
    for damaged in (cached, digest):
        damaged.unlink()
        damaged.write_bytes(b"corrupt")
        rebuilt = run([aot, "build", str(fib_wasm), "--backend", "x64", "--cache", str(cache_dir)])
        assert rebuilt.stdout == r1.stdout
        assert cached.read_bytes() == fib_elf.read_bytes()
        assert digest.read_text().strip() == hashlib.sha256(cached.read_bytes()).hexdigest()
    run([str(cached)], expect=55)
    legacy_elf = tmp / "fib_legacy"
    run([aot, str(fib_wasm), "--backend", "x64", "--baseline", "-o", str(legacy_elf)])
    assert legacy_elf.read_bytes() == Path(legacy.stdout.strip()).read_bytes()
    run([str(legacy_elf)], expect=55)

    # 6. --backend aarch64 ELF64 header check (EM_AARCH64 = 183)
    a64_elf = tmp / "fib_a64"
    a64_so = tmp / "libadd_a64.so"
    run([aot, str(fib_wasm), "--backend", "aarch64", "-o", str(a64_elf)])
    run([aot, str(add_wasm), "--backend", "aarch64", "--cdylib", "-o", str(a64_so)])
    hdr_e = a64_elf.read_bytes()[:20]
    assert hdr_e[:4] == b"\x7fELF" and hdr_e[18] == 183 and hdr_e[16] == 2
    hdr_s = a64_so.read_bytes()[:20]
    assert hdr_s[:4] == b"\x7fELF" and hdr_s[18] == 183 and hdr_s[16] == 3

    # 7. --backend c code generation
    fixtures = ROOT / "tests/fixtures/aot"
    module = tmp / "library.wasm"
    run([conf, "encode", str(fixtures / "library.wat"), "-o", str(module)])
    c_out = tmp / "c project"
    run([aot, str(module), "--backend", "c", "-o", str(c_out)], expect=2)
    run([aot, str(module), "--backend", "c", "--cdylib", "-o", str(c_out)])
    generated = tmp / "generated.so"
    run(["cc", "-std=c99", "-shared", "-fPIC", "-O2", "-ffp-contract=off", "-pthread",
         *map(str, sorted(c_out.glob("*.c"))), "-lm", "-o", str(generated)])
    build_c = [aot, "build", str(module), "--backend", "c", "--cdylib", "--cache", str(tmp / "C cache")]
    cached_c = Path(run(build_c).stdout.strip())
    assert cached_c == Path(run(build_c).stdout.strip())
    for library in (generated, cached_c):
        run(["cc", "-std=c99", str(fixtures / "library.c"), str(library), "-o", str(linked)])
        run([str(linked)])
    # Default output and cache recovery use native executables.
    program = [aot, "build", str(fib_wasm), "--cache", str(tmp / "native cache")]
    cached_program = Path(run(program).stdout.strip())
    expected = cached_program.read_bytes()
    assert expected[:4] == b"\x7fELF" and expected[18:20] == b"\x3e\x00"
    cached_program.unlink()
    cached_program.write_bytes(b"corrupt")
    assert cached_program == Path(run(program).stdout.strip())
    assert cached_program.read_bytes() == expected
    run([aot, str(module), "--backend", "rust", "-o", str(tmp / "removed")], expect=2)
    if sys.platform == "linux" and os.uname().machine == "x86_64":
        reg = run([sys.executable, "-B", str(ROOT / "scripts/check_x64_opt_regressions.py"), str(build_dir)])
        print("  [PASS] " + reg.stdout.strip())

    print("  [PASS] wtime-aot (x64 exec + WASI + cdylib dlopen ABI 8 + cache + aarch64 + c)")


def check_composer(tmp, goosew, bootstrap, calls, harness):
    # Rebuild the original wrappers with the captured child components.
    # Register providers out of order and leave an unused graph attached.
    composer = build_test(tmp, "composer", goosew, bootstrap)
    inputs = []
    for case, size, label in [
        ("three_stage", 120, b"step"), ("three_stage", 210, b"api"), ("three_stage", 211, b"step"),
        ("diamond", 110, b"svc"), ("diamond", 209, b"svc"),
        ("diamond", 203, b"cyc/b"), ("diamond", 203, b"cyc/a"),
    ]:
        candidates = {bytes.fromhex(data) for name, _, data, _, verdict in calls
                      if name.startswith("compose::tests::") and case in name and verdict.startswith("valid ")
                      and len(data) == size * 2 and label in bytes.fromhex(data).split(b"demo:")[1 if size == 203 else 2 if size == 110 else -1]}
        assert len(candidates) == 1, (case, size, label)
        child = tmp / f"child-{len(inputs)}.wasm"
        child.write_bytes(candidates.pop())
        inputs.append(str(child))
    outputs = [tmp / "chain.wasm", tmp / "diamond.wasm"]
    run([str(composer), "--allow-files", str(tmp), "--", *inputs, *map(str, outputs)])
    for path, key, size in zip(outputs, ("three_stage", "diamond"), (728, 519)):
        wrappers = {bytes.fromhex(data) for name, _, data, _, verdict in calls
                    if name.startswith("compose::tests::") and key in name and verdict.startswith("valid ")
                    and len(data) == size * 2}
        assert wrappers == {path.read_bytes()}, path
        run([str(harness), "--allow-files", str(tmp), "--", str(path), path.stem])
    print("  [PASS] Named graph order, pruning, rewiring, cycles and execution of both reconstructed wrappers")


def test_component_execution(tmp: Path, goosew: str, bootstrap: str) -> None:
    # Each input is the original captured component, including any nested
    # guest modules. Identify it by test and bytes so missing cases fail.
    cases = [
        ("component_exports_named_interface_and_call_interface", 128, ["add"]),
        ("component_linker_rejects_missing_or_mismatched_interface_exports", 59, ["missing", "bad", "good"]),
        ("component_start_section_runs_at_instantiation", 31, ["start"]),
        ("compose::tests::composer_deduplicates_diamond_host_imports_and_rejects_cycles", 519, ["diamond"]),
        ("compose::tests::encoder_roundtrip_and_three_stage_chain_composition", 728, ["chain"]),
        ("decode_validate_all_sections_and_custom", 165, ["inc"]),
        ("linker::semver_tests::interpreter_linker_and_instance_semver_resolution", 232, ["incompatible"]),
        ("linker::semver_tests::interpreter_linker_and_instance_semver_resolution", 234, ["semver"]),
        ("linker::semver_tests::nested_component_instantiate_requires_exact_import_names", 105, ["nonexact"]),
        ("linker::semver_tests::nested_component_instantiate_requires_exact_import_names", 106, ["exact"]),
        ("linker::semver_tests::versioned_alias_resolution_matches_kind_aware_import_validation", 112, ["kind"]),
        ("remediation_is_async_validation_and_linker_matching", 26, ["sync"]),
        ("resource_lifecycle_own_borrow_trap_on_lent_drop_and_auto_release", 332, ["guest-drop"]),
        ("resource_lifecycle_own_borrow_trap_on_lent_drop_and_auto_release", 274, ["token"]),
        ("reentrant_host_destructor_inspects_allocates_and_drops_without_deadlock", 196, ["reentrant"]),
    ]
    with gzip.open(ROOT / "tests/fixtures/conformance/component.json.gz") as f:
        calls = json.load(f)["calls"]
    binary = tmp / "exec.component.wasm"
    harness = build_test(tmp, "instance", goosew, bootstrap)
    check_composer(tmp, goosew, bootstrap, calls, harness)
    count = 0
    for name, size, scenarios in cases:
        candidates = {bytes.fromhex(data) for test, _, data, _, verdict in calls
                      if name == test and len(data) == 2 * size and verdict.startswith("valid ")}
        if len(candidates) != 1:
            raise AssertionError(f"Expected exactly one {size}-byte component from {name}")
        binary.write_bytes(candidates.pop())
        for scenario in scenarios:
            run([str(harness), "--allow-files", str(tmp), "--", str(binary), scenario])
            count += 1
    binary.write_bytes((ROOT / "tests/fixtures/conformance/spin.wasm").read_bytes())
    run([str(harness), "--allow-files", str(tmp), "--", str(binary), "spin"])
    print(f"  [PASS] {count+1} linking, invocation, fuel and resource scenarios on {len(cases)+1} component fixtures")
    check_canonical_calls(tmp, goosew, bootstrap)


def check_aggregates(tmp: Path, goosew: str, bootstrap: str, encoder: Path, runner: Path | None) -> Path:
    from canonical_inputs import aggregate_inputs

    directory = tmp / "aggregates"
    directory.mkdir()
    sources = aggregate_inputs(directory, encoder)
    builder = build_linux_test if runner else build_test
    harness = builder(tmp, "aggregate", goosew, bootstrap)
    cmd = [str(harness), "--allow-files", str(directory), "--"]
    expected = [f"passed {n}" for n in (0, 1, 5, 32, 64, 65, 512, 513)]
    expected.extend(f"passed context {n}" for n in range(3))
    expected.extend(["passed future", "passed stream"])
    expected.extend(f"passed payload {n}" for n in range(16))
    raw = run([*cmd, *map(str, sources)])
    assert raw.stdout.splitlines() == expected, raw.stdout
    print(f"  [PASS] {len(sources)} canonical aggregate, context and channel calls (interpreter)")
    if runner:
        bundles = [src.with_suffix(".cwasm") for src in sources]
        for src, dst in zip(sources, bundles):
            run([str(runner), "compile", str(src), "-o", str(dst)])
        native = run([*cmd, "--allow-precompiled", *map(str, bundles)])
        assert native.stdout.splitlines() == expected, native.stdout
        print(f"  [PASS] {len(sources)} canonical aggregate, context and channel calls (bundles from {runner})")
    return directory


def check_canonical_calls(tmp: Path, goosew: str, bootstrap: str, runner: Path | None = None) -> Path:
    """Run identical Canonical ABI assertions on raw components or one producer's bundles."""
    fixtures = ROOT / "tests/fixtures/component"
    sources = sorted(fixtures.glob("*.wasm"))
    inputs = fixtures
    flags = []
    mode = "interpreter"
    if runner is not None:
        inputs = tmp / "canonical-bundles"
        inputs.mkdir()
        flags = ["--allow-precompiled"]
        mode = f"native bundles from {runner}"
        for src in sources:
            run([str(runner), "compile", str(src), "-o", str(inputs / (src.stem + ".cwasm"))])
    builder = build_test if runner is None else build_linux_test
    canonical = builder(tmp, "canonical_calls", goosew, bootstrap)
    result = run([str(canonical), "--allow-files", str(inputs), "--", *flags, str(inputs)])
    passed = sorted(line.removeprefix("passed ") for line in result.stdout.splitlines())
    assert passed == sorted(src.stem for src in sources), result.stdout
    print(f"  [PASS] {len(passed)} canonical ABI components with indirect calls, strings, signatures and rollback ({mode})")
    return canonical


def test_wtime_wasi_and_run(build_dir: Path, tmp: Path) -> None:
    wasi = str(build_dir / "wtime-wasi")
    wrun = str(build_dir / "wtime-run")
    conf = str(build_dir / "wtime-conformance")

    # The direct bootstrap lacks signal and socket imports. Exercise its
    # command dispatch separately from the Linux launcher.
    fixtures = ROOT / "tests/fixtures/wasi"
    direct = [str(build_dir / "wtime-run.elf"), "--allow-files", str(fixtures), "--"]
    result = run([*direct, "serve", str(fixtures / "p3-live.wasm")], expect=1)
    assert not result.stdout and result.stderr == "wtime-run: failed to install shutdown signal handler\n"

    wasi_wat = tmp / "wasi_interp.wat"
    wasi_wat.write_text(
        """(module
  (import "wasi_snapshot_preview1" "fd_write" (func $fd_write (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "args_sizes_get" (func $args_sizes_get (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "proc_exit" (func $proc_exit (param i32)))
  (memory (export "memory") 1)
  (data (i32.const 32) "wasi-ok\\n")
  (func (export "_start")
    (drop (call $args_sizes_get (i32.const 64) (i32.const 68)))
    (i32.store (i32.const 0) (i32.const 32))
    (i32.store (i32.const 4) (i32.const 8))
    (drop (call $fd_write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 8)))
    (call $proc_exit (i32.load (i32.const 64)))))
""",
        encoding="utf-8",
    )
    wasi_wasm = tmp / "wasi_interp.wasm"
    run([conf, "encode", str(wasi_wat), "-o", str(wasi_wasm)])
    r = run([wasi, str(wasi_wasm), "--", "arg1", "arg2"], expect=3)
    assert r.stdout == "wasi-ok\n", repr(r.stdout)

    if sys.platform == "linux" and os.uname().machine == "x86_64":
        native = run([str(build_dir / "wtime-wasi-run"), "--fuel=100", "--spectre", str(wasi_wasm),
                      "--", "arg1", "arg2"], expect=3)
        assert native.stdout == "wasi-ok\n", repr(native.stdout)
        wat = tmp / "p1_file.wat"
        wat.write_text("""(module
          (import "wasi_snapshot_preview1" "path_open" (func $open
            (param i32 i32 i32 i32 i32 i64 i64 i32 i32) (result i32)))
          (import "wasi_snapshot_preview1" "fd_write" (func $write
            (param i32 i32 i32 i32) (result i32)))
          (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
          (memory (export "memory") 1)
          (data (i32.const 16) "sub/out")
          (data (i32.const 32) "hello")
          (func (export "_start") (local $err i32)
            (local.set $err (call $open (i32.const 3) (i32.const 0) (i32.const 16)
              (i32.const 7) (i32.const 9) (i64.const 64) (i64.const 0) (i32.const 0) (i32.const 8)))
            (if (local.get $err) (then (call $exit (local.get $err))))
            (i32.store (i32.const 0) (i32.const 32))
            (i32.store (i32.const 4) (i32.const 5))
            (call $exit (call $write (i32.load (i32.const 8)) (i32.const 0) (i32.const 1) (i32.const 12)))))""")
        wasm = str(wat.with_suffix(".wasm"))
        run([conf, "encode", str(wat), "-o", wasm])
        mount = tmp / "preview1-dir"
        (mount / "sub").mkdir(parents=True)
        output = mount / "sub/out"
        run([wrun, "--ro-dir", f"{mount}::/work", wasm], expect=76)
        assert not output.exists()
        for runner, spec in ((wrun, f"{mount}::/work"), (wasi, str(mount))):
            run([runner, "--dir", spec, wasm])
            assert output.read_bytes() == b"hello"
            output.unlink()

    # The instruction after proc_exit must never execute. A standalone
    # unreachable without proc_exit must still be reported as a real trap.
    for status in (0, 42, None):
        op = "" if status is None else f"(call $exit (i32.const {status}))"
        start = tmp / f"wasi_start_{status}.wat"
        start.write_text(f"""(module
            (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
            (func (export "_start") {op} unreachable))""")
        run([conf, "encode", str(start), "-o", str(start.with_suffix(".wasm"))])
        result = run([wasi, str(start.with_suffix(".wasm"))], expect=3 if status is None else status)
        if status is None:
            assert "unreachable" in result.stderr, result.stderr
        else:
            assert not result.stderr, result.stderr

    inspector = str(build_dir / "wtime-component")
    wit_path = str(ROOT / "tests/fixtures/wit/calc.wit")
    assert "valid wit" in run([inspector, "check", wit_path]).stdout
    insp = run([inspector, "inspect", wit_path]).stdout
    assert "interfaces=1" in insp and "worlds=1" in insp, insp

    assert "valid core module" in run([inspector, "check", wasi_wasm]).stdout
    assert "core module: funcs=" in run([inspector, "inspect", wasi_wasm]).stdout

    # Component Model binary: magic + layer 0x0d 0x00 0x01 0x00 + section 1 (embedded core module)
    core_bytes = wasi_wasm.read_bytes()
    def uleb(n: int) -> bytes:
        out = bytearray()
        while True:
            b = n & 0x7F
            n >>= 7
            if n:
                b |= 0x80
            out.append(b)
            if not n:
                break
        return bytes(out)

    comp_wasm = tmp / "sample.component.wasm"
    comp_wasm.write_bytes(b"\x00asm\x0d\x00\x01\x00\x01" + uleb(len(core_bytes)) + core_bytes)
    assert "valid component" in run([inspector, "check", str(comp_wasm)]).stdout
    assert "core_modules=1" in run([inspector, "inspect", str(comp_wasm)]).stdout

    # One section may hold several declarations. Inspect counts entries
    # in the outer component and checks canonical operations before use.
    header = bytes.fromhex("0061736d0d000100")
    types = bytes.fromhex("07 05 01 40 00 01 00")
    imports = bytes.fromhex("0a 0b 02 00 01 61 01 00 00 01 62 01 00")
    exports = bytes.fromhex("0b 0d 02 00 01 78 01 00 00 00 01 79 01 01 00")
    comp_wasm.write_bytes(header + types + imports + exports)
    insp = run([inspector, "inspect", str(comp_wasm)]).stdout
    assert insp.strip() == "component: sections=3 core_modules=0 imports=2 exports=2", insp
    comp_wasm.write_bytes(header + types + imports + bytes.fromhex("08 06 01 01 00 00 01 06"))
    err = run([inspector, "check", str(comp_wasm)], expect=2).stderr
    assert "canon lower with async option requires an async function type" in err, err
    print("  [PASS] wtime-wasi, wtime-run and wtime-component (WASI P1 + WIT + Component Model)")


def test_wtime_goose(build_dir: Path, tmp: Path, goosew: str) -> None:
    wgoose = str(build_dir / "wtime-goose")
    hello_wasm = tmp / "hello_guest.wasm"
    timing_json = tmp / "timing.json"
    run([goosew, str(ROOT / "examples/hello.goose"), "--target", "wasm-direct", "-O2", "-o", str(hello_wasm)])
    r = run([wgoose, "--timing-json", str(timing_json), str(hello_wasm)])
    assert "hello from goose inside wtime-goose!" in r.stdout, repr(r.stdout)
    tj = json.loads(timing_json.read_text(encoding="utf-8"))
    assert "compile_instantiate_ns" in tj and "start_function_ns" in tj
    print("  [PASS] wtime-goose (Goose->Wasm running inside Goose wtime interpreter)")


def check_http_library(client: Path, library: Path) -> None:
    import socket
    import time

    guest = ROOT / "tests/fixtures/precompiled/p3.wasm"
    loop = ROOT / "tests/fixtures/wasi/http-hang.wasm"
    subprocess.run(["cc", "-std=c99", "-Wall", "-Wextra", "-Werror", f"-I{ROOT / 'include'}",
                    ROOT / "tests/fixtures/c-api/http.c", library, "-o", client], check=True)
    subprocess.run([client, guest, loop], check=True, timeout=30)
    # A blocking server must consume SIGTERM and return control to the caller.
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        addr = sock.getsockname()
    with subprocess.Popen([client, "blocking", guest, f"{addr[0]}:{addr[1]}"]) as proc:
        try:
            until = time.monotonic() + 10
            while True:
                try:
                    conn = socket.create_connection(addr, timeout=10)
                    break
                except ConnectionRefusedError:
                    if time.monotonic() >= until or proc.poll() is not None:
                        raise
                    time.sleep(0.02)
            with conn, conn.makefile("rb") as stream:
                conn.sendall(b"GET /hello HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                data = stream.read()
                assert data.startswith(b"HTTP/1.1 200 OK\r\n") and data.endswith(b"hello-p3"), data
            proc.terminate()
            assert proc.wait(timeout=10) == 0
        finally:
            if proc.poll() is None:
                proc.kill()


def test_wtime_bindgen_and_c_api(build_dir: Path, tmp: Path, goosew: str) -> None:
    conf = str(build_dir / "wtime-conformance")
    bindgen = str(build_dir / "wtime-bindgen")
    wit_path = str(ROOT / "tests/fixtures/wit/calc.wit")
    g_out = tmp / "calc_bindings.goose"
    run([bindgen, wit_path, "--lang", "goose", "-o", str(g_out)])
    assert run([bindgen, wit_path]).stdout == g_out.read_text()
    assert "struct Point" in g_out.read_text() and "enum OpKind" in g_out.read_text()
    run([goosew, "--check", "--library", str(g_out)])
    run([bindgen, wit_path, "--lang", "rust"], expect=2)

    # Keep compiler and scalar convenience exports out of the public C API.
    from check_c_api import check_exports, header_names
    c_api_so = build_dir / "libwtime_c_api.so"
    assert c_api_so.is_file()
    check_exports(c_api_so, header_names(ROOT / "include/wtime.h"))
    fixture = ROOT / "tests/fixtures/c-api"
    client = tmp / "lifecycle"
    run(["cc", "-std=c99", "-Wall", "-Wextra", "-Werror", "-Iinclude", str(fixture / "lifecycle.c"),
         str(c_api_so), "-o", str(client)])
    actual = run([str(client)])
    assert actual.stdout == (fixture / "lifecycle.txt").read_text() and not actual.stderr, actual
    for name, guest in (("core", "core"), ("snapshot", "state"), ("callback", "callback"),
                        ("command", "command")):
        module = tmp / f"{guest}.wasm"
        run([conf, "encode", str(fixture / f"{guest}.wat"), "-o", str(module)])
        client = tmp / name
        run(["cc", "-std=c99", "-pthread", "-Wall", "-Wextra", "-Werror", "-Iinclude",
             str(fixture / f"{name}.c"), str(c_api_so), "-o", str(client)])
        # The core guest loops until the other thread advances the Engine epoch.
        subprocess.run([client, module], check=True, timeout=30)
        if name == "snapshot":
            small = tmp / "small-state.wat"
            small.write_text((fixture / "state.wat").read_text().replace("1 4)", "3 4 (pagesize 1))"))
            run([conf, "encode", str(small), "-o", str(small.with_suffix(".wasm"))])
            subprocess.run([client, small.with_suffix(".wasm"), "bytes"], check=True, timeout=30)
    for name in ("pool", "start-trap"):
        run([conf, "encode", str(fixture / f"{name}.wat"), "-o", str(tmp / f"{name}.wasm")])
    run(["cc", "-std=c99", "-Wall", "-Wextra", "-Werror", "-Iinclude",
         str(fixture / "pool.c"), str(c_api_so), "-o", str(tmp / "pool")])
    inputs = ROOT / "tests/fixtures/precompiled"
    subprocess.run([tmp / "pool", tmp / "pool.wasm", tmp / "start-trap.wasm",
                    inputs / "p1.wasm", inputs / "p2.wasm"], check=True, timeout=30)
    print("  [PASS] C pool limits, initialization failures, clean memory reuse and WASI admission")
    from check_native_arrays import check_collections
    check_collections(tmp, conf, [c_api_so])
    runner = build_dir / "wtime-run"
    component = inputs / "gc-moving.wasm"
    bundle = tmp / "gc-moving.cwasm"
    run([runner, "compile", "--fuel", component, "-o", bundle])
    run([runner, "--allow-precompiled", "--fuel", "2426", bundle])
    short = run([runner, "--allow-precompiled", "--fuel", "2425", bundle], expect=1)
    assert "out of fuel" in short.stderr, short
    print("  [PASS] native GC across linked modules at both fuel boundaries")
    check_http_library(tmp / "c-http", c_api_so)
    from check_c_api import check_scalar
    check_scalar(build_dir / "libwtime_scalar.so")
    print("  [PASS] wtime-bindgen & wtime-c-api (dlopen, compile, instantiate and call)")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--goosew", help="Path to goosew compiler")
    parser.add_argument("--wtime-aot", help="Path to previous wtime-aot compiler")
    parser.add_argument("--out-dir", default="build", help="Build directory")
    parser.add_argument("--skip-build", action="store_true", help="Skip running scripts/build.py")
    args = parser.parse_args()

    build_dir = ROOT / args.out_dir
    run([sys.executable, "-B", "scripts/test_x64_context.py"])
    if not args.skip_build:
        cmd = [sys.executable, "-B", str(ROOT / "scripts/build.py"), "--out-dir", args.out_dir]
        if args.goosew:
            cmd.extend(["--goosew", args.goosew])
        if args.wtime_aot:
            cmd.extend(["--wtime-aot", args.wtime_aot])
        run(cmd)

    # Resolve goosew for wtime-goose / bindgen checks
    sys.path.insert(0, str(ROOT / "scripts"))
    import build as build_mod
    goosew = build_mod.find_goosew(args.goosew)

    with tempfile.TemporaryDirectory(prefix="wtime-goose-test-") as td:
        tmp = Path(td)
        bootstrap = build_mod.find_prev_wtime_aot(args.wtime_aot)
        types = build_test(tmp, "types", goosew, bootstrap)
        run([str(types), "--allow-files", "/", "--"])
        print("  [PASS] source types, error contexts, structured frames and resource policies")
        direct = build_test(tmp, "goose_host", goosew, bootstrap)
        run([str(direct), "--allow-files", "/", "--"])
        print("  [PASS] direct Goose host path normalization and wide arithmetic")
        identifiers = build_test(tmp, "bindgen", goosew, bootstrap)
        package = tmp / "bindings"
        nested = package / "deps" / "data" / "v1"
        nested.mkdir(parents=True)
        (package / "a.wit").write_text("package app:demo; world demo { export run: func(); }")
        (package / "deps/data.wit").write_text("package dep:flat; interface flags { flags bits { a } }")
        (nested / "ids.wit").write_text("package dep:ids; interface shared { record id { raw: u32 } }")
        (package / "z.wit").write_text("package app:demo; interface api { use dep:ids/shared.{id}; get: func() -> id; }")
        (nested / "ignore.txt").write_text("excluded")
        run([str(identifiers), "--allow-files", "/", "--", str(package),
             *map(str, sorted(package.rglob("*.wit")))])
        print("  [PASS] binding API, sorted WIT dependencies, Goose declarations and resource methods")
        canonical = build_test(tmp, "canonical", goosew, bootstrap)
        run([str(canonical), "--allow-files", "/", "--"])
        print("  [PASS] recursive type identity, collisions, rollback and canonical resource limits")
        http2 = build_test(tmp, "http2", goosew, bootstrap)
        run([str(http2), "--"])
        print("  [PASS] HPACK, Huffman, HTTP/2 headers, frames, continuations and window limits")
        hosts = build_test(tmp, "hosts", goosew, bootstrap)
        run([str(hosts), "--allow-files", "/", "--"])
        print("  [PASS] typed host callbacks, vector recovery, scoped roots, packed arrays over 2 GiB, weak maps, minor GC, exact imports, tags and nulls")
        typed = build_test(tmp, "typed", goosew, bootstrap)
        run([str(typed), "--allow-files", "/", "--", str(ROOT / "tests/fixtures")])
        print("  [PASS] typed functions, multi-value returns, caller memory, state, reentry and failure recovery")
        # Replace the empty env.collect from the WAST driver with a real host
        # callback. The descriptor must remain live in the captured segment.
        fixture = (ROOT / "tests/fixtures/interactions/captured-descriptor.wast").read_text()
        wat = tmp / "captured.wat"
        wasm = wat.with_suffix(".wasm")
        wat.write_text(fixture[fixture.index("(module\n"):fixture.index("(assert_return")])
        run([str(build_dir / "wtime-conformance"), "encode", str(wat), "-o", str(wasm)])
        gc = build_test(tmp, "gc", goosew, bootstrap)
        run([str(gc), "--allow-files", "/", "--", str(wasm)])
        print("  [PASS] GC, exception cycles, host roots and forced T163 collection")
        continuations = build_test(tmp, "continuations", goosew, bootstrap)
        boundary = tmp / "boundary.wasm"
        run([str(build_dir / "wtime-conformance"), "encode",
             str(ROOT / "tests/fixtures/continuations/boundary.wat"), "-o", str(boundary)])
        run([str(continuations), "--allow-files", "/", "--", str(boundary)])
        print("  [PASS] continuation fixtures, suspension, fuel, cancellation and collection")
        rollback = build_test(tmp, "rollback", goosew, bootstrap)
        growth = tmp / "growth.wasm"
        run([str(build_dir / "wtime-conformance"), "encode",
             str(ROOT / "tests/fixtures/rollback/growth.wat"), "-o", str(growth)])
        run([str(rollback), "--allow-files", "/", "--", str(growth)])
        print("  [PASS] failed instantiation, escape through imports and retained growth")
        wasi_api = build_test(tmp, "wasi", goosew, bootstrap)
        wasi_root = tmp / "wasi-root"
        wasi_root.mkdir()
        harness = wasi_root / "preview1.wasm"
        shutil.copyfile(ROOT / "tests/fixtures/wasi/preview1.wasm", harness)
        run([str(wasi_api), "--allow-files", str(wasi_root), "--", str(harness), str(wasi_root)])
        print("  [PASS] WASI Preview 1 imports, memory attachment, streams, clocks, randomness and polling")
        preview2 = build_test(tmp, "preview2", goosew, bootstrap)
        written = run([str(preview2), "--"])
        if written.stdout != "permit-ok" + "\0" * 70000 or written.stderr:
            raise AssertionError(f"Unexpected Preview 2 output ({len(written.stdout)} bytes): {written.stderr}")
        print("  [PASS] Preview 2 stream permits, zero-fill limits and 70,000-byte output")
        if sys.platform == "linux" and os.uname().machine == "x86_64":
            views = build_linux_test(tmp, "memory_views", goosew, bootstrap, memory_views=True)
            run([str(views), "--"])
            # Reject private host imports before
            # publishing an executable. Only the private linker binds them.
            public = tmp / "public-views.elf"
            refused = run([str(build_dir / "wtime-aot"), str(views.with_suffix(".wasm")),
                           "--backend", "x64", "-o", str(public)], expect=4)
            assert 'standalone executable import "env"::"wt_view"' in refused.stderr
            assert not public.exists()
            print("  [PASS] Linux shared and private memory aliases, growth, restoration and linkage")
            keys = build_linux_test(tmp, "protection_keys", goosew, bootstrap, memory_views=True)
            print("  [MPK]", run([str(keys), "--allow-files", "/proc", "--"]).stdout.strip())
            test_preview2_files(tmp, goosew, bootstrap)
            test_preview3_files(tmp, goosew, bootstrap)
            test_resolver(build_linux_test(tmp, "resolver", goosew, bootstrap))
            test_preview2_network(tmp, goosew, bootstrap)
            test_preview3_network(tmp, goosew, bootstrap)
            reactor = run([sys.executable, "-B", "scripts/check_reactor.py", "--goosew", goosew, "--wtime-aot", bootstrap])
            print("  [WASI] " + reactor.stdout.strip())
            shutdown = run([sys.executable, "-B", "scripts/check_shutdown.py", "--goosew", goosew, "--wtime-aot", bootstrap])
            print("  [WASI] " + shutdown.stdout.strip())
            test_preview2_http(tmp, goosew, bootstrap, build_dir / "wtime-run")
            import check_wasip3
            check_wasip3.check_http(build_linux_test(tmp, "preview3_http", goosew, bootstrap))
            http3 = run([sys.executable, "-B", "scripts/check_http3.py", "--runner", str(build_dir / "wtime-run")])
            print("  [P3] " + http3.stdout.strip())
            h2c = run([sys.executable, "-B", "scripts/check_h2c.py", "--runner", str(build_dir / "wtime-run")])
            print("  [HTTP/2] " + h2c.stdout.strip())
            limits = run([sys.executable, "-B", "scripts/check_run_limits.py", "--runner", str(build_dir / "wtime-run"),
                          "--encoder", str(build_dir / "wtime-conformance")])
            print("  [WASI] " + limits.stdout.strip())
            core = run([sys.executable, "-B", "scripts/check_core_commands.py", "--runner", str(build_dir / "wtime-run"),
                        "--encoder", str(build_dir / "wtime-conformance")])
            print("  [WASI] " + core.stdout.strip())
            cached = run([sys.executable, "-B", "scripts/check_store_cache.py", str(build_dir / "wtime-run"),
                          "--library", str(build_dir / "libwtime_c_api.so")])
            print("  [WASI] " + cached.stdout.strip())
            threads = run([sys.executable, "-B", "scripts/check_wasi_threads.py", "--images", "--runner", str(build_dir / "wtime-run"),
                           "--conf", str(build_dir / "wtime-conformance")])
            print("  [WASI] " + threads.stdout.strip())
            http = run([sys.executable, "-B", "scripts/check_http.py", "--runner", str(build_dir / "wtime-run")])
            print("  [P2] " + http.stdout.strip())
        random_host = build_test(tmp, "preview2_random", goosew, bootstrap)
        fixtures = ROOT / "tests/fixtures/wasi"
        run([str(random_host), "--allow-files", str(fixtures), "--",
             str(fixtures / "random-store.wasm"), str(fixtures / "random-terminal.wasm")])
        print("  [PASS] Preview 2 per-Store random streams, seed pairs, byte cap and terminal overrides")
        handler = build_test(tmp, "p3_handler", goosew, bootstrap)
        run([str(handler), "--allow-files", str(fixtures), "--", str(fixtures / "p3-handler.wasm"),
             str(fixtures / "p3-patch.wasm"), str(fixtures / "p3-auto.wasm")])
        print("  [PASS] Preview 3 direct HTTP 0.3.0 and 0.3.1 handlers, echo and trailers")
        p3 = build_test(tmp, "preview3", goosew, bootstrap)
        guests = ("cli", "random", "entropy", "task", "clocks", "timers", "start")
        output = run([str(p3), "--allow-files", str(fixtures), "--",
                      *(str(fixtures / f"p3-{name}.wasm") for name in guests)])
        if (output.stdout, output.stderr) != ("ECHO:hello-p3-stdin", "ERR:ok"):
            raise AssertionError(f"Preview 3 stream mismatch {output.stdout!r} {output.stderr!r}")
        print("  [PASS] Preview 3 CLI, entropy, task returns, clocks and concurrent timers")
        commands = run([sys.executable, "-B", "scripts/check_wasip3.py", "--runner", str(build_dir / "wtime-run")])
        print("  [P3] " + commands.stdout.strip())
        test_debug_history(tmp, goosew, bootstrap, build_dir / "wtime-conformance")
        test_schedule(tmp, goosew, bootstrap, build_dir / "wtime-conformance")
        test_validation_access(tmp, goosew)
        print("  [PASS] read-only validation callback and rejection of unchecked modules")
        incremental = build_test(tmp, "incremental", goosew, bootstrap)
        run([str(incremental), "--allow-files", "/", "--"])
        print("  [PASS] incremental validation, deferred calls, work limits and rollback")
        test_component_execution(tmp, goosew, bootstrap)
        native = sys.platform == "linux" and os.uname().machine == "x86_64"
        check_aggregates(tmp, goosew, bootstrap, build_dir / "wtime-conformance",
                         build_dir / "wtime-run" if native else None)
        async_calls = (build_linux_test if native else build_test)(tmp, "component_async", goosew, bootstrap)
        check_raw_async(tmp, async_calls)
        print("  [PASS] async lowering, callbacks, pending reads, host yields, nested handles and rollback")
        if native:
            check_canonical_calls(tmp, goosew, bootstrap, build_dir / "wtime-run")
            check_native_async(tmp, async_calls, build_dir / "wtime-run")
        command = run([sys.executable, "-B", "scripts/check_component_commands.py",
                       "--runner", str(build_dir / "wtime-run"), *(["--native"] if native else [])])
        print("  [P2] " + command.stdout.strip())
        resources = build_test(tmp, "resources", goosew, bootstrap)
        destructor = tmp / "destructor.wasm"
        run([str(build_dir / "wtime-conformance"), "encode",
             str(ROOT / "tests/fixtures/component/destructor.wat"), "-o", str(destructor)])
        run([str(resources), "--allow-files", str(tmp), "--", str(destructor)])
        print("  [PASS] component resource transfers, borrows and host and guest destructors")
        component = build_test(tmp, "component", goosew, bootstrap)
        results = run([sys.executable, "-B", "scripts/check_component.py", "--harness", str(component)])
        print(f"  [PASS] {results.stdout.strip()}")
        frontend = build_test(tmp, "frontend", goosew, bootstrap)
        results = run([sys.executable, "-B", "scripts/check_frontend.py", "--harness", str(frontend)])
        print(f"  [PASS] {results.stdout.strip()}")
        test_decoder(build_dir, tmp, goosew, bootstrap)
        profiles = build_test(tmp, "profiles", goosew, bootstrap)
        run([str(profiles), "--allow-files", "/", "--"])
        print("  [PASS] 28 feature profile cases including host calls and typed indirect calls")
        widths = build_test(tmp, "widths", goosew, bootstrap)
        program = tmp / "widths-program.elf"
        run([str(widths), "--allow-files", str(tmp), "--", str(program)])
        program.chmod(0o755)
        run([str(program)], expect=74)
        print("  [PASS] native code needs the widths of dropped vectors")
        workers = build_test(tmp, "workers", goosew, bootstrap)
        run([str(workers), "--allow-files", "/", "--"])
        print("  [PASS] worker joins and cancellation during execution and atomic wait")
        test_probe(build_dir, tmp)
        test_wtime_cli(build_dir, tmp)
        test_optimized_execution(build_dir, tmp)
        test_wtime_conformance(build_dir, tmp)
        test_wtime_aot(build_dir, tmp)
        test_wtime_wasi_and_run(build_dir, tmp)
        test_wtime_goose(build_dir, tmp, goosew)
        test_wtime_bindgen_and_c_api(build_dir, tmp, goosew)

    print("ALL GOOSE WTIME TESTS PASSED")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
