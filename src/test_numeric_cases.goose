// Replay calls captured from p061 and p062 without converting floating
// point inputs to text. A module is reused across each batch.
import std;
import os;
import binary;
import types.error;
import types.features;
import types.types;
import decode.module;
import runtime.store;
import runtime.exec;
import runtime.invoke;
import runtime.results;

fn expect(e: wtype::Error) {
    if !wtype::err_is_ok(e) { print(e.kind," ",e.msg); exit(1); }
}

fn main() {
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    expect(wrt::engine_init(eng,wtype::config_default()));
    var bytes: u8[>..] = [];
    assert(read_file(args()[1],bytes));
    let m,ec = wrt::engine_compile_module(eng,bytes);
    expect(ec);
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let inst,ei = wrt::instantiate_module(eng,s,m);
    expect(ei);
    var data: u8[>..] = [];
    assert(read_file(args()[2],data));
    var pos: i64 = 0;
    var out = wrt::OwnedOutcome {};
    var inputs: wtype::Value[>..] = [];
    var lines: u8[>..] = [];
    while pos < data.len {
        let n = data[pos] as i64;
        let count = data[pos+1] as i64;
        pos += 2;
        let f,ef = wrt::store_export_func(s,inst,data[pos..pos+n]);
        expect(ef);
        pos += n;
        inputs.clear();
        for _ in count {
            let bits,ok = binary::read_u64le(data,pos+1);
            assert(ok);
            match data[pos] {
                0 => inputs.push(wtype::val_u32(bits as! u32)),
                1 => inputs.push(wtype::val_u64(bits)),
                2 => inputs.push(wtype::val_f32_bits(bits as! u32)),
                3 => inputs.push(wtype::val_f64_bits(bits)),
                _ => exit(2),
            }
            pos += 9;
        }
        let e = wrt::invoke_into(eng,s,f,inputs,out);
        if wtype::err_is_ok(e) {
            assert(out.kind == wrt::OutcomeKind.Returned && out.values.len == 1);
            let v = out.values[0];
            format(lines,v.kind," ",v.lo,"\n");
            expect(wrt::release_outcome(s,out));
        } else { format(lines,e.kind," ",e.trap_code," ",e.msg,"\n"); }
    }
    write_stdout(lines);
}
