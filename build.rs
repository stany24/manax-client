fn main() {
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
