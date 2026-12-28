//! Search for the literal name, then confirm exact definitions in the syntax tree.
use std::path::{Path, PathBuf};

use super::super::symbols::lookup::{dotted_symbol, split_symbol};
use crate::{
    EngineError, EngineResult,
    api::{
        context::options::{RgGlob, RgOptions},
        definitions::{DefinitionOptions, DefinitionResult},
    },
    pipelines::pattern_search::{
        PatternSearchService,
        types::{PatternSearchRequest, ScanOptions},
    },
};
use zg_code::find::DefinitionCandidate;

pub(super) async fn search(
    pattern: &PatternSearchService,
    root: &Path,
    options: &DefinitionOptions,
) -> EngineResult<DefinitionResult> {
    let symbol = options.symbol.trim().to_owned();
    let literal = split_symbol(&symbol);
    let dotted = dotted_symbol(&symbol, &literal.0);
    // A literal dotted name also contains its final component.
    let name = &dotted.as_ref().unwrap_or(&literal).0;
    let request = candidate_request(name, options);
    let reply = pattern.search(root, &request).await?;
    let incomplete = reply.diagnostics.skipped_non_utf8_paths.is_some();
    let candidates: Vec<DefinitionCandidate> = reply
        .matches
        .into_iter()
        .map(|file| {
            let (absolute_path, relative_path, content) = file.into_paths_and_content();
            DefinitionCandidate {
                absolute_path,
                relative_path,
                content,
            }
        })
        .collect();
    let signal = options.signal.clone().unwrap_or_default().child_token();
    let _guard = signal.clone().drop_guard();
    let lookup = options.lookup_options();
    let root: PathBuf = root.to_owned();
    tokio::task::spawn_blocking(move || {
        zg_code::find::scan(candidates, &root, &lookup, incomplete, || {
            signal.is_cancelled()
        })
    })
    .await
    .map_err(|error| EngineError::internal(format!("source lookup worker failed: {error}")))?
}

fn candidate_request(name: &str, options: &DefinitionOptions) -> PatternSearchRequest {
    PatternSearchRequest {
        signal: options.signal.clone(),
        patterns: vec![name.to_owned()],
        options: ScanOptions {
            matching: RgOptions {
                fixed_strings: true,
                word_regexp: name.chars().all(|c| c.is_alphanumeric() || c == '_'),
                // A use or import can precede the declaration in its own file.
                max_count: Some(2),
                glob_rules: options
                    .globs
                    .iter()
                    .map(|rule| RgGlob {
                        pattern: rule.pattern.clone(),
                        case_insensitive: rule.case_insensitive,
                    })
                    .collect(),
                ..RgOptions::default()
            },
            ..ScanOptions::default()
        },
        ..PatternSearchRequest::default()
    }
}
