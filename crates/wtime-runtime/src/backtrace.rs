//! Cold-path WebAssembly stack backtrace construction on guest traps.
//!
//! Name resolution reads optional standard `"name"` custom sections and module
//! export tables lazily only when a trap actually occurs, adding zero overhead
//! to module compilation or non-trapping execution.
use std::collections::HashMap;
use wtime_types::{BacktraceFrame, Error, ErrorKind};
use wtime_validate::DecodedModule;

use crate::{ExternalKind, Store};

const MAX_NAME_ENTRIES: usize = 1_000_000;

struct ModuleNames {
    module_name: Option<String>,
    func_names: HashMap<u32, String>,
}

fn read_leb_u32(bytes: &[u8], pos: &mut usize) -> Option<u32> {
    let mut result = 0u32;
    let mut shift = 0u32;
    for _ in 0..5 {
        let byte = *bytes.get(*pos)?;
        *pos += 1;
        if shift == 28 && (byte & 0xf0) != 0 {
            return None;
        }
        result |= u32::from(byte & 0x7f) << shift;
        if (byte & 0x80) == 0 {
            return Some(result);
        }
        shift += 7;
    }
    None
}

fn read_name(bytes: &[u8], pos: &mut usize) -> Option<String> {
    let len = read_leb_u32(bytes, pos)? as usize;
    let end = pos.checked_add(len)?;
    let slice = bytes.get(*pos..end)?;
    *pos = end;
    std::str::from_utf8(slice).ok().map(str::to_owned)
}

fn parse_module_names(decoded: &DecodedModule) -> ModuleNames {
    let mut module_name: Option<String> = None;
    let mut func_names: HashMap<u32, String> = HashMap::new();

    for section in &decoded.customs {
        if section.name != "name" {
            continue;
        }
        let Some(payload) = decoded.bytes.get(section.data.start..section.data.end) else {
            continue;
        };
        let mut pos = 0usize;
        while pos < payload.len() {
            let sub_id = payload[pos];
            pos += 1;
            let Some(sub_len) = read_leb_u32(payload, &mut pos) else {
                break;
            };
            let Some(sub_end) = pos.checked_add(sub_len as usize) else {
                break;
            };
            let Some(sub) = payload.get(pos..sub_end) else {
                break;
            };
            pos = sub_end;

            let mut sub_pos = 0usize;
            match sub_id {
                0 => {
                    if module_name.is_none()
                        && let Some(name) = read_name(sub, &mut sub_pos)
                    {
                        module_name = Some(name);
                    }
                }
                1 => {
                    let Some(count) = read_leb_u32(sub, &mut sub_pos) else {
                        continue;
                    };
                    let capped = (count as usize).min(MAX_NAME_ENTRIES);
                    for _ in 0..capped {
                        let Some(idx) = read_leb_u32(sub, &mut sub_pos) else {
                            break;
                        };
                        let Some(name) = read_name(sub, &mut sub_pos) else {
                            break;
                        };
                        func_names.entry(idx).or_insert(name);
                    }
                }
                _ => {}
            }
        }
    }

    // Fall back to the first matching function export name for any unnamed function.
    for export in &decoded.exports {
        if export.kind == ExternalKind::Func {
            func_names
                .entry(export.index)
                .or_insert_with(|| export.name.clone());
        }
    }

    ModuleNames {
        module_name,
        func_names,
    }
}

impl Store {
    /// Captures WebAssembly backtrace frames from an innermost-first iterator of
    /// `(instance_index, body_index)` pairs.
    #[cold]
    #[inline(never)]
    pub(crate) fn backtrace_from_iter(
        &self,
        frames: impl IntoIterator<Item = (usize, usize)>,
    ) -> Vec<BacktraceFrame> {
        let mut cache: HashMap<usize, ModuleNames> = HashMap::new();
        let mut out = Vec::new();
        for (inst_id, body) in frames {
            let Some(inst) = self.instances.get(inst_id) else {
                continue;
            };
            let func_index = (inst.module.data.imported_funcs + body) as u32;
            let names = cache
                .entry(inst_id)
                .or_insert_with(|| parse_module_names(inst.module.data.inner.decoded()));
            out.push(BacktraceFrame {
                func_index,
                func_name: names.func_names.get(&func_index).cloned(),
                module_name: names.module_name.clone(),
                instance: inst_id,
            });
        }
        out
    }

    /// Attaches (or appends, for traps crossing host re-entry) WebAssembly stack
    /// frames to a trap error. Non-trap errors are returned untouched.
    #[cold]
    #[inline(never)]
    pub(crate) fn attach_trap_backtrace(
        &self,
        error: Error,
        frames: impl IntoIterator<Item = (usize, usize)>,
    ) -> Error {
        if error.kind != ErrorKind::Trap {
            return error;
        }
        let outer = self.backtrace_from_iter(frames);
        if outer.is_empty() {
            return error;
        }
        if error.backtrace().is_empty() {
            error.with_backtrace(outer)
        } else {
            let mut combined = error.backtrace().to_vec();
            combined.extend(outer);
            error.with_backtrace(combined)
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        BacktraceFrame, Config, Engine, ErrorKind, External, FeatureSet, FuncType, Linker,
        ResourceLimits, RunOutcome, Store, TrapCode, Value,
    };

    fn leb_u32(out: &mut Vec<u8>, mut v: u32) {
        loop {
            let mut b = (v & 0x7f) as u8;
            v >>= 7;
            if v != 0 {
                b |= 0x80;
            }
            out.push(b);
            if v == 0 {
                break;
            }
        }
    }

    fn section(id: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![id];
        leb_u32(&mut out, payload.len() as u32);
        out.extend_from_slice(payload);
        out
    }

    fn custom_name_section(module_name: Option<&str>, func_names: &[(u32, &str)]) -> Vec<u8> {
        let mut payload = Vec::new();
        leb_u32(&mut payload, 4);
        payload.extend_from_slice(b"name");
        if let Some(mname) = module_name {
            let mut sub = Vec::new();
            leb_u32(&mut sub, mname.len() as u32);
            sub.extend_from_slice(mname.as_bytes());
            payload.push(0);
            leb_u32(&mut payload, sub.len() as u32);
            payload.extend_from_slice(&sub);
        }
        if !func_names.is_empty() {
            let mut sub = Vec::new();
            leb_u32(&mut sub, func_names.len() as u32);
            for &(idx, name) in func_names {
                leb_u32(&mut sub, idx);
                leb_u32(&mut sub, name.len() as u32);
                sub.extend_from_slice(name.as_bytes());
            }
            payload.push(1);
            leb_u32(&mut payload, sub.len() as u32);
            payload.extend_from_slice(&sub);
        }
        section(0, &payload)
    }

    fn wasm_module(secs: &[Vec<u8>]) -> Vec<u8> {
        let mut out = b"\x00asm\x01\x00\x00\x00".to_vec();
        for s in secs {
            out.extend_from_slice(s);
        }
        out
    }

    #[test]
    fn trap_backtrace_captures_innermost_first_names_exports_and_tail_calls() {
        // Functions:
        //   0 ("entry", exported as "entry"): calls 1
        //   1 (unnamed internal, no export, no debug name): calls 2
        //   2 (exported as "mid_exp", no debug name): calls 3
        //   3 (debug name "boom_dbg", not exported): unreachable
        //   4 (exported as "tail_entry", debug name "tail_entry"): return_call 3
        let wasm = wasm_module(&[
            section(1, &[1, 0x60, 0, 0]),
            section(3, &[5, 0, 0, 0, 0, 0]),
            section(
                7,
                &[
                    3, 5, b'e', b'n', b't', b'r', b'y', 0, 0, 7, b'm', b'i', b'd', b'_', b'e',
                    b'x', b'p', 0, 2, 10, b't', b'a', b'i', b'l', b'_', b'e', b'n', b't', b'r',
                    b'y', 0, 4,
                ],
            ),
            section(
                10,
                &[
                    5, // 5 bodies
                    4, 0, 0x10, 1, 0x0b, // func 0: call 1
                    4, 0, 0x10, 2, 0x0b, // func 1: call 2
                    4, 0, 0x10, 3, 0x0b, // func 2: call 3
                    3, 0, 0x00, 0x0b, // func 3: unreachable
                    4, 0, 0x12, 3, 0x0b, // func 4: return_call 3
                ],
            ),
            custom_name_section(Some("demo_mod"), &[(3, "boom_dbg"), (4, "tail_entry")]),
        ]);

        let engine = Engine::new(Config::default()).unwrap();
        let module = engine.compile(&wasm).unwrap();
        let mut store = Store::new(&engine);
        let inst = Linker::new(&engine)
            .instantiate(&mut store, &module)
            .unwrap();
        let External::Func(entry) = inst.export(&store, "entry").unwrap() else {
            panic!();
        };
        let err = store.invoke(entry, &[]).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Trap);
        assert_eq!(err.trap_code, Some(TrapCode::Unreachable));
        assert_eq!(
            err.backtrace(),
            &[
                BacktraceFrame {
                    func_index: 3,
                    func_name: Some("boom_dbg".into()),
                    module_name: Some("demo_mod".into()),
                    instance: 0,
                },
                BacktraceFrame {
                    func_index: 2,
                    func_name: Some("mid_exp".into()),
                    module_name: Some("demo_mod".into()),
                    instance: 0,
                },
                BacktraceFrame {
                    func_index: 1,
                    func_name: None,
                    module_name: Some("demo_mod".into()),
                    instance: 0,
                },
                BacktraceFrame {
                    func_index: 0,
                    func_name: Some("entry".into()),
                    module_name: Some("demo_mod".into()),
                    instance: 0,
                },
            ]
        );
        let display = err.to_string();
        assert!(display.contains("demo_mod::boom_dbg"));
        assert!(display.contains("demo_mod::mid_exp"));
        assert!(display.contains("demo_mod::func[1]"));
        assert!(display.contains("demo_mod::entry"));

        // Tail call replaces caller frame cleanly.
        let External::Func(tail_entry) = inst.export(&store, "tail_entry").unwrap() else {
            panic!();
        };
        let tail_err = store.invoke(tail_entry, &[]).unwrap_err();
        assert_eq!(
            tail_err.backtrace(),
            &[BacktraceFrame {
                func_index: 3,
                func_name: Some("boom_dbg".into()),
                module_name: Some("demo_mod".into()),
                instance: 0,
            }]
        );

        // Fuel exhaustion (ResourceLimit, not Trap) carries no trap backtrace.
        let fuel_engine = Engine::new(Config {
            features: FeatureSet::default(),
            limits: ResourceLimits {
                fuel: Some(1),
                ..ResourceLimits::default()
            },
        })
        .unwrap();
        let fuel_mod = fuel_engine.compile(&wasm).unwrap();
        let mut fuel_store = Store::new(&fuel_engine);
        let fuel_inst = Linker::new(&fuel_engine)
            .instantiate(&mut fuel_store, &fuel_mod)
            .unwrap();
        let External::Func(fuel_entry) = fuel_inst.export(&fuel_store, "entry").unwrap() else {
            panic!();
        };
        let oom = fuel_store.invoke(fuel_entry, &[]).unwrap_err();
        assert_eq!(oom.kind, ErrorKind::ResourceLimit);
        assert!(oom.backtrace().is_empty());
    }

    #[test]
    fn trap_backtrace_spans_cross_instance_and_host_reentry() {
        // Callee module (instance 0): func 0 ("leaf") traps on i32.div_s by zero.
        let callee_wasm = wasm_module(&[
            section(1, &[1, 0x60, 0, 1, 0x7f]),
            section(3, &[1, 0]),
            section(7, &[1, 4, b'l', b'e', b'a', b'f', 0, 0]),
            section(10, &[1, 7, 0, 0x41, 1, 0x41, 0, 0x6d, 0x0b]),
            custom_name_section(Some("callee_mod"), &[(0, "leaf")]),
        ]);
        // Caller module (instance 1): imports func 0 ("env"."cb": () -> i32), defines func 1 ("outer").
        let caller_wasm = wasm_module(&[
            section(1, &[1, 0x60, 0, 1, 0x7f]),
            section(2, &[1, 3, b'e', b'n', b'v', 2, b'c', b'b', 0, 0]),
            section(3, &[1, 0]),
            section(7, &[1, 5, b'o', b'u', b't', b'e', b'r', 0, 1]),
            section(10, &[1, 4, 0, 0x10, 0, 0x0b]),
            custom_name_section(Some("caller_mod"), &[(1, "outer")]),
        ]);

        let engine = Engine::new(Config::default()).unwrap();
        let callee_mod = engine.compile(&callee_wasm).unwrap();
        let caller_mod = engine.compile(&caller_wasm).unwrap();
        let mut store = Store::new(&engine);
        let callee_inst = Linker::new(&engine)
            .instantiate(&mut store, &callee_mod)
            .unwrap();
        let External::Func(leaf) = callee_inst.export(&store, "leaf").unwrap() else {
            panic!();
        };

        // 1) Direct cross-instance call: outer (instance 1, func 1) -> leaf (instance 0, func 0).
        let mut linker = Linker::new(&engine);
        linker.define("env", "cb", External::Func(leaf)).unwrap();
        let caller_inst = linker.instantiate(&mut store, &caller_mod).unwrap();
        let External::Func(outer) = caller_inst.export(&store, "outer").unwrap() else {
            panic!();
        };
        let err = store.invoke(outer, &[]).unwrap_err();
        assert_eq!(err.trap_code, Some(TrapCode::IntegerDivisionByZero));
        assert_eq!(
            err.backtrace(),
            &[
                BacktraceFrame {
                    func_index: 0,
                    func_name: Some("leaf".into()),
                    module_name: Some("callee_mod".into()),
                    instance: 0,
                },
                BacktraceFrame {
                    func_index: 1,
                    func_name: Some("outer".into()),
                    module_name: Some("caller_mod".into()),
                    instance: 1,
                },
            ]
        );

        // 2) Host re-entry: outer2 (instance 2, func 1) -> host -> leaf (instance 0, func 0).
        let host = store
            .create_host_func_with_caller(
                FuncType::new(vec![], vec![crate::ValType::I32]),
                move |caller, _| match caller.store().invoke(leaf, &[])? {
                    RunOutcome::Returned(v) => Ok(v),
                    _ => Ok(vec![Value::I32(0)]),
                },
            )
            .unwrap();
        let mut linker2 = Linker::new(&engine);
        linker2.define("env", "cb", External::Func(host)).unwrap();
        let caller_inst2 = linker2.instantiate(&mut store, &caller_mod).unwrap();
        let External::Func(outer2) = caller_inst2.export(&store, "outer").unwrap() else {
            panic!();
        };
        let err2 = store.invoke(outer2, &[]).unwrap_err();
        assert_eq!(err2.trap_code, Some(TrapCode::IntegerDivisionByZero));
        assert_eq!(
            err2.backtrace(),
            &[
                BacktraceFrame {
                    func_index: 0,
                    func_name: Some("leaf".into()),
                    module_name: Some("callee_mod".into()),
                    instance: 0,
                },
                BacktraceFrame {
                    func_index: 1,
                    func_name: Some("outer".into()),
                    module_name: Some("caller_mod".into()),
                    instance: 2,
                },
            ]
        );
    }

    #[test]
    fn malformed_name_section_falls_back_gracefully_to_exports() {
        let mut bad_payload = Vec::new();
        leb_u32(&mut bad_payload, 4);
        bad_payload.extend_from_slice(b"name");
        // Truncated subsection length & invalid UTF-8 bytes
        bad_payload.extend_from_slice(&[0x01, 0xff, 0xff, 0x01, 0xff]);
        let wasm = wasm_module(&[
            section(1, &[1, 0x60, 0, 0]),
            section(3, &[1, 0]),
            section(7, &[1, 4, b't', b'r', b'a', b'p', 0, 0]),
            section(10, &[1, 3, 0, 0x00, 0x0b]),
            section(0, &bad_payload),
        ]);
        let engine = Engine::new(Config::default()).unwrap();
        let module = engine.compile(&wasm).unwrap();
        let mut store = Store::new(&engine);
        let inst = Linker::new(&engine)
            .instantiate(&mut store, &module)
            .unwrap();
        let External::Func(f) = inst.export(&store, "trap").unwrap() else {
            panic!();
        };
        let err = store.invoke(f, &[]).unwrap_err();
        assert_eq!(
            err.backtrace(),
            &[BacktraceFrame {
                func_index: 0,
                func_name: Some("trap".into()),
                module_name: None,
                instance: 0,
            }]
        );
    }
}
