//! Per-part OPC relationship (`.rels`) parsing and strict segment-by-segment URI resolution.
//!
//! Unlike naive RFC 3986 §5.4.2 normalization (which silently clamps excess `..` segments at root),
//! [`resolve_internal_target`] explicitly detects and rejects any dot-segment step that attempts
//! to traverse above the OPC package root while permitting valid parent-directory relative links
//! such as `../media/image1.png` (required by PPTX slides and non-standard DOCX paths).

use std::collections::HashMap;

use quick_xml::events::Event;

use crate::error::{OoxmlError, Result};
use crate::xml::{OoxmlNs, XmlBudget, attr_val, new_ns_reader, next_resolved_event, read_attrs};

// Relationship type URIs (Transitional + Strict)
pub const REL_OFFICE_DOCUMENT_T: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument";
pub const REL_OFFICE_DOCUMENT_S: &str =
    "http://purl.oclc.org/ooxml/officeDocument/relationships/officeDocument";

pub const REL_STYLES_T: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles";
pub const REL_STYLES_S: &str = "http://purl.oclc.org/ooxml/officeDocument/relationships/styles";

pub const REL_NUMBERING_T: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/numbering";
pub const REL_NUMBERING_S: &str =
    "http://purl.oclc.org/ooxml/officeDocument/relationships/numbering";

pub const REL_FOOTNOTES_T: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/footnotes";
pub const REL_FOOTNOTES_S: &str =
    "http://purl.oclc.org/ooxml/officeDocument/relationships/footnotes";

pub const REL_ENDNOTES_T: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/endnotes";
pub const REL_ENDNOTES_S: &str =
    "http://purl.oclc.org/ooxml/officeDocument/relationships/endnotes";

pub const REL_CORE_PROPERTIES_T: &str =
    "http://schemas.openxmlformats.org/package/2006/relationships/metadata/core-properties";

pub const REL_IMAGE_T: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/image";
pub const REL_IMAGE_S: &str = "http://purl.oclc.org/ooxml/officeDocument/relationships/image";

pub const REL_HYPERLINK_T: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink";
pub const REL_HYPERLINK_S: &str =
    "http://purl.oclc.org/ooxml/officeDocument/relationships/hyperlink";

/// Canonical relationship kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelKind {
    OfficeDocument,
    Styles,
    Numbering,
    Footnotes,
    Endnotes,
    CoreProperties,
    Image,
    Hyperlink,
    Other(String),
}

impl RelKind {
    #[must_use]
    pub fn from_uri(uri: &str) -> Self {
        match uri {
            REL_OFFICE_DOCUMENT_T | REL_OFFICE_DOCUMENT_S => Self::OfficeDocument,
            REL_STYLES_T | REL_STYLES_S => Self::Styles,
            REL_NUMBERING_T | REL_NUMBERING_S => Self::Numbering,
            REL_FOOTNOTES_T | REL_FOOTNOTES_S => Self::Footnotes,
            REL_ENDNOTES_T | REL_ENDNOTES_S => Self::Endnotes,
            REL_CORE_PROPERTIES_T => Self::CoreProperties,
            REL_IMAGE_T | REL_IMAGE_S => Self::Image,
            REL_HYPERLINK_T | REL_HYPERLINK_S => Self::Hyperlink,
            other => Self::Other(other.to_owned()),
        }
    }
}

/// Target mode of an OPC relationship.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetMode {
    Internal,
    External,
}

/// One parsed OPC relationship entry.
#[derive(Debug, Clone)]
pub struct Relationship {
    pub id: String,
    pub kind: RelKind,
    pub target: String,
    pub target_mode: TargetMode,
}

/// Map of `rId -> Relationship` owned by a single OPC part (never shared across parts).
#[derive(Debug, Default, Clone)]
pub struct PartRelationships {
    owner_part: String,
    by_id: HashMap<String, Relationship>,
    order: Vec<String>,
}

impl PartRelationships {
    /// Empty relationship table for `owner_part`.
    #[must_use]
    pub fn empty(owner_part: impl Into<String>) -> Self {
        Self {
            owner_part: owner_part.into(),
            by_id: HashMap::new(),
            order: Vec::new(),
        }
    }

    /// Look up relationship by `rId`.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<&Relationship> {
        self.by_id.get(id)
    }

    /// Find the first relationship of `kind` in document order.
    #[must_use]
    pub fn first_by_kind(&self, kind: &RelKind) -> Option<&Relationship> {
        self.order
            .iter()
            .filter_map(|id| self.by_id.get(id))
            .find(|r| &r.kind == kind)
    }

    /// Resolve an internal relationship `rId` to a validated package-relative ZIP path (no leading `/`).
    ///
    /// Returns `Ok(None)` if `rId` is missing or `External`; returns `Err(UnsafePath)` if the
    /// internal target climbs above package root or contains invalid characters.
    pub fn resolve_internal_id(&self, id: &str) -> Result<Option<String>> {
        let Some(rel) = self.by_id.get(id) else {
            return Ok(None);
        };
        if rel.target_mode == TargetMode::External {
            return Ok(None);
        }
        resolve_internal_target(&self.owner_part, &rel.target).map(Some)
    }

    /// Resolve an external hyperlink target by `rId` (allows only `http://` and `https://` metadata).
    #[must_use]
    pub fn resolve_external_http_url(&self, id: &str) -> Option<&str> {
        let rel = self.by_id.get(id)?;
        if rel.target_mode != TargetMode::External {
            return None;
        }
        let target = rel.target.trim();
        let lower = target.to_ascii_lowercase();
        if lower.starts_with("http://") || lower.starts_with("https://") {
            Some(target)
        } else {
            None
        }
    }

    /// Resolve the first internal relationship of `kind` to a validated package-relative path.
    pub fn resolve_first_internal(&self, kind: &RelKind) -> Result<Option<String>> {
        let Some(rel) = self.first_by_kind(kind) else {
            return Ok(None);
        };
        if rel.target_mode == TargetMode::External {
            return Ok(None);
        }
        resolve_internal_target(&self.owner_part, &rel.target).map(Some)
    }
}

/// Compute the `.rels` part path corresponding to an OPC part (e.g. `word/document.xml` -> `word/_rels/document.xml.rels`).
#[must_use]
pub fn rels_path_for_part(part: &str) -> String {
    let trimmed = part.trim_start_matches('/');
    if trimmed.is_empty() {
        return "_rels/.rels".to_owned();
    }
    match trimmed.rsplit_once('/') {
        Some((dir, file)) => format!("{dir}/_rels/{file}.rels"),
        None => format!("_rels/{trimmed}.rels"),
    }
}

/// Resolve an internal OPC target URI relative to `owner_part`, rejecting any attempt to escape package root
/// **during dot-segment elimination** (before any RFC 3986 clamping could mask root escape).
pub fn resolve_internal_target(owner_part: &str, raw_target: &str) -> Result<String> {
    let target = raw_target.trim();
    if target.is_empty() {
        return Err(OoxmlError::UnsafePath {
            context: "opc_rel_target",
            path: raw_target.to_owned(),
        });
    }
    // Strip optional URI fragment (`#...`) or query (`?...`) for internal part lookup.
    let target_no_frag = target.split('#').next().unwrap_or(target);
    let target_path = target_no_frag.split('?').next().unwrap_or(target_no_frag);

    // Reject backslashes, NUL bytes, Windows drive letters, or URI schemes in internal targets.
    if target_path.contains('\\')
        || target_path.contains('\0')
        || target_path.contains("://")
        || has_windows_drive_prefix(target_path)
    {
        return Err(OoxmlError::UnsafePath {
            context: "opc_rel_target",
            path: raw_target.to_owned(),
        });
    }

    // Percent-decode internal target carefully before checking dot-segments.
    let decoded = percent_decode_path(target_path).ok_or_else(|| OoxmlError::UnsafePath {
        context: "opc_rel_target",
        path: raw_target.to_owned(),
    })?;
    if decoded.contains('\\') || decoded.contains('\0') {
        return Err(OoxmlError::UnsafePath {
            context: "opc_rel_target",
            path: raw_target.to_owned(),
        });
    }

    let mut stack: Vec<&str> = Vec::new();
    let tail = if let Some(abs) = decoded.strip_prefix('/') {
        abs
    } else {
        // Seed stack with owner_part's directory segments.
        let owner_norm = owner_part.trim_start_matches('/');
        if let Some((dir, _)) = owner_norm.rsplit_once('/') {
            for seg in dir.split('/') {
                if !seg.is_empty() {
                    stack.push(seg);
                }
            }
        }
        decoded.as_str()
    };

    for seg in tail.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if stack.pop().is_none() {
                    // Explicit out-of-root climb detected DURING dot-segment elimination!
                    return Err(OoxmlError::UnsafePath {
                        context: "opc_rel_target_out_of_root",
                        path: raw_target.to_owned(),
                    });
                }
            }
            normal => stack.push(normal),
        }
    }

    if stack.is_empty() {
        return Err(OoxmlError::UnsafePath {
            context: "opc_rel_target",
            path: raw_target.to_owned(),
        });
    }
    Ok(stack.join("/"))
}

fn has_windows_drive_prefix(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn percent_decode_path(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = hex_nibble(bytes[i + 1])?;
            let lo = hex_nibble(bytes[i + 2])?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Parse an OPC `.rels` XML document, charging cumulative relationship count against `rel_count`/`max_rels`.
/// Records diagnostics for duplicate `Id` entries instead of silently overwriting earlier entries (D23).
pub fn parse_relationships(
    owner_part: &str,
    rels_part: &str,
    xml: &str,
    budget: &mut XmlBudget,
    rel_count: &mut usize,
    max_rels: usize,
    diagnostics: &mut Vec<String>,
) -> Result<PartRelationships> {
    let mut reader = new_ns_reader(xml);
    let mut rels = PartRelationships::empty(owner_part);
    let mut depth = 0usize;

    loop {
        let (ns, ev) = next_resolved_event(&mut reader, rels_part, budget)?;
        match ev {
            Event::Start(ref e) | Event::Empty(ref e) => {
                let is_empty = matches!(ev, Event::Empty(_));
                let cur_depth = depth + 1;
                budget.check_depth(cur_depth)?;
                if !is_empty {
                    depth = cur_depth;
                }
                let local = e.local_name();
                if (ns == OoxmlNs::PackageRels || ns == OoxmlNs::None)
                    && local.as_ref() == "Relationship"
                {
                    *rel_count = rel_count.saturating_add(1);
                    if *rel_count > max_rels {
                        return Err(OoxmlError::BudgetExceeded {
                            kind: "opc_relationships",
                            limit: max_rels as u64,
                            observed: *rel_count as u64,
                        });
                    }
                    let attrs = read_attrs(&reader, e, rels_part, budget)?;
                    let id = attr_val(&attrs, OoxmlNs::None, "Id", true).unwrap_or_default();
                    let rel_type =
                        attr_val(&attrs, OoxmlNs::None, "Type", true).unwrap_or_default();
                    let target =
                        attr_val(&attrs, OoxmlNs::None, "Target", true).unwrap_or_default();
                    let mode_str = attr_val(&attrs, OoxmlNs::None, "TargetMode", true);
                    let target_mode = if mode_str
                        .is_some_and(|m| m.eq_ignore_ascii_case("External"))
                    {
                        TargetMode::External
                    } else {
                        TargetMode::Internal
                    };
                    if !id.is_empty() && !target.is_empty() {
                        if rels.by_id.contains_key(id) {
                            diagnostics.push(format!(
                                "duplicate relationship Id '{id}' in '{rels_part}'; keeping first declaration"
                            ));
                        } else {
                            rels.order.push(id.to_owned());
                            rels.by_id.insert(
                                id.to_owned(),
                                Relationship {
                                    id: id.to_owned(),
                                    kind: RelKind::from_uri(rel_type),
                                    target: target.to_owned(),
                                    target_mode,
                                },
                            );
                        }
                    }
                }
            }
            Event::End(_) => {
                depth = depth.saturating_sub(1);
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(rels)
}
