namespace wproc;

import std;
import os;
import binary;
import platform.call;
import platform.files;
import platform.metadata;
import wasi.file_platform;

let WINDOWS = true;
let PATH_SEPARATOR: u8 = ';';

fn variable(name: const u8[:], out: u8[>..]&) -> bool {
    var key: u8[>..] = [];
    wwasi::win_wide(key,name);
    binary::write_u16le(key,0);
    var buf: u8[>..] = [];
    buf.resize(65536,0);
    let n = wosapi::call(wosapi::WINDOWS_GetEnvironmentVariableW,wosapi::address(key),
                         wosapi::address(buf),buf.len/2)&0xffffffff;
    return n > 0 && n < buf.len/2 && wwasi::win_utf8(out,buf[..2*n]);
}

fn absolute(path: const u8[:]) -> bool {
    if path.len < 3 { return false; }
    if path[0] == 92 && path[1] == 92 { return true; }
    let letter = path[0]|32;
    return letter >= 'a' && letter <= 'z' && path[1] == ':' && (path[2] == 92 || path[2] == '/');
}

fn executable(path: const u8[:]) -> bool {
    // Match find_in_path on Windows. The reference checks the literal
    // executable path and does not search PATHEXT or the current directory.
    return file_exists(path);
}

// Quote every argument independently. Backslashes are special only before
// a quote, including the closing quote after a path ending in a separator.
fn quote(text: u8[>..]&, arg: const u8[:]) {
    if text.len > 0 { text.push(' '); }
    text.push(34);
    var n: i64 = 0;
    for b in arg {
        if b == 92 { n += 1; continue; }
        if b == 34 { n = n*2+1; }
        for _ in n { text.push(92); }
        text.push(b);
        n = 0;
    }
    for _ in n*2 { text.push(92); }
    text.push(34);
}

fn close_handle(h: i64) {
    if h != -1 && h != 0 { let _ = wosapi::call(wosapi::WINDOWS_CloseHandle,h); }
}

fn wait_job(job: i64, child: i64, thread: i64, start: i64, limit: i64) -> i64 {
    if (wosapi::call(wosapi::WINDOWS_AssignProcessToJobObject,job,child)&0xffffffff) == 0 ||
        (wosapi::call(wosapi::WINDOWS_ResumeThread,thread)&0xffffffff) == 0xffffffff {
        let _ = wosapi::call(wosapi::WINDOWS_TerminateProcess,child,1);
        return -1;
    }
    loop {
        let left = limit-(clock_ns()-start);
        if left <= 0 { break; }
        let delay = if left > 1000000000 { 1000 } else { (left+999999)/1000000 };
        let rc = wosapi::call(wosapi::WINDOWS_WaitForSingleObject,child,delay)&0xffffffff;
        if rc == 258 { continue; }
        if rc != 0 { break; }
        var raw: u8[11] = [0;11];
        let off = wwasi::win_align_off(raw);
        let code = raw[off..off+4];
        if (wosapi::call(wosapi::WINDOWS_GetExitCodeProcess,child,wosapi::address(code))&0xffffffff) == 0 {
            return -1;
        }
        return binary::u32le(code,0);
    }
    let _ = wosapi::call(wosapi::WINDOWS_TerminateJobObject,job,1);
    let _ = wosapi::call(wosapi::WINDOWS_WaitForSingleObject,child,2000);
    return -2;
}

fn run(args: const u8[:], vars: const u8[:], cwd: const u8[:],
       output: const u8[:], start: i64, limit: i64, training: bool = false) -> i64 {
    var program: u8[>..] = [];
    var cmd: u8[>..] = [];
    var at: i64 = 0;
    for b,i in args {
        if b != 0 { continue; }
        if at == 0 {
            wwasi::win_wide(program,args[..i]);
            binary::write_u16le(program,0);
        }
        quote(cmd,args[at..i]);
        at = i+1;
    }
    var line: u8[>..] = [];
    wwasi::win_wide(line,cmd);
    binary::write_u16le(line,0);
    var dir: u8[>..] = [];
    wwasi::win_wide(dir,cwd);
    binary::write_u16le(dir,0);
    var envp: u8[>..] = [];
    wwasi::win_wide(envp,vars);
    binary::write_u16le(envp,0);
    var log: u8[>..] = [];
    wwasi::win_wide(log,if training { "NUL" } else { output });
    binary::write_u16le(log,0);
    var raw: u8[159] = [0;159]; // 24 (sa) + 104 (si) + 24 (pi) + 7 (align)
    let off = wwasi::win_align_off(raw);
    let sa = raw[off..off+24];
    let si = raw[off+24..off+128];
    let pi = raw[off+128..off+152];
    sa[0] = 24;
    sa[16] = 1;
    let input = wosapi::call(wosapi::WINDOWS_CreateFileW,wosapi::address("N\x00U\x00L\x00\x00\x00"),
                             0x80000000,3,wosapi::address(sa),3,0);
    if input == -1 { return -1; }
    let out = wosapi::call(wosapi::WINDOWS_CreateFileW,wosapi::address(log),0x40000000,
                           3,wosapi::address(sa),if training { 3 } else { 2 },0);
    if out == -1 { close_handle(input); return -1; }
    si[0] = 104;
    si[61] = 1; // STARTF_USESTDHANDLES
    wwasi::file_word(si,80,input as! u64);
    wwasi::file_word(si,88,out as! u64);
    let err = if training { out } else { wosapi::call(wosapi::WINDOWS_GetStdHandle,-12) };
    wwasi::file_word(si,96,err as! u64);
    let job = wosapi::call(wosapi::WINDOWS_CreateJobObjectW,0,0);
    // CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT. Bind the process
    // to the build's job before it can create a compiler subprocess.
    let ok = job != 0 && (wosapi::call(wosapi::WINDOWS_CreateProcessW,wosapi::address(program),
        wosapi::address(line),0,0,1,0x404,wosapi::address(envp),wosapi::address(dir),
        wosapi::address(si),wosapi::address(pi))&0xffffffff) != 0;
    close_handle(input);
    close_handle(out);
    if !ok { close_handle(job); return -1; }
    let child = binary::u64le(pi,0) as! i64;
    let thread = binary::u64le(pi,8) as! i64;
    let rc = wait_job(job,child,thread,start,limit);
    close_handle(thread);
    close_handle(child);
    close_handle(job);
    return rc;
}
