"""Replay HTTP portions of the Rust wasi_http_sockets_async integration tests."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
import re
import select
import socket
import subprocess
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
GUESTS = ROOT / "tests/fixtures/wasi"


def check_command(runner):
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

    with tempfile.TemporaryDirectory() as td, socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        listener.settimeout(10)
        # Keep the original guest's data layout while substituting the test port.
        raw = (GUESTS / "http-command.wasm").read_bytes()
        original, = re.findall(rb"127\.0\.0\.1:\d+", raw)
        address = f"127.0.0.1:{listener.getsockname()[1]}".encode()
        assert len(original) == len(address)
        guest = Path(td) / "command.wasm"
        guest.write_bytes(raw.replace(original, address))
        with ThreadPoolExecutor(max_workers=1) as pool:
            sent = pool.submit(respond, listener)
            result = subprocess.run([runner, "--allow-loopback", guest], capture_output=True, timeout=15)
            assert (result.returncode, result.stdout, result.stderr) == (0, b"async-ok-0", b""), result
            sent.result()


def check_server(runner, regression=False):
    guest = "http-server.wasm" if regression else "http-incoming.wasm"
    cmd = [runner, "serve", "--addr", "127.0.0.1:0", "--no-http2", GUESTS / guest]
    with subprocess.Popen(cmd, stderr=subprocess.PIPE, stdout=subprocess.PIPE) as proc:
        try:
            if not select.select([proc.stderr], [], [], 20)[0]:
                raise RuntimeError(f"server failed to start: {runner}")
            line = proc.stderr.readline()
            match = re.search(rb"\[HTTP/1\.1\] on http://127\.0\.0\.1:(\d+)", line)
            assert match, line
            addr = ("127.0.0.1", int(match[1]))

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
                return

            ok = b"201 Created"
            send(b"GET /live-get HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n", ok, b"/live-get|")
            send(b"POST /live-post HTTP/1.1\r\nHost: localhost\r\nContent-Length: 9\r\n"
                 b"Connection: close\r\n\r\nbody-live", ok, b"/live-post|body-live")
            send(b"POST /bad HTTP/1.1\r\nHost: localhost\r\nContent-Length: 4\r\n"
                 b"Transfer-Encoding: chunked\r\n\r\n0\r\n\r\n", b"400 Bad Request")
        finally:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    proc.kill()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--runner", type=Path, default=ROOT / "build/wtime-run")
    parser.add_argument("--oracle", type=Path)
    args = parser.parse_args()
    for runner in filter(None, (args.oracle, args.runner)):
        check_command(runner)
        check_server(runner)
        check_server(runner, regression=True)
        print(f"{runner}: 1 timer and HTTP command, 8 HTTP/1.1 server exchanges matched", flush=True)


if __name__ == "__main__":
    main()
