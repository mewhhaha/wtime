import importlib.util
import io
import json
from pathlib import Path
import random
import sys
import tempfile
import unittest
from contextlib import redirect_stdout

MODULE = Path(__file__).resolve().parents[1] / "fuzz_aot.py"
spec = importlib.util.spec_from_file_location("fuzz_aot", MODULE)
fuzz_aot = importlib.util.module_from_spec(spec)
spec.loader.exec_module(fuzz_aot)


class FuzzAotTests(unittest.TestCase):
    def test_deterministic_seeded_generation_across_all_seven_families(self):
        self.assertEqual(len(fuzz_aot.FAMILIES), 7)
        rng_a = random.Random(500)
        rng_b = random.Random(500)
        for family in fuzz_aot.FAMILIES:
            mod_a = fuzz_aot.generate_module(family, rng_a)
            mod_b = fuzz_aot.generate_module(family, rng_b)
            self.assertEqual(mod_a, mod_b, f"non-deterministic generation for {family}")
            self.assertTrue(mod_a.startswith(b"\x00asm\x01\x00\x00\x00"))
            self.assertIn(b"run", mod_a)

    def test_generated_families_contain_expected_opcodes(self):
        rng = random.Random(777)
        samples = {
            family: b"".join(fuzz_aot.generate_module(family, rng) for _ in range(5))
            for family in fuzz_aot.FAMILIES
        }
        # Family 1: wide-arithmetic (0xfc13..=0xfc16) + tail calls (0x12, 0x13)
        self.assertIn(b"\x12\x02", samples["scalar"])
        self.assertIn(b"\x13\x02\x00", samples["scalar"])
        self.assertTrue(
            any(bytes([0xFC, op]) in samples["scalar"] for op in (0x13, 0x14, 0x15, 0x16))
        )
        # Family 2: multi_memory + memory64 + custom-page-sizes + bulk copy/fill
        self.assertIn(b"\xfc\x0b", samples["multi_memory"])
        self.assertIn(b"\xfc\x0a", samples["multi_memory"])
        # Family 3: SIMD + relaxed-simd (0xfd prefix + relaxed FMA/min/max)
        self.assertIn(b"\xfd", samples["simd"])
        self.assertTrue(
            any(fuzz_aot.simd_op(op) in samples["simd"] for op in (0x105, 0x106, 0x107, 0x108, 0x10D, 0x10E))
        )
        # Family 4: WasmGC + custom_descriptors (0x4d descriptor, struct.new_desc 0xfb 0x20, ref.get_desc 0xfb 0x22)
        self.assertIn(b"\xfb\x20", samples["gc_descriptors"])
        self.assertIn(b"\xfb\x22", samples["gc_descriptors"])
        self.assertIn(b"\x4d\x05", samples["gc_descriptors"])
        # Family 5: exceptions (try_table 0x1f, throw 0x08, throw_ref 0x0a)
        self.assertIn(b"\x1f", samples["exceptions"])
        self.assertIn(b"\x08", samples["exceptions"])
        self.assertIn(b"\x0a", samples["exceptions"])
        # Family 6: shared-memory atomics (0xfe)
        self.assertIn(b"\xfe", samples["atomics"])
        # Family 7: polymorphic call_indirect + call_ref + table.grow/fill + stack-switching
        self.assertIn(b"\x11\x01\x01", samples["indirect_cont"])
        self.assertIn(b"\x14\x01", samples["indirect_cont"])
        self.assertIn(b"\xe0", samples["indirect_cont"])
        self.assertIn(b"\xe1", samples["indirect_cont"])
        self.assertIn(b"\xe2", samples["indirect_cont"])
        self.assertIn(b"\xe3", samples["indirect_cont"])
        self.assertIn(b"\xe6", samples["indirect_cont"])

    def test_parse_families(self):
        self.assertEqual(fuzz_aot.parse_families("all"), fuzz_aot.FAMILIES)
        self.assertEqual(fuzz_aot.parse_families("scalar,simd,scalar"), ("scalar", "simd"))
        with self.assertRaises(ValueError):
            fuzz_aot.parse_families("scalar,nonexistent")

    def test_mismatch_and_compile_error_artifact_saving(self):
        fake_runner = [
            sys.executable,
            "-B",
            "-c",
            (
                "import os, json\n"
                "rows = [ln.strip().split('\\t') for ln in open(os.environ['WTIME_AOT_FUZZ_BATCH']) if ln.strip()]\n"
                "with open(os.environ['WTIME_AOT_FUZZ_JSON_OUT'], 'w') as f:\n"
                "  for idx, (fam, _, _) in enumerate(rows):\n"
                "    if idx == 1:\n"
                "      f.write(json.dumps({'status':'mismatch','family':fam,'error':'opt mismatch'}) + '\\n')\n"
                "    elif idx == 2:\n"
                "      f.write(json.dumps({'status':'compile-error','family':fam,'error':'a64 verify'}) + '\\n')\n"
                "    else:\n"
                "      f.write(json.dumps({'status':'ok','family':fam,'decoded':'returned([I64(1)])'}) + '\\n')\n"
            ),
        ]
        with tempfile.TemporaryDirectory() as d:
            out_dir = Path(d)
            report = fuzz_aot.fuzz(
                seed=123,
                rounds=1,
                runner_cmd=fake_runner,
                out_dir=out_dir,
                families=("scalar", "simd", "atomics"),
            )
            self.assertEqual(report["cases"], 3)
            self.assertEqual(report["ok"], 1)
            self.assertEqual(report["mismatches"], 1)
            self.assertEqual(report["compile_errors"], 1)
            self.assertEqual(report["protocol_errors"], 0)
            self.assertEqual(len(report["failures"]), 2)
            for fail in report["failures"]:
                saved_wasm = Path(fail["wasm"])
                self.assertTrue(saved_wasm.is_file())
                self.assertTrue(saved_wasm.read_bytes().startswith(b"\x00asm\x01\x00\x00\x00"))
                self.assertTrue(saved_wasm.with_suffix(".json").is_file())

    def test_protocol_error_handled_cleanly(self):
        bad_runner = [sys.executable, "-B", "-c", "print('not json')"]
        report = fuzz_aot.fuzz(
            seed=1,
            rounds=1,
            runner_cmd=bad_runner,
            families=("scalar",),
        )
        self.assertEqual(report["cases"], 1)
        self.assertEqual(report["protocol_errors"], 1)
        self.assertEqual(report["ok"], 0)

    def test_cli_json_flag_and_exit_code(self):
        with tempfile.TemporaryDirectory() as d:
            script = Path(d) / "fake_ok.py"
            script.write_text(
                "import os, json\n"
                "rows = [ln.strip().split('\\t') for ln in open(os.environ['WTIME_AOT_FUZZ_BATCH']) if ln.strip()]\n"
                "with open(os.environ['WTIME_AOT_FUZZ_JSON_OUT'], 'w') as f:\n"
                "  for fam, _, _ in rows:\n"
                "    f.write(json.dumps({'status':'ok','family':fam}) + '\\n')\n"
            )
            wrapper = Path(d) / "fake_ok.sh"
            wrapper.write_text(f"#!/bin/sh\nexec {sys.executable} -B {script}\n")
            wrapper.chmod(0o755)
            buf = io.StringIO()
            with redirect_stdout(buf):
                rc = fuzz_aot.main(
                    [
                        "--seed",
                        "500",
                        "--rounds",
                        "2",
                        "--families",
                        "scalar,indirect_cont",
                        "--json",
                        "--runner",
                        str(wrapper),
                    ]
                )
            self.assertEqual(rc, 0)
            parsed = json.loads(buf.getvalue())
            self.assertEqual(parsed["cases"], 4)
            self.assertEqual(parsed["ok"], 4)
            self.assertEqual(parsed["mismatches"], 0)
            self.assertEqual(parsed["compile_errors"], 0)
            self.assertEqual(parsed["failures"], [])

    def test_runner_override_passes_libtest_batch_args(self):
        with tempfile.TemporaryDirectory() as d:
            args_file = Path(d) / "recorded_args.json"
            script = Path(d) / "record_args.py"
            script.write_text(
                "import os, sys, json\n"
                f"open({str(args_file)!r}, 'w').write(json.dumps(sys.argv[1:]))\n"
                "rows = [ln.strip().split('\\t') for ln in open(os.environ['WTIME_AOT_FUZZ_BATCH']) if ln.strip()]\n"
                "with open(os.environ['WTIME_AOT_FUZZ_JSON_OUT'], 'w') as f:\n"
                "  for fam, _, _ in rows:\n"
                "    f.write(json.dumps({'status':'ok','family':fam}) + '\\n')\n"
            )
            wrapper = Path(d) / "fake_libtest_bin.sh"
            wrapper.write_text(f'#!/bin/sh\nexec {sys.executable} -B {script} "$@"\n')
            wrapper.chmod(0o755)
            buf = io.StringIO()
            with redirect_stdout(buf):
                rc = fuzz_aot.main(
                    [
                        "--seed",
                        "501",
                        "--rounds",
                        "1",
                        "--families",
                        "scalar",
                        "--runner",
                        str(wrapper),
                    ]
                )
            self.assertEqual(rc, 0)
            recorded = json.loads(args_file.read_text())
            self.assertEqual(
                recorded,
                ["--ignored", "--exact", "aot_diff_fuzz_batch_driver", "--nocapture"],
            )

    def test_positive_nonzero_exit_fails_and_retains_completed_rows(self):
        with tempfile.TemporaryDirectory() as d:
            # Subcase A: Runner writes ALL ok rows, then exits with positive non-zero code 2.
            all_ok_then_exit = Path(d) / "ok_then_exit.py"
            all_ok_then_exit.write_text(
                "import os, sys, json\n"
                "rows = [ln.strip().split('\\t') for ln in open(os.environ['WTIME_AOT_FUZZ_BATCH']) if ln.strip()]\n"
                "with open(os.environ['WTIME_AOT_FUZZ_JSON_OUT'], 'w') as f:\n"
                "  for fam, _, _ in rows:\n"
                "    f.write(json.dumps({'status':'ok','family':fam}) + '\\n')\n"
                "sys.stderr.write('teardown crash\\n')\n"
                "sys.exit(2)\n"
            )
            wrapper_a = Path(d) / "ok_then_exit.sh"
            wrapper_a.write_text(f'#!/bin/sh\nexec {sys.executable} -B {all_ok_then_exit} "$@"\n')
            wrapper_a.chmod(0o755)
            buf = io.StringIO()
            with redirect_stdout(buf):
                rc = fuzz_aot.main(
                    [
                        "--seed",
                        "502",
                        "--rounds",
                        "1",
                        "--families",
                        "scalar,simd",
                        "--runner",
                        str(wrapper_a),
                    ]
                )
            self.assertEqual(rc, 1)
            report_a = json.loads(buf.getvalue())
            self.assertEqual(report_a["cases"], 2)
            self.assertEqual(report_a["ok"], 2)
            self.assertEqual(report_a["protocol_errors"], 1)
            self.assertEqual(report_a["failures"][0]["error"]["status"], "exit-error")
            self.assertEqual(report_a["failures"][0]["error"]["returncode"], 2)

            # Subcase B: Runner completes 2 of 3 rows (ok + mismatch), then exits with code 101.
            partial_runner = [
                sys.executable,
                "-B",
                "-c",
                (
                    "import os, sys, json\n"
                    "rows = [ln.strip().split('\\t') for ln in open(os.environ['WTIME_AOT_FUZZ_BATCH']) if ln.strip()]\n"
                    "with open(os.environ['WTIME_AOT_FUZZ_JSON_OUT'], 'w') as f:\n"
                    "  f.write(json.dumps({'status':'ok','family':rows[0][0]}) + '\\n')\n"
                    "  f.write(json.dumps({'status':'mismatch','family':rows[1][0],'error':'trap mismatch'}) + '\\n')\n"
                    "sys.stderr.write('panicked on row 2\\n')\n"
                    "sys.exit(101)\n"
                ),
            ]
            out_dir = Path(d) / "repros"
            report_b = fuzz_aot.fuzz(
                seed=503,
                rounds=1,
                runner_cmd=partial_runner,
                out_dir=out_dir,
                families=("scalar", "simd", "atomics"),
            )
            self.assertEqual(report_b["cases"], 3)
            self.assertEqual(report_b["ok"], 1)
            self.assertEqual(report_b["mismatches"], 1)
            self.assertEqual(report_b["protocol_errors"], 1)
            self.assertEqual(len(report_b["failures"]), 2)
            self.assertEqual(report_b["failures"][0]["result"]["status"], "mismatch")
            self.assertTrue(Path(report_b["failures"][0]["wasm"]).is_file())
            self.assertEqual(report_b["failures"][1]["result"]["status"], "exit-error")
            self.assertEqual(report_b["failures"][1]["result"]["returncode"], 101)

    def test_cargo_target_dir_respected_for_tier_runner_and_aot_binary(self):
        import os

        with tempfile.TemporaryDirectory() as d:
            custom_target = Path(d) / "custom-target"
            suffix = ".exe" if sys.platform == "win32" else ""
            tr = custom_target / "debug" / "examples" / f"tier_runner{suffix}"
            tr.parent.mkdir(parents=True, exist_ok=True)
            tr.write_text("#!/bin/sh\n")
            tr.chmod(0o755)
            aot = custom_target / "debug" / "deps" / f"aot_diff_fuzz-deadbeef{suffix}"
            aot.parent.mkdir(parents=True, exist_ok=True)
            aot.write_text("#!/bin/sh\n")
            aot.chmod(0o755)

            old_target = os.environ.get("CARGO_TARGET_DIR")
            old_tr = os.environ.get("WTIME_TIER_RUNNER")
            try:
                os.environ["CARGO_TARGET_DIR"] = str(custom_target)
                os.environ.pop("WTIME_TIER_RUNNER", None)
                self.assertEqual(fuzz_aot.default_tier_runner_path(), tr)
                self.assertEqual(fuzz_aot.find_built_aot_test_binary(), aot)
            finally:
                if old_target is None:
                    os.environ.pop("CARGO_TARGET_DIR", None)
                else:
                    os.environ["CARGO_TARGET_DIR"] = old_target
                if old_tr is not None:
                    os.environ["WTIME_TIER_RUNNER"] = old_tr

    def test_live_aot_fuzz_if_built(self):
        aot_bin = fuzz_aot.find_built_aot_test_binary()
        tier_runner = fuzz_aot.default_tier_runner_path()
        if aot_bin is None or not tier_runner.is_file():
            return
        report = fuzz_aot.fuzz(
            seed=505,
            rounds=1,
            runner_cmd=[
                str(aot_bin),
                "--ignored",
                "--exact",
                "aot_diff_fuzz_batch_driver",
                "--nocapture",
            ],
            tier_runner=tier_runner,
        )
        self.assertEqual(report["cases"], 7)
        self.assertEqual(report["ok"], 7, f"unexpected live AOT fuzz failures: {report['failures']}")
        self.assertEqual(report["mismatches"], 0)
        self.assertEqual(report["compile_errors"], 0)
        self.assertEqual(report["protocol_errors"], 0)


if __name__ == "__main__":
    unittest.main()
