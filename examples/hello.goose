import std;
import os;

fn fib(n: i64) -> i64 {
    var a: i64 = 0;
    var b: i64 = 1;
    for _ in 0..n {
        let t = a + b;
        a = b;
        b = t;
    }
    return a;
}

fn main() {
    var out: u8[>..] = [];
    format(out, "hello from goose inside wtime-goose! fib(10)=", fib(10), "\n");
    write_stdout(out);
}
