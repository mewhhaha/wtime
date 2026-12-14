"""Replay the two build.rs tests through each compiler's Linux CLI."""
import argparse
import os
from pathlib import Path
import stat
import subprocess
import tempfile

from check_c_backend import artifact


def rejection(compilers, args, code, message):
    results = []
    for compiler in compilers:
        proc = subprocess.run([compiler, *args], capture_output=True, timeout=5, text=True)
        if proc.returncode != code or message not in proc.stderr:
            raise RuntimeError(f"{compiler} {args} expected {code}, {message!r}, got {proc}")
        results.append((proc.stdout, proc.stderr))
    if results[0] != results[1]:
        raise RuntimeError(f"{args} diagnostics differ: {results}")


def inputs(compilers, root):
    fifo = root / "input.wasm"
    os.mkfifo(fifo)
    count = 0
    for backend in ("x64", "aarch64", "c", "rust"):
        native = backend in ("x64", "aarch64")
        large = root / "oversized.wasm"
        # Sparse file, one byte beyond the corresponding allocation limit.
        with large.open("wb") as file:
            file.truncate(((64 if native else 256) << 20) + 1)
        for path, code, error in [
            (fifo, 1, "regular file"),
            (root, 1, "regular file"),
            (root / "missing.wasm", 1, "No such file"),
            (large, 4 if native else 1, "maximum module limit"),
        ]:
            for cmd in ([path, "-o", root / "unused"], ["build", path, "--cache", root / "cache"]):
                rejection(compilers, [*cmd, "--backend", backend, "--cdylib"], code, error)
                count += 1
    print(f"Matched {count} directory, FIFO, missing and oversized input diagnostics", flush=True)


def outputs(compiler, root, module):
    cache = Path("nested") / "cache with spaces"
    for backend in ("x64", "aarch64", "c", "rust"):
        flags = ["--backend", backend, "--cdylib"] if backend in ("aarch64", "c") else ["--backend", backend]
        cmd = [compiler, "build", module, *flags, "--cache", cache]

        def build():
            return Path(subprocess.check_output(cmd, cwd=root, text=True, timeout=180).strip())

        path = build()
        assert path.is_absolute() and path.parent.parent == root / cache, path
        assert path.name == ("library.so" if "--cdylib" in flags else "program")
        assert stat.S_IMODE(path.parent.stat().st_mode) == 0o700
        artifact(path)
        before = path.stat()
        assert build() == path and path.stat().st_mtime_ns == before.st_mtime_ns
        digest = path.with_name(path.name + ".sha256")
        for damaged, mode in ((digest, 0o664), (path, 0o755)):
            damaged.chmod(mode)
            assert build() == path
            artifact(path)
        if path.name == "program":
            subprocess.run([path], input=b"", check=True, timeout=10)
        print(f"{compiler} {backend} reused an immutable entry and repaired both permission changes", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--oracle", type=Path, required=True)
    parser.add_argument("--aot", type=Path, required=True)
    args = parser.parse_args()
    compilers = args.oracle.resolve(), args.aot.resolve()
    with tempfile.TemporaryDirectory() as work:
        root = Path(work).resolve()
        inputs(compilers, root)
        wat = root / "program.wat"
        wat.write_text('(module (memory 1 1) (func (export "_start")))')
        module = wat.with_suffix(".wasm")
        subprocess.run(["wat2wasm", wat, "-o", module], check=True)
        for i, compiler in enumerate(compilers):
            folder = root / str(i)
            folder.mkdir()
            alias = folder / "module link.wasm"
            alias.symlink_to(module)
            outputs(compiler, folder, alias)
        writable = root / "writable"
        writable.mkdir()
        writable.chmod(0o777)
        alias = root / "linked"
        alias.symlink_to(root / "0")
        for directory, reason in ((writable, "group/world-writable"), (alias, "symlink")):
            rejection(compilers, ["build", module, "--backend", "x64", "--cache", directory], 1, reason)


if __name__ == "__main__":
    main()
