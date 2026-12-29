"""Exercise the issue #25 runner with two small hosts and synthetic inputs."""
import hashlib
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[3]


def checksum(data):
    return hashlib.sha256(data).hexdigest()


class WorkloadTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        scripts = self.root / "scripts"
        scripts.mkdir()
        for name in ("benchmark_common.py", "check_goose_workloads.py"):
            shutil.copyfile(ROOT / "scripts" / name, scripts / name)
        fixture = Path("tests/fixtures/goose-workloads.json")
        frozen = json.loads((ROOT / fixture).read_text())
        for name in frozen["modules"]:
            (self.root / (name + ".wasm")).write_bytes(name.encode())
            frozen["modules"][name] = checksum(name.encode())
        for name in frozen["stdout"]:
            frozen["stdout"][name] = checksum(name.encode())
        (self.root / fixture).parent.mkdir(parents=True)
        (self.root / fixture).write_text(json.dumps(frozen))
        for name in ("candidate", "reference"):
            self.host(name, """
if [ "$#" = 1 ]; then
    cat "$1"
else
    cp "$(basename "$3" .goose).wasm" "${10}"
fi
""")

    def host(self, name, body):
        path = self.root / name
        path.write_text(f"#!/bin/sh\nset -eu\necho {name} >> calls\n" + body)
        path.chmod(0o700)

    def invoke(self, *args, check=True):
        return subprocess.run([sys.executable, "-B", "scripts/check_goose_workloads.py", ".",
                               "--modules", ".", "--host", "candidate", "--report", "report.json",
                               *args], cwd=self.root, capture_output=True, text=True, check=check)

    def test_paired_suite(self):
        self.invoke("--before", "reference", "--before-revision", "old", "--revision", "new",
                    "--warmups", "1", "--rounds", "2")
        report = json.loads((self.root / "report.json").read_text())
        self.assertEqual(report["order"], ["before-first", "host-first"])
        self.assertEqual((report["before_revision"], report["revision"]), ("old", "new"))
        self.assertNotEqual(report["host"], report["before"])
        self.assertEqual(len(report["workloads"]), 18)
        calls = (self.root / "calls").read_text().splitlines()
        self.assertEqual(calls, ["candidate", "reference", "reference", "candidate",
                                 "candidate", "reference"] * 18)
        for case in report["workloads"].values():
            current, before = case["samples"], case["before_samples"]
            self.assertEqual((len(current), len(before)), (2, 2))
            self.assertEqual(case["wall_ratios"],
                             [a["wall_ms"] / b["wall_ms"] for a, b in zip(current, before)])
            self.assertTrue(all("cpu_ms" in row for row in current + before))

    def test_single_host(self):
        self.invoke("--only", "errors", "--rounds", "1")
        report = json.loads((self.root / "report.json").read_text())
        self.assertNotIn("before", report)
        self.assertEqual(list(report["workloads"]), ["errors"])
        self.assertEqual(len(report["workloads"]["errors"]["samples"]), 1)

    def test_reject_bad_reference_warmup(self):
        self.host("reference", "echo wrong")
        run = self.invoke("--before", "reference", "--warmups", "1", "--only", "errors", check=False)
        self.assertNotEqual(run.returncode, 0)
        self.assertIn("warmup 1", run.stderr)
        self.assertIn("expected", run.stderr)
        self.assertFalse((self.root / "report.json").exists())

    def test_candidate_cannot_reuse_reference_output(self):
        self.host("candidate", "exit 0")
        run = self.invoke("--before", "reference", "--only", "compile64-vm", check=False)
        self.assertNotEqual(run.returncode, 0)
        self.assertIn("round 1", run.stderr)
        self.assertIn("output.wasm", run.stderr)
        self.assertFalse((self.root / "report.json").exists())
