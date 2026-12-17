
// Store ABI 5 is linked only into trusted runtime and embedding tools.
// The public compiler's process support has no native loader.
extern fn store_cpu_mask() -> i64;
extern fn store_switch(state: i64, resume: i64) -> i64;
extern fn store_get_desc(entry: i64, desc: i64);
extern fn store_protect(base: i64, size: i64, mode: i64) -> i64;
extern fn store_address(offset: i64) -> i64;
extern fn store_copy(dest: i64, src: i64, size: i64);

export fn wt_store_cpu() -> i64 { return store_cpu_mask(); }

export fn wt_store_image(ptr: i64, size: i64, desc: i64, n: i64, rx: i64, end: i64, entry: i64) -> i64 {
    if n != 96 || rx < 4096 || (rx&4095) != 0 || entry < rx || entry >= end || end > size { return -22; }
    guest_check(ptr,size);
    guest_check(desc,n);
    let base = alloc_buffer(size);
    if base <= 0 { return base; }
    store_copy(base,store_address(ptr),size);
    if store_protect(base,size,1) != 0 || store_protect(base+rx,end-rx,5) != 0 {
        let _ = free_buffer(base,size);
        return -13;
    }
    store_get_desc(base+entry,store_address(desc));
    return base;
}

export fn wt_store_heap(size: i64) -> i64 { return alloc_buffer(size); }
export fn wt_store_release(base: i64, size: i64) -> i64 { return free_buffer(base,size); }

export fn wt_store_frame(ptr: i64, n: i64) -> i64 {
    guest_check(ptr,n);
    return store_address(ptr);
}

export fn wt_store_sync(ptr: i64, words: i64, addr: i64, write: i64) -> i64 {
    if words < 0 || words > 1073741824 { return -22; }
    guest_check(ptr,words*4);
    if write == 0 { store_copy(store_address(ptr),addr,words*4); }
    else { store_copy(addr,store_address(ptr),words*4); }
    return 0;
}

export fn wt_store_sync_page(ptr: i64, bytes: i64, addr: i64, write: i64) -> i64 {
    if bytes < 0 || bytes > 65536 { return -22; }
    guest_check(ptr,bytes);
    if write == 0 { store_copy(store_address(ptr),addr,bytes); }
    else { store_copy(addr,store_address(ptr),bytes); }
    return 0;
}
