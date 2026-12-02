fn main() {
    // Tauri embeds its Windows manifest (only the Common-Controls v6
    // dependency) into bins alone, so test exes that import v6-only comctl32
    // entry points fail to load (0xC0000139). Drop it and ask the linker for
    // the same dependency on every linked target instead: app, lib tests and
    // integration tests. No effect on macOS.
    let attributes = tauri_build::Attributes::new()
        .windows_attributes(tauri_build::WindowsAttributes::new_without_app_manifest());
    if let Err(error) = tauri_build::try_build(attributes) {
        panic!("{error:#}");
    }
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg=/MANIFESTDEPENDENCY:type='win32' name='Microsoft.Windows.Common-Controls' version='6.0.0.0' processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'"
        );
    }
}
