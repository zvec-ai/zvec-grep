// Neutral rules must preserve exact scores and configured factors.
#![allow(clippy::float_cmp)]

use super::*;
use crate::{
    api::context::{
        options::ContextRouteMode,
        result::{MatchedBy, SearchFinalTrace, SearchFusionTrace, SearchHitTrace},
    },
    domain::{
        CodeMetadata, Content, Entity, EntityFragment, EntityId, FileIndexStatus, FileRecord,
        FileSnapshot, FragmentId, Range, SourcePath, SymbolType,
    },
};

fn code(kind: SymbolType, name: &str, scope: Option<&str>) -> CodeMetadata {
    CodeMetadata {
        symbol_type: Some(kind),
        symbol_name: Some(name.into()),
        scope: scope.map(str::to_owned),
        signature: None,
        documentation: None,
        visibility: None,
        language: None,
        arity: None,
        is_exported: false,
        is_declaration: false,
        package: None,
        has_internal_linkage: false,
        declares_type: false,
        alias_of: None,
        object_members: Vec::new(),
        overwritten_by: None,
        exported_as: Vec::new(),
    }
}

pub(super) fn hit(
    id: &str,
    file_id: u32,
    path: &str,
    score: f64,
    rank: usize,
    metadata: Option<CodeMetadata>,
) -> SearchHit {
    fixture_hit(
        id,
        file_id,
        path,
        score,
        rank,
        Content::Code("source".into()),
        metadata,
    )
}

fn document(id: &str, file_id: u32, path: &str, score: f64, rank: usize) -> SearchHit {
    fixture_hit(
        id,
        file_id,
        path,
        score,
        rank,
        Content::Text("source".into()),
        None,
    )
}

fn fixture_hit(
    id: &str,
    file_id: u32,
    path: &str,
    score: f64,
    rank: usize,
    content: Content,
    metadata: Option<CodeMetadata>,
) -> SearchHit {
    let id = EntityId::from_string(id.to_owned());
    let fragment = EntityFragment {
        projection: None,
        id: FragmentId::new(&id, 0),
        range: Range::Full,
    };
    SearchHit {
        entity: Entity::new(
            id,
            FileId::new(file_id),
            Range::Full,
            content,
            metadata.map(EntityMetadata::Code),
            vec![fragment],
        )
        .expect("entity"),
        file: FileRecord::new(
            FileId::new(file_id),
            SourcePath::new(path).expect("path"),
            FileSnapshot {
                size_bytes: 6,
                modified_epoch_ms: Some(0),
                content_hash: Some(crate::utils::sha256_hex(b"source")),
            },
            FileIndexStatus::Indexed {
                indexed_epoch_ms: 0,
                entity_count: 1,
            },
        )
        .expect("file"),
        evidence: vec![],
        rank,
        score,
        matched_by: MatchedBy::Fts,
        trace: Some(SearchHitTrace {
            recall: vec![],
            fusion: SearchFusionTrace {
                rank,
                score,
                forced: false,
            },
            ranking: None,
            final_selection: SearchFinalTrace {
                returned_by_limit: true,
                cutoff_rank: 10,
            },
        }),
    }
}

fn run(query: &str, hits: Vec<SearchHit>, filter: &QueryFilter, limit: usize) -> Vec<SearchHit> {
    rank(
        hits,
        &[ResolvedSearchRoute {
            id: "fts".into(),
            mode: ContextRouteMode::Fts,
            query: query.into(),
        }],
        filter,
        1.0,
        limit,
        None,
    )
}

fn extracted_hits(text: &str) -> Vec<SearchHit> {
    use crate::domain::FileFormat;
    use crate::extraction::{ChunkOptions, TextSource, extract_for_indexing};
    use crate::pipelines::indexed_search::pipeline::SearchEvidence;
    let source = TextSource {
        relative_path: SourcePath::new("codec.py").expect("path"),
        formats: vec![FileFormat::Python],
        text: text.into(),
    };
    let entities = extract_for_indexing(&source, ChunkOptions::default())
        .expect("extract")
        .fragments;
    entities
        .into_iter()
        .enumerate()
        .map(|(i, entity)| {
            let mut hit = fixture_hit(
                "symbol",
                1,
                "codec.py",
                0.5,
                i + 1,
                entity.content.clone(),
                None,
            );
            let Range::Text(origin) = entity.source_range else {
                panic!("source location")
            };
            let id =
                EntityId::new(hit.file.id(), &entity.content, &Range::Text(origin)).expect("id");
            let fragments: Vec<_> = entity
                .fragments
                .into_iter()
                .enumerate()
                .map(|(n, f)| EntityFragment {
                    id: FragmentId::new(&id, u32::try_from(n).expect("ordinal")),
                    range: f.range,
                    projection: f.projection,
                })
                .collect();
            hit.evidence = fragments
                .iter()
                .cloned()
                .map(|fragment| SearchEvidence { fragment })
                .collect();
            hit.entity = Entity::new(
                id,
                hit.file.id(),
                Range::Text(origin),
                entity.content,
                entity.metadata,
                fragments,
            )
            .expect("entity");
            hit
        })
        .collect()
}

#[test]
fn nested_evidence_collapses_shared_signatures_and_preserves_distinct_implementations() {
    use crate::domain::TextRange;
    let hits = extracted_hits(
        "class Codec:\n    \"\"\"persist records\"\"\"\n    def decode(self): return unpack_wire()",
    );
    let shared = run("decode", hits.clone(), &QueryFilter::default(), 10);
    assert_eq!(shared.len(), 1);
    let Range::Text(span) = shared[0].entity.source_range() else {
        panic!("range")
    };
    assert_eq!(TextRange::start_line(&span), 3);
    let named_pair = run("Codec decode", hits.clone(), &QueryFilter::default(), 10);
    assert_eq!(named_pair.len(), 2);
    let separate = run("persist unpack_wire", hits, &QueryFilter::default(), 10);
    assert_eq!(separate.len(), 2);
}

#[test]
fn projected_owner_needs_two_members_and_yields_to_a_named_member() {
    let hits = extracted_hits(
        "class Codec:\n    def read(self): return unpack_wire_v3()\n    def write(self): return 2",
    );
    let owner = hits[0].entity.id().clone();
    let bonus = |query, hits| {
        run(query, hits, &QueryFilter::default(), 10)
            .into_iter()
            .find(|h| h.entity.id() == &owner)
            .and_then(|h| h.trace?.ranking)
            .map_or(0.0, |trace| trace.member_support_bonus)
    };
    assert_eq!(bonus("binary record persistence", hits.clone()), 0.25);
    assert_eq!(bonus("binary record persistence", hits[..2].to_vec()), 0.0);
    assert_eq!(
        bonus(
            "binary record persistence",
            vec![hits[0].clone(), hits[1].clone(), hits[1].clone()]
        ),
        0.0
    );
    assert_eq!(bonus("explain `write` persistence", hits.clone()), 0.0);
    assert_eq!(
        bonus("Which function calls unpack_wire_v3?", hits.clone()),
        0.0
    );
    assert_eq!(
        bonus("Which function calls unpack_wire?", hits.clone()),
        0.25
    );
    assert_eq!(bonus("persistence", hits), 0.0);
}

#[test]
fn documents_keep_fusion_order_and_scores_across_paths_and_repeated_files() {
    let candidates = vec![
        document("intro", 1, "tests/guide.md", 0.016, 1),
        document("details", 1, "tests/guide.md", 0.015, 2),
        document("notes", 2, "widget.txt", 0.014, 3),
    ];
    let out = run("widget", candidates, &QueryFilter::default(), 2);
    assert_eq!(out.len(), 2);
    for (hit, (id, rank, score)) in out.iter().zip([("intro", 1, 0.016), ("details", 2, 0.015)]) {
        assert_eq!(hit.entity.id().as_str(), id);
        assert_eq!((hit.rank, hit.score), (rank, score));
        let trace = hit.trace.as_ref().expect("trace");
        assert_eq!((trace.fusion.rank, trace.fusion.score), (rank, score));
        assert!(trace.ranking.is_none());
        assert!(trace.final_selection.returned_by_limit);
        assert_eq!(trace.final_selection.cutoff_rank, 2);
    }
}

#[test]
fn stronger_recall_relaxes_only_the_test_path_prior() {
    let plain = Roles::from_path("tests/roundtrip.py");
    let mixed = Roles::from_path("vendor/tests/roundtrip.py");
    let overrides = Roles::default();
    assert_eq!(plain.recall_factor(overrides, 0.0), 0.65);
    assert_eq!(plain.recall_factor(overrides, 1.0), 1.0);
    assert!(plain.recall_factor(overrides, 0.5) < plain.recall_factor(overrides, 0.9));
    assert_eq!(mixed.recall_factor(overrides, 1.0), 0.60);
}

#[test]
fn two_route_support_discounts_only_disjoint_same_file_selections() {
    let mut hits = extracted_hits(
        "class Codec:\n    def unpack(self): return 1\n    def save(self): return 2",
    );
    let first = hits[1]
        .entity
        .source_range()
        .byte_offsets()
        .expect("method span");
    let owner = hits[0]
        .entity
        .source_range()
        .byte_offsets()
        .expect("owner span");
    let file = hits[0].file.id();
    hits[2].matched_by = MatchedBy::FtsAndVector;
    let (_, mut scored) = score_code(hits, &[], &QueryFilter::default(), 1.0, Policy::CURRENT);
    scored[0].record_selection(file, first, "unpack");
    assert_eq!(scored[0].file_factor(1), 1.0 / 1.5);
    let method = &mut scored[2];
    method.record_selection(FileId::new(2), first, "unpack");
    method.record_selection(file, first, "save");
    assert_eq!(method.disjoint_selections, 0);
    method.record_selection(file, owner, "Codec");
    assert_eq!(method.file_factor(1), 1.0 / 1.5);
    method.record_selection(file, first, "unpack");
    assert_eq!(method.file_factor(2), 1.0 / 1.75);
    method.record_selection(file, (owner.1, owner.1 + 1), "open");
    assert_eq!(method.disjoint_selections, 2);
    assert_eq!(
        method.file_factor(3),
        1.0 / (1.0 + FILE_DECAY * (3.0 - (2.0 - 2.0 / 3.0)))
    );
    let mut one_sided = method.hit.clone();
    one_sided.matched_by = MatchedBy::Fts;
    let routes =
        [ContextRouteMode::Fts, ContextRouteMode::Vector].map(|mode| ResolvedSearchRoute {
            mode,
            id: format!("{mode:?}"),
            query: "record persistence methods".into(),
        });
    for (requested, expected) in [(&routes[..1], 0.25), (&routes[..], 0.0)] {
        let (_, mut pool) = score_code(
            vec![one_sided.clone()],
            requested,
            &QueryFilter::default(),
            1.0,
            Policy::CURRENT,
        );
        pool[0].record_selection(file, first, "unpack");
        assert_eq!(
            pool[0].file_factor(1),
            1.0 / (1.0 + FILE_DECAY * (1.0 - 0.5 * expected))
        );
    }
}

#[test]
fn mixed_results_promote_a_definition_from_below_cutoff_into_a_code_position() {
    let candidates = vec![
        document("guide", 1, "tests/guide.md", 1.0, 1),
        hit("usage", 2, "src/client.rs", 0.95, 2, None),
        document("notes", 3, "notes.txt", 0.9, 3),
        hit(
            "definition",
            4,
            "src/lib.rs",
            0.8,
            4,
            Some(code(SymbolType::Function, "loadWidget", None)),
        ),
    ];
    let out = run("loadWidget", candidates.clone(), &QueryFilter::default(), 3);
    assert_eq!(
        out.iter()
            .map(|hit| (hit.entity.id().as_str(), hit.rank))
            .collect::<Vec<_>>(),
        [("guide", 1), ("definition", 2), ("notes", 3)]
    );
    for index in [0, 2] {
        assert_eq!(out[index].score, candidates[index].score);
        assert!(out[index].trace.as_ref().expect("trace").ranking.is_none());
    }
    let trace = out[1].trace.as_ref().expect("trace");
    assert_eq!((trace.fusion.rank, trace.fusion.score), (4, 0.8));
    assert_eq!(trace.ranking.as_ref().expect("code ranking").rank, 2);
    assert!(trace.final_selection.returned_by_limit);
    assert_eq!(trace.final_selection.cutoff_rank, 3);

    let out = run("loadWidget", candidates, &QueryFilter::default(), 1);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].entity.id().as_str(), "guide");
}

#[test]
fn documents_do_not_affect_code_dependency_or_diversity_factors() {
    let candidates = vec![
        hit("first", 1, "vendor/lib.rs", 1.0, 1, None),
        document("guide", 2, "docs/guide.md", 0.95, 2),
        hit("second", 1, "vendor/lib.rs", 0.9, 3, None),
    ];
    let out = run("behavior", candidates, &QueryFilter::default(), 5);
    assert_eq!(out.len(), 3);
    let trace = out[2].trace.as_ref().expect("trace");
    let ranking = trace.ranking.as_ref().expect("code ranking");
    assert_eq!(out[2].entity.id().as_str(), "second");
    assert_eq!(ranking.path_factor, 1.0);
    assert_eq!(ranking.diversity_factor, 1.0);
    assert_eq!(ranking.rank, 3);
    assert_eq!(trace.final_selection.cutoff_rank, 5);
}

#[test]
fn exact_names_and_qualified_scopes_outweigh_references() {
    let out = run(
        "Vitest",
        vec![
            hit(
                "reference",
                1,
                "plugin.ts",
                1.0,
                1,
                Some(code(SymbolType::Value, "vitest", None)),
            ),
            hit(
                "definition",
                2,
                "core.ts",
                0.9,
                2,
                Some(code(SymbolType::Class, "Vitest", None)),
            ),
        ],
        &QueryFilter::default(),
        1,
    );
    assert_eq!(out[0].entity.id().as_str(), "definition");
    let trace = out[0].trace.as_ref().expect("trace");
    assert_eq!(trace.fusion.rank, 2);
    assert_eq!(trace.ranking.as_ref().expect("ranking").rank, 1);
    assert!(trace.final_selection.returned_by_limit);
    let features = QueryFeatures::new("Router.merge");
    assert_eq!(
        features
            .symbol_bonus(&code(SymbolType::Function, "merge", Some("Router")))
            .0,
        "qualified_exact"
    );
    assert_ne!(
        features
            .symbol_bonus(&code(SymbolType::Function, "merge", Some("Other")))
            .0,
        "qualified_exact"
    );
}

#[test]
fn constants_aliases_and_unicode_definitions_are_not_short_fragment_noise() {
    for (query, kind) in [
        ("MAX_CONNECTIONS", SymbolType::Value),
        ("UserId", SymbolType::Alias),
        ("查找用户", SymbolType::Function),
    ] {
        let out = run(
            query,
            vec![
                hit(
                    "unrelated",
                    1,
                    "a.rs",
                    1.0,
                    1,
                    Some(code(SymbolType::Class, "Other", None)),
                ),
                hit("target", 2, "b.rs", 0.9, 2, Some(code(kind, query, None))),
            ],
            &QueryFilter::default(),
            1,
        );
        assert_eq!(out[0].entity.id().as_str(), "target", "{query}");
    }
    assert!(
        QueryFeatures::new("constant MAX_CONNECTIONS")
            .symbol_bonus(&code(SymbolType::Value, "MAX_CONNECTIONS", None))
            .2
            > 0.0
    );
}

#[test]
fn usage_queries_and_explicit_types_control_definition_bonus() {
    let class = code(SymbolType::Class, "Reporter", None);
    let interface = code(SymbolType::Interface, "Reporter", None);
    let features = QueryFeatures::new("interface Reporter");
    assert_eq!(features.symbol_bonus(&class).2, 0.0);
    assert!(features.symbol_bonus(&interface).2 > 0.0);
    assert_eq!(
        QueryFeatures::new("callers of Reporter")
            .symbol_bonus(&class)
            .2,
        0.0
    );
    assert_eq!(
        QueryFeatures::new("谁调用 Reporter").symbol_bonus(&class).2,
        0.0
    );
    assert_eq!(
        QueryFeatures::new("get")
            .symbol_bonus(&code(SymbolType::Function, "get", None))
            .1,
        0.0
    );
    assert_eq!(
        QueryFeatures::new("standard type Reporter implementations")
            .symbol_bonus(&interface)
            .2,
        0.0
    );
}

#[test]
fn name_tokens_split_camel_case_without_counting_query_repetition() {
    let metadata = code(SymbolType::Function, "createHTTPServer", None);
    let a = QueryFeatures::new("create http server").symbol_bonus(&metadata);
    let b = QueryFeatures::new("server create create http").symbol_bonus(&metadata);
    assert_eq!(a, b);
    assert_eq!(a.0, "tokens");
    assert!(a.1 > 0.0);
}

#[test]
fn paths_use_components_and_do_not_stack_penalties() {
    let none = Roles::default();
    for path in [
        "contest/latest.ts",
        "src/vendor_service.rs",
        "src/testing/runner.ts",
        "dist/index.ts",
        "types/index.d.ts",
    ] {
        assert_eq!(Roles::from_path(path).factor(none), 1.0, "{path}");
    }
    assert_eq!(
        Roles::from_path("vendor/tests/fixtures/foo.test.ts").factor(none),
        0.60
    );
    assert_eq!(Roles::from_path(r"src\__tests__\foo.ts").factor(none), 0.65);
    assert_eq!(
        Roles::from_path("THIRD_PARTY/lib/index.ts").factor(none),
        0.60
    );
    assert_eq!(
        Roles::from_path("types/index.generated.ts").factor(none),
        0.55
    );
}

#[test]
fn explicit_test_intent_and_narrow_filters_restore_path_prior() {
    let roles = Roles::from_path("tests/foo.test.ts");
    let features = QueryFeatures::new("unit tests for foo");
    assert_eq!(
        roles.factor(Roles::overrides(&features, &QueryFilter::default())),
        1.0
    );
    assert!(!QueryFeatures::new("test reporter interface").tests);
    assert!(!QueryFeatures::new("dependency injection container").dependencies);
    for query in ["tests/foo.ts", "foo.test.ts", r"tests\foo.ts"] {
        assert_eq!(
            roles.factor(Roles::overrides(
                &QueryFeatures::new(query),
                &QueryFilter::default()
            )),
            1.0
        );
    }

    let mut filter = QueryFilter {
        globs: vec!["tests/**".into()],
        ..QueryFilter::default()
    };
    assert_eq!(
        roles.factor(Roles::overrides(&QueryFeatures::default(), &filter)),
        1.0
    );
    filter.globs.push("src/**".into());
    assert_eq!(
        roles.factor(Roles::overrides(&QueryFeatures::default(), &filter)),
        0.65
    );
    filter.globs = vec!["!src/**".into()];
    assert_eq!(
        roles.factor(Roles::overrides(&QueryFeatures::default(), &filter)),
        0.65
    );
}

#[test]
fn dependency_only_scope_has_no_common_penalty() {
    let out = run(
        "behavior",
        vec![hit("a", 1, "vendor/lib.rs", 0.8, 1, None)],
        &QueryFilter::default(),
        1,
    );
    assert_eq!(out[0].score, 0.8);
    let out = run(
        "vendor behavior",
        vec![
            hit("a", 1, "vendor/lib.rs", 0.8, 1, None),
            hit("b", 2, "src/lib.rs", 0.7, 2, None),
        ],
        &QueryFilter::default(),
        1,
    );
    assert_eq!(out[0].entity.id().as_str(), "a");
}

#[test]
fn diversity_uses_selected_files_and_keeps_complementary_results() {
    let candidates = vec![
        hit("a", 1, "src/a.rs", 1.0, 1, None),
        hit("b", 1, "src/a.rs", 0.95, 2, None),
        hit("c", 2, "src/b.rs", 0.8, 3, None),
    ];
    let out = run("behavior", candidates.clone(), &QueryFilter::default(), 3);
    assert_eq!(
        out.iter()
            .map(|h| h.entity.id().as_str())
            .collect::<Vec<_>>(),
        ["a", "c", "b"]
    );
    let second = out[1]
        .trace
        .as_ref()
        .expect("trace")
        .ranking
        .as_ref()
        .expect("ranking");
    assert_eq!(second.file_count_at_selection, 0);
    let out = run(
        "behavior",
        candidates[..2].to_vec(),
        &QueryFilter::default(),
        2,
    );
    assert_eq!(out[1].score, 0.95);
}

#[test]
fn ties_and_missing_metadata_are_stable_and_trace_is_optional() {
    let mut candidates = vec![
        hit("b", 1, "a.rs", 0.8, 1, None),
        hit("a", 2, "b.rs", 0.8, 1, None),
    ];
    for h in &mut candidates {
        h.trace = None;
    }
    for _ in 0..2 {
        let out = run("behavior", candidates.clone(), &QueryFilter::default(), 2);
        assert_eq!(out[0].entity.id().as_str(), "a");
        assert!(out.iter().all(|h| h.trace.is_none()));
        candidates.reverse();
    }
    assert!(run("behavior", candidates, &QueryFilter::default(), 0).is_empty());
}

#[test]
fn natural_language_paths_outweigh_an_incidental_property() {
    let out = run(
        "watcher for file changes in watch mode",
        vec![
            hit(
                "property",
                1,
                "src/config.ts",
                0.78,
                1,
                Some(code(SymbolType::Value, "watch", None)),
            ),
            hit(
                "implementation",
                2,
                "src/watcher.ts",
                0.80,
                2,
                Some(code(SymbolType::Function, "processChanges", None)),
            ),
        ],
        &QueryFilter::default(),
        1,
    );
    assert_eq!(out[0].entity.id().as_str(), "implementation");
}

#[test]
fn weak_property_match_does_not_beat_a_more_specific_function() {
    let out = run(
        "how watch handles scheduled execution",
        vec![
            hit(
                "property",
                1,
                "src/a.ts",
                0.80,
                1,
                Some(code(SymbolType::Value, "watch", None)),
            ),
            hit(
                "implementation",
                2,
                "src/b.ts",
                0.80,
                2,
                Some(code(SymbolType::Function, "handleWatch", None)),
            ),
        ],
        &QueryFilter::default(),
        1,
    );
    assert_eq!(out[0].entity.id().as_str(), "implementation");
}

#[test]
fn pure_symbol_definition_can_recover_from_a_low_fusion_rank() {
    let out = run(
        "WidgetManager",
        vec![
            hit(
                "reference",
                1,
                "src/plugin.ts",
                1.0,
                1,
                Some(code(SymbolType::Value, "widgetManager", None)),
            ),
            hit(
                "definition",
                2,
                "src/core.ts",
                0.45,
                30,
                Some(code(SymbolType::Class, "WidgetManager", None)),
            ),
        ],
        &QueryFilter::default(),
        1,
    );
    assert_eq!(out[0].entity.id().as_str(), "definition");
}

#[test]
fn path_affinity_respects_components_and_portable_separators() {
    let query = QueryFeatures::new("HTTP request handler");
    assert!(
        query.path_affinity("adapters/node-http/requestHandler.ts")
            > query.path_affinity("src/config.ts")
    );
    assert_eq!(
        query.path_affinity("adapters/node-http/requestHandler.ts"),
        query.path_affinity(r"adapters\node-http\requestHandler.ts")
    );
    assert_eq!(
        QueryFeatures::new("src index main").path_affinity("src/index.ts"),
        0.0
    );
    assert_eq!(
        QueryFeatures::new("watcher.ts").path_affinity("src/watcher.ts"),
        1.0
    );
    assert_ne!(
        QueryFeatures::new("watcher.ts").path_affinity("src/otherwatcher.ts"),
        1.0
    );
}

#[test]
fn file_support_requires_independent_definitions_and_is_bounded() {
    let mut candidates = vec![
        hit(
            "property",
            1,
            "a.ts",
            0.8,
            1,
            Some(code(SymbolType::Value, "parse", None)),
        ),
        hit(
            "definition",
            2,
            "b.ts",
            0.75,
            2,
            Some(code(SymbolType::Function, "parseRequest", None)),
        ),
        hit(
            "helper",
            2,
            "b.ts",
            0.7,
            3,
            Some(code(SymbolType::Function, "readBody", None)),
        ),
    ];
    for (index, candidate) in candidates.iter_mut().enumerate() {
        let offset = u64::try_from(index * 100).expect("offset");
        candidate.entity = Entity::new(
            candidate.entity.id().clone(),
            candidate.entity.file_id(),
            Range::Byte(crate::domain::ByteRange::new(offset, offset + 50).expect("source range")),
            candidate.entity.content().clone(),
            candidate.entity.metadata().cloned(),
            candidate.entity.fragments().to_vec(),
        )
        .expect("entity");
    }
    let routes = [ResolvedSearchRoute {
        id: "fts".into(),
        mode: ContextRouteMode::Fts,
        query: "parse request body".into(),
    }];
    let policy = Policy {
        support_weight: 0.15,
        ..Policy::BASELINE
    };
    let out = rank_with_policy(
        candidates.clone(),
        &routes,
        &QueryFilter::default(),
        1.0,
        3,
        policy,
        None,
    );
    assert_eq!(out[0].entity.id().as_str(), "definition");
    let ranking = out[0]
        .trace
        .as_ref()
        .expect("trace")
        .ranking
        .as_ref()
        .expect("ranking");
    assert_eq!(ranking.file_support_count, 1);
    assert!(ranking.file_support_bonus > 0.0 && ranking.file_support_bonus <= 0.15);
    candidates[2].entity = Entity::new(
        candidates[2].entity.id().clone(),
        candidates[2].entity.file_id(),
        candidates[1].entity.source_range(),
        candidates[2].entity.content().clone(),
        candidates[2].entity.metadata().cloned(),
        candidates[2].entity.fragments().to_vec(),
    )
    .expect("entity");
    let out = rank_with_policy(
        candidates,
        &routes,
        &QueryFilter::default(),
        1.0,
        3,
        policy,
        None,
    );
    assert!(out.iter().all(|hit| {
        hit.trace
            .as_ref()
            .expect("trace")
            .ranking
            .as_ref()
            .expect("ranking")
            .file_support_bonus
            == 0.0
    }));
}

#[test]
fn ranking_traces_default_omitted_evidence_fields() {
    let out = run(
        "Widget",
        vec![hit(
            "a",
            1,
            "a.ts",
            1.0,
            1,
            Some(code(SymbolType::Class, "Widget", None)),
        )],
        &QueryFilter::default(),
        1,
    );
    let mut value =
        serde_json::to_value(out[0].trace.as_ref().expect("trace")).expect("trace JSON");
    let ranking = value["ranking"].as_object_mut().expect("ranking object");
    for field in ["path_bonus", "file_support_bonus", "file_support_count"] {
        ranking.remove(field);
    }
    let trace: SearchHitTrace = serde_json::from_value(value).expect("trace with omitted evidence");
    let ranking = trace.ranking.expect("ranking");
    assert_eq!(ranking.path_bonus, 0.0);
    assert_eq!(ranking.file_support_bonus, 0.0);
    assert_eq!(ranking.file_support_count, 0);
}
