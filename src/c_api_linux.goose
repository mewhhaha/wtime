// Load the collector and canonical adapters before the C entrypoints.
// Checking these transitively is expensive with goosew v2026.6-2.
import wasi.store_collect;
import component.canonical;
import c_api.components;
import c_api.instances;
import c_api.scalar;
import c_api.errors;
import c_api.handles;
import c_api.modules;
import c_api.snapshot;
import c_api.commands;
import c_api.http;

fn main() {}
