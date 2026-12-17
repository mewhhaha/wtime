namespace waot;

import std;
import binary;
import aot.elf;
import aot.x64_asm;
import aot.store_dwarf;

// ELF headers and a single dynamic symbol precede the Store's read-only
// data. AArch64 keeps the 4 KiB file layout but separates virtual
// segments for hosts with 16 KiB or 64 KiB pages. Each load keeps
// the same offset within the page as its corresponding file range.
let STORE_ARM_GAP: u64 = 65536;
let STORE_RO: u64 = 512;

fn store_segment(out: u8[>..]&, kind: u32, flags: u32, off: u64, size: u64, align: u64, bias: u64 = 0) {
    binary::write_u32le(out,kind);
    binary::write_u32le(out,flags);
    binary::write_u64le(out,off);
    for i in 2 { binary::write_u64le(out,off+bias); }
    binary::write_u64le(out,size);
    binary::write_u64le(out,size);
    binary::write_u64le(out,align);
}

fn store_dynamic(out: u8[>..]&, tag: u64, value: u64) {
    binary::write_u64le(out,tag);
    binary::write_u64le(out,value);
}

// These three adjacent arrays end the read-only payload. Their entries
// are relative to the beginning of each individual array.
struct StoreEntryTables {
    defs: i64,
    hosts: i64,
    exports: i64,
}

fn store_object(a: X64Asm&, entry: i64, tables: StoreEntryTables, out: u8[>..]&, debug: const DebugDefinition[:], text_start: i64&) -> bool {
    var frames: u8[>..] = [];
    let data_end = STORE_RO+(a.rodata.len as u64);
    let frame_addr = align_up(data_end,8);
    if a.debug_info { dwarf_frames(debug,frames); }
    let ro_end = if a.debug_info { frame_addr+(frames.len as u64) } else { data_end };
    let code = align_up(ro_end,4096);
    text_start = code as i64;
    let size = a.code.len as u64;
    let rw = align_up(code+size,4096);
    if rw > 0x7fffffff || out.len != 0 { return false; }
    for fx in a.fixups {
        if fx.kind == 1 || fx.kind == 3 || ((fx.kind == 0 || fx.kind == 5) && a.labels[fx.label] < 0) { return false; }
    }
    // The frame directory can move text by several pages. Resolve the
    // descriptor only after the actual code address is known.
    store_finish_table(a,tables.defs,tables.hosts,code);
    store_finish_table(a,tables.hosts,tables.exports,code);
    store_finish_table(a,tables.exports,a.rodata.len,code);
    x64_patch_fixups_pic(a,code,STORE_RO,0);
    return store_elf_image(EM_X86_64,a.labels[entry] as u64,a.code,a.rodata,code,out,a.debug_info,debug,frames);
}

// Both Store loaders consume a relocation-free ET_DYN with relative
// trampoline tables. Each backend resolves its own instruction fixups.
fn store_elf_image(machine: u16, pos: u64, text: const u8[:], rodata: const u8[:], code: u64,
                    out: u8[>..]&, debug_info: bool, debug: const DebugDefinition[:], frames: u8[>..]&, resident: bool = false) -> bool {
    var lines: u8[>..] = [];
    let data_end = STORE_RO+(rodata.len as u64);
    let frame_addr = align_up(data_end,8);
    let ro_end = if debug_info { frame_addr+(frames.len as u64) } else { data_end };
    let size = text.len as u64;
    let rw = align_up(code+size,if resident { STORE_ARM_GAP } else { 4096 });
    let gap: u64 = if !resident && machine == EM_AARCH64 { STORE_ARM_GAP } else { 0 };
    let alignment: u64 = if gap == 0 { 4096 } else { gap };
    if rw+2*gap > 0x7fffffff || out.len != 0 || pos >= size || code < ro_end { return false; }
    // Keep wt_store_get_desc discoverable both by the dynamic loader
    // and by tools inspecting a serialized image's section directory.
    let name = "\x00wt_store_get_desc\x00";
    let phnum: u16 = 5;
    let sym: u64 = 64+56*(phnum as u64);
    let hash = sym+48;
    let names = hash+20;
    var sections = ElfSections {};
    elf_section(sections,"",0,0,0,0,0,0,0,0);
    elf_section(sections,".text",1,6,code,size,16,0,0,0,gap);
    elf_section(sections,".dynsym",11,2,sym,48,8,3,1,24);
    elf_section(sections,".dynstr",3,2,names,name.len as u64,1,0,0,0);
    elf_section(sections,".hash",5,2,hash,20,4,2,0,4);
    elf_section(sections,".dynamic",6,3,rw,96,8,3,0,16,2*gap);
    elf_section(sections,".rodata",1,2,STORE_RO,data_end-STORE_RO,16,0,0,0);
    if debug_info {
        // Serialized ARM64 images insert an unmapped gap before text.
        // DWARF addresses use the loaded PC, not the file offset.
        dwarf_relocate(frames,frame_addr,code+gap);
        dwarf_lines(debug,code+gap,lines);
        elf_section(sections,".eh_frame",1,2,frame_addr,frames.len as u64,8,0,0,0);
        elf_section(sections,".debug_line",1,0,rw+96,lines.len as u64,1,0,0,0);
    }
    let strings = rw+96+(lines.len as u64);
    let shstr = ".shstrtab";
    let length = (sections.names.len+shstr.len+1) as u64;
    elf_section(sections,shstr,3,0,strings,length,1,0,0,0);
    let shoff = align_up(strings+length,8);
    let shnum = (sections.headers.len/64) as u16;
    out.append("\x7fELF\x02\x01\x01");
    push_zeros(out,9);
    binary::write_u16le(out,ET_DYN);
    binary::write_u16le(out,machine);
    binary::write_u32le(out,1);
    binary::write_u64le(out,0);
    binary::write_u64le(out,64);
    binary::write_u64le(out,shoff);
    push_zeros(out,4);
    binary::write_u16le(out,64);
    binary::write_u16le(out,56);
    binary::write_u16le(out,phnum);
    binary::write_u16le(out,64);
    binary::write_u16le(out,shnum);
    binary::write_u16le(out,shnum-1);
    store_segment(out,1,4,0,ro_end,alignment);
    store_segment(out,1,5,code,size,alignment,gap);
    store_segment(out,1,6,rw,96,alignment,2*gap);
    store_segment(out,2,6,rw,96,8,2*gap);
    store_segment(out,0x6474e551,6,0,0,16);
    push_zeros(out,24);
    binary::write_u32le(out,1);
    binary::write_u32le(out,0x10012);
    binary::write_u64le(out,code+gap+pos);
    binary::write_u64le(out,size-pos);
    let words: u32[5] = [1,2,1,0,0];
    for word in words { binary::write_u32le(out,word); }
    out.append(name);
    out.resize(STORE_RO as i64,0);
    out.append(rodata);
    if debug_info {
        out.resize(frame_addr as i64,0);
        out.append(frames);
    }
    out.resize(code as i64,0);
    out.append(text);
    out.resize(rw as i64,0);
    store_dynamic(out,4,hash);
    store_dynamic(out,5,names);
    store_dynamic(out,6,sym);
    store_dynamic(out,10,name.len as u64);
    store_dynamic(out,11,24);
    store_dynamic(out,0,0);
    out.append(lines);
    out.append(sections.names);
    out.resize(shoff as i64,0);
    out.append(sections.headers);
    return true;
}

fn store_relative_table(a: X64Asm&, labels: const i64[:]) -> i64 {
    let at = a.rodata.len;
    for label in labels { binary::write_i32le(a.rodata,a.labels[label] as i32); }
    return at;
}

fn store_finish_table(a: X64Asm&, at: i64, limit: i64, code: u64) {
    let count = (limit-at)/4;
    let delta = (code-STORE_RO) as i64;
    for i in count {
        let p = at+i*4;
        let v = (binary::u32le(a.rodata,p)+delta-at) as u32;
        for j in 4 { a.rodata[p+j] = (v>>(8*j)) as! u8; }
    }
}

// ABI 5 compact V3. Each return PC indexes a byte stream of word
// deltas. Unusual frame alignments and large root counts use separate
// sorted overflow tables. All live references are in stack slots.
fn store_write_maps(a: X64Asm&) {
    var entries: u8[>..] = [];
    var frames: u8[>..] = [];
    var counts: u8[>..] = [];
    var stream: u8[>..] = [];
    let n = a.safepoints.len/16;
    for i in n {
        let encoded = binary::u32le(a.safepoints,i*16+4);
        let frame = encoded&0x7fffffff;
        let pushed: u16 = if (encoded>>31) != 0 { 0xf800 } else { 0 };
        let start = binary::u32le(a.safepoints,i*16+8);
        let count = binary::u32le(a.safepoints,i*16+12);
        binary::write_u32le(entries,binary::u32le(a.safepoints,i*16));
        binary::write_u32le(entries,stream.len as u32);
        if frame%16 == 8 && frame/16 < 2047 {
            binary::write_u16le(entries,pushed|((frame/16) as u16));
        } else {
            binary::write_u16le(entries,pushed|2047);
            binary::write_u32le(frames,i as u32);
            binary::write_u32le(frames,frame);
        }
        if count < 2047 { binary::write_u16le(entries,count as u16); }
        else {
            binary::write_u16le(entries,2047);
            binary::write_u32le(counts,i as u32);
            binary::write_u32le(counts,count);
        }
        var prev: u32 = 0;
        for off in a.roots[start..start+count] {
            if off >= prev && off-prev < 255*8 { stream.push(((off-prev)/8) as u8); }
            else {
                stream.push(255);
                binary::write_u32le(stream,off);
            }
            prev = off;
        }
    }
    let roots = 28+entries.len+frames.len+counts.len;
    binary::write_u32le(a.rodata,n as u32);
    binary::write_u32le(a.rodata,4);
    binary::write_u32le(a.rodata,28);
    binary::write_u32le(a.rodata,roots as u32);
    binary::write_u32le(a.rodata,(roots+4+stream.len) as u32);
    binary::write_u32le(a.rodata,(frames.len/8) as u32);
    binary::write_u32le(a.rodata,(counts.len/8) as u32);
    a.rodata.append(entries);
    a.rodata.append(frames);
    a.rodata.append(counts);
    binary::write_u32le(a.rodata,stream.len as u32);
    a.rodata.append(stream);
    while (a.rodata.len&3) != 0 { a.rodata.push(0); }
}

fn store_getter(a: X64Asm&, ctx_bytes: u64, flags: u32, first: i64, end: i64, init: i64,
    meta_offset: i64, meta_len: i64, defs: const i64[:], hosts: const i64[:], exports: const i64[:]) -> i64, StoreEntryTables {
    while (a.rodata.len&3) != 0 { a.rodata.push(0); }
    let maps = a.rodata.len;
    if a.safepoints.len > 0 { store_write_maps(a); }
    let d = store_relative_table(a,defs);
    let h = store_relative_table(a,hosts);
    let e = store_relative_table(a,exports);
    let entry = x64_new_label(a);
    x64_bind(a,entry);
    let version: u64 = if (flags&16) != 0 { 0x10000005 } else { 5 };
    x64_mov_ri64(a,RAX,version|((flags as u64)<<32));
    x64_mov_mr(a,true,RDI,0,RAX);
    x64_mov_ri64(a,RAX,ctx_bytes);
    x64_mov_mr(a,true,RDI,8,RAX);
    x64_lea_rip(a,RAX,0,first);
    x64_mov_mr(a,true,RDI,16,RAX);
    x64_lea_rip(a,RAX,0,end);
    x64_mov_mr(a,true,RDI,24,RAX);
    if a.safepoints.len > 0 { x64_lea_rip(a,RAX,2,maps); }
    else { x64_xor_rr(a,false,RAX,RAX); }
    x64_mov_mr(a,true,RDI,32,RAX);
    x64_lea_rip(a,RAX,2,meta_offset);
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
    return entry,StoreEntryTables { d,h,e };
}
