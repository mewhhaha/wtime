namespace waot;

import std;
import types.error;
import types.types;
import decode.module;
import validate.validator;
import aot.rust_ops;

let RUST_STACK=embed_file("templates/rust_stack.in");

struct RustLabel {
    id: i64,
    count: i64,
    looped: bool,
    conditional: bool,
}

fn rust_jump(out: u8[>..]&, label: RustLabel) {
    if label.id<0 { out.append("break 'done;"); return; }
    if label.count>0 { format(out,"s.copy_within(sp-",label.count,"..sp,base",label.id,"); "); }
    format(out,"sp=base",label.id,"+",label.count,"; ",if label.looped { "continue" } else { "break" }," 'b",label.id,";");
}

fn rust_call(out: u8[>..]&, m: const wdec::Module&, ins: wdec::Instruction) {
    var ty=ins.a;
    if ins.opcode==0x10 {
        let idx,_=wdec::mod_func_type_idx(m,ins.a);
        ty=idx;
    } else {
        format(out,"    sp-=1; let target=ctx.table_get(",ins.b,",s[sp] as u64)?;\n",
            "    let callee: fn(&mut G, &mut [V]) -> R<()>=match target {\n");
        for i in wdec::mod_total_funcs(m) {
            let idx,_=wdec::mod_func_type_idx(m,i as u32);
            if wval::defined_subtype(m,0,idx,0,ty) { format(out,"        ",i+1,"=>f",i,",\n"); }
        }
        out.append("        _=>return Err(4),\n    };\n");
    }
    let ft=m.subtypes[ty];
    format(out,"    sp-=",ft.len1,"; ");
    if ins.opcode==0x10 { format(out,"f",ins.a); }
    else { out.append("callee"); }
    format(out,"(ctx,&mut s[sp..])?; sp+=",ft.len2,";\n");
}

fn rust_unsupported(op: u16, bi: i64, pos: i64) -> wtype::Error {
    var hex: u8[>..]=[];
    wtype::append_hex_padded(hex,op,4);
    var msg: u8[>..]=[];
    format(msg,"function ",bi,": instruction ",pos," (0x",hex,"): unsupported instruction 0x",hex);
    return wtype::err_new(wtype::ErrorKind.Link,msg);
}

fn rust_function(m: const wdec::Module&, bi: i64, out: u8[>..]&) -> wtype::Error {
    let ft=m.subtypes[m.functions[bi]];
    let id=bi+(m.imported_funcs as i64);
    let body=m.bodies[bi];
    let wide=m.memories.len>0 && m.memories[0].index_type==wtype::IndexType.I64;
    let locals=body.locals_len+ft.len1;
    let capacity=(body.stack_peak as i64)+1;
    let bytes=(locals+capacity)*16;
    var labels: RustLabel[>..]=[];
    labels.push(RustLabel {id: -1,count: ft.len2,looped: false,conditional: false});
    format(out,"#[inline(never)]\npub fn f",id,"<G:Guest+?Sized>(ctx:&mut G,args:&mut [V])->R<()> {\n",
        "    if !ctx.room(",bytes,") { return Err(8); }\n    body",id,"(ctx,args)\n}\n",
        "#[inline(never)]\nfn body",id,"<G:Guest+?Sized>(ctx:&mut G,args:&mut [V])->R<()> {\n");
    if bytes <= 1024 {
        format(out,"    let mut l=[0 as V;",locals,"];\n    let mut s=[0 as V;",capacity,"];\n");
    } else {
        format(out,"    let mut l=slots::<V>(",locals,")?;\n    let mut s=slots::<V>(",capacity,")?;\n");
    }
    if ft.len1>0 { format(out,"    l[..",ft.len1,"].copy_from_slice(&args[..",ft.len1,"]);\n"); }
    out.append(RUST_STACK);
    out.append("    'done: {\n");
    for ip in body.insns_start..body.insns_start+body.insns_len {
        let ins=m.insns[ip];
        let op=ins.opcode;
        let level=labels.len-1;
        if op==2 || op==3 || op==4 {
            let bt=ins.u64_val as! i64;
            var args: i64=0;
            var results: i64=0;
            if ins.imm_kind==wdec::IMM_BLOCK_TYPE || bt<0 {
                if bt != -64 { results=1; }
            } else {
                args=m.subtypes[bt].len1;
                results=m.subtypes[bt].len2;
            }
            if op==4 { out.append("    sp-=1;\n"); }
            format(out,"    let base",ip,"=sp-",args,";\n    'b",ip,": ",if op==3 { "loop " } else { "" },"{\n");
            if op==4 { out.append("    if s[sp]!=0 {\n"); }
            labels.push(RustLabel {id:ip,count:if op==3 { args } else { results },looped:op==3,conditional:op==4});
        } else if op==5 {
            out.append("    } else {\n");
        } else if op==0x0b {
            let label=labels[level];
            if label.conditional { out.append("    }\n"); }
            if label.looped { format(out,"    break 'b",label.id,";\n"); }
            out.append("    }\n");
            labels.resize(level);
        } else if op==0x0c || op==0x0d {
            out.append(if op==0x0c { "    { " } else { "    sp-=1; if s[sp]!=0 { " });
            rust_jump(out,labels[level-(ins.a as i64)]);
            out.append(" }\n");
        } else if op==0x0e {
            let count=wdec::pool_len(ins);
            out.append("    sp-=1; match s[sp] {\n");
            for i in count+1 {
                if i<count { format(out,"    ",i,"=>{ "); }
                else { out.append("    _=>{ "); }
                let distance=if i<count { m.u32_pool[ins.pool_start+i] } else { ins.b };
                rust_jump(out,labels[level-(distance as i64)]);
                out.append(" }\n");
            }
            out.append("    }\n");
        } else if op==0x0f { out.append("    break 'done;\n"); }
        else if op==0x10 || op==0x11 { rust_call(out,m,ins); }
        else if !rust_basic(out,ins,wide) { return rust_unsupported(op,bi,ip-body.insns_start); }
    }
    if ft.len2>0 { format(out,"    args[..",ft.len2,"].copy_from_slice(&s[sp-",ft.len2,"..sp]);\n"); }
    out.append("    Ok(())\n}\n");
    return wtype::err_ok();
}
