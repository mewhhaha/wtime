namespace waot;

import binary;
import tls.openssl;

// Only the private Linux host linker emits these program headers. The
// runtime, generated guests and both compilers keep their static layout.
fn tls_phdr(out: u8[>..]&, kind: u32, flags: u32, off: u64, size: u64, alignment: u64,
             shift: u64 = 0, memory: u64 = 0) {
    binary::write_u32le(out,kind);
    binary::write_u32le(out,flags);
    binary::write_u64le(out,off);
    binary::write_u64le(out,0x400000+off+shift);
    binary::write_u64le(out,0x400000+off+shift);
    binary::write_u64le(out,size);
    binary::write_u64le(out,if memory == 0 { size } else { memory });
    binary::write_u64le(out,alignment);
}

fn tls_dyn(out: u8[>..]&, tag: u64, value: u64) {
    binary::write_u64le(out,tag);
    binary::write_u64le(out,value);
}

// Return the beginning of the dynamic section in a separate RELRO
// segment. The first N words are eager, non-lazy function relocations.
// No arbitrary library path or symbol name can come from guest code.
fn tls_dynamic(out: u8[>..]&, addr: u64, arm: bool) -> u64 {
    let count = wtssl::SYMBOLS.len;
    out.resize(8*count,0);
    let rel = addr+(out.len as u64);
    for i in count {
        binary::write_u64le(out,addr+(i as u64)*8);
        binary::write_u32le(out,if arm { 1025 } else { 6 }); // R_*_GLOB_DAT
        binary::write_u32le(out,(i as u32)+1);
        binary::write_u64le(out,0);
    }
    let sym = addr+(out.len as u64);
    out.resize(out.len+24,0);
    var strings: u8[>..] = [];
    strings.append("\x00libssl.so.3\x00");
    let crypto = strings.len as u64;
    strings.append("libcrypto.so.3\x00");
    for name in wtssl::SYMBOLS {
        binary::write_u32le(out,strings.len as u32);
        out.push(0x12); // STB_GLOBAL | STT_FUNC
        out.resize(out.len+19,0);
        strings.append(name);
        strings.push(0);
    }
    let hash = addr+(out.len as u64);
    binary::write_u32le(out,1);
    binary::write_u32le(out,(count+1) as u32);
    out.resize(out.len+4*(count+2),0); // one empty bucket, no exports
    let str = addr+(out.len as u64);
    out.append(strings);
    while (out.len&7) != 0 { out.push(0); }
    let dyn = out.len as u64;
    tls_dyn(out,1,1);
    tls_dyn(out,1,crypto);
    tls_dyn(out,4,hash);
    tls_dyn(out,5,str);
    tls_dyn(out,6,sym);
    tls_dyn(out,7,rel);
    tls_dyn(out,8,(count as u64)*24);
    tls_dyn(out,9,24);
    tls_dyn(out,10,strings.len as u64);
    tls_dyn(out,11,24);
    tls_dyn(out,0,0);
    return dyn;
}
