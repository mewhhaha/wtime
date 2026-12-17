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
    parser.add_argument("--system-tls", type=Path, metavar="PREFIX",
                        help="OpenSSL 3 prefix used by the optional TLS host")
    args = parser.parse_args()
    if args.sdk:
        linker, sdk = "ld64.lld", args.sdk
    elif sys.platform == "darwin":
        linker = subprocess.check_output(["xcrun", "--find", "ld"], text=True).strip()
        sdk = subprocess.check_output(["xcrun", "--show-sdk-path"], text=True).strip()
    else:
        parser.error("link on macOS or provide a macOS --sdk")
    objects = sorted(args.directory.glob("wtime-*.macos.o"))
    library = args.directory / "libwtime_c_api.macos.o"
    if not objects and not library.is_file():
        parser.error("no macOS objects in the specified directory")
    if library.is_file():
        dylib = args.directory / "libwtime_c_api.dylib"
        archive = args.directory / "libwtime_c_api.a"
        subprocess.run([linker, "-arch", args.arch, "-platform_version", "macos", "12.0", "12.0",
                        "-syslibroot", sdk, "-dylib", "-install_name", "@rpath/" + dylib.name,
                        "-lSystem", "-o", dylib, library], check=True)
        if args.sdk:
            subprocess.run(["llvm-ar", "--format=darwin", "rcs", archive, library], check=True)
        else:
            subprocess.run(["xcrun", "libtool", "-static", "-o", archive, library], check=True)
            subprocess.run(["codesign", "--force", "--sign", "-", dylib], check=True)
    for obj in objects:
        tool = obj.with_name(obj.name.removesuffix(".macos.o"))
        libraries = []
        if args.system_tls and (tool.name == "wtime-run" or tool.name.startswith("wtime-tls-")):
            lib = args.system_tls.resolve() / "lib"
            libraries = [lib / "libssl.3.dylib", lib / "libcrypto.3.dylib"]
        subprocess.run([linker, "-arch", args.arch, "-platform_version", "macos", "12.0", "12.0",
                        "-syslibroot", sdk, "-lSystem", "-e", "_main", "-o", tool, obj, *libraries], check=True)
        if tool.name == "wtime-conformance":
            write_conformance_manifest(tool)


if __name__ == "__main__":
    main()
