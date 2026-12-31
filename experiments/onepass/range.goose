// What is known about the size of whole numbers: from how they are made, how
// loops count, and the branches that lead to a place.
import std;
import wasm;
import ir;

const FAR: i64 = 1 << 61; // at and beyond this nothing is known
struct Fact { bb: u32, next: u32, lo: i64, hi: i64 }
var facts: Fact[>..] = [];

fn note(v: i64, bb: i64, lo: i64, hi: i64) {
    if is_const(v) || (lo <= 0 - FAR && hi >= FAR) { return; }
    facts.push(Fact { bb: bb as! u32, next: fact_of[v], lo: lo, hi: hi });
    fact_of[v] = (facts.len - 1) as! u32;
}
// Bounds of a sum. A sum that can pass an end of the type can be anything.
fn sum(al: i64, ah: i64, bl: i64, bh: i64) -> i64, i64 {
    if (ah >= FAR && bh > 0) || (bh >= FAR && ah > 0) || (al <= 0 - FAR && bl < 0) || (bl <= 0 - FAR && al < 0) { return 0 - FAR, FAR; }
    let lo = if al <= 0 - FAR || bl <= 0 - FAR { 0 - FAR } else { min(max(al + bl, 0 - FAR), FAR - 1) };
    let hi = if ah >= FAR || bh >= FAR { FAR } else { max(min(ah + bh, FAR), 1 - FAR) };
    return lo, hi;
}
// The least and the most that a value can be in the block that is being made.
// An i32 counts as the number from 0 to 2^32 - 1 that is in its register.
recursive fn span(v: i64, steps: i64) -> i64, i64 {
    let x .= ins[v];
    if x.op == CONST { if x.imm > 0 - FAR && x.imm < FAR { return x.imm, x.imm; } return 0 - FAR, FAR; }
    var lo: i64 = 0 - FAR; var hi: i64 = FAR;
    if x.bits < 61 { lo = 0; hi = (1 << x.bits) - 1; }
    let wide = x.op >= 0x79;
    if steps > 0 && x.op >= 0x67 && x.op <= 0x88 {
        let k: i64 = x.op as i64 - (if wide { 0x79 } else { 0x67 });
        if k == 3 || k == 4 || k == 5 || (k >= 7 && k <= 10) || (k >= 13 && k <= 15) {
            let al, ah = span(x.a, steps - 1);
            let bl, bh = span(x.b, steps - 1);
            var l: i64 = 0 - FAR; var h: i64 = FAR;
            if k == 3 {
                l, h = sum(al, ah, bl, bh);
                if !wide && l >= (1 << 32) { l -= 1 << 32; h -= 1 << 32; }
            }
            else if k == 4 { l, h = sum(al, ah, 0 - bh, 0 - bl); }
            else if al >= 0 && bl >= 0 {
                if k == 5 && ah < (1 << 30) && bh < (1 << 30) { l = al * bl; h = ah * bh; }
                else if k == 7 && bl > 0 { l = 0; h = ah / bl; }
                else if k == 9 { l = 0; h = max(min(ah, bh - 1), 0); }
                else if k == 10 { l = 0; h = min(ah, bh); }
                else if k == 13 && bl == bh && bh < 32 && ah < (1 << 29) { l = al << bl; h = ah << bl; }
                else if (k == 15 || (k == 14 && wide)) && bl == bh && bh < 64 { l = al >> bl; h = if ah >= FAR { FAR } else { ah >> bl }; }
            }
            if wide || (l >= 0 && h < (1 << 32)) { lo = max(lo, l); hi = min(hi, h); }
        }
    }
    else if x.op == 0xac { lo = -2147483648; hi = 2147483647; }
    else if x.op == 0xa7 && steps > 0 {
        let l, h = span(x.a, steps - 1);
        if l >= 0 && h < (1 << 32) { lo = l; hi = h; }
    }
    else if x.op == SELECT && steps > 0 {
        let al, ah = span(x.a, steps - 1);
        let bl, bh = span(x.b, steps - 1);
        lo = max(lo, min(al, bl)); hi = min(hi, max(ah, bh));
    }
    var f: i64 = fact_of[v];
    for _ in 12 {
        if f == 0 { break; }
        let y .= facts[f];
        if dominates(y.bb) { lo = max(lo, y.lo); hi = min(hi, y.hi); }
        f = y.next;
    }
    return lo, hi;
}
// 1 or 0 if the sizes of the two numbers decide the comparison, else -1.
fn decide(k: i64, wide: bool, a: i64, b: i64) -> i64 {
    let al, ah = span(a, 3);
    if al <= 0 - FAR && ah >= FAR { return -1; }
    let bl, bh = span(b, 3);
    let signed = k >= 3 && (k & 1) == 1;
    if !signed && k > 2 && (al < 0 || bl < 0) { return -1; }
    if signed && !wide && (ah >= (1 << 31) || bh >= (1 << 31)) { return -1; }
    let below = ah < bl; let above = al > bh; let at_most = ah <= bl; let at_least = al >= bh;
    if k == 1 || k == 2 { return if below || above { k - 1 } else { -1 }; }
    if k <= 4 { return if below { 1 } else if at_least { 0 } else { -1 }; }
    if k <= 6 { return if above { 1 } else if at_most { 0 } else { -1 }; }
    if k <= 8 { return if at_most { 1 } else if above { 0 } else { -1 }; }
    return if at_least { 1 } else if below { 0 } else { -1 };
}
// The truth of a comparison holds in this block and those it leads to alone.
recursive fn learn(c: i64, truth: bool) {
    fact_block[c] = cur as! u32; fact_true[c] = if truth { 1 } else { 0 };
    let x .= ins[c];
    if x.op == (if truth { 0x71 } else { 0x72 }) && ins[x.a].bits <= 1 && ins[x.b].bits <= 1 { learn(x.a, truth); learn(x.b, truth); return; }
    if x.op < 0x45 || x.op > 0x5a { return; }
    let wide = x.op >= 0x50;
    var k: i64 = x.op as i64 - (if wide { 0x50 } else { 0x45 });
    if k == 0 { if truth { note(x.a, cur, 0, 0); } else { let l, _ = span(x.a, 2); if l == 0 { note(x.a, cur, 1, FAR); } } return; }
    if !truth { let flip: i64[11] = [0, 2, 1, 9, 10, 7, 8, 5, 6, 3, 4]; k = flip[k]; }
    if k == 2 { return; }
    var a: i64 = x.a; var b: i64 = x.b;
    if k == 5 || k == 6 || k >= 9 { let t = a; a = b; b = t; k -= 2; }
    // Now it is a = b, a < b or a <= b.
    let al, ah = span(a, 3);
    let bl, bh = span(b, 3);
    let above = if al <= 0 - FAR { al } else { min(al + (if k == 3 || k == 4 { 1 } else { 0 }), FAR - 1) };
    let less: i64 = if k == 3 || k == 4 { 1 } else { 0 };
    if k >= 3 && (k & 1) == 1 && !wide && (ah >= (1 << 31) || bh >= (1 << 31)) { return; }
    if k >= 3 && (k & 1) == 0 && wide {
        // Below a number that is not negative as an i64: not negative either.
        if bl < 0 || bh >= FAR { return; }
        note(a, cur, 0, bh - less);
        if al >= 0 { note(b, cur, above, FAR); }
        return;
    }
    if k == 1 { let l = max(al, bl); let h = min(ah, bh); note(a, cur, l, h); note(b, cur, l, h); return; }
    note(a, cur, 0 - FAR, if bh >= FAR { FAR } else { bh - less });
    note(b, cur, above, FAR);
}
