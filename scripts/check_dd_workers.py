"""Run dd_v8's original worker tests with stock and Goose-generated native guest images."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile

import build
from check_scriptw import check_elf
from test import build_linux_test, build_test


CASES = (
    "pure_wasm_instance_handle_hibernation_and_termination",
    "hibernate_wake_preserves_aot_webassembly_memory_and_globals",
    "shared_wasm_memory_aliases_js_and_guest_across_growth",
    "private_wasm_memory_views_alias_and_detach_on_guest_growth",
    "wasm_memory_imports_survive_wake_with_the_same_backing",
)


def adapter(root):
    path = root / "crates/dd_v8/src/wasm_api.rs"
    source = path.read_text()
    marker = "            config.wasm_memory_views(true);"
    compile_call = '''    let module = Module::new(engine, bytes)
        .map_err(|e| Error::new(format!("WebAssembly AOT compile failed: {e}")))?;'''
    if source.count(marker) != 1 or source.count(compile_call) != 1:
        raise ValueError(f"{path}: review updated worker engine and module construction")
    source = source.replace(marker, marker + '''
            config.module_version(wasmtime::ModuleVersionStrategy::Custom(GOOSE_VERSION.into())).unwrap();
            if std::env::var_os("WTIME_DD_REQUIRE_MPK").is_some() {
                config.memory_protection_keys(wasmtime::Enabled::Yes);
            }''')
    source = source.replace(compile_call, '    let module = goose_worker_module(engine, bytes);')
    source += f'\nconst GOOSE_VERSION: &str = "dd-goose-{build.bundle_build_id().hex()}";\n'
    path.write_text(source + (build.ROOT / "tests/fixtures/dd/compile.rs.in").read_text())


def test_binary(root, target):
    output = subprocess.check_output(["cargo", "test", "--locked", "-p", "dd_v8",
                                      "--test", "hibernation", "--target-dir", target,
                                      "--no-run", "--message-format=json-render-diagnostics"], cwd=root)
    artifacts = [json.loads(line) for line in output.splitlines()]
    binary, = [a["executable"] for a in artifacts if a.get("executable")
               and a["target"]["name"] == "hibernation"]
    return binary


def verify(root, binary, work, compiler=None, require_keys=False):
    # The isolate budget test allocates only JS memories. It never invokes
    # the module compiler, so count it once on the unmodified host.
    cases = CASES if compiler else (*CASES, "js_memories_share_the_isolate_guest_byte_budget")
    for case in cases:
        directory = work / case
        directory.mkdir(parents=True)
        env = os.environ.copy()
        env.pop("WTIME_DD_REQUIRE_MPK", None)
        if compiler:
            env.update(WTIME_DD_COMPILER=str(compiler), WTIME_DD_WORK=str(directory))
            if require_keys:
                env["WTIME_DD_REQUIRE_MPK"] = "1"
        result = subprocess.run([binary, "--exact", case, "--nocapture"], cwd=root / "crates/dd_v8",
                                env=env, capture_output=True, timeout=180)
        if result.returncode or b"1 passed" not in result.stdout:
            raise RuntimeError(f"{case} exited {result.returncode}\n{result.stdout!r}\n{result.stderr!r}")
        if compiler:
            images = list(directory.glob("*/worker.cwasm"))
            if not images or result.stderr.splitlines().count(b"Loaded Goose worker") != len(images):
                raise AssertionError(f"{case}: missing native worker load confirmation")
            for image in images:
                check_elf(image, 3)
        print(f"PASS {work.name} {case}", flush=True)


def replay_worker(tmp, compiler, goosew, bootstrap, require_keys):
    # Use the exact input saved by the dd adapter. The local Store needs a
    # metered image for cooperative termination and its own version policy.
    source, = (tmp / "goose" / CASES[0]).glob("*/worker.wasm")
    image = tmp / "metered.cwasm"
    subprocess.run([compiler, "--allow-files", tmp, "--", source, image, "--fuel"],
                   check=True, timeout=30)
    check_elf(image, 3)
    binary = build_linux_test(tmp, "dd_worker", goosew, bootstrap, memory_views=True)
    command = [binary, "--allow-files", tmp, "--", image]
    subprocess.run(command, check=True, timeout=30)
    if require_keys:
        subprocess.run([*command, "--require-mpk"], check=True, timeout=30)


def add_exchange(root):
    # Copy the actual request/wake flow. Keep dd's original tests untouched.
    path = root / "crates/dd_v8/tests/hibernation.rs"
    src = path.read_text()
    case = src.split("fn " + CASES[0] + "() {", 1)[1].split("\n}", 1)[0]
    marker = '    let hib_bytes = inst.hibernate().expect("hibernate pure wasm");'
    assert case.count(marker) == case.count('b"2T:beta"') == 1
    case = case.replace(marker, marker + '''
    let root = std::path::PathBuf::from(std::env::var_os("WTIME_DD_WORK").unwrap());
    std::fs::write(root.join("in.ddpw"), hib_bytes).unwrap();
    let result = std::process::Command::new("python3").arg("-B")
        .arg(std::env::var_os("WTIME_DD_BRIDGE").unwrap()).arg(&root).status().unwrap();
    assert!(result.success());
    let hib_bytes = std::fs::read(root.join("out.ddpw")).unwrap();''')
    case = case.replace('b"2T:beta"', 'b"3T:beta"')
    path.write_text(src + "\n#[test]\nfn goose_snapshot_exchange() {" + case + "\n}\n")


def exchange(root, binary, tmp, compiler):
    work = tmp / "exchange"
    work.mkdir()
    bridge = Path(__file__).with_name("check_dd_snapshot.py").resolve()
    env = dict(os.environ, WTIME_DD_COMPILER=str(compiler), WTIME_DD_WORK=str(work),
               WTIME_DD_BRIDGE=str(bridge))
    env.pop("WTIME_DD_REQUIRE_MPK", None)
    subprocess.run([binary, "--exact", "goose_snapshot_exchange", "--nocapture"],
                   cwd=root / "crates/dd_v8", env=env, check=True, timeout=180)
    assert (work / "out.ddpw").is_file()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("checkout", type=Path, help="Trusted local Git checkout of dd")
    parser.add_argument("--require-mpk", action="store_true", help="Also test the Rust host with MPK required")
    args = parser.parse_args()
    revision = subprocess.check_output(["git", "-C", args.checkout, "rev-parse", "HEAD"], text=True).strip()
    print(f"Testing dd {revision}", flush=True)
    with tempfile.TemporaryDirectory() as work:
        tmp = Path(work).resolve()
        root = tmp / "dd"
        root.mkdir()
        with tempfile.TemporaryFile() as archive:
            subprocess.run(["git", "-C", args.checkout, "archive", revision], stdout=archive, check=True)
            archive.seek(0)
            subprocess.run(["tar", "-xf", "-"], cwd=root, stdin=archive, check=True)
        target = tmp / "target"
        verify(root, test_binary(root, target), tmp / "stock")
        adapter(root)
        add_exchange(root)
        goosew, bootstrap = build.find_goosew(None), build.find_prev_wtime_aot(None)
        compiler = build_test(tmp, "store_compile", goosew, bootstrap)
        binary = test_binary(root, target)
        verify(root, binary, tmp / "goose", compiler)
        if args.require_mpk:
            verify(root, binary, tmp / "goose-mpk", compiler, True)
        replay_worker(tmp, compiler, goosew, bootstrap, args.require_mpk)
        exchange(root, binary, tmp, compiler)


if __name__ == "__main__":
    main()
