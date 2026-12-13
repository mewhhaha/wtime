namespace waot;

import std;
import binary;
import aot.elf;
import aot.x64_asm;

// ELF headers and a single dynamic symbol precede the Store's read-only
// data. Virtual addresses are file offsets. There are no relocations.
let STORE_RO: u64 = 512;

fn store_segment(out: u8[>..]&, kind: u32, flags: u32, off: u64, size: u64, align: u64) {
    binary::write_u32le(out,kind);
    binary::write_u32le(out,flags);
    for i in 3 { binary::write_u64le(out,off); }
    binary::write_u64le(out,size);
    binary::write_u64le(out,size);
    binary::write_u64le(out,align);
}

fn store_dynamic(out: u8[>..]&, tag: u64, value: u64) {
    binary::write_u64le(out,tag);
    binary::write_u64le(out,value);
}

fn store_object(a: X64Asm&, entry: i64, out: u8[>..]&) -> bool {
    let ro_end = STORE_RO+(a.rodata.len as u64);
    let code = align_up(ro_end,4096);
    let size = a.code.len as u64;
    let rw = align_up(code+size,4096);
    if rw > 0x7fffffff || out.len != 0 { return false; }
    for fx in a.fixups {
        if fx.kind == 1 || fx.kind == 3 || (fx.kind == 0 && a.labels[fx.label] < 0) { return false; }
    }
    x64_patch_fixups_pic(a,code,STORE_RO,0);
    out.append("\x7fELF\x02\x01\x01");
    push_zeros(out,9);
    binary::write_u16le(out,ET_DYN);
    binary::write_u16le(out,EM_X86_64);
    binary::write_u32le(out,1);
    binary::write_u64le(out,0);
    binary::write_u64le(out,64);
    push_zeros(out,12);
    binary::write_u16le(out,64);
    binary::write_u16le(out,56);
    binary::write_u16le(out,5);
    push_zeros(out,6);
    store_segment(out,1,4,0,ro_end,4096);
    store_segment(out,1,5,code,size,4096);
    store_segment(out,1,6,rw,96,4096);
    store_segment(out,2,6,rw,96,8);
    store_segment(out,0x6474e551,6,0,0,16);
    let sym = out.len as u64;
    push_zeros(out,24);
    binary::write_u32le(out,1);
    binary::write_u32le(out,0x10012);
    let pos = a.labels[entry] as u64;
    binary::write_u64le(out,code+pos);
    binary::write_u64le(out,size-pos);
    let hash = out.len as u64;
    let words: u32[5] = [1,2,1,0,0];
    for word in words { binary::write_u32le(out,word); }
    let names = out.len as u64;
    let name = "\x00wt_store_get_desc\x00";
    out.append(name);
    out.resize(STORE_RO as i64,0);
    out.append(a.rodata);
    out.resize(code as i64,0);
    out.append(a.code);
    out.resize(rw as i64,0);
    store_dynamic(out,4,hash);
    store_dynamic(out,5,names);
    store_dynamic(out,6,sym);
    store_dynamic(out,10,name.len as u64);
    store_dynamic(out,11,24);
    store_dynamic(out,0,0);
    return true;
}

fn store_relative_table(a: X64Asm&, labels: const i64[:]) -> i64 {
    let at = a.rodata.len;
    for label in labels { binary::write_i32le(a.rodata,a.labels[label] as i32); }
    return at;
}

fn store_finish_table(a: X64Asm&, at: i64, count: i64) {
    let code = align_up(STORE_RO+(a.rodata.len as u64),4096);
    let delta = (code-STORE_RO) as i64;
    for i in count {
        let p = at+i*4;
        let v = (binary::u32le(a.rodata,p)+delta-at) as u32;
        for j in 4 { a.rodata[p+j] = (v>>(8*j)) as! u8; }
    }
}

fn store_getter(a: X64Asm&, ctx_bytes: u64, has_start: bool, first: i64, end: i64, init: i64,
    meta_len: i64, defs: const i64[:], hosts: const i64[:], exports: const i64[:]) -> i64 {
    while (a.rodata.len&3) != 0 { a.rodata.push(0); }
    let d = store_relative_table(a,defs);
    let h = store_relative_table(a,hosts);
    let e = store_relative_table(a,exports);
    store_finish_table(a,d,defs.len);
    store_finish_table(a,h,hosts.len);
    store_finish_table(a,e,exports.len);
    let entry = x64_new_label(a);
    x64_bind(a,entry);
    x64_mov_ri64(a,RAX,if has_start { 0x800000005 } else { 5 });
    x64_mov_mr(a,true,RDI,0,RAX);
    x64_mov_ri64(a,RAX,ctx_bytes);
    x64_mov_mr(a,true,RDI,8,RAX);
    x64_lea_rip(a,RAX,0,first);
    x64_mov_mr(a,true,RDI,16,RAX);
    x64_lea_rip(a,RAX,0,end);
    x64_mov_mr(a,true,RDI,24,RAX);
    x64_xor_rr(a,false,RAX,RAX);
    x64_mov_mr(a,true,RDI,32,RAX);
    x64_lea_rip(a,RAX,2,0);
    x64_mov_mr(a,true,RDI,40,RAX);
    x64_mov_mr(a,true,RDI,48,RAX);
    x64_mov_ri64(a,RAX,meta_len as u64);
    x64_mov_mr(a,true,RDI,56,RAX);
    x64_lea_rip(a,RAX,0,init);
    x64_mov_mr(a,true,RDI,64,RAX);
    x64_lea_rip(a,RAX,2,d);
    x64_mov_mr(a,true,RDI,72,RAX);
    x64_lea_rip(a,RAX,2,h);
    x64_mov_mr(a,true,RDI,80,RAX);
    x64_lea_rip(a,RAX,2,e);
    x64_mov_mr(a,true,RDI,88,RAX);
    x64_ret(a);
    return entry;
}
