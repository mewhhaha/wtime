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
    var retry = wwasi::Resolver {};
    wwasi::dns_servers("retrial.test",config,port,retry);
    assert(retry.answers.len == 3);
    for i in retry.answers.len { assert(retry.answers[i].addr[..] == result.answers[i].addr[..]); }
    var short = wwasi::Resolver {};
    wwasi::dns_servers("partial.test",config,port,short);
    assert(short.answers.len == 0);
    var missing = wwasi::Resolver {};
    wwasi::dns_servers("absent.test",config,port,missing);
    assert(missing.answers.len == 0);
    // The TCP peer withholds the second length byte until we close.
    var stalled = wwasi::Resolver {};
    let deadline = clock_ns()+250000000;
    wwasi::dns_servers("stalled.test",config,port,stalled,deadline);
    assert(stalled.answers.len == 0 && clock_ns() >= deadline);
    let search = "nameserver 127.0.0.1\ndomain ignored.test\nsearch missing.test second.test. # tail\noptions timeout:2 ndots:2 # tail\n";
    for name in ["api","api.team","api.team.test","api.","missing"] {
        var answer = wwasi::Resolver {};
        wwasi::dns_servers(name,search,port,answer);
        if name == "api." { assert(answer.answers.len == 0); }
        else { assert(answer.answers.len == 1 && answer.answers[0].addr[7] == 1); }
    }
    var domain = wwasi::Resolver {};
    wwasi::dns_servers("host","nameserver 127.0.0.1\nsearch ignored.test\ndomain last.test\n",port,domain);
    assert(domain.answers.len == 1);
}
