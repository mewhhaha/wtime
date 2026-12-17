namespace waot;

import std;
import binary;
import aot.tool_layout;
import aot.embedding_layout;

// Keep the generated tool and its constants in one position-independent
// section. Only calls to the OS need external branch relocations.
root struct ToolImports {
    host_env: bool = false,
    tls: bool = false,
    tls_dir: u8[>..] = [],
    platform: bool = false,
    embedding: bool = false,
    arm: bool = false,
    calls: i64[>..] = [],
    names: u8[>..] = [],
    offsets: i64[>..] = [],
    startup: i64 = 0,
    guest: i64 = 0,
}

fn embedding_calls(m: const ToolImports&, obj: EmbeddingObject&) {
    obj.mac = true;
    obj.imports.append(m.names);
    obj.offsets.append(m.offsets);
    for pos in m.calls { obj.calls.push(if m.arm { pos } else { pos-1 }); }
}

fn tool_image(m: ToolImports&, image: const u8[:], out: u8[>..]&) -> bool {
    if image.len < 4096 || image.len > 0x7fff0000 || binary::u16le(image,56) != 3 { return false; }
    let entry = (binary::u64le(image,24) as i64)-0x401000;
    let size = image.len-4096;
    // ADRP uses 4 KiB pages even on systems with a different VM page size.
    let file = if m.arm { 4096 } else { 320 };
    let reloc = (file+size+7)& -8;
    let symbols = reloc + 8*m.calls.len;
    let strings = symbols + 16*(1+m.calls.len);
    out.resize(file,0);
    // MH_OBJECT, one code section, build version,
    // symbol table and dynamic symbol table.
    tool_patch(out,0,0xfeedfacf);
    tool_patch(out,4,if m.arm { 0x0100000c } else { 0x01000007 });
    tool_patch(out,8,if m.arm { 0 } else { 3 });
    tool_patch(out,12,1);
    tool_patch(out,16,4);
    tool_patch(out,20,280);
    tool_patch(out,24,0x2000);
    tool_patch(out,32,0x19);
    tool_patch(out,36,152);
    tool_patch(out,64,size);
    tool_patch(out,72,file);
    tool_patch(out,80,size);
    tool_patch(out,88,7);
    tool_patch(out,92,5);
    tool_patch(out,96,1);
    for c,i in "__text" { out[104+i] = c; }
    for c,i in "__TEXT" { out[120+i] = c; }
    tool_patch(out,144,size);
    tool_patch(out,152,file);
    tool_patch(out,156,if m.arm { 12 } else { 4 });
    tool_patch(out,160,reloc);
    tool_patch(out,164,m.calls.len);
    tool_patch(out,168,0x400);
    tool_patch(out,184,0x32);
    tool_patch(out,188,24);
    tool_patch(out,192,1);
    tool_patch(out,196,0xc0000);
    tool_patch(out,200,0xc0000);
    tool_patch(out,208,2);
    tool_patch(out,212,24);
    tool_patch(out,216,symbols);
    tool_patch(out,220,m.calls.len+1);
    tool_patch(out,224,strings);
    tool_patch(out,228,m.names.len);
    tool_patch(out,232,11);
    tool_patch(out,236,80);
    tool_patch(out,252,1);
    tool_patch(out,256,1);
    tool_patch(out,260,m.calls.len);
    out.append(image[4096..]);
    if m.arm {
        let delta = entry-m.guest;
        if delta < 0 || delta >= 134217728 || (delta&3) != 0 { return false; }
        tool_patch(out,file+m.guest,0x14000000 | (delta/4));
    } else {
        tool_patch(out,file+m.guest,entry-(m.guest+4));
    }
    out.resize(strings,0);
    tool_patch(out,symbols,1);
    tool_patch(out,symbols+4,0x10f);
    tool_patch(out,symbols+8,m.startup);
    for pos,i in m.calls {
        let r = reloc+8*(m.calls.len-i-1);
        tool_patch(out,r,pos);
        tool_patch(out,r+4,0x2d000000+i+1); // X86_64_RELOC_BRANCH or ARM64_RELOC_BRANCH26, ext, pcrel
        tool_patch(out,symbols+16*(i+1),m.offsets[i]);
        tool_patch(out,symbols+16*(i+1)+4,1);
    }
    out.append(m.names);
    return true;
}
