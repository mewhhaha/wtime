namespace wcapi;

import std;
import binary;
import types.types;
import decode.module;
import validate.subtype;
import wasi.store_cont;
import wasi.store_machine;
import aot.store_metadata;
import aot.store_layout;
import c_api.native;
import c_api.cont_snapshot;
import c_api.heap_snapshot;

// V3 stores functions and continuations as sparse entries. Preserve the
// descriptor's logical length even if all entries are null.
struct TableWire {
    length: u32,
    start: i64,
    count: u32,
    functions: bool,
    traced: bool,
}

let TABLE_LIMIT = "StoreSnapshot table layout or size exceeds destination limits";
let TABLE_OFFSET = "StoreSnapshot invalid relocation or page offset";
let TABLE_COUNT = "StoreSnapshot resource count does not match destination Store";

fn index_tables(data: const u8[:], at: i64, entries: TableWire[>..]&) -> i64, const u8[:] {
    if !binary::range_ok(data,at,4) { return at,CONT_EOF; }
    var pos = at+4;
    let n = binary::u32le(data,at);
    if n > (data.len-pos)/21 { return at,CONT_EOF; }
    for i in n {
        if !binary::range_ok(data,pos,21) { return at,CONT_EOF; }
        let length = binary::u32le(data,pos);
        if data[pos+4] == 1 {
            if binary::u32le(data,pos+5) != length { return at,CONT_LAYOUT; }
            let start = pos+9;
            pos = start+8*(length as i64);
            if !binary::range_ok(data,pos,12) { return at,CONT_EOF; }
            let count = binary::u32le(data,pos);
            pos += 4;
            if !binary::range_ok(data,pos,4*(count as i64)+8) { return at,CONT_EOF; }
            var prev: i64 = -1;
            for j in count {
                let idx = binary::u32le(data,pos);
                if idx >= length || idx <= prev { return at,TABLE_OFFSET; }
                prev = idx as i64;
                pos += 4;
            }
            if binary::u64le(data,pos) != 0 { return at,CONT_LAYOUT; }
            pos += 8;
            entries.push(TableWire { length,start,count,false,true });
            continue;
        }
        if data[pos+4] != 0 { return at,CONT_LAYOUT; }
        if binary::u64le(data,pos+5) != 0 { return at,CONT_LAYOUT; }
        let funcs = binary::u32le(data,pos+13);
        pos += 17;
        let targets = pos;
        pos += 13*(funcs as i64);
        if !binary::range_ok(data,pos,4) { return at,CONT_EOF; }
        let conts = binary::u32le(data,pos);
        if funcs != 0 && conts != 0 { return at,CONT_LAYOUT; }
        pos += 4;
        let handles = pos;
        if !binary::range_ok(data,pos,12*(conts as i64)) { return at,CONT_EOF; }
        pos += 12*(conts as i64);
        let start = if funcs != 0 { targets } else { handles };
        let stride: i64 = if funcs != 0 { 13 } else { 12 };
        var prev: i64 = -1;
        for j in funcs+conts {
            let p = start+stride*j;
            let idx = binary::u32le(data,p);
            if idx >= length || idx <= prev { return at,TABLE_OFFSET; }
            if funcs != 0 {
                if data[p+4] != 0 { return at,CONT_UNSUPPORTED; }
            } else if binary::u64le(data,p+4) == 0 { return at,TABLE_OFFSET; }
            prev = idx as i64;
        }
        entries.push(TableWire { length,start,funcs+conts,funcs != 0,false });
    }
    return pos,"";
}

fn capture_tables(m: const wdec::Module&, meta: const waot::StoreMeta&, ctx: u64, owner: u32,
    heap: const HeapImage&, roots: u64[>..]&, out: u8[>..]&) -> const u8[:] {
    let descs = load(ctx+200);
    for table,i in m.tables {
        let h = table.ty.element.heap;
        let functions = waot::store_function_ref(m,h);
        let desc = load(descs+8*(i as u64));
        let base = load(desc);
        let len = load(desc+8) as! u32;
        if len > meta.table_caps[i] { return TABLE_LIMIT; }
        binary::write_u32le(out,len);
        if managed_type(m,table.ty.element) {
            out.push(1);
            binary::write_u32le(out,len);
            let start = out.len;
            out.resize(start+8*(len as i64)+4,0);
            let count = out.len-4;
            for j in len {
                let word = load(base+8*(j as u64));
                if word == 0 && table.ty.element.nullable { continue; }
                if valid_i31(m,table.ty.element,word) {
                    wwasi::put64(out,start+8*j,word);
                    continue;
                }
                let ptr = heap_word(heap,m,table.ty.element,word);
                if ptr == 0 { return BAD_REFERENCE; }
                wwasi::put64(out,start+8*j,ptr);
                binary::write_u32le(out,j as u32);
            }
            wwasi::put32(out,count,((out.len-count-4)/4) as u32);
            out.resize(out.len+8,0);
            continue;
        }
        if !functions && !waot::store_cont_ref(m,h) { return CONT_UNSUPPORTED; }
        // No traced words or GC relocations.
        out.resize(out.len+9,0);
        if !functions { binary::write_u32le(out,0); }
        let count = out.len;
        binary::write_u32le(out,0);
        var used: u32 = 0;
        for j in len {
            let value = load(base+8*(j as u64));
            if value == 0 { continue; }
            binary::write_u32le(out,j as u32);
            if functions {
                let idx = target_index(ctx,meta.func_types.len,value);
                if idx < 0 { return CONT_UNSUPPORTED; }
                write_target(out,owner,idx as u32);
            } else {
                roots.push(value);
                binary::write_u64le(out,value);
            }
            used += 1;
        }
        wwasi::put32(out,count,used);
        if functions { binary::write_u32le(out,0); }
    }
    wwasi::put32(out,0,binary::u32le(out,0)+(m.tables.len as u32));
    return "";
}

struct TableTarget {
    desc: u64,
    length: u32,
    start: i64,
    end: i64,
}

root struct TableRestore {
    targets: TableTarget[>..] = [],
    offsets: u32[>..] = [],
    values: u64[>..] = [],
}

fn prepare_tables(fs: const wwasi::FiberStore&, m: const wdec::Module&, meta: const waot::StoreMeta&,
    ctx: u64, owner: u32, data: const u8[:], heap: const HeapImage&, entries: const TableWire[:], staged: TableRestore&) -> const u8[:] {
    if m.tables.len > entries.len-staged.targets.len { return TABLE_COUNT; }
    let descs = load(ctx+200);
    for table,i in m.tables {
        let t = entries[staged.targets.len];
        let ty = table.ty.element;
        let functions = waot::store_function_ref(m,ty.heap);
        if t.traced != managed_type(m,ty) || t.length < table.ty.limits.min || t.length > meta.table_caps[i] { return TABLE_LIMIT; }
        let first = staged.values.len;
        if t.traced {
            var next = t.start+8*(t.length as i64)+4;
            let end = next+4*(t.count as i64);
            for j in t.length {
                let word = binary::u64le(data,t.start+8*j);
                if next < end && binary::u32le(data,next) == j {
                    let ptr = heap_word(heap,m,ty,word);
                    if ptr == 0 { return BAD_REFERENCE; }
                    staged.values.push(ptr);
                    next += 4;
                } else if valid_i31(m,ty,word) { staged.values.push(word); }
                else if word == 0 && ty.nullable { continue; }
                else { return BAD_REFERENCE; }
                staged.offsets.push(j as u32);
            }
            staged.targets.push(TableTarget { load(descs+8*(i as u64)),t.length,first,staged.values.len });
            continue;
        }
        if !functions && !waot::store_cont_ref(m,ty.heap) { return CONT_UNSUPPORTED; }
        if (t.count > 0 && t.functions != functions) || (t.count < t.length && !ty.nullable) { return CONT_MISMATCH; }
        var pos = t.start;
        for j in t.count {
            staged.offsets.push(binary::u32le(data,pos));
            if functions {
                let idx = binary::u32le(data,pos+9);
                if binary::u32le(data,pos+5) != owner || idx >= meta.func_types.len ||
                    !wval::heap_matches(m,wtype::heap_exact(meta.func_types[idx]),ty.heap) { return CONT_MISMATCH; }
                staged.values.push(load(load(ctx+160)+8*(idx as u64)));
                pos += 13;
            } else {
                let key = binary::u64le(data,pos+4);
                let msg = check_cont_word(m,fs,ty,key);
                if msg.len != 0 { return msg; }
                staged.values.push(key);
                pos += 12;
            }
        }
        staged.targets.push(TableTarget { load(descs+8*(i as u64)),t.length,first,staged.values.len });
    }
    return "";
}

// Keep the table address stable. Scrub both sparse holes and any tail
// that became inaccessible when restoring a smaller table.
fn publish_tables(staged: const TableRestore&) {
    var zero: u8[4096] = [0;4096];
    for t in staged.targets {
        let base = load(t.desc);
        let old = load(t.desc+8) as! u32;
        var n = 8*((if old > t.length { old } else { t.length }) as i64);
        while n > 0 {
            let size = if n > 4096 { 4096 } else { n };
            n -= size;
            copy_out(base+(n as u64),zero[..size]);
        }
        for i in t.start..t.end { save(base+8*(staged.offsets[i] as u64),staged.values[i]); }
        save32(t.desc+8,t.length);
    }
}
