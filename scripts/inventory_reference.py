"""List the Rust reference's test harnesses and ignored cases on the current host.

A listed test is not evidence that the Goose implementation passed it.
"""
import argparse
import json
from pathlib import Path
import re
import subprocess
import tomllib


def configurations(root):
    # The tools intentionally build outside the core Cargo workspace.
    paths = [root, *(p.parent for p in (root / "tools").glob("*/Cargo.toml")),
             *(p.parent for p in (root / "tools").glob("*/*/Cargo.toml"))]
    for path in sorted(paths):
        manifest = tomllib.loads((path / "Cargo.toml").read_text())
        if "workspace" not in manifest:
            continue
        yield path, "all-features", ["--all-features"]
        if path == root or manifest.get("features"):
            yield path, "default", []
        if list(path.glob("examples/*.rs")):
            yield path, "examples", ["--all-features", "--examples"]


def listing(path, options, ignored):
    args = ["cargo", "test", "--locked", "--workspace", "--message-format=json", "--color", "never", *options,
            "--", "--list", "--format", "terse"]
    if ignored:
        args.append("--ignored")
    result = subprocess.run(args, cwd=path, text=True, stdout=subprocess.PIPE,
                            stderr=subprocess.STDOUT)
    if result.returncode:
        raise RuntimeError(f"{path} {args}\n{result.stdout}")
    harness = None
    tests = {}
    sources = {}
    for line in result.stdout.splitlines():
        # Different packages in this workspace have tests/exceptions.rs.
        # Resolve each executable through Cargo instead of using a basename.
        if line.startswith('{"reason":'):
            artifact = json.loads(line)
            if artifact.get("executable"):
                source = Path(artifact["target"]["src_path"]).relative_to(path)
                sources[Path(artifact["executable"]).name] = str(source)
            continue
        # Keep the source or doc-test target. Drop build paths and Cargo hashes.
        match = re.match(r"^\s+Running (.*?) \((.*)\)$", line)
        if match or line.startswith("   Doc-tests "):
            if match:
                harness = sources[Path(match[2]).name]
            else:
                harness = line.strip()
            if harness in tests:
                raise ValueError(f"{path}: duplicate harness {harness}")
            tests[harness] = set()
        elif line.endswith((": test", ": benchmark")):
            if harness is None or line in tests[harness]:
                raise ValueError(f"{path}: unexpected test {line}")
            tests[harness].add(line)
    if not tests:
        raise ValueError(f"{path}: no Rust harnesses reported")
    return tests


def inventory(root):
    for path, name, options in configurations(root):
        group = str(path.relative_to(root))
        all_tests = listing(path, options, False)
        ignored = listing(path, options, True)
        if all_tests.keys() != ignored.keys():
            raise ValueError(f"{group}: harnesses changed during listing")
        count = sum(map(len, all_tests.values()))
        skipped = sum(map(len, ignored.values()))
        print(f"{group} {name}  {count} listed, {skipped} ignored", flush=True)
        for harness, entries in sorted(all_tests.items()):
            if ignored[harness] - entries:
                raise ValueError(f"{group}: unknown ignored tests in {harness}")
            yield dict(workspace=group, configuration=name, target=harness,
                       enabled=sorted(entries - ignored[harness]), ignored=sorted(ignored[harness]))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("-o", "--output", type=Path, required=True)
    args = parser.parse_args()
    root = args.reference.resolve(strict=True)
    toolchain = subprocess.check_output(["rustc", "-vV"], text=True, cwd=root)
    report = dict(toolchain=toolchain, harnesses=list(inventory(root)))
    args.output.write_text(json.dumps(report, indent=2) + "\n")


if __name__ == "__main__":
    main()
