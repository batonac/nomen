fn main() {
    // The palette in ui/theme.slint is dark, so the stock widgets are too.
    let config = slint_build::CompilerConfiguration::new().with_style("fluent-dark".into());
    slint_build::compile_with_config("ui/app.slint", config).expect("failed to compile the UI");
}
