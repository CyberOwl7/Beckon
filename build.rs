//! Embeds the application manifest. It carries Beckon's package identity
//! (used for notifications once packaging\register.ps1 has run); without the
//! registration Beckon simply runs without identity.

fn main() {
    println!("cargo:rerun-if-changed=packaging/beckon.exe.manifest");
    let target = std::env::var("TARGET").unwrap_or_default();
    if target.contains("msvc") {
        let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default();
        let manifest = std::path::Path::new(&dir)
            .join("packaging")
            .join("beckon.exe.manifest");
        println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}",
            manifest.display()
        );
    }
}
