//! Settings export and import as `beckon-settings.zip`.
//!
//! The zip holds config.toml, pins.toml and zones.toml from
//! `%APPDATA%\Beckon`. It is written uncompressed (the files are tiny), so no
//! compression library is needed. Import reads zips written this way; a zip
//! that was re-compressed elsewhere is refused with a message saying so.

use std::path::{Path, PathBuf};

const FILES: [&str; 3] = ["config.toml", "pins.toml", "zones.toml"];

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xEDB8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// A zip with the given (name, bytes) entries, stored without compression.
pub fn zip(entries: &[(String, Vec<u8>)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data) in entries {
        let offset = out.len() as u32;
        let crc = crc32(data);
        let n = name.as_bytes();
        let local = |v: &mut Vec<u8>| {
            v.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
            v.extend_from_slice(&20u16.to_le_bytes()); // version needed
            v.extend_from_slice(&0x0800u16.to_le_bytes()); // UTF-8 names
            v.extend_from_slice(&0u16.to_le_bytes()); // stored
            v.extend_from_slice(&0u16.to_le_bytes()); // time
            v.extend_from_slice(&0x21u16.to_le_bytes()); // date: 1980-01-01
            v.extend_from_slice(&crc.to_le_bytes());
            v.extend_from_slice(&(data.len() as u32).to_le_bytes());
            v.extend_from_slice(&(data.len() as u32).to_le_bytes());
            v.extend_from_slice(&(n.len() as u16).to_le_bytes());
            v.extend_from_slice(&0u16.to_le_bytes());
        };
        local(&mut out);
        out.extend_from_slice(n);
        out.extend_from_slice(data);

        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes()); // version made by
        central.extend_from_slice(&20u16.to_le_bytes());
        central.extend_from_slice(&0x0800u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0x21u16.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(data.len() as u32).to_le_bytes());
        central.extend_from_slice(&(n.len() as u16).to_le_bytes());
        central.extend_from_slice(&[0u8; 8]); // extra, comment, disk, internal attrs
        central.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(n);
    }
    let cd_offset = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&[0u8; 4]); // disk numbers
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn u16_at(b: &[u8], i: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(i..i + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], i: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(i..i + 4)?.try_into().ok()?))
}

/// The entries of a zip written by `zip` (stored entries only).
pub fn unzip(b: &[u8]) -> Result<Vec<(String, Vec<u8>)>, String> {
    let bad = || "This isn't a Beckon settings file.".to_string();
    // End of central directory: search back from the end (no long comments expected).
    let eocd = (0..b.len().saturating_sub(21))
        .rev()
        .take(70_000)
        .find(|&i| u32_at(b, i) == Some(0x0605_4b50))
        .ok_or_else(bad)?;
    let count = u16_at(b, eocd + 10).ok_or_else(bad)? as usize;
    let mut p = u32_at(b, eocd + 16).ok_or_else(bad)? as usize;
    let mut out = Vec::new();
    for _ in 0..count {
        if u32_at(b, p) != Some(0x0201_4b50) {
            return Err(bad());
        }
        let method = u16_at(b, p + 10).ok_or_else(bad)?;
        let crc = u32_at(b, p + 16).ok_or_else(bad)?;
        let size = u32_at(b, p + 20).ok_or_else(bad)? as usize;
        let nlen = u16_at(b, p + 28).ok_or_else(bad)? as usize;
        let xlen = u16_at(b, p + 30).ok_or_else(bad)? as usize;
        let clen = u16_at(b, p + 32).ok_or_else(bad)? as usize;
        let local = u32_at(b, p + 42).ok_or_else(bad)? as usize;
        let name =
            String::from_utf8_lossy(b.get(p + 46..p + 46 + nlen).ok_or_else(bad)?).to_string();
        p += 46 + nlen + xlen + clen;
        if method != 0 {
            return Err(format!(
                "{name} is compressed. Import the file exactly as Beckon exported it (don't re-zip it)."
            ));
        }
        let lnlen = u16_at(b, local + 26).ok_or_else(bad)? as usize;
        let lxlen = u16_at(b, local + 28).ok_or_else(bad)? as usize;
        let start = local + 30 + lnlen + lxlen;
        let data = b.get(start..start + size).ok_or_else(bad)?.to_vec();
        if crc32(&data) != crc {
            return Err(format!("{name} is damaged."));
        }
        out.push((name, data));
    }
    Ok(out)
}

/// Writes the settings zip to `dest`.
pub fn export(dest: &Path) -> Result<(), String> {
    let dir = crate::paths::config_dir();
    let entries: Vec<(String, Vec<u8>)> = FILES
        .iter()
        .filter_map(|f| std::fs::read(dir.join(f)).ok().map(|d| (f.to_string(), d)))
        .collect();
    if entries.is_empty() {
        return Err("There are no settings to export yet.".into());
    }
    std::fs::write(dest, zip(&entries)).map_err(|e| format!("Could not save the file: {e}"))
}

/// Reads a settings zip and replaces the current files, keeping the old ones
/// as *.before-import. Returns the names imported.
pub fn import(src: &Path) -> Result<Vec<String>, String> {
    let bytes = std::fs::read(src).map_err(|e| format!("Could not read the file: {e}"))?;
    let entries = unzip(&bytes)?;
    let entries: Vec<(String, Vec<u8>)> = entries
        .into_iter()
        .filter(|(n, _)| FILES.contains(&n.as_str()))
        .collect();
    if entries.is_empty() {
        return Err("This isn't a Beckon settings file.".into());
    }
    // Check every file reads as what Beckon will load it as before touching
    // anything: valid TOML of the wrong shape would load as defaults or not
    // at all, and replace the settings in use.
    for (name, data) in &entries {
        let text = std::str::from_utf8(data).map_err(|_| format!("{name} isn't text."))?;
        let checked = match name.as_str() {
            "config.toml" => toml::from_str::<crate::config::Config>(text).map(|_| ()),
            "pins.toml" => toml::from_str::<crate::pins::Pins>(text).map(|_| ()),
            "zones.toml" => toml::from_str::<crate::zones::Store>(text).map(|_| ()),
            _ => text.parse::<toml::Table>().map(|_| ()),
        };
        checked.map_err(|e| format!("{name} has an error: {e}"))?;
    }
    let dir = crate::paths::config_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let mut done = Vec::new();
    for (name, data) in entries {
        let path: PathBuf = dir.join(&name);
        if path.exists() {
            let _ = std::fs::copy(&path, dir.join(format!("{name}.before-import")));
        }
        // Whole or not at all: a half-written file would load as defaults.
        crate::util::write_atomic(&path, data)
            .map_err(|e| format!("Could not write {name}: {e}"))?;
        done.push(name);
    }
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let entries = vec![
            (
                "config.toml".to_string(),
                b"[bar]\nmode = \"centered\"\n".to_vec(),
            ),
            ("pins.toml".to_string(), Vec::new()),
        ];
        let z = zip(&entries);
        assert_eq!(unzip(&z).unwrap(), entries);
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }
}
