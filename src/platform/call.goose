namespace wosapi;

// Staged only for trusted tools. The private linker accepts a fixed
// operation index, never a procedure address from the calling code.
extern fn address(bytes: const u8[:]) -> i64 = "wt_tool_address";
extern fn invoke(slot: i64, args: i64[12]&) -> i64 = "wt_tool_call";

fn call(slot: i64, a: i64 = 0, b: i64 = 0, c: i64 = 0, d: i64 = 0, e: i64 = 0, f: i64 = 0,
        g: i64 = 0, h: i64 = 0, i: i64 = 0, j: i64 = 0, k: i64 = 0, l: i64 = 0) -> i64 {
    var words: i64[12] = [a,b,c,d,e,f,g,h,i,j,k,l];
    return invoke(slot,words);
}
