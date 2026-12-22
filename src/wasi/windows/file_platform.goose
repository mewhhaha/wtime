namespace wwasi;

import std;
import binary;
import platform.call;
import platform.files;
import platform.metadata;
import decode.reader;

// The trusted tool opens the original preopen by name. All guest paths
// use NtCreateFile with a RootDirectory and exactly one component.
fn platform_name(part: const u8[:]) -> i64 {
    if part.len == 0 { return -22; }
    if !wdec::is_valid_utf8(part) { return -22; }
    var stem: u8[>..] = [];
    var extension = false;
    for c in part {
        if c < 32 || c == ':' || c == '<' || c == '>' || c == 34 || c == '|' ||
            c == '?' || c == '*' || c == '/' || c == 92 { return -22; }
        if c == '.' { extension = true; }
        if !extension { stem.push(if c >= 'a' && c <= 'z' { c-32 } else { c }); }
    }
    var n = stem.len;
    while n > 0 && stem[n-1] == ' ' { n -= 1; }
    let base = stem[..n];
    if base == "CON" || base == "PRN" || base == "AUX" || base == "NUL" ||
        base == "CONIN$" || base == "CONOUT$" { return -22; }
    if n > 3 && (base[..3] == "COM" || base[..3] == "LPT") {
        if n == 4 && base[3] >= '1' && base[3] <= '9' { return -22; }
        if n == 5 && base[3] == 194 && (base[4] == 185 || base[4] == 178 || base[4] == 179) { return -22; }
    }
    return 0;
}

fn win_wide(out: u8[>..]&, text: const u8[:]) {
    each_utf8(text) { cp =>
        if cp < 65536 { binary::write_u16le(out,cp as u16); }
        else {
            binary::write_u16le(out,(0xd800+((cp-65536)>>10)) as u16);
            binary::write_u16le(out,(0xdc00+(cp&1023)) as u16);
        }
    };
}

fn win_utf8(out: u8[>..]&, text: const u8[:]) -> bool {
    if (text.len&1) != 0 { return false; }
    var high: i64 = 0;
    for i in text.len/2 {
        let c = binary::u16le(text,2*i) as i64;
        if high != 0 {
            if c < 0xdc00 || c >= 0xe000 { return false; }
            push_utf8(out,65536+((high-0xd800)<<10)+c-0xdc00);
            high = 0;
        } else if c >= 0xd800 && c < 0xdc00 { high = c; }
        else if c == 0 || (c >= 0xdc00 && c < 0xe000) { return false; }
        else { push_utf8(out,c); }
    }
    return high == 0;
}

fn win_error(n: i64) -> i64 {
    if n == 2 || n == 3 || n == 15 || n == 1168 { return -2; }
    if n == 4 { return -24; }
    if n == 5 || n == 1314 { return -13; }
    if n == 6 { return -9; }
    if n == 17 { return -18; }
    if n == 19 { return -30; }
    if n == 32 || n == 33 { return -16; }
    if n == 50 || n == 1 { return -95; }
    if n == 80 || n == 183 { return -17; }
    if n == 87 || n == 123 || n == 4390 { return -22; }
    if n == 112 || n == 39 { return -28; }
    if n == 145 { return -39; }
    if n == 206 { return -36; }
    if n == 267 { return -20; }
    if n == 1921 { return -40; }
    return -5;
}

fn win_last() -> i64 { return win_error(wosapi::call(wosapi::WINDOWS_GetLastError) & 0xffffffff); }

fn nt_result(result: i64) -> i64 {
    let code = result & 0xffffffff;
    if code == 0 { return 0; }
    if code == 0xc00000ba { return -21; }
    if code == 0xc0000103 { return -20; }
    if code == 0xc0000101 { return -39; }
    if code == 0xc0000035 { return -17; }
    if code == 0xc0000034 || code == 0xc000003a { return -2; }
    return win_error(wosapi::call(wosapi::WINDOWS_RtlNtStatusToDosError,code)&0xffffffff);
}

// Byte arrays can start at any frame offset. Align native Windows
// structs (IO_STATUS_BLOCK, OBJECT_ATTRIBUTES, LARGE_INTEGER, HANDLE)
// to 8 bytes before passing them to ntdll / Win32 APIs.
fn win_align_off(raw: const u8[:]) -> i64 {
    return (8 - (wosapi::address(raw) & 7)) & 7;
}

fn win_info(fd: i64, data: u8[:]) -> i64 {
    if data.len < 52 { return -22; }
    if wosapi::call(wosapi::WINDOWS_GetFileInformationByHandle,fd,wosapi::address(data)) == 0 { return win_last(); }
    return 0;
}

fn native_preopen(path: const u8[:]) -> i64 {
    if !wdec::is_valid_utf8(path) { return -22; }
    for ch in path { if ch == 0 { return -22; } }
    var wide: u8[>..] = [];
    win_wide(wide,path);
    binary::write_u16le(wide,0);
    let fd = wosapi::call(wosapi::WINDOWS_CreateFileW,wosapi::address(wide),0x80000000,7,0,3,0x02000000);
    if fd == -1 { return win_last(); }
    var info_raw: u8[63] = [0;63];
    let off = win_align_off(info_raw);
    let info = info_raw[off..off+56];
    let rc = win_info(fd,info);
    if rc < 0 || (info[0]&16) == 0 {
        let _ = native_ctl(fd,0,0);
        return if rc < 0 { rc } else { -20 };
    }
    return fd;
}

fn nt_file(root: i64, part: const u8[:], access: i64, disposition: i64, options: i64, security: const u8[:] = []) -> i64 {
    var wide: u8[>..] = [];
    if part != "." { win_wide(wide,part); }
    if wide.len > 65532 { return -36; }
    let n = wide.len as u64;
    binary::write_u16le(wide,0);
    var raw: u8[95] = [0;95]; // 16 (name) + 48 (object) + 8 (handle) + 16 (status) + 7 (align)
    let off = win_align_off(raw);
    let name = raw[off..off+16];
    let object = raw[off+16..off+64];
    let handle = raw[off+64..off+72];
    let status = raw[off+72..off+88];
    file_word(name,0,n,2);
    file_word(name,2,n+2,2);
    file_word(name,8,wosapi::address(wide) as! u64);
    file_word(object,0,48,4);
    file_word(object,8,root as! u64);
    file_word(object,16,wosapi::address(name) as! u64);
    file_word(object,24,64,4);
    if security.len > 0 { file_word(object,32,wosapi::address(security) as! u64); }
    // SYNCHRONIZE, FILE_SYNCHRONOUS_IO_NONALERT, FILE_OPEN_REPARSE_POINT.
    let rc = nt_result(wosapi::call(wosapi::WINDOWS_NtCreateFile,wosapi::address(handle),access|0x100000,
        wosapi::address(object),wosapi::address(status),0,if (options&1) != 0 { 16 } else { 128 },
        7,disposition,options|0x200020,0,0));
    if rc < 0 { return rc; }
    return binary::u64le(handle,0) as! i64;
}

fn win_set(fd: i64, kind: i64, buf: const u8[:]) -> i64 {
    var raw: u8[23] = [0;23];
    let off = win_align_off(raw);
    let status = raw[off..off+16];
    return nt_result(wosapi::call(wosapi::WINDOWS_NtSetInformationFile,fd,wosapi::address(status),
        wosapi::address(buf),buf.len,kind));
}

fn win_get(fd: i64, kind: i64, buf: u8[:]) -> i64 {
    var raw: u8[23] = [0;23];
    let off = win_align_off(raw);
    let status = raw[off..off+16];
    return nt_result(wosapi::call(wosapi::WINDOWS_NtQueryInformationFile,fd,wosapi::address(status),
        wosapi::address(buf),buf.len,kind));
}

fn win_target(text: const u8[:]) -> i64 {
    if text.len == 0 || text[0] == '/' || text[0] == 92 || (text.len >= 2 && text[1] == ':') { return -1; }
    var start: i64 = 0;
    for i in text.len+1 {
        if i == text.len || text[i] == '/' || text[i] == 92 {
            let item = text[start..i];
            if item.len != 0 && item != "." && item != ".." {
                let rc = platform_name(item);
                if rc < 0 { return rc; }
            }
            start = i+1;
        }
    }
    return 0;
}

fn win_link(fd: i64, target: u8[>..]&) -> i64 {
    var raw: u8[16407] = [0;16407]; // 16384 (buf) + 16 (status) + 7 (align)
    let off = win_align_off(raw);
    let buf = raw[off..off+16384];
    let status = raw[off+16384..off+16400];
    let rc = nt_result(wosapi::call(wosapi::WINDOWS_NtFsControlFile,fd,0,0,0,wosapi::address(status),
        0x900a8,0,0,wosapi::address(buf),buf.len));
    if rc < 0 { return rc; }
    let count = binary::u64le(status,8);
    if count < 20 || count > 16384 || binary::u32le(buf,0) != 0xa000000c || binary::u32le(buf,16) != 1 { return -1; }
    let pos = 20+(binary::u16le(buf,8) as i64);
    let end = pos+(binary::u16le(buf,10) as i64);
    if end > (count as i64) || !win_utf8(target,buf[pos..end]) { return -22; }
    for i in target.len { if target[i] == 92 { target[i] = '/'; } }
    return win_target(target);
}

fn platform_link(base: i64, leaf: const u8[:], fd: i64, buf: u8[:]) -> i64 {
    let _ = base;
    let _ = leaf;
    var target: u8[>..] = [];
    let rc = win_link(fd,target);
    if rc < 0 { return rc; }
    if target.len > buf.len { return -36; }
    buf[..target.len].move_from(target);
    return target.len;
}

fn platform_open(dir: i64, part: const u8[:], flags: i64, target: u8[>..]&) -> i64 {
    let metadata = (flags&0x200000) != 0;
    let write = (flags&3) != 0;
    let directory = (flags&65536) != 0;
    var access: i64 = 0x80;
    if !metadata && (flags&3) != 1 { access |= 1; }
    if write { access |= 0x106; }
    let disposition: i64 = if (flags&64) == 0 { 1 } else if (flags&128) != 0 { 2 } else { 3 };
    // Defer truncation until the opened handle has been classified.
    let options: i64 = if (flags&0x1000) != 0 { 2 } else { 0 }; // FILE_WRITE_THROUGH
    let fd = nt_file(dir,part,access,disposition,options);
    if fd < 0 { return fd; }
    var info_raw: u8[63] = [0;63];
    let off = win_align_off(info_raw);
    let info = info_raw[off..off+56];
    var rc = win_info(fd,info);
    if rc == 0 {
        let attrs = binary::u32le(info,0);
        if (attrs&1024) != 0 {
            if (flags&0x20000) == 0 {
                rc = win_link(fd,target);
                if rc == 0 { rc = -40; }
            } else if !metadata { rc = -40; }
        } else if directory && (attrs&16) == 0 { rc = -20; }
        else if (attrs&16) != 0 && write { rc = -21; }
        else if (flags&512) != 0 { rc = native_ctl(fd,2,0); }
    }
    if rc < 0 { let _ = native_ctl(fd,0,0); return rc; }
    return fd;
}

fn win_duplicate(fd: i64) -> i64 {
    var raw: u8[15] = [0;15];
    let off = win_align_off(raw);
    let copy = raw[off..off+8];
    if wosapi::call(wosapi::WINDOWS_DuplicateHandle,-1,fd,-1,wosapi::address(copy),0,0,2) == 0 { return win_last(); }
    return binary::u64le(copy,0) as! i64;
}

fn native_ctl(fd: i64, op: i64, arg: i64) -> i64 {
    var raw: u8[31] = [0;31]; // 8 (word) + 16 (status) + 7 (align)
    let off = win_align_off(raw);
    let word = raw[off..off+8];
    let status = raw[off+8..off+24];
    if op == 0 {
        if fd >= wosapi::SOCKET_TAG && fd <= 0x7fffffff {
            let rc = wosapi::call(wosapi::WINDOWS_closesocket,fd-wosapi::SOCKET_TAG);
            let _ = wosapi::call(wosapi::WINDOWS_WSACleanup);
            return if (rc&0xffffffff) == 0 { 0 } else { -9 };
        }
        if wosapi::call(wosapi::WINDOWS_CloseHandle,fd) == 0 { return win_last(); }
        return 0;
    }
    if op == 1 { return win_duplicate(fd); }
    if op == 2 || op == 7 {
        if arg < 0 { return -22; }
        file_word(word,0,arg as u64);
        return win_set(fd,if op == 2 { 20 } else { 14 },word);
    }
    if op == 3 || op == 4 {
        return nt_result(wosapi::call(wosapi::WINDOWS_NtFlushBuffersFile,fd,wosapi::address(status)));
    }
    if op == 5 {
        // NtWriteFile takes the end-of-file sentinel for atomic append.
        return win_duplicate(fd);
    }
    if op == 6 {
        let rc = win_get(fd,14,word);
        if rc < 0 { return rc; }
        return binary::u64le(word,0) as! i64;
    }
    return -22;
}

let WIN_EPOCH: u64 = 116444736000000000;

fn win_stat(buf: u8[:], fd: i64) -> i64 {
    if buf.len < 144 { return -22; }
    var info_raw: u8[63] = [0;63];
    let off = win_align_off(info_raw);
    let info = info_raw[off..off+56];
    let rc = win_info(fd,info);
    if rc < 0 { return rc; }
    let attrs = binary::u32le(info,0);
    for i in 144 { buf[i] = 0; }
    file_word(buf,0,binary::u32le(info,28));
    file_word(buf,8,((binary::u32le(info,44) as u64)<<32)|binary::u32le(info,48));
    file_word(buf,16,binary::u32le(info,40));
    file_word(buf,24,if (attrs&1024) != 0 { 0xa000 } else if (attrs&16) != 0 { 0x4000 } else { 0x8000 });
    file_word(buf,48,((binary::u32le(info,32) as u64)<<32)|binary::u32le(info,36));
    for i in 3 {
        let time = binary::u64le(info,if i == 2 { 4 } else { 12+8*i });
        if time >= WIN_EPOCH {
            let ticks = time-WIN_EPOCH;
            file_word(buf,72+16*i,ticks/10000000);
            file_word(buf,80+16*i,(ticks%10000000)*100);
        }
    }
    return 144;
}

fn win_dir(buf: u8[:], fd: i64) -> i64 {
    var raw: u8[2071] = [0;2071]; // 2048 (data) + 16 (status) + 7 (align)
    let off = win_align_off(raw);
    let data = raw[off..off+2048];
    let status = raw[off+2048..off+2064];
    // FileIdBothDirectoryInformation, one entry per call. The handle
    // owns the cursor, including while a short guest buffer is retried.
    let result = wosapi::call(wosapi::WINDOWS_NtQueryDirectoryFile,fd,0,0,0,wosapi::address(status),
        wosapi::address(data),data.len,37,1,0,0)&0xffffffff;
    if result == 0x80000006 || result == 0xc000000f { return 0; }
    if result != 0 { return nt_result(result); }
    let end = 104+(binary::u32le(data,60) as i64);
    if end > data.len || (end as u64) > binary::u64le(status,8) { return -5; }
    var name: u8[>..] = [];
    if !win_utf8(name,data[104..end]) { return -22; }
    let attrs = binary::u32le(data,56);
    let kind: u8 = if (attrs&1024) != 0 { 10 } else if (attrs&16) != 0 { 4 } else { 8 };
    return file_record(buf,binary::u64le(data,96),0,kind,name);
}

fn native_read(buf: u8[:], fd: i64, offset: i64, op: i64) -> i64 {
    if op == 3 { return win_stat(buf,fd); }
    if op == 1 { return win_dir(buf,fd); }
    if op != 0 || offset < 0 || buf.len > 0xffffffff { return -22; }
    var raw: u8[31] = [0;31]; // 8 (pos) + 16 (status) + 7 (align)
    let off = win_align_off(raw);
    let pos = raw[off..off+8];
    let status = raw[off+8..off+24];
    file_word(pos,0,offset as u64);
    let rc = wosapi::call(wosapi::WINDOWS_NtReadFile,fd,0,0,0,wosapi::address(status),
        wosapi::address(buf),buf.len,wosapi::address(pos),0)&0xffffffff;
    if rc == 0xc0000011 { return 0; }
    if rc != 0 { return nt_result(rc); }
    return binary::u64le(status,8) as! i64;
}

fn win_times(buf: const u8[:], fd: i64) -> i64 {
    if buf.len < 32 { return -22; }
    var raw: u8[23] = [0;23];
    let off = win_align_off(raw);
    let times = raw[off..off+16];
    var access: i64 = 0;
    var write: i64 = 0;
    for i in 2 {
        let sec = binary::u64le(buf,16*i);
        let ns = binary::u64le(buf,16*i+8);
        if ns == 1073741822 { continue; }
        if ns >= 1000000000 || sec > 18446744073 { return -22; }
        file_word(times,8*i,WIN_EPOCH+sec*10000000+ns/100);
        if i == 0 { access = wosapi::address(times); }
        else { write = wosapi::address(times)+8; }
    }
    let writer = wosapi::call(wosapi::WINDOWS_ReOpenFile,fd,256,7,0x02200000);
    if writer == -1 { return win_last(); }
    var rc: i64 = 0;
    if wosapi::call(wosapi::WINDOWS_SetFileTime,writer,0,access,write) == 0 { rc = win_last(); }
    let _ = native_ctl(writer,0,0);
    return rc;
}

fn native_write(buf: const u8[:], fd: i64, offset: i64, op: i64) -> i64 {
    if op == 2 { return win_times(buf,fd); }
    if (op != 0 && op != 1) || (op == 0 && offset < 0) || buf.len > 0xffffffff { return -22; }
    var raw: u8[31] = [0;31]; // 8 (pos) + 16 (status) + 7 (align)
    let off = win_align_off(raw);
    let pos = raw[off..off+8];
    let status = raw[off+8..off+24];
    file_word(pos,0,if op == 1 { 0xffffffffffffffff } else { offset as u64 });
    let rc = nt_result(wosapi::call(wosapi::WINDOWS_NtWriteFile,fd,0,0,0,wosapi::address(status),
        wosapi::address(buf),buf.len,wosapi::address(pos),0));
    if rc < 0 { return rc; }
    return binary::u64le(status,8) as! i64;
}

fn win_remove(fd: i64) -> i64 {
    var raw: u8[8] = [0;8];
    let off = win_align_off(raw);
    raw[off] = 1;
    return win_set(fd,13,raw[off..off+1]);
}

fn win_symlink(dest: i64, name: const u8[:], text: const u8[:]) -> i64 {
    let err = win_target(text);
    if err < 0 { return err; }
    var link: u8[>..] = [];
    for c in text { link.push(if c == '/' { 92 } else { c }); }
    var wide: u8[>..] = [];
    win_wide(wide,link);
    if wide.len > 8182 { return -36; }
    var data: u8[>..] = [];
    binary::write_u32le(data,0xa000000c);
    binary::write_u16le(data,(12+wide.len*2) as u16);
    binary::write_u16le(data,0);
    binary::write_u16le(data,0);
    for _ in 3 { binary::write_u16le(data,wide.len as u16); }
    binary::write_u32le(data,1);
    data.append(wide);
    data.append(wide);
    let test = native_open(text,dest,65536);
    if test >= 0 { let _ = native_ctl(test,0,0); }
    let fd = nt_file(dest,name,0x10102,2,if test >= 0 { 1 } else { 64 });
    if fd < 0 { return fd; }
    var raw: u8[23] = [0;23];
    let off = win_align_off(raw);
    let status = raw[off..off+16];
    let rc = nt_result(wosapi::call(wosapi::WINDOWS_NtFsControlFile,fd,0,0,0,wosapi::address(status),
        0x900a4,wosapi::address(data),data.len,0,0));
    if rc < 0 { let _ = win_remove(fd); }
    let _ = native_ctl(fd,0,0);
    return rc;
}

fn platform_mutate(source: i64, leaf: const u8[:], dest: i64, name: const u8[:], op: i64) -> i64 {
    if op == 6 { return win_symlink(dest,name,leaf); }
    if op == 0 {
        let dir = nt_file(source,leaf,0x80,2,1);
        if dir < 0 { return dir; }
        return native_ctl(dir,0,0);
    }
    let fd = nt_file(source,leaf,0x10080,1,0);
    if fd < 0 { return fd; }
    var info_raw: u8[63] = [0;63];
    let off = win_align_off(info_raw);
    let info = info_raw[off..off+56];
    var rc = win_info(fd,info);
    if rc == 0 {
        let attrs = binary::u32le(info,0);
        let dir = (attrs&16) != 0 && (attrs&1024) == 0;
        if op == 1 && !dir { rc = -20; }
        else if op == 2 && dir { rc = -21; }
        else if op == 1 || op == 2 { rc = win_remove(fd); }
        else if op >= 4 && dir { rc = -1; }
        else {
            var buf: u8[>..] = [];
            buf.resize(20,0);
            win_wide(buf,name);
            let len = buf.len-20;
            if buf.len < 24 { buf.resize(24,0); }
            if op == 3 { buf[0] = 1; }
            file_word(buf,8,dest as! u64);
            file_word(buf,16,len as u64,4);
            rc = win_set(fd,if op == 3 { 10 } else { 11 },buf);
        }
    }
    let _ = native_ctl(fd,0,0);
    return rc;
}

let HOST_SEPARATOR: u8 = 92;

fn tool_file_error(path: const u8[:]) -> i64 {
    let _ = path;
    return wosapi::call(wosapi::WINDOWS_GetLastError) & 0xffffffff;
}

fn tool_finish(fd: i64, executable: bool) -> bool {
    let _ = fd;
    let _ = executable;
    return true;
}

fn tool_dirname(fd: i64, out: u8[>..]&) -> bool {
    var buf: u8[>..] = [];
    buf.resize(65536,0);
    let n = wosapi::call(wosapi::WINDOWS_GetFinalPathNameByHandleW,fd,wosapi::address(buf),buf.len/2,0)&0xffffffff;
    return n > 0 && n < buf.len/2 && win_utf8(out,buf[..2*n]);
}

fn tool_pid() -> i64 {
    return wosapi::call(wosapi::WINDOWS_GetCurrentProcessId)&0xffffffff;
}

// Undo the shared WASI errno translation for host command diagnostics.
// A missing parent during create is ERROR_PATH_NOT_FOUND on Windows.
fn tool_os_error(rc: i64) -> i64 {
    if rc == -2 || rc == -20 { return 3; }
    if rc == -13 || rc == -21 || rc == -30 { return 5; }
    if rc == -16 { return 32; }
    if rc == -17 { return 80; }
    if rc == -28 { return 112; }
    if rc == -22 { return 123; }
    if rc == -36 { return 206; }
    return 1117;
}

fn tool_open_input(path: const u8[:]) -> i64 {
    var wide: u8[>..] = [];
    win_wide(wide,path);
    binary::write_u16le(wide,0);
    let fd = wosapi::call(wosapi::WINDOWS_CreateFileW,wosapi::address(wide),0x80000000,7,0,3,0);
    if fd == -1 { return -1000-tool_file_error(path); }
    if (wosapi::call(wosapi::WINDOWS_GetFileType,fd)&0xffffffff) != 1 {
        let _ = native_ctl(fd,0,0);
        return -1;
    }
    return fd;
}
