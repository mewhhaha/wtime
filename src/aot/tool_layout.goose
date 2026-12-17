namespace waot;

fn tool_patch(out: u8[>..]&, pos: i64, v: i64) {
    for k in 4 { out[pos+k] = ((v as! u64) >> (8*k)) as! u8; }
}
