namespace wwasi;

import std;
import binary;
import tls.openssl;
import tls.roots;
import wasi.tls_types;

// Staged only in the component host. No TLS handle or pointer is a guest
// value. Buffers passed by address are borrowed for one synchronous call.
let TLS_AVAILABLE = true;
extern fn tls_address(bytes: const u8[:]) -> i64 = "wt_tls_address";
extern fn tls_call(a: i64,b: i64,c: i64,d: i64,e: i64,slot: i64) -> i64 = "wt_tls_call";
extern fn tls_pair(pair: u8[:]) -> i64 = "wt_tls_pair";

fn ssl(slot: i64,a: i64 = 0,b: i64 = 0,c: i64 = 0,d: i64 = 0) -> i64 {
    return tls_call(a,b,c,d,0,slot);
}

fn tls_context(server: bool) -> i64 {
    if ssl(-1) < 0 { return 0; }
    let method = ssl(if server { wtssl::TLS_server_method } else { wtssl::TLS_client_method });
    if method == 0 { return 0; }
    let ctx = ssl(wtssl::SSL_CTX_new,method);
    if ctx == 0 { return 0; }
    // TLS 1.2 minimum. A suspended nonblocking write can continue from
    // relocated arena storage, with exactly the original length and data.
    if ssl(wtssl::SSL_CTX_ctrl,ctx,123,0x303) != 1 || (ssl(wtssl::SSL_CTX_ctrl,ctx,33,2)&2) == 0 {
        let _ = ssl(wtssl::SSL_CTX_free,ctx);
        return 0;
    }
    let _ = ssl(wtssl::SSL_CTX_set_default_passwd_cb,ctx,ssl(wtssl::REJECT_PASSWORD));
    return ctx;
}

fn tls_release(config: TlsConfig&) {
    if !config.borrowed {
        if config.client != 0 { let _ = ssl(wtssl::SSL_CTX_free,config.client); }
        if config.server != 0 { let _ = ssl(wtssl::SSL_CTX_free,config.server); }
    }
    config = TlsConfig {};
}

fn tls_client_context(config: TlsConfig&) -> bool {
    if config.invalid_roots { return false; }
    if config.client != 0 { return true; }
    let ctx = tls_context(false);
    if ctx == 0 { return false; }
    let _ = ssl(wtssl::SSL_CTX_set_verify,ctx,1,0);
    // Do not inherit SSL_CERT_FILE or SSL_CERT_DIR from the host.
    if config.default_roots && tls_certificates(ctx,wtssl::PUBLIC_ROOTS,false) != wtssl::ROOT_COUNT {
        let _ = ssl(wtssl::SSL_CTX_free,ctx);
        return false;
    }
    config.client = ctx;
    return true;
}

fn tls_pem(bytes: const u8[:]) -> i64 {
    if bytes.len <= 0 || bytes.len > 0x7fffffff { return 0; }
    return ssl(wtssl::BIO_new_mem_buf,tls_address(bytes),bytes.len);
}

// Use the bytes read through the host's file API once. The provider
// never reopens a path or reads a password from the process's stdin.
fn tls_certificates(ctx: i64, pem: const u8[:], server: bool) -> i64 {
    let source = tls_pem(pem);
    if source == 0 { return 0; }
    var n: i64 = 0;
    loop {
        let _ = ssl(wtssl::ERR_clear_error);
        let cert = ssl(wtssl::PEM_read_bio_X509_AUX,source,0,ssl(wtssl::REJECT_PASSWORD));
        if cert == 0 {
            // PEM_R_NO_START_LINE marks the end of the chain.
            let error = ssl(wtssl::ERR_peek_last_error);
            if error != 0 && (error&0x7fffff) != 108 { n = -1; }
            break;
        }
        var ok = false;
        if !server {
            let store = ssl(wtssl::SSL_CTX_get_cert_store,ctx);
            ok = store != 0 && ssl(wtssl::X509_STORE_add_cert,store,cert) == 1;
        } else if n == 0 {
            ok = ssl(wtssl::SSL_CTX_use_certificate,ctx,cert) == 1;
        } else {
            // SSL_CTX_add1_chain_cert retains a reference.
            ok = ssl(wtssl::SSL_CTX_ctrl,ctx,89,1,cert) == 1;
        }
        let _ = ssl(wtssl::X509_free,cert);
        if !ok { n = -1; break; }
        n += 1;
    }
    let _ = ssl(wtssl::BIO_free,source);
    return n;
}

fn tls_add_root(config: TlsConfig&, pem: const u8[:]) {
    if !tls_client_context(config) || tls_certificates(config.client,pem,false) <= 0 {
        // Surface a bad CA as a request error when HTTPS is used.
        config.invalid_roots = true;
    }
}

fn tls_server_config(config: TlsConfig&, cert: const u8[:], key: const u8[:], h2: bool) -> const u8[:] {
    let ctx = tls_context(true);
    if ctx == 0 { return "failed to configure TLS server protocol versions"; }
    let count = tls_certificates(ctx,cert,true);
    if count <= 0 {
        let _ = ssl(wtssl::SSL_CTX_free,ctx);
        if count == 0 { return "TLS certificate file contains no PEM certificates"; }
        return "invalid PEM certificate chain";
    }
    let source = tls_pem(key);
    var priv: i64 = 0;
    if source != 0 {
        priv = ssl(wtssl::PEM_read_bio_PrivateKey,source,0,ssl(wtssl::REJECT_PASSWORD));
        let _ = ssl(wtssl::BIO_free,source);
    }
    if priv == 0 {
        let _ = ssl(wtssl::SSL_CTX_free,ctx);
        return "TLS private key file contains no PEM private key";
    }
    let ok = ssl(wtssl::SSL_CTX_use_PrivateKey,ctx,priv) == 1 && ssl(wtssl::SSL_CTX_check_private_key,ctx) == 1;
    let _ = ssl(wtssl::EVP_PKEY_free,priv);
    if !ok {
        let _ = ssl(wtssl::SSL_CTX_free,ctx);
        return "invalid TLS server certificate or private key: keys may not be consistent: KeyMismatch";
    }
    let _ = ssl(wtssl::SSL_CTX_set_alpn_select_cb,ctx,ssl(wtssl::ALPN_CALLBACK),if h2 { 0 } else { 1 });
    if config.server != 0 { let _ = ssl(wtssl::SSL_CTX_free,config.server); }
    config.server = ctx;
    return "";
}

fn tls_close(stream: TlsStream&, graceful: bool = false) {
    if stream.session != 0 {
        if graceful { let _ = ssl(wtssl::SSL_shutdown,stream.session); }
        let _ = ssl(wtssl::SSL_free,stream.session);
        stream = TlsStream {};
    }
}

fn tls_attach(stream: TlsStream&, ctx: i64, fd: i64) -> bool {
    if ctx == 0 || fd < 0 || stream.session != 0 { return false; }
    let handle = ssl(wtssl::SSL_new,ctx);
    if handle == 0 { return false; }
    if ssl(wtssl::SSL_set_fd,handle,fd) != 1 {
        let _ = ssl(wtssl::SSL_free,handle);
        return false;
    }
    stream.session = handle;
    return true;
}

fn tls_accept(stream: TlsStream&, config: const TlsConfig&, fd: i64) -> bool {
    return tls_attach(stream,config.server,fd);
}

fn tls_connect(stream: TlsStream&, config: TlsConfig&, fd: i64, host: const u8[:], ip: bool, h2: bool) -> i64 {
    if host.len == 0 || host.len > 512 { return 35; }
    for ch in host { if ch == 0 { return 35; } }
    if !tls_client_context(config) { return 37; }
    if !tls_attach(stream,config.client,fd) { return 12; }
    stream.check_public = config.default_roots;
    let handle = stream.session;
    var name: u8[..513] = "";
    name.append(host);
    name.push(0);
    let ptr = tls_address(name);
    var ok = false;
    if ip {
        let param = ssl(wtssl::SSL_get0_param,handle);
        ok = param != 0 && ssl(wtssl::X509_VERIFY_PARAM_set1_ip_asc,param,ptr) == 1;
    } else {
        // Verify the SAN, without partial wildcards or CN fallback. Only a
        // DNS name is sent as the server name extension.
        let _ = ssl(wtssl::SSL_set_hostflags,handle,0x24);
        ok = ssl(wtssl::SSL_set1_host,handle,ptr) == 1 && ssl(wtssl::SSL_ctrl,handle,55,0,ptr) == 1;
    }
    let protocols = "\x02h2\x08http/1.1";
    let offered = protocols[if h2 { 0 } else { 3 }..];
    if !ok || ssl(wtssl::SSL_set_alpn_protos,handle,tls_address(offered),offered.len) != 0 {
        tls_close(stream);
        return 12;
    }
    return -1;
}

fn tls_h2(handle: i64) -> bool {
    var selected: u8[16] = [0;16];
    let _ = ssl(wtssl::SSL_get0_alpn_selected,handle,tls_address(selected),tls_address(selected[8..]));
    let ptr,_ = binary::read_i64le(selected,0);
    return binary::u32le(selected,8) == 2 && ptr != 0 && ssl(wtssl::CRYPTO_memcmp,ptr,tls_address("h2"),2) == 0;
}

// SSL_get_error must run on this thread immediately after the operation.
fn tls_result(stream: TlsStream&, value: i64) -> i64 {
    let n = value as! i32;
    stream.interest = 0;
    if n > 0 { return n; }
    let err = ssl(wtssl::SSL_get_error,stream.session,n);
    if err == 2 || err == 3 {
        stream.interest = if err == 2 { 1 } else { 4 };
        return -11;
    }
    if err == 6 { return 0; }
    if err == 1 {
        // OpenSSL SSL_AD_REASON_OFFSET is 1000. A TLS 1.3 peer can
        // reject a missing client certificate after SSL_connect returns.
        let reason = ssl(wtssl::ERR_peek_last_error)&0x7fffff;
        if reason >= 1000 && reason <= 1255 { stream.alert = reason-1000; }
    }
    return -104;
}

// One webpki anchor has an extra permitted DNS subtree absent from its
// self-signed certificate. Apply the provider's name constraints to the
// verified path before exposing any application bytes. This includes the
// other SANs on a leaf, not just the requested host.
fn tls_anchor_allows(handle: i64, constrained: const u8[:]) -> bool {
    let chain = ssl(wtssl::SSL_get0_verified_chain,handle);
    if chain == 0 { return false; }
    let count = ssl(wtssl::OPENSSL_sk_num,chain) as! i32;
    if count <= 0 { return false; }
    let root = ssl(wtssl::OPENSSL_sk_value,chain,count-1);
    let digest = ssl(wtssl::EVP_sha256);
    var hash: u8[32] = [0;32];
    if root == 0 || digest == 0 || ssl(wtssl::X509_digest,root,digest,tls_address(hash),0) != 1 { return false; }
    if hash[..] != constrained { return true; }
    let source = tls_pem(wtssl::DNS_CONSTRAINT);
    if source == 0 { return false; }
    let nc = ssl(wtssl::ASN1_item_d2i_bio,ssl(wtssl::NAME_CONSTRAINTS_it),source,0);
    let _ = ssl(wtssl::BIO_free,source);
    if nc == 0 { return false; }
    var ok = true;
    for i in 0..count-1 {
        let cert = ssl(wtssl::OPENSSL_sk_value,chain,i);
        if cert == 0 || ssl(wtssl::NAME_CONSTRAINTS_check,cert,nc) != 0 { ok = false; break; }
    }
    let _ = ssl(wtssl::NAME_CONSTRAINTS_free,nc);
    return ok;
}

// Returns -2 while blocked, -1 when ready, otherwise a WASI HTTP error.
fn tls_handshake(stream: TlsStream&, server: bool) -> i64 {
    let handle = stream.session;
    let _ = ssl(wtssl::ERR_clear_error);
    let op = if server { wtssl::SSL_accept } else { wtssl::SSL_connect };
    let n = tls_result(stream,ssl(op,handle));
    if n == -11 { return -2; }
    if n != 1 {
        if !server && ssl(wtssl::SSL_get_verify_result,handle) != 0 { return 13; }
        if stream.alert >= 0 { return 14; }
        return 12;
    }
    if !server && ssl(wtssl::SSL_get_verify_result,handle) != 0 { return 13; }
    if !server && stream.check_public && !tls_anchor_allows(handle,wtssl::RESTRICTED_ROOT) { return 13; }
    stream.h2 = tls_h2(handle);
    return -1;
}

fn tls_pending(stream: const TlsStream&) -> bool {
    return stream.session != 0 && ssl(wtssl::SSL_pending,stream.session) > 0;
}

fn tls_read(stream: TlsStream&, buf: u8[:]) -> i64 {
    let ptr = tls_address(buf);
    let _ = ssl(wtssl::ERR_clear_error);
    return tls_result(stream,ssl(wtssl::SSL_read,stream.session,ptr,buf.len));
}

fn tls_write(stream: TlsStream&, buf: const u8[:]) -> i64 {
    let ptr = tls_address(buf);
    let _ = ssl(wtssl::ERR_clear_error);
    return tls_result(stream,ssl(wtssl::SSL_write,stream.session,ptr,buf.len));
}
