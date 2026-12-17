namespace wwasi;

import platform.call;
import tls.openssl;
import wasi.network_platform;
import wasi.channel;

fn tls_address(bytes: const u8[:]) -> i64 { return wosapi::address(bytes); }

fn tls_call(a: i64, b: i64, c: i64, d: i64, e: i64, slot: i64) -> i64 {
    // Darwin suppresses SIGPIPE per socket. Winsock has no such signal.
    if slot == -1 { return 0; }
    if slot < 0 || slot > wtssl::REJECT_PASSWORD { return -1; }
    let arg = if slot == wtssl::SSL_set_fd { net_handle(b) } else { b };
    return wosapi::call(wtssl::TOOL_SLOT+slot,a,arg,c,d,e);
}

fn tls_pair(pair: u8[:]) -> i64 { return stream_pair(pair); }
