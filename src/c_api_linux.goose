// Resolve the interpreter and Store before the component linker. Otherwise
// goosew repeatedly checks the runtime dependencies through the C entrypoints.
import runtime.exec;
import wasi.store_machine;
import wasi.store_collect;
import component.canonical;
import c_api.components;
import c_api.instances;
import c_api.errors;
import c_api.handles;
import c_api.modules;
import c_api.snapshot;
import c_api.commands;
import c_api.http;

fn main() {}
