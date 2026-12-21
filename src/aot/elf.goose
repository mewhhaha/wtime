namespace waot;

import std;
import binary;
import aot.elf_tls;
import aot.store_dwarf;

let EM_X86_64: u16 = 62;
let EM_AARCH64: u16 = 183;
let ET_EXEC: u16 = 2;
let ET_DYN: u16 = 3;

let ELF_BASE_VADDR: u64 = 0x400000;
let ELF_CODE_OFFSET: u64 = 0x1000;
let ELF_CODE_VADDR: u64 = 0x401000;

// Linux AArch64 kernels use 4, 16 or 64 KiB pages. Add one whole
// 64 KiB page between adjacent virtual segments, leaving file offsets
// compact and congruent on every kernel. x64 uses the file offsets.
let ELF_ARM_GAP: u64 = 65536;

fn align_up(v: u64, align: u64) -> u64 {
    (v + align - 1) & ~(align - 1)
}

fn push_zeros(out: u8[>..]&, count: i64) {
    for _ in 0..count { out.push(0); }
}

// A compact executable can share the header's read-only page with
// constants. Keep executable and writable data in separate mappings.
let ELF_PACKED_RO: u64 = 176; // ELF header and two program headers
let ELF_TINY_CODE: u64 = 128; // ELF header (64B) + single PT_LOAD (56B) + 8B pad

fn static_is_tiny(machine: u16, code_len: u64, ro_len: u64, frame: i64, state_bytes: u64, tls: bool, flat_tool: bool) -> bool {
    if machine != EM_X86_64 || tls || state_bytes != 0 || frame >= 0 || flat_tool { return false; }
    return align_up(ELF_TINY_CODE + code_len, 16) + ro_len <= 4096;
}

fn static_ro_offset(code: u64, ro: u64, small: bool) -> u64 {
    if small && ro > 0 && ro <= ELF_CODE_OFFSET-ELF_PACKED_RO { return ELF_PACKED_RO; }
    return align_up(ELF_CODE_OFFSET+code,0x1000);
}

// Emit a statically linked Linux ELF64 executable (ET_EXEC) with:
//   - Segment 0 (PT_LOAD, PF_R): ELF header + phdrs at [0..0x1000]
//   - Segment 1 (PT_LOAD, PF_R|PF_X): code at [0x1000..], vaddr = 0x401000 + gap
//   - Segment 2 (PT_LOAD, PF_R): rodata page-aligned after code
fn emit_static_elf64(
    machine: u16,
    code: const u8[:],
    rodata: const u8[:],
    entry_code_off: u64,
    out: u8[>..]&,
    defs: const DebugDefinition[:],
    frame: i64,
    small: bool,
    state_bytes: u64 = 0,
    tls: bool = false,
    flat_tool: bool = false,
) -> u64 {
    let code_len: u64 = code.len as u64;
    let ro_len: u64 = rodata.len as u64;
    if static_is_tiny(machine, code_len, ro_len, frame, state_bytes, tls, flat_tool) {
        let ro_off = align_up(ELF_TINY_CODE + code_len, 16);
        let ro_vaddr = ELF_BASE_VADDR + ro_off;
        let total_len = ro_off + ro_len;
        out.push(0x7F); out.push('E'); out.push('L'); out.push('F');
        out.push(2); out.push(1); out.push(1); out.push(0);
        push_zeros(out, 8);
        binary::write_u16le(out, ET_EXEC);
        binary::write_u16le(out, machine);
        binary::write_u32le(out, 1);
        binary::write_u64le(out, ELF_BASE_VADDR + ELF_TINY_CODE + entry_code_off);
        binary::write_u64le(out, 64);
        binary::write_u64le(out, 0);
        binary::write_u32le(out, 0);
        binary::write_u16le(out, 64);
        binary::write_u16le(out, 56);
        binary::write_u16le(out, 1);
        binary::write_u16le(out, 0);
        binary::write_u16le(out, 0);
        binary::write_u16le(out, 0);
        // Single RX PT_LOAD covering ehdr + phdr + code + rodata within one 4 KiB page.
        binary::write_u32le(out, 1);
        binary::write_u32le(out, 5);
        binary::write_u64le(out, 0);
        binary::write_u64le(out, ELF_BASE_VADDR);
        binary::write_u64le(out, ELF_BASE_VADDR);
        binary::write_u64le(out, total_len);
        binary::write_u64le(out, total_len);
        binary::write_u64le(out, 4096);
        push_zeros(out, (ELF_TINY_CODE as i64) - out.len);
        out.append(code);
        if ro_len > 0 {
            push_zeros(out, (ro_off as i64) - out.len);
            out.append(rodata);
        }
        return ro_vaddr;
    }
    let ro_off = static_ro_offset(code_len,ro_len,small);
    let packed = ro_off == ELF_PACKED_RO;
    // A Mach-O tool consumes the code and constants as one flat section.
    let gap: u64 = if machine == EM_AARCH64 && !flat_tool { ELF_ARM_GAP } else { 0 };
    let segment_align: u64 = if gap == 0 { 4096 } else { gap };
    let text_base = ELF_BASE_VADDR+gap;
    let ro_base = if packed { ELF_BASE_VADDR } else { ELF_BASE_VADDR+2*gap };
    let ro_vaddr = ro_base+ro_off;
    var phnum: u16 = if ro_len > 0 && !packed { 3 } else { 2 };
    if state_bytes != 0 { phnum += 1; }
    // TLS hosts use a separate page for the binding table and dynamic
    // loader metadata. The previous page can contain signal state.
    if tls { phnum += 6; }
    let interp = if machine == EM_AARCH64 { "/lib/ld-linux-aarch64.so.1\x00" } else { "/lib64/ld-linux-x86-64.so.2\x00" };
    let interp_off = 64+(phnum as u64)*56;
    let tls_off = align_up(ro_off+ro_len,4096)+align_up(state_bytes,4096);
    var binding: u8[>..] = [];

    // ELF64 Header (64 bytes)
    out.push(0x7F); out.push('E'); out.push('L'); out.push('F');
    out.push(2); // ELFCLASS64
    out.push(1); // ELFDATA2LSB
    out.push(1); // EV_CURRENT
    out.push(0); // ELFOSABI_NONE
    push_zeros(out, 8);
    binary::write_u16le(out, ET_EXEC);
    binary::write_u16le(out, machine);
    binary::write_u32le(out, 1); // e_version
    binary::write_u64le(out, ELF_CODE_VADDR + gap + entry_code_off); // e_entry
    binary::write_u64le(out, 64); // e_phoff
    binary::write_u64le(out, 0);  // e_shoff
    binary::write_u32le(out, 0);  // e_flags
    binary::write_u16le(out, 64); // e_ehsize
    binary::write_u16le(out, 56); // e_phentsize
    binary::write_u16le(out, phnum);
    binary::write_u16le(out, 0);  // e_shentsize
    binary::write_u16le(out, 0);  // e_shnum
    binary::write_u16le(out, 0);  // e_shstrndx

    if tls {
        tls_phdr(out,6,4,64,(phnum as u64)*56,8); // PT_PHDR
        tls_phdr(out,3,4,interp_off,interp.len as u64,1); // PT_INTERP
    }
    // PHDR 0: ELF header + phdrs (PF_R = 4)
    binary::write_u32le(out, 1); // PT_LOAD
    binary::write_u32le(out, 4); // PF_R
    binary::write_u64le(out, 0);
    binary::write_u64le(out, ELF_BASE_VADDR);
    binary::write_u64le(out, ELF_BASE_VADDR);
    let header_len = if packed { ro_off+ro_len } else if tls { interp_off+(interp.len as u64) } else { interp_off };
    binary::write_u64le(out,header_len);
    binary::write_u64le(out,header_len);
    binary::write_u64le(out, segment_align);

    // PHDR 1: .text (PF_R | PF_X = 5)
    binary::write_u32le(out, 1); // PT_LOAD
    binary::write_u32le(out, 5); // PF_R | PF_X
    binary::write_u64le(out, ELF_CODE_OFFSET);
    binary::write_u64le(out, ELF_CODE_VADDR+gap);
    binary::write_u64le(out, ELF_CODE_VADDR+gap);
    binary::write_u64le(out, code_len);
    binary::write_u64le(out, code_len);
    binary::write_u64le(out, segment_align);

    // PHDR 2: .rodata (PF_R = 4) if non-empty
    if packed { out.append(rodata); }
    else if ro_len > 0 {
        binary::write_u32le(out, 1); // PT_LOAD
        binary::write_u32le(out, 4); // PF_R
        binary::write_u64le(out, ro_off);
        binary::write_u64le(out, ro_vaddr);
        binary::write_u64le(out, ro_vaddr);
        binary::write_u64le(out, ro_len);
        binary::write_u64le(out, ro_len);
        binary::write_u64le(out, segment_align);
    }

    // A trusted host may need zero-initialized process state outside
    // the individual worker memories. No file bytes back this mapping.
    if state_bytes != 0 {
        let address = align_up(ro_vaddr+ro_len,0x1000);
        binary::write_u32le(out,1); // PT_LOAD
        binary::write_u32le(out,6); // PF_R | PF_W
        binary::write_u64le(out,0);
        binary::write_u64le(out,address);
        binary::write_u64le(out,address);
        binary::write_u64le(out,0);
        binary::write_u64le(out,state_bytes);
        binary::write_u64le(out,0x1000);
    }

    if tls {
        let shift = 3*gap;
        let dyn = tls_dynamic(binding,ELF_BASE_VADDR+tls_off+shift,machine == EM_AARCH64);
        let size = (binding.len as u64)-dyn;
        let page_end = align_up(binding.len as u64,4096);
        binding.resize(page_end as i64,0);
        // The entire last page is read-only once bindings are resolved.
        let memory = align_up(tls_off+page_end,segment_align)-tls_off;
        tls_phdr(out,1,6,tls_off,page_end,segment_align,shift,memory);
        tls_phdr(out,2,6,tls_off+dyn,size,8,shift); // PT_DYNAMIC
        tls_phdr(out,0x6474e552,4,tls_off,page_end,1,shift,memory); // GNU_RELRO
        tls_phdr(out,0x6474e551,6,0,0,16); // GNU_STACK
        out.append(interp);
    }
    // Pad to ELF_CODE_OFFSET
    let pad1 = (ELF_CODE_OFFSET as i64) - out.len;
    push_zeros(out, pad1);
    out.append(code);

    if !packed && ro_len > 0 {
        let pad2 = (ro_off as i64) - out.len;
        push_zeros(out, pad2);
        out.append(rodata);
    }
    if tls {
        out.resize(tls_off as i64,0);
        out.append(binding);
    }
    if frame >= 0 {
        var sections = ElfSections {};
        elf_section(sections,"",0,0,0,0,0,0,0,0);
        elf_section(sections,".text",1,6,ELF_CODE_OFFSET,code_len,16,0,0,0,text_base);
        elf_debug(sections,machine,text_base,ro_base,ELF_CODE_OFFSET,ro_off,ro_len,frame,defs,out);
        elf_finish(sections,out);
    }
    return ro_vaddr;
}

struct ElfSym {
    name_start: i64 = 0,
    name_len: i64 = 0,
    code_off: u64 = 0,
    size: u64 = 0,
}

// Emit a Linux ELF64 shared library (ET_DYN) exporting dynamic symbols for wtime-aot cdylib ABI 8
fn cdylib_layout(code_len: u64, ro_len: u64, sym_names_len: i64, syms_len: i64, nodelete: bool = false, compact: bool = false) -> u64, u64, u64 {
    let phnum: u64 = if !compact && ro_len > 0 { 6 } else { 5 };
    let hdr_end: u64 = align_up(64 + phnum * 56, 8);
    let dynsym_len: u64 = ((syms_len + 1) as u64) * 24;
    let hash_len: u64 = ((3 + syms_len + 1) as u64) * 4;
    let dynstr_len: u64 = (1 + sym_names_len + syms_len) as u64;
    let dynamic_len: u64 = if nodelete { 112 } else { 96 };
    let dynsym_off: u64 = hdr_end;
    let hash_off: u64 = align_up(dynsym_off + dynsym_len, 8);
    let dynstr_off: u64 = align_up(hash_off + hash_len, 8);
    if compact {
        // Read-only tables and constants, RX text, then the writable
        // dynamic array followed by zero-initialized state in the same load.
        let ro = align_up(dynstr_off + dynstr_len, 16);
        let text = align_up(ro + ro_len, 4096);
        return text, ro, align_up(text + code_len, 4096) + dynamic_len;
    }
    let dynamic_off: u64 = align_up(dynstr_off + dynstr_len, 8);
    let meta_end: u64 = dynamic_off + dynamic_len;
    let actual_code_off: u64 = align_up(if meta_end > 0x1000 { meta_end } else { 0x1000 }, 0x1000);
    let actual_ro_off: u64 = align_up(actual_code_off + code_len, 0x1000);
    let actual_bss_off: u64 = if ro_len > 0 { align_up(actual_ro_off + ro_len, 0x1000) } else { actual_ro_off };
    return actual_code_off, actual_ro_off, actual_bss_off;
}

// The dynamic loader uses PT_DYNAMIC, but link editors look up exports
// through the section table. Keep the table outside all load segments.
root struct ElfSections {
    names: u8[>..] = [],
    headers: u8[>..] = [],
}

fn elf_section(t: ElfSections&, name: const u8[:], kind: u32, flags: u64,
               off: u64, size: u64, align: u64, link: u32, info: u32, entry: u64, base: u64 = 0) {
    binary::write_u32le(t.headers,t.names.len as u32);
    t.names.append(name);
    t.names.push(0);
    binary::write_u32le(t.headers,kind);
    binary::write_u64le(t.headers,flags);
    binary::write_u64le(t.headers,if (flags & 2) != 0 { base+off } else { 0 });
    binary::write_u64le(t.headers,off);
    binary::write_u64le(t.headers,size);
    binary::write_u32le(t.headers,link);
    binary::write_u32le(t.headers,info);
    binary::write_u64le(t.headers,align);
    binary::write_u64le(t.headers,entry);
}

fn elf_debug(t: ElfSections&, machine: u16, text_base: u64, ro_base: u64, text: u64, ro: u64, size: u64,
             frame: i64, defs: const DebugDefinition[:], out: u8[>..]&) {
    let data = if frame < 0 { size } else { frame as u64 };
    if data > 0 { elf_section(t,".rodata",1,2,ro,data,16,0,0,0,ro_base); }
    if frame < 0 { return; }
    let kind: u32 = if machine == EM_X86_64 { 0x70000001 } else { 1 };
    elf_section(t,".eh_frame",kind,2,ro+data,size-data,8,0,0,0,ro_base);
    dwarf_relocate(out[((ro+data) as i64)..((ro+size) as i64)],ro_base+ro+data,text_base+text);
    var lines: u8[>..] = [];
    dwarf_lines(defs,text_base+text,lines);
    elf_section(t,".debug_line",1,0,out.len as u64,lines.len as u64,1,0,0,0);
    out.append(lines);
}

fn elf_finish(t: ElfSections&, out: u8[>..]&) {
    let strtab = ".shstrtab";
    let size = (t.names.len+strtab.len+1) as u64;
    elf_section(t,strtab,3,0,out.len as u64,size,1,0,0,0);
    out.append(t.names);
    while (out.len&7) != 0 { out.push(0); }
    let count = t.headers.len/64;
    for k in 8 { out[40+k] = (out.len>>(8*k)) as! u8; }
    out[58] = 64;
    out[60] = count as u8;
    out[62] = (count-1) as u8;
    out.append(t.headers);
}

fn emit_cdylib_elf64(
    machine: u16,
    code: const u8[:],
    rodata: const u8[:],
    sym_names: const u8[:],
    syms: const ElfSym[:],
    out: u8[>..]&,
    nodelete: bool = false,
    defs: const DebugDefinition[:] = [],
    frame: i64 = -1,
    small: bool = false,
    compact: bool = false,
) {
    // The embedding and ARM64 layout keeps text before constants.
    // 0x0000: ELF64 header (64) + PHDRs -> .dynsym, .dynstr, .hash, .dynamic (PF_R | PF_W)
    // code_off: .text (PF_R | PF_X)
    // ro_off:   .rodata (PF_R, if non-empty)
    // bss_off:  .data/.bss (PF_R | PF_W, 4 KiB file-backed zero page + 12 KiB BSS = 16 KiB)
    let code_len: u64 = code.len as u64;
    let ro_len: u64 = rodata.len as u64;
    let actual_code_off, actual_ro_off, actual_bss_off = cdylib_layout(code_len, ro_len, sym_names.len, syms.len,nodelete,compact);

    let gap: u64 = if machine == EM_AARCH64 { ELF_ARM_GAP } else { 0 };
    let segment_align: u64 = if gap == 0 { 4096 } else { gap };

    // Build .dynstr
    var dynstr: u8[>..] = [];
    dynstr.push(0); // empty string at index 0
    var sym_str_offs: u32[>..] = [];
    for s in syms {
        sym_str_offs.push(dynstr.len as u32);
        dynstr.append(sym_names[s.name_start..s.name_start + s.name_len]);
        dynstr.push(0);
    }

    // Build .dynsym (24 bytes per Elf64_Sym; entry 0 is STN_UNDEF)
    let nsyms: u32 = (syms.len as u32) + 1;
    var dynsym: u8[>..] = [];
    push_zeros(dynsym, 24);
    for i in syms.len {
        let s = syms[i];
        binary::write_u32le(dynsym, sym_str_offs[i]);
        dynsym.push(0x12); // STB_GLOBAL | STT_FUNC
        dynsym.push(0);    // STV_DEFAULT
        binary::write_u16le(dynsym, 1); // shndx = 1 (.text)
        binary::write_u64le(dynsym, actual_code_off + gap + s.code_off);
        binary::write_u64le(dynsym, if s.size > 0 { s.size } else { 4 });
    }

    // Build SysV .hash (1 bucket, nsyms chains)
    var hash_sec: u8[>..] = [];
    binary::write_u32le(hash_sec, 1);     // nbucket
    binary::write_u32le(hash_sec, nsyms); // nchain
    binary::write_u32le(hash_sec, if syms.len > 0 { 1 } else { 0 }); // bucket[0]
    binary::write_u32le(hash_sec, 0); // chain[0]
    for i in syms.len {
        let next_idx: u32 = if i + 1 < syms.len { (i + 2) as u32 } else { 0 };
        binary::write_u32le(hash_sec, next_idx);
    }

    let phnum: u16 = if !compact && ro_len > 0 { 6 } else { 5 };
    let hdr_end: u64 = align_up(64 + (phnum as u64) * 56, 8);
    let dynsym_off: u64 = hdr_end;
    let hash_off: u64 = align_up(dynsym_off + (dynsym.len as u64), 8);
    let dynstr_off: u64 = align_up(hash_off + (hash_sec.len as u64), 8);
    let dynamic_off = if compact { align_up(actual_code_off + code_len,4096) }
                      else { align_up(dynstr_off + (dynstr.len as u64), 8) };

    // Build .dynamic with an optional DT_FLAGS_1 for guarded libraries.
    var dynamic: u8[>..] = [];
    binary::write_u64le(dynamic, 4); binary::write_u64le(dynamic, hash_off);   // DT_HASH
    binary::write_u64le(dynamic, 5); binary::write_u64le(dynamic, dynstr_off); // DT_STRTAB
    binary::write_u64le(dynamic, 6); binary::write_u64le(dynamic, dynsym_off); // DT_SYMTAB
    binary::write_u64le(dynamic, 10); binary::write_u64le(dynamic, dynstr.len as u64); // DT_STRSZ
    binary::write_u64le(dynamic, 11); binary::write_u64le(dynamic, 24); // DT_SYMENT
    if nodelete {
        binary::write_u64le(dynamic,0x6ffffffb);
        binary::write_u64le(dynamic,8); // DF_1_NODELETE
    }
    binary::write_u64le(dynamic, 0); binary::write_u64le(dynamic, 0);   // DT_NULL
    let meta_end = if compact { actual_ro_off + ro_len } else { dynamic_off + (dynamic.len as u64) };

    // Exported symbols refer to .text (1). Both .dynsym and .dynamic
    // link to .dynstr (3), and .hash indexes .dynsym (2).
    var sections = ElfSections {};
    elf_section(sections,"",0,0,0,0,0,0,0,0);
    elf_section(sections,".text",1,6,actual_code_off,code_len,16,0,0,0,gap);
    elf_section(sections,".dynsym",11,2,dynsym_off,dynsym.len as u64,8,3,1,24);
    elf_section(sections,".dynstr",3,2,dynstr_off,dynstr.len as u64,1,0,0,0);
    elf_section(sections,".hash",5,2,hash_off,hash_sec.len as u64,4,2,0,4);
    elf_section(sections,".dynamic",6,3,dynamic_off,dynamic.len as u64,8,3,0,16);
    let initialized: u64 = if small { 0 } else { 0x1000 };

    // ELF64 header
    out.push(0x7F); out.push('E'); out.push('L'); out.push('F');
    out.push(2); out.push(1); out.push(1); out.push(0);
    push_zeros(out, 8);
    binary::write_u16le(out, ET_DYN);
    binary::write_u16le(out, machine);
    binary::write_u32le(out, 1);
    binary::write_u64le(out, 0);  // e_entry
    binary::write_u64le(out, 64); // e_phoff
    binary::write_u64le(out, 0);
    binary::write_u32le(out, 0);
    binary::write_u16le(out, 64);
    binary::write_u16le(out, 56);
    binary::write_u16le(out, phnum);
    binary::write_u16le(out, 64);
    binary::write_u16le(out, 0);
    binary::write_u16le(out, 0);

    // Only the segment containing .dynamic needs loader write access.
    binary::write_u32le(out, 1); binary::write_u32le(out, if compact { 4 } else { 6 });
    binary::write_u64le(out, 0); binary::write_u64le(out, 0); binary::write_u64le(out, 0);
    binary::write_u64le(out, meta_end); binary::write_u64le(out, meta_end);
    binary::write_u64le(out, segment_align);

    // PHDR 1: .text (PF_R | PF_X)
    binary::write_u32le(out, 1); binary::write_u32le(out, 5);
    binary::write_u64le(out, actual_code_off); binary::write_u64le(out, actual_code_off+gap); binary::write_u64le(out, actual_code_off+gap);
    binary::write_u64le(out, code_len); binary::write_u64le(out, code_len);
    binary::write_u64le(out, segment_align);

    // PHDR 2: PT_DYNAMIC (2)
    binary::write_u32le(out, 2); binary::write_u32le(out, 6);
    binary::write_u64le(out, dynamic_off); binary::write_u64le(out, dynamic_off); binary::write_u64le(out, dynamic_off);
    binary::write_u64le(out, dynamic.len as u64); binary::write_u64le(out, dynamic.len as u64);
    binary::write_u64le(out, 8);

    // PHDR 3: PT_GNU_STACK (0x6474e551, PF_R | PF_W = 6 -> non-executable stack!)
    binary::write_u32le(out, 0x6474E551); binary::write_u32le(out, 6);
    binary::write_u64le(out, 0); binary::write_u64le(out, 0); binary::write_u64le(out, 0);
    binary::write_u64le(out, 0); binary::write_u64le(out, 0);
    binary::write_u64le(out, 16);

    if compact {
        // The loader zeros the difference between p_memsz and p_filesz.
        binary::write_u32le(out,1); binary::write_u32le(out,6);
        for _ in 3 { binary::write_u64le(out,dynamic_off); }
        binary::write_u64le(out,dynamic.len as u64);
        binary::write_u64le(out,(dynamic.len as u64)+0x4000);
        binary::write_u64le(out,4096);
        out.resize(dynsym_off as i64,0); out.append(dynsym);
        out.resize(hash_off as i64,0); out.append(hash_sec);
        out.resize(dynstr_off as i64,0); out.append(dynstr);
        out.resize(actual_ro_off as i64,0); out.append(rodata);
        if ro_len > 0 { elf_section(sections,".rodata",1,2,actual_ro_off,ro_len,16,0,0,0); }
        elf_section(sections,".bss",8,3,actual_bss_off,0x4000,16,0,0,0);
        // Keep the section directory outside the mapped ranges. It often
        // fits in the alignment gap after .text, even for large modules.
        out.resize(actual_code_off as i64,0); out.append(code);
        let names_end = out.len + sections.names.len + ".shstrtab".len + 1;
        let fits = align_up(names_end as u64,8) + (sections.headers.len as u64) + 64 <= dynamic_off;
        if fits { elf_finish(sections,out); }
        out.resize(dynamic_off as i64,0); out.append(dynamic);
        if !fits { elf_finish(sections,out); }
        return;
    }

    // PHDR 4: .rodata if non-empty
    if ro_len > 0 {
        binary::write_u32le(out, 1); binary::write_u32le(out, 4);
        binary::write_u64le(out, actual_ro_off); binary::write_u64le(out, actual_ro_off+2*gap); binary::write_u64le(out, actual_ro_off+2*gap);
        binary::write_u64le(out, ro_len); binary::write_u64le(out, ro_len);
        binary::write_u64le(out, segment_align);
    }

    // PHDR 5 (or 4): persistent RW .data/.bss state (16 KiB, 4 KiB file-backed zero page)
    binary::write_u32le(out, 1); binary::write_u32le(out, 6);
    binary::write_u64le(out, actual_bss_off); binary::write_u64le(out, actual_bss_off+3*gap); binary::write_u64le(out, actual_bss_off+3*gap);
    binary::write_u64le(out, initialized); binary::write_u64le(out, 0x4000);
    binary::write_u64le(out, segment_align);

    push_zeros(out, (dynsym_off as i64) - out.len); out.append(dynsym);
    push_zeros(out, (hash_off as i64) - out.len); out.append(hash_sec);
    push_zeros(out, (dynstr_off as i64) - out.len); out.append(dynstr);
    push_zeros(out, (dynamic_off as i64) - out.len); out.append(dynamic);
    push_zeros(out, (actual_code_off as i64) - out.len); out.append(code);
    if ro_len > 0 {
        push_zeros(out, (actual_ro_off as i64) - out.len);
        out.append(rodata);
    }
    push_zeros(out, (actual_bss_off as i64) - out.len);
    push_zeros(out,initialized as i64);
    elf_debug(sections,machine,gap,2*gap,actual_code_off,actual_ro_off,ro_len,frame,defs,out);
    if initialized > 0 { elf_section(sections,".data",1,3,actual_bss_off,initialized,16,0,0,0,3*gap); }
    elf_section(sections,".bss",8,3,actual_bss_off+initialized,0x4000-initialized,16,0,0,0,3*gap);
    elf_finish(sections,out);
}
