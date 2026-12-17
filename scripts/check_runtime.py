"""Replay frozen inputs with the Goose interpreter and native host test programs."""
import argparse
import base64
import gzip
import hashlib
import json
from pathlib import Path
import subprocess
import tempfile

import build
from test import ROOT, build_linux_test, build_test

FIXTURES = ROOT / "tests/fixtures/runtime"
SUITES = {
    "execution": "calls core_api instructions lowered numeric_cases plans registry rollback workloads",
    "memory": "backtraces continuations gc interactions memory parallel runtime_limits shared_workers",
    "tiers": "bindings compact compact_memory control_maps counters cursors register tiers",
}
NATIVE = {
    "parallel": {"parallel": True},
    "module_workers": {"memory_views": True, "parallel": True},
    "memory_api": {"memory_views": True},
    "interactions": {"memory_views": True},
    "shared_workers": {"memory_views": True},
}


def load(name):
    return json.loads(gzip.decompress((FIXTURES / f"{name}.json.gz").read_bytes()))


def unpack(root, files):
    for name, encoded in files.items():
        dest = (root / name).resolve()
        if not dest.is_relative_to(root):
            raise ValueError(name)
        dest.parent.mkdir(parents=True, exist_ok=True)
        dest.write_bytes(base64.b64decode(encoded, validate=True))


def replay(root, suite, goosew, compiler):
    programs = {}
    unpack(root, load("modules"))
    for name in SUITES[suite].split():
        work = root / name
        work.mkdir()
        data = load(name)
        unpack(work, data["files"])

        def resolve(arg):
            if arg.split("/")[0] in ("modules", "examples"):
                return root / arg
            if arg.split("/")[0] == "inputs":
                return work / arg
            return arg

        for index, (program, argv, stdout, stderr) in enumerate(data["cases"]):
            if program not in programs:
                if program in NATIVE:
                    exe = build_linux_test(root, program, goosew, compiler, **NATIVE[program])
                else:
                    exe = build_test(root, program, goosew, compiler)
                programs[program] = exe
            cmd = [programs[program], "--allow-files", root, "--allow-files", FIXTURES.parent, "--", *map(resolve, argv)]
            result = subprocess.run(cmd, capture_output=True, timeout=120)
            if result.returncode:
                raise RuntimeError((name, index, result.returncode, result.stdout[-500:], result.stderr[-500:]))
            for expected, stream in ((stdout, result.stdout), (stderr, result.stderr)):
                if expected is not None and hashlib.sha256(stream).hexdigest() != expected:
                    raise AssertionError((name, index, expected, stream[:500]))
        print(f"{name} passed {len(data['cases'])} runs", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("suite", choices=SUITES)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as td:
        replay(Path(td).resolve(), args.suite, build.find_goosew(None), build.find_prev_wtime_aot(None))


if __name__ == "__main__":
    main()
