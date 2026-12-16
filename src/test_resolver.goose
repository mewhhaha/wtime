import std;
import os;
import wasi.context;
import wasi.resolver;

fn main() {
    let port, ok = parse_int(args()[1]);
    assert(ok && port > 0 && port < 65536);
    var r = wwasi::Resolver {};
    var ctx = wwasi::Preview2 {};
    assert(wwasi::resolve_name(ctx,"localhost",r) == 1);
    ctx.allow_loopback = true;
    assert(wwasi::resolve_name(ctx,"alias.test",r) == 1);
    assert(wwasi::resolve_name(ctx,"bad host",r) == 3);
    assert(wwasi::resolve_name(ctx,"[::1]",r) == 0 && r.answers.len == 1);
    assert(r.answers[0].addr[0] == 10 && r.answers[0].addr[23] == 1);

    var local = wwasi::Resolver {};
    wwasi::hosts_lookup("alias.test","127.0.0.8\tname ALIAS.test # comment\n127.0.0.9 name # alias.test\n::1 alias.test",local);
    assert(local.answers.len == 2 && local.answers[0].addr[7] == 8 && local.answers[1].addr[0] == 10);

    let config = "# nameserver ignored\n nameserver\t127.0.0.1 # local only\n";
    var result = wwasi::Resolver {};
    wwasi::dns_servers("Service.test",config,port,result);
    assert(result.answers.len == 3);
    assert(result.answers[0].addr[0] == 2 && result.answers[0].addr[7] == 5);
    assert(result.answers[1].addr[0] == 2 && result.answers[1].addr[7] == 6);
    assert(result.answers[2].addr[0] == 10 && result.answers[2].addr[23] == 1);
    var missing = wwasi::Resolver {};
    wwasi::dns_servers("absent.test",config,port,missing);
    assert(missing.answers.len == 0);
}
