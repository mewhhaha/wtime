
// The CLI reads one module, including from pipes and files with unknown
// length. Check regular files before allocation and cap reads on the same
// descriptor even if the file grows between fstat and read.
export fn wt_cli_input(ptr: i64, len: i64, limit: i64, control: i64) -> i64 {
    let fd = cli_open(ptr,len);
    if fd < 0 { return fd; }
    var stat: i64[18] = [0; 18];
    if sys_fstat(fd,stat) == 0 && (stat[3]&0xf000) == 0x8000 {
        if stat[6] > limit {
            let _ = sys_close(fd);
            return -27; // EFBIG
        }
        if stat[6] > 4096 {
            let cap = (stat[6] + 4096) & -4096;
            let buf = alloc_buffer(cap);
            if buf > 0 {
                var total: i64 = 0;
                while total <= limit {
                    let left = limit - total + 1;
                    let room = cap - total;
                    if room == 0 {
                        append_buffer(control, buf, total);
                        let _ = free_buffer(buf, cap);
                        var tail: u8[4096] = [0; 4096];
                        while total <= limit {
                            let rem = limit - total + 1;
                            let n = sys_read(fd, tail[..if rem < tail.len { rem } else { tail.len }]);
                            if n == -4 { continue; }
                            if n <= 0 { let _ = sys_close(fd); return if n < 0 { n } else { total }; }
                            total += n;
                            if total > limit { let _ = sys_close(fd); return -27; }
                            guest_append(control, tail[..n]);
                        }
                        let _ = sys_close(fd);
                        return -27;
                    }
                    let want = if left < room { left } else { room };
                    let n = read_buffer(fd, buf + total, want);
                    if n == -4 { continue; }
                    if n <= 0 {
                        if n == 0 && total > 0 { append_buffer(control, buf, total); }
                        let _ = free_buffer(buf, cap);
                        let _ = sys_close(fd);
                        return if n < 0 { n } else { total };
                    }
                    total += n;
                    if total > limit {
                        let _ = free_buffer(buf, cap);
                        let _ = sys_close(fd);
                        return -27;
                    }
                }
                let _ = free_buffer(buf, cap);
                let _ = sys_close(fd);
                return -27;
            }
        }
    }
    // The host support module has one page, shared with the activation
    // stack. Leave space for the scoped resolver's path buffers.
    var data: u8[4096] = [0; 4096];
    var total: i64 = 0;
    while total <= limit {
        let left = limit-total+1;
        let n = sys_read(fd,data[..if left < data.len { left } else { data.len }]);
        if n == -4 { continue; }
        if n <= 0 {
            let _ = sys_close(fd);
            return if n < 0 { n } else { total };
        }
        total += n;
        if total > limit { break; }
        guest_append(control,data[..n]);
    }
    let _ = sys_close(fd);
    return -27;
}
