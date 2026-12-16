namespace waot;

import aot.a64_asm;
import tls.openssl;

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
    a64_frame(a,16,true);
    a64_str64_uoff(a,30,31,0);
    a64_mov_rr(a,true,0,1);
    a64_mov_rr(a,true,1,2);
    a64_mov_rr(a,true,10,5);
    a64_mov_rr(a,false,5,4);
    a64_mov_rr(a,true,4,3);
    let protocols = "\x02h2\x08http/1.1";
    a64_rodata(a,2,protocols);
    a64_mov_imm64(a,3,protocols.len as u64);
    let offer = a64_new_label(a);
    a64_cmp(a,10,31,0,offer);
    a64_mov_imm64(a,3,(protocols.len-3) as u64);
    a64_emit(a,0x91000c42); // add x2,x2,#3
    a64_bind(a,offer);
    a64_bl(a,table);
    a64_ldr64_uoff(a,9,9,(wtssl::SSL_select_next_proto*8) as u32);
    a64_emit(a,0xd63f0120); // blr x9
    a64_emit(a,0x7100041f); // cmp w0,#1
    a64_emit(a,0x1a9f07e0); // cset w0,ne
    a64_add_rr(a,false,0,0,0);
    a64_ldr64_uoff(a,30,31,0);
    a64_frame(a,16,false);
    a64_ret(a);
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
