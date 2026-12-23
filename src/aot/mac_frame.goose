namespace waot;

import aot.a64_asm;

// Host code calls libSystem with Darwin's calling convention. The
// standalone backend expects every register except X0 to survive a syscall.
// Reserve 16 outgoing bytes, 160 for X1..X17 and LR, 144 for stat, then
// 512 for vector registers. Leave Apple's reserved X18 untouched.
fn mac_frame(a: A64Asm&, enter: bool) {
    if enter { a64_frame(a,832,true); }
    for i in 18 {
        let reg: u32 = if i == 17 { 30 } else { (i as u32)+1 };
        let off = 16+8*(i as u32);
        if enter { a64_str64_uoff(a,reg,31,off); }
        else { a64_ldr64_uoff(a,reg,31,off); }
    }
    for i in 32 {
        let op: u32 = if enter { 0x3d800000 } else { 0x3dc00000 };
        a64_emit(a,op | ((20+(i as u32))<<10) | (31<<5) | (i as u32));
    }
    if !enter { a64_frame(a,832,false); }
}
