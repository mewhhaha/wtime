"""Run Scriptw with native program and runtime modules built by the Goose Store compiler."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile

import build
from check_scriptw import check_elf, command
from test import build_test


FIXTURES = build.ROOT / "tests/fixtures/scriptw"


def build_adapter(checkout, revision, work, target):
    # Keep the user's Scriptw working tree and installed runner untouched.
    src = work / "scriptw"
    src.mkdir()
    with tempfile.TemporaryFile() as archive:
        subprocess.run(["git", "-C", checkout, "archive", revision], stdout=archive, check=True)
        archive.seek(0)
        subprocess.run(["tar", "-xf", "-"], cwd=src, stdin=archive, check=True)
    patch = (FIXTURES / "compiler.patch.in").read_text()
    patch = patch.replace("@PRODUCER_ID@", build.bundle_build_id().hex())
    subprocess.run(["git", "apply", "-"], cwd=src, input=patch.encode(), check=True)
    subprocess.run(["python3", "-B", "scripts/limited_verification.py", "--", "cargo", "build",
                    "--locked", "--release", "-p", "scriptw-cli", "--bin", "scriptw",
                    "--target-dir", target], cwd=src, check=True)
    return target / "release/scriptw"


def compare(reference, adapter, compiler, source, directory):
    directory.mkdir()
    argv = ["--jobs", "1", "run", source]
    original = command([reference, *argv])
    if original.stderr or b"backend_used: WasmAot" not in original.stdout:
        raise AssertionError(original)
    if source == FIXTURES / "linked.js":
        assert original.stdout.splitlines()[0] == b"92|1267650600228229401496703205418|1,234,567"
    env = dict(os.environ, WTIME_TEST_WORK=str(directory), WTIME_TEST_RUN=str(compiler))
    actual = subprocess.run([adapter, *argv], env=env, capture_output=True, timeout=180)
    if actual.returncode or actual.stdout != original.stdout:
        raise AssertionError((original, actual))
    messages = []
    for name in ("runtime", "program"):
        image = directory / f"{name}.cwasm"
        check_elf(image, 3)
        messages.append(f"Loaded Goose {name} ({image.stat().st_size} bytes)".encode())
    if actual.stderr.splitlines() != messages:
        raise AssertionError(actual)
    print(f"PASS {source} with Goose runtime and program images")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("checkout", type=Path, help="Local Git checkout of Scriptw")
    parser.add_argument("--scriptw", required=True, type=Path, help="Trusted stock Scriptw release executable")
    parser.add_argument("--goosew")
    parser.add_argument("--wtime-aot")
    parser.add_argument("--extra", type=Path, action="append", default=[], help="Additional trusted deterministic JS input")
    args = parser.parse_args()
    identity = json.loads(command([args.scriptw, "compiler-identity"]).stdout)
    revision = identity["source_revision"]["commit"]
    print(f"Testing Scriptw {revision}", flush=True)
    with tempfile.TemporaryDirectory() as work:
        tmp = Path(work).resolve()
        compiler = build_test(tmp, "store_compile", build.find_goosew(args.goosew),
                              build.find_prev_wtime_aot(args.wtime_aot))
        adapter = build_adapter(args.checkout, revision, tmp, tmp / "target")
        for i, source in enumerate([FIXTURES / "linked.js", *args.extra]):
            compare(args.scriptw, adapter, compiler, source.resolve(), tmp / f"case-{i}")


if __name__ == "__main__":
    main()
