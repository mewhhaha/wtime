#!/usr/bin/env python3
"""Build all Goose wtime binaries using goosew and the previous wtime-aot compiler."""

from __future__ import annotations

import argparse
from concurrent.futures import Future, ThreadPoolExecutor
from functools import cache
import hashlib
import json
import os
import platform
import shutil
import stat
import subprocess
import sys
import tempfile
import threading
import time
from collections.abc import Callable
from contextlib import contextmanager
from pathlib import Path, PureWindowsPath

ROOT = Path(__file__).resolve().parent.parent

WASM_MEM64_FLAGS = ["--target", "wasm-direct", "--wasm-memory64", "--wasm-fixed-regions"]
WASM_OPT_FLAGS = ["--wasm-outline", "--reachable-program", "--jobs", "2"]
WASM_BIG_FLAGS = ["--wasm-outline", "--reachable-program", "--jobs", "3"]

# Reuse embedded support modules during this invocation. Only one
# compiler may produce a given variant, even on a concurrent cache miss.
_SUPPORT_LOCK = threading.Lock()
_SUPPORT_CACHE: dict[tuple, bytes] = {}


# The AOT compiler holds the guest and two independently decoded support
# modules. goosew partitions address space among allocation regions. The
# instruction array for the HTTP integration guest exceeds its 16 GiB build's
# partition. Reserve 64 GiB virtually for the public and private AOT compilers,
# which is also the most that a standalone ARM64 program can have. The compiler
# in the Linux x64 package reserves 1 TiB, for modules with larger functions and
# with up to 40 million instructions.
AOT_PAGES = "1048576"
AOT_HOST_PAGES = "16777216"

TARGETS = [
    ("wtime-cli", "src/wtime_cli.goose"),
    ("wtime-aot", "src/wtime_aot.goose"),
    ("wtime-wasi", "src/wtime_wasi.goose"),
    ("wtime-wasi-run", "src/wtime_wasi_run.goose"),
    ("wtime-goose", "src/wtime_goose.goose"),
    ("wtime-conformance", "src/wtime_conformance.goose"),
    ("wtime-probe", "src/wtime_probe.goose"),
    ("wtime-component", "src/wtime_component.goose"),
    ("wtime-run", "src/wtime_run.goose"),
    ("wtime-bindgen", "src/wtime_bindgen.goose"),
    ("wtime-c-api", "src/wtime_c_api.goose"),
]


def find_goosew(explicit: str | None) -> str:
    candidates = []
    if explicit:
        candidates.append(explicit)
    if os.environ.get("GOOSEW"):
        candidates.append(os.environ["GOOSEW"])
    found = shutil.which("goosew")
    if found:
        candidates.append(found)
    home = Path.home()
    candidates.extend(
        [
            str(home / ".local/bin/goosew"),
            str(home / ".local/lib/goose-to-wasm/goosew"),
            str(ROOT.parent / "goose-to-wasm/build/bin/goosew"),
        ]
    )
    for c in candidates:
        p = Path(c)
        if p.is_file() and os.access(p, os.X_OK):
            return str(p)
    raise SystemExit(
        "error: goosew not found. Install goosew or pass --goosew / set GOOSEW."
    )


def find_prev_wtime_aot(explicit: str | None) -> str:
    candidates = []
    if explicit:
        candidates.append(explicit)
    if os.environ.get("WTIME_AOT_BIN"):
        candidates.append(os.environ["WTIME_AOT_BIN"])
    found = shutil.which("wtime-aot")
    if found:
        candidates.append(found)
    home = Path.home()
    candidates.extend(
        [
            str(home / ".local/lib/goose-to-wasm/wtime-aot"),
            str(home / ".local/bin/wtime-aot"),
            str(home / ".local/lib/pen-runtime/wtime-aot"),
        ]
    )
    for c in candidates:
        p = Path(c)
        if p.is_file() and os.access(p, os.X_OK):
            return str(p)
    raise SystemExit(
        "error: previous wtime-aot binary not found. Pass --wtime-aot or set WTIME_AOT_BIN."
    )


def run(cmd: list[str], cwd: Path = ROOT) -> None:
    proc = subprocess.run(cmd, cwd=cwd, text=True, capture_output=True)
    if proc.returncode != 0:
        sys.stderr.write(f"command failed ({proc.returncode}): {' '.join(cmd)}\n")
        if proc.stdout:
            sys.stderr.write(proc.stdout)
        if proc.stderr:
            sys.stderr.write(proc.stderr)
        raise SystemExit(proc.returncode)


def write_launcher(launcher: Path, elf_name: str) -> None:
    # The installed launcher can still be running a previous build.
    # Publish a complete executable with one same-filesystem rename.
    with tempfile.TemporaryDirectory(dir=launcher.parent) as directory:
        staged = Path(directory) / launcher.name
        if elf_name == "wtime-aot.elf":
            shutil.copyfile(ROOT / "scripts/wtime-aot.sh", staged)
        else:
            signals = "trap '' PIPE\n" if elf_name.startswith("wtime-cli.") else ""
            staged.write_text(
                f"#!/bin/sh\n{signals}"
                'case "$0" in */*) DIR=${0%/*} ;; *) DIR=. ;; esac\n'
                f'exec "$DIR/{elf_name}" --allow-files / --allow-env \'*\' -- "$@"\n',
                encoding="utf-8",
            )
        staged.chmod(staged.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
        staged.replace(launcher)


def display_path(path: Path) -> Path:
    return path.relative_to(ROOT) if path.is_relative_to(ROOT) else path


@cache
def tool_digest(command: str) -> str:
    """Hash the executable subprocess will run, including bare names on PATH."""
    path = shutil.which(command)
    if path is None:
        raise SystemExit(f"error: executable not found: {command}")
    return digest(Path(path))


def digest(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


@cache
def src_tree_digest(root: Path) -> bytes:
    """Hash all Goose source files once per process/root for CACHE_BUILD_ID."""
    h = hashlib.sha256()
    for path in sorted((root / "src").rglob("*.goose")):
        h.update(path.relative_to(root).as_posix().encode())
        h.update(bytes.fromhex(digest(path)))
    return h.digest()


def write_conformance_manifest(elf: Path) -> None:
    """Capture source identity at build time, including uncommitted builds."""
    revision = "uncommitted"
    if shutil.which("git"):
        head = subprocess.run(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True, capture_output=True)
        if head.returncode == 0:
            revision = head.stdout.strip()
            if subprocess.check_output(["git", "status", "--porcelain"], cwd=ROOT):
                revision += "-dirty"
    sources = {
        str(path.relative_to(ROOT)): digest(path)
        for folder in ("decode", "runtime", "types", "validate")
        for path in sorted((ROOT / "src" / folder).rglob("*.goose"))
    }
    manifest = {"engine_revision": revision, "implementation_sources": sources, "binary_sha256": digest(elf)}
    elf.with_suffix(elf.suffix + ".json").write_text(json.dumps(manifest, separators=(",", ":")))


def compile_native(compiler: str | Callable[[], str], compiler_hash: str, wasm: Path, backend: str, elf: Path,
                   *options: str) -> bool:
    """Reuse an intact ELF only if its compiler, input and backend still match."""
    stamp = elf.with_suffix(".elf.sha256")
    key = " ".join((backend, *options, compiler_hash, digest(wasm)))
    if elf.is_file() and stamp.is_file() and stamp.read_bytes() == f"{key} {digest(elf)}".encode():
        return False

    if callable(compiler):
        compiler = compiler()
    run([compiler, str(wasm), "--backend", backend, *options, "-o", str(elf)])
    stamp.write_text(f"{key} {digest(elf)}", encoding="ascii")
    return True


def bundle_build_id() -> bytes:
    """Identify the compiler and component runtime independently of the executable."""
    return _bundle_build_id(ROOT, os.getenv("WTIME_AOT_BUILD_SALT", ""))


@cache
def _bundle_build_id(root: Path, salt_env: str) -> bytes:
    h = hashlib.sha256()

    def field(name: str, data: bytes) -> None:
        for item in (name.encode(), data):
            h.update(len(item).to_bytes(8, "little"))
            h.update(item)

    field("wtime-goose-x64-store-v5", b"")
    field("WTIME_AOT_BUILD_SALT", os.fsencode(salt_env))
    # Hosts built from the same implementation must interoperate regardless
    # of entrypoint, optimization level, checkout path or local cache salt.
    for directory in ("aot", "component", "decode", "runtime", "types", "validate", "wasi"):
        for path in sorted((root / "src" / directory).rglob("*.goose")):
            field(path.relative_to(root).as_posix(), path.read_bytes())
    return h.digest()


def build_conformance(goosew: str, src: str, flags: list[str], coverage: bool, counters: bool, windows: bool = False) -> None:
    # Isolate build options so independent runners can share a checkout.
    with tempfile.TemporaryDirectory(prefix="wtime-conformance-") as tmp:
        stage = Path(tmp)
        for directory in (ROOT / "src").iterdir():
            if directory.is_dir():
                (stage / directory.name).symlink_to(directory, target_is_directory=True)
        entry = stage / Path(src).name
        shutil.copyfile(ROOT / src, entry)
        (stage / "conformance_options.goose").write_text(
            "namespace wconf;\n"
            f"let COLLECT_OPCODES = {str(coverage).lower()};\n"
            f"let COLLECT_COUNTS = {str(counters).lower()};\n"
            f"let WINDOWS_PATHS = {str(windows).lower()};\n"
        )
        run([goosew, str(entry), *flags])


@contextmanager
def source_stage(flags: list[str], prefix: str):
    """Keep staged source paths stable for goosew's content-addressed cache."""
    if "--cache-dir" in flags:
        root = Path(flags[flags.index("--cache-dir") + 1])
        stage = root.resolve() / prefix
        try:
            stage.mkdir(mode=0o700)
        except (FileExistsError, FileNotFoundError):
            # Leave concurrent or interrupted builds untouched.
            pass
        else:
            try:
                yield stage
            finally:
                shutil.rmtree(stage)
            return
    with tempfile.TemporaryDirectory(prefix=prefix) as tmp:
        yield Path(tmp)


def build_goose(goosew: str, src: str, flags: list[str], *, backend: str = "x64", runner: bool = False, system_tls: bool = False, parallel: bool = False, tool_os: str = "") -> None:
    if src in ("src/wtime_run.goose", "src/wtime_c_api.goose"):
        build_host(goosew, flags, Path(src).name, linux=False)
        return
    embedding = src in ("src/c_api_link.goose", "src/c_api_arm_link.goose")
    if not embedding and src not in ("src/wtime_aot.goose", "src/tool_link.goose"):
        run([goosew, src, *flags])
        return
    workers = parallel or (src == "src/wtime_aot.goose" and tool_os != "")
    # Stage the entrypoint next to its embedded support module. Keep generated
    # files out of src/ and allow concurrent builds with separate output dirs.
    stage_key = f"wtime-support-{Path(src).stem}-{backend}-{int(runner)}-{int(system_tls)}-{int(parallel)}-{tool_os}"
    with source_stage(flags, stage_key) as stage:
        for directory in (ROOT / "src").iterdir():
            if tool_os and src == "src/wtime_aot.goose" and directory.name == "wasi":
                (stage / "wasi").mkdir()
                for name, selected in tool_io(directory, tool_os == "windows").items():
                    (stage / "wasi" / name).symlink_to(selected)
            elif parallel and src == "src/wtime_aot.goose" and directory.name == "wasi":
                (stage / "wasi").mkdir()
                for source in directory.glob("*.goose"):
                    selected = directory / "linux/aot_files.goose" if source.name == "tool_files.goose" else source
                    (stage / "wasi" / source.name).symlink_to(selected)
            elif workers and directory.name == "types":
                (stage / directory.name).mkdir()
                for source in directory.glob("*.goose"):
                    selected = directory / "linux" / source.name
                    (stage / directory.name / source.name).symlink_to(selected if selected.exists() else source)
            elif directory.is_dir():
                (stage / directory.name).symlink_to(directory, target_is_directory=True)
        entry = stage / Path(src).name
        shutil.copyfile(ROOT / src, entry)
        desktop = src == "src/tool_link.goose" or (embedding and tool_os)
        if embedding and not desktop:
            shutil.copyfile(ROOT / "src/aot/embedding_linux.goose", stage / "tool_platform.goose")
        if desktop:
            shutil.copyfile(ROOT / "src/aot" / f"{tool_os}.goose", stage / "tool_platform.goose")
            backend = "a64" if tool_os == "macos_arm" else "x64"
            shutil.copyfile(ROOT / "src/aot" / f"tool_{backend}.goose", stage / "tool_backend.goose")
        # Key the cache by the exact source list. Only trusted hosts get
        # the Store imports, and only the TLS runner gets the TLS imports.
        process = ["process", "linux_grants", "tool_path" if desktop else "linux_path"]
        if runner or embedding or src == "src/tool_link.goose":
            process.extend(["cli_input", "store_core", *(["tool_store"] if desktop else ["runner", "lanes"])])
            if src == "src/tool_link.goose":
                process.extend(["tool_threads", "threads_windows" if tool_os == "windows" else "threads_darwin", "lanes"])
            if runner and system_tls:
                process.append("tls")
        elif not desktop:
            process.append("snapshot")
        supports = {"numbers": ["numbers"], "process": process}
        if src == "src/wtime_aot.goose":
            supports["process_macos"] = ["process", "darwin_grants", "linux_path"]
        for support, parts in supports.items():
            wasm_out = stage / f"{support}.wasm"
            key = (ROOT, goosew, *parts)
            with _SUPPORT_LOCK:
                if key in _SUPPORT_CACHE:
                    wasm_out.write_bytes(_SUPPORT_CACHE[key])
                    continue
                source = wasm_out.with_suffix(".goose")
                source.write_bytes(b"".join((ROOT / "src/aot/support" / f"{part}.goose").read_bytes()
                                            for part in parts))
                run([goosew, str(source), "--library", *WASM_MEM64_FLAGS,
                     "--wasm-max-pages", "32", "--wasm-outline", "-O2", "-o", str(wasm_out)])
                _SUPPORT_CACHE[key] = wasm_out.read_bytes()
        if src == "src/wtime_aot.goose":
            driver = "desktop_driver" if tool_os else "launcher_driver"
            shutil.copyfile(ROOT / "src/aot" / f"{driver}.goose", stage / "build_driver.goose")
            if not tool_os:
                with (stage / "build_driver.goose").open("a") as out:
                    out.write(f'\nlet DEFAULT_BACKEND = "{backend}";\n')
            if tool_os:
                family = "windows" if tool_os == "windows" else "darwin"
                # Import the same process module as the HTTP workers. Copying
                # its definitions under a second path duplicates the namespace.
                (stage / "tool_process.goose").write_text(
                    f"namespace wproc;\nimport aot.{family}_process;\n"
                    f"let ARM64 = {str(tool_os == 'macos_arm').lower()};\n"
                )
            # Never relink code emitted by a different compiler build.
            identity = hashlib.sha256(bundle_build_id())
            identity.update(tool_digest(goosew).encode())
            identity.update(tool_os.encode())
            for template in sorted((ROOT / "src/aot/templates").glob("*.in")):
                identity.update(template.name.encode() + b"\0")
                identity.update(hashlib.sha256(template.read_bytes()).digest())
            for file in (entry, *(stage / f"{support}.wasm" for support in supports)):
                identity.update(hashlib.sha256(file.read_bytes()).digest())
            identity.update(tool_os.encode())
            (stage / "aot.id").write_bytes(identity.digest())
        run([goosew, str(entry), *flags])


def build_linux_host(goosew: str, flags: list[str], entrypoint: str = "wtime_run.goose",
                     *, memory_views: bool = False, parallel: bool = False, system_tls: bool = False) -> None:
    """Select the Linux I/O imports supported by the bootstrapped Goose x64 compiler."""
    build_host(goosew, flags, entrypoint, linux=True, memory_views=memory_views, parallel=parallel, system_tls=system_tls)


def tool_io(directory: Path, windows: bool, apple_arm: bool = False) -> dict[str, Path]:
    family = "windows" if windows else "darwin"
    sources = {f"{kind}_platform.goose": directory / family / f"{kind}_platform.goose"
               for kind in ("file", "network")}
    sources["http_platform.goose"] = directory / family / "http_platform.goose"
    sources["channel.goose"] = directory / "tool/channel.goose"
    for source in directory.glob("*.goose"):
        sources[source.name] = next(
            path for path in (directory / family / source.name, directory / "tool" / source.name, source)
            if path.is_file()
        )
    if apple_arm:
        for name in ("command_compile.goose", "runner_compile.goose"):
            sources[name] = directory / "arm64" / name
        sources["store_target.goose"] = directory / "darwin_arm64/store_target.goose"
    return sources


def build_host(goosew: str, flags: list[str], entrypoint: str, *, linux: bool, arm_store: bool = False, tool: bool = False,
               windows: bool = False, apple_arm: bool = False, memory_views: bool = False, parallel: bool = False, system_tls: bool = False) -> None:
    stage_key = f"wtime-stdio-{Path(entrypoint).stem}-{int(linux)}-{int(arm_store)}-{int(tool)}-{int(windows)}-{int(apple_arm)}-{int(memory_views)}-{int(parallel)}-{int(system_tls)}"
    with source_stage(flags, stage_key) as stage:
        # Only hosts that dispatch map workers from main may start them.
        for directory in (ROOT / "src").iterdir():
            if ((memory_views and directory.name == "runtime") or (parallel and directory.name == "types")
                    or (linux and directory.name == "goose_host" and entrypoint == "wtime_goose.goose")):
                (stage / directory.name).mkdir()
                for source in directory.glob("*.goose"):
                    selected = directory / "linux" / source.name
                    (stage / directory.name / source.name).symlink_to(selected if selected.exists() else source)
            elif directory.is_dir() and directory.name != "wasi":
                (stage / directory.name).symlink_to(directory, target_is_directory=True)
        (stage / "wasi").mkdir()
        desktop = tool_io(ROOT / "src/wasi", windows, apple_arm) if tool else {}
        if tool:
            for name in ("file_platform.goose", "network_platform.goose", "http_platform.goose", "channel.goose"):
                (stage / "wasi" / name).symlink_to(desktop[name])
        if system_tls:
            platform_dir = "tool" if tool else "linux"
            (stage / "wasi/tls_platform.goose").symlink_to(ROOT / "src/wasi" / platform_dir / "tls_platform.goose")
        for source in (ROOT / "src/wasi").glob("*.goose"):
            selected = source.parent / "linux" / source.name if linux else desktop.get(source.name, source)
            if arm_store:
                variant = "linux" if source.name in {"command_platform.goose", "native.goose", "serve_command.goose", "cli_io.goose"} else "arm64"
                selected = source.parent / variant / source.name
            if source.name == "tls.goose":
                selected = source.parent / "linux" / source.name if system_tls else source
            dest = stage / "wasi" / source.name
            if source.name == "build_id.goose":
                identity = "".join(f"\\x{b:02x}" for b in bundle_build_id())
                salted = "true" if os.getenv("WTIME_AOT_BUILD_SALT") else "false"
                # Bind disk entries to the actual compiler sources, host and
                # build configuration. Exclude ephemeral output and cache paths.
                salt = hashlib.sha256()
                salt.update(tool_digest(goosew).encode())
                salt.update(entrypoint.encode())
                if system_tls:
                    salt.update(b"host-tls")
                    salt.update(bytes.fromhex(digest(ROOT / "src/tls/roots.pem")))
                if memory_views:
                    salt.update(b"memory-views")
                if parallel:
                    salt.update(b"ordered-map")
                for flag in flags:
                    if flag.startswith("-O") or flag in ("--wasm-outline", "--reachable-program"):
                        salt.update(flag.encode())
                salt.update(src_tree_digest(ROOT))
                dest.write_text(f'namespace wwasi;\nlet BUNDLE_BUILD_ID: const u8[:] = "{identity}";\n'
                                f'let SALTED_BUILD: bool = {salted};\n'
                                f'let CACHE_BUILD_ID: const u8[:] = "{salt.hexdigest()}";\n')
            else:
                dest.symlink_to(selected if selected.exists() else source)
        entry = stage / Path(entrypoint).name
        source = ROOT / "src" / entrypoint
        if (linux and not system_tls and entry.name in (
                "test_preview3_network.goose", "test_preview2_http.goose",
                "test_preview2_concurrent.goose", "test_aggregate.goose",
            )):
            # Resolve the Store directly to keep deep Linux test imports
            # within goosew's default data stack.
            entry.write_text("import runtime.store;\n" + source.read_text())
        elif windows and (entry.name == "wtime_run.goose" or entry.name.startswith("test_")):
            # Discover the Windows process imports before traversing the
            # Store. The deeper path overflows goosew v2026.6-2's native
            # stack on the networking tests and slows the server build.
            # In the Windows TLS runner, loading TLS after the Store
            # overflows goosew v2026.6-7's 2 GiB data stack.
            imports = "import wasi.http_platform;\n"
            if system_tls and entry.name == "wtime_run.goose":
                imports = "import wasi.tls;\n" + imports
            elif entry.name in ("wtime_run.goose", "test_preview2_network.goose", "test_preview3_network.goose"):
                # Load the serialized format before the Windows process
                # imports. With goosew v2026.6-7 the reverse order makes
                # the non-TLS runner slow and overflows both network test stacks.
                imports = "import aot.serialized;\n" + imports
            entry.write_text(imports + source.read_text())
        else:
            shutil.copyfile(source, entry)
        run([goosew, str(entry), *flags])


def linux_linker(goosew: str, prev_aot: str, compiler_hash: str, cache_dir: Path,
                 opt: str, stage: Path, *, system_tls: bool = False) -> tuple[Callable[[], str], str]:
    # Only trusted programs use this linker. Share it within this build
    # and keep the TLS imports in a separate, host-only variant.
    linker = stage / ("tls" if system_tls else "plain") / "wtime-aot"
    wasm = linker.with_suffix(".wasm")
    linker.parent.mkdir(exist_ok=True)
    build_goose(goosew, "src/wtime_aot.goose", [
        *WASM_MEM64_FLAGS, "--wasm-max-pages", AOT_PAGES,
        "--cache-dir", str(cache_dir), *WASM_OPT_FLAGS, opt, "-o", str(wasm),
    ], runner=True, system_tls=system_tls)

    link_lock = threading.Lock()

    # Hash the actual linker module even on a hit. Only materialize its
    # private bootstrap executable when a host image needs rebuilding.
    def executable() -> str:
        with link_lock:
            if not linker.exists():
                run([prev_aot, str(wasm), "--backend", "x64", "-o", str(linker.with_suffix(".elf"))])
                linker.with_suffix(".elf").chmod(0o700)
                write_launcher(linker, "wtime-aot.elf")
        return str(linker)

    return executable, compiler_hash + digest(wasm) + digest(ROOT / "scripts/wtime-aot.sh")


def link_linux_host(goosew: str, prev_aot: str, compiler_hash: str, cache_dir: Path,
                    opt: str, host_wasm: Path, elf_path: Path, backend: str = "x64", *, system_tls: bool = False) -> bool:
    with tempfile.TemporaryDirectory(prefix="wtime-link-") as tmp:
        compiler = linux_linker(goosew, prev_aot, compiler_hash, cache_dir, opt, Path(tmp), system_tls=system_tls)
        options = ["--guard-pages"] if backend == "x64" else []
        return compile_native(*compiler, host_wasm, backend, elf_path, *options)


def package_c_library(stage: Path, output: Path, tool_os: str, arm: bool) -> None:
    """Assemble the private linker's relocation records and archive its PIC code."""
    apple = tool_os.startswith("macos")
    cpu = "aarch64" if arm else "x86_64"
    target = "apple-macos12" if apple else "pc-windows-msvc" if tool_os else "linux-gnu"
    obj = "wtime.obj" if tool_os == "windows" else "wtime.o"
    if not tool_os and not arm:
        run(["as", "--64", "-o", obj, "library.s"], cwd=stage)
    else:
        run(["llvm-mc", f"--triple={cpu}-{target}", "-filetype=obj", "library.s", "-o", obj], cwd=stage)
    if tool_os == "windows":
        # Explicit import libraries let lld cross-link without a Windows SDK.
        # Both the import set and the exports come from the trusted linker.
        exports = []
        imports: dict[str, set[str]] = {}
        for line in (stage / "library.s").read_text().splitlines():
            if line.startswith(".globl "):
                exports.append(line.split()[1])
            elif line.startswith("# import "):
                _, _, dll, name = line.split()
                imports.setdefault(dll, set()).add(name)
        (stage / "wtime.def").write_text("EXPORTS\n" + "\n".join(exports) + "\n")
        libs = []
        for dll, names in sorted(imports.items()):
            definition = f"{dll}.def"
            (stage / definition).write_text(f"LIBRARY {dll}.dll\nEXPORTS\n" + "\n".join(sorted(names)) + "\n")
            libs.append(f"{dll}.lib")
            run(["llvm-dlltool", "-m", "i386:x86-64", "-d", definition, "-l", libs[-1]], cwd=stage)
        run(["lld-link", "/dll", "/noentry", "/out:wtime_c_api.dll", "/implib:wtime_c_api.dll.lib",
             "/def:wtime.def", obj, *libs], cwd=stage)
        run(["lld-link", "/lib", "/out:wtime_c_api.lib", obj], cwd=stage)
        for name in ("wtime_c_api.dll", "wtime_c_api.dll.lib", "wtime_c_api.lib"):
            shutil.copyfile(stage / name, output / name)
    elif apple:
        # link_macos.py completes the archive and signed dylib on the target.
        shutil.copyfile(stage / obj, output / "libwtime_c_api.macos.o")
    else:
        # A host-only GNU ar may omit the symbol index for foreign ELF.
        run(["llvm-ar" if arm else "ar", "rcs", "libwtime_c_api.a", obj], cwd=stage)
        shutil.copyfile(stage / "libwtime_c_api.a", output / "libwtime_c_api.a")


def build_c_linker(goosew: str, prev_aot: str, opt: str, cache_dir: Path, stage: Path,
                   *, arm: bool = False, tool_os: str = "") -> Path:
    linker = stage / f"c-api-linker-{'arm' if arm else 'x64'}-{tool_os or 'linux'}"
    wasm = linker.with_suffix(".wasm")
    link_source = "src/c_api_arm_link.goose" if arm else "src/c_api_link.goose"
    build_goose(goosew, link_source, [
        *WASM_MEM64_FLAGS, "--wasm-max-pages", AOT_PAGES,
        "--cache-dir", str(cache_dir), *WASM_OPT_FLAGS, opt, "-o", str(wasm),
    ], tool_os=tool_os)
    run([prev_aot, str(wasm), "--backend", "x64", "-o", str(linker)])
    linker.chmod(0o700)
    return linker


def build_c_library(goosew: str, prev_aot: str, opt: str, cache_dir: Path, dest: Path,
                    *, entrypoint: str = "c_api_linux.goose",
                    arm_store: bool = False, tool_os: str = "", static: bool = False,
                    get_linker: Callable[[], Path] | None = None) -> None:
    # Keep both the native-pointer imports and the tool that links them
    # private. The shipped wtime-aot has no resolver for these imports.
    # Give the library enough virtual space for a 256 MiB native
    # component frame arena. goosew partitions memory among region owners.
    def flags(pages: int, output: Path) -> list[str]:
        jflags = WASM_BIG_FLAGS if entrypoint == "c_api_linux.goose" else WASM_OPT_FLAGS
        return [*WASM_MEM64_FLAGS, "--wasm-max-pages", str(pages),
                "--cache-dir", str(cache_dir), *jflags, opt, "-o", str(output)]

    with tempfile.TemporaryDirectory(prefix="wtime-embedding-") as tmp:
        stage = Path(tmp)
        library = stage / "library.wasm"
        # Match the ARM64 private host's 64 GiB memory64 ceiling. The
        # x64 host has room for a 256 GiB reservation.
        arm = arm_store or tool_os == "macos_arm"
        pages = 1048576 if arm else 4194304
        build_host(goosew, flags(pages, library), entrypoint, linux=not (arm_store or tool_os),
                   arm_store=arm_store, tool=bool(tool_os), windows=tool_os == "windows",
                   apple_arm=tool_os == "macos_arm")
        if get_linker is not None:
            linker = get_linker()
        else:
            linker = build_c_linker(goosew, prev_aot, opt, cache_dir, stage, arm=arm, tool_os=tool_os)
        archive_path = dest.parent / "libwtime_c_api.a"
        stamp = dest.with_suffix(dest.suffix + ".sha256")
        key = f"{entrypoint} {tool_os} {int(arm)} {int(static)} {digest(linker)} {digest(library)}"
        if (not tool_os and dest.is_file() and stamp.is_file()
                and (not static or archive_path.is_file())):
            expected = f"{key} {digest(dest)}" + (f" {digest(archive_path)}" if static else "")
            if stamp.read_bytes() == expected.encode():
                return
        image = stage / "library.so"
        assembly = stage / "library.s"
        extra = [str(assembly)] if static or tool_os else []
        mode = ["--tier"] if entrypoint == "tier_compiler.goose" else extra
        run([str(linker), "--allow-files", "/", "--", str(library), str(image), *mode])
        if extra:
            package_c_library(stage, dest.parent, tool_os, arm)
        if not tool_os:
            shutil.copyfile(image, dest)
            dest.chmod(0o644)
            rec = f"{key} {digest(dest)}" + (f" {digest(archive_path)}" if static and archive_path.is_file() else "")
            stamp.write_text(rec, encoding="ascii")


def main() -> int:
    with tempfile.TemporaryDirectory(prefix="wtime-link-") as stage:
        return build_all(Path(stage))


def build_all(stage: Path) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("-j", "--jobs", type=int, default=0,
                        help="Maximum concurrent build tasks (default: automatic)")
    parser.add_argument("--goosew", help="Path to goosew compiler binary")
    parser.add_argument(
        "--wtime-aot", help="Path to previous wtime-aot bootstrap compiler binary"
    )
    parser.add_argument(
        "--backend",
        default="x64",
        choices=["x64", "aarch64"],
        help="Native AOT backend for previous wtime-aot (default: x64)",
    )
    parser.add_argument(
        "--opt", default="-O2", choices=["-O0", "-O1", "-O2"], help="goosew opt level"
    )
    parser.add_argument(
        "--out-dir", default="build", help="Output directory (default: build)"
    )
    parser.add_argument(
        "--check-only",
        action="store_true",
        help="Only run goosew --check on all targets",
    )
    parser.add_argument(
        "--target",
        action="append",
        help="Build specific target name(s) only, including wtime-tier on Linux x64 (repeatable)",
    )
    parser.add_argument(
        "--clean", action="store_true", help="Remove output directory before building"
    )
    cross = parser.add_mutually_exclusive_group()
    cross.add_argument("--macos-objects", action="store_true",
                       help="Cross-compile Mac tool objects for scripts/link_macos.py")
    cross.add_argument("--windows", action="store_true",
                        help="Cross-link the x64 Windows tools on Linux using the previous x64 bootstrap")
    parser.add_argument("--system-tls", action="store_true",
                        help="Use system OpenSSL 3 in the wtime-run host only")
    parser.add_argument("--windows-openssl", type=PureWindowsPath, metavar="BIN",
                        help="Absolute installed OpenSSL 3 directory on the target Windows machine")
    parser.add_argument("--opcode-coverage", action="store_true",
                        help="Include executed opcode keys in wtime-conformance reports")
    parser.add_argument("--performance-counters", action="store_true",
                        help="Include execution and preparation counts in wtime-conformance reports")
    parser.add_argument("--print-bundle-id", action="store_true",
                        help="Print this source tree's Store bundle producer ID and exit")
    args = parser.parse_args()
    from x64_context import check as check_x64_context
    check_x64_context(ROOT / "src/aot")
    if args.print_bundle_id:
        print(bundle_build_id().hex())
        return 0

    tool_os = "windows" if args.windows else "macos" if args.macos_objects else ""
    if args.macos_objects and args.backend == "aarch64":
        tool_os = "macos_arm"
    desktop_tests = {f"wtime-network-{p}": f"src/test_preview{p}_network.goose" for p in (2, 3)}
    desktop_tests["wtime-shutdown"] = "src/test_desktop_shutdown.goose"
    desktop_tests["wtime-reactor"] = "src/test_reactor.goose"
    if args.windows_openssl and not (args.windows and args.system_tls):
        parser.error("--windows-openssl requires --windows --system-tls")
    win_ssl = args.windows_openssl or PureWindowsPath(r"C:\Program Files\OpenSSL-Win64\bin")
    if not win_ssl.is_absolute() or len(win_ssl.drive) != 2 or ".." in win_ssl.parts:
        parser.error("--windows-openssl requires an absolute local directory")
    if tool_os:
        if args.system_tls:
            desktop_tests.update({"wtime-tls-policy": "src/test_tls_policy.goose",
                                  "wtime-tls-p2": "src/test_preview2_http.goose",
                                  "wtime-tls-p3": "src/test_preview3_http.goose"})
        supported = ["wtime-cli", "wtime-component", "wtime-conformance", "wtime-probe", "wtime-wasi",
                     "wtime-bindgen", "wtime-aot", "wtime-run", "wtime-wasi-run", "wtime-c-api"]
        if args.macos_objects:
            supported.append("wtime-goose")
        if args.target and not set(args.target).issubset(set(supported) | desktop_tests.keys()):
            parser.error(f"{tool_os} supports " + ", ".join(supported))
        if (args.windows and args.backend != "x64") or sys.platform != "linux" or platform.machine() != "x86_64":
            parser.error(f"{tool_os} requires the Linux x64 bootstrap")
        args.target = args.target or supported
    out_dir = ROOT / args.out_dir
    if args.clean and out_dir.exists():
        shutil.rmtree(out_dir)

    goosew = find_goosew(args.goosew)
    native_hosts = {"wtime-goose", "wtime-cli", "wtime-aot", "wtime-wasi", "wtime-wasi-run", "wtime-run"}
    linux_x64 = args.backend == "x64" and sys.platform == "linux" and platform.machine() == "x86_64"
    if not linux_x64 or tool_os:
        native_hosts.clear()
    arm_store = not tool_os and args.backend == "aarch64" and sys.platform == "linux" and platform.machine() == "x86_64"
    if arm_store:
        native_hosts.update(("wtime-aot", "wtime-cli", "wtime-wasi", "wtime-wasi-run", "wtime-run"))
    if args.target:
        native_hosts.intersection_update(args.target)
    tls_hosts = {"wtime-run", "wtime-tls-policy", "wtime-tls-p2", "wtime-tls-p3"} if args.system_tls else set()
    tls_entries = {desktop_tests.get(name, "src/wtime_run.goose") for name in tls_hosts}
    if args.system_tls and not tls_hosts.intersection(args.target if tool_os else native_hosts):
        parser.error("--system-tls requires the native wtime-run host")
    tier = linux_x64 and not tool_os and (not args.target or "wtime-tier" in args.target)
    if args.target and "wtime-tier" in args.target and not tier:
        parser.error("wtime-tier requires Linux x86-64")
    selected = TARGETS
    if args.target:
        wanted = set(args.target)
        if linux_x64 and native_hosts - {"wtime-cli", "wtime-aot"}:
            wanted.add("wtime-aot")
        targets = TARGETS + list(desktop_tests.items()) if tool_os else TARGETS
        selected = [t for t in targets if t[0] in wanted]
        if not selected and not tier:
            raise SystemExit(f"error: no matching targets for {args.target}")

    def build_entry(src: str, flags: list[str]) -> None:
        if tool_os and (src in desktop_tests.values() or src in ("src/wtime_cli.goose", "src/wtime_wasi.goose", "src/wtime_bindgen.goose",
                              "src/wtime_run.goose", "src/wtime_wasi_run.goose")):
            build_host(goosew, flags, Path(src).name, linux=False, tool=True,
                       windows=args.windows, apple_arm=tool_os == "macos_arm",
                       system_tls=src in tls_entries)
        elif src == "src/wtime_conformance.goose" and (args.windows or args.opcode_coverage or args.performance_counters):
            build_conformance(goosew, src, flags, args.opcode_coverage, args.performance_counters, args.windows)
        else:
            build_goose(goosew, src, flags, tool_os=tool_os, backend=args.backend)

    t_all = time.monotonic()
    # Normal Wasm compilation already type-checks its input.
    embedding = any(name == "wtime-c-api" for name, _ in selected)
    entries = [(name, src) for name, src in selected if not tool_os or name != "wtime-c-api"]
    release_linker = not tool_os and (linux_x64 or arm_store) and any(name == "wtime-aot" for name, _ in entries)
    if args.jobs < 0:
        parser.error("--jobs must be nonnegative")
    max_workers = args.jobs or min(os.cpu_count() or 4, 16)
    if args.check_only:
        check_jobs: list[Callable[[], None]] = []
        if release_linker:
            check_jobs.append(lambda: run([goosew, "--check", "src/linux_release.goose"]))
        for _, src in entries:
            check_jobs.append(lambda s=src: build_entry(s, ["--check"]))
        if tool_os:
            check_jobs.append(lambda: build_goose(goosew, "src/tool_link.goose", ["--check"], tool_os=tool_os))
        if tier:
            check_jobs.append(lambda: build_linux_host(goosew, ["--check"], "tier_compiler.goose"))
            if not embedding:
                check_jobs.append(lambda: build_goose(goosew, "src/c_api_link.goose", ["--check"]))
        if (tool_os or linux_x64 or arm_store) and embedding:
            check_jobs.append(lambda: build_host(goosew, ["--check"], "c_api_linux.goose", linux=linux_x64 and not tool_os, arm_store=arm_store,
                       tool=bool(tool_os), windows=args.windows, apple_arm=tool_os == "macos_arm"))
            link_arm = arm_store or tool_os == "macos_arm"
            link_src = "src/c_api_arm_link.goose" if link_arm else "src/c_api_link.goose"
            check_jobs.append(lambda ls=link_src: build_goose(goosew, ls, ["--check"], tool_os=tool_os))
        if native_hosts:
            for name, src in selected:
                if name in native_hosts:
                    if name == "wtime-aot":
                        check_jobs.append(lambda s=src: build_goose(goosew, s, ["--check"], parallel=True))
                    elif arm_store:
                        check_jobs.append(lambda n=name, s=src: build_host(goosew, ["--check"], Path(s).name, linux=False, arm_store=True, system_tls=args.system_tls and n == "wtime-run"))
                    else:
                        check_jobs.append(lambda n=name, s=src: build_linux_host(goosew, ["--check"], Path(s).name, memory_views=n in ("wtime-run", "wtime-goose"), parallel=n in ("wtime-cli", "wtime-goose"),
                                 system_tls=args.system_tls and n == "wtime-run"))
            check_jobs.append(lambda: build_goose(goosew, "src/wtime_aot.goose", ["--check"], runner=True, system_tls=args.system_tls))
        with ThreadPoolExecutor(max_workers=max_workers) as pool:
            for fut in [pool.submit(fn) for fn in check_jobs]:
                fut.result()
        print(f"checked {len(selected) + int(tier)} Goose targets cleanly with {goosew}")
        return 0

    prev_aot = find_prev_wtime_aot(args.wtime_aot)
    compiler_hash = tool_digest(prev_aot)
    tool_digest(goosew)
    bundle_build_id()
    src_tree_digest(ROOT)
    out_dir.mkdir(parents=True, exist_ok=True)
    cache_dir = out_dir / "goosew-cache"
    cache_dir.mkdir(exist_ok=True)

    def host_compiler(tls: bool = False) -> tuple[Callable[[], str], str]:
        return linux_linker(goosew, prev_aot, compiler_hash, cache_dir, args.opt, stage, system_tls=tls)

    arm_emb = arm_store or tool_os == "macos_arm"
    needs_c_linker = ((tool_os or linux_x64 or arm_store) and embedding) or tier

    with ThreadPoolExecutor(max_workers=max_workers) as pool:
        # Queue dependencies before their consumers so -j1 also makes progress.
        c_linker_fut = (
            pool.submit(build_c_linker, goosew, prev_aot, args.opt, cache_dir, stage, arm=arm_emb, tool_os=tool_os)
            if needs_c_linker
            else None
        )
        plain_host_fut = (
            pool.submit(host_compiler, False)
            if (native_hosts or arm_store) and not tool_os
            else None
        )
        tls_host_fut = (
            pool.submit(host_compiler, True)
            if args.system_tls and "wtime-run" in native_hosts and not tool_os
            else None
        )

        def build_release_linker() -> None:
            linker = out_dir / "linux-release"
            module = linker.with_suffix(".wasm")
            run([goosew, "src/linux_release.goose", *WASM_MEM64_FLAGS,
                 "--wasm-max-pages", "65536", "--cache-dir", str(cache_dir), *WASM_OPT_FLAGS, args.opt, "-o", str(module)])
            compile_native(prev_aot, compiler_hash, module, "x64", linker)
            linker.chmod(0o700)

        def build_tool_linker() -> Path:
            tl = cache_dir / f"{tool_os}-linker"
            # The linker runs on Linux x64 even for foreign targets. Inlining
            # wtime-run can exhaust the instruction partition of a 64 GiB
            # build. Use the x64 host limit here, leaving target tools alone.
            build_goose(goosew, "src/tool_link.goose", [
                *WASM_MEM64_FLAGS, "--wasm-max-pages", AOT_HOST_PAGES,
                "--cache-dir", str(cache_dir), *WASM_OPT_FLAGS, args.opt, "-o", str(tl.with_suffix(".wasm")),
            ], tool_os=tool_os)
            compile_native(prev_aot, compiler_hash, tl.with_suffix(".wasm"), "x64", tl)
            tl.chmod(0o700)
            return tl

        tool_linker_fut = pool.submit(build_tool_linker) if (tool_os and entries) else None

        def build_bootstrap_part(name: str, src: str) -> tuple[Path, bool]:
            wasm_path = out_dir / (f"{name}.{tool_os}.wasm" if tool_os else f"{name}.wasm")
            build_entry(
                src,
                [
                    *WASM_MEM64_FLAGS,
                    "--wasm-max-pages",
                    # goosew partitions the virtual address space across owners.
                    # Store.locals needs room for one million active Value slots.
                    # The isolated probe runs under a 256 MiB address space cap.
                    "3072" if name == "wtime-probe" else AOT_PAGES if name == "wtime-aot" else "262144",
                    "--cache-dir",
                    str(cache_dir),
                    *(WASM_BIG_FLAGS if name == "wtime-run" else WASM_OPT_FLAGS),
                    args.opt,
                    "-o",
                    str(wasm_path),
                ]
            )
            if tool_os:
                assert tool_linker_fut is not None
                tl = tool_linker_fut.result()
                exe = out_dir / (f"{name}.exe" if args.windows else f"{name}.macos.o")
                env_args = ["--host-env"] if name in ("wtime-goose", "wtime-aot") else []
                if name in tls_hosts:
                    env_args = ["--system-tls", str(win_ssl)] if args.windows else ["--system-tls"]
                    shutil.copyfile(ROOT / "src/tls/LICENSE.roots", out_dir / "LICENSE.roots")
                run([str(tl), "--allow-files", "/", "--", str(wasm_path), str(exe), *env_args])
                if args.windows and name == "wtime-conformance":
                    write_conformance_manifest(exe)
                print(f"built {name} -> {display_path(exe)} ({exe.stat().st_size // 1024} KiB)")
                return exe, True
            elf_path = out_dir / f"{name}.elf"
            rebuilt = False
            # The bootstrap ARM64 compiler cannot resolve all host imports
            # and exceeds its liveness budget on larger entrypoints. Bootstrap
            # the Goose cross-compiler on x64 once for this build instead.
            if not (arm_store and name in native_hosts):
                compiler = plain_host_fut.result() if (arm_store and plain_host_fut is not None) else (prev_aot, compiler_hash)
                rebuilt = compile_native(*compiler, wasm_path, args.backend, elf_path)
                elf_path.chmod(
                    elf_path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH
                )
            if name == "wtime-conformance":
                write_conformance_manifest(elf_path)
            return elf_path, rebuilt

        def build_host_part(name: str, src: str) -> tuple[Path, bool]:
            host_wasm = out_dir / f"{name}.host.wasm"
            if name == "wtime-aot":
                # With all address space usable from the start, the compiler and its
                # workers don't ask for more each time they open a region.
                pages = ["--wasm-initial-pages", AOT_HOST_PAGES] if linux_x64 else []
                build_goose(goosew, src, [*WASM_MEM64_FLAGS,
                            "--wasm-max-pages", AOT_HOST_PAGES if linux_x64 else AOT_PAGES, *pages, "--cache-dir", str(cache_dir),
                            *WASM_OPT_FLAGS, args.opt, "-o", str(host_wasm)], parallel=True)
            else:
                # goosew partitions this sparse address space into fixed regions.
                # Leave room for 10M decoded CLI instructions in one region and
                # for the larger Store images used by the runner.
                # Standalone ARM64 currently reserves at most 64 GiB.
                host_pages = 1048576 if arm_store else {
                    "wtime-run": 8388608, "wtime-wasi-run": 8388608, "wtime-cli": 1048576, "wtime-goose": 1048576,
                }.get(name, 262144)
                build_host(goosew, [*WASM_MEM64_FLAGS,
                                 "--wasm-max-pages", str(host_pages), "--cache-dir", str(cache_dir),
                                 *(WASM_BIG_FLAGS if name == "wtime-run" else WASM_OPT_FLAGS), args.opt, "-o", str(host_wasm)], Path(src).name, linux=linux_x64, arm_store=arm_store,
                                 memory_views=name in ("wtime-run", "wtime-goose") and linux_x64, parallel=linux_x64 and name in ("wtime-cli", "wtime-goose"),
                                 system_tls=args.system_tls and name == "wtime-run")
            elf_path = out_dir / f"{name}.host.elf"
            comp_fut = tls_host_fut if (args.system_tls and name == "wtime-run" and tls_host_fut is not None) else plain_host_fut
            assert comp_fut is not None
            compiler = comp_fut.result()
            options = ["--guard-pages"] if args.backend == "x64" else []
            if linux_x64 and name in ("wtime-aot", "wtime-cli", "wtime-run"):
                # These hosts ship in Linux archives. Their startup guards must
                # work on the baseline CPU regardless of the builder's ISA.
                options.extend(["--target-cpu", "x86-64-v2"])
            rebuilt = compile_native(*compiler, host_wasm, args.backend, elf_path, *options)
            elf_path.chmod(elf_path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
            return elf_path, rebuilt

        c_api_fut = None
        tier_fut = None
        if tool_os and embedding:
            cname = "wtime_c_api.dll" if args.windows else "libwtime_c_api.macos.o"
            c_api_fut = pool.submit(
                build_c_library, goosew, prev_aot, args.opt, cache_dir, out_dir / cname,
                tool_os=tool_os, get_linker=c_linker_fut.result if c_linker_fut else None,
            )
        elif (linux_x64 or arm_store) and embedding:
            so_path = out_dir / "libwtime_c_api.so"
            c_api_fut = pool.submit(
                build_c_library, goosew, prev_aot, args.opt, cache_dir, so_path,
                arm_store=arm_store, static=True, get_linker=c_linker_fut.result if c_linker_fut else None,
            )

        priority = {"wtime-run": 0, "wtime-goose": 1, "wtime-conformance": 2, "wtime-aot": 3,
                    "wtime-wasi-run": 4, "wtime-c-api": 5, "wtime-cli": 6, "wtime-wasi": 7}
        ordered_entries = sorted(entries, key=lambda item: priority.get(item[0], 10))
        boot_futs: dict[str, tuple[float, Future[tuple[Path, bool]]]] = {}
        host_futs: dict[str, Future[tuple[Path, bool]]] = {}
        for name, src in ordered_entries:
            t0 = time.monotonic()
            if not tool_os and name in native_hosts:
                host_futs[name] = pool.submit(build_host_part, name, src)
            boot_futs[name] = (t0, pool.submit(build_bootstrap_part, name, src))

        release_fut = pool.submit(build_release_linker) if release_linker else None

        scalar_fut = None
        if "wtime-c-api" in boot_futs and (linux_x64 or arm_store) and embedding and not tool_os and c_linker_fut is not None:
            capi_boot_fut = boot_futs["wtime-c-api"][1]
            capi_wasm = out_dir / "wtime-c-api.wasm"
            def build_scalar() -> None:
                capi_boot_fut.result()
                linker = c_linker_fut.result()
                compat = out_dir / "libwtime_scalar.so"
                cstamp = compat.with_suffix(compat.suffix + ".sha256")
                ckey = f"scalar {digest(linker)} {digest(capi_wasm)}"
                if compat.is_file() and cstamp.is_file() and cstamp.read_bytes() == f"{ckey} {digest(compat)}".encode():
                    return
                run([str(linker), "--allow-files", "/", "--", str(capi_wasm), str(compat), "--scalar"])
                compat.chmod(0o644)
                cstamp.write_text(f"{ckey} {digest(compat)}", encoding="ascii")
            scalar_fut = pool.submit(build_scalar)

        if tier:
            plugin = out_dir / "libwtime_tier.so"
            tier_fut = pool.submit(
                build_c_library, goosew, prev_aot, args.opt, cache_dir, plugin,
                entrypoint="tier_compiler.goose", get_linker=c_linker_fut.result if c_linker_fut else None,
            )

        for name, src in entries:
            t0, bfut = boot_futs[name]
            elf_path, rebuilt = bfut.result()
            if tool_os:
                continue
            if name in host_futs:
                elf_path, rebuilt = host_futs[name].result()
            if name == "wtime-run" and args.system_tls:
                shutil.copyfile(ROOT / "src/tls/LICENSE.roots", out_dir / "LICENSE.roots")
            if name in ("wtime-cli", "wtime-goose") and linux_x64:
                # Replace a launcher from an older build without a gap.
                cli_out = out_dir / name
                if not cli_out.exists() or cli_out.is_symlink() or not cli_out.samefile(elf_path):
                    with tempfile.TemporaryDirectory(dir=out_dir) as tmp:
                        staged = Path(tmp) / name
                        try:
                            os.link(elf_path, staged)
                        except OSError:
                            shutil.copy(elf_path, staged)
                        staged.replace(cli_out)
            else:
                write_launcher(out_dir / name, "wtime-aot.elf" if name == "wtime-aot" else elf_path.name)
            dt = (time.monotonic() - t0) * 1000.0
            action = "built" if rebuilt else "reused"
            print(f"{action} {name} -> {display_path(elf_path)} ({elf_path.stat().st_size // 1024} KiB, {dt:.0f} ms)")

        if release_fut is not None:
            release_fut.result()
        if c_api_fut is not None:
            c_api_fut.result()
            if tool_os:
                cname = "wtime_c_api.dll" if args.windows else "libwtime_c_api.macos.o"
                print(f"built {display_path(out_dir / cname)} via Goose embedding linker")
            else:
                so_path = out_dir / "libwtime_c_api.so"
                print(f"built {display_path(so_path)} via Goose embedding linker ({so_path.stat().st_size // 1024} KiB)")
        if scalar_fut is not None:
            scalar_fut.result()
            print(f"built {display_path(out_dir / 'libwtime_scalar.so')} for scalar compatibility")
        if tier_fut is not None:
            tier_fut.result()
            print(f"built {display_path(out_dir / 'libwtime_tier.so')} via Goose embedding linker")

    # Non-Linux-x64 / non-arm-store C library fallback
    goose_aot_launcher = out_dir / "wtime-aot"
    capi_wasm = out_dir / "wtime-c-api.wasm"
    needs_library = not args.target or bool({"wtime-aot", "wtime-c-api"}.intersection(args.target))
    if not tool_os and not linux_x64 and not arm_store and needs_library and goose_aot_launcher.is_file() and capi_wasm.is_file():
        so_path = out_dir / "libwtime_c_api.so"
        init = ["--init-export", "_start", "--guard-pages"] if args.backend == "x64" else []
        run([str(goose_aot_launcher), str(capi_wasm), "--backend", args.backend,
             "--cdylib", *init, "-o", str(so_path)])
        print(f"built {display_path(so_path)} via Goose wtime-aot ({so_path.stat().st_size // 1024} KiB)")

    total_s = time.monotonic() - t_all
    print(f"{len(selected) + int(tier)} targets ready via goosew + previous wtime-aot in {total_s:.2f}s")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
