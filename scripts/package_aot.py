"""Package the Linux compiler or link a single-file release tool."""
import argparse
import gzip
from pathlib import Path
import subprocess
import tarfile
import tempfile
import zipfile

ROOT = Path(__file__).resolve().parents[1]
GUIDE = Path("host/examples/auto_tier")


def standalone(linker, image, dest, *, compiler=False):
    """Attach the Linux launcher without extracting files at program startup."""
    dest.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=dest.parent) as tmp:
        staged = Path(tmp) / "tool"
        cmd = [linker, "--allow-files", "/", "--", image, staged]
        if compiler:
            shell = (ROOT / "scripts/wtime-aot.sh").read_text()
            _, marker, body = shell.partition("# End launcher configuration\n")
            if not marker:
                raise ValueError("Missing compiler launcher configuration")
            script = Path(tmp) / "launcher"
            # The x64 entry point runs the native host itself. On ARM64 the script does it.
            arm = image.read_bytes()[18:20] == b"\xb7\0"
            entry = "--wt-inner\nnative_host=1" if arm and image.name.endswith(".host.elf") else "--wt-inner"
            script.write_text(f"set -eu\nAOT_ELF=$0\nhost_entry={entry}\n" + body)
            cmd.append(script)
        subprocess.run(cmd, check=True)
        staged.chmod(0o755)
        staged.replace(dest)


def package(output, binaries):
    with tempfile.TemporaryDirectory() as tmp:
        exe = Path(tmp) / "wtime-aot"
        standalone(binaries / "linux-release", binaries / "wtime-aot.host.elf", exe, compiler=True)
        archive_files(output, {Path("wtime-aot"): exe, **tier_files(binaries)})


def tier_files(binaries):
    files = {Path("libwtime_tier.so"): binaries / "libwtime_tier.so"}
    for name in ("README.md", "check_pen.sh"):
        files[GUIDE / name] = ROOT / "docs/wtime-aot" / GUIDE / name
    return files


def archive_files(output, files):
    for name in ("LICENSE-APACHE", "LICENSE-MIT", "README.md"):
        files[Path(name)] = ROOT / name
    for src in files.values():
        if not src.is_file() or src.stat().st_size == 0:
            raise FileNotFoundError(src)
    output.parent.mkdir(exist_ok=True, parents=True)
    if output.suffix == ".zip":
        with zipfile.ZipFile(output, "w") as archive:
            for name, src in files.items():
                archive.writestr(zipfile.ZipInfo(name.as_posix()), src.read_bytes(), zipfile.ZIP_DEFLATED)
        return
    with (output.open("wb") as stream,
          gzip.GzipFile(filename="", mode="wb", fileobj=stream, mtime=0) as compressed,
          tarfile.open(fileobj=compressed, mode="w", dereference=True) as archive):
        for name, src in files.items():
            info = archive.gettarinfo(str(src), str(name))
            info.uid = info.gid = info.mtime = 0
            info.uname = info.gname = ""
            info.mode = 0o755 if name.name in ("wtime-cli", "wtime-run", "wtime-aot", "wtime-bindgen", "check_pen.sh") else 0o644
            with src.open("rb") as f:
                archive.addfile(info, f)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("output", type=Path)
    link = parser.add_mutually_exclusive_group()
    link.add_argument("--compiler", type=Path, help="Link a standalone compiler from its Goose ELF")
    link.add_argument("--tool", type=Path, help="Link a standalone runner or generator from its Goose ELF")
    parser.add_argument("--bin-dir", type=Path, default=ROOT / "build")
    args = parser.parse_args()
    if args.compiler or args.tool:
        standalone(args.bin_dir / "linux-release", args.compiler or args.tool, args.output,
                   compiler=bool(args.compiler))
    else:
        package(args.output, args.bin_dir)
