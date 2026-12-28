namespace waot;

import std;
import binary;
import os;
import types.types;
import decode.module;
import aot.library;

let AOT_USAGE: const u8[:] =
    "usage: wtime-aot module.wasm -o out [--host HOST.wasm] [--cdylib [--typed-callbacks]] [--backend x64|aarch64|aarch64-macos|c] [--baseline] [--guard-pages] [--spectre-mitigations] [--opt-size] [--compress] [--unsafe-no-memory-checks] [--whole-program] [--huge-pages] [--optimize] [--function-map] [--count-blocks PATH | --block-counts PATH] [--native-stack-mib N] [--debug-info] [--pgo-gen PATH | --pgo-use PATH] [--c-opt auto|O2|O1|O0] [--target-cpu NAME] [--jobs N] [--time-limit SECONDS]\n       wtime-aot build module.wasm --cache DIR [--jobs N] [--time-limit SECONDS] [--target-cpu NAME] [--cdylib [--typed-callbacks]] [--backend x64|aarch64|aarch64-macos|c] [--baseline [--incremental]] [--guard-pages] [--spectre-mitigations] [--pgo-gen PATH | --pgo-use PATH] [--c-opt auto|O2|O1|O0]\n";
let BUILD_USAGE: const u8[:] =
    "usage: wtime-aot build module.wasm --cache DIR [--jobs N] [--time-limit SECONDS] [--target-cpu NAME] [--cdylib [--typed-callbacks]] [--backend x64|aarch64|aarch64-macos|c] [--baseline [--incremental]] [--guard-pages] [--spectre-mitigations] [--pgo-gen PATH | --pgo-use PATH] [--c-opt auto|O2|O1|O0]\n";

// Keep argument indices instead of joining paths and flags into a command
// string. The launcher can recover values verbatim, including newlines.
root struct Options {
    build: bool = false,
    backend: u8[>..] = [],
    macos: bool = false,
    input: i64 = 0,
    output: i64 = 0,
    cache: i64 = 0,
    init: i64 = 0,
    host: i64 = 0,
    cpu: i64 = 0,
    limit: i64 = 0,
    budget_ns: i64 = 3600000000000,
    jobs: i64 = 0,
    generate: i64 = 0,
    profile: i64 = 0,
    cdylib: bool = false,
    typed_callbacks: bool = false,
    guards: bool = false,
    spectre: bool = false,
    baseline: bool = false,
    incremental: bool = false,
    debug: bool = false,
    small: bool = false,
    compress: bool = false,
    trusted_memory: bool = false,
    huge_pages: bool = false,
    optimize: bool = false,
    function_map: bool = false,
    count_blocks: i64 = 0,
    block_counts: i64 = 0,
    whole_program: bool = false,
    stack_mib: i64 = 0, // 0: the stack that the system gives the process
    c_opt: u8 = 0,
}

fn option_error(build: bool, code: i32, msg: const u8[:]) {
    write_stderr(if build { "wtime-aot build: " } else { "wtime-aot: " });
    write_stderr(msg);
    write_stderr("\n");
    exit(code);
}

fn bad_syntax(build: bool, first: const u8[:], rest: const u8[:] = "") {
    if build { write_stderr("wtime-aot build: "); }
    write_stderr(if build { BUILD_USAGE } else { AOT_USAGE });
    if first.len>0 {
        write_stderr(first);
        write_stderr(rest);
        write_stderr("\n");
    }
    exit(if build { 1 } else { 2 });
}

fn option_quote(out: u8[>..]&, value: const u8[:]) {
    out.push('"');
    for b in value {
        if b=='\n' { out.append("\\n"); }
        else if b=='\t' { out.append("\\t"); }
        else if b=='\r' { out.append("\\r"); }
        else if b<32 || b==127 {
            out.append("\\u{");
            wtype::append_hex_padded(out,b,if b<16 { 1 } else { 2 });
            out.push('}');
        } else {
            if b=='"' || b=='\\' { out.push('\\'); }
            out.push(b);
        }
    }
    out.push('"');
}

fn backend_label(name: const u8[:]) -> const u8[:] {
    if name=="x64" { return "X64"; }
    if name=="aarch64" { return "Aarch64"; }
    return "C";
}

fn cpu_name(name: const u8[:]) -> bool {
    if name.len==0 || name[0]=='-' { return false; }
    for b in name {
        if (b>='A' && b<='Z') || (b>='a' && b<='z') || (b>='0' && b<='9') { continue; }
        if b!='-' && b!='_' && b!='.' { return false; }
    }
    return true;
}

fn job_count(s: const u8[:]) -> bool {
    let first: i64=if s.len>0 && s[0]=='+' { 1 } else { 0 };
    var n: u64=0;
    for b in s[first..] {
        if b<'0' || b>'9' { return false; }
        n=n*10+(b-'0');
        if n>4294967295 { return false; }
    }
    return first<s.len;
}

fn parse_options(argv: u8[:][:], start: i64, o: Options&, default_backend: const u8[:], default_program: const u8[:]) {
    let build=start<argv.len && argv[start]=="build";
    o.build=build;
    var i=start;
    if build { i+=1; }
    while i<argv.len {
        let a=argv[i];
        i+=1;
        if !build && (a=="--help" || a=="-h") { write_stdout(AOT_USAGE); exit(0); }
        if a=="--typed-callbacks" { o.typed_callbacks=true; continue; }
        if a=="--cdylib" { o.cdylib=true; continue; }
        if a=="--baseline" { o.baseline=true; continue; }
        if a=="--guard-pages" { o.guards=true; continue; }
        if a=="--spectre-mitigations" { o.spectre=true; continue; }
        if !build && a=="--debug-info" { o.debug=true; continue; }
        if !build && a=="--compress" { o.compress=true; continue; }
        if !build && a=="--unsafe-no-memory-checks" { o.trusted_memory=true; continue; }
        if !build && a=="--huge-pages" { o.huge_pages=true; continue; }
        if !build && a=="--optimize" { o.optimize=true; continue; }
        if !build && a=="--function-map" { o.function_map=true; continue; }
        if !build && a=="--whole-program" { o.whole_program=true; continue; }
        if !build && a=="--opt-size" { o.small=true; continue; }
        if build && a=="--incremental" { o.incremental=true; continue; }
        if o.input==0 && (a.len==0 || a[0]!='-') { o.input=i-1; continue; }
        let common=a=="--target-cpu" || a=="--jobs" || a=="--time-limit" || a=="--backend" ||
            a=="--pgo-gen" || a=="--pgo-use" || a=="--c-opt";
        let specific=if build { a=="--cache" }
            else { a=="-o" || a=="--init-export" || a=="--native-stack-mib" || a=="--host" ||
                a=="--count-blocks" || a=="--block-counts" };
        if !common && !specific { bad_syntax(build,"unrecognized argument ",a); }
        if i==argv.len {
            if build || a=="--c-opt" { bad_syntax(build,a," needs a value"); }
            if a=="--backend" { bad_syntax(false,"invalid --backend None"); }
            if a=="--jobs" { bad_syntax(false,"--jobs takes a number"); }
            if a=="--time-limit" { bad_syntax(false,"--time-limit takes a positive number of seconds"); }
            if a=="--target-cpu" { bad_syntax(false,"--target-cpu takes a valid CPU name"); }
            if a=="--pgo-gen" { bad_syntax(false,"--pgo-gen needs a profile output path"); }
            if a=="--pgo-use" { bad_syntax(false,"--pgo-use needs a WTPGO1 profile path"); }
            if a=="--native-stack-mib" { bad_syntax(false,"--native-stack-mib takes a number from 1 to 65536"); }
            if a=="--init-export" { option_error(false,1,"missing --init-export name"); }
            if a=="-o" { o.output=0; }
            break;
        }
        let v=argv[i];
        if a=="--backend" {
            if v!="x64" && v!="aarch64" && v!="aarch64-macos" && v!="c" {
                var msg: u8[>..]=[];
                msg.append("invalid --backend ");
                if !build { msg.append("Some("); }
                option_quote(msg,v);
                if !build { msg.push(')'); }
                bad_syntax(build,msg);
            }
            o.backend.clear();
            o.backend.append(v);
        } else if a=="--native-stack-mib" {
            var n: i64=0;
            for c in v { n=if c>='0' && c<='9' && n<=65536 { n*10+((c-'0') as i64) } else { 65537 }; }
            if n<1 || n>65536 { bad_syntax(false,"--native-stack-mib takes a number from 1 to 65536"); }
            o.stack_mib=n;
        } else if a=="--c-opt" {
            if v=="auto" { o.c_opt='a'; }
            else if v=="O2" || v=="2" { o.c_opt='2'; }
            else if v=="O1" || v=="1" { o.c_opt='1'; }
            else if v=="O0" || v=="0" { o.c_opt='0'; }
            else {
                var msg: u8[>..]=[];
                msg.append("invalid --c-opt ");
                option_quote(msg,v);
                msg.append(" (expected auto, O2, O1, or O0)");
                if build { option_error(true,1,msg); }
                bad_syntax(false,msg);
            }
        } else if a=="--jobs" {
            if !job_count(v) { bad_syntax(build,"--jobs takes a number"); }
            o.jobs=i;
        } else if a=="--time-limit" {
            let seconds,ok=parse_flt(v);
            if !ok || !(seconds>0.0 && seconds<18446744073709551616.0) {
                bad_syntax(build,"--time-limit takes a positive number of seconds");
            }
            o.limit=i;
            o.budget_ns = duration_ns(seconds);
        } else if a=="--target-cpu" {
            if !cpu_name(v) { bad_syntax(build,if build { "--target-cpu takes a CPU name" } else { "--target-cpu takes a valid CPU name" }); }
            o.cpu=i;
        } else if a=="--pgo-gen" {
            if !build && v.len==0 { bad_syntax(false,"--pgo-gen needs a profile output path"); }
            o.generate=i;
        } else if a=="--pgo-use" {
            if !build && v.len==0 { bad_syntax(false,"--pgo-use needs a WTPGO1 profile path"); }
            o.profile=i;
        } else if a=="--init-export" {
            if v.len==0 { option_error(false,1,"missing --init-export name"); }
            o.init=i;
        } else if a=="--count-blocks" { o.count_blocks=i; }
        else if a=="--block-counts" { o.block_counts=i; }
        else if a=="--host" { o.host=i; }
        else if a=="--cache" { o.cache=i; }
        else if a=="-o" { o.output=i; }
        i+=1;
    }
    if o.backend.len==0 { o.backend.append(if o.cdylib { default_backend } else { default_program }); }
    if o.backend=="aarch64-macos" {
        // The same code generator with another host layer and file format.
        o.macos=true;
        o.backend.resize(7,0);
        if o.cdylib { option_error(build,2,"--backend aarch64-macos builds executables. Use --backend c for a --cdylib on macOS"); }
        if o.compress || o.debug { option_error(build,2,"--compress and --debug-info are not supported with --backend aarch64-macos"); }
    }
    let native=o.backend=="x64" || o.backend=="aarch64";
    if o.incremental && (!o.baseline || o.generate>0 || o.profile>0 || o.spectre) {
        option_error(build,2,"--incremental requires --baseline without PGO or Spectre mitigations");
    }
    if o.typed_callbacks && (!o.cdylib || o.backend!="x64" || o.incremental) {
        option_error(build,2,"--typed-callbacks requires --backend x64 --cdylib without --incremental");
    }
    if build && o.baseline && o.backend!="x64" { option_error(true,2,"--baseline requires --backend x64"); }
    if o.guards && !native && o.backend != "c" {
        option_error(build,2,"--guard-pages is only supported with --backend c, --backend x64 or --backend aarch64");
    }
    if o.guards && o.spectre { option_error(build,2,"--guard-pages cannot be combined with --spectre-mitigations"); }
    if o.generate>0 && o.profile>0 { option_error(build,2,"--pgo-gen and --pgo-use cannot be used together"); }
    if !native && (o.generate>0 || o.profile>0) {
        option_error(build,2,"--pgo-gen/--pgo-use are only supported with --backend x64 or --backend aarch64");
    }
    if o.generate>0 {
        if argv[o.generate].len==0 { option_error(build,2,"pgo: --pgo-gen path must not be empty"); }
        if argv[o.generate].len>=4096 { option_error(build,2,"pgo: --pgo-gen path exceeds 4096 bytes"); }
    }
}

fn check_target(o: const Options&, argv: u8[:][:]) {
    if o.input==0 || (o.build && o.cache==0) || (!o.build && o.output==0) { bad_syntax(o.build,""); }
    if o.baseline && o.backend!="x64" { option_error(false,2,"--baseline requires --backend x64"); }
    if o.compress && ((o.backend!="x64" && o.backend!="aarch64") || o.cdylib || o.debug || o.generate!=0 || o.profile!=0) {
        option_error(false,2,"--compress requires standalone x64 or aarch64 output without debug info or PGO");
    }
    if o.trusted_memory && (o.backend!="x64" || o.cdylib || o.spectre) {
        option_error(false,2,"--unsafe-no-memory-checks requires standalone --backend x64 output without Spectre mitigations");
    }
    if o.optimize && (o.backend!="x64" || o.cdylib || !o.whole_program || !o.trusted_memory) {
        option_error(false,2,"--optimize requires standalone --backend x64 output with --whole-program and --unsafe-no-memory-checks");
    }
    if o.count_blocks>0 && o.block_counts>0 { option_error(false,2,"--count-blocks and --block-counts cannot be used together"); }
    let counted_library = o.cdylib && o.backend=="x64" && o.guards && o.whole_program && !o.small;
    if (o.count_blocks>0 || o.block_counts>0) && (!o.optimize && !counted_library || o.compress || o.debug || o.generate!=0 || o.profile!=0) {
        option_error(false,2,"--count-blocks and --block-counts require --optimize, or --cdylib with --guard-pages and --whole-program, without --opt-size, --compress, debug info or PGO");
    }
    if o.count_blocks>0 && argv[o.count_blocks].len==0 || o.block_counts>0 && argv[o.block_counts].len==0 {
        option_error(false,2,"--count-blocks and --block-counts need a path");
    }
    if o.huge_pages && (o.backend!="x64" || o.cdylib || o.compress) {
        option_error(false,2,"--huge-pages requires uncompressed standalone --backend x64 output");
    }
    if o.stack_mib>0 && o.backend!="x64" {
        option_error(false,2,"--native-stack-mib requires --backend x64");
    }
    if o.stack_mib>1024 && o.cdylib {
        option_error(false,2,"--native-stack-mib takes at most 1024 with --cdylib");
    }
    if o.function_map && (o.backend!="x64" || o.compress) {
        option_error(false,2,"--function-map requires uncompressed --backend x64 output");
    }
    if o.small && o.backend!="x64" && o.backend!="aarch64" {
        option_error(false,2,"--opt-size is only supported with --backend x64 or --backend aarch64");
    }
    if o.debug && o.backend!="x64" && o.backend!="aarch64" {
        option_error(false,2,"--debug-info is only supported with --backend x64 or --backend aarch64");
    }
    if o.build && o.backend=="c" && !o.cdylib { option_error(true,1,"--backend C currently requires --cdylib"); }
    if o.c_opt!=0 && o.backend!="c" {
        if !o.build { option_error(false,2,"--c-opt is only supported with --backend c"); }
        var msg: u8[>..]=[];
        format(msg,"--c-opt is only supported with --backend c (got ",backend_label(o.backend),")");
        option_error(true,1,msg);
    }
    if o.init!=0 && (o.backend!="x64" || !o.cdylib) { option_error(false,1,"--init-export requires --backend x64 --cdylib"); }
}

fn launcher_plan(o: const Options&) {
    var msg: u8[>..]=[];
    format(msg,"plan ",o.backend," ",o.input-1," ",o.cache-1," ",
           " ",o.cpu-1," ",o.jobs-1," ",o.limit-1," ",o.output-1);
    msg.push(' ');
    duration_text(msg,o.budget_ns);
    write_stdout(msg);
}

// Convert a positive binary64 duration to nanoseconds, rounding once
// to the nearest even nanosecond. The exact product needs 83 bits.
// Saturate at the range of the signed monotonic clock.
fn duration_ns(seconds: f64) -> i64 {
    let bits = binary::bits_of_f64(seconds);
    var shift = 1075 - ((bits>>52) as i64);
    if shift > 83 { return 0; }
    if shift < 19 { return 0x7fffffffffffffff; }
    let mantissa = (bits&0xfffffffffffff)|0x10000000000000;
    let low = (mantissa&0xffffffff)*1000000000;
    let high = (mantissa>>32)*1000000000 + (low>>32);
    var word = (high<<32)|(low&0xffffffff);
    var top = high>>32;
    var sticky = false;
    if shift >= 64 {
        shift -= 32;
        sticky = (low&0xffffffff) != 0;
        word = high;
        top = 0;
    }
    var n = (top<<(64-shift))|(word>>shift);
    let half = (1 as u64)<<(shift-1);
    let tail = word&((half<<1)-1);
    if tail > half || (tail == half && (sticky || (n&1) != 0)) { n += 1; }
    if n > 0x7fffffffffffffff { return 0x7fffffffffffffff; }
    return n as i64;
}

fn duration_text(out: u8[>..]&, ns: i64) {
    let unit: i64 = if ns >= 1000000000 { 1000000000 } else if ns >= 1000000 { 1000000 }
        else if ns >= 1000 { 1000 } else { 1 };
    format(out,ns/unit);
    var rem = ns%unit;
    if rem != 0 {
        out.push('.');
        var d = unit;
        while rem != 0 {
            d /= 10;
            out.push('0'+((rem/d) as u8));
            rem %= d;
        }
    }
    out.append(if unit == 1 { "ns" } else if unit == 1000 { "µs" } else if unit == 1000000 { "ms" } else { "s" });
}

fn check_time(o: const Options&, start: i64, reading: const u8[:] = "") {
    if clock_ns()-start < o.budget_ns { return; }
    var msg: u8[>..] = [];
    if reading.len > 0 {
        format(msg,reading,": exceeded build time limit while reading input");
        if !o.build && o.backend != "x64" && o.backend != "aarch64" {
            msg.push('\n');
            write_stderr(msg);
            exit(1);
        }
    } else if o.build {
        msg.append("the build exceeded its time limit of ");
        duration_text(msg,o.budget_ns);
    } else { msg.append("compilation time limit exceeded"); }
    option_error(o.build,1,msg);
}

fn signature_type(out: u8[>..]&, ty: wtype::ValType) {
    if ty.kind!=wtype::ValKind.Ref {
        let name=match ty.kind {
        I32 => "I32",
        I64 => "I64",
        F32 => "F32",
        F64 => "F64",
        V128 => "V128",
        Ref => "Ref",
        };
        out.append(name);
        return;
    }
    let heap=ty.ref_type.heap;
    let name=match heap.kind {
        Func => "Func",
        Extern => "Extern",
        Any => "Any",
        Eq => "Eq",
        I31 => "I31",
        Struct => "Struct",
        Array => "Array",
        None => "None",
        NoFunc => "NoFunc",
        NoExtern => "NoExtern",
        Exn => "Exn",
        NoExn => "NoExn",
        Cont => "Cont",
        NoCont => "NoCont",
        Defined => "Defined",
        ExactDefined => "ExactDefined",
    };
    format(out,"Ref(RefType { nullable: ",if ty.ref_type.nullable { "true" } else { "false" },", heap: ",name);
    if heap.kind==wtype::HeapKind.Defined || heap.kind==wtype::HeapKind.ExactDefined { format(out,"(",heap.idx,")"); }
    out.append(" })");
}

fn continuation_heap(k: wtype::HeapKind) -> bool {
    return k == wtype::HeapKind.Cont || k == wtype::HeapKind.NoCont;
}

fn continuation_value(v: wtype::ValType) -> bool {
    return v.kind == wtype::ValKind.Ref && continuation_heap(v.ref_type.heap.kind);
}

// Only the Store compiler supplies the continuation runtime. A declaration
// alone can require it, even when no function contains a suspend instruction.
fn needs_continuation_host(m: const wdec::Module&) -> bool {
    for tag in m.tags { if m.subtypes[tag.function].len2 != 0 { return true; } }
    for ty in m.subtypes { if ty.comp_kind == wtype::CompositeKind.Cont { return true; } }
    for vt in m.val_types { if continuation_value(vt) { return true; } }
    for vt in m.local_types { if continuation_value(vt) { return true; } }
    for field in m.fields {
        if field.storage.kind == wtype::StorageKind.Val && continuation_value(field.storage.val_type) { return true; }
    }
    for g in m.globals { if continuation_value(g.ty.value) { return true; } }
    for t in m.tables { if continuation_heap(t.ty.element.heap.kind) { return true; } }
    for el in m.elements { if continuation_heap(el.ref_type.heap.kind) { return true; } }
    return m.saw_cont_op;
}

fn check_native_module(o: const Options&, m: const wdec::Module&) {
    for imp in m.imports {
        if imp.kind == wdec::ImportKindTag.Func { continue; }
        var msg: u8[>..] = [];
        msg.append("x64: only plain function imports are supported (got ");
        option_quote(msg, wdec::mod_slice(m, imp.module_span));
        msg.append("::");
        option_quote(msg, wdec::mod_slice(m, imp.name_span));
        msg.push(')');
        option_error(o.build, 4, msg);
    }
    // Native type IDs can reference the current group or its predecessors.
    // The validator has already checked reciprocity across the module.
    for ty in m.subtypes {
        if ty.has_descriptor {
            let group = m.type_groups[ty.group_idx];
            if ty.descriptor >= group.start + group.len {
                option_error(o.build, 4, "x64: type reference outside recursion group");
            }
        }
    }
    if needs_continuation_host(m) {
        option_error(o.build, 4, "x64: stack-switching requires StoreCdylib host runtime");
    }
}

fn signature_text(msg: u8[>..]&, m: const wdec::Module&, ft: wtype::SubTypeRec) {
    msg.append("FuncType { params: [");
    for i in ft.len1 {
        if i!=0 { msg.append(", "); }
        signature_type(msg,m.val_types[ft.start1+i]);
    }
    msg.append("], results: [");
    for i in ft.len2 {
        if i!=0 { msg.append(", "); }
        signature_type(msg,m.val_types[ft.start2+i]);
    }
    msg.append("] }");
}

fn callback_error(o: const Options&, m: const wdec::Module&, msg: u8[>..]&) -> bool {
    let native=o.backend=="x64" || o.backend=="aarch64";
    for imp in m.imports {
        if imp.kind!=wdec::ImportKindTag.Func && imp.kind!=wdec::ImportKindTag.ExactFunc { continue; }
        let problem=callback_mismatch(m,imp,o.typed_callbacks);
        if problem.len==0 { continue; }
        if native { msg.append("x64: "); }
        msg.append("cdylib import ");
        option_quote(msg,wdec::mod_slice(m,imp.module_span));
        msg.append(if native { "::" } else { "." });
        option_quote(msg,wdec::mod_slice(m,imp.name_span));
        msg.append(" has unsupported ");
        if native {
            msg.append("signature ");
            signature_text(msg,m,m.subtypes[imp.type_idx]);
        } else { msg.append(problem); }
        return true;
    }
    return false;
}

// Both native targets share main's standalone admission diagnostics.
fn check_entry(o: const Options&, m: const wdec::Module&) {
    for ex in m.exports {
        if ex.kind != wtype::ExternalKind.Func || wdec::mod_slice(m,ex.name) != "_start" { continue; }
        let idx,_ = wdec::mod_func_type_idx(m,ex.index);
        let ty = m.subtypes[idx];
        if ty.len1 == 0 && (ty.len2 == 0 || (ty.len2 == 1 && m.val_types[ty.start2].kind == wtype::ValKind.I32)) {
            return;
        }
        let params = ty.len1 != 0;
        var msg: u8[>..] = [];
        msg.append("x64: standalone _start export must ");
        msg.append(if params { "take 0 parameters" } else { "return () or (i32)" });
        msg.append(" (got [");
        let start = if params { ty.start1 } else { ty.start2 };
        let count = if params { ty.len1 } else { ty.len2 };
        for i in count {
            if i != 0 { msg.append(", "); }
            signature_type(msg,m.val_types[start+i]);
        }
        msg.append("])");
        option_error(o.build,4,msg);
    }
    if !m.has_start {
        option_error(o.build,4,"x64: standalone executable requires an exported `_start` function or start section");
    }
}
