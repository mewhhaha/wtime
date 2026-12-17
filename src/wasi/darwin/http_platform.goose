namespace wwasi;

import std;
import os;
import binary;
import platform.files;
import platform.call;
import wasi.file_platform;
import wasi.network_platform;
import aot.darwin_process;

// SIGINT and SIGTERM wake the listener through its regular poll loop.
// No signal handler needs access to a Goose activation or a heap address.
fn desktop_shutdown() -> i64 {
    let kq = wosapi::call(wosapi::DARWIN_kqueue);
    if kq < 0 { return -1; }
    var changes: u8[>..] = [];
    let signals: i64[2] = [2,15];
    for sig in signals {
        if wosapi::call(wosapi::DARWIN_signal,sig,1) == -1 {
            let _ = native_ctl(kq,0,0);
            return -1;
        }
        binary::write_i64le(changes,sig);
        binary::write_u16le(changes,0xfffa); // EVFILT_SIGNAL
        binary::write_u16le(changes,1); // EV_ADD
        binary::write_u32le(changes,0);
        binary::write_u64le(changes,0);
        binary::write_u64le(changes,0);
    }
    if wosapi::call(wosapi::DARWIN_kevent,kq,wosapi::address(changes),2,0,0,0) < 0 {
        let _ = native_ctl(kq,0,0);
        return -1;
    }
    return kq;
}

fn desktop_release_shutdown(fd: i64) {
    let _ = native_ctl(fd,0,0);
    let _ = wosapi::call(wosapi::DARWIN_signal,2,0);
    let _ = wosapi::call(wosapi::DARWIN_signal,15,0);
}

fn desktop_parallelism() -> i64 {
    let count = wosapi::call(wosapi::DARWIN_sysconf,58); // _SC_NPROCESSORS_ONLN
    return if count > 0 { count } else { 1 };
}

fn desktop_join(pid: i64, cancel: bool) -> i64 {
    if pid <= 0 { return -1; }
    if cancel { let _ = wosapi::call(wosapi::DARWIN_kill,pid,9); }
    var status: u8[4] = [0;4];
    loop {
        let rc = wosapi::call(wosapi::DARWIN_waitpid,pid,wosapi::address(status),0);
        if rc == -1004 { continue; }
        return if rc == pid { binary::u32le(status,0) as i64 } else { -1 };
    }
}

// Use the current executable's path and a fresh process image. Descriptors
// 3 and 4 are the control and data sockets. They may originally have been
// numbered in the reverse order, so duplicate above both before spawning.
fn desktop_start(control: i64, data: i64, marker: const u8[:]) -> i64 {
    var executable: u8[>..] = [];
    executable.resize(4096,0);
    var size: u8[4] = [0,16,0,0];
    if wosapi::call(wosapi::DARWIN_NSGetExecutablePath,wosapi::address(executable),wosapi::address(size)) != 0 { return -1; }
    var packed: u8[>..] = [];
    packed.append(marker);
    packed.push(0);
    let argv = args();
    for i in 1..argv.len { packed.append(argv[i]); packed.push(0); }
    var words: u8[>..] = [];
    wproc::pointers(packed,words);
    var empty: u8[8] = [0;8];
    var actions: u8[8] = [0;8];
    var attr: u8[8] = [0;8];
    let a = wosapi::address(actions);
    let at = wosapi::address(attr);
    if wosapi::call(wosapi::DARWIN_posix_spawnattr_init,at) != 0 { return -1; }
    if wosapi::call(wosapi::DARWIN_posix_spawn_file_actions_init,a) != 0 {
        let _ = wosapi::call(wosapi::DARWIN_posix_spawnattr_destroy,at);
        return -1;
    }
    let ctl = wosapi::call(wosapi::DARWIN_fcntl,control,0,5);
    let sock = if data < 0 { -1 } else { wosapi::call(wosapi::DARWIN_fcntl,data,0,5) };
    var pid: u8[4] = [0;4];
    // CLOEXEC_DEFAULT, private process group, explicit descriptor list.
    let ok = ctl >= 0 && (data < 0 || sock >= 0) &&
        wosapi::call(wosapi::DARWIN_posix_spawnattr_setflags,at,0x4002) == 0 &&
        wosapi::call(wosapi::DARWIN_posix_spawnattr_setpgroup,at,0) == 0 &&
        wosapi::call(wosapi::DARWIN_posix_spawn_file_actions_addopen,a,0,wosapi::address("/dev/null\x00"),0,0) == 0 &&
        wosapi::call(wosapi::DARWIN_posix_spawn_file_actions_addinherit_np,a,1) == 0 &&
        wosapi::call(wosapi::DARWIN_posix_spawn_file_actions_addinherit_np,a,2) == 0 &&
        wosapi::call(wosapi::DARWIN_posix_spawn_file_actions_adddup2,a,ctl,3) == 0 &&
        (sock < 0 || wosapi::call(wosapi::DARWIN_posix_spawn_file_actions_adddup2,a,sock,4) == 0) &&
        wosapi::call(wosapi::DARWIN_posix_spawn,wosapi::address(pid),wosapi::address(executable),a,at,
                     wosapi::address(words),wosapi::address(empty)) == 0;
    if ctl >= 0 { let _ = native_ctl(ctl,0,0); }
    if sock >= 0 { let _ = native_ctl(sock,0,0); }
    let _ = wosapi::call(wosapi::DARWIN_posix_spawn_file_actions_destroy,a);
    let _ = wosapi::call(wosapi::DARWIN_posix_spawnattr_destroy,at);
    return if ok { binary::u32le(pid,0) as i64 } else { -1 };
}

fn desktop_receive(with_data: bool) -> i64, i64 {
    let ctl = net_accept(3);
    let sock = if with_data { net_accept(4) } else { -1 };
    return ctl,sock;
}
