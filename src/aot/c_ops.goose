namespace waot;

import std;
import decode.module;
import types.types;
import validate.validator;

fn c_memory(out: u8[>..]&, ins: wdec::Instruction) {
    let widths: u8[23] = [4,8,4,8,1,1,2,2,1,1,2,2,4,4,4,8,4,8,1,2,1,2,4];
    let op = ins.opcode;
    let lane = op >= 0xfd54;
    let store = (op >= 0x36 && op <= 0x3e) || op == 0xfd0b || op >= 0xfd58;
    let width: i64 = if lane { 1 << (op & 3) } else if op > 0x3e { 16 } else { widths[op-0x28] as i64 };
    if store || lane { out.append("    v=s[--sp];\n"); }
    format(out,"    p=range(ctx->mem[",ins.b,"],s[--sp].u,",ins.u64_val,"ULL,",width,"); if (!p) return 2;\n");
    let offset = if lane { (ins.aux as i64)*width } else { 0 };
    if store {
        format(out,"    memcpy(p,v.bytes+",offset,",",width,");\n");
    } else {
        if !lane { out.append("    v=(V){0};\n"); }
        format(out,"    memcpy(v.bytes+",offset,",p,",width,");\n");
        if op >= 0x2c && op <= 0x35 && (op&1)==0 {
            format(out,"    v.u=",if op <= 0x2e { "(uint32_t)" } else { "" },"(int",width*8,"_t)v.u;\n");
        }
        out.append("    s[sp++]=v;\n");
    }
}

// Extending loads read eight bytes, splats one lane and zeroing
// loads four or eight bytes. No read can touch a byte beyond that span.
fn c_extended_load(out: u8[>..]&, ins: wdec::Instruction) {
    let op=ins.opcode;
    let extend=op<=0xfd06;
    let splat=op>=0xfd07 && op<=0xfd0a;
    let width: i64=if extend { 1<<((op-0xfd01)/2) } else if splat { 1<<(op-0xfd07) }
        else if op==0xfd5c { 4 } else { 8 };
    let bytes=if extend { 8 } else { width };
    format(out,"    p=range(ctx->mem[",ins.b,"],s[sp-1].u,",ins.u64_val,"ULL,",bytes,"); if (!p) return 2;\n");
    if extend {
        format(out,"    for (unsigned j=0;j<8;j+=",width,") {\n",
            "        a=0; memcpy(&a,p+j,",width,");\n");
        if (op&1)==1 { format(out,"        a=(int",width*8,"_t)a;\n"); }
        format(out,"        memcpy(v.bytes+2*j,&a,",width*2,");\n    }\n");
    } else if splat {
        format(out,"    for (unsigned j=0;j<16;j+=",width,") memcpy(v.bytes+j,p,",width,");\n");
    } else { format(out,"    v=(V){0}; memcpy(v.bytes,p,",width,");\n"); }
    out.append("    s[sp-1]=v;\n");
}

// Operands are normalized when produced. Keep all integer arithmetic
// unsigned except signed comparisons, shifts, and checked division.
// Stack chunks and scalar slots must agree on arity and trap behavior.
fn c_float_arity(op: u16) -> i64 {
    if (op >= 0x92 && op <= 0x98) || (op >= 0xa0 && op <= 0xa6) { return 2; }
    if (op >= 0x8b && op <= 0x91) || (op >= 0x99 && op <= 0x9f)
        || (op >= 0xa8 && op <= 0xab) || (op >= 0xae && op <= 0xb1)
        || (op >= 0xfc00 && op <= 0xfc07) { return 1; }
    return 0;
}

fn c_float(out: u8[>..]&, op: u16, dst: const u8[:], rhs: const u8[:]) {
    if op >= 0xa8 {
        let sat = op >= 0xfc00;
        let kind = if sat { op-0xfc00 } else if op >= 0xae { op-0xae+4 } else { op-0xa8 };
        format(out,"    { uint8_t err=wt_truncate(wt_f",if (kind&2)!=0 { "64" } else { "32" },
            "_bits(",dst,"),",kind>>2,",",kind&1,",",if sat { "1" } else { "0" },
            ",&",dst,"); if(err) return err; }\n");
        return;
    }
    let wide = op >= 0x99;
    let w = if wide { "64" } else { "32" };
    let suffix = if wide { "" } else { "f" };
    let kind = if wide { op-0x99 } else { op-0x8b };
    format(out,"    ",dst,"=bits",w,"(");
    if kind < 7 {
        let names: const u8[:][7] = ["fabs","","ceil","floor","trunc","roundeven","sqrt"];
        if kind == 1 { out.push('-'); }
        else { format(out,"__builtin_",names[kind],suffix); }
        format(out,"(wt_f",w,"_bits(",dst,"))");
    } else if kind < 11 {
        let ops: const u8[:][4] = ["+","-","*","/"];
        format(out,"wt_f",w,"_bits(",dst,")",ops[kind-7],"wt_f",w,"_bits(",rhs,")");
    } else {
        if kind == 13 { format(out,"__builtin_copysign",suffix); }
        else { format(out,"wt_f",w,if kind == 11 { "_min" } else { "_max" }); }
        format(out,"(wt_f",w,"_bits(",dst,"),wt_f",w,"_bits(",rhs,"))");
    }
    out.append(");\n");
}

fn c_numeric(out: u8[>..]&, op: u16) -> bool {
    if op == 0x45 || op == 0x50 { out.append("    s[sp-1].u=!s[sp-1].u;\n"); return true; }
    if op >= 0x46 && op <= 0x66 {
        let ops: const u8[:][10] = ["==","!=","<","<",">",">","<=","<=",">=",">="];
        let fops: const u8[:][6] = ["==","!=","<",">","<=",">="];
        let float = op >= 0x5b;
        let index = if op >= 0x61 { op-0x61 } else if float { op-0x5b } else if op>=0x51 { op-0x51 } else { op-0x46 };
        let cast = if op >= 0x61 { "wt_f64_bits" } else if float { "wt_f32_bits" } else if (index&1)==1 || index<2 { "" }
            else if op>=0x51 { "(int64_t)" } else { "(int32_t)" };
        let compare = if float { fops[index] } else { ops[index] };
        format(out,"    b=s[--sp].u; a=s[sp-1].u; s[sp-1].u=",cast,"(a)",compare,cast,"(b);\n");
        return true;
    }
    if op >= 0x67 && op <= 0x8a {
        let wide = op >= 0x79;
        let w = if wide { "64" } else { "32" };
        let sign = if wide { "(int64_t)" } else { "(int32_t)" };
        let narrow = if wide { "" } else { "(uint32_t)" };
        let kind = if wide { op-0x79 } else { op-0x67 };
        let ops: const u8[:][15] = ["clz","ctz","popcount","+","-","*","/","/","%","%","&","|","^","<<",">>"];
        if kind < 3 {
            format(out,"    a=s[sp-1].u; s[sp-1].u=a ? __builtin_",ops[kind],if wide { "ll" } else { "" },
                "(a) : ",if kind == 2 { "0" } else { w },";\n");
            return true;
        }
        out.append("    b=s[--sp].u; a=s[sp-1].u;\n");
        if kind >= 6 && kind <= 9 { out.append("    if (!b) return 5;\n"); }
        if kind == 6 || kind == 8 {
            format(out,"    if (",sign,"a==INT",w,"_MIN && ",sign,"b==-1) ",
                if kind==6 { "return 6;" } else { "a=0;" },"\n");
            format(out,"    s[sp-1].u=",narrow,"(",sign,"a",ops[kind],sign,"b);\n");
        } else if kind >= 16 {
            let l = if kind==16 { "<<" } else { ">>" };
            let r = if kind==16 { ">>" } else { "<<" };
            format(out,"    s[sp-1].u=",narrow,"((a",l,"(b% ",w,")) | (a",r,"((-b)% ",w,")));\n");
        } else if kind >= 13 {
            format(out,"    s[sp-1].u=",narrow,"(",if kind==14 { sign } else { "" },"a",
                if kind==13 { "<<" } else { ">>" },"(b% ",w,"));\n");
        } else {
            format(out,"    s[sp-1].u=",narrow,"(a",ops[kind],"b);\n");
        }
        return true;
    }
    let arity = c_float_arity(op);
    if arity != 0 {
        if arity == 2 { out.append("    b=s[--sp].u;\n"); }
        c_float(out,op,"s[sp-1].u","b");
        return true;
    }
    if op>=0xb2 && op<=0xbb {
        let casts: const u8[:][5]=["(int32_t)","(uint32_t)","(int64_t)","(uint64_t)","wt_f64_bits"];
        let cast = if op==0xbb { "wt_f32_bits" } else { casts[(op-0xb2)%5] };
        format(out,"    s[sp-1].u=bits",if op>=0xb7 { "64" } else { "32" },"(",cast,"(s[sp-1].u));\n");
        return true;
    }
    if op == 0xa7 { out.append("    s[sp-1].u=(uint32_t)s[sp-1].u;\n"); return true; }
    if op == 0xac { out.append("    s[sp-1].u=(int32_t)s[sp-1].u;\n"); return true; }
    if op>=0xc0 && op<=0xc4 {
        let widths: u8[5]=[8,16,8,16,32];
        format(out,"    s[sp-1].u=",if op<=0xc1 { "(uint32_t)" } else { "" },"(int",widths[op-0xc0],"_t)s[sp-1].u;\n");
        return true;
    }
    return op==0xad || (op>=0xbc && op<=0xbf);
}

fn c_simd_binary(sub: u16) -> bool {
    return sub == 0x0e || (sub >= 0x23 && sub <= 0x4c) || (sub >= 0x4e && sub <= 0x51)
        || (sub >= 0x65 && sub <= 0x66) || (sub >= 0x6e && sub <= 0x73)
        || (sub >= 0x76 && sub <= 0x79) || sub == 0x7b || sub == 0x82
        || (sub >= 0x85 && sub <= 0x86) || (sub >= 0x8e && sub <= 0x93)
        || (sub >= 0x95 && sub <= 0x99) || (sub >= 0x9b && sub <= 0x9f)
        || sub == 0xae || sub == 0xb1 || (sub >= 0xb5 && sub <= 0xba)
        || (sub >= 0xbc && sub <= 0xbf) || sub == 0xce || sub == 0xd1
        || (sub >= 0xd5 && sub <= 0xdf) || (sub >= 0xe4 && sub <= 0xeb)
        || (sub >= 0xf0 && sub <= 0xf7);
}

fn c_simd_op(out: u8[>..]&, ins: wdec::Instruction) -> bool {
    let op = ins.opcode;
    if op >= 0xfa00 && op <= 0xfa13 {
        let sub = op - 0xfa00;
        if sub == 0 {
            out.append("    v=s[--sp]; s[sp-1].v=wt_simd_0e(s[sp-1].v,v.v);\n");
        } else if sub <= 4 {
            let names: const u8[:][4] = ["f8","f9","fc","fd"];
            format(out,"    s[sp-1].v=wt_simd_",names[sub-1],"(s[sp-1].v);\n");
        } else if sub <= 8 {
            let names: const u8[:][4] = ["r05","r06","r07","r08"];
            format(out,"    sp-=2; s[sp-1].v=wt_simd_",names[sub-5],"(s[sp-1].v,s[sp].v,s[sp+1].v);\n");
        } else if sub <= 12 {
            out.append("    sp-=2; s[sp-1].v=wt_simd_52(s[sp-1].v,s[sp].v,s[sp+1].v);\n");
        } else if sub <= 16 {
            let names: const u8[:][4] = ["e8","e9","f4","f5"];
            format(out,"    v=s[--sp]; s[sp-1].v=wt_simd_",names[sub-13],"(s[sp-1].v,v.v);\n");
        } else if sub == 17 {
            out.append("    v=s[--sp]; s[sp-1].v=wt_simd_82(s[sp-1].v,v.v);\n");
        } else if sub == 18 {
            out.append("    v=s[--sp]; s[sp-1].v=wt_simd_r12(s[sp-1].v,v.v);\n");
        } else {
            out.append("    sp-=2; s[sp-1].v=wt_simd_r13(s[sp-1].v,s[sp].v,s[sp+1].v);\n");
        }
        return true;
    }
    if op < 0xfd00 || op > 0xfdff { return false; }
    let sub = op & 0xff;
    if sub == 0x0c {
        format(out,"    s[sp++].v=WT_V128_PAIR(",ins.u64_val,"ULL,",ins.u64_val2,"ULL);\n");
        return true;
    }
    if sub == 0x0d {
        out.append("    v=s[--sp]; s[sp-1].v=wt_from_u8(__builtin_shufflevector(wt_as_u8(s[sp-1].v),wt_as_u8(v.v)");
        for j in 16 {
            let word = if j < 8 { ins.u64_val } else { ins.u64_val2 };
            let lane = (word >> (8 * (j % 8))) & 31;
            format(out,",",lane);
        }
        out.append("));\n");
        return true;
    }
    if sub >= 0x0f && sub <= 0x14 {
        let bits: u8[6] = [8,16,32,64,32,64];
        format(out,"    s[sp-1].v=wt_simd_splat(",bits[sub-0x0f],",s[sp-1].u);\n");
        return true;
    }
    if sub >= 0x15 && sub <= 0x22 {
        let bits: u8[14] = [8,8,8,16,16,16,32,32,64,64,32,32,64,64];
        let b = bits[sub-0x15];
        if sub == 0x17 || sub == 0x1a || sub == 0x1c || sub == 0x1e || sub == 0x20 || sub == 0x22 {
            format(out,"    a=s[--sp].u; s[sp-1].v=wt_simd_replace(s[sp-1].v,",b,",",ins.a,",a);\n");
        } else {
            let width: u32 = (b as u32) / 8;
            format(out,"    a=0; memcpy(&a,s[sp-1].bytes+",ins.a*width,",",width,"); s[sp-1].u=",
                if sub==0x15 { "(uint32_t)(int8_t)" } else if sub==0x18 { "(uint32_t)(int16_t)" } else { "" },"a;\n");
        }
        return true;
    }
    if sub == 0x52 {
        out.append("    sp-=2; s[sp-1].v=wt_simd_52(s[sp-1].v,s[sp].v,s[sp+1].v);\n");
        return true;
    }
    if sub == 0x53 || sub == 0x63 || sub == 0x64 || sub == 0x83 || sub == 0x84
        || sub == 0xa3 || sub == 0xa4 || sub == 0xc3 || sub == 0xc4 {
        out.append("    s[sp-1].u=wt_simd_");
        wtype::append_hex_padded(out, sub as u64, 2);
        out.append("(s[sp-1].v);\n");
        return true;
    }
    if (sub >= 0x6b && sub <= 0x6d) || (sub >= 0x8b && sub <= 0x8d)
        || (sub >= 0xab && sub <= 0xad) || (sub >= 0xcb && sub <= 0xcd) {
        out.append("    a=s[--sp].u; s[sp-1].v=wt_simd_");
        wtype::append_hex_padded(out, sub as u64, 2);
        out.append("(s[sp-1].v,(uint32_t)a);\n");
        return true;
    }
    if wdec::simd_unary(op) {
        out.append("    s[sp-1].v=wt_simd_");
        wtype::append_hex_padded(out, sub as u64, 2);
        out.append("(s[sp-1].v);\n");
        return true;
    }
    if c_simd_binary(sub) {
        out.append("    v=s[--sp]; s[sp-1].v=wt_simd_");
        wtype::append_hex_padded(out, sub as u64, 2);
        out.append("(s[sp-1].v,v.v);\n");
        return true;
    }
    return false;
}

fn c_basic(out: u8[>..]&, ins: wdec::Instruction, wide: bool) -> bool {
    let op=ins.opcode;
    if op==0 { out.append("    return 1;\n"); }
    else if op==1 { return true; }
    else if op==0x1a { out.append("    --sp;\n"); }
    else if op==0x1b || op==0x1c { out.append("    sp-=2; if (!s[sp+1].u) s[sp-1]=s[sp];\n"); }
    else if op==0x20 { format(out,"    s[sp++]=l[",ins.a,"];\n"); }
    else if op==0x21 { format(out,"    l[",ins.a,"]=s[--sp];\n"); }
    else if op==0x22 { format(out,"    l[",ins.a,"]=s[sp-1];\n"); }
    else if op==0x23 { format(out,"    s[sp++]=ctx->globals[",ins.a,"];\n"); }
    else if op==0x24 { format(out,"    ctx->globals[",ins.a,"]=s[--sp];\n"); }
    else if (op>=0x28 && op<=0x3e) || op==0xfd00 || op==0xfd0b || (op>=0xfd54 && op<=0xfd5b) {
        c_memory(out,ins);
    } else if op==0x3f { format(out,"    s[sp++].u=ctx->mem[",ins.a,"].len>>16;\n"); }
    else if op==0x40 { format(out,"    s[sp-1].u=",if wide { "" } else { "(uint32_t)" },"grow(ctx,s[sp-1].u);\n"); }
    else if op==0x41 || op==0x43 { format(out,"    s[sp++].u=",ins.a,"u;\n"); }
    else if op==0x42 || op==0x44 { format(out,"    s[sp++].u=",ins.u64_val,"ULL;\n"); }
    else if op==0xd0 { out.append("    s[sp++].u=0;\n"); }
    else if op==0xd1 { out.append("    s[sp-1].u=!s[sp-1].u;\n"); }
    else if op==0xd2 { format(out,"    s[sp++].u=",ins.a+1,";\n"); }
    else if op==0xfc09 { format(out,"    ctx->sizes[",ins.a,"]=0;\n"); }
    else if op==0xfc08 || op==0xfc0a || op==0xfc0b {
        let dst = if op==0xfc08 { ins.b } else { ins.a };
        format(out,"    n=s[--sp].u; b=s[--sp].u; p=range(ctx->mem[",dst,"],s[--sp].u,0,n); if (!p) return 2;\n");
        if op==0xfc08 {
            format(out,"    if (b>ctx->sizes[",ins.a,"] || n>ctx->sizes[",ins.a,"]-b) return 2;\n",
                "    WT_SPEC_BARRIER(); memcpy(p,segments[",ins.a,"].bytes+b,n);\n");
        } else if op==0xfc0a {
            format(out,"    q=range(ctx->mem[",ins.b,"],b,0,n); if (!q) return 2; memmove(p,q,n);\n");
        } else { out.append("    memset(p,b,n);\n"); }
    } else if (op>=0xfd01 && op<=0xfd0a) || op==0xfd5c || op==0xfd5d {
        c_extended_load(out,ins);
    } else if (op>=0xfd00 && op<=0xfdff) || (op>=0xfa00 && op<=0xfa13) {
        return c_simd_op(out,ins);
    } else { return c_numeric(out,op); }
    return true;
}
