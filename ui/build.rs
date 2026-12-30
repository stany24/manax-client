use std::thread;

/// Windows gives the main thread 1 MB, too little for the Slint compiler when it is built unoptimized, as build
/// scripts are in a release.
const STACK_SIZE: usize = 64 * 1024 * 1024;

fn main() {
    let compilation = thread::Builder::new().stack_size(STACK_SIZE).spawn(compile);
    compilation
        .expect("no thread to compile Slint in")
        .join()
        .expect("Slint build failed");
}

fn compile() {
    // What the end-to-end tests (`src/e2e`) find the views by; a release has no use for it.
    let debug_info = std::env::var("PROFILE").is_ok_and(|profile| profile == "debug");
    // The `.po` files are compiled in; texts written without a context are looked up without one.
    let config = slint_build::CompilerConfiguration::new()
        .with_debug_info(debug_info)
        .with_bundled_translations("../translations")
        .with_default_translation_context(slint_build::DefaultTranslationContext::None);
    slint_build::compile_with_config("app.slint", config).expect("Slint build failed");
}
