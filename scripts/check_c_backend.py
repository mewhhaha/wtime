"""Replay main's C emitter fixtures and native callers through the public CLI."""
import argparse
import hashlib
import os
from pathlib import Path
import stat
import subprocess
import tempfile

from aot_library import between


def fixtures(reference, tmp):
    directory = reference / "tools/wtime-aot/src"
    tests = (directory / "cgen/tests.rs").read_text()
    helpers = (directory / "x64/tests_unit/helpers.rs").read_text()
    source = tmp / "builders.rs"
    source.write_text(between(tests, "fn leb_u32(", "#[test]") + "\nmod shared {\n" +
                      helpers[:helpers.index("pub(crate) fn spectre_bulk_and_scrub_wasm")] + """
}
fn main() {
    std::fs::write("semantics.wasm",sample_c_backend_wasm()).unwrap();
    std::fs::write("barriers.wasm",shared::spectre_mitigations_wasm()).unwrap();
}
""")
    subprocess.run(["rustc", "--edition=2024", "-Adead_code", source, "-o", tmp / "builders"], check=True, timeout=60)
    subprocess.run([tmp / "builders"], cwd=tmp, check=True, timeout=30)
    driver = tmp / "driver.c"
    driver.write_text(between(tests, 'r#"\n#include <stdio.h>', '"#,').split('r#"', 1)[1])
    subprocess.run(["cc", "-O1", "-o", tmp / "driver", driver, "-ldl", "-pthread"],
                   check=True, timeout=60)
    names = tmp / "names.wat"
    names.write_text(r'(module (func (export "\01a") (export "\017") (export "a??=b") (export "éf")))')
    subprocess.run(["wat2wasm", names, "-o", tmp / "names.wasm"], check=True, timeout=30)


def artifact(path):
    side = Path(str(path) + ".sha256")
    data = path.read_bytes()
    if stat.S_IMODE(path.stat().st_mode) != (0o444 if path.suffix == ".o" else 0o555):
        raise AssertionError(f"unexpected mode for {path}")
    if stat.S_IMODE(side.stat().st_mode) != 0o444:
        raise AssertionError(f"writable digest {side}")
    if len(data) <= 262144:
        if side.read_text().strip() != hashlib.sha256(data).hexdigest():
            raise AssertionError(f"wrong digest for {path}")
    elif not side.read_text().startswith("merkle256k:"):
        raise AssertionError(f"missing Merkle digest for {path}")
    return data


def check(compiler, tmp, goose):
    project = tmp / "generated"
    cache = tmp / "cache with spaces"
    common = ["--backend", "c", "--cdylib"]
    build = [compiler, "build", tmp / "semantics.wasm", *common, "--jobs", "2", "--cache", cache]
    subprocess.run([compiler, tmp / "semantics.wasm", *common, "-o", project], check=True, timeout=60)
    if not (project / "f10_st.h").is_file():
        raise AssertionError("missing outlined function state")
    library = Path(subprocess.check_output(build, text=True, timeout=120).strip())
    image = artifact(library)
    subprocess.run([tmp / "driver", library], check=True, timeout=60)
    objects = list((cache / "c-obj").glob("*.o"))
    if not objects:
        raise AssertionError("missing immutable object cache")
    for obj in objects:
        artifact(obj)
    mapped = tmp / "mapped.so"
    subprocess.run(["cc", "-O2", "-shared", "-fPIC", "-ffp-contract=off", "-DWT_LINEAR_MEMORY_NO_THP",
                    "-o", mapped, *sorted(project.glob("*.c")), "-lm", "-pthread"], check=True, timeout=120)
    subprocess.run([tmp / "driver", mapped, "check-mapping"], check=True, timeout=60)

    probe = subprocess.run(["cc", "-fcf-protection=return", "-Werror", "-x", "c", "-c",
                            "/dev/null", "-o", "/dev/null"], capture_output=True)
    if os.uname().machine == "x86_64" and probe.returncode == 0:
        notes = subprocess.check_output(["readelf", "-n", library], text=True, env=dict(os.environ, LC_ALL="C"))
        if "SHSTK" not in notes:
            raise AssertionError("missing SHSTK property")

    if goose:
        # Force an object cache lookup after invalidating the final artifact.
        old = artifact(objects[0])
        for damaged in (objects[0], library):
            damaged.unlink()
            damaged.write_bytes(b"corrupt")
        rebuilt = Path(subprocess.check_output(build, text=True, timeout=120).strip())
        if rebuilt != library or artifact(rebuilt) != image or artifact(objects[0]) != old:
            raise AssertionError("failed to restore a damaged object or library")

    for enabled in (False, True):
        flags = ["--spectre-mitigations"] if enabled else []
        out = tmp / f"barriers-{enabled}"
        subprocess.run([compiler, tmp / "barriers.wasm", *common, *flags, "-o", out], check=True, timeout=60)
        header = (out / "wtime_aot_rt.h").read_text()
        if header.startswith("#define WT_SPECTRE_MITIGATIONS 1\n") != enabled:
            raise AssertionError("wrong mitigation selection")
        if '#error "WT_SPECTRE_MITIGATIONS requires x86-64 or AArch64 hardware speculation barriers"' not in header:
            raise AssertionError("missing unsupported architecture diagnostic")
        if '#define WT_SPEC_BARRIER() __asm__ __volatile__("" ::: "memory")' in header:
            raise AssertionError("empty mitigation barrier")
        if enabled:
            hardened = subprocess.check_output([compiler, "build", tmp / "barriers.wasm", *common,
                                                *flags, "--cache", cache], text=True, timeout=120)
            artifact(Path(hardened.strip()))

    names = tmp / "names"
    subprocess.run([compiler, tmp / "names.wasm", *common, "-o", names], check=True, timeout=60)
    text = (names / "rt_exports.c").read_text()
    for escaped in [r'"\001a"', r'"\0017"', r'"a\?\?=b"', r'"\303\251f"']:
        if escaped not in text:
            raise AssertionError(f"missing C escape {escaped}")
    print(f"{compiler} passed the original C caller twice, outlining, names, cache and header checks", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("--oracle", type=Path, required=True)
    parser.add_argument("--aot", type=Path, required=True)
    args = parser.parse_args()
    for compiler in (args.oracle, args.aot):
        with tempfile.TemporaryDirectory() as work:
            tmp = Path(work)
            fixtures(args.reference, tmp)
            check(compiler.resolve(), tmp, compiler == args.aot)


if __name__ == "__main__":
    main()
