namespace wconf;

import std;
import conformance.sexpr;
import conformance.literals;

// Each one bit in the masks requires an exact match. WAST NaN patterns
// ignore the sign, and arithmetic NaNs also ignore the payload.
struct VectorLiteral {
    lo: u64 = 0,
    hi: u64 = 0,
    mask_lo: u64 = 0,
    mask_hi: u64 = 0,
}

fn vector_literal(doc: const SExprDoc&, shape: i64, patterns: bool) -> VectorLiteral, i64, bool {
    var v = VectorLiteral {};
    if shape < 0 || doc.nodes[shape].kind != SNodeKind.Atom { return v, shape, false; }
    let ty = snode_text(doc, shape);
    var width: i64 = 0;
    if ty == "i8x16" { width = 8; }
    else if ty == "i16x8" { width = 16; }
    else if ty == "i32x4" || ty == "f32x4" { width = 32; }
    else if ty == "i64x2" || ty == "f64x2" { width = 64; }
    else { return v, shape, false; }
    var cur = doc.nodes[shape].next_sibling;
    let full = (~(0 as u64)) >> ((64 - width) as u32);
    for i in (128 / width) {
        if cur < 0 || doc.nodes[cur].kind != SNodeKind.Atom { return v, cur, false; }
        let s = snode_text(doc, cur);
        var bits: u64 = 0;
        var mask = full;
        if patterns && ty[0] == 'f' && (s == "nan:canonical" || s == "nan:arithmetic") {
            bits = if width == 32 { 0x7FC00000 } else { 0x7FF8000000000000 };
            mask = if s == "nan:canonical" { full >> 1 } else { bits };
        } else if ty == "f32x4" {
            let b, ok = parse_wat_f32_bits(s);
            if !ok { return v, cur, false; }
            bits = b;
        } else if ty == "f64x2" {
            let b, ok = parse_wat_f64_bits(s);
            if !ok { return v, cur, false; }
            bits = b;
        } else {
            let n, ok = parse_wat_int(s, width);
            if !ok { return v, cur, false; }
            bits = (n as! u64) & full;
        }
        let shift = ((i * width) % 64) as u32;
        if i * width < 64 {
            v.lo |= bits << shift;
            v.mask_lo |= mask << shift;
        } else {
            v.hi |= bits << shift;
            v.mask_hi |= mask << shift;
        }
        cur = doc.nodes[cur].next_sibling;
    }
    return v, cur, true;
}

// The text format accepts a byte here. The binary validator checks the
// narrower lane range for each operation.
fn write_lane_indices(doc: const SExprDoc&, first: i64, count: i64, out: u8[>..]&) -> i64, bool {
    var cur = first;
    for i in count {
        if cur < 0 || doc.nodes[cur].kind != SNodeKind.Atom { return cur, false; }
        let s = snode_text(doc, cur);
        let lane, ok = parse_wat_int(s, 8);
        if !ok || s[0] == '-' || s[0] == '+' { return cur, false; }
        out.push(lane as u8);
        cur = doc.nodes[cur].next_sibling;
    }
    return cur, true;
}

// WebAssembly 3.0 SIMD subopcodes after the 0xfd prefix, including the
// relaxed instructions numbered 256 through 275.
fn simd_opcode(op: const u8[:]) -> i64 {
    if starts_with(op, "v128.") {
        if op == "v128.load" { return 0; }
        if op == "v128.load8x8_s" { return 1; }
        if op == "v128.load8x8_u" { return 2; }
        if op == "v128.load16x4_s" { return 3; }
        if op == "v128.load16x4_u" { return 4; }
        if op == "v128.load32x2_s" { return 5; }
        if op == "v128.load32x2_u" { return 6; }
        if op == "v128.load8_splat" { return 7; }
        if op == "v128.load16_splat" { return 8; }
        if op == "v128.load32_splat" { return 9; }
        if op == "v128.load64_splat" { return 10; }
        if op == "v128.store" { return 11; }
        if op == "v128.const" { return 12; }
        if op == "v128.not" { return 77; }
        if op == "v128.and" { return 78; }
        if op == "v128.andnot" { return 79; }
        if op == "v128.or" { return 80; }
        if op == "v128.xor" { return 81; }
        if op == "v128.bitselect" { return 82; }
        if op == "v128.any_true" { return 83; }
        if op == "v128.load8_lane" { return 84; }
        if op == "v128.load16_lane" { return 85; }
        if op == "v128.load32_lane" { return 86; }
        if op == "v128.load64_lane" { return 87; }
        if op == "v128.store8_lane" { return 88; }
        if op == "v128.store16_lane" { return 89; }
        if op == "v128.store32_lane" { return 90; }
        if op == "v128.store64_lane" { return 91; }
        if op == "v128.load32_zero" { return 92; }
        if op == "v128.load64_zero" { return 93; }
    }
    if starts_with(op, "i8x16.") {
        if op == "i8x16.shuffle" { return 13; }
        if op == "i8x16.swizzle" { return 14; }
        if op == "i8x16.splat" { return 15; }
        if op == "i8x16.extract_lane_s" { return 21; }
        if op == "i8x16.extract_lane_u" { return 22; }
        if op == "i8x16.replace_lane" { return 23; }
        if op == "i8x16.eq" { return 35; }
        if op == "i8x16.ne" { return 36; }
        if op == "i8x16.lt_s" { return 37; }
        if op == "i8x16.lt_u" { return 38; }
        if op == "i8x16.gt_s" { return 39; }
        if op == "i8x16.gt_u" { return 40; }
        if op == "i8x16.le_s" { return 41; }
        if op == "i8x16.le_u" { return 42; }
        if op == "i8x16.ge_s" { return 43; }
        if op == "i8x16.ge_u" { return 44; }
        if op == "i8x16.abs" { return 96; }
        if op == "i8x16.neg" { return 97; }
        if op == "i8x16.popcnt" { return 98; }
        if op == "i8x16.all_true" { return 99; }
        if op == "i8x16.bitmask" { return 100; }
        if op == "i8x16.narrow_i16x8_s" { return 101; }
        if op == "i8x16.narrow_i16x8_u" { return 102; }
        if op == "i8x16.shl" { return 107; }
        if op == "i8x16.shr_s" { return 108; }
        if op == "i8x16.shr_u" { return 109; }
        if op == "i8x16.add" { return 110; }
        if op == "i8x16.add_sat_s" { return 111; }
        if op == "i8x16.add_sat_u" { return 112; }
        if op == "i8x16.sub" { return 113; }
        if op == "i8x16.sub_sat_s" { return 114; }
        if op == "i8x16.sub_sat_u" { return 115; }
        if op == "i8x16.min_s" { return 118; }
        if op == "i8x16.min_u" { return 119; }
        if op == "i8x16.max_s" { return 120; }
        if op == "i8x16.max_u" { return 121; }
        if op == "i8x16.avgr_u" { return 123; }
        if op == "i8x16.relaxed_swizzle" { return 256; }
        if op == "i8x16.relaxed_laneselect" { return 265; }
    }
    if starts_with(op, "i16x8.") {
        if op == "i16x8.splat" { return 16; }
        if op == "i16x8.extract_lane_s" { return 24; }
        if op == "i16x8.extract_lane_u" { return 25; }
        if op == "i16x8.replace_lane" { return 26; }
        if op == "i16x8.eq" { return 45; }
        if op == "i16x8.ne" { return 46; }
        if op == "i16x8.lt_s" { return 47; }
        if op == "i16x8.lt_u" { return 48; }
        if op == "i16x8.gt_s" { return 49; }
        if op == "i16x8.gt_u" { return 50; }
        if op == "i16x8.le_s" { return 51; }
        if op == "i16x8.le_u" { return 52; }
        if op == "i16x8.ge_s" { return 53; }
        if op == "i16x8.ge_u" { return 54; }
        if op == "i16x8.extadd_pairwise_i8x16_s" { return 124; }
        if op == "i16x8.extadd_pairwise_i8x16_u" { return 125; }
        if op == "i16x8.abs" { return 128; }
        if op == "i16x8.neg" { return 129; }
        if op == "i16x8.q15mulr_sat_s" { return 130; }
        if op == "i16x8.all_true" { return 131; }
        if op == "i16x8.bitmask" { return 132; }
        if op == "i16x8.narrow_i32x4_s" { return 133; }
        if op == "i16x8.narrow_i32x4_u" { return 134; }
        if op == "i16x8.extend_low_i8x16_s" { return 135; }
        if op == "i16x8.extend_high_i8x16_s" { return 136; }
        if op == "i16x8.extend_low_i8x16_u" { return 137; }
        if op == "i16x8.extend_high_i8x16_u" { return 138; }
        if op == "i16x8.shl" { return 139; }
        if op == "i16x8.shr_s" { return 140; }
        if op == "i16x8.shr_u" { return 141; }
        if op == "i16x8.add" { return 142; }
        if op == "i16x8.add_sat_s" { return 143; }
        if op == "i16x8.add_sat_u" { return 144; }
        if op == "i16x8.sub" { return 145; }
        if op == "i16x8.sub_sat_s" { return 146; }
        if op == "i16x8.sub_sat_u" { return 147; }
        if op == "i16x8.mul" { return 149; }
        if op == "i16x8.min_s" { return 150; }
        if op == "i16x8.min_u" { return 151; }
        if op == "i16x8.max_s" { return 152; }
        if op == "i16x8.max_u" { return 153; }
        if op == "i16x8.avgr_u" { return 155; }
        if op == "i16x8.extmul_low_i8x16_s" { return 156; }
        if op == "i16x8.extmul_high_i8x16_s" { return 157; }
        if op == "i16x8.extmul_low_i8x16_u" { return 158; }
        if op == "i16x8.extmul_high_i8x16_u" { return 159; }
        if op == "i16x8.relaxed_laneselect" { return 266; }
        if op == "i16x8.relaxed_q15mulr_s" { return 273; }
        if op == "i16x8.relaxed_dot_i8x16_i7x16_s" { return 274; }
    }
    if starts_with(op, "i32x4.") {
        if op == "i32x4.splat" { return 17; }
        if op == "i32x4.extract_lane" { return 27; }
        if op == "i32x4.replace_lane" { return 28; }
        if op == "i32x4.eq" { return 55; }
        if op == "i32x4.ne" { return 56; }
        if op == "i32x4.lt_s" { return 57; }
        if op == "i32x4.lt_u" { return 58; }
        if op == "i32x4.gt_s" { return 59; }
        if op == "i32x4.gt_u" { return 60; }
        if op == "i32x4.le_s" { return 61; }
        if op == "i32x4.le_u" { return 62; }
        if op == "i32x4.ge_s" { return 63; }
        if op == "i32x4.ge_u" { return 64; }
        if op == "i32x4.extadd_pairwise_i16x8_s" { return 126; }
        if op == "i32x4.extadd_pairwise_i16x8_u" { return 127; }
        if op == "i32x4.abs" { return 160; }
        if op == "i32x4.neg" { return 161; }
        if op == "i32x4.all_true" { return 163; }
        if op == "i32x4.bitmask" { return 164; }
        if op == "i32x4.extend_low_i16x8_s" { return 167; }
        if op == "i32x4.extend_high_i16x8_s" { return 168; }
        if op == "i32x4.extend_low_i16x8_u" { return 169; }
        if op == "i32x4.extend_high_i16x8_u" { return 170; }
        if op == "i32x4.shl" { return 171; }
        if op == "i32x4.shr_s" { return 172; }
        if op == "i32x4.shr_u" { return 173; }
        if op == "i32x4.add" { return 174; }
        if op == "i32x4.sub" { return 177; }
        if op == "i32x4.mul" { return 181; }
        if op == "i32x4.min_s" { return 182; }
        if op == "i32x4.min_u" { return 183; }
        if op == "i32x4.max_s" { return 184; }
        if op == "i32x4.max_u" { return 185; }
        if op == "i32x4.dot_i16x8_s" { return 186; }
        if op == "i32x4.extmul_low_i16x8_s" { return 188; }
        if op == "i32x4.extmul_high_i16x8_s" { return 189; }
        if op == "i32x4.extmul_low_i16x8_u" { return 190; }
        if op == "i32x4.extmul_high_i16x8_u" { return 191; }
        if op == "i32x4.trunc_sat_f32x4_s" { return 248; }
        if op == "i32x4.trunc_sat_f32x4_u" { return 249; }
        if op == "i32x4.trunc_sat_f64x2_s_zero" { return 252; }
        if op == "i32x4.trunc_sat_f64x2_u_zero" { return 253; }
        if op == "i32x4.relaxed_trunc_f32x4_s" { return 257; }
        if op == "i32x4.relaxed_trunc_f32x4_u" { return 258; }
        if op == "i32x4.relaxed_trunc_f64x2_s_zero" { return 259; }
        if op == "i32x4.relaxed_trunc_f64x2_u_zero" { return 260; }
        if op == "i32x4.relaxed_laneselect" { return 267; }
        if op == "i32x4.relaxed_dot_i8x16_i7x16_add_s" { return 275; }
    }
    if starts_with(op, "i64x2.") {
        if op == "i64x2.splat" { return 18; }
        if op == "i64x2.extract_lane" { return 29; }
        if op == "i64x2.replace_lane" { return 30; }
        if op == "i64x2.abs" { return 192; }
        if op == "i64x2.neg" { return 193; }
        if op == "i64x2.all_true" { return 195; }
        if op == "i64x2.bitmask" { return 196; }
        if op == "i64x2.extend_low_i32x4_s" { return 199; }
        if op == "i64x2.extend_high_i32x4_s" { return 200; }
        if op == "i64x2.extend_low_i32x4_u" { return 201; }
        if op == "i64x2.extend_high_i32x4_u" { return 202; }
        if op == "i64x2.shl" { return 203; }
        if op == "i64x2.shr_s" { return 204; }
        if op == "i64x2.shr_u" { return 205; }
        if op == "i64x2.add" { return 206; }
        if op == "i64x2.sub" { return 209; }
        if op == "i64x2.mul" { return 213; }
        if op == "i64x2.eq" { return 214; }
        if op == "i64x2.ne" { return 215; }
        if op == "i64x2.lt_s" { return 216; }
        if op == "i64x2.gt_s" { return 217; }
        if op == "i64x2.le_s" { return 218; }
        if op == "i64x2.ge_s" { return 219; }
        if op == "i64x2.extmul_low_i32x4_s" { return 220; }
        if op == "i64x2.extmul_high_i32x4_s" { return 221; }
        if op == "i64x2.extmul_low_i32x4_u" { return 222; }
        if op == "i64x2.extmul_high_i32x4_u" { return 223; }
        if op == "i64x2.relaxed_laneselect" { return 268; }
    }
    if starts_with(op, "f32x4.") {
        if op == "f32x4.splat" { return 19; }
        if op == "f32x4.extract_lane" { return 31; }
        if op == "f32x4.replace_lane" { return 32; }
        if op == "f32x4.eq" { return 65; }
        if op == "f32x4.ne" { return 66; }
        if op == "f32x4.lt" { return 67; }
        if op == "f32x4.gt" { return 68; }
        if op == "f32x4.le" { return 69; }
        if op == "f32x4.ge" { return 70; }
        if op == "f32x4.demote_f64x2_zero" { return 94; }
        if op == "f32x4.ceil" { return 103; }
        if op == "f32x4.floor" { return 104; }
        if op == "f32x4.trunc" { return 105; }
        if op == "f32x4.nearest" { return 106; }
        if op == "f32x4.abs" { return 224; }
        if op == "f32x4.neg" { return 225; }
        if op == "f32x4.sqrt" { return 227; }
        if op == "f32x4.add" { return 228; }
        if op == "f32x4.sub" { return 229; }
        if op == "f32x4.mul" { return 230; }
        if op == "f32x4.div" { return 231; }
        if op == "f32x4.min" { return 232; }
        if op == "f32x4.max" { return 233; }
        if op == "f32x4.pmin" { return 234; }
        if op == "f32x4.pmax" { return 235; }
        if op == "f32x4.convert_i32x4_s" { return 250; }
        if op == "f32x4.convert_i32x4_u" { return 251; }
        if op == "f32x4.relaxed_madd" { return 261; }
        if op == "f32x4.relaxed_nmadd" { return 262; }
        if op == "f32x4.relaxed_min" { return 269; }
        if op == "f32x4.relaxed_max" { return 270; }
    }
    if starts_with(op, "f64x2.") {
        if op == "f64x2.splat" { return 20; }
        if op == "f64x2.extract_lane" { return 33; }
        if op == "f64x2.replace_lane" { return 34; }
        if op == "f64x2.eq" { return 71; }
        if op == "f64x2.ne" { return 72; }
        if op == "f64x2.lt" { return 73; }
        if op == "f64x2.gt" { return 74; }
        if op == "f64x2.le" { return 75; }
        if op == "f64x2.ge" { return 76; }
        if op == "f64x2.promote_low_f32x4" { return 95; }
        if op == "f64x2.ceil" { return 116; }
        if op == "f64x2.floor" { return 117; }
        if op == "f64x2.trunc" { return 122; }
        if op == "f64x2.nearest" { return 148; }
        if op == "f64x2.abs" { return 236; }
        if op == "f64x2.neg" { return 237; }
        if op == "f64x2.sqrt" { return 239; }
        if op == "f64x2.add" { return 240; }
        if op == "f64x2.sub" { return 241; }
        if op == "f64x2.mul" { return 242; }
        if op == "f64x2.div" { return 243; }
        if op == "f64x2.min" { return 244; }
        if op == "f64x2.max" { return 245; }
        if op == "f64x2.pmin" { return 246; }
        if op == "f64x2.pmax" { return 247; }
        if op == "f64x2.convert_low_i32x4_s" { return 254; }
        if op == "f64x2.convert_low_i32x4_u" { return 255; }
        if op == "f64x2.relaxed_madd" { return 263; }
        if op == "f64x2.relaxed_nmadd" { return 264; }
        if op == "f64x2.relaxed_min" { return 271; }
        if op == "f64x2.relaxed_max" { return 272; }
    }
    return -1;
}
