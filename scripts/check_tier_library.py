"""Run the original auto_tier example tests against the private Goose host compiler."""
import argparse
import errno
import json
import os
import re
import tarfile
from pathlib import Path
import shutil
import subprocess
import tempfile

from package_aot import package

ROOT = Path(__file__).resolve().parents[1]


def replace(src, start, end, text):
    a = src.index(start)
    return src[:a] + text + src[src.index(end, a):]


def adapt(example, stage):
    # Only adjust the cache location. Pass it at process launch, before
    # loading the compiler. Keep the fixture assertions and WAT intact.
    main = (example / "main.rs").read_text()
    main = 'mod native;\n' + main[main.index('#[cfg(all(test,'):]
    main = replace(main, 'let tmp = std::env::temp_dir()', 'let guest =',
                   'let tmp = std::path::PathBuf::from(std::env::var_os("WTIME_AOT_TIER_CACHE").unwrap());\n')
    (stage / "src/lib.rs").write_text(main)
    native = (example / "native.rs").read_text()
    adapter = (ROOT / "tests/fixtures/aot/tier_adapter.rs").read_text()
    native = replace(native, "use wtime_aot::", "type MemData", adapter)
    native = replace(native, "    #[cfg(test)]\n    slots:", "    pub bytes", "")
    native = replace(native, '        let (_, isa)', '        let owner =', '''
        assert!(mode == "auto" || mode == "baseline");
        assert_eq!(jobs, 1);
        assert_eq!(cache, std::env::var_os("WTIME_AOT_TIER_CACHE").as_deref().map(std::path::Path::new));
        let (image, compiled) = TieringPlan::start(&wasm)?;
        let plan = (mode == "auto").then_some(compiled);
''')
    native = replace(native, '            #[cfg(test)]\n            slots:', '            // SAFETY: ctx', '')
    native = native.replace('    pub bytes: usize,', '').replace('            bytes: image.len(),', '')
    native = replace(native, '        let slots =', '    pub fn poll', '''
        self.session.as_ref().unwrap().counts().to_vec()
    }

''')
    (stage / "src/native.rs").write_text(native)
    cb = (example / "native/callbacks.rs").read_text()
    cb = replace(cb, '    let (_, isa)', '    let plan = Arc',
                 '    let (image, plan) = TieringPlan::start(&wasm).unwrap();\n')
    cb = replace(cb, '            let count = ctx', '            release(',
                 '            let count = host.session.as_ref().unwrap().counts()[0];\n')
    (stage / "src/native/callbacks.rs").write_text(cb)


def admission(lib):
    """Match both error codes and verify that failures leave the output alone."""
    import ctypes as c
    library = c.CDLL(str(lib))
    compile_guest = library.wtime_tier_compile_v1
    compile_guest.argtypes = [c.c_char_p, c.c_size_t, c.c_char_p, c.c_size_t,
                              c.c_uint64, c.POINTER(c.c_void_p)]
    drop = library.wtime_tier_module_drop_v1
    drop.restype = None
    drop.argtypes = [c.c_void_p]
    cases = [
        ('', -2), ('(func)', 0), ('(memory i64 1)(func)', -2),
        ('(memory 1)(memory 1)(func)', -2), ('(memory 1 4 shared)(func)', -2),
        ('(table 1 funcref)(func (drop(table.size)))', 0),
        ('(table 1 funcref)(func (drop(table.get(i32.const 0))))', -2),
        ('(global v128 (v128.const i64x2 0 0)) (func)', -2),
        ('(table 1 1 externref) (func (table.set(i32.const 0)(ref.null extern)))', 0),
    ]

    def check(raw, cpu, timeout, expect):
        handle = c.c_void_p()
        fd = compile_guest(raw, len(raw), cpu, len(cpu), timeout, c.byref(handle))
        assert min(fd, 0) == expect and bool(handle) == (fd >= 0), (lib, cpu, fd, expect)
        if fd >= 0:
            drop(handle)
            try:
                os.fstat(fd)
            except OSError as error:
                assert error.errno == errno.EBADF
            else:
                raise AssertionError("borrowed fd still open after module drop")

    for body, status in cases:
        raw = subprocess.check_output(['wat2wasm', '--enable-all', '-', '-o', '-'],
                                      input=f"(module {body})".encode())
        check(raw, b'generic', 10**10, status)
        check(raw, b'native', 1, -1)
    check(raw, b'unknown-cpu', 10**10, -1)
    check(b'bad', b'generic', 10**10, -1)
    check(raw, b'generic', 0, -1)
    return raw


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('reference', type=Path)
    parser.add_argument('--bin-dir', type=Path, default=ROOT / 'build')
    args = parser.parse_args()
    host = args.reference.resolve() / 'tools/wtime-aot/host'
    binaries = args.bin_dir.resolve()
    subprocess.run(['cargo', 'test', '--locked', '--example', 'auto_tier'], cwd=host, check=True)
    artifacts = subprocess.check_output(
        ['cargo', 'build', '--locked', '--example', 'wtime_tier', '--message-format=json'],
        cwd=host, text=True)
    oracle, = [Path(f) for line in artifacts.splitlines()
               for f in json.loads(line).get('filenames', []) if f.endswith('/libwtime_tier.so')]
    admission(oracle)
    with tempfile.TemporaryDirectory() as tmp:
        stage = Path(tmp)
        archive = stage / 'aot.tar.gz'
        lib = stage / 'package'
        package(archive, binaries)
        with tarfile.open(archive) as tar:
            tar.extractall(lib, filter='data')
        # Scriptw installs only this file, under a path chosen by the user.
        installed = stage / 'installed tools'
        installed.mkdir()
        compiler = installed / 'wtime-aot'
        shutil.copy2(lib / 'wtime-aot', compiler)
        sample = stage / 'guest.wasm'
        sample.write_bytes(admission(lib / 'libwtime_tier.so'))
        subprocess.run([compiler, sample, '--backend', 'x64', '--cdylib',
                        '-o', stage / 'guest.so'], check=True)
        (stage / 'src/native').mkdir(parents=True)
        adapt(host / 'examples/auto_tier', stage)
        (stage / 'Cargo.toml').write_text("""[package]
name = "wtime-tier-tests"
version = "0.1.0"
edition = "2024"
[workspace]
[dependencies]
libc = "0.2"
wat = "1"
""")
        shutil.copyfile(host / 'Cargo.lock', stage / 'Cargo.lock')
        env = dict(os.environ, CARGO_ENCODED_RUSTFLAGS=f"-Lnative={lib}", LD_LIBRARY_PATH=str(lib))
        env.pop('WTIME_AOT_TIER_CACHE', None)
        cmd = ['cargo', 'test', '--lib', '--', '--test-threads=1']
        print('Goose tier library', flush=True)
        passed = set()

        def run(select):
            result = subprocess.run(cmd + select, cwd=stage, env=env, stdout=subprocess.PIPE, text=True)
            print(result.stdout, flush=True)
            result.check_returncode()
            passed.update(re.findall(r"^test (\S+) \.\.\. ok$", result.stdout, re.M))

        run(['--skip', 'cached_tiers'])
        env['WTIME_AOT_TIER_CACHE'] = str(stage / "cache")
        run(['cached_tiers'])
        assert len(passed) == 7, passed


if __name__ == '__main__':
    main()
