import std;
import types.types;
import types.error;
import runtime.store;
import runtime.rollback;

let PAGE: u64 = 65536;

fn ok(e: wtype::Error) {
    assert(wtype::err_is_ok(e));
}

// Reserve the first slot for the dense backing. The subsequent memories
// exercise sparse storage even for a single small aligned page.
fn sparse(s: wrt::Store&, size: u64) -> u32 {
    // These backing-store cases use one guest page per byte, up to 4 GiB.
    s.limits.max_memory_pages = s.limits.max_memory_bytes;
    if s.mems.len == 0 {
        let _,e = wrt::mem_alloc(s,wtype::MemoryType {});
        ok(e);
    }
    let id,e = wrt::mem_alloc(s,wtype::MemoryType {
        limits: wtype::Limits {min: size,..},page_size_log2: 0,..});
    ok(e);
    return id;
}

fn grow(s: wrt::Store&, id: u32, length: u64) {
    let n = s.mems[id].byte_len;
    let prev,success = wrt::mem_grow(s,id,length-n);
    assert(success && prev == n && s.mems[id].byte_len == length);
}

fn check(s: const wrt::Store&, id: u32, at: u64, expected: const u8[:]) {
    var got: u8[>..] = [];
    ok(wrt::mem_read_slice(s,id,at,expected.len as u64,got));
    assert(got == expected);
}

fn partial() {
    var s = wrt::Store {};
    let id = sparse(s,1);
    wrt::mem_write_u8(s,id,0,7);
    print("one byte backing ",s.mem_chunks.len);
    assert(s.mem_chunks.len == 1);
    grow(s,id,10);
    assert(s.mem_chunks.len == 10);
    check(s,id,0,[7,0,0,0,0,0,0,0,0,0]);
    wrt::mem_write_u8(s,id,9,8);
    grow(s,id,PAGE+3);
    assert(s.mem_chunks.len == PAGE);
    wrt::mem_write_u8(s,id,PAGE+2,9);
    assert(s.mem_chunks.len == PAGE+3);
    check(s,id,8,[0,8,0]);
    check(s,id,PAGE,[0,0,9]);
}

fn small_grows() {
    var s = wrt::Store {};
    let id = sparse(s,1);
    wrt::mem_write_u8(s,id,0,1);
    var changes: i64 = 0;
    for n in 2..65537 {
        let old = s.mem_chunks.len;
        grow(s,id,n as u64);
        wrt::mem_write_u8(s,id,(n-1) as u64,(n%251) as u8);
        if s.mem_chunks.len != old { changes += 1; }
        assert(s.mem_chunks.len >= n && s.mem_chunks.len <= n*2);
    }
    assert(changes <= 17);
    check(s,id,0,[1]);
    check(s,id,PAGE-1,[(PAGE%251) as u8]);
    let b = sparse(s,3);
    ok(wrt::mem_write_slice(s,b,0,[5,5,5]));
    grow(s,b,4);
    grow(s,b,6);
    check(s,b,0,[5,5,5,0,0,0]);
    print("one-byte growth capacity changes ",changes);
}

fn zeros() {
    var s = wrt::Store {};
    let id = sparse(s,4*PAGE);
    ok(wrt::mem_store_u32(s,id,0,0));
    ok(wrt::mem_store_u64(s,id,PAGE+8,0));
    print("unchanged zero word backing ",s.mem_chunks.len);
    assert(s.mem_chunks.len == 0);
    var data: u8[>..] = [];
    data.resize(131072,0);
    ok(wrt::mem_write_slice(s,id,PAGE/2,data));
    ok(wrt::mem_fill(s,id,0,0,4*PAGE));
    ok(wrt::mem_copy(s,id,2*PAGE,id,0,2*PAGE));
    assert(s.mem_chunks.len == 0);
    wrt::mem_write_u8(s,id,10,3);
    ok(wrt::mem_copy(s,id,2*PAGE,id,0,PAGE));
    assert(s.mem_chunks.len == 2*PAGE);
    check(s,id,2*PAGE+10,[3]);
    ok(wrt::mem_store_u32(s,id,2*PAGE+10,0));
    check(s,id,2*PAGE+10,[0]);
    ok(wrt::mem_write_slice(s,id,PAGE+1,[5,5,5,5]));
    ok(wrt::mem_fill(s,id,PAGE,0,2*PAGE));
    check(s,id,PAGE,[0,0,0,0,0,0,0,0]);
    ok(wrt::mem_fill(s,id,3,7,PAGE));
    check(s,id,0,[0,0,0,7,7]);
    check(s,id,PAGE+1,[7,7,0]);
}

fn edges() {
    var s = wrt::Store {};
    let id = sparse(s,4<<30);
    check(s,id,(4<<30)-8,[0,0,0,0,0,0,0,0]);
    assert(s.mem_chunks.len == 0);
    var t = wrt::Store {};
    for length in [0,65536] {
        let end = length as u64;
        let m = sparse(t,end);
        let empty: u8[0] = [];
        check(t,m,end,empty);
        ok(wrt::mem_write_slice(t,m,end,empty));
        ok(wrt::mem_fill(t,m,end,9,0));
        ok(wrt::mem_copy(t,m,0,m,end,0));
    }
    assert(t.mem_chunks.len == 0);
    let b = sparse(t,4);
    let _,success = wrt::mem_grow(t,b,0xffffffffffffffff);
    assert(!success && t.mems[b].byte_len == 4);
    check(t,b,0,[0,0,0,0]);
    ok(wrt::mem_write_slice(t,b,0,[1,2,3,4]));
    grow(t,b,5);
    check(t,b,0,[1,2,3,4,0]);
    let _,bad = wrt::mem_load_u8(t,b,5);
    assert(bad.trap_code == wtype::TrapCode.MemoryOutOfBounds);
}

fn spanning() {
    var s = wrt::Store {};
    let id = sparse(s,3*PAGE);
    ok(wrt::mem_write_slice(s,id,5,[1,2,3]));
    check(s,id,4,[0,1,2,3,0]);
    ok(wrt::mem_write_slice(s,id,PAGE-2,[9,8,7,6]));
    check(s,id,PAGE-3,[0,9,8,7,6,0]);
    assert(s.mem_chunks.len == 2*PAGE);
    var data: u8[>..] = [];
    for i in 131082 { data.push((i%251+1) as u8); }
    ok(wrt::mem_write_slice(s,id,PAGE/2,data));
    check(s,id,PAGE/2,data);
    assert(s.mem_chunks.len == 3*PAGE);
    for i in 300 { data[i] = i as! u8; }
    ok(wrt::mem_write_slice(s,id,PAGE-100,data[..300]));
    ok(wrt::mem_copy(s,id,PAGE-99,id,PAGE-100,300));
    check(s,id,PAGE-99,data[..300]);
    ok(wrt::mem_write_slice(s,id,PAGE-100,data[..300]));
    ok(wrt::mem_copy(s,id,PAGE-100,id,PAGE-99,299));
    check(s,id,PAGE-100,data[1..300]);
}

fn bulk_spans() {
    var s = wrt::Store {};
    let id = sparse(s,3*PAGE+3);
    // Materialize the destination tail while copying backwards. The
    // absent middle page must clear old bytes without allocating zeros.
    ok(wrt::mem_write_slice(s,id,PAGE-2,[1,2]));
    ok(wrt::mem_write_slice(s,id,2*PAGE,[3,4,5]));
    ok(wrt::mem_copy(s,id,2*PAGE-2,id,PAGE-2,PAGE+5));
    check(s,id,2*PAGE-3,[0,1,2,0,0,0]);
    check(s,id,3*PAGE,[3,4,5]);
    assert(s.mem_chunks.len == 3*PAGE+3);
    ok(wrt::mem_fill(s,id,3*PAGE-2,0xff,5));
    check(s,id,3*PAGE-3,[0,255,255,255,255,255]);

    // The source is resident but this subrange contains only zeros.
    let other = sparse(s,PAGE+3);
    ok(wrt::mem_copy(s,other,2,id,0,PAGE-2));
    assert(wrt::mem_find_chunk(s,other,0) < 0);
    ok(wrt::mem_copy(s,other,PAGE-1,id,3*PAGE-1,4));
    check(s,other,PAGE-2,[0,255,255,255,255]);
}

fn growth() {
    var s = wrt::Store {};
    let id = sparse(s,10);
    ok(wrt::mem_fill(s,id,0,1,10));
    grow(s,id,PAGE+10);
    check(s,id,0,[1,1,1,1,1,1,1,1,1,1,0,0]);
    check(s,id,PAGE,[0,0,0,0,0,0,0,0,0,0]);
    let prev,success = wrt::mem_grow(s,id,0);
    assert(success && prev == PAGE+10);
}

fn dense() {
    var s = wrt::Store {};
    let id,e = wrt::mem_alloc(s,wtype::MemoryType {limits: wtype::Limits {min: 3,..},..});
    ok(e);
    assert(s.mems[id].is_flat0);
    ok(wrt::mem_write_slice(s,id,7,[1,2,3,4]));
    ok(wrt::mem_write_slice(s,id,2*PAGE-2,[9,8,7,6]));
    let data,err = wrt::mem_load_u32(s,id,2*PAGE-2);
    ok(err);
    assert(data == 0x06070809);
    ok(wrt::mem_store_u32(s,id,PAGE-2,0xddccbbaa));
    check(s,id,PAGE-2,[0xaa,0xbb,0xcc,0xdd]);
    ok(wrt::mem_copy(s,id,PAGE-1,id,PAGE-2,4));
    check(s,id,PAGE-2,[0xaa,0xaa,0xbb,0xcc,0xdd]);
    ok(wrt::mem_fill(s,id,101,0xfe,13));
    check(s,id,100,[0,254,254,254,254,254,254,254,254,254,254,254,254,254,0]);
    ok(wrt::mem_copy(s,id,104,id,100,12));
    check(s,id,103,[254,0,254,254,254,254,254,254,254,254,254,254,254,0]);
    ok(wrt::mem_fill(s,id,100,0x55,16));
    let _,first = wrt::mem_grow(s,id,1);
    assert(first && s.mems[id].is_flat0 && (s.fast_mem0.len as u64)*4 == 4*PAGE);
    check(s,id,3*PAGE,[0]);
    let _,second = wrt::mem_grow(s,id,1025-4);
    assert(second && !s.mems[id].is_flat0 && s.mem_pages.len == 3);
    check(s,id,100,[0x55,0x55,0x55,0x55]);
    check(s,id,7,[1,2,3,4]);
    check(s,id,PAGE-2,[0xaa,0xaa,0xbb,0xcc,0xdd]);
    check(s,id,2*PAGE-2,[9,8,7,6]);
    check(s,id,1024*PAGE,[0]);
}

// Interleave private and imported allocations, forcing a hash rebuild and
// moving a written full page twice as an earlier partial page grows.
fn interleaved() {
    var s = wrt::Store {};
    let a = sparse(s,3);
    let b = sparse(s,70*PAGE+7);
    ok(wrt::mem_write_slice(s,a,0,[1,2,3]));
    let cp = wrt::checkpoint(s);
    let private = sparse(s,4);
    ok(wrt::mem_write_slice(s,private,0,[11,12,13,14]));
    for j in 71 { wrt::mem_write_u8(s,b,(j as u64)*PAGE,(j+1) as u8); }
    grow(s,a,4);
    check(s,a,0,[1,2,3,0]);
    check(s,private,0,[11,12,13,14]);
    grow(s,a,PAGE+1);
    check(s,a,PAGE-1,[0,0]);
    check(s,private,0,[11,12,13,14]);
    wrt::retire_memories(s,cp);
    assert(s.mem_chunks.len == 71*PAGE+7 && s.mem_pages.len == 72);
    for j in 71 { check(s,b,(j as u64)*PAGE,[(j+1) as u8]); }
    let fresh = sparse(s,4);
    assert(fresh == private);
    check(s,fresh,0,[0,0,0,0]);
    grow(s,b,70*PAGE+14);
    check(s,b,70*PAGE+6,[0,0,0,0,0,0,0,0]);
    print("dense demotion, sparse growth, overlapping copies and rollback passed");
}

fn read_ranges() {
    var s = wrt::Store {};
    let flat,e = wrt::mem_alloc(s,wtype::MemoryType {limits: wtype::Limits {min: 3,..},..});
    ok(e);
    let other = sparse(s,3*PAGE);
    for id in [flat,other] {
        let start = PAGE-8;
        ok(wrt::mem_write_slice(s,id,start,"abcdefghijklmnop"));
        for offset in 4 {
            for n in 13 {
                var out: u8[>..] = [99];
                ok(wrt::mem_read_slice(s,id,start+(offset as u64),n as u64,out));
                assert(out.len == n+1 && out[0] == 99);
                for i in n { assert(out[i+1] == (97+offset+i) as u8); }
            }
        }
        let pages = s.mem_pages.len;
        check(s,id,2*PAGE-1,[0,0,0,0,0]);
        check(s,id,3*PAGE,[]);
        var out: u8[>..] = [7];
        let err = wrt::mem_read_slice(s,id,3*PAGE-1,2,out);
        assert(!wtype::err_is_ok(err) && out.len == 1 && s.mem_pages.len == pages);
    }
}

fn main() {
    read_ranges();
    edges();
    spanning();
    bulk_spans();
    partial();
    zeros();
    small_grows();
    growth();
    dense();
    interleaved();
}
