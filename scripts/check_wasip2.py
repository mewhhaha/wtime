"""Compile Rust wasip2 guests and compare their raw component execution."""
import argparse
from pathlib import Path
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
ARGS = r"""
use std::time::{Duration, Instant, SystemTime};
fn main() {
    let now = Instant::now();
    std::thread::sleep(Duration::from_millis(5));
    assert!(now.elapsed() >= Duration::from_millis(5));
    assert!(SystemTime::now() > SystemTime::UNIX_EPOCH);
    let args: Vec<_> = std::env::args().skip(1).collect();
    eprintln!("args={args:?}");
    println!("{} {}", std::env::var("A").unwrap(), std::env::var("B").unwrap());
}
"""

# Exercise the guest adapter's borrowed handle list and indirect list<u32>
# return, including repeated handles and a timer that should remain pending.
POLL = r"""
#[link(wasm_import_module = "wasi:clocks/monotonic-clock@0.2.0")]
unsafe extern "C" {
    #[link_name="subscribe-duration"]
    fn subscribe(ns: u64) -> u32;
}

#[link(wasm_import_module = "wasi:io/poll@0.2.0")]
unsafe extern "C" {
    #[link_name="poll"]
    fn wait(handles: *const u32, length: usize, result: *mut u32);
    #[link_name="[resource-drop]pollable"]
    fn release(handle: u32);
}

fn main() {
    unsafe {
        let future = subscribe(60_000_000_000);
        let immediate = subscribe(0);
        let mut result = [0; 2];
        wait([future, immediate, immediate].as_ptr(), 3, result.as_mut_ptr());
        let indices = Vec::from_raw_parts(result[0] as *mut u32, result[1] as usize, result[1] as usize);
        println!("ready={indices:?}");
        release(immediate);
        release(future);
    }
}
"""


def compile_guest(reference, tmp, name, source):
    src = tmp / f"{name}.rs"
    src.write_text(source)
    wasm = src.with_suffix(".wasm")
    subprocess.run(["rustc", "--edition=2024", "--target", "wasm32-wasip2", "-O",
                    src, "-o", wasm], cwd=reference, check=True)
    return wasm


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path, help="Rust wtime checkout at 2fe6f48")
    parser.add_argument("--oracle", type=Path, help="Also execute each guest in Rust wtime-run")
    parser.add_argument("--runner", type=Path, default=ROOT / "build/wtime-run")
    args = parser.parse_args()
    test = args.reference / "tools/wtime-component-host/tests/precompile_cwasm.rs"
    # This exercises the original guest as a component. The Rust test also
    # precompiles it and deserializes the result in a fresh Engine.
    case = test.read_text().split("fn real_wasip2_component_precompiled_cwasm_round_trip_and_execution()", 1)[1]
    source = case.split('r#"', 1)[1].split('"#', 1)[0]
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        hello = compile_guest(args.reference, tmp, "hello_cwasm", source)
        cli = compile_guest(args.reference, tmp, "arguments", ARGS)
        poll = compile_guest(args.reference, tmp, "poll", POLL)
        cases = [
            ([hello], b"hello-from-cwasm:unknown:5050\n", b""),
            (["--env", "CWASM_WHO=track3", hello], b"hello-from-cwasm:track3:5050\n", b""),
            (["--env", "A=café", "--env=B=x=y", cli, "--", "", "two words", "--", "hello"],
             "café x=y\n".encode(), b'args=["", "two words", "--", "hello"]\n'),
            ([poll], b"ready=[1, 2]\n", b""),
        ]
        for runner in filter(None, [args.oracle, args.runner]):
            for argv, stdout, stderr in cases:
                run = subprocess.run([runner, *argv], timeout=20, capture_output=True)
                if (run.returncode, run.stdout, run.stderr) != (0, stdout, stderr):
                    raise SystemExit(f"{runner} {argv}: got {run.returncode} {run.stdout!r} {run.stderr!r}")
            print(f"{runner}: {len(cases)} wasip2 guest executions matched")


if __name__ == "__main__":
    main()
