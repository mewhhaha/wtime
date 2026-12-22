namespace wwasi;

import std;
import decode.reader;
import os;
import binary;
import platform.call;
import platform.files;
import platform.metadata;
import runtime.digest;
import wasi.command_platform;
import wasi.tool_files;

// The Rust cache names a user's private directory after the process
// TokenUser, even when the default token owner is Administrators.
fn cache_user(sid: u8[>..]&) -> bool {
    // Byte arrays can start at any address. Align the native HANDLE,
    // TOKEN_USER and return length before passing them to Windows.
    var storage: u8[147] = [0;147]; // 8 + 128 + 4 bytes, plus up to 7 bytes of padding
    let start = (8 - (wosapi::address(storage) & 7)) & 7;
    let handle = storage[start..start+8];
    let info = storage[start+8..start+136];
    let n = storage[start+136..start+140];
    if nt_result(wosapi::call(wosapi::WINDOWS_NtOpenProcessToken,-1,8,wosapi::address(handle))) != 0 { return false; }
    let token = binary::u64le(handle,0) as! i64;
    let base = wosapi::address(info);
    let status = nt_result(wosapi::call(wosapi::WINDOWS_NtQueryInformationToken,token,1,base,info.len,wosapi::address(n)));
    let _ = native_ctl(token,0,0);
    let length = binary::u32le(n,0) as i64;
    if status != 0 || length < 16 || length > info.len { return false; }
    let addr = binary::u64le(info,0) as! i64;
    if addr < base || addr > base+length-8 { return false; }
    let pos = addr-base;
    if info[pos] != 1 || info[pos+1] > 15 { return false; }
    let end = pos+8+4*(info[pos+1] as i64);
    if end > length { return false; }
    sid.append(info[pos..end]);
    return true;
}

// Set the explicit owner and protected, owner-only DACL on creation.
// Offsets in SECURITY_DESCRIPTOR_RELATIVE point into this same buffer.
fn cache_descriptor(sid: const u8[:], directory: bool, sd: u8[>..]&) {
    sd.resize(20,0);
    sd[0] = 1;
    file_word(sd,2,0x9004,2); // SELF_RELATIVE | DACL_PROTECTED | DACL_PRESENT
    file_word(sd,4,20,4);
    file_word(sd,16,(20+sid.len) as u64,4);
    sd.append(sid);
    binary::write_u16le(sd,2); // ACL_REVISION
    binary::write_u16le(sd,(16+sid.len) as u16);
    binary::write_u32le(sd,1); // AceCount and reserved word
    sd.push(0); // ACCESS_ALLOWED_ACE_TYPE
    sd.push(if directory { 3 } else { 0 });
    binary::write_u16le(sd,(8+sid.len) as u16);
    binary::write_u32le(sd,0x1f01ff); // FILE_ALL_ACCESS
    sd.append(sid);
}

fn cache_owner_acl(sd: const u8[:], sid: const u8[:]) -> i64 {
    if sd.len < 20 || sd[0] != 1 { return -13; }
    let flags = binary::u16le(sd,2);
    let owner = binary::u32le(sd,4) as i64;
    if (flags&0x8000) == 0 || owner < 20 || owner+sid.len > sd.len || sd[owner..owner+sid.len] != sid { return -13; }
    let acl = binary::u32le(sd,16) as i64;
    if (flags&0x1004) != 0x1004 || acl < 20 || acl+8 > sd.len { return -103; }
    let limit = acl+(binary::u16le(sd,acl+2) as i64);
    if limit > sd.len { return -103; }
    let count = binary::u16le(sd,acl+4) as i64;
    var pos = acl+8;
    var granted = false;
    for _ in count {
        if pos+8+sid.len > limit || sd[pos] != 0 || (sd[pos+1]&16) != 0 { return -103; }
        let size = binary::u16le(sd,pos+2) as i64;
        if size != 8+sid.len || sd[pos+8..pos+size] != sid { return -103; }
        if (sd[pos+1]&8) == 0 && binary::u32le(sd,pos+4) != 0 { granted = true; }
        pos += size;
    }
    return if granted { 0 } else { -103 };
}

fn cache_security(fd: i64, sid: const u8[:]) -> i64 {
    var sd: u8[>..] = [];
    sd.resize(65792,0); // 16-bit ACL size, descriptor and owner SID
    var raw: u8[11] = [0;11];
    let off = win_align_off(raw);
    let needed = raw[off..off+4];
    let rc = nt_result(wosapi::call(wosapi::WINDOWS_NtQuerySecurityObject,fd,5,
        wosapi::address(sd),sd.len,wosapi::address(needed)));
    let n = binary::u32le(needed,0) as i64;
    if rc != 0 || n > sd.len { return -13; }
    return cache_owner_acl(sd[..n],sid);
}

fn cache_directory(fd: i64, last: bool) -> i64 {
    if fd < 0 { return fd; }
    var raw: u8[63] = [0;63];
    let off = win_align_off(raw);
    let info = raw[off..off+56];
    var rc = win_info(fd,info);
    if rc == 0 {
        let flags = binary::u32le(info,0);
        if (flags&1024) != 0 { rc = if last { -102 } else { -101 }; }
        else if (flags&16) == 0 { rc = if last { -20 } else { -104 }; }
    }
    if rc < 0 { let _ = native_ctl(fd,0,0); return rc; }
    return fd;
}

fn cache_child(dir: i64, part: const u8[:], last: bool, sd: const u8[:]) -> i64 {
    var fd = nt_file(dir,part,0x20081,1,0);
    if fd == -2 {
        if last { fd = nt_file(dir,part,0x20081,2,1,sd); }
        else { fd = nt_file(dir,part,0x20081,2,1); }
        if fd == -17 { fd = nt_file(dir,part,0x20081,1,0); }
    }
    return cache_directory(fd,last);
}

fn cache_prefix(text: const u8[:], at: i64, lower: const u8[:]) -> bool {
    if at+lower.len > text.len { return false; }
    for ch,i in lower {
        var b = text[at+i];
        if b >= 'A' && b <= 'Z' { b += 32; }
        if b != ch { return false; }
    }
    return true;
}

// The input has normalized separators and a trailing separator.
// The root includes it so drive paths cannot become drive-relative.
fn cache_root(name: const u8[:]) -> i64 {
    let extended = name.len >= 4 && name[0] == 92 && name[1] == 92 &&
        (name[2] == '?' || name[2] == '.') && name[3] == 92;
    var pos: i64 = if extended { 4 } else { 0 };
    if name.len >= pos+3 && name[pos+1] == ':' && name[pos+2] == 92 {
        let c = name[pos]|32;
        if c >= 'a' && c <= 'z' { return pos+3; }
        return 0;
    }
    if extended && cache_prefix(name,pos,"volume{") {
        pos += 7;
        let start = pos;
        while pos < name.len && name[pos] != '}' && name[pos] != 92 { pos += 1; }
        if pos > start && pos+1 < name.len && name[pos] == '}' && name[pos+1] == 92 { return pos+2; }
        return 0;
    }
    if extended {
        if !cache_prefix(name,pos,"unc") || name.len < pos+4 || name[pos+3] != 92 { return 0; }
        pos += 4;
    } else {
        if name.len < 2 || name[0] != 92 || name[1] != 92 { return 0; }
        pos += 2;
    }
    for _ in 2 {
        let start = pos;
        while pos < name.len && name[pos] != 92 { pos += 1; }
        if pos == start || pos == name.len { return 0; }
        pos += 1;
    }
    return pos;
}

fn cache_absolute(path: const u8[:], out: u8[>..]&) -> i64 {
    if !wdec::is_valid_utf8(path) || path.len == 0 { return -22; }
    var raw: u8[>..] = [];
    var start: i64 = 0;
    for i in path.len+1 {
        if i == path.len || path[i] == 92 || path[i] == '/' {
            if path[start..i] == ".." { return -100; }
            start = i+1;
            raw.push(92);
        } else {
            if path[i] == 0 { return -22; }
            raw.push(path[i]);
        }
    }
    if cache_root(raw) > 0 || (raw.len >= 2 && raw[0] == 92 && raw[1] == 92) {
        out.append(raw);
    } else {
        var wide: u8[>..] = [];
        win_wide(wide,raw);
        binary::write_u16le(wide,0);
        var full: u8[>..] = [];
        full.resize(65536,0);
        let n = wosapi::call(wosapi::WINDOWS_GetFullPathNameW,wosapi::address(wide),32768,wosapi::address(full),0)&0xffffffff;
        if n == 0 || n >= 32768 || !win_utf8(out,full[..2*n]) { return -22; }
        out.push(92);
    }
    let root = cache_root(out);
    if root == 0 { return -105; }
    return root;
}

fn cache_walk(path: const u8[:], sd: const u8[:]) -> i64 {
    var full: u8[>..] = [];
    let root = cache_absolute(path,full);
    if root < 0 { return root; }
    var name: u8[>..] = [];
    win_wide(name,full[..root]);
    binary::write_u16le(name,0);
    // Validate all components before creating directories. Dot components
    // are ignored, including on the end of a reparse point.
    var starts: i64[>..] = [];
    var ends: i64[>..] = [];
    var start = root;
    for i in root..full.len {
        if full[i] != 92 { continue; }
        let part = full[start..i];
        if part == ".." { return -100; }
        if part.len > 0 && part != "." {
            for b in part { if b < 32 || b == 127 || b == ':' { return -106; } }
            starts.push(start);
            ends.push(i);
        }
        start = i+1;
    }
    let handle = wosapi::call(wosapi::WINDOWS_CreateFileW,wosapi::address(name),0x120081,7,0,3,0x02200000);
    if handle == -1 { return win_last(); }
    var dir = cache_directory(handle,starts.len == 0);
    for pos,i in starts {
        if dir < 0 { return dir; }
        let next = cache_child(dir,full[pos..ends[i]],i+1 == starts.len,sd);
        let _ = native_ctl(dir,0,0);
        dir = next;
    }
    return dir;
}

fn native_cache_dir(path: const u8[:], embedding: i64) -> i64 {
    let _ = embedding;
    var sid: u8[>..] = [];
    if !cache_user(sid) { return -13; }
    var sd: u8[>..] = [];
    cache_descriptor(sid,true,sd);
    let dir = cache_walk(path,sd);
    if dir < 0 { return dir; }
    let rc = cache_security(dir,sid);
    if rc == 0 { return dir; }
    if rc != -103 { let _ = native_ctl(dir,0,0); return rc; }
    // Never adopt entries in an inherited or shared directory. Rust
    // uses this same per-user name for a fresh protected subdirectory.
    var input: u8[>..] = [];
    input.append("WTIME-WIN-PRIVATE-CACHE-V1\x00");
    input.append(sid);
    var digest: u8[>..] = [];
    wrt::sha256_hex(input,digest);
    var part: u8[>..] = [];
    format(part,"wtime-private-",digest[..16]);
    let sub = cache_child(dir,part,true,sd);
    let _ = native_ctl(dir,0,0);
    if sub < 0 { return sub; }
    if cache_security(sub,sid) != 0 { let _ = native_ctl(sub,0,0); return -103; }
    return sub;
}

fn native_cache_entry(dir: i64, name: const u8[:], data: const u8[:]) -> i64 {
    if name.len != 64 || platform_name(name) != 0 { return -22; }
    var sid: u8[>..] = [];
    if !cache_user(sid) { return -13; }
    var leaf: u8[>..] = [];
    format(leaf,name,".wtaot");
    if data.len == 0 {
        let file = nt_file(dir,leaf,0x20081,1,64);
        if file < 0 { return file; }
        var info: u8[56] = [0;56];
        if win_info(file,info) != 0 || (binary::u32le(info,0)&1040) != 0 ||
            binary::u32le(info,40) != 1 || cache_security(file,sid) != 0 {
            let _ = native_ctl(file,0,0);
            return -13;
        }
        return file;
    }
    var sd: u8[>..] = [];
    cache_descriptor(sid,false,sd);
    var tmp: u8[>..] = [];
    format(tmp,".tmp-",tool_pid(),"-",clock_ns(),".wtaot");
    return cache_publish(dir,leaf,tmp,data,sid,sd);
}

// Keep the original file handle through publication. In particular,
// never resolve the temporary name again after writing machine code.
fn cache_attributes(fd: i64, readonly: bool) -> i64 {
    var info: u8[40] = [0;40]; // FILE_BASIC_INFORMATION
    info[32] = if readonly { 1 } else { 128 };
    return win_set(fd,4,info);
}

fn cache_clear_readonly(dir: i64, leaf: const u8[:], sid: const u8[:]) -> bool {
    let fd = nt_file(dir,leaf,0x20180,1,64);
    if fd < 0 { return false; }
    var info: u8[56] = [0;56];
    var cleared = false;
    if win_info(fd,info) == 0 && (binary::u32le(info,0)&1041) == 1 && binary::u32le(info,40) == 1 {
        let rc = cache_security(fd,sid);
        // Only the owner check is needed to clear a readonly attribute.
        // Loading a payload always requires a protected ACL too.
        if rc == 0 || rc == -103 { cleared = cache_attributes(fd,false) == 0; }
    }
    let _ = native_ctl(fd,0,0);
    return cleared;
}

fn cache_rename(fd: i64, dir: i64, leaf: const u8[:], sid: const u8[:]) -> i64 {
    var name: u8[>..] = [];
    name.resize(20,0);
    win_wide(name,leaf);
    file_word(name,8,dir as! u64);
    file_word(name,16,(name.len-20) as u64,4);
    // NTFS supports replacing a read-only destination. Older filesystems
    // may require POSIX rename without that flag or the legacy operation.
    let flags: u8[3] = [0x43,3,1];
    var cleared = false;
    for mask,i in flags {
        name[0] = mask;
        let kind: i64 = if i < 2 { 65 } else { 10 };
        loop {
            var status: u8[16] = [0;16];
            let rc = wosapi::call(wosapi::WINDOWS_NtSetInformationFile,fd,wosapi::address(status),
                wosapi::address(name),name.len,kind)&0xffffffff;
            if rc == 0 { return 0; }
            if rc == 0xc0000003 || rc == 0xc000000d || rc == 0xc00000bb {
                if i == 0 && cache_attributes(fd,false) != 0 { return -13; }
                break;
            }
            if i == 0 || rc != 0xc0000022 || cleared || !cache_clear_readonly(dir,leaf,sid) { return nt_result(rc); }
            cleared = true;
        }
    }
    return -95;
}

fn cache_publish(dir: i64, leaf: const u8[:], tmp: const u8[:], data: const u8[:],
                 sid: const u8[:], sd: const u8[:]) -> i64 {
    let file = nt_file(dir,tmp,0x10102,2,64,sd);
    if file < 0 { return file; }
    var rc = wpath::write_buffer(file,data);
    if rc == 0 { rc = native_ctl(file,3,0); }
    if rc == 0 { rc = cache_attributes(file,true); }
    if rc == 0 { rc = cache_rename(file,dir,leaf,sid); }
    if rc != 0 {
        let _ = cache_attributes(file,false);
        let _ = win_remove(file);
    }
    let _ = native_ctl(file,0,0);
    return rc;
}
