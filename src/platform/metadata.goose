namespace wwasi;

// Private adapters use the same word offsets as the Linux file host.
// Populate only fields consumed by Preview 1 and component descriptors.
fn file_word(out: u8[:], pos: i64, n: u64, size: i64 = 8) {
    for k in size { out[pos+k] = (n >> (8*k)) as! u8; }
}

fn file_record(out: u8[:], inode: u64, next: u64, kind: u8, name: const u8[:]) -> i64 {
    let n = 20+name.len;
    if n > out.len { return -36; }
    file_word(out,0,inode);
    file_word(out,8,next);
    file_word(out,16,n as u64,2);
    out[18] = kind;
    out[19..19+name.len].move_from(name);
    out[19+name.len] = 0;
    return n;
}
