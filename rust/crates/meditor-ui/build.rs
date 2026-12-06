fn main() {
    if cfg!(windows) {
        std::thread::Builder::new()
            .name("compile-check-ui".to_owned())
            .stack_size(8 * 1024 * 1024)
            .spawn(compile_ui)
            .expect("start Slint compiler")
            .join()
            .expect("Slint compiler panicked");
    } else {
        compile_ui();
    }
}

fn compile_ui() {
    let config = slint_build::CompilerConfiguration::new()
        .with_style("fluent-dark".into())
        .with_debug_info(true);
    slint_build::compile_with_config("ui/check.slint", config).expect("compile check UI");
}
