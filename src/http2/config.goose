namespace wh2;

import binary;

// Local receive settings. Peer SETTINGS govern the other direction.
struct H2Config {
    max_concurrent_streams: u32 = 100,
    initial_window_size: u32 = 65535,
    connection_window_size: u32 = 1048576,
    max_frame_size: u32 = 16384,
    max_header_list_size: u32 = 65536,
}

fn normalized(input: H2Config) -> H2Config {
    var c = input;
    if c.initial_window_size > 0x7fffffff { c.initial_window_size = 0x7fffffff; }
    if c.connection_window_size < 65535 { c.connection_window_size = 65535; }
    if c.connection_window_size > 0x7fffffff { c.connection_window_size = 0x7fffffff; }
    if c.max_frame_size < 16384 { c.max_frame_size = 16384; }
    if c.max_frame_size > 0xffffff { c.max_frame_size = 0xffffff; }
    if c.max_header_list_size < 256 { c.max_header_list_size = 256; }
    return c;
}

fn server_settings(out: u8[>..]&, c: H2Config) {
    binary::write_u16be(out,1);
    binary::write_u32be(out,4096);
    binary::write_u16be(out,3);
    binary::write_u32be(out,c.max_concurrent_streams);
    binary::write_u16be(out,4);
    binary::write_u32be(out,c.initial_window_size);
    binary::write_u16be(out,5);
    binary::write_u32be(out,c.max_frame_size);
    binary::write_u16be(out,6);
    binary::write_u32be(out,c.max_header_list_size);
}
