//! Post-ranking sibling expansion for multi-answer queries (issue #118).
//!
//! Structural natural-language queries ("all methods that guard a nil
//! receiver") have several symmetric correct answers. Fusion is tuned to
//! surface THE best answer, so one sibling lands at rank 1 while the rest stay
//! buried below the result cut even though recall already found them — the
//! cross-tool evaluation measured the structural lane's losses as pure
//! ordering, never retrieval. Once a strong hit lands (the top-ranked unit,
//! corroborated by both recall legs), this step expands the emitted set to
//! structural siblings: recalled candidates sharing the anchor's syntactic
//! shape (`CodeMetadata::symbol_type`), each itself plausible on both legs.
//!
//! The sibling relation is deliberately shape, not declaring type: on the
//! cross-tool evaluation corpus, 46 of 47 buried graded units shared a
//! symbol type with a top-ten hit while only 7 shared a declaring type.
//! Declaring-type and codegraph-adjacency relations were measured or scoped
//! out; shape is the relation that recovers the ranked-low class. Provenance
//! note: those measurements come from the external cross-tool evaluation
//! harness this feature was developed against; they are not reproduced by
//! this repository's test suite, which verifies the expansion invariants
//! but no retrieval-quality numbers.
//!
//! Emission stays rank-like where expansion does not apply: identifier-shaped
//! queries, single-leg plans, and unconfident anchors take the plain fused
//! list with emission identical to the plain path.

use std::collections::HashSet;

use crate::{
    EngineResult,
    domain::{EntityId, EntityMetadata, SymbolType},
    storage::types::{StorageSearchHit, StoredSearchData},
};

use super::{
    pipeline::{Candidate, PREFER_SYMBOL_SUFFIX, ResolvedSearchRoute},
    shape::QueryShape,
    storage::SearchStorage,
};
use crate::api::context::options::ContextRouteMode as SearchRouteMode;

/// Both recall legs must place the fused rank-1 anchor at or above this rank
/// before expansion fires. A hit corroborated that highly is treated as a
/// confident answer whose structural family is worth surfacing.
const ANCHOR_RANK_BAR: usize = 10;
/// A promoted sibling must itself be plausible on both legs. The vector bar is
/// tighter than the lexical bar because BM25 ranks wander further for
/// natural-language queries; both values sit on the measured plateau of the
/// cross-tool fixtures (vector 10–15, lexical 15–30 all within noise).
const PROMOTEE_VECTOR_RANK_BAR: usize = 12;
const PROMOTEE_FTS_RANK_BAR: usize = 20;
/// At most this many siblings are promoted into the head of the result cut —
/// reduced to one when the cut has no room behind the head (limit == head),
/// because the single allowed displacement there leaves the visible cut and
/// is dropped only by the ranking stage's final result cut.
const PROMOTION_CAP: usize = 2;
/// Siblings are promoted into the tail of this many leading slots (clamped to
/// the result limit). The head is the window downstream consumers read — the
/// default context limit, the CLI default, and the R@10 every evaluation
/// lane scores — so a multi-answer family belongs inside it, while a large
/// `--limit` keeps its breadth intact: displaced head hits slide down, not
/// dropped when the cut has room behind the head; when it does not
/// (limit == head), the single allowed displacement is dropped only by the
/// ranking stage's final result cut.
const PROMOTION_HEAD_LIMIT: usize = 10;
/// Siblings are only searched among the first `limit × this` fused candidates.
/// The promotee rank bars already bound depth; the window bounds the
/// qualification scan itself. The metadata load is not bounded by it — every
/// recalled candidate's evidence is loaded, mirroring the plain path's load.
const SCAN_WINDOW_FACTOR: usize = 5;

/// The candidates selected for emission, plus the storage data loaded for
/// them. The data is reused to build the final hits, so a promotee cannot
/// vanish between selection and emission.
pub(super) struct SiblingSelection {
    pub(super) candidates: Vec<Candidate>,
    pub(super) promoted: HashSet<EntityId>,
    pub(super) data: StoredSearchData,
}

/// Whether sibling expansion may run for this plan at all. Cheap, pre-load,
/// and conservative: both recall legs must be present (expansion is
/// corroboration-driven), and expansion is disabled only when EVERY route is
/// identifier-shaped — a mixed plan with one identifier route and one
/// natural-language route still expands, since the corroboration bars, not
/// the shape gate, bound what can be promoted. Fully identifier-shaped
/// queries keep the plain fused cut so single-symbol lookups stay rank-like.
pub(super) fn applicable(
    limit: usize,
    routes: &[ResolvedSearchRoute],
    candidate_count: usize,
) -> bool {
    // A cut of one leaves nothing to displace, and the anchor must survive.
    limit > 1
        && candidate_count > promotion_head(limit)
        && routes
            .iter()
            .any(|route| route.mode == SearchRouteMode::Vector)
        && routes
            .iter()
            .any(|route| route.mode == SearchRouteMode::Fts)
        && !routes
            .iter()
            .all(|route| QueryShape::classify(route.query.trim()) == QueryShape::Identifier)
}

fn promotion_head(limit: usize) -> usize {
    limit.min(PROMOTION_HEAD_LIMIT)
}

/// Whether the fused rank-1 candidate is a confident anchor: corroborated by
/// both recall legs at or above [`ANCHOR_RANK_BAR`]. Computed from recall
/// traces alone, before any storage load, so queries that never expand pay no
/// load cost. [`load_emitted_hits`](super::pipeline) gates on this before
/// calling [`expand`], which re-checks it for direct-call safety.
pub(super) fn anchor_confident(fused: &[Candidate]) -> bool {
    fused.first().is_some_and(|anchor| {
        best_rank(anchor, SearchRouteMode::Fts).is_some_and(|rank| rank <= ANCHOR_RANK_BAR)
            && best_rank(anchor, SearchRouteMode::Vector)
                .is_some_and(|rank| rank <= ANCHOR_RANK_BAR)
    })
}

/// Orders the candidate list for emission, promoting up to [`PROMOTION_CAP`]
/// structural siblings of a confident anchor into the tail of the head
/// window (the first [`PROMOTION_HEAD_LIMIT`] slots, clamped to the limit).
/// The displaced head hits slide down behind the promotees — never out of a
/// visible cut that still has room for them; when the cut ends at the head
/// (`limit == head`), the single allowed displacement leaves the visible cut
/// and is dropped only by the ranking stage's final result cut — and the
/// anchor always survives. A promotee's fused score is interpolated between
/// the protected head prefix and the entries behind it (strictly when the
/// boundary scores differ), because the ranking stage orders final emission
/// by a score derived from the fused score and would otherwise sink the
/// promotee back below the hit it displaced. The list is not truncated: the
/// ranking stage applies the final result-budget cut and backfills from the
/// same load-past-cutoff pool a plain plan provides.
///
/// Every recalled candidate's evidence is loaded in exactly one storage
/// call — the same distinct document set the plain path's load would fetch —
/// so promotion and emission see the same data and a promotee cannot vanish
/// between selection and emission.
///
/// # Precondition
///
/// Callers must gate on [`applicable`] first: the fused list must hold more
/// than `min(limit, PROMOTION_HEAD_LIMIT)` candidates, so the head
/// `split_off` always has a tail behind it and cannot panic.
///
/// When the anchor is not confident, has no code metadata, or no sibling
/// qualifies, the plain fused list is returned in fused order with the
/// loaded data — emission identical to the plain path.
pub(super) fn expand(
    fused: Vec<Candidate>,
    limit: usize,
    storage: &dyn SearchStorage,
) -> EngineResult<SiblingSelection> {
    // Load every recalled candidate's evidence — exactly the distinct
    // document set the plain path's load would fetch — so the cut ranking
    // receives the same load-past-cutoff backfill pool either way.
    let hits = distinct_evidence_hits(&fused);
    let data = storage.load_search_hits(&hits)?;

    let mut selected = fused;
    let Some(anchor_type) = selected
        .first()
        .and_then(|anchor| symbol_type(&data, &anchor.id))
    else {
        return Ok(unpromoted(selected, data));
    };
    if !anchor_confident(&selected) {
        return Ok(unpromoted(selected, data));
    }

    // The anchor always survives: at most head-1 slots may be displaced. When
    // the cut has no room behind the head (limit == head), a displaced hit
    // leaves the visible cut — dropped only by the ranking stage's final
    // result cut — so expansion is more conservative there.
    let head = promotion_head(limit);
    let cap = if limit > head { PROMOTION_CAP } else { 1 }.min(head.saturating_sub(1));
    let room = limit.saturating_sub(head);
    let tail = selected.split_off(head);
    // Sibling qualification scans a bounded window beyond the head — the
    // promotee rank bars already bound depth; the window bounds the
    // qualification scan itself. Candidates below it stay in fused order,
    // never promoted.
    let scan_length = limit
        .saturating_mul(SCAN_WINDOW_FACTOR)
        .saturating_sub(head);
    let mut scanned = tail;
    let beyond = if scanned.len() > scan_length {
        scanned.split_off(scan_length)
    } else {
        Vec::new()
    };
    // Flag every below-head candidate that qualifies as a promotable sibling:
    // the anchor's structural shape, plausible on both recall legs, and able
    // to produce a hit from the loaded data.
    let entries = scanned
        .into_iter()
        .map(|candidate| {
            let qualifying =
                sibling_material(&candidate, &data, anchor_type) && loadable(&candidate, &data);
            (candidate, qualifying)
        })
        .collect::<Vec<_>>();
    let qualifying_count = entries
        .iter()
        .filter(|(_, qualifying)| *qualifying)
        .take(cap)
        .count();
    // When the cut ends at the head, the conservative single displacement
    // is allowed; the displaced hit leaves the visible cut and is dropped
    // only by the ranking stage's final result cut — it stays in the
    // emitted pool.
    let displacement_budget = if limit > head {
        qualifying_count.min(room)
    } else {
        qualifying_count.min(cap)
    };

    // Displacement: walking the head tail from the bottom (weakest fused
    // rank), a head hit is swapped out only when its own evidence is weaker
    // than the promotee bars — regardless of structural shape, so the
    // strongly corroborated rank-10 answer a single-answer query already
    // found is never displaced — and only as many slots are displaced as
    // there are siblings to promote.
    let head_tail = selected.split_off(head - cap);
    let mut kept_tail = Vec::with_capacity(head_tail.len());
    let mut to_displace = Vec::new();
    for candidate in head_tail.into_iter().rev() {
        if to_displace.len() < displacement_budget && !evidence_bars_met(&candidate) {
            to_displace.push(candidate);
        } else {
            kept_tail.push(candidate);
        }
    }
    kept_tail.reverse();
    to_displace.reverse();
    let promoted_count = to_displace.len();

    // The first promoted_count qualifying siblings join the head in fused
    // order; qualifying siblings beyond the budget stay in fused order behind
    // the head instead of vanishing.
    let mut promotees = Vec::with_capacity(promoted_count);
    let mut remaining = Vec::with_capacity(entries.len());
    let mut taken = 0usize;
    for (candidate, qualifying) in entries {
        if qualifying && taken < promoted_count {
            taken += 1;
            promotees.push(candidate);
        } else {
            remaining.push(candidate);
        }
    }

    let mut promoted = HashSet::with_capacity(promoted_count);
    promoted.extend(promotees.iter().map(|candidate| candidate.id.clone()));
    selected.append(&mut promotees);
    // The head tail follows in fused order: sibling-material hits first
    // (never displaced), then the displaced ones — the sibling family joins
    // the head, and everything the cut still has room for slides down behind
    // it rather than being dropped.
    selected.extend(kept_tail);
    selected.extend(to_displace);
    selected.extend(remaining);
    // Candidates below the sibling scan window follow in fused order, never
    // promoted. Nothing is truncated here: the ranking stage collapses
    // nested children and backfills visible positions from the full pool —
    // exactly as it does for a plain plan — and applies the final
    // result-budget cut.
    selected.extend(beyond);
    // The ranking stage orders final emission by a bonus-adjusted,
    // diversity-decayed score derived from the fused score, so a promotee
    // must also carry a fused score consistent with its promoted position:
    // interpolate it between the protected head prefix and the entries
    // that follow the promotees — strictly when the boundary scores
    // differ; equal boundary scores carry the promotee at the boundary
    // value and the ranking stage's rank tiebreak preserves the promoted
    // order. Without this, ranking would sink the promotee right back
    // below the hit it displaced. A promotee whose ranking-side bonuses
    // or same-file diversity penalties outweigh the interpolated lead can
    // still land below the displaced hit; that degradation is bounded —
    // the emission falls back toward the plain fused order and never
    // below it.
    if promoted_count > 0 {
        let prefix_len = head - cap;
        let hi = selected[prefix_len - 1].score;
        let lo = selected
            .get(prefix_len + promoted_count)
            .map_or(0.0, |candidate| candidate.score);
        let span = f64::from(u32::try_from(promoted_count + 1).unwrap_or(u32::MAX));
        let step = (hi - lo) / span;
        for (index, candidate) in selected[prefix_len..prefix_len + promoted_count]
            .iter_mut()
            .enumerate()
        {
            let ordinal = f64::from(u32::try_from(index + 1).unwrap_or(u32::MAX));
            candidate.score = hi - step * ordinal;
        }
    }
    for (index, candidate) in selected.iter_mut().enumerate() {
        candidate.rank = index + 1;
    }
    Ok(SiblingSelection {
        candidates: selected,
        promoted,
        data,
    })
}

/// Whether a below-head candidate is a promotable sibling: the anchor's
/// structural shape, itself plausible on both recall legs, and able to
/// produce a hit from the loaded window data.
fn sibling_material(
    candidate: &Candidate,
    data: &StoredSearchData,
    anchor_type: SymbolType,
) -> bool {
    symbol_type(data, &candidate.id) == Some(anchor_type) && evidence_bars_met(candidate)
}

/// Whether a candidate's own recall evidence meets both promotee bars,
/// independent of its structural shape. A head hit that meets the bars is
/// never displaced, whatever its symbol type.
fn evidence_bars_met(candidate: &Candidate) -> bool {
    let vector_plausible = best_rank(candidate, SearchRouteMode::Vector)
        .is_some_and(|rank| rank <= PROMOTEE_VECTOR_RANK_BAR);
    let fts_plausible = best_rank(candidate, SearchRouteMode::Fts)
        .is_some_and(|rank| rank <= PROMOTEE_FTS_RANK_BAR);
    vector_plausible && fts_plausible
}

/// Whether at least one of the candidate's recalled fragments is present in
/// the loaded window data, mirroring the condition `candidate_to_hit` needs
/// to produce a hit. A promotee without loadable evidence would waste the
/// slot of the head hit it displaced.
fn loadable(candidate: &Candidate, data: &StoredSearchData) -> bool {
    candidate
        .evidence
        .iter()
        .any(|evidence| data.fragments.contains_key(&evidence.hit.document_id))
}

/// The plain fused list, every candidate in fused order, with the loaded
/// data retained for hit construction. Emission is identical to what the
/// plain path produces for the same candidate list.
fn unpromoted(selected: Vec<Candidate>, data: StoredSearchData) -> SiblingSelection {
    SiblingSelection {
        candidates: selected,
        promoted: HashSet::new(),
        data,
    }
}

/// The best (smallest) recall rank a candidate achieved on `mode`, ignoring
/// the synthesized symbol-preference route. That route searches a
/// symbol-name-filtered subset, so its ranks are not comparable to the main
/// lexical route and must not satisfy a corroboration bar on their own.
fn best_rank(candidate: &Candidate, mode: SearchRouteMode) -> Option<usize> {
    candidate
        .recall
        .iter()
        .filter(|trace| {
            trace.path == mode && !trace.route_id.ends_with(PREFER_SYMBOL_SUFFIX) && trace.found
        })
        .filter_map(|trace| trace.rank)
        .min()
}

fn symbol_type(data: &StoredSearchData, id: &EntityId) -> Option<SymbolType> {
    data.entities.get(id).and_then(|stored| {
        stored
            .entity
            .metadata()
            .and_then(|metadata| match metadata {
                EntityMetadata::Code(code) => code.symbol_type,
                EntityMetadata::Markdown(_) => None,
            })
    })
}

/// One hit per distinct evidence document, mirroring the load the plain path
/// performs, so the expansion path pays a single storage load.
pub(super) fn distinct_evidence_hits(candidates: &[Candidate]) -> Vec<StorageSearchHit> {
    let mut seen = HashSet::new();
    candidates
        .iter()
        .flat_map(|candidate| &candidate.evidence)
        .filter(|evidence| seen.insert(evidence.hit.document_id.clone()))
        .map(|evidence| evidence.hit.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::{ANCHOR_RANK_BAR, PROMOTEE_FTS_RANK_BAR, PROMOTEE_VECTOR_RANK_BAR, promotion_head};
    use crate::{
        EngineResult,
        api::context::{options::ContextRouteMode as SearchRouteMode, result::SearchRecallTrace},
        domain::{
            CodeMetadata, Content, Entity, EntityFragment, EntityId, EntityMetadata, FileId,
            FileRecord, FileSnapshot, FragmentId, SymbolType,
        },
        storage::types::{
            StorageSearchFilter, StorageSearchHit, StorageSearchPath, StoredEntity,
            StoredFileAttributes, StoredSearchData,
        },
    };

    use super::super::pipeline::{Candidate, InternalEvidence, ResolvedSearchRoute};
    use super::super::storage::SearchStorage;
    use super::{PROMOTION_HEAD_LIMIT, applicable, best_rank, expand};

    /// Storage double that returns a prebuilt dataset and records how many
    /// loads the expansion performs.
    struct WindowStorage {
        data: StoredSearchData,
        loads: std::sync::atomic::AtomicUsize,
    }

    impl WindowStorage {
        fn count_loads(&self) -> usize {
            self.loads.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl SearchStorage for WindowStorage {
        fn list_file_paths(&self) -> EngineResult<Vec<(FileId, std::path::PathBuf)>> {
            Ok(Vec::new())
        }
        fn list_file_attributes(&self) -> EngineResult<Vec<StoredFileAttributes>> {
            Ok(Vec::new())
        }
        fn has_non_unicode_file_names(&self) -> EngineResult<bool> {
            Ok(false)
        }
        fn load_search_hits(&self, _hits: &[StorageSearchHit]) -> EngineResult<StoredSearchData> {
            self.loads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(StoredSearchData {
                entities: self.data.entities.clone(),
                fragments: self.data.fragments.clone(),
            })
        }
        fn search_fts(
            &self,
            _query: &str,
            _limit: usize,
            _filter: Option<&StorageSearchFilter>,
        ) -> EngineResult<Vec<StorageSearchHit>> {
            Ok(Vec::new())
        }
        fn search_vector(
            &self,
            _model: &str,
            _vector: &[f32],
            _limit: usize,
            _filter: Option<&StorageSearchFilter>,
        ) -> EngineResult<Vec<StorageSearchHit>> {
            Ok(Vec::new())
        }
    }

    fn file_record(id: u32) -> FileRecord {
        FileRecord::new(
            FileId::new(id),
            crate::domain::SourcePath::new("src/lib.rs").expect("source path"),
            FileSnapshot {
                size_bytes: 10,
                modified_epoch_ms: None,
                content_hash: None,
            },
            crate::domain::FileIndexStatus::NotIndexed,
        )
        .expect("file")
    }

    fn stored_entity(name: &str, metadata: Option<EntityMetadata>) -> StoredEntity {
        let file = file_record(1);
        let text = format!("{name} contents");
        let source_range = crate::domain::Range::Text(
            crate::domain::TextRange::from_coordinates(0, text.len(), 1, 1, 0, text.len())
                .expect("source range"),
        );
        let content = Content::Text(text);
        let id = EntityId::new(file.id(), &content, &source_range).expect("entity id");
        let fragment = EntityFragment {
            id: FragmentId::new(&id, 0),
            range: crate::domain::Range::Full,
        };
        StoredEntity {
            entity: Entity::new(
                id,
                file.id(),
                source_range,
                content,
                metadata,
                vec![fragment],
            )
            .expect("entity"),
            file,
        }
    }

    fn stored(name: &str, symbol_type: Option<SymbolType>) -> StoredEntity {
        let metadata = symbol_type.map(|symbol_type| {
            EntityMetadata::Code(CodeMetadata {
                symbol_type: Some(symbol_type),
                symbol_name: Some(name.to_owned()),
                ..CodeMetadata::default()
            })
        });
        stored_entity(name, metadata)
    }

    fn candidate(name: &str, rank: usize, fts_rank: usize, vector_rank: usize) -> Candidate {
        let stored_entity = stored(name, Some(SymbolType::Function));
        let id = stored_entity.entity.id().clone();
        let evidence = InternalEvidence {
            hit: StorageSearchHit {
                document_id: format!("{name}-doc"),
                entity_id: id.clone(),
                file_id: stored_entity.file.id(),
                path: StorageSearchPath::Fts,
                score: 1.0,
            },
            path: SearchRouteMode::Fts,
            route_id: "fts".to_owned(),
            rank,
        };
        Candidate {
            id,
            file_id: stored_entity.file.id(),
            sources: [SearchRouteMode::Fts, SearchRouteMode::Vector]
                .into_iter()
                .collect(),
            matched_symbol_recall: false,
            recall: vec![
                recall(SearchRouteMode::Fts, fts_rank, "fts"),
                recall(SearchRouteMode::Vector, vector_rank, "vector"),
            ],
            evidence: vec![evidence],
            score: 1.0 / f64::from(u32::try_from(rank).unwrap_or(u32::MAX)),
            rank,
        }
    }

    fn class_candidate(name: &str, rank: usize) -> Candidate {
        candidate(name, rank, rank, rank)
    }

    /// A class whose lexical leg is deep, so it fails the promotee evidence
    /// bars and is displaceable despite its fused rank.
    fn weak_lexical_class(name: &str, rank: usize) -> Candidate {
        candidate(name, rank, PROMOTEE_FTS_RANK_BAR + 25, rank)
    }

    fn dataset(entities: &[StoredEntity]) -> StoredSearchData {
        StoredSearchData {
            entities: entities
                .iter()
                .map(|stored| (stored.entity.id().clone(), stored.clone()))
                .collect(),
            fragments: HashMap::new(),
        }
    }

    /// Registers every candidate's recalled fragment in the dataset, the way
    /// a real `load_search_hits` response would.
    fn with_fragments(mut data: StoredSearchData, candidates: &[Candidate]) -> StoredSearchData {
        for candidate in candidates {
            for evidence in &candidate.evidence {
                data.fragments.insert(
                    evidence.hit.document_id.clone(),
                    crate::domain::EntityFragment {
                        id: crate::domain::FragmentId::from_string(
                            evidence.hit.document_id.clone(),
                        ),
                        range: crate::domain::Range::Full,
                    },
                );
            }
        }
        data
    }

    fn recall(path: SearchRouteMode, rank: usize, route_id: &str) -> SearchRecallTrace {
        SearchRecallTrace {
            path,
            route_id: route_id.to_owned(),
            query: "methods that guard a nil receiver".to_owned(),
            found: true,
            rank: Some(rank),
            score: None,
            forced: false,
            reason: None,
        }
    }

    /// A fused list where an anchor function leads, classes fill the head, and
    /// sibling functions wait just beyond it — the multi-answer shape of
    /// issue #118.
    fn multi_answer_fused(limit: usize) -> (Vec<Candidate>, WindowStorage) {
        let head = promotion_head(limit);
        let mut entities = Vec::new();
        let mut candidates = Vec::new();

        entities.push(stored("anchor", Some(SymbolType::Function)));
        candidates.push(candidate("anchor", 1, 1, 1));

        for index in 2..=head {
            let name = format!("class{index}");
            entities.push(stored(&name, Some(SymbolType::Class)));
            candidates.push(weak_lexical_class(&name, index));
        }
        for (index, name) in ["sibling_a", "sibling_b", "sibling_c"]
            .into_iter()
            .enumerate()
        {
            let rank = head + 1 + index;
            entities.push(stored(name, Some(SymbolType::Function)));
            // The third sibling sits deep enough to stay beyond the cap but
            // still inside the promotee bars, so removal of an earlier sibling
            // lets it qualify.
            let leg_rank = rank.min(PROMOTEE_VECTOR_RANK_BAR);
            candidates.push(candidate(name, rank, leg_rank, leg_rank));
        }
        // Fill the rest of the cut with classes so the fused list reaches the
        // limit the caller asks for.
        while candidates.len() < limit {
            let index = candidates.len() + 1;
            let name = format!("filler{index}");
            entities.push(stored(&name, Some(SymbolType::Class)));
            candidates.push(weak_lexical_class(&name, index));
        }
        let window_candidates = candidates.clone();
        (
            candidates,
            WindowStorage {
                data: with_fragments(dataset(&entities), &window_candidates),
                loads: std::sync::atomic::AtomicUsize::new(0),
            },
        )
    }

    fn routes(query: &str) -> Vec<ResolvedSearchRoute> {
        vec![
            ResolvedSearchRoute {
                id: "fts".to_owned(),
                mode: SearchRouteMode::Fts,
                query: query.to_owned(),
            },
            ResolvedSearchRoute {
                id: "vector".to_owned(),
                mode: SearchRouteMode::Vector,
                query: query.to_owned(),
            },
        ]
    }

    const QUERY: &str = "methods that guard a nil receiver";

    #[test]
    fn multi_answer_queries_promote_siblings_into_the_head() {
        let limit = 15;
        let (fused, storage) = multi_answer_fused(limit);
        let selection = expand(fused, limit, &storage).expect("expansion");
        // One storage load for the scan window, reused for emission.
        assert_eq!(storage.count_loads(), 1, "exactly one load_search_hits");
        let names: Vec<&str> = selection
            .candidates
            .iter()
            .map(|candidate| selection_promoted_name(&storage.data, candidate))
            .collect::<Vec<_>>();
        // The anchor leads, the two qualifying siblings join the head, and the
        // displaced head hits slide behind them instead of being dropped.
        assert_eq!(names[0], "anchor");
        let head = promotion_head(limit);
        assert_eq!(
            &names[head - 2..head],
            &["sibling_a", "sibling_b"],
            "siblings fill the head tail in fused order"
        );
        assert_eq!(names[head], "class9", "displaced head hits slide down");
        assert_eq!(names[head + 1], "class10");
        assert_eq!(selection.promoted.len(), 2);
        assert_eq!(selection.candidates.len(), limit);
        // Promotee scores are interpolated so emission stays
        // score-descending: the ranking stage re-sorts by fused score.
        for window in selection.candidates.windows(2) {
            assert!(
                window[0].score > window[1].score,
                "emission must stay score-descending ({} > {} required)",
                window[0].score,
                window[1].score
            );
        }
        // Ranks are reassigned in emission order.
        for (index, candidate) in selection.candidates.iter().enumerate() {
            assert_eq!(candidate.rank, index + 1);
        }
    }

    fn selection_promoted_name<'a>(data: &'a StoredSearchData, candidate: &Candidate) -> &'a str {
        data.entities
            .get(&candidate.id)
            .and_then(|stored| stored.entity.metadata())
            .and_then(|metadata| match metadata {
                EntityMetadata::Code(code) => code.symbol_name.as_deref(),
                EntityMetadata::Markdown(_) => None,
            })
            .expect("code metadata name")
    }

    #[test]
    fn expansion_is_capped_when_the_cut_has_no_room_behind_the_head() {
        // limit == head: displaced hits leave the visible cut (there is no
        // room behind the head), so only one sibling is promoted and the
        // anchor always survives. The displaced hit stays in the emitted
        // pool; only the ranking stage's result cut can drop it.
        let limit = PROMOTION_HEAD_LIMIT;
        let (fused, storage) = multi_answer_fused(limit);
        let fused_len = fused.len();
        let selection = expand(fused, limit, &storage).expect("expansion");
        assert_eq!(selection.promoted.len(), 1);
        let names: Vec<&str> = selection
            .candidates
            .iter()
            .map(|candidate| selection_promoted_name(&storage.data, candidate))
            .collect();
        let head = promotion_head(limit);
        assert_eq!(names[0], "anchor");
        assert_eq!(
            names[head - 1],
            "sibling_a",
            "the single promotee takes the head tail"
        );
        assert!(
            names[head..].contains(&"class10"),
            "the displaced head hit slides out of the visible cut, into the pool"
        );
        assert_eq!(selection.candidates.len(), fused_len);
    }

    #[test]
    fn tiny_cuts_keep_the_anchor() {
        for limit in [2, 3] {
            let (fused, storage) = multi_answer_fused(limit);
            let fused_len = fused.len();
            let selection = expand(fused, limit, &storage).expect("expansion");
            let names: Vec<&str> = selection
                .candidates
                .iter()
                .map(|candidate| selection_promoted_name(&storage.data, candidate))
                .collect();
            assert_eq!(names.first(), Some(&"anchor"), "anchor survives at {limit}");
            // The whole pool is emitted; the ranking stage applies the
            // result-budget cut.
            assert_eq!(selection.candidates.len(), fused_len);
            assert!(selection.promoted.len() < limit);
        }
    }

    #[test]
    fn candidate_sets_shorter_than_the_limit_are_emitted_whole() {
        // The cut cannot exceed the candidate set; a short fused list is
        // reordered in place and emitted whole.
        let limit = 15;
        let (fused, storage) = multi_answer_fused(limit);
        let short: Vec<Candidate> = fused.into_iter().take(12).collect();
        let selection = expand(short, limit, &storage).expect("expansion");
        assert_eq!(selection.candidates.len(), 12);
        assert!(selection.promoted.len() <= 2);
        // Ranks stay sequential over the emitted set.
        for (index, candidate) in selection.candidates.iter().enumerate() {
            assert_eq!(candidate.rank, index + 1);
        }
    }

    #[test]
    fn anchors_with_unclassified_code_metadata_do_not_expand() {
        // Code metadata without a symbol type is not a structural anchor.
        let limit = 15;
        let (fused, mut storage) = multi_answer_fused(limit);
        let id = fused[0].id.clone();
        let unclassified = stored_entity(
            "anchor",
            Some(EntityMetadata::Code(CodeMetadata {
                symbol_type: None,
                symbol_name: Some("anchor".to_owned()),
                ..CodeMetadata::default()
            })),
        );
        storage.data.entities.insert(id, unclassified);
        let selection = expand(fused, limit, &storage).expect("expansion");
        assert!(selection.promoted.is_empty());
    }

    #[test]
    fn unconfident_anchors_do_not_expand() {
        let limit = 15;
        let (mut fused, storage) = multi_answer_fused(limit);
        // Push the anchor's lexical rank beyond the confidence bar.
        fused[0].recall[0] = recall(SearchRouteMode::Fts, ANCHOR_RANK_BAR + 5, "fts");
        let selection = expand(fused, limit, &storage).expect("expansion");
        assert!(selection.promoted.is_empty());
        assert_eq!(selection.candidates.len(), limit);
        assert_eq!(selection.candidates[0].rank, 1);
    }

    #[test]
    fn siblings_beyond_the_promotee_bars_are_not_promoted() {
        let limit = 15;
        let (mut fused, storage) = multi_answer_fused(limit);
        let head = promotion_head(limit);
        // Deep vector rank on the first sibling, deep lexical rank on the
        // second, and a deep vector rank on the third.
        fused[head].recall[1] = recall(
            SearchRouteMode::Vector,
            PROMOTEE_VECTOR_RANK_BAR + 1,
            "vector",
        );
        fused[head + 1].recall[0] = recall(SearchRouteMode::Fts, PROMOTEE_FTS_RANK_BAR + 1, "fts");
        fused[head + 2].recall[1] = recall(
            SearchRouteMode::Vector,
            PROMOTEE_VECTOR_RANK_BAR + 1,
            "vector",
        );
        let selection = expand(fused, limit, &storage).expect("expansion");
        assert!(
            selection.promoted.is_empty(),
            "bar violations block promotion"
        );
    }

    #[test]
    fn siblings_with_other_symbol_types_are_not_promoted() {
        let limit = 15;
        let (fused, mut storage) = multi_answer_fused(limit);
        let head = promotion_head(limit);
        let id = fused[head].id.clone();
        storage
            .data
            .entities
            .insert(id.clone(), stored("sibling_a", Some(SymbolType::Class)));
        let selection = expand(fused, limit, &storage).expect("expansion");
        assert!(
            !selection.promoted.contains(&id),
            "a class is not a sibling of a function anchor"
        );
    }

    #[test]
    fn anchors_without_code_metadata_do_not_expand() {
        let limit = 15;
        let (fused, mut storage) = multi_answer_fused(limit);
        let id = fused[0].id.clone();
        storage.data.entities.insert(id, stored("anchor", None));
        let selection = expand(fused, limit, &storage).expect("expansion");
        assert!(selection.promoted.is_empty());
    }

    #[test]
    fn recalled_but_unloadable_siblings_are_skipped() {
        let limit = 15;
        let (fused, mut storage) = multi_answer_fused(limit);
        let head = promotion_head(limit);
        let missing = fused[head].id.clone();
        storage.data.entities.remove(&missing);
        let selection = expand(fused, limit, &storage).expect("expansion");
        assert!(!selection.promoted.contains(&missing));
        // The next qualifying sibling still promotes.
        assert_eq!(selection.promoted.len(), 2);
    }

    #[test]
    fn siblings_without_loadable_fragments_are_skipped() {
        // The entity survives a mid-query replacement, but its recalled
        // fragments are gone from the loaded data: promoting it would waste
        // the displaced head hit's slot, so it is skipped.
        let limit = 15;
        let (fused, mut storage) = multi_answer_fused(limit);
        let head = promotion_head(limit);
        let target = &fused[head];
        let document = target.evidence[0].hit.document_id.clone();
        let id = target.id.clone();
        storage.data.fragments.remove(&document);
        let selection = expand(fused, limit, &storage).expect("expansion");
        assert!(
            !selection.promoted.contains(&id),
            "a sibling whose recalled fragment is not loadable is skipped"
        );
        assert_eq!(selection.promoted.len(), 2);
    }

    #[test]
    fn displacement_respects_the_room_behind_the_head() {
        // limit 11, head 10: one slot of room behind the head. Two siblings
        // qualify, but only one head hit may be displaced — the second
        // displaced hit would have nowhere to slide and be dropped, which the
        // head-window contract forbids whenever the cut has room.
        let limit = 11;
        let head = promotion_head(limit);
        assert_eq!(limit - head, 1);
        let anchor = candidate("anchor", 1, 1, 1);
        let mut fused = vec![anchor];
        let mut entities = vec![stored("anchor", Some(SymbolType::Function))];
        let mut rank = 1;
        // Ranks 2..=8: droppable classes.
        while fused.len() < 8 {
            rank += 1;
            let name = format!("class{rank}");
            entities.push(stored(&name, Some(SymbolType::Class)));
            fused.push(weak_lexical_class(&name, rank));
        }
        // Ranks 9 and 10: both droppable classes — the scan must still reach
        // rank 9, but the budget only allows displacing one of them.
        for name in ["class9", "class10"] {
            rank += 1;
            entities.push(stored(name, Some(SymbolType::Class)));
            fused.push(weak_lexical_class(name, rank));
        }
        // Two qualifying siblings beyond the head.
        for name in ["sibling_a", "sibling_b"] {
            rank += 1;
            entities.push(stored(name, Some(SymbolType::Function)));
            fused.push(candidate(
                name,
                rank,
                rank.min(PROMOTEE_VECTOR_RANK_BAR),
                rank.min(PROMOTEE_VECTOR_RANK_BAR),
            ));
        }
        while fused.len() < limit {
            rank += 1;
            let name = format!("tail{rank}");
            entities.push(stored(&name, Some(SymbolType::Class)));
            fused.push(weak_lexical_class(&name, rank));
        }
        let storage = WindowStorage {
            data: with_fragments(dataset(&entities), &fused),
            loads: std::sync::atomic::AtomicUsize::new(0),
        };
        let fused_len = fused.len();
        let selection = expand(fused, limit, &storage).expect("expansion");
        // Exactly one sibling promoted; both weak head hits are still
        // emitted, the second sliding into the room behind the head.
        assert_eq!(selection.promoted.len(), 1);
        let names = selection
            .candidates
            .iter()
            .map(|candidate| selection_promoted_name(&storage.data, candidate))
            .collect::<Vec<_>>();
        // The fixture exceeds the visible cut; the pool keeps every
        // candidate and the ranking stage applies the result-budget cut.
        assert_eq!(names.len(), fused_len);
        assert_eq!(
            names[head - 1],
            "class9",
            "the first displaced class slides to the head edge"
        );
        assert_eq!(
            names[head], "class10",
            "the second weak class keeps its slot behind the head"
        );
        assert!(
            names[..head - 1].contains(&"sibling_a"),
            "one qualifying sibling joins the head"
        );
    }

    #[test]
    fn strongly_evidenced_head_hits_of_other_shapes_are_not_displaced() {
        // A class at the bottom of the head with both legs well inside the
        // promotee bars is never swapped out for a function sibling, even
        // though it is not the anchor's shape.
        let limit = 15;
        let head = promotion_head(limit);
        let anchor = candidate("anchor", 1, 1, 1);
        let mut fused = vec![anchor];
        let mut entities = vec![stored("anchor", Some(SymbolType::Function))];
        let mut rank = 1;
        // Ranks 2..=8: droppable classes with a deep lexical leg.
        while fused.len() < 8 {
            rank += 1;
            let name = format!("class{rank}");
            entities.push(stored(&name, Some(SymbolType::Class)));
            fused.push(weak_lexical_class(&name, rank));
        }
        // Rank 9: a droppable class; rank 10: a strongly evidenced class.
        entities.push(stored("class9", Some(SymbolType::Class)));
        fused.push(weak_lexical_class("class9", 9));
        let strong = class_candidate("strong_class_head_tail", 10);
        let strong_id = strong.id.clone();
        entities.push(stored("strong_class_head_tail", Some(SymbolType::Class)));
        fused.push(strong);
        // Two qualifying siblings beyond the head.
        for name in ["sibling_a", "sibling_b"] {
            rank += 1;
            entities.push(stored(name, Some(SymbolType::Function)));
            fused.push(candidate(
                name,
                rank,
                rank.min(PROMOTEE_VECTOR_RANK_BAR),
                rank.min(PROMOTEE_VECTOR_RANK_BAR),
            ));
        }
        while fused.len() < limit {
            rank += 1;
            let name = format!("tail{rank}");
            entities.push(stored(&name, Some(SymbolType::Class)));
            fused.push(weak_lexical_class(&name, rank));
        }
        let storage = WindowStorage {
            data: with_fragments(dataset(&entities), &fused),
            loads: std::sync::atomic::AtomicUsize::new(0),
        };
        let selection = expand(fused, limit, &storage).expect("expansion");
        let ids = selection
            .candidates
            .iter()
            .map(|candidate| candidate.id.clone())
            .collect::<Vec<_>>();
        let position = ids.iter().position(|id| id == &strong_id).expect("emitted");
        assert!(
            position < head,
            "a strongly evidenced class keeps its head slot (position {})",
            position + 1
        );
    }

    #[test]
    fn siblings_beyond_the_scan_window_are_ignored() {
        let limit = 15;
        let window = limit * super::SCAN_WINDOW_FACTOR;
        // A fused list of an anchor plus non-qualifying classes, with
        // bar-qualifying function siblings at the window edge and just past
        // it, plus one inside the window as a promotion control. Only the
        // scan-window truncation can keep the edge siblings out: they are the
        // next qualifying candidates after the control.
        let anchor = candidate("anchor", 1, 1, 1);
        let anchor_id = anchor.id.clone();
        let mut fused = vec![anchor];
        let mut entities = vec![stored("anchor", Some(SymbolType::Function))];
        let mut rank = 1;
        while fused.len() < window - 1 {
            rank += 1;
            let name = format!("class{rank}");
            entities.push(stored(&name, Some(SymbolType::Class)));
            fused.push(weak_lexical_class(&name, rank));
        }
        // The control sibling, inside the window: it must promote.
        rank += 1;
        let control = candidate("control_sibling", rank, 5, 5);
        let control_id = control.id.clone();
        entities.push(stored("control_sibling", Some(SymbolType::Function)));
        fused.push(control);
        // The edge sibling, exactly at the window boundary: outside the
        // scan window, so never promoted.
        rank += 1;
        let edge = candidate("edge_sibling", rank, 5, 5);
        let edge_id = edge.id.clone();
        entities.push(stored("edge_sibling", Some(SymbolType::Function)));
        fused.push(edge);
        // One more beyond the edge.
        rank += 1;
        let beyond = candidate("beyond_sibling", rank, 5, 5);
        let beyond_id = beyond.id.clone();
        entities.push(stored("beyond_sibling", Some(SymbolType::Function)));
        fused.push(beyond);

        let storage = WindowStorage {
            data: with_fragments(dataset(&entities), &fused),
            loads: std::sync::atomic::AtomicUsize::new(0),
        };
        let selection = expand(fused, limit, &storage).expect("expansion");
        // The pool keeps every candidate; the scan window bounds only who
        // may be promoted. The ranking stage applies the result-budget cut.
        assert_eq!(selection.candidates.len(), window + 2);
        assert_eq!(
            selection
                .candidates
                .first()
                .map(|candidate| candidate.id.clone()),
            Some(anchor_id)
        );
        assert!(
            selection.promoted.contains(&control_id),
            "the in-window control sibling promotes"
        );
        assert!(
            !selection.promoted.contains(&edge_id),
            "a sibling at the window edge stays outside the scan window"
        );
        assert!(
            !selection.promoted.contains(&beyond_id),
            "a sibling beyond the window edge stays outside the scan window"
        );
    }

    #[test]
    fn displacement_follows_the_qualifying_sibling_count() {
        // One qualifying sibling (cap 2): exactly one head-tail slot is
        // displaced, and the sibling-material hit at the bottom of the head
        // keeps the last head slot.
        let limit = 15;
        let head = promotion_head(limit);
        let anchor = candidate("anchor", 1, 1, 1);
        let mut fused = vec![anchor];
        let mut entities = vec![stored("anchor", Some(SymbolType::Function))];
        let mut rank = 1;
        // Ranks 2..=9: droppable classes.
        while fused.len() < 9 {
            rank += 1;
            let name = format!("class{rank}");
            entities.push(stored(&name, Some(SymbolType::Class)));
            fused.push(weak_lexical_class(&name, rank));
        }
        // Rank 10: a sibling-material function at the bottom of the head —
        // the displacement walk reaches it first, so only the evidence bars
        // can keep it in place.
        let strong = candidate("strong_head_tail", 10, 10, 10);
        let strong_id = strong.id.clone();
        entities.push(stored("strong_head_tail", Some(SymbolType::Function)));
        fused.push(strong);
        // Rank 11: the single qualifying sibling.
        let sibling = candidate("lone_sibling", 11, 11, 11);
        let sibling_id = sibling.id.clone();
        entities.push(stored("lone_sibling", Some(SymbolType::Function)));
        fused.push(sibling);
        // Fill the rest of the cut with classes.
        while fused.len() < limit {
            rank += 1;
            let name = format!("tail{rank}");
            entities.push(stored(&name, Some(SymbolType::Class)));
            fused.push(weak_lexical_class(&name, rank));
        }
        let storage = WindowStorage {
            data: with_fragments(dataset(&entities), &fused),
            loads: std::sync::atomic::AtomicUsize::new(0),
        };
        let selection = expand(fused, limit, &storage).expect("expansion");
        // Exact head-tail layout under one qualifying sibling: the sibling
        // takes the first displaced slot, the sibling-material head hit keeps
        // the last head slot, and the droppable class slides behind the head.
        let ids = selection
            .candidates
            .iter()
            .map(|candidate| candidate.id.clone())
            .collect::<Vec<_>>();
        let position = |id: &crate::domain::EntityId| {
            ids.iter()
                .position(|candidate| candidate == id)
                .expect("emitted")
        };
        assert_eq!(
            position(&strong_id),
            head - 1,
            "the sibling-material head hit keeps the last head slot"
        );
        assert_eq!(
            position(&sibling_id),
            head - 2,
            "the lone sibling takes the first displaced slot"
        );
        let slid = storage
            .data
            .entities
            .get(&ids[head])
            .and_then(|stored| stored.entity.metadata())
            .and_then(|metadata| match metadata {
                EntityMetadata::Code(code) => code.symbol_name.as_deref(),
                EntityMetadata::Markdown(_) => None,
            });
        assert_eq!(
            slid,
            Some("class9"),
            "the droppable class slides behind the head"
        );
        assert_eq!(selection.promoted.len(), 1);
        assert_eq!(selection.candidates.len(), limit);
    }

    #[test]
    fn without_qualifying_siblings_the_fused_order_is_untouched() {
        // A confident anchor with a mixed head tail but no qualifying sibling
        // beyond it: nothing is promoted, so nothing may be reordered — the
        // displacement budget is zero when there is nothing to promote.
        let limit = 15;
        let anchor = candidate("anchor", 1, 1, 1);
        let anchor_id = anchor.id.clone();
        let mut fused = vec![anchor];
        let mut entities = vec![stored("anchor", Some(SymbolType::Function))];
        let mut rank = 1;
        while fused.len() < 8 {
            rank += 1;
            let name = format!("class{rank}");
            entities.push(stored(&name, Some(SymbolType::Class)));
            fused.push(class_candidate(&name, rank));
        }
        // Rank 9: a droppable class (deep lexical leg, so the evidence bars
        // alone do not protect it); rank 10: a sibling-material function.
        entities.push(stored("class9", Some(SymbolType::Class)));
        fused.push(weak_lexical_class("class9", 9));
        let strong = candidate("strong_head_tail", 10, 10, 10);
        let strong_id = strong.id.clone();
        entities.push(stored("strong_head_tail", Some(SymbolType::Function)));
        fused.push(strong);
        // Beyond the head: only classes — no qualifying sibling exists.
        while fused.len() < limit {
            rank += 1;
            let name = format!("tail{rank}");
            entities.push(stored(&name, Some(SymbolType::Class)));
            fused.push(class_candidate(&name, rank));
        }
        let storage = WindowStorage {
            data: with_fragments(dataset(&entities), &fused),
            loads: std::sync::atomic::AtomicUsize::new(0),
        };
        let selection = expand(fused, limit, &storage).expect("expansion");
        assert!(selection.promoted.is_empty());
        // The fused order is returned untouched: the anchor leads and the
        // rank-9 class stays ahead of the rank-10 function.
        let ids = selection
            .candidates
            .iter()
            .map(|candidate| candidate.id.clone())
            .collect::<Vec<_>>();
        assert_eq!(ids.first(), Some(&anchor_id));
        let class_position = storage
            .data
            .entities
            .get(&ids[8])
            .and_then(|stored| stored.entity.metadata())
            .and_then(|metadata| match metadata {
                EntityMetadata::Code(code) => code.symbol_name.as_deref(),
                EntityMetadata::Markdown(_) => None,
            });
        assert_eq!(
            class_position,
            Some("class9"),
            "no promotion means no reordering of the head tail"
        );
        assert!(ids.contains(&strong_id));
        assert_eq!(selection.candidates.len(), limit);
    }

    #[test]
    fn promotion_targets_the_head_window_not_the_cut_tail() {
        // With a large limit, siblings must land inside the head (the window
        // every consumer reads), not at the cut's tail.
        let limit = 40;
        let (fused, storage) = multi_answer_fused(limit);
        let selection = expand(fused, limit, &storage).expect("expansion");
        let names: Vec<&str> = selection
            .candidates
            .iter()
            .map(|candidate| selection_promoted_name(&storage.data, candidate))
            .collect();
        let head = promotion_head(limit);
        assert_eq!(&names[head - 2..head], &["sibling_a", "sibling_b"]);
        assert_eq!(selection.candidates.len(), limit);
    }

    #[test]
    fn best_rank_ignores_the_synthesized_symbol_route() {
        let candidate = candidate("anchor", 1, 40, 2);
        let mut traces = candidate.recall.clone();
        traces.push(recall(SearchRouteMode::Fts, 1, "fts.prefer-symbol"));
        let mut with_symbol_route = candidate.clone();
        with_symbol_route.recall = traces;
        // The symbol-filtered route must not satisfy the lexical bar alone.
        assert_eq!(
            best_rank(&with_symbol_route, SearchRouteMode::Fts),
            Some(40),
            "the synthesized prefer-symbol route is excluded"
        );
        assert_eq!(
            best_rank(&with_symbol_route, SearchRouteMode::Vector),
            Some(2)
        );
        assert_eq!(
            best_rank(&candidate, SearchRouteMode::Fts),
            Some(40),
            "the plain lexical route keeps its own rank"
        );
    }

    #[test]
    fn applicable_gates_on_legs_shape_and_head_room() {
        let natural = routes(QUERY);
        assert!(applicable(10, &natural, 30));
        // Single-leg plans cannot corroborate.
        assert!(!applicable(10, &natural[0..1], 30));
        // Identifier queries keep the plain cut.
        let identifier = routes("validateParameters");
        assert!(!applicable(10, &identifier, 30));
        // Nothing beyond the head to promote.
        assert!(!applicable(10, &natural, 10));
        assert!(!applicable(40, &natural, 10));
        // A cut of one leaves the anchor no room.
        assert!(!applicable(1, &natural, 30));
    }

    #[test]
    fn head_window_clamps_to_the_limit() {
        assert_eq!(promotion_head(40), PROMOTION_HEAD_LIMIT);
        assert_eq!(promotion_head(7), 7);
        assert_eq!(promotion_head(2), 2);
    }
}
