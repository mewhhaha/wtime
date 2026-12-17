namespace wwasi;

// The previous bootstrap runtime can write inherited streams but does not
// expose readiness, so never issue a speculative blocking read.
fn stdio_poll(mask: i64, timeout_ms: i64) -> i64 {
    let _ = timeout_ms;
    if (mask & 1) != 0 { return -38; }
    return mask & 6;
}

fn stdio_read(data: u8[:]) -> i64 {
    let _ = data;
    return -38;
}

fn stdio_terminal(fd: i64) -> bool {
    let _ = fd;
    return false;
}
