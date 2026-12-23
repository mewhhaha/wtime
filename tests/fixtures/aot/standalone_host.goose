// Exercise every host service of a standalone executable. The checker runs
// this in a granted directory and compares the transcript across systems.
import std;
import os;

fn report(name: const u8[:], ok: bool) { print(name,if ok { " yes" } else { " no" }); }

fn show(path: const u8[:]) {
    var data: u8[>..] = [];
    if read_file(path,data) { print(path,": ",data.len," ",data[..if data.len < 24 { data.len } else { 24 }]); }
    else { print(path,": unreadable"); }
}

fn main() {
    let argv = args();
    for a,i in argv { if i > 0 { print("arg ",a); } }
    var value: u8[>..] = [];
    report("env allowed",env("WT_ALLOWED",value));
    print(value);
    value.clear();
    report("env hidden",env("WT_HIDDEN",value));

    report("line",read_line(value));
    print(value);
    value.clear();
    read_stdin(value);
    var sum: i64 = 0;
    for b in value { sum += b; }
    print("stdin ",value.len," ",sum);

    report("write",write_file("one","first\n"));
    report("append",append_file("one","second"));
    show("one");
    report("atomic",write_file_atomic("two","atomic"));
    show("two");
    report("replace",write_file_atomic("two","replaced"));
    show("two");
    report("rename",rename_file("two","three"));
    report("two",file_exists("two"));
    report("three",file_exists("three"));
    report("mkdir",make_dir("dir"));
    report("mkdir again",make_dir("dir"));
    report("mkdir on file",make_dir("one"));
    report("is dir",is_dir("dir"));
    report("file is dir",is_dir("one"));
    report("dir is file",file_exists("dir"));
    report("nested",write_file("dir/leaf","leaf"));
    report("full dir removed",delete_dir("dir"));
    report("through link",write_file("alias/linked","via link"));
    show("dir/linked");
    show("chain");
    show("up/leaf");
    show("absolute");
    show("escape");
    report("write link",write_file("hop","bad"));
    report("append link",append_file("chain","bad"));
    report("write past file",write_file("past/three","bad"));
    show("past/three");
    show("absent/three");
    show("slash");
    report("escape write",write_file("escape","bad"));
    report("escape dir",write_file("outside/new","bad"));
    show("loop");
    show("../secret");
    show("missing");
    report("unreadable exists",file_exists("private"));
    show("private");
    report("linked unreadable",file_exists("locked"));
    report("escape exists",file_exists("escape"));
    report("missing exists",file_exists("missing"));
    report("link is dir",is_dir("alias"));
    report("grant is dir",is_dir("."));
    var big: u8[>..] = [];
    for i in 1500000 { big.push((i%251) as u8); }
    report("big write",write_file("big",big));
    var again: u8[>..] = [];
    report("big read",read_file("big",again) && again == big);
    var names: u8[>..] = [];
    report("list",list_dir("many",names));
    print("listed ",names.len);
    names.clear();
    report("list root",list_dir(".",names));
    print(names);
    report("delete",delete_file("dir/leaf") && delete_file("dir/linked"));
    report("rmdir",delete_dir("dir"));

    let begin = clock_ns();
    let wall = time_ns();
    sleep_ms(30);
    let took = clock_ns()-begin;
    report("sleep",took >= 29000000 && took < 5000000000);
    report("wall",wall > 1700000000000000000 && time_ns() > wall);
    var noise: u8[>..] = [];
    noise.resize(10000,0);
    report("random",random_bytes(noise) && random_seed() != random_seed());
    var distinct: bool[256] = [false;256];
    for b in noise { distinct[b] = true; }
    var all = true;
    for d in distinct { if !d { all = false; } }
    report("spread",all);
    write_stderr("to stderr\n");
    exit(7);
}
