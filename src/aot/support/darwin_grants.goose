
extern fn sys_fd_path(fd: i64, buf: u8[:]) -> i64;
extern fn sys_fstatat(fd: i64, name: u8[256]&, stat: i64[18]&, flags: i64) -> i64;
extern fn sys_readlinkat(fd: i64, name: u8[4096]&, buf: u8[:]) -> i64;

let DIRENT_NAME: i64 = 21;

// Resolve each granted directory through its pinned fd. Use its absolute
// name only to choose the relative suffix for the confined lookup.
fn descriptor_path(fd: i64, buf: u8[:]) -> i64 {
    if buf.len < 4096 || sys_fd_path(fd, buf) < 0 { return -1; }
    var n: i64 = 0;
    while n < buf.len && buf[n] != 0 { n += 1; }
    return if n == 0 || n == buf.len { -1 } else { n };
}

fn is_directory(fd: i64, relative: u8[4096]&) -> bool {
    var how: i64[3] = [0x290000, 0, 8]; // O_PATH | O_DIRECTORY | O_CLOEXEC, RESOLVE_BENEATH
    let dir = sys_openat2(fd, relative, how, 24);
    return dir >= 0 && sys_close(dir) == 0;
}

// Expand links relative to the grant, one component at a time. Reject
// absolute targets and any ".." that would climb above the grant. With
// nofollow, also reject a link in the final component, as O_NOFOLLOW does.
fn expand_links(fd: i64, relative: u8[4096]&, nofollow: bool) -> bool {
    var rest: u8[4096] = relative;
    var link: u8[4096] = [0; 4096];
    var size: i64 = 0;
    var pos: i64 = 0;
    var links: i64 = 0;
    while true {
        while rest[pos] == '/' { pos += 1; }
        if rest[pos] == 0 { break; }
        let start = pos;
        while rest[pos] != '/' && rest[pos] != 0 { pos += 1; }
        let len = pos - start;
        if len == 1 && rest[start] == '.' { continue; }
        if len == 2 && rest[start] == '.' && rest[start + 1] == '.' {
            if size == 0 { return false; }
            while size > 0 && relative[size - 1] != '/' { size -= 1; }
            if size > 0 { size -= 1; }
            continue;
        }
        let parent = size;
        if size + len + 2 > relative.len { return false; }
        if size > 0 { relative[size] = '/'; size += 1; }
        for i in len { relative[size + i] = rest[start + i]; }
        size += len;
        relative[size] = 0;
        let n = sys_readlinkat(fd, relative, link);
        if n <= 0 {
            // A later "." or ".." must not hide a missing directory.
            if rest[pos] == '/' && !is_directory(fd, relative) { return false; }
            continue;
        }
        if nofollow && rest[pos] == 0 { return false; }
        links += 1;
        if links > 40 || link[0] == '/' { return false; }
        // Continue with the target followed by the unread components.
        var end = pos;
        while rest[end] != 0 { end += 1; }
        let tail = end - pos;
        if n + tail + 1 > link.len { return false; }
        for i in tail + 1 { link[n + i] = rest[pos + i]; }
        rest = link;
        pos = 0;
        size = parent;
    }
    if size == 0 { relative[0] = '.'; size = 1; }
    relative[size] = 0;
    return true;
}

// Darwin has no RESOLVE_BENEATH on every supported release. Every open
// refuses links in any component, so a concurrent rename cannot redirect
// an expanded name out of the grant. The caller already rejects "..".
fn open_beneath(fd: i64, relative: u8[4096]&, how: i64[3]&) -> i64 {
    for _ in 8 {
        let opened = sys_openat2(fd, relative, how, 24);
        if opened != -40 { return opened; }
        if !expand_links(fd, relative, (how[0] & 0x20000) != 0) { return -1; }
    }
    return -1;
}

// Every Darwin open of a file needs permission to read, write or execute
// it, so ask its directory instead. The name itself must not be a link: one
// that appears after the expansion starts another attempt.
fn mode_beneath(fd: i64, relative: u8[4096]&) -> i64 {
    var name: u8[256] = [0; 256];
    var stat: i64[18] = [0; 18];
    for _ in 8 {
        if !expand_links(fd, relative, false) { return -1; }
        var start: i64 = 0;
        var end: i64 = 0;
        while relative[end] != 0 {
            end += 1;
            if relative[end - 1] == '/' { start = end; }
        }
        if end - start >= name.len { return -1; }
        for i in end - start { name[i] = relative[start + i]; }
        name[end - start] = 0;
        var dir = fd;
        if start > 0 {
            var how: i64[3] = [0x290000, 0, 8]; // O_PATH | O_DIRECTORY | O_CLOEXEC, RESOLVE_BENEATH
            relative[start - 1] = 0;
            dir = sys_openat2(fd, relative, how, 24);
            relative[start - 1] = '/';
            if dir == -40 { continue; }
            if dir < 0 { return -1; }
        }
        let rc = sys_fstatat(dir, name, stat, 256); // AT_SYMLINK_NOFOLLOW
        if start > 0 { let _ = sys_close(dir); }
        if rc != 0 { return -1; }
        if (stat[3] & 0xf000) != 0xa000 { return stat[3] & 0xffff; }
    }
    return -1;
}

fn path_mode(ptr: i64, len: i64, directory: bool) -> i64 {
    var path: u8[4096] = [0; 4096];
    var relative: u8[4096] = [0; 4096];
    let n = normalize(ptr, len, directory, path);
    if n < 0 { return -1; }
    for i in 32 {
        let fd = grant_fd(i);
        if fd < 0 { break; }
        if !below_grant(fd, path, n, false, relative) { continue; }
        let mode = mode_beneath(fd, relative);
        if mode >= 0 { return mode; }
    }
    return -1;
}
