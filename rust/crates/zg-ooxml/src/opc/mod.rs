//! Bounded, reusable OPC (Open Packaging Conventions) ZIP reader shared across DOCX / PPTX / XLSX.
//!
//! Enforces:
//! - Raw file byte cap (`max_raw_file_bytes`, default 64 MiB).
//! - Pre-check of OLE2/CFB signatures distinguishing real encrypted OOXML (`EncryptionInfo` + `EncryptedPackage`)
//!   from legacy CFB containers.
//! - Pre-scan of the ZIP EOCD / ZIP64 EOCD central-directory size (`≤ 8 MiB`) and entry count (`≤ 4,096`)
//!   **before** `zip::ZipArchive::new` allocates any entry table.
//! - Strict ZIP entry path hygiene (rejects `..`, leading `/`, `\`, Windows drive prefixes, duplicate
//!   case-insensitive normalized paths, and overlapping local data ranges).
//! - Per-XML part decompression limit (`≤ 32 MiB`), transcoded UTF-8 limit (`≤ 64 MiB`), cumulative
//!   actual decompressed byte budget (`≤ 256 MiB`), compression-ratio diagnostics (`>8 MiB & >100x`),
//!   and on-demand lazy media reading.

pub mod cfb;
pub mod content_types;
pub mod rels;

use std::collections::HashMap;
use std::io::{Cursor, Read};

use zip::ZipArchive;

use crate::encoding::{DecodedXml, decode_xml_bytes};
use crate::error::{OoxmlError, Result};
use crate::limits::OoxmlLimits;
use crate::opc::cfb::{CfbKind, classify_cfb};
use crate::opc::content_types::{ContentTypes, parse_content_types};
use crate::opc::rels::{PartRelationships, RelKind, parse_relationships, rels_path_for_part};
use crate::xml::{
    McAction, OoxmlNs, XmlBudget, XmlContext, attr_val, new_ns_reader, next_resolved_event,
    parse_on_off_str, read_attrs,
};

/// Bounded read-only OPC container over an in-memory OOXML package.
pub struct OpcPackage<'a> {
    archive: ZipArchive<Cursor<&'a [u8]>>,
    /// Case-insensitive normalized part path (no leading `/`) -> ZIP entry index.
    entries: HashMap<String, usize>,
    limits: OoxmlLimits,
    total_decompressed: u64,
    rel_count: usize,
    diagnostics: Vec<String>,
    content_types: ContentTypes,
    root_rels: PartRelationships,
}

impl<'a> OpcPackage<'a> {
    /// Open and validate an OPC package from raw bytes under `limits`.
    #[allow(clippy::too_many_lines)]
    pub fn from_bytes(
        bytes: &'a [u8],
        limits: OoxmlLimits,
        xml_budget: &mut XmlBudget,
    ) -> Result<Self> {
        if (bytes.len() as u64) > limits.max_raw_file_bytes {
            return Err(OoxmlError::BudgetExceeded {
                kind: "raw_file_bytes",
                limit: limits.max_raw_file_bytes,
                observed: bytes.len() as u64,
            });
        }

        // 1. Distinguish genuine encrypted OOXML vs legacy CFB before attempting ZIP open.
        match classify_cfb(bytes) {
            CfbKind::EncryptedOoxml => return Err(OoxmlError::EncryptedOoxml),
            CfbKind::LegacyOrPlainCfb => return Err(OoxmlError::LegacyCfb),
            CfbKind::NotCfb => {}
        }

        // 2. Pre-check ZIP EOCD / ZIP64 EOCD entry count and central directory byte size BEFORE ZipArchive::new().
        precheck_zip_central_directory(bytes, &limits)?;

        // 3. Open ZIP archive and validate all entry names, uniqueness, and non-overlapping byte spans.
        let mut archive = ZipArchive::new(Cursor::new(bytes))
            .map_err(|err| OoxmlError::InvalidZip(err.to_string()))?;

        if archive.len() > limits.max_zip_entries {
            return Err(OoxmlError::BudgetExceeded {
                kind: "zip_entries",
                limit: limits.max_zip_entries as u64,
                observed: archive.len() as u64,
            });
        }

        let mut entries = HashMap::with_capacity(archive.len());
        let mut data_ranges: Vec<(u64, u64)> = Vec::with_capacity(archive.len());

        for i in 0..archive.len() {
            let entry = archive
                .by_index_raw(i)
                .map_err(|err| OoxmlError::InvalidZip(err.to_string()))?;
            let raw_name = entry
                .name()
                .map_err(|err| OoxmlError::InvalidZip(err.to_string()))?;
            let normalized = validate_zip_entry_name(&raw_name)?;
            if entries.insert(normalized, i).is_some() {
                return Err(OoxmlError::InvalidZip(format!(
                    "duplicate normalized ZIP entry name '{raw_name}'"
                )));
            }
            // Verify local file header consistency against central directory (D23).
            verify_local_file_header_consistency(
                bytes,
                entry.header_start(),
                entry.central_header_start(),
                &raw_name,
                entry.crc32(),
                entry.compressed_size(),
                entry.size(),
            )?;
            if !entry.is_dir() {
                let len = entry.compressed_size();
                if len > 0 {
                    let start = entry.data_start().ok_or_else(|| {
                        OoxmlError::InvalidZip(format!(
                            "missing local header data start for entry '{raw_name}'"
                        ))
                    })?;
                    let end = start.checked_add(len).ok_or_else(|| {
                        OoxmlError::InvalidZip(format!("integer overflow in entry '{raw_name}'"))
                    })?;
                    if end > bytes.len() as u64 {
                        return Err(OoxmlError::InvalidZip(format!(
                            "entry '{raw_name}' extends beyond archive EOF"
                        )));
                    }
                    data_ranges.push((start, end));
                }
            }
        }

        // Reject overlapping compressed entry ranges (classic ZIP-bomb / parser-differential vector).
        data_ranges.sort_unstable_by_key(|&(start, _)| start);
        for pair in data_ranges.windows(2) {
            if pair[1].0 < pair[0].1 {
                return Err(OoxmlError::InvalidZip(
                    "overlapping ZIP entry data ranges detected".to_owned(),
                ));
            }
        }

        let mut pkg = Self {
            archive,
            entries,
            limits,
            total_decompressed: 0,
            rel_count: 0,
            diagnostics: Vec::new(),
            content_types: ContentTypes::default(),
            root_rels: PartRelationships::empty(""),
        };

        // 4. Parse mandatory `[Content_Types].xml` and `_rels/.rels`.
        let ct_xml = pkg
            .read_xml_part("[Content_Types].xml")?
            .ok_or_else(|| OoxmlError::MissingPart("[Content_Types].xml".to_owned()))?;
        pkg.content_types = parse_content_types(&ct_xml.text, xml_budget)?;

        let root_rels_xml = pkg
            .read_xml_part("_rels/.rels")?
            .ok_or_else(|| OoxmlError::MissingPart("_rels/.rels".to_owned()))?;
        let mut rel_count = pkg.rel_count;
        let max_rels = pkg.limits.max_relationships;
        let mut rel_diags = Vec::new();
        pkg.root_rels = parse_relationships(
            "",
            "_rels/.rels",
            &root_rels_xml.text,
            xml_budget,
            &mut rel_count,
            max_rels,
            &mut rel_diags,
        )?;
        pkg.rel_count = rel_count;
        pkg.diagnostics.extend(rel_diags);

        Ok(pkg)
    }

    /// Access parsed `[Content_Types].xml`.
    #[must_use]
    pub const fn content_types(&self) -> &ContentTypes {
        &self.content_types
    }

    /// Access parsed root `_rels/.rels`.
    #[must_use]
    pub const fn root_relationships(&self) -> &PartRelationships {
        &self.root_rels
    }

    /// Access accumulated container/encoding/ratio diagnostics.
    #[must_use]
    pub fn diagnostics(&self) -> &[String] {
        &self.diagnostics
    }

    /// Total actual decompressed bytes consumed so far across XML and media reads.
    #[must_use]
    pub const fn total_decompressed_bytes(&self) -> u64 {
        self.total_decompressed
    }

    /// Returns `true` if the package contains `part_path` (case-insensitive).
    #[must_use]
    pub fn has_part(&self, part_path: &str) -> bool {
        let key = part_path.trim_start_matches('/').to_ascii_lowercase();
        self.entries.contains_key(&key)
    }

    /// Read and transcode an XML part into a bounded UTF-8 [`DecodedXml`].
    /// Returns `Ok(None)` if the part does not exist.
    pub fn read_xml_part(&mut self, part_path: &str) -> Result<Option<DecodedXml>> {
        let max_part = self.limits.max_single_xml_bytes;
        let Some(raw) = self.read_part_bytes_bounded(part_path, max_part)? else {
            return Ok(None);
        };
        let decoded = decode_xml_bytes(&raw, part_path, self.limits.max_transcoded_utf8_bytes)?;
        if let Some(ref diag) = decoded.diagnostic {
            self.diagnostics.push(diag.clone());
        }
        Ok(Some(decoded))
    }

    /// Read and parse the `.rels` file owned by `owner_part`. Returns empty table if absent.
    pub fn read_part_relationships(
        &mut self,
        owner_part: &str,
        xml_budget: &mut XmlBudget,
    ) -> Result<PartRelationships> {
        let rels_part = rels_path_for_part(owner_part);
        let Some(decoded) = self.read_xml_part(&rels_part)? else {
            return Ok(PartRelationships::empty(owner_part));
        };
        let mut rel_count = self.rel_count;
        let max_rels = self.limits.max_relationships;
        let mut rel_diags = Vec::new();
        let rels = parse_relationships(
            owner_part,
            &rels_part,
            &decoded.text,
            xml_budget,
            &mut rel_count,
            max_rels,
            &mut rel_diags,
        )?;
        self.rel_count = rel_count;
        self.diagnostics.extend(rel_diags);
        Ok(rels)
    }

    /// On-demand bounded read of a binary/media part (e.g. `word/media/image1.png`).
    /// Never called eagerly during text extraction unless media bytes are actually needed.
    pub fn read_media_part(
        &mut self,
        part_path: &str,
        max_media_bytes: u64,
    ) -> Result<Option<Vec<u8>>> {
        self.read_part_bytes_bounded(part_path, max_media_bytes)
    }

    /// Inspect declared uncompressed size of a part without inflating it.
    pub fn part_declared_size(&mut self, part_path: &str) -> Result<Option<u64>> {
        let key = part_path.trim_start_matches('/').to_ascii_lowercase();
        let Some(&idx) = self.entries.get(&key) else {
            return Ok(None);
        };
        let entry = self
            .archive
            .by_index_raw(idx)
            .map_err(|err| OoxmlError::InvalidZip(err.to_string()))?;
        Ok(Some(entry.size()))
    }

    fn read_part_bytes_bounded(
        &mut self,
        part_path: &str,
        max_part_bytes: u64,
    ) -> Result<Option<Vec<u8>>> {
        let key = part_path.trim_start_matches('/').to_ascii_lowercase();
        let Some(&idx) = self.entries.get(&key) else {
            return Ok(None);
        };

        let mut entry = self
            .archive
            .by_index(idx)
            .map_err(|err| OoxmlError::InvalidZip(err.to_string()))?;

        let declared_size = entry.size();
        let compressed_size = entry.compressed_size();

        if declared_size > max_part_bytes {
            return Err(OoxmlError::BudgetExceeded {
                kind: "single_part_decompressed_bytes",
                limit: max_part_bytes,
                observed: declared_size,
            });
        }

        let remaining_total = self
            .limits
            .max_total_decompressed_bytes
            .saturating_sub(self.total_decompressed);
        let hard_cap = max_part_bytes.min(remaining_total);

        let initial_cap = usize::try_from(declared_size.min(hard_cap).min(4 * 1024 * 1024))
            .unwrap_or(4 * 1024 * 1024);
        let mut buf = Vec::with_capacity(initial_cap);
        // Account actual decompressed output incrementally on EVERY chunk read—including failed
        // or budget-exceeding reads—so repeated media read failures cannot evade cumulative
        // decompression work limits (D23).
        let mut chunk = [0u8; 16 * 1024];
        loop {
            let n = match entry.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => n,
                Err(err) => {
                    return Err(OoxmlError::InvalidZip(format!(
                        "failed reading '{part_path}': {err}"
                    )));
                }
            };
            let n_u64 = n as u64;
            self.total_decompressed = self.total_decompressed.saturating_add(n_u64);
            let next_part_len = (buf.len() as u64).saturating_add(n_u64);
            if next_part_len > max_part_bytes {
                return Err(OoxmlError::BudgetExceeded {
                    kind: "single_part_decompressed_bytes",
                    limit: max_part_bytes,
                    observed: next_part_len,
                });
            }
            if self.total_decompressed > self.limits.max_total_decompressed_bytes {
                return Err(OoxmlError::BudgetExceeded {
                    kind: "total_decompressed_bytes",
                    limit: self.limits.max_total_decompressed_bytes,
                    observed: self.total_decompressed,
                });
            }
            buf.extend_from_slice(&chunk[..n]);
        }

        let actual = buf.len() as u64;

        // Evaluate part-level compression ratio diagnostics / optional strict rejection.
        let denom = compressed_size.max(1);
        let ratio = actual / denom;
        if actual >= self.limits.ratio_strict_min_bytes
            && ratio >= self.limits.ratio_strict_threshold
        {
            if self.limits.reject_extreme_ratio {
                return Err(OoxmlError::BudgetExceeded {
                    kind: "compression_ratio",
                    limit: self.limits.ratio_strict_threshold,
                    observed: ratio,
                });
            }
            self.diagnostics.push(format!(
                "extreme compression ratio ({ratio}x, {actual}B / {compressed_size}B) in '{part_path}'"
            ));
        } else if actual >= self.limits.ratio_diagnostic_min_bytes
            && ratio >= self.limits.ratio_diagnostic_threshold
        {
            self.diagnostics.push(format!(
                "high compression ratio ({ratio}x, {actual}B / {compressed_size}B) in '{part_path}'"
            ));
        }

        Ok(Some(buf))
    }
}

/// Validate local file header (LFH) consistency against the central directory (CD) entry (D23).
///
/// Validation boundary between `zg-ooxml` and `zip 9.9.0`:
/// - `zg-ooxml` verifies upfront BEFORE decompression:
///   1. Central directory entry count & directory byte size (`precheck_zip_central_directory`)
///   2. Normalized entry path safety & case-insensitive uniqueness (`validate_zip_entry_name`)
///   3. Non-overlapping compressed data byte ranges across all entries
///   4. Exact LFH vs CD agreement on: signature (`0x04034B50` / `0x02014B50`), filename bytes,
///      general-purpose flags (bit 0 encrypted forbidden, bit 3 data-descriptor & bit 11 UTF-8
///      consistency), compression method, and (when bit 3 is clear) CRC-32, compressed size, and
///      uncompressed size (for non-ZIP64 sentinel fields).
/// - `zip 9.9.0` verifies during `ZipFile::read()`:
///   1. Supported compression method (Stored / Deflate only under minimal features)
///   2. Deflate bitstream integrity & actual decompressed payload CRC-32 match against CD CRC-32.
fn verify_local_file_header_consistency(
    bytes: &[u8],
    header_start: u64,
    central_header_start: u64,
    cd_name: &str,
    cd_crc32: u32,
    cd_compressed_size: u64,
    cd_uncompressed_size: u64,
) -> Result<()> {
    const LFH_SIG: [u8; 4] = [0x50, 0x4B, 0x03, 0x04];
    const CDH_SIG: [u8; 4] = [0x50, 0x4B, 0x01, 0x02];
    const FLAG_ENCRYPTED: u16 = 0x0001;
    const FLAG_DATA_DESCRIPTOR: u16 = 0x0008;
    const FLAG_UTF8: u16 = 0x0800;

    let off = usize::try_from(header_start).map_err(|_| {
        OoxmlError::InvalidZip(format!("local header offset overflow for '{cd_name}'"))
    })?;
    if off.saturating_add(30) > bytes.len() || bytes[off..off + 4] != LFH_SIG {
        return Err(OoxmlError::InvalidZip(format!(
            "invalid local file header signature for '{cd_name}'"
        )));
    }
    let cd_off = usize::try_from(central_header_start).map_err(|_| {
        OoxmlError::InvalidZip(format!("central header offset overflow for '{cd_name}'"))
    })?;
    if cd_off.saturating_add(46) > bytes.len() || bytes[cd_off..cd_off + 4] != CDH_SIG {
        return Err(OoxmlError::InvalidZip(format!(
            "invalid central directory header signature for '{cd_name}'"
        )));
    }

    let local_flags = u16::from_le_bytes([bytes[off + 6], bytes[off + 7]]);
    let cd_flags = u16::from_le_bytes([bytes[cd_off + 8], bytes[cd_off + 9]]);
    if (local_flags & FLAG_ENCRYPTED) != 0 || (cd_flags & FLAG_ENCRYPTED) != 0 {
        return Err(OoxmlError::EncryptedOoxml);
    }
    let checked_flag_mask = FLAG_DATA_DESCRIPTOR | FLAG_UTF8;
    if (local_flags & checked_flag_mask) != (cd_flags & checked_flag_mask) {
        return Err(OoxmlError::InvalidZip(format!(
            "local file header flags (0x{local_flags:04x}) disagree with central directory flags (0x{cd_flags:04x}) for '{cd_name}'"
        )));
    }

    let local_method = u16::from_le_bytes([bytes[off + 8], bytes[off + 9]]);
    let cd_method = u16::from_le_bytes([bytes[cd_off + 10], bytes[cd_off + 11]]);
    if local_method != cd_method {
        return Err(OoxmlError::InvalidZip(format!(
            "local file header compression method ({local_method}) disagrees with central directory ({cd_method}) for '{cd_name}'"
        )));
    }

    let local_crc32 = u32::from_le_bytes([
        bytes[off + 14],
        bytes[off + 15],
        bytes[off + 16],
        bytes[off + 17],
    ]);
    let local_comp = u32::from_le_bytes([
        bytes[off + 18],
        bytes[off + 19],
        bytes[off + 20],
        bytes[off + 21],
    ]);
    let local_uncomp = u32::from_le_bytes([
        bytes[off + 22],
        bytes[off + 23],
        bytes[off + 24],
        bytes[off + 25],
    ]);
    let fname_len = usize::from(u16::from_le_bytes([bytes[off + 26], bytes[off + 27]]));
    let name_end = off.saturating_add(30).saturating_add(fname_len);
    if name_end > bytes.len() {
        return Err(OoxmlError::InvalidZip(format!(
            "local file header filename extends past archive EOF for '{cd_name}'"
        )));
    }
    let local_name = &bytes[off + 30..name_end];
    if local_name != cd_name.as_bytes() {
        return Err(OoxmlError::InvalidZip(format!(
            "local file header filename disagrees with central directory for '{cd_name}'"
        )));
    }
    // When data descriptor bit 3 is clear, require exact CRC-32 and (for non-ZIP64 sentinels)
    // compressed/uncompressed size agreement between LFH and CD.
    if (local_flags & FLAG_DATA_DESCRIPTOR) == 0 {
        if local_crc32 != cd_crc32 {
            return Err(OoxmlError::InvalidZip(format!(
                "local header CRC-32 (0x{local_crc32:08x}) disagrees with central directory (0x{cd_crc32:08x}) for '{cd_name}'"
            )));
        }
        if local_comp != u32::MAX && u64::from(local_comp) != cd_compressed_size {
            return Err(OoxmlError::InvalidZip(format!(
                "local header compressed size ({local_comp}) disagrees with central directory ({cd_compressed_size}) for '{cd_name}'"
            )));
        }
        if local_uncomp != u32::MAX && u64::from(local_uncomp) != cd_uncompressed_size {
            return Err(OoxmlError::InvalidZip(format!(
                "local header uncompressed size ({local_uncomp}) disagrees with central directory ({cd_uncompressed_size}) for '{cd_name}'"
            )));
        }
    }
    Ok(())
}

/// Pre-check ZIP EOCD / ZIP64 EOCD central directory size and entry count **before**
/// `zip::ZipArchive::new` allocates any metadata index.
fn precheck_zip_central_directory(bytes: &[u8], limits: &OoxmlLimits) -> Result<()> {
    const EOCD_SIG: [u8; 4] = [0x50, 0x4B, 0x05, 0x06];
    const ZIP64_LOCATOR_SIG: [u8; 4] = [0x50, 0x4B, 0x06, 0x07];
    const ZIP64_EOCD_SIG: [u8; 4] = [0x50, 0x4B, 0x06, 0x06];

    if bytes.len() < 22 {
        return Err(OoxmlError::InvalidZip(
            "file shorter than ZIP EOCD".to_owned(),
        ));
    }
    let search_start = bytes.len().saturating_sub(22 + 65_535);
    let mut eocd_pos = None;
    for pos in (search_start..=bytes.len() - 22).rev() {
        if bytes[pos..pos + 4] == EOCD_SIG {
            let comment_len = usize::from(u16::from_le_bytes([bytes[pos + 20], bytes[pos + 21]]));
            if pos + 22 + comment_len == bytes.len() {
                eocd_pos = Some(pos);
                break;
            }
        }
    }
    let Some(pos) = eocd_pos else {
        return Err(OoxmlError::InvalidZip(
            "ZIP EOCD record not found".to_owned(),
        ));
    };

    let entries16 = u16::from_le_bytes([bytes[pos + 10], bytes[pos + 11]]);
    let cd_size32 = u32::from_le_bytes([
        bytes[pos + 12],
        bytes[pos + 13],
        bytes[pos + 14],
        bytes[pos + 15],
    ]);

    let (entries, cd_size): (u64, u64) = if (entries16 == u16::MAX || cd_size32 == u32::MAX)
        && pos >= 20
        && bytes[pos - 20..pos - 16] == ZIP64_LOCATOR_SIG
    {
        let loc = pos - 20;
        let z64_off = usize::try_from(u64::from_le_bytes([
            bytes[loc + 8],
            bytes[loc + 9],
            bytes[loc + 10],
            bytes[loc + 11],
            bytes[loc + 12],
            bytes[loc + 13],
            bytes[loc + 14],
            bytes[loc + 15],
        ]))
        .map_err(|_| OoxmlError::InvalidZip("ZIP64 EOCD offset overflow".to_owned()))?;
        if z64_off + 56 > bytes.len() || bytes[z64_off..z64_off + 4] != ZIP64_EOCD_SIG {
            return Err(OoxmlError::InvalidZip(
                "invalid ZIP64 EOCD record".to_owned(),
            ));
        }
        let e = u64::from_le_bytes([
            bytes[z64_off + 32],
            bytes[z64_off + 33],
            bytes[z64_off + 34],
            bytes[z64_off + 35],
            bytes[z64_off + 36],
            bytes[z64_off + 37],
            bytes[z64_off + 38],
            bytes[z64_off + 39],
        ]);
        let s = u64::from_le_bytes([
            bytes[z64_off + 40],
            bytes[z64_off + 41],
            bytes[z64_off + 42],
            bytes[z64_off + 43],
            bytes[z64_off + 44],
            bytes[z64_off + 45],
            bytes[z64_off + 46],
            bytes[z64_off + 47],
        ]);
        (e, s)
    } else {
        (u64::from(entries16), u64::from(cd_size32))
    };

    if cd_size > limits.max_central_directory_bytes {
        return Err(OoxmlError::BudgetExceeded {
            kind: "zip_central_directory_bytes",
            limit: limits.max_central_directory_bytes,
            observed: cd_size,
        });
    }
    if entries > limits.max_zip_entries as u64 {
        return Err(OoxmlError::BudgetExceeded {
            kind: "zip_entries",
            limit: limits.max_zip_entries as u64,
            observed: entries,
        });
    }
    Ok(())
}

/// Validate one ZIP entry name against path traversal, absolute paths, and Windows separators.
/// Returns the lowercase normalized key for duplicate-entry detection.
fn validate_zip_entry_name(name: &str) -> Result<String> {
    if name.is_empty()
        || name.starts_with('/')
        || name.contains('\\')
        || name.contains('\0')
        || (name.len() >= 2
            && name.as_bytes()[0].is_ascii_alphabetic()
            && name.as_bytes()[1] == b':')
    {
        return Err(OoxmlError::UnsafePath {
            context: "zip_entry_name",
            path: name.to_owned(),
        });
    }
    let trimmed = name.trim_end_matches('/');
    for seg in trimmed.split('/') {
        if seg == ".." || seg == "." || seg.is_empty() {
            return Err(OoxmlError::UnsafePath {
                context: "zip_entry_name",
                path: name.to_owned(),
            });
        }
    }
    Ok(trimmed.to_ascii_lowercase())
}

/// Result of bounded `.docx` media preflight inspection for remote authorization planning (S02).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocxMediaPreflight {
    /// Confirmed presence of a referenced non-hidden image drawing or OMML math element
    /// in the document's main or note XML parts.
    Present,
    /// Package was inspected cleanly within preflight budgets and contains no media/math projections
    /// (or is not a valid Phase-1 `.docx` document that can emit media).
    Absent,
    /// Document exceeded preflight file, cumulative decompression, or XML event budgets;
    /// callers should defer final `document_media` enforcement to the runtime hard gate.
    Uncertain,
}

/// Default bounded resource limits for workspace authorization media preflight (S02).
///
/// Enforces a strict package-wide cumulative decompressed XML budget (`8 MiB`), per-part XML cap
/// (`4 MiB`), raw file cap (`16 MiB`), and XML event cap (`200,000`) so preflight stays fast on
/// large workspaces while delegating oversized files to [`DocxMediaPreflight::Uncertain`].
#[must_use]
pub fn preflight_ooxml_limits() -> OoxmlLimits {
    OoxmlLimits {
        max_raw_file_bytes: 16 * 1024 * 1024,
        max_single_xml_bytes: 4 * 1024 * 1024,
        max_transcoded_utf8_bytes: 8 * 1024 * 1024,
        max_total_decompressed_bytes: 8 * 1024 * 1024,
        max_xml_events: 200_000,
        ..OoxmlLimits::default()
    }
}

/// Bounded, OPC- and XML-aware `.docx` media preflight check (S02).
///
/// Reuses [`OpcPackage`] part discovery (`_rels/.rels` -> `officeDocument`, including non-default
/// and Strict OOXML main part paths), `[Content_Types].xml` validation, encoding transcoding
/// (UTF-8 / UTF-16LE / UTF-16BE), `quick-xml` [`NsReader`] namespace resolution, and ISO/IEC 29500-3
/// Markup Compatibility:
/// - Plain prose containing `"GeoMath"` returns [`DocxMediaPreflight::Absent`].
/// - Unreferenced `word/media/unused.png` without an active `<a:blip r:embed="..."/>` returns
///   [`DocxMediaPreflight::Absent`].
/// - UTF-16 encoded OMML (`<m:oMath>` / `<m:oMathPara>`) and non-default main part paths return
///   [`DocxMediaPreflight::Present`].
/// - Oversized packages or XML parts exceeding cumulative preflight budgets return
///   [`DocxMediaPreflight::Uncertain`] so runtime authorization handles them safely.
#[must_use]
pub fn preflight_docx_media(path: &std::path::Path) -> DocxMediaPreflight {
    preflight_docx_media_with_limits(path, preflight_ooxml_limits())
}

/// Variant of [`preflight_docx_media`] accepting custom [`OoxmlLimits`] (used for testing budgets).
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn preflight_docx_media_with_limits(
    path: &std::path::Path,
    limits: OoxmlLimits,
) -> DocxMediaPreflight {
    let Ok(meta) = std::fs::metadata(path) else {
        return DocxMediaPreflight::Absent;
    };
    if meta.len() > limits.max_raw_file_bytes {
        return DocxMediaPreflight::Uncertain;
    }
    let Ok(file) = std::fs::File::open(path) else {
        return DocxMediaPreflight::Absent;
    };
    let cap = usize::try_from(limits.max_raw_file_bytes).unwrap_or(16 * 1024 * 1024);
    let mut bytes = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0).min(cap));
    if file
        .take(limits.max_raw_file_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .is_err()
    {
        return DocxMediaPreflight::Absent;
    }
    if (bytes.len() as u64) > limits.max_raw_file_bytes {
        return DocxMediaPreflight::Uncertain;
    }
    preflight_docx_media_bytes(&bytes, limits)
}

/// Bounded in-memory `.docx` media preflight check (S02).
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn preflight_docx_media_bytes(bytes: &[u8], limits: OoxmlLimits) -> DocxMediaPreflight {
    let mut xml_budget = XmlBudget::new(&limits);
    let mut package = match OpcPackage::from_bytes(bytes, limits, &mut xml_budget) {
        Ok(pkg) => pkg,
        Err(OoxmlError::BudgetExceeded { .. }) => return DocxMediaPreflight::Uncertain,
        Err(_) => return DocxMediaPreflight::Absent,
    };

    let main_part = match package
        .root_relationships()
        .resolve_first_internal(&RelKind::OfficeDocument)
    {
        Ok(Some(part)) => part,
        Err(OoxmlError::BudgetExceeded { .. }) => return DocxMediaPreflight::Uncertain,
        Ok(None) | Err(_) => return DocxMediaPreflight::Absent,
    };
    if package
        .content_types()
        .validate_docx_main_part(&main_part)
        .is_err()
    {
        return DocxMediaPreflight::Absent;
    }

    let main_rels = match package.read_part_relationships(&main_part, &mut xml_budget) {
        Ok(rels) => rels,
        Err(OoxmlError::BudgetExceeded { .. }) => return DocxMediaPreflight::Uncertain,
        Err(_) => return DocxMediaPreflight::Absent,
    };

    let mut parts_to_scan: Vec<(String, PartRelationships)> = Vec::with_capacity(3);
    let footnotes_part = match main_rels.resolve_first_internal(&RelKind::Footnotes) {
        Ok(opt) => opt,
        Err(OoxmlError::BudgetExceeded { .. }) => return DocxMediaPreflight::Uncertain,
        Err(_) => None,
    };
    let endnotes_part = match main_rels.resolve_first_internal(&RelKind::Endnotes) {
        Ok(opt) => opt,
        Err(OoxmlError::BudgetExceeded { .. }) => return DocxMediaPreflight::Uncertain,
        Err(_) => None,
    };
    parts_to_scan.push((main_part, main_rels));
    for note_part in [footnotes_part, endnotes_part].into_iter().flatten() {
        let note_rels = match package.read_part_relationships(&note_part, &mut xml_budget) {
            Ok(rels) => rels,
            Err(OoxmlError::BudgetExceeded { .. }) => return DocxMediaPreflight::Uncertain,
            Err(_) => PartRelationships::empty(&note_part),
        };
        parts_to_scan.push((note_part, note_rels));
    }

    for (part_path, part_rels) in &parts_to_scan {
        let decoded = match package.read_xml_part(part_path) {
            Ok(Some(xml)) => xml,
            Err(OoxmlError::BudgetExceeded { .. }) => return DocxMediaPreflight::Uncertain,
            Ok(None) | Err(_) => continue,
        };
        match scan_xml_part_for_media(
            &decoded.text,
            part_path,
            part_rels,
            &package,
            &mut xml_budget,
        ) {
            DocxMediaPreflight::Present => return DocxMediaPreflight::Present,
            DocxMediaPreflight::Uncertain => return DocxMediaPreflight::Uncertain,
            DocxMediaPreflight::Absent => {}
        }
    }

    DocxMediaPreflight::Absent
}

#[allow(clippy::too_many_lines)]
fn scan_xml_part_for_media(
    xml: &str,
    part_path: &str,
    part_rels: &PartRelationships,
    package: &OpcPackage<'_>,
    xml_budget: &mut XmlBudget,
) -> DocxMediaPreflight {
    use quick_xml::events::Event;

    let mut reader = new_ns_reader(xml);
    let mut mc_ctx = XmlContext::default();
    let mut skip_subtree_depth: Option<usize> = None;
    let mut drawing_depth: Option<usize> = None;
    let mut drawing_hidden = false;
    let mut drawing_is_ole = false;
    let mut drawing_has_blip = false;

    loop {
        let (ns, event) = match next_resolved_event(&mut reader, part_path, xml_budget) {
            Ok(pair) => pair,
            Err(OoxmlError::BudgetExceeded { .. }) => return DocxMediaPreflight::Uncertain,
            Err(_) => return DocxMediaPreflight::Absent,
        };
        match event {
            Event::Start(ref e) | Event::Empty(ref e) => {
                let is_empty = matches!(event, Event::Empty(_));
                let action = match mc_ctx.on_element(&reader, e, is_empty, part_path, xml_budget) {
                    Ok(a) => a,
                    Err(OoxmlError::BudgetExceeded { .. }) => {
                        return DocxMediaPreflight::Uncertain;
                    }
                    Err(_) => return DocxMediaPreflight::Absent,
                };
                if action == McAction::Skip {
                    continue;
                }
                if skip_subtree_depth.is_some() {
                    continue;
                }
                let local = e.local_name();
                let local_str = local.as_ref();
                if ns == OoxmlNs::Word && matches!(local_str, "del" | "moveFrom" | "object") {
                    if !is_empty {
                        skip_subtree_depth = Some(mc_ctx.depth());
                    }
                    continue;
                }
                if ns == OoxmlNs::Math && matches!(local_str, "oMath" | "oMathPara") {
                    return DocxMediaPreflight::Present;
                }
                if ns == OoxmlNs::Word
                    && matches!(local_str, "drawing" | "pict")
                    && !is_empty
                    && drawing_depth.is_none()
                {
                    drawing_depth = Some(mc_ctx.depth());
                    drawing_hidden = false;
                    drawing_is_ole = false;
                    drawing_has_blip = false;
                    continue;
                }
                if drawing_depth.is_some() {
                    if local_str == "oleObj" {
                        drawing_is_ole = true;
                    } else if ns == OoxmlNs::DrawingMain && local_str == "graphicData" {
                        match read_attrs(&reader, e, part_path, xml_budget) {
                            Ok(attrs) => {
                                if let Some(uri) = attr_val(&attrs, OoxmlNs::None, "uri", true)
                                    && uri.to_ascii_lowercase().contains("/ole")
                                {
                                    drawing_is_ole = true;
                                }
                            }
                            Err(OoxmlError::BudgetExceeded { .. }) => {
                                return DocxMediaPreflight::Uncertain;
                            }
                            Err(_) => {}
                        }
                    } else if ns == OoxmlNs::WpDrawing && local_str == "docPr" {
                        match read_attrs(&reader, e, part_path, xml_budget) {
                            Ok(attrs) => {
                                if let Some(hidden) =
                                    attr_val(&attrs, OoxmlNs::None, "hidden", true)
                                    && parse_on_off_str(hidden) == Some(true)
                                {
                                    drawing_hidden = true;
                                }
                            }
                            Err(OoxmlError::BudgetExceeded { .. }) => {
                                return DocxMediaPreflight::Uncertain;
                            }
                            Err(_) => {}
                        }
                    } else if ns == OoxmlNs::Decorative && local_str == "decorative" {
                        match read_attrs(&reader, e, part_path, xml_budget) {
                            Ok(attrs) => {
                                if let Some(val) = attr_val(&attrs, OoxmlNs::None, "val", true)
                                    && parse_on_off_str(val) == Some(true)
                                {
                                    drawing_hidden = true;
                                }
                            }
                            Err(OoxmlError::BudgetExceeded { .. }) => {
                                return DocxMediaPreflight::Uncertain;
                            }
                            Err(_) => {}
                        }
                    } else if ns == OoxmlNs::DrawingMain && local_str == "blip" {
                        match read_attrs(&reader, e, part_path, xml_budget) {
                            Ok(attrs) => {
                                if let Some(rid) =
                                    attr_val(&attrs, OoxmlNs::Relationships, "embed", false)
                                    && let Some(rel) = part_rels.get(rid)
                                    && rel.kind == RelKind::Image
                                    && let Ok(Some(target)) = part_rels.resolve_internal_id(rid)
                                    && package.has_part(&target)
                                {
                                    drawing_has_blip = true;
                                }
                            }
                            Err(OoxmlError::BudgetExceeded { .. }) => {
                                return DocxMediaPreflight::Uncertain;
                            }
                            Err(_) => {}
                        }
                    } else if ns == OoxmlNs::Vml && local_str == "imagedata" {
                        match read_attrs(&reader, e, part_path, xml_budget) {
                            Ok(attrs) => {
                                if let Some(rid) =
                                    attr_val(&attrs, OoxmlNs::Relationships, "id", false)
                                        .or_else(|| attr_val(&attrs, OoxmlNs::None, "relid", true))
                                    && let Some(rel) = part_rels.get(rid)
                                    && rel.kind == RelKind::Image
                                    && let Ok(Some(target)) = part_rels.resolve_internal_id(rid)
                                    && package.has_part(&target)
                                {
                                    drawing_has_blip = true;
                                }
                            }
                            Err(OoxmlError::BudgetExceeded { .. }) => {
                                return DocxMediaPreflight::Uncertain;
                            }
                            Err(_) => {}
                        }
                    }
                }
            }
            Event::End(_) => {
                let closing_depth = mc_ctx.depth();
                if drawing_depth == Some(closing_depth) {
                    if drawing_has_blip && !drawing_hidden && !drawing_is_ole {
                        return DocxMediaPreflight::Present;
                    }
                    drawing_depth = None;
                    drawing_hidden = false;
                    drawing_is_ole = false;
                    drawing_has_blip = false;
                }
                if skip_subtree_depth == Some(closing_depth) {
                    skip_subtree_depth = None;
                }
                mc_ctx.on_end();
            }
            Event::Eof => break,
            _ => {}
        }
    }

    DocxMediaPreflight::Absent
}

/// Convenience boolean wrapper around [`preflight_docx_media`]: returns `true` only when media or
/// OMML math is confirmed [`DocxMediaPreflight::Present`].
#[must_use]
pub fn docx_may_contain_media(path: &std::path::Path) -> bool {
    matches!(preflight_docx_media(path), DocxMediaPreflight::Present)
}
