//! Minimal read-only OLE2 / Compound File Binary (CFB) inspector.
//!
//! Distinguishes genuine MS-OFFCRYPTO encrypted OOXML containers (containing both
//! `EncryptionInfo` and `EncryptedPackage` directory streams) from plain legacy
//! CFB documents (`.doc`, `.xls`, `.ppt`, or truncated CFB stubs).

/// Standard 8-byte OLE2 / CFB signature (`D0 CF 11 E0 A1 B1 1A E1`).
pub const CFB_MAGIC: [u8; 8] = [0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];

/// Classification of an OLE2/CFB header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CfbKind {
    /// Not an OLE2/CFB compound file.
    NotCfb,
    /// Genuine encrypted OOXML container (`EncryptionInfo` + `EncryptedPackage` streams present).
    EncryptedOoxml,
    /// Legacy or non-encrypted CFB container (e.g. `.doc`, `.xls`, `.ppt`, or raw CFB stub).
    LegacyOrPlainCfb,
}

/// Inspect raw bytes for the OLE2/CFB header and directory stream names.
#[must_use]
pub fn classify_cfb(bytes: &[u8]) -> CfbKind {
    if !bytes.starts_with(&CFB_MAGIC) {
        return CfbKind::NotCfb;
    }
    if bytes.len() < 512 {
        return CfbKind::LegacyOrPlainCfb;
    }

    // Parse CFB header fields (MS-CFB §2.2):
    // - SectorShift at offset 0x1E (u16 LE): 9 -> 512B (v3), 12 -> 4096B (v4).
    // - FirstDirectorySectorLocation at offset 0x30 (u32 LE).
    let sector_shift = u16::from_le_bytes([bytes[0x1E], bytes[0x1F]]);
    let sector_size: usize = match sector_shift {
        9 => 512,
        12 => 4096,
        _ => return CfbKind::LegacyOrPlainCfb,
    };
    let first_dir_sector = u32::from_le_bytes([bytes[0x30], bytes[0x31], bytes[0x32], bytes[0x33]]);

    // Build bounded FAT chain lookup from DIFAT[0..109] at header offset 0x4C.
    let fat_sectors = read_initial_fat_sectors(bytes, sector_size);

    let mut has_encryption_info = false;
    let mut has_encrypted_package = false;

    // Walk up to 64 directory sectors (bounded against cycles/corruption).
    let mut cur_sector = first_dir_sector;
    for _ in 0..64 {
        if cur_sector >= 0xFFFF_FFFC {
            break;
        }
        let Some(offset) = sector_offset(cur_sector, sector_size) else {
            break;
        };
        let Some(end) = offset.checked_add(sector_size) else {
            break;
        };
        if end > bytes.len() {
            break;
        }
        let sector = &bytes[offset..end];
        for entry in sector.as_chunks::<128>().0 {
            let obj_type = entry[0x42];
            // 2 = Stream object (MS-CFB §2.6.1).
            if obj_type != 2 {
                continue;
            }
            let name_len = usize::from(u16::from_le_bytes([entry[0x40], entry[0x41]]));
            if !(2..=64).contains(&name_len) || !name_len.is_multiple_of(2) {
                continue;
            }
            let name = decode_utf16le_name(&entry[..name_len - 2]);
            if name == "EncryptionInfo" {
                has_encryption_info = true;
            } else if name == "EncryptedPackage" {
                has_encrypted_package = true;
            }
            if has_encryption_info && has_encrypted_package {
                return CfbKind::EncryptedOoxml;
            }
        }
        match next_fat_sector(bytes, &fat_sectors, sector_size, cur_sector) {
            Some(next) if next != cur_sector => cur_sector = next,
            _ => break,
        }
    }

    if has_encryption_info && has_encrypted_package {
        CfbKind::EncryptedOoxml
    } else {
        CfbKind::LegacyOrPlainCfb
    }
}

fn sector_offset(sector: u32, sector_size: usize) -> Option<usize> {
    (usize::try_from(sector).ok()?)
        .checked_add(1)?
        .checked_mul(sector_size)
}

fn read_initial_fat_sectors(bytes: &[u8], _sector_size: usize) -> Vec<u32> {
    let mut out = Vec::new();
    let difat_start = 0x4C;
    for i in 0..109 {
        let pos = difat_start + i * 4;
        if pos + 4 > bytes.len() {
            break;
        }
        let sec = u32::from_le_bytes([
            bytes[pos],
            bytes[pos + 1],
            bytes[pos + 2],
            bytes[pos + 3],
        ]);
        if sec >= 0xFFFF_FFFC {
            break;
        }
        out.push(sec);
    }
    out
}

fn next_fat_sector(
    bytes: &[u8],
    fat_sectors: &[u32],
    sector_size: usize,
    sector: u32,
) -> Option<u32> {
    let entries_per_sector = sector_size / 4;
    let idx = usize::try_from(sector).ok()?;
    let fat_idx = idx / entries_per_sector;
    let entry_idx = idx % entries_per_sector;
    let fat_sec = *fat_sectors.get(fat_idx)?;
    let off = sector_offset(fat_sec, sector_size)?.checked_add(entry_idx * 4)?;
    let end = off.checked_add(4)?;
    if end > bytes.len() {
        return None;
    }
    Some(u32::from_le_bytes([
        bytes[off],
        bytes[off + 1],
        bytes[off + 2],
        bytes[off + 3],
    ]))
}

fn decode_utf16le_name(raw: &[u8]) -> String {
    let units = raw
        .as_chunks::<2>().0.iter()
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]));
    char::decode_utf16(units)
        .map(|r| r.unwrap_or('\u{FFFD}'))
        .collect()
}
