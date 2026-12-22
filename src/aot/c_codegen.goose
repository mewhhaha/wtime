namespace waot;

import std;
import os;
import wasi.tool_files;
import types.error;
import types.types;
import decode.module;
import aot.library;
import aot.c_functions;

// Templates are text in the generated project. The compiler does not
// compile or link any of them into wtime.
let C_HEADER = embed_file("templates/c_header.in");
let C_SIMD = embed_file("templates/c_simd.in");
let C_TYPES = embed_file("templates/c_types.in");
let C_EXPORTS = embed_file("templates/c_exports.in");

fn c_string(out: u8[>..]&, bytes: const u8[:]) {
    out.push('"');
    for b in bytes {
        if b=='?' { out.append("\\?"); }
        else if b>=32 && b<127 && b!='"' && b!='\\' { out.push(b); }
        else {
            // Fixed-width octal cannot absorb following digits or create
            // trigraphs. Names may contain embedded NULs.
            out.push('\\');
            out.push('0'+(b>>6));
            out.push('0'+((b>>3)&7));
            out.push('0'+(b&7));
        }
    }
    out.push('"');
}

fn c_name(out: u8[>..]&, name: const u8[:]) {
    out.push('{');
    c_string(out,name);
    format(out,",",name.len,"}");
}

fn c_file(dir: const u8[:], name: const u8[:], data: const u8[:]) -> bool {
    var path: u8[>..]=[];
    path.append(dir);
    path.push(wpath::SEPARATOR);
    path.append(name);
    return wpath::replace_file(path,data);
}

fn c_constant(m: const wdec::Module&, expr: wdec::ExprSpan) -> u64,bool {
    if expr.len!=2 { return 0,false; }
    let ins=m.insns[expr.start];
    if ins.opcode==0x41 || ins.opcode==0x43 { return ins.a,true; }
    if ins.opcode==0x42 || ins.opcode==0x44 { return ins.u64_val,true; }
    if ins.opcode==0xd0 { return 0,true; }
    if ins.opcode==0xd2 { return ins.a+1,true; }
    return 0,false;
}

fn c_initialization(m: const wdec::Module&, rt: u8[>..]&, out: u8[>..]&) -> bool {
    out.append("uint8_t initialize(Ctx *ctx,V *args) {\n    uint8_t *p;\n");
    for g,i in m.globals {
        if g.init.len==2 && m.insns[g.init.start].opcode==0xfd0c {
            let ins=m.insns[g.init.start];
            format(out,"    ctx->globals[",i,"]=(V){.words={",ins.u64_val,"ULL,",ins.u64_val2,"ULL}};\n");
            continue;
        }
        let v,ok=c_constant(m,g.init);
        if !ok { return false; }
        format(out,"    ctx->globals[",i,"].u=",v,"ULL;\n");
    }
    rt.append("const Segment segments[ND+1]={\n");
    for d,i in m.data {
        let bytes=wdec::mod_slice(m,d.bytes);
        rt.append("    {(const uint8_t *)");
        c_string(rt,bytes);
        format(rt,",",bytes.len,"},\n");
        if d.mode==wdec::SegmentModeKind.Active {
            let offset,ok=c_constant(m,d.offset_expr);
            if !ok { return false; }
            format(out,"    p=range(ctx->mem[0],",offset,"ULL,0,",bytes.len,"); if (!p) return 2;\n",
                "    memcpy(p,segments[",i,"].bytes,",bytes.len,");\n");
        } else { format(out,"    ctx->sizes[",i,"]=",bytes.len,";\n"); }
    }
    rt.append("    {0}};\n");
    if m.has_start { format(out,"    return f",m.start_func,"(ctx,args);\n}\n"); }
    else { out.append("    return 0;\n}\n"); }
    return true;
}

fn c_metadata(m: const wdec::Module&, roles: const u8[:], slots: const u32[:], rt: u8[>..]&, out: u8[>..]&) -> bool {
    rt.append("#include \"types.h\"\nstatic const char *trap_text(uint8_t code) {\n    switch (code) {\n");
    for message,i in LIBRARY_TRAPS { format(rt,"    case ",i+1,": return \"",message,"\";\n"); }
    rt.append("    default: return NULL;\n    }\n}\n");
    if roles.len > 1 {
        rt.append("static const uint8_t roles[NM]={0");
        for i in 1..roles.len { format(rt,",",roles[i]); }
        rt.append("};\nstatic const uint64_t limits[NM]={0");
        for i in 1..roles.len { format(rt,",",m.memories[i].limits.max*65536,"ULL"); }
        rt.append("};\n");
    }
    rt.append("const Slot slots[WT_SLOTS+1]={\n");
    for entry,i in slots {
        if entry==0 { continue; }
        let idx,_=wdec::mod_func_type_idx(m,entry-1);
        format(rt,"    [",i,"]={f",entry-1,",",idx,",",library_worker_width(m,entry),",",entry,"},\n");
    }
    rt.append("    [WT_SLOTS]={0}};\n");
    if m.imports.len > 0 {
        rt.append("static const Import imports[NIMP+1]={\n");
        for imp,i in m.imports {
            let module=wdec::mod_slice(m,imp.module_span);
            let field=wdec::mod_slice(m,imp.name_span);
            rt.append("    {");
            c_name(rt,module);
            rt.push(',');
            c_name(rt,field);
            rt.append("},\n");
            let ft=m.subtypes[imp.type_idx];
            let token=ft.len1>0 && m.val_types[ft.start1].kind==wtype::ValKind.Ref;
            if callback_mismatch(m,imp).len!=0 { return false; }
            let narrow=ft.len2>0 && library_narrow(m.val_types[ft.start2].kind);
            let par=module=="squid:par" && field=="dispatch";
            format(out,"uint8_t f",i,"(Ctx *ctx,V *a) {\n    return host_call(ctx,",i,",",
                if token { "a[0].u" } else { "0" },",",
                if ft.len1==2 { "a[1].u" } else if ft.len1==1 && !token { "a[0].u" } else { "0" },",",
                if ft.len2==1 { "a" } else { "NULL" },",",if narrow { "1" } else { "0" },",",if par { "1" } else { "0" },");\n}\n");
        }
        rt.append("    {{0},{0}}};\n");
    }
    rt.append("static const Export exports[]={\n");
    for ex in m.exports {
        if ex.kind!=wtype::ExternalKind.Func { continue; }
        let idx,_=wdec::mod_func_type_idx(m,ex.index);
        let ft=m.subtypes[idx];
        if ft.len1>1 || ft.len2>1 ||
            (ft.len1>0 && m.val_types[ft.start1].kind==wtype::ValKind.V128) ||
            (ft.len2>0 && m.val_types[ft.start2].kind==wtype::ValKind.V128) { continue; }
        let narrow=ft.len1>0 && library_narrow(m.val_types[ft.start1].kind);
        rt.append("    {");
        c_name(rt,wdec::mod_slice(m,ex.name));
        format(rt,",f",ex.index,",",if narrow { "1" } else { "0" },",",ft.len2,"},\n");
    }
    rt.append("    {{0},0,0,0}};\n");
    var ng_exp: i64 = 0;
    for ex in m.exports {
        if ex.kind==wtype::ExternalKind.Global { ng_exp += 1; }
    }
    format(rt,"#define NG_EXP ",ng_exp,"\n");
    if ng_exp > 0 {
        rt.append("static const Global globals[]={\n");
        for ex in m.exports {
            if ex.kind!=wtype::ExternalKind.Global { continue; }
            let ty=m.globals[ex.index].ty;
            let k=ty.value.kind;
            let kind=if k==wtype::ValKind.I32 { 0 } else if k==wtype::ValKind.I64 { 1 }
                else if k==wtype::ValKind.F32 { 2 } else if k==wtype::ValKind.F64 { 3 } else { 4 };
            rt.append("    {");
            c_name(rt,wdec::mod_slice(m,ex.name));
            format(rt,",",ex.index,",",kind,",",if ty.mutable { 1 } else { 0 },"},\n");
        }
        rt.append("    {{0},0,0,0}};\n");
    }
    var funcs: i64[>..]=[];
    for i in wdec::mod_total_funcs(m) { funcs.push(i); }
    let names: const u8[:][3]=["wtime:allocate","wtime:reset","wtime:finish_invocation"];
    let macros: const u8[:][3]=["WT_ALLOCATE_FN","WT_RESET_FN","WT_FINISH_FN"];
    for name,i in names {
        let target=library_fixed_target(m,funcs,name,i!=2);
        format(rt,"#define ",macros[i]," ");
        if target<0 { rt.append("((Fn)0)\n"); } else { format(rt,"f",target,"\n"); }
    }
    return true;
}

fn c_error(msg: const u8[:]) -> wtype::Error { return wtype::err_new(wtype::ErrorKind.Link,msg); }

// Function slots are immutable module data. Externref slots belong to
// each instance, including any private copy made for a pure worker.
// Keep NTABLE as table zero's size for the worker ABI.
fn c_tables(m: const wdec::Module&, slots: u32[>..]&, types: u8[>..]&) -> wtype::Error {
    var used: bool[>..] = [];
    used.resize(m.tables.len,false);
    for ins in m.insns {
        if ins.opcode == 0x11 { used[ins.b] = true; }
        if ins.opcode == 0x25 || ins.opcode == 0x26 {
            used[ins.a] = true;
            if ins.opcode == 0x26 && !c_extern_table(m,ins.a) {
                return c_error("unsupported C function table mutation");
            }
        }
    }
    for el in m.elements {
        if el.mode == wdec::SegmentModeKind.Active { used[el.table_idx] = true; }
    }
    var bases: i64[>..] = [];
    var refs: u64 = 0;
    var workers: u64 = 0;
    for t,i in m.tables {
        bases.push(slots.len);
        if t.has_init { return c_error("unsupported C table initializer"); }
        let external = c_extern_table(m,i as u32);
        if !used[i] && (i != 0 || external) { continue; }
        let lim = t.ty.limits;
        if t.ty.index_type != wtype::IndexType.I32 { return c_error("unsupported C table layout"); }
        if external {
            if !lim.has_max || lim.max != lim.min || lim.min > 4096 {
                return c_error("C externref tables must be fixed size with at most 4096 entries");
            }
            format(types,"#define WT_TABLE",i,"(i) ctx->refs[",refs,"ULL+(i)]\n");
            // Even a zero-length table needs a valid C lvalue in the
            // unreachable branch following its unconditional bounds trap.
            refs += if lim.min == 0 { 1 } else { lim.min };
        } else {
            if lim.min > 65536 { return c_error("unsupported C table layout"); }
            if i == 0 { workers = lim.min; }
            format(types,"#define WT_BASE",i," ",slots.len,"ULL\n",
                "#define WT_TABLE",i,"(i) slots[WT_BASE",i,"+(i)].ref\n");
            slots.resize(slots.len+(lim.min as i64),0);
        }
    }
    for el in m.elements {
        if el.mode != wdec::SegmentModeKind.Active { continue; }
        let size = m.tables[el.table_idx].ty.limits.min;
        let off,ok = c_constant(m,el.offset_expr);
        if !ok || off > size || (el.items_len as u64) > size-off { return c_error("invalid C element offset"); }
        for j in el.items_len {
            let expr = m.elem_exprs[el.items_start+j];
            let entry,valid = c_constant(m,expr);
            if !valid { return c_error("unsupported C table initializer"); }
            if !c_extern_table(m,el.table_idx) {
                slots[bases[el.table_idx]+(off as i64)+j] = entry as u32;
            }
        }
    }
    format(types,"#define NTABLE ",workers,"\n#define WT_SLOTS ",slots.len,"\n#define WT_REFS ",refs,"\n");
    return wtype::err_ok();
}

// The Linux build driver owns an empty private staging directory. Split
// only at complete function boundaries, including all of a function's
// outlined helpers. Source exports keep their fixed file list.
fn c_write_unit(dir: const u8[:], prefix: const u8[:], index: i64, data: const u8[:]) -> bool {
    var name: u8[>..]=[];
    format(name,prefix,index,".c");
    if prefix=="sc_big" {
        var source: u8[>..]=[];
        source.append("#include \"types.h\"\n");
        source.append(data);
        return c_file(dir,name,source);
    }
    return c_file(dir,name,data);
}

fn compile_c99(m: const wdec::Module&, dir: const u8[:], guards: bool, spectre: bool,
               start: i64, budget_ns: i64, split: bool, adaptive: bool) -> wtype::Error {
    if m.imports.len!=(m.imported_funcs as i64) { return c_error("unsupported non-function import"); }
    if m.memories.len>0 && (m.memories[0].shared || m.memories[0].page_size_log2!=16) {
        return c_error("unsupported C memory layout");
    }
    var roles: u8[>..]=[];
    let admitted=library_views(m,roles,true);
    if !wtype::err_is_ok(admitted) { return admitted; }
    var slots: u32[>..]=[];
    var minimum: u64=0;
    var maximum: u64=0;
    if m.memories.len>0 {
        let mt=m.memories[0];
        minimum=mt.limits.min;
        maximum=if mt.limits.has_max { mt.limits.max } else if mt.index_type==wtype::IndexType.I64 { 1<<48 } else { 65536 };
    }
    var types: u8[>..]=[];
    var rt: u8[>..]=[];
    var code: u8[>..]=[];
    var chunks: u8[>..]=[];
    var header: u8[>..]=[];
    var has_simd = false;
    var has_mem_grow = false;
    var global_written: bool[>..] = [];
    global_written.resize(m.globals.len, false);
    for ins in m.insns {
        let op = ins.opcode;
        if (op>=0xfd00 && op<=0xfdff) || (op>=0xfa00 && op<=0xfa13) { has_simd = true; }
        else if op == 0x40 { has_mem_grow = true; }
        else if op == 0x24 && (ins.a as i64) < global_written.len { global_written[ins.a] = true; }
    }
    var global_exported: bool[>..] = [];
    global_exported.resize(m.globals.len, false);
    for ex in m.exports {
        if ex.kind == wtype::ExternalKind.Global && (ex.index as i64) < global_exported.len {
            global_exported[ex.index] = true;
        }
    }
    var global_const_ok: bool[>..] = [];
    var global_const_val: u64[>..] = [];
    global_const_ok.resize(m.globals.len, false);
    global_const_val.resize(m.globals.len, 0);
    for g,gi in m.globals {
        if !global_written[gi] && !global_exported[gi] && g.ty.value.kind != wtype::ValKind.V128 {
            let v,ok = c_constant(m,g.init);
            if ok {
                global_const_ok[gi] = true;
                global_const_val[gi] = v;
            }
        }
    }
    let mem0_is64 = m.memories.len > 0 && m.memories[0].index_type == wtype::IndexType.I64;
    let mem0_fixed = m.memories.len > 0 && m.memories[0].limits.has_max && m.memories[0].limits.min == m.memories[0].limits.max;
    let mem0_can_grow = !mem0_fixed && has_mem_grow;
    let mem0_min_bytes: u64 = if minimum <= 0xFFFFFFFFFFFF { minimum * 65536 } else { 0xFFFFFFFFFFFFFFFF };
    let use_guard_pages = guards && !mem0_is64 && !spectre && m.memories.len > 0;
    if spectre { header.append("#define WT_SPECTRE_MITIGATIONS 1\n"); }
    if use_guard_pages { header.append("#define WT_GUARD_PAGES 1\n"); }
    format(header, "#define WT_MEM0_MIN_BYTES ", mem0_min_bytes, "ULL\n");
    header.append(C_HEADER);
    if has_simd {
        header.resize(header.len-7, 0); // strip trailing "#endif\n"
        header.append(C_SIMD);
        header.append("#endif\n");
    }
    format(types,"#ifndef WT_TYPES_H\n#define WT_TYPES_H\n#include \"wtime_aot_rt.h\"\n#define NM ",if m.memories.len>0 { m.memories.len } else { 1 },
        "\n#define NG ",m.globals.len,"\n#define ND ",m.data.len,"\n#define NIMP ",m.imported_funcs,
        "\n#define MIN_PAGES ",minimum,"ULL\n#define MAX_PAGES ",maximum,"ULL\n");
    let table_error = c_tables(m,slots,types);
    if !wtype::err_is_ok(table_error) { return table_error; }
    types.append(C_TYPES);
    for i in wdec::mod_total_funcs(m) { format(types,"PRIVATE uint8_t f",i,"(Ctx *,V *);\n"); }
    types.append("#endif\n");
    code.append("#include \"types.h\"\n");
    // Determine whether all bodies stay in sc0.c so internal scalar calls
    // can invoke static direct-argument helpers without V ca[] marshaling.
    var max_body_insns: i64 = 0;
    for bd in m.bodies {
        if bd.insns_len > max_body_insns { max_body_insns = bd.insns_len; }
    }
    let single_unit = !split || (m.insns.len < 16384 && max_body_insns < 3000);
    var cmod = CModInfo {
        mem0_fixed: mem0_fixed,
        mem0_can_grow: mem0_can_grow,
        ..
    };
    cmod.global_written.append(global_written);
    cmod.global_const_ok.append(global_const_ok);
    cmod.global_const_val.append(global_const_val);
    let total_funcs = wdec::mod_total_funcs(m);
    cmod.direct_fn.resize(total_funcs, false);
    if single_unit {
        for bi in m.bodies.len {
            let id = bi + (m.imported_funcs as i64);
            if c_is_direct_sig(m, bi) {
                cmod.direct_fn[id] = true;
                c_direct_decl(code, m, bi, id);
                code.append(";\n");
            }
        }
    }
    if !c_metadata(m,roles,slots,rt,code) { return c_error("unsupported C import signature"); }
    if !c_initialization(m,rt,code) { return c_error("unsupported C constant expression"); }
    rt.append(C_EXPORTS);
    var unit: i64=0;
    var helper: i64=0;
    if !make_dir(dir) { return c_error("failed to create C output directory"); }
    for i in m.bodies.len {
        if (i & 63) == 0 && clock_ns()-start >= budget_ns {
            return c_error("cgen function emission: exceeded build time limit");
        }
        if split && code.len >= 1048576 {
            if !c_write_unit(dir,"sc",unit,code) { return c_error("failed writing C functions"); }
            unit+=1;
            code.clear();
            code.append("#include \"types.h\"\n");
        }
        if split && chunks.len >= 1048576 {
            if !c_write_unit(dir,"sh",helper,chunks) { return c_error("failed writing outlined C functions"); }
            helper+=1;
            chunks.clear();
        }
        var frame: u8[>..]=[];
        let begin=code.len;
        // Source exports allow guard pages to be selected by the C compiler.
        // Cached builds already know when only the checked path is possible.
        let e=c_function(m,i,roles,spectre,split && adaptive,!split || use_guard_pages,cmod,code,chunks,frame);
        if !wtype::err_is_ok(e) { return e; }
        // Large functions can dominate a worker's optimizer time.
        // Schedule them independently of adjacent smaller definitions.
        if split && adaptive && code.len-begin >= 262144 {
            if !c_write_unit(dir,"sc_big",i,code[begin..]) { return c_error("failed writing large C function"); }
            code.resize(begin,0);
        }
        if frame.len>0 {
            var name: u8[>..]=[];
            format(name,"f",i+(m.imported_funcs as i64),"_st.h");
            if !c_file(dir,name,frame) { return c_error("failed writing outlined C frame"); }
        }
    }
    if clock_ns()-start >= budget_ns { return c_error("cgen write: exceeded build time limit"); }
    if !c_file(dir,"wtime_aot_rt.h",header) || !c_file(dir,"types.h",types) ||
        !c_file(dir,"rt_exports.c",rt) || !c_write_unit(dir,"sc",unit,code) || !c_write_unit(dir,"sh",helper,chunks) {
        return c_error("failed writing C sources");
    }
    return wtype::err_ok();
}
