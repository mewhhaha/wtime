namespace wcapi;

// Shared by the library and the independent epoch-increment entrypoint.
let TICKS: u64 = 80;
let EPOCH_GATE: u64 = 88;
let ARMED: u64 = 96;
let TARGET: u64 = 104;
let INTERRUPT: u64 = 112;
let ACTIVE_STORES: u64 = 120;
let ACTIVE_INSTANCES: u64 = 128;
let WARM_MEMORY: u64 = 136;
let WARM_COUNT: u64 = 144;
let ACTIVE_STACKS: u64 = 152;
let WARM_STACKS: u64 = 160;
let WARM_STACK_COUNT: u64 = 168;
let ACTIVE_MEMORIES: u64 = 176;
let ACTIVE_TABLES: u64 = 184;
let ENGINE_SIZE: u64 = 192;
let RESERVATION: u64 = 4328521728;
