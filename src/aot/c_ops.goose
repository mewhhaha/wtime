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
fn c_numeric(out: u8[>..]&, op: u16) -> bool {
    if op == 0x45 || op == 0x50 { out.append("    s[sp-1].u=!s[sp-1].u;\n"); return true; }
    if op >= 0x46 && op <= 0x66 {
        let ops: const u8[:][10] = ["==","!=","<","<",">",">","<=","<=",">=",">="];
        let fops: const u8[:][6] = ["==","!=","<",">","<=",">="];
        let float = op >= 0x5b;
        let index = if op >= 0x61 { op-0x61 } else if float { op-0x5b } else if op>=0x51 { op-0x51 } else { op-0x46 };
        let cast = if op >= 0x61 { "f64" } else if float { "f32" } else if (index&1)==1 || index<2 { "" }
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
    if (op>=0x92 && op<=0x95) || (op>=0xa0 && op<=0xa3) {
        let ops: const u8[:][4] = ["+","-","*","/"];
        let w = if op>=0xa0 { "64" } else { "32" };
        let j = if op>=0xa0 { op-0xa0 } else { op-0x92 };
        format(out,"    b=s[--sp].u; a=s[sp-1].u; s[sp-1].u=bits",w,"(f",w,"(a)",ops[j],"f",w,"(b));\n");
        return true;
    }
    if op>=0xb2 && op<=0xbb {
        let casts: const u8[:][5]=["(int32_t)","(uint32_t)","(int64_t)","(uint64_t)","f64"];
        let cast = if op==0xbb { "f32" } else { casts[(op-0xb2)%5] };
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
    } else if op==0xfd0c {
        format(out,"    s[sp++]=(V){.words={",ins.u64_val,"ULL,",ins.u64_val2,"ULL}};\n");
    } else if op==0xfd64 {
        out.append("    a=0; for (unsigned j=0;j<16;j++) a|=(s[sp-1].bytes[j]>>7)<<j; s[sp-1].u=a;\n");
    } else if op==0xfd15 || op==0xfd16 || op==0xfd18 || op==0xfd19 || op==0xfd1b || op==0xfd1d {
        let width: u32 = if op<=0xfd16 { 1 } else if op<=0xfd19 { 2 } else if op==0xfd1b { 4 } else { 8 };
        format(out,"    a=0; memcpy(&a,s[sp-1].bytes+",ins.a*width,",",width,"); s[sp-1].u=",
            if op==0xfd15 { "(uint32_t)(int8_t)" } else if op==0xfd18 { "(uint32_t)(int16_t)" } else { "" },"a;\n");
    } else { return c_numeric(out,op); }
    return true;
}
