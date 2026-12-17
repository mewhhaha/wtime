"""Compare complete component wrappers against recorded output."""
import argparse
import hashlib
import gzip
import json
from pathlib import Path
import subprocess
import tempfile

from check_component import FIXTURE

ROOT = Path(__file__).resolve().parents[1]


def wrap(tool, tmp, *args):
    out = tmp / "result.wasm"
    sentinel = b"previous output"
    out.write_bytes(sentinel)
    p = subprocess.run([tool, "compose", *args, "-o", out], capture_output=True, timeout=30)
    data = out.read_bytes()
    if p.returncode:
        assert p.returncode == 1 and p.stderr and data == sentinel, (args, p)
    else:
        assert data.startswith(b"\0asm\r\0\1\0"), (args, p)
    return p.returncode, p.stdout, p.stderr, data


def check(tmp, runner):
    rows = json.loads(gzip.decompress(FIXTURE.read_bytes()))["calls"]
    results = iter(json.loads((ROOT / "tests/fixtures/conformance/compose.json").read_bytes()))
    unique = {}
    for name, _, raw, _, verdict in rows:
        if verdict.startswith("valid "):
            unique.setdefault(raw, name)
    matched = rejected = 0

    def compare(name, *args):
        nonlocal matched, rejected
        expected = next(results)
        actual = wrap(runner, tmp, *args)
        status, stdout, stderr, data = actual
        stderr = stderr.replace(str(tmp).encode(), b"<tmp>").replace(str(ROOT).encode(), b"<root>")
        observed = [status, *(hashlib.sha256(part).hexdigest() for part in (stdout, stderr, data))]
        assert expected == observed, (name, expected, observed)
        if expected[0]:
            rejected += 1
        else:
            matched += 1
        return actual

    path = tmp / "source.wasm"
    for raw, name in unique.items():
        path.write_bytes(bytes.fromhex(raw))
        compare(name, path)
    print(f"Compared {len(unique)} distinct valid components, {matched} identical wrappers, {rejected} matching errors")

    samples = ROOT / "tests/fixtures/precompiled"
    socket = samples / "socket.wasm"
    provider = tmp / "plus=22.wasm"
    provider.write_bytes((samples / "plug.wasm").read_bytes())
    auto = compare("automatic", "--plug", provider, socket)
    named = compare("named", f"--plug=demo:math/ops@0.1.0={provider}", socket)
    assert auto == named and auto[:3] == (0, b"", b"")
    assert compare("unsatisfied", "--plug", provider, provider)[0] == 1
    assert compare("core plug", "--plug", samples / "p1.wasm", socket)[0] == 1
    for preview in ("p2", "p3"):
        assert compare(preview, samples / f"{preview}.wasm")[0] == 0
    assert next(results, None) is None
    print("Matched six composition cases including named and automatic wiring and preservation on failure")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--runner", type=Path, default=Path("build/wtime-run"))
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as td:
        check(Path(td), args.runner)
