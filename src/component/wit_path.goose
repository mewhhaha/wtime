namespace wcomp;

import std;
import os;

// os.list_dir returns bytewise sorted names separated by newlines. Load deps
// before the root so later name resolution can see the entire package graph.
fn wit_directory(path: const u8[:], source: u8[>..]&, files: i64&) -> bool {
    var listing: u8[>..] = [];
    if !list_dir(path, listing) { return false; }
    var start: i64 = 0;
    for end in listing.len {
        if listing[end] != '\n' { continue; }
        let name = listing[start..end];
        start = end + 1;
        var child: u8[>..] = [];
        format(child, path, "/", name);
        if name.len >= 4 && name[name.len-4..] == ".wit" {
            var bytes: u8[>..] = [];
            if !read_file(child, bytes) { return false; }
            source.append(bytes);
            source.push('\n');
            files += 1;
        }
    }
    return true;
}

fn wit_read_path(path: const u8[:], src: u8[>..]&) -> bool {
    if !is_dir(path) { return read_file(path, src); }
    var deps: u8[>..] = [];
    format(deps, path, "/deps");
    var files: i64 = 0;
    if is_dir(deps) {
        if !wit_directory(deps, src, files) { return false; }
        var listing: u8[>..] = [];
        if !list_dir(deps, listing) { return false; }
        var start: i64 = 0;
        for end in listing.len {
            if listing[end] != '\n' { continue; }
            var child: u8[>..] = [];
            format(child, deps, "/", listing[start..end]);
            start = end + 1;
            if is_dir(child) && !wit_directory(child, src, files) { return false; }
        }
    }
    files = 0;
    return wit_directory(path, src, files) && files > 0;
}
