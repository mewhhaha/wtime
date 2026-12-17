import std;
import binary;
import http2.tables;
import os;
import http2.huffman;
import http2.hpack;
import http2.headers;
import http2.frame;
import http2.config;

fn check(ok: bool, label: const u8[:]) {
    if !ok { print(label); exit(1); }
}

fn connection_settings() {
    check(wh2::is_h2c_preface(wh2::PREFACE),"full preface");
    check(wh2::is_h2c_preface("PRI * HTTP/2.0\r\n\r\nSM\r\n\r\nextra"),"preface with frames");
    check(!wh2::is_h2c_preface("GET / HTTP/1.1\r\n\r\n") && !wh2::is_h2c_preface_prefix("GET / "),"HTTP/1 request");
    for i in wh2::PREFACE.len {
        check(!wh2::is_h2c_preface(wh2::PREFACE[..i]) && wh2::is_h2c_preface_prefix(wh2::PREFACE[..i]),"split preface");
    }
    let first,second = wh2::alpn_protocols_with_h2();
    check(first == "h2" && second == "http/1.1","protocol preference");

    var cfg = wh2::H2Config { initial_window_size: 0xffffffff, connection_window_size: 1024,
        max_frame_size: 100, max_header_list_size: 1, .. };
    let local = wh2::normalized(cfg);
    check(local.connection_window_size == 65535,"connection minimum");
    var bytes: u8[>..] = [];
    wh2::server_settings(bytes,local);
    check(binary::u32be(bytes,14) == 0x7fffffff && binary::u32be(bytes,20) == 16384 &&
          binary::u32be(bytes,26) == 256,"advertised RFC limits");
    cfg.initial_window_size = 0;
    cfg.connection_window_size = 0xffffffff;
    cfg.max_frame_size = 0xffffffff;
    let large = wh2::normalized(cfg);
    check(large.initial_window_size == 0 && large.connection_window_size == 0x7fffffff &&
          large.max_frame_size == 0xffffff,"large frame negotiation");
}

fn huffman() {
    var tree = wh2::HuffmanTree {};
    var encoded: u8[>..] = [];
    var decoded: u8[>..] = [];
    wh2::huffman_encode("www.example.com",encoded);
    let sample: u8[12] = [0xf1,0xe3,0xc2,0xe5,0xf2,0x3a,0x6b,0xa0,0xab,0x90,0xf4,0xff];
    check(encoded == sample,"Appendix C Huffman string");
    check(wh2::huffman_decode(tree,encoded,decoded,64) == 0 && decoded == "www.example.com","Huffman decode");
    encoded[11] = 0xfe;
    check(wh2::huffman_decode(tree,encoded,decoded,64) == 9,"bad padding");
    encoded[11] = 255;
    encoded.push(255);
    check(wh2::huffman_decode(tree,encoded,decoded,64) == 9,"long padding");
    let eos: u8[4] = [255;4];
    check(wh2::huffman_decode(tree,eos,decoded,64) == 9,"forbidden EOS");
    decoded.clear();
    let zero: u8[1] = [7];
    check(wh2::huffman_decode(tree,zero,decoded,64) == 0 && decoded == "0","valid padding after digit zero");
    let invalid: u8[3] = [255,0,254];
    for i in invalid.len {
        check(wh2::huffman_decode(tree,invalid[i..i+1],decoded,64) == 9,"truncated or padded symbol");
    }
    var kraft: u64 = 0;
    for n in wh2::HUFFMAN_BITS { kraft += (1 as u64) << (30-n); }
    check(kraft == (1 as u64) << 30,"Kraft equality");
    var bytes: u8[>..] = [];
    for i in 256 { bytes.push(i as u8); }
    encoded.clear();
    decoded.clear();
    wh2::huffman_encode(bytes,encoded);
    check(wh2::huffman_size(bytes) == encoded.len,"encoded size");
    check(wh2::huffman_decode(tree,encoded,decoded,256) == 0 && decoded == bytes,"all octets");
    check(wh2::huffman_decode(tree,encoded,decoded,255) == 11,"Huffman budget");
}

// RFC 7541 Appendix C vectors from wtime-component-host/tests/http2_protocol.rs.
fn expect(h: const wh2::Headers&, i: i64, name: const u8[:], value: const u8[:]) {
    check(i < h.fields.len,"missing field");
    let k,v = wh2::field_at(h,i);
    check(k == name && v == value,"unexpected field");
}

fn integers() {
    var out: u8[>..] = [];
    wh2::write_int(out,5,0,10);
    wh2::write_int(out,5,0,1337);
    wh2::write_int(out,8,0,42);
    let sample: u8[5] = [10,31,154,10,42];
    check(out == sample,"integer encoding");
    var pos: i64 = 0;
    check(wh2::read_int(out,pos,5) == 10 && pos == 1,"integer 10");
    check(wh2::read_int(out,pos,5) == 1337 && pos == 4,"integer 1337");
    check(wh2::read_int(out,pos,8) == 42 && pos == 5,"integer 42");
    wh2::write_int(out,7,128,4294967295);
    wh2::write_int(out,7,128,4294967296);
    check(wh2::read_int(out,pos,7) == 4294967295,"u32 boundary");
    check(wh2::read_int(out,pos,7) < 0,"overflow");
    let overflow: u8[7] = [31,255,255,255,255,255,1];
    pos = 0;
    check(wh2::read_int(overflow,pos,5) < 0,"five-bit prefix overflow");
    let long: u8[8] = [31,128,128,128,128,128,128,0];
    pos = 0;
    check(wh2::read_int(long,pos,5) < 0,"overlong zero chain");
}

fn field_forms() {
    var fields = wh2::Headers {};
    let form1: u8[26] = [0x40,0x0a,0x63,0x75,0x73,0x74,0x6f,0x6d,0x2d,0x6b,0x65,0x79,0x0d,0x63,0x75,0x73,
        0x74,0x6f,0x6d,0x2d,0x68,0x65,0x61,0x64,0x65,0x72];
    var d1 = wh2::Hpack {};
    check(wh2::decode_block(d1,form1,fields) == 0 && fields.fields.len == 1,"C.2.1");
    expect(fields,0,"custom-key","custom-header");
    check(d1.size == 55 && wh2::dynamic_count(d1) == 1,"C.2.1 size");
    let form2: u8[14] = [0x04,0x0c,0x2f,0x73,0x61,0x6d,0x70,0x6c,0x65,0x2f,0x70,0x61,0x74,0x68];
    var d2 = wh2::Hpack {};
    check(wh2::decode_block(d2,form2,fields) == 0 && fields.fields.len == 1,"C.2.2");
    expect(fields,0,":path","/sample/path");
    check(d2.size == 0 && wh2::dynamic_count(d2) == 0,"C.2.2 size");
    let form3: u8[17] = [0x10,0x08,0x70,0x61,0x73,0x73,0x77,0x6f,0x72,0x64,0x06,0x73,0x65,0x63,0x72,0x65,
        0x74];
    var d3 = wh2::Hpack {};
    check(wh2::decode_block(d3,form3,fields) == 0 && fields.fields.len == 1,"C.2.3");
    expect(fields,0,"password","secret");
    check(d3.size == 0 && wh2::dynamic_count(d3) == 0,"C.2.3 size");
    let form4: u8[1] = [0x82];
    var d4 = wh2::Hpack {};
    check(wh2::decode_block(d4,form4,fields) == 0 && fields.fields.len == 1,"C.2.4");
    expect(fields,0,":method","GET");
    check(d4.size == 0 && wh2::dynamic_count(d4) == 0,"C.2.4 size");
}

fn requests(compressed: bool) {
    var decoder = wh2::Hpack { capacity: 4096, maximum: 4096, .. };
    var fields = wh2::Headers {};
    var encoder = wh2::Hpack { capacity: 4096, maximum: 4096, use_huffman: compressed, .. };
    var out: u8[>..] = [];
    let raw0: u8[20] = [0x82,0x86,0x84,0x41,0x0f,0x77,0x77,0x77,0x2e,0x65,0x78,0x61,0x6d,0x70,0x6c,0x65,
        0x2e,0x63,0x6f,0x6d];
    let compressed0: u8[17] = [0x82,0x86,0x84,0x41,0x8c,0xf1,0xe3,0xc2,0xe5,0xf2,0x3a,0x6b,0xa0,0xab,0x90,0xf4,
        0xff];
    let input0 = if compressed { compressed0[..] } else { raw0[..] };
    check(wh2::decode_block(decoder,input0,fields) == 0,"requests block 0");
    check(fields.fields.len == 4 && decoder.size == 57 && wh2::dynamic_count(decoder) == 1,"requests table 0");
    expect(fields,0,":method","GET");
    expect(fields,1,":scheme","http");
    expect(fields,2,":path","/");
    expect(fields,3,":authority","www.example.com");
    out.clear();
    wh2::encode_block(encoder,fields,out);
    check(out == input0,"requests round trip 0");
    let raw1: u8[14] = [0x82,0x86,0x84,0xbe,0x58,0x08,0x6e,0x6f,0x2d,0x63,0x61,0x63,0x68,0x65];
    let compressed1: u8[12] = [0x82,0x86,0x84,0xbe,0x58,0x86,0xa8,0xeb,0x10,0x64,0x9c,0xbf];
    let input1 = if compressed { compressed1[..] } else { raw1[..] };
    check(wh2::decode_block(decoder,input1,fields) == 0,"requests block 1");
    check(fields.fields.len == 5 && decoder.size == 110 && wh2::dynamic_count(decoder) == 2,"requests table 1");
    expect(fields,0,":method","GET");
    expect(fields,1,":scheme","http");
    expect(fields,2,":path","/");
    expect(fields,3,":authority","www.example.com");
    expect(fields,4,"cache-control","no-cache");
    out.clear();
    wh2::encode_block(encoder,fields,out);
    check(out == input1,"requests round trip 1");
    let raw2: u8[29] = [0x82,0x87,0x85,0xbf,0x40,0x0a,0x63,0x75,0x73,0x74,0x6f,0x6d,0x2d,0x6b,0x65,0x79,
        0x0c,0x63,0x75,0x73,0x74,0x6f,0x6d,0x2d,0x76,0x61,0x6c,0x75,0x65];
    let compressed2: u8[24] = [0x82,0x87,0x85,0xbf,0x40,0x88,0x25,0xa8,0x49,0xe9,0x5b,0xa9,0x7d,0x7f,0x89,0x25,
        0xa8,0x49,0xe9,0x5b,0xb8,0xe8,0xb4,0xbf];
    let input2 = if compressed { compressed2[..] } else { raw2[..] };
    check(wh2::decode_block(decoder,input2,fields) == 0,"requests block 2");
    check(fields.fields.len == 5 && decoder.size == 164 && wh2::dynamic_count(decoder) == 3,"requests table 2");
    expect(fields,0,":method","GET");
    expect(fields,1,":scheme","https");
    expect(fields,2,":path","/index.html");
    expect(fields,3,":authority","www.example.com");
    expect(fields,4,"custom-key","custom-value");
    out.clear();
    wh2::encode_block(encoder,fields,out);
    check(out == input2,"requests round trip 2");
}

fn responses(compressed: bool) {
    var decoder = wh2::Hpack { capacity: 256, maximum: 256, .. };
    var fields = wh2::Headers {};
    var encoder = wh2::Hpack { capacity: 256, maximum: 256, use_huffman: compressed, .. };
    var out: u8[>..] = [];
    let raw0: u8[70] = [0x48,0x03,0x33,0x30,0x32,0x58,0x07,0x70,0x72,0x69,0x76,0x61,0x74,0x65,0x61,0x1d,
        0x4d,0x6f,0x6e,0x2c,0x20,0x32,0x31,0x20,0x4f,0x63,0x74,0x20,0x32,0x30,0x31,0x33,
        0x20,0x32,0x30,0x3a,0x31,0x33,0x3a,0x32,0x31,0x20,0x47,0x4d,0x54,0x6e,0x17,0x68,
        0x74,0x74,0x70,0x73,0x3a,0x2f,0x2f,0x77,0x77,0x77,0x2e,0x65,0x78,0x61,0x6d,0x70,
        0x6c,0x65,0x2e,0x63,0x6f,0x6d];
    let compressed0: u8[54] = [0x48,0x82,0x64,0x02,0x58,0x85,0xae,0xc3,0x77,0x1a,0x4b,0x61,0x96,0xd0,0x7a,0xbe,
        0x94,0x10,0x54,0xd4,0x44,0xa8,0x20,0x05,0x95,0x04,0x0b,0x81,0x66,0xe0,0x82,0xa6,
        0x2d,0x1b,0xff,0x6e,0x91,0x9d,0x29,0xad,0x17,0x18,0x63,0xc7,0x8f,0x0b,0x97,0xc8,
        0xe9,0xae,0x82,0xae,0x43,0xd3];
    let input0 = if compressed { compressed0[..] } else { raw0[..] };
    check(wh2::decode_block(decoder,input0,fields) == 0,"responses block 0");
    check(fields.fields.len == 4 && decoder.size == 222 && wh2::dynamic_count(decoder) == 4,"responses table 0");
    expect(fields,0,":status","302");
    expect(fields,1,"cache-control","private");
    expect(fields,2,"date","Mon, 21 Oct 2013 20:13:21 GMT");
    expect(fields,3,"location","https://www.example.com");
    out.clear();
    wh2::encode_block(encoder,fields,out);
    check(out == input0,"responses round trip 0");
    let raw1: u8[8] = [0x48,0x03,0x33,0x30,0x37,0xc1,0xc0,0xbf];
    let compressed1: u8[8] = [0x48,0x83,0x64,0x0e,0xff,0xc1,0xc0,0xbf];
    let input1 = if compressed { compressed1[..] } else { raw1[..] };
    check(wh2::decode_block(decoder,input1,fields) == 0,"responses block 1");
    check(fields.fields.len == 4 && decoder.size == 222 && wh2::dynamic_count(decoder) == 4,"responses table 1");
    expect(fields,0,":status","307");
    expect(fields,1,"cache-control","private");
    expect(fields,2,"date","Mon, 21 Oct 2013 20:13:21 GMT");
    expect(fields,3,"location","https://www.example.com");
    out.clear();
    wh2::encode_block(encoder,fields,out);
    // Rust emits 307 literally because Huffman also needs three octets.
    check(out == raw1,"response 307 encoding");
    let raw2: u8[98] = [0x88,0xc1,0x61,0x1d,0x4d,0x6f,0x6e,0x2c,0x20,0x32,0x31,0x20,0x4f,0x63,0x74,0x20,
        0x32,0x30,0x31,0x33,0x20,0x32,0x30,0x3a,0x31,0x33,0x3a,0x32,0x32,0x20,0x47,0x4d,
        0x54,0xc0,0x5a,0x04,0x67,0x7a,0x69,0x70,0x77,0x38,0x66,0x6f,0x6f,0x3d,0x41,0x53,
        0x44,0x4a,0x4b,0x48,0x51,0x4b,0x42,0x5a,0x58,0x4f,0x51,0x57,0x45,0x4f,0x50,0x49,
        0x55,0x41,0x58,0x51,0x57,0x45,0x4f,0x49,0x55,0x3b,0x20,0x6d,0x61,0x78,0x2d,0x61,
        0x67,0x65,0x3d,0x33,0x36,0x30,0x30,0x3b,0x20,0x76,0x65,0x72,0x73,0x69,0x6f,0x6e,
        0x3d,0x31];
    let compressed2: u8[79] = [0x88,0xc1,0x61,0x96,0xd0,0x7a,0xbe,0x94,0x10,0x54,0xd4,0x44,0xa8,0x20,0x05,0x95,
        0x04,0x0b,0x81,0x66,0xe0,0x84,0xa6,0x2d,0x1b,0xff,0xc0,0x5a,0x83,0x9b,0xd9,0xab,
        0x77,0xad,0x94,0xe7,0x82,0x1d,0xd7,0xf2,0xe6,0xc7,0xb3,0x35,0xdf,0xdf,0xcd,0x5b,
        0x39,0x60,0xd5,0xaf,0x27,0x08,0x7f,0x36,0x72,0xc1,0xab,0x27,0x0f,0xb5,0x29,0x1f,
        0x95,0x87,0x31,0x60,0x65,0xc0,0x03,0xed,0x4e,0xe5,0xb1,0x06,0x3d,0x50,0x07];
    let input2 = if compressed { compressed2[..] } else { raw2[..] };
    check(wh2::decode_block(decoder,input2,fields) == 0,"responses block 2");
    check(fields.fields.len == 6 && decoder.size == 215 && wh2::dynamic_count(decoder) == 3,"responses table 2");
    expect(fields,0,":status","200");
    expect(fields,1,"cache-control","private");
    expect(fields,2,"date","Mon, 21 Oct 2013 20:13:22 GMT");
    expect(fields,3,"location","https://www.example.com");
    expect(fields,4,"content-encoding","gzip");
    expect(fields,5,"set-cookie","foo=ASDJKHQKBZXOQWEOPIUAXQWEOIU; max-age=3600; version=1");
    out.clear();
    wh2::encode_block(encoder,fields,out);
    check(out == input2,"responses round trip 2");
}


fn limits() {
    var d = wh2::Hpack { maximum: 512, capacity: 512, list_limit: 1024, .. };
    var h = wh2::Headers {};
    var wire: u8[>..] = [];
    wh2::write_int(wire,5,32,128);
    wire.push(0x82);
    check(wh2::decode_block(d,wire,h) == 0 && h.fields.len == 1 && d.capacity == 128,"size update");
    wh2::write_int(wire,5,32,64);
    check(wh2::decode_block(d,wire,h) == 9,"late update");
    wire.clear();
    wh2::write_int(wire,5,32,1024);
    check(wh2::decode_block(d,wire,h) == 9,"excessive size");
    wire.clear();
    for i in 9 { wh2::write_int(wire,5,32,64); }
    check(wh2::decode_block(d,wire,h) == 9,"excessive updates");
    var e = wh2::Hpack {};
    let large: u8[1200] = ['a';1200];
    wh2::add_field(h,"x-big",large);
    wire.clear();
    wh2::encode_block(e,h,wire);
    check(wh2::decode_block(d,wire,h) == 11,"list budget");
    let invalid: u8[1] = [0x80];
    check(wh2::decode_block(d,invalid,h) == 9,"index zero");
    let truncated: u8[3] = [0x40,2,65];
    check(wh2::decode_block(d,truncated,h) == 9,"short key");

    var enc = wh2::Hpack {};
    var dec = wh2::Hpack {};
    wh2::clear_headers(h);
    wh2::add_field(h,"x-one","value-one");
    wh2::add_field(h,"authorization","Bearer super-secret");
    wire.clear();
    wh2::encode_block(enc,h,wire);
    check(wh2::decode_block(dec,wire,h) == 0,"sensitive field");
    expect(h,1,"authorization","Bearer super-secret");
    check(wh2::dynamic_count(enc) == 1 && wh2::dynamic_count(dec) == 1,"never indexed");
    wh2::set_encoder_capacity(enc,0);
    wh2::set_encoder_capacity(enc,256);
    wh2::acknowledge_capacity(dec,0);
    wh2::acknowledge_capacity(dec,256);
    check(wh2::decode_block(dec,"",h) == 9,"required size reduction");
    wh2::add_field(h,"x-two","value-two");
    wire.clear();
    wh2::encode_block(enc,h,wire);
    check(wh2::decode_block(dec,wire,h) == 0 && dec.capacity == 256 && wh2::dynamic_count(dec) == 1,"shrink then grow");
    expect(h,0,"x-two","value-two");
}

// An optional stream of Rust encoder outputs and the corresponding
// original bytes exercises both directions through repeated eviction.
fn number(data: const u8[:], pos: i64&) -> i64 {
    check(data.len-pos >= 4,"missing reference length");
    let n,_ = binary::read_u32le(data,pos);
    pos += 4;
    return n as i64;
}

fn reference(path: const u8[:]) {
    var data: u8[>..] = [];
    check(read_file(path,data),"open HPACK reference");
    var pos: i64 = 0;
    var enc = wh2::Hpack {};
    var dec = wh2::Hpack {};
    var h = wh2::Headers {};
    var wire: u8[>..] = [];
    for i in 2048 {
        for j in number(data,pos) {
            let size = number(data,pos);
            wh2::set_encoder_capacity(enc,size);
            wh2::acknowledge_capacity(dec,size);
        }
        let length = number(data,pos);
        let rc = wh2::decode_block(dec,data[pos..pos+length],h);
        check(rc == 0,"reference decode");
        wire.clear();
        wh2::encode_block(enc,h,wire);
        check(wire == data[pos..pos+length],"reference encoding");
        pos += length;
        let size = number(data,pos);
        check(size == dec.size && size == enc.size,"reference table size");
        check(h.fields.len == number(data,pos),"reference field count");
        for j in h.fields.len {
            let a = number(data,pos);
            let b = number(data,pos);
            expect(h,j,data[pos..pos+a],data[pos+a..pos+a+b]);
            pos += a+b;
        }
    }
    check(pos == data.len,"reference EOF");
}

fn validation() {
    var h = wh2::Headers {};
    var head = wh2::Head {};
    let req = wh2::MessageKind.Request;
    let resp = wh2::MessageKind.Response;
    let trailers = wh2::MessageKind.Trailers;
    check(wh2::token("x-custom-header",true) && !wh2::token("X-Custom-Header",true) &&
        !wh2::token("bad header",true) && !wh2::token("",true),"field names");
    check(wh2::valid_value("hello world") && !wh2::valid_value(" leading-space") &&
        !wh2::valid_value("trailing-space ") && !wh2::valid_value("bad\r\ninjection") &&
        !wh2::valid_value("bad\x00nul"),"field values");
    for name in ["connection","keep-alive","proxy-connection","transfer-encoding","upgrade"] {
        check(wh2::forbidden(name,"anything",req),"connection-specific field");
    }
    check(wh2::forbidden("te","gzip",req) && !wh2::forbidden("te","Trailers",req),"TE");
    wh2::add_field(h,":method","GET");
    wh2::add_field(h,":scheme","https");
    wh2::add_field(h,":authority","example.com");
    wh2::add_field(h,":path","/ok");
    wh2::add_field(h,"te","trailers");
    check(wh2::validate_headers(h,req,true,head) && wh2::field_value(h,head.method) == "GET" &&
        wh2::field_value(h,head.path) == "/ok" && head.regular == 4,"request head");
    wh2::add_field(h,"host","Example.COM");
    check(wh2::validate_headers(h,req,true,head),"host case");
    wh2::add_field(h,"content-length","18446744073709551615");
    check(wh2::validate_headers(h,req,false,head) && head.has_length && head.length == 0xffffffffffffffff,"length boundary");
    check(!wh2::validate_headers(h,req,true,head),"nonempty END_STREAM");
    wh2::add_field(h,"content-length","0");
    check(!wh2::validate_headers(h,req,false,head),"conflicting lengths");
    for i in 6 {
        wh2::clear_headers(h);
        wh2::add_field(h,":method","GET");
        if i == 0 { wh2::add_field(h,"user-agent","test"); }
        wh2::add_field(h,":scheme","http");
        wh2::add_field(h,":path",if i == 1 { "" } else { "/" });
        if i == 2 { wh2::add_field(h,"X-Upper","1"); }
        if i == 3 { wh2::add_field(h,"connection","keep-alive"); }
        if i == 4 { wh2::add_field(h,"content-length","18446744073709551616"); }
        if i == 5 { wh2::add_field(h,":authority","a"); wh2::add_field(h,"host","b"); }
        check(!wh2::validate_headers(h,req,false,head),"invalid request");
    }
    wh2::clear_headers(h);
    wh2::add_field(h,":method","CONNECT");
    wh2::add_field(h,":authority","tunnel.example:443");
    check(wh2::validate_headers(h,req,false,head) && head.authority == 1,"CONNECT");
    wh2::add_field(h,":scheme","https");
    check(!wh2::validate_headers(h,req,false,head),"CONNECT with scheme");
    check(wh2::tunnel("[::1]:443") && !wh2::tunnel("::1:443") && !wh2::tunnel("x:0"),"authority port");
    wh2::clear_headers(h);
    wh2::add_field(h,":status","101");
    check(!wh2::validate_headers(h,resp,true,head),"101");
    wh2::clear_headers(h);
    wh2::add_field(h,":status","200");
    check(wh2::validate_headers(h,resp,true,head) && head.status == 200,"response");
    check(!wh2::validate_headers(h,trailers,true,head),"pseudo-header in trailers");
    wh2::add_field(h,"te","trailers");
    check(!wh2::validate_headers(h,resp,true,head),"TE in response");
}

fn parse(kind: u8, flags: u8, stream: u32, payload: const u8[:], code: i64, scope: u32 = 0) -> wh2::Frame {
    var wire: u8[>..] = [];
    check(wh2::write_frame(wire,kind,flags,stream,payload),"wire frame");
    var f = wh2::Frame {};
    check(wh2::parse_frame(wire[..wire.len-1],16384,f) == -1 && f.consumed == 0,"split frame");
    check(wh2::parse_frame(wire,16384,f) == code && f.error_stream == scope &&
        f.consumed == wire.len && f.kind == kind && f.stream == stream,"frame code and scope");
    return f;
}

fn frames() {
    let _ = parse(wh2::DATA,8,1,"\x04\x00\x00\x00",1);
    let data = parse(wh2::DATA,8,1,"\x02hi!\x00\x00",0);
    check(data.start == 10 && data.end == 13 && data.consumed == 15,"padded data accounting");
    let reject = parse(wh2::HEADERS,37,3,"\x00\x00\x00\x03\x0f\x82",1,3);
    check(reject.start == 14 && reject.end == 15,"preserve rejected header fragment");
    let _ = parse(wh2::PRIORITY,0,5,"1234",6,5);
    let _ = parse(wh2::WINDOW_UPDATE,0,0,"\x00\x00\x00\x00",1);
    let _ = parse(wh2::WINDOW_UPDATE,0,7,"\x00\x00\x00\x00",1,7);
    let _ = parse(wh2::SETTINGS,0,0,"\x00\x02\x00\x00\x00\x02",1);
    let _ = parse(wh2::SETTINGS,0,0,"\x00\x04\x80\x00\x00\x00",3);
    let _ = parse(wh2::SETTINGS,0,0,"\x00\x05\x00\x00\x10\x00",1);
    let _ = parse(wh2::SETTINGS,1,0,"123456",6);
    let unknown = parse(wh2::SETTINGS,0,0,"\x99\x99\x00\x00\x30\x39",0);
    check(unknown.settings == 0,"unrecognized setting");
    let _ = parse(0xfe,1,0,"123",0);
    let _ = parse(wh2::RST_STREAM,0,0,"1234",1);
    let _ = parse(wh2::PUSH_PROMISE,4,1,"\x00\x00\x00\x01",1);
    let _ = parse(wh2::GOAWAY,0,0,"1234567",6);
    let _ = parse(wh2::PING,1,0,"12345678",0);
    let reserved: u8[13] = [0,0,4,8,0,128,0,0,5,128,0,0,3];
    var f = wh2::Frame {};
    check(wh2::parse_frame(reserved,16384,f) == 0 && f.stream == 5 && f.increment == 3,"reserved bits");
    var wire: u8[>..] = [];
    check(wh2::write_frame(wire,8,0,0x80000005,reserved[9..]) && wire[5] == 0 && wire[8] == 5,"mask stream id");
    check(wh2::parse_frame(reserved[..9],3,f) == 6 && f.consumed == 0,"oversize");
    var window: i64 = 65535;
    check(wh2::change_window(window,0x7fffffff) == 3 && window == 65535,"window overflow");
    window = 0x7fffff00;
    check(wh2::change_window(window,0x200) == 3,"initial window overflow");
    window = 1;
    check(wh2::change_window(window,-200) == 0 && window == -199,"window debt");
}

fn assembly() {
    var a = wh2::Assembler { max_continuations: 2, .. };
    let first = wh2::Frame { kind: wh2::HEADERS, stream: 1, start: 0, end: 1, .. };
    let next = wh2::Frame { kind: wh2::CONTINUATION, stream: 1, start: 0, end: 1, .. };
    check(wh2::assemble(a,next,"x") == 1,"unexpected continuation");
    check(wh2::assemble(a,first,"x") == -1,"pending continuation");
    check(wh2::assemble(a,wh2::Frame { kind: wh2::PING, .. },"") == 1,"interleaved ping");
    check(wh2::assemble(a,wh2::Frame { kind: 255, .. },"") == 1,"interleaved unknown");
    check(wh2::assemble(a,wh2::Frame { kind: wh2::CONTINUATION, stream: 3, .. },"") == 1,"wrong continuation");
    for i in 2 { check(wh2::assemble(a,next,"x") == -1,"allowed continuation"); }
    check(wh2::assemble(a,next,"x") == 11,"continuation cap");

    var wire: u8[>..] = [];
    var large: u8[>..] = [];
    large.resize(40000,0x82);
    check(wh2::write_headers(wire,7,large,true,16384),"split headers");
    var assembler = wh2::Assembler {};
    var pos: i64 = 0;
    for i in 3 {
        var f = wh2::Frame {};
        check(wh2::parse_frame(wire[pos..],16384,f) == 0 && f.stream == 7,"fragment");
        let rc = wh2::assemble(assembler,f,wire[pos..]);
        check(rc == (if i == 2 { 0 } else { -1 }),"continuation sequence");
        pos += f.consumed;
    }
    check(pos == wire.len && assembler.finish && assembler.bytes == large,"complete headers");
}

fn frame_limits() {
    var l = wh2::FrameLimits { max_resets: 5, max_empty_data: 3, max_control: 4, .. };
    for i in 5 { check(wh2::record_reset(l,0) == 0,"reset allowance"); }
    check(wh2::record_reset(l,0) == 11 && wh2::record_reset(l,10000000000) == 0,"reset window");
    for i in 3 { check(wh2::record_empty(l) == 0,"empty allowance"); }
    for i in 4 { check(wh2::record_control(l) == 0,"control allowance"); }
    check(wh2::record_control(l) == 11,"control cap");
    wh2::record_progress(l,true);
    check(wh2::record_control(l) == 0 && wh2::record_empty(l) == 11,"outbound progress");
    wh2::record_progress(l,false);
    check(wh2::record_empty(l) == 0,"application progress");
}

fn main() {
    connection_settings();
    frames();
    assembly();
    frame_limits();
    validation();
    integers();
    huffman();
    field_forms();
    requests(false);
    requests(true);
    responses(false);
    responses(true);
    limits();
    let argv = args();
    if argv.len == 2 { reference(argv[1]); }
}
