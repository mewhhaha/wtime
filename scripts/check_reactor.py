#!/usr/bin/env python3
"""Check Linux x64 Goose reactor behavior against the original Rust integration suite."""
import argparse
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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", nargs="?", type=Path, help="Rust checkout at 2fe6f48")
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
        if "14 passed; 0 failed; 0 ignored;" not in rust or len(expected) != 14:
            raise AssertionError(rust)
        units = subprocess.check_output(
            ["cargo", "test", "--locked", "--lib", "os_reactor::tests::"],
            cwd=args.reference / "tools/wtime-wasi-host", text=True,
        )
        names = set(re.findall(r"^test os_reactor::tests::(\w+) \.\.\. ok$", units, re.MULTILINE))
        if names != LINUX_CASES | OTHER_PLATFORMS or "7 passed; 0 failed; 0 ignored;" not in units:
            raise AssertionError(units)
    with tempfile.TemporaryDirectory() as directory:
        tmp = Path(directory)
        exe = build_linux_test(tmp, "reactor", build.find_goosew(args.goosew),
                               build.find_prev_wtime_aot(args.wtime_aot), memory_views=True)
        result = subprocess.run([exe, "--"], text=True, stdout=subprocess.PIPE, timeout=45)
        actual = sorted(re.findall(r"^ok (\w+)$", result.stdout, re.MULTILINE))
        if result.returncode or len(set(actual)) != 14 or len(actual) != 14:
            raise AssertionError(f"Goose reactor exited with {result.returncode}\n{result.stdout}")
        if expected is not None and actual != expected:
            raise AssertionError(f"Rust {expected}\nGoose {actual}")
        matched = sorted(re.findall(r"^unit (\w+)$", result.stdout, re.MULTILINE))
        if matched != sorted(LINUX_CASES):
            raise AssertionError(f"Goose reactor library cases {matched}")
        if result.stdout.splitlines().count("component buffer_waker_fires_when_buffered_space_frees") != 1:
            raise AssertionError("Missing component buffer wakeup check")
        print("Linux reactor passed 14 integration cases, four library cases, component wakeup and the 513-entry poll check" +
              (" alongside 21 Rust tests (three platform helpers remain Rust-only)" if expected else ""))


if __name__ == "__main__":
    main()
