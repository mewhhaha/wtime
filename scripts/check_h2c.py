"""Replay v070_integration.rs P2 and P3 h2c requests with Node's HTTP/2 client."""
import argparse
from pathlib import Path
import re
import socket
import struct
import subprocess

from check_http import ROOT, hash_body, server_process, shutdown_log


def check(runner: Path, version: int):
    guest = "p3-h2c.wasm" if version == 3 else "http-h2c.wasm"
    flags = ("--workers", "1", "--access-log")
    with server_process(runner, guest, flags=flags, http2=True) as (addr, proc):
        port = addr[1]
        subprocess.run(["node", Path(__file__).with_name("h2.mjs"), f"http://127.0.0.1:{port}", str(version)],
                       timeout=12, check=True, stdout=subprocess.DEVNULL)
        with socket.create_connection(addr, timeout=5) as conn, conn.makefile("rb") as stream:
            path = b"/hello" if version == 3 else b"/h1-check"
            conn.sendall(b"GET " + path + b" HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            data = stream.read()
            assert data.startswith(b"HTTP/1.1 200 OK\r\n"), data
            assert data.endswith(b"hello-p3" if version == 3 else b"http|/h1-check||tr=0"), data
        proc.terminate()
        events = shutdown_log(proc)
    if version == 3:
        expected = [
            ("HTTP/2", "GET", "/hello", 200, 60, 44),
            ("HTTP/2", "GET", "/stream", 200, 61, 66),
            ("HTTP/2", "POST", "/echo", 201, 93, 85),
            ("HTTP/1.1", "GET", "/hello", 200, 59, 85),
        ]
    else:
        expected = [
            ("HTTP/2", "GET", "/sse", 200, 58, 97),
            ("HTTP/2", "HEAD", "/head-check", 200, 66, 36),
            ("HTTP/2", "POST", "/echo-a", 200, 97, 52),
            ("HTTP/2", "POST", "/echo-b", 200, 87, 41),
            ("HTTP/1.1", "GET", "/h1-check", 200, 62, 78),
        ]
    # HTTP/2 counts the port in :authority. Expected sizes use five digits.
    extra = len(str(port)) - 5
    logs = [(f"wtime-run: access worker=0 proto={proto} method={method} path={path} "
             f"status={code} bytes_in={received + (extra if proto == 'HTTP/2' else 0)} bytes_out={sent}").encode()
            for proto, method, path, code, received, sent in expected]
    assert sorted(logs) == sorted(events), events
    print(f"{runner} matched Preview {version} multiplexed h2c streams, HTTP/1.1 fallback and access logs")


PREFACE = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n"


def frame(kind, flags=0, stream_id=0, data=b''):
    return len(data).to_bytes(3, 'big') + struct.pack('>BBI', kind, flags, stream_id) + data


def post(stream_id, path, *fields, end=False):
    # Static indices for POST and http, followed by literal path, authority and fields.
    block = b'\x83\x86\x04' + bytes([len(path)]) + path + b'\x01\x09localhost'
    for k, v in fields:
        block += b'\x00' + bytes([len(k)]) + k + bytes([len(v)]) + v
    return frame(1, 4 + end, stream_id, block)


def read_frame(stream):
    head = stream.read(9)
    assert len(head) == 9, head
    size = int.from_bytes(head[:3], 'big')
    kind, flags, sid = struct.unpack('>BBI', head[3:])
    data = stream.read(size)
    assert len(data) == size
    return kind, flags, sid, data


def check_configured_server(harness):
    # Exercise an embedded host with non-default receive settings. A
    # clamped connection window of 65535 must not emit a zero increment.
    with server_process(harness, "http-h2c.wasm", mode="h2-config", http2=True) as (addr, proc):
        with socket.create_connection(addr, timeout=5) as conn, conn.makefile("rb") as stream:
            conn.sendall(PREFACE + frame(4))
            settings = b"".join(struct.pack(">HI", k, v) for k, v in (
                (1, 4096), (3, 3), (4, 5), (5, 32768), (6, 512)))
            assert read_frame(stream) == (4, 0, 0, settings)
            assert read_frame(stream) == (4, 1, 0, b"")
            # An extension frame at the advertised size is ignored. A
            # six-byte upload exceeds only the stream's receive window.
            conn.sendall(frame(4, 1) + frame(11, data=bytes(32768)) +
                         post(1, b"/echo") + frame(0, 1, 1, b"123456") + frame(6, data=b"12345678"))
            assert read_frame(stream) == (3, 0, 1, struct.pack(">I", 3))
            assert read_frame(stream) == (6, 1, 0, b"12345678")
            conn.sendall(frame(11, data=bytes(32769))[:9])
            kind, flags, sid, data = read_frame(stream)
            assert (kind, flags, sid) == (7, 0, 0) and int.from_bytes(data[4:8], "big") == 6, data
    print("Verified HTTP/2 server receive windows, frame size and stream recovery")


def check_extra(runner: Path):
    flags = ("--workers", "2", "--access-log")
    with server_process(runner, "http-h2c.wasm", flags=flags, http2=True) as (addr, proc):
        with socket.create_connection(addr, timeout=5) as conn, conn.makefile("rb") as stream:
            expect = b'expect', b'100-continue'
            conn.sendall(PREFACE[:9])
            conn.sendall(PREFACE[9:] + frame(4) + post(1, b'/echo', expect, (b'content-length', b'5')))
            settings = b''.join(struct.pack('>HI', k, v) for k, v in (
                (1, 4096), (3, 100), (4, 65535), (5, 16384), (6, 65536)))
            assert read_frame(stream) == (4, 0, 0, settings)
            assert read_frame(stream) == (8, 0, 0, (1048576-65535).to_bytes(4, 'big'))
            assert read_frame(stream) == (4, 1, 0, b'')
            # HPACK indexed name :status, Huffman value "100". The client
            # withholds its body until the server gives permission.
            assert read_frame(stream) == (1, 4, 1, bytes.fromhex('48820801'))
            cancel = (8).to_bytes(4, 'big')
            conn.sendall(frame(4, 1) + frame(0, 1, 1, b'hello') +
                         post(3, b'/sse', end=True) + frame(3, 0, 3, cancel) +
                         post(5, b'/instant-cancel', end=True) + frame(3, 0, 5, cancel))
            for sid, request, headers, body in (
                (1, b'', '88', b'http|/echo|hello|tr=0'),
                (7, post(7, b'/echo', expect, (b'content-length', b'16777217')),
                 '48033431335f87497ca58ae819aa5c023137', b'Payload Too Large'),
                (9, post(9, b'/echo', (b'expect', b'bogus-expect'), end=True),
                 '4803343137c05c023138', b'Expectation Failed'),
            ):
                if request:
                    conn.sendall(request)
                response = bytearray()
                head = None
                while True:
                    kind, flags, current, data = read_frame(stream)
                    if current != sid:
                        continue
                    if kind == 1:
                        assert head is None and flags & 4
                        head = data
                    elif kind == 0:
                        response.extend(data)
                    elif kind == 8:
                        continue
                    else:
                        raise AssertionError((kind, flags, current, data))
                    if flags & 1:
                        break
                assert head == bytes.fromhex(headers), (sid, head)
                assert response == body, (sid, response)
            proc.terminate()
            while True:
                kind, flags, sid, data = read_frame(stream)
                if kind == 7:
                    assert (flags, sid, data) == (0, 0, struct.pack('>II', 9, 0))
                    break
        events = shutdown_log(proc)
    records = [re.sub(rb'^wtime-run: access worker=[01] proto=HTTP/2 method=POST path=', b'', line)
               for line in events]
    assert sorted(records) == sorted([
        b'/sse status=499 bytes_in=0 bytes_out=0 error="request cancelled before completion"',
        b'/instant-cancel status=499 bytes_in=0 bytes_out=0 error="request cancelled before completion"',
        b'/echo status=200 bytes_in=100 bytes_out=37',
        b'/echo status=413 bytes_in=0 bytes_out=79 error="Payload Too Large"',
        b'/echo status=417 bytes_in=0 bytes_out=80 error="Expectation Failed"',
    ]), events
    print(f"{runner} matched HTTP/2 settings, 100 Continue, 413, 417, two cancellations and GOAWAY")


def check_overlap(runner: Path):
    """Hold an upload open across a live response, a reset and a sibling GET."""
    flags = ("--workers", "1", "--access-log")
    with server_process(runner, "p3-live.wasm", flags=flags, http2=True) as (addr, proc):
        with socket.create_connection(addr, timeout=5) as conn, conn.makefile("rb") as stream:
            def get(sid, path):
                return frame(1, 5, sid, b'\x82\x86\x04' + bytes([len(path)]) + path + b'\x01\x09localhost')

            def read_body(sid, first=False):
                body = bytearray()
                while True:
                    kind, flags, current, data = read_frame(stream)
                    if kind == 4 and not flags:
                        conn.sendall(frame(4, 1))
                    if current != sid:
                        continue
                    assert kind != 3
                    if kind == 0:
                        body.extend(data)
                        if first:
                            assert not flags & 1
                            break
                    if flags & 1 and kind in (0, 1):
                        break
                return body

            conn.sendall(PREFACE + frame(4) + post(1, b'/echo') + frame(0, 0, 1, b'part') + get(3, b'/stream'))
            assert read_body(3, first=True) == b'chunk-1\n'
            conn.sendall(frame(3, 0, 3, (8).to_bytes(4, 'big')) + get(5, b'/hello'))
            assert read_body(5) == b'hello-p3'
            conn.sendall(frame(0, 1, 1, b'-two'))
            assert read_body(1) == b'part-two'
        proc.terminate()
        events = shutdown_log(proc)
    prefix = b'wtime-run: access worker=0 proto=HTTP/2 method='
    assert sorted(events) == sorted([
        prefix + b'GET path=/stream status=499 bytes_in=55 bytes_out=0 error="request cancelled before completion"',
        prefix + b'GET path=/hello status=200 bytes_in=54 bytes_out=44',
        prefix + b'POST path=/echo status=201 bytes_in=62 bytes_out=78',
    ]), events
    print(f"{runner} matched HTTP/2 mid-response cancellation with a live upload and sibling GET")


def window_transfer(conn, stream, *, tls=False):
    """Upload across four default stream windows with seven-byte receive credit."""
    payload = bytes((13 * i + (i >> 8)) % 256 for i in range(262144))
    headers = post(1, b"/hash")
    if tls:
        headers = headers.replace(b"\x83\x86", b"\x83\x87", 1)
    conn.sendall(PREFACE + frame(4, data=struct.pack('>HI', 4, 7)) + headers)
    upload = 65535
    download = 7
    offset = 0
    response = bytearray()
    while True:
        while offset < len(payload) and upload:
            n = min(len(payload) - offset, upload, 16384)
            conn.sendall(frame(0, 0, 1, payload[offset:offset+n]))
            offset += n
            upload -= n
            if offset == len(payload):
                conn.sendall(frame(1, 5, 1, b'\x00\x11x-stream-checksum\x08verified'))
        kind, flags, sid, data = read_frame(stream)
        if kind == 4 and flags == 0:
            conn.sendall(frame(4, 1))
        if kind == 8 and sid == 1:
            upload += int.from_bytes(data, 'big')
        if kind == 1:
            assert data.startswith(b'\x88') and sid == 1, data
        if kind == 0:
            assert sid == 1 and len(data) <= download, (sid, len(data))
            response.extend(data)
            download -= len(data)
            if flags & 1:
                break
            if not download:
                conn.sendall(frame(8, 0, 1, (7).to_bytes(4, 'big')))
                download = 7
        assert kind not in (3, 7), (kind, data)
    assert response == hash_body(payload, 1), response


def check_windows(runner: Path):
    """Upload across four default stream windows and limit the reply to seven bytes at a time."""
    flags = ("--workers", "1", "--pooling", "--pooling-max-instances", "4")
    with server_process(runner, "http-hash.wasm", flags=flags, http2=True) as (addr, proc):
        with socket.create_connection(addr, timeout=10) as conn, conn.makefile("rb") as stream:
            window_transfer(conn, stream)
        proc.terminate()
        assert not shutdown_log(proc)
    print(f"{runner} matched HTTP/2 upload checksum, trailers and seven-byte response window")


def check_disabled(runner: Path):
    with server_process(runner, "http-h2c.wasm", flags=("--workers", "1")) as (addr, proc):
        with socket.create_connection(addr, timeout=5) as conn:
            conn.sendall(PREFACE + frame(4))
            reply = conn.makefile("rb").read()
            assert reply.startswith(b"HTTP/1.1 400 Bad Request\r\n"), reply
        with socket.create_connection(addr, timeout=5) as conn:
            conn.sendall(b"GET /ok HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            reply = conn.makefile("rb").read()
            assert reply.endswith(b"http|/ok||tr=0"), reply
        proc.terminate()
        assert not shutdown_log(proc)
    print(f"{runner} rejected the HTTP/2 preface and served HTTP/1.1 with --no-http2")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--runner", type=Path, default=ROOT / "build/wtime-run")
    parser.add_argument("--oracle", type=Path)
    args = parser.parse_args()
    for tool in (args.oracle, args.runner):
        if tool:
            for version in (2, 3):
                check(tool, version)
            check_extra(tool)
            check_overlap(tool)
            check_windows(tool)
            check_disabled(tool)
