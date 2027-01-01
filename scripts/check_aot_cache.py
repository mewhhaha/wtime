"""Replay cache recovery tests through each compiler's Linux CLI."""
import argparse
import os
import random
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
    for backend in ("x64", "aarch64", "c"):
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


def descriptor_inputs(compilers, root, module):
    # Scriptw writes to a memfd and passes the descriptor at EOF. Both
    # a direct compilation and a cache replay must leave its offset intact.
    with os.fdopen(os.memfd_create("scriptw.wasm"), "wb", buffering=0) as stream:
        fd = stream.fileno()
        data = module.read_bytes()
        stream.write(data)
        name = f"/proc/self/fd/{fd}"
        for i, compiler in enumerate(compilers):
            direct = root / f"native-{i}"
            cached = [compiler, "build", name, "--backend", "x64", "--cache", root / f"cache-{i}"]
            for cmd in ([compiler, name, "--backend", "x64", "-o", direct], cached, cached):
                result = subprocess.run(cmd, check=True, capture_output=True, timeout=30, pass_fds=(fd,))
                exe = Path(os.fsdecode(result.stdout.strip())) if cmd is cached else direct
                assert not result.stderr and exe.read_bytes()[:4] == b"\x7fELF", result
                subprocess.run([exe], check=True, timeout=5)
                assert stream.tell() == len(data)
        stream.truncate((64 << 20) + 1)
        for compiler in compilers:
            result = subprocess.run([compiler, name, "--backend", "x64", "-o", root / "oversized"],
                                    capture_output=True, timeout=10, pass_fds=(fd,))
            assert result.returncode == 4 and b"maximum module limit" in result.stderr, result
        assert not (root / "oversized").exists()
    print("Both compilers passed direct, cached, replayed and oversized Scriptw descriptor inputs")


def outputs(compiler, root, module):
    cache = Path("nested") / "cache with spaces"
    for backend in ("x64", "aarch64", "c"):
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
        if backend in ("x64", "aarch64"):
            # The packaged compiler delegates deadlines to its supervisor.
            # Both routes must reuse the same verified immutable files.
            timed = [*cmd, "--time-limit", "60"]
            hit = subprocess.check_output(timed, cwd=root, text=True, timeout=70)
            assert Path(hit.strip()) == path and path.stat().st_mtime_ns == before.st_mtime_ns
            path.parent.chmod(0o777)
            try:
                refused = subprocess.run(cmd, cwd=root, text=True, capture_output=True, timeout=30)
                assert refused.returncode == 1 and not refused.stdout, refused
                assert refused.stderr == (
                    f"wtime-aot build: {path.parent}: refusing pre-existing "
                    "group/world-writable cache directory (mode 777)\n"
                ), refused
                assert stat.S_IMODE(path.parent.stat().st_mode) == 0o777
                assert path.stat().st_mtime_ns == before.st_mtime_ns
            finally:
                path.parent.chmod(0o700)
            # Repair same-mode content damage before trusting another hit.
            path.chmod(0o755)
            path.write_bytes(b"damaged")
            path.chmod(0o555)
            assert build() == path
            artifact(path)
        digest = path.with_name(path.name + ".sha256")
        for damaged, mode in ((digest, 0o664), (path, 0o755)):
            damaged.chmod(mode)
            assert build() == path
            artifact(path)
        if path.name == "program":
            subprocess.run([path], input=b"", check=True, timeout=10)
        print(f"{compiler} {backend} reused an immutable entry and repaired both permission changes", flush=True)


def large_entry(compiler, root):
    """Entries of a few MB are checked on several threads, in leaves of 256 KiB. Find damage in any of them."""
    size = (9 << 18) + 4321
    data = random.Random(1).randbytes(size)
    wat = root / "large.wat"
    text = "".join(f"\\{byte:02x}" for byte in data)
    wat.write_text(f'(module (memory 64) (data (i32.const 0) "{text}") (func (export "_start")))')
    module = wat.with_suffix(".wasm")
    subprocess.run(["wat2wasm", wat, "-o", module], check=True)
    cmd = [compiler, "build", module, "--backend", "x64", "--cdylib", "--cache", root / "large cache"]
    cpus = sorted(os.sched_getaffinity(0))

    def build(only=None):
        pin = (lambda: os.sched_setaffinity(0, {only})) if only is not None else None
        return Path(subprocess.check_output(cmd, text=True, timeout=60, preexec_fn=pin).strip())

    path = build()
    good = path.read_bytes()
    assert len(good) > size
    for only in (None, cpus[0]):
        before = path.stat()
        assert build(only) == path and path.stat().st_mtime_ns == before.st_mtime_ns
        for at in (0, 1 << 18, len(good) // 2, len(good) - 1):
            bad = bytearray(good)
            bad[at] ^= 1
            damage(path, bad)
            assert build(only) == path and path.read_bytes() == good, at
        for bad in (good[:-1], good + b"\0", good[:1 << 18], good[:5 << 18], b""):
            damage(path, bad)
            assert build(only) == path and path.read_bytes() == good, len(bad)
        digest = path.with_name(path.name + ".sha256")
        text = digest.read_bytes()
        damage(digest, text[:20] + (b"0" if text[20:21] != b"0" else b"1") + text[21:], 0o444)
        assert build(only) == path and digest.read_bytes() == text
    print(f"{compiler} found damage in every part of a {len(good)} byte entry", flush=True)


def damage(path, data, mode=0o555):
    path.chmod(0o755)
    path.write_bytes(data)
    path.chmod(mode)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bootstrap", type=Path, required=True)
    parser.add_argument("--aot", type=Path, required=True)
    args = parser.parse_args()
    compilers = args.bootstrap.resolve(), args.aot.resolve()
    with tempfile.TemporaryDirectory() as work:
        root = Path(work).resolve()
        inputs(compilers, root)
        wat = root / "program.wat"
        wat.write_text('(module (memory 1 1) (func (export "_start")))')
        module = wat.with_suffix(".wasm")
        subprocess.run(["wat2wasm", wat, "-o", module], check=True)
        descriptor_inputs(compilers, root, module)
        for i, compiler in enumerate(compilers):
            folder = root / str(i)
            folder.mkdir()
            alias = folder / "module link.wasm"
            alias.symlink_to(module)
            outputs(compiler, folder, alias)
        large_entry(compilers[1], root)
        writable = root / "writable"
        writable.mkdir()
        writable.chmod(0o777)
        alias = root / "linked"
        alias.symlink_to(root / "0")
        for directory, reason in ((writable, "group/world-writable"), (alias, "symlink")):
            rejection(compilers, ["build", module, "--backend", "x64", "--cache", directory], 1, reason)


if __name__ == "__main__":
    main()
