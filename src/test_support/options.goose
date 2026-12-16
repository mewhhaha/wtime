namespace option_test;

import std;
import os;
import component.linker;

// Preview 2 and Preview 3 differ in getter spelling and error numbering.
// Exercise both via the re-exported interfaces, including value preservation
// after rejected writes. All tested numeric options require positive values.
fn exercise<H>(udp: bool, p3: bool) {
    let names = ["keep-alive-enabled","keep-alive-idle-time","keep-alive-interval","keep-alive-count",
                 "hop-limit","receive-buffer-size","send-buffer-size"];
    let types = [wcomp::BOOL,wcomp::U64,wcomp::U64,wcomp::U32,wcomp::U8,wcomp::U64,wcomp::U64];
    let defaults: u64[7] = [0,7200000000000,75000000000,9,64,65536,65536];
    let changed: u64[7] = [1,8000000000,12000000000,5,45,32768,16384];
    for i in 7 {
        if udp && i < 4 { continue; }
        let prefix = if udp { "[method]udp-socket." } else { "[method]tcp-socket." };
        let suffix = if udp && i == 4 { "unicast-hop-limit" } else { names[i] };
        var get: u8[..80] = "";
        var set: u8[..80] = "";
        format(get,prefix,if p3 { "get-" } else { "" },suffix);
        format(set,prefix,"set-",suffix);
        let empty = wcomp::ComponentVal {};
        let read = H(get[..],false,empty,0);
        if read.bits != defaults[i] || read.ty != types[i] { print("default ",get); exit(1); }
        var value = wcomp::ComponentVal { ty: types[i], bits: changed[i], .. };
        let _ = H(set[..],true,value,0);
        if i != 0 {
            value.bits = 0;
            let _ = H(set[..],true,value,3);
        }
        let updated = H(get[..],false,empty,0);
        if updated.bits != changed[i] { print("changed ",get); exit(1); }
    }
}
