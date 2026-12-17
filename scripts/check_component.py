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


def instrument(tmp, reference=ROOT, revision=REVISION):
    source = tmp / "source"
    source.mkdir()
    archive = tmp / "reference.tar"
    subprocess.run(["git", "archive", revision, "-o", archive], cwd=reference, check=True)
    subprocess.run(["tar", "-xf", archive, "-C", source], check=True)
    crate = source / "tools/wtime-component"
    path = crate / "src/binary.rs"
    src = path.read_text()
    entry = "    decode_component_depth(bytes, limits, 0)"
    if src.count(entry) != 1:
        raise ValueError("component decoder changed")
    path.write_text(src.replace(entry, RECORDER, 1))
    return source


def capture(tmp, host=False, *, source=None, all_features=True, log=None):
    if source is None:
        source = instrument(tmp)
    records = tmp / "records"
    records.mkdir()
    crate = source / "tools/wtime-component"
    env = {**os.environ, "WTIME_RECORD_DIR": str(records)}
    cmd = ["cargo", "test", "--locked"]
    if host:
        crate = source / "tools/wtime-component-host"
        env.update(WTIME_REQUIRE_WASIP2_TESTS="1", WTIME_AOT_REQUIRE_NATIVE_TESTS="1",
                   CARGO_BUILD_JOBS="4", RUST_TEST_THREADS="4")
        cmd.append("--no-fail-fast")
        if all_features:
            cmd.append("--all-features")
    else:
        env["CARGO_TARGET_DIR"] = str(tmp / "target")
        cmd.extend(["--", "--test-threads=1"])
    subprocess.run(cmd, cwd=crate, check=True, env=env, stdout=log, stderr=log)
    return read_records(records)


def read_records(records):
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


def check_call_fixtures(binaries):
    root = ROOT / "tests/fixtures"
    # The interpreter tests live in a different Rust workspace. Three
    # additional inputs are variants exercised by the async oracle client.
    async_dir = root / "component/async"
    interpreter = {async_dir / f"{name}.wasm" for name in (
        "interp-builtins", "interp-context", "interp-sum5", "interp-ping", "interp-event",
        "interp-badresult", "task-void")}
    variants = {async_dir / f"{name}.wasm" for name in ("callback-wait", "callback-yield", "task-cancel")}
    library = json.loads(gzip.decompress(FIXTURE.read_bytes()))
    check(library)
    original = {row[2] for row in library["calls"]}
    for path in interpreter:
        if path.read_bytes().hex() not in original:
            raise SystemExit(f"{path.name} missing from Rust component library capture")
    for path in variants:
        if not path.is_file():
            raise SystemExit(f"missing adapted async fixture {path.name}")
    print(f"Matched {len(interpreter)} component library fixtures. {len(variants)} adapted inputs checked separately")
    paths = sorted(set((root / "component").rglob("*.wasm")) - interpreter - variants)
    paths.append(root / "conformance/spin.wasm")
    paths.append(root / "wasi/open-return.wasm")
    paths.extend(sorted((root / "wasi").glob("p3-*.wasm")))
    paths.extend(root / f"wasi/http-{side}.wasm" for side in ("incoming", "outgoing", "server", "keep", "old", "info", "client", "options", "sse", "framing", "hash", "multi", "drain", "cancel", "limits", "metrics", "missing", "hang", "isolated", "h2c"))
    paths.extend(root / f"precompiled/p{version}.wasm" for version in (2, 3))
    for path in paths:
        if path.read_bytes().hex() not in binaries:
            raise SystemExit(f"{path.name} missing from Rust component-host capture")
    # Rust embeds the ephemeral listener's port in the guest data.
    def normalized(raw):
        return re.sub(rb"127\.0\.0\.1:\d{5}", b"127.0.0.1:00000", raw)

    command = normalized((root / "wasi/http-command.wasm").read_bytes())
    if not any(len(raw) == 2*len(command) and normalized(bytes.fromhex(raw)) == command for raw in binaries):
        raise SystemExit("HTTP command missing from Rust component-host capture")
    print(f"Matched {len(paths)+1} canonical call fixtures to Rust component-host binaries")


def check_preview3_fixtures(calls):
    # A re-export component can serve several tests. Matching the input
    # documents provenance, not whether every Rust assertion was ported.
    fixtures = {p.read_bytes().hex() for p in (ROOT / "tests/fixtures/wasi").glob("p3-*.wasm")}
    fixtures.add((ROOT / "tests/fixtures/precompiled/p3.wasm").read_bytes().hex())
    # Both server prelink checks run the same missing-import component.
    fixtures.add((ROOT / "tests/fixtures/wasi/http-missing.wasm").read_bytes().hex())
    named = {(row[0], row[2]) for row in calls if row[0].startswith("wasi_p3_")}
    # Include CLI subprocesses, nested TLS tests and other callers without
    # counting unrelated P2 guests captured by mixed-version tests.
    interface = re.compile(rb"wasi:[a-z0-9-]+/[a-z0-9-]+@0\.3\.")
    observed = named | {(row[0], row[2]) for row in calls if interface.search(bytes.fromhex(row[2]))}
    for label, inputs, min_guests, min_callers, min_matches in (
        ("wasi_p3_* tests", named, 18, 21, 17),
        ("including other 0.3 callers", observed, 28, 29, 24),
    ):
        guests = {binary for _, binary in inputs}
        names = {name for name, _ in inputs}
        print(f"Preview 3 fixtures match {len(guests & fixtures)}/{len(guests)} distinct Rust inputs "
              f"from {len(names)} caller names ({label})")
        if len(guests) < min_guests or len(names) < min_callers or len(guests & fixtures) < min_matches:
            raise SystemExit("lost Preview 3 fixture or Rust capture coverage")
    for name in sorted({name for name, binary in observed if binary not in fixtures}):
        print(f"  Missing at least one Preview 3 input for {name}")


def replay(tmp, harness, data, host=False):
    totals = collections.Counter(row[-1].split()[0] for row in data["calls"])
    encodings = sum(row[3] is not None for row in data["calls"])
    if host:
        # CLI subprocesses also call the decoder. Report the actual counts
        # and fail on lost coverage of the v0.15.0 Linux x64 host tests.
        names = {row[0] for row in data["calls"]}
        binaries = {row[2] for row in data["calls"]}
        print(f"Captured {len(data['calls'])} calls, {len(binaries)} distinct binaries, {len(names)} caller names")
        if (len(names) < 127 or len(binaries) < 150 or totals["valid"] < 220
                or totals["decode"] < 1 or totals["validate"] < 1
                or encodings != totals["valid"] + totals["validate"]):
            raise SystemExit("incomplete host coverage")
        check_call_fixtures(binaries)
        check_preview3_fixtures(data["calls"])
    matched = collections.Counter()
    binary = tmp / "component.wasm"
    output = tmp / "encoded.wasm"
    roundtrips = 0
    for index, (name, policy, content, encoded, expected) in enumerate(data["calls"]):
        binary.write_bytes(bytes.fromhex(content))
        output.unlink(missing_ok=True)
        cmd = [harness, "--allow-files", tmp, "--", binary, *map(str, policy), output]
        try:
            result = subprocess.run(cmd, capture_output=True, timeout=60 if host else 15, text=True)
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
    print(f"Matched {roundtrips}/{encodings} Rust component encodings")
    if matched != totals or roundtrips != encodings:
        raise SystemExit(1)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument("--capture", action="store_true", help="Regenerate the small component library fixture")
    modes.add_argument("--host", action="store_true", help="Capture and replay the original TLS component-host tests")
    parser.add_argument("--harness", type=Path)
    args = parser.parse_args()
    if not (args.capture or args.harness or args.host):
        parser.error("provide --capture, --host or --harness")
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        if args.host:
            if not args.harness:
                from build import find_goosew, find_prev_wtime_aot
                from test import build_test
                args.harness = build_test(tmp, "component", find_goosew(None), find_prev_wtime_aot(None))
            replay(tmp, args.harness, pack(capture(tmp, host=True)), host=True)
            return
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
