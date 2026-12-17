namespace waot;

import aot.a64_asm;
import binary;

// SSL_CTX_set_alpn_select_cb. Both trusted Unix linkers pass the server
// preference list from permanent image storage to SSL_select_next_proto.
// A non-null callback argument restricts the choice to HTTP/1.1.
fn a64_alpn_args(a: A64Asm&) {
    a64_frame(a,16,true);
    a64_str64_uoff(a,30,31,0);
    a64_mov_rr(a,true,0,1);
    a64_mov_rr(a,true,1,2);
    a64_mov_rr(a,true,10,5);
    a64_mov_rr(a,false,5,4);
    a64_mov_rr(a,true,4,3);
    let protocols = "\x02h2\x08http/1.1";
    a64_emit(a,0x10000042); // adr x2,.+8
    a64_emit(a,0x14000004); // b .+16
    for i in 3 { a64_emit(a,binary::u32le(protocols,4*i)); }
    a64_mov_imm64(a,3,protocols.len as u64);
    let offer = a64_new_label(a);
    a64_cmp(a,10,31,0,offer);
    a64_mov_imm64(a,3,(protocols.len-3) as u64);
    a64_emit(a,0x91000c42); // add x2,x2,#3
    a64_bind(a,offer);
}

fn a64_alpn_result(a: A64Asm&) {
    a64_emit(a,0x7100041f); // cmp w0,#1
    a64_emit(a,0x1a9f07e0); // cset w0,ne
    a64_add_rr(a,false,0,0,0);
    a64_ldr64_uoff(a,30,31,0);
    a64_frame(a,16,false);
    a64_ret(a);
}
