// SPDX-License-Identifier: AGPL-3.0-only
//! Embeds ../assets/geminilink.ico into geminilink-setup.exe without rc.exe.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

fn push_res_header(out: &mut Vec<u8>, data_size: u32, res_type: u16, res_name: u16, lang: u16) {
    out.extend_from_slice(&data_size.to_le_bytes()); // DataSize
    out.extend_from_slice(&32u32.to_le_bytes()); // HeaderSize
    out.extend_from_slice(&0xFFFFu16.to_le_bytes()); // Type ordinal marker
    out.extend_from_slice(&res_type.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes()); // Name ordinal marker
    out.extend_from_slice(&res_name.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    out.extend_from_slice(&0x1030u16.to_le_bytes()); // MemoryFlags (MOVEABLE | PURE | DISCARDABLE)
    out.extend_from_slice(&lang.to_le_bytes()); // LanguageId
    out.extend_from_slice(&0u32.to_le_bytes()); // Version
    out.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
}

fn pad4(out: &mut Vec<u8>) {
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}

fn write_icon_res(ico_path: &Path, res_path: &Path) -> Result<(), String> {
    let data = fs::read(ico_path).map_err(|e| format!("read {}: {e}", ico_path.display()))?;
    if data.len() < 6 {
        return Err("ICO file too short".into());
    }
    let reserved = u16::from_le_bytes([data[0], data[1]]);
    let ico_type = u16::from_le_bytes([data[2], data[3]]);
    let count = u16::from_le_bytes([data[4], data[5]]) as usize;
    if reserved != 0 || ico_type != 1 || count == 0 {
        return Err("invalid ICO header".into());
    }
    let dir_end = 6 + count * 16;
    if data.len() < dir_end {
        return Err("ICO directory truncated".into());
    }

    let mut res = Vec::with_capacity(data.len() + 256);
    // Standard empty 32-byte Win32 .res file header.
    res.extend_from_slice(&0u32.to_le_bytes());
    res.extend_from_slice(&32u32.to_le_bytes());
    res.extend_from_slice(&0xFFFFu16.to_le_bytes());
    res.extend_from_slice(&0u16.to_le_bytes());
    res.extend_from_slice(&0xFFFFu16.to_le_bytes());
    res.extend_from_slice(&0u16.to_le_bytes());
    res.extend_from_slice(&[0u8; 16]);

    let mut group = Vec::with_capacity(6 + count * 14);
    group.extend_from_slice(&0u16.to_le_bytes()); // idReserved
    group.extend_from_slice(&1u16.to_le_bytes()); // idType = icon
    group.extend_from_slice(&(count as u16).to_le_bytes());

    const RT_ICON: u16 = 3;
    const RT_GROUP_ICON: u16 = 14;
    const LANG_EN_US: u16 = 0x0409;

    for i in 0..count {
        let base = 6 + i * 16;
        let entry = &data[base..base + 16];
        let size = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]) as usize;
        let offset = u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]) as usize;
        let end = offset
            .checked_add(size)
            .ok_or_else(|| "ICO offset overflow".to_owned())?;
        if end > data.len() {
            return Err(format!("ICO entry {i} out of bounds"));
        }
        let icon_id = (i + 1) as u16;
        group.extend_from_slice(&entry[0..12]);
        group.extend_from_slice(&icon_id.to_le_bytes());

        push_res_header(&mut res, size as u32, RT_ICON, icon_id, LANG_EN_US);
        res.extend_from_slice(&data[offset..end]);
        pad4(&mut res);
    }

    push_res_header(&mut res, group.len() as u32, RT_GROUP_ICON, 1, LANG_EN_US);
    res.extend_from_slice(&group);
    pad4(&mut res);

    fs::write(res_path, res).map_err(|e| format!("write {}: {e}", res_path.display()))
}

fn configure_embedded_app_exe() {
    println!("cargo:rustc-check-cfg=cfg(embedded_app_exe)");
    println!("cargo:rerun-if-env-changed=GEMINILINK_EMBED_APP_EXE");
    println!("cargo:rerun-if-changed=../LICENSE");
    println!("cargo:rerun-if-changed=../NOTICE.txt");

    let Some(raw) = env::var_os("GEMINILINK_EMBED_APP_EXE").filter(|v| !v.is_empty()) else {
        return;
    };
    let raw_path = PathBuf::from(raw);
    let meta = fs::metadata(&raw_path).unwrap_or_else(|e| {
        panic!(
            "GEMINILINK_EMBED_APP_EXE path '{}' is not accessible: {e}",
            raw_path.display()
        )
    });
    if !meta.is_file() {
        panic!(
            "GEMINILINK_EMBED_APP_EXE path '{}' is not a regular file",
            raw_path.display()
        );
    }
    if meta.len() == 0 {
        panic!(
            "GEMINILINK_EMBED_APP_EXE path '{}' is empty",
            raw_path.display()
        );
    }
    let canonical = fs::canonicalize(&raw_path).unwrap_or_else(|e| {
        panic!(
            "failed to canonicalize GEMINILINK_EMBED_APP_EXE path '{}': {e}",
            raw_path.display()
        )
    });
    let display_path = canonical.display().to_string();
    let normalized = display_path.strip_prefix(r"\\?\").unwrap_or(&display_path);
    println!("cargo:rerun-if-changed={normalized}");
    println!("cargo:rustc-env=GEMINILINK_EMBED_APP_EXE_PATH={normalized}");
    println!("cargo:rustc-cfg=embedded_app_exe");
}

fn main() {
    configure_embedded_app_exe();

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let ico_path = PathBuf::from("../assets/geminilink.ico");
    println!("cargo:rerun-if-changed={}", ico_path.display());
    if !ico_path.exists() {
        return;
    }
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR missing"));
    let res_path = out_dir.join("geminilink-setup-icon.res");
    if let Err(err) = write_icon_res(&ico_path, &res_path) {
        panic!("failed to generate Windows icon resource: {err}");
    }
    println!(
        "cargo:rustc-link-arg-bin=geminilink-setup={}",
        res_path.display()
    );
}
