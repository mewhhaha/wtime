// Inputs from the original Rust component-host tests. Use the same linker
// for all three Stores and exercise both host re-exports and guest calls.
import std;
import os;
import types.features;
import decode.module;
import runtime.store;
import runtime.exec;
import component.linker;
import component.resource;
import component.canonical;
import component.instance;
import component.indirect;
import component.error;
import wasi.clock;
import wasi.preview2;

fn check(ok: bool, label: const u8[:]) {
    if !ok { print(label); exit(1); }
}

fn success(e: wcomp::ComponentError) {
    if e.kind != wcomp::ComponentErrorKind.None { print(e.kind, " ", e.message); exit(1); }
}

fn run(eng: wrt::Engine&, link: const wcomp::ComponentLinker&, ctx: wwasi::Preview2&,
       raw: const u8[:], seed: u64, terminals: u64) {
    var s = wrt::Store {};
    wrt::store_init(s, eng);
    var bindings = wcomp::ComponentLinker {};
    var table = wcomp::ResourceTable {};
    var inst = wcomp::ComponentInstance { bindings: bindings, resources: table, .. };
    let err = wcomp::instantiate_component(eng, s, link, raw, inst) { event, params, out =>
        wwasi::preview2_call(ctx, s, inst, event, params, out)
    };
    success(err);
    fn invoke(group: const u8[:], name: const u8[:], inputs: const wcomp::ComponentVal[:]) -> wcomp::ComponentVal {
        var result = wcomp::ComponentVal {};
        let e = wcomp::call_interface(eng, s, inst, group, name, inputs, result) { event, params, out =>
            wwasi::preview2_call(ctx, s, inst, event, params, out)
        };
        success(e);
        return result;
    }
    let no_args: wcomp::ComponentVal[0] = [];
    if seed == 0 {
        let random = invoke("", "check-random", no_args);
        check(random.ty == wcomp::U32 && random.bits == 15, "random guest checks");
        let term = invoke("", "check-terminals", no_args);
        check(term.ty == wcomp::U32 && term.bits == terminals, "terminal overrides");
        return;
    }
    wwasi::wasi_deterministic_random(s, seed);
    let source = "wasi:random/insecure@0.2.0";
    let seeds = "wasi:random/insecure-seed@0.2.0";
    let a = invoke(seeds, "insecure-seed", no_args);
    let b = invoke(seeds, "insecure-seed", no_args);
    check(a.length == 2 && b.length == 2, "seed pair");
    for i in 2 { check(inst.children[a.first+i].bits == inst.children[b.first+i].bits, "constant seed within Store"); }
    let word = invoke(source, "get-insecure-random-u64", no_args);
    let bytes = invoke(source, "get-insecure-random-bytes", [wcomp::ComponentVal { ty: wcomp::U64, bits: 16, .. }]);
    check(word.ty == wcomp::U64 && bytes.length == 16, "stream output");
    // Values captured from the Rust finding_20 test at 2fe6f48.
    let first: u8[16] = [80,10,111,125,236,96,147,242,229,229,71,45,14,21,216,255];
    let other: u8[16] = [89,90,42,214,217,176,38,95,131,217,31,5,134,178,168,99];
    if seed == 1111 {
        check(inst.children[a.first].bits == 1144797980576831655 &&
              inst.children[a.first+1].bits == 14658231601889624675, "seed 1111");
        check(word.bits == 7262023755441968630 && wcomp::byte_contents(inst, bytes) == first, "stream 1111");
    } else {
        check(inst.children[a.first].bits == 14708506450860486256 &&
              inst.children[a.first+1].bits == 599952098542025388, "seed 2222");
        check(word.bits == 7087165609713121087 && wcomp::byte_contents(inst, bytes) == other, "stream 2222");
    }
    let too_many: wcomp::ComponentVal[1] = [wcomp::ComponentVal { ty: wcomp::U64, bits: 16777217, .. }];
    var result = wcomp::ComponentVal {};
    let before = inst.bytes.len;
    let e = wcomp::call_interface(eng, s, inst, source, "get-insecure-random-bytes", too_many, result) { event, params, out =>
        wwasi::preview2_call(ctx, s, inst, event, params, out)
    };
    check(e.kind == wcomp::ComponentErrorKind.LimitExceeded && inst.bytes.len == before, "random byte cap");
}

fn main() {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    let _ = wrt::engine_init(eng, wtype::config_all_phase3());
    var linker = wcomp::ComponentLinker {};
    var ctx = wwasi::Preview2 {};
    success(wwasi::add_preview2(linker, ctx));
    var shared: u8[>..] = [];
    var guest: u8[>..] = [];
    let argv = args();
    check(read_file(argv[1], shared) && read_file(argv[2], guest), "random fixtures");
    for seed in [1111, 2222, 1111] { run(eng, linker, ctx, shared, seed as u64, 0); }
    run(eng, linker, ctx, guest, 0, 0);
    ctx.terminal_overrides = [1, 1, 0];
    run(eng, linker, ctx, guest, 0, 3);
}
