fn main() {
    // The `.po` files are compiled in; texts written without a context are looked up without one.
    let config = slint_build::CompilerConfiguration::new()
        .with_bundled_translations("translations")
        .with_default_translation_context(slint_build::DefaultTranslationContext::None);
    slint_build::compile_with_config("ui/app.slint", config).expect("Slint build failed");
    // Asked of the target, not of the machine building: the Windows release is cross-compiled.
    if std::env::var("CARGO_CFG_TARGET_OS").is_ok_and(|os| os == "windows") {
        windows_resources();
    }
}

/// The icon and version information of the `.exe`.
fn windows_resources() {
    println!("cargo:rerun-if-changed=packaging/icon.ico");
    winresource::WindowsResource::new()
        .set_icon("packaging/icon.ico")
        .set("ProductName", "Manax")
        .set("FileDescription", "Manax")
        .compile()
        .expect("Windows resources failed");
}
