#!/usr/bin/env python3
"""Replay P036, P037, P040 and P114 and compare compact storage, budgets and source maps."""
import argparse
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

import build
from test import build_test


# Append one observer to the private Rust test module in a temporary
# workspace. The twenty-two original tests run unmodified alongside it.
CAPTURE = r"""
#[test]
fn p036_capture() {
    use std::io::Write;
    let base=std::path::PathBuf::from(std::env::var_os("WTIME_CASES").unwrap());
    let mut output=std::io::BufWriter::new(std::fs::File::create(base.join("reference")).unwrap());
    // tiny modules
    for count in [10000, 40000] {
        std::fs::write(base.join(format!("table{count}.wasm")),p036_branch_table_bytes(count)).unwrap();
    }
    writeln!(output,"{} {} {} {} {} {} {}",
        std::mem::size_of::<CompactFunction>(), std::mem::size_of::<CompactOp>(),
        std::mem::size_of::<SourceOrigin>(), std::mem::size_of::<SideImmediate>(),
        std::mem::size_of::<wtime_validate::Catch>(),std::mem::size_of::<(u32,Option<u32>)>(),
        std::mem::size_of::<ValType>()).unwrap();
    for path in std::fs::read_to_string(base.join("paths")).unwrap().lines() {
        let (_,module) = p036_module(&std::fs::read(path).unwrap());
        prefix::capture(&mut output,&module);
        for body in 0..module.data.inner.decoded().code.len() {
            match CompactFunction::from_module(&module,body,usize::MAX,usize::MAX) {
                Err(e) => writeln!(output,"{body} {e:?}").unwrap(),
                Ok(c) => {
                    assert!(c.verify(&module));
                    write!(output,"{body} {} {} {} {} {}",c.type_index,c.work,c.retained_bytes,c.ops.len(),c.sides.len()).unwrap();
                    for op in &c.ops {
                        write!(output," {}.{}.{}.{}",op.opcode,op.form,op.aux,op.payload).unwrap();
                    }
                    source_map::capture(&mut output,&c,&module);
                    lower_control::capture(&mut output,&c,&module);
                    writeln!(output).unwrap();
                }
            }
        }
    }
}
"""


MAP_OBSERVER = r"""
#[cfg(test)]
pub(super) fn capture(out: &mut impl std::io::Write, c: &CompactFunction, m: &Module) {
    match SourceMap::bounded(c,m,usize::MAX,usize::MAX) {
        Err(e) => write!(out," {e:?}").unwrap(),
        Ok(map) => {
            write!(out," {} {} {}", map.work,map.retained_bytes,map.verify(c,m,MAX_WORK,MAX_BYTES) as u8).unwrap();
            for pc in 0..c.ops.len() {
                write!(out," /").unwrap();
                for target in map.targets(pc).unwrap() {
                    write!(out,"{target}.").unwrap();
                }
            }
        }
    }
}
"""


CONTROL_OBSERVER = r"""
#[cfg(test)]
pub(super) fn capture(out: &mut impl std::io::Write, c: &CompactFunction, m: &Module) {
    fn integer(value: &ValType) -> bool { matches!(value, ValType::I32 | ValType::I64) }
    write!(out," |").unwrap();
    match ControlPlans::prepare(c,m,integer,usize::MAX,usize::MAX) {
        Err(e) => write!(out," {e:?}").unwrap(),
        Ok(plans) => {
            write!(out," {} {} {}", plans.work,plans.retained_bytes,
                   plans.verify(c,m,integer,MAX_WORK,MAX_BYTES) as u8).unwrap();
            for (pc,block) in plans.blocks.iter().enumerate() {
                if let Some(b) = block {
                    write!(out," {}.{}.{}.{}.{}",pc,b.params,b.results,b.end,b.other).unwrap();
                }
            }
        }
    }
}
"""


PREFIX_OBSERVER = r"""
#[cfg(test)]
pub(super) fn capture(out: &mut impl std::io::Write, m: &Module) {
    let calls=CallTypes::prepare(m,MAX_WORK,MAX_BYTES).unwrap();
    for body in 0..m.data.inner.decoded().code.len() {
        write!(out,"prefix {body}").unwrap();
        match Prefix::prepare(m,body,&calls,MAX_WORK,MAX_BYTES) {
            Err(e)=>writeln!(out," {e:?}").unwrap(),
            Ok(p)=>{
                assert!(p.verify(m,&calls,p.work,p.bytes));
                assert_eq!(std::mem::size_of::<Prefix>(),112);
                write!(out," {} {} {} {} {} {}",p.type_index,p.work,p.bytes,p.has_calls as u8,
                       p.exit.pc,p.exit.opcode).unwrap();
                for op in p.ops {
                    write!(out," {}.{}.{}.{}",op.opcode,op.form,op.aux,op.payload).unwrap();
                }
                writeln!(out).unwrap();
            }
        }
    }
}
"""


def tiny_modules(source):
    # Reuse the P037 no-else tail call and both typed reference branches.
    # Return bytes so both runtimes admit them through normal validation.
    builder = source[source.index("fn tiny("):source.index("fn fixture()")]
    builder = builder.replace("-> Module", "-> Vec<u8>").replace("module(&bytes)", "bytes")
    calls = [line.split(" = ", 1)[1].strip().removesuffix(";")
             for line in source.splitlines() if " = tiny(" in line]
    if len(calls) != 3:
        raise AssertionError("expected three P037 generated modules")
    return builder + "\n".join(f'std::fs::write(base.join("tiny{i}.wasm"), {call}).unwrap();'
                               for i, call in enumerate(calls))


def collect(root, tmp):
    work = tmp / "rust"
    work.mkdir()
    for name in ["Cargo.toml", "Cargo.lock"]:
        shutil.copyfile(root / name, work / name)
    for name in ["crates", "tools/wtime-conformance"]:
        shutil.copytree(root / name, work / name, ignore=shutil.ignore_patterns("target"))
    crate = work / "crates/wtime-runtime"
    with (crate / "tests/performance/p036_private.rs").open("a") as f:
        tiny = tiny_modules((crate / "tests/performance/p037_private.rs").read_text())
        f.write(CAPTURE.replace("// tiny modules", tiny))
    with (crate / "src/execution/compact/source_map.rs").open("a") as f:
        f.write(MAP_OBSERVER)
    with (crate / "src/execution/compact/lower_control.rs").open("a") as f:
        f.write(CONTROL_OBSERVER)
    with (crate / "src/execution/compact/prefix.rs").open("a") as f:
        f.write(PREFIX_OBSERVER)
    fixtures = root / "crates/wtime-runtime/tests/fixtures"
    paths = sorted((fixtures / "performance").rglob("*.wasm"))
    paths.append(fixtures / "feature_profiles/reference_types.wasm")
    paths += [tmp / f"table{size}.wasm" for size in (10_000, 40_000)]
    paths += [tmp / f"tiny{i}.wasm" for i in range(3)]
    (tmp / "paths").write_text("".join(f"{p}\n" for p in paths))
    env = dict(os.environ, WTIME_CASES=str(tmp), CARGO_TARGET_DIR=str(work / "target"))
    tests = subprocess.check_output(["cargo", "test", "--locked", "--lib", "--all-features",
                                     "--", "execution::compact::ir::tests::p036_",
                                     "execution::compact::ir::source_map::tests::p037_",
                                     "execution::compact::ir::lower_control::p040_private",
                                     "execution::compact::ir::prefix::tests::p114_"],
                                    text=True, cwd=crate, env=env)
    if "23 passed; 0 failed; 0 ignored;" not in tests:
        raise AssertionError(tests)
    return paths


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("--goosew")
    parser.add_argument("--wtime-aot")
    args = parser.parse_args()
    root = args.reference.resolve()
    with tempfile.TemporaryDirectory() as directory:
        tmp = Path(directory)
        paths = collect(root, tmp)
        sizes, *rust = (tmp / "reference").read_text().splitlines()
        if sizes != "128 16 24 48 16 12 12":
            raise AssertionError(f"unexpected Rust layout {sizes}")
        exe = build_test(tmp, "compact", build.find_goosew(args.goosew), build.find_prev_wtime_aot(args.wtime_aot))
        fixtures = root / "crates/wtime-runtime/tests/fixtures"
        goose = subprocess.check_output([exe, "--allow-files", fixtures, "--allow-files", tmp, "--", *paths],
                                        text=True, timeout=60).splitlines()
        prefixes = [line for line in rust if line.startswith("prefix ")]
        observed = [line for line in goose if line.startswith("prefix ")]
        if len(prefixes) != 633 or prefixes != observed:
            for i, (r, g) in enumerate(zip(prefixes, observed)):
                if r != g:
                    raise AssertionError(f"prefix {i} differs, Rust {r[:180]} and Goose {g[:180]}")
            raise AssertionError(f"expected 633 prefixes, got {len(prefixes)} and {len(observed)}")
        rust = [line for line in rust if not line.startswith("prefix ")]
        goose = [line for line in goose if not line.startswith("prefix ")]
        if len(rust) != 633 or len(goose) != len(rust) or len(paths) != 166:
            raise AssertionError(f"expected 166 modules and 633 bodies, got {len(paths)}, {len(rust)}, {len(goose)}")
        ops = sides = declines = maps = verified = edges = unsupported = 0
        controls = blocks = refused = 0
        for i, (r, g) in enumerate(zip(rust, goose, strict=True)):
            if r != g:
                raise AssertionError(f"body record {i} differs, Rust {r[:240]} and Goose {g[:240]}")
            fields = r.split()
            if len(fields) == 2 and fields[1] == "Budget":
                declines += 1
                continue
            n = int(fields[4])
            ops += n
            sides += int(fields[5])
            split = fields.index("|")
            plan = fields[split+1:]
            if plan == ["Unsupported"]:
                refused += 1
            else:
                controls += 1
                blocks += len(plan)-3
            rest = fields[6+n:split]
            if rest == ["Unsupported"]:
                unsupported += 1
            else:
                maps += 1
                verified += int(rest[2])
                edges += sum(targets.count(".") for targets in rest[3:])
        print(f"22 Rust controls passed, {len(rust)} bodies matched with {ops} instructions, "
              f"{sides} side operands and {declines} budget declines")
        print(f"{maps} maps matched with {edges} edges, {verified} within verification budget, "
              f"{unsupported} unsupported")
        print(f"{controls} control plans matched with {blocks} blocks, {refused} unsupported")
        accepted = [p.split() for p in prefixes if len(p.split()) > 3]
        count = sum(int(p[6]) for p in accepted)
        calls = sum(int(p[5]) for p in accepted)
        rejected = sum(p.endswith(" Unsupported") for p in prefixes)
        capped = sum(p.endswith(" Budget") for p in prefixes)
        if (len(accepted), count, calls, rejected, capped) != (566, 1575, 69, 65, 2):
            raise AssertionError("unexpected prefix coverage")
        print(f"{len(accepted)} prefixes matched with {count} operations, {calls} containing calls, "
              f"{rejected} unsupported and {capped} over budget")


if __name__ == "__main__":
    main()
