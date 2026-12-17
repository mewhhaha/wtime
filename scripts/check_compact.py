#!/usr/bin/env python3
"""Replay P036, P037, P040, P045, P047, P050 and P114 and compare compact storage, budgets, source maps, fusions, leaves and whole-module certificates."""
import argparse
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

import build
from test import build_test


# Append one observer to the private Rust test module in a temporary
# workspace. The twenty-nine original tests run unmodified alongside it.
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
        lower_scalar::capture(&mut output,&module);
        inline::capture(&mut output,&module);
        fuse::capture(&mut output,&module);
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


FUSE_OBSERVER = r"""
#[cfg(test)]
pub(super) fn capture(out: &mut impl std::io::Write, m:&Module) {
    for body in 0..m.data.inner.decoded().code.len() {
        write!(out,"fusion {body}").unwrap();
        let data=CompactFunction::from_module(m,body,MAX_WORK,MAX_BYTES).and_then(|c| {
            let map=SourceMap::bounded(&c,m,MAX_WORK,MAX_BYTES)?;
            let found=Fusions::prepare(&c,m,&map,MAX_WORK,MAX_BYTES)?;
            if let Some(ref f)=found {assert!(f.verify(&c,m,&map,MAX_WORK,MAX_BYTES));}
            Ok(found)
        });
        match data {
            Err(e)=>write!(out," {e:?}").unwrap(),
            Ok(None)=>(),
            Ok(Some(f))=>{
                write!(out," {} {} {} {}",f.work,f.bytes,std::mem::size_of::<Fusions>(),std::mem::size_of::<Pattern>()).unwrap();
                for pattern in f.patterns {
                    match pattern {
                        Pattern::AddLocals{first,left,right}=>write!(out," {first}.{left}.{right}").unwrap(),
                        Pattern::AddConstantSet{first,input,constant,output}=>write!(out," {first}.{input}.{constant}.{output}").unwrap(),
                    }
                }
            }
        }
        writeln!(out).unwrap();
    }
}
"""


LEAF_OBSERVER = r"""
#[cfg(test)]
pub(super) fn capture(out: &mut impl std::io::Write, m:&Module) {
    write!(out,"leaf {}",Leaves::charge(m).unwrap()).unwrap();
    if let Some(table)=Leaves::prepare(m,MAX_WORK,MAX_BYTES) {
        assert!(table.verify(m,MAX_WORK,MAX_BYTES));
        write!(out," {} {} {}",table.bytes,std::mem::size_of::<Leaves>(),std::mem::size_of::<Option<Leaf>>()).unwrap();
        for leaf in table.entries.iter().flatten() {
            write!(out," {}.{}.{}",leaf.body,leaf.multiplier,leaf.addend).unwrap();
        }
    }
    writeln!(out).unwrap();
}
"""


MODULE_OBSERVER = r"""
#[cfg(test)]
pub(super) fn capture(out: &mut impl std::io::Write, m: &Module) {
    write!(out, "module").unwrap();
    if let Some(p) = PreparedModule::prepare(m) {
        let calls = super::super::calls::CallTypes::prepare(m, MAX_WORK, MAX_BYTES).unwrap();
        let memories = super::memory::MemoryTypes::prepare(m, MAX_WORK, MAX_BYTES).unwrap();
        assert!(p.verify(m, &calls, &memories));
        assert_eq!(std::mem::size_of::<PreparedModule>(), 104);
        assert_eq!(std::mem::size_of::<Option<PreparedFunction>>(), 112);
        let accepted = p.functions.iter().filter(|f| f.is_some()).count();
        write!(out, " {} {} {} {} {}", accepted, p.declined, p.attempted_work, p.retained_bytes,
               p.inline.is_some() as u8).unwrap();
        for f in &p.functions {
            match f {
                None => write!(out, " -").unwrap(),
                Some(PreparedFunction::Whole(w)) => write!(
                    out, " W.{}.{}.{}", w.has_calls as u8, w.memory.is_some() as u8, w.fusions.is_some() as u8
                ).unwrap(),
                Some(PreparedFunction::Prefix(pr)) => write!(
                    out, " P.{}.{}", pr.bytes, pr.has_calls as u8
                ).unwrap(),
            }
        }
    }
    writeln!(out).unwrap();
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
    with (crate / "src/execution/compact/fuse.rs").open("a") as f:
        f.write(FUSE_OBSERVER)
    with (crate / "src/execution/compact/inline.rs").open("a") as f:
        f.write(LEAF_OBSERVER)
    with (crate / "src/execution/compact/lower_scalar.rs").open("a") as f:
        f.write(MODULE_OBSERVER)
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
                                     "execution::compact::ir::lower_scalar::tests::p045_",
                                     "execution::compact::ir::prefix::tests::p114_",
                                     "execution::compact::ir::fuse::tests::p047_",
                                     "execution::compact::ir::inline::tests::p050_"],
                                    text=True, cwd=crate, env=env)
    if "30 passed; 0 failed; 0 ignored;" not in tests:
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
        mods_r = [line for line in rust if line.startswith("module")]
        mods_g = [line for line in goose if line.startswith("module")]
        if len(mods_r) != 166 or mods_r != mods_g:
            for i, (r, g) in enumerate(zip(mods_r, mods_g)):
                if r != g:
                    raise AssertionError(f"module {i} ({paths[i].name}) differs, Rust {r[:220]} and Goose {g[:220]}")
            raise AssertionError(f"expected 166 module rows, got {len(mods_r)} and {len(mods_g)}")
        leaves_r = [line for line in rust if line.startswith("leaf ")]
        leaves_g = [line for line in goose if line.startswith("leaf ")]
        if len(leaves_r) != 166 or leaves_r != leaves_g:
            for i, (r, g) in enumerate(zip(leaves_r, leaves_g)):
                if r != g:
                    raise AssertionError(f"leaf {i} differs, Rust {r[:180]} and Goose {g[:180]}")
            raise AssertionError(f"expected 166 leaf rows, got {len(leaves_r)} and {len(leaves_g)}")
        fusions_r = [line for line in rust if line.startswith("fusion ")]
        fusions_g = [line for line in goose if line.startswith("fusion ")]
        if len(fusions_r) != 633 or fusions_r != fusions_g:
            for i, (r, g) in enumerate(zip(fusions_r, fusions_g)):
                if r != g:
                    raise AssertionError(f"fusion {i} differs, Rust {r[:180]} and Goose {g[:180]}")
            raise AssertionError(f"expected 633 fusion rows, got {len(fusions_r)} and {len(fusions_g)}")
        prefixes = [line for line in rust if line.startswith("prefix ")]
        observed = [line for line in goose if line.startswith("prefix ")]
        if len(prefixes) != 633 or prefixes != observed:
            for i, (r, g) in enumerate(zip(prefixes, observed)):
                if r != g:
                    raise AssertionError(f"prefix {i} differs, Rust {r[:180]} and Goose {g[:180]}")
            raise AssertionError(f"expected 633 prefixes, got {len(prefixes)} and {len(observed)}")
        rust = [line for line in rust if not line.startswith(("module", "prefix ", "fusion ", "leaf "))]
        goose = [line for line in goose if not line.startswith(("module", "prefix ", "fusion ", "leaf "))]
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
        print(f"29 Rust controls passed, {len(rust)} bodies matched with {ops} instructions, "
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
        leaf_tables = [l.split() for l in leaves_r if len(l.split()) > 2]
        leaf_entries = sum(len(l) - 5 for l in leaf_tables)
        fuse_groups = [f.split() for f in fusions_r if len(f.split()) > 3]
        fuse_patterns = sum(len(f) - 6 for f in fuse_groups)
        fuse_unsup = sum(f.endswith(" Unsupported") for f in fusions_r)
        fuse_budget = sum(f.endswith(" Budget") for f in fusions_r)
        if (len(leaf_tables), leaf_entries, len(fuse_groups), fuse_patterns, fuse_unsup, fuse_budget) != (2, 2, 33, 40, 48, 3):
            raise AssertionError("unexpected fusion/leaf coverage")
        print(f"{len(fuse_groups)} bodies matched {fuse_patterns} fusion groups ({fuse_unsup} unsupported, {fuse_budget} over budget); "
              f"{len(leaf_tables)} leaf tables matched {leaf_entries} inline leaves")
        mod_ok = [m.split() for m in mods_r if len(m.split()) > 1]
        mod_whole = sum(tok.startswith("W.") for m in mod_ok for tok in m[6:])
        mod_pref = sum(tok.startswith("P.") for m in mod_ok for tok in m[6:])
        mod_decl = sum(tok == "-" for m in mod_ok for tok in m[6:])
        if (len(mod_ok), mod_whole, mod_pref, mod_decl) != (149, 463, 141, 17):
            raise AssertionError("unexpected prepared module coverage")
        print(f"{len(mod_ok)}/{len(mods_r)} prepared modules matched ({mod_whole} whole, {mod_pref} prefix, {mod_decl} declined slots)")


if __name__ == "__main__":
    main()
