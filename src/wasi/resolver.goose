namespace wwasi;

import std;
import binary;
import os;
import wasi.context;
import wasi.native;
import wasi.socket_io;
import wasi.name_service;
import wasi.system_lookup;

fn numeric_ipv4(text: const u8[:], out: u8[:]) -> bool {
    var start: i64 = 0;
    var n: i64 = 0;
    var value: i64 = 0;
    for i in text.len+1 {
        if i == text.len || text[i] == '.' {
            if n == 4 || i == start || (i-start > 1 && text[start] == '0') { return false; }
            out[n] = value as u8;
            n += 1;
            start = i+1;
            value = 0;
        } else {
            if text[i] < '0' || text[i] > '9' { return false; }
            value = 10*value+(text[i] as i64)-48;
            if value > 255 { return false; }
        }
    }
    return n == 4;
}

fn numeric_ipv6(text: const u8[:], out: u8[:]) -> bool {
    var i: i64 = 0;
    var n: i64 = 0;
    var gap: i64 = -1;
    if text.len >= 2 && text[0] == ':' && text[1] == ':' { i = 2; gap = 0; }
    while i < text.len {
        let start = i;
        if n >= 16 { return false; }
        var v: i64 = 0;
        while i < text.len && text[i] != ':' {
            if text[i] == '.' {
                if n > 12 || !numeric_ipv4(text[start..], out[n..]) { return false; }
                n += 4;
                i = text.len;
                break;
            }
            let d = parse_digit(text[i], 16);
            if d < 0 || i-start >= 4 { return false; }
            v = v*16+d;
            i += 1;
        }
        if i == start { return false; }
        if i == text.len && contains_dot(text[start..]) { break; }
        out[n] = (v >> 8) as u8;
        out[n+1] = v as! u8;
        n += 2;
        if i == text.len { break; }
        i += 1;
        if i == text.len { return false; }
        if text[i] == ':' {
            if gap >= 0 { return false; }
            gap = n;
            i += 1;
        }
    }
    if gap < 0 { return n == 16; }
    if n >= 16 { return false; }
    for j in n-gap { out[15-j] = out[n-1-j]; }
    for j in 16-n { out[gap+j] = 0; }
    return true;
}

fn contains_dot(text: const u8[:]) -> bool {
    for c in text { if c == '.' { return true; } }
    return false;
}

fn parse_ip(text: const u8[:], ip: ResolvedAddress&) -> bool {
    if numeric_ipv4(text,ip.addr[4..8]) { ip.addr[0] = 2; return true; }
    ip = ResolvedAddress {};
    if numeric_ipv6(text,ip.addr[8..24]) { ip.addr[0] = 10; return true; }
    return false;
}

fn ipv4_mapped(addr: const u8[:]) -> bool {
    if addr[0] != 10 || addr[18] != 255 || addr[19] != 255 { return false; }
    for i in 8..18 { if addr[i] != 0 { return false; } }
    return true;
}

fn loopback_addresses(r: Resolver&) {
    var v6 = ResolvedAddress {};
    v6.addr[0] = 10;
    v6.addr[23] = 1;
    add_address(r,v6);
    var v4 = ResolvedAddress {};
    v4.addr[0] = 2;
    v4.addr[4] = 127;
    v4.addr[7] = 1;
    add_address(r,v4);
}

// Tokenize only one line at a time. Aliases after a comment are ignored.
fn dns_word(line: const u8[:], pos: i64&) -> const u8[:] {
    while pos < line.len && line[pos] <= 32 { pos += 1; }
    let start = pos;
    while pos < line.len && line[pos] > 32 && line[pos] != '#' { pos += 1; }
    return line[start..pos];
}

fn hosts_lookup(host: const u8[:], data: const u8[:], r: Resolver&) {
    var start: i64 = 0;
    for end in data.len+1 {
        if end < data.len && data[end] != 10 { continue; }
        let line = data[start..end];
        start = end+1;
        var pos: i64 = 0;
        let ip = dns_word(line,pos);
        var matched = false;
        loop {
            let alias = dns_word(line,pos);
            if alias.len == 0 { break; }
            if dns_equal(host,alias) { matched = true; }
        }
        if matched {
            var addr = ResolvedAddress {};
            if parse_ip(ip,addr) {
                add_address(r,addr);
            }
        }
    }
}

fn dns_u16(data: const u8[:], pos: i64) -> i64 {
    return (data[pos] as i64)*256+data[pos+1];
}

// Expand to lower-case wire labels, preserving label boundaries. Follow only
// earlier suffixes and keep the caller's cursor just after the first pointer.
fn dns_name(data: const u8[:], pos: i64&, name: u8[..255]&) -> bool {
    name.clear();
    var at = pos;
    var jumped = false;
    var limit = at;
    for _ in 160 {
        if at >= data.len { return false; }
        let n = data[at] as i64;
        if n >= 192 {
            if at+2 > data.len { return false; }
            let dest = dns_u16(data,at) & 16383;
            if dest < 12 || dest >= limit { return false; }
            if !jumped { pos = at+2; jumped = true; }
            at = dest;
            limit = dest;
        } else {
            at += 1;
            if n > 63 || at+n > data.len || name.len+n+1 > 255 { return false; }
            name.push(n as u8);
            if n == 0 {
                if !jumped { pos = at; }
                return true;
            }
            for b in data[at..at+n] { name.push(dns_lower(b)); }
            at += n;
        }
    }
    return false;
}

fn dns_question(host: const u8[:], kind: u8, query: u8[>..]&) -> bool {
    if host.len == 0 || host.len > 253 { return false; }
    query.append([0,0,1,0,0,1,0,0,0,0,0,0]);
    if !random_bytes(query[..2]) { return false; }
    var start: i64 = 0;
    for i in host.len+1 {
        if i < host.len && host[i] != '.' {
            if host[i] <= 32 || host[i] == ':' || host[i] == '/' || host[i] == 92 { return false; }
            continue;
        }
        if i == start || i-start > 63 { return false; }
        query.push((i-start) as u8);
        for b in host[start..i] { query.push(dns_lower(b)); }
        start = i+1;
    }
    query.append([0,0,kind,0,1]);
    return true;
}

fn dns_reply(query: const u8[:], data: const u8[:], r: Resolver&, truncated: bool&) -> bool {
    truncated = false;
    if data.len < 12 || data[..2] != query[..2] || (data[2]&0xf8) != 0x80 || dns_u16(data,4) != 1 { return false; }
    var pos: i64 = 12;
    var owner: u8[..255] = "";
    if !dns_name(data,pos,owner) || owner != query[12..query.len-4] || pos+4 > data.len ||
        data[pos..pos+4] != query[query.len-4..] { return false; }
    // Only a matching response can request a TCP retry. Never publish
    // answers from the incomplete datagram.
    if (data[2]&2) != 0 { truncated = true; return false; }
    let kind = dns_u16(data,pos);
    pos += 4;
    let rc = data[3]&15;
    if rc != 0 { return rc == 3; }
    var answers = Resolver {};
    for _ in dns_u16(data,6) {
        var label: u8[..255] = "";
        if !dns_name(data,pos,label) || pos+10 > data.len { return false; }
        let ty = dns_u16(data,pos);
        let class = dns_u16(data,pos+2);
        let n = dns_u16(data,pos+8);
        pos += 10;
        let end = pos+n;
        if end > data.len { return false; }
        if class == 1 && label == owner {
            if ty == 5 {
                if !dns_name(data,pos,owner) || pos != end { return false; }
            } else if ty == kind && ((ty == 1 && n == 4) || (ty == 28 && n == 16)) {
                var ip = ResolvedAddress {};
                ip.addr[0] = if ty == 1 { 2 } else { 10 };
                let begin: i64 = if ty == 1 { 4 } else { 8 };
                ip.addr[begin..begin+n].move_from(data[pos..end]);
                add_address(answers,ip);
            }
        }
        pos = end;
    }
    for ip in answers.answers { add_address(r,ip); }
    return true;
}

fn dns_next(q: DnsLookup&, success: bool) {
    if q.tcp >= 0 { let _ = native_ctl(q.tcp,0,0); q.tcp = -1; }
    q.pos = 0;
    q.question.clear();
    if !q.ipv6 && q.udp >= 0 && clock_ns() < q.until {
        q.answered = success;
        q.ipv6 = true;
        q.phase = DnsPhase.Send;
        return;
    }
    dns_close(q);
    if q.result.answers.len > 0 { service_finish(q,NS_SUCCESS); return; }
    // Try another suffix only on a completed negative answer.
    if q.ipv6 && success && q.answered { q.name += 1; q.server = 0; }
    else { q.server += 1; }
    q.phase = DnsPhase.Begin;
}

fn dns_socket(q: const DnsLookup&) -> i64,u32 {
    if q.tcp >= 0 {
        return q.tcp, if q.phase == DnsPhase.Connect || q.phase == DnsPhase.Write || q.phase == DnsPhase.ResolveWrite { 4 } else { 1 };
    }
    return q.udp, if q.phase == DnsPhase.Send { 4 } else { 1 };
}

// tcp_data grows only on a TCP response. Slots stay separate even if
// several lookups are parked partway through reading a length prefix.
fn dns_step(q: DnsLookup&, tcp_data: u8[>..]&, slot: i64) -> bool {
    var empty: u8[0] = [];
    let base = slot*65536;
    for _ in 32 {
        let now = clock_ns();
        if q.phase == DnsPhase.Done || now >= q.deadline {
            dns_close(q);
            q.phase = DnsPhase.Done;
            return true;
        }
        if q.phase == DnsPhase.System {
            if !system_lookup_step(q) { return false; }
            dns_close(q);
            q.phase = DnsPhase.Done;
            return true;
        }
        if q.phase == DnsPhase.Service {
            let item = q.services[q.service];
            if item.source == NameSource.Files {
                var files: u8[>..] = [];
                if read_file("/etc/hosts",files) && files.len <= 1048576 {
                    let end = q.host.len - (if q.host[q.host.len-1] == '.' { 1 } else { 0 });
                    hosts_lookup(q.host[..end],files,q.result);
                    service_finish(q,if q.result.answers.len > 0 { NS_SUCCESS } else { NS_NOTFOUND });
                } else { service_finish(q,NS_UNAVAIL); }
            } else if item.source == NameSource.Dns {
                var config: u8[>..] = [];
                if read_file("/etc/resolv.conf",config) && config.len <= 65536 {
                    q.servers.clear();
                    q.names.clear();
                    q.server = 0;
                    q.name = 0;
                    dns_plan(q.host,config,53,q,q.deadline);
                    q.phase = DnsPhase.Begin;
                } else { service_finish(q,NS_UNAVAIL); }
            } else if item.source == NameSource.Resolve {
                resolve_start(q);
            } else { service_finish(q,NS_UNAVAIL); }
            continue;
        }
        if q.phase == DnsPhase.ResolveWrite || q.phase == DnsPhase.ResolveRead {
            if !resolve_step(q,tcp_data,base) { return false; }
            continue;
        }
        if q.server >= q.servers.len || q.name >= q.names.len {
            service_finish(q,if q.name >= q.names.len && q.names.len > 0 { NS_NOTFOUND } else { NS_UNAVAIL });
            continue;
        }
        var server = q.servers[q.server];
        if q.phase == DnsPhase.Begin {
            q.ipv6 = false;
            q.answered = false;
            q.until = if q.deadline < now+1000000000 { q.deadline } else { now+1000000000 };
            q.udp = native_socket(0,server.addr[0],2,server.addr);
            if q.udp < 0 || native_socket(2,q.udp,0,server.addr) != 0 {
                dns_close(q);
                q.server += 1;
                continue;
            }
            q.phase = DnsPhase.Send;
        } else if now >= q.until {
            dns_next(q,false);
        } else if q.phase == DnsPhase.Send {
            if q.question.len == 0 {
                var query: u8[>..] = [];
                if !dns_question(q.names[q.name].name,if q.ipv6 { 28 } else { 1 },query) {
                    dns_next(q,false);
                    continue;
                }
                q.question.push((query.len>>8) as u8);
                q.question.push(query.len as! u8);
                q.question.append(query);
            }
            let n = native_send(q.udp,q.question[2..],[]);
            if n == -11 || n == -4 { return false; }
            if n != q.question.len-2 { dns_next(q,false); continue; }
            q.phase = DnsPhase.Datagram;
        } else if q.phase == DnsPhase.Datagram {
            var packet: u8[4096] = [0;4096];
            let n = native_recv(q.udp,packet,empty);
            if n == -11 || n == -4 { return false; }
            if n < 0 { dns_next(q,false); continue; }
            var truncated = false;
            if dns_reply(q.question[2..],packet[..n],q.result,truncated) { dns_next(q,true); continue; }
            if !truncated { continue; }
            q.tcp = native_socket(0,server.addr[0],1,server.addr);
            if q.tcp < 0 { dns_next(q,false); continue; }
            let rc = native_socket(2,q.tcp,0,server.addr);
            if rc == -115 { q.phase = DnsPhase.Connect; return false; }
            if rc != 0 { dns_next(q,false); continue; }
            q.phase = DnsPhase.Write;
        } else if q.phase == DnsPhase.Connect {
            let ready = wait_socket(q.tcp,4,0);
            if ready == 0 || ready == -4 { return false; }
            if ready < 0 || native_socket(8,q.tcp,0,server.addr) != 0 { dns_next(q,false); continue; }
            q.phase = DnsPhase.Write;
        } else if q.phase == DnsPhase.Write {
            let n = native_send(q.tcp,q.question[q.pos..],"");
            if n == -11 || n == -4 { return false; }
            if n <= 0 { dns_next(q,false); continue; }
            q.pos += n;
            if q.pos == q.question.len {
                q.pos = 0;
                q.size = 2;
                q.phase = DnsPhase.Length;
            }
        } else {
            if tcp_data.len < base+q.size { tcp_data.resize(base+q.size,0); }
            let n = native_recv(q.tcp,tcp_data[base+q.pos..base+q.size],empty);
            if n == -11 || n == -4 { return false; }
            if n <= 0 { dns_next(q,false); continue; }
            q.pos += n;
            if q.pos < q.size { continue; }
            if q.phase == DnsPhase.Length {
                q.size = dns_u16(tcp_data,base);
                if q.size < 12 { dns_next(q,false); continue; }
                q.pos = 0;
                q.phase = DnsPhase.Read;
            } else {
                var truncated = false;
                let ok = dns_reply(q.question[2..],tcp_data[base..base+q.size],q.result,truncated);
                dns_next(q,ok);
            }
        }
    }
    return false;
}

fn dns_add(q: DnsLookup&, host: const u8[:]) {
    var item = DnsCandidate {};
    item.name.append(host);
    q.names.push(item);
}

// Try search suffixes only after a completed negative answer. A timed-out
// server is not a negative answer. Share one deadline across all candidates.
fn dns_plan(name: const u8[:], config: const u8[:], port: i64, q: DnsLookup&,
               deadline: i64 = 9223372036854775807) {
    if name.len == 0 || name.len > 254 { return; }
    let absolute = name[name.len-1] == '.';
    let host = name[..if absolute { name.len-1 } else { name.len }];
    if host.len == 0 || host.len > 253 || host[host.len-1] == '.' { return; }
    let budget = clock_ns()+3000000000;
    q.deadline = if deadline < budget { deadline } else { budget };
    var ndots: i64 = 1;
    var dots: i64 = 0;
    for b in host { if b == '.' { dots += 1; } }
    var first: i64 = 0;
    var last: i64 = 0;
    var start: i64 = 0;
    for end in config.len+1 {
        if end < config.len && config[end] != 10 { continue; }
        let line = config[start..end];
        start = end+1;
        var pos: i64 = 0;
        let directive = dns_word(line,pos);
        if directive == "nameserver" && q.servers.len < 3 {
            var server = ResolvedAddress {};
            if parse_ip(dns_word(line,pos),server) {
                server.addr[2] = (port>>8) as u8;
                server.addr[3] = port as! u8;
                q.servers.push(server);
            }
        } else if directive == "domain" || directive == "search" {
            let base = end-line.len;
            first = base+pos;
            last = end;
            if directive == "domain" {
                let _ = dns_word(line,pos);
                last = base+pos;
            }
        }
        else if directive == "options" {
            while pos < line.len {
                let opt = dns_word(line,pos);
                if opt.len == 0 { break; }
                if opt.len <= 6 || opt[..6] != "ndots:" { continue; }
                var n: i64 = 0;
                for b in opt[6..] {
                    if b < '0' || b > '9' { n = -1; break; }
                    n = 10*n+(b as i64)-48;
                    if n > 15 { n = 15; }
                }
                if n >= 0 { ndots = n; }
            }
        }
    }
    let suffixes = config[first..last];
    var tried_bare = absolute || dots >= ndots;
    if tried_bare {
        dns_add(q,host);
        if absolute { return; }
    }
    var pos: i64 = 0;
    var candidate: u8[..253] = "";
    // Limit expansion of a local resolver configuration, including when
    // the configured server responds immediately to every candidate.
    for _ in 32 {
        let word = dns_word(suffixes,pos);
        if word.len == 0 { break; }
        let suffix = word[..if word[word.len-1] == '.' { word.len-1 } else { word.len }];
        if suffix.len == 0 {
            if tried_bare { continue; }
            tried_bare = true;
            dns_add(q,host);
            continue;
        }
        if host.len+1+suffix.len > 253 { continue; }
        candidate.clear();
        candidate.append(host);
        candidate.push('.');
        candidate.append(suffix);
        dns_add(q,candidate);
    }
    if !tried_bare { dns_add(q,host); }
}

fn dns_servers(name: const u8[:], config: const u8[:], port: i64, r: Resolver&,
               deadline: i64 = 9223372036854775807) {
    var q = DnsLookup {};
    dns_plan(name,config,port,q,deadline);
    dns_wait(q,r);
}

fn dns_wait(q: DnsLookup&, r: Resolver&) {
    var tcp: u8[>..] = [];
    while !dns_step(q,tcp,0) {
        let fd,events = dns_socket(q);
        let left = q.until-clock_ns();
        if fd >= 0 && left > 0 { let _ = wait_socket(fd,events,(left+999999)/1000000); }
    }
    r = q.result;
}

fn lookup_host(name: const u8[:], r: Resolver&, deadline: i64 = 9223372036854775807) {
    var q = DnsLookup {};
    system_plan(name,q,deadline);
    dns_wait(q,r);
}

// Reuse slots, never tokens. Late cancellation must not close a new
// caller's descriptor even when the kernel reuses the same fd.
fn dns_begin(ctx: Preview2&, name: const u8[:], deadline: i64) -> u64 {
    var slot: i64 = 0;
    while slot < ctx.dns_jobs.len && ctx.dns_jobs[slot].token != 0 { slot += 1; }
    if slot >= ctx.max_sockets || slot >= 64 { return 0; }
    var q = DnsLookup {};
    if ctx.dns_config.len > 0 {
        dns_plan(name,ctx.dns_config,ctx.dns_port,q,deadline);
        if q.names.len == 0 || q.servers.len == 0 { return 0; }
    } else {
        system_plan(name,q,deadline);
        if q.phase == DnsPhase.Done { return 0; }
    }
    ctx.dns_next_token += 1;
    q.token = ctx.dns_next_token;
    if slot == ctx.dns_jobs.len { ctx.dns_jobs.push(q); }
    else { ctx.dns_jobs[slot] = q; }
    return q.token;
}

fn dns_interest(ctx: const Preview2&, token: u64, poll: u8[>..]&) {
    for q in ctx.dns_jobs {
        if q.token == token {
            let fd,events = dns_socket(q);
            if fd >= 0 {
                binary::write_u32le(poll,fd as u32);
                binary::write_u32le(poll,events);
            }
            return;
        }
    }
}

fn dns_cancel(ctx: Preview2&, token: u64) {
    if token == 0 { return; }
    for i in ctx.dns_jobs.len {
        if ctx.dns_jobs[i].token == token {
            dns_close(ctx.dns_jobs[i]);
            ctx.dns_jobs[i].token = 0;
            return;
        }
    }
}

fn dns_poll(ctx: Preview2&, token: u64, r: Resolver&) -> bool {
    if token == 0 { return true; }
    for i in ctx.dns_jobs.len {
        if ctx.dns_jobs[i].token != token { continue; }
        if !dns_step(ctx.dns_jobs[i],ctx.dns_tcp,i) { return false; }
        r = ctx.dns_jobs[i].result;
        ctx.dns_jobs[i].token = 0;
        return true;
    }
    return true;
}

fn net_allowed(ctx: const Preview2&, addr: const u8[:]) -> bool {
    if ctx.allow_net { return true; }
    if !ctx.allow_loopback { return false; }
    if addr[0] == 2 { return addr[4] == 127; }
    if addr[0] != 10 { return false; }
    for i in 8..18 { if addr[i] != 0 { return false; } }
    if addr[18] == 255 && addr[19] == 255 { return addr[20] == 127; }
    for i in 18..23 { if addr[i] != 0 { return false; } }
    return addr[23] == 1;
}

let DNS_PENDING: u64 = 0xffffffff;

// Check the hostname grant before consulting host files or opening a socket.
// A granted HTTP name only permits lookup here. Sends still check the port.
fn resolve_name(ctx: const Preview2&, name: const u8[:], r: Resolver&, granted: bool = false, postpone: bool = false) -> u64 {
    if name.len == 0 || name.len > 255 { return 3; }
    for b in name { if b <= 32 || b == '/' || b == 92 { return 3; } }
    let brackets = name.len > 1 && name[0] == '[' && name[name.len-1] == ']';
    let literal = name[(if brackets { 1 } else { 0 })..(if brackets { name.len-1 } else { name.len })];
    var ip = ResolvedAddress {};
    if parse_ip(literal,ip) {
        if !granted && !net_allowed(ctx,ip.addr) { return 1; }
        r.answers.push(ip);
    } else if dns_equal(name,"localhost") {
        if !ctx.allow_loopback && !ctx.allow_net && !granted { return 1; }
        loopback_addresses(r);
    } else {
        if !ctx.allow_net && !granted { return 1; }
        if postpone { return DNS_PENDING; }
        lookup_host(name,r);
        if r.answers.len == 0 { r.error = 18; }
    }
    return 0;
}
