namespace waot;

fn number_import(module_name: const u8[:], name: const u8[:]) -> bool {
    if module_name == "goose" {
        return name == "print_f64" || name == "print_f32" || name == "format_f64" || name == "format_f32";
    }
    return module_name == "env" && (name == "bench_input" || name == "bench_input_f64" || name == "gs_f64_digits");
}
