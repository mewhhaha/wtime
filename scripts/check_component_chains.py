"""Run Rust's composed suspension test and replay both wrappers in Goose."""
import os
from pathlib import Path
import re
import subprocess

from check_run_original import dependencies


def capture(host, tmp):
    libs = dependencies(host)
    original = host / "tests/component_composition.rs"
    src = original.read_text()
    sync = "let composed_sync_chain = composer.compose().unwrap();"
    asynchronous = "let composed_async_bytes = async_composer.compose_bytes().unwrap();"
    for marker, expr, stem in [(sync, "composer.compose_bytes().unwrap()", "bonus"),
                               (asynchronous, "&composed_async_bytes", "delay")]:
        assert src.count(marker) == 1
        src = src.replace(marker, marker + f'\n    std::fs::write(r#"{tmp / (stem + ".wasm")}"#, {expr}).unwrap();')
    entry = "fn imperative_layer_b_linking_shares_guest_resources_and_destructors() {"
    assert src.count(entry) == 1
    src = src.replace(entry, entry + f"""
        std::fs::write(r#"{tmp / 'provider.wasm'}"#, make_resource_provider_component()).unwrap();
        std::fs::write(r#"{tmp / 'consumer.wasm'}"#, make_resource_consumer_component()).unwrap();
        let mut graph = ComponentComposer::new();
        graph.add_component("consumer",make_resource_consumer_component()).unwrap();
        graph.add_component("provider",make_resource_provider_component()).unwrap();
        assert_eq!(graph.plug("consumer","provider").unwrap(),1);
        std::fs::write(r#"{tmp / 'counter.wasm'}"#,graph.compose_bytes().unwrap()).unwrap();
    """)
    inputs = tmp / "composition.rs"
    inputs.write_text(src)
    binary = tmp / "original"
    env = dict(os.environ, CARGO_PKG_VERSION="0.15.0",
               **{"CARGO_BIN_EXE_wtime-run": str(host / "target/debug/wtime-run")})
    cmd = ["rustc", "--edition", "2024", "--test", inputs, "-o", binary,
           "-L", f"dependency={libs['wtime_aot_host'].parent}"]
    for lib in sorted(set(re.findall(r"(wtime_\w+)::", src))):
        cmd.extend(["--extern", f"{lib}={libs[lib]}"])
    subprocess.run(cmd, check=True, env=env, cwd=host)
    for case in ("cooperative_async_suspension_across_sync_and_async_composed_component_chains",
                 "imperative_layer_b_linking_shares_guest_resources_and_destructors"):
        result = subprocess.run([binary, "--exact", case], check=True, env=env, cwd=host,
                                timeout=90, stdout=subprocess.PIPE)
        assert f"test {case} ... ok".encode() in result.stdout, result.stdout
    print("Rust composed chains passed with three and two host yields")


def check_chains(host, tmp, runner, goosew, bootstrap):
    from test import build_linux_test

    capture(host, tmp)
    consumer = build_linux_test(tmp, "chains", goosew, bootstrap)
    for name in ("bonus", "delay"):
        source = tmp / f"{name}.wasm"
        cmd = [consumer, "--allow-files", tmp, "--"]
        subprocess.run([*cmd, source, name, "raw"], check=True, timeout=60)
        for label, producer in [("rust", host / "target/debug/wtime-run"), ("goose", runner)]:
            bundle = tmp / f"{label}-{name}.cwasm"
            subprocess.run([producer, "compile", source, "-o", bundle], check=True, timeout=60)
            subprocess.run([*cmd, bundle, name, "native"], check=True, timeout=60)

    resources = build_linux_test(tmp, "resource_chain", goosew, bootstrap)
    cmd = [resources, "--allow-files", tmp, "--"]
    for label, producer in [("raw", None), ("rust", host / "target/debug/wtime-run"), ("goose", runner)]:
        files = {}
        for name in ("provider", "consumer", "counter"):
            source = tmp / f"{name}.wasm"
            files[name] = source
            if producer:
                bundle = tmp / f"{label}-{name}.cwasm"
                subprocess.run([producer, "compile", source, "-o", bundle], check=True, timeout=60)
                files[name] = bundle
        for name in ("counter", "provider"):
            mode = "native" if producer else "raw"
            subprocess.run([*cmd, files[name], mode, files["consumer"], name], check=True, timeout=60)
