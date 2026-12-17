"""Replay native command cache operations, with fresh directories for each runner."""
import argparse
import ctypes
import hashlib
import json
import os
from pathlib import Path
import socket
import stat
import struct
import subprocess
import tempfile


def snapshot(cache, size):
    if os.name != "nt":
        assert stat.S_IMODE(cache.stat().st_mode) == 0o700
    entries = {}
    for path in cache.iterdir():
        metadata = path.lstat()
        assert stat.S_ISREG(metadata.st_mode) and not path.is_symlink(), path
        if os.name != "nt":
            assert stat.S_IMODE(metadata.st_mode) == 0o444, path
        raw = path.read_bytes()
        assert raw[:16] == struct.pack("<8sII", b"WTAOTC01", 1, 5)
        assert path.name == raw[48:80].hex() + ".wtaot"
        assert hashlib.sha256(raw[120:]).digest() == raw[80:112]
        assert raw[112:120] == struct.pack("<Q", len(raw)-120)
        assert raw[120:124] == b"\x7fELF" and raw.endswith(b"WTMS0003")
        entries[path] = (metadata.st_ino, metadata.st_mtime_ns, raw)
    assert entries and (size is None or len(entries) == size), (size, entries.keys())
    return entries


def check_windows_permissions(cache):
    # Check the result independently of either producer's ACL parser.
    subprocess.run([
        "powershell.exe", "-NoProfile", "-NonInteractive", "-Command", r"""
        $ErrorActionPreference = 'Stop'
        $uid = [System.Security.Principal.WindowsIdentity]::GetCurrent().User
        $sid = [System.Security.Principal.SecurityIdentifier]
        # Windows PowerShell can inherit the runner's PowerShell Core module
        # path. Use the framework ACL reader directly, without Get-Acl autoload.
        $directory = [System.IO.DirectoryInfo]::new($env:WT_CHECK_CACHE)
        $items = @($directory) + $directory.GetFileSystemInfos()
        foreach ($item in $items) {
            $acl = $item.GetAccessControl()
            if (!$acl.AreAccessRulesProtected -or $acl.GetOwner($sid) -ne $uid) { throw $item.FullName }
            $rules = $acl.GetAccessRules($true, $true, $sid)
            if (!$rules.Count) { throw $item.FullName }
            foreach ($ace in $rules) {
                if ($ace.IsInherited -or $ace.IdentityReference -ne $uid -or $ace.AccessControlType -ne 'Allow') {
                    throw $item.FullName
                }
            }
        }
        """,
    ], check=True, timeout=30, env={**os.environ, "WT_CHECK_CACHE": str(cache)})


def check(tool, root, inputs, commands_only=False):
    root.mkdir()
    cache = root / "nested" / "images"
    out = root / "command.cwasm"
    p1, p2 = inputs / "p1.wasm", inputs / "p2.wasm"

    def run(*args, expected=(0, b"", b"")):
        proc = subprocess.run([tool, *args], capture_output=True, timeout=20)
        result = proc.returncode, proc.stdout, proc.stderr
        assert result == expected, (tool, args, expected, result)

    for src, total, status, stdout in [(p1, 1, 7, b"hello-cwasm-p1\n"), (p2, 3, 0, b"hello-cwasm-p2\n")]:
        run("compile", "--cache-dir", cache, src, "-o", out)
        original = out.read_bytes()
        first = snapshot(cache, total)
        if src == p1:
            assert next(iter(first.values()))[2][120:] == original
        out.unlink()
        run("compile", f"--cache-dir={cache}", src, "-o", out)
        assert out.read_bytes() == original
        run("--cache-dir", cache, src, expected=(status, stdout, b""))
        assert first == snapshot(cache, total)

    run("compile", "--cache-dir", cache, "--fuel", p1, "-o", out)
    extra = snapshot(cache, 4)
    assert first.items() <= extra.items()
    path, = extra.keys() - first.keys()
    good = extra[path][2]
    if os.name == "nt":
        # Keep the protected descriptor on the truncated Windows file.
        path.chmod(stat.S_IWRITE)
    else:
        path.unlink()
    path.write_bytes(good[:120])
    if os.name == "nt":
        path.chmod(stat.S_IREAD)
    run("--cache-dir", cache, "--fuel", "1000", p1, expected=(7, b"hello-cwasm-p1\n", b""))
    assert snapshot(cache, 4)[path][2] == good
    file = root / "regular"
    file.touch()
    for source in [p1, p2]:
        expected = 1, b"", f"wtime-run: failed to compile `{source}`: artifact cache path is not a directory\n".encode()
        run("--cache-dir", file, source, expected=expected)
        run("compile", "--cache-dir", file, source, "-o", out, expected=expected)
    if os.name == "nt":
        check_windows_permissions(cache)
        run("--cache-dir", cache / ".." / "other", p1, expected=(
            1, b"", f"wtime-run: failed to compile `{p1}`: artifact cache directory path must not contain '..' components\n".encode()))
        run("--cache-dir", file / "child", p1, expected=(
            1, b"", f"wtime-run: failed to compile `{p1}`: artifact cache ancestor path is not a directory\n".encode()))
    else:
        link = root / "link"
        link.symlink_to(cache)
        run("--cache-dir", str(link) + "/.", p1, expected=(
            1, b"", f"wtime-run: failed to compile `{p1}`: artifact cache directory must not be a symlink\n".encode()))
    print(f"{tool} passed cache creation, reuse, profile isolation, truncation recovery and path errors")

    if commands_only:
        return
    from check_http import server_process, shutdown_log
    directory = root / "http"
    for attempt in range(2):
        with server_process(tool, (inputs / "p3.wasm").resolve(),
                            flags=("--cache-dir", directory, "--workers", "1")) as (addr, proc):
            with socket.create_connection(addr, timeout=10) as conn, conn.makefile("rb") as stream:
                conn.sendall(b"GET /hello HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                data = stream.read()
                assert data.startswith(b"HTTP/1.1 200 OK\r\n") and data.endswith(b"hello-p3"), data
            proc.terminate()
            assert not shutdown_log(proc)
        entries = snapshot(directory, None)
        if attempt:
            assert entries == first
        else:
            first = entries
    print(f"{tool} reused cached Preview 3 handler modules on restart")


def check_library(library, cache, inputs):
    api = ctypes.CDLL(str(library.resolve()))
    ptr = ctypes.c_void_p
    string = ctypes.c_char_p
    error_out = ctypes.POINTER(ptr)

    def bind(name, result, *args):
        fn = getattr(api, "wtime_" + name)
        fn.argtypes = args
        fn.restype = result
        return fn

    new_config = bind("config_new", ptr)
    set_dir = bind("config_artifact_cache_dir", ptr, ptr, string)
    drop_config = bind("config_delete", None, ptr)
    new_engine = bind("engine_new", ptr, ptr, error_out)
    drop_engine = bind("engine_delete", None, ptr)
    error_message = bind("error_message", string, ptr)
    for kind, file, count in [("module", "p1.wasm", 1), ("component", "p2.wasm", 3)]:
        compile_image = bind(kind + "_new", ptr, ptr, string, ctypes.c_size_t, error_out)
        delete = bind(kind + "_delete", None, ptr)
        raw = (inputs / file).read_bytes()
        for attempt in range(2):
            config = new_config()
            assert config and not set_dir(config, bytes(cache))
            error = ptr()
            engine = new_engine(config, ctypes.byref(error))
            drop_config(config)
            assert engine and not error, error_message(error)
            image = compile_image(engine, raw, len(raw), ctypes.byref(error))
            assert image and not error, error_message(error)
            delete(image)
            drop_engine(engine)
            entries = snapshot(cache, count)
            if attempt:
                assert entries == first
            else:
                first = entries
    print(f"{library} reused native module and component cache entries across Engines")


def original_workloads(checkout, libraries, root):
    """Use Rust's own module generator and the two public C embeddings."""
    host = checkout.resolve() / "tools/wtime-aot/host"
    source = (host / "tests/artifact_cache.rs").read_text()
    generator = source[source.index("fn build_compute_wasm("):source.index("fn eval_run(")]
    src = root / "generator.rs"
    src.write_text(generator + """
fn main() {
    for n in [16, 48] {
        std::fs::write(format!("{n}.wasm"), build_compute_wasm(n)).unwrap();
    }
}
""")
    # Use the same wat dependency as the reference test build.
    cargo = subprocess.run(["cargo", "test", "--locked", "--test", "artifact_cache", "--no-run",
                            "--message-format=json"], cwd=host, stdout=subprocess.PIPE, check=True)
    records = (json.loads(line) for line in cargo.stdout.splitlines())
    wat, = (Path(rlib) for record in records if record["reason"] == "compiler-artifact"
            and record["target"]["name"] == "wat" for rlib in record["filenames"] if rlib.endswith(".rlib"))
    binary = root / "generator"
    subprocess.run(["rustc", "--edition=2024", src, "-L", f"dependency={wat.parent}", "--extern",
                    f"wat={wat}", "-o", binary], check=True)
    subprocess.run([binary], check=True, cwd=root)
    repo = Path(__file__).resolve().parents[1]
    for i, library in enumerate(libraries):
        client = root / f"cache-test-{i}"
        subprocess.run(["cc", "-std=c99", "-pthread", "-Wall", "-Wextra", "-Werror",
                        "-I", repo / "include", repo / "tests/fixtures/c-api/cache.c",
                        library.resolve(), "-o", client], check=True)
        for helpers, threads, arg in [(48, 1, 12345), (16, 8, 42)]:
            cache = root / f"original-{helpers}-{i}"
            expected = arg
            for j in range(helpers):
                for k in range(8):
                    expected = ((expected * 31 + 17*j + 7) ^ k) & 0xffffffff
            for fresh in (0, 1):
                proc = subprocess.run([client, root / f"{helpers}.wasm", cache, str(threads),
                                       str(fresh), str(arg)], capture_output=True, timeout=60)
                assert proc.returncode == 0 and not proc.stderr, (library, helpers, proc)
                assert int(proc.stdout) == ctypes.c_int32(expected).value
                current = snapshot(cache, 1)
                if fresh:
                    assert current == cold
                else:
                    cold = current
            print(f"{library} ran the original {helpers}-helper guest twice with {threads} caller(s)")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tools", nargs="*", type=Path)
    parser.add_argument("--library", type=Path, action="append", default=[])
    parser.add_argument("--rust-checkout", type=Path, help="replay original cache guests with each --library")
    parser.add_argument("--commands-only", action="store_true", help="run the command cache suite without the server")
    parser.add_argument("--inputs", type=Path, default=Path("tests/fixtures/precompiled"))
    args = parser.parse_args()
    if not args.tools and not args.library:
        parser.error("provide at least one runner or --library")
    if args.rust_checkout and not args.library:
        parser.error("--rust-checkout requires --library")
    with tempfile.TemporaryDirectory() as td:
        if args.rust_checkout:
            original_workloads(args.rust_checkout, args.library, Path(td))
        for i, tool in enumerate(args.tools):
            check(tool, Path(td)/str(i), args.inputs, args.commands_only)
        for i, library in enumerate(args.library):
            check_library(library, Path(td)/f"library-{i}", args.inputs)
