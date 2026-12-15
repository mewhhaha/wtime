import std;
import os;
import dictionary;
import wasi.preview1_files;
import wasi.errors;

fn page(c: wwasi::DirReadCursor&, count: u64, bytes: u64) -> bool {
    var entries: wwasi::DirReadEntry[>..] = [];
    var names: u8[>..] = [];
    let eof,rc = wwasi::read_batch(c,count,bytes,entries,names);
    assert(rc == 0 && ((entries.len as u64) <= count || entries.len == 1));
    for entry in entries {
        print(entry.filetype as u32," ",names[entry.start..entry.end]);
    }
    print(if eof { "end" } else { "more" });
    return eof;
}

fn main() {
    var files = wwasi::Preview1Files {};
    assert(wwasi::p1_mount(files,args()[1],"/work",false));
    var a = wwasi::DirReadCursor {};
    var b = wwasi::DirReadCursor {};
    assert(wwasi::open_dir_cursor(files,4,a) == wwasi::ERRNO_BADF);
    assert(wwasi::open_dir_cursor(files,1,a) == 54);
    assert(wwasi::open_dir_cursor(files,3,a) == 0);
    assert(wwasi::open_dir_cursor(files,3,b) == 0);
    let pre = files.table.get(3);
    if pre { pre.base = 0; }
    var denied = wwasi::DirReadCursor {};
    assert(wwasi::open_dir_cursor(files,3,denied) == wwasi::ERRNO_NOTCAPABLE);
    wwasi::p1_close_all(files);
    let _ = page(a,10,4096);
    let _ = page(b,0,0);
    while !page(a,10,4096) {}
    assert(a.fd == -1 && page(a,10,4096));
    let _ = page(b,10,0);
    while !page(b,32,87) {}
    assert(b.fd == -1 && page(b,1,1));
}
