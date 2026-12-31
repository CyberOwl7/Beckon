//! Other programs' overlays (frame counters, chat, recording). They load a
//! DLL of their own into whatever draws with Direct3D, take Beckon for a game
//! and paint on its bar and menus.

use windows::core::{s, HSTRING};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};

/// RivaTuner Statistics Server leaves a program alone whose exe exports this
/// as 0 (unless its user sets `ForceHooking=1`). The export itself comes from
/// a linker argument in build.rs: Rust exports nothing from an exe.
#[no_mangle]
#[used]
#[allow(non_upper_case_globals)]
pub static RTSSHooksCompatibility: u32 = 0;

/// The DLLs overlays put into other programs.
const OVERLAYS: [(&str, &str); 9] = [
    ("RTSSHooks64.dll", "RivaTuner"),
    ("DiscordHook64.dll", "Discord"),
    ("gameoverlayrenderer64.dll", "Steam"),
    ("nvspcap64.dll", "NVIDIA"),
    ("amdihk64.dll", "AMD"),
    ("igo64.dll", "EA"),
    ("EOSOVH-Win64-Shipping.dll", "Epic Games"),
    ("graphics-hook64.dll", "OBS"),
    ("fraps64.dll", "Fraps"),
];

/// Whether this exe really has the export RivaTuner looks for.
fn opted_out() -> bool {
    unsafe {
        GetModuleHandleW(None)
            .is_ok_and(|exe| GetProcAddress(exe, s!("RTSSHooksCompatibility")).is_some())
    }
}

fn loaded(dll: &str) -> bool {
    unsafe { GetModuleHandleW(&HSTRING::from(dll)) }.is_ok()
}

/// For the problem report: the known overlays in this process. A loaded one
/// doesn't have to draw.
pub fn explain(hide_names: bool) -> String {
    let found: Vec<&str> = OVERLAYS
        .iter()
        .filter(|(dll, _)| loaded(dll))
        .map(|&(_, name)| name)
        .collect();
    format!(
        "Overlays loaded into Beckon: {}\nAsks RivaTuner to stay out: {}\n",
        listed(&found, hide_names),
        if opted_out() { "yes" } else { "no" }
    )
}

fn listed(found: &[&str], hide_names: bool) -> String {
    if found.is_empty() {
        "none known".into()
    } else if hide_names {
        format!("{} (names left out)", found.len())
    } else {
        found.join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlays_are_named_unless_hidden() {
        assert_eq!(listed(&[], true), "none known");
        assert_eq!(listed(&["RivaTuner", "OBS"], false), "RivaTuner, OBS");
        assert_eq!(listed(&["RivaTuner", "OBS"], true), "2 (names left out)");
    }

    #[test]
    fn finds_only_dlls_that_are_loaded() {
        assert!(loaded("KERNEL32.dll"));
        // Not a real overlay: RivaTuner loads itself into this test too.
        assert!(!loaded("beckon-no-such-overlay.dll"));
    }
}
