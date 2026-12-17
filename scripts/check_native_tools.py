"""Check native probe, encoder and WAST reports against frozen fixtures."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time

from check_cli import cli_command
from check_reports import SUITES, frozen_reports

ROOT = Path(__file__).resolve().parents[1]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("build", type=Path)
    parser.add_argument("--wine", action="store_true")
    parser.add_argument("--locked", action="store_true", help="also compare the pinned suites in .cache")
    parser.add_argument("--jobs", type=int, default=1, help="parallel report comparisons")
    args = parser.parse_args()
    suffix = ".exe" if os.name == "nt" or args.wine else ""
    host = args.build.resolve()
    probes = json.loads((ROOT / "tests/fixtures/cli/probes.json").read_bytes())

    def run(tool, *argv):
        cmd = cli_command(host / f"wtime-{tool}{suffix}", argv, args.wine)
        result = subprocess.run(cmd, cwd=ROOT, capture_output=True, timeout=600)
        return result.returncode, result.stdout, result.stderr

    with tempfile.TemporaryDirectory(dir=ROOT) as folder:
        tmp = Path(folder)
        module = tmp / "próba 🪿.wasm"
        for name in ("add", "trap", "import"):
            module.write_bytes(b"old" * 100)
            status = run("conformance", "encode", f"tests/fixtures/cli/{name}.wat", "-o", module)
            assert status == (0, b"", b""), status
            digest, expected = probes[name]
            assert hashlib.sha256(module.read_bytes()).hexdigest() == digest, name
            code, out, err = run("probe", "all-phase3-core", module, "run")
            assert [code, out.decode(), err.decode()] == expected, name
        memory = Path("examples/memory64-table64.wasm")
        for profile in ("mvp", "stable-core", "all-phase3-core"):
            code, out, err = run("probe", profile, memory, "memory_roundtrip")
            assert [code, out.decode(), err.decode()] == probes[profile], profile
        print("Matched 3 encodings and 6 probe results", flush=True)

        module.write_bytes(b"\0asm\x0d\0\x01\0")
        wit = tmp / "example.wit"
        wit.write_bytes(b"package example:hello; world demo {}")
        for source, expected in ((memory, b"valid core module"), (module, b"valid component"), (wit, b"valid wit")):
            status = run("component", "check", source)
            assert status == (0, expected + b"\n", b""), status
        module.write_bytes(b"bad")
        assert run("component", "check", module)[0] == 2

        digest = hashlib.sha256((host / f"wtime-conformance{suffix}").read_bytes()).hexdigest()

        def locked(case):
            suite, profile, expected = case
            report = tmp / f"result {suite}" / "nested" / "report.json"
            start = time.monotonic()
            status = run("conformance", "run", "--profile", profile, "--suite", suite, "--report", report)
            assert status[0] == 0 and report.is_file(), (suite, status)
            print(f"{suite} took {time.monotonic() - start:.1f}s", flush=True)
            data = json.loads(report.read_bytes())
            assert data["binary_sha256"] == digest and data["implementation_sources"], suite
            assert data["selected"] == data["executed"] == expected, data
            assert not (data["failed"] or data["skipped"] or data["unsupported"] or data["errors"]), data
            print(f"{suite} matched {expected} assertions", flush=True)

        (ROOT / ".cache").mkdir(exist_ok=True)
        with ThreadPoolExecutor(max_workers=args.jobs) as pool:
            # Keep long suites running while other workers handle small inputs.
            suites = SUITES if args.locked else SUITES[:1]
            pending = [pool.submit(locked, case) for case in sorted(suites, key=lambda case: -case[2])]
            frozen_reports(lambda *argv: run("conformance", *argv), digest, wine=args.wine)
            for result in pending:
                result.result()


if __name__ == "__main__":
    main()
