#!/usr/bin/env python3
"""Replay the same WASI component socket fixtures on each native host."""

import argparse
import os
from pathlib import Path
import socket
import struct
import subprocess
import time


def async_dns(prefix):
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as server:
        server.bind(("127.0.0.1", 0))
        server.settimeout(4)
        cmd = [*prefix, "dns", str(server.getsockname()[1])]
        with subprocess.Popen(cmd) as proc:
            try:
                # The first stream remains pending until its last pollable is dropped.
                first, _ = server.recvfrom(512)
                assert first[12:] == b"\x07waiting\x04test\x00\x00\x01\x00\x01"
                for family in (1, 28):
                    data, addr = server.recvfrom(512)
                    assert data[12:] == b"\x05ready\x04test\0" + struct.pack("!HH", family, 1)
                    header = struct.pack("!HHHHH", 0x8180, 1, int(family == 1), 0, 0)
                    answer = bytes.fromhex("c00c000100010000003c00047f000001") if family == 1 else b""
                    server.sendto(data[:2] + header + data[12:] + answer, addr)
                assert proc.wait(timeout=4) == 0
            finally:
                if proc.poll() is None:
                    proc.kill()
    print("  [PASS] Preview 2 concurrent DNS, would-block, pollables and cancellation")


def preview2(prefix, root):
    with socket.socket() as server:
        server.bind(("127.0.0.1", 0))
        server.listen()
        server.settimeout(15)
        cmd = [*prefix, root / "network.wasm", root / "udp.wasm",
               root / "tcp.wasm", str(server.getsockname()[1])]
        with subprocess.Popen(cmd) as proc:
            try:
                with server.accept()[0] as conn:
                    conn.settimeout(15)
                    time.sleep(0.06)
                    received = bytearray()
                    while chunk := conn.recv(8192):
                        received.extend(chunk)
                        if len(received) % (256 * 1024) < len(chunk):
                            time.sleep(0.005)
                assert proc.wait(timeout=15) == 0
            finally:
                if proc.poll() is None:
                    proc.kill()
    pattern = bytes(((i * 31) ^ (i >> 7)) & 255 for i in range(32768))
    assert received == pattern * 64 + pattern[:137], f"TCP payload mismatch ({len(received)} bytes)"
    print("  [PASS] Preview 2 slow TCP reader, stream quota, UDP reassociation, permits, localhost and denial")


def preview3(prefix, root):
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        sock.listen()
        sock.settimeout(0.1)
        cmd = [*prefix, root / "p3-sockets.wasm",
               str(sock.getsockname()[1]), root / "p3-socket-api.wasm"]
        with subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as proc:
            try:
                for payload in (b"ping-p3", b"hello-fin"):
                    deadline = time.monotonic() + 15
                    while proc.poll() is None and time.monotonic() < deadline:
                        try:
                            conn, _ = sock.accept()
                        except TimeoutError:
                            continue
                        with conn:
                            conn.settimeout(5)
                            # Wait for EOF to prove that the writer sent FIN.
                            with conn.makefile("rb") as incoming:
                                assert incoming.read() == payload
                            time.sleep(0.02)
                            conn.sendall(b"pong-p3" if payload == b"ping-p3" else bytes(i % 251 for i in range(4096)))
                        break
                    else:
                        raise AssertionError(f"missing TCP connection for {payload!r}")
                output = proc.communicate(timeout=15)
                assert proc.returncode == 0 and output == (b"", b""), output
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait()
    print("  [PASS] Preview 3 denial, TCP FIN, accept quota, derived streams, tight buffers and UDP loopback")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tools", type=Path)
    parser.add_argument("--wine", action="store_true")
    args = parser.parse_args()
    root = Path(__file__).resolve().parents[1] / "tests/fixtures/wasi"
    if args.wine:
        root = Path(os.path.relpath(root))
    suffix = ".exe" if os.name == "nt" or args.wine else ""
    for phase, run in ((2, preview2), (3, preview3)):
        tool = args.tools.resolve() / f"wtime-network-{phase}{suffix}"
        prefix = ["wine", tool] if args.wine else [tool]
        if phase == 2:
            subprocess.run([*prefix, "system-dns"], check=True, timeout=15)
            print("  [PASS] Native resolver, cancellation and loopback access checks")
            async_dns(prefix)
        run(prefix, root)


if __name__ == "__main__":
    main()
