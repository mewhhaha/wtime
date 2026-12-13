namespace wcomp;

import std;
import os;
import component.wit;

// Path spans remain valid when the backing byte buffer grows. Keep the
// dependency list sorted independently of the order required for parsing.
root struct WitPaths {
    bytes: u8[>..] = [],
    items: WitSpan[>..] = [],
}

fn wit_path_at(paths: const WitPaths&, index: i64) -> const u8[:] {
    let item = paths.items[index];
    return paths.bytes[item.start..item.start+item.len];
}

// Compare path components as Rust PathBuf does (a/child precedes a.wit).
fn path_before(a: const u8[:], b: const u8[:]) -> bool {
    for i in a.len {
        if i >= b.len { return false; }
        if a[i] == b[i] { continue; }
        if a[i] == '/' { return true; }
        if b[i] == '/' { return false; }
        return a[i] < b[i];
    }
    return a.len < b.len;
}

fn add_path(paths: WitPaths&, path: const u8[:]) {
    var lo: i64 = 0;
    var hi = paths.items.len;
    while lo < hi {
        let mid = lo + (hi-lo)/2;
        if path_before(wit_path_at(paths, mid), path) { lo = mid+1; }
        else { hi = mid; }
    }
    if lo < paths.items.len && wit_path_at(paths, lo) == path { return; }
    let item = WitSpan { start: paths.bytes.len, len: path.len };
    paths.bytes.append(path);
    var j = paths.items.len;
    paths.items.push(item);
    while j > lo { paths.items[j] = paths.items[j-1]; j -= 1; }
    paths.items[lo] = item;
}

fn wit_child(out: u8[>..]&, path: const u8[:], name: const u8[:]) {
    out.append(path);
    if path.len > 0 && path[path.len-1] != '/' { out.push('/'); }
    out.append(name);
}

// os.list_dir returns bytewise sorted names separated by newlines. Each
// directory under deps is a package, including nested groups up to depth 16.
fn wit_directory(path: const u8[:], depth: i64, dirs: WitPaths&, source: u8[>..]&, files: WitPaths&, err: u8[>..]&) {
    var listing: u8[>..] = [];
    if !list_dir(path, listing) {
        format(err, "WIT parse error: WitParse: failed to read WIT directory '", path, "'");
        return;
    }
    var start: i64 = 0;
    for end in listing.len {
        if listing[end] != '\n' { continue; }
        let name = listing[start..end];
        start = end + 1;
        var child: u8[>..] = [];
        wit_child(child, path, name);
        if is_dir(child) {
            if depth < 0 { continue; }
            if depth == 16 {
                format(err, "WIT parse error: WitParse: WIT deps directory nesting exceeds maximum depth (16) at '", child, "'");
                return;
            }
            add_path(dirs, child);
        } else if name.len > 4 && name[name.len-4..] == ".wit" {
            if !read_file(child, source) {
                format(err, "WIT parse error: WitParse: failed to read WIT file '", child, "'");
                return;
            }
            source.push('\n');
            add_path(files, child);
        }
    }
}

fn wit_read_path(path: const u8[:], src: u8[>..]&, files: WitPaths&, err: u8[>..]&) {
    if !is_dir(path) {
        if !read_file(path, src) {
            format(err, "WIT parse error: WitParse: failed to read WIT path '", path, "': No such file or directory (os error 2)");
        } else { add_path(files, path); }
        return;
    }
    var roots: u8[>..] = [];
    var dirs = WitPaths {};
    wit_directory(path, -1, dirs, roots, files, err);
    if err.len > 0 { return; }
    if files.items.len == 0 {
        format(err, "WIT parse error: WitParse: WIT directory '", path, "' contains no .wit files");
        return;
    }
    var deps: u8[>..] = [];
    wit_child(deps, path, "deps");
    if is_dir(deps) { add_path(dirs, deps); }
    var i: i64 = 0;
    while i < dirs.items.len {
        var dir: u8[>..] = [];
        dir.append(wit_path_at(dirs, i));
        var depth: i64 = 0;
        for b in dir[deps.len..] { if b == '/' { depth += 1; } }
        wit_directory(dir, depth, dirs, src, files, err);
        if err.len > 0 { return; }
        i += 1;
    }
    src.append(roots);
}
