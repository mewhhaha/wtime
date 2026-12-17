#!/usr/bin/env python3
"""Run the v0.15.0 Rust proc macro integration tests with Goose generating all bindings.

Rust handles proc_macro tokens, diagnostics, include_bytes! and the component
host. Only the two generation functions the macro imports are redirected.
"""
import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile

import build
from test import build_test


# Test-only transport between rustc's proc-macro ABI and test_bindgen_macro.goose.
ADAPTER = r"""
use std::path::{Path, PathBuf};

fn generate(kind: &str, input: &str, opts: &BindgenOptions) -> Result<GeneratedBindings, String> {
    let output = std::process::Command::new(env!("GOOSE_BINDGEN_TEST"))
        .args(["--allow-files", "/", "--", kind, input, &opts.module_prefix])
        .arg(opts.world.is_some().to_string())
        .arg(opts.world.as_deref().unwrap_or(""))
        .arg(opts.async_exports.to_string()).arg(opts.async_imports.to_string())
        .arg(opts.guest.to_string()).arg(opts.derive_serde.to_string())
        .output().map_err(|e| e.to_string())?;
    if !output.status.success() {
        let message = String::from_utf8_lossy(&output.stderr);
        return Err(if output.status.code() == Some(1) { message.to_string() }
                   else { panic!("Goose generator failed: {} {}", output.status, message) });
    }
    let data = String::from_utf8(output.stdout).map_err(|e| e.to_string())?;
    let mut fields = data.split('\0');
    let code = fields.next_back().unwrap().to_owned();
    Ok(GeneratedBindings { code, source_files: fields.map(PathBuf::from).collect() })
}

pub fn generate_bindings(src: &str, opts: &BindgenOptions) -> Result<String, String> {
    Ok(generate("inline", src, opts)?.code)
}

pub fn generate_bindings_from_path(path: &Path, opts: &BindgenOptions) -> Result<GeneratedBindings, String> {
    generate("path", path.to_str().ok_or("non-UTF8 WIT path")?, opts)
}
"""


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("rust", type=Path, help="Checkout of Rust wtime at 2fe6f48")
    parser.add_argument("--goosew")
    parser.add_argument("--wtime-aot")
    args = parser.parse_args()
    tool = args.rust.resolve() / "tools/wtime-bindgen-macro"
    # Cargo compiles the original consumer and all host dependencies first.
    cargo = subprocess.run(["cargo", "test", "--locked", "--test", "macro_bindgen",
                            "--message-format=json-render-diagnostics"], cwd=tool,
                           stdout=subprocess.PIPE, text=True)
    libraries = set()
    for line in cargo.stdout.splitlines():
        if not line.startswith("{"):
            print(line)
            continue
        message = json.loads(line)
        if message["reason"] == "compiler-artifact":
            libraries.update(Path(f) for f in message["filenames"] if f.endswith(".rlib"))
    cargo.check_returncode()
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td).resolve()
        driver = build_test(tmp, "bindgen_macro", build.find_goosew(args.goosew), build.find_prev_wtime_aot(args.wtime_aot))
        env = dict(os.environ, GOOSE_BINDGEN_TEST=str(driver), CARGO_MANIFEST_DIR=str(tool))
        # A test launches rustc outside the pinned checkout with no manifest
        # directory. Use the same compiler there that built the proc macro.
        sysroot = subprocess.check_output(["rustc", "--print", "sysroot"], cwd=tool, text=True).strip()
        env["PATH"] = str(Path(sysroot) / "bin") + os.pathsep + env["PATH"]

        def rustc(*arguments):
            subprocess.run(["rustc", "--edition=2024", "-L", f"dependency={tmp}", *arguments],
                           env=env, cwd=tool, check=True, timeout=180)

        # The integration tests also launch rustc themselves and search next
        # to their executable. Exclude both original generator artifacts.
        for lib in libraries:
            if not lib.name.startswith("libwtime_bindgen"):
                (tmp / lib.name).symlink_to(lib)
        original = (tool.parent / "wtime-bindgen/src/lib.rs").read_text()
        start = original.rindex("#[derive(", 0, original.index("pub struct BindgenOptions"))
        end = original.index("\n}", original.index("pub struct GeneratedBindings")) + 2
        (tmp / "adapter.rs").write_text(original[start:end] + ADAPTER)
        adapter = tmp / "libwtime_bindgen.rlib"
        rustc("--crate-name=wtime_bindgen", "--crate-type=rlib", tmp / "adapter.rs", "-o", adapter)
        plugin = tmp / "libwtime_bindgen_macro.so"
        rustc("--crate-name=wtime_bindgen_macro", "--crate-type=proc-macro", "src/lib.rs",
              "--extern", f"wtime_bindgen={adapter}", "-o", plugin)
        links = ["--extern", f"wtime_bindgen_macro={plugin}"]
        for name in ("wtime_component_host", "wtime_aot_host"):
            lib, = tmp.glob(f"lib{name}-*.rlib")
            links.extend(["--extern", f"{name}={lib}"])
        rustc("--test", "tests/macro_bindgen.rs", *links, "--emit=link,dep-info", "--out-dir", tmp)
        tracking = (tmp / "macro_bindgen.d").read_text()
        for path in (tool / "tests/fixtures").rglob("*.wit"):
            if str(path) not in tracking:
                raise RuntimeError(f"rustc missed WIT dependency {path}")
        print("Running original macro consumer with the Goose generator", flush=True)
        subprocess.run([tmp / "macro_bindgen"], env=env, cwd=tool, check=True, timeout=180)


if __name__ == "__main__":
    main()
