import std;
import os;
import binary;
import wasi.tls;
import wasi.tls_types;
import wasi.native;

// The loopback peer uses a test CA. Apply the same permitted subtree to
// this verified chain without altering the installed default anchor set.
fn main() {
    let argv = args();
    if argv.len != 7 { exit(2); }
    var roots: u8[>..] = [];
    var leaf: u8[>..] = [];
    var key: u8[>..] = [];
    var digest: u8[>..] = [];
    assert(read_file(argv[1],roots) && read_file(argv[2],leaf) && read_file(argv[3],key));
    assert(read_file(argv[4],digest) && digest.len == 32);
    var cfg = wwasi::TlsConfig { default_roots: false, .. };
    wwasi::tls_add_root(cfg,roots);
    assert(wwasi::tls_server_config(cfg,leaf,key,false) == "");
    var client = wwasi::TlsStream {};
    var server = wwasi::TlsStream {};
    var pair: u8[8] = [0;8];
    assert(wwasi::tls_pair(pair) == 0);
    let left = binary::u32le(pair,0);
    let right = binary::u32le(pair,4);
    assert(wwasi::tls_connect(client,cfg,left,argv[5],false,false) == -1);
    assert(wwasi::tls_accept(server,cfg,right));
    var a: i64 = -2;
    var b: i64 = -2;
    for _ in 32 {
        if a == -2 { a = wwasi::tls_handshake(client,false); }
        if b == -2 { b = wwasi::tls_handshake(server,true); }
        if a != -2 && b != -2 { break; }
    }
    assert(a == -1 && b == -1);
    assert(wwasi::tls_anchor_allows(client.session,digest) == (argv[6] == "allow"));
    wwasi::tls_close(client);
    wwasi::tls_close(server);
    let _ = wwasi::native_ctl(left,0,0);
    let _ = wwasi::native_ctl(right,0,0);
    wwasi::tls_release(cfg);
}
