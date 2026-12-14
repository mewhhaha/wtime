namespace waot;

import std;
import types.error;
import types.types;
import decode.module;
import validate.validator;
import aot.c_ops;

struct CLabel {
    id: i64,
    count: i64,
    looped: bool,
    otherwise: bool,
}

fn c_jump(out: u8[>..]&, label: CLabel, level: i64) {
    if level==0 { out.append("goto done;"); return; }
    if label.count>0 {
        format(out,"memmove(s+base[",level,"],s+sp-",label.count,",",label.count,"*sizeof(V)); ");
    }
    format(out,"sp=base[",level,"]+",label.count,"; goto L",label.id,";");
}

fn c_call(out: u8[>..]&, m: const wdec::Module&, ins: wdec::Instruction) {
    var ty=ins.a;
    if ins.opcode==0x10 {
        let idx,_=wdec::mod_func_type_idx(m,ins.a);
        ty=idx;
    } else {
        out.append("    a=s[--sp].u; if (a>=NTABLE) return 3;\n    WT_SPEC_BARRIER(); if (!slots[a].run) return 4;\n");
        out.append("    switch(slots[a].type) {\n");
        for i in m.subtypes.len {
            if wval::defined_subtype(m,0,i as u32,0,ty) { format(out,"    case ",i,": break;\n"); }
        }
        out.append("    default: return 4;\n    }\n    WT_SPEC_BARRIER();\n");
    }
    let ft=m.subtypes[ty];
    format(out,"    sp-=",ft.len1,"; tr=");
    if ins.opcode==0x10 { format(out,"f",ins.a); }
    else { out.append("slots[a].run"); }
    format(out,"(ctx,s+sp); if (tr) return tr; sp+=",ft.len2,";\n");
}

let C_TEMPS: const u8[:] = "    uint64_t a,b,n; uint8_t tr,*p,*q; V v;\n";

fn c_instruction_error(op: u16) -> wtype::Error {
    var err: u8[>..]=[];
    err.append("C backend unsupported opcode 0x");
    wtype::append_hex_padded(err,op,if op>255 { 4 } else { 2 });
    return wtype::err_new(wtype::ErrorKind.Link,err);
}

fn c_function(m: const wdec::Module&, bi: i64, out: u8[>..]&, chunks: u8[>..]&, header: u8[>..]&) -> wtype::Error {
    let ft=m.subtypes[m.functions[bi]];
    let id=bi+(m.imported_funcs as i64);
    let body=m.bodies[bi];
    let last=body.insns_start+body.insns_len;
    let wide=m.memories.len>0 && m.memories[0].index_type==wtype::IndexType.I64;
    let locals=body.locals_len+ft.len1+1;
    let capacity=(body.stack_peak as i64)+1;
    let depth=(body.maximum_nesting as i64)+2;
    let bytes=(locals+capacity)*16+depth*8;
    var labels: CLabel[>..]=[];
    labels.push(CLabel {id: 0,count: ft.len2,looped: false,otherwise: false});
    var sub: i64=0;
    var code: u8[>..]=[];
    var ip=body.insns_start;
    while ip<last {
        let ins=m.insns[ip];
        let op=ins.opcode;
        let level=labels.len-1;
        // Only split straight-line spans. Branches and their target labels
        // stay together. The helper shares the live locals and operand stack.
        if body.insns_len>=3000 && op>=0x1a && op!=0x25 && op!=0xfc10 {
            var end=ip;
            while end<last && end-ip<384 && m.insns[end].opcode>=0x1a && m.insns[end].opcode!=0x25 && m.insns[end].opcode!=0xfc10 { end+=1; }
            if end-ip>=128 {
                if sub==0 {
                    format(header,"#include \"types.h\"\ntypedef struct { V l[",locals,"],s[",capacity,"]; size_t sp; } Frame",id,";\n");
                    format(chunks,"#include \"f",id,"_st.h\"\n");
                }
                format(header,"PRIVATE uint8_t f",id,"_part",sub,"(Ctx *,Frame",id," *);\n");
                format(chunks,"NOINLINE uint8_t f",id,"_part",sub,"(Ctx *ctx, Frame",id," *f) {\n",
                    "    V *s=f->s,*l=f->l; size_t sp=f->sp;\n",C_TEMPS);
                while ip<end {
                    if !c_basic(chunks,m.insns[ip],wide) { return c_instruction_error(m.insns[ip].opcode); }
                    ip+=1;
                }
                chunks.append("    f->sp=sp; return 0;\n}\n");
                format(code,"    frame.sp=sp; tr=f",id,"_part",sub,"(ctx,&frame); if (tr) return tr; sp=frame.sp;\n");
                sub+=1;
                continue;
            }
        }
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
            if op==4 { code.append("    a=s[--sp].u;\n"); }
            format(code,"    base[",level+1,"]=sp-",args,";\n");
            if op==3 { format(code,"L",ip,": ;\n"); }
            if op==4 { format(code,"    if (!a) goto E",ip,";\n"); }
            labels.push(CLabel {id: ip,count: if op==3 { args } else { results },looped: op==3,otherwise: op==4});
        } else if op==5 {
            format(code,"    goto L",labels[level].id,";\nE",labels[level].id,": ;\n");
            labels[level].otherwise=false;
        } else if op==0x0b {
            let label=labels[level];
            if label.otherwise { format(code,"E",label.id,": ;\n"); }
            if level!=0 && !label.looped { format(code,"L",label.id,": ;\n"); }
            labels.resize(level);
        } else if op==0x0c || op==0x0d {
            let target=level-(ins.a as i64);
            code.append(if op==0x0c { "    { " } else { "    if (s[--sp].u) { " });
            c_jump(code,labels[target],target);
            code.append(" }\n");
        } else if op==0x0e {
            let count=wdec::pool_len(ins);
            code.append("    switch (s[--sp].u) {\n");
            for i in count+1 {
                if i<count { format(code,"    case ",i,": "); }
                else { code.append("    default: "); }
                let distance=if i<count { m.u32_pool[ins.pool_start+i] } else { ins.b };
                let target=level-(distance as i64);
                c_jump(code,labels[target],target);
                code.push('\n');
            }
            code.append("    }\n");
        } else if op==0x0f { code.append("    goto done;\n"); }
        else if op==0x10 || (op==0x11 && ins.b==0) { c_call(code,m,ins); }
        else if op==0x25 || op==0xfc10 {
            let count=m.tables[ins.a].ty.limits.min;
            if op==0xfc10 { format(code,"    s[sp++].u=",count,"ULL;\n"); }
            else {
                // Initializers of extra tables and every table mutation are
                // rejected. Only table zero can contain non-null entries.
                format(code,"    a=s[sp-1].u; if (a>=",count,"ULL) return 3;\n",
                    "    WT_SPEC_BARRIER(); s[sp-1].u=",if ins.a==0 { "slots[a].ref" } else { "0" },";\n");
            }
        }
        else if !c_basic(code,ins,wide) { return c_instruction_error(op); }
        ip+=1;
    }
    if sub!=0 { format(out,"#include \"f",id,"_st.h\"\n"); }
    format(out,"static NOINLINE uint8_t body",id,"(Ctx *ctx,V *args) {\n");
    if sub!=0 { format(out,"    Frame",id," frame; V *l=frame.l,*s=frame.s;\n"); }
    else { format(out,"    V l[",locals,"],s[",capacity,"];\n"); }
    format(out,"    size_t base[",depth,"],sp=0;\n",C_TEMPS);
    if ft.len1>0 { format(out,"    memcpy(l,args,",ft.len1,"*sizeof(V));\n"); }
    if body.locals_len>0 { format(out,"    memset(l+",ft.len1,",0,",body.locals_len,"*sizeof(V));\n"); }
    out.append(code);
    out.append("done:\n");
    if ft.len2>0 { format(out,"    memmove(args,s+sp-",ft.len2,",",ft.len2,"*sizeof(V));\n"); }
    format(out,"    return 0;\n}\nNOINLINE uint8_t f",id,"(Ctx *ctx,V *args) {\n",
        "    if (!room(ctx,",bytes,")) return 8;\n    return body",id,"(ctx,args);\n}\n");
    return wtype::err_ok();
}
