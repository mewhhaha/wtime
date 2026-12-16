"""Link trusted Goose tool objects with macOS system interfaces."""
import argparse
from pathlib import Path
import subprocess
import sys

from build import write_conformance_manifest


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--arch", choices=["x86_64", "arm64"], default="x86_64")
    parser.add_argument("--sdk", type=Path, help="SDK root for ld64.lld on Linux")
    args = parser.parse_args()
    if args.sdk:
        linker, sdk = "ld64.lld", args.sdk
    elif sys.platform == "darwin":
        linker = subprocess.check_output(["xcrun", "--find", "ld"], text=True).strip()
        sdk = subprocess.check_output(["xcrun", "--show-sdk-path"], text=True).strip()
    else:
        parser.error("link on macOS or provide a macOS --sdk")
    objects = sorted(args.directory.glob("wtime-*.macos.o"))
    if not objects:
        parser.error("no macOS objects in the specified directory")
    for obj in objects:
        tool = obj.with_name(obj.name.removesuffix(".macos.o"))
        subprocess.run([linker, "-arch", args.arch, "-platform_version", "macos", "12.0", "12.0",
                        "-syslibroot", sdk, "-lSystem", "-e", "_main", "-o", tool, obj], check=True)
        if tool.name == "wtime-conformance":
            write_conformance_manifest(tool)


if __name__ == "__main__":
    main()
