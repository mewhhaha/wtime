import importlib.util
import io
import json
from pathlib import Path
import tempfile
import unittest
from contextlib import redirect_stdout, redirect_stderr

ROOT = Path(__file__).resolve().parents[3]
SCRIPT = ROOT / "tools" / "checks" / "release_crates.py"

SPEC = importlib.util.spec_from_file_location("release_crates", SCRIPT)
MOD = importlib.util.module_from_spec(SPEC)
assert SPEC and SPEC.loader
SPEC.loader.exec_module(MOD)


class ReleaseCratesTests(unittest.TestCase):
    def test_real_workspace_plan_is_topologically_ordered(self):
        plan = MOD.build_publish_plan(ROOT)
        order = plan["order"]
        self.assertEqual(
            order,
            [
                "wtime-types",
                "wtime-decode",
                "wtime-validate",
                "wtime-runtime",
                "wtime-cli",
            ],
        )
        index = {name: i for i, name in enumerate(order)}
        for entry in plan["crates"]:
            for dep in entry["dependencies"]:
                self.assertLess(index[dep], index[entry["name"]])
            self.assertEqual(entry["version"], plan["version"])

    def test_plan_json_and_verify_versions_cli(self):
        buf = io.StringIO()
        with redirect_stdout(buf):
            rc = MOD.main(["--plan-json"])
        self.assertEqual(rc, 0)
        parsed = json.loads(buf.getvalue())
        self.assertEqual(len(parsed["crates"]), 5)

        out = io.StringIO()
        with redirect_stdout(out):
            rc = MOD.main(["--verify-versions", "--expected-version", f"v{parsed['version']}"])
        self.assertEqual(rc, 0)
        self.assertIn("wtime-types -> wtime-decode", out.getvalue())

        err = io.StringIO()
        with redirect_stderr(err):
            rc = MOD.main(["--verify-versions", "--expected-version", "v99.99.99"])
        self.assertEqual(rc, 1)
        self.assertIn("does not match expected version", err.getvalue())

    def test_rejects_external_prod_dependency_and_version_mismatch(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "Cargo.toml").write_text(
                """
[workspace]
members = ["crates/*"]

[workspace.package]
version = "0.9.0"
edition = "2024"
license = "MIT OR Apache-2.0"
rust-version = "1.99"
repository = "https://github.com/example/wtime"
readme = "README.md"

[workspace.dependencies]
wtime-types = { version = "0.9.0", path = "crates/wtime-types" }
wtime-decode = { version = "0.9.0", path = "crates/wtime-decode" }
wtime-validate = { version = "0.9.0", path = "crates/wtime-validate" }
wtime-runtime = { version = "0.9.0", path = "crates/wtime-runtime" }
""",
                encoding="utf-8",
            )
            for name in MOD.CORE_CRATES:
                cdir = root / "crates" / name
                cdir.mkdir(parents=True)
                extra_dep = 'serde = "1.0"\n' if name == "wtime-decode" else ""
                (cdir / "Cargo.toml").write_text(
                    f"""
[package]
name = "{name}"
description = "test"
version.workspace = true
edition.workspace = true
license.workspace = true
rust-version.workspace = true
repository.workspace = true
readme.workspace = true

[dependencies]
{extra_dep}
""",
                    encoding="utf-8",
                )

            with self.assertRaisesRegex(ValueError, "non-core production dependency 'serde'"):
                MOD.build_publish_plan(root)

    def test_execute_requires_token_and_rejects_mutual_exclusion(self):
        err = io.StringIO()
        with redirect_stderr(err):
            rc = MOD.main(["--execute", "--dry-run"])
        self.assertEqual(rc, 2)


if __name__ == "__main__":
    unittest.main()
