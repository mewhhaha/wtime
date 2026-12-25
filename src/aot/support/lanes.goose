
// Ordered maps borrow an immutable input from the calling instance until
// all workers have joined. Only the private linker exposes these imports.
// The queue is followed by one 64-bit result per input position.
const MAP_HEADER: i64 = 40;

export fn wt_map_open(src: i64, size: i64, count: i64, batch: i64) -> i64 {
    if count < 1 || count > 0x7fffffff || batch < 1 || batch > 64 || size < 0 { return -22; }
    guest_check(src,size);
    let queue = alloc_buffer(MAP_HEADER+count*8);
    if queue <= 0 { return queue; }
    buffer_set(queue+8,batch);
    buffer_set(queue+16,count);
    buffer_set(queue+24,store_address(src));
    buffer_set(queue+32,size);
    return queue;
}

export fn wt_map_input(control: i64, queue: i64) -> i64 {
    let n = buffer_get(queue+32);
    if n < 0 { return -22; }
    if n > 0 { append_buffer(control, buffer_get(queue+24), n); }
    return n;
}

// Publish a completed batch and claim the next range. The ranges do
// not overlap, so only advancing the cursor requires an atomic update.
export fn wt_map_next(src: i64, len: i64, queue: i64, start: i64) -> i64 {
    let batch = buffer_get(queue+8);
    let count = buffer_get(queue+16);
    if start >= 0 {
        if start >= count || len != batch { return -2; }
        let n = if count-start < batch { count-start } else { batch };
        guest_check(src,n*8);
        store_copy(queue+MAP_HEADER+start*8,store_address(src),n*8);
    }
    var cursor = buffer_get(queue);
    while cursor < count {
        let seen = buffer_cas(queue,cursor as u64,(cursor+batch) as u64) as i64;
        if seen == cursor { return cursor; }
        cursor = seen;
    }
    return -1;
}

export fn wt_map_close(dst: i64, len: i64, queue: i64) -> i64 {
    let count = buffer_get(queue+16);
    if len == count {
        guest_check(dst,len*8);
        store_copy(store_address(dst),queue+MAP_HEADER,len*8);
    }
    let rc = free_buffer(queue,MAP_HEADER+count*8);
    return if len == count { rc } else { -22 };
}

// Variable-length byte blob exchange for parallel workers. Each worker owns a
// disjoint slot; raw buffer addresses never cross the guest boundary.
const BLOB_HEADER: i64 = 32;

export fn wt_blob_open(src: i64, size: i64, count: i64) -> i64 {
    if count < 1 || count > 256 || size < 0 { return -22; }
    guest_check(src, size);
    let h = alloc_buffer(BLOB_HEADER + count * 16);
    if h <= 0 { return h; }
    buffer_set(h, count);
    buffer_set(h + 8, store_address(src));
    buffer_set(h + 16, size);
    return h;
}

export fn wt_blob_input(control: i64, h: i64) -> i64 {
    let n = buffer_get(h + 16);
    if n < 0 { return -22; }
    if n > 0 { append_buffer(control, buffer_get(h + 8), n); }
    return n;
}

export fn wt_blob_put(src: i64, size: i64, h: i64, slot: i64) -> i64 {
    let count = buffer_get(h);
    if slot < 0 || slot >= count || size < 0 { return -22; }
    guest_check(src, size);
    let entry = h + BLOB_HEADER + slot * 16;
    if size == 0 {
        buffer_set(entry, 0);
        buffer_set(entry + 8, 0);
        return 0;
    }
    let cap = (size + 4095) & -4096;
    let buf = alloc_buffer(cap);
    if buf <= 0 { return -12; }
    store_copy(buf, store_address(src), size);
    buffer_set(entry, buf);
    buffer_set(entry + 8, size);
    return 0;
}

export fn wt_blob_take(control: i64, h: i64, slot: i64) -> i64 {
    let count = buffer_get(h);
    if slot < 0 || slot >= count { return -22; }
    let entry = h + BLOB_HEADER + slot * 16;
    let buf = buffer_get(entry);
    let size = buffer_get(entry + 8);
    if buf > 0 && size > 0 {
        append_buffer(control, buf, size);
        let _ = free_buffer(buf, (size + 4095) & -4096);
    }
    buffer_set(entry, 0);
    buffer_set(entry + 8, 0);
    return size;
}

export fn wt_blob_close(h: i64) -> i64 {
    let count = buffer_get(h);
    for i in 0..count {
        let entry = h + BLOB_HEADER + i * 16;
        let buf = buffer_get(entry);
        let size = buffer_get(entry + 8);
        if buf > 0 && size > 0 {
            let _ = free_buffer(buf, (size + 4095) & -4096);
        }
    }
    return free_buffer(h, BLOB_HEADER + count * 16);
}
