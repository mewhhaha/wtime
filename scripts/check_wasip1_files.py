#!/usr/bin/env python3
"""Run the original Preview 1 filesystem tests through Goose guest memory and imports."""

import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import tempfile

import build

ROOT = Path(__file__).resolve().parents[1]
# Preserve the original test functions, guest builder, assertions, external file
# operations and thread interleavings. Only the harness boundary crosses a pipe.
HARNESS = r"""
use std::io::{Read, Write};
use std::process::{Child, Command, Stdio};

struct Mounts(Vec<(PathBuf, String, bool)>, Option<DeterministicClock>);
impl Mounts {
    fn new() -> Self { Self(vec![], None) }
    fn preopened_dir(mut self, host: &Path, guest: &str, dir: DirPerms, file: FilePerms) -> Result<Self, ()> {
        assert_eq!(dir.contains(DirPerms::MUTATE), file.contains(FilePerms::WRITE));
        self.0.push((host.into(), guest.into(), file.contains(FilePerms::WRITE)));
        Ok(self)
    }
    fn clock(mut self, clock: WasiClock) -> Self {
        let WasiClock::Deterministic(c) = clock else { panic!() };
        self.1 = Some(c);
        self
    }
    fn build(self) -> Self { self }
}

struct Harness { child: Child, now: u64 }
impl Drop for Harness {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let status = self.child.wait().unwrap();
        if !std::thread::panicking() { assert!(status.success()); }
    }
}
impl Harness {
    fn new(ctx: Mounts) -> Self {
        let fixture = std::env::var("FIXTURE").unwrap();
        assert_eq!(build_harness_wasm(), fs::read(&fixture).unwrap());
        let mut cmd = Command::new(std::env::var("GOOSE_HOST").unwrap());
        cmd.args(["--allow-files", "/", "--", &fixture]);
        for (host, guest, write) in ctx.0 {
            cmd.arg(host).arg(guest).arg(if write { "rw" } else { "ro" });
        }
        let child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        let mut h = Self { child, now: 0 };
        if let Some(c) = ctx.1 {
            let mut clock = c.realtime_ns().to_le_bytes().to_vec();
            clock.extend(c.monotonic_ns().to_le_bytes());
            h.request(3, 0, &clock, 0);
        }
        h
    }
    fn request(&mut self, op: u32, addr: u32, bytes: &[u8], len: usize) -> Vec<u8> {
        let mut frame = vec![];
        for v in [op, addr, bytes.len() as u32, len as u32] { frame.extend(v.to_le_bytes()); }
        frame.extend(bytes);
        self.child.stdin.as_mut().unwrap().write_all(&frame).unwrap();
        let mut out = vec![0; len];
        self.child.stdout.as_mut().unwrap().read_exact(&mut out).unwrap();
        out
    }
    fn call_errno(&mut self, name: &str, args: &[Value]) -> u16 {
        let mut bytes = name.as_bytes().to_vec();
        for arg in args {
            let (ty, v) = match arg {
                Value::I32(x) => (0, *x as u32 as u64),
                Value::I64(x) => (1, *x as u64),
                _ => panic!(),
            };
            bytes.push(ty);
            bytes.extend(v.to_le_bytes());
        }
        let reply = self.request(0, name.len() as u32, &bytes, 12);
        self.now = u64::from_le_bytes(reply[4..].try_into().unwrap());
        let errno = u32::from_le_bytes(reply[..4].try_into().unwrap());
        if errno != 0 { eprintln!("{name} returned errno {errno}"); }
        errno.try_into().unwrap()
    }
    fn write(&mut self, addr: u32, bytes: &[u8]) { self.request(1, addr, bytes, 0); }
    fn read(&mut self, addr: u32, len: usize) -> Vec<u8> { self.request(2, addr, &[], len) }
"""


# The original builder does not include these five imports. Run a second
# module through both engines, preserving the unmodified 36-import run above.
EXTRA_IMPORTS = """
    ImportSpec { name: "fd_renumber", params: &[I32,I32], results: &[I32] },
    ImportSpec { name: "fd_filestat_set_times", params: &[I32,I64,I64,I32], results: &[I32] },
    ImportSpec { name: "path_link", params: &[I32,I32,I32,I32,I32,I32,I32], results: &[I32] },
    ImportSpec { name: "path_symlink", params: &[I32,I32,I32,I32,I32], results: &[I32] },
    ImportSpec { name: "path_readlink", params: &[I32,I32,I32,I32,I32,I32], results: &[I32] },
"""
EXTRA = r"""
#[test]
fn links_poll_and_renumber() {
    use Value::{I32, I64};
    let dir = TempDir::new("extra-operations");
    fs::write(dir.path().join("orig"), b"abcd").unwrap();
    let ctx = WasiCtxBuilder::new()
        .preopened_dir(dir.path(), "/sandbox", DirPerms::all(), FilePerms::all()).unwrap().build();
    let mut h = Harness::new(ctx);
    h.write(100, b"origlinkalias");
    assert_eq!(h.call_errno("path_symlink", &[I32(100),I32(4),I32(3),I32(104),I32(4)]), 0);
    assert_eq!(h.call_errno("path_readlink", &[I32(3),I32(104),I32(4),I32(150),I32(3),I32(160)]), 0);
    assert_eq!(h.read_u32(160), 3);
    assert_eq!(h.read(150,3), b"ori");
    assert_eq!(h.call_errno("path_link", &[I32(3),I32(1),I32(104),I32(4),I32(3),I32(108),I32(5)]), 0);
    assert!(!dir.path().join("alias").is_symlink());
    let (rc, fd) = h.path_open(3, 0, "alias", 0, rights::file_base_rights(FilePerms::all()), 0, 0);
    assert_eq!(rc, 0);
    let at = 1_700_000_000_000_000_000i64;
    assert_eq!(h.call_errno("fd_filestat_set_times", &[I32(fd as i32),I64(0),I64(at),I32(4)]), 0);
    let modified = fs::metadata(dir.path().join("orig")).unwrap().modified().unwrap();
    assert_eq!(modified.duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos(), at as u128);
    assert_eq!(h.call_errno("fd_renumber", &[I32(fd as i32),I32(1024)]), 0);
    assert_eq!(h.call_errno("fd_close", &[I32(fd as i32)]), Errno::Badf.raw());
    let mut sub = [0u8;48];
    sub[8] = poll::EVENTTYPE_FD_READ;
    sub[16..20].copy_from_slice(&1024u32.to_le_bytes());
    h.write(256, &sub);
    assert_eq!(h.call_errno("poll_oneoff", &[I32(256),I32(320),I32(1),I32(380)]), 0);
    assert_eq!(h.read_u32(328), 1 << 16);
    assert_eq!(h.read_u64(336), 4);
    assert_eq!(h.call_errno("fd_renumber", &[I32(1), I32(10)]), 0);
    assert_eq!(h.call_errno("fd_fdstat_get", &[I32(10), I32(400)]), 0);
    assert_eq!(h.read_u64(408), rights::STDOUT_RIGHTS);
    assert_eq!(h.call_errno("fd_renumber", &[I32(1024), I32(1)]), 0);
    h.write_iov(500, &[(520, 8)]);
    assert_eq!(h.call_errno("fd_read", &[I32(1),I32(500),I32(1),I32(540)]), 0);
    assert_eq!(h.read_u32(540), 4);
    assert_eq!(h.read(520,4), b"abcd");
    assert_eq!(h.call_errno("fd_close", &[I32(1)]), 0);
    assert_eq!(h.call_errno("fd_close", &[I32(1)]), Errno::Badf.raw());
}
"""


def run_cases(root, exe, names, env=None):
    result = subprocess.run([exe, "--exact", *names], cwd=root, env=env, text=True,
                            stdout=subprocess.PIPE, timeout=120)
    print(result.stdout, end="")
    result.check_returncode()
    passed = set(re.findall(r"^test (\w+) \.\.\. ok$", result.stdout, re.M))
    if passed != set(names):
        raise AssertionError(f"unmatched tests {passed ^ set(names)}")


def run_tests(reference, tmp, host):
    root = reference.resolve() / "tools/wtime-wasi"
    src = (root / "tests/wasi_preview1.rs").read_text()
    tests = [t for t in re.findall(r"^fn \w+\(\) \{.*?^\}", src, re.M | re.S) if ".preopened_dir(" in t]
    if len(tests) != 7:
        raise AssertionError(f"expected seven filesystem tests, found {len(tests)}")
    result = subprocess.run(
        ["cargo", "test", "--locked", "--test", "wasi_preview1", "--no-run", "--message-format=json"],
        cwd=root, text=True, stdout=subprocess.PIPE, check=True,
    )
    artifacts = [json.loads(line) for line in result.stdout.splitlines()]
    targets = {a["target"]["name"]: a for a in artifacts if a["reason"] == "compiler-artifact"}
    names = [t.split("(")[0][3:] for t in tests]
    run_cases(root, targets["wasi_preview1"]["executable"], names)
    # Query the guest's virtual clock after poll_oneoff instead of the Rust clock.
    cases = "\n".join("#[test]\n" + t for t in tests)
    cases = cases.replace("WasiCtxBuilder::new()", "Mounts::new()").replace("det_clock.monotonic_ns()", "h.now")
    methods = src[src.index("    fn read_u32("):src.index("#[test]")]
    # The pipe needs mutable access even for reads of guest memory.
    methods = methods.replace("&self, addr:", "&mut self, addr:").replace("&self, mut addr:", "&mut self, mut addr:")
    source = tmp / "p1.rs"
    source.write_text(src[:src.index("struct Harness")] + HARNESS + methods + cases)
    exe = tmp / "p1"
    command = ["rustc", "--edition=2024", "-Aunused", "--test", source, "-o", exe]
    for name in ("wtime_runtime", "wtime_wasi"):
        lib = next(Path(p) for p in targets[name]["filenames"] if p.endswith(".rlib"))
        command.extend(["-L", f"dependency={lib.parent}", "--extern", f"{name}={lib}"])
    subprocess.run(command, cwd=root, check=True)
    env = {**os.environ, "GOOSE_HOST": str(host), "FIXTURE": str(ROOT / "tests/fixtures/wasi/preview1.wasm")}
    run_cases(root, exe, names, env)
    extra = src.replace("const ALL_WASI_IMPORTS: &[ImportSpec] = &[",
                        "const ALL_WASI_IMPORTS: &[ImportSpec] = &[" + EXTRA_IMPORTS)
    env["FIXTURE"] = str(tmp / "extended.wasm")
    for use_goose in (False, True):
        if use_goose:
            text = extra[:extra.index("struct Harness")] + HARNESS + methods
            text += EXTRA.replace("WasiCtxBuilder::new()", "Mounts::new()")
        else:
            text = extra[:extra.index("#[test]")] + EXTRA.replace(
                "let dir = TempDir", 'fs::write(std::env::var("FIXTURE").unwrap(), build_harness_wasm()).unwrap(); let dir = TempDir')
        source.write_text(text)
        subprocess.run(command, cwd=root, check=True)
        run_cases(root, exe, ["links_poll_and_renumber"], env)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("--goosew")
    parser.add_argument("--wtime-aot")
    args = parser.parse_args()
    goosew = build.find_goosew(args.goosew)
    bootstrap = build.find_prev_wtime_aot(args.wtime_aot)
    with tempfile.TemporaryDirectory() as td:
        tmp = Path(td)
        wasm = tmp / "p1.wasm"
        host = tmp / "p1.elf"
        build.build_linux_host(goosew, ["--target", "wasm-direct", "--wasm-memory64",
                               "--wasm-max-pages", "262144", "-O2", "-o", str(wasm)], "test_preview1_files.goose")
        build.link_linux_host(goosew, bootstrap, build.digest(Path(bootstrap)), tmp, "-O2", wasm, host)
        run_tests(args.reference, tmp, host)


if __name__ == "__main__":
    main()
