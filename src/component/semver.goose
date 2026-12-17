namespace wcomp;

// Keep numeric fields as decimal strings. Component Model package versions
// need not fit any fixed integer width.
struct SemVer {
    major: const u8[:] = "",
    minor: const u8[:] = "",
    patch: const u8[:] = "",
    pre: const u8[:] = "",
    build: const u8[:] = "",
}

fn split_at(s: const u8[:], c: u8) -> i64 {
    for i in s.len { if s[i] == c { return i; } }
    return s.len;
}

fn digits(s: const u8[:]) -> bool {
    if s.len == 0 { return false; }
    for b in s { if b < '0' || b > '9' { return false; } }
    return true;
}

fn ver_number(s: const u8[:]) -> bool {
    return digits(s) && (s.len == 1 || s[0] != '0');
}

fn ver_identifiers(s: const u8[:], pre: bool) -> bool {
    var start: i64 = 0;
    for i in 0..s.len+1 {
        if i == s.len || s[i] == '.' {
            if i == start { return false; }
            if pre && i-start > 1 && s[start] == '0' && digits(s[start..i]) { return false; }
            start = i+1;
        } else {
            let b = s[i];
            if b != '-' && !(b >= 'a' && b <= 'z') && !(b >= 'A' && b <= 'Z') && !(b >= '0' && b <= '9') { return false; }
        }
    }
    return true;
}

fn parse_semver(s: const u8[:]) -> SemVer {
    let plus = split_at(s, '+');
    let dash = split_at(s[..plus], '-');
    let a = split_at(s[..dash], '.');
    if a == dash { return SemVer {}; }
    let b = a+1+split_at(s[a+1..dash], '.');
    if b == dash { return SemVer {}; }
    let pre = if dash < plus { s[dash+1..plus] } else { "" };
    let meta = if plus < s.len { s[plus+1..] } else { "" };
    if (dash < plus && !ver_identifiers(pre, true)) || (plus < s.len && !ver_identifiers(meta, false)) { return SemVer {}; }
    if !ver_number(s[..a]) || !ver_number(s[a+1..b]) || !ver_number(s[b+1..dash]) { return SemVer {}; }
    return SemVer { major: s[..a], minor: s[a+1..b], patch: s[b+1..dash], pre: pre, build: meta };
}

fn ver_cmp(a: const u8[:], b: const u8[:], numeric: bool) -> i64 {
    if numeric && a.len != b.len { return if a.len < b.len { -1 } else { 1 }; }
    for i in a.len {
        if i >= b.len { return 1; }
        if a[i] != b[i] { return (a[i] as i64)-(b[i] as i64); }
    }
    return a.len-b.len;
}

fn semver_newer(a: SemVer, b: SemVer) -> bool {
    if a.major != b.major { return ver_cmp(a.major, b.major, true) > 0; }
    if a.minor != b.minor { return ver_cmp(a.minor, b.minor, true) > 0; }
    if a.patch != b.patch { return ver_cmp(a.patch, b.patch, true) > 0; }
    if a.pre == b.pre { return ver_cmp(a.build, b.build, false) > 0; }
    if a.pre.len == 0 || b.pre.len == 0 { return a.pre.len == 0; }
    var start: i64 = 0;
    while start < a.pre.len && start < b.pre.len {
        let x = a.pre[start..start+split_at(a.pre[start..], '.')];
        let y = b.pre[start..start+split_at(b.pre[start..], '.')];
        if x != y {
            let n = digits(x);
            if n != digits(y) { return !n; }
            return ver_cmp(x, y, n) > 0;
        }
        start += x.len+1;
    }
    return a.pre.len > b.pre.len;
}

fn semver_compatible(a: SemVer, b: SemVer) -> bool {
    if a.major.len == 0 || a.major != b.major || a.pre != b.pre { return false; }
    if a.pre.len > 0 { return a.minor == b.minor && a.patch == b.patch; }
    return a.major != "0" || (a.minor == b.minor && (a.minor != "0" || a.patch == b.patch));
}

// Callers test exact keys first. Among compatible fallbacks prefer the
// highest version, including prerelease precedence and a stable build tie.
fn wit_candidate(request: const u8[:], key: const u8[:], best: const u8[:]) -> bool {
    let at = split_at(key, '@');
    let want = split_at(request, '@');
    if at == key.len || key[..at] != request[..want] { return false; }
    let version = parse_semver(key[at+1..]);
    if version.major.len == 0 { return false; }
    if want < request.len && !semver_compatible(parse_semver(request[want+1..]), version) { return false; }
    return best.len == 0 || semver_newer(version, parse_semver(best[at+1..]));
}
