namespace waot;

import aot.x64_asm;
import aot.x64_host;
import tls.openssl;
import aot.x64_alpn;

// A call from the trusted process helper to one of the enumerated
// libssl/libcrypto functions. All arguments are integer or pointer slots.
fn x64_host_tls(a: X64Asm&, fail: i64) {
    let dispatch = x64_new_label(a);
    let table = x64_new_label(a);
    let select = x64_new_label(a);
    let password = x64_new_label(a);
    let get_password = x64_new_label(a);
    let finish = x64_new_label(a);
    x64_jmp(a,dispatch);
    x64_bind(a,table);
    a.tls_table = a.fixups.len;
    x64_lea_rip(a,R11,2,0);
    x64_ret(a);

    // SSL_CTX_set_alpn_select_cb. Use the supported protocol list in
    // server order. A non-overlapping offer is a fatal negotiation error.
    x64_bind(a,select);
    x64_alpn_args(a);
    x64_call(a,table);
    x64_mov_rm(a,true,R11,R11,(wtssl::SSL_select_next_proto*8) as i32);
    a.code.append("\x41\xff\xd3"); // call r11
    x64_alpn_result(a);
    x64_bind(a,password);
    x64_xor_rr(a,false,RAX,RAX); // never prompt on a server's stdin
    x64_ret(a);

    x64_bind(a,dispatch);
    x64_mov_rm(a,true,R10,RSP,8);
    x64_cmp_ri(a,true,R10,wtssl::ALPN_CALLBACK as i32);
    let invoke = x64_new_label(a);
    x64_jcc(a,CC_B,invoke);
    x64_jcc(a,CC_A,get_password);
    x64_lea_rip(a,RAX,0,select);
    x64_jmp(a,finish);
    x64_bind(a,get_password);
    x64_cmp_ri(a,true,R10,wtssl::REJECT_PASSWORD as i32);
    x64_jcc(a,CC_NE,fail);
    x64_lea_rip(a,RAX,0,password);
    x64_jmp(a,finish);
    x64_bind(a,invoke);
    let regs: u8[5] = [RDI,RSI,RDX,RCX,R8];
    for reg,i in regs { x64_mov_rm(a,true,reg,RSP,48-8*(i as i32)); }
    x64_call(a,table);
    x64_push(a,RBX);
    x64_mov_rr(a,true,RBX,RSP);
    a.code.append("\x48\x83\xe4\xf0"); // and rsp,-16
    a.code.append("\x43\xff\x14\xd3"); // call [r11+r10*8]
    x64_mov_rr(a,true,RSP,RBX);
    x64_pop(a,RBX);
    x64_bind(a,finish);
    host_return(a,6,true);
}
