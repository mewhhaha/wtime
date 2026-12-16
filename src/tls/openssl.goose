namespace wtssl;

// Linux host-only table in the private linker. Order must agree with the slots below.
let SYMBOLS: const u8[:][42] = [
    "TLS_client_method",
    "TLS_server_method",
    "SSL_CTX_new",
    "SSL_CTX_free",
    "SSL_CTX_ctrl",
    "SSL_CTX_set_verify",
    "SSL_CTX_set_default_verify_paths",
    "SSL_CTX_get_cert_store",
    "SSL_CTX_use_certificate",
    "SSL_CTX_use_PrivateKey",
    "PEM_read_bio_PrivateKey",
    "EVP_PKEY_free",
    "SSL_CTX_check_private_key",
    "SSL_CTX_set_alpn_select_cb",
    "SSL_set_alpn_protos",
    "SSL_new",
    "SSL_free",
    "SSL_ctrl",
    "SSL_set_fd",
    "SSL_set1_host",
    "SSL_set_hostflags",
    "SSL_get0_param",
    "X509_VERIFY_PARAM_set1_ip_asc",
    "SSL_connect",
    "SSL_accept",
    "SSL_get_error",
    "SSL_get_verify_result",
    "SSL_get0_alpn_selected",
    "SSL_select_next_proto",
    "SSL_read",
    "SSL_write",
    "SSL_pending",
    "SSL_shutdown",
    "ERR_clear_error",
    "BIO_new_mem_buf",
    "BIO_free",
    "PEM_read_bio_X509_AUX",
    "X509_STORE_add_cert",
    "X509_free",
    "CRYPTO_memcmp",
    "SSL_CTX_set_default_passwd_cb",
    "ERR_peek_last_error",
];

let TLS_client_method: i64 = 0;
let TLS_server_method: i64 = 1;
let SSL_CTX_new: i64 = 2;
let SSL_CTX_free: i64 = 3;
let SSL_CTX_ctrl: i64 = 4;
let SSL_CTX_set_verify: i64 = 5;
let SSL_CTX_set_default_verify_paths: i64 = 6;
let SSL_CTX_get_cert_store: i64 = 7;
let SSL_CTX_use_certificate: i64 = 8;
let SSL_CTX_use_PrivateKey: i64 = 9;
let PEM_read_bio_PrivateKey: i64 = 10;
let EVP_PKEY_free: i64 = 11;
let SSL_CTX_check_private_key: i64 = 12;
let SSL_CTX_set_alpn_select_cb: i64 = 13;
let SSL_set_alpn_protos: i64 = 14;
let SSL_new: i64 = 15;
let SSL_free: i64 = 16;
let SSL_ctrl: i64 = 17;
let SSL_set_fd: i64 = 18;
let SSL_set1_host: i64 = 19;
let SSL_set_hostflags: i64 = 20;
let SSL_get0_param: i64 = 21;
let X509_VERIFY_PARAM_set1_ip_asc: i64 = 22;
let SSL_connect: i64 = 23;
let SSL_accept: i64 = 24;
let SSL_get_error: i64 = 25;
let SSL_get_verify_result: i64 = 26;
let SSL_get0_alpn_selected: i64 = 27;
let SSL_select_next_proto: i64 = 28;
let SSL_read: i64 = 29;
let SSL_write: i64 = 30;
let SSL_pending: i64 = 31;
let SSL_shutdown: i64 = 32;
let ERR_clear_error: i64 = 33;
let BIO_new_mem_buf: i64 = 34;
let BIO_free: i64 = 35;
let PEM_read_bio_X509_AUX: i64 = 36;
let X509_STORE_add_cert: i64 = 37;
let X509_free: i64 = 38;
let CRYPTO_memcmp: i64 = 39;
let SSL_CTX_set_default_passwd_cb: i64 = 40;
let ERR_peek_last_error: i64 = 41;
let ALPN_CALLBACK: i64 = SYMBOLS.len;
let REJECT_PASSWORD: i64 = SYMBOLS.len+1;
