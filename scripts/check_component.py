"""Record component decoder calls and independently validate each decoded binary."""
import argparse
import collections
import gzip
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
REVISION = "2fe6f4850de0eab6749ca071e729f93364f92e9d"
RECORDER = r"""
    let out = decode_component_depth(bytes, limits, 0);
    if let Some(dir) = std::env::var_os("WTIME_RECORD_DIR") {
        static ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let t = std::thread::current();
        let name = t.name().unwrap_or("unknown");
        let file = std::path::PathBuf::from(dir).join(format!("case-{}-{id}",std::process::id()));
        std::fs::write(file.with_extension("wasm"), bytes).unwrap();
        if let Ok(c) = &out {
            std::fs::write(file.with_extension("encoded"), crate::encode_component(c)).unwrap();
        }
        let verdict = match &out {
            Err(e) => format!("decode {e}"),
            Ok(c) => match validate_component(c, limits) {
                Ok(()) => format!("valid {}", c.sections.len()),
                Err(e) => format!("validate {e}"),
            },
        };
        std::fs::write(file.with_extension("txt"), format!("{name}\n{limits:?}\n{verdict}")).unwrap();
    }
    out
"""

def capture(tmp):
    source, records = tmp / "source", tmp / "records"
    source.mkdir()
    records.mkdir()
    archive = tmp / "reference.tar"
    subprocess.run(["git", "archive", REVISION, "-o", archive], cwd=ROOT, check=True)
    subprocess.run(["tar", "-xf", archive, "-C", source], check=True)
    crate = source / "tools/wtime-component"
    path = crate / "src/binary.rs"
    src = path.read_text()
    path.write_text(src.replace("    decode_component_depth(bytes, limits, 0)", RECORDER, 1))
    subprocess.run(["cargo", "test", "--locked", "--", "--test-threads=1"], cwd=crate, check=True,
                   env={**os.environ, "WTIME_RECORD_DIR": str(records), "CARGO_TARGET_DIR": str(tmp / "target")})
    data = []
    for path in records.glob("*.txt"):
        name, limits, result = path.read_text().split("\n", 2)
        encoded = path.with_suffix(".encoded")
        data.append((name, limits, path.with_suffix(".wasm").read_bytes().hex(),
                     encoded.read_bytes().hex() if encoded.exists() else None, result))
    return sorted(data)


FIXTURE = ROOT / "tests/fixtures/conformance/component.json.gz"
LIMITS = ("max_nesting_depth", "max_sections", "max_items_per_section", "max_string_bytes",
          "max_list_elements", "max_component_bytes", "max_type_depth", "max_resource_handles")
COUNTS = {"decode": 13, "validate": 19, "valid": 52}


def pack(rows):
    calls = []
    for name, config, module, encoded, expected in rows:
        policy = dict(re.findall(r"(\w+): (\d+)", config))
        if policy.keys() != set(LIMITS):
            raise ValueError(f"unrecognized component limits in {name}")
        calls.append([name, [int(policy[k]) for k in LIMITS], module, encoded, expected])
    return {"revision": REVISION, "limits": LIMITS, "calls": calls}


def check(data):
    calls = data["calls"]
    if (data["revision"] != REVISION or tuple(data["limits"]) != LIMITS
            or collections.Counter(row[-1].split()[0] for row in calls) != COUNTS
            or sum(row[3] is not None for row in calls) != 71
            or len({row[2] for row in calls}) != 71 or len({row[0] for row in calls}) != 32):
        raise ValueError("unexpected component test coverage or reference")


def replay(tmp, harness, data):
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
    print("Matched " + ", ".join(f"{matched[k]}/{n} {k}" for k, n in COUNTS.items()) + " component results")
    print(f"Matched {roundtrips}/71 Rust component encodings")
    if matched != COUNTS or roundtrips != 71:
        raise SystemExit(1)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--capture", action="store_true")
    parser.add_argument("--harness", type=Path)
    args = parser.parse_args()
    if not (args.capture or args.harness):
        parser.error("provide --capture and/or --harness")
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        if args.capture:
            data = pack(capture(tmp))
            check(data)
            FIXTURE.write_bytes(gzip.compress(json.dumps(data).encode(), mtime=0))
        if args.harness:
            data = json.loads(gzip.decompress(FIXTURE.read_bytes()))
            check(data)
            replay(tmp, args.harness, data)


if __name__ == "__main__":
    main()
