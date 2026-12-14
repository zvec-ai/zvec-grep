//! Direct file search, request normalization, and context-result assembly.

mod extracted;
#[cfg(test)]
mod pdf_tests;
mod structure;
#[cfg(test)]
mod word_tests;

use std::{
    path::{Path, PathBuf},
    time::Instant,
};

use crate::{
    EngineError, EngineResult,
    api::context::{
        ContextOptions, ContextResult,
        result::{
            ContextContainer, ContextContentRole, ContextCoverage, ContextDiagnostics, ContextItem,
            ContextItemKind, ContextItemStatus, ContextSource, EmptyReason, MatchedBy,
            RgDiagnostics, TimingEntry,
        },
    },
    lexical::{
        LexicalSearchService,
        types::{LexicalCoverage, LexicalOptions, LexicalSearchReply, LexicalSearchRequest},
    },
};

use self::structure::{
    EnrichedLexicalMatch, StructureEnrichmentResult, enrich_lexical_matches_with_structure,
    lexical_matches_without_structure,
};

const DEFAULT_MAX_CONCURRENT_SEARCHES: usize = 2;

#[derive(Clone)]
pub(crate) struct DirectSearchService {
    lexical: LexicalSearchService,
    writers: crate::pipelines::indexed_search::writer::WriterContexts,
}

impl std::fmt::Debug for DirectSearchService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DirectSearchService")
            .field("lexical", &self.lexical)
            .finish_non_exhaustive()
    }
}

impl DirectSearchService {
    pub(crate) fn new() -> Self {
        Self {
            lexical: LexicalSearchService::default()
                .with_max_searches(DEFAULT_MAX_CONCURRENT_SEARCHES),
            writers: crate::pipelines::indexed_search::writer::WriterContexts::default(),
        }
    }

    pub(crate) fn with_writers(
        mut self,
        writers: crate::pipelines::indexed_search::writer::WriterContexts,
    ) -> Self {
        self.writers = writers;
        self
    }

    pub(crate) async fn context(&self, options: ContextOptions) -> EngineResult<ContextResult> {
        self.context_with_selected_files(options, None).await
    }

    pub(super) async fn context_selected_files(
        &self,
        options: ContextOptions,
        files: Vec<PathBuf>,
        structure_file_limit: usize,
    ) -> EngineResult<ContextResult> {
        self.context_with_selected_files(options, Some((files, structure_file_limit)))
            .await
    }

    #[allow(clippy::too_many_lines)]
    async fn context_with_selected_files(
        &self,
        options: ContextOptions,
        selected_files: Option<(Vec<PathBuf>, usize)>,
    ) -> EngineResult<ContextResult> {
        let root = std::path::absolute(options.root.as_deref().unwrap_or_else(|| Path::new(".")))
            .map_err(|error| {
            EngineError::from_io("failed to resolve workspace root", &error)
        })?;
        let normalized = normalize_request(&options)?;
        if !options.rg_options.extra_args.is_empty() {
            return Err(EngineError::unsupported(
                "context rg_options.extra_args is not supported by the embedded backend",
            ));
        }
        let structure_max_file_size_bytes = options.max_file_size_bytes;
        let modified_after_epoch_ms = options.rg_options.modified_after_epoch_ms;
        let modified_before_epoch_ms = options.rg_options.modified_before_epoch_ms;
        // Path lookup groups fragment hits by their complete owning entity.
        let use_entity_ranges = selected_files.is_some();
        let (paths, structure_file_limit) = selected_files
            .map_or((options.rg_paths, None), |(paths, limit)| {
                (paths, Some(limit))
            });
        let request = LexicalSearchRequest {
            signal: options.signal.clone(),
            root: Some(root.clone()),
            patterns: normalized.patterns,
            pattern_files: options.rg_options.pattern_files.clone(),
            paths_selected: use_entity_ranges,
            // Each candidate may belong to a different (or nested) workspace.
            defer_extracted_sources: true,
            paths,
            limit: options.limit,
            options: LexicalOptions {
                matching: options.rg_options,
                hidden: options.hidden,
                no_ignore: options.no_ignore,
                follow: options.follow,
                globs: options.globs,
                insensitive_globs: options.insensitive_globs,
                file_types: options.file_types,
                excluded_file_types: options.excluded_file_types,
                ignore_files: options.ignore_files,
                max_depth: options.max_depth,
                max_file_size_bytes: options.max_file_size_bytes,
                modified_after_epoch_ms,
                modified_before_epoch_ms,
            },
        };
        let mut reply = self.lexical.search(&root, &request).await?;
        let mut extracted = extracted::search(
            std::mem::take(&mut reply.extracted_paths),
            &request,
            options.lock_timeout_ms,
            &self.writers,
        )
        .await?;
        for path in &extracted.raw_paths {
            if crate::domain::is_phase1_supported_docx_path(path) {
                if !extracted.unavailable.contains(path) {
                    extracted.unavailable.push(path.clone());
                }
                if request.options.matching.text {
                    extracted.warnings.push(format!(
                        "Searched unindexed Word document {} as raw bytes (-a/--text): results carry no Word section or page coordinates.",
                        path.display()
                    ));
                } else {
                    extracted.warnings.push(format!(
                        "Skipped unindexed Word document {}: index the workspace first, or pass -a/--text to search raw bytes.",
                        path.display()
                    ));
                }
            }
        }
        self.include_raw_fallback(&root, &request, &extracted.raw_paths, &mut reply)
            .await?;
        limit_matches(&mut reply, &mut extracted.matches, request.limit);
        let extracted_items = extracted::context_items(extracted.matches, &request)?;
        let structure_started = Instant::now();
        let enrichment = structure_file_limit.map(|file_limit| {
            enrich_lexical_matches_with_structure(
                &root,
                std::mem::take(&mut reply.matches),
                structure_max_file_size_bytes,
                file_limit,
            )
        });
        let structure_duration = enrichment.as_ref().map(|_| structure_started.elapsed());
        let mut result = context_from_lexical(
            normalized.display_query,
            reply,
            enrichment,
            use_entity_ranges,
        );
        merge_extracted_items(&mut result, extracted_items, extracted.truncated);
        if let Some(rg) = &mut result.diagnostics.rg {
            rg.unindexed_files = extracted.unavailable;
            let mut index_warnings = extracted.warnings;
            index_warnings.sort();
            index_warnings.dedup();
            rg.index_warnings = index_warnings;
        }
        if let Some(duration) = structure_duration {
            result.diagnostics.timings.push(TimingEntry {
                name: "structure_enrichment".to_owned(),
                duration_micros: duration.as_micros().try_into().unwrap_or(u64::MAX),
                count: None,
            });
        }
        Ok(result)
    }

    async fn include_raw_fallback(
        &self,
        root: &Path,
        request: &LexicalSearchRequest,
        paths: &[PathBuf],
        reply: &mut LexicalSearchReply,
    ) -> EngineResult<()> {
        // Per v2.2 §7.2 (T06): unindexed `.docx` files are never raw-byte grepped unless `-a`/`--text`.
        let fallback_paths: Vec<PathBuf> = if request.options.matching.text {
            paths.to_vec()
        } else {
            paths
                .iter()
                .filter(|path| !crate::domain::is_phase1_supported_docx_path(path))
                .cloned()
                .collect()
        };
        if fallback_paths.is_empty() {
            return Ok(());
        }
        // These files passed the original walker filters. Reuse the ordinary
        // matcher and binary policy, with no extraction loop.
        let fallback = self
            .lexical
            .search(
                root,
                &LexicalSearchRequest {
                    paths: fallback_paths,
                    paths_selected: true,
                    defer_extracted_sources: false,
                    ..request.clone()
                },
            )
            .await?;
        reply.matches.extend(fallback.matches);
        if fallback.coverage == LexicalCoverage::Truncated {
            reply.coverage = LexicalCoverage::Truncated;
            reply.diagnostics.truncated = true;
        }
        Ok(())
    }
}

/// Count matching records before entity grouping, including ordinary/raw files.
fn limit_matches(
    reply: &mut LexicalSearchReply,
    extracted: &mut Vec<extracted::EntityMatches>,
    limit: Option<usize>,
) {
    enum MatchIndex {
        File(usize),
        Entity(usize),
    }
    let Some(limit) = limit else {
        return;
    };
    let mut order = reply
        .matches
        .iter()
        .enumerate()
        .map(|(index, matched)| {
            (
                matched.relative_path(),
                matched.range.start_byte_offset() as u64,
                MatchIndex::File(index),
            )
        })
        .collect::<Vec<_>>();
    for (index, matched) in extracted.iter().enumerate() {
        order.extend(matched.hits.iter().map(|hit| {
            (
                matched.relative_path.as_path(),
                matched
                    .source_start
                    .saturating_add(hit.range.start_byte_offset() as u64),
                MatchIndex::Entity(index),
            )
        }));
    }
    order.sort_by(|left, right| left.0.cmp(right.0).then(left.1.cmp(&right.1)));
    let truncated = order.len() > limit;
    let mut keep_files = vec![false; reply.matches.len()];
    let mut keep_entities = vec![0; extracted.len()];
    for (_, _, matched) in order.into_iter().take(limit) {
        match matched {
            MatchIndex::File(index) => keep_files[index] = true,
            MatchIndex::Entity(index) => keep_entities[index] += 1,
        }
    }
    let mut keep = keep_files.into_iter();
    reply
        .matches
        .retain(|_| keep.next().expect("one flag per match"));
    for (matched, count) in extracted.iter_mut().zip(keep_entities) {
        matched.hits.truncate(count);
    }
    extracted.retain(|matched| !matched.hits.is_empty());
    if truncated {
        reply.coverage = LexicalCoverage::Truncated;
        reply.diagnostics.truncated = true;
    }
}

fn merge_extracted_items(
    result: &mut ContextResult,
    extracted_items: Vec<ContextItem>,
    extracted_truncated: bool,
) {
    result.items.extend(extracted_items);
    result.items.sort_by(|left, right| {
        left.relative_path.cmp(&right.relative_path).then(
            left.range
                .start_byte_offset()
                .cmp(&right.range.start_byte_offset()),
        )
    });
    let truncated = extracted_truncated || result.coverage == ContextCoverage::RgTruncated;
    for (i, item) in result.items.iter_mut().enumerate() {
        item.rank = i + 1;
    }
    result.coverage = if truncated {
        ContextCoverage::RgTruncated
    } else {
        ContextCoverage::RgExhaustive
    };
    if let Some(rg) = &mut result.diagnostics.rg {
        rg.truncated = truncated;
    }
    if !result.items.is_empty() {
        result.diagnostics.empty_reason = None;
    }
}

impl Default for DirectSearchService {
    fn default() -> Self {
        Self::new()
    }
}

struct NormalizedRequest {
    display_query: String,
    patterns: Vec<String>,
}

fn normalize_request(options: &ContextOptions) -> EngineResult<NormalizedRequest> {
    // Empty patterns and surrounding whitespace are meaningful to ripgrep.
    let primary_patterns = options
        .query
        .iter()
        .chain(&options.queries)
        .cloned()
        .collect::<Vec<_>>();
    let route_patterns = options
        .routes
        .iter()
        .enumerate()
        .map(|(index, route)| {
            let query = route.query.trim();
            if query.is_empty() {
                return Err(EngineError::invalid_argument(format!(
                    "context route {index} requires a non-empty query"
                )));
            }
            Ok(query.to_owned())
        })
        .collect::<EngineResult<Vec<_>>>()?;
    if primary_patterns.is_empty()
        && route_patterns.is_empty()
        && options.rg_options.pattern_files.is_empty()
    {
        return Err(EngineError::invalid_argument(
            "context requires a non-empty query or route",
        ));
    }
    let display_query = if !primary_patterns.is_empty() {
        primary_patterns.join(" | ")
    } else if !route_patterns.is_empty() {
        route_patterns.join(" | ")
    } else {
        options
            .rg_options
            .pattern_files
            .iter()
            .map(|path| format!("@{}", path.display()))
            .collect::<Vec<_>>()
            .join(" | ")
    };
    Ok(NormalizedRequest {
        display_query,
        patterns: primary_patterns.into_iter().chain(route_patterns).collect(),
    })
}

fn context_from_lexical(
    query: String,
    reply: LexicalSearchReply,
    enrichment: Option<StructureEnrichmentResult>,
    use_entity_ranges: bool,
) -> ContextResult {
    let convert = |item| context_item(item, use_entity_ranges);
    let (items, structure): (Vec<_>, _) = match enrichment {
        Some(enrichment) => (
            enrichment.items.into_iter().map(convert).collect(),
            Some(enrichment.diagnostics),
        ),
        None => (
            lexical_matches_without_structure(reply.matches)
                .map(convert)
                .collect(),
            None,
        ),
    };
    let hits_returned = items.len();
    let empty_reason = (hits_returned == 0).then_some({
        if !reply.diagnostics.missing_paths.is_empty()
            && reply.diagnostics.searched_paths.is_empty()
        {
            EmptyReason::NoSearchableFiles
        } else {
            EmptyReason::NoMatches
        }
    });
    ContextResult {
        freshness: None,
        background_refresh: None,
        indexing: None,
        query,
        root: reply.root,
        source: ContextSource::Rg,
        coverage: match reply.coverage {
            LexicalCoverage::Exhaustive => ContextCoverage::RgExhaustive,
            LexicalCoverage::Truncated => ContextCoverage::RgTruncated,
        },
        workspace_index: None,
        items,
        group_results: Vec::new(),
        stage_traces: Vec::new(),
        diagnostics: ContextDiagnostics {
            empty_reason,
            index: None,
            rg: Some(RgDiagnostics {
                unindexed_files: Vec::new(),
                index_warnings: Vec::new(),
                backend: reply.diagnostics.backend,
                command: reply.diagnostics.command,
                args: reply.diagnostics.args,
                ignored_directories: reply.diagnostics.ignored_directories,
                missing_paths: reply.diagnostics.missing_paths,
                searched_paths: reply.diagnostics.searched_paths,
                limit: reply.diagnostics.limit,
                truncated: reply.diagnostics.truncated,
            }),
            structure,
            timings: Vec::new(),
        },
    }
}

fn context_item(enriched: EnrichedLexicalMatch, use_entity_ranges: bool) -> ContextItem {
    let EnrichedLexicalMatch {
        mut matched,
        container,
    } = enriched;
    let rank = matched.rank;
    let range = matched.range.into();
    let excerpt_range = matched.excerpt_range.map(Into::into);
    let content_range = matched.content_range.into();
    let match_ranges = std::mem::take(&mut matched.match_ranges)
        .into_iter()
        .map(Into::into)
        .collect();
    let (absolute_path, relative_path, content) = matched.into_paths_and_content();
    ContextItem {
        kind: ContextItemKind::LexicalMatch,
        rank,
        absolute_path,
        relative_path,
        range,
        excerpt_range,
        content_range,
        match_ranges,
        content,
        outline: None,
        content_windows: Vec::new(),
        pdf_boxes: Vec::new(),
        source_page_spans: Vec::new(),
        media: Vec::new(),
        retrieval_evidence: Vec::new(),
        embedding_truncated: false,
        content_role: Some(ContextContentRole::Source),
        status: ContextItemStatus::Fresh,
        score: None,
        matched_by: MatchedBy::Lexical,
        metadata: container
            .as_ref()
            .and_then(|value| value.metadata.as_ref())
            .cloned(),
        entity_id: None,
        container: container.map(|value| ContextContainer {
            entity_id: None,
            range: if use_entity_ranges {
                value.entity_range
            } else {
                value.range
            }
            .into(),
            metadata: value.metadata,
        }),
        trace: None,
        query_groups: Vec::new(),
        selection_reason: None,
        coverage_group: None,
    }
}

#[cfg(test)]
mod tests {
    use crate::api::context::options::{ContextRoute, ContextRouteMode, RgOptions};

    use super::{ContextOptions, normalize_request};

    #[tokio::test]
    async fn shared_source_results_preserve_order_context_and_limits() {
        use crate::api::context::result::{ContentRange, ContextCoverage};

        let directory = tempfile::tempdir().expect("source directory");
        let source = "中 needle 一\r\nneedle two\r\n尾 needle";
        for path in ["a.txt", "z.txt"] {
            std::fs::write(directory.path().join(path), source).expect("source");
        }
        for threads in [1, 2] {
            for context in [0, 1] {
                for limit in [None, Some(5)] {
                    let engine = crate::ZvecGrep::new();
                    let result = engine
                        .context(ContextOptions {
                            root: Some(directory.path().to_path_buf()),
                            rg: true,
                            query: Some("needle".into()),
                            rg_paths: vec!["z.txt".into(), "a.txt".into(), "a.txt".into()],
                            limit,
                            rg_options: RgOptions {
                                threads: Some(threads),
                                before_context: context,
                                after_context: context,
                                ..RgOptions::default()
                            },
                            ..ContextOptions::default()
                        })
                        .await
                        .expect("plain results");
                    engine.close();
                    let expected = if context == 0 {
                        ["中 needle 一", "needle two", "尾 needle"]
                    } else {
                        [
                            "中 needle 一\r\nneedle two",
                            source,
                            "needle two\r\n尾 needle",
                        ]
                    };
                    assert_eq!(result.items.len(), if limit.is_some() { 3 } else { 6 });
                    assert_eq!(
                        result.coverage,
                        if limit.is_some() {
                            ContextCoverage::RgTruncated
                        } else {
                            ContextCoverage::RgExhaustive
                        }
                    );
                    for (index, item) in result.items.iter().enumerate() {
                        let path = if index < 3 { "a.txt" } else { "z.txt" };
                        assert_eq!(item.rank, index + 1);
                        assert_eq!(item.relative_path, std::path::Path::new(path));
                        assert_eq!(item.absolute_path, directory.path().join(path));
                        assert_eq!(item.content, expected[index % 3]);
                        let ContentRange::Text {
                            start_byte_offset,
                            end_byte_offset,
                            ..
                        } = item.content_range
                        else {
                            panic!("text coordinates")
                        };
                        assert_eq!(&source[start_byte_offset..end_byte_offset], item.content);
                        let ContentRange::Text {
                            start_byte_offset,
                            end_byte_offset,
                            ..
                        } = item.excerpt_range.as_ref().unwrap_or(&item.range)
                        else {
                            panic!("matched coordinates")
                        };
                        assert_eq!(&source[*start_byte_offset..*end_byte_offset], "needle");
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn plain_rg_preserves_matches_and_context_without_structure() {
        let directory = tempfile::tempdir().expect("source directory");
        std::fs::write(
            directory.path().join("source.rs"),
            "pub fn orchard() {\n    let fruit = \"needle\";\n}\n",
        )
        .expect("source file");
        let engine = crate::ZvecGrep::new();
        let options = ContextOptions {
            root: Some(directory.path().to_path_buf()),
            rg: true,
            query: Some("needle".into()),
            rg_paths: vec!["source.rs".into(), "source.rs".into()],
            rg_options: RgOptions {
                before_context: 1,
                after_context: 1,
                ..RgOptions::default()
            },
            ..ContextOptions::default()
        };
        let mut expected = super::DirectSearchService::new()
            .context_selected_files(
                options.clone(),
                options.rg_paths.clone(),
                options.rg_paths.len(),
            )
            .await
            .expect("selected-file path lookup");
        assert_eq!(expected.items.len(), 1);
        assert!(expected.items[0].container.is_some());
        for item in &mut expected.items {
            item.metadata = None;
            item.container = None;
        }
        expected.diagnostics.structure = None;
        expected.diagnostics.timings.clear();

        let options = serde_json::from_value(serde_json::to_value(options).expect("request"))
            .expect("serialized request");
        let plain = engine.context(options).await.expect("plain rg");
        assert_eq!(
            serde_json::to_value(plain).expect("plain results"),
            serde_json::to_value(expected).expect("expected matches")
        );
        engine.close();
    }

    #[tokio::test]
    async fn direct_rg_returns_plain_matches_without_index_identity() {
        use crate::api::context::result::ContentRange;

        let directory = tempfile::tempdir().expect("source directory");
        let source = "pub fn orchard() {\n    let fruit = \"needle\";\n}\n";
        std::fs::write(directory.path().join("source.rs"), source).expect("source file");
        let engine = crate::ZvecGrep::new();
        let result = engine
            .context(ContextOptions {
                root: Some(directory.path().to_path_buf()),
                rg: true,
                query: Some("needle".into()),
                ..ContextOptions::default()
            })
            .await
            .expect("direct search without an index");

        assert!(result.workspace_index.is_none());
        assert_eq!(result.items.len(), 1);
        let item = &result.items[0];
        assert_eq!(item.content_range.start_line(), Some(2));
        let ContentRange::Text {
            start_byte_offset,
            end_byte_offset,
            ..
        } = item.content_range
        else {
            panic!("source coordinates")
        };
        assert_eq!(&source[start_byte_offset..end_byte_offset], item.content);
        assert!(item.entity_id.is_none());
        assert!(item.content.contains("needle"));
        assert!(item.container.is_none());
        assert!(item.metadata.is_none());
        assert!(result.diagnostics.structure.is_none());
        assert!(result.diagnostics.timings.is_empty());
        assert!(!directory.path().join(".zvec-grep").exists());
        engine.close();
    }

    #[test]
    fn preserves_primary_patterns_and_normalizes_supplemental_routes() {
        let request = normalize_request(&ContextOptions {
            rg: true,
            query: Some(" alpha ".to_owned()),
            queries: vec![String::new(), " beta ".to_owned()],
            routes: vec![ContextRoute {
                mode: ContextRouteMode::Fts,
                query: " gamma ".to_owned(),
            }],
            ..ContextOptions::default()
        })
        .expect("normalized direct request");

        assert_eq!(request.display_query, " alpha  |  |  beta ");
        assert_eq!(request.patterns, [" alpha ", "", " beta ", "gamma"]);
    }

    #[test]
    fn accepts_pattern_files_without_inline_patterns() {
        let request = normalize_request(&ContextOptions {
            rg: true,
            rg_options: RgOptions {
                pattern_files: vec!["patterns.txt".into(), "more.txt".into()],
                ..RgOptions::default()
            },
            ..ContextOptions::default()
        })
        .expect("pattern files supply patterns");

        assert!(request.patterns.is_empty());
        assert_eq!(request.display_query, "@patterns.txt | @more.txt");
        assert!(
            normalize_request(&ContextOptions {
                rg: true,
                ..ContextOptions::default()
            })
            .is_err()
        );
    }

    #[test]
    fn accepts_routes_as_patterns_and_rejects_empty_routes() {
        let mut options = ContextOptions {
            rg: true,
            routes: vec![ContextRoute {
                mode: ContextRouteMode::Vector,
                query: " needle ".to_owned(),
            }],
            ..ContextOptions::default()
        };
        let request = normalize_request(&options).expect("route supplies a pattern");
        assert_eq!(request.display_query, "needle");
        assert_eq!(request.patterns, ["needle"]);

        options.routes[0].query = " \n ".to_owned();
        assert!(normalize_request(&options).is_err());
    }
}
