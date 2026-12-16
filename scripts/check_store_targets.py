"""Exchange metadata between native Rust producers and the Goose reader on Linux."""
import argparse
from pathlib import Path
import platform
import tempfile

from check_precompiled import STORE_TARGETS, capture_images, check_images


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument("--capture", type=Path, help="directory containing the local Rust wtime-run")
    mode.add_argument("--reader", type=Path, help="local Goose metadata reader ELF")
    parser.add_argument("target", choices=STORE_TARGETS)
    parser.add_argument("folder", type=Path)
    args = parser.parse_args()
    if args.capture:
        machine = platform.machine().lower()
        arch = {"amd64": "x86_64", "arm64": "aarch64"}.get(machine, machine)
        system = platform.system().lower()
        if system == "darwin":
            system = "macos"
        if args.target != f"{arch}-{system}":
            parser.error(f"producer is running on {arch}-{system}")
        capture_images(args.folder, args.capture.resolve())
    else:
        # A foreign artifact is data only. Never invoke a compiler or loader on it.
        with tempfile.TemporaryDirectory() as td:
            check_images(Path(td), args.folder, args.reader.resolve(), args.target)


if __name__ == "__main__":
    main()
