"""Verify the Goose reader against installed, trusted wtime-run producers."""
import argparse
from pathlib import Path
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
# The compile flags select instrumentation. At run time some require a budget.
PROFILES = (
    ([], []),
    (["--spectre"], ["--spectre"]),
    (["--fuel"], ["--fuel", "1000000"]),
    (["--epoch"], ["--epoch-ms", "8000"]),
)


def check(producer, reader, image):
    def execute(flags, expected_error=None):
        result = subprocess.run([reader, "--allow-precompiled", *flags, image],
                                capture_output=True, timeout=15)
        if expected_error is None:
            ok = (result.returncode, result.stdout, result.stderr) == (0, b"hello-cwasm-p2\n", b"")
        else:
            ok = result.returncode == 1 and not result.stdout and expected_error in result.stderr
        if not ok:
            raise RuntimeError((producer, options, flags, expected_error, result))

    for i, (options, run) in enumerate(PROFILES):
        image.unlink(missing_ok=True)
        subprocess.run([producer, "compile", *options, ROOT / "tests/fixtures/precompiled/p2.wasm",
                        "-o", image], check=True, timeout=30)
        for j, (_, flags) in enumerate(PROFILES):
            execute(flags, None if i == j else b"failed to deserialize")
        data = bytearray(image.read_bytes())
        data[20] ^= 1  # First byte of the configuration fingerprint.
        image.write_bytes(data)
        execute(run, b"fingerprint mismatch")
    print(f"{producer} passed four profiles, twelve mismatches and four changed fingerprints")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("producer", type=Path, nargs="+")
    parser.add_argument("--reader", type=Path, default=ROOT / "build/wtime-run")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        for tool in args.producer:
            check(tool.resolve(), args.reader.resolve(), Path(tmp) / "p2.cwasm")
