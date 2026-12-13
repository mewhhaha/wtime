namespace wh2;

import http2.tables;
import http2.huffman;

struct Field {
    start: i64 = 0,
    split: i64 = 0,
    end: i64 = 0,
}

root struct Headers {
    fields: Field[>..] = [],
    bytes: u8[>..] = [],
}

fn clear_headers(h: Headers&) {
    h.fields.clear();
    h.bytes.clear();
}

fn add_field(h: Headers&, name: const u8[:], value: const u8[:]) {
    let start = h.bytes.len;
    h.bytes.append(name);
    h.bytes.append(value);
    h.fields.push(Field { start: start, split: start+name.len, end: h.bytes.len });
}

fn field_at(h: const Headers&, i: i64) -> const u8[:], const u8[:] {
    let f = h.fields[i];
    return h.bytes[f.start..f.split], h.bytes[f.split..f.end];
}

// Keep one independent compression context per connection direction.
// The oldest live dynamic entry starts at first. The most recent is
// indexed directly after the 61 static entries.
root struct Hpack {
    fields: Field[>..] = [],
    bytes: u8[>..] = [],
    first: i64 = 0,
    size: i64 = 0,
    capacity: i64 = 4096,
    maximum: i64 = 4096,
    list_limit: i64 = 65536,
    required: i64 = -1,
    pending_min: i64 = -1,
    use_huffman: bool = true,
    tree: HuffmanTree = HuffmanTree {},
}

fn dynamic_count(h: const Hpack&) -> i64 { return h.fields.len-h.first; }

fn indexed(h: const Hpack&, index: i64) -> const u8[:], const u8[:] {
    if index <= 61 { return static_field(index); }
    let f = h.fields[h.fields.len-(index-61)];
    return h.bytes[f.start..f.split], h.bytes[f.split..f.end];
}

fn evict(h: Hpack&, target: i64) {
    while h.size > target && h.first < h.fields.len {
        let f = h.fields[h.first];
        h.size -= 32+f.end-f.start;
        h.first += 1;
    }
    if h.first == h.fields.len {
        h.fields.clear();
        h.bytes.clear();
        h.first = 0;
    } else if h.first > 0 && (h.first >= dynamic_count(h) || h.fields[h.first].start >= h.size) {
        // Compact only when discarded storage is as large as live data.
        let skip = h.fields[h.first].start;
        let n = dynamic_count(h);
        for i in n {
            let f = h.fields[i+h.first];
            h.fields[i] = Field { start: f.start-skip, split: f.split-skip, end: f.end-skip };
        }
        h.fields.resize(n,Field {});
        h.first = 0;
        h.bytes[..h.bytes.len-skip].move_from(h.bytes[skip..]);
        h.bytes.resize(h.bytes.len-skip,0);
    }
}

fn insert(h: Hpack&, name: const u8[:], value: const u8[:]) {
    let cost = name.len+value.len+32;
    evict(h,h.capacity-cost);
    if cost > h.capacity { return; }
    let start = h.bytes.len;
    h.bytes.append(name);
    h.bytes.append(value);
    h.fields.push(Field { start: start, split: start+name.len, end: h.bytes.len });
    h.size += cost;
}

fn write_int(out: u8[>..]&, width: u8, mask: u8, value: i64) {
    let max = ((1 as i64) << width)-1;
    if value < max { out.push(mask | (value as u8)); return; }
    out.push(mask | (max as u8));
    var n = value-max;
    while n >= 128 {
        out.push(128 | ((n & 127) as u8));
        n >>= 7;
    }
    out.push(n as u8);
}

// -1 denotes a truncated or out-of-range integer. As in the Rust host,
// allow up to five continuation octets and a decoded value of u32::MAX.
fn read_int(data: const u8[:], p: i64&, width: u8) -> i64 {
    if p >= data.len || width == 0 || width > 8 { return -1; }
    let max = ((1 as i64) << width)-1;
    var n = (data[p] as i64) & max;
    p += 1;
    if n < max { return n; }
    for i in 5 {
        if p >= data.len { return -1; }
        let b = data[p];
        p += 1;
        n += ((b & 127) as i64) << (7*i);
        if n > 4294967295 { return -1; }
        if b < 128 { return n; }
    }
    return -1;
}

fn read_literal(h: Hpack&, data: const u8[:], p: i64&, out: u8[>..]&, limit: i64) -> i64 {
    if p >= data.len { return COMPRESSION_ERROR; }
    let compressed = data[p] >= 128;
    let n = read_int(data,p,7);
    if n < 0 || n > data.len-p { return COMPRESSION_ERROR; }
    let raw = data[p..p+n];
    p += n;
    if compressed { return huffman_decode(h.tree,raw,out,limit); }
    if n > limit { return ENHANCE_YOUR_CALM; }
    out.append(raw);
    return 0;
}

// A smaller acknowledged maximum must be signalled by the peer at the
// beginning of the next block. In-flight blocks can still use the old table.
fn acknowledge_capacity(h: Hpack&, limit: i64) {
    if limit < h.capacity && (h.required < 0 || limit < h.required) { h.required = limit; }
    h.maximum = limit;
}

fn decode_block(h: Hpack&, data: const u8[:], out: Headers&) -> i64 {
    clear_headers(out);
    var p: i64 = 0;
    var updates: i64 = 0;
    while p < data.len {
        let b = data[p];
        if (b & 0xe0) == 0x20 {
            updates += 1;
            if out.fields.len > 0 || updates > 8 { return COMPRESSION_ERROR; }
            let limit = read_int(data,p,5);
            if limit < 0 || limit > h.maximum { return COMPRESSION_ERROR; }
            if limit <= h.required { h.required = -1; }
            h.capacity = limit;
            evict(h,limit);
            continue;
        }
        if h.required >= 0 { return COMPRESSION_ERROR; }
        let full = b >= 128;
        let save = !full && b >= 64;
        let index = read_int(data,p,if full { 7 } else if save { 6 } else { 4 });
        if index < 0 || index > dynamic_count(h)+61 || (full && index == 0) { return COMPRESSION_ERROR; }
        let start = out.bytes.len;
        let budget = h.list_limit-32*(out.fields.len+1);
        if full {
            let name,value = indexed(h,index);
            if name.len+value.len > budget-start { return ENHANCE_YOUR_CALM; }
            add_field(out,name,value);
            continue;
        }
        if index == 0 {
            let e = read_literal(h,data,p,out.bytes,budget-start);
            if e != 0 { return e; }
        } else {
            let name,_ = indexed(h,index);
            out.bytes.append(name);
        }
        let split = out.bytes.len;
        let e = read_literal(h,data,p,out.bytes,budget-split);
        if e != 0 { return e; }
        if out.bytes.len > budget { return ENHANCE_YOUR_CALM; }
        out.fields.push(Field { start: start, split: split, end: out.bytes.len });
        if save { insert(h,out.bytes[start..split],out.bytes[split..]); }
    }
    return if h.required >= 0 { COMPRESSION_ERROR } else { 0 };
}

fn write_literal(out: u8[>..]&, value: const u8[:], compress: bool) {
    if compress {
        let n = huffman_size(value);
        if n < value.len {
            write_int(out,7,128,n);
            huffman_encode(value,out);
            return;
        }
    }
    write_int(out,7,0,value.len);
    out.append(value);
}

fn set_encoder_capacity(h: Hpack&, limit: i64) {
    if h.pending_min < 0 { h.pending_min = h.capacity; }
    if limit < h.pending_min { h.pending_min = limit; }
    h.maximum = limit;
    h.capacity = limit;
    evict(h,limit);
}

fn encode_block(h: Hpack&, fields: const Headers&, out: u8[>..]&) {
    if h.pending_min >= 0 {
        if h.pending_min < h.capacity { write_int(out,5,32,h.pending_min); }
        write_int(out,5,32,h.capacity);
        h.pending_min = -1;
    }
    for j in fields.fields.len {
        let name,value = field_at(fields,j);
        let sensitive = name == "authorization" || name == "proxy-authorization";
        var key: i64 = 0;
        var exact: i64 = 0;
        for i in 1..62+dynamic_count(h) {
            let k,v = indexed(h,i);
            if k != name { continue; }
            if key == 0 { key = i; }
            if v == value { key = i; exact = i; break; }
        }
        if !sensitive && exact > 0 {
            write_int(out,7,128,exact);
            continue;
        }
        let save = !sensitive && name.len+value.len+32 <= h.capacity;
        if save { write_int(out,6,64,key); }
        else { write_int(out,4,if sensitive { 16 } else { 0 },key); }
        if key == 0 { write_literal(out,name,h.use_huffman); }
        write_literal(out,value,h.use_huffman);
        if save { insert(h,name,value); }
    }
}
