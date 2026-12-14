namespace waot;

import std;
import decode.module;

// Integer values on the generated operand stack are always zero-extended
// from their Wasm width. Floats stay in bit representation between ops.
fn rust_numeric(out: u8[>..]&, op: u16) -> bool {
    if op==0x45 || op==0x50 { out.append("    unary!(|a| (a==0) as V);\n"); return true; }
    if op>=0x46 && op<=0x66 {
        let ops: const u8[:][10]=["==","!=","<","<",">",">","<=","<=",">=",">="];
        let fops: const u8[:][6]=["==","!=","<",">","<=",">="];
        if op>=0x5b {
            let w=if op>=0x61 { "64" } else { "32" };
            let j=if op>=0x61 { op-0x61 } else { op-0x5b };
            format(out,"    binary!(|a,b| (f",w,"::from_bits(a as u",w,") ",fops[j]," f",w,"::from_bits(b as u",w,")) as V);\n");
        } else {
            let j=if op>=0x51 { op-0x51 } else { op-0x46 };
            let cast=if (j&1)==1 || j<2 { "" } else if op>=0x51 { " as i64" } else { " as i32" };
            format(out,"    binary!(|a,b| ((a",cast,") ",ops[j]," (b",cast,")) as V);\n");
        }
        return true;
    }
    if op>=0x67 && op<=0x8a {
        let wide=op>=0x79;
        let w=if wide { "64" } else { "32" };
        let j=if wide { op-0x79 } else { op-0x67 };
        let functions: const u8[:][18]=["leading_zeros","trailing_zeros","count_ones","wrapping_add","wrapping_sub","wrapping_mul",
            "checked_div","checked_div","wrapping_rem","wrapping_rem","","","","wrapping_shl","wrapping_shr","wrapping_shr","rotate_left","rotate_right"];
        if j<3 { format(out,"    unary!(|a| (a as u",w,").",functions[j],"() as V);\n"); }
        else if j>=10 && j<=12 {
            let ops: const u8[:][3]=["&","|","^"];
            format(out,"    binary!(|a,b| a",ops[j-10],"b);\n");
        } else {
            let t=if j==6 || j==8 || j==14 { "i" } else { "u" };
            if j>=6 && j<=9 { out.append("    if s[sp-1]==0 { return Err(5); }\n"); }
            format(out,"    binary!(|a,b| (a as ",t,w,").",functions[j],"(b as ",
                if j>=13 { "u" } else { t },if j>=13 { "32" } else { w },")",
                if j==6 || j==7 { ".ok_or(6u8)?" } else { "" }," as u",w," as V);\n");
        }
        return true;
    }
    if op>=0x8b && op<=0xa6 {
        let w=if op>=0x99 { "64" } else { "32" };
        let j=if op>=0x99 { op-0x99 } else { op-0x8b };
        let unary: const u8[:][7]=["abs()","","ceil()","floor()","trunc()","round_ties_even()","sqrt()"];
        let binary: const u8[:][4]=["+","-","*","/"];
        if j<7 {
            format(out,"    unary!(|a| (",if j==1 { "-" } else { "" },"f",w,"::from_bits(a as u",w,")",
                if j==1 { "" } else { "." },unary[j],").to_bits() as V);\n");
        } else {
            format(out,"    binary!(|a,b| { let x=f",w,"::from_bits(a as u",w,"); let y=f",w,"::from_bits(b as u",w,"); ");
            if j<11 { format(out,"(x",binary[j-7],"y)"); }
            else if j==13 { out.append("x.copysign(y)"); }
            else {
                let sign=if j==11 { "|" } else { "&" };
                let cmp=if j==11 { "<" } else { ">" };
                format(out,"(if x.is_nan() || y.is_nan() { x+y } else if x==y { f",w,"::from_bits(x.to_bits()",sign,
                    "y.to_bits()) } else if x",cmp,"y { x } else { y })");
            }
            out.append(".to_bits() as V });\n");
        }
        return true;
    }
    if op==0xa7 { out.append("    unary!(|a| a as u32 as V);\n"); return true; }
    if op==0xac { out.append("    unary!(|a| a as i32 as u64 as V);\n"); return true; }
    if (op>=0xa8 && op<=0xab) || (op>=0xae && op<=0xb1) || (op>=0xfc00 && op<=0xfc07) {
        let sat=op>=0xfc00;
        let j=if sat { op-0xfc00 } else if op>=0xae { op-0xae+4 } else { op-0xa8 };
        let src=if (j&2)==2 { "64" } else { "32" };
        let dest=if j>=4 { "64" } else { "32" };
        let sign=(j&1)==0;
        format(out,"    unary!(|a| { let x=(f",src,"::from_bits(a as u",src,") as f64).trunc(); ");
        if !sat {
            let high=if sign && j>=4 { "9223372036854775808.0" } else if j>=4 { "18446744073709551616.0" }
                else if sign { "2147483648.0" } else { "4294967296.0" };
            format(out,"if x.is_nan() { return Err(7); } if x< ",if sign { "-" } else { "" },
                if sign { high } else { "0.0" }," || x>=",high," { return Err(6); } ");
        }
        format(out,"x as ",if sign { "i" } else { "u" },dest," as u",dest," as V });\n");
        return true;
    }
    if op>=0xb2 && op<=0xbb {
        let casts: const u8[:][5]=["a as i32","a as u32","a as i64","a as u64","f64::from_bits(a as u64)"];
        let cast=if op==0xbb { "f32::from_bits(a as u32)" } else { casts[(op-0xb2)%5] };
        format(out,"    unary!(|a| (",cast," as ",if op>=0xb7 { "f64" } else { "f32" },").to_bits() as V);\n");
        return true;
    }
    if op>=0xc0 && op<=0xc4 {
        let widths: u8[5]=[8,16,8,16,32];
        format(out,"    unary!(|a| a as i",widths[op-0xc0]," as ",if op<=0xc1 { "u32" } else { "u64" }," as V);\n");
        return true;
    }
    return op==0xad || (op>=0xbc && op<=0xbf);
}

fn rust_memory(out: u8[>..]&, ins: wdec::Instruction) {
    let widths: u8[23]=[4,8,4,8,1,1,2,2,1,1,2,2,4,4,4,8,4,8,1,2,1,2,4];
    let op=ins.opcode;
    let lane=op>=0xfd54 && op<=0xfd5b;
    let store=(op>=0x36 && op<=0x3e) || op==0xfd0b || (lane && op>=0xfd58);
    let extend=op>=0xfd01 && op<=0xfd06;
    let splat=op>=0xfd07 && op<=0xfd0a;
    let width: i64=if lane { 1<<(op&3) } else if op<0xfd00 { widths[op-0x28] as i64 }
        else if extend || op==0xfd5d { 8 } else if splat { 1<<(op-0xfd07) } else if op==0xfd5c { 4 } else { 16 };
    if store || lane { out.append("    sp-=1; value=s[sp];\n"); }
    format(out,"    pos=(s[sp-1] as u64).checked_add(",ins.u64_val,").ok_or(2u8)?;\n");
    let shift=(ins.aux as i64)*width*8;
    if store {
        format(out,"    ctx.store(",ins.b,",pos,",width,",value>>",if lane { shift } else { 0 },")?; sp-=1;\n");
        return;
    }
    format(out,"    s[sp-1]=ctx.load(",ins.b,",pos,",width,")?;\n");
    if lane {
        format(out,"    s[sp-1]=(value & !(((1u128<<",width*8,")-1)<<",shift,")) | (s[sp-1]<<",shift,");\n");
    } else if extend {
        let size: i64=1<<((op-0xfd01)/2);
        format(out,"    unary!(|a| extend_lanes(a,",size,",",if (op&1)==1 { "true" } else { "false" },"));\n");
    } else if splat {
        format(out,"    unary!(|a| splat(a,",width,"));\n");
    } else if op>=0x2c && op<=0x35 && (op&1)==0 {
        format(out,"    unary!(|a| a as i",width*8," as ",if op<=0x2e { "u32" } else { "u64" }," as V);\n");
    }
}

fn rust_basic(out: u8[>..]&, ins: wdec::Instruction, wide: bool) -> bool {
    let op=ins.opcode;
    if op==0 { out.append("    return Err(1);\n"); }
    else if op==1 { return true; }
    else if op==0x1a { out.append("    sp-=1;\n"); }
    else if op==0x1b || op==0x1c { out.append("    sp-=2; if s[sp+1]==0 { s[sp-1]=s[sp]; }\n"); }
    else if op==0x20 { format(out,"    push!(l[",ins.a,"]);\n"); }
    else if op==0x21 { format(out,"    sp-=1; l[",ins.a,"]=s[sp];\n"); }
    else if op==0x22 { format(out,"    l[",ins.a,"]=s[sp-1];\n"); }
    else if op==0x23 { format(out,"    push!(ctx.global(",ins.a,"));\n"); }
    else if op==0x24 { format(out,"    sp-=1; ctx.set_global(",ins.a,",s[sp]);\n"); }
    else if op==0x25 { format(out,"    unary!(|a| ctx.table_get(",ins.a,",a as u64)? as V);\n"); }
    else if op==0x26 { format(out,"    sp-=2; ctx.table_set(",ins.a,",s[sp] as u64,s[sp+1] as u64)?;\n"); }
    else if (op>=0x28 && op<=0x3e) || (op>=0xfd00 && op<=0xfd0b) || (op>=0xfd54 && op<=0xfd5d) {
        rust_memory(out,ins);
    } else if op==0x3f { format(out,"    push!(ctx.size(",ins.a,") as V);\n"); }
    else if op==0x40 { format(out,"    unary!(|a| ctx.grow(a as u64)",if wide { "" } else { " as u32" }," as V);\n"); }
    else if op==0x41 || op==0x43 { format(out,"    push!(",ins.a,");\n"); }
    else if op==0x42 || op==0x44 { format(out,"    push!(",ins.u64_val,");\n"); }
    else if op==0xd0 { out.append("    push!(0);\n"); }
    else if op==0xd1 { out.append("    unary!(|a| (a==0) as V);\n"); }
    else if op==0xd2 { format(out,"    push!(",ins.a+1,");\n"); }
    else if op==0xfc09 { format(out,"    ctx.drop_data(",ins.a,");\n"); }
    else if op==0xfc08 || op==0xfc0a || op==0xfc0b {
        out.append("    sp-=3; ctx.");
        if op==0xfc08 { format(out,"data(",ins.a); }
        else if op==0xfc0a { format(out,"copy(",ins.a,",",ins.b); }
        else { format(out,"fill(",ins.a); }
        format(out,",s[sp] as u64,s[sp+1] as ",if op==0xfc0b { "u8" } else { "u64" },",s[sp+2] as u64)?;\n");
    } else if op==0xfc10 { format(out,"    push!(ctx.table_size(",ins.a,") as V);\n"); }
    else if op==0xfd0c { format(out,"    push!(",ins.u64_val,"u128 | (",ins.u64_val2,"u128<<64));\n"); }
    else if op==0xfd64 { out.append("    unary!(|a| bitmask(a));\n"); }
    else if op==0xfd15 || op==0xfd16 || op==0xfd18 || op==0xfd19 || op==0xfd1b || op==0xfd1d {
        let bits: u32=if op<=0xfd16 { 8 } else if op<=0xfd19 { 16 } else if op==0xfd1b { 32 } else { 64 };
        format(out,"    unary!(|a| (a>>",ins.a*bits,") as ",if op==0xfd15 || op==0xfd18 { "i" } else { "u" },bits,
            if op==0xfd15 || op==0xfd18 { " as u32" } else { "" }," as V);\n");
    } else { return rust_numeric(out,op); }
    return true;
}
