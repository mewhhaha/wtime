"""Compare Preview 3 commands from Rust component-host v0.15.0."""
import argparse
from pathlib import Path
import select
import socket
import subprocess
import time

ROOT = Path(__file__).resolve().parent.parent
GUESTS = ROOT / "tests/fixtures/wasi"
NO_RUN = (1, b"", b"wtime-run: WASI Preview 3 execution failed: Link: component does not export 'wasi:cli/run@0.3.0::run'\n")
CASES = {
    "hello": (0, b"hello-from-wasi-p3-cli\n", b""),
    "cli": (42, b"", b""),
    "semver": (0, b"", b""),
    "start": NO_RUN,
    "random": NO_RUN,
    "entropy": NO_RUN,
    "clocks": NO_RUN,
    "timers": NO_RUN,
    "files": NO_RUN,
    "readonly": NO_RUN,
    "writers": NO_RUN,
    "sockets": NO_RUN,
    "socket-api": NO_RUN,
    "http": NO_RUN,
    "http-api": NO_RUN,
    "http-allow": NO_RUN,
    "handler": NO_RUN,
    "patch": NO_RUN,
    "live": NO_RUN,
    "h2c": NO_RUN,
    "auto": NO_RUN,
    "epoch": NO_RUN,
}


def check_http(elf: Path) -> None:
    """Replay the plain HTTP client cases in wasi_p3.rs with a local peer."""
    def expect(conn, request):
        data = bytearray()
        while b"\r\n\r\n" not in data:
            part = conn.recv(4096)
            assert part and len(data) < 16384, data
            data.extend(part)
        assert data.startswith(request + b" HTTP/1.1\r\n"), data
        return bytes(data)

    with socket.socket() as sock, socket.socket(type=socket.SOCK_DGRAM) as dns:
        sock.bind(("127.0.0.1", 0))
        dns.bind(sock.getsockname())
        dns.settimeout(4)
        sock.listen()
        sock.settimeout(0.1)
        cmd = [elf, "--allow-files", GUESTS, "--", GUESTS / "p3-http.wasm",
               f"127.0.0.1:{sock.getsockname()[1]}", GUESTS / "p3-http-api.wasm", GUESTS / "p3-http-allow.wasm"]
        with subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as proc:
            def accept():
                deadline = time.monotonic() + 15
                while proc.poll() is None and time.monotonic() < deadline:
                    try:
                        conn, _ = sock.accept()
                    except TimeoutError:
                        continue
                    conn.settimeout(5)
                    return conn
                raise AssertionError("missing HTTP request")

            try:
                with accept() as conn:
                    data = expect(conn, b"POST /v3/echo")
                    head, body = data.split(b"\r\n\r\n", 1)
                    assert b"x-test: wasi-p3" in head.lower() and b"content-length: 11" in head.lower()
                    while len(body) < 11:
                        chunk = conn.recv(12)
                        assert chunk
                        body += chunk
                    assert body == b"req-body-03"
                    reply = b"hello-from-wasi-http-0.3"
                    conn.sendall(b"HTTP/1.1 201 Created\r\nx-reply: ok-p3\r\ncontent-length: %d\r\n"
                                 b"connection: close\r\n\r\n" % len(reply))
                    time.sleep(0.02)
                    conn.sendall(reply)
                ok = b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok"
                with accept() as conn:
                    data = expect(conn, b"GET /stdin")
                    head, body = data.split(b"\r\n\r\n", 1)
                    assert b"content-length: 15" in head.lower()
                    while len(body) < 15:
                        chunk = conn.recv(16)
                        assert chunk
                        body += chunk
                    assert body == b"body-from-stdin"
                    conn.sendall(ok)
                # Keep the writer open and empty through a cancelled send
                # and the first poll of its replacement. A blocking read
                # would prevent the guest from reporting progress here.
                assert select.select([proc.stdout], [], [], 5)[0], "HTTP upload blocked on stdin"
                assert proc.stdout.readline() == b"upload parked\n"
                proc.stdin.write(b"late input")
                proc.stdin.close()
                proc.stdin = None
                with accept() as conn:
                    data = expect(conn, b"GET /pipe")
                    head, body = data.split(b"\r\n\r\n", 1)
                    assert b"content-length: 10" in head.lower()
                    while len(body) < 10:
                        chunk = conn.recv(10)
                        assert chunk
                        body += chunk
                    assert body == b"late input"
                    conn.sendall(ok)
                with accept() as conn:
                    expect(conn, b"GET /cancel")
                    assert conn.recv(1) == b"", "cancelled exchange kept its socket open"
                with accept() as conn:
                    expect(conn, b"GET /chunked")
                    body = b"before\r\n0\r\n\r\nafter"
                    conn.sendall(b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n"
                                 + b"%x\r\n" % len(body) + body + b"\r\n0\r\nx-end-trailer: ok-p3\r\n\r\n")
                    # Waiting for the next request proves the client did not require EOF.
                    expect(conn, b"GET /steady")
                    conn.sendall(b"HTTP/1.1 200 OK\r\ncontent-length: 8\r\nconnection: close\r\n\r\n")
                    for part in (b"aa", b"bb", b"cc", b"dd"):
                        time.sleep(0.08)
                        conn.sendall(part)
                for n in (1, 2):
                    with accept() as conn:
                        for seq in (2*n - 1, 2*n):
                            expect(conn, b"GET /pool")
                            body = f"conn={n};seq={seq}".encode()
                            conn.sendall(b"HTTP/1.1 200 OK\r\ncontent-length: %d\r\nconnection: keep-alive\r\n\r\n"
                                         % len(body) + body)
                        # Close despite keep-alive to make the pooled connection stale.
                with accept() as conn:
                    expect(conn, b"GET /stall")
                    conn.sendall(b"HTTP/1.1 200 OK\r\ncontent-length: 10\r\nconnection: close\r\n\r\nhi")
                    time.sleep(0.45)
                    assert conn.recv(1) == b"", "expected the 100 ms between-bytes timeout"
                with accept() as conn:
                    data = expect(conn, b"GET /ok")
                    assert f"host: localhost:{sock.getsockname()[1]}".encode() in data.lower()
                    conn.sendall(ok)
                # The first HTTP send is cancelled while waiting on UDP.
                query, _ = dns.recvfrom(512)
                assert query[12:] == b"\x06cancel\x04test\0\0\x01\0\x01"
                # A truncated UDP reply requests TCP. Pause in the middle
                # of the length prefix until cancellation closes the peer.
                query, addr = dns.recvfrom(512)
                assert query[12:] == b"\x06lookup\x04test\0\0\x01\0\x01"
                dns.sendto(query[:2]+b"\x83\x80"+query[4:], addr)
                with accept() as conn:
                    with conn.makefile("rb") as stream:
                        assert stream.read(len(query)+2) == len(query).to_bytes(2, "big")+query
                    conn.sendall(b"\0")
                    assert conn.recv(1) == b"", "lookup retained TCP after cancellation"
                # Reuse the slot for the next request, checking both
                # families before making the real HTTP connection.
                for kind in (1, 28):
                    query, addr = dns.recvfrom(512)
                    assert query[12:] == b"\x06lookup\x04test\0\0"+bytes([kind])+b"\0\x01"
                    record = bytes.fromhex("c00c000100010000003c00047f000001") if kind == 1 else b""
                    head = query[:2]+b"\x81\x80\0\x01\0"+bytes([int(kind == 1)])+bytes(4)
                    dns.sendto(head+query[12:]+record, addr)
                with accept() as conn:
                    expect(conn, b"GET /resolved")
                    conn.sendall(ok)
                output = proc.communicate(timeout=15)
                assert proc.returncode == 0 and output == (b"", b""), output
            except BaseException:
                if proc.poll() is None:
                    proc.kill()
                print("Preview 3 HTTP guest output", proc.communicate())
                raise
    print("  [PASS] Preview 3 HTTP denial, POST, trailers, completion, cancellation, timeouts and pooling")


def check(runner: Path, oracle: Path | None = None) -> None:
    for name, expected in CASES.items():
        path = GUESTS / f"p3-{name}.wasm"
        for tool in (oracle, runner):
            if tool is None:
                continue
            p = subprocess.run([tool, path], input=b"", capture_output=True, timeout=15)
            actual = p.returncode, p.stdout, p.stderr
            if actual != expected:
                raise AssertionError(f"{tool} {path.name} expected {expected!r}, got {actual!r}")
    print(f"{len(CASES)} Preview 3 CLI results matched, including {sum(v == NO_RUN for v in CASES.values())} libraries without run exports")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--runner", type=Path, default=ROOT / "build/wtime-run")
    parser.add_argument("--oracle", type=Path)
    args = parser.parse_args()
    check(args.runner, args.oracle)
