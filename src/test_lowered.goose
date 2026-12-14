// Candidate and minimum-dispatch decisions from the Rust library tests.
import std;
import os;
import binary;
import runtime.engine;
import runtime.lowered;

fn main() {
    var data: u8[>..] = [];
    assert(read_file(args()[1],data));
    var pos: i64 = 0;
    var cases: i64 = 0;
    var ops: wrt::LoweredOp[>..] = [];
    fn compare(op: wrt::LoweredOp) {
        let one = [op];
        let bytes = bytes_of(one);
        assert(bytes.len == 16);
        if bytes != data[pos..pos+16] {
            print("lowered case ",cases," at byte ",pos);
            exit(1);
        }
        pos += 16;
    }
    while pos < data.len {
        let n = data[pos] as i64;
        pos += 1;
        ops.clear();
        for _ in n {
            let code,ok = binary::read_u16le(data,pos);
            let a,oa = binary::read_u32le(data,pos+4);
            let b,ob = binary::read_u32le(data,pos+8);
            let c,oc = binary::read_u32le(data,pos+12);
            assert(ok && oa && ob && oc && data[pos+2] == 0 && data[pos+3] == 1);
            ops.push(wrt::LoweredOp { opcode: code, a: a, b: b, c: c, .. });
            pos += 16;
        }
        compare(wrt::lower_expression(ops,0));
        compare(wrt::lower_pair(ops[0],ops[1]));
        wrt::group_lowered(ops);
        for op in ops { compare(op); }
        cases += 1;
    }
    assert(pos == data.len);
    print(cases);
}
