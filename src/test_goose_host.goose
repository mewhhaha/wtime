// Port of wtime-goose's path and wide-integer tests. The float layout
// and input tests run through guest imports in check_goose_imports.py.
import std;
import os;
import goose_host.host;
import types.decimal;

fn require(ok: bool, label: const u8[:]) {
    if !ok { print("failed ", label); exit(1); }
}

fn path(input: const u8[:], expected: const u8[:]) {
    var normalized: u8[>..] = [];
    wgoose::normalize_path(input, normalized);
    require(normalized == expected, input);
}

// Check floor division by bracketing the numerator with successive
// multiples. Dragon4 needs only single-digit quotients in production.
fn quotient(n: const decimal::Nat&, d: const decimal::Nat&, expected: u32) {
    var lower = d;
    var upper = d;
    decimal::scale(lower, expected);
    decimal::scale(upper, expected + 1);
    require(decimal::cmp(n, lower) >= 0 && decimal::cmp(n, upper) < 0, "quotient");
}

fn main() {
    path("a//b/./c/", "a/b/c");
    path("./a", "a");
    path("/", "/");
    path("//a", "//a");
    path("///a", "/a");
    path("", ".");
    path("a/..", "a/..");
    path("./", ".");
    path("//", "//");
    path("/./a", "/a");
    path("..//b", "../b");

    var one = decimal::Nat {};
    one.words[0] = 1;
    var d = one;
    for _ in 50 { decimal::scale(d, 10); }
    var n = d;
    decimal::scale(n, 123456789);
    quotient(n, d, 123456789);
    n = d;
    decimal::scale(n, 7);
    decimal::subtract(n, one);
    quotient(n, d, 6);
    d = one;
    decimal::shift(d, 128);
    n = d;
    decimal::shift(n, 70);
    require(n.used == 7 && n.words[6] == 64, "199 bits");
    n = one;
    n.words[0] = 5;
    decimal::shift(n, 130);
    quotient(n, d, 20);
    n = one;
    decimal::shift(n, 64);
    d = n;
    decimal::subtract(d, one);
    require(decimal::cmp(n, d) > 0 && d.used == 2 && d.words[1] == 0xffffffff, "carry");
}
