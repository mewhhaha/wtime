"""Run the original bindgen integration assertions on Goose-generated code."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile

import build
from check_bindgen_macro import ADAPTER
from test import build_test


# Preserve Rust's result types in this test only. Compare every output byte,
# dependency and error message before handing Goose code to the original tests.
TRANSPORT = ADAPTER.split("pub fn generate_bindings(")[0] + r"""
pub use wtime_bindgen::{BindgenOptions, BindgenError, GeneratedBindings};

fn compare<T: std::fmt::Debug + Eq>(
    rust: Result<T, BindgenError>, goose: Result<T, String>,
) -> Result<T, BindgenError> {
    match (rust, goose) {
        (Ok(expected), Ok(actual)) => { assert_eq!(expected, actual); Ok(actual) }
        (Err(expected), Err(actual)) => { assert_eq!(expected.to_string(), actual); Err(expected) }
        (expected, actual) => panic!("generator results disagree: {expected:?} vs {actual:?}"),
    }
}

pub fn generate_bindings(src: &str, opts: &BindgenOptions) -> Result<String, BindgenError> {
    compare(wtime_bindgen::generate_bindings(src, opts),
            generate("inline", src, opts).map(|result| result.code))
}

pub fn generate_bindings_from_path(path: &Path, opts: &BindgenOptions) -> Result<GeneratedBindings, BindgenError> {
    compare(wtime_bindgen::generate_bindings_from_path(path, opts),
            generate("path", path.to_str().unwrap(), opts))
}

// Documents cannot cross the process boundary. Retain the original WIT
// alongside the Rust document and let Goose parse it before generation.
type Document<'a> = (wtime_component::wit::WitDocument, &'a str);
pub fn parse_wit(src: &str) -> Result<Document<'_>, String> {
    wtime_component::wit::parse_wit(src).map(|doc| (doc, src)).map_err(|e| e.to_string())
}

pub fn generate_bindings_from_doc(doc: &Document<'_>, opts: &BindgenOptions) -> Result<String, BindgenError> {
    compare(wtime_bindgen::generate_bindings_from_doc(&doc.0, opts),
            generate("inline", doc.1, opts).map(|result| result.code))
}
"""


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("rust", type=Path)
    parser.add_argument("--bindgen", type=Path, default=build.ROOT / "build/wtime-bindgen")
    args = parser.parse_args()
    tool = args.rust.resolve() / "tools/wtime-bindgen"
    cargo = subprocess.check_output(["cargo", "test", "--locked", "--test", "bindgen", "--no-run",
                                     "--message-format=json-render-diagnostics"], cwd=tool, text=True)
    artifacts = [json.loads(line) for line in cargo.splitlines()]
    binary, = [Path(a["executable"]) for a in artifacts if a.get("executable") and a["target"]["name"] == "bindgen"]
    subprocess.run([binary, "--test-threads=2"], cwd=tool, check=True, timeout=300)
    links = []
    for name in ("wtime_bindgen", "wtime_component"):
        lib, = [f for a in artifacts if a.get("target", {}).get("name") == name
                for f in a["filenames"] if f.endswith(".rlib")]
        links.extend(["--extern", f"{name}={lib}"])
    manifest = json.loads(subprocess.check_output(["cargo", "metadata", "--locked", "--format-version=1",
                                                   "--no-deps"], cwd=tool))
    version, = [p["version"] for p in manifest["packages"] if p["name"] == "wtime-bindgen"]
    with tempfile.TemporaryDirectory() as work:
        tmp = Path(work).resolve()
        driver = build_test(tmp, "bindgen_macro", build.find_goosew(None), build.find_prev_wtime_aot(None))
        env = dict(os.environ, GOOSE_BINDGEN_TEST=str(driver), CARGO_PKG_VERSION=version)
        env["CARGO_BIN_EXE_wtime-bindgen"] = str(args.bindgen.resolve(strict=True))
        tests = (tool / "tests/bindgen.rs").read_text()
        assert tests.count("use wtime_bindgen::{") == tests.count("use wtime_component::wit::parse_wit;") == 1
        tests = tests.replace("use wtime_bindgen::{", "use bridge::{")
        tests = tests.replace("use wtime_component::wit::parse_wit;", "use bridge::parse_wit;")
        source = tmp / "original.rs"
        source.write_text(tests + "\nmod bridge {\n" + TRANSPORT + "\n}\n")
        subprocess.run(["rustc", "--edition=2024", "--test", source, "-L", f"dependency={binary.parent}",
                        *links, "-o", tmp / "original"], cwd=tool, env=env, check=True)
        print("Running original bindgen consumer with the Goose generator", flush=True)
        subprocess.run([tmp / "original", "--test-threads=2"], env=env, cwd=tool, check=True, timeout=300)


if __name__ == "__main__":
    main()
