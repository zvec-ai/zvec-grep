//! Public indexed-search presentation with CLI content and explicit MCP freshness.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use zg_cli::{
    ColorMode, MediaDeliveryPlan, OutputOptions, PreviewMode, write_context_status,
    write_context_with_options, write_context_with_options_and_media_plan,
};
use zg_engine::api::context::{
    ContextResult,
    result::{ContentRange, MediaRenderStatus, WordPageCompleteness},
};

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
            && !unavailable_reasons.is_empty()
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

pub(crate) fn format_search_result(reply: &ContextResult, preview: SearchPreview) -> String {
    format_search_result_inner(reply, preview, None)
}

pub(crate) fn format_search_result_with_media_plan(
    reply: &ContextResult,
    preview: SearchPreview,
    media_plan: &MediaDeliveryPlan,
) -> String {
    format_search_result_inner(reply, preview, Some(media_plan))
}

fn format_search_result_inner(
    reply: &ContextResult,
    preview: SearchPreview,
    media_plan: Option<&MediaDeliveryPlan>,
) -> String {
    // Global staleness diagnostics precede the body; extraction/pagination warnings are reported
    // independently so valid fresh indexes are never mislabelled as `possibly_stale` (T30).
    let mut diagnostics = Vec::new();
    write_context_status(&mut diagnostics, reply)
        .expect("writing search diagnostics to a byte buffer cannot fail");
    let freshness = if is_index_possibly_stale(reply) {
        "possibly_stale"
    } else {
        "fresh"
    };
    let mut bytes = format!("freshness: {freshness}\n").into_bytes();
    if !diagnostics.is_empty() {
        bytes.extend(diagnostics);
        bytes.push(b'\n');
    }
    let extraction_warnings = collect_extraction_warnings(reply);
    if !extraction_warnings.is_empty() {
        bytes.extend_from_slice(b"extraction_warnings:\n");
        for warning in extraction_warnings {
            bytes.extend_from_slice(format!("  - {warning}\n").as_bytes());
        }
        bytes.push(b'\n');
    }
    let output_opts = OutputOptions {
        preview: match preview {
            SearchPreview::Short => PreviewMode::Short,
            SearchPreview::Full => PreviewMode::Full,
        },
        color: ColorMode::Never,
        ..OutputOptions::default()
    };
    if let Some(plan) = media_plan {
        write_context_with_options_and_media_plan(&mut bytes, reply, output_opts, false, plan)
    } else {
        write_context_with_options(&mut bytes, reply, output_opts, false)
    }
    .expect("writing search output to a byte buffer cannot fail");
    String::from_utf8(bytes).expect("search output is UTF-8")
}

#[cfg(test)]
mod tests;
