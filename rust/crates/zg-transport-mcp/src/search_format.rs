//! Public indexed-search presentation with CLI content and explicit MCP freshness.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use zg_cli::{
    ColorMode, CompactRenderOverrides, MediaDeliveryPlan, OutputOptions, PreviewMode,
    write_context_status, write_context_with_options_media_plan_and_overrides,
};
use zg_engine::api::context::{
    ContextResult,
    result::{
        ContentRange, ContextItem, EntityMetadata, MediaRenderStatus, WordLocationPart,
        WordPageCompleteness,
    },
};

/// Canonical DOCX container part exposed in MCP structured locations.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
#[schemars(inline)]
pub enum McpDocxPart {
    Body,
    Table,
    Header,
    Footer,
    Footnote,
    Comment,
    Textbox,
}

impl From<WordLocationPart> for McpDocxPart {
    fn from(value: WordLocationPart) -> Self {
        match value {
            WordLocationPart::Body => Self::Body,
            WordLocationPart::Table => Self::Table,
            WordLocationPart::Header => Self::Header,
            WordLocationPart::Footer => Self::Footer,
            WordLocationPart::Footnote => Self::Footnote,
            WordLocationPart::Comment => Self::Comment,
            WordLocationPart::Textbox => Self::Textbox,
        }
    }
}

/// Unified tagged location object emitted in MCP `structured_content` across all file formats.
///
/// Each format carries only its minimal flat coordinates (3-5 fields) plus a single-line `label`
/// for direct citation, never substituting derived Markdown line numbers for Office/PDF coordinates.
#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum McpLocation {
    Docx {
        label: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        section_path: Vec<String>,
        part: McpDocxPart,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        index: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        author: Option<String>,
        /// Present only when the `.docx` contains `<w:lastRenderedPageBreak/>`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        approx_page: Option<u32>,
        /// Present only when verified layout pagination produced page numbers.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pages: Vec<u32>,
    },
    Pdf {
        label: String,
        pages: Vec<u32>,
    },
    Text {
        label: String,
        start_line: usize,
        end_line: usize,
    },
    Byte {
        label: String,
        start_offset: u64,
        end_offset: u64,
    },
    File {
        label: String,
    },
}

impl McpLocation {
    /// Build the unified location object for a retrieved [`ContextItem`] and active [`ContentRange`].
    #[must_use]
    pub fn from_item(item: &ContextItem, range: &ContentRange) -> Self {
        match range {
            ContentRange::Word {
                verified_pages,
                ..
            } => {
                let word = match &item.metadata {
                    Some(EntityMetadata::Word(w)) => Some(w),
                    _ => None,
                };
                match word {
                    Some(w) => Self::Docx {
                        label: w.location_label(),
                        section_path: w.section_path_segments(),
                        part: w.effective_part().into(),
                        index: w.location_index(),
                        author: w.author.clone(),
                        approx_page: w.approx_page,
                        pages: verified_pages.clone(),
                    },
                    None => Self::Docx {
                        label: "body".to_owned(),
                        section_path: Vec::new(),
                        part: McpDocxPart::Body,
                        index: None,
                        author: None,
                        approx_page: None,
                        pages: verified_pages.clone(),
                    },
                }
            }
            ContentRange::Pdf { pages, .. } => Self::Pdf {
                label: if pages.is_empty() {
                    "pdf".to_owned()
                } else {
                    format!("p.{}", zg_cli::format_page_numbers_compact(pages))
                },
                pages: pages.clone(),
            },
            ContentRange::Text { start_line, .. } => {
                let end_line = range.last_line().unwrap_or(*start_line);
                let label = if *start_line == end_line {
                    start_line.to_string()
                } else {
                    format!("{start_line}-{end_line}")
                };
                Self::Text {
                    label,
                    start_line: *start_line,
                    end_line,
                }
            }
            ContentRange::Byte {
                start_offset,
                end_offset,
            } => Self::Byte {
                label: format!("bytes:{start_offset}-{end_offset}"),
                start_offset: *start_offset,
                end_offset: *end_offset,
            },
            ContentRange::File => Self::File {
                label: "file".to_owned(),
            },
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
pub struct McpSearchHitLocation {
    pub rank: usize,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entity_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    pub location: McpLocation,
}

#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
pub struct McpSearchStructuredContent {
    pub freshness: String,
    pub items: Vec<McpSearchHitLocation>,
}

#[derive(Clone, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
pub struct McpRgStructuredContent {
    pub items: Vec<McpSearchHitLocation>,
}

fn collect_hit_locations(reply: &ContextResult, use_excerpt_range: bool) -> Vec<McpSearchHitLocation> {
    let mut out = Vec::new();
    let multi_group = reply.group_results.len() > 1;
    if reply.group_results.is_empty() {
        for item in &reply.items {
            let active_range = if use_excerpt_range {
                item.excerpt_range.as_ref().unwrap_or(&item.range)
            } else {
                &item.range
            };
            out.push(McpSearchHitLocation {
                rank: item.rank,
                path: zg_cli::output_path(&item.relative_path)
                    .display()
                    .to_string(),
                entity_id: item.entity_id.clone(),
                query: None,
                location: McpLocation::from_item(item, active_range),
            });
        }
    } else {
        for group in &reply.group_results {
            for item in &group.items {
                let active_range = if use_excerpt_range {
                    item.excerpt_range.as_ref().unwrap_or(&item.range)
                } else {
                    &item.range
                };
                out.push(McpSearchHitLocation {
                    rank: item.rank,
                    path: zg_cli::output_path(&item.relative_path)
                        .display()
                        .to_string(),
                    entity_id: item.entity_id.clone(),
                    query: multi_group.then(|| group.query.clone()),
                    location: McpLocation::from_item(item, active_range),
                });
            }
        }
    }
    out
}

pub(crate) fn structured_search_payload(reply: &ContextResult) -> serde_json::Value {
    serde_json::to_value(McpSearchStructuredContent {
        freshness: freshness_label(reply).to_owned(),
        items: collect_hit_locations(reply, false),
    })
    .expect("structured search payload serialization cannot fail")
}

pub(crate) fn structured_rg_payload(reply: &ContextResult) -> serde_json::Value {
    serde_json::to_value(McpRgStructuredContent {
        items: collect_hit_locations(reply, true),
    })
    .expect("structured rg payload serialization cannot fail")
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
#[schemars(inline)]
pub enum SearchPreview {
    #[default]
    Short,
    Full,
}

/// True solely when index staleness / background indexing drift exists (v2.2 §7.2(3), T30).
/// Extraction/pagination warnings never flip `freshness` to `possibly_stale`.
fn is_index_possibly_stale(reply: &ContextResult) -> bool {
    reply.freshness.as_deref() == Some("possibly_stale")
        || reply.has_stale_items()
        || reply.indexing.is_some()
}

fn collect_extraction_warnings(reply: &ContextResult) -> Vec<String> {
    let mut warnings = Vec::new();
    let items: Vec<_> = if reply.group_results.is_empty() {
        reply.items.iter().collect()
    } else {
        reply
            .group_results
            .iter()
            .flat_map(|group| group.items.iter())
            .collect()
    };
    let mut seen = std::collections::BTreeSet::new();
    for item in items {
        let path = zg_cli::output_path(&item.relative_path)
            .display()
            .to_string();
        if let ContentRange::Word {
            completeness,
            unavailable_reasons,
            ..
        } = &item.range
            && *completeness != WordPageCompleteness::Complete
            && zg_cli::has_actionable_page_unavailable_reasons(unavailable_reasons)
        {
            let msg = format!(
                "{path}: page numbers unavailable/incomplete ({})",
                zg_cli::format_unavailable_reasons(unavailable_reasons)
            );
            if seen.insert(msg.clone()) {
                warnings.push(msg);
            }
        }
        for media in &item.media {
            if let MediaRenderStatus::Failed { reason } = &media.render_status {
                let msg = format!("{path} [{}]: media render failed ({reason})", media.occurrence_id);
                if seen.insert(msg.clone()) {
                    warnings.push(msg);
                }
            }
        }
    }
    warnings
}

pub(crate) fn freshness_label(reply: &ContextResult) -> &'static str {
    if is_index_possibly_stale(reply) {
        "possibly_stale"
    } else {
        "fresh"
    }
}

pub(crate) fn format_search_result(reply: &ContextResult, preview: SearchPreview) -> String {
    format_search_result_with_overrides(reply, preview, None, None, true)
}

pub(crate) fn format_search_result_with_media_plan(
    reply: &ContextResult,
    preview: SearchPreview,
    media_plan: &MediaDeliveryPlan,
) -> String {
    format_search_result_with_overrides(reply, preview, Some(media_plan), None, true)
}

pub(crate) fn format_search_result_with_overrides(
    reply: &ContextResult,
    preview: SearchPreview,
    media_plan: Option<&MediaDeliveryPlan>,
    overrides: Option<&CompactRenderOverrides>,
    include_extraction_warnings: bool,
) -> String {
    // Global staleness diagnostics precede the body; extraction/pagination warnings are reported
    // independently so valid fresh indexes are never mislabelled as `possibly_stale` (T30).
    let mut diagnostics = Vec::new();
    write_context_status(&mut diagnostics, reply)
        .expect("writing search diagnostics to a byte buffer cannot fail");
    let freshness = freshness_label(reply);
    let mut bytes = format!("freshness: {freshness}\n").into_bytes();
    if !diagnostics.is_empty() {
        bytes.extend(diagnostics);
        bytes.push(b'\n');
    }
    if include_extraction_warnings {
        let extraction_warnings = collect_extraction_warnings(reply);
        if !extraction_warnings.is_empty() {
            bytes.extend_from_slice(b"extraction_warnings:\n");
            for warning in extraction_warnings {
                bytes.extend_from_slice(format!("  - {warning}\n").as_bytes());
            }
            bytes.push(b'\n');
        }
    }
    let output_opts = OutputOptions {
        preview: match preview {
            SearchPreview::Short => PreviewMode::Short,
            SearchPreview::Full => PreviewMode::Full,
        },
        color: ColorMode::Never,
        ..OutputOptions::default()
    };
    write_context_with_options_media_plan_and_overrides(
        &mut bytes,
        reply,
        output_opts,
        false,
        media_plan,
        overrides,
    )
    .expect("writing search output to a byte buffer cannot fail");
    String::from_utf8(bytes).expect("search output is UTF-8")
}

#[cfg(test)]
mod tests;
