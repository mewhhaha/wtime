namespace waot;

import std;
import binary;
import types.types;
import types.error;
import runtime.digest;
import aot.cache;

let MACHO_PAGE: i64 = 16384;
let MACHO_BASE: u64 = 0x100000000;
let MACHO_CODE: i64 = 4096;

// Imported libSystem functions. The host layer calls local stubs, which
// load their targets from a pointer table filled in by dyld.
root struct MacImports {
    names: u8[>..] = [], // NUL-terminated, in slot order
    count: i64 = 0,
    stubs: i64 = 0,      // byte offset of the first stub
    startup: i64 = 0,    // byte offset of the function called by dyld
    guest: i64 = 0,      // byte offset of the branch to the Linux-style entry
}

fn macho_segment(out: u8[>..]&, name: const u8[:], address: u64, memory: i64, offset: i64,
                 size: i64, protection: u32, sections: u32) {
    binary::write_u32le(out,0x19); // LC_SEGMENT_64
    binary::write_u32le(out,72+80*sections);
    macho_name(out,name);
    binary::write_u64le(out,address);
    binary::write_u64le(out,memory as u64);
    binary::write_u64le(out,offset as u64);
    binary::write_u64le(out,size as u64);
    binary::write_u32le(out,protection);
    binary::write_u32le(out,protection);
    binary::write_u32le(out,sections);
    binary::write_u32le(out,0);
}

fn macho_section(out: u8[>..]&, section: const u8[:], segment: const u8[:], address: u64,
                 size: i64, offset: i64, alignment: u32, flags: u32) {
    macho_name(out,section);
    macho_name(out,segment);
    binary::write_u64le(out,address);
    binary::write_u64le(out,size as u64);
    binary::write_u32le(out,offset as u32);
    binary::write_u32le(out,alignment);
    for _ in 2 { binary::write_u32le(out,0); } // no relocations
    binary::write_u32le(out,flags);
    for _ in 3 { binary::write_u32le(out,0); }
}

fn macho_name(out: u8[>..]&, name: const u8[:]) {
    out.append(name);
    for _ in 16-name.len { out.push(0); }
}

// A load command holding one path, padded to eight bytes.
fn macho_path(out: u8[>..]&, command: u32, fields: const u32[:], path: const u8[:]) {
    let head = 12+4*fields.len;
    let size = (head+path.len+8)& -8;
    let start = out.len;
    binary::write_u32le(out,command);
    binary::write_u32le(out,size as u32);
    binary::write_u32le(out,head as u32);
    for field in fields { binary::write_u32le(out,field); }
    out.append(path);
    out.resize(start+size,0);
}

fn macho_words(out: u8[>..]&, words: const u32[:]) {
    for word in words { binary::write_u32le(out,word); }
}

// An ad-hoc signature holds page hashes and no identity. Apple silicon
// refuses to run code without one. Mark it as made by a linker so that
// codesign can replace it without --force.
fn macho_sign(out: u8[>..]&, name: const u8[:], text: i64) {
    let limit = out.len;
    let pages = (limit+4095)/4096;
    let hashes = 88+name.len+1;
    var sign: u8[>..] = [];
    binary::write_u32be(sign,0xfade0cc0); // embedded signature
    binary::write_u32be(sign,(20+hashes+32*pages) as u32);
    binary::write_u32be(sign,1);
    binary::write_u32be(sign,0); // the code directory
    binary::write_u32be(sign,20);
    binary::write_u32be(sign,0xfade0c02);
    binary::write_u32be(sign,(hashes+32*pages) as u32);
    binary::write_u32be(sign,0x20400);
    binary::write_u32be(sign,0x20002); // ad hoc, signed by a linker
    binary::write_u32be(sign,hashes as u32);
    binary::write_u32be(sign,88); // identifier
    binary::write_u32be(sign,0);
    binary::write_u32be(sign,pages as u32);
    binary::write_u32be(sign,limit as u32);
    binary::write_u32be(sign,0x2002000c); // SHA-256 over 4 KiB pages
    for _ in 9 { binary::write_u32be(sign,0); }
    binary::write_u32be(sign,text as u32);
    binary::write_u32be(sign,0);
    binary::write_u32be(sign,1); // main binary
    sign.append(name);
    sign.push(0);
    for i in pages {
        let end = if (i+1)*4096 < limit { (i+1)*4096 } else { limit };
        sha256_pair_fast(out[i*4096..end],[],sign);
    }
    out.append(sign);
}

// Wrap the code generator's flat ELF image. Code and constants keep their
// distance, and only the import stubs depend on the pointer table.
fn macho_program(m: const MacImports&, image: const u8[:], identifier: const u8[:], out: u8[>..]&) -> wtype::Error {
    let entry = (binary::u64le(image,24) as i64)-0x401000;
    let size = image.len-MACHO_CODE;
    let text = (image.len+MACHO_PAGE-1)& -MACHO_PAGE;
    if text > 0x7ff00000 { return wtype::err_new(wtype::ErrorKind.ResourceLimit,"macOS executable is too large"); }

    // Bind every pointer to a symbol of the only library, in slot order.
    var link: u8[>..] = [];
    link.append("\x11\x51\x72\x00"); // library 1, pointers, segment 2 + 0
    var strings: u8[>..] = [];
    strings.append(" \x00");
    var offsets: i64[>..] = [];
    var start: i64 = 0;
    for b,i in m.names {
        if b != 0 { continue; }
        offsets.push(strings.len);
        strings.append(m.names[start..i+1]);
        link.push(0x40);
        link.append(m.names[start..i+1]);
        link.push(0x90);
        start = i+1;
    }
    link.push(0);
    link.resize((link.len+7)& -8,0);
    let binds = link.len;
    for off in offsets {
        binary::write_u32le(link,off as u32);
        binary::write_u32le(link,0x01000001); // undefined external, library 1
        binary::write_u64le(link,0);
    }
    let names = link.len;
    link.append(strings);
    link.resize((link.len+15)& -16,0);
    let signed = text+link.len;
    let signature = 20+88+identifier.len+1+32*((signed+4095)/4096);

    let data = MACHO_BASE+(text as u64);
    var commands: u8[>..] = [];
    macho_segment(commands,"__PAGEZERO",0,MACHO_BASE as i64,0,0,0,0);
    macho_segment(commands,"__TEXT",MACHO_BASE,text,0,text,5,1);
    macho_section(commands,"__text","__TEXT",MACHO_BASE+(MACHO_CODE as u64),size,MACHO_CODE,12,0x80000400);
    // No file bytes back the pointer table.
    macho_segment(commands,"__DATA",data,MACHO_PAGE,0,0,3,1);
    macho_section(commands,"__got","__DATA",data,8*m.count,0,3,1);
    macho_segment(commands,"__LINKEDIT",data+(MACHO_PAGE as u64),
                  (link.len+signature+MACHO_PAGE-1)& -MACHO_PAGE,text,link.len+signature,1,0);
    // LC_DYLD_INFO_ONLY, LC_SYMTAB and LC_DYSYMTAB
    macho_words(commands,[0x80000022,48,0,0,text as u32,binds as u32,0,0,0,0,0,0]);
    macho_words(commands,[2,24,(text+binds) as u32,m.count as u32,(text+names) as u32,strings.len as u32]);
    macho_words(commands,[11,80,0,0,0,0,0,m.count as u32,0,0,0,0,0,0,0,0,0,0,0,0]);
    macho_path(commands,14,[],"/usr/lib/dyld");
    let uuid = commands.len;
    macho_words(commands,[0x1b,24,0,0,0,0]);
    macho_words(commands,[0x32,24,1,0xc0000,0xc0000,0]); // macOS 12.0
    macho_words(commands,[0x80000028,24,(MACHO_CODE+m.startup) as u32,0,0,0]); // LC_MAIN
    macho_path(commands,12,[2,0x54c0000,0x10000],"/usr/lib/libSystem.B.dylib");
    macho_words(commands,[0x1d,16,signed as u32,signature as u32]); // LC_CODE_SIGNATURE

    macho_words(out,[0xfeedfacf,0x0100000c,0,2,13,commands.len as u32,0x200085,0]);
    out.append(commands);
    out.resize(MACHO_CODE,0);
    out.append(image[MACHO_CODE..]);
    out.resize(text,0);
    macho_patch(out,MACHO_CODE+m.guest,0x14000000 | ((((entry-m.guest)/4) as! u32) & 0x3ffffff));
    for i in m.count {
        // adrp x16,slot / ldr x16,[x16,slot] / br x16
        let at = MACHO_CODE+m.stubs+12*i;
        let pages = (text/4096-at/4096) as u32;
        macho_patch(out,at,0x90000010 | ((pages&3)<<29) | ((pages>>2)<<5));
        macho_patch(out,at+4,0xf9400210 | ((i as u32)<<10));
        macho_patch(out,at+8,0xd61f0200);
    }
    out.append(link);
    // Name the build by its contents, before the identifier exists.
    var digest: u8[>..] = [];
    sha256_pair_fast(out[MACHO_CODE..],[],digest);
    for i in 16 { out[32+uuid+8+i] = digest[i]; }
    out[32+uuid+14] = (digest[6]&0x0f)|0x50;
    out[32+uuid+16] = (digest[8]&0x3f)|0x80;
    macho_sign(out,identifier,text);
    return wtype::err_ok();
}

fn macho_patch(out: u8[>..]&, pos: i64, word: u32) {
    for i in 4 { out[pos+i] = (word>>(8*(i as u32))) as! u8; }
}
