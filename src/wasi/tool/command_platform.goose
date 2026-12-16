namespace wwasi;

import std;
import wasi.store_unavailable;
import wasi.file_platform;

// Anchor each traversal at the granted handle. Each OS opens a single
// name without following links and returns relative link text separately.
// Retain ancestor handles for ".." until the final operation completes.
fn walk_file(root: i64, name: const u8[:], flags: i64, parents: i64[>..<]&, resolved: u8[>..]&) -> i64 {
    if name.len == 0 { return -2; }
    if name.len > 4096 { return -36; }
    var rest: u8[>..] = [];
    rest.append(name);
    var pos: i64 = 0;
    var links: i64 = 0;
    var target: u8[>..] = [];
    loop {
        if pos == 0 && rest[0] == '/' { return -1; }
        while pos < rest.len && rest[pos] == '/' { pos += 1; }
        let start = pos;
        while pos < rest.len && rest[pos] != '/' { pos += 1; }
        let final = pos == rest.len;
        let part = rest[start..pos];
        if part == ".." {
            if parents.len == 0 { return -1; }
            let _ = native_ctl(parents.pop(),0,0);
            continue;
        }
        let dir = if parents.len > 0 { parents[parents.len-1] } else { root };
        if part.len == 0 || part == "." {
            if !final { continue; }
            return platform_open(dir,".",flags|65536,target);
        }
        let err = platform_name(part);
        if err < 0 { return err; }
        target.clear();
        let fd = platform_open(dir,part,if final { flags } else { 65536 },target);
        if fd >= 0 {
            if final {
                if (flags&0x200000) != 0 { resolved.append(part); }
                return fd;
            }
            if parents.len >= 1024 { let _ = native_ctl(fd,0,0); return -36; }
            parents.push(fd);
        } else if fd == -40 && target.len > 0 {
            links += 1;
            if links > 40 { return -40; }
            if target.len+rest.len-pos > 4096 { return -36; }
            target.append(rest[pos..]);
            rest.clear();
            rest.append(target);
            pos = 0;
        } else { return fd; }
    }
}

fn native_open(path: const u8[:], fd: i64, flags: i64) -> i64 {
    var parents: i64[>..<] = [];
    var leaf: u8[>..] = [];
    let result = walk_file(fd,path,flags,parents,leaf);
    while parents.len > 0 { let _ = native_ctl(parents.pop(),0,0); }
    return result;
}

fn file_parent(root: i64, name: const u8[:]) -> i64,i64 {
    if name.len == 0 { return -2,0; }
    if name[0] == '/' { return -1,0; }
    var at = name.len;
    while at > 0 && name[at-1] != '/' { at -= 1; }
    let leaf = name[at..];
    if leaf == "." || leaf == ".." { return -22,0; }
    let rc = platform_name(leaf);
    if rc < 0 { return rc,0; }
    if at == 0 { return native_ctl(root,1,0),0; }
    return native_open(name[..at],root,65536),at;
}

fn native_readlink(parent: i64, path: const u8[:], fd: i64, buf: u8[:]) -> i64 {
    let base,at = file_parent(parent,path);
    if base < 0 { return base; }
    let n = platform_link(base,path[at..],fd,buf);
    let _ = native_ctl(base,0,0);
    return n;
}

fn native_mutate(path: const u8[:], dest: const u8[:], fd: i64, other: i64, op: i64) -> i64 {
    if op == 5 {
        // Resolve the source with the entire preopen ancestry available.
        // The last OS operation never follows links, even if the leaf
        // changes after resolution.
        var parents: i64[>..<] = [];
        var leaf: u8[>..] = [];
        let node = walk_file(fd,path,0x200000,parents,leaf);
        var rc = node;
        if node >= 0 {
            let _ = native_ctl(node,0,0);
            rc = -1;
            if leaf.len != 0 {
                let base = if parents.len == 0 { fd } else { parents[parents.len-1] };
                let target,at = file_parent(other,dest);
                rc = target;
                if target >= 0 {
                    rc = platform_mutate(base,leaf,target,dest[at..],4);
                    let _ = native_ctl(target,0,0);
                }
            }
        }
        while parents.len > 0 { let _ = native_ctl(parents.pop(),0,0); }
        return rc;
    }
    var source: i64 = -1;
    var i: i64 = 0;
    if op != 6 {
        let handle,at = file_parent(fd,path);
        if handle < 0 { return handle; }
        source = handle;
        i = at;
    }
    var target: i64 = -1;
    var j: i64 = 0;
    if op >= 3 {
        let handle,at = file_parent(other,dest);
        if handle < 0 {
            if source >= 0 { let _ = native_ctl(source,0,0); }
            return handle;
        }
        target = handle;
        j = at;
    }
    let rc = platform_mutate(source,path[i..],target,dest[j..],op);
    if target >= 0 { let _ = native_ctl(target,0,0); }
    if source >= 0 { let _ = native_ctl(source,0,0); }
    return rc;
}
