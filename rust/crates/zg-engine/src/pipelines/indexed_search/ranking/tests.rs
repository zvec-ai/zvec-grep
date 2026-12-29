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
        is_conditional: false,
        has_rust_path_override: false,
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
        .expect("entity")
        .search_projection(),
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
        nested_excerpt: None,
        covered_hits: Vec::new(),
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
        GroupSelection {
            limit,
            retain_covered_hits: false,
        },
        None,
    )
}

fn symbol_at(id: &str, rank: usize, kind: SymbolType, start: u64, end: u64) -> SearchHit {
    scored_symbol_at(id, rank, kind, start, end, 1.0)
}

fn scored_symbol_at(
    id: &str,
    rank: usize,
    kind: SymbolType,
    start: u64,
    end: u64,
    score: f64,
) -> SearchHit {
    with_range(
        hit(id, 1, "example.py", score, rank, Some(code(kind, id, None))),
        start,
        end,
    )
}

#[test]
fn a_class_replaces_its_nested_method_and_backfills_the_top_ten() {
    let mut hits = vec![
        symbol_at("Parser", 1, SymbolType::Class, 0, 100),
        symbol_at("parse", 2, SymbolType::Function, 10, 20),
    ];
    for index in 0_u16..9 {
        let start = 100 + u64::from(index) * 10;
        hits.push(symbol_at(
            &format!("other_{index}"),
            usize::from(index) + 3,
            SymbolType::Function,
            start,
            start + 10,
        ));
    }
    let out = run("behavior", hits, &QueryFilter::default(), 10);
    assert_eq!(out.len(), 10);
    assert_eq!(out[0].entity.id().as_str(), "Parser");
    assert!(out.iter().all(|hit| hit.entity.id().as_str() != "parse"));
    let last = &out[9];
    assert_eq!(last.entity.id().as_str(), "other_8");
    let trace = last.trace.as_ref().expect("trace");
    assert_eq!((trace.fusion.rank, last.rank), (11, 10));
}

#[test]
fn covered_hits_keep_their_original_shortlist_rank_and_score() {
    let function = SymbolType::Function;
    let class = SymbolType::Class;
    let hits = vec![
        symbol_at("Cache", 1, class, 0, 100),
        document("guide", 2, "guide.md", 1.0, 2),
        hit("peer", 3, "other.py", 0.9, 3, None),
        scored_symbol_at("put", 4, function, 10, 20, 0.8),
        scored_symbol_at("remove", 5, function, 30, 40, 0.7),
        scored_symbol_at("same_range", 6, class, 0, 100, 0.6),
        scored_symbol_at("below_cutoff", 7, function, 50, 60, 0.1),
    ];
    let route = ResolvedSearchRoute {
        id: "fts".into(),
        mode: ContextRouteMode::Fts,
        query: "behavior".into(),
    };
    for retain_covered_hits in [false, true] {
        let out = rank(
            hits.clone(),
            std::slice::from_ref(&route),
            &QueryFilter::default(),
            1.0,
            GroupSelection {
                limit: 6,
                retain_covered_hits,
            },
            None,
        );
        let covered = &out[0].covered_hits;
        if !retain_covered_hits {
            assert!(covered.is_empty());
            continue;
        }
        assert_eq!(covered.len(), 2);
        for (child, (name, rank, count, score)) in covered
            .iter()
            .zip([("put", 4, 1, 0.8 / 1.2), ("remove", 5, 2, 0.7 / 1.4)])
        {
            assert_eq!((child.entity.id().as_str(), child.rank), (name, rank));
            assert_eq!(child.score, score);
            let trace = child.trace.as_ref().expect("child trace");
            let ranking = trace.ranking.as_ref().expect("child ranking");
            assert_eq!(
                (ranking.rank, ranking.file_count_at_selection),
                (rank, count)
            );
            assert_eq!(ranking.score, score);
            assert!(!trace.final_selection.returned_by_limit);
            assert_eq!(trace.final_selection.cutoff_rank, 6);
        }
    }
}

#[test]
fn covered_methods_keep_their_waivers_but_do_not_block_a_backfill() {
    let function = SymbolType::Function;
    let overload = with_range(
        hit(
            "overload",
            1,
            "example.py",
            0.1,
            4,
            Some(code(function, "first", None)),
        ),
        110,
        120,
    );
    let hits = vec![
        scored_symbol_at("first", 1, function, 10, 20, 1.0),
        scored_symbol_at("second", 2, function, 30, 40, 0.95),
        scored_symbol_at("Cache", 3, SymbolType::Class, 0, 100, 0.75),
        overload,
        hit("peer", 2, "peer.rs", 0.4, 5, None),
        hit("other", 3, "other.rs", 0.39, 6, None),
    ];
    let out = rank(
        hits,
        &[ResolvedSearchRoute {
            id: "fts".into(),
            mode: ContextRouteMode::Fts,
            query: "methods in `example.py`".into(),
        }],
        &QueryFilter::default(),
        1.0,
        GroupSelection {
            limit: 3,
            retain_covered_hits: true,
        },
        None,
    );
    let ids: Vec<_> = out.iter().map(|item| item.entity.id().as_str()).collect();
    assert_eq!(ids, ["Cache", "overload", "peer"]);
    let covered = &out[0].covered_hits;
    assert_eq!(covered.len(), 2);
    assert_eq!(covered[1].entity.id().as_str(), "second");
    // Both the original second method and the backfilled overload have one
    // preceding, disjoint result in the explicitly requested file.
    for item in [&covered[1], &out[1]] {
        let trace = item
            .trace
            .as_ref()
            .expect("hit trace")
            .ranking
            .as_ref()
            .expect("ranking trace");
        assert_eq!(trace.file_count_at_selection, 1);
        assert_eq!(trace.diversity_factor, 1.0);
        assert_eq!(item.score, trace.static_score);
    }
}

#[test]
fn enclosing_preview_preserves_the_best_nested_evidence_in_source_coordinates() {
    use crate::{domain::ByteRange, pipelines::indexed_search::pipeline::SearchEvidence};

    let unpack = "def unpack(self):\r\n        return decrypt(ciphertext)";
    let longer =
        "def lookup_previous(self):\r\n        return self.cached_entries.get(self.previous_key)";
    let class = format!("class Decoder:\r\n    {longer}\r\n    {unpack}");
    let source = format!("# 前言\r\n{class}\r\n");
    let source_range = |part: &str| {
        let start = source.find(part).expect("fixture source");
        crate::utils::text_range_from_offsets(
            &source,
            &crate::utils::line_byte_offsets(&source),
            start,
            start + part.len(),
        )
        .expect("source coordinates")
    };
    let symbol = |name: &str, kind, rank, body: &str, matched: Option<&str>| {
        let metadata = Some(code(kind, name, None));
        let mut hit = hit(name, 1, "sample.py", 1.0, rank, metadata);
        let id = hit.entity.id().clone();
        let fragment = EntityFragment {
            id: FragmentId::new(&id, 0),
            range: matched.map_or(Range::Full, |matched| {
                let start = body.find(matched).expect("fixture fragment") as u64;
                Range::Byte(ByteRange::new(start, start + matched.len() as u64).expect("fragment"))
            }),
        };
        hit.entity = Entity::new(
            id,
            hit.file.id(),
            Range::Text(source_range(body)),
            Content::Code(body.to_owned()),
            hit.entity.metadata().cloned(),
            vec![fragment.clone()],
        )
        .expect("fixture entity");
        hit.evidence = vec![SearchEvidence { fragment }];
        hit
    };
    let matched = "decrypt(ciphertext)";
    for (query, parent_rank, parent_fragment, child_fragment, expected) in [
        ("evidence", 3, None, Some(matched), Some(matched)),
        ("evidence", 3, Some("class Decoder"), None, Some(unpack)),
        ("evidence", 1, Some("class Decoder"), Some(matched), None),
        ("evidence", 1, None, Some(matched), Some(matched)),
        ("Decoder", 3, None, Some(matched), None),
    ] {
        let first_child = 1 + usize::from(parent_rank == 1);
        let function = SymbolType::Function;
        let candidates = vec![
            symbol("unpack", function, first_child, unpack, child_fragment),
            symbol("lookup_previous", function, first_child + 1, longer, None),
            symbol(
                "Decoder",
                SymbolType::Class,
                parent_rank,
                &class,
                parent_fragment,
            ),
        ];
        let result = run(query, candidates, &QueryFilter::default(), 3);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].entity.id().as_str(), "Decoder");
        assert_eq!(
            result[0].nested_excerpt,
            expected.map(|part| source_range(part).into())
        );
    }
}

#[test]
fn a_named_method_keeps_its_siblings_and_documents_can_fill_vacancies() {
    let hits = vec![
        symbol_at("parse", 1, SymbolType::Function, 10, 20),
        symbol_at("Parser", 2, SymbolType::Class, 0, 100),
        document("guide", 2, "guide.md", 0.9, 3),
        symbol_at("validate", 4, SymbolType::Function, 30, 40),
        document("notes", 3, "notes.md", 0.8, 5),
    ];
    for limit in [4, 10] {
        let out = run("parse", hits.clone(), &QueryFilter::default(), limit);
        assert_eq!(
            out.iter()
                .map(|hit| (hit.entity.id().as_str(), hit.rank))
                .collect::<Vec<_>>(),
            [("parse", 1), ("validate", 2), ("guide", 3), ("notes", 4)]
        );
    }
}

fn assert_extracted_selection(
    path: &str,
    format: crate::domain::FileFormat,
    source: &str,
    cases: &[(&str, &str)],
) {
    use crate::extraction::{ChunkOptions, TextSource, extract_for_indexing};

    let source = TextSource {
        relative_path: std::path::Path::new(path),
        formats: &[format],
        text: source,
    };
    let extracted = extract_for_indexing(source, ChunkOptions::default()).expect("extraction");
    let mut hits = Vec::new();
    for entity in extracted.fragments {
        let Some(EntityMetadata::Code(ref code)) = entity.metadata else {
            continue;
        };
        let Some(name) = &code.symbol_name else {
            continue;
        };
        let mut candidate = hit(name, 1, path, 1.0, hits.len() + 1, None);
        candidate.entity = Entity::new(
            candidate.entity.id().clone(),
            candidate.file.id(),
            entity.source_range,
            entity.content,
            entity.metadata,
            candidate.entity.fragments().to_vec(),
        )
        .expect("extracted symbol")
        .search_projection();
        hits.push(candidate);
    }
    assert_eq!(
        hits.len(),
        2,
        "both enclosing symbol and method are recalled"
    );
    for &(query, expected) in cases {
        let out = run(query, hits.clone(), &QueryFilter::default(), 2);
        assert_eq!(out.len(), 1, "{query}");
        assert_eq!(out[0].entity.id().as_str(), expected, "{query}");
    }
}

#[test]
fn whole_query_keeps_extracted_method_in_generic_rust_impl() {
    assert_extracted_selection(
        "jsonc.rs",
        crate::domain::FileFormat::Rust,
        "impl<'a> Parser<'a> { fn parse(source: &'a str) {} }",
        &[
            ("Parser::parse", "parse"),
            ("Parser<'a>::parse", "parse"),
            ("Parser<'other>::parse", "Parser<'a>"),
            ("Other::parse", "Parser<'a>"),
        ],
    );
    assert_extracted_selection(
        "parser.rs",
        crate::domain::FileFormat::Rust,
        "impl Parser<fn() -> Option<bool>> { fn parse() {} }",
        &[("Parser::parse", "parse")],
    );
}

#[test]
fn whole_query_keeps_extracted_method_in_java_package() {
    assert_extracted_selection(
        "Cache.java",
        crate::domain::FileFormat::Java,
        "package example.store; class Cache { void put() {} }",
        &[
            ("example.store.Cache.put", "put"),
            ("other.Cache.put", "Cache"),
        ],
    );
}

#[test]
fn whole_query_keeps_extracted_method_with_call_parentheses() {
    assert_extracted_selection(
        "coordinates.py",
        crate::domain::FileFormat::Python,
        "class Coordinates:\n    def update(self):\n        pass\n",
        &[
            ("Coordinates.update()", "update"),
            ("`Coordinates.update()`", "update"),
            ("how does Coordinates.update() work", "Coordinates"),
        ],
    );
}

fn extracted_php_namespace_hits() -> Vec<SearchHit> {
    use crate::extraction::{ChunkOptions, TextSource, extract_for_indexing};

    let php_source = "<?php\nnamespace App {\nclass Cache {\n    public static function lookup() { return 1; }\n}\n}\n";
    let extracted = extract_for_indexing(
        TextSource {
            relative_path: std::path::Path::new("src/service.php"),
            formats: &[crate::domain::FileFormat::Php],
            text: php_source,
        },
        ChunkOptions::default(),
    )
    .expect("PHP extraction");
    let mut extracted_hits = Vec::new();
    for entity in extracted.fragments {
        let Some(EntityMetadata::Code(ref code)) = entity.metadata else {
            continue;
        };
        if !matches!(
            code.symbol_type,
            Some(SymbolType::Class | SymbolType::Function)
        ) {
            continue;
        }
        let Some(name) = &code.symbol_name else {
            continue;
        };
        let mut candidate = hit(
            name,
            1,
            "src/service.php",
            1.0,
            extracted_hits.len() + 1,
            None,
        );
        candidate.entity = Entity::new(
            candidate.entity.id().clone(),
            candidate.file.id(),
            entity.source_range,
            entity.content,
            entity.metadata,
            candidate.entity.fragments().to_vec(),
        )
        .expect("extracted PHP symbol")
        .search_projection();
        extracted_hits.push(candidate);
    }
    assert_eq!(
        extracted_hits.len(),
        2,
        "Cache and lookup must be extracted"
    );
    extracted_hits
}

#[test]
fn whole_query_keeps_extracted_method_in_php_namespace() {
    let extracted_hits = extracted_php_namespace_hits();
    for (query, expected) in [
        (r"App\Cache::lookup()", "lookup"),
        (r"\App\Cache::lookup()", "lookup"),
        (r"`App\Cache::lookup()`", "lookup"),
        (r"App\Cache::lookup", "lookup"),
        (r"Other\Cache::lookup()", "Cache"),
    ] {
        let out = run(query, extracted_hits.clone(), &QueryFilter::default(), 2);
        assert_eq!(out.len(), 1, "{query}");
        assert_eq!(out[0].entity.id().as_str(), expected, "{query}");
    }
}

#[test]
fn direct_php_namespace_query_decays_enclosing_class() {
    let extracted_hits = extracted_php_namespace_hits();
    let mut method = extracted_hits
        .iter()
        .find(|h| h.entity.id().as_str() == "lookup")
        .expect("lookup")
        .clone();
    method.score = 1.0;
    method.rank = 1;
    let mut class = extracted_hits
        .iter()
        .find(|h| h.entity.id().as_str() == "Cache")
        .expect("Cache")
        .clone();
    class.score = 0.90;
    class.rank = 2;
    let client = with_range(
        hit(
            "invoke",
            2,
            "src/client.php",
            0.85,
            3,
            Some(code(SymbolType::Function, "invoke", None)),
        ),
        0,
        80,
    );
    for query_text in [r"App\Cache::lookup()", r"\App\Cache::lookup()"] {
        let out = run(
            query_text,
            vec![method.clone(), class.clone(), client.clone()],
            &QueryFilter::default(),
            2,
        );
        let ids: Vec<_> = out.iter().map(|h| h.entity.id().as_str()).collect();
        assert_eq!(ids, ["lookup", "invoke"], "{query_text}");

        let routes = [ResolvedSearchRoute {
            id: "fts".into(),
            mode: ContextRouteMode::Fts,
            query: query_text.into(),
        }];
        let (query, mut scored) = score_code(
            vec![method.clone(), class.clone(), client.clone()],
            &routes,
            &QueryFilter::default(),
            1.0,
            Policy::CURRENT,
        );
        for item in &mut scored {
            item.reset_selection();
        }
        let mut counts = HashMap::new();
        let first = take_best(&mut scored, &mut counts, false, &query).expect("first pick");
        assert_eq!(first.hit.entity.id().as_str(), "lookup", "{query_text}");
        let parent = scored
            .iter()
            .find(|item| item.hit.entity.id().as_str() == "Cache")
            .expect("Cache remaining");
        assert_eq!(parent.file_divisor, 1.2, "{query_text}");
    }
}

#[test]
fn a_broader_query_keeps_the_enclosing_source_only_if_it_earned_a_slot() {
    let hits = vec![
        symbol_at("from_index", 1, SymbolType::Function, 10, 20),
        symbol_at("Coordinates", 2, SymbolType::Class, 0, 100),
        symbol_at("materialize", 3, SymbolType::Function, 100, 120),
    ];
    let query = "how does from_index handle conversion";
    let filter = QueryFilter::default();
    let top_one = run(query, hits.clone(), &filter, 1);
    assert_eq!(top_one[0].entity.id().as_str(), "from_index");

    let out = run(query, hits, &filter, 2);
    assert_eq!(
        out.iter()
            .map(|hit| hit.entity.id().as_str())
            .collect::<Vec<_>>(),
        ["Coordinates", "materialize"]
    );
    assert_eq!(out[0].trace.as_ref().expect("trace").fusion.rank, 2);
}

#[test]
fn enclosing_class_ranks_with_its_strongest_covered_method_after_file_decay() {
    let function = SymbolType::Function;
    let hits = vec![
        symbol_at("standalone", 1, function, 100, 120),
        scored_symbol_at("parse", 2, function, 10, 20, 0.90),
        hit("peer", 2, "other.py", 0.55, 3, None),
        scored_symbol_at("validate", 4, function, 30, 40, 0.70),
        scored_symbol_at("Parser", 5, SymbolType::Class, 0, 100, 0.45),
    ];
    let out = run("behavior", hits, &QueryFilter::default(), 5);
    let names: Vec<_> = out.iter().map(|hit| hit.entity.id().as_str()).collect();
    assert_eq!(names, ["standalone", "Parser", "peer"]);
    let parent = &out[1];
    let trace = parent.trace.as_ref().expect("parent trace");
    let ranking = trace.ranking.as_ref().expect("parent ranking");
    assert_eq!(ranking.static_score, 0.45);
    assert_eq!(ranking.nested_score, Some(0.90));
    assert_eq!(ranking.diversity_factor, 1.0 / 1.2);
    assert_eq!(parent.score, 0.90 * ranking.diversity_factor);
    assert_eq!(ranking.score, parent.score);
}

#[test]
fn a_literal_method_keeps_its_own_score_when_its_class_scores_higher() {
    let hits = vec![
        symbol_at("Store", 1, SymbolType::Class, 0, 100),
        scored_symbol_at("get", 2, SymbolType::Function, 10, 20, 0.40),
    ];
    let out = run("get", hits, &QueryFilter::default(), 2);
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].entity.id().as_str(), "get");
    assert_eq!(out[0].score, 0.40);
    let trace = out[0].trace.as_ref().expect("method trace");
    let ranking = trace.ranking.as_ref().expect("method ranking");
    assert_eq!(ranking.nested_score, None);
}

#[test]
fn removed_methods_do_not_penalize_their_file_in_the_final_order() {
    let hits = vec![
        symbol_at("parse", 1, SymbolType::Function, 10, 20),
        symbol_at("Parser", 2, SymbolType::Class, 0, 100),
        symbol_at("standalone", 3, SymbolType::Function, 100, 120),
        hit("peer", 2, "other.py", 0.85, 4, None),
        hit("tail", 3, "third.py", 0.55, 5, None),
    ];
    // The shortlist is parse, Parser, peer, tail. Removing parse restores
    // Parser's full score and lets the backfilled standalone outrank tail.
    let out = run("behavior", hits, &QueryFilter::default(), 4);
    assert_eq!(
        out.iter()
            .map(|item| item.entity.id().as_str())
            .collect::<Vec<_>>(),
        ["Parser", "peer", "standalone", "tail"]
    );
    for (item, (rank, file_count, factor, score)) in out.iter().zip([
        (1, 0, 1.0, 1.0),
        (2, 0, 1.0, 0.85),
        (3, 1, 1.0 / 1.2, 1.0 / 1.2),
        (4, 0, 1.0, 0.55),
    ]) {
        let trace = item.trace.as_ref().expect("hit trace");
        let ranking = trace.ranking.as_ref().expect("code ranking");
        assert_eq!((item.rank, item.score), (rank, score));
        assert_eq!((ranking.rank, ranking.score), (rank, score));
        assert_eq!(ranking.file_count_at_selection, file_count);
        assert_eq!(ranking.diversity_factor, factor);
    }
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
fn fused_literal_routes_keep_the_requested_methods() {
    let routes = ["`~Widget`", "get"].map(|query| ResolvedSearchRoute {
        id: query.into(),
        mode: ContextRouteMode::Fts,
        query: query.into(),
    });
    let hits = vec![
        symbol_at("Widget", 1, SymbolType::Class, 0, 100),
        symbol_at("~Widget", 2, SymbolType::Function, 10, 20),
        symbol_at("get", 3, SymbolType::Function, 30, 40),
    ];
    let out = rank(
        hits,
        &routes,
        &QueryFilter::default(),
        1.0,
        GroupSelection {
            limit: 3,
            retain_covered_hits: false,
        },
        None,
    );
    let mut names: Vec<_> = out.iter().map(|hit| hit.entity.id().as_str()).collect();
    names.sort_unstable();
    assert_eq!(names, ["get", "~Widget"]);
}

#[test]
fn exact_routes_match_whole_stored_names_including_punctuation() {
    let destructor = code(SymbolType::Function, "~Widget", Some("ui.Widget"));
    for query in ["~Widget", "ui::Widget::~Widget", "`ui.Widget.~Widget`"] {
        assert!(
            QueryFeatures::new(query).directly_names_symbol(&destructor),
            "{query}"
        );
    }
    let overload = code(SymbolType::Function, "operator bool", Some("Widget"));
    assert!(QueryFeatures::new("Widget::operator bool").directly_names_symbol(&overload));
    let call_operator = code(SymbolType::Function, "operator()", Some("Widget"));
    for query in ["Widget::operator()", "Widget::operator()()"] {
        assert!(QueryFeatures::new(query).directly_names_symbol(&call_operator));
    }

    let queries = QueryFeatures::from_queries(&["get", "explain `~Widget`"]);
    assert!(queries.directly_names_symbol(&code(SymbolType::Function, "get", None)));
    assert!(!queries.directly_names_symbol(&destructor));
    assert!(!QueryFeatures::new("Other::~Widget").directly_names_symbol(&destructor));
    let class = code(SymbolType::Class, "Widget", None);
    assert!(!QueryFeatures::new("~Widget").directly_names_symbol(&class));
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
        0.55
    );
    assert_eq!(Roles::from_path(r"src\__tests__\foo.ts").factor(none), 0.55);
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
        0.55
    );
    filter.globs = vec!["!src/**".into()];
    assert_eq!(
        roles.factor(Roles::overrides(&QueryFeatures::default(), &filter)),
        0.55
    );
}

#[test]
fn expanded_test_paths_and_integration_test_override() {
    let none = Roles::default();
    for test_dir_path in [
        "src/testcases/Foo.java",
        "src/test_cases/Foo.java",
        "src/test-cases/Foo.java",
        "pkg/unittest/bar.py",
        "pkg/unittests/bar.py",
        "pkg/unit_tests/bar.py",
        "pkg/unit-tests/bar.py",
        "integration_test/app.dart",
        "integration_tests/api.py",
        "integration-tests/api.ts",
        "e2e-tests/checkout.ts",
        "smoke_tests/health.py",
        "regression_tests/parser.rs",
        "functional_tests/login.py",
        "acceptance_tests/order.rb",
        "contract_tests/schema.ts",
        "browser_tests/tab.cc",
        "api-tests/users.go",
        "MyAppTests/Login.swift",
        "MyAppUITests/Flow.swift",
        "UnitTests/Router.cs",
        "IntegrationTests/Order.java",
        "FunctionalTests/Checkout.cpp",
        "pkg/Foo.Test/Bar.cs",
        "pkg/Foo.Tests/Bar.cs",
        "pkg/Foo.UnitTests/Bar.cs",
        "pkg/Foo.IntegrationTests/Bar.cs",
        "pkg/Foo.FunctionalTests/Bar.cs",
        "e2e/checkout.ts",
        "__e2e__/checkout.ts",
        "__snapshots__/button.snap",
        "fuzz/fuzz_targets/decode.rs",
        "tests/TestConnection.stories.tsx",
        "pkg/testutil/mock.go",
        "pkg/testutils/mock.go",
        "pkg/test_util/mock.go",
        "pkg/test_utils/mock.go",
        "pkg/test-util/mock.go",
        "pkg/test-utils/mock.go",
        "pkg/testhelper/helper.go",
        "pkg/testhelpers/helper.go",
        "pkg/test_helper/helper.go",
        "pkg/test_helpers/helper.go",
        "pkg/test-helper/helper.go",
        "pkg/test-helpers/helper.go",
        "pkg/testdata/sample.go",
        "pkg/test_data/sample.go",
        "pkg/test-data/sample.go",
    ] {
        assert_eq!(
            Roles::from_path(test_dir_path).factor(none),
            0.55,
            "{test_dir_path}"
        );
    }

    let roles = Roles::from_path("e2e/RouterTest.java");
    for query in [
        "integration test for router",
        "integration tests for router",
        "e2e test for router",
        "e2e tests for router",
        "end-to-end test for router",
        "end-to-end tests for router",
    ] {
        let intent = QueryFeatures::new(query);
        assert_eq!(
            roles.factor(Roles::overrides(&intent, &QueryFilter::default())),
            1.0,
            "{query}"
        );
    }
}

#[test]
fn language_scoped_test_filenames() {
    let none = Roles::default();
    for test_file in [
        "src/router_tests.py",
        "src/RouterTest.java",
        "src/TestRouter.java",
        "src/RouterTests.cs",
        "src/RouterTestSuite.java",
        "src/CoreTestSuite.cpp",
        "src/Activity-test.js",
        "src/Activity-test.internal.js",
        "src/Activity-spec.ts",
        "src/Activity-spec.internal.tsx",
        "src/widget.spec.ts",
        "src/widget.spec.internal.js",
        "src/Widget.spec.lua",
        "ui/Button.stories.test.tsx",
        "ui/Button.stories.spec.tsx",
        "ui/Button.story.test.tsx",
        "src/widget-test.jsx",
        "src/widget-test.mjs",
        "src/widget-spec.cjs",
        "src/widget-test.mts",
        "src/widget-spec.cts",
        "src/login.cy.ts",
        "src/checkout.cy.jsx",
        "src/app.e2e.ts",
        "src/app.e2e.mjs",
        "src/parser_unittest.cc",
        "src/parser_unittests.cpp",
        "src/tab_browsertest.mm",
        "src/ext_apitest.cc",
        "src/ui_pixeltest.cc",
        "src/allocator-test.cpp",
        "src/allocator-test.internal.hpp",
        "src/gtest_main.cc",
        "src/lexer_unittest.c",
        "src/view_unittest.m",
        "src/node_unittest.cxx",
        "src/node_unittest.h",
        "src/OrderServiceIT.java",
        "src/OrderServiceIT.kt",
        "src/OrderServiceIT.groovy",
        "src/OrderITCase.java",
        "src/OrderITCase.kt",
        "src/OrderITCase.groovy",
        "src/RouterTestCase.java",
        "src/RouterTestCase.kt",
        "src/RouterTestCase.groovy",
        "conftest.py",
        "pkg/conftest.py",
        "pkg/parser_unittest.py",
        "pkg/parser_pytest.py",
        "pkg/pytest_plugin.py",
        "src/LoginCest.php",
        "src/router_SUITE.erl",
        "app/models/router_spec.rb",
        "src/RouterSpec.scala",
        "src/OrderSpec.groovy",
    ] {
        assert_eq!(
            Roles::from_path(test_file).factor(none),
            0.55,
            "{test_file}"
        );
    }
}

#[test]
fn non_test_paths_are_not_penalized() {
    let none = Roles::default();
    // Lowercase "test" prefixes, framework/package source dirs, Storybook stories,
    // src/main domain types, and non-code `.spec.*` docs must not be penalized.
    for production_path in [
        "src/Testify.java",
        "src/contest.rs",
        "src/contests/entry.rs",
        "src/protests/entry.rs",
        "src/testdata.rs",
        "src/testing/runner.ts",
        "packages/playwright/src/driver.ts",
        "packages/cypress/src/driver.ts",
        "packages/jest/src/runner.ts",
        "packages/vitest/src/node.ts",
        "src/fuzz/score.rs",
        "src/main/java/stats/ChiSquareTest.java",
        "src/main/scala/model/PodSpec.scala",
        "benchmarks/sort.rs",
        "benches/parse.rs",
        "ui/Button.stories.tsx",
        "ui/Button.stories.js",
        "ui/TestConnection.stories.tsx",
        "ui/ab-test.stories.tsx",
        "src/CipherSuite.java",
        "src/TlsSuite.go",
        "src/UNIT.java",
        "src/WAIT.java",
        "src/BIT.java",
        "src/IT.java",
        "src/INIT.kt",
        "src/Cest.php",
        "src/router_suite.erl",
        "src/_SUITE.erl",
        "pkg/PodSpec.go",
        "src/KeySpec.java",
        "src/RouterSpec.kt",
        "src/ToolSpec.ts",
        "src/ToolSpec.js",
        "src/RouterSpec.cs",
        "src/router_spec.py",
        "src/router_spec.rs",
        "docs/openapi-spec.yaml",
        "docs/openapi.spec.yaml",
        "config/schema-spec.json",
        "config/schema.spec.json",
        "docs/api-spec.md",
        "docs/api.spec.md",
        "docs/api.spec.html",
        "packaging/app.spec.in",
        "src/Spec.scala",
        "src/Spec.groovy",
        "src/routerspec.scala",
        "lib/spec.rb",
        "src/my-test-utils.js",
        "src/legacy.ts",
        "src/cy.ts",
        "src/e2e.ts",
    ] {
        assert_eq!(
            Roles::from_path(production_path).factor(none),
            1.0,
            "{production_path}"
        );
    }
}

#[test]
fn explicit_directory_and_source_location_paths_restore_test_prior() {
    let e2e_roles = Roles::from_path("e2e/login.ts");
    for query in [
        "loginprobe in e2e/",
        r"loginprobe in e2e\",
        "loginprobe in e2e/login.ts",
        "loginprobe in tests/",
        "loginprobe in MyAppTests/",
    ] {
        let features = QueryFeatures::new(query);
        assert_eq!(
            e2e_roles.factor(Roles::overrides(&features, &QueryFilter::default())),
            1.0,
            "{query}"
        );
    }

    let spec_roles = Roles::from_path("src/widget.spec.ts");
    for query in [
        "globprobe src/widget.spec.ts",
        "globprobe src/widget.spec.ts:2",
        "globprobe src/widget.spec.ts:2:15",
        "globprobe widget.spec.ts:42",
    ] {
        let features = QueryFeatures::new(query);
        assert_eq!(
            spec_roles.factor(Roles::overrides(&features, &QueryFilter::default())),
            1.0,
            "{query}"
        );
        assert_eq!(features.path_affinity("src/widget.spec.ts"), 1.0, "{query}");
    }

    for invalid in [
        "globprobe src/widget.spec.ts:0",
        "globprobe src/widget.spec.ts:1:2:3",
        "globprobe src/widget.spec.ts::2",
        "globprobe src/widget.spec.ts:abc",
    ] {
        let features = QueryFeatures::new(invalid);
        assert_eq!(
            spec_roles.factor(Roles::overrides(&features, &QueryFilter::default())),
            0.55,
            "{invalid}"
        );
    }
}

#[test]
fn equivalent_test_globs_produce_consistent_overrides_and_ranking() {
    let factor = |item: &SearchHit| {
        item.trace
            .as_ref()
            .expect("ranking trace")
            .ranking
            .as_ref()
            .expect("code ranking trace")
            .path_factor
    };
    let candidates = vec![
        hit(
            "widget",
            1,
            "src/widget.spec.ts",
            0.70,
            2,
            Some(code(SymbolType::Function, "lookupWidget", None)),
        ),
        hit(
            "example",
            2,
            "examples/sandbox.spec.ts",
            0.80,
            1,
            Some(code(SymbolType::Function, "lookupExample", None)),
        ),
    ];
    let baseline = run(
        "globprobe",
        candidates.clone(),
        &QueryFilter {
            globs: vec!["**/*.spec.js".into(), "**/*.spec.ts".into()],
            ..QueryFilter::default()
        },
        2,
    );
    assert_eq!(baseline[0].entity.id().as_str(), "widget");
    assert_eq!(factor(&baseline[0]), 1.0);
    assert_eq!(factor(&baseline[1]), 0.75);

    for equivalent in [
        vec!["**/*.spec.{js,ts}".into()],
        vec!["**/*.spec.[tj]s".into()],
        vec!["**/*.{spec,test}.{js,ts}".into()],
        vec!["**/[a-z]*.spec.{js,ts}".into()],
        vec!["**/[0-9a-z]*.spec.[tj]s".into()],
    ] {
        let out = run(
            "globprobe",
            candidates.clone(),
            &QueryFilter {
                globs: equivalent.clone(),
                ..QueryFilter::default()
            },
            2,
        );
        assert_eq!(out[0].entity.id().as_str(), "widget", "{equivalent:?}");
        assert_eq!(factor(&out[0]), 1.0, "{equivalent:?}");
        assert_eq!(factor(&out[1]), 0.75, "{equivalent:?}");
    }

    let spec_roles = Roles::from_path("src/widget.spec.ts");
    for mixed in [
        vec!["**/*.spec.{ts,yaml}".into()],
        vec!["**/[a-z]*.spec.{ts,yaml}".into()],
        vec!["**/*.spec.[!y]s".into()],
        vec!["{src,tests}/**".into()],
        vec!["**/*.spec.*".into()],
    ] {
        let filter = QueryFilter {
            globs: mixed.clone(),
            ..QueryFilter::default()
        };
        assert_eq!(
            spec_roles.factor(Roles::overrides(&QueryFeatures::default(), &filter)),
            0.55,
            "{mixed:?}"
        );
    }
}

#[test]
fn case_insensitive_globs_do_not_rely_on_camel_case_for_waivers() {
    let factor = |item: &SearchHit| {
        item.trace
            .as_ref()
            .expect("ranking trace")
            .ranking
            .as_ref()
            .expect("code ranking trace")
            .path_factor
    };
    let candidates = vec![
        hit(
            "widget",
            1,
            "src/WidgetTest.ts",
            0.70,
            2,
            Some(code(SymbolType::Function, "lookupWidget", None)),
        ),
        hit(
            "example",
            2,
            "examples/SandboxTest.ts",
            0.80,
            1,
            Some(code(SymbolType::Function, "lookupExample", None)),
        ),
    ];
    let iglob = |pattern: &str| QueryFilter {
        globs: vec![crate::domain::GlobRule {
            pattern: pattern.into(),
            case_insensitive: true,
        }],
        ..QueryFilter::default()
    };
    let upper = run("globprobe", candidates.clone(), &iglob("**/*Test.ts"), 2);
    let lower = run("globprobe", candidates.clone(), &iglob("**/*test.ts"), 2);
    assert_eq!(upper[0].entity.id(), lower[0].entity.id());
    assert_eq!(factor(&upper[0]), 0.55);
    assert_eq!(factor(&upper[1]), 0.55);
    assert_eq!(factor(&lower[0]), 0.55);
    assert_eq!(factor(&lower[1]), 0.55);

    // Case-insensitive globs using delimiter-based test rules still waive tests.
    let spec_roles = Roles::from_path("src/widget.spec.ts");
    assert_eq!(
        spec_roles.factor(Roles::overrides(
            &QueryFeatures::default(),
            &iglob("**/*.SPEC.TS")
        )),
        1.0
    );
    // Case-sensitive `--glob '**/*Test.ts'` restricts strictly to `*Test.ts`.
    let sensitive = run(
        "globprobe",
        candidates,
        &QueryFilter {
            globs: vec!["**/*Test.ts".into()],
            ..QueryFilter::default()
        },
        2,
    );
    assert_eq!(sensitive[0].entity.id().as_str(), "widget");
    assert_eq!(factor(&sensitive[0]), 1.0);
    assert_eq!(factor(&sensitive[1]), 0.75);
}

#[test]
fn exact_symbol_lookup_waives_test_penalty_only_when_unambiguous() {
    let factor = |item: &SearchHit| {
        item.trace
            .as_ref()
            .expect("ranking trace")
            .ranking
            .as_ref()
            .expect("code ranking trace")
            .path_factor
    };
    let out = run(
        "RouterTest",
        vec![
            hit(
                "prod",
                1,
                "src/main/java/shop/Router.java",
                1.0,
                1,
                Some(code(SymbolType::Class, "Router", None)),
            ),
            hit(
                "test_cls",
                2,
                "src/test/java/shop/RouterTest.java",
                0.70,
                2,
                Some(code(SymbolType::Class, "RouterTest", None)),
            ),
            hit(
                "test_helper",
                3,
                "src/test/java/shop/OtherTest.java",
                0.65,
                3,
                Some(code(SymbolType::Class, "OtherTest", None)),
            ),
        ],
        &QueryFilter::default(),
        3,
    );
    assert_eq!(out[0].entity.id().as_str(), "test_cls");
    assert_eq!(factor(&out[0]), 1.0);
    let helper = out
        .iter()
        .find(|item| item.entity.id().as_str() == "test_helper")
        .expect("other test helper hit");
    assert_eq!(factor(helper), 0.55);

    // When a non-test symbol also matches the exact query, keep the test mock penalized.
    let duplicate = run(
        "Router",
        vec![
            hit(
                "prod",
                1,
                "src/main/java/shop/Router.java",
                0.80,
                2,
                Some(code(SymbolType::Class, "Router", None)),
            ),
            hit(
                "test_mock",
                2,
                "src/test/java/shop/Router.java",
                0.95,
                1,
                Some(code(SymbolType::Class, "Router", None)),
            ),
        ],
        &QueryFilter::default(),
        2,
    );
    assert_eq!(duplicate[0].entity.id().as_str(), "prod");
    assert_eq!(factor(&duplicate[1]), 0.55);
}

#[test]
fn fused_exact_symbol_lookup_checks_non_test_matches_per_query() {
    let factor = |item: &SearchHit| {
        item.trace
            .as_ref()
            .expect("ranking trace")
            .ranking
            .as_ref()
            .expect("code ranking trace")
            .path_factor
    };
    // In a fused multi-query search, an unrelated production exact hit must not
    // cancel the waiver for a test symbol named by another route.
    let fused = rank(
        vec![
            hit(
                "diag",
                1,
                "src/main/java/shop/Diagnostics.java",
                1.0,
                1,
                Some(code(SymbolType::Class, "Diagnostics", None)),
            ),
            hit(
                "router",
                2,
                "src/main/java/shop/Router.java",
                0.85,
                2,
                Some(code(SymbolType::Class, "Router", None)),
            ),
            hit(
                "router_test",
                3,
                "src/test/java/shop/RouterTest.java",
                0.70,
                3,
                Some(code(SymbolType::Class, "RouterTest", None)),
            ),
        ],
        &[
            ResolvedSearchRoute {
                id: "fts0".into(),
                mode: ContextRouteMode::Fts,
                query: "RouterTest".into(),
            },
            ResolvedSearchRoute {
                id: "fts1".into(),
                mode: ContextRouteMode::Fts,
                query: "Diagnostics".into(),
            },
        ],
        &QueryFilter::default(),
        1.0,
        GroupSelection {
            limit: 3,
            retain_covered_hits: false,
        },
        None,
    );
    assert_eq!(fused[0].entity.id().as_str(), "diag");
    assert_eq!(fused[1].entity.id().as_str(), "router_test");
    assert_eq!(factor(&fused[1]), 1.0);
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
fn function_anchors_match_complete_paths_stems_and_scope_components() {
    let query = QueryFeatures::new("How does sentPacketHistory use Router.Dial?");
    assert!(query.names_function_file_or_scope(r"src\sent_packet_history.go", None, None));
    assert!(query.names_function_file_or_scope(
        "http.go",
        Some("pkg::client.Router"),
        Some("Dial")
    ));
    assert!(!query.names_function_file_or_scope(
        "sent_packet_history_test.go",
        Some("MyRouter"),
        None
    ));
    assert!(!query.names_function_file_or_scope("src/how.go", Some("router"), None));
    assert!(
        !QueryFeatures::new("how does packet history work").names_function_file_or_scope(
            "src/history.go",
            Some("packet"),
            None
        )
    );
    assert!(
        QueryFeatures::new("Semaphore").names_function_file_or_scope("semaphore.rs", None, None)
    );
    let path = QueryFeatures::new(r"Read the functions in src\dispatch.ts?");
    assert!(path.names_function_file_or_scope("project/src/dispatch.ts", None, None));
    assert!(!path.names_function_file_or_scope("project/other/dispatch.ts", None, None));
    assert!(
        QueryFeatures::new("methods of `worker`").names_function_file_or_scope(
            "src/worker.c",
            None,
            None
        )
    );
}

#[test]
fn explicit_paths_do_not_contribute_standalone_names() {
    for literal in ["src/admin/user_service.py", r"src\admin\user_service.py"] {
        let query = QueryFeatures::new(&format!("inspect `{literal}` with OtherService"));
        assert!(query.names_function_file_or_scope(
            "project/src/admin/user_service.py",
            None,
            None
        ));
        assert!(!query.names_function_file_or_scope("src/public/user_service.py", None, None));
        assert!(!query.names_function_file_or_scope("other.py", Some("user_service"), None));
        assert!(query.names_function_file_or_scope("src/other_service.rs", None, None));
    }
}

#[test]
fn path_components_are_never_independent_targets() {
    for (literal, target, other) in [
        (
            "`./src/Third Party/Router.cpp`",
            "src/Third Party/Router.cpp",
            "legacy/Party/Router.cpp",
        ),
        (
            "./app/[userId]/route.ts",
            "app/[userId]/route.ts",
            "src/user_id.ts",
        ),
    ] {
        let query = QueryFeatures::new(&format!("inspect {literal} with OtherService"));
        assert_eq!(query.path_affinity(target), 1.0);
        assert!(query.path_affinity(other) < 1.0);
        assert!(query.names_function_file_or_scope(target, None, None));
        assert!(!query.names_function_file_or_scope(other, Some("Router"), None));
        assert!(query.names_function_file_or_scope("other_service.rs", None, None));
    }
}

#[test]
fn known_configuration_filenames_and_calls_have_distinct_targets() {
    let file = QueryFeatures::new("inspect Gateway.yaml");
    assert!(file.names_function_file_or_scope("config/Gateway.yaml", None, None));
    assert!(!file.names_function_file_or_scope("src/service.py", Some("Gateway"), None));
    let call = QueryFeatures::new("Gateway.yaml()");
    assert!(call.names_function_file_or_scope("src/service.py", Some("Gateway"), None));
    assert!(!call.names_function_file_or_scope("config/Gateway.yaml", None, None));
}

#[test]
fn php_namespace_calls_keep_the_qualified_owner() {
    for text in [r"App\BaseCharger::make()", r"\App\BaseCharger::make()"] {
        let query = QueryFeatures::new(text);
        assert!(query.names_function_file_or_scope(
            "service.php",
            Some("App::BaseCharger"),
            Some("make")
        ));
        assert!(!query.names_function_file_or_scope(
            "service.php",
            Some("Other::BaseCharger"),
            Some("make")
        ));
    }
    let path = QueryFeatures::new(r".\App\BaseCharger.php");
    assert!(path.names_function_file_or_scope("App/BaseCharger.php", None, None));
    assert!(!path.names_function_file_or_scope("service.php", Some("App::BaseCharger"), None));
}

#[test]
fn quoted_identifiers_survive_comparisons() {
    for text in [
        "Compare x<lo and `Router` when x>hi",
        "Compare x < lo and `Router` when x > hi",
    ] {
        let query = QueryFeatures::new(text);
        assert!(query.names_function_file_or_scope("dispatch.rs", Some("Router"), None));
        assert!(!query.names_function_file_or_scope("compare.rs", None, None));
    }
}

#[test]
fn workspace_relative_paths_match_only_at_the_root() {
    for literal in ["./src/dispatch.py", r".\src\dispatch.py"] {
        let query = QueryFeatures::new(&format!("lookup {literal}"));
        assert!(query.names_function_file_or_scope("src/dispatch.py", None, None));
        assert!(!query.names_function_file_or_scope("legacy/src/dispatch.py", None, None));
        assert_eq!(query.path_affinity("src/dispatch.py"), 1.0);
        assert!(query.path_affinity("legacy/src/dispatch.py") < 1.0);
    }
    assert!(
        QueryFeatures::new("dispatch.py").names_function_file_or_scope(
            "legacy/src/dispatch.py",
            None,
            None
        )
    );
}

#[test]
fn fused_routes_keep_their_individual_function_targets() {
    for routes in [["Router", "lookup"], ["lookup", "Router"]] {
        let query = QueryFeatures::from_queries(&routes);
        assert!(query.names_function_file_or_scope("dispatch.rs", Some("Router"), Some("send")));
    }
    let query = QueryFeatures::from_queries(&["inspect", "Compare two files"]);
    assert!(!query.names_function_file_or_scope("compare.rs", None, None));
}

#[test]
fn grouped_arguments_do_not_anchor_unrelated_files_or_scopes() {
    let methods = QueryFeatures::new("Router::{send_packet,receive_packet}");
    assert!(methods.names_function_file_or_scope(
        "dispatch.rs",
        Some("Router"),
        Some("send_packet")
    ));
    assert!(!methods.names_function_file_or_scope(
        "src/send_packet.py",
        Some("receive_packet"),
        None
    ));
    let generic = QueryFeatures::new("Repository[dict[KeyType, UserProfile]]");
    assert!(generic.names_function_file_or_scope("backend.py", Some("Repository"), None));
    assert!(!generic.names_function_file_or_scope("user_profile.py", Some("KeyType"), None));
}

#[test]
fn nested_types_and_explicit_calls_anchor_the_correct_owner() {
    let nested = QueryFeatures::new("methods of Outer.Inner");
    assert!(nested.names_function_file_or_scope(
        "Other.java",
        Some("pkg.Outer.Inner"),
        Some("run")
    ));
    assert!(!nested.names_function_file_or_scope("Other.java", Some("pkg.Outer"), Some("run")));
    let call = QueryFeatures::new("Router::Connect()");
    assert!(call.names_function_file_or_scope("dispatch.cpp", Some("net::Router"), Some("other")));
    assert!(!call.names_function_file_or_scope("dispatch.cpp", Some("Other"), Some("Connect")));
}

#[test]
fn old_go_scopes_use_the_generic_receiver_from_the_method_signature() {
    let snapshot = serde_json::from_value(serde_json::json!({
        "repo": "go", "query": "Queue", "hits": [
            {"path": "collections.go", "start": 0, "end": 9, "symbol": "Put", "scope": "Item",
             "kind": "function", "language": "go", "signature": "func (Queue[Item]) Put()", "score": 1.0, "rank": 1},
            {"path": "collections.go", "start": 10, "end": 19, "symbol": "Take", "scope": "Item",
             "kind": "function", "language": "go", "signature": "func (q *Queue[Key, Item]) Take()", "score": 0.9, "rank": 2},
            {"path": "other.go", "start": 0, "end": 9, "score": 0.1, "rank": 3}
        ]
    })).expect("candidate snapshot");
    let method = |name, signature: &str| {
        let mut metadata = code(SymbolType::Function, name, Some("Item"));
        metadata.language = Some(crate::domain::Language::Go);
        metadata.signature = Some(signature.into());
        Some(metadata)
    };
    for (target, expected) in [("Queue", 1.0), ("Item", 1.0 / 1.2)] {
        let routes = [target, "lookup"].map(|query| ResolvedSearchRoute {
            id: query.into(),
            mode: ContextRouteMode::Fts,
            query: query.into(),
        });
        let path = "collections.go";
        let selection = GroupSelection {
            limit: 3,
            retain_covered_hits: false,
        };
        let out = rank(
            vec![
                with_range(
                    hit(
                        "put",
                        1,
                        path,
                        1.0,
                        1,
                        method("Put", "func (Queue[Item]) Put()"),
                    ),
                    0,
                    10,
                ),
                with_range(
                    hit(
                        "take",
                        1,
                        path,
                        0.9,
                        2,
                        method("Take", "func (q *Queue[Key, Item]) Take()"),
                    ),
                    10,
                    20,
                ),
                hit("other", 2, "other.go", 0.1, 3, None),
            ],
            &routes,
            &QueryFilter::default(),
            1.0,
            selection,
            None,
        );
        let replay = rank(
            super::replay::snapshot_candidates(&snapshot),
            &routes,
            &QueryFilter::default(),
            1.0,
            selection,
            None,
        );
        for (hits, second_method) in [(out, "take"), (replay, "1")] {
            let trace = hits
                .iter()
                .find(|hit| hit.entity.id().as_str() == second_method)
                .and_then(|hit| hit.trace.as_ref())
                .and_then(|trace| trace.ranking.as_ref())
                .expect("second method's ranking trace");
            assert_eq!(
                (trace.file_count_at_selection, trace.diversity_factor),
                (1, expected)
            );
        }
    }
}

#[test]
fn comparisons_preserve_both_literal_paths() {
    let query = QueryFeatures::new("Compare x<limit in src/lower.rs with x>limit in src/upper.rs");
    for path in ["src/lower.rs", "src/upper.rs"] {
        assert!(query.names_function_file_or_scope(path, None, None));
        assert_eq!(query.path_affinity(path), 1.0);
    }
    assert!(!query.names_function_file_or_scope("other/lower.rs", None, None));
}

#[test]
fn source_filenames_anchor_only_the_named_file() {
    for name in ["Router.cpp", "Router.test.cpp", "User-Router.cpp"] {
        let query = QueryFeatures::new(&format!("list methods in {name}"));
        assert!(query.names_function_file_or_scope(&format!("src/{name}"), None, None));
        assert!(!query.names_function_file_or_scope("include/Router.h", Some("net::Router"), None));
        assert!(!query.names_function_file_or_scope("include/User.h", Some("User"), None));
    }
    assert!(
        QueryFeatures::new("Router.Dial").names_function_file_or_scope(
            "dispatch.go",
            Some("net::Router"),
            Some("Dial")
        )
    );
    let call = QueryFeatures::new("Router.patch()");
    assert!(call.names_function_file_or_scope("dispatch.rs", Some("net::Router"), None));
    assert!(!call.names_function_file_or_scope("dispatch.rs", Some("OtherRouter"), None));
    let file = QueryFeatures::new("Router.patch");
    assert!(file.names_function_file_or_scope("changes/Router.patch", None, None));
    assert!(!file.names_function_file_or_scope("dispatch.rs", Some("net::Router"), None));
}

#[test]
fn generic_queries_anchor_the_container_only() {
    for query in [
        "Vec<String>",
        "Vec::<String>",
        "inspect `Vec<Result<String, Error>>` methods",
    ] {
        let query = QueryFeatures::new(query);
        assert!(query.names_function_file_or_scope("collections.rs", Some("alloc::Vec<T>"), None));
        assert!(query.names_function_file_or_scope("vec.rs", None, None));
        assert!(!query.names_function_file_or_scope("string.rs", None, None));
        assert!(!query.names_function_file_or_scope("other.rs", Some("String"), None));
        assert!(!query.names_function_file_or_scope("result.rs", Some("Error"), None));
    }
    let query = QueryFeatures::new("alloc::Vec<String> and OtherType");
    assert!(query.names_function_file_or_scope("collections.rs", Some("alloc::Vec<T>"), None));
    assert!(!query.names_function_file_or_scope("vec.rs", Some("legacy::Vec<T>"), None));
    assert!(query.names_function_file_or_scope("other_type.rs", None, None));
}

#[test]
fn qualified_scopes_require_the_whole_component_suffix() {
    let query = QueryFeatures::new("methods of admin::Router");
    for scope in ["admin::Router", "pkg::admin.Router"] {
        assert!(query.names_function_file_or_scope("dispatch.rs", Some(scope), None));
    }
    for scope in ["legacy::Router", "notadmin::Router", "Router"] {
        assert!(!query.names_function_file_or_scope("router.rs", Some(scope), None));
    }
}

#[test]
fn rust_generic_scopes_match_the_type_identifier() {
    let parser = QueryFeatures::new("list methods of Parser");
    assert!(parser.names_function_file_or_scope("jsonc.rs", Some("Parser<'a>"), None));
    assert!(!parser.names_function_file_or_scope("jsonc.rs", Some("OtherParser<'a>"), None));
    assert!(!parser.names_function_file_or_scope("jsonc.rs", Some("Wrapper<ast::Parser>"), None));

    let qualified = QueryFeatures::new("methods of jsonc::Parser");
    let scope = "crate::jsonc::Parser<'a, Vec<ast::Node>>";
    assert!(qualified.names_function_file_or_scope("dispatch.rs", Some(scope), None));
    assert!(!qualified.names_function_file_or_scope(
        "dispatch.rs",
        Some("legacy::Parser<'a>"),
        None
    ));
    let scope = "Registry<fn() -> ast::Node>::jsonc::Parser<'a>";
    assert!(qualified.names_function_file_or_scope("dispatch.rs", Some(scope), None));
}

#[test]
fn leading_qualified_types_anchor_their_methods() {
    for query in [
        "Router::{connect, disconnect}",
        "Router.connect",
        "Router::connect",
    ] {
        let query = QueryFeatures::new(query);
        assert!(query.names_function_file_or_scope("dispatch.rs", Some("net::Router"), None));
    }
}

fn with_range(mut hit: SearchHit, start: u64, end: u64) -> SearchHit {
    hit.entity = Entity::new(
        hit.entity.id().clone(),
        hit.entity.file_id(),
        Range::Byte(crate::domain::ByteRange::new(start, end).expect("byte range")),
        hit.entity.content().clone(),
        hit.entity.metadata().cloned(),
        hit.entity.fragments().to_vec(),
    )
    .expect("entity with range");
    hit
}

#[test]
fn java_method_waivers_respect_the_declared_package() {
    for (package, expected) in [
        (Some("example.java.util"), 1.0),
        (Some("other.java.util"), 1.0 / 1.2),
        (Some(""), 1.0 / 1.2),
        (None, 1.0 / 1.2),
    ] {
        let method = |name| {
            let mut metadata = code(SymbolType::Function, name, Some("List"));
            metadata.package = package.map(str::to_owned);
            Some(metadata)
        };
        let out = run(
            "methods of example.java.util.List",
            vec![
                with_range(hit("add", 1, "List.java", 1.0, 1, method("add")), 0, 10),
                with_range(hit("get", 1, "List.java", 0.9, 2, method("get")), 10, 20),
                hit("other", 2, "Other.java", 0.1, 3, None),
            ],
            &QueryFilter::default(),
            3,
        );
        let trace = out
            .iter()
            .find(|hit| hit.entity.id().as_str() == "get")
            .and_then(|hit| hit.trace.as_ref())
            .and_then(|trace| trace.ranking.as_ref())
            .expect("second method's ranking trace");
        assert_eq!(trace.file_count_at_selection, 1);
        assert_eq!(trace.diversity_factor, expected, "package {package:?}");
    }
}

#[test]
fn hybrid_agreement_softens_file_decay_only_for_independent_functions() {
    let function = SymbolType::Function;
    let lead = scored_symbol_at("first", 1, function, 0, 10, 1.0);
    let mut sibling = scored_symbol_at("second", 2, function, 10, 20, 0.9);
    let other = hit("other", 2, "other.py", 0.8, 3, None);
    let filter = QueryFilter::default();
    let candidates = |hit| vec![lead.clone(), hit, other.clone()];
    for route in [MatchedBy::Fts, MatchedBy::Vector] {
        sibling.matched_by = route;
        let out = run("behavior", candidates(sibling.clone()), &filter, 2);
        assert_eq!(out[1].entity.id().as_str(), "other");
    }
    sibling.matched_by = MatchedBy::FtsAndVector;
    let out = run("behavior", candidates(sibling.clone()), &filter, 2);
    assert_eq!(out[1].entity.id().as_str(), "second");
    let ranking = out[1]
        .trace
        .as_ref()
        .and_then(|trace| trace.ranking.as_ref())
        .expect("ranking");
    assert_eq!(ranking.file_count_at_selection, 1);
    assert_eq!(ranking.diversity_factor, 1.0 / 1.1);
    assert_eq!(out[1].score, 0.9 * ranking.diversity_factor);

    let mut value = scored_symbol_at("field", 2, SymbolType::Value, 10, 20, 0.9);
    value.matched_by = MatchedBy::FtsAndVector;
    let out = run("behavior", candidates(value), &filter, 2);
    assert_eq!(out[1].entity.id().as_str(), "other");
    let out = run("inspect example.py", candidates(sibling), &filter, 2);
    assert_eq!(out[1].entity.id().as_str(), "second");
    assert_eq!(
        out[1]
            .trace
            .as_ref()
            .and_then(|t| t.ranking.as_ref())
            .expect("ranking")
            .diversity_factor,
        1.0
    );
}

#[test]
fn disjoint_hybrid_classes_keep_their_discount_after_nested_backfill() {
    let mut sibling = scored_symbol_at("Sibling", 3, SymbolType::Class, 100, 200, 0.94);
    sibling.matched_by = MatchedBy::FtsAndVector;
    let mut method = scored_symbol_at("execute", 1, SymbolType::Function, 10, 20, 1.0);
    method.matched_by = MatchedBy::FtsAndVector;
    let out = run(
        "behavior",
        vec![
            method,
            scored_symbol_at("Parent", 2, SymbolType::Class, 0, 100, 0.96),
            sibling,
            hit("other", 2, "other.py", 0.40, 4, None),
        ],
        &QueryFilter::default(),
        3,
    );
    let ids: Vec<_> = out.iter().map(|hit| hit.entity.id().as_str()).collect();
    assert_eq!(ids, ["Parent", "Sibling", "other"]);
    assert_eq!(out[0].score, 1.0);
    assert_eq!(out[1].score, 0.94 * (1.0 / 1.1));
}

#[test]
fn hybrid_conflicts_keep_full_decay_after_another_disjoint_selection() {
    let function = SymbolType::Function;
    let mut second = scored_symbol_at("second", 2, function, 20, 30, 0.99);
    second.matched_by = MatchedBy::FtsAndVector;
    let mut duplicate = with_range(
        hit(
            "duplicate",
            1,
            "example.py",
            0.95,
            3,
            Some(code(function, "first", None)),
        ),
        30,
        40,
    );
    let mut overlap = scored_symbol_at("overlap", 4, function, 5, 15, 0.94);
    duplicate.matched_by = MatchedBy::FtsAndVector;
    overlap.matched_by = MatchedBy::FtsAndVector;
    let out = run(
        "behavior",
        vec![
            scored_symbol_at("first", 1, function, 0, 10, 1.0),
            second,
            duplicate,
            overlap,
            hit("other", 2, "other.py", 0.7, 5, None),
        ],
        &QueryFilter::default(),
        5,
    );
    let ids: Vec<_> = out.iter().map(|hit| hit.entity.id().as_str()).collect();
    assert_eq!(ids, ["first", "second", "other", "duplicate", "overlap"]);
    assert_eq!(out[3].score, 0.95 * (1.0 / diversity_divisor(2)));
    assert_eq!(out[4].score, 0.94 * (1.0 / diversity_divisor(3)));
}

#[test]
fn value_selection_preserves_the_previous_hybrid_divisor() {
    let mut target = scored_symbol_at("target", 3, SymbolType::Function, 20, 30, 0.85);
    target.matched_by = MatchedBy::FtsAndVector;
    let out = run(
        "behavior",
        vec![
            scored_symbol_at("lead", 1, SymbolType::Function, 0, 10, 1.0),
            scored_symbol_at("field", 2, SymbolType::Value, 10, 20, 0.98),
            target,
            hit("peer", 2, "other.py", 0.75, 4, None),
        ],
        &QueryFilter::default(),
        3,
    );
    assert_eq!(out[1].entity.id().as_str(), "field");
    assert_eq!(out[2].entity.id().as_str(), "target");
    let trace = out[2]
        .trace
        .as_ref()
        .and_then(|t| t.ranking.as_ref())
        .expect("target trace");
    assert_eq!(trace.file_count_at_selection, 2);
    assert_eq!(trace.diversity_factor, 1.0 / 1.1);
    assert_eq!(out[2].score, 0.85 * trace.diversity_factor);
}

#[test]
fn only_independent_anchored_functions_keep_their_scores() {
    let scoped = |kind, name| Some(code(kind, name, Some("net::Router")));
    let function = SymbolType::Function;
    let path = "src/dispatch.rs";
    let candidates = vec![
        with_range(
            hit("lead", 1, path, 1.0, 1, scoped(function, "first")),
            0,
            10,
        ),
        with_range(
            hit("sibling", 1, path, 0.9, 2, scoped(function, "next")),
            10,
            20,
        ),
        with_range(
            hit("overlap", 1, path, 0.85, 3, scoped(function, "nested")),
            12,
            18,
        ),
        with_range(
            hit("duplicate", 1, path, 0.84, 4, scoped(function, "first")),
            25,
            30,
        ),
        with_range(
            hit(
                "field",
                1,
                path,
                0.83,
                5,
                scoped(SymbolType::Value, "field"),
            ),
            31,
            32,
        ),
        hit(
            "unknown-range",
            1,
            path,
            0.82,
            6,
            scoped(function, "unknown"),
        ),
        with_range(hit("other-file", 2, "lib.rs", 0.8, 7, None), 0, 7),
    ];
    let out = run(
        "Router::{first, next}",
        candidates,
        &QueryFilter::default(),
        7,
    );
    let ids: Vec<_> = out.iter().map(|hit| hit.entity.id().as_str()).collect();
    assert_eq!(&ids[..3], ["lead", "sibling", "other-file"]);
    let trace = |index: usize| {
        out[index]
            .trace
            .as_ref()
            .expect("search trace")
            .ranking
            .as_ref()
            .expect("ranking trace")
    };
    assert_eq!(
        (trace(1).file_count_at_selection, trace(1).diversity_factor),
        (1, 1.0)
    );
    let field_index = ids.iter().position(|&id| id == "field");
    for (index, hit) in out.iter().enumerate().skip(3) {
        let r = trace(index);
        assert!(r.file_count_at_selection >= 2);
        // Selecting `field` (Value) earlier in the pass does not add an extra
        // decay step to a following non-Value function, which still loses its waiver.
        let expected_decay_count = if hit.entity.id().as_str() == "unknown-range"
            && field_index.is_some_and(|p| p < index)
        {
            r.file_count_at_selection - 1
        } else {
            r.file_count_at_selection
        };
        assert_eq!(
            r.diversity_factor,
            1.0 / diversity_divisor(expected_decay_count)
        );
    }
}

#[test]
fn unknown_selected_range_prevents_later_waivers() {
    let named = Some(code(SymbolType::Function, "send", None));
    let out = run(
        "inspect `dispatch.rs`",
        vec![
            hit("whole", 1, "dispatch.rs", 1.0, 1, None),
            with_range(hit("function", 1, "dispatch.rs", 0.8, 2, named), 2, 6),
            hit("other", 2, "another.rs", 0.1, 3, None),
        ],
        &QueryFilter::default(),
        3,
    );
    let r = out
        .iter()
        .find(|h| h.entity.id().as_str() == "function")
        .expect("returned function")
        .trace
        .as_ref()
        .expect("search trace")
        .ranking
        .as_ref()
        .expect("ranking trace");
    assert_eq!(
        (r.file_count_at_selection, r.diversity_factor),
        (1, 1.0 / 1.2)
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
        GroupSelection {
            limit: 3,
            retain_covered_hits: false,
        },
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
        GroupSelection {
            limit: 3,
            retain_covered_hits: false,
        },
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

#[test]
fn lexical_matcher_matches_inflections_and_weights_rare_terms_higher() {
    let query = QueryFeatures::new("how does compressed cache handle ethereum headers");
    let common_a = fixture_hit(
        "common_a",
        1,
        "src/a.rs",
        0.8,
        1,
        Content::Code("fn cache_entry() { /* cache */ }".into()),
        Some(code(SymbolType::Function, "cache_entry", None)),
    );
    let common_b = fixture_hit(
        "common_b",
        2,
        "src/b.rs",
        0.8,
        2,
        Content::Code("fn caching_layer() { /* cache */ }".into()),
        Some(code(SymbolType::Function, "caching_layer", None)),
    );
    let rare = fixture_hit(
        "rare",
        3,
        "src/c.rs",
        0.8,
        3,
        Content::Code("fn compress_ethereum_header() { /* cache */ }".into()),
        Some(code(SymbolType::Function, "compress_ethereum_header", None)),
    );
    let bonuses = compute_lexical_bonuses(&[common_a, common_b, rare], &query, 0.28);
    assert!(bonuses[2] > bonuses[0]);
    assert!(bonuses[2] > bonuses[1]);
    assert!(bonuses[1] > 0.0, "inflection caching<->cache must match");
}

#[test]
fn lexical_bonus_is_halved_for_pure_fts_routes_relative_to_vector_and_hybrid() {
    let query = "how does compressed cache handle ethereum headers";
    let make_hits = || {
        vec![
            fixture_hit(
                "other",
                1,
                "src/a.rs",
                0.8,
                1,
                Content::Code("fn cache_entry() {}".into()),
                Some(code(SymbolType::Function, "cache_entry", None)),
            ),
            fixture_hit(
                "rare",
                2,
                "src/b.rs",
                0.8,
                2,
                Content::Code("fn run() { compress_ethereum_header(); }".into()),
                Some(code(SymbolType::Function, "run", None)),
            ),
        ]
    };
    let score_for = |routes: &[ResolvedSearchRoute]| {
        let (_, scored) = score_code(
            make_hits(),
            routes,
            &QueryFilter::default(),
            1.0,
            Policy::CURRENT,
        );
        scored
            .into_iter()
            .find(|item| item.hit.entity.id().as_str() == "rare")
            .expect("rare hit")
            .lexical_bonus
    };
    let fts = [ResolvedSearchRoute {
        id: "fts".into(),
        mode: ContextRouteMode::Fts,
        query: query.into(),
    }];
    let vector = [ResolvedSearchRoute {
        id: "vector".into(),
        mode: ContextRouteMode::Vector,
        query: query.into(),
    }];
    let hybrid = [fts[0].clone(), vector[0].clone()];

    let fts_bonus = score_for(&fts);
    let vector_bonus = score_for(&vector);
    let hybrid_bonus = score_for(&hybrid);
    assert!(fts_bonus > 0.0);
    assert!((vector_bonus - 2.0 * fts_bonus).abs() < 1e-12);
    assert!((hybrid_bonus - vector_bonus).abs() < 1e-12);
}

#[test]
fn behavioral_queries_apply_value_prior_unless_requesting_values() {
    let make_hits = || {
        vec![
            hit(
                "val",
                1,
                "src/a.rs",
                0.9,
                1,
                Some(code(SymbolType::Value, "alpha", None)),
            ),
            hit(
                "func",
                2,
                "src/b.rs",
                0.85,
                2,
                Some(code(SymbolType::Function, "beta", None)),
            ),
        ]
    };
    let behavioral = run(
        "how retry backoff handles jitter",
        make_hits(),
        &QueryFilter::default(),
        2,
    );
    assert_eq!(behavioral[0].entity.id().as_str(), "func");
    let val_trace = behavioral[1]
        .trace
        .as_ref()
        .and_then(|t| t.ranking.as_ref())
        .expect("val trace");
    assert!((val_trace.static_score - 0.9 * Policy::CURRENT.value_prior).abs() < 1e-12);

    let explicit_constant = run(
        "retry backoff jitter constant",
        make_hits(),
        &QueryFilter::default(),
        2,
    );
    assert_eq!(explicit_constant[0].entity.id().as_str(), "val");
}

#[test]
fn file_support_mutually_rewards_independent_peers_with_lexical_evidence() {
    let make_fn = |id: &str, rank: usize, start: u64, body: &str| {
        with_range(
            fixture_hit(
                id,
                1,
                "src/pipeline.rs",
                0.8,
                rank,
                Content::Code(body.into()),
                Some(code(SymbolType::Function, id, None)),
            ),
            start,
            start + 40,
        )
    };
    let hits = vec![
        make_fn(
            "first_op",
            1,
            0,
            "fn first_op() { parse_header_checksum(); }",
        ),
        make_fn(
            "second_op",
            2,
            100,
            "fn second_op() { parse_header_checksum(); }",
        ),
        fixture_hit(
            "noise",
            2,
            "src/other.rs",
            0.8,
            3,
            Content::Code("fn unrelated() {}".into()),
            Some(code(SymbolType::Function, "unrelated", None)),
        ),
    ];
    let routes = [ResolvedSearchRoute {
        id: "vector".into(),
        mode: ContextRouteMode::Vector,
        query: "how header checksum parsing works".into(),
    }];
    let (_, scored) = score_code(hits, &routes, &QueryFilter::default(), 1.0, Policy::CURRENT);
    for id in ["first_op", "second_op"] {
        let item = scored
            .iter()
            .find(|s| s.hit.entity.id().as_str() == id)
            .expect("peer hit");
        assert_eq!(item.symbol_bonus, 0.0);
        assert_eq!(item.path_bonus, 0.0);
        assert!(item.lexical_bonus >= 0.08);
        assert_eq!(item.support_count, 1);
        assert!(item.support_bonus > 0.0);
    }
}

#[test]
fn weak_name_tokens_match_inflections_and_share_half_budget_with_path() {
    let query = QueryFeatures::new("how caching headers works");
    let candidate = code(SymbolType::Function, "cache_entry", None);
    let (kind, symbol_bonus, _) = query.symbol_bonus(&candidate);
    assert_eq!(kind, "tokens");
    assert!(symbol_bonus > 0.0);

    let routes = [ResolvedSearchRoute {
        id: "fts".into(),
        mode: ContextRouteMode::Fts,
        query: "how caching headers works".into(),
    }];
    let (_, scored) = score_code(
        vec![hit("a", 1, "src/cache.rs", 0.8, 1, Some(candidate))],
        &routes,
        &QueryFilter::default(),
        1.0,
        Policy::CURRENT,
    );
    let expected_path = (Policy::CURRENT.path_weight * query.path_affinity("src/cache.rs")
        - 0.5 * symbol_bonus)
        .max(0.0);
    assert!((scored[0].path_bonus - expected_path).abs() < 1e-12);
}

#[test]
fn piecewise_file_decay_softens_first_two_and_steepens_beyond_two() {
    assert_eq!(diversity_divisor(0), 1.0);
    assert_eq!(diversity_divisor(1), 1.2);
    assert_eq!(diversity_divisor(2), 1.4);
    assert!((diversity_divisor(3) - 1.85).abs() < 1e-12);
    assert!((diversity_divisor(4) - 2.30).abs() < 1e-12);
}

#[test]
fn enclosing_parent_is_protected_from_child_file_decay() {
    let make_hits = || {
        vec![
            scored_symbol_at("child_fn", 1, SymbolType::Function, 10, 30, 1.0),
            hit("peer", 2, "other.py", 0.88, 2, None),
            scored_symbol_at("ParentClass", 3, SymbolType::Class, 0, 100, 0.90),
        ]
    };
    let out = run("behavior", make_hits(), &QueryFilter::default(), 2);
    assert_eq!(out[0].entity.id().as_str(), "ParentClass");

    // When the query directly names the child method, the parent is not exempted.
    let direct_out = run("child_fn", make_hits(), &QueryFilter::default(), 2);
    assert_eq!(direct_out[0].entity.id().as_str(), "child_fn");
    assert_eq!(direct_out[1].entity.id().as_str(), "peer");

    // Also assert the pre-deduplication state immediately after selecting `child_fn`,
    // since deduplication + backfill alone can mask a broken `!selected_direct` guard.
    for (query_text, expected_divisor, expected_score) in
        [("behavior", 1.0, 0.90), ("child_fn", 1.2, 0.90 / 1.2)]
    {
        let routes = [ResolvedSearchRoute {
            id: "fts".into(),
            mode: ContextRouteMode::Fts,
            query: query_text.into(),
        }];
        let (query, mut scored) = score_code(
            make_hits(),
            &routes,
            &QueryFilter::default(),
            1.0,
            Policy::CURRENT,
        );
        for item in &mut scored {
            item.reset_selection();
        }
        let mut counts = HashMap::new();
        let first = take_best(&mut scored, &mut counts, false, &query).expect("first pick");
        assert_eq!(first.hit.entity.id().as_str(), "child_fn");
        let parent = scored
            .iter()
            .find(|item| item.hit.entity.id().as_str() == "ParentClass")
            .expect("ParentClass remaining");
        assert_eq!(parent.file_divisor, expected_divisor, "{query_text}");
        assert!(
            (parent.hit.score - expected_score).abs() < 1e-12,
            "{query_text}: got {}",
            parent.hit.score
        );
    }
}

#[test]
fn selected_value_does_not_decay_non_value_definitions_in_same_file() {
    let hits = vec![
        scored_symbol_at("DEFAULT_TIMEOUT", 1, SymbolType::Value, 0, 20, 1.0),
        hit("peer", 2, "other.py", 0.85, 2, None),
        scored_symbol_at("apply_timeout", 3, SymbolType::Function, 30, 90, 0.90),
    ];
    let out = run("timeout handling", hits, &QueryFilter::default(), 3);
    let ids: Vec<_> = out.iter().map(|h| h.entity.id().as_str()).collect();
    assert_eq!(ids, ["DEFAULT_TIMEOUT", "apply_timeout", "peer"]);
    let fn_trace = out[1]
        .trace
        .as_ref()
        .and_then(|t| t.ranking.as_ref())
        .expect("function trace");
    assert_eq!(fn_trace.file_count_at_selection, 1);
    assert_eq!(fn_trace.diversity_factor, 1.0);
}

#[test]
fn backfill_reorders_survivors_before_scoring_candidates() {
    let mut hybrid_fn = scored_symbol_at("hybrid_fn", 4, SymbolType::Function, 300, 320, 0.84);
    hybrid_fn.matched_by = MatchedBy::FtsAndVector;
    let out = run(
        "behavior",
        vec![
            scored_symbol_at("child", 1, SymbolType::Function, 10, 20, 1.0),
            scored_symbol_at("val", 2, SymbolType::Value, 200, 210, 0.96),
            scored_symbol_at("Parent", 3, SymbolType::Class, 0, 100, 0.78),
            hybrid_fn,
            hit("other", 2, "other.py", 0.73, 5, None),
        ],
        &QueryFilter::default(),
        3,
    );
    let ids: Vec<_> = out.iter().map(|h| h.entity.id().as_str()).collect();
    assert_eq!(ids, ["Parent", "val", "hybrid_fn"]);
    let trace = out[2]
        .trace
        .as_ref()
        .and_then(|t| t.ranking.as_ref())
        .expect("hybrid_fn trace");
    assert_eq!(trace.file_count_at_selection, 2);
    assert_eq!(trace.diversity_factor, 1.0 / 1.1);
    assert_eq!(out[2].score, 0.84 * trace.diversity_factor);
}

#[test]
fn exempt_value_selection_still_records_conflict_for_anchored_function() {
    let scoped = |kind, name| Some(code(kind, name, Some("Bag")));
    let out = run(
        "methods of Bag",
        vec![
            with_range(
                hit(
                    "size_field",
                    1,
                    "Bag.java",
                    1.0,
                    1,
                    scoped(SymbolType::Value, "size"),
                ),
                10,
                20,
            ),
            with_range(
                hit(
                    "add",
                    1,
                    "Bag.java",
                    0.80,
                    2,
                    scoped(SymbolType::Function, "add"),
                ),
                60,
                80,
            ),
            with_range(
                hit(
                    "size_method",
                    1,
                    "Bag.java",
                    0.75,
                    3,
                    scoped(SymbolType::Function, "size"),
                ),
                30,
                50,
            ),
            hit("other", 2, "Other.java", 0.90, 4, None),
        ],
        &QueryFilter::default(),
        4,
    );
    let ids: Vec<_> = out.iter().map(|h| h.entity.id().as_str()).collect();
    assert_eq!(ids, ["size_field", "add", "other", "size_method"]);
    let add_trace = out[1]
        .trace
        .as_ref()
        .and_then(|t| t.ranking.as_ref())
        .expect("add trace");
    assert_eq!(add_trace.diversity_factor, 1.0);
    let size_trace = out[3]
        .trace
        .as_ref()
        .and_then(|t| t.ranking.as_ref())
        .expect("size_method trace");
    assert_eq!(size_trace.file_count_at_selection, 2);
    assert_eq!(size_trace.diversity_factor, 1.0 / diversity_divisor(2));
}

#[test]
fn backfill_recomputes_decay_when_intermediate_pick_reorders_file() {
    use SymbolType::{Class, Function, Value};

    let mut hits = Vec::new();
    for (id, rank, kind, start, end) in [
        ("C1", 1_u32, Function, 10, 20),
        ("C2", 2_u32, Function, 30, 40),
        ("V", 8_u32, Value, 110, 120),
        ("P", 16_u32, Class, 0, 100),
        ("S", 34_u32, Function, 130, 140),
        ("Y", 40_u32, Function, 150, 160),
        ("X", 65_u32, Function, 0, 10),
    ] {
        let score = 61.0 / (60.0 + f64::from(rank));
        let rank_idx = usize::try_from(rank).expect("rank fits usize");
        let mut h = if id == "X" {
            with_range(
                hit(
                    id,
                    2,
                    "other.py",
                    score,
                    rank_idx,
                    Some(code(kind, id, None)),
                ),
                start,
                end,
            )
        } else {
            scored_symbol_at(id, rank_idx, kind, start, end, score)
        };
        h.matched_by = MatchedBy::FtsAndVector;
        hits.push(h);
    }
    let out = run("behavior", hits, &QueryFilter::default(), 4);
    let ids: Vec<_> = out.iter().map(|h| h.entity.id().as_str()).collect();
    // P covers C1 and C2; once backfilled V moves ahead of S, the fourth slot
    // must go to X (0.488) ahead of Y (0.61 / 1.3 = 0.4692).
    assert_eq!(ids, ["P", "V", "S", "X"]);
}
