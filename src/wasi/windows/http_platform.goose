namespace wwasi;

import std;
import os;
import binary;
import platform.metadata;
import platform.files;
import platform.call;
import wasi.file_platform;
import wasi.network_platform;
import aot.windows_process;

struct DesktopShutdown { drained: i64 = 0, }

fn desktop_shutdown(state: DesktopShutdown&, repeat: bool = false) -> i64 {
    let ev = wosapi::call(wosapi::WINDOWS_CreateEventW,0,if repeat { 0 } else { 1 },0,0);
    if ev <= 0 { return -1; }
    let drained = wosapi::call(wosapi::WINDOWS_CreateEventW,0,1,0,0);
    if drained <= 0 || ev >= wosapi::WAIT_EVENT ||
        (wosapi::call(wosapi::WINDOWS_SetConsoleCtrlHandler,ev,1,drained)&0xffffffff) == 0 {
        if drained > 0 { wproc::close_handle(drained); }
        wproc::close_handle(ev);
        return -1;
    }
    state.drained = drained;
    return ev+wosapi::WAIT_EVENT;
}

fn desktop_release_shutdown(state: DesktopShutdown&, fd: i64) {
    let _ = wosapi::call(wosapi::WINDOWS_SetEvent,state.drained);
    let _ = wosapi::call(wosapi::WINDOWS_SetConsoleCtrlHandler,0,0);
    // One installation per serve process. An in-flight console callback
    // can still access either handle after removal, so let exit close them.
}

// The listener loop uses an auto-reset event, so each wake is consumed
// by just one wait. The HTTP server keeps its manual-reset event.
fn desktop_take_shutdown(fd: i64, ms: i64) -> i64 {
    let rc = wosapi::call(wosapi::WINDOWS_WaitForSingleObject,fd-wosapi::WAIT_EVENT,ms)&0xffffffff;
    if rc == 258 { return 0; }
    return if rc == 0 { 1 } else { -5 };
}

fn desktop_parallelism() -> i64 {
    let count = wosapi::call(wosapi::WINDOWS_GetActiveProcessorCount,65535)&0xffffffff;
    return if count == 0 { 1 } else { count };
}

// The two private handles are owned by this process until the child
// exits. Closing the job on cancellation also stops nested stream workers.
fn desktop_join(id: i64, cancel: bool) -> i64 {
    if id <= 0 { return -1; }
    let job = id>>32;
    let child = id&0xffffffff;
    if cancel { let _ = wosapi::call(wosapi::WINDOWS_TerminateJobObject,job,1); }
    var raw: u8[11] = [0;11];
    let off = win_align_off(raw);
    let code = raw[off..off+4];
    let ok = (wosapi::call(wosapi::WINDOWS_WaitForSingleObject,child,if cancel { 2000 } else { 0xffffffff })&0xffffffff) == 0 &&
        (wosapi::call(wosapi::WINDOWS_GetExitCodeProcess,child,wosapi::address(code))&0xffffffff) != 0;
    wproc::close_handle(child);
    wproc::close_handle(job);
    return if ok { binary::u32le(code,0) as i64 } else { -1 };
}

fn desktop_copy_gate(id: i64, gate: i64) -> i64 {
    var raw: u8[15] = [0;15];
    let off = win_align_off(raw);
    let copy = raw[off..off+8];
    if (wosapi::call(wosapi::WINDOWS_DuplicateHandle,-1,gate,id&0xffffffff,
        wosapi::address(copy),0,0,2)&0xffffffff) == 0 { return -1; }
    return binary::u64le(copy,0) as! i64;
}

fn worker_output(which: i64) -> i64 {
    let src = wosapi::call(wosapi::WINDOWS_GetStdHandle,which);
    var raw: u8[15] = [0;15];
    let off = win_align_off(raw);
    let copy = raw[off..off+8];
    if src == 0 || src == -1 || (wosapi::call(wosapi::WINDOWS_DuplicateHandle,-1,src,-1,
        wosapi::address(copy),0,1,2)&0xffffffff) == 0 { return -1; }
    return binary::u64le(copy,0) as! i64;
}

// Only the read end of the initialization pipe and standard output/error
// cross CreateProcess. Transfer sockets separately to the assigned PID.
fn worker_create(input: i64, output: i64, err: i64, marker: const u8[:], pi: u8[:]) -> bool {
    // Winsock can expand %SystemRoot% when loading service providers.
    // Keep the worker environment separate from both parent and guest.
    var root: u8[>..] = [];
    if !wproc::variable("SystemRoot",root) || !wproc::absolute(root) { return false; }
    var env: u8[>..] = [];
    win_wide(env,"SystemRoot=");
    win_wide(env,root);
    binary::write_u32le(env,0);
    var image: u8[>..] = [];
    image.resize(65536,0);
    let len = wosapi::call(wosapi::WINDOWS_GetModuleFileNameW,0,wosapi::address(image),32768)&0xffffffff;
    if len == 0 || len >= 32768 { return false; }
    let argv = args();
    var cmd: u8[>..] = [];
    wproc::quote(cmd,marker);
    for i in 1..argv.len { wproc::quote(cmd,argv[i]); }
    var line: u8[>..] = [];
    win_wide(line,cmd);
    binary::write_u16le(line,0);
    var raw: u8[151] = [0;151]; // 24 (handles) + 8 (size) + 112 (si) + 7 (align)
    let off = win_align_off(raw);
    let handles = raw[off..off+24];
    let size = raw[off+24..off+32];
    let si = raw[off+32..off+144];
    file_word(handles,0,input as u64);
    file_word(handles,8,output as u64);
    file_word(handles,16,err as u64);
    let _ = wosapi::call(wosapi::WINDOWS_InitializeProcThreadAttributeList,0,1,0,wosapi::address(size));
    let bytes = binary::u64le(size,0);
    if bytes == 0 || bytes > 65536 { return false; }
    var list: u8[>..] = [];
    list.resize(bytes as i64,0);
    let attrs = wosapi::address(list);
    if (wosapi::call(wosapi::WINDOWS_InitializeProcThreadAttributeList,attrs,1,0,wosapi::address(size))&0xffffffff) == 0 { return false; }
    si[0] = 112;
    si[61] = 1;
    si[80..104].move_from(handles);
    file_word(si,104,attrs as u64);
    let ok = (wosapi::call(wosapi::WINDOWS_UpdateProcThreadAttribute,attrs,0,0x20002,wosapi::address(handles),24,0,0)&0xffffffff) != 0 &&
        (wosapi::call(wosapi::WINDOWS_CreateProcessW,wosapi::address(image),wosapi::address(line),0,0,
             1,0x80604,wosapi::address(env),0,wosapi::address(si),wosapi::address(pi))&0xffffffff) != 0;
    let _ = wosapi::call(wosapi::WINDOWS_DeleteProcThreadAttributeList,attrs);
    return ok;
}

fn worker_transfer(pipe: i64, pid: i64, fd: i64) -> bool {
    var raw: u8[643] = [0;643]; // 628 (info) + 4 pad + 4 (wrote) + 7 (align)
    let off = win_align_off(raw);
    let info = raw[off..off+628];
    let wrote = raw[off+632..off+636];
    return (wosapi::call(wosapi::WINDOWS_WSADuplicateSocketW,net_handle(fd),pid,wosapi::address(info))&0xffffffff) == 0 &&
        (wosapi::call(wosapi::WINDOWS_WriteFile,pipe,wosapi::address(info),info.len,wosapi::address(wrote),0)&0xffffffff) != 0 &&
        binary::u32le(wrote,0) == info.len;
}

fn desktop_start(control: i64, data: i64, marker: const u8[:]) -> i64 {
    var raw: u8[191] = [0;191]; // 16 (pipe) + 24 (pi) + 144 (limits) + 7 (align)
    let off = win_align_off(raw);
    let pipe = raw[off..off+16];
    let pi = raw[off+16..off+40];
    let limits = raw[off+40..off+184];
    if (wosapi::call(wosapi::WINDOWS_CreatePipe,wosapi::address(pipe),wosapi::address(pipe)+8,0,4096)&0xffffffff) == 0 { return -1; }
    let input = binary::u64le(pipe,0) as! i64;
    let writer = binary::u64le(pipe,8) as! i64;
    let out = worker_output(-11);
    let err = worker_output(-12);
    let launched = out > 0 && err > 0 && (wosapi::call(wosapi::WINDOWS_SetHandleInformation,input,1,1)&0xffffffff) != 0 &&
        worker_create(input,out,err,marker,pi);
    wproc::close_handle(input);
    wproc::close_handle(out);
    wproc::close_handle(err);
    if !launched { wproc::close_handle(writer); return -1; }
    let child = binary::u64le(pi,0) as! i64;
    let thread = binary::u64le(pi,8) as! i64;
    let pid = binary::u32le(pi,16) as i64;
    let job = wosapi::call(wosapi::WINDOWS_CreateJobObjectW,0,0);
    limits[17] = 0x20; // JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
    let ok = child > 0 && child <= 0xffffffff && job > 0 && job <= 0x7fffffff &&
        (wosapi::call(wosapi::WINDOWS_SetInformationJobObject,job,9,wosapi::address(limits),144)&0xffffffff) != 0 &&
        (wosapi::call(wosapi::WINDOWS_AssignProcessToJobObject,job,child)&0xffffffff) != 0 &&
        worker_transfer(writer,pid,control) && (data < 0 || worker_transfer(writer,pid,data)) &&
        (wosapi::call(wosapi::WINDOWS_ResumeThread,thread)&0xffffffff) != 0xffffffff;
    wproc::close_handle(writer);
    wproc::close_handle(thread);
    if ok { return (job<<32)|child; }
    let _ = wosapi::call(wosapi::WINDOWS_TerminateProcess,child,1);
    wproc::close_handle(job);
    wproc::close_handle(child);
    return -1;
}

fn worker_socket(input: i64) -> i64 {
    var raw: u8[643] = [0;643]; // 628 (info) + 4 pad + 4 (n) + 7 (align)
    let off = win_align_off(raw);
    let info = raw[off..off+628];
    let n = raw[off+632..off+636];
    if (wosapi::call(wosapi::WINDOWS_ReadFile,input,wosapi::address(info),info.len,wosapi::address(n),0)&0xffffffff) == 0 ||
        binary::u32le(n,0) != info.len { return -1; }
    let start = win_start_socket();
    if start < 0 { return start; }
    let socket = wosapi::call(wosapi::WINDOWS_WSASocketW,-1,-1,-1,wosapi::address(info),0,0x81);
    if socket == -1 {
        let error = socket_result(socket);
        let _ = wosapi::call(wosapi::WINDOWS_WSACleanup);
        return error;
    }
    return win_prepare_socket(socket);
}

fn desktop_receive(with_data: bool) -> i64, i64 {
    let input = wosapi::call(wosapi::WINDOWS_GetStdHandle,-10);
    let control = worker_socket(input);
    let data = if control >= 0 && with_data { worker_socket(input) } else { -1 };
    wproc::close_handle(input);
    if control < 0 || (with_data && data < 0) {
        var line: u8[>..] = [];
        format(line,"wtime-run: HTTP worker failed to receive socket: ",if control < 0 { control } else { data },"\n");
        write_stderr(line);
    }
    return control,data;
}

fn worker_trace_enabled() -> bool {
    var value: u8[>..] = [];
    return wproc::variable("WTIME_HTTP_DRAIN_TRACE",value) && value == "1";
}

fn worker_exited(id: i64) -> bool {
    return (wosapi::call(wosapi::WINDOWS_WaitForSingleObject,id&0xffffffff,0)&0xffffffff) == 0;
}
