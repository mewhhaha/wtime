"""Loopback HTTPS tests for the tls-feature Rust host and system TLS Goose host."""

import argparse
import hashlib
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from pathlib import Path
import os
import re
import select
import signal
import socket
import ssl
import subprocess
import tempfile
import time

from check_http import GUESTS, read_echo, request, shutdown_log
from check_h2c import PREFACE, frame, post, read_frame, window_transfer


def certificates(root):
    def openssl(*args):
        subprocess.run(["openssl", *args], cwd=root, check=True, capture_output=True)

    def key(name):
        openssl("genpkey", "-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:prime256v1",
                "-out", name + ".key")

    key("ca")
    openssl("req", "-new", "-x509", "-key", "ca.key", "-days", "2", "-subj", "/CN=wtime test CA",
            "-addext", "basicConstraints=critical,CA:TRUE", "-addext", "keyUsage=critical,keyCertSign,cRLSign",
            "-addext", "subjectKeyIdentifier=hash", "-out", "ca.pem")
    for name, san in (("local", "DNS:localhost,IP:127.0.0.1"), ("other", "DNS:other.invalid"),
                      ("in-scope", "DNS:allowed.example.tr"),
                      ("mixed", "DNS:allowed.example.tr,DNS:other.invalid")):
        key(name)
        openssl("req", "-new", "-key", name + ".key", "-subj", "/CN=localhost", "-out", name + ".csr")
        (root / "extensions").write_text(f"subjectAltName={san}\nbasicConstraints=critical,CA:FALSE\n"
                                         "extendedKeyUsage=serverAuth\nsubjectKeyIdentifier=hash\nauthorityKeyIdentifier=keyid:always\n")
        openssl("x509", "-req", "-in", name + ".csr", "-days", "2", "-CA", "ca.pem", "-CAkey", "ca.key",
                "-CAcreateserial", "-out", name + ".pem", "-extfile", "extensions")
    (root / "bad.pem").write_bytes(b"not PEM\n")


def anchor_policy(harness, root, *, desktop=False):
    prefix = [harness] if desktop else [harness, "--allow-files", root, "--"]
    ca = ssl.PEM_cert_to_DER_cert((root / "ca.pem").read_text())
    fingerprint = root / "digest"
    fingerprint.write_bytes(hashlib.sha256(ca).digest())
    for name, host, expected in (("in-scope", "allowed.example.tr", "allow"),
                                 ("other", "other.invalid", "reject"),
                                 ("mixed", "allowed.example.tr", "reject")):
        subprocess.run([*prefix, root / "ca.pem", root / (name + ".pem"),
                        root / (name + ".key"), fingerprint, host, expected], timeout=10, check=True)
    print("Verified restricted CA on allowed, disallowed and mixed SAN chains", flush=True)


def guest(version):
    # The original builders differ in precisely this i32.const when given
    # Some(HTTPS) rather than Some(HTTP). Keep the request and all checks.
    name, instruction = {
        2: ("http-command", "200241014100410041001005"),  # wasi_http_sockets_async.rs
        3: ("p3-http", "200741014100410041001006"),  # wasi_p3.rs build_http_p3_component_exact
    }[version]
    data = (GUESTS / (name + ".wasm")).read_bytes()
    pattern = bytes.fromhex(instruction)
    assert data.count(pattern) == 1
    return data.replace(pattern, pattern[:5] + b"\x01" + pattern[6:])


def secure(cmd, root, *, hostname="127.0.0.1", case="local", version=2, alpn="http/1.1", protocol=None):
    """Drive the original HTTP command against a fresh loopback server."""
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    if protocol:
        ctx.minimum_version = ctx.maximum_version = protocol
    cert = "other" if case == "other" else "local"
    ctx.load_cert_chain(root / (cert + ".pem"), root / (cert + ".key"))
    ctx.set_alpn_protocols([alpn])
    names = []
    ctx.set_servername_callback(lambda conn, name, ctx: names.append(name))
    if case == "client-auth":
        ctx.load_verify_locations(root / "ca.pem")
        ctx.verify_mode = ssl.CERT_REQUIRED

    def serve(listener):
        raw = None
        drain = None
        try:
            raw = listener.accept()[0]
            raw.settimeout(6)
            # If TLS 1.3 rejects client authentication, a client request may
            # already be in flight. Drain it before TCP close so the alert
            # reaches the peer even when the client runs under emulation.
            if case == "client-auth":
                drain = raw.dup()
            if case == "plain":
                raw.recv(4096)
                raw.sendall(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                return
            with ctx.wrap_socket(raw, server_side=True) as conn:
                if case != "local":
                    assert not conn.recv(1), "unexpected application bytes after failed verification"
                    return
                assert conn.selected_alpn_protocol() == alpn
                body = b"async-ok-0" if version == 2 else b"hello-https-p3"
                if alpn == "h2":
                    with conn.makefile("rb") as stream:
                        assert stream.read(len(PREFACE)) == PREFACE
                        conn.sendall(frame(4))
                        assert read_frame(stream)[0] == 4
                        conn.sendall(frame(4, 1))
                        data = bytearray()
                        while True:
                            kind, flags, sid, block = read_frame(stream)
                            if kind == 4 and not flags & 1:
                                conn.sendall(frame(4, 1))
                            if kind == 0:
                                data.extend(block)
                            if sid and kind in (0, 1) and flags & 1:
                                break
                        assert data == (b"" if version == 2 else b"req-body-03")
                        header = b"\x88" if version == 2 else b"\x08\x03201\x00\x07x-reply\x06tls-ok"
                        conn.sendall(frame(1, 4, sid, header) + frame(0, 1, sid, body))
                        while conn.recv(1024):
                            pass
                        return
                data = bytearray()
                while b"\r\n\r\n" not in data or (version == 3 and b"req-body-03" not in data):
                    part = conn.recv(16384)
                    assert part and len(data) < 65536, data
                    data.extend(part)
                assert data.startswith(b"GET /slow HTTP/1.1\r\n" if version == 2 else b"POST /v3/echo HTTP/1.1\r\n")
                status = b"200 OK" if version == 2 else b"201 Created"
                conn.sendall(b"HTTP/1.1 " + status + b"\r\nx-reply: tls-ok\r\nContent-Length: %d\r\nConnection: close\r\n\r" % len(body))
                time.sleep(0.01)
                conn.sendall(b"\n" + body)
        except (ssl.SSLError, ConnectionError):
            if case == "local":
                raise
        finally:
            if drain:
                with drain:
                    try:
                        drain.shutdown(socket.SHUT_WR)
                        while drain.recv(4096):
                            pass
                    except ConnectionError:
                        pass
            if raw:
                raw.close()

    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        listener.settimeout(8)
        authority = f"{hostname}:{listener.getsockname()[1]}"
        data = guest(version)
        if version == 2:
            original, = re.findall(rb"127\.0\.0\.1:\d+", data)
            assert len(original) == len(authority)
            data = data.replace(original, authority.encode())
        path = root / "fetch.wasm"
        path.write_bytes(data)
        ca = root / ("bad.pem" if case == "bad-ca" else "ca.pem")
        args = [*cmd, "--allow-loopback"]
        if case != "untrusted":
            args += ["--tls-ca-cert", ca]
        args.append(path)
        if version == 3:
            args = [*cmd, path, authority, ca]
        with ThreadPoolExecutor(max_workers=1) as pool:
            result = pool.submit(serve, listener) if case != "bad-ca" else None
            try:
                # Neither provider should pick up arbitrary local CAs from
                # the inherited OpenSSL search path.
                env = os.environ.copy()
                if case == "untrusted":
                    env["SSL_CERT_FILE"] = str(ca)
                p = subprocess.run(args, timeout=14, capture_output=True, env=env)
            finally:
                listener.close()
            if result:
                try:
                    result.result()
                except OSError as exc:
                    # A startup failure can close the listener during accept.
                    # Keep both the server error and the actual host diagnostic.
                    raise AssertionError((cmd, case, p.returncode, p.stdout, p.stderr)) from exc
        return (p.returncode, p.stdout, p.stderr), names


@contextmanager
def serve_tls(runner, root, module, *, h2=True, workers=1, flags=(), trace=False):
    cmd = [runner, "serve", "--addr", "127.0.0.1:0", "--tls-cert", root / "local.pem",
           "--tls-key", root / "local.key", "--workers", str(workers), *flags]
    if not h2:
        cmd.append("--no-http2")
    check_access = module == "http-keep.wasm"
    if check_access:
        cmd.append("--access-log")
    group = 0
    if os.name == "nt":
        # A service runner may have no console. Target only the test server
        # group when sending CTRL_BREAK, never the CI agent's own group.
        import ctypes
        kernel = ctypes.WinDLL("kernel32", use_last_error=True)
        if not kernel.GetConsoleCP() and not kernel.AllocConsole():
            raise ctypes.WinError(ctypes.get_last_error())
        group = subprocess.CREATE_NEW_PROCESS_GROUP
    env = None
    if trace:
        env = dict(os.environ, WTIME_HTTP_DRAIN_TRACE="1")
    with subprocess.Popen([*cmd, GUESTS.resolve() / module], stderr=subprocess.PIPE, env=env,
                          stdout=subprocess.PIPE, creationflags=group) as proc:
        completed = False
        try:
            # Windows select only accepts sockets, not the stderr pipe.
            with ThreadPoolExecutor(max_workers=1) as pool:
                startup = pool.submit(proc.stderr.readline)
                try:
                    line = startup.result(timeout=15)
                except TimeoutError:
                    proc.kill()
                    raise
            match = re.search(rb" on https://127\.0\.0\.1:(\d+)", line)
            assert match, line
            addr = ("127.0.0.1", int(match[1]))
            yield addr
            assert proc.poll() is None, "HTTPS server exited before shutdown"
            completed = True
        finally:
            if proc.poll() is None:
                try:
                    if os.name == "nt":
                        proc.send_signal(signal.CTRL_BREAK_EVENT)
                    else:
                        proc.terminate()
                    log = shutdown_log(proc)
                    if not completed and log:
                        print("HTTPS server diagnostics", log, flush=True)
                    if completed and trace:
                        for worker in range(workers):
                            assert f"wtime-run: drain joined worker={worker} value=0".encode() in log, log
                    if completed and check_access:
                        for method, route in ((b"GET", b"/first"), (b"POST", b"/second"), (b"GET", b"/close")):
                            expected = b"method=" + method + b" path=" + route + b" status=200 "
                            assert sum(expected in entry for entry in log) == 1, (expected, log)
                except subprocess.TimeoutExpired:
                    # Windows communicate() omits partial output on timeout.
                    # Retain the drain notice and any worker diagnostics.
                    status = proc.poll()
                    proc.kill()
                    _, stderr = proc.communicate(timeout=5)
                    print(f"HTTPS shutdown timed out (status before kill {status}): {stderr!r}", flush=True)
                    raise
                except OSError:
                    proc.kill()
                    raise
            elif not completed:
                print("HTTPS server exited", proc.returncode, proc.communicate(), flush=True)


def connect(root, addr, protocols=("h2", "http/1.1")):
    ctx = ssl.create_default_context(cafile=str(root / "ca.pem"))
    ctx.set_alpn_protocols(list(protocols))
    with socket.create_connection(addr, timeout=6) as sock:
        return ctx.wrap_socket(sock, server_hostname="localhost")


def server(runner, root):
    with serve_tls(runner, root, "http-keep.wasm", h2=False) as addr:
        with socket.create_connection(addr, timeout=4) as stalled:
            stalled.sendall(b"\x16")
            with connect(root, addr) as conn, conn.makefile("rb") as stream:
                assert conn.selected_alpn_protocol() == "http/1.1"
                request(conn, b"GET", b"/first")
                read_echo(stream, b"/first||tr=0")
                request(conn, b"POST", b"/second", b"Content-Length: 11\r\n", b"hello-world")
                read_echo(stream, b"/second|hello-world|tr=0")
                request(conn, b"GET", b"/close", b"Connection: close\r\n")
                read_echo(stream, b"/close||tr=0", close=True)
    print("TLS keep-alive and stalled handshake passed", flush=True)
    with serve_tls(runner, root, "http-h2c.wasm", workers=2) as addr:
        with connect(root, addr) as conn, conn.makefile("rb") as stream:
            assert conn.selected_alpn_protocol() == "h2"
            conn.sendall(PREFACE[:9])
            conn.sendall(PREFACE[9:] + frame(4))
            assert read_frame(stream)[0] == 4
            def send(sid, body):
                headers = post(sid, b"/echo").replace(b"\x83\x86", b"\x83\x87", 1)
                return headers + frame(0, 1, sid, body)
            requests = {i: str(i).encode() for i in range(1, 32, 2)}
            conn.sendall(frame(4, 1) + b"".join(send(i, body) for i, body in requests.items()))
            replies = dict.fromkeys(requests, b"")
            ended = set()
            while len(ended) < len(requests):
                kind, flags, sid, data = read_frame(stream)
                assert kind not in {3, 7}, (kind, sid, data)
                if kind == 0:
                    replies[sid] += data
                if kind in (0, 1) and flags & 1:
                    ended.add(sid)
            assert replies == {i: b"https|/echo|" + body + b"|tr=0" for i, body in requests.items()}, replies
    with serve_tls(runner, root, "http-hash.wasm") as addr:
        with connect(root, addr) as conn, conn.makefile("rb") as stream:
            assert conn.selected_alpn_protocol() == "h2"
            window_transfer(conn, stream, tls=True)
    print("h2 ALPN, two workers, 16 streams and a 256 KiB checksummed upload passed", flush=True)


def pooled(harness, root, h2):
    """Reuse a single TLS session. A reset on one stream must not abort its peer."""
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    ctx.load_cert_chain(root / "local.pem", root / "local.key")
    alpn = "h2" if h2 else "http/1.1"
    ctx.set_alpn_protocols([alpn])

    def serve(listener):
        raw = listener.accept()[0]
        raw.settimeout(8)
        with ctx.wrap_socket(raw, server_side=True) as conn, conn.makefile("rb") as stream:
            assert conn.selected_alpn_protocol() == alpn
            if h2:
                assert stream.read(len(PREFACE)) == PREFACE
                assert read_frame(stream)[0] == 4
                conn.sendall(frame(4) + frame(4, 1))
                pending = set()
                resets = set()
                for sid, body in [(1, b"warm"), (5, b"peer"), (7, b"after"), (9, b"slow")]:
                    while sid not in pending or (sid == 5 and 3 not in resets):
                        kind, flags, num, block = read_frame(stream)
                        assert kind != 7, (kind, num, block)
                        if kind == 1:
                            assert flags & 1
                            pending.add(num)
                        elif kind == 3:
                            assert num == 3 and block == bytes([0, 0, 0, 8]), (num, block)
                            resets.add(num)
                    # Preserve a partial header block across readiness changes.
                    conn.sendall(frame(1, 0, sid, b"\x88"))
                    time.sleep(.005)
                    conn.sendall(frame(9, 4, sid) + frame(0, 0 if sid == 9 else 1, sid, body))
                assert pending == {1, 3, 5, 7, 9} and resets == {3}
                kind = 0
                while kind != 3:
                    kind, flags, num, block = read_frame(stream)
                assert num == 9 and block == bytes([0, 0, 0, 8])
            else:
                for path in (b"warm", b"after", b"slow-mid-body"):
                    line = stream.readline()
                    assert line.startswith(b"GET /" + path + b" HTTP/1.1"), line
                    while True:
                        part = stream.readline()
                        assert part
                        if part == b"\r\n":
                            break
                    size = len(path) + int(path.startswith(b"slow"))
                    conn.sendall(b"HTTP/1.1 200 OK\r\nContent-Length: %d\r\n\r\n" % size + path)
            assert not conn.recv(64)

    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        listener.settimeout(8)
        addr = f"127.0.0.1:{listener.getsockname()[1]}"
        cmd = [*harness, GUESTS.resolve() / "http-options.wasm",
               addr, "tls-h2" if h2 else "tls", root / "ca.pem"]
        with ThreadPoolExecutor(max_workers=1) as pool:
            result = pool.submit(serve, listener)
            p = subprocess.run(cmd, capture_output=True, timeout=14)
            assert p.returncode == 0, (p.returncode, p.stdout, p.stderr)
            result.result()
    print(f"HTTPS {alpn} request reuse and deadlines passed", flush=True)


def shared_pool(runner, root, *, trace=False):
    """The first request occupies the fixture's two core instances across listeners."""
    with serve_tls(runner, root, "http-framing.wasm", workers=2, h2=False,
                   flags=("--pooling-max-instances", "2"), trace=trace) as addr:
        def other():
            with connect(root, addr) as client, client.makefile("rb") as response:
                request(client, b"GET", b"/ok", b"Connection: close\r\n")
                return response.read()

        with connect(root, addr) as conn, conn.makefile("rb") as stream:
            request(conn, b"POST", b"/s", b"Content-Length: 16\r\nConnection: close\r\n")
            prefix = (b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n"
                      b"6\r\nchunk1\r\n")
            assert stream.read(len(prefix)) == prefix
            for _ in range(4):
                busy = other()
                assert busy.startswith(b"HTTP/1.1 500 ") and busy.endswith(
                    b"maximum concurrent core instances limit of 2 reached"), busy
            conn.sendall(b"0123456789abcdef")
            assert stream.read() == b"10\r\n0123456789abcdef\r\n0\r\n\r\n"
        reply = other()
        assert reply.startswith(b"HTTP/1.1 200 ") and reply.endswith(b"\r\n\r\nok"), reply
    print("Both HTTPS listeners enforced the same instance limit and released it", flush=True)


def streaming(runner, root):
    with serve_tls(runner, root, "http-sse.wasm", workers=2) as addr:
        with connect(root, addr, ("http/1.1",)) as conn, conn.makefile("rb") as stream:
            request(conn, b"GET", b"/sse", b"Connection: close\r\n")
            assert stream.readline() == b"HTTP/1.1 200 OK\r\n"
            while (line := stream.readline()) != b"\r\n":
                assert b":" in line
            assert stream.read(19) == b"e\r\ndata: tick-1\n\n\r\n"
            first = time.monotonic()
            assert stream.read() == b"e\r\ndata: tick-2\n\n\r\n0\r\nx-stream-done: yes\r\n\r\n"
            assert time.monotonic() - first >= .1, "TLS buffered the event stream"
    with serve_tls(runner, root, "http-framing.wasm") as addr:
        with connect(root, addr, ("http/1.1",)) as conn:
            conn.suppress_ragged_eofs = False
            conn.sendall(b"GET /d HTTP/1.0\r\n\r\n")
            data = bytearray()
            try:
                while chunk := conn.recv(4096):
                    data.extend(chunk)
            except ssl.SSLEOFError:
                assert data.endswith(b"\r\n\r\nchunk1"), data
            else:
                raise AssertionError(("aborted stream received close_notify", data))
    print("Incremental HTTPS, trailers and aborted HTTP/1.0 transfer passed", flush=True)


def capped(harness, root):
    """Reaching max_requests must wake a worker stalled on an incomplete handshake."""
    cmd = [*harness, GUESTS.resolve() / "http-keep.wasm", "tls-cap",
           root / "local.pem", root / "local.key"]
    with subprocess.Popen(cmd, stderr=subprocess.PIPE, stdout=subprocess.PIPE) as proc:
        try:
            assert select.select([proc.stderr], [], [], 10)[0]
            line = proc.stderr.readline()
            match = re.search(rb" on https://127\.0\.0\.1:(\d+)", line)
            assert match, line
            addr = ("127.0.0.1", int(match[1]))
            with socket.create_connection(addr, timeout=4) as stalled:
                stalled.sendall(b"\x16")
                with connect(root, addr) as conn, conn.makefile("rb") as stream:
                    request(conn, b"GET", b"/last", b"Connection: close\r\n")
                    read_echo(stream, b"/last||tr=0", close=True)
                assert proc.wait(timeout=3) == 0
        finally:
            if proc.poll() is None:
                proc.kill()
    print("Server request limit interrupted stalled TLS handshake", flush=True)


def invalid_inputs(cmd, root):
    cases = [
        ("bad.pem", "local.key"), ("local.pem", "bad.pem"), ("local.pem", "other.key"),
        ("missing.pem", "local.key"), ("local.pem", "missing.key"),
    ]
    outputs = []
    for cert, key in cases:
        args = [cmd, "serve", "--addr", "127.0.0.1:0", "--tls-cert", root / cert,
                "--tls-key", root / key, GUESTS.resolve() / "http-keep.wasm"]
        p = subprocess.run(args, capture_output=True, timeout=5)
        assert p.returncode == 1 and not p.stdout and p.stderr.startswith(b"wtime-run: "), p
        outputs.append(p.stderr)
    return outputs


def client(cmd, root):
    for hostname, alpn, protocol in (
        ("localhost", "http/1.1", ssl.TLSVersion.TLSv1_2),
        ("127.0.0.1", "http/1.1", ssl.TLSVersion.TLSv1_3),
        ("localhost", "h2", ssl.TLSVersion.TLSv1_3),
    ):
        result, names = secure([cmd], root, hostname=hostname, alpn=alpn, protocol=protocol)
        assert result == (0, b"async-ok-0", b""), result
        assert names and all(name == ("localhost" if hostname == "localhost" else None) for name in names), names
    # http-command assumes success. On failure it tries to use the returned
    # error discriminant as a resource handle, surfacing its precise value.
    failures = []
    for case, code in (("untrusted", 13), ("other", 13), ("plain", 12), ("client-auth", 14), ("bad-ca", 37)):
        (rc, out, err), _ = secure([cmd], root, case=case)
        assert rc == 1 and not out and f"invalid or dropped resource handle {code}\n".encode() in err, (case, rc, out, err)
        # Native and interpreted backtraces report different instruction offsets.
        failures.append(re.sub(rb"\+0x[0-9a-f]+", b"+OFFSET", err))
    print("Preview 2 HTTPS, SNI, IP verification, ALPN and five TLS error codes passed", flush=True)
    return failures + invalid_inputs(cmd, root)


def deadlines(harness, root):
    """Trickle a partial record more often than either absolute timeout."""
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    ctx.load_cert_chain(root / "local.pem", root / "local.key")
    ctx.set_alpn_protocols(["http/1.1"])

    def serve(raw, handshake):
        raw.settimeout(4)
        with raw if handshake else ctx.wrap_socket(raw, server_side=True) as conn:
            assert conn.recv(4096)
            # Deliver the record header, then only a small fraction of its body.
            # The TLS provider waits for more; never reset the host deadline.
            data = (b"\x16" if handshake else b"\x17") + b"\x03\x03\x40\x00" + bytes(18)
            for byte in data:
                try:
                    # Send raw record bytes even after the TLS handshake.
                    # Winsock SOCKET values cannot be passed to os.write.
                    socket.socket.sendall(conn, bytes([byte]))
                except ConnectionError:
                    return
                time.sleep(.025)
            raise AssertionError("request remained open past absolute timeout")

    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        listener.settimeout(5)
        addr = f"127.0.0.1:{listener.getsockname()[1]}"
        cmd = [*harness, GUESTS.resolve() / "http-options.wasm",
               addr, "tls-deadline", root / "ca.pem"]
        with subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as proc:
            try:
                # A peer can continue accepting buffered writes after a timeout.
                # Accept the next handshake without waiting for the first
                # connection to report a broken pipe.
                with ThreadPoolExecutor(max_workers=1) as pool:
                    first = pool.submit(serve, listener.accept()[0], True)
                    serve(listener.accept()[0], False)
                    first.result()
                out, err = proc.communicate(timeout=5)
                assert proc.returncode == 0, (proc.returncode, out, err)
            finally:
                if proc.poll() is None:
                    proc.kill()
    print("Trickling TLS handshake and first-byte deadlines passed", flush=True)


def check_linkage(runner, regular, root):
    def deps(path):
        with path.open("rb") as stream:
            image = path if stream.read(4) == b"\x7fELF" else path.with_suffix(".host.elf")
        dynamic = subprocess.check_output(["readelf", "-d", image])
        return re.findall(rb"\(NEEDED\).*?\[([^]]+)\]", dynamic)

    assert set(deps(runner)) == {b"libssl.so.3", b"libcrypto.so.3"}
    for binary in ("wtime-aot", "wtime-run", "wtime-cli"):
        assert not deps(regular / binary), binary
    # The installed compiler must reject private host imports before it
    # publishes an executable. Only the ephemeral runner linker binds them.
    for name, arity in (("wt_tls_pair", 2), ("wt_tls_address", 2), ("wt_tls_call", 6)):
        wat = root / (name + ".wat")
        wasm = wat.with_suffix(".wasm")
        wat.write_text(f'(module (import "env" "{name}" (func (param {"i64 " * arity}) '
                       '(result i64))) (func (export "_start")))')
        subprocess.run([regular / "wtime-conformance", "encode", wat, "-o", wasm], check=True)
        for backend in ("x64", "aarch64"):
            out = root / f"{name}-{backend}.elf"
            p = subprocess.run([regular / "wtime-aot", wasm, "--backend", backend, "-o", out],
                               capture_output=True, timeout=10)
            assert p.returncode == 4 and name.encode() in p.stderr and not out.exists(), p
    print("Only the TLS host links OpenSSL. Both public backends rejected all three private imports", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--runner", required=True, type=Path, help="wtime-run built with --system-tls")
    parser.add_argument("--oracle", type=Path, help="Rust wtime-run built with --features tls")
    parser.add_argument("--bin-dir", type=Path, help="Default build to check for unchanged linkage")
    parser.add_argument("--desktop-clients", action="store_true",
                        help="Check desktop runner and native Preview 2 and 3 HTTPS client harnesses")
    parser.add_argument("--desktop-server", action="store_true",
                        help="Also compare desktop HTTP/1.1 and HTTP/2 serving and graceful shutdown")
    parser.add_argument("--harnesses", action="store_true", help="Build and run the Goose embedding tests")
    parser.add_argument("--goosew")
    parser.add_argument("--wtime-aot")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as td:
        root = Path(td).resolve()
        certificates(root)
        if args.bin_dir:
            check_linkage(args.runner, args.bin_dir, root)
        errors = None
        for cmd in (args.oracle, args.runner):
            if not cmd:
                continue
            print(f"Testing {cmd}", flush=True)
            actual = client(cmd.resolve(), root)
            if errors is not None:
                assert errors == actual, [(a, b) for a, b in zip(errors, actual) if a != b]
            errors = actual
            if not args.desktop_clients or args.desktop_server:
                server(cmd.resolve(), root)
                streaming(cmd.resolve(), root)
                # Exercise the race between the final response, listener
                # exit and the coordinator's last Winsock wait. Each pass
                # starts a fresh process group and retains the 5 s deadline.
                trace = os.name == "nt" and cmd == args.runner
                for _ in range(25 if trace else 1):
                    shared_pool(cmd.resolve(), root, trace=trace)
        if args.desktop_clients or args.harnesses:
            if args.desktop_clients:
                def tool(name):
                    return args.runner.resolve().with_name("wtime-tls-" + name + args.runner.suffix)

                anchor_policy(tool("policy"), root, desktop=True)
                p2 = [tool("p2")]
                p3 = [tool("p3")]
            else:
                import build
                from test import build_linux_test

                goosew = build.find_goosew(args.goosew)
                bootstrap = build.find_prev_wtime_aot(args.wtime_aot)

                def harness(name):
                    return build_linux_test(root, name, goosew, bootstrap, system_tls=True)

                anchor_policy(harness("tls_policy"), root)
                p2 = [harness("preview2_http"), "--allow-files", "/", "--"]
                p3 = [harness("preview3_http"), "--allow-files", "/", "--"]
            pooled(p2, root, False)
            pooled(p2, root, True)
            if not args.desktop_clients:
                capped(p2, root)
            deadlines(p2, root)
            for transport in ("http/1.1", "h2"):
                result, names = secure(p3, root, hostname="localhost", version=3, alpn=transport)
                assert result == (0, b"hello-https-p3", b"") and names == ["localhost"], (result, names)
            print("Preview 3 custom CA and HTTPS over HTTP/1.1 and HTTP/2 passed", flush=True)


if __name__ == "__main__":
    main()
