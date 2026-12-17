
extern fn store_reserve(size: i64) -> i64;
extern fn tool_timer(word: i64, timeout: i64) -> i64;

export fn wt_store_enter(ptr: i64, n: i64, resume: i64) -> i64 {
    if n < 512 || (resume & -66) != 0 { return -22; }
    guest_check(ptr,n);
    return store_switch(store_address(ptr),(resume&1) | ((resume&64)>>5));
}

// Start with inaccessible pages. Committing only the live prefix avoids
// charging the Windows commit limit for an entire 4 GiB reservation.
export fn wt_store_memory(base: i64, size: i64) -> i64 {
    if size < 0 || size > 4294967296 { return -22; }
    let span: i64 = 4328521728;
    var addr = base;
    if addr == 0 {
        addr = store_reserve(span);
        if addr <= 0 { return addr; }
    }
    if size > 0 && store_protect(addr,size,3) != 0 {
        if base == 0 { let _ = free_buffer(addr,span); }
        return -12;
    }
    return addr;
}

// Without a guarantee of freshly zeroed pages, the common pool frees
// the whole reservation instead of lending it to a second instance.
export fn wt_store_discard(base: i64, size: i64) -> i64 { return -38; }
export fn wt_store_recycle(base: i64) -> i64 { return -38; }

export fn wt_store_timer(timeout: i64) -> i64 {
    if timeout < 0 { return -22; }
    let word = alloc_buffer(65536);
    if word <= 0 { return word; }
    if tool_timer(word,timeout) < 0 {
        let _ = free_buffer(word,65536);
        return -5;
    }
    return word;
}
