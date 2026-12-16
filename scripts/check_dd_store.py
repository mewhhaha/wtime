"""Run dd_v8's unmodified pure Handle test against the pinned host and the Goose C Store."""
import argparse
import os
from pathlib import Path
import subprocess
import tempfile

from check_dd_workers import CASES, test_binary


def install(root):
    # Keep dd's original request and response policy, DDPW0001 compression,
    # checksum, wake checks, RuntimeHandle and the hibernation test intact.
    crate = root / "crates/dd_v8"
    source = crate / "src/wasm_api.rs"
    text = source.read_text()
    fixture = Path(__file__).resolve().parents[1] / "tests/fixtures/dd/store.rs.in"
    text += "\nmod goose {\nuse super::*;\n" + fixture.read_text() + "\n}\n"

    def replace(first, end, replacement):
        nonlocal text
        start = text.index(first, text.index("pub struct PureWasmInstance {"))
        stop = text.index(end, start)
        text = text[:start] + replacement + text[stop:]

    replace("    store: Store<PureWasmStoreData>", "    terminated:", """
    guest: goose::Guest,
    log_cb: Option<PureWasmLogFn>,
""")
    replace("        let engine = guest_wasm_engine()?;", "    pub fn handle(&self)", """
        // This integration only admits the original dd Handle fixture, which
        // declares a maximum of four 64 KiB pages.
        assert_eq!(module.entrypoint(), PureWasmEntrypoint::Handle);
        assert!(max_memory_bytes >= 4 * 65536 && module.has_dealloc);
        let guest = goose::Guest::new(&module.compiled.wasm_bytes)?;
        Ok(Self {
            module, guest, log_cb,
            terminated: Arc::new(AtomicBool::new(false)),
            alive: Arc::new(AtomicBool::new(true)),
        })
    }

""")
    replace("            self.store.data().active.clone(),", "            Arc::clone(&self.terminated)",
            "            Arc::new(Mutex::new(None)),\n")
    replace("        // Arm interruption only during", "            match self.module.entrypoint {", """
        let body = self.guest.request(request.body, now_ms, &self.terminated, cancel, &self.log_cb)?;
        let response = {
            let slice = body.as_slice();
""")
    replace("        if let Some(ref dealloc)", "        Ok(response)", "")
    replace("        let snap = self", "        // Drop Store before", "        let raw = self.guest.capture()?;\n")
    replace("        let snap = StoreSnapshot::from_bytes", "        Ok(instance)", """
        let instance = Self::new(module, max_memory_bytes, log_cb)?;
        instance.guest.restore(&raw)?;
""")
    source.write_text(text)
    script = crate / "build.rs"
    text = script.read_text()
    assert text.count("fn main() {") == 1
    script.write_text(text.replace("fn main() {", """fn main() {
    println!("cargo:rustc-link-search=native={}", std::env::var("GOOSE_STORE_LIB").unwrap());"""))

def replay(root, target, library=None, oracle=None):
    if not library:
        # Git archives retain old mtimes. A shared Cargo target may still
        # contain the previous run's adapter, so rebuild both touched inputs.
        (root / "crates/dd_v8/build.rs").touch()
        (root / "crates/dd_v8/src/wasm_api.rs").touch()
        test = root / "crates/dd_v8/tests/hibernation.rs"
        extra = Path(__file__).resolve().parents[1] / "tests/fixtures/dd/cancel.rs.in"
        test.write_text(test.read_text() + "\n" + extra.read_text())
    else:
        install(root)
        os.environ["GOOSE_STORE_LIB"] = str(library.parent)
    binary = test_binary(root, target)
    deps = subprocess.check_output(["readelf", "-d", binary])
    if (b"[libwtime_c_api.so]" in deps) != bool(library):
        raise AssertionError("dd test linked the wrong Store implementation")
    if oracle:
        run_cases(root, binary, oracle)
    run_cases(root, binary, library)


def run_cases(root, binary, library):
    env = os.environ.copy()
    if library:
        env["LD_LIBRARY_PATH"] = os.pathsep.join([str(library.parent), env.get("LD_LIBRARY_PATH", "")]).rstrip(":")
    for case, reason in ((CASES[0], "dd RuntimeHandle"),
                         ("cancel_one_invocation_then_reuse_the_tenant", "request cancellation")):
        out = subprocess.run([binary, "--exact", case, "--nocapture"], cwd=root / "crates/dd_v8",
                             capture_output=True, timeout=180, env=env)
        if out.returncode or b"1 passed" not in out.stdout:
            raise RuntimeError(f"{out.stdout!r} {out.stderr!r}")
        if library and f"C Store interrupted by {reason}: execution interrupted".encode() not in out.stderr:
            raise AssertionError(f"missing Store interrupt: {out.stderr!r}")
        print(f"{library or 'pinned Rust Store'} passed {case}", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("checkout", type=Path, help="trusted local dd checkout")
    parser.add_argument("--bin-dir", type=Path, default=Path("build"))
    parser.add_argument("--oracle", type=Path, help="also load Rust main's libwtime_c_api.so")
    parser.add_argument("--target-dir", type=Path, help="reuse previously built Cargo dependencies")
    args = parser.parse_args()
    oracle = args.oracle.resolve(strict=True) if args.oracle else None
    if oracle and oracle.name != "libwtime_c_api.so":
        parser.error("--oracle must name libwtime_c_api.so")
    library = (args.bin_dir / "libwtime_c_api.so").resolve(strict=True)
    revision = subprocess.check_output(["git", "-C", args.checkout, "rev-parse", "HEAD"], text=True).strip()
    print(f"Testing dd {revision}", flush=True)
    with tempfile.TemporaryDirectory() as work:
        root = Path(work).resolve() / "dd"
        root.mkdir()
        with tempfile.TemporaryFile() as archive:
            subprocess.run(["git", "-C", args.checkout, "archive", revision], stdout=archive, check=True)
            archive.seek(0)
            subprocess.run(["tar", "-xf", "-"], cwd=root, stdin=archive, check=True)
        target = args.target_dir.resolve() if args.target_dir else root.parent / "target"
        replay(root, target)
        replay(root, target, library, oracle)


if __name__ == "__main__":
    main()
