"""Replay frozen decoder and validator module calls."""
import argparse
import collections
import gzip
import json
from pathlib import Path
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
REVISION = "2fe6f4850de0eab6749ca071e729f93364f92e9d"
FIXTURE = ROOT / "tests/fixtures/conformance/frontend.json.gz"
FEATURES = """mutable_globals saturating_float_to_int sign_extension multi_value
reference_types bulk_memory simd tail_call extended_const function_references gc
multi_memory relaxed_simd exception_handling memory64 threads compact_imports
wide_arithmetic stack_switching custom_page_sizes custom_descriptors branch_hinting""".split()
COUNTS = {"decode": 545, "validate": 497}

def replay(tmp, harness):
    data = json.loads(gzip.decompress(FIXTURE.read_bytes()))
    if (data["revision"] != REVISION or data["features"] != FEATURES
            or collections.Counter(c[0] for c in data["calls"]) != COUNTS):
        raise ValueError("incorrect recorded revision or missing frontend cases")
    for i, content in enumerate(data["modules"]):
        (tmp / f"{i}.wasm").write_bytes(bytes.fromhex(content))
    failures = 0
    matched = collections.Counter()
    for stage, name, module, flags, policy, expected in data["calls"]:
        overrides = [s for k, v in data["limits"][policy].items() for s in (k, str(v))]
        for mode in ([stage] if stage == "decode" else [stage, "stream"]):
            cmd = [harness, "--allow-files", str(tmp), "--", mode, str(tmp / f"{module}.wasm"),
                   str(flags), name, *overrides]
            try:
                result = subprocess.run(cmd, capture_output=True, timeout=15, text=True)
                actual = result.stdout.rstrip("\n") if not result.returncode else f"exit {result.returncode} {result.stdout} {result.stderr}"
            except subprocess.TimeoutExpired:
                actual = "timeout"
            # Only the full validator exposes per-function stack and nesting bounds.
            verdict = "None" if mode == "stream" and expected.startswith("None ") else expected
            if actual == verdict:
                matched[mode] += 1
            else:
                failures += 1
                print(f"{mode} {name} module {module} policy {policy} expected {verdict!r}, got {actual!r}")
    print(f"Matched {matched['decode']}/545 decoder, {matched['validate']}/497 validator, "
          f"{matched['stream']}/497 streaming validator results")
    return int(failures != 0)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--harness", required=True, type=Path, help="compiled Goose test_frontend ELF")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as directory:
        tmp = Path(directory).resolve()
        return replay(tmp, args.harness.resolve())


if __name__ == "__main__":
    raise SystemExit(main())
