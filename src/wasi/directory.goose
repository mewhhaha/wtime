namespace wwasi;

import binary;
import wasi.native;

// The backing buffer belongs to a single directory stream. A raw entry
// borrows its name until the next call that refills the buffer.
struct DirectoryCursor {
    data: u8[4096] = [0; 4096],
    pos: i64 = 0,
    end: i64 = 0,
}

struct DirectoryRecord {
    start: i64 = 0,
    end: i64 = 0,
    mode: u64 = 0,
    ino: u64 = 0,
    next: i64 = 0,
}

// Return one for a record, zero at EOF or the negative host errno.
// Keep Linux d_off opaque. Preview 1 resumes after the last complete
// record and returns raw name bytes, while components consume strings.
fn directory_next(cursor: DirectoryCursor&, fd: i64) -> DirectoryRecord,i64 {
    loop {
        if cursor.pos == cursor.end {
            let n = native_read(cursor.data,fd,0,1);
            if n == -4 { continue; }
            if n <= 0 { return DirectoryRecord {},n; }
            cursor.pos = 0;
            cursor.end = n;
        }
        let pos = cursor.pos;
        if cursor.end-pos < 20 { return DirectoryRecord {},-5; }
        let size,_ = binary::read_u16le(cursor.data,pos+16);
        if size < 20 || (size as i64) > cursor.end-pos { return DirectoryRecord {},-5; }
        cursor.pos += size as i64;
        var end = pos+19;
        while end < cursor.pos && cursor.data[end] != 0 { end += 1; }
        if end == cursor.pos { return DirectoryRecord {},-5; }
        let name = cursor.data[pos+19..end];
        if name == "." || name == ".." { continue; }
        var mode = cursor.data[pos+18] as u64;
        // Some filesystems return DT_UNKNOWN. Query the entry itself
        // without following symlinks or opening devices for I/O.
        if mode == 0 {
            let entry = native_open(name,fd,0x220000);
            if entry >= 0 {
                var stat: u8[144] = [0;144];
                if native_read(stat,entry,0,3) == 144 { mode = (binary::u64le(stat,24)>>12)&15; }
                let _ = native_ctl(entry,0,0);
            }
        }
        return DirectoryRecord { pos+19,end,mode,binary::u64le(cursor.data,pos),
            binary::u64le(cursor.data,pos+8) as! i64 },1;
    }
}
