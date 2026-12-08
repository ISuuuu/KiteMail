//! Windows resource scriptless embedder.
//!
//! Packages `data/icons/hicolor/256x256/apps/co.hyprlab.Hylki.png` and
//! `RT_VERSION` (`VS_VERSIONINFO`) into a standard Win32 binary `.res` file
//! (Vista+ ICO supports embedded PNG directly) and passes it to MSVC `link.exe`
//! without requiring `rc.exe` or extra build dependencies.
//!
//! Note: `RT_MANIFEST` (`id = 1, lang = 0x0409`) is already embedded by upstream
//! `gpui-pre`'s `windows-manifest` default feature (`gpui.lib`), so this script
//! intentionally embeds only `RT_ICON`, `RT_GROUP_ICON`, and `RT_VERSION` to
//! avoid `CVT1100` duplicate-manifest linker errors.

use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "windows" {
        return;
    }

    // Windows 默认主线程栈仅 1 MB；未优化的 debug 构建下 GPUI 视图树构建链会占用
    // 近 1 MB 栈空间导致 STATUS_STACK_OVERFLOW，显式将主线程栈预留提升至 8 MB（对齐 Linux/macOS）。
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if target_env == "msvc" {
        println!("cargo:rustc-link-arg=/STACK:8388608");
    } else if target_env == "gnu" {
        println!("cargo:rustc-link-arg=-Wl,--stack,8388608");
    }

    println!("cargo:rerun-if-env-changed=KITEMAIL_VERSION");
    self_check();

    let version_str = env::var("KITEMAIL_VERSION")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
    let parsed_version = parse_version(&version_str);

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let icon_png_path = manifest_dir
        .join("..")
        .join("..")
        .join("data")
        .join("icons")
        .join("hicolor")
        .join("256x256")
        .join("apps")
        .join("co.hyprlab.Hylki.png");

    println!("cargo:rerun-if-changed={}", icon_png_path.display());

    let png_bytes = match fs::read(&icon_png_path) {
        Ok(bytes) => Some(bytes),
        Err(_) => {
            println!(
                "cargo:warning=KiteMail icon PNG not found at {}, skipping exe icon embedding",
                icon_png_path.display()
            );
            None
        }
    };

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let res_path = out_dir.join("kitemail-icon.res");

    let version_info = build_version_info(&version_str, parsed_version);

    let extra_cap = png_bytes.as_ref().map_or(0, Vec::len);
    let mut res = Vec::with_capacity(extra_cap + version_info.len() + 256);
    // 1. Standard 32-byte Win32 .res empty sentinel header.
    write_res_entry(&mut res, 0, 0, 0, &[]);

    if let Some(png_bytes) = png_bytes {
        // 2. RT_ICON (3), ID = 1: raw 256x256 PNG bytes.
        write_res_entry(&mut res, 3, 1, 0x0409, &png_bytes);
        // 3. RT_GROUP_ICON (14), ID = 1: GRPICONDIR + 1 GRPICONDIRENTRY pointing to icon ID 1.
        let mut group = Vec::with_capacity(20);
        group.extend_from_slice(&0u16.to_le_bytes()); // idReserved
        group.extend_from_slice(&1u16.to_le_bytes()); // idType (1 = ICO)
        group.extend_from_slice(&1u16.to_le_bytes()); // idCount
        group.push(0); // bWidth (0 means 256)
        group.push(0); // bHeight (0 means 256)
        group.push(0); // bColorCount
        group.push(0); // bReserved
        group.extend_from_slice(&1u16.to_le_bytes()); // wPlanes
        group.extend_from_slice(&32u16.to_le_bytes()); // wBitCount
        group.extend_from_slice(&(png_bytes.len() as u32).to_le_bytes()); // dwBytesInRes
        group.extend_from_slice(&1u16.to_le_bytes()); // nId (RT_ICON #1)
        write_res_entry(&mut res, 14, 1, 0x0409, &group);
    }

    // 4. RT_VERSION (16), ID = 1, lang = 0x0409: VS_VERSIONINFO metadata.
    write_res_entry(&mut res, 16, 1, 0x0409, &version_info);

    fs::write(&res_path, res).expect("failed to write kitemail-icon.res");
    println!("cargo:rustc-link-arg={}", res_path.display());
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ParsedVersion {
    major: u16,
    minor: u16,
    patch: u16,
    build: u16,
    is_prerelease: bool,
}

fn parse_version(raw: &str) -> ParsedVersion {
    let trimmed = raw.trim();
    let without_v = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    let (before_pre, is_prerelease) = match without_v.split_once('-') {
        Some((left, right)) => (left, !right.is_empty()),
        None => (without_v, false),
    };
    let core = before_pre
        .split_once('+')
        .map_or(before_pre, |(left, _)| left);

    let mut parts = core.split('.');
    let major = parts
        .next()
        .and_then(|p| p.parse::<u16>().ok())
        .unwrap_or_else(|| panic!("invalid version major component in {raw:?}"));
    let minor = parts
        .next()
        .and_then(|p| p.parse::<u16>().ok())
        .unwrap_or_else(|| panic!("invalid version minor component in {raw:?}"));
    let patch = parts
        .next()
        .and_then(|p| p.parse::<u16>().ok())
        .unwrap_or_else(|| panic!("invalid version patch component in {raw:?}"));
    assert!(
        parts.next().is_none(),
        "expected major.minor.patch version, got {raw:?}"
    );

    ParsedVersion {
        major,
        minor,
        patch,
        build: 0,
        is_prerelease,
    }
}

fn build_version_info(version_str: &str, v: ParsedVersion) -> Vec<u8> {
    let mut buf = Vec::with_capacity(1024);
    let file_version_str = format!("{}.{}.{}.{}", v.major, v.minor, v.patch, v.build);

    // VS_VERSIONINFO (Value = VS_FIXEDFILEINFO, 52 bytes)
    let root = begin_version_node(&mut buf, 52, 0, "VS_VERSION_INFO");
    let file_ver_ms = ((v.major as u32) << 16) | (v.minor as u32);
    let file_ver_ls = ((v.patch as u32) << 16) | (v.build as u32);
    let file_flags = if v.is_prerelease { 0x0000_0002u32 } else { 0 };
    buf.extend_from_slice(&0xFEEF_04BDu32.to_le_bytes()); // dwSignature
    buf.extend_from_slice(&0x0001_0000u32.to_le_bytes()); // dwStrucVersion
    buf.extend_from_slice(&file_ver_ms.to_le_bytes()); // dwFileVersionMS
    buf.extend_from_slice(&file_ver_ls.to_le_bytes()); // dwFileVersionLS
    buf.extend_from_slice(&file_ver_ms.to_le_bytes()); // dwProductVersionMS
    buf.extend_from_slice(&file_ver_ls.to_le_bytes()); // dwProductVersionLS
    buf.extend_from_slice(&0x0000_003Fu32.to_le_bytes()); // dwFileFlagsMask (VS_FFI_FILEFLAGSMASK)
    buf.extend_from_slice(&file_flags.to_le_bytes()); // dwFileFlags (VS_FF_PRERELEASE = 0x02)
    buf.extend_from_slice(&0x0004_0004u32.to_le_bytes()); // dwFileOS (VOS_NT_WINDOWS32)
    buf.extend_from_slice(&0x0000_0001u32.to_le_bytes()); // dwFileType (VFT_APP)
    buf.extend_from_slice(&0u32.to_le_bytes()); // dwFileSubtype
    buf.extend_from_slice(&0u32.to_le_bytes()); // dwFileDateMS
    buf.extend_from_slice(&0u32.to_le_bytes()); // dwFileDateLS
    pad4(&mut buf);

    // StringFileInfo -> StringTable ("040904B0")
    let sfi = begin_version_node(&mut buf, 0, 1, "StringFileInfo");
    let st = begin_version_node(&mut buf, 0, 1, "040904B0");
    let entries = [
        ("CompanyName", "KiteMail"),
        ("FileDescription", "KiteMail"),
        ("FileVersion", file_version_str.as_str()),
        ("InternalName", "kitemail"),
        ("LegalCopyright", "AGPL-3.0-or-later"),
        ("OriginalFilename", "kitemail.exe"),
        ("ProductName", "KiteMail"),
        ("ProductVersion", version_str),
    ];
    for (key, value) in entries {
        pad4(&mut buf);
        let value_words = u16::try_from(value.encode_utf16().count() + 1)
            .expect("version string value exceeds u16::MAX UTF-16 code units");
        let entry = begin_version_node(&mut buf, value_words, 1, key);
        push_utf16_nul(&mut buf, value);
        finish_version_node(&mut buf, entry);
    }
    finish_version_node(&mut buf, st);
    finish_version_node(&mut buf, sfi);

    // VarFileInfo -> Var ("Translation" = [0x0409, 0x04B0])
    pad4(&mut buf);
    let vfi = begin_version_node(&mut buf, 0, 1, "VarFileInfo");
    let var = begin_version_node(&mut buf, 4, 0, "Translation");
    buf.extend_from_slice(&0x0409u16.to_le_bytes());
    buf.extend_from_slice(&0x04B0u16.to_le_bytes());
    finish_version_node(&mut buf, var);
    finish_version_node(&mut buf, vfi);

    finish_version_node(&mut buf, root);
    buf
}

fn begin_version_node(buf: &mut Vec<u8>, value_len: u16, node_type: u16, key: &str) -> usize {
    let start = buf.len();
    buf.extend_from_slice(&0u16.to_le_bytes()); // wLength (backpatched in finish_version_node)
    buf.extend_from_slice(&value_len.to_le_bytes()); // wValueLength
    buf.extend_from_slice(&node_type.to_le_bytes()); // wType
    push_utf16_nul(buf, key);
    pad4(buf);
    start
}

fn finish_version_node(buf: &mut [u8], start: usize) {
    let len = u16::try_from(buf.len() - start).expect("VS_VERSIONINFO node exceeds u16::MAX bytes");
    buf[start..start + 2].copy_from_slice(&len.to_le_bytes());
}

fn push_utf16_nul(buf: &mut Vec<u8>, s: &str) {
    for unit in s.encode_utf16() {
        buf.extend_from_slice(&unit.to_le_bytes());
    }
    buf.extend_from_slice(&0u16.to_le_bytes());
}

fn pad4(buf: &mut Vec<u8>) {
    while !buf.len().is_multiple_of(4) {
        buf.push(0);
    }
}

fn self_check() {
    assert_eq!(
        parse_version("0.3.4"),
        ParsedVersion {
            major: 0,
            minor: 3,
            patch: 4,
            build: 0,
            is_prerelease: false,
        }
    );
    assert_eq!(
        parse_version("0.3.4-beta.1"),
        ParsedVersion {
            major: 0,
            minor: 3,
            patch: 4,
            build: 0,
            is_prerelease: true,
        }
    );

    let stable = parse_version("0.3.4");
    let ver_bytes = build_version_info("0.3.4", stable);
    let root_len = u16::from_le_bytes([ver_bytes[0], ver_bytes[1]]) as usize;
    assert_eq!(root_len, ver_bytes.len());
    assert_eq!(u16::from_le_bytes([ver_bytes[2], ver_bytes[3]]), 52);
    assert_eq!(u16::from_le_bytes([ver_bytes[4], ver_bytes[5]]), 0);
    assert_eq!(
        u32::from_le_bytes([ver_bytes[40], ver_bytes[41], ver_bytes[42], ver_bytes[43]]),
        0xFEEF_04BD
    );
    assert_eq!(
        u32::from_le_bytes([ver_bytes[68], ver_bytes[69], ver_bytes[70], ver_bytes[71]]),
        0
    );

    let pre = parse_version("0.3.4-beta.1");
    let pre_bytes = build_version_info("0.3.4-beta.1", pre);
    assert_eq!(
        u16::from_le_bytes([pre_bytes[0], pre_bytes[1]]) as usize,
        pre_bytes.len()
    );
    assert_eq!(
        u32::from_le_bytes([pre_bytes[68], pre_bytes[69], pre_bytes[70], pre_bytes[71]]),
        0x0000_0002
    );
    assert!(ver_bytes.len().is_multiple_of(4));
    assert!(pre_bytes.len().is_multiple_of(4));
}

fn write_res_entry(buf: &mut Vec<u8>, res_type: u16, res_id: u16, lang_id: u16, data: &[u8]) {
    const HEADER_SIZE: u32 = 32;
    buf.extend_from_slice(&(data.len() as u32).to_le_bytes()); // DataSize
    buf.extend_from_slice(&HEADER_SIZE.to_le_bytes()); // HeaderSize
    buf.extend_from_slice(&0xFFFFu16.to_le_bytes()); // Type ordinal marker
    buf.extend_from_slice(&res_type.to_le_bytes()); // Type ID
    buf.extend_from_slice(&0xFFFFu16.to_le_bytes()); // Name ordinal marker
    buf.extend_from_slice(&res_id.to_le_bytes()); // Name ID
    buf.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    buf.extend_from_slice(&0x1030u16.to_le_bytes()); // MemoryFlags (MOVEABLE | PURE | DISCARDABLE)
    buf.extend_from_slice(&lang_id.to_le_bytes()); // LanguageId
    buf.extend_from_slice(&0u32.to_le_bytes()); // Version
    buf.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    buf.extend_from_slice(data);
    pad4(buf);
}
