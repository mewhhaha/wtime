namespace waot;

import std;
import binary;
import aot.store_dwarf;

// Standalone and library functions have no Store bridge. Record each
// guest body once, leaving the host stubs out of the Wasm line table.
root struct GuestDebug {
    defs: DebugDefinition[>..] = [],
    frames: u8[>..] = [],
}

fn guest_x64_frame(d: GuestDebug&, entry: i64, push: i64, epilogue: i64, end: i64, ret: ReturnSites, index: u32, line: i64) {
    if d.frames.len == 0 { dwarf_x64_cie(d.frames); }
    dwarf_frame(d.frames,entry,if ret.end > 0 { ret.end } else { epilogue },push,false,ret);
    d.defs.push(DebugDefinition { entry,entry,entry,push,epilogue,end,index,line });
}

fn guest_arm_frame(d: GuestDebug&, entry: i64, alloc: i64, size: i64, epilogue: i64, end: i64, index: u32, line: i64) {
    if d.frames.len == 0 {
        // Code alignment 4, data alignment -8, return register X30, CFA = SP.
        binary::write_u64le(d.frames,0);
        d.frames.append([1,'z','R',0,4,0x78,30,1,0x1b,0x0c,31,0]);
        dwarf_record_end(d.frames,0);
    }
    let at = d.frames.len;
    binary::write_u32le(d.frames,0);
    binary::write_u32le(d.frames,(at+4) as u32);
    binary::write_u32le(d.frames,entry as u32);
    binary::write_u32le(d.frames,(end-entry) as u32);
    d.frames.push(0);
    // a64_frame subtracts the high part first, then the low part.
    dwarf_advance(d.frames,(alloc-entry)/4+1);
    let split = size >= 4096 && (size&4095) != 0;
    if split {
        d.frames.push(0x0e);
        dwarf_leb(d.frames,size&~4095);
        dwarf_advance(d.frames,1);
    }
    d.frames.push(0x0e);
    dwarf_leb(d.frames,size);
    d.frames.append([0x41,0x9d]); // X29 at [SP]
    dwarf_leb(d.frames,size/8);
    d.frames.append([0x41,0x9e]); // X30 at [SP+8]
    dwarf_leb(d.frames,size/8-1);
    d.frames.append([0x41,0x0d,29]); // mov fp, sp
    let ready = alloc + (if split { 20 } else { 16 });
    // a64_leave restores FP, LR and finally SP. Between FP and LR
    // loads, SP is the only stable frame base.
    dwarf_advance(d.frames,(epilogue-ready)/4+1);
    d.frames.append([0x0d,31,0x08,29,0x41,0x08,30,0x41,0x0e]);
    if split {
        dwarf_leb(d.frames,size&4095);
        d.frames.append([0x41,0x0e]);
    }
    d.frames.push(0);
    dwarf_record_end(d.frames,at);
    d.defs.push(DebugDefinition { entry,entry,ready,-1,epilogue,end,index,line });
}

fn guest_frames(d: GuestDebug&, ro: u8[>..]&) -> i64 {
    if d.frames.len == 0 { return -1; }
    while (ro.len&7) != 0 { ro.push(0); }
    let start = ro.len;
    ro.append(d.frames);
    binary::write_u32le(ro,0);
    return start;
}
