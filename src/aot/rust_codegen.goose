namespace waot;

import std;
import os;
import wasi.tool_files;
import types.error;
import types.types;
import decode.module;
import aot.library;
import aot.rust_functions;

// These templates are emitted as guest source. wtime itself never links
// to the generated crates or to a Rust runtime.
let RUST_CORE=embed_file("templates/rust_core.in");
let RUST_HANDLE=embed_file("templates/rust_handle.in");
let RUST_EXPORTS=embed_file("templates/rust_exports.in");

fn rust_error(msg: const u8[:]) -> wtype::Error { return wtype::err_new(wtype::ErrorKind.Link,msg); }

fn rust_bool(b: bool) -> const u8[:] { if b { "true" } else { "false" } }

fn rust_bytes(out: u8[>..]&, bytes: const u8[:]) {
    out.append("b\"");
    for b in bytes {
        if b>=32 && b<127 && b!='"' && b!='\\' { out.push(b); }
        else { out.append("\\x"); wtype::append_hex_padded(out,b,2); }
    }
    out.push('"');
}

fn rust_package(input: const u8[:], name: const u8[:], out: u8[>..]&) -> bool {
    if name.len!=0 {
        for b in name {
            if !((b>='a' && b<='z') || (b>='A' && b<='Z') || (b>='0' && b<='9') || b=='-' || b=='_') { return false; }
        }
        out.append(name);
        return true;
    }
    var start: i64=0;
    var end=input.len;
    for b,i in input {
        if b=='/' { start=i+1; end=input.len; }
        if b=='.' && i>start { end=i; }
    }
    out.append("aot-");
    for b in input[start..end] {
        if (b>='a' && b<='z') || (b>='A' && b<='Z') || (b>='0' && b<='9') { out.push(b); }
        else if (b&0xc0)!=0x80 { out.push('-'); }
    }
    return true;
}

fn rust_file(dir: const u8[:], name: const u8[:], data: const u8[:]) -> bool {
    var path: u8[>..]=[];
    format(path,dir,"/",name);
    return wpath::replace_file(path,data);
}

fn rust_manifest(out: u8[>..]&, name: const u8[:], suffix: const u8[:]) {
    format(out,"[package]\nname = \"",name,suffix,"\"\nversion = \"0.1.0\"\nedition = \"2024\"\npublish = false\n\n");
}

fn rust_project(dir: const u8[:], name: const u8[:], lib: bool, root: const u8[:], code: const u8[:], data: const u8[:], rt: const u8[:]) -> bool {
    if !make_dir(dir) { return false; }
    let paths: const u8[:][5]=["src","core","core/src","p0","p0/src"];
    for path in paths {
        var sub: u8[>..]=[];
        format(sub,dir,"/",path);
        if !make_dir(sub) { return false; }
    }
    var cargo: u8[>..]=[];
    rust_manifest(cargo,name,"-core");
    if !rust_file(dir,"core/Cargo.toml",cargo) || !rust_file(dir,"core/src/lib.rs",RUST_CORE) { return false; }
    cargo.clear();
    rust_manifest(cargo,name,"-p0");
    format(cargo,"[dependencies]\nwasm-core = { package = \"",name,"-core\", path = \"../core\" }\n");
    if !rust_file(dir,"p0/Cargo.toml",cargo) ||
        !rust_file(dir,"p0/src/lib.rs","#![forbid(unsafe_code)]\nmod f0;\npub use f0::*;\n") ||
        !rust_file(dir,"p0/src/f0.rs",code) { return false; }
    cargo.clear();
    rust_manifest(cargo,name,"");
    if lib { cargo.append("[lib]\ncrate-type = [\"cdylib\"]\n\n"); }
    format(cargo,"[dependencies]\nwasm-core = { package = \"",name,"-core\", path = \"core\" }\n",
        "wasm-fns = { package = \"",name,"-p0\", path = \"p0\" }\n");
    if !lib && rt.len>0 {
        cargo.append("wtime-aot-rt = { path = \"");
        for b in rt {
            if b<32 || b==127 { cargo.append("\\u"); wtype::append_hex_padded(cargo,b,4); }
            else {
                if b=='\\' || b=='"' { cargo.push('\\'); }
                cargo.push(b);
            }
        }
        cargo.append("\" }\n");
    }
    format(cargo,"\n[workspace]\nmembers = [\"core\", \"p0\"]\n",
        "[profile.release]\npanic = \"abort\"\ncodegen-units = 1\n");
    return rust_file(dir,"src/data.bin",data) && rust_file(dir,if lib { "src/lib.rs" } else { "src/main.rs" },root) &&
        rust_file(dir,"Cargo.toml",cargo);
}

// Emit a constant expression in the same bit representation as the guest.
// The validator has already checked its stack and result type.
fn rust_const(m: const wdec::Module&, expr: wdec::ExprSpan, out: u8[>..]&) -> bool {
    format(out,"    let mut constants=slots::<V>(",expr.len,")?; let mut top=0usize;\n");
    for ip in expr.start..expr.start+expr.len-1 {
        let ins=m.insns[ip];
        let op=ins.opcode;
        if op==0x6a || op==0x6b || op==0x6c || op==0x7c || op==0x7d || op==0x7e {
            let w=if op>=0x7c { "u64" } else { "u32" };
            let ops: const u8[:][3]=["wrapping_add","wrapping_sub","wrapping_mul"];
            let j=if op>=0x7c { op-0x7c } else { op-0x6a };
            format(out,"    top-=1; constants[top-1]=(constants[top-1] as ",w,").",ops[j],"(constants[top] as ",w,") as V;\n");
            continue;
        }
        out.append("    constants[top]=");
        if op==0x41 || op==0x43 { format(out,ins.a); }
        else if op==0x42 || op==0x44 { format(out,ins.u64_val); }
        else if op==0xd0 { out.append("0"); }
        else if op==0xd2 { format(out,ins.a+1); }
        else if op==0x23 { format(out,"ctx.global(",ins.a,")"); }
        else if op==0xfd0c { format(out,ins.u64_val,"u128 | (",ins.u64_val2,"u128<<64)"); }
        else { return false; }
        out.append("; top+=1;\n");
    }
    return true;
}

fn rust_init(m: const wdec::Module&, out: u8[>..]&, data: u8[>..]&) -> bool {
    out.append("static BYTES:&[u8]=include_bytes!(\"data.bin\");\n");
    out.append("fn segments()->Vec<&'static [u8]> { vec![\n");
    for d in m.data {
        let begin=data.len;
        data.append(wdec::mod_slice(m,d.bytes));
        format(out,"    &BYTES[",begin,"..",data.len,"],\n");
    }
    out.append("] }\nstatic DATA:std::sync::LazyLock<Vec<&'static [u8]>>=std::sync::LazyLock::new(segments);\n");
    out.append("fn initialize(ctx:&mut dyn Guest,_:&mut [V])->R<()> {\n");
    for g,i in m.globals {
        if !rust_const(m,g.init,out) { return false; }
        format(out,"    ctx.set_global(",i,",constants[0]);\n");
    }
    for table,i in m.tables {
        if !table.has_init { continue; }
        if !rust_const(m,table.init,out) { return false; }
        format(out,"    for j in 0..ctx.table_size(",i,") { ctx.table_set(",i,",j,constants[0] as u64)?; }\n");
    }
    for el in m.elements {
        if el.mode!=wdec::SegmentModeKind.Active { continue; }
        if !rust_const(m,el.offset_expr,out) { return false; }
        format(out,"    let base=constants[0] as u64; checked_range(base,",el.items_len,",ctx.table_size(",el.table_idx,")).map_err(|_|3u8)?;\n");
        for j in el.items_len {
            if !rust_const(m,m.elem_exprs[el.items_start+j],out) { return false; }
            format(out,"    ctx.table_set(",el.table_idx,",base+",j,",constants[0] as u64)?;\n");
        }
    }
    for d,i in m.data {
        if d.mode!=wdec::SegmentModeKind.Active { continue; }
        if !rust_const(m,d.offset_expr,out) { return false; }
        format(out,"    ctx.data(",i,",constants[0] as u64,0,DATA[",i,"].len() as u64)?; ctx.drop_data(",i,");\n");
    }
    if m.has_start { format(out,"    f",m.start_func,"(ctx,&mut [])?;\n"); }
    out.append("    Ok(())\n}\n");
    return true;
}

fn rust_scalar(k: wtype::ValKind) -> i64 {
    return if k==wtype::ValKind.I32 { 0 } else if k==wtype::ValKind.I64 { 1 }
        else if k==wtype::ValKind.F32 { 2 } else if k==wtype::ValKind.F64 { 3 } else { 4 };
}

fn rust_metadata(m: const wdec::Module&, roles: const u8[:], out: u8[>..]&) -> bool {
    out.append("struct Import {module:&'static [u8],field:&'static [u8],token:bool,arg:bool,result:bool,narrow:bool,parallel:bool}\n");
    out.append("static IMPORTS:&[Import]=&[\n");
    for imp in m.imports {
        let module=wdec::mod_slice(m,imp.module_span);
        let field=wdec::mod_slice(m,imp.name_span);
        let ft=m.subtypes[imp.type_idx];
        let token=ft.len1>0 && m.val_types[ft.start1].kind==wtype::ValKind.Ref;
        if callback_mismatch(m,imp,true).len!=0 { return false; }
        let narrow=ft.len2>0 && library_narrow(m.val_types[ft.start2].kind);
        let par=module=="squid:par" && field=="dispatch";
        out.append("    Import{module:"); rust_bytes(out,module);
        out.append(",field:"); rust_bytes(out,field);
        format(out,",token:",rust_bool(token),",arg:",rust_bool(ft.len1==2 || (ft.len1==1 && !token)),",result:",
            rust_bool(ft.len2==1),",narrow:",rust_bool(narrow),",parallel:",rust_bool(par),"},\n");
    }
    out.append("];\nstruct Export { name:&'static [u8],run:Func,narrow:bool,result:bool }\nstatic EXPORTS:&[Export]=&[\n");
    for ex in m.exports {
        if ex.kind!=wtype::ExternalKind.Func { continue; }
        let idx,_=wdec::mod_func_type_idx(m,ex.index);
        let ft=m.subtypes[idx];
        if ft.len1>1 || ft.len2>1 ||
            (ft.len1>0 && m.val_types[ft.start1].kind==wtype::ValKind.V128) ||
            (ft.len2>0 && m.val_types[ft.start2].kind==wtype::ValKind.V128) { continue; }
        out.append("    Export{name:"); rust_bytes(out,wdec::mod_slice(m,ex.name));
        format(out,",run:|g,a|f",ex.index,"(g,a),narrow:",rust_bool(ft.len1>0 && library_narrow(m.val_types[ft.start1].kind)),
            ",result:",rust_bool(ft.len2==1),"},\n");
    }
    out.append("];\nstruct Global { name:&'static [u8],index:usize,kind:u8,writable:bool }\nstatic GLOBALS:&[Global]=&[\n");
    for ex in m.exports {
        if ex.kind!=wtype::ExternalKind.Global { continue; }
        let ty=m.globals[ex.index].ty;
        let k=ty.value.kind;
        if k==wtype::ValKind.V128 { continue; }
        let kind=rust_scalar(k);
        out.append("    Global{name:"); rust_bytes(out,wdec::mod_slice(m,ex.name));
        format(out,",index:",ex.index,",kind:",kind,",writable:",rust_bool(ty.mutable),"},\n");
    }
    out.append("];\nstatic ROLES:&[u8]=&[0");
    for i in 1..roles.len { format(out,",",roles[i]); }
    out.append("];\nstatic LIMITS:&[u64]=&[0");
    for i in 1..roles.len { format(out,",",m.memories[i].limits.max*65536); }
    out.append("];\nstatic WORKERS:&[Option<(Func,bool)>]=&[\n");
    var slots: u32[>..]=[];
    let _=library_workers(m,slots);
    for entry in slots {
        let width=library_worker_width(m,entry);
        if width==0 { out.append("    None,\n"); }
        else { format(out,"    Some((|g,a|f",entry-1,"(g,a),",rust_bool(width==4),")),\n"); }
    }
    out.append("];\n");
    var funcs: i64[>..]=[];
    for i in wdec::mod_total_funcs(m) { funcs.push(i); }
    let names: const u8[:][3]=["wtime:allocate","wtime:reset","wtime:finish_invocation"];
    let labels: const u8[:][3]=["ALLOCATE","RESET","FINISH"];
    for name,i in names {
        let target=library_fixed_target(m,funcs,name,i!=2);
        format(out,"const ",labels[i],":Option<Func>=");
        if target<0 { out.append("None;\n"); } else { format(out,"Some(|g,a|f",target,"(g,a));\n"); }
    }
    return true;
}

let RUST_COMMAND=embed_file("templates/rust_command.in");
let RUST_RUNTIME=embed_file("templates/rust_runtime.in");
let RUST_STD=embed_file("templates/rust_std.in");

fn rust_command(m: const wdec::Module&, out: u8[>..]&, path: const u8[:], flat: bool, external: bool) -> wtype::Error {
    var entry: i64=-1;
    var missing: i64=13;
    var reserve: i64=-1;
    var exported=false;
    var refused=false;
    for ex in m.exports {
        let field=wdec::mod_slice(m,ex.name);
        if field=="memory" && ex.kind==wtype::ExternalKind.Memory { exported=true; }
        if field=="__set_stack_limits" { refused=true; }
        if field=="_start" {
            if ex.kind==wtype::ExternalKind.Func { entry=ex.index as i64; }
            else { missing=15; }
        }
        if field=="goose.reserve" && ex.kind==wtype::ExternalKind.Func { reserve=ex.index as i64; }
    }
    let wide=m.memories.len>0 && m.memories[0].index_type==wtype::IndexType.I64;
    out.append("static MODULE:&[u8]=");
    rust_bytes(out,path);
    format(out,";\nconst WIDE:bool=",rust_bool(wide),";\nconst FLAT:bool=",rust_bool(flat && wide),
        ";\nconst MEMORY_EXPORTED:bool=",rust_bool(exported),";\nconst REFUSED:bool=",rust_bool(refused),";\n");
    out.append("static IMPORTS:&[(&[u8],&[u8],&[u8],u8)]=&[\n");
    for imp in m.imports {
        let ft=m.subtypes[imp.type_idx];
        out.append("    ("); rust_bytes(out,wdec::mod_slice(m,imp.module_span));
        out.append(","); rust_bytes(out,wdec::mod_slice(m,imp.name_span));
        out.append(",&[");
        for i in ft.len1 {
            let k=rust_scalar(m.val_types[ft.start1+i].kind);
            if k>3 { return rust_error("unsupported Rust import signature"); }
            format(out,k,",");
        }
        let result=if ft.len2==0 { 4 } else { rust_scalar(m.val_types[ft.start2].kind) };
        if ft.len2>1 || (ft.len2==1 && result>3) { return rust_error("unsupported Rust import signature"); }
        format(out,"],",result,"),\n");
    }
    out.append("];\nfn entry(ctx:&mut dyn Guest)->R<()> {\n");
    if entry>=0 {
        let idx,_=wdec::mod_func_type_idx(m,entry as u32);
        let ft=m.subtypes[idx];
        if ft.len1==0 { format(out,"    f",entry,"(ctx,&mut slots::<V>(",ft.len2,")?)\n"); }
        else { format(out,"    Err(",if entry<(m.imported_funcs as i64) { 14 } else { 16 },")\n"); }
    } else { format(out,"    Err(",missing,")\n"); }
    out.append("}\nfn reserve(ctx:&mut dyn Guest,control:i64,count:i64)->Option<R<i64>> {\n");
    if reserve>=0 {
        let idx,_=wdec::mod_func_type_idx(m,reserve as u32);
        let ft=m.subtypes[idx];
        if ft.len1!=2 || ft.len2!=1 || (rust_scalar(m.val_types[ft.start1].kind))>1 ||
            (rust_scalar(m.val_types[ft.start1+1].kind))>1 || (rust_scalar(m.val_types[ft.start2].kind))>1 {
            return rust_error("goose.reserve is not (address, address) -> address");
        }
        let a=if m.val_types[ft.start1].kind==wtype::ValKind.I32 { "u32" } else { "u64" };
        let b=if m.val_types[ft.start1+1].kind==wtype::ValKind.I32 { "u32" } else { "u64" };
        let r=if m.val_types[ft.start2].kind==wtype::ValKind.I32 { "i32" } else { "i64" };
        format(out,"    let mut args=[control as ",a," as V,count as ",b," as V];\n",
            "    Some(f",reserve,"(ctx,&mut args).map(|_|args[0] as ",r," as i64))\n");
    } else { out.append("    None\n"); }
    out.append("}\n");
    out.append(RUST_COMMAND);
    out.append(if external { RUST_RUNTIME } else { RUST_STD });
    return wtype::err_ok();
}

fn compile_rust(m: const wdec::Module&, lib: bool, input: const u8[:], name: const u8[:], dir: const u8[:],
    path: const u8[:], rt: const u8[:], flat: bool, start: i64, budget_ns: i64) -> wtype::Error {
    var package: u8[>..]=[];
    if !rust_package(input,name,package) { return rust_error("invalid Cargo package name"); }
    if m.imports.len!=(m.imported_funcs as i64) { return rust_error("unsupported non-function import"); }
    if m.memories.len>0 && (m.memories[0].shared || m.memories[0].page_size_log2!=16) {
        return rust_error("unsupported Rust memory layout");
    }
    if !lib && m.memories.len>1 { return rust_error("more than one memory is not supported"); }
    var roles: u8[>..]=[];
    let admitted=library_views(m,roles,true);
    if !wtype::err_is_ok(admitted) { return admitted; }
    var minimum: u64=0;
    var maximum: u64=0;
    if m.memories.len>0 {
        let mt=m.memories[0];
        minimum=mt.limits.min;
        maximum=if mt.limits.has_max { mt.limits.max } else if mt.index_type==wtype::IndexType.I64 { 1<<48 } else { 65536 };
    }
    var root: u8[>..]=[];
    var code: u8[>..]=[];
    var data: u8[>..]=[];
    code.append("#![allow(unused)]\nuse wasm_core::*;\n");
    for i in m.imported_funcs {
        format(code,"pub fn f",i,"<G:Guest+?Sized>(ctx:&mut G,args:&mut [V])->R<()> { ctx.import(",i,",args) }\n");
    }
    for bi in m.bodies.len {
        if (bi & 63) == 0 && clock_ns()-start >= budget_ns {
            return rust_error("rust codegen function emission: exceeded build time limit");
        }
        let e=rust_function(m,bi,code);
        if !wtype::err_is_ok(e) { return e; }
    }
    if !lib { root.append("#![forbid(unsafe_code)]\n"); }
    root.append("#![allow(unused)]\nuse wasm_core::*;\nuse wasm_fns::*;\n");
    format(root,"const MIN_PAGES:u64=",minimum,";\nconst MAX_PAGES:u64=",maximum,";\nconst NGLOBALS:usize=",m.globals.len,";\n");
    root.append("static TABLES:&[usize]=&[");
    for table in m.tables { format(root,table.ty.limits.min,","); }
    root.append("];\nstatic MESSAGES:&[&[u8]]=&[\n");
    for msg in LIBRARY_TRAPS { rust_bytes(root,msg); root.append(",\n"); }
    root.append("];\n");
    if lib { root.append("type Func = fn(&mut Call<'_>, &mut [V]) -> R<()>;\n"); }
    if !rust_init(m,root,data) { return rust_error("unsupported Rust constant expression"); }
    if lib {
        if !rust_metadata(m,roles,root) { return rust_error("unsupported Rust import signature"); }
        root.append(RUST_HANDLE);
        root.append(RUST_EXPORTS);
    } else {
        let e=rust_command(m,root,path,flat,rt.len>0);
        if !wtype::err_is_ok(e) { return e; }
    }
    if clock_ns()-start >= budget_ns { return rust_error("rust codegen functions: exceeded build time limit"); }
    if !rust_project(dir,package,lib,root,code,data,rt) { return rust_error("failed to write Cargo project"); }
    return wtype::err_ok();
}
