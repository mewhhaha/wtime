"""Replay HTTP portions of the Rust wasi_http_sockets_async integration tests."""
import argparse
from contextlib import contextmanager
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
import re
import select
import signal
import socket
import subprocess
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
GUESTS = ROOT / "tests/fixtures/wasi"


def check_prelink(elf, mode="missing"):
    guest = GUESTS / "http-missing.wasm"
    result = subprocess.run([elf, "--allow-files", GUESTS, "--", guest, mode],
                            capture_output=True, timeout=5)
    assert (result.returncode, result.stdout, result.stderr) == (
        1, b"", b"wtime-run: HTTP server failed: Link: missing component import 'nonexistent:pkg/missing@0.1.0'\n"
    ), result
    print(f"  [PASS] HTTP server rejects missing imports before starting listeners ({mode})")


def check_serve_errors(runner):
    def run(guest):
        result = subprocess.run([runner, "serve", "--addr", "127.0.0.1:0", "--no-http2", "--workers", "2", guest],
                                capture_output=True, timeout=10)
        assert result.returncode == 1 and not result.stdout, result
        return result.stderr

    missing = GUESTS / "http-missing.wasm"
    assert run(missing) == (
        f"wtime-run: `{missing}` does not export 'wasi:http/incoming-handler@0.2.0' (0.2.x) "
        "or 'wasi:http/handler@0.3.0' (0.3.x)\n"
    ).encode()
    with tempfile.TemporaryDirectory() as td:
        raw = (GUESTS / "http-limits.wasm").read_bytes()
        guest = Path(td) / "invalid.wasm"
        guest.write_bytes(b"abc")
        assert run(guest) == f"wtime-run: `{guest}` is not a WebAssembly Component Model binary\n".encode()
        guest.write_bytes(raw[:8] + b"\x07")
        assert run(guest) == (
            f"wtime-run: failed to compile `{guest}`: Decode: unexpected end of component binary at offset 9\n"
        ).encode()
        guest = Path(td) / "missing-clock.wasm"
        guest.write_bytes(raw.replace(b"wasi:clocks/", b"wasi:broken/"))
        message = run(guest)
        assert message.endswith(
            b"wtime-run: HTTP server failed: Link: missing component import 'wasi:broken/monotonic-clock@0.2.0'\n"
        ), message


def check_concurrent_command(harness, runner=None):
    def respond(conn, index):
        with conn:
            conn.settimeout(4)
            data = bytearray()
            while b"\r\n\r\n" not in data:
                chunk = conn.recv(4096)
                assert chunk and len(data) < 65536, data
                data.extend(chunk)
            assert data.startswith(b"GET /slow HTTP/1.1\r\n"), data
            start = time.monotonic()
            time.sleep(0.08)
            conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\n"
                         + f"async-ok-{index}".encode())
            return start, time.monotonic()

    with tempfile.TemporaryDirectory() as td, socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        listener.settimeout(5)
        raw = (GUESTS / "http-command.wasm").read_bytes()
        original, = re.findall(rb"127\.0\.0\.1:\d+", raw)
        address = f"127.0.0.1:{listener.getsockname()[1]}".encode()
        assert len(original) == len(address)
        guest = Path(td) / "command.wasm"
        guest.write_bytes(raw.replace(original, address))
        cmd = [harness, "--allow-files", td, "--"]
        if runner:
            bundle = guest.with_suffix(".cwasm")
            subprocess.run([runner, "compile", guest, "-o", bundle], check=True, timeout=30)
            cmd += ["--allow-precompiled", bundle]
        else:
            cmd.append(guest)
        with ThreadPoolExecutor(max_workers=4) as pool, subprocess.Popen(
                cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as proc:
            try:
                requests = []
                for i in range(4):
                    if listener not in select.select([listener, proc.stdout, proc.stderr], [], [], 5)[0]:
                        raise AssertionError((i, proc.communicate(timeout=1)))
                    requests.append(pool.submit(respond, listener.accept()[0], i))
                out, err = proc.communicate(timeout=5)
                assert proc.returncode == 0 and not err, (out, err)
            finally:
                if proc.poll() is None:
                    proc.kill()
            spans = [req.result() for req in requests]
            peak = max(sum(a <= start < b for a, b in spans) for start, _ in spans)
            elapsed, *payloads = out.splitlines()
            assert sorted(payloads) == [f"async-ok-{i}".encode() for i in range(4)], out
            assert peak >= 2 and int(elapsed) < 520, (peak, elapsed)
            mode = "native" if runner else "interpreter"
            print(f"  [PASS] Four Preview 2 Stores on one thread ({mode}), peak {peak}, {int(elapsed)} ms, no live handles")


def check_command(runner, *, address="127.0.0.1", host="127.0.0.1"):
    def respond(listener):
        with listener.accept()[0] as conn:
            conn.settimeout(10)
            req = bytearray()
            while b"\r\n\r\n" not in req:
                chunk = conn.recv(4096)
                assert chunk and len(req) < 65536, req
                req.extend(chunk)
            assert req.startswith(b"GET /slow HTTP/1.1\r\n"), req
            time.sleep(0.08)
            conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r")
            time.sleep(0.01)
            conn.sendall(b"\nasync-ok-0")

    family = socket.AF_INET6 if ":" in address else socket.AF_INET
    with tempfile.TemporaryDirectory() as td, socket.socket(family) as listener:
        listener.bind((address, 0))
        listener.listen()
        listener.settimeout(10)
        # Keep the original guest's data layout while substituting the test port.
        raw = (GUESTS / "http-command.wasm").read_bytes()
        original, = re.findall(rb"127\.0\.0\.1:\d+", raw)
        authority = f"{host}:{listener.getsockname()[1]}".encode()
        assert len(original) == len(authority)
        guest = Path(td) / "command.wasm"
        guest.write_bytes(raw.replace(original, authority))
        with ThreadPoolExecutor(max_workers=1) as pool:
            sent = pool.submit(respond, listener)
            result = subprocess.run([runner, "--allow-loopback", guest], capture_output=True, timeout=15)
            assert (result.returncode, result.stdout, result.stderr) == (0, b"async-ok-0", b""), result
            sent.result()


def check_localhost(runner):
    # One family listens at a time. Goose must advance past a refused
    # IPv6 connection when the only listener is on IPv4.
    endpoints = {a[4][0] for a in socket.getaddrinfo("localhost", 0, type=socket.SOCK_STREAM)}
    for address in ("127.0.0.1", "::1"):
        if address not in endpoints:
            print(f"  [SKIP] localhost does not resolve to {address} on this host")
            continue
        check_command(runner, address=address, host="localhost")
        print(f"  [PASS] localhost HTTP with only {address} listening")


@contextmanager
def server_process(runner, guest, mode=None, flags=(), *, http2=False):
    if mode:
        cmd = [runner, "--allow-files", GUESTS, "--", GUESTS / guest, mode]
    else:
        protocol_flags = [] if http2 else ["--no-http2"]
        cmd = [runner, "serve", "--addr", "127.0.0.1:0", *protocol_flags, *flags, GUESTS / guest]
    with subprocess.Popen(cmd, stderr=subprocess.PIPE, stdout=subprocess.PIPE) as proc:
        try:
            if not select.select([proc.stderr], [], [], 20)[0]:
                raise RuntimeError(f"server failed to start: {runner}")
            line = proc.stderr.readline()
            protocols = b"[HTTP/1.1 + HTTP/2]" if http2 else b"[HTTP/1.1]"
            match = re.search(re.escape(protocols) + rb" on http://127\.0\.0\.1:(\d+)", line)
            assert match, line
            addr = ("127.0.0.1", int(match[1]))

            yield addr, proc
        finally:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    proc.kill()


@contextmanager
def serve(runner, guest, mode=None, expected_stdout=None):
    with server_process(runner, guest, mode) as (addr, proc):
        yield addr
        if mode:
            assert proc.wait(timeout=10) == 0
            if expected_stdout is not None:
                actual = proc.stdout.read()
                assert actual == expected_stdout, actual


def shutdown_log(proc, prior=b""):
    stdout, stderr = proc.communicate(timeout=5)
    assert proc.returncode == 0 and not stdout, (proc.returncode, stdout, stderr)
    shutdown = b"wtime-run: shutdown signal received, draining active connections..."
    lines = (prior + stderr).splitlines()
    assert lines.count(shutdown) == 1, stderr
    lines.remove(shutdown)
    # Durations vary. Require the exact field format and compare all other bytes.
    return [re.sub(rb" duration_ms=[0-9]+\.[0-9]{3} ", b" ", line) for line in lines]


def check_shutdown(runner):
    req = b"GET /sse HTTP/1.1\r\nHost: localhost\r\n\r\n"
    for flags, sig, cancel in (
        ((), signal.SIGTERM, False),
        (("--access-log", "--shutdown-timeout-ms=3000"), signal.SIGINT, False),
        (("--access-log", "--shutdown-timeout-ms", "20"), signal.SIGTERM, True),
        (("--workers", "2", "--access-log", "--shutdown-timeout-ms=20"), signal.SIGTERM, True),
        (("--workers=0", "--access-log", "--shutdown-timeout-ms=3000"), signal.SIGINT, False),
    ):
        with server_process(runner, "http-sse.wasm", flags=flags) as (addr, proc):
            with socket.create_connection(addr, timeout=5) as conn, conn.makefile("rb") as stream:
                conn.sendall(req)
                data = bytearray()
                while not data.endswith(b"data: tick-1\n\n\r\n"):
                    line = stream.readline()
                    assert line and len(data) < 4096, data
                    data.extend(line)
                proc.send_signal(sig)
                tail = stream.read()
                if cancel:
                    assert not tail, tail
                else:
                    assert tail == b"e\r\ndata: tick-2\n\n\r\n0\r\nx-stream-done: yes\r\n\r\n", tail
                log = shutdown_log(proc)
                worker = 0
                if flags and flags[0].startswith("--workers"):
                    match = re.match(rb"wtime-run: access worker=(\d+) ", log[0])
                    assert match, log
                    worker = int(match[1])
                    assert worker < (2 if flags[0] == "--workers" else 64), worker
                expected = f"wtime-run: access worker={worker} proto=HTTP/1.1 method=GET path=/sse ".encode()
                if cancel:
                    expected += b'status=499 bytes_in=38 bytes_out=0 error="request cancelled before completion"'
                else:
                    expected += b"status=200 bytes_in=38 bytes_out=167"
                assert log == ([expected] if flags else []), log


def check_graceful_drain(runner):
    """Replay the 220 ms and 1500 ms handlers from v070_production_server.rs."""
    for guest, timeout, cancel in (("http-drain.wasm", "5000", False), ("http-cancel.wasm", "120", True)):
        flags = ("--access-log", "--shutdown-timeout-ms", timeout)
        with server_process(runner, guest, flags=flags) as (addr, proc):
            with socket.create_connection(addr, timeout=5) as conn, conn.makefile("rb") as idle:
                request(conn, b"GET", b"/fast", b"Connection: keep-alive\r\n")
                assert idle.readline() == b"HTTP/1.1 200 OK\r\n"
                while (line := idle.readline()) != b"\r\n":
                    assert line and b":" in line, line
                assert idle.read(7) == b"fast-ok"
                with socket.create_connection(addr, timeout=5) as slow, slow.makefile("rb") as response:
                    request(slow, b"GET", b"/slow", b"Connection: close\r\n")
                    time.sleep(0.05)
                    start = time.monotonic()
                    proc.terminate()
                    body = response.read()
                    assert idle.read(1) == b""
                    log = shutdown_log(proc)
                    elapsed = time.monotonic() - start
                    assert elapsed < 2, elapsed
                    prefix = b"wtime-run: access worker=0 proto=HTTP/1.1 method=GET path="
                    if cancel:
                        assert not body and elapsed < 1, (body, elapsed)
                        expected = b'/slow status=499 bytes_in=58 bytes_out=0 error="request cancelled before completion"'
                    else:
                        assert body.startswith(b"HTTP/1.1 200 OK") and body.endswith(b"slow-done"), body
                        expected = b"/slow status=200 bytes_in=58 bytes_out=66"
                    assert log == [prefix + b"/fast status=200 bytes_in=63 bytes_out=69", prefix + expected], log


def check_workers(runner):
    """Report each of eight simultaneous requests once across two workers."""
    prefix = b"wtime-run: access worker="
    flags = ("--workers=2", "--access-log", "--fuel", "5000")
    with server_process(runner, "http-limits.wasm", flags=flags) as (addr, proc):
        def exchange(path):
            with socket.create_connection(addr, timeout=5) as conn, conn.makefile("rb") as stream:
                request(conn, b"GET", path, b"Connection: close\r\n")
                wire = stream.read()
            if path == b"/fast":
                assert wire.startswith(b"HTTP/1.1 200 OK") and wire.endswith(b"fast-ok"), wire
                return b"proto=HTTP/1.1 method=GET path=/fast status=200 bytes_in=58 bytes_out=64"
            assert wire.startswith(b"HTTP/1.1 500") and wire.endswith(b"out of fuel"), wire
            return (b"proto=HTTP/1.1 method=GET path=/burn status=500 bytes_in=58 bytes_out=131"
                    b' error="component error: out of fuel"')

        with ThreadPoolExecutor(max_workers=8) as pool:
            expected = list(pool.map(exchange, [b"/fast", b"/burn"] * 4))
        proc.terminate()
        log = shutdown_log(proc)
        assert all(line.startswith((prefix+b"0 ", prefix+b"1 ")) for line in log), log
        assert sorted(line[len(prefix)+2:] for line in log) == sorted(expected), log


def check_execution_limits(runner):
    """Compare complete responses and access logs, including recovery on a fresh Store."""
    fuel = b"component error: out of fuel"
    interrupt = b"component error: execution interrupted"
    timeout = b"component error: CanonicalAbi: HTTP request epoch_timeout expired"
    fast = (b"/fast", None)
    cases = (
        ("limits", ("--fuel", "5000"), ((b"/burn", fuel), fast)),
        ("limits", ("--fuel=0",), ((b"/fast", fuel),)),
        ("limits", ("--fuel=16",), ((b"/fast", fuel),)),
        ("limits", ("--fuel=17",), (fast, fast)),
        ("limits", ("--fuel=100016",), ((b"/burn", fuel),)),
        ("limits", ("--fuel=100017",), ((b"/burn", None),)),
        ("limits", ("--epoch-ms=80",), ((b"/hang", interrupt), fast)),
        ("drain", ("--epoch-ms", "80"), ((b"/slow", timeout), fast)),
    )
    for name, flags, requests in cases:
        guest = f"http-{name}.wasm"
        with server_process(runner, guest, flags=("--access-log", *flags)) as (addr, proc):
            expected = []
            for path, error in requests:
                started = time.monotonic()
                with socket.create_connection(addr, timeout=5) as conn, conn.makefile("rb") as stream:
                    # The 100k-fuel boundary checks count guest work. A busy
                    # interpreter can take over five seconds to reach it.
                    if path == b"/burn":
                        conn.settimeout(20)
                    request(conn, b"GET", path, b"Connection: close\r\n")
                    response = stream.read()
                if path in (b"/hang", b"/slow"):
                    elapsed = time.monotonic() - started
                    assert 0.06 <= elapsed < 3, (path, elapsed)
                if error:
                    wire = (b"HTTP/1.1 500 Internal Server Error\r\ncontent-type: text/plain\r\ncontent-length: "
                            + str(len(error)).encode() + b"\r\nconnection: close\r\n\r\n" + error)
                else:
                    wire = b"HTTP/1.1 200 OK\r\ncontent-length: 7\r\nconnection: close\r\n\r\nfast-ok"
                assert response == wire, (flags, path, response)
                expected.append(b"wtime-run: access worker=0 proto=HTTP/1.1 method=GET path=" + path
                                + b" status=" + wire[9:12] + b" bytes_in=58 bytes_out=" + str(len(wire)).encode()
                                + (b' error="' + error + b'"' if error else b""))
            proc.terminate()
            log = shutdown_log(proc)
            assert log == expected, (flags, log, expected)


def check_pooling(runner):
    def serve_pool(flags):
        return server_process(runner, "http-framing.wasm", flags=("--access-log", *flags))

    def access(proc, path, status):
        assert select.select([proc.stderr], [], [], 5)[0]
        record = proc.stderr.readline()
        assert b" path=" + path + f" status={status} ".encode() in record, record

    flag = "--pooling-max-instances"
    for raw, expected in (("0", f"{flag} must be >= 1"), ("4294967296", f"invalid integer `4294967296` for {flag}")):
        result = subprocess.run([runner, "serve", flag, raw, GUESTS / "http-limits.wasm"],
                                capture_output=True, timeout=5)
        assert result.returncode == 2 and result.stderr.splitlines()[0] == f"wtime-run: {expected}".encode(), result

    ok = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok"

    def exhausted(limit, resource="core instances"):
        msg = f"component error: maximum concurrent {resource} limit of {limit} reached".encode()
        return (b"HTTP/1.1 500 Internal Server Error\r\ncontent-type: text/plain\r\ncontent-length: "
                + str(len(msg)).encode() + b"\r\nconnection: close\r\n\r\n" + msg)

    with serve_pool((flag + "=1",)) as (addr, proc):
        assert framing_request(addr, b"/ok") == exhausted(1)
        access(proc, b"/ok", 500)
    with serve_pool(("--pooling",)) as (addr, proc):
        assert framing_request(addr, b"/ok") == ok
        access(proc, b"/ok", 200)

    # Extend the two-module fixture with core module 2 and instantiate
    # it once. Four definitions can exhaust a pool of three at request
    # time. Five violate a separate per-module limit at compilation.
    with tempfile.TemporaryDirectory() as td:
        raw = (GUESTS / "http-framing.wasm").read_bytes()
        guest = Path(td) / "extra.wasm"
        for resource, section, entry in (("memories", 5, b"\0\1"), ("tables", 4, b"\x70\0\1")):
            for n in (4, 5):
                module = b"\0asm\1\0\0\0" + bytes((section, n*len(entry)+1, n)) + entry*n
                guest.write_bytes(raw + bytes((1, len(module))) + module + b"\2\4\1\0\2\0")
                if n == 4:
                    with server_process(runner, guest, flags=(flag, "3")) as (addr, proc):
                        assert framing_request(addr, b"/ok") == exhausted(3, resource)
                else:
                    result = subprocess.run([runner, "serve", "--no-http2", "--addr=127.0.0.1:0",
                                             flag, "3", guest], capture_output=True, timeout=5)
                    expected = f"wtime-run: failed to compile \x60{guest}\x60: pool max_{resource}_per_module exceeded\n"
                    assert (result.returncode, result.stdout, result.stderr) == (1, b"", expected.encode()), result

    # The first response chunk proves that both core instances are live.
    # Withhold the POST body until another client has attempted admission.
    for n in (2, 3, 4):
        flags = ("--workers", "2", flag, str(n), "--pooling")
        with serve_pool(flags) as (addr, proc):
            with socket.create_connection(addr, timeout=5) as conn, conn.makefile("rb") as stream:
                request(conn, b"POST", b"/s", b"Content-Length: 16\r\nConnection: close\r\n")
                prefix = (b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n"
                          b"6\r\nchunk1\r\n")
                assert stream.read(len(prefix)) == prefix
                reply = framing_request(addr, b"/ok")
                assert reply == (exhausted(n) if n < 4 else ok), (n, reply)
                access(proc, b"/ok", 500 if n < 4 else 200)
                conn.sendall(b"0123456789abcdef")
                assert stream.read() == b"10\r\n0123456789abcdef\r\n0\r\n\r\n"
                access(proc, b"/s", 200)
            assert framing_request(addr, b"/ok") == ok
            access(proc, b"/ok", 200)


def check_access_log(runner):
    prefix = b"wtime-run: access worker=0 proto=HTTP/1."
    close = b" HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n"
    cases = (
        ("http-incoming.wasm", (
            (b"POST /hello" + close + b"Content-Length: 3\r\n\r\nabc",
             b"1 method=POST path=/hello status=201", b""),
            (b"GET /ok?foo=9 HTTP/1.0\r\n\r\n", b"0 method=GET path=/ok?foo=9 status=201", b""),
            (b"POST /x" + close + b"Transfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n",
             b"1 method=POST path=/x status=201", b""),
            (b"GET / HTTP/1.1\r\n\r\n", b"1 method=GET path= status=400", b'malformed HTTP request'),
            (b"POST /expect" + close + b"Expect: nope\r\nContent-Length: 1\r\n\r\n",
             b"1 method=POST path= status=417", b"expectation failed"),
        )),
        ("http-framing.wasm", (
            (b"GET /u" + close + b"\r\n", b"1 method=GET path=/u status=500",
             b"component error: outgoing-body dropped or handler returned without calling outgoing-body.finish"),
            (b"GET /d" + close + b"\r\n", b"1 method=GET path=/d status=200", b"HTTP response transmission failed"),
            (b"GET /t" + close + b"\r\n", b"1 method=GET path=/t status=200", b""),
        )),
    )
    for guest, exchanges in cases:
        with server_process(runner, guest, flags=("--access-log",)) as (addr, proc):
            expected = []
            for req, fields, error in exchanges:
                with socket.create_connection(addr, timeout=5) as conn, conn.makefile("rb") as stream:
                    conn.sendall(req)
                    reply = stream.read()
                assert reply.startswith(b"HTTP/1.1 " + fields[-3:] + b" "), reply
                line = prefix + fields + f" bytes_in={len(req)} bytes_out={len(reply)}".encode()
                if error:
                    line += b' error="' + error + b'"'
                expected.append(line)
            proc.terminate()
            actual = shutdown_log(proc)
            assert actual == expected, (actual, expected)

    # The interim response counts toward the POST, and the pipelined input
    # already read by its handler belongs to the next request.
    with server_process(runner, "http-keep.wasm", flags=("--access-log",)) as (addr, proc):
        with socket.create_connection(addr, timeout=5) as conn, conn.makefile("rb") as stream:
            conn.sendall(b"POST /one HTTP/1.1\r\nHost: localhost\r\nExpect: 100-continue\r\nContent-Length: 3\r\n\r\n")
            assert stream.read(25) == b"HTTP/1.1 100 Continue\r\n\r\n"
            conn.sendall(b"abcGET /two HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            read_echo(stream, b"/one|abc|tr=0")
            read_echo(stream, b"/two||tr=0", close=True)
        proc.terminate()
        actual = shutdown_log(proc)
        assert actual == [
            prefix + b"1 method=POST path=/one status=200 bytes_in=83 bytes_out=120",
            prefix + b"1 method=GET path=/two status=200 bytes_in=57 bytes_out=87",
        ], actual


def check_server(runner, regression=False, embedded=False):
    guest = "http-server.wasm" if regression else "http-incoming.wasm"
    with serve(runner, guest, mode="headers" if embedded else None) as addr:
        def send(data, status, expected=None):
            with socket.create_connection(addr, timeout=10) as conn:
                conn.sendall(data)
                resp = bytearray()
                while chunk := conn.recv(4096):
                    resp.extend(chunk)
            assert resp.startswith(b"HTTP/1.1 " + status + b"\r\n"), resp
            if expected is not None:
                assert b"\r\nx-handled: aot\r\n" in resp.lower(), resp
                assert resp.partition(b"\r\n\r\n")[2] == expected, resp

            return resp

        if regression:
            # The CLI does not expose the test's raised header quota.
            ok = b"200 OK"
            close = b"Connection: close\r\n\r\n"
            head = send(b"HEAD /head HTTP/1.1\r\nHost: localhost\r\n" + close, ok)
            assert head.endswith(b"\r\n\r\n"), head
            empty = send(b"GET /204 HTTP/1.1\r\nHost: localhost\r\n" + close, b"204 No Content")
            assert empty.endswith(b"\r\n\r\n") and b"content-length" not in empty.lower(), empty
            assert b"transfer-encoding" not in empty.lower(), empty
            trailers = send(b"POST /trailers HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n"
                            b"Transfer-Encoding: chunked\r\n\r\n2\r\nhi\r\n0\r\nX-Client-Trailer: req-ok\r\n\r\n", ok)
            assert b"transfer-encoding: chunked" in trailers.lower(), trailers
            assert b"4\r\ntr=1\r\n" in trailers and b"x-server-trailer: resp-ok" in trailers.lower(), trailers
            send(b"GET /head HTTP/1.1\r\nUser-Agent: test\r\n" + close, b"400 Bad Request")
            send(b"GET /head HTTP/1.1\r\nHost: a.local\r\nHost: b.local\r\n" + close, b"400 Bad Request")
            if embedded:
                headers = b"".join(f"X-Custom-{i}: val{i}\r\n".encode() for i in range(270))
                reply = send(b"GET /many-headers HTTP/1.1\r\nHost: localhost\r\n" + headers + b"\r\n", ok)
                assert reply.endswith(b"headers-ok"), reply
            return

        ok = b"201 Created"
        send(b"GET /live-get HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n", ok, b"/live-get|")
        send(b"POST /live-post HTTP/1.1\r\nHost: localhost\r\nContent-Length: 9\r\n"
             b"Connection: close\r\n\r\nbody-live", ok, b"/live-post|body-live")
        send(b"POST /bad HTTP/1.1\r\nHost: localhost\r\nContent-Length: 4\r\n"
             b"Transfer-Encoding: chunked\r\n\r\n0\r\n\r\n", b"400 Bad Request")
def request(conn, method, path, headers=b"", body=b""):
    conn.sendall(method + b" " + path + b" HTTP/1.1\r\nHost: localhost\r\n" + headers + b"\r\n" + body)


def read_echo(stream, body, close=False):
    status = stream.readline()
    assert status == b"HTTP/1.1 200 OK\r\n", status
    fields = {}
    while (line := stream.readline()) != b"\r\n":
        assert line and b":" in line, line
        name, value = line.split(b":", 1)
        fields[name.lower()] = value.strip()
    assert fields[b"x-keep-alive"] == b"yes", fields
    assert fields[b"connection"] == (b"close" if close else b"keep-alive"), fields
    size = int(fields[b"content-length"])
    received = stream.read(size)
    assert received == body, (received, body)
    if close:
        assert stream.read(1) == b""


def check_persistent(runner):
    with serve(runner, "http-keep.wasm") as addr:
        with socket.create_connection(addr, timeout=5) as conn, conn.makefile("rb") as stream:
            request(conn, b"GET", b"/first")
            read_echo(stream, b"/first||tr=0")
            request(conn, b"POST", b"/second", b"Content-Length: 11\r\n", b"hello-world")
            read_echo(stream, b"/second|hello-world|tr=0")
            request(conn, b"POST", b"/chunked", b"Transfer-Encoding: chunked\r\n",
                    b"5\r\nchunk\r\n0\r\nX-Req-Trailer: verified\r\n\r\n")
            read_echo(stream, b"/chunked|chunk|tr=1")
            request(conn, b"GET", b"/close", b"Connection: close\r\n")
            read_echo(stream, b"/close||tr=0", close=True)

        # The second client must finish while the first is still uploading.
        with socket.create_connection(addr, timeout=5) as slow, slow.makefile("rb") as stream:
            request(slow, b"POST", b"/partial", b"Connection: close\r\nContent-Length: 5\r\n", b"a")
            with socket.create_connection(addr, timeout=5) as other, other.makefile("rb") as second:
                request(other, b"GET", b"/other", b"Connection: close\r\n")
                read_echo(second, b"/other||tr=0", close=True)
            slow.sendall(b"bcde")
            read_echo(stream, b"/partial|abcde|tr=0", close=True)

        with socket.create_connection(addr, timeout=5) as conn, conn.makefile("rb") as stream:
            conn.sendall(b"GET /one HTTP/1.1\r\nHost: localhost\r\n\r\n"
                         b"GET /two HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            read_echo(stream, b"/one||tr=0")
            read_echo(stream, b"/two||tr=0", close=True)

        check_continue(addr)
        with socket.create_connection(addr, timeout=5) as conn, conn.makefile("rb") as stream:
            request(conn, b"POST", b"/unsupported", b"Expect: other\r\nContent-Length: 99\r\n")
            assert stream.read() == (b"HTTP/1.1 417 Expectation Failed\r\ncontent-length: 18\r\n"
                                     b"connection: close\r\n\r\nExpectation Failed")

    for fixture, data, status in (
        ("http-old.wasm", b"GET /http10 HTTP/1.0\r\nConnection: keep-alive\r\n\r\n", b"200 OK"),
        ("http-info.wasm", b"GET /info HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\n",
         b"500 Internal Server Error"),
    ):
        with serve(runner, fixture) as addr, socket.create_connection(addr, timeout=5) as conn:
            conn.sendall(data)
            with conn.makefile("rb") as stream:
                raw = stream.read()
            assert raw.startswith(b"HTTP/1.1 " + status + b"\r\n"), raw
            assert b"connection: close\r\n" in raw.lower(), raw
            if fixture == "http-old.wasm":
                assert b"transfer-encoding" not in raw.lower(), raw
                assert b"content-length: 12\r\n" in raw and raw.endswith(b"\r\n\r\npayload-body"), raw


def check_continue(addr):
    with socket.create_connection(addr, timeout=5) as conn, conn.makefile("rb") as stream:
        request(conn, b"POST", b"/expect", b"Content-Length: 11\r\nExpect: 100-continue\r\n")
        assert stream.readline() == b"HTTP/1.1 100 Continue\r\n"
        assert stream.readline() == b"\r\n"
        conn.sendall(b"hello world")
        read_echo(stream, b"/expect|hello world|tr=0")
        request(conn, b"GET", b"/after-expect", b"Connection: close\r\n")
        read_echo(stream, b"/after-expect||tr=0", close=True)


def check_streaming(runner):
    with serve(runner, "http-sse.wasm") as addr:
        for old in (False, True):
            with socket.create_connection(addr, timeout=10) as conn, conn.makefile("rb") as stream:
                if old:
                    conn.sendall(b"GET /sse HTTP/1.0\r\n\r\n")
                else:
                    request(conn, b"GET", b"/sse")
                assert stream.readline() == b"HTTP/1.1 200 OK\r\n"
                fields = {}
                while (line := stream.readline()) != b"\r\n":
                    assert line and b":" in line, line
                    k, v = line.split(b":", 1)
                    fields[k.lower()] = v.strip().lower()
                assert fields[b"content-type"] == b"text/event-stream", fields
                assert fields[b"connection"] == (b"close" if old else b"keep-alive"), fields
                assert fields.get(b"transfer-encoding") == (None if old else b"chunked"), fields
                arrivals = []
                for item in (b"data: tick-1\n\n", b"data: tick-2\n\n"):
                    if not old:
                        assert int(stream.readline(), 16) == len(item)
                    assert stream.read(len(item)) == item
                    if not old:
                        assert stream.read(2) == b"\r\n"
                    arrivals.append(time.monotonic())
                # The guest waits 240 ms between blocking flushes.
                assert arrivals[1] - arrivals[0] >= 0.120, arrivals
                if not old:
                    assert stream.readline() == b"0\r\n"
                    assert stream.readline().lower() == b"x-stream-done: yes\r\n"
                    assert stream.readline() == b"\r\n"
                    request(conn, b"GET", b"/after-sse", b"Connection: close\r\n")
                    reply = stream.read()
                    assert reply.startswith(b"HTTP/1.1 200 OK\r\n"), reply
                    assert b"connection: close\r\n" in reply.lower(), reply
                    assert reply.endswith(b"\r\n\r\nhttp|/after-sse||tr=0"), reply
                assert stream.read(1) == b""


def framing_request(addr, path):
    with socket.create_connection(addr, timeout=10) as conn, conn.makefile("rb") as stream:
        close = b"Connection: close\r\n"
        if path == b"/s":
            request(conn, b"POST", path, close + b"Content-Length: 16\r\n", b"0123456789abcdef")
        elif path == b"/i":
            request(conn, b"POST", path, close + b"Transfer-Encoding: chunked\r\n",
                    b"11\r\n0123456789abcdefg\r\n0\r\n\r\n")
        else:
            request(conn, b"HEAD" if path == b"/n" else b"GET", path, close)
        return stream.read()


def check_framing(runner):
    with serve(runner, "http-framing.wasm") as addr:
        for path in (b"/u", b"/p", b"/n"):
            reply = framing_request(addr, path)
            msg = (b"component incoming-handler::handle returned without setting response-outparam"
                   if path == b"/n" else b"outgoing-body dropped or handler returned without calling outgoing-body.finish")
            diag = b"component error: " + msg
            expected = (b"HTTP/1.1 500 Internal Server Error\r\ncontent-type: text/plain\r\ncontent-length: "
                        + str(len(diag)).encode() + b"\r\nconnection: close\r\n\r\n" + (b"" if path == b"/n" else diag))
            assert reply == expected, (path, reply)
        ok = b"HTTP/1.1 200 OK\r\n"
        chunks = b"transfer-encoding: chunked\r\nconnection: close\r\n\r\n"
        for path, tail in (
            (b"/d", chunks + b"6\r\nchunk1\r\n"),
            (b"/c", b"content-length: 5\r\nconnection: close\r\n\r\nhello"),
            (b"/t", b"trailer: x-check\r\n" + chunks + b"5\r\nhello\r\n0\r\nx-check: ok\r\n\r\n"),
            (b"/m", b"content-length: 16\r\nconnection: close\r\n\r\n0123456789abcdef"),
            (b"/s", chunks + b"6\r\nchunk1\r\n10\r\n0123456789abcdef\r\n0\r\n\r\n"),
        ):
            reply = framing_request(addr, path)
            assert reply == ok + tail, (path, reply)


def receive_body(stream, expected):
    status = stream.readline()
    assert status == b"HTTP/1.1 200 OK\r\n", status
    fields = {}
    while (line := stream.readline()) != b"\r\n":
        assert b":" in line, line
        key, value = line.split(b":", 1)
        fields[key.lower()] = value.strip()
    body = stream.read(int(fields[b"content-length"]))
    assert body == expected, (body, expected)
    return fields


def hash_body(data, trailers):
    value = 0xcbf29ce484222325
    for byte in data:
        value = ((value ^ byte) * 0x100000001b3) & 0xffffffffffffffff
    return f"len={len(data):08x};fnv64={value:016x};tr={trailers}".encode()


CHUNKED = b"Transfer-Encoding: chunked\r\n"


def early_request(addr, overlap=False):
    with socket.create_connection(addr, timeout=5) as conn, conn.makefile("rb") as stream:
        chunk = b"2000\r\n" + b"E" * 8192 + b"\r\n"
        request(conn, b"POST", b"/e", CHUNKED, chunk)
        receive_body(stream, b"early-ok")
        # Never send the rest until both handlers have produced a response.
        if overlap:
            with socket.create_connection(addr, timeout=5) as other, other.makefile("rb") as second:
                request(other, b"GET", b"/ok", b"Connection: close\r\n")
                receive_body(second, b"ok")
        conn.sendall(chunk * 10 + b"0\r\nX-Late-Trailer: ok\r\n\r\n")
        if overlap:
            request(conn, b"GET", b"/ok", b"Connection: close\r\n")
            receive_body(stream, b"ok")
        assert stream.read() == b""


def check_uploads(runner):
    with serve(runner, "http-framing.wasm") as addr:
        with socket.create_connection(addr, timeout=5) as conn, conn.makefile("rb") as stream:
            request(conn, b"POST", b"/f", CHUNKED, (b"4000\r\n" + b"Z"*16384 + b"\r\n")*8
                    + b"0\r\nX-Finish-Trailer: arrived\r\n\r\n")
            receive_body(stream, b"tr=1")
            request(conn, b"GET", b"/ok", b"Connection: close\r\n")
            receive_body(stream, b"ok")
        early_request(addr, overlap=True)
    with serve(runner, "http-hash.wasm") as addr:
        with socket.create_connection(addr, timeout=10) as conn, conn.makefile("rb") as stream:
            request(conn, b"POST", b"/hash", CHUNKED)
            data = bytearray()
            for idx in range(32):
                chunk = bytes((idx*31+(i & 255)+(i >> 8)) % 256 for i in range(8192))
                data.extend(chunk)
                conn.sendall(b"2000\r\n" + chunk + b"\r\n")
                if idx % 8 == 7:
                    time.sleep(0.01)
            conn.sendall(b"0\r\nX-Stream-Checksum: verified\r\n\r\n")
            fields = receive_body(stream, hash_body(data, 1))
            assert fields[b"connection"] == b"keep-alive", fields
            short = b"follow-up-keepalive-payload"
            request(conn, b"POST", b"/hash2", f"Content-Length: {len(short)}\r\nConnection: close\r\n".encode(), short)
            receive_body(stream, hash_body(short, 0))


def check_upload_limits(harness):
    with serve(harness, "http-framing.wasm", mode="early", expected_stdout=b"bytes=00016000;tr=1") as addr:
        early_request(addr)
    with serve(harness, "http-hash.wasm", mode="upload") as addr:
        # Exercise a rejection while more than one 8 KiB buffer of
        # input is still queued, both before and after handler startup.
        for chunks in ((5000,), (3000, 2000), (30000,), (3000, 30000)):
            with socket.create_connection(addr, timeout=5) as conn, conn.makefile("rb") as stream:
                request(conn, b"POST", b"/too-big", CHUNKED + b"Connection: close\r\n")
                for size in chunks:
                    conn.sendall(f"{size:x}\r\n".encode() + b"A"*size + b"\r\n")
                    if len(chunks) > 1 and size == chunks[0]:
                        time.sleep(0.15)
                conn.sendall(b"0\r\n\r\n")
                reply = stream.read()
                assert reply.startswith(b"HTTP/1.1 413 ") and b"connection: close\r\n" in reply, reply
    with serve(harness, "http-framing.wasm", mode="trickle") as addr:
        with socket.create_connection(addr, timeout=3) as conn:
            start = time.monotonic()
            # This route waits for trailers. Keep sending new bytes so an
            # incorrectly refreshed deadline could never fire.
            request(conn, b"POST", b"/f", b"Content-Length: 40\r\n")
            for _ in range(20):
                if select.select([conn], [], [], 0.05)[0]:
                    break
                conn.sendall(b"a")
            reply = conn.recv(4096)
            assert reply.startswith(b"HTTP/1.1 400 "), reply
            assert 0.2 <= time.monotonic()-start < 1.2
    print("  [PASS] HTTP early response, late trailers, cumulative upload quota and deadline")


def read_metrics(proc, guest_output=b""):
    stdout, stderr = proc.communicate(timeout=10)
    assert proc.returncode == 0 and not stderr, (proc.returncode, stdout, stderr)
    assert stdout.startswith(guest_output), stdout
    return [line.split(b" ", 7) for line in stdout[len(guest_output):].splitlines()]


def check_metrics(harness):
    """Match the callback assertions in v070_production_server.rs."""
    def exchange(path):
        with socket.create_connection(addr, timeout=5) as conn, conn.makefile("rb") as stream:
            request(conn, b"GET", path, b"Connection: close\r\n")
            return stream.read()

    with server_process(harness, "http-metrics.wasm", mode="metrics") as (addr, proc):
        with ThreadPoolExecutor(max_workers=8) as pool:
            replies = list(pool.map(exchange, [b"/fast"] * 8))
        for reply in replies:
            assert reply.startswith(b"HTTP/1.1 200 OK") and reply.endswith(b"fast-ok"), reply
        events = read_metrics(proc)
        assert len(events) == 8, events
        for worker, *fields in events:
            assert worker in (b"0", b"1") and fields == [b"HTTP/1.1", b"GET", b"/fast", b"200", b"58", b"64", b""], fields

    for mode, path, error in (
        ("metrics-fuel", b"/burn", b"component error: out of fuel"),
        ("metrics-epoch", b"/hang", b"component error: execution interrupted"),
    ):
        with server_process(harness, "http-limits.wasm", mode=mode) as (addr, proc):
            start = time.monotonic()
            failed = exchange(path)
            assert time.monotonic() - start < 3
            assert failed.startswith(b"HTTP/1.1 500") and failed.endswith(error), failed
            assert exchange(b"/fast").endswith(b"fast-ok")
            events = read_metrics(proc)
            assert events == [
                [b"0", b"HTTP/1.1", b"GET", path, b"500", b"58", str(len(failed)).encode(), error],
                [b"0", b"HTTP/1.1", b"GET", b"/fast", b"200", b"58", b"64", b""],
            ], events
    # Two available connections constrain an eight-worker request to
    # two actual workers. Keep the first open to force the second worker
    # to handle a malformed request while a large path crosses the IPC.
    with server_process(harness, "http-limits.wasm", mode="metrics-shared") as (addr, proc):
        with socket.create_connection(addr, timeout=5) as conn, conn.makefile("rb") as stream:
            path = b"/fast?q=" + b"x"*(8192-len(b"/fast?q="))
            request(conn, b"GET", path)
            headers = receive_body(stream, b"fast-ok")
            assert headers[b"connection"] == b"keep-alive"
            with socket.create_connection(addr, timeout=5) as bad, bad.makefile("rb") as error:
                bad.sendall(b"GET /bad HTTP/1.1\r\nConnection: close\r\n\r\n")
                assert error.read().startswith(b"HTTP/1.1 400")
            conn.sendall(b"GET /fast HTTP/1.1\r\nHost: localhost\r\n\r\n"*2)
            headers = receive_body(stream, b"fast-ok")
            assert headers[b"connection"] == b"close" and not stream.read(1)
        events = read_metrics(proc)
        assert len(events) == 3, len(events)
        by_path = {event[3]: event for event in events}
        assert set(by_path) == {path, b"/fast", b""}
        assert by_path[path][0] == by_path[b"/fast"][0]
        assert {by_path[path][0], by_path[b""][0]} == {b"0", b"1"}
        assert by_path[b""][4] == b"400" and by_path[b""][7] == b"malformed HTTP request"
    print("  [PASS] 15 HTTP request callbacks, two-worker admission, large paths and errors")


def check_contexts(harness):
    # streaming_https_server.rs checks that a failed factory on HEAD
    # returns 500 with no body. Also check GET, recovery and a local quota.
    with server_process(harness, "http-framing.wasm", mode="factory") as (addr, proc):
        def exchange(method, path):
            with socket.create_connection(addr, timeout=5) as conn, conn.makefile("rb") as stream:
                request(conn, method, path, b"Connection: close\r\n")
                return stream.read()
        first = framing_request(addr, b"/s")
        assert first.endswith(b"a\r\n0123456789\r\n0\r\n\r\n"), first
        error = b"component error: CanonicalAbi: simulated make_ctx failure"
        head = exchange(b"HEAD", b"/ctx-err")
        get = exchange(b"GET", b"/ctx-err")
        assert head.startswith(b"HTTP/1.1 500 ") and head.endswith(b"\r\n\r\n"), head
        assert get == head + error, get
        last = framing_request(addr, b"/s")
        assert last.endswith(b"10\r\n0123456789abcdef\r\n0\r\n\r\n"), last
        events = read_metrics(proc, b"s1=0a;s2=1;rem=06s1=10;s2=1;rem=00")
        assert [row[4] for row in events] == [b"200", b"500", b"500", b"200"], events
        for row, wire in zip(events[1:3], (head, get)):
            assert row[6:] == [str(len(wire)).encode(), error], row
    print("  [PASS] HTTP context creation, HEAD and GET errors, metrics and recovery")


def check_many_clients(harness):
    with server_process(harness, "http-multi.wasm", mode="multi") as (addr, proc):
        def exchange(client):
            with socket.create_connection(addr, timeout=10) as conn, conn.makefile("rb") as stream:
                path = f"/w-{client}-".encode()
                request(conn, b"GET", path+b"1")
                receive_body(stream, b"http|" + path + b"1||tr=0")
                payload = f"body-{client}".encode()
                headers = f"Content-Length: {len(payload)}\r\nConnection: close\r\n".encode()
                request(conn, b"POST", path+b"2", headers, payload)
                reply = receive_body(stream, b"http|" + path + b"2|" + payload + b"|tr=0")
                assert reply[b"connection"] == b"close" and not stream.read(1), reply
        with ThreadPoolExecutor(max_workers=64) as pool:
            list(pool.map(exchange, range(64)))
        records = read_metrics(proc)
        assert records.count([b"context"]) == 128, records
        events = [row for row in records if row != [b"context"]]
        assert len(events) == 128, events
        by_path = {}
        for worker, protocol, method, path, code, received, sent, error in events:
            assert protocol == b"HTTP/1.1" and code == b"200" and not error, path
            assert 0 <= int(worker) < 4 and int(received) > 0 and int(sent) > 0
            assert method == (b"GET" if path.endswith(b"-1") else b"POST")
            by_path[path] = worker
        for i in range(64):
            assert by_path[f"/w-{i}-1".encode()] == by_path[f"/w-{i}-2".encode()]
    print("  [PASS] HTTP four workers, 64 clients, 128 contexts and callbacks, connection affinity and global cap")


def check_options(harness):
    from contextlib import ExitStack

    with serve(harness, "http-keep.wasm", mode="cap") as addr, ExitStack() as stack:
        # Force all four clients to progress before any sends a second request.
        clients = []
        for i in range(4):
            conn = stack.enter_context(socket.create_connection(addr, timeout=5))
            stream = stack.enter_context(conn.makefile("rb"))
            clients.append((conn, stream))
            request(conn, b"GET", f"/c{i}-1".encode())
        for i, (_, stream) in enumerate(clients):
            read_echo(stream, f"/c{i}-1||tr=0".encode())
        for i, (conn, stream) in enumerate(clients):
            request(conn, b"GET", f"/c{i}-2".encode())
            read_echo(stream, f"/c{i}-2||tr=0".encode(), close=True)

    with serve(harness, "http-keep.wasm", mode="expect") as addr:
        check_continue(addr)
        with socket.create_connection(addr, timeout=5) as conn, conn.makefile("rb") as stream:
            request(conn, b"POST", b"/too-big", b"Content-Length: 9999\r\nExpect: 100-continue\r\n")
            rejected = stream.read()
            assert rejected.startswith(b"HTTP/1.1 400 Bad Request\r\n") and b"100 Continue" not in rejected, rejected

    check_server(harness, regression=True, embedded=True)
    diagnostics = b"fin_err=1cl_err=1cw=1:0;fl=0;fn=0s1=0a;s2=1;rem=06"
    with serve(harness, "http-framing.wasm", mode="framing", expected_stdout=diagnostics) as addr:
        for path, status, suffix in (
            (b"/p", 500, b"outgoing-body.finish"),
            (b"/c", 200, b"\r\n\r\nhello"),
            (b"/t", 200, b"5\r\nhello\r\n0\r\nx-check: ok\r\n\r\n"),
            (b"/m", 200, b"\r\n\r\n0123456789abcdef"),
            (b"/s", 200, b"6\r\nchunk1\r\na\r\n0123456789\r\n0\r\n\r\n"),
            (b"/i", 413, b""),
        ):
            reply = framing_request(addr, path)
            assert reply.startswith(f"HTTP/1.1 {status} ".encode()) and reply.endswith(suffix), (path, reply)
    print("  [PASS] HTTP streaming trailers, write quota and destination-first splice")
    print("  [PASS] HTTP concurrent clients, per-connection and total caps, Expect and header quotas")


def check_output_flush(harness):
    """Keep the response socket stalled while the guest rechecks its permit."""
    header = b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n"
    for mode in ("full", "poll", "upload", "deadline"):
        tx, rx = socket.socketpair()
        with tx, rx:
            tx.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 4096)
            tx.setblocking(False)
            rx.settimeout(8)
            prefix = header + b"10000\r\n" + b"a" * 65536 + b"\r\n"
            if mode == "full":
                # Match the original 10-byte flush and 16-byte quota
                # with a socket that cannot accept even the headers.
                filled = 0
                try:
                    while True:
                        filled += tx.send(b"." * 4096)
                except BlockingIOError:
                    pass
                prefix = b"." * filled + header + b"a\r\n" + b"a" * 10 + b"\r\n"
            cmd = [harness, "--allow-files", GUESTS, "--", GUESTS / "http-client.wasm", mode]
            with subprocess.Popen(cmd, stdin=tx, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as proc:
                tx.close()
                try:
                    if mode != "upload":
                        assert select.select([proc.stdout], [], [], 4)[0], "flush blocked before the reader started"
                        marker = proc.stdout.readline()
                        if marker != b"stalled\n":
                            raise AssertionError((marker, proc.communicate(timeout=2)))
                    if mode != "deadline":
                        with rx.makefile("rb") as stream:
                            wire = stream.read(len(prefix))
                            if mode == "upload" and wire == prefix:
                                rx.sendall(b"ok")
                            wire += stream.read()
                    result = proc.communicate(timeout=3)
                    assert proc.returncode == 0 and result == (b"", b""), (mode, result)
                    if mode != "deadline":
                        assert wire == prefix + b"6\r\nabcdef\r\n", (mode, len(wire), wire[:100], wire[-32:])
                finally:
                    if proc.poll() is None:
                        proc.kill()
    print("  [PASS] Preview 2 HTTP output backpressure, pollable readiness and flush progress")


def check_client(harness):
    """Run the same outbound exchanges as reactor_http_tls and remediation_regressions."""
    def read(conn, method, path):
        data = bytearray()
        end = b"0\r\nx-out-trailer: sent-ok\r\n\r\n" if path == "/echo-req" else b"\r\n\r\n"
        while end not in data:
            chunk = conn.recv(4096)
            assert chunk and len(data) < 65536, (method, path, data)
            data.extend(chunk)
        assert data.startswith(f"{method} {path} HTTP/1.1\r\n".encode()), data
        return data

    def reply(conn, payload):
        conn.sendall(f"HTTP/1.1 200 OK\r\nContent-Length: {len(payload)}\r\n"
                     "Connection: keep-alive\r\n\r\n".encode() + payload)

    for mode in ("pool", "methods", "timeouts"):
        guest = "http-options.wasm" if mode == "timeouts" else "http-client.wasm"
        with socket.socket() as server:
            server.bind(("127.0.0.1", 0))
            server.listen()
            server.settimeout(5)

            def accept():
                conn = server.accept()[0]
                conn.settimeout(5)
                return conn

            cmd = [harness, "--allow-files", GUESTS, "--", GUESTS / guest, f"127.0.0.1:{server.getsockname()[1]}", mode]
            with subprocess.Popen(cmd) as proc:
                try:
                    if mode == "pool":
                        with accept() as conn:
                            for path in [f"/req-{i}" for i in range(5)] + ["/close-after-send"]:
                                read(conn, "GET", path)
                                reply(conn, f"reused:{path}".encode())
                        with accept() as conn:
                            read(conn, "GET", "/after-stale")
                            reply(conn, b"reused:/after-stale")
                            read(conn, "GET", "/retry")
                        with accept() as conn:
                            read(conn, "GET", "/retry")
                            reply(conn, b"retried")
                            read(conn, "GET", "/partial")
                            conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\n\r\na")
                    elif mode == "methods":
                        with accept() as conn:
                            read(conn, "GET", "/warm-then-drop")
                            reply(conn, b"warmed")
                            read(conn, "get", "/no-retry")
                        with accept() as tunnel:
                            read(tunnel, "CONNECT", "example.com:443")
                            tunnel.sendall(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                            with accept() as conn:
                                read(conn, "GET", "/after-connect")
                                reply(conn, b"GET:/after-connect")
                    else:
                        with accept() as conn:
                            read(conn, "GET", "/early-hints")
                            conn.sendall(b"HTTP/1.1 103 Early Hints\r\nLink: </a>\r\n\r\n")
                            reply(conn, b"ok")
                            reply(conn, read(conn, "POST", "/echo-req"))
                            # No bytes may be sent for /never-sent on either a new
                            # socket or this one, even when its deadline expires.
                            read(conn, "GET", "/slow-mid-body")
                            conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\no")
                            time.sleep(0.25)
                        with accept() as conn:
                            for _ in range(2):
                                read(conn, "GET", "/quota-ok")
                                reply(conn, b"ok")
                    assert proc.wait(timeout=5) == 0, mode
                    assert not select.select([server], [], [], 0)[0], f"unexpected extra connection in {mode}"
                finally:
                    if proc.poll() is None:
                        proc.kill()
    print("  [PASS] HTTP client pooling, stale sockets, case-sensitive retry, CONNECT, trailers, timeouts and quota")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--runner", type=Path, default=ROOT / "build/wtime-run")
    parser.add_argument("--oracle", type=Path)
    args = parser.parse_args()
    for runner in filter(None, (args.oracle, args.runner)):
        check_serve_errors(runner)
        check_command(runner)
        check_localhost(runner)
        check_server(runner)
        check_server(runner, regression=True)
        check_persistent(runner)
        check_streaming(runner)
        check_framing(runner)
        check_uploads(runner)
        check_shutdown(runner)
        check_graceful_drain(runner)
        check_execution_limits(runner)
        check_workers(runner)
        check_pooling(runner)
        check_access_log(runner)
        print(f"{runner}: 6 serve errors, 2 pool option errors, 1 timer and HTTP command, "
              "91 HTTP/1.x server exchanges matched", flush=True)


if __name__ == "__main__":
    main()
