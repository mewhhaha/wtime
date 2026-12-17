import std;
import os;
import binary;
import runtime.digest;
import aot.x64_asm;
import aot.store_outline;
import aot.store_calls;

// Ports of both x64::asm::outline tests from Rust 2fe6f48.
// The digest is correct even for the invalid instruction selections.
fn apply_site(a: waot::X64Asm&, pool: waot::OutlinePool&, start: u32) -> bool {
    var hash: u8[>..] = [];
    wrt::sha256(a.code,hash);
    let sites: waot::NativeOutlineSite[1] = [waot::NativeOutlineSite { start,a.code.len as u32,2 }];
    let f = waot::NativeOutlineFunction { 0,hash,sites };
    let functions: waot::NativeOutlineFunction[1] = [f];
    let plan = waot::NativeOutlinePlan { functions };
    var error: u8[>..] = [];
    if !waot::check_outlines(plan,1,pool,error) { exit(2); }
    a.frame_end = a.code.len;
    return waot::outline_body(a,f,pool,0,0,0,0,0,error);
}

fn frame_operands() {
    var a = waot::X64Asm { outlining: true, .. };
    waot::x64_mov_rm(a,true,waot::RDX,waot::RSP,120);
    waot::x64_mov_mr(a,true,waot::RSP,0,waot::RDX);
    let join = waot::x64_new_label(a);
    waot::x64_bind(a,join);
    a.roots.push(16);
    waot::store_safepoint(a,a.code.len,32,0);
    var pool = waot::OutlinePool {};
    if !apply_site(a,pool,0) || a.code != "\xe8\x00\x00\x00\x00" || a.fixups.len != 1 ||
       a.fixups[0].label != pool.groups[2].label || a.labels[join] != 5 ||
       binary::u32le(a.safepoints,0) != 5 || binary::u32le(a.safepoints,12) != 1 || a.roots[0] != 16 { exit(3); }
    waot::emit_outline_pool(a,pool);
    if a.labels[pool.groups[2].label] != 5 ||
       a.code[5..] != "\x48\x8b\x94\x24\x80\x00\x00\x00\x48\x89\x54\x24\x08\xc3" { exit(4); }
}

fn invalid_site(i: i64) {
    var a = waot::X64Asm { outlining: true, .. };
    if i == 0 {
        waot::x64_mov_ri32(a,waot::RAX,1234);
        a.code.push(0x90);
        waot::x64_mov_rr(a,true,waot::RDX,waot::RAX);
    } else if i == 1 {
        waot::x64_mov_rr(a,true,waot::RDX,waot::RSP);
        waot::x64_mov_ri32(a,waot::RAX,1234);
    } else if i == 2 || i == 6 {
        waot::x64_mov_rm(a,true,waot::RDX,waot::RSP,if i == 2 { -8 } else { 2147483640 });
        waot::x64_mov_ri32(a,waot::RAX,1234);
    } else {
        waot::x64_mov_ri32(a,waot::RAX,1234);
        if i == 4 {
            let label = waot::x64_new_label(a);
            waot::x64_bind(a,label);
        }
        if i == 5 { waot::store_safepoint(a,a.code.len,8,0); }
        waot::x64_mov_ri32(a,waot::RDX,5678);
    }
    var pool = waot::OutlinePool {};
    if apply_site(a,pool,if i == 3 { 1 } else { 0 }) { exit(5); }
}

fn main() {
    frame_operands();
    for i in 7 { invalid_site(i); }
    print("Store outline frame rebasing, labels, root PCs and seven invalid sites passed");
}
