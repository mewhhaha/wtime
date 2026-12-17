namespace wwasi;

// scripts/build.py replaces these constants in its private staging tree.
// Standalone goosew builds use a separate development identity.
let BUNDLE_BUILD_ID: const u8[:] = "wtime-goose-unstaged-x64-store-5";
let SALTED_BUILD: bool = false;
let CACHE_BUILD_ID: const u8[:] = "";
