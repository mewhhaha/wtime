namespace wwasi;

import wasi.tls_types;

// As in the default Rust build, an HTTPS request without a TLS provider
// returns TLS-protocol-error. Sending it as plain HTTP is never permitted.
let TLS_AVAILABLE = false;

fn tls_add_root(config: TlsConfig&, pem: const u8[:]) {
    let _ = config;
    let _ = pem;
}

fn tls_server_config(config: TlsConfig&, cert: const u8[:], key: const u8[:], h2: bool) -> const u8[:] {
    let _ = config;
    let _ = cert;
    let _ = key;
    let _ = h2;
    return "HTTPS server TLS termination requires building wtime-component-host with --features tls";
}

fn tls_release(config: TlsConfig&) { let _ = config; }
fn tls_close(stream: TlsStream&, graceful: bool = false) { let _ = stream; let _ = graceful; }
fn tls_pending(stream: const TlsStream&) -> bool { let _ = stream; return false; }
fn tls_pair(pair: u8[:]) -> i64 { let _ = pair; return -38; }
fn tls_accept(stream: TlsStream&, config: const TlsConfig&, fd: i64) -> bool {
    let _ = stream; let _ = config; let _ = fd; return false;
}
fn tls_connect(stream: TlsStream&, config: TlsConfig&, fd: i64, host: const u8[:], ip: bool, h2: bool) -> i64 {
    let _ = stream; let _ = config; let _ = fd; let _ = host; let _ = ip; let _ = h2;
    return 12;
}
fn tls_handshake(stream: TlsStream&, server: bool) -> i64 { let _ = stream; let _ = server; return 12; }
fn tls_read(stream: TlsStream&, buf: u8[:]) -> i64 { let _ = stream; let _ = buf; return -38; }
fn tls_write(stream: TlsStream&, buf: const u8[:]) -> i64 { let _ = stream; let _ = buf; return -38; }
