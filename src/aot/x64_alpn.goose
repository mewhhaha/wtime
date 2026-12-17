namespace waot;

import aot.x64_asm;

// SSL_CTX_set_alpn_select_cb. Both trusted Unix linkers pass the server
// preference list from permanent image storage to SSL_select_next_proto.
// A non-null callback argument restricts the choice to HTTP/1.1.
fn x64_alpn_args(a: X64Asm&) {
    x64_push(a,RBX);
    x64_mov_rr(a,true,RDI,RSI);
    x64_mov_rr(a,true,RSI,RDX);
    x64_mov_rr(a,true,R10,R9);
    x64_mov_rr(a,false,R9,R8);
    x64_mov_rr(a,true,R8,RCX);
    let protocols = "\x02h2\x08http/1.1";
    let at = x64_new_label(a);
    let next = x64_new_label(a);
    x64_jmp(a,next);
    x64_bind(a,at);
    a.code.append(protocols);
    x64_bind(a,next);
    x64_lea_rip(a,RDX,0,at);
    x64_mov_ri32(a,RCX,protocols.len as u32);
    let offer = x64_new_label(a);
    x64_cmp_ri(a,true,R10,0);
    x64_jcc(a,CC_E,offer);
    x64_add_ri(a,true,RDX,3);
    x64_mov_ri32(a,RCX,protocols.len as u32-3);
    x64_bind(a,offer);
}

fn x64_alpn_result(a: X64Asm&) {
    x64_cmp_ri(a,false,RAX,1);
    a.code.append("\x0f\x95\xc0\x0f\xb6\xc0"); // setne al; movzx eax,al
    x64_add_rr(a,false,RAX,RAX);
    x64_pop(a,RBX);
    x64_ret(a);
}
