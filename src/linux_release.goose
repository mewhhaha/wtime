import std;
import os;
import binary;
import aot.linux_entry;
import aot.elf;

// Build-only linker for the private Linux tools emitted by Goose. Keep
// the old text, data and TLS mappings intact and attach one read/execute
// segment. Refuse other header layouts, including packed constants.
fn put64(out: u8[>..]&, pos: i64, v: u64) {
    for i in 8 { out[pos+i] = (v >> (8*i)) as! u8; }
}

fn main() {
    let argv = args();
    var image: u8[>..] = [];
    var script: u8[>..] = [];
    if argv.len < 3 || argv.len > 4 || !read_file(argv[1],image) { exit(1); }
    let compiler = argv.len == 4;
    if compiler && (!read_file(argv[3],script) || script.len == 0 || script.len >= 131072) { exit(1); }
    if image.len < 4096 || image[..6] != "\x7fELF\x02\x01" || binary::u16le(image,16) != 2 ||
       binary::u64le(image,32) != 64 || binary::u16le(image,54) != 56 { exit(2); }
    let arm = binary::u16le(image,18) == waot::EM_AARCH64;
    if !arm && binary::u16le(image,18) != waot::EM_X86_64 { exit(2); }
    let old = binary::u64le(image,24);
    let count = binary::u16le(image,56) as i64;
    if count < 2 || count > 16 { exit(2); }
    let ph = 64+count*56;
    var limit = waot::ELF_BASE_VADDR+(image.len as u64);
    var first: i64 = -1;
    var interp: i64 = 0;
    for i in count {
        let p = 64+56*i;
        let kind = binary::u32le(image,p);
        let offset = binary::u64le(image,p+8);
        let address = binary::u64le(image,p+16);
        let size = binary::u64le(image,p+40);
        if kind == 1 {
            if offset == 0 && address == waot::ELF_BASE_VADDR { first = p; }
            if address+size > limit { limit = address+size; }
        } else if kind == 6 {
            put64(image,p+32,size+56);
            put64(image,p+40,size+56);
        } else if kind == 3 {
            if offset != (ph as u64) || size > 256 { exit(2); }
            interp = size as i64;
            put64(image,p+8,offset+56);
            put64(image,p+16,address+56);
            put64(image,p+24,address+56);
        }
    }
    if first < 0 || binary::u64le(image,first+32) != ((ph+interp) as u64) { exit(2); }
    for i in interp { image[ph+interp+55-i] = image[ph+interp-1-i]; }
    put64(image,first+32,(ph+interp+56) as u64);
    put64(image,first+40,(ph+interp+56) as u64);
    let page: u64 = if arm { 65536 } else { 4096 };
    let offset = waot::align_up(image.len as u64,page);
    let address = waot::align_up(limit,page);
    image.resize(offset as i64,0);
    if arm { waot::linux_arm_entry(address+4096,old,compiler,image); }
    else { waot::linux_x64_entry(address+4096,old,compiler,image); }
    if (image.len as u64) > offset+4096 { exit(2); }
    image.resize((offset+4096) as i64,0);
    image.append(waot::FILES);
    if compiler {
        image.append(waot::DIRECT);
        image.append(waot::SHELL);
        image.append(script);
        image.push(0);
    }
    var header: u8[>..] = [];
    waot::tls_phdr(header,1,5,offset,(image.len as u64)-offset,page,address-waot::ELF_BASE_VADDR-offset);
    for i in 56 { image[ph+i] = header[i]; }
    image[56] = (count+1) as u8;
    put64(image,24,address);
    if !write_file(argv[2],image) { exit(1); }
}
