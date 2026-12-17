namespace waot;

import std;
import binary;

// The definition bridge and the internal Wasm body use different frames.
// All offsets are relative to the beginning of the native text, in final
// layout order. A register-only leaf has no frame pointer.
// A cold fragment has no bridge (save = -1). Its body starts with
// the caller-visible frame already established by the hot prologue.
let DWARF_INHERIT_RBP: i64 = -2;

struct DebugDefinition {
    entry: i64,
    save: i64,
    body: i64,
    push: i64,
    epilogue: i64,
    end: i64,
    index: u32,
    line: i64,
}

fn dwarf_patch(out: u8[:], at: i64, v: i64) {
    for k in 4 { out[at+k] = (v>>(8*k)) as! u8; }
}

fn dwarf_leb(out: u8[>..]&, value: i64, signed: bool = false) {
    var v = value;
    let limit: i64 = if signed { 64 } else { 128 };
    while v >= limit {
        out.push(((v&127)|128) as u8);
        v >>= 7;
    }
    out.push(v as u8);
}

fn dwarf_record_end(out: u8[>..]&, at: i64) {
    while (out.len&7) != 0 { out.push(0); }
    dwarf_patch(out,at,out.len-at-4);
}

fn dwarf_advance(out: u8[>..]&, n: i64) {
    if n < 64 { out.push((0x40+n) as u8); }
    else { out.push(4); binary::write_u32le(out,n as u32); }
}

// Standalone guests move the return PC from its stack slot to R11
// while replacing arguments with results. For multiple results RCX
// holds the caller's RBP before the shuffle can overwrite either slot.
struct ReturnSites {
    released: i64 = 0,
    registers: i64 = 0,
    saved: i64 = 0,
    end: i64 = 0,
}

fn dwarf_frame(out: u8[>..]&, first: i64, limit: i64, saved: i64, bridge: bool, ret: ReturnSites = ReturnSites {}) {
    let at = out.len;
    binary::write_u32le(out,0);
    binary::write_u32le(out,(at+4) as u32); // backwards to the CIE
    // Initially relative to text. Adjust the PC after planning the read-only segment.
    binary::write_u32le(out,first as u32);
    binary::write_u32le(out,(limit-first) as u32);
    out.push(0); // empty augmentation
    if bridge {
        // store_save pushes RBX, RBP and R12..R15. The bridge then
        // copies RSP to RBX before pushing any Wasm argument slots.
        let regs: u8[6] = [3,6,12,13,14,15];
        if saved > first { dwarf_advance(out,saved-first); }
        for r,i in regs {
            dwarf_advance(out,if i < 2 { 1 } else { 2 });
            out.append([0x0e,(8*(i+2)) as u8,0x80|r,(i+2) as u8]);
        }
        dwarf_advance(out,3);
        out.append([0x0d,3]);
    } else if saved == DWARF_INHERIT_RBP {
        out.append([0x0c,6,16,0x86,2]); // CFA = RBP + 16, saved RBP at CFA - 16
    } else if saved >= 0 {
        // Each body begins with interrupt and stack checks. The CFA
        // changes after push rbp and again after mov rbp,rsp.
        dwarf_advance(out,saved+1-first);
        out.append([0x0e,16,0x86,2,0x43,0x0d,6]);
    }
    if ret.end > 0 {
        var pc = if saved >= 0 { saved+4 } else { first };
        if ret.released != 0 && ret.released < ret.registers {
            // Scalar return after leave. The return PC is still at [RSP].
            dwarf_advance(out,ret.released-pc);
            out.append([0x0c,7,8,0x08,6]);
            pc = ret.released;
        }
        dwarf_advance(out,ret.registers-pc);
        out.append([0x09,16,11]); // DW_CFA_register RIP, R11
        if ret.released > ret.registers {
            out.append([0x09,6,2]); // DW_CFA_register RBP, RCX
            dwarf_advance(out,ret.released-ret.registers);
            out.append([0x0c,7,0,0x08,6]);
        } else { out.append([0x0e,0]); }
        dwarf_advance(out,ret.saved-(if ret.released > ret.registers { ret.released } else { ret.registers }));
        out.append([0x0e,8,0x90,1]); // PC back at CFA - 8
    }
    dwarf_record_end(out,at);
}

fn dwarf_x64_cie(out: u8[>..]&) {
    // zR CIE, signed PC-relative 32-bit addresses. The return address
    // starts at CFA-8 and the initial CFA is RSP+8.
    binary::write_u64le(out,0);
    out.append([1,'z','R',0,1,0x78,16,1,0x1b,0x0c,7,8,0x90,1]);
    dwarf_record_end(out,0);
}

fn dwarf_frames(defs: const DebugDefinition[:], out: u8[>..]&) {
    dwarf_x64_cie(out);
    for f in defs {
        if f.save >= 0 { dwarf_frame(out,f.entry,f.body,f.save,true); }
        // Wasm result shuffling can repurpose the saved return slot.
        // Leave those sequences and out-of-line helpers uncovered.
        if f.epilogue > f.body { dwarf_frame(out,f.body,f.epilogue,f.push,false); }
    }
    binary::write_u32le(out,0);
}

fn dwarf_relocate(out: u8[:], addr: u64, text: u64) {
    var pos = 4+(binary::u32le(out,0) as i64);
    while pos < out.len-4 {
        let field = pos+8;
        let pc = (text as i64)+binary::u32le(out,field);
        dwarf_patch(out,field,pc-(addr as i64)-field);
        pos += 4+(binary::u32le(out,pos) as i64);
    }
}

fn dwarf_lines(defs: const DebugDefinition[:], text: u64, out: u8[>..]&) {
    // DWARF v4 line program. The line is the byte offset in the Wasm
    // binary. Columns are one-based, discriminators are function indices.
    binary::write_u32le(out,0);
    binary::write_u16le(out,4);
    binary::write_u32le(out,0);
    out.append([1,1,1,251,14,13,0,1,1,1,1,0,0,0,1,0,0,1,0]);
    out.append("module.wasm\x00\x00\x00\x00\x00");
    dwarf_patch(out,6,out.len-10);
    for f in defs {
        out.append([0,9,2]);
        binary::write_u64le(out,text+(f.entry as u64));
        out.push(5);
        dwarf_leb(out,1+(f.index as i64));
        out.append([0,0,4]);
        let at = out.len;
        dwarf_leb(out,f.index as i64);
        out[at-2] = (1+out.len-at) as u8;
        out.push(3);
        dwarf_leb(out,if f.line > 1 { f.line-1 } else { 0 },true);
        let ready = if f.push < 0 { f.body } else { f.push+4 };
        if f.save >= 0 {
            out.append([1,10,2]);
            dwarf_leb(out,ready-f.entry);
        }
        out.append([1,2]);
        dwarf_leb(out,f.end-ready);
        out.append([0,1,1]);
    }
    dwarf_patch(out,0,out.len-4);
}
