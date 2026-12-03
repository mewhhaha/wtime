import importlib.util
import json
from pathlib import Path
import random
import sys
import tempfile
import unittest

MODULE = Path(__file__).resolve().parents[1] / "fuzz_tiers.py"
spec = importlib.util.spec_from_file_location("fuzz_tiers", MODULE)
fuzz_tiers = importlib.util.module_from_spec(spec)
spec.loader.exec_module(fuzz_tiers)


class FuzzTiersTests(unittest.TestCase):
    def test_deterministic_seeded_generation_across_all_families(self):
        rng_a = random.Random(400)
        rng_b = random.Random(400)
        for family in fuzz_tiers.FAMILIES:
            mod_a = fuzz_tiers.generate_module(family, rng_a)
            mod_b = fuzz_tiers.generate_module(family, rng_b)
            self.assertEqual(mod_a, mod_b, f"non-deterministic generation for {family}")
            self.assertTrue(mod_a.startswith(b"\x00asm\x01\x00\x00\x00"))
            self.assertIn(b"run", mod_a)

    def test_generated_families_contain_expected_opcode_prefixes(self):
        rng = random.Random(777)
        samples = {
            family: b"".join(fuzz_tiers.generate_module(family, rng) for _ in range(4))
            for family in fuzz_tiers.FAMILIES
        }
        self.assertIn(b"\xfd", samples["simd"])
        self.assertIn(b"\xfc\x0b", samples["multi_memory"])
        self.assertIn(b"\xfb", samples["gc_descriptors"])
        self.assertIn(b"\x4d\x04", samples["gc_descriptors"])
        self.assertIn(b"\x1f", samples["exceptions"])
        self.assertIn(b"\x08", samples["exceptions"])
        self.assertIn(b"\xfe", samples["atomics"])

    def test_mismatch_detection_and_artifact_saving(self):
        fake_runner = [
            sys.executable,
            "-B",
            "-c",
            (
                "import sys, json\n"
                "for idx, _ in enumerate(sys.stdin):\n"
                "  if idx == 1:\n"
                "    print(json.dumps({'status':'mismatch','tiers':['decoded','register','compact'],"
                "'decoded':{'kind':'returned','values':['i64:1']},'mismatches':[{'tier':'register','got':{'kind':'returned','values':['i64:2']}}]}))\n"
                "  else:\n"
                "    print(json.dumps({'status':'ok','tiers':['decoded','register','compact'],"
                "'decoded':{'kind':'returned','values':['i64:1']},'mismatches':[]}))\n"
            ),
        ]
        with tempfile.TemporaryDirectory() as d:
            out_dir = Path(d)
            report = fuzz_tiers.fuzz(
                seed=99,
                rounds=1,
                runner_cmd=fake_runner,
                out_dir=out_dir,
                families=("scalar", "atomics"),
            )
            self.assertEqual(report["cases"], 4)
            self.assertEqual(report["ok"], 3)
            self.assertEqual(report["mismatches"], 1)
            self.assertEqual(report["tiers"], ["decoded", "register", "compact"])
            self.assertEqual(len(report["failures"]), 1)
            saved_wasm = Path(report["failures"][0]["wasm"])
            self.assertTrue(saved_wasm.is_file())
            self.assertTrue(saved_wasm.read_bytes().startswith(b"\x00asm\x01\x00\x00\x00"))
            saved_meta = json.loads(saved_wasm.with_suffix(".json").read_text())
            self.assertEqual(saved_meta["family"], "scalar")
            self.assertEqual(saved_meta["result"]["status"], "mismatch")

    def test_protocol_error_handled_cleanly(self):
        bad_runner = [sys.executable, "-B", "-c", "print('not json')"]
        report = fuzz_tiers.fuzz(
            seed=1,
            rounds=1,
            runner_cmd=bad_runner,
            families=("scalar",),
        )
        self.assertEqual(report["cases"], 2)
        self.assertGreater(report["protocol_errors"], 0)
        self.assertEqual(report["ok"], 0)

    def test_live_tier_runner_if_built(self):
        runner = fuzz_tiers.default_runner_path()
        if not runner.is_file():
            return
        report = fuzz_tiers.fuzz(
            seed=404,
            rounds=2,
            runner_cmd=[str(runner)],
        )
        self.assertEqual(report["cases"], 24)
        self.assertEqual(report["ok"], 24, f"unexpected live fuzz failures: {report['failures']}")
        self.assertEqual(report["mismatches"], 0)
        self.assertEqual(report["compile_errors"], 0)
        self.assertEqual(report["protocol_errors"], 0)
        self.assertIn("decoded", report["tiers"])


if __name__ == "__main__":
    unittest.main()
