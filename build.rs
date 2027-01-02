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

/// `packaging/beckon.ico` as a resource file (.res): what the linker puts into
/// the exe, for File Explorer and the list of installed apps.
fn icon_resource(ico: &[u8]) -> Vec<u8> {
    const RT_ICON: u16 = 3;
    const RT_GROUP_ICON: u16 = 14;
    fn entry(out: &mut Vec<u8>, kind: u16, name: u16, data: &[u8]) {
        out.extend((data.len() as u32).to_le_bytes());
        out.extend(32u32.to_le_bytes()); // the header's size
        for v in [0xFFFF, kind, 0xFFFF, name] {
            out.extend(v.to_le_bytes());
        }
        out.extend(0u32.to_le_bytes()); // data version
        out.extend(0x1010u16.to_le_bytes()); // movable, pure
        out.extend(0x0409u16.to_le_bytes()); // language
        out.extend([0; 8]); // version, characteristics
        out.extend(data);
        out.resize(out.len().next_multiple_of(4), 0);
    }
    let mut out = Vec::new();
    entry(&mut out, 0, 0, &[]); // every .res file starts with an empty one
    let count = u16::from_le_bytes([ico[4], ico[5]]);
    let mut group = ico[..6].to_vec();
    for i in 0..count as usize {
        let e = &ico[6 + i * 16..][..16];
        let at = |n: usize| u32::from_le_bytes([e[n], e[n + 1], e[n + 2], e[n + 3]]) as usize;
        let id = i as u16 + 1;
        entry(&mut out, RT_ICON, id, &ico[at(12)..][..at(8)]);
        // In the exe, an icon is named where the file says how far in it is.
        group.extend(&e[..12]);
        group.extend(id.to_le_bytes());
    }
    entry(&mut out, RT_GROUP_ICON, 1, &group);
    out
}

fn main() {
    println!("cargo:rerun-if-changed=packaging/beckon.ico");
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
    let out = std::env::var("OUT_DIR").unwrap_or_default();
    let res = Path::new(&out).join("beckon.res");
    let made = std::fs::read("packaging/beckon.ico")
        .and_then(|ico| std::fs::write(&res, icon_resource(&ico)));
    if let Err(e) = made {
        println!("cargo:warning=Beckon gets no icon: {e}");
    }
    if target.contains("msvc") {
        let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default();
        let manifest = Path::new(&dir)
            .join("packaging")
            .join("beckon.exe.manifest");
        if res.exists() {
            println!("cargo:rustc-link-arg-bins={}", res.display());
        }
        println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
        println!(
            "cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}",
            manifest.display()
        );
        // Windows' own libraries only come from Windows' folder, not from
        // the one Beckon is in.
        println!("cargo:rustc-link-arg-bins=/DEPENDENTLOADFLAG:0x800");
        // Keeps RivaTuner's overlay out of Beckon: see src/hooked.rs.
        println!("cargo:rustc-link-arg-bins=/EXPORT:RTSSHooksCompatibility,DATA");
        println!("cargo:rustc-link-arg-bins=/NOIMPLIB");
    } else if target.contains("windows-gnu") {
        let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap_or_default();
        let def = Path::new(&dir).join("packaging").join("beckon.def");
        println!("cargo:rustc-link-arg-bins={}", def.display());
        // The GNU linker wants the resources as an object file.
        let obj = Path::new(&out).join("beckon-res.o");
        let made = Command::new("x86_64-w64-mingw32-windres")
            .args(["-J", "res", "-O", "coff"])
            .args([&res, &obj])
            .status();
        if made.is_ok_and(|s| s.success()) {
            println!("cargo:rustc-link-arg-bins={}", obj.display());
        }
    }
}
