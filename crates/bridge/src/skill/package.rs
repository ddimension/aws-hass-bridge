//! The skill package (`skill-package/skill.json` + icons) as a zip, built in memory.
//!
//! The zip writer stores entries without compression: the package is a few kB of JSON plus two PNGs
//! that are already compressed, so no deflate implementation is needed.

use serde_json::Value;

const ICON_108: &[u8] = include_bytes!("../../assets/skill/icon-108.png");
const ICON_512: &[u8] = include_bytes!("../../assets/skill/icon-512.png");

pub const SMALL_ICON_URI: &str = "file://assets/images/icon-108.png";
pub const LARGE_ICON_URI: &str = "file://assets/images/icon-512.png";

/// CRC-32 (IEEE, as used by zip).
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= u32::from(b);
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

/// DOS date 1980-01-01, time 00:00 (a fixed stamp keeps the package reproducible).
const DOS_TIME: u16 = 0;
const DOS_DATE: u16 = 0x0021;

/// Zip archive with stored (uncompressed) entries. A name ending in `/` is a directory entry.
pub fn zip_stored(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data) in entries {
        let offset = out.len() as u32;
        let crc = crc32(data);
        let size = data.len() as u32;
        let nlen = name.len() as u16;
        // local file header
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        out.extend_from_slice(&0u16.to_le_bytes()); // flags
        out.extend_from_slice(&0u16.to_le_bytes()); // method: stored
        out.extend_from_slice(&DOS_TIME.to_le_bytes());
        out.extend_from_slice(&DOS_DATE.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&nlen.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(data);
        // central directory header
        central.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        central.extend_from_slice(&20u16.to_le_bytes()); // version made by
        central.extend_from_slice(&20u16.to_le_bytes()); // version needed
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes());
        central.extend_from_slice(&DOS_TIME.to_le_bytes());
        central.extend_from_slice(&DOS_DATE.to_le_bytes());
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&nlen.to_le_bytes());
        central.extend_from_slice(&0u16.to_le_bytes()); // extra
        central.extend_from_slice(&0u16.to_le_bytes()); // comment
        central.extend_from_slice(&0u16.to_le_bytes()); // disk
        central.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        let ext: u32 = if name.ends_with('/') { 0x10 } else { 0 };
        central.extend_from_slice(&ext.to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
    }
    let cd_offset = out.len() as u32;
    let cd_size = central.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // disk
    out.extend_from_slice(&0u16.to_le_bytes()); // cd disk
    let n = entries.len() as u16;
    out.extend_from_slice(&n.to_le_bytes());
    out.extend_from_slice(&n.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // comment
    out
}

/// The package for the import: `skill.json` is the full `{"manifest": ...}` document whose icon
/// URIs point at `file://assets/images/...` (a plain manifest PUT only accepts public https icons).
pub fn skill_package(skill_json: &Value) -> Vec<u8> {
    let json = serde_json::to_vec_pretty(skill_json).expect("JSON value serializes");
    zip_stored(&[
        ("skill-package/", &[]),
        ("skill-package/assets/", &[]),
        ("skill-package/assets/images/", &[]),
        ("skill-package/skill.json", &json),
        ("skill-package/assets/images/icon-108.png", ICON_108),
        ("skill-package/assets/images/icon-512.png", ICON_512),
    ])
}
