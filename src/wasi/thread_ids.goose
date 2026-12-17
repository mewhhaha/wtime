namespace wwasi;

// WASI threads reserves zero and only accepts positive 29-bit IDs.
// The caller holds its registry lock from selection through publication.
const THREAD_ID_MAX: u64 = 0x1fffffff;

fn choose_thread_id<InUse>(last: u64, active: u64, maximum: u64) -> u64 {
    if active >= maximum { return 0; }
    var id = last;
    // At most active candidates can be occupied.
    for i in (active+1) as i64 {
        id = if id >= maximum { 1 } else { id+1 };
        if !InUse(id) { return id; }
    }
    return 0;
}
