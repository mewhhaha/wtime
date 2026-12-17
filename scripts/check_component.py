"""Record component decoder calls and independently validate each decoded binary."""
import argparse
import collections
import gzip
import json
from pathlib import Path
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
REVISION = "2fe6f4850de0eab6749ca071e729f93364f92e9d"
FIXTURE = ROOT / "tests/fixtures/conformance/component.json.gz"
LIMITS = ("max_nesting_depth", "max_sections", "max_items_per_section", "max_string_bytes",
          "max_list_elements", "max_component_bytes", "max_type_depth", "max_resource_handles")
COUNTS = {"decode": 13, "validate": 19, "valid": 52}


def check(data):
    calls = data["calls"]
    if (data["revision"] != REVISION or tuple(data["limits"]) != LIMITS
            or collections.Counter(row[-1].split()[0] for row in calls) != COUNTS
            or sum(row[3] is not None for row in calls) != 71
            or len({row[2] for row in calls}) != 71 or len({row[0] for row in calls}) != 32):
        raise ValueError("unexpected component test coverage or reference")


def replay(tmp, harness, data):
    totals = collections.Counter(row[-1].split()[0] for row in data["calls"])
    encodings = sum(row[3] is not None for row in data["calls"])
    matched = collections.Counter()
    binary = tmp / "component.wasm"
    output = tmp / "encoded.wasm"
    roundtrips = 0
    for index, (name, policy, content, encoded, expected) in enumerate(data["calls"]):
        binary.write_bytes(bytes.fromhex(content))
        output.unlink(missing_ok=True)
        cmd = [harness, "--allow-files", tmp, "--", binary, *map(str, policy), output]
        try:
            result = subprocess.run(cmd, capture_output=True, timeout=15, text=True)
            actual = result.stdout.rstrip("\n")
            if result.returncode or result.stderr:
                actual = f"exit {result.returncode} {result.stderr} {actual}"
        except subprocess.TimeoutExpired:
            actual = "timeout"
        if encoded is not None:
            if output.exists() and output.read_bytes().hex() == encoded:
                roundtrips += 1
            else:
                print(f"{index} {name} encoded component differs")
        if actual == expected:
            matched[expected.split()[0]] += 1
        else:
            print(f"{index} {name} expected {expected!r}, got {actual!r}")
    print("Matched " + ", ".join(f"{matched[k]}/{n} {k}" for k, n in totals.items()) + " component results")
    print(f"Matched {roundtrips}/{encodings} component encodings")
    if matched != totals or roundtrips != encodings:
        raise SystemExit(1)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--harness", required=True, type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        data = json.loads(gzip.decompress(FIXTURE.read_bytes()))
        check(data)
        replay(tmp, args.harness, data)


if __name__ == "__main__":
    main()
