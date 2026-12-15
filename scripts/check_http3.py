"""Run the Preview 3 HTTP/1.1 handler from v070_production_server.rs."""
import argparse
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
import os
import re
import select
import signal
import socket
import time

from check_http import ROOT, request, server_process, shutdown_log


def check_deadlines(runner: Path):
    """Run the two deadline cases from v070 as independent CLI servers."""
    flags = ("--workers", "1", "--access-log")
    prefix = b"wtime-run: access worker=0 proto=HTTP/1.1 method=GET path="

    def fetch(addr, path):
        with socket.create_connection(addr, timeout=5) as conn, conn.makefile("rb") as stream:
            start = time.monotonic()
            request(conn, b"GET", path, b"Connection: close\r\n")
            return stream.read(), time.monotonic() - start

    with server_process(runner, "p3-epoch.wasm", flags=(*flags, "--epoch-ms=60")) as (short, a), \
            server_process(runner, "http-isolated.wasm", flags=(*flags, "--epoch-ms=2000")) as (long, b), \
            ThreadPoolExecutor(max_workers=2) as pool:
        slow = pool.submit(fetch, long, b"/slow")
        data, elapsed = fetch(short, b"/stream")
        assert elapsed < 0.9 and data == (
            b"HTTP/1.1 200 OK\r\nx-mode: live\r\ntransfer-encoding: chunked\r\n"
            b"connection: close\r\n\r\n8\r\nchunk-1\n\r\n"), (elapsed, data)
        data, elapsed = slow.result()
        assert elapsed >= 0.2 and data == (
            b"HTTP/1.1 200 OK\r\ncontent-length: 9\r\nconnection: close\r\n\r\nslow-done"), (elapsed, data)
        a.terminate()
        b.terminate()
        log = shutdown_log(a)
        assert log == [prefix + b'/stream status=200 bytes_in=60 bytes_out=93 '
                       b'error="CanonicalAbi: HTTP request epoch_timeout expired"'], log
        log = shutdown_log(b)
        assert log == [prefix + b"/slow status=200 bytes_in=58 bytes_out=66"], log

    check_inflight(runner)


def check_inflight(runner: Path, *, simultaneous=False, timeout=180):
    flags = ("--workers", "1", "--access-log")
    prefix = b"wtime-run: access worker=0 proto=HTTP/1.1 method=GET path="
    # No fuel or epoch limit. Only the shutdown signal can interrupt the loop.
    with server_process(runner, "http-hang.wasm", flags=(*flags, f"--shutdown-timeout-ms={timeout}")) as (addr, proc):
        with socket.create_connection(addr, timeout=5) as conn, conn.makefile("rb") as stream:
            # The bind banner can precede prelinking. Confirm this connection
            # is being served before starting the shutdown clock.
            request(conn, b"GET", b"/fast", b"Connection: keep-alive\r\n")
            assert stream.readline() == b"HTTP/1.1 200 OK\r\n"
            while (line := stream.readline()) != b"\r\n":
                assert line and b":" in line, line
            assert stream.read(7) == b"fast-ok"
            # A worker can send the body before the listener has joined
            # it. Start the upstream 40 ms delay only on a reusable peer.
            assert select.select([proc.stderr], [], [], 5)[0], "missing /fast access log"
            fast = proc.stderr.readline()
            # For the Goose regression case, pause only this listener so
            # that it observes both events in one poll. The Rust host can
            # dispatch either event first, so compare it at the original delay.
            if simultaneous:
                proc.send_signal(signal.SIGSTOP)
            try:
                if simultaneous:
                    _, status = os.waitpid(proc.pid, os.WUNTRACED)
                    assert os.WIFSTOPPED(status)
                request(conn, b"GET", b"/hang", b"Connection: close\r\n")
                if not simultaneous:
                    time.sleep(0.04)
                start = time.monotonic()
                proc.terminate()
            finally:
                if simultaneous:
                    proc.send_signal(signal.SIGCONT)
            data = stream.read()
            log = shutdown_log(proc, fast)
            elapsed = time.monotonic() - start
            if timeout == 0:
                assert not data and log == [prefix + b"/fast status=200 bytes_in=63 bytes_out=69"], (data, log)
                return
            assert 0.17 <= elapsed < 2 and data == (
                b"HTTP/1.1 500 Internal Server Error\r\ncontent-type: text/plain\r\ncontent-length: 38\r\n"
                b"connection: close\r\n\r\ncomponent error: execution interrupted"), (elapsed, data, log)
            assert log == [prefix + b"/fast status=200 bytes_in=63 bytes_out=69",
                           prefix + b'/hang status=500 bytes_in=58 bytes_out=141 '
                           b'error="component error: execution interrupted"'], log


def check(runner: Path):
    check_deadlines(runner)
    flags = ("--workers", "4", "--pooling", "--pooling-max-instances", "64", "--access-log")
    with server_process(runner, "p3-live.wasm", flags=flags) as (addr, proc):
        def connect():
            return socket.create_connection(addr, timeout=10)

        def hello(_):
            with connect() as conn, conn.makefile("rb") as stream:
                request(conn, b"GET", b"/hello", b"Connection: close\r\n")
                data = stream.read()
                assert data == head + b"close\r\n\r\nhello-p3", data

        with connect() as conn, conn.makefile("rb") as stream:
            start = time.monotonic()
            request(conn, b"GET", b"/stream", b"Connection: close\r\n")
            prefix = bytearray()
            while not prefix.endswith(b"chunk-1\n"):
                line = stream.readline()
                assert line and len(prefix) < 4096, prefix
                prefix.extend(line)
            first = time.monotonic() - start
            rest = stream.read()
            total = time.monotonic() - start
            assert prefix == (b"HTTP/1.1 200 OK\r\nx-mode: live\r\ntransfer-encoding: chunked\r\n"
                              b"connection: close\r\n\r\n8\r\nchunk-1\n"), prefix
            assert rest == b"\r\n8\r\nchunk-2\n\r\n0\r\nx-p3-trailer: done\r\n\r\n", rest
            assert first < 0.190 and total >= 0.200, (first, total)
        with connect() as conn, conn.makefile("rb") as stream:
            request(conn, b"POST", b"/echo", b"Transfer-Encoding: chunked\r\nConnection: close\r\n",
                    b"6\r\nalpha-\r\n5\r\nbeta-\r\n5\r\ngamma\r\n0\r\nx-req-tr: present\r\n\r\n")
            data = stream.read()
            assert data == (b"HTTP/1.1 201 Created\r\nx-handler: wasi-p3\r\nx-req-trailer: yes\r\n"
                            b"transfer-encoding: chunked\r\nconnection: close\r\n\r\n"
                            b"10\r\nalpha-beta-gamma\r\n0\r\nx-resp-tr: ok\r\n\r\n"), data
        head = b"HTTP/1.1 200 OK\r\nx-handler: wasi-p3\r\ncontent-length: 8\r\nconnection: "
        with connect() as conn, conn.makefile("rb") as stream:
            for method, connection in ((b"GET", b"keep-alive"), (b"HEAD", b"keep-alive"), (b"GET", b"close")):
                request(conn, method, b"/hello", b"Connection: " + connection + b"\r\n")
                expected = head + connection + b"\r\n\r\n" + (b"" if method == b"HEAD" else b"hello-p3")
                data = stream.read(len(expected))
                assert data == expected, data
            assert not stream.read(1)
        with ThreadPoolExecutor(max_workers=24) as pool:
            list(pool.map(hello, range(24)))
        proc.terminate()
        events = shutdown_log(proc)
        actual = Counter()
        for event in events:
            match = re.fullmatch(rb"wtime-run: access worker=[0-3] proto=HTTP/1.1 method=(\w+) path=(/\w+) "
                                 rb"status=(\d+) bytes_in=(\d+) bytes_out=(\d+)", event)
            assert match, event
            actual[match.groups()] += 1
        expected = Counter({
            (b"GET", b"/stream", b"200", b"60", b"131"): 1,
            (b"POST", b"/echo", b"201", b"142", b"153"): 1,
            (b"GET", b"/hello", b"200", b"59", b"85"): 25,
            (b"GET", b"/hello", b"200", b"64", b"90"): 1,
            (b"HEAD", b"/hello", b"200", b"65", b"82"): 1,
        })
        assert actual == expected, actual
    print(f"{runner} matched 3 deadline cases and 29 Preview 3 responses and access logs, first chunk {first*1000:.1f} ms, "
          f"total {total*1000:.1f} ms")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--runner", type=Path, default=ROOT / "build/wtime-run")
    parser.add_argument("--oracle", type=Path)
    args = parser.parse_args()
    if args.oracle:
        check(args.oracle)
    check(args.runner)
    for timeout in (0, 180):
        check_inflight(args.runner, simultaneous=True, timeout=timeout)
    print("Goose handled simultaneous keep-alive input and shutdown with zero and 180 ms grace")
