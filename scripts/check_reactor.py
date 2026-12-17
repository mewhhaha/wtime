#!/usr/bin/env python3
"""Check Linux and desktop Goose reactor behavior against the original Rust integration suite."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import os
import socket
import sys
from pathlib import Path
import re
import subprocess
import tempfile

import build
from test import build_linux_test

LINUX_CASES = {
    "duration_to_poll_ms_rounds_up_submillisecond",
    "interest_bitmask_operations",
    "registration_table_handles_unique_and_shared_tokens",
    "reserved_waker_token_rejected",
}
OTHER_PLATFORMS = {
    "kqueue_receipt_classifier_rolls_back_all_successful_changes_even_after_first_error",
    "windows_wake_flags_never_sets_signaled_on_would_block_and_retries_cleanly",
    "wsa_poll_fd_layout_matches_platform_abi",
}


def desktop_run(tools, wine):
    suffix = ".exe" if os.name == "nt" or wine else ""
    exe = tools.resolve() / ("wtime-reactor" + suffix)
    cmd = ["wine", exe] if wine else [exe]
    with subprocess.Popen(cmd, text=True, stdout=subprocess.PIPE) as proc:
        try:
            def port():
                lines = []
                for line in proc.stdout:
                    if line.startswith("listener "):
                        return int(line.split()[1]), "".join(lines)
                    lines.append(line)
                raise AssertionError("reactor exited before echo test\n" + "".join(lines))

            def echo(i):
                payload = bytes((i * 31 + j * 17) & 255 for j in range(4096))
                with socket.create_connection(("127.0.0.1", number), timeout=10) as client:
                    client.sendall(payload)
                    client.shutdown(socket.SHUT_WR)
                    with client.makefile("rb") as stream:
                        assert stream.read() == payload, i

            with ThreadPoolExecutor(max_workers=64) as pool:
                try:
                    number, prefix = pool.submit(port).result(timeout=30)
                    list(pool.map(echo, range(64)))
                except BaseException:
                    proc.kill()
                    raise
            rest, _ = proc.communicate(timeout=10)
            return proc.returncode, prefix + rest
        finally:
            if proc.poll() is None:
                proc.kill()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", nargs="?", type=Path, help="Rust checkout at 2fe6f48")
    parser.add_argument("--desktop", type=Path, help="directory of cross-built tools")
    parser.add_argument("--wine", action="store_true")
    parser.add_argument("--threads", action="store_true", help="run the native two-instance fixture")
    parser.add_argument("--goosew")
    parser.add_argument("--wtime-aot")
    args = parser.parse_args()
    expected = None
    if args.reference:
        rust = subprocess.check_output(
            ["cargo", "test", "--locked", "--test", "reactor"],
            cwd=args.reference / "tools/wtime-wasi-host", text=True,
        )
        expected = sorted(re.findall(r"^test (\w+) \.\.\. ok$", rust, re.MULTILINE))
        count = 13 if os.name == "nt" else 14
        if f"{count} passed; 0 failed; 0 ignored;" not in rust or len(expected) != count:
            raise AssertionError(rust)
        units = subprocess.check_output(
            ["cargo", "test", "--locked", "--lib", "os_reactor::tests::"],
            cwd=args.reference / "tools/wtime-wasi-host", text=True,
        )
        names = set(re.findall(r"^test os_reactor::tests::(\w+) \.\.\. ok$", units, re.MULTILINE))
        if names != LINUX_CASES | OTHER_PLATFORMS or "7 passed; 0 failed; 0 ignored;" not in units:
            raise AssertionError(units)
    threads = args.threads
    if threads and (not args.desktop or args.wine):
        parser.error("--threads requires a native --desktop directory")
    if args.desktop:
        rc, output = desktop_run(args.desktop, args.wine)
        count = 13 + int(threads)
        if threads:
            driver = Path(__file__).with_name("check_reactor_threads.py")
            output += subprocess.check_output([sys.executable, "-B", driver, args.desktop],
                                              text=True, timeout=30)
        if expected is not None:
            if not threads:
                expected.remove("waker_interrupts_blocked_poll_across_threads")
            if os.name == "nt":
                # The adapted descriptor test also exercises Winsock handles.
                expected = sorted([*expected, "unix_as_fd_and_raw_fd_registration"])
    else:
        with tempfile.TemporaryDirectory() as directory:
            tmp = Path(directory)
            exe = build_linux_test(tmp, "reactor", build.find_goosew(args.goosew),
                                   build.find_prev_wtime_aot(args.wtime_aot), memory_views=True)
            result = subprocess.run([exe, "--"], text=True, stdout=subprocess.PIPE, timeout=45)
            rc, output = result.returncode, result.stdout
        count = 14
    actual = sorted(re.findall(r"^ok (\w+)$", output, re.MULTILINE))
    if rc or len(set(actual)) != count or len(actual) != count:
        raise AssertionError(f"Goose reactor exited with {rc}\n{output}")
    if expected is not None and actual != expected:
        raise AssertionError(f"Rust {expected}\nGoose {actual}")
    matched = sorted(re.findall(r"^unit (\w+)$", output, re.MULTILINE))
    if matched != sorted(LINUX_CASES):
        raise AssertionError(f"Goose reactor library cases {matched}")
    if output.splitlines().count("component buffer_waker_fires_when_buffered_space_frees") != 1:
        raise AssertionError("Missing component buffer wakeup check")
    host = "Desktop" if args.desktop else "Linux"
    print(f"{host} reactor passed {count} integration cases, four library cases, component wakeup and the 513-entry poll check")
    if args.desktop and not threads:
        print("Desktop exclusion: waking a blocked poll from a second Goose thread")
    if expected:
        print("Three implementation-specific platform helper tests ran on Rust only")


if __name__ == "__main__":
    main()
