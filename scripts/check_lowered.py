#!/usr/bin/env python3
"""Compare the Decoded grouping decisions and operands with Rust's private lowerer."""
import argparse
from pathlib import Path
import subprocess
import tempfile

import build
from test import build_test


# Encode named fields explicitly. Rust enum padding is unspecified. The
# Goose test checks the actual slot size and all 16 bytes of every field.
ADAPTER = r"""
use std::io::Write;
fn emit(w: &mut impl Write, op: Op) {
    use Op::*;
    let (code,form,span,a,b,c): (u16,u8,u8,u32,u32,u32) = match op {
        Leave => (0,0,1,0,0,0),
        Slow => (255,0,1,0,0,0),
        Block{end,params,results} | Loop{end,params,results} =>
            (if matches!(op,Block{..}) {2} else {3},0,1,end,NO_ELSE,params as u32|(results as u32)<<16),
        If{end,other,params,results} => (4,0,1,end,other,params as u32|(results as u32)<<16),
        Else => (5,0,1,0,0,0),
        End => (11,0,1,0,0,0),
        Br(d) => (12,0,1,d,0,0),
        BrIf(d) => (13,0,1,d,0,0),
        LocalGet(i) => (32,0,1,i,0,0),
        LocalSet(i) => (33,0,1,i,0,0),
        GlobalGet(i) => (35,0,1,i,0,0),
        GlobalSet(i) => (36,0,1,i,0,0),
        Memory0{opcode,offset} => (opcode,0,1,offset as u32,(offset>>32) as u32,0),
        I32Const(x) => (65,0,1,x as u32,0,0),
        I64Const(x) => (66,0,1,x as u32,(x>>32) as u32,0),
        I32Eqz => (69,0,1,0,0,0),
        Int(o) | Numeric(o) => (o,0,1,0,0,0),
        LocalSetGet{set,get} => (0,1,2,set,get,0),
        LocalGetGet{first,second} => (0,2,2,first,second,0),
        LocalGetI32Const{local,value} => (0,3,2,local,value as u32,0),
        I32ConstAdd(v) => (0,4,2,v as u32,0,0),
        GlobalGetLocalSet{global,local} => (0,5,2,global,local,0),
        I32AddLocalSet(i) => (0,6,2,i,0,0),
        LocalGetLocalSet{from,to} => (0,7,2,from,to,0),
        LocalGetGlobalSet{local,global} => (0,8,2,local,global,0),
        I32AddLoad{offset,opcode} => (opcode,9,2,offset,0,0),
        LocalConstBin{local,value,opcode} => (opcode,10,3,local,value as u32,0),
        LocalConstBinSet{local,value,to,opcode} => (opcode,11,4,local,value as u32,to),
        LocalLoad{local,offset,opcode} => (opcode,12,2,local,offset,0),
        LocalLoadSet{local,offset,to,opcode} => (opcode,13,3,local,offset,to),
        LocalLocalStore{addr,value,offset,opcode} => (opcode,14,3,addr,value,offset),
        LocalLocalBin{a,b,opcode} => (opcode,15,3,a,b,0),
        LocalUnary{local,opcode} => (opcode,16,2,local,0,0),
        LocalWrapConstBin{local,value,opcode} => (opcode,17,4,local,value as u32,0),
        IntIf{opcode,end,other,params,results} =>
            (opcode,18,2,end,other,params as u32|(results as u32)<<16),
        IntBrIf{opcode,depth} => (opcode,19,2,depth,0,0),
        _ => panic!("missing test operand {op:?}"),
    };
    w.write_all(&code.to_le_bytes()).unwrap();
    w.write_all(&[form,span]).unwrap();
    for x in [a,b,c] { w.write_all(&x.to_le_bytes()).unwrap(); }
}

fn capture(w: &mut impl Write, ops: &mut [Op]) {
    w.write_all(&[u8::try_from(ops.len()).unwrap()]).unwrap();
    for &op in ops.iter() { emit(w,op); }
    for choice in candidates(ops,0) {
        emit(w,choice.map_or(Op::Leave,|(_,op)|op));
    }
    group(ops);
    for &op in ops.iter() { emit(w,op); }
}

fn main() {
    use Op::*;
    let mut w = std::io::BufWriter::new(std::io::stdout().lock());
    // original cases
    for opcode in 0x46..=0xc4 {
        let op = if inline_int(opcode) { Int(opcode) } else { Numeric(opcode) };
        let x = LocalGet(u32::MAX);
        for value in [i64::MIN,-2147483649,-2147483648,-1,0,2147483647,2147483648,i64::MAX] {
            capture(&mut w,&mut [x,I64Const(value),op,LocalSet(9)]);
        }
        capture(&mut w,&mut [x,I32Const(i32::MIN),op,LocalSet(1)]);
        capture(&mut w,&mut [x,x,op,End]);
        capture(&mut w,&mut [op,If{end:300,other:255,params:65535,results:17}]);
    }
    for opcode in 0x28..=0x3e {
        for offset in [0,u32::MAX as u64,1<<32,u64::MAX] {
            let mem = Memory0{opcode,offset};
            capture(&mut w,&mut [LocalGet(7),mem,LocalSet(9)]);
            capture(&mut w,&mut [LocalGet(7),LocalGet(8),mem]);
            capture(&mut w,&mut [Int(0x6a),mem]);
        }
    }
}
"""


def oracle(source):
    definitions = source[source.index("pub(crate) const NO_ELSE"):source.index("fn arity16(")]
    grouping = source[source.index("fn group("):source.index("fn lower_one(")]
    tests = source.split("mod tests {", 1)[1]
    samples = tests[tests.index("fn groups_cover_the_fewest"):tests.index("/// Every group")]
    samples = samples.replace("#[test]", "").replace("() {", "(w: &mut impl Write) {")
    samples = samples.replace("group(&mut ops)", "capture(w,&mut ops)")
    alphabet = tests.split("fn groups_hold_control_only_last()", 1)[1].split("let alphabet = ", 1)[1].split(";", 1)[0]
    controls = tests.split("fn fused_pairs_never_start_with_control() {", 1)[1].split("for first in controls", 1)[0]
    cases = """
    groups_cover_the_fewest_dispatches(&mut w);
    every_pair_forms(&mut w);
    conditionals_close_groups(&mut w);
    """ + controls + """
    for x in controls { for y in any { capture(&mut w,&mut [x,y]); } }
    let alphabet = """ + alphabet + """;
    let n = alphabet.len();
    for code in 0..n.pow(4) {
        let mut ops: [Op;4] = std::array::from_fn(|i|alphabet[code/n.pow(i as u32)%n]);
        capture(&mut w,&mut ops);
    }
    """
    return definitions + grouping + samples + ADAPTER.replace("// original cases", cases)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("reference", type=Path)
    parser.add_argument("--goosew")
    parser.add_argument("--wtime-aot")
    args = parser.parse_args()
    root = args.reference.resolve() / "crates/wtime-runtime"
    tests = subprocess.check_output(["cargo", "test", "--locked", "--lib", "--", "execution::lowered::tests::"],
                                    cwd=root, text=True)
    if "test result: ok. 6 passed; 0 failed; 0 ignored;" not in tests:
        raise AssertionError(tests)
    with tempfile.TemporaryDirectory() as directory:
        tmp = Path(directory)
        probe = tmp / "probe.rs"
        probe.write_text(oracle((root / "src/execution/lowered.rs").read_text()))
        subprocess.run(["rustc", "--edition=2024", "-Adead_code", "-O", probe, "-o", tmp / "reference"],
                       cwd=root, check=True)
        batch = tmp / "cases.bin"
        with batch.open("wb") as stream:
            subprocess.run([tmp / "reference"], stdout=stream, check=True, timeout=30)
        exe = build_test(tmp, "lowered", build.find_goosew(args.goosew), build.find_prev_wtime_aot(args.wtime_aot))
        count = subprocess.check_output([exe, "--allow-files", tmp, "--", batch], text=True, timeout=60).strip()
        expected = 11 + 9*5 + 21**4 + 127*11 + 23*4*3
        if count != str(expected):
            raise AssertionError(f"received {count} of {expected} cases")
        print(f"6 Rust controls passed, {count} candidate and grouping cases matched")


if __name__ == "__main__":
    main()
