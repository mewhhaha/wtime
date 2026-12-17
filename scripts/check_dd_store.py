"""Run dd_v8's Handle and Fetch tests against the pinned host and the Goose C Store."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile

from check_dd_workers import CASES, test_binary


def install(root, keyed):
    # Keep dd's original request and response policy, DDPW0001 compression,
    # checksum, wake checks, RuntimeHandle and the hibernation test intact.
    crate = root / "crates/dd_v8"
    source = crate / "src/wasm_api.rs"
    text = source.read_text()
    fixture = Path(__file__).resolve().parents[1] / "tests/fixtures/dd/store.rs.in"
    client = fixture.read_text()
    text += "\nmod goose {\nuse super::*;\n" + client + "\n}\n"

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
        let limit = if max_memory_bytes == 0 { DEFAULT_GUEST_WASM_MAX_MEMORY_BYTES } else { max_memory_bytes };
        let guest = goose::Guest::new(&module.compiled.wasm_bytes, limit)?;
        Ok(Self {
            module, guest, log_cb,
            terminated: Arc::new(AtomicBool::new(false)),
            alive: Arc::new(AtomicBool::new(true)),
        })
    }

""")
    replace("            self.store.data().active.clone(),", "            Arc::clone(&self.terminated)",
            "            Arc::new(Mutex::new(None)),\n")
    replace("        // Arm interruption only during", "        let encoded_req:", """
        if self.terminated.load(Ordering::Acquire) {
            return Err(Error::new("pure-Wasm worker execution terminated"));
        }
""")
    replace("        let req_ptr = if req_len > 0", "        if resp_len > MAX_PURE_WASM_FRAME_BYTES", """
        let (req_ptr, packed) = self.guest.request(
            self.module.entrypoint, &encoded_req, now_ms, &self.terminated, cancel, &self.log_cb,
        )?;
        let resp_ptr = packed as u32 as usize;
        let resp_len = (packed >> 32) as usize;
""")
    replace("            let data = self.memory.data(&self.store);", "            match self.module.entrypoint {", """
            let body = self.guest.read(resp_ptr, resp_len)?;
            let slice = body.as_slice();
""")
    replace("        if let Some(ref dealloc)", "        Ok(response)", """
        if self.module.has_dealloc {
            self.guest.dealloc(req_ptr, req_len as u32);
            self.guest.dealloc(resp_ptr as u32, resp_len as u32);
        }
""")
    replace("        let snap = self", "        // Drop Store before", "        let raw = self.guest.capture()?;\n")
    replace("        let snap = StoreSnapshot::from_bytes", "        Ok(instance)", """
        let instance = Self::new(module, max_memory_bytes, log_cb)?;
        instance.guest.restore(&raw)?;
""")
    source.write_text(text)
    script = crate / "build.rs"
    text = script.read_text()
    assert text.count("fn main() {") == 1
    flags = 'println!("cargo:rustc-check-cfg=cfg(wtime_keyed)");'
    if keyed:
        flags += 'println!("cargo:rustc-cfg=wtime_keyed");'
    script.write_text(text.replace("fn main() {", "fn main() {\n" + flags + """
    println!("cargo:rustc-link-search=native={}", std::env::var("GOOSE_STORE_LIB").unwrap());"""))


def no_keys(library, cc, qemu):
    root = Path(__file__).resolve().parents[1]
    test = library.parent / "check-no-keys"
    subprocess.run([cc, "-std=c99", "-I", root / "include", root / "tests/fixtures/dd/no-keys.c",
                    "-L", library.parent, f"-Wl,-rpath,{library.parent}", "-lwtime_c_api", "-o", test],
                   check=True)
    subprocess.run([qemu, "-cpu", "Nehalem", test], check=True, timeout=30)
    print("Nehalem rejected required keys and admitted the ordinary Store", flush=True)


def service_binary(root, target, library):
    # dd_v8 also builds the service bootstrap image. Its build script can
    # depend on the same DSO as the test executable.
    env = os.environ.copy()
    if library:
        env["LD_LIBRARY_PATH"] = os.pathsep.join([str(library.parent), env.get("LD_LIBRARY_PATH", "")]).rstrip(":")
    output = subprocess.check_output(["cargo", "test", "--locked", "-p", "runtime", "--lib",
                                      "--target-dir", target, "--no-run",
                                      "--message-format=json-render-diagnostics"], cwd=root, env=env)
    artifacts = [json.loads(line) for line in output.splitlines()]
    binary, = [a["executable"] for a in artifacts if a.get("executable") and a["target"]["name"] == "runtime"]
    return binary


def replay(root, target, library=None, oracle=None, keyed=False, service=False):
    if not library:
        # Git archives retain old mtimes. A shared Cargo target may still
        # contain the previous run's adapter, so rebuild both touched inputs.
        (root / "crates/dd_v8/build.rs").touch()
        (root / "crates/dd_v8/src/wasm_api.rs").touch()
        if not service:
            test = root / "crates/dd_v8/tests/hibernation.rs"
            fixtures = Path(__file__).resolve().parents[1] / "tests/fixtures/dd"
            subprocess.run(["wat2wasm", fixtures / "fetch.wat", "-o", test.with_name("fetch.wasm")], check=True)
            with test.open("a") as out:
                for name in ["cancel", "fetch", "limits"] + (["keys"] if keyed else []):
                    out.write("\n" + (fixtures / f"{name}.rs.in").read_text())
    else:
        install(root, keyed)
        os.environ["GOOSE_STORE_LIB"] = str(library.parent)
    binary = service_binary(root, target, library) if service else test_binary(root, target)
    deps = subprocess.check_output(["readelf", "-d", binary])
    if (b"[libwtime_c_api.so]" in deps) != bool(library):
        raise AssertionError("dd test linked the wrong Store implementation")
    if oracle:
        run_cases(root, binary, oracle, False, service)
    run_cases(root, binary, library, keyed, service)


def run_cases(root, binary, library, keyed, service):
    env = os.environ.copy()
    env.pop("WTIME_DD_CHECK_COUNTER", None)
    if not service:
        env["WTIME_DD_CHECK_COUNTER"] = "1"
    if library:
        env["LD_LIBRARY_PATH"] = os.pathsep.join([str(library.parent), env.get("LD_LIBRARY_PATH", "")]).rstrip(":")
    cases = [(CASES[0], "dd RuntimeHandle"),
             ("cancel_one_invocation_then_reuse_the_tenant", "request cancellation"),
             ("fetch_frames_survive_hibernation_and_reuse", None)]
    if not library or keyed:
        cases.append(("worker_memory_budget_and_restore", None))
    if library and keyed:
        cases.append(("worker_key_ownership_and_exhaustion", None))
    if service:
        listed = subprocess.check_output([binary, "--list"], env=env, text=True)
        cases = [(line.removesuffix(": test"), None) for line in listed.splitlines()
                 if "::wasm_workers::" in line and line.endswith(": test")]
        if len(cases) != 6:
            raise AssertionError(f"review dd service test inventory: {cases}")
    for case, reason in cases:
        out = subprocess.run([binary, "--exact", case, "--nocapture"], cwd=root / ("crates/runtime" if service else "crates/dd_v8"),
                             capture_output=True, timeout=180, env=env)
        if out.returncode or b"1 passed" not in out.stdout:
            raise RuntimeError(f"{out.stdout!r} {out.stderr!r}")
        if library and reason and f"C Store interrupted by {reason}: execution interrupted".encode() not in out.stderr:
            raise AssertionError(f"missing Store interrupt: {out.stderr!r}")
        if library and service:
            js = "::js_worker_" in case
            if (b"Created C worker Store" in out.stderr) == js:
                raise AssertionError(f"unexpected Store selection for {case}: {out.stderr!r}")
            if js:
                print(f"Rust JS control passed {case}", flush=True)
                continue
            if "timeout_terminates" in case and b"execution interrupted" not in out.stderr:
                raise AssertionError(f"missing timed interruption: {out.stderr!r}")
        print(f"{library or 'pinned Rust Store'} passed {case}", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("checkout", type=Path, help="trusted local dd checkout")
    parser.add_argument("--bin-dir", type=Path, default=Path("build"))
    parser.add_argument("--oracle", type=Path, help="also load Rust main's libwtime_c_api.so")
    parser.add_argument("--target-dir", type=Path, help="reuse previously built Cargo dependencies")
    parser.add_argument("--require-mpk", action="store_true", help="build the private keyed Goose worker library")
    parser.add_argument("--service", action="store_true", help="run the six original runtime deployment cases")
    parser.add_argument("--qemu", help="also check required-key rejection on emulated Nehalem")
    parser.add_argument("--cc", default="cc", help="compiler for the optional Nehalem client")
    args = parser.parse_args()
    if args.qemu and not args.require_mpk:
        parser.error("--qemu requires --require-mpk")
    if args.require_mpk and args.oracle:
        parser.error("the Rust C API lacks the keyed constructor, run --oracle separately")
    oracle = args.oracle.resolve(strict=True) if args.oracle else None
    if oracle and oracle.name != "libwtime_c_api.so":
        parser.error("--oracle must name libwtime_c_api.so")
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
        if args.require_mpk:
            import build
            cache = root.parent / "cache"
            cache.mkdir()
            library = root.parent / "libwtime_c_api.so"
            build.build_c_library(build.find_goosew(None), build.find_prev_wtime_aot(None),
                                  "-O2", cache, library, entrypoint="c_api_worker.goose")
            if args.qemu:
                no_keys(library, args.cc, args.qemu)
        else:
            library = (args.bin_dir / "libwtime_c_api.so").resolve(strict=True)
        replay(root, target, keyed=args.require_mpk, service=args.service)
        replay(root, target, library, oracle, keyed=args.require_mpk, service=args.service)


if __name__ == "__main__":
    main()
