namespace waot;

import std;
import binary;
import aot.store_dwarf;

// Standalone and library functions have no Store bridge. Record each
// guest body once, leaving the host stubs out of the Wasm line table.
root struct GuestDebug {
    defs: DebugDefinition[>..] = [],
    frames: u8[>..] = [],
    exits: i64[>..] = [],
}

fn guest_x64_frame(d: GuestDebug&, entry: i64, push: i64, epilogue: i64, end: i64, ret: ReturnSites, index: u32, line: i64) {
    if d.frames.len == 0 { dwarf_x64_cie(d.frames); }
    dwarf_frame(d.frames,entry,if ret.end > 0 { ret.end } else { epilogue },push,false,ret);
    d.defs.push(DebugDefinition { entry,entry,entry,push,epilogue,end,index,line });
}

fn guest_arm_cie(d: GuestDebug&) {
    if d.frames.len == 0 {
        // Code alignment 4, data alignment -8, return register X30, CFA = SP.
        binary::write_u64le(d.frames,0);
        d.frames.append([1,'z','R',0,4,0x78,30,1,0x1b,0x0c,31,0]);
        dwarf_record_end(d.frames,0);
    }
}

fn guest_arm_leave(d: GuestDebug&, size: i64, ready: i64, epilogue: i64) {
    // a64_leave restores FP, LR and finally SP. Between FP and LR
    // loads, SP is the only stable frame base.
    dwarf_advance(d.frames,(epilogue-ready)/4+1);
    d.frames.append([0x0d,31,0x08,29,0x41,0x08,30,0x41,0x0e]);
    if size >= 4096 && (size&4095) != 0 {
        dwarf_leb(d.frames,size&4095);
        d.frames.append([0x41,0x0e]);
    }
    d.frames.push(0);
}

fn guest_arm_frame(d: GuestDebug&, entry: i64, alloc: i64, size: i64, epilogue: i64, end: i64, index: u32, line: i64, probed: i64 = 0) {
    guest_arm_cie(d);
    let at = d.frames.len;
    binary::write_u32le(d.frames,0);
    binary::write_u32le(d.frames,(at+4) as u32);
    binary::write_u32le(d.frames,entry as u32);
    binary::write_u32le(d.frames,(end-entry) as u32);
    d.frames.push(0);
    let split = size >= 4096 && (size&4095) != 0;
    var ready = alloc + (if split { 20 } else { 16 });
    if probed != 0 {
        // The large Store frame touches pages in a loop. X1 retains the
        // incoming SP from the stack floor check throughout the loop.
        dwarf_advance(d.frames,(alloc-entry)/4);
        d.frames.append([0x0d,1]);
        dwarf_advance(d.frames,(probed-alloc)/4);
        d.frames.append([0x0d,31]);
        ready = probed+12;
    } else {
        dwarf_advance(d.frames,(alloc-entry)/4+1);
        if split {
            d.frames.push(0x0e);
            dwarf_leb(d.frames,size&~4095);
            dwarf_advance(d.frames,1);
        }
    }
    d.frames.push(0x0e);
    dwarf_leb(d.frames,size);
    d.frames.append([0x41,0x9d]); // X29 at [SP]
    dwarf_leb(d.frames,size/8);
    d.frames.append([0x41,0x9e]); // X30 at [SP+8]
    dwarf_leb(d.frames,size/8-1);
    d.frames.append([0x41,0x0d,29]); // mov fp, sp
    var cursor = ready;
    for i in d.exits.len/2 {
        let start = d.exits[2*i];
        let limit = d.exits[2*i+1];
        dwarf_advance(d.frames,(start-cursor)/4);
        d.frames.push(0x0a); // DW_CFA_remember_state
        guest_arm_leave(d,size,start,start);
        dwarf_advance(d.frames,(limit-start)/4-(if split { 4 } else { 3 }));
        d.frames.push(0x0b); // DW_CFA_restore_state
        cursor = limit;
    }
    d.exits.clear();
    guest_arm_leave(d,size,cursor,epilogue);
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
