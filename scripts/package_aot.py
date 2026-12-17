"""Assemble the Linux x86-64 wtime-aot archive with its host companion."""
import argparse
from pathlib import Path
import tarfile

ROOT = Path(__file__).resolve().parents[1]
GUIDE = Path("host/examples/auto_tier")


def package(output, binaries):
    files = {Path(name): binaries / name for name in
             ("wtime-aot", "wtime-aot.host.elf", "libwtime_tier.so")}
    for name in ("LICENSE-APACHE", "LICENSE-MIT", "README.md"):
        files[Path(name)] = ROOT / name
    for name in ("README.md", "check_pen.sh"):
        files[GUIDE / name] = ROOT / "docs/wtime-aot" / GUIDE / name
    for src in files.values():
        if not src.is_file() or src.stat().st_size == 0:
            raise FileNotFoundError(src)
    output.parent.mkdir(exist_ok=True, parents=True)
    with tarfile.open(output, "w:gz", dereference=True) as archive:
        for name, src in files.items():
            info = archive.gettarinfo(str(src), str(name))
            info.uid = info.gid = info.mtime = 0
            info.uname = info.gname = ""
            info.mode = 0o755 if name.name in ("wtime-aot", "wtime-aot.host.elf", "check_pen.sh") else 0o644
            with src.open("rb") as f:
                archive.addfile(info, f)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    parser.add_argument("--bin-dir", type=Path, default=ROOT / "build")
    args = parser.parse_args()
    package(args.archive, args.bin_dir)
