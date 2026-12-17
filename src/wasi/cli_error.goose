namespace wwasi;

import std;

fn cli_os_error(msg: u8[>..]&, rc: i64) {
    if rc == -1 { msg.append("Operation not permitted"); }
    else if rc == -2 { msg.append("No such file or directory"); }
    else if rc == -5 { msg.append("Input/output error"); }
    else if rc == -9 { msg.append("Bad file descriptor"); }
    else if rc == -12 { msg.append("Cannot allocate memory"); }
    else if rc == -13 { msg.append("Permission denied"); }
    else if rc == -16 { msg.append("Device or resource busy"); }
    else if rc == -17 { msg.append("File exists"); }
    else if rc == -20 { msg.append("Not a directory"); }
    else if rc == -21 { msg.append("Is a directory"); }
    else if rc == -22 { msg.append("Invalid argument"); }
    else if rc == -24 { msg.append("Too many open files"); }
    else if rc == -27 { msg.append("File too large"); }
    else if rc == -28 { msg.append("No space left on device"); }
    else if rc == -30 { msg.append("Read-only file system"); }
    else if rc == -36 { msg.append("File name too long"); }
    else if rc == -40 { msg.append("Too many levels of symbolic links"); }
    else { msg.append("I/O error"); }
    format(msg," (os error ",-rc,")");
}
