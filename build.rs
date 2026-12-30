//! Embeds the application manifest, and the commit the build is made from.
//!
//! The manifest carries Beckon's package identity (used for notifications once
//! packaging\register.ps1 has run); without the registration Beckon simply
//! runs without identity.

use std::path::Path;
use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    let text = String::from_utf8(out.stdout).ok()?;
    out.status.success().then(|| text.trim().to_string())
}

/// "264e603 2026-12-27", with "+changes" when the source differs from it.
fn commit() -> String {
    let Some(commit) = git(&["log", "-1", "--format=%h %cs"]) else {
        return "unknown commit".into();
    };
    let changed = git(&["status", "--porcelain", "--untracked-files=no"]);
    match changed.is_some_and(|c| !c.is_empty()) {
        true => format!("{commit} +changes"),
        false => commit,
    }
}

fn main() {
    println!("cargo:rerun-if-changed=packaging/beckon.exe.manifest");
    println!("cargo:rerun-if-changed=packaging/beckon.def");
    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=Cargo.toml");
    // Changes with every commit and checkout.
    if let Some(head) = git(&["rev-parse", "--git-path", "logs/HEAD"]) {
        if Path::new(&head).exists() {
            println!("cargo:rerun-if-changed={head}");
        }
    }
    println!("cargo:rustc-env=BECKON_COMMIT={}", commit());

    let target = std::env::var("TARGET").unwrap_or_default();
    if target.contains("msvc") {
        let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default();
        let manifest = Path::new(&dir)
            .join("packaging")
            .join("beckon.exe.manifest");
        println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}",
            manifest.display()
        );
        // Keeps RivaTuner's overlay out of Beckon: see src/hooked.rs.
        println!("cargo:rustc-link-arg-bins=/EXPORT:RTSSHooksCompatibility,DATA");
        println!("cargo:rustc-link-arg-bins=/NOIMPLIB");
    } else if target.contains("windows-gnu") {
        let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default();
        let def = Path::new(&dir).join("packaging").join("beckon.def");
        println!("cargo:rustc-link-arg-bins={}", def.display());
    }
}
