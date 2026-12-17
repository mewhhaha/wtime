namespace wwasi;

// Linux x64 process imports in the Goose AOT compiler. Bit n requests the
// standard descriptor n. poll also sets bit n+3 for hangup or error.
extern fn stdio_poll(mask: i64, timeout_ms: i64) -> i64 = "gs_os_poll_stdio";
extern fn stdio_read(data: u8[:]) -> i64 = "gs_os_read_available";
extern fn stdio_terminal(fd: i64) -> bool = "gs_os_is_terminal";
