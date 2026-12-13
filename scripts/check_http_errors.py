"""Replay HTTP error payloads using the original Rust passthrough component and client."""
import argparse
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile

import build
from check_http import GUESTS
from test import build_linux_test

CASES = {
    "/fixed": b"Content-Length: 8193\r\n\r\n",
    "/chunk": b"Transfer-Encoding: chunked\r\n\r\n2001\r\n",
    "/headers": b"X-A: a\r\nX-B: b\r\nX-C: c\r\n\r\n",
    "/trailers": b"Transfer-Encoding: chunked\r\n\r\n0\r\nX-A: a\r\nX-B: b\r\nX-C: c\r\n\r\n",
    "/coding": b"Transfer-Encoding: \tGZip, chunked \t\r\n\r\n",
    "/invalid": b"Transfer-Encoding: \xff\r\n\r\n",
    "/incomplete": b"Content-Length: 5\r\n\r\nab",
}


def reference(root, tmp):
    result = subprocess.check_output(
        ["cargo", "test", "--locked", "--test", "reactor_http_tls", "--no-run", "--message-format=json"],
        cwd=root, text=True,
    )
    targets = {a["target"]["name"]: a for a in map(json.loads, result.splitlines())
               if a["reason"] == "compiler-artifact"}
    src = (root / "tests/reactor_http_tls.rs").read_text()
    start = src.index("fn outbound_http_client_keep_alive_pool_reuses_single_connection")
    setup = src[src.index("let engine = Engine::new", start):src.index("// 5 sequential requests", start)]
    setup = setup.replace("WasiP2Config::new()", "WasiP2Config::new().with_max_http_headers(2)"
                          ".with_max_http_header_bytes(512).with_max_http_body_bytes(8192)")
    pos = src.index("discriminant, name, ..", src.index("let resp_h = match *inner"))
    src = src[:pos] + src[pos:].replace("discriminant, name, ..", "discriminant, name, payload", 1).replace(
        "=> return Err((discriminant, name)),", r"""=> {
                let detail = match payload.as_deref() {
                    None => "-".to_owned(),
                    Some(ComponentVal::Option(Some(x))) => match &**x {
                        ComponentVal::U32(n) => n.to_string(),
                        ComponentVal::U64(n) => n.to_string(),
                        ComponentVal::String(s) => s.clone(),
                        _ => panic!("unexpected payload {x:?}"),
                    },
                    other => panic!("unexpected error {other:?}"),
                };
                println!("trace {path} {discriminant} {detail}");
                return Err((discriminant, name));
            },""", 1)
    source = tmp / "client.rs"
    source.write_text(src + '\n#[test]\nfn compare_errors() {\n' + setup + r"""
        let authority = std::env::var("AUTHORITY").unwrap();
        for path in std::env::var("PATHS").unwrap().split_whitespace() {
            invoke_wasi_http_request(&mut store, &inst, "GET", "http", &authority, path, None).unwrap_err();
        }
    }
    """)
    exe = tmp / "reference"
    command = ["rustc", "--edition=2024", "--test", source, "-o", exe]
    for name in ("wtime_aot_host", "wtime_component_host", "wtime_wasi_host"):
        lib = next(Path(p) for p in targets[name]["filenames"] if p.endswith(".rlib"))
        command.extend(["-L", f"dependency={lib.parent}", "--extern", f"{name}={lib}"])
    subprocess.run(command, cwd=root, check=True)
    return exe


def replay(exe, rust=False):
    with socket.socket() as server:
        server.bind(("127.0.0.1", 0))
        server.listen()
        server.settimeout(5)
        authority = f"127.0.0.1:{server.getsockname()[1]}"
        cmd = ([exe, "--exact", "compare_errors", "--nocapture"] if rust else
               [exe, "--allow-files", GUESTS, "--", GUESTS / "http-client.wasm", authority, "errors"])
        env = dict(os.environ, AUTHORITY=authority, PATHS=" ".join(CASES))
        with subprocess.Popen(cmd, stdout=subprocess.PIPE, text=True, env=env) as proc:
            try:
                for path, response in CASES.items():
                    with server.accept()[0] as conn:
                        conn.settimeout(5)
                        request = bytearray()
                        while b"\r\n\r\n" not in request:
                            chunk = conn.recv(4096)
                            assert chunk and len(request) < 65536, request
                            request.extend(chunk)
                        assert request.startswith(f"GET {path} HTTP/1.1\r\n".encode()), request
                        conn.sendall(b"HTTP/1.1 200 OK\r\n" + response)
                output, _ = proc.communicate(timeout=5)
                assert proc.returncode == 0, output
                return [line for line in output.splitlines() if line.startswith("trace ")]
            finally:
                if proc.poll() is None:
                    proc.kill()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("--goosew")
    parser.add_argument("--wtime-aot")
    args = parser.parse_args()
    root = args.reference.resolve() / "tools/wtime-component-host"
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        expected = replay(reference(root, tmp), rust=True)
        elf = build_linux_test(tmp, "preview2_http", build.find_goosew(args.goosew),
                               build.find_prev_wtime_aot(args.wtime_aot))
        actual = replay(elf)
        assert len(expected) == len(CASES) and expected == actual, (expected, actual)
        print(f"Matched {len(actual)} HTTP error codes and payloads against the Rust host")


if __name__ == "__main__":
    main()
