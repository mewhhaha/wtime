namespace wcomp;

import std;
import os;
import component.wit;
import wasi.tool_files;

// Path spans remain valid when the backing byte buffer grows. Keep the
// dependency list sorted independently of the order required for parsing.
root struct WitPaths {
    bytes: u8[>..] = [],
    items: WitSpan[>..] = [],
    sources: WitSource[>..] = [],
}

fn wit_path_at(paths: const WitPaths&, index: i64) -> const u8[:] {
    let item = paths.items[index];
    return paths.bytes[item.start..item.start+item.len];
}

fn wit_separator(b: u8) -> bool {
    return b == '/' || b == wpath::SEPARATOR;
}

// Compare path components as Rust PathBuf does (a/child precedes a.wit).
fn path_before(a: const u8[:], b: const u8[:]) -> bool {
    for i in a.len {
        if i >= b.len { return false; }
        if a[i] == b[i] { continue; }
        if wit_separator(a[i]) { return true; }
        if wit_separator(b[i]) { return false; }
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
    if path.len > 0 && !wit_separator(path[path.len-1]) { out.push(wpath::SEPARATOR); }
    out.append(name);
}

// A package can span several WIT files. Sort the names before reading
// the declarations so diagnostics are independent of directory order.
fn wit_directory(path: const u8[:], depth: i64, dirs: WitPaths&, source: u8[>..]&, files: WitPaths&, err: u8[>..]&) {
    var listing: u8[>..] = [];
    if !wpath::list_names(path, listing) {
        format(err, "WIT parse error: WitParse: failed to read WIT directory '", path, "'");
        return;
    }
    let first = files.sources.len;
    var pkg = WitSpan {};
    var declared_by = WitSpan {};
    var names = WitPaths {};
    var start: i64 = 0;
    for end in listing.len {
        if listing[end] != 0 { continue; }
        add_path(names,listing[start..end]);
        start = end + 1;
    }
    for index in names.items.len {
        let name = wit_path_at(names,index);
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
            let begin = source.len;
            if !read_file(child, source) {
                format(err, "WIT parse error: WitParse: failed to read WIT file '", child, "'");
                return;
            }
            source.push('\n');
            let filename = WitSpan { start: files.bytes.len, len: child.len };
            add_path(files, child);
            var pos = begin;
            let kw = wit_read_ident(source, pos);
            var header = WitSpan {};
            if source[kw.start..kw.start+kw.len] == "package" { header = wit_package(source, pos); }
            files.sources.push(WitSource { start: begin, path: filename, package_name: header });
            // Flat dependency files are independent packages.
            if depth == 0 || header.len == 0 { continue; }
            if pkg.len == 0 { pkg = header; declared_by = filename; }
            else if source[pkg.start..pkg.start+pkg.len] != source[header.start..header.start+header.len] {
                format(err, "WIT parse error: WitParse: inconsistent package declarations in '", path, "': '",
                    files.bytes[declared_by.start..declared_by.start+declared_by.len], "' declares '", source[pkg.start..pkg.start+pkg.len],
                    "' while '", child, "' declares '", source[header.start..header.start+header.len], "'");
                return;
            }
        }
    }
    if depth != 0 {
        for i in first..files.sources.len { files.sources[i].package_name = pkg; }
    }
}

fn wit_read_path(path: const u8[:], src: u8[>..]&, files: WitPaths&, err: u8[>..]&) {
    if !is_dir(path) {
        if !read_file(path, src) {
            var detail: u8[>..] = [];
            wpath::file_error(path,detail);
            format(err, "WIT parse error: WitParse: failed to read WIT path '", path, "': ", detail);
        } else { add_path(files, path); }
        return;
    }
    var dirs = WitPaths {};
    var deps: u8[>..] = [];
    wit_child(deps, path, "deps");
    if is_dir(deps) { add_path(dirs, deps); }
    var i: i64 = 0;
    while i < dirs.items.len {
        var dir: u8[>..] = [];
        dir.append(wit_path_at(dirs, i));
        var depth: i64 = 0;
        for b in dir[deps.len..] { if wit_separator(b) { depth += 1; } }
        wit_directory(dir, depth, dirs, src, files, err);
        if err.len > 0 { return; }
        i += 1;
    }
    let before = files.sources.len;
    wit_directory(path, -1, dirs, src, files, err);
    if err.len == 0 && files.sources.len == before {
        format(err, "WIT parse error: WitParse: WIT directory '", path, "' contains no .wit files");
    }
}

fn wit_parse_path(path: const u8[:], doc: WitDoc&, files: WitPaths&, err: u8[>..]&) {
    files.items.clear();
    files.bytes.clear();
    files.sources.clear();
    err.clear();
    var src: u8[>..] = [];
    wit_read_path(path, src, files, err);
    if err.len > 0 { return; }
    let names = if files.sources.len == 0 { "<input>" } else { files.bytes[..] };
    let ok, message = wit_parse_sources(src, doc, files.sources, names);
    if !ok { format(err, "WIT parse error: WitParse: ", message); }
}
