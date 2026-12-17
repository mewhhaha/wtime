"""Compare Goose .cwasm metadata with native Store artifacts."""
import hashlib
import os
from pathlib import Path
import struct
import subprocess
import tempfile
from build import ROOT, bundle_build_id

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


STORE_TARGETS = ("x86_64-linux", "aarch64-linux", "x86_64-macos", "aarch64-macos", "x86_64-windows")
KINDS = {"p1": "core", "p2": "component 2", "p3": "component 2", "nested": "component 4"}
PROFILES = ("", "fuel", "epoch", "spectre")


def capture_images(folder, debug, *, prefix=()):
    """Run on the source OS. Save the compiler identity independently of the test files."""
    runner = debug / ("wtime-run.exe" if os.name == "nt" else "wtime-run")
    folder.mkdir(exist_ok=True, parents=True)
    with tempfile.TemporaryDirectory() as td:
        nested = Path(td) / "nested.wasm"
        nested.write_bytes(nested_component())
        probe = Path(td) / "probe.cwasm"
        subprocess.run([*prefix, runner, "compile", INPUTS / "p1.wasm", "-o", probe], check=True, timeout=30)
        base = probe.read_bytes()
        assert base.endswith(b"WTMS0003")
        (folder / "config").write_bytes(bundle_build_id() + base[-24:-20])
        for name in KINDS:
            src = nested if name == "nested" else INPUTS / f"{name}.wasm"
            for option in PROFILES:
                flags = [f"--{option}"] if option else []
                image = folder / f"{name}-{option or 'default'}.cwasm"
                subprocess.run([*prefix, runner, "compile", *flags, src, "-o", image], check=True, timeout=30)


def check_images(tmp, folder, elf, target, *, prefix=()):
    profile = tmp / "profile"
    profile.write_bytes((folder / "config").read_bytes())
    image = tmp / "input.cwasm"
    output = tmp / "output.cwasm"

    def inspect(data, option="", *, error=None, kind=None, expected=None, platform=target):
        image.write_bytes(data)
        output.unlink(missing_ok=True)
        result = subprocess.run([*prefix, elf, "--allow-files", tmp, "--", profile, option or "default",
                                 image, output, platform],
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

    images = {}
    for name, kind in KINDS.items():
        for option in PROFILES:
            data = (folder / f"{name}-{option or 'default'}.cwasm").read_bytes()
            inspect(data, option, kind=kind)
            if not option:
                images[name] = data
    print(f"{target} reproduced 16 native .cwasm files byte for byte")
    base = images["p1"]
    for foreign in STORE_TARGETS:
        if foreign != target:
            inspect(base, platform=foreign, error="serialized module version mismatch with Engine")
            inspect(images["p2"], platform=foreign,
                    error="precompiled component bundle compatibility hash mismatch with Engine")
    print("Both core and component metadata rejected for all four foreign targets")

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
    change(bundle[:92] + struct.pack("<I", 1) + bundle[96:second],
           "precompiled component bundle has fewer core modules than component binary")
    change(bundle[:92] + struct.pack("<I", 3) + bundle[96:] + bundle[first:second],
           "precompiled component bundle contains extra unused core modules")
    for pos, error in ((24, "configuration fingerprint mismatch with Engine"),
                       (-17, "SHA-256 integrity check failed")):
        flipped = bytearray(bundle)
        flipped[pos] ^= 1
        inspect(flipped, error="precompiled component bundle " + error)
    print("18 format, configuration, integrity, entry framing and source identity checks passed")
