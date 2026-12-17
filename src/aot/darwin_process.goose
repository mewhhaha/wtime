namespace wproc;

import std;
import os;
import binary;
import platform.call;
import platform.files;

let WINDOWS = false;
let PATH_SEPARATOR: u8 = ':';

fn variable(name: const u8[:], out: u8[>..]&) -> bool {
    return env(name,out);
}

fn absolute(path: const u8[:]) -> bool {
    return path.len > 0 && path[0] == '/';
}

fn executable(path: const u8[:]) -> bool {
    var p: u8[>..] = [];
    p.append(path);
    p.push(0);
    return file_exists(path) && wosapi::call(wosapi::DARWIN_access,wosapi::address(p),1) == 0;
}

// Collect pointers only after the NUL-delimited storage has stopped growing.
fn pointers(packed: const u8[:], out: u8[>..]&) {
    var start: i64 = 0;
    for b,i in packed {
        if b == 0 {
            binary::write_u64le(out,wosapi::address(packed[start..]) as u64);
            start = i+1;
        }
    }
    binary::write_u64le(out,0);
}

fn run(args: const u8[:], vars: const u8[:], cwd: const u8[:],
       output: const u8[:], start: i64, limit: i64, training: bool = false) -> i64 {
    var argv: u8[>..] = [];
    var envp: u8[>..] = [];
    pointers(args,argv);
    pointers(vars,envp);
    var dir: u8[>..] = [];
    dir.append(cwd);
    dir.push(0);
    var log: u8[>..] = [];
    if training { log.append("/dev/null"); }
    else { log.append(output); }
    log.push(0);
    // Darwin represents both objects as pointers. The init routines own
    // the backing allocation until the matching destroy call.
    var actions: u8[8] = [0;8];
    var attr: u8[8] = [0;8];
    let a = wosapi::address(actions);
    let at = wosapi::address(attr);
    if wosapi::call(wosapi::DARWIN_posix_spawnattr_init,at) != 0 { return -1; }
    if wosapi::call(wosapi::DARWIN_posix_spawn_file_actions_init,a) != 0 {
        let _ = wosapi::call(wosapi::DARWIN_posix_spawnattr_destroy,at);
        return -1;
    }
    var pid: u8[4] = [0;4];
    // SETPGROUP | CLOEXEC_DEFAULT. Only the diagnostic stream is inherited.
    let ok = wosapi::call(wosapi::DARWIN_posix_spawnattr_setflags,at,0x4002) == 0 &&
        wosapi::call(wosapi::DARWIN_posix_spawnattr_setpgroup,at,0) == 0 &&
        wosapi::call(wosapi::DARWIN_posix_spawn_file_actions_addchdir_np,a,wosapi::address(dir)) == 0 &&
        wosapi::call(wosapi::DARWIN_posix_spawn_file_actions_addopen,a,0,wosapi::address("/dev/null\x00"),0,0) == 0 &&
        wosapi::call(wosapi::DARWIN_posix_spawn_file_actions_addopen,a,1,wosapi::address(log),if training { 1 } else { 0x701 },384) == 0 &&
        (if training {
            wosapi::call(wosapi::DARWIN_posix_spawn_file_actions_addopen,a,2,wosapi::address(log),1,0)
        } else { wosapi::call(wosapi::DARWIN_posix_spawn_file_actions_addinherit_np,a,2) }) == 0 &&
        wosapi::call(wosapi::DARWIN_posix_spawn,wosapi::address(pid),wosapi::address(args),a,at,
                     wosapi::address(argv),wosapi::address(envp)) == 0;
    let _ = wosapi::call(wosapi::DARWIN_posix_spawn_file_actions_destroy,a);
    let _ = wosapi::call(wosapi::DARWIN_posix_spawnattr_destroy,at);
    if !ok { return -1; }
    let child = binary::u32le(pid,0) as i64;
    var status: u8[4] = [0;4];
    loop {
        let rc = wosapi::call(wosapi::DARWIN_waitpid,child,wosapi::address(status),1);
        if rc == child {
            let code = binary::u32le(status,0) as i64;
            if (code&127) != 0 { return if training { -3 } else { 128+(code&127) }; }
            return (code>>8)&255;
        }
        if rc < 0 && rc != -1004 { return -1; }
        if clock_ns()-start >= limit {
            let _ = wosapi::call(wosapi::DARWIN_kill,-child,9);
            while wosapi::call(wosapi::DARWIN_waitpid,child,wosapi::address(status),0) == -1004 {}
            return -2;
        }
        let _ = wosapi::call(wosapi::DARWIN_usleep,5000);
    }
}
