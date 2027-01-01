namespace waot;

import types.types;
import decode.module;
import aot.store_layout;

// Each tagged instance has a demand-paged arena. Its first word tracks
// used bytes. A nonzero exception reference is the record offset from the
// arena base, including the header. A record starts with its tag and size.
// No guest code runs between a throw and its catch, so a throw writes its
// record behind the used bytes without adding it to them. Only a catch that
// gives the guest a reference does that. Mutable globals and tables can keep
// these records across calls, so they stay, and a worker can copy the used
// prefix without relocating any references.
let NATIVE_EXN_BYTES: u32 = 4194304;
let NATIVE_EXN_CAPTURED_BYTES: u32 = 268435456;
let NATIVE_EXN_HEADER: u32 = 16;

fn native_exn_bytes(m: const wdec::Module&) -> u32 {
    for c in m.catches { if (c.kind&1) != 0 { return NATIVE_EXN_CAPTURED_BYTES; } }
    return NATIVE_EXN_BYTES;
}

fn native_exn_header(tag: u32, size: i32) -> u64 { return (tag as u64)|((size as u64)<<32); }

fn native_exn_words(m: const wdec::Module&, index: u32, words: i32[>..]&) -> i32 {
    let tag,_ = wdec::mod_tag_type(m,index);
    let ty = m.subtypes[tag.function];
    var offsets: i32[>..] = [];
    let size = store_payload(m,ty,offsets);
    for off,i in offsets {
        words.push(off);
        if m.val_types[ty.start1+i].kind == wtype::ValKind.V128 { words.push(off+8); }
    }
    return size;
}

// The ARM operand stack ends at the first global. Drop flags follow
// globals, then the aligned exception arena (only for tagged modules).
// The second bank holds the upper halves of vectors at matching
// indices. Both banks fit the unsigned scaled load/store displacement.
fn native_drop_offset(m: const wdec::Module&) -> u64 {
    let end = (m.globals.len as u64)*16;
    return if end > 32768 { end } else { 32768 };
}

fn native_globals_bytes(m: const wdec::Module&) -> u64 {
    return (native_drop_offset(m)+(m.data.len as u64)+(m.elements.len as u64)+15)&0xfffffffffffffff0;
}

fn native_state_bytes(m: const wdec::Module&) -> u64 {
    let bytes = native_globals_bytes(m);
    if m.tags.len == 0 { return bytes; }
    return bytes+NATIVE_EXN_HEADER+native_exn_bytes(m);
}
