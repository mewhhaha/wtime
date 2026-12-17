#!/usr/bin/env python3
"""Exercise host shutdown flags, callbacks and native notifications."""
import argparse
import ctypes
from pathlib import Path
import re
import select
import signal
import shutil
import subprocess
import sys
import tempfile
from unittest.mock import patch

import build
from test import build_linux_test


def mask(pid):
    fields = dict(line.split(":", 1) for line in Path(f"/proc/{pid}/status").read_text().splitlines())
    return tuple(int(fields[field], 16) for field in ("SigBlk", "SigCgt", "SigIgn"))


def check_shutdown(exe, inherited, directed=False):
    def prepare_child():
        signal.pthread_sigmask(signal.SIG_UNBLOCK, {signal.SIGINT, signal.SIGTERM})
        if inherited:
            signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGINT})
            signal.signal(signal.SIGTERM, signal.SIG_IGN)

    with subprocess.Popen([exe, "--"], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                          stderr=subprocess.PIPE, preexec_fn=prepare_child) as p:
        try:
            bits = (1 << (signal.SIGINT - 1)) | (1 << (signal.SIGTERM - 1))
            for stage, sig in [("initial", None), ("listeners", signal.SIGTERM),
                               ("again", signal.SIGINT), ("restored", None),
                               ("reinstalled", signal.SIGTERM), ("done", None)]:
                if not select.select([p.stdout], [], [], 5)[0]:
                    raise AssertionError(f"shutdown test stuck at {stage}")
                actual = p.stdout.readline()
                if actual != (stage + "\n").encode():
                    raise AssertionError((stage, actual, p.poll(), p.stderr.read() if p.poll() is not None else b""))
                current = mask(p.pid)
                if stage == "initial":
                    before = current
                    if inherited and not before[0] & (1 << (signal.SIGINT - 1)):
                        raise AssertionError("child did not inherit blocked SIGINT")
                    opened = set(Path(f"/proc/{p.pid}/fd").iterdir())
                elif sig is None and set(Path(f"/proc/{p.pid}/fd").iterdir()) != opened:
                    raise AssertionError(f"descriptor mismatch at {stage}")
                active = bits if sig else 0
                if current != (before[0], before[1] | active, before[2] & ~active):
                    raise AssertionError((stage, before, current))
                if directed and sig == signal.SIGTERM:
                    # The child process leader is also the thread that opened the hub.
                    if ctypes.CDLL(None, use_errno=True).tgkill(p.pid, p.pid, sig):
                        raise OSError(ctypes.get_errno(), "tgkill")
                elif sig:
                    p.send_signal(sig)
                p.stdin.write(b"!")
                p.stdin.flush()
            if p.wait(timeout=5) != 0:
                raise AssertionError((p.returncode, p.stderr.read()))
            diagnostic = p.stderr.read()
            if not re.fullmatch(rb"goose runtime error: assertion failed \(line [0-9]+\)\n", diagnostic):
                raise AssertionError(f"expected only the first callback to fail, got {diagnostic!r}")
        finally:
            if p.poll() is None:
                p.kill()


def check_replacement(tmp, goosew, bootstrap):
    # Compile a separate embedding with an independent SIGTERM disposition.
    # Give the fixture its own no-op callback and use the unused command
    # server hook to install it. The hub and its handler run unchanged.
    stage = tmp / "replacement"
    shutil.copytree(build.ROOT / "src", stage / "src")
    (stage / "scripts").symlink_to(build.ROOT / "scripts", target_is_directory=True)
    emitter = stage / "src/aot/x64_process.goose"
    code = emitter.read_text()
    start = code.index('    else if name == "signal_address"')
    emitter.write_text(code[:start] + """    else if name == "replacement_address" {
        let callback = x64_new_label(a);
        x64_lea_rip(a,RAX,0,callback);
        host_return(a,0,true);
        x64_bind(a,callback);
        x64_ret(a);
    }
""" + code[start:])
    support = stage / "src/aot/support/runner.goose"
    code = support.read_text()
    start = code.index("export fn wt_shutdown_fd()")
    end = code.index("\n}", start) + 2
    support.write_text(code[:start] + """extern fn replacement_address() -> i64;
export fn wt_shutdown_fd() -> i64 {
    var action: i64[4] = [replacement_address(),0x14000000,signal_address(2),0];
    var old: i64[4] = [0;4];
    if sys_getaction(15,0,old,8) < 0 { return -1; }
    if old[0] == action[0] { return 1; }
    if old[0] != signal_address(1) { return -1; }
    return sys_sigaction(15,action,old,8);
}""" + code[end:])
    (stage / "src/test_replacement.goose").write_text("""
import std;
import os;
import wasi.native;
import wasi.shutdown;
fn notify(hub: wwasi::ShutdownHub, token: u64) -> i64 { return 0; }
fn main() {
    if wwasi::dispatch_shutdown_worker(notify) { return; }
    var hub,rc = wwasi::shutdown_open();
    assert(rc == 0 && wwasi::native_shutdown_fd() == 0);
    assert(wwasi::shutdown_close(hub) == 0 && wwasi::native_shutdown_fd() == 1);
    print("closed");
    var ack: u8[>..] = [];
    assert(read_stdin(ack,1) && ack.len == 1);
}
""")
    with patch.object(build, "ROOT", stage):
        exe = build_linux_test(stage, "replacement", goosew, bootstrap, memory_views=True)
    with subprocess.Popen([exe, "--"], stdin=subprocess.PIPE, stdout=subprocess.PIPE) as p:
        try:
            if not select.select([p.stdout], [], [], 5)[0] or p.stdout.readline() != b"closed\n":
                raise AssertionError("replacement handler test failed before teardown")
            blocked, caught, ignored = mask(p.pid)
            term = 1 << (signal.SIGTERM - 1)
            if not caught & term or (blocked | ignored) & term:
                raise AssertionError("teardown did not preserve the later SIGTERM disposition")
            p.send_signal(signal.SIGTERM)
            p.communicate(b"!", timeout=5)
            if p.returncode:
                raise AssertionError(f"replacement handler failed after teardown ({p.returncode})")
        finally:
            if p.poll() is None:
                p.kill()


def check_desktop(directory):
    if sys.platform == "win32":
        # A service or CI runner may not have an attached Windows console.
        # The test sends notifications to the console callback's event.
        exe = directory / "wtime-shutdown.exe"
        result = subprocess.check_output([exe], text=True, timeout=20)
        if result.strip() != "ok":
            raise AssertionError(result)
        print("Windows shutdown event, flags and ordered callbacks passed")
        return
    with subprocess.Popen([directory / "wtime-shutdown"], stdout=subprocess.PIPE) as proc:
        try:
            for sig in (signal.SIGTERM, signal.SIGINT):
                if not select.select([proc.stdout], [], [], 10)[0] or proc.stdout.readline().strip() != b"ready":
                    raise AssertionError(f"Missing listener before {sig.name}")
                proc.send_signal(sig)
            out, _ = proc.communicate(timeout=10)
            if proc.returncode != 0 or out.strip() != b"ok":
                raise AssertionError((proc.returncode, out))
        finally:
            if proc.poll() is None:
                proc.kill()
    print("Desktop SIGTERM, SIGINT, flags and ordered callbacks passed")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", nargs="?", type=Path, help="Rust reference checkout")
    parser.add_argument("--desktop", type=Path)
    parser.add_argument("--goosew")
    parser.add_argument("--wtime-aot")
    args = parser.parse_args()
    if args.reference:
        rust = subprocess.check_output(
            ["cargo", "test", "--locked", "--lib", "shutdown_signal::tests::"],
            cwd=args.reference / "tools/wtime-wasi-host", text=True,
        )
        count = 1 if sys.platform == "win32" else 4
        if f"{count} passed; 0 failed; 0 ignored;" not in rust:
            raise AssertionError(rust)
        print(f"All {count} Rust shutdown tests passed")
    if args.desktop:
        check_desktop(args.desktop.resolve())
        return
    with tempfile.TemporaryDirectory() as directory:
        goosew = build.find_goosew(args.goosew)
        bootstrap = build.find_prev_wtime_aot(args.wtime_aot)
        exe = build_linux_test(Path(directory), "shutdown", goosew, bootstrap, memory_views=True)
        for inherited in (False, True):
            check_shutdown(exe, inherited)
            check_shutdown(exe, inherited, directed=True)
        check_replacement(Path(directory), goosew, bootstrap)
    print("Goose shutdown flags, callback assertion recovery, reentrancy, SIGTERM, SIGINT, reinstall, "
          "thread-directed delivery, descriptor cleanup and disposition restoration passed")


if __name__ == "__main__":
    main()
