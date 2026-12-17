namespace waot;

import aot.a64_asm;
import tls.openssl;
import aot.a64_alpn;

// The private helper passes five integer or pointer arguments in X0-X4
// and a slot in X5. Preserve LR around the system library and callbacks.
fn a64_host_tls(a: A64Asm&, fail: i64) {
    let table = a64_new_label(a);
    let invoke = a64_new_label(a);
    let password = a64_new_label(a);
    let finish = a64_new_label(a);
    a64_mov_imm64(a,9,wtssl::ALPN_CALLBACK as u64);
    a64_cmp(a,5,9,3,invoke);
    a64_bcond(a,8,password);
    a64_emit(a,0x10000040); // adr x0,.+8
    a64_b(a,finish);

    // SSL_CTX_set_alpn_select_cb, server preference h2 then HTTP/1.1.
    a64_alpn_args(a);
    a64_bl(a,table);
    a64_ldr64_uoff(a,9,9,(wtssl::SSL_select_next_proto*8) as u32);
    a64_emit(a,0xd63f0120); // blr x9
    a64_alpn_result(a);
    a64_bind(a,password);
    a64_mov_imm64(a,9,wtssl::REJECT_PASSWORD as u64);
    a64_cmp(a,5,9,1,fail);
    a64_emit(a,0x10000040);
    a64_b(a,finish);
    a64_mov_imm64(a,0,0);
    a64_ret(a);

    a64_bind(a,table);
    a.tls_table = a.ro_refs.len+1;
    a64_rodata_at(a,9,0);
    a64_ret(a);
    a64_bind(a,invoke);
    a64_frame(a,16,true);
    a64_str64_uoff(a,30,31,0);
    a64_bl(a,table);
    a64_emit(a,0xf8657929); // ldr x9,[x9,x5,lsl #3]
    a64_emit(a,0xd63f0120); // blr x9
    a64_ldr64_uoff(a,30,31,0);
    a64_frame(a,16,false);
    a64_bind(a,finish);
}
