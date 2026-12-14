// Batch produced by scripts/check_instructions.py. Each group uses a fresh
// engine and Store so limits apply to compilation as well as execution.
import std;
import os;
import binary;
import types.error;
import types.features;
import types.types;
import decode.module;
import runtime.store;
import runtime.host;
import runtime.invoke;
import runtime.exec;

fn expect(e: wtype::Error) {
    if !wtype::err_is_ok(e) { print(e.kind," ",e.msg); exit(1); }
}

fn replay(data: const u8[:], pos: i64&) {
    fn number() -> u64 {
        let v,ok = binary::read_u64le(data,pos);
        assert(ok);
        pos += 8;
        return v;
    }
    var cfg = wtype::config_default();
    let fuel = number();
    if fuel != 0xffffffffffffffff {
        cfg.limits.has_fuel = true;
        cfg.limits.fuel = fuel;
    }
    cfg.limits.max_stack_height = number() as i64;
    cfg.limits.max_call_depth = number() as i64;
    let memory = number() != 0;
    let calls = number() as i64;
    let length = number() as i64;
    let size = number() as i64;
    let name = data[pos..pos+length];
    pos += length;
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    expect(wrt::engine_init(eng,cfg));
    let m,ec = wrt::engine_compile_module(eng,data[pos..pos+size]);
    pos += size;
    if !wtype::err_is_ok(ec) {
        assert(calls == 1);
        let count = number() as i64;
        pos += 24*count;
        let offset = if ec.has_offset { ec.offset as i64 } else { -1 };
        print("compile ",wtype::error_kind_name(ec.kind)," ",offset," ",ec.msg);
        return;
    }
    assert(eng.fast_code.len == 0);
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let inst,ei = wrt::instantiate_module(eng,s,m);
    expect(ei);
    let f,found = wrt::store_instance_export(s,inst,name);
    assert(found);
    for _ in calls {
        let count = number() as i64;
        var args: wtype::Value[>..] = [];
        for _ in count {
            let k = number();
            let lo = number();
            let hi = number();
            match k {
                0 => args.push(wtype::val_u32(lo as! u32)),
                1 => args.push(wtype::val_u64(lo)),
                2 => args.push(wtype::val_f32_bits(lo as! u32)),
                3 => args.push(wtype::val_f64_bits(lo)),
                4 => args.push(wtype::val_v128(lo,hi)),
                _ => exit(2),
            }
        }
        let out = wrt::invoke_func(eng,s,f.addr,args);
        var line: u8[>..] = [];
        if out.kind == wrt::OutcomeKind.Error {
            format(line,wtype::error_kind_name(out.err.kind)," ",out.err.trap_code," ",out.err.msg);
        } else {
            assert(out.kind == wrt::OutcomeKind.Returned);
            format(line,"returned");
            for j in out.results_len {
                let v = s.last_results[out.results_start+j];
                format(line," ",v.kind," ",v.lo," ",v.hi);
            }
        }
        if memory {
            let mem,em = wrt::store_export_handle(s,inst,"mem");
            expect(em);
            var bytes: u8[>..] = [];
            expect(wrt::store_read_memory(s,mem,0,128,bytes));
            for j in 16 {
                let word,ok = binary::read_u64le(bytes,8*j);
                assert(ok);
                format(line," ",word);
            }
        }
        print(line);
    }
}

fn main() {
    var data: u8[>..] = [];
    assert(read_file(args()[1],data));
    var pos: i64 = 0;
    while pos < data.len { replay(data,pos); }
    assert(pos == data.len);
}
