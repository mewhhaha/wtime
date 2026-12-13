"""Compare Preview 3 commands from Rust component-host v0.15.0."""
import argparse
from pathlib import Path
import subprocess

ROOT = Path(__file__).resolve().parent.parent
GUESTS = ROOT / "tests/fixtures/wasi"
NO_RUN = (1, b"", b"wtime-run: WASI Preview 3 execution failed: Link: component does not export 'wasi:cli/run@0.3.0::run'\n")
CASES = {
    "hello": (0, b"hello-from-wasi-p3-cli\n", b""),
    "cli": (42, b"", b""),
    "semver": (0, b"", b""),
    "start": NO_RUN,
    "random": NO_RUN,
    "entropy": NO_RUN,
    "clocks": NO_RUN,
    "timers": NO_RUN,
    "files": NO_RUN,
    "readonly": NO_RUN,
    "writers": NO_RUN,
    "sockets": NO_RUN,
    "socket-api": NO_RUN,
}


def check(runner: Path, oracle: Path | None = None) -> None:
    for name, expected in CASES.items():
        path = GUESTS / f"p3-{name}.wasm"
        for tool in (oracle, runner):
            if tool is None:
                continue
            p = subprocess.run([tool, path], input=b"", capture_output=True, timeout=15)
            actual = p.returncode, p.stdout, p.stderr
            if actual != expected:
                raise AssertionError(f"{tool} {path.name} expected {expected!r}, got {actual!r}")
    print(f"{len(CASES)} Preview 3 CLI results matched, including {sum(v == NO_RUN for v in CASES.values())} libraries without run exports")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--runner", type=Path, default=ROOT / "build/wtime-run")
    parser.add_argument("--oracle", type=Path)
    args = parser.parse_args()
    check(args.runner, args.oracle)
