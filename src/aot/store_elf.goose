namespace waot;

import std;
import binary;
import decode.module;
import aot.store_metadata;

// The in-process Store emitter uses a self-contained position-independent ELF.
// The resident layout uses identical file and virtual offsets. Serialized
// ARM64 objects can have gaps. Resolve only wt_store_get_desc.
struct StoreElf {
    ro_end: i64 = 0,
    text_gap: i64 = 0,
    rx: i64 = 0,
    end: i64 = 0,
    entry: i64 = 0,
}

fn store_elf(data: const u8[:], layout: StoreElf&, arm: bool = false) -> bool {
    if data.len < 64 || !starts_with(data,"\x7fELF\x02\x01\x01") ||
        binary::u16le(data,16) != 3 || binary::u16le(data,18) != (if arm { 183 } else { 62 }) ||
        binary::u32le(data,20) != 1 || binary::u16le(data,54) != 56 { return false; }
    let off = binary::u64le(data,32) as! i64;
    let count = binary::u16le(data,56) as i64;
    if !binary::range_ok(data,off,56*count) { return false; }
    var dynamic: i64 = 0;
    var limit: i64 = 0;
    var load: i64 = 0;
    var last: i64 = 0;
    for i in count {
        let p = off+56*i;
        let kind = binary::u32le(data,p);
        let flags = binary::u32le(data,p+4);
        if kind == 0x6474e551 && flags == 6 { continue; } // GNU_STACK
        let pos = binary::u64le(data,p+8);
        let size = binary::u64le(data,p+32);
        let address = binary::u64le(data,p+16);
        // Serialized ARM64 images retain 4 KiB file alignment, but
        // separate their three virtual mappings by 64 KiB each.
        if arm && kind == 1 && load == 1 && address == pos+65536 { layout.text_gap = 65536; }
        let gap = if kind == 2 || load == 2 { 2*layout.text_gap } else { layout.text_gap };
        if !binary::range_ok(data,pos as! i64,size as! i64) || address != pos+(gap as u64) ||
            size != binary::u64le(data,p+40) || size == 0 { return false; }
        let start = pos as i64;
        let end = start+(size as i64);
        if kind == 1 {
            if (start&4095) != 0 || start < last { return false; }
            if load == 0 && flags == 4 && start == 0 { layout.ro_end = end; }
            else if load == 1 && flags == 5 { layout.rx = start; layout.end = end; }
            else if load != 2 || flags != 6 { return false; }
            load += 1;
            last = end;
        } else if kind == 2 && dynamic == 0 && (size&15) == 0 {
            dynamic = start;
            limit = end;
        } else { return false; }
    }
    if load != 3 || dynamic < layout.end || limit > last { return false; }
    layout.rx += layout.text_gap;
    layout.end += layout.text_gap;
    var sym: i64 = -1;
    var names: i64 = -1;
    var names_len: i64 = -1;
    var hash: i64 = -1;
    var stride: i64 = 0;
    while dynamic < limit {
        let tag = binary::u64le(data,dynamic);
        let value = binary::u64le(data,dynamic+8) as! i64;
        if tag == 0 { break; }
        if tag == 4 { hash = value; }
        else if tag == 5 { names = value; }
        else if tag == 6 { sym = value; }
        else if tag == 10 { names_len = value; }
        else if tag == 11 { stride = value; }
        else { return false; }
        dynamic += 16;
    }
    let ro = data[..layout.ro_end];
    if dynamic == limit || stride != 24 || !binary::range_ok(ro,hash,8) ||
        binary::u32le(ro,hash+4) != 2 || !binary::range_ok(ro,names,names_len) ||
        !binary::range_ok(ro,sym,48) || ro[sym+28] != 0x12 || binary::u16le(ro,sym+30) == 0 { return false; }
    let name = binary::u32le(ro,sym+24) as i64;
    if name > names_len || !starts_with(ro[names+name..names+names_len],"wt_store_get_desc\x00") { return false; }
    layout.entry = binary::u64le(ro,sym+32) as! i64;
    let length = binary::u64le(ro,sym+40);
    return layout.entry >= layout.rx && layout.entry < layout.end && length > 0 && length <= ((layout.end-layout.entry) as u64);
}

root struct StoreCode {
    init: u64 = 0,
    first: u64 = 0,
    last: u64 = 0,
    maps: u8[>..] = [],
    defs: u64[>..] = [],
    hosts: u64[>..] = [],
    exports: u64[>..] = [],
}

fn store_table(data: const u8[:], layout: StoreElf, base: u64, ptr: u64, count: i64, out: u64[>..]&) -> bool {
    if count == 0 { return true; }
    let off = (ptr-base) as! i64;
    if ptr < base || !binary::range_ok(data[..layout.ro_end],off,count*4) { return false; }
    for i in count {
        // Relative offsets use the beginning of the table, not each slot.
        let pos = off+(binary::u32le(data,off+i*4) as! i32);
        if pos < layout.rx || pos >= layout.end { return false; }
        out.push(base+(pos as u64));
    }
    return true;
}

fn store_descriptor(data: const u8[:], layout: StoreElf, base: u64, desc: const u8[:],
    m: wdec::Module&, meta: StoreMeta&, code: StoreCode&) -> bool {
    if desc.len != 96 || (binary::u32le(desc,0)&0x0fffffff) != 5 { return false; }
    code.first = binary::u64le(desc,16);
    let last = binary::u64le(desc,24);
    let start = binary::u64le(desc,48);
    let n = binary::u64le(desc,56) as! i64;
    code.init = binary::u64le(desc,64);
    let lo = base+(layout.rx as u64);
    let hi = base+(layout.end as u64);
    if code.first < lo || last < code.first || last > hi || code.init < lo || code.init >= hi || start < base ||
        !binary::range_ok(data[..layout.ro_end],(start-base) as! i64,n) { return false; }
    code.last = last;
    let maps = binary::u64le(desc,32);
    if maps != 0 {
        let ro = data[..layout.ro_end];
        let at = (maps-base) as! i64;
        if maps < base || !binary::range_ok(ro,at,16) { return false; }
        let count = binary::u32le(ro,at) as i64;
        let encoding = binary::u32le(ro,at+4);
        let entries = binary::u32le(ro,at+8) as i64;
        let roots = binary::u32le(ro,at+12) as i64;
        let wide = encoding == 0 || encoding == 3;
        let stride: i64 = if wide { 16 } else { 12 };
        if encoding > 4 || entries < 16 || roots < entries+stride*count || roots > ro.len-at { return false; }
        var size = roots;
        if wide {
            // Wide maps have no explicit byte length. An entry can reuse
            // another frame's slot list, so check the entire directory.
            for i in count {
                let entry = at+entries+16*i;
                let first = binary::u32le(ro,entry+8) as i64;
                var n = binary::u32le(ro,entry+12) as i64;
                if encoding == 3 { n &= 0x3fffff; }
                let end = roots+4*(first+n);
                if end > size { size = end; }
            }
        } else {
            if !binary::range_ok(ro,at+roots,4) { return false; }
            size += 4+(binary::u32le(ro,at+roots) as i64);
            if encoding == 4 && (entries != 28 || binary::u32le(ro,at+16) != size) { return false; }
        }
        if !binary::range_ok(ro,at,size) { return false; }
        code.maps.append(ro[at..at+size]);
    }
    let off = (start-base) as i64;
    return decode_store_metadata(data[off..off+n],m,meta) && meta.ctx_bytes == binary::u64le(desc,8) &&
        store_table(data,layout,base,binary::u64le(desc,72),m.functions.len,code.defs) &&
        store_table(data,layout,base,binary::u64le(desc,80),meta.host_sigs.len,code.hosts) &&
        store_table(data,layout,base,binary::u64le(desc,88),meta.export_sigs.len,code.exports);
}
