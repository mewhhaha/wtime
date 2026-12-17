import importlib.util
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

SCRIPT = Path(__file__).parents[1] / "homebrew_formula.py"
spec = importlib.util.spec_from_file_location("homebrew_formula", SCRIPT)
hb = importlib.util.module_from_spec(spec)
spec.loader.exec_module(hb)


def make_full_checksums(tag: str = "v0.7.0") -> tuple[str, dict[str, str]]:
    """Build a complete 25-entry release SHA256SUMS.txt matching `.github/workflows/release.yml`."""
    entries: dict[str, str] = {}
    lines: list[str] = []
    counter = 1
    for target in (
        "x86_64-apple-darwin",
        "aarch64-apple-darwin",
        "aarch64-unknown-linux-gnu",
        "x86_64-unknown-linux-gnu",
        "x86_64-pc-windows-msvc",
    ):
        ext = "zip" if "windows" in target else "tar.gz"
        for binary in ("wtime-cli", "wtime-aot", "wtime-run", "wtime-bindgen", "wtime-c-api"):
            filename = f"{binary}-{tag}-{target}.{ext}"
            digest = f"{counter:064x}"
            counter += 1
            entries[filename] = digest
            lines.append(f"{digest}  {filename}")
    return "\n".join(sorted(lines, key=lambda l: l.split()[1])) + "\n", entries


class HomebrewFormulaTests(unittest.TestCase):
    def test_generates_valid_formula_for_all_binaries_and_unix_targets(self):
        checksums, entries = make_full_checksums("v0.7.0")
        formula = hb.generate_formula("v0.7.0", checksums)

        self.assertIn("class Wtime < Formula", formula)
        self.assertIn('version "0.7.0"', formula)
        self.assertIn('license any_of: ["MIT", "Apache-2.0"]', formula)
        self.assertNotIn('license "MIT OR Apache-2.0"', formula)
        self.assertIn(
            'assert_match "wtime-cli", shell_output("#{bin}/wtime-cli --help")',
            formula,
        )
        self.assertNotIn('assert_match "Usage"', formula)
        self.assertIn("on_macos do", formula)
        self.assertIn("on_linux do", formula)
        self.assertIn('bin.install "wtime-cli"', formula)
        for extra in ("wtime-aot", "wtime-run", "wtime-bindgen"):
            self.assertIn(f'resource "{extra}" do', formula)
            self.assertIn(f'bin.install "{extra}"', formula)

        for target in (
            "x86_64-apple-darwin",
            "aarch64-apple-darwin",
            "aarch64-unknown-linux-gnu",
            "x86_64-unknown-linux-gnu",
        ):
            for binary in ("wtime-cli", "wtime-aot", "wtime-run", "wtime-bindgen"):
                fname = f"{binary}-v0.7.0-{target}.tar.gz"
                expected_url = (
                    f"https://github.com/mewhhaha/wtime/releases/download/v0.7.0/{fname}"
                )
                self.assertIn(f'url "{expected_url}"', formula)
                self.assertIn(f'sha256 "{entries[fname]}"', formula)

        # Windows zip entries are ignored cleanly and not emitted in Homebrew formula.
        self.assertNotIn("x86_64-pc-windows-msvc", formula)

    def test_version_normalizes_with_or_without_leading_v(self):
        checksums, _ = make_full_checksums("v0.7.0")
        self.assertEqual(
            hb.generate_formula("0.7.0", checksums),
            hb.generate_formula("v0.7.0", checksums),
        )

    def test_rejects_missing_checksums_malformed_hashes_and_invalid_versions(self):
        checksums, _ = make_full_checksums("v0.7.0")
        # Remove one required Linux tarball
        truncated = "\n".join(
            line
            for line in checksums.splitlines()
            if "wtime-run-v0.7.0-x86_64-unknown-linux-gnu.tar.gz" not in line
        )
        with self.assertRaisesRegex(ValueError, "missing required checksum entries"):
            hb.generate_formula("0.7.0", truncated)

        with self.assertRaisesRegex(ValueError, "invalid SHA-256 digest"):
            hb.generate_formula("0.7.0", "not-a-sha  wtime-cli-v0.7.0-aarch64-apple-darwin.tar.gz\n")

        dup_conflict = (
            f"{'a' * 64}  wtime-cli-v0.7.0-aarch64-apple-darwin.tar.gz\n"
            f"{'b' * 64}  wtime-cli-v0.7.0-aarch64-apple-darwin.tar.gz\n"
        )
        with self.assertRaisesRegex(ValueError, "conflicting duplicate digest"):
            hb.generate_formula("0.7.0", dup_conflict)

        with self.assertRaisesRegex(ValueError, "invalid release version"):
            hb.generate_formula("not-a-semver", checksums)

    def test_cli_writes_output_file_and_handles_errors(self):
        checksums, _ = make_full_checksums("v0.7.0")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            sums_path = root / "SHA256SUMS.txt"
            out_path = root / "Formula" / "wtime.rb"
            sums_path.write_text(checksums, encoding="utf-8")

            proc = subprocess.run(
                [
                    sys.executable,
                    "-B",
                    str(SCRIPT),
                    "--version",
                    "0.7.0",
                    "--checksums",
                    str(sums_path),
                    "--output",
                    str(out_path),
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertTrue(out_path.is_file())
            rendered = out_path.read_text(encoding="utf-8")
            self.assertIn("class Wtime < Formula", rendered)
            self.assertIn('version "0.7.0"', rendered)

            # Missing file exits non-zero cleanly
            bad = subprocess.run(
                [
                    sys.executable,
                    "-B",
                    str(SCRIPT),
                    "--version",
                    "0.7.0",
                    "--checksums",
                    str(root / "missing.txt"),
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(bad.returncode, 0)
            self.assertIn("error:", bad.stderr)


if __name__ == "__main__":
    unittest.main()
