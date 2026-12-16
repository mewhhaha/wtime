namespace wwasi;

import std;
import os;
import json;
import wasi.context;
import wasi.native;

fn dns_lower(b: u8) -> u8 {
    if b >= 'A' && b <= 'Z' { return b+32; }
    return b;
}

fn dns_equal(a: const u8[:], b: const u8[:]) -> bool {
    if a.len != b.len { return false; }
    for i in a.len { if dns_lower(a[i]) != dns_lower(b[i]) { return false; } }
    return true;
}

fn add_address(r: Resolver&, ip: ResolvedAddress) {
    if r.answers.len >= 32 { return; }
    for old in r.answers { if old.addr[..24] == ip.addr[..24] { return; } }
    r.answers.push(ip);
}

let NS_SUCCESS: u8 = 1;
let NS_NOTFOUND: u8 = 2;
let NS_UNAVAIL: u8 = 4;
let NS_TRYAGAIN: u8 = 8;

fn ns_actions(item: NameService&, list: const u8[:]) {
    var i: i64 = 0;
    while i < list.len {
        while i < list.len && list[i] <= 32 { i += 1; }
        let invert = i < list.len && list[i] == '!';
        if invert { i += 1; }
        let key = i;
        while i < list.len && list[i] != '=' && list[i] > 32 { i += 1; }
        let status = list[key..i];
        while i < list.len && list[i] <= 32 { i += 1; }
        if i >= list.len || list[i] != '=' { return; }
        i += 1;
        while i < list.len && list[i] <= 32 { i += 1; }
        let value = i;
        while i < list.len && list[i] > 32 { i += 1; }
        var bit: u8 = 0;
        if dns_equal(status,"success") { bit = NS_SUCCESS; }
        else if dns_equal(status,"notfound") { bit = NS_NOTFOUND; }
        else if dns_equal(status,"unavail") { bit = NS_UNAVAIL; }
        else if dns_equal(status,"tryagain") { bit = NS_TRYAGAIN; }
        else { continue; }
        if invert { bit = bit ^ 15; }
        if dns_equal(list[value..i],"return") { item.stop = item.stop | bit; }
        else if dns_equal(list[value..i],"continue") { item.stop = item.stop & (15 ^ bit); }
    }
}

// Read the hosts database in order. Unsupported modules are unavailable,
// so their own UNAVAIL rule determines whether another backend may run.
fn service_order(data: const u8[:], q: DnsLookup&) {
    var start: i64 = 0;
    for end in data.len+1 {
        if end < data.len && data[end] != 10 { continue; }
        let line = data[start..end];
        start = end+1;
        var pos: i64 = 0;
        while pos < line.len && line[pos] <= 32 { pos += 1; }
        if pos+5 >= line.len || !dns_equal(line[pos..pos+5],"hosts") { continue; }
        pos += 5;
        while pos < line.len && line[pos] <= 32 { pos += 1; }
        if pos >= line.len || line[pos] != ':' { continue; }
        pos += 1;
        while pos < line.len {
            if line[pos] <= 32 { pos += 1; continue; }
            if line[pos] == '#' { break; }
            if line[pos] == '[' {
                pos += 1;
                let at = pos;
                while pos < line.len && line[pos] != ']' { pos += 1; }
                if pos == line.len { break; }
                if q.services.len > 0 { ns_actions(q.services[q.services.len-1],line[at..pos]); }
                pos += 1;
                continue;
            }
            if q.services.len >= 32 { break; }
            let at = pos;
            while pos < line.len && line[pos] > 32 && line[pos] != '[' && line[pos] != '#' { pos += 1; }
            let word = line[at..pos];
            var item = NameService {};
            if dns_equal(word,"files") { item.source = NameSource.Files; }
            else if dns_equal(word,"resolve") { item.source = NameSource.Resolve; }
            else if dns_equal(word,"dns") { item.source = NameSource.Dns; }
            q.services.push(item);
        }
        break;
    }
    if q.services.len == 0 {
        q.services.push(NameService { source: NameSource.Files, .. });
        q.services.push(NameService { source: NameSource.Dns, .. });
    }
}

fn system_plan(host: const u8[:], q: DnsLookup&, deadline: i64) {
    let budget = clock_ns()+3000000000;
    q.deadline = if deadline < budget { deadline } else { budget };
    if host.len == 0 || host.len > 254 || host == "." { q.phase = DnsPhase.Done; return; }
    q.host.append(host);
    var config: u8[>..] = [];
    if !read_file("/etc/nsswitch.conf",config) || config.len > 65536 { config.clear(); }
    service_order(config,q);
    q.phase = DnsPhase.Service;
}

fn dns_close(q: DnsLookup&) {
    if q.tcp >= 0 { let _ = native_ctl(q.tcp,0,0); q.tcp = -1; }
    if q.udp >= 0 { let _ = native_ctl(q.udp,0,0); q.udp = -1; }
}

// The Linux defaults for destination scope, label and precedence. Treat
// IPv4-mapped addresses like IPv4 when comparing source and destination.
fn address_policy(addr: const u8[:]) -> i64,i64,i64 {
    var zero = true;
    for i in 8..18 { if addr[i] != 0 { zero = false; break; } }
    if addr[0] == 2 || (zero && addr[18] == 255 && addr[19] == 255) {
        let start = if addr[0] == 2 { 4 } else { 20 };
        let local = addr[start] == 127 || (addr[start] == 169 && addr[start+1] == 254);
        return (if local { 2 } else { 14 }),4,10;
    }
    if zero && addr[18] == 0 && addr[19] == 0 {
        if addr[20] == 0 && addr[21] == 0 && addr[22] == 0 && addr[23] == 1 { return 2,0,50; }
        return 14,3,20;
    }
    if addr[8] == 255 { return (addr[9] & 15) as i64,1,40; }
    if addr[8] == 254 && (addr[9] & 192) == 128 { return 2,1,40; }
    if addr[8] == 254 && (addr[9] & 192) == 192 { return 5,5,40; }
    if (addr[8] & 254) == 252 { return 14,6,40; }
    if addr[8] == 32 && addr[9] == 2 { return 14,2,30; }
    if addr[8] == 32 && addr[9] == 1 && addr[10] == 0 && addr[11] == 0 { return 14,7,40; }
    return 14,1,40;
}

// Route selection only. A datagram connect followed by getsockname
// discovers the source address without transmitting a packet.
fn destination_rank(ip: ResolvedAddress) -> i64 {
    let scope,label,priority = address_policy(ip.addr);
    var dst = ip;
    let fd = native_socket(0,dst.addr[0],2,dst.addr);
    var src = ResolvedAddress {};
    if fd < 0 { return 0; }
    let reachable = native_socket(2,fd,0,dst.addr) == 0 && native_socket(5,fd,0,src.addr) == 0;
    let _ = native_ctl(fd,0,0);
    if !reachable { return 0; }
    let src_scope,src_label,_ = address_policy(src.addr);
    var rank: i64 = 1;
    if scope == src_scope { rank += 4; }
    if label == src_label { rank += 2; }
    // Preserve provider order for equal routes. IPv4 prefix ranking
    // needs the interface netmask, which getsockname does not return.
    var prefix: i64 = 0;
    if src.addr[0] == 10 && ip.addr[0] == 10 {
        for i in 8..24 {
            let diff = src.addr[i] ^ ip.addr[i];
            if diff == 0 { prefix += 8; continue; }
            var mask: u8 = 128;
            while (diff & mask) == 0 { prefix += 1; mask = mask >> 1; }
            break;
        }
    }
    return ((rank*64+priority)*16+(15-scope))*256+prefix;
}

fn order_destinations(result: Resolver&) {
    var ranks: i64[32] = [0;32];
    for i in result.answers.len {
        var ip = result.answers[i];
        let rank = if result.answers.len > 1 { destination_rank(ip) } else { 0 };
        // WASI exposes the address only, without the route's scope ID.
        for j in 24..28 { ip.addr[j] = 0; }
        var k = i;
        while k > 0 && rank > ranks[k-1] {
            result.answers[k] = result.answers[k-1];
            ranks[k] = ranks[k-1];
            k -= 1;
        }
        result.answers[k] = ip;
        ranks[k] = rank;
    }
}

fn service_finish(q: DnsLookup&, outcome: u8) {
    dns_close(q);
    q.question.clear();
    q.pos = 0;
    if q.service+1 >= q.services.len || (q.services[q.service].stop & outcome) != 0 {
        if q.services.len > 0 { order_destinations(q.result); }
        q.phase = DnsPhase.Done;
        return;
    }
    q.result = Resolver {};
    q.service += 1;
    q.phase = DnsPhase.Service;
}

// systemd-resolved speaks Varlink over a fixed AF_UNIX stream. A lookup
// has one NUL-terminated request and one NUL-terminated reply. Do not mix
// these results with a second lookup against the global DNS server.
fn resolve_start(q: DnsLookup&) {
    var empty: u8[0] = [];
    q.tcp = native_socket(16,0,0,empty);
    if q.tcp < 0 { service_finish(q,NS_UNAVAIL); return; }
    var request: u8[>..] = [];
    request.append("{\"method\":\"io.systemd.Resolve.ResolveHostname\",\"parameters\":{\"name\":");
    json::format_string(request,q.host);
    request.append(",\"family\":0,\"flags\":0}}\x00");
    if request.len > 640 { service_finish(q,NS_NOTFOUND); return; }
    q.question.append(request);
    q.until = q.deadline;
    q.phase = DnsPhase.ResolveWrite;
}

// ResolveHostname only has integer and string metadata. Avoid
// converting address octets or 64-bit flag words to floating point.
fn resolved_uint(r: json::Reader&, limit: i64) -> i64 {
    let c = json::peek(r);
    let at = r.pos;
    var n: i64 = 0;
    while r.pos < r.text.len && r.text[r.pos] >= '0' && r.text[r.pos] <= '9' {
        n = n*10 + (r.text[r.pos] as i64)-48;
        r.pos += 1;
        if n > limit { json::fail(r,"integer out of range"); return 0; }
    }
    if at == r.pos || (c == '0' && r.pos > at+1) { json::fail(r,"expected an unsigned integer"); }
    return n;
}

fn resolved_metadata(r: json::Reader&) {
    let c = json::peek(r);
    if c == '"' {
        var str: u8[>..] = [];
        let _ = json::read_string(r,str);
    } else {
        if c == '-' { r.pos += 1; }
        let start = r.pos;
        while r.pos < r.text.len && r.text[r.pos] >= '0' && r.text[r.pos] <= '9' { r.pos += 1; }
        if r.pos == start { json::fail(r,"expected resolver metadata"); }
    }
}

fn resolve_address(r: json::Reader&, result: Resolver&) {
    var family: i64 = 0;
    var ifindex: i64 = 0;
    var bytes: u8[..16] = [];
    json::each_member(r) { key =>
        if key == "family" { family = resolved_uint(r,255); }
        else if key == "ifindex" { ifindex = resolved_uint(r,2147483647); }
        else if key == "address" {
            json::each_element(r) {
                let v = resolved_uint(r,255);
                if v < 0 || v > 255 || bytes.len >= 16 { json::fail(r,"invalid address byte"); }
                else { bytes.push(v as u8); }
            };
        } else { resolved_metadata(r); }
    };
    if (family == 2 && bytes.len == 4) || (family == 10 && bytes.len == 16) {
        var addr = ResolvedAddress {};
        addr.addr[0] = family as u8;
        let offset: i64 = if family == 2 { 4 } else { 8 };
        addr.addr[offset..offset+bytes.len].move_from(bytes);
        if family == 10 && bytes[0] == 254 && (bytes[1] & 192) == 128 {
            for j in 4 { addr.addr[24+j] = (ifindex >> (8*j)) as! u8; }
        }
        add_address(result,addr);
    } else { json::fail(r,"invalid address family or length"); }
}

fn resolve_reply(data: const u8[:], result: Resolver&) -> u8 {
    var rd = json::reader(data);
    var tmp: u8[>..] = [];
    var failure: u8 = 0;
    var answers = Resolver {};
    var present = false;
    json::each_member(rd) { field =>
        if field == "parameters" {
            json::each_member(rd) { k =>
                if k == "addresses" {
                    present = true;
                    json::each_element(rd) { resolve_address(rd,answers); };
                } else { resolved_metadata(rd); }
            };
        } else if field == "error" {
            let code = json::read_string(rd,tmp);
            failure = NS_NOTFOUND;
            if code == "io.systemd.Resolve.QueryTimedOut" || code == "io.systemd.Resolve.MaxAttemptsReached" {
                failure = NS_TRYAGAIN;
            } else if code == "org.varlink.service.MethodNotFound" || code == "org.varlink.service.InterfaceNotFound" {
                failure = NS_UNAVAIL;
            }
        } else { resolved_metadata(rd); }
    };
    if !json::finish(rd) { return NS_TRYAGAIN; }
    if failure != 0 { return failure; }
    if !present || answers.answers.len == 0 { return NS_NOTFOUND; }
    for ip in answers.answers { add_address(result,ip); }
    return NS_SUCCESS;
}

fn resolve_step(q: DnsLookup&, data: u8[>..]&, base: i64) -> bool {
    if q.phase == DnsPhase.ResolveWrite {
        let n = native_send(q.tcp,q.question[q.pos..],"");
        if n == -11 || n == -4 { return false; }
        if n <= 0 { service_finish(q,NS_UNAVAIL); return true; }
        q.pos += n;
        if q.pos == q.question.len {
            q.phase = DnsPhase.ResolveRead;
            q.pos = 0;
        }
        return true;
    }
    var empty: u8[0] = [];
    if data.len < base+65536 { data.resize(base+65536,0); }
    let n = native_recv(q.tcp,data[base+q.pos..base+65536],empty);
    if n == -11 || n == -4 { return false; }
    if n <= 0 { service_finish(q,NS_UNAVAIL); return true; }
    for i in q.pos..q.pos+n {
        if data[base+i] == 0 {
            let status = resolve_reply(data[base..base+i],q.result);
            service_finish(q,status);
            return true;
        }
    }
    q.pos += n;
    if q.pos == 65536 { service_finish(q,NS_TRYAGAIN); }
    return true;
}
