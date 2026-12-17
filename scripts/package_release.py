"""Stage versioned Goose release archives locally. Never publish from this script."""
import argparse
import hashlib
from pathlib import Path
import re
import subprocess
import tempfile

from package_aot import ROOT, archive_files, standalone, tier_files

TARGETS = (
    "x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu",
    "aarch64-apple-darwin", "x86_64-apple-darwin", "x86_64-pc-windows-msvc",
)


def tools(args, stage):
    """Use only the optional TLS build for the release's wtime-run."""
    target, binaries, tls = args.target, args.bin_dir, args.tls_dir or args.bin_dir
    windows = "windows" in target
    arm = target.startswith("aarch64")
    for name in ("wtime-cli", "wtime-run", "wtime-aot", "wtime-bindgen"):
        src = tls if name == "wtime-run" else binaries
        file = name + (".exe" if windows else "")
        exe = src / file
        if "linux" in target and (name != "wtime-cli" or arm):
            image = src / (name + (".elf" if arm and name in ("wtime-aot", "wtime-bindgen") else ".host.elf"))
            if not arm and name == "wtime-bindgen":
                # The build-tree artifact uses the previous compiler's ELF
                # layout. Use the same Goose linker as the other tools.
                image = stage / "bindgen.elf"
                subprocess.run([binaries / "wtime-aot", binaries / "wtime-bindgen.wasm",
                                "--backend", "x64", "--target-cpu", "x86-64-v2", "-o", image], check=True)
            exe = stage / file
            standalone(args.linker, image, exe, compiler=name == "wtime-aot")
        members = {Path(file): exe}
        if name == "wtime-run":
            members[Path("LICENSE.roots")] = tls / "LICENSE.roots"
        if name == "wtime-aot" and target == "x86_64-unknown-linux-gnu":
            members.update(tier_files(binaries))
        yield name, members

    if windows:
        libs = ("wtime_c_api.dll", "wtime_c_api.dll.lib", "wtime_c_api.lib")
    else:
        ext = "dylib" if "darwin" in target else "so"
        libs = ("libwtime_c_api.a", f"libwtime_c_api.{ext}")
    members = {Path("lib") / name: binaries / name for name in libs}
    members[Path("include/wtime.h")] = ROOT / "include/wtime.h"
    yield "wtime-c-api", members


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", choices=TARGETS, required=True)
    parser.add_argument("--tag", required=True)
    parser.add_argument("--bin-dir", type=Path, default=ROOT / "build")
    parser.add_argument("--tls-dir", type=Path, help="Separate --system-tls build of wtime-run")
    parser.add_argument("--linker", type=Path, default=ROOT / "build/linux-release")
    parser.add_argument("--out-dir", type=Path, default=ROOT / "dist")
    args = parser.parse_args()
    if not re.fullmatch(r"v[0-9]+\.[0-9]+\.[0-9]+(-[A-Za-z0-9.-]+)?", args.tag):
        parser.error("Expected a release tag such as v0.15.0")
    args.out_dir.mkdir(exist_ok=True, parents=True)
    suffix = "zip" if "windows" in args.target else "tar.gz"
    with tempfile.TemporaryDirectory(dir=args.out_dir) as work:
        stage = Path(work)
        sums = []
        archives = []
        for name, files in tools(args, stage):
            archive = stage / f"{name}-{args.tag}-{args.target}.{suffix}"
            archive_files(archive, files)
            digest = hashlib.sha256(archive.read_bytes()).hexdigest()
            sums.append(f"{digest}  {archive.name}\n")
            archives.append(archive)
        manifest = stage / f"SHA256SUMS-{args.target}.txt"
        manifest.write_bytes("".join(sums).encode())
        for path in [*archives, manifest]:
            path.replace(args.out_dir / path.name)
        print(f"Staged {len(archives)} archives for {args.target} in {args.out_dir}")


if __name__ == "__main__":
    main()
