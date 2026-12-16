"""Replay or regenerate the Rust decoder and validator module calls."""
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
FIXTURE = ROOT / "tests/fixtures/conformance/frontend.json.gz"
FEATURES = """mutable_globals saturating_float_to_int sign_extension multi_value
reference_types bulk_memory simd tail_call extended_const function_references gc
multi_memory relaxed_simd exception_handling memory64 threads compact_imports
wide_arithmetic stack_switching custom_page_sizes custom_descriptors branch_hinting""".split()
COUNTS = {"decode": 545, "validate": 497}

# Instrument only the disposable reference checkout. The result of each
# original call, including its Display diagnostic, goes back to the Rust test.
RECORDER = r"""
    let out = @FUNC@_recorded(bytes, features, @POLICY@);
    if let Some(dir) = std::env::var_os("WTIME_RECORD_DIR") {
        static ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let t = std::thread::current();
        let name = t.name().unwrap_or("unknown");
        let file = std::path::PathBuf::from(dir).join(format!("@FUNC@-{}-{id}",std::process::id()));
        std::fs::write(file.with_extension("wasm"), bytes).unwrap();
        let verdict = match &out { Ok(_module) => @SUCCESS@, Err(e) => e.to_string() };
        std::fs::write(file.with_extension("txt"),
            format!("{name}\n{features:?}\n{@POLICY@:?}\n{verdict}")).unwrap();
    }
    out
}

"""


def capture(tmp, *, reference=ROOT, revision=REVISION, all_features=True, log=None):
    source, records = tmp / "source", tmp / "records"
    source.mkdir()
    records.mkdir()
    archive = tmp / "reference.tar"
    subprocess.run(["git", "archive", revision, "-o", archive], cwd=reference, check=True)
    subprocess.run(["tar", "-xf", archive, "-C", source], check=True)
    for crate, file, func, policy in [
        ("wtime-decode", "module.rs", "decode", "policy"),
        ("wtime-validate", "lib.rs", "validate", "limits"),
    ]:
        path = source / "crates" / crate / "src" / file
        src = path.read_text()
        start = src.index(f"pub fn {func}(")
        end = src.index("{", start) + 1
        success = ('format!("None{}", _module.function_bounds().iter().map(|b| '
                   'format!(" {}/{}", b.stack_peak, b.maximum_nesting)).collect::<String>())'
                   if func == "validate" else '"None".to_owned()')
        recorder = RECORDER.replace("@FUNC@", func).replace("@POLICY@", policy)
        wrapper = src[start:end] + recorder.replace("@SUCCESS@", success)
        original = src[start:].replace(f"pub fn {func}(", f"fn {func}_recorded(", 1)
        path.write_text(src[:start] + wrapper + original)
    options = ["--all-features"] if all_features else []
    subprocess.run(["cargo", "test", "--locked", *options, "-p", "wtime-decode",
                    "-p", "wtime-validate", "--", "--test-threads=1"], cwd=source, check=True, stdout=log, stderr=log,
                   env={**os.environ, "WTIME_RECORD_DIR": str(records), "CARGO_TARGET_DIR": str(tmp / "target")})
    return pack(records, revision)


def pack(records, revision=REVISION):
    calls = []
    for path in records.glob("*.txt"):
        name, features, limits, result = path.read_text().split("\n", 3)
        flags = dict(re.findall(r"(\w+): (true|false)", features))
        if flags.keys() != set(FEATURES):
            raise ValueError(f"unrecognized feature set in {name}")
        mask = sum(1 << i for i, key in enumerate(FEATURES) if flags[key] == "true")
        policy = re.findall(r"(\w+): ([^, }]+)", limits)
        if dict(policy).pop("fuel") != "None":
            raise ValueError(f"unexpected fuel override in {name}")
        calls.append((path.name.split("-")[0], name, path.with_suffix(".wasm").read_bytes(),
                      mask, tuple((k, int(v)) for k, v in policy if k != "fuel"), result))
    if collections.Counter(c[0] for c in calls) != COUNTS:
        raise ValueError("unexpected number of Rust calls")
    modules = sorted({c[2] for c in calls})
    indices = {data: i for i, data in enumerate(modules)}
    policies = sorted({c[4] for c in calls})
    policy_ids = {policy: i for i, policy in enumerate(policies)}
    return {"revision": revision, "features": FEATURES, "modules": [data.hex() for data in modules],
            "limits": [dict(p) for p in policies],
            "calls": [[stage, name, indices[data], mask, policy_ids[policy], expected]
                      for stage, name, data, mask, policy, expected in sorted(calls)]}


def replay(tmp, harness):
    data = json.loads(gzip.decompress(FIXTURE.read_bytes()))
    if (data["revision"] != REVISION or data["features"] != FEATURES
            or collections.Counter(c[0] for c in data["calls"]) != COUNTS):
        raise ValueError("incorrect Rust reference or missing frontend cases")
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
    action = parser.add_mutually_exclusive_group(required=True)
    action.add_argument("--capture", action="store_true", help="regenerate from a temporary Rust v0.15.0 checkout")
    action.add_argument("--harness", type=Path, help="compiled Goose test_frontend ELF")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as directory:
        tmp = Path(directory).resolve()
        if args.capture:
            data = json.dumps(capture(tmp), sort_keys=True, separators=(",", ":")).encode()
            FIXTURE.write_bytes(gzip.compress(data, mtime=0))
            return 0
        return replay(tmp, args.harness.resolve())


if __name__ == "__main__":
    raise SystemExit(main())
