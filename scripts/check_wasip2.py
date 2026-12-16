"""Compile Rust wasip2 guests and compare raw, cached and precompiled execution."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import os
import pty
import select
import socket
from pathlib import Path
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
ARGS = r"""
use std::time::{Duration, Instant, SystemTime};
fn main() {
    let now = Instant::now();
    std::thread::sleep(Duration::from_millis(5));
    assert!(now.elapsed() >= Duration::from_millis(5));
    assert!(SystemTime::now() > SystemTime::UNIX_EPOCH);
    let args: Vec<_> = std::env::args().skip(1).collect();
    eprintln!("args={args:?}");
    println!("{} {}", std::env::var("A").unwrap(), std::env::var("B").unwrap());
}
"""

# Exercise the guest adapter's borrowed handle list and indirect list<u32>
# return, including repeated handles and a timer that should remain pending.
POLL = r"""
#[link(wasm_import_module = "wasi:clocks/monotonic-clock@0.2.0")]
unsafe extern "C" {
    #[link_name="subscribe-duration"]
    fn subscribe(ns: u64) -> u32;
}

#[link(wasm_import_module = "wasi:io/poll@0.2.0")]
unsafe extern "C" {
    #[link_name="poll"]
    fn wait(handles: *const u32, length: usize, result: *mut u32);
    #[link_name="[resource-drop]pollable"]
    fn release(handle: u32);
}

fn main() {
    unsafe {
        let future = subscribe(60_000_000_000);
        let immediate = subscribe(0);
        let mut result = [0; 2];
        wait([future, immediate, immediate].as_ptr(), 3, result.as_mut_ptr());
        let indices = Vec::from_raw_parts(result[0] as *mut u32, result[1] as usize, result[1] as usize);
        println!("ready={indices:?}");
        release(immediate);
        release(future);
    }
}
"""


INPUT = r"""
use std::io::{self, Read, Write, IsTerminal};
fn main() {
    let mut buffer = vec![0u8; 70000];
    let mut input = io::stdin().lock();
    eprintln!("tty={}", input.is_terminal());
    loop {
        let n = input.read(&mut buffer).unwrap();
        if n == 0 { break; }
        eprintln!("read={n}");
        io::stdout().write_all(&buffer[..n]).unwrap();
        io::stdout().flush().unwrap();
    }
}
"""


def check_input(runner, guest, flags=()):
    # A regular file can satisfy a full 64 KiB read. Check the exact bytes
    # and chunk sizes, including the final partial read.
    contents = bytes(range(256)) * 300
    with tempfile.TemporaryFile() as f:
        f.write(contents)
        f.seek(0)
        run = subprocess.run([runner, *flags, guest], stdin=f, capture_output=True, timeout=30)
        if (run.returncode, run.stdout, run.stderr) != (0, contents, b"tty=false\nread=65536\nread=11264\n"):
            raise SystemExit(f"{runner} file input: {run.returncode}, {len(run.stdout)} bytes, {run.stderr!r}")

    def expect(stream, data):
        received = bytearray()
        while len(received) < len(data):
            if not select.select([stream], [], [], 15)[0]:
                raise SystemExit(f"{runner} blocked waiting for {data!r}")
            chunk = os.read(stream.fileno(), len(data) - len(received))
            if not chunk:
                break
            received.extend(chunk)
        if received != data:
            raise SystemExit(f"{runner} expected {data!r}, received {received!r}")

    # Wait until the guest reports readiness before writing. It must echo
    # the complete input before the parent closes the write end.
    for terminal in (False, True):
        read_fd, write_fd = reversed(pty.openpty()) if terminal else os.pipe()
        try:
            with subprocess.Popen([runner, *flags, guest], stdin=read_fd, stdout=subprocess.PIPE,
                                  stderr=subprocess.PIPE, bufsize=0) as proc:
                try:
                    expect(proc.stderr, b"tty=true\n" if terminal else b"tty=false\n")
                    os.write(write_fd, b"probe\n")
                    expect(proc.stdout, b"probe\n")
                    expect(proc.stderr, b"read=6\n")
                    if terminal:
                        os.write(write_fd, b"\x04")
                    else:
                        os.close(write_fd)
                        write_fd = None
                    rest = proc.communicate(timeout=15)
                    if proc.returncode or rest != (b"", b""):
                        raise SystemExit(f"{runner} EOF: {proc.returncode}, {rest!r}")
                finally:
                    if proc.poll() is None:
                        proc.kill()
        finally:
            os.close(read_fd)
            if write_fd is not None:
                os.close(write_fd)


def compile_guest(reference, tmp, name, source):
    src = tmp / f"{name}.rs"
    src.write_text(source)
    wasm = src.with_suffix(".wasm")
    subprocess.run(["rustc", "--edition=2024", "--target", "wasm32-wasip2", "-O",
                    src, "-o", wasm], cwd=reference, check=True)
    return wasm


def check_files(runner, stdlib, eco, flags=()):
    def execute(argv, data, stdout, stderr, status=0):
        proc = subprocess.run([runner, *flags, *argv], input=data, capture_output=True, timeout=180)
        if (proc.returncode, proc.stdout, proc.stderr) != (status, stdout, stderr):
            raise SystemExit(f"{runner} {argv}: got {proc.returncode} {proc.stdout[-256:]!r} {proc.stderr!r}")

    with tempfile.TemporaryDirectory() as td:
        root = Path(td)
        work, ro = root / "work", root / "ro"
        work.mkdir()
        ro.mkdir()
        mounts = ["--dir", f"{work}::/work", "--ro-dir", f"{ro}::/ro"]
        (ro / "seed.txt").write_bytes("café 🚀 日本語\n".encode())
        execute([*mounts, "--env", "WTIME_ECO_MODE=native-aot", eco, "--", "--eco", "v0.7.0"],
                "payload:café:🚀\n".encode(),
                b"ECO_WASIP2_OK:hash=de3723a22eaee325:utf16_units=12:primes=5736396\n",
                "ECO_STDERR_OK:café 🚀 日本語\n".encode())
        if list(work.iterdir()) or (ro / "forbidden.txt").exists():
            raise SystemExit("unexpected ecosystem guest filesystem effects")

        (ro / "note.txt").write_bytes(b"read-only-ok")
        (root / "outside.txt").write_bytes(b"outside")
        (work / "inside_target.txt").write_bytes(b"inside-ok")
        (work / "good_link").symlink_to("inside_target.txt")
        (work / "escape_link").symlink_to("../outside.txt")
        execute([*mounts, "--env", "WTIME_TEST_ENV=v0.6.0=real", stdlib, "--", "full", "cli", "check-symlink"],
                b"hello-from-host-stdin\n", b"STDIN_ECHO:hello-from-host-stdin\nBIG_OUT_START:" +
                b"A" * 6000 + b":BIG_OUT_END\nBIG_OUT_LEN:6000\nFULL_STDLIB_OK:cli\n", b"STDERR_TAG:cli\n")
        if sorted(p.name for p in work.iterdir()) != ["escape_link", "good_link", "inside_target.txt"] or (
            (ro / "blocked.txt").exists() or (root / "outside.txt").read_bytes() != b"outside"
        ):
            raise SystemExit("unexpected stdlib guest filesystem effects")
        for code in (0, 1, 42):
            line = f"EXITING_WITH_{code}:cli{code}\n".encode()
            execute([stdlib, "--", f"exit{code}", f"cli{code}"], b"",
                    b"" if code == 1 else line, line if code == 1 else b"", code)


def check_network(runner, guest, options=()):
    def run(flags, args, expected):
        result = subprocess.run([runner, *options, *flags, guest, "--", *args], capture_output=True, timeout=30)
        if (result.returncode, result.stdout, result.stderr) != (0, expected, b""):
            raise SystemExit(f"{runner} {flags} {args}: got {result.returncode} "
                             f"{result.stdout!r} {result.stderr!r}")

    run([], ["deny"], b"DENY_VERIFIED\n")
    run(["--allow-loopback"], ["udp-and-listener"], b"UDP_LISTENER_OK\n")

    def echo(server):
        with server.accept()[0] as conn:
            conn.settimeout(20)
            data = bytearray()
            while chunk := conn.recv(4096):
                data.extend(chunk)
            conn.sendall(b"echo:" + data)
            return data

    # Read through EOF to verify the guest's half-close before echoing.
    for grant in ("--allow-loopback", "--allow-net"):
        with socket.socket() as server, ThreadPoolExecutor(max_workers=1) as pool:
            server.settimeout(20)
            server.bind(("127.0.0.1", 0))
            server.listen()
            received = pool.submit(echo, server)
            addr = f"127.0.0.1:{server.getsockname()[1]}"
            run([grant], ["echo", addr, "sync-hello"], b"ECHO_OK:echo:sync-hello\n")
            if received.result() != b"sync-hello":
                raise SystemExit(f"{runner} {grant}: incorrect client bytes")


def compare_local_aliases(oracle, runner, reference, tmp):
    # Never ask an external nameserver about the test names. Use only aliases
    # present in the local loopback records and report when none are installed.
    aliases = set()
    for line in Path("/etc/hosts").read_text(errors="replace").splitlines():
        fields = line.partition("#")[0].lower().split()
        if fields[:2] in (["::1", "localhost"], ["127.0.0.1", "localhost"]):
            aliases.update({"ip6-localhost", "ip6-loopback"}.intersection(fields[2:]))
    # These are synthetic local names on machines using nss-resolve.
    # Skip them if DNS could run before the local provider.
    conf = Path("/etc/nsswitch.conf")
    if conf.is_file() and Path("/run/systemd/resolve/io.systemd.Resolve").is_socket():
        for line in conf.read_text(errors="replace").splitlines():
            key, _, providers = line.partition("#")[0].partition(":")
            if key.strip() != "hosts" or "resolve" not in providers.split():
                continue
            if "dns" not in providers.split("resolve")[0].split():
                aliases.add("localhost.localdomain")
                # systemd-resolved synthesizes this name from local routes.
                # Require its negative response to stop the lookup as well.
                if "[!UNAVAIL=return]" in providers.split("resolve", 1)[1].split():
                    try:
                        socket.getaddrinfo("_gateway", 0, type=socket.SOCK_STREAM)
                    except socket.gaierror:
                        print("No default route. _gateway comparison skipped.")
                    else:
                        aliases.add("_gateway")
    if not aliases:
        print("No local aliases configured. Local alias comparison skipped.")
        return
    guest = compile_guest(reference, tmp, "aliases", r"""
use std::net::ToSocketAddrs;
fn main() {
    for name in std::env::args().skip(1) {
        match (name.as_str(), 8080).to_socket_addrs() {
            Ok(addrs) => {
                let addresses: Vec<_> = addrs.map(|s| s.ip()).collect();
                assert!(!addresses.is_empty());
                if !name.eq_ignore_ascii_case("_gateway") {
                    assert!(addresses.iter().all(|ip| ip.is_loopback()));
                }
                println!("{name} resolved {addresses:?}");
            }
            Err(error) => println!("{name} {:?}", error.kind()),
        }
    }
}
""")
    names = sorted(aliases) + [s.upper() for s in sorted(aliases)]
    for grant, expected in (("--allow-net", "resolved"), ("--allow-loopback", "PermissionDenied")):
        results = []
        for exe in (oracle, runner):
            run = subprocess.run([exe, grant, guest, "--", *names], capture_output=True, timeout=30)
            assert run.returncode == 0 and not run.stderr, run
            lines = run.stdout.decode().splitlines()
            assert len(lines) == len(names), run
            for name, line in zip(names, lines):
                assert line.split()[:2] == [name, expected], run
            results.append(lines)
        assert results[0] == results[1], (grant, *results)
    print(f"Rust and Goose agreed on {len(names)} local alias lookups under both network grants.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path, help="Rust wtime checkout at 2fe6f48")
    parser.add_argument("--oracle", type=Path, help="Also execute each guest in Rust wtime-run")
    parser.add_argument("--runner", type=Path, default=ROOT / "build/wtime-run")
    args = parser.parse_args()
    test = args.reference / "tools/wtime-component-host/tests/precompile_cwasm.rs"
    # This exercises the original guest as a component. The Rust test also
    # precompiles it and deserializes the result in a fresh Engine.
    case = test.read_text().split("fn real_wasip2_component_precompiled_cwasm_round_trip_and_execution()", 1)[1]
    source = case.split('r#"', 1)[1].split('"#', 1)[0]
    # Isolate the original random checks from filesystem operations that
    # require preopens. Keep the original declarations and assertions.
    multi = test.with_name("real_wasip2.rs").read_text()
    begin = multi.index('#[link(wasm_import_module = "wasi:random/random@0.2.12")]')
    end = multi.index("fn main()", begin)
    checks = multi[multi.index("    // 3. Random:"):multi.index("    // 4. Clocks")]
    if "getentropy(" not in checks or "wasi_random_u64()" not in checks:
        raise SystemExit("missing random assertions in Rust guest source")
    entropy = ("use std::collections::HashMap;\n" + multi[begin:end] +
               "fn main() {\n" + checks + '    println!("random checks passed");\n}\n')
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        if args.oracle:
            compare_local_aliases(args.oracle, args.runner, args.reference, tmp)
        hello = compile_guest(args.reference, tmp, "hello_cwasm", source)
        cli = compile_guest(args.reference, tmp, "arguments", ARGS)
        poll = compile_guest(args.reference, tmp, "poll", POLL)
        inputs = compile_guest(args.reference, tmp, "input", INPUT)
        random_guest = compile_guest(args.reference, tmp, "entropy", entropy)
        stdlib_src = multi.split("fn full_stdlib_guest_wasm()", 1)[1].split('r#"', 1)[1].split('"#', 1)[0]
        net_src = multi.split("fn net_guest_wasm()", 1)[1].split('r#"', 1)[1].split('"#', 1)[0]
        net = compile_guest(args.reference, tmp, "net_client", net_src)
        ecosystem = test.with_name("v070_ecosystem_e2e.rs").read_text()
        eco_src = ecosystem.split("fn real_wasip2_multi_feature_cli_fs_utf16_buffers_and_compute_e2e()", 1)[1]
        stdlib = compile_guest(args.reference, tmp, "stdlib_cli", stdlib_src)
        eco = compile_guest(args.reference, tmp, "eco_app", eco_src.split('r#"', 1)[1].split('"#', 1)[0])
        cases = [
            ([random_guest], b"random checks passed\n", b""),
            ([hello], b"hello-from-cwasm:unknown:5050\n", b""),
            (["--env", "CWASM_WHO=track3", hello], b"hello-from-cwasm:track3:5050\n", b""),
            (["--env", "A=café", "--env=B=x=y", cli, "--", "", "two words", "--", "hello"],
             "café x=y\n".encode(), b'args=["", "two words", "--", "hello"]\n'),
            ([poll], b"ready=[1, 2]\n", b""),
        ]
        def exercise(runner, options=(), images=None):
            def resolve(arg):
                return images.get(arg, arg) if images else arg

            check_network(runner, resolve(net), options)
            check_files(runner, resolve(stdlib), resolve(eco), options)
            for argv, stdout, stderr in cases:
                run = subprocess.run([runner, *options, *map(resolve, argv)], timeout=30, capture_output=True)
                if (run.returncode, run.stdout, run.stderr) != (0, stdout, stderr):
                    raise SystemExit(f"{runner} {argv}: got {run.returncode} {run.stdout!r} {run.stderr!r}")
            check_input(runner, resolve(inputs), options)
            print(f"{runner} {options} matched 4 network, 5 filesystem/exit, {len(cases)} command and 3 input executions",
                  flush=True)

        for runner in filter(None, [args.oracle, args.runner]):
            exercise(runner)
        for compiler in filter(None, [args.oracle, args.runner]):
            print(f"Compiling Preview 2 components with {compiler}", flush=True)
            images = {}
            for guest in (hello, cli, poll, inputs, random_guest, net, stdlib, eco):
                image = guest.with_suffix(".cwasm")
                image.unlink(missing_ok=True)
                subprocess.run([compiler, "compile", guest, "-o", image], check=True, timeout=60)
                images[guest] = image
            # Only execute images built in this temporary directory. Rust
            # checks its own compiler build ID on component bundles.
            exercise(args.runner, ("--allow-precompiled",), images)

        cache = tmp / "cache"
        exercise(args.runner, ("--cache-dir", cache))
        if not any(path.is_file() for path in cache.rglob("*")):
            raise SystemExit("component execution did not populate the cache")


if __name__ == "__main__":
    main()
