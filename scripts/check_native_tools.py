"""Compare the native probe, encoder and WAST reports with Rust."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile

from check_cli import cli_command
from check_reports import IDENTITY, SUITES, original_scripts

ROOT = Path(__file__).resolve().parents[1]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("oracle", type=Path)
    parser.add_argument("build", type=Path)
    parser.add_argument("--wine", action="store_true")
    parser.add_argument("--locked", action="store_true", help="also compare the pinned suites in .cache")
    args = parser.parse_args()
    suffix = ".exe" if os.name == "nt" or args.wine else ""
    hosts = [args.oracle.resolve(), args.build.resolve()]

    def run(host, tool, *argv):
        cmd = cli_command(host / f"wtime-{tool}{suffix}", argv, args.wine)
        result = subprocess.run(cmd, cwd=ROOT, capture_output=True, timeout=600)
        return result.returncode, result.stdout, result.stderr

    with tempfile.TemporaryDirectory(dir=ROOT) as folder:
        tmp = Path(folder)
        module = tmp / "próba 🪿.wasm"
        for name in ("add", "trap", "import"):
            outputs = []
            for host in hosts:
                module.write_bytes(b"old" * 100)
                status = run(host, "conformance", "encode", f"tests/fixtures/cli/{name}.wat", "-o", module)
                assert status == (0, b"", b""), status
                outputs.append(module.read_bytes())
            assert outputs[0] == outputs[1] and outputs[0].startswith(b"\0asm"), name
            first, second = [run(host, "probe", "all-phase3-core", module, "run") for host in hosts]
            assert first == second and not first[0], (name, first, second)
        memory = Path("examples/memory64-table64.wasm")
        for profile in ("mvp", "stable-core", "all-phase3-core"):
            first, second = [run(host, "probe", profile, memory, "memory_roundtrip") for host in hosts]
            assert first == second and not first[0], (profile, first, second)
        print("Matched 3 encodings and 6 probe results", flush=True)

        # The inspector is a Goose-only command. Cover core, component,
        # WIT, and invalid input separately from the Rust comparisons.
        module.write_bytes(b"\0asm\x0d\0\x01\0")
        wit = tmp / "example.wit"
        wit.write_bytes(b"package example:hello; world demo {}")
        for source, expected in ((memory, b"valid core module"), (module, b"valid component"), (wit, b"valid wit")):
            status = run(hosts[1], "component", "check", source)
            assert status == (0, expected + b"\n", b""), status
        module.write_bytes(b"bad")
        assert run(hosts[1], "component", "check", module)[0] == 2

        hashes = [hashlib.sha256((host / f"wtime-conformance{suffix}").read_bytes()).hexdigest() for host in hosts]
        def compare_report(index, name, profile, suite):
            report = tmp / f"result {index}" / "nested" / "report.json"
            results = []
            for host, digest in zip(hosts, hashes):
                # Require directory creation and the requested path on both hosts.
                status = run(host, "conformance", "run", "--profile", profile,
                             "--suite", suite, "--report", report)
                assert report.is_file(), (name, status)
                data = json.loads(report.read_bytes())
                assert data["binary_sha256"] == digest, (name, host, digest, data["binary_sha256"])
                if host == hosts[1]:
                    assert data["implementation_sources"], "missing or stale build manifest"
                results.append((status, {k: v for k, v in data.items() if k not in IDENTITY}))
                report.unlink()
                report.parent.rmdir()
                report.parent.parent.rmdir()
            assert results[0] == results[1], (name, results)
            return data

        script = tmp / "original.wast"
        for index, (name, profile, text) in enumerate(original_scripts(args.reference), 1):
            script.write_bytes(text.encode())
            compare_report(index, name, profile, script)
        print(f"Matched {index} original WAST reports and checked 4 Goose component inputs", flush=True)
        # Rust invokes fetch_corpus.py even for local fixtures. On POSIX the
        # .cache component of .cache/../tests must exist before walking "..".
        (ROOT / ".cache").mkdir(exist_ok=True)
        for suite, profile, expected in SUITES if args.locked else SUITES[:1]:
            data = compare_report(suite, suite, profile, suite)
            assert data["selected"] == data["executed"] == expected, data
            assert not (data["failed"] or data["skipped"] or data["unsupported"] or data["errors"]), data
            print(f"{suite} matched {expected} assertions", flush=True)


if __name__ == "__main__":
    main()
