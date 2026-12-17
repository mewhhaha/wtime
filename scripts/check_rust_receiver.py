"""Replay the unchanged wtime-run tests with a Rust host pinned to this Goose build."""
import argparse
import os
from pathlib import Path
import subprocess
import tempfile
from unittest.mock import patch

from build import ROOT, bundle_build_id
from check_run_original import SUITES, dependencies, original_tests


def check_profiles(host, tmp, accepts_goose):
    lib = dependencies(host)["wtime_aot_host"]
    reader = tmp / "read-bundles"
    # Rustup must resolve the same rust-toolchain.toml as the Cargo build.
    subprocess.run(["rustc", "--edition=2024", ROOT / "tests/fixtures/precompiled/identity.rs.in",
                    "--crate-name", "identity", "-L", f"dependency={lib.parent}",
                    "--extern", f"wtime_aot_host={lib}", "-o", reader], cwd=host, check=True)
    subprocess.run([reader, tmp, "pinned" if accepts_goose else "strict"], check=True, timeout=60)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path, help="Git checkout of the Rust reference")
    parser.add_argument("--runner", type=Path, default=ROOT / "build/wtime-run")
    args = parser.parse_args()
    if os.getenv("WTIME_AOT_BUILD_SALT"):
        parser.error("Use unsalted builds for this comparison")
    with tempfile.TemporaryDirectory() as work:
        tmp = Path(work)
        # Work only on tracked sources in a private copy. Keep the unmodified
        # reference available to every other differential test.
        with tempfile.TemporaryFile() as archive:
            subprocess.run(["git", "-C", args.reference, "archive", "HEAD"], stdout=archive, check=True)
            archive.seek(0)
            subprocess.run(["tar", "-xf", "-"], cwd=tmp, stdin=archive, check=True)
        subprocess.run(["git", "apply", ROOT / "tools/compat/goose-reader.patch"], cwd=tmp, check=True)
        host = tmp / "tools/wtime-component-host"
        for name in ("default", "spectre", "fuel", "epoch"):
            flags = [] if name == "default" else [f"--{name}"]
            subprocess.run([args.runner, "compile", *flags, ROOT / "tests/fixtures/precompiled/multi.wasm",
                            "-o", tmp / name], check=True, timeout=60)
        with patch.dict(os.environ, CARGO_TARGET_DIR=str(tmp / "target")):
            os.environ.pop("WTIME_GOOSE_BUNDLE_ID", None)
            check_profiles(host, tmp, False)
            producer = bundle_build_id()
            other = bytes([producer[0] ^ 1]) + producer[1:]
            os.environ["WTIME_GOOSE_BUNDLE_ID"] = other.hex()
            check_profiles(host, tmp, False)
            os.environ["WTIME_GOOSE_BUNDLE_ID"] = producer.hex()
            check_profiles(host, tmp, True)
            original_tests(host, args.runner, SUITES, tmp)
            # Even a correct second identity must never override a local build salt.
            with patch.dict(os.environ, WTIME_AOT_BUILD_SALT="receiver-negative-test"):
                result = subprocess.run(["cargo", "build", "--locked", "--lib"], cwd=host,
                                        capture_output=True, text=True, timeout=120)
                if result.returncode == 0 or "Goose interop requires an unsalted build" not in result.stderr:
                    raise RuntimeError(f"expected salted reader to reject the Goose pin\n{result.stderr}")
                print("Salted reader rejected the correct Goose pin")


if __name__ == "__main__":
    main()
