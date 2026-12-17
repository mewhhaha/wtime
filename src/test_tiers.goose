// One invocation per case from wtime-runtime/tests/multi_tier_fuzz.rs.
// Use the reference test's value and backtrace conventions.
import std;
import os;
import types.error;
import types.types;
import types.features;
import decode.module;
import runtime.store;
import runtime.host;
import runtime.invoke;
import runtime.backtrace;

fn require(e: wtype::Error) {
    if !wtype::err_is_ok(e) { print(e.kind," ",e.msg); exit(1); }
}

fn values(out: u8[>..]&, items: const wtype::Value[:]) {
    for v in items {
        match v.kind {
            I32 => format(out,"\ti32:",wtype::val_as_i32(v)),
            I64 => format(out,"\ti64:",wtype::val_as_i64(v)),
            F32 => { out.append("\tf32:0x"); wtype::append_hex_padded(out,v.lo,8); },
            F64 => { out.append("\tf64:0x"); wtype::append_hex_padded(out,v.lo,16); },
            _ => { print("unexpected value ",v.kind); exit(1); },
        }
    }
}

fn main() {
    let argv = args();
    var cfg = wtype::config_all_phase3();
    if argv[2] != "-" {
        let n,ok = parse_int(argv[2]);
        assert(ok && n >= 0);
        cfg.limits.has_fuel = true;
        cfg.limits.fuel = n as u64;
    }
    var bytes: u8[>..] = [];
    assert(read_file(argv[1],bytes));
    var pool = wdec::Module {};
    var eng = wrt::Engine {pool: pool,..};
    require(wrt::engine_init(eng,cfg));
    let m,ec = wrt::engine_compile_module(eng,bytes);
    require(ec);
    var s = wrt::Store {};
    wrt::store_init(s,eng);
    let inst,ei = wrt::instantiate_module(eng,s,m);
    require(ei);
    let f,ef = wrt::store_export_func(s,inst,"run");
    require(ef);
    let empty: wtype::Value[0] = [];
    let result = wrt::invoke_handle(eng,s,f,empty);
    var out: u8[>..] = [];
    if result.kind == wrt::OutcomeKind.Returned {
        out.append("Returned");
        values(out,s.last_results[result.results_start..result.results_start+result.results_len]);
    } else if result.kind == wrt::OutcomeKind.Exception {
        var payload: wtype::Value[>..] = [];
        require(wrt::store_exception_payload(s,result.exception,payload));
        out.append("Exception");
        values(out,payload);
    } else if result.kind == wrt::OutcomeKind.Error {
        let err = result.err;
        format(out,"Error\t",wtype::error_kind_name(err.kind),"\t");
        if err.trap_code == wtype::TrapCode.None { out.append("None"); }
        else {
            var code: u8[>..] = [];
            format(code,err.trap_code);
            format(out,"Some(",code[find(code,".")+1..],")");
        }
        format(out,"\t",err.msg);
        var frames: wtype::BacktraceFrame[>..] = [];
        wrt::capture_backtrace(eng,s,frames);
        for f in frames {
            if f.has_func_name { format(out,"\t",f.func_name); }
            else { format(out,"\t#",f.func_index); }
        }
    } else { print("unexpected outcome ",result.kind); exit(1); }
    print(out);
}
