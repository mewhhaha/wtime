"""Compare the Goose .cwasm reader and writer with Rust v0.15.0 on Linux x64."""
import argparse
import hashlib
import os
from pathlib import Path
import re
import struct
import subprocess
import tempfile

from test import ROOT, build_test

INPUTS = ROOT / "tests/fixtures/precompiled"


def nested_component():
    # Component section 4 contains a complete component. Include two siblings
    # so walking only the top-level module list or swapping the order fails.
    data = bytearray(b"\0asm\x0d\0\x01\0")
    for name in ("p2", "p3"):
        child = (INPUTS / f"{name}.wasm").read_bytes()
        assert 128 <= len(child) < 16384
        data.extend((4, 128 | (len(child) & 127), len(child) >> 7))
        data.extend(child)
    return data


def reference_build_id(debug):
    ids = {bytes(int(v, 16) for v in re.findall(r"0x([0-9a-f]{2})", p.read_text()))
           for p in (debug / "build").glob("wtime-aot-host-*/out/bundle_build_id.rs")}
    if len(ids) != 1 or len(next(iter(ids))) != 32:
        raise RuntimeError(f"expected a single Rust Store compiler build ID under {debug}")
    return ids.pop()


def check(tmp, debug, elf):
    rust = debug / "wtime-run"
    profile = tmp / "profile"
    image = tmp / "input.cwasm"
    output = tmp / "output.cwasm"

    def compile_image(src, option):
        flags = [f"--{option}"] if option else []
        subprocess.run([rust, "compile", *flags, src, "-o", image], check=True, timeout=30)
        return image.read_bytes()

    def inspect(data, option="", *, error=None, kind=None, expected=None):
        image.write_bytes(data)
        output.unlink(missing_ok=True)
        result = subprocess.run([elf, "--allow-files", tmp, "--", profile, option or "default", image, output],
                                capture_output=True, timeout=15)
        if error:
            assert (result.returncode, result.stdout, result.stderr) == (1, b"", error.encode()), result
            assert not output.exists()
        else:
            assert (result.returncode, result.stdout, result.stderr) == (0, f"{kind}\n".encode(), b""), result
            if kind == "unrecognized":
                assert not output.exists()
            else:
                assert output.read_bytes() == (data if expected is None else expected)

    # Read the selected CPU mask from a known local compiler invocation,
    # independently of the files submitted to the metadata reader.
    base = compile_image(INPUTS / "p1.wasm", "")
    assert base.endswith(b"WTMS0003")
    profile.write_bytes(reference_build_id(debug) + base[-24:-20])
    nested = tmp / "nested.wasm"
    nested.write_bytes(nested_component())
    images = {}
    kinds = {"p1": "core", "p2": "component 2", "p3": "component 2", "nested": "component 4"}
    for name, kind in kinds.items():
        src = nested if name == "nested" else INPUTS / f"{name}.wasm"
        for option in ("", "fuel", "epoch", "spectre"):
            data = compile_image(src, option)
            inspect(data, option, kind=kind)
            if not option:
                images[name] = data
    print("16 Rust .cwasm files reproduced byte for byte, including nested components and four profiles")

    # Earlier versions did not carry an ISA requirement. Re-encoding
    # either legacy layout writes a v3 trailer with a zero ISA mask.
    _, version_len, size = struct.unpack_from("<IIQ", base, len(base) - 24)
    version = base[size:-24]
    assert len(version) == version_len
    canonical = base[:-24] + bytes(4) + base[-20:]
    v1 = b"WTMS0001" + struct.pack("<I", version_len) + version + struct.pack("<Q", size) + base[:size]
    v2 = base[:-24] + struct.pack("<IQ", version_len, size) + b"WTMS0002"
    inspect(v1, kind="core", expected=canonical)
    inspect(v2, kind="core", expected=canonical)
    print("WTMS0001 and WTMS0002 envelopes decoded and normalized to WTMS0003")

    # Exercise raw Wasm detection, an unrelated suffix, and genuine envelopes
    # with invalid metadata. Never pass modified native images to an executor.
    inspect((INPUTS / "p1.wasm").read_bytes(), kind="unrecognized")
    inspect(bytes(128) + base[-24:], kind="unrecognized")
    inspect(base[:-16] + bytes(8) + b"WTMS0003", kind="unrecognized")
    inspect(base, "fuel", error="serialized module version mismatch with Engine")
    bundle = images["p3"]
    inspect(bundle[:95], error="truncated or invalid precompiled component bundle header")
    inspect(bundle, "fuel", error="precompiled component bundle compatibility hash mismatch with Engine")
    inspect(bundle, "epoch", error="precompiled component bundle configuration fingerprint mismatch with Engine")
    inspect(bundle[:-1], error="precompiled component bundle SHA-256 integrity check failed")

    def change(data, error):
        data = bytearray(data)
        data[52:84] = hashlib.sha256(data[84:]).digest()
        inspect(data, error=error)

    change(bundle + b"x", "precompiled component bundle contains trailing bytes after last module entry")
    change(bundle[:-1], "precompiled component bundle truncated in module artifact payload")
    change(bundle[:92] + struct.pack("<I", 4097) + bundle[96:],
           "precompiled component bundle module count 4097 exceeds limit 4096")
    first = 96 + struct.unpack_from("<Q", bundle, 84)[0]
    change(bundle[:first], "precompiled component bundle truncated in module entry header")
    changed = bytearray(bundle)
    changed[first] ^= 1
    change(changed, "precompiled component bundle core Module artifact source Wasm SHA-256 mismatch with entry digest")
    second = first + 40 + struct.unpack_from("<Q", bundle, first + 32)[0]
    change(bundle[:first] + bundle[second:] + bundle[first:second],
           "precompiled component bundle core module SHA-256 mismatch against embedded Wasm binary")
    print("14 format, configuration, integrity, entry framing and source identity checks passed")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("rust_checkout", type=Path)
    parser.add_argument("--goosew", default=os.environ.get("GOOSEW", "goosew"))
    parser.add_argument("--wtime-aot", default=os.environ.get("WTIME_AOT_BIN", "wtime-aot"))
    args = parser.parse_args()
    debug = args.rust_checkout.resolve() / "tools/wtime-component-host/target/debug"
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        check(tmp, debug, build_test(tmp, "serialized", args.goosew, args.wtime_aot))
