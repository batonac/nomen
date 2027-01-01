fn main() {
    // Without a suffix the style follows the light or dark setting of the system.
    let config = slint_build::CompilerConfiguration::new().with_style("fluent".into());
    slint_build::compile_with_config("ui/app.slint", config).expect("failed to compile the UI");
}
