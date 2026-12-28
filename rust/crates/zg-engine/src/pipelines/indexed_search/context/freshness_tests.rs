use super::*;
use crate::{
    domain::{
        ByteRange, Entity, EntityFragment, EntityId, FileRecord, FragmentId, IndexState, ScanRules,
        WorkspaceLayout,
    },
    pipelines::freshness::tests::{SOURCE_READS, fixture},
};
use std::fs;

fn response(root: &Path, file: &FileRecord) -> ContextResult {
    let workspace = Workspace::new(
        root,
        WorkspaceLayout::new(root).expect("layout"),
        ScanRules::default(),
        crate::workspace::CURRENT_INDEX_VERSION,
        None,
        0,
        0,
        None,
        IndexState::Disabled,
    )
    .expect("workspace");
    let request = normalize_context_request(&ContextOptions {
        queries: vec!["first".into(), "second".into()],
        ..ContextOptions::default()
    })
    .expect("request");
    let searches = (0..2)
        .map(|group| SearchPlanResult {
            routes: Vec::new(),
            timings: Vec::new(),
            hits: (0..10)
                .map(|index| {
                    let start = group * 10 + index;
                    let range = Range::Byte(ByteRange::new(start, start + 1).expect("range"));
                    let content = Content::Text("a".into());
                    let id = EntityId::new(file.id(), &content, &range).expect("entity ID");
                    let fragment = EntityFragment {
                        id: FragmentId::new(&id, 0),
                        range: Range::Full,
                    };
                    SearchHit {
                        file: file.clone(),
                        entity: Entity::new(id, file.id(), range, content, None, vec![fragment])
                            .expect("entity")
                            .search_projection(),
                        evidence: Vec::new(),
                        nested_excerpt: None,
                        covered_hits: Vec::new(),
                        rank: usize::try_from(index + 1).expect("rank"),
                        score: 1.0,
                        matched_by: MatchedBy::Fts,
                        trace: None,
                    }
                })
                .collect(),
            stage_trace: None,
        })
        .collect();
    let pool = IndexResultGroup {
        kinds: vec![CollectionKind::Text],
        models: vec![],
        item_start: 0,
        item_count: 0,
    };
    build_context_result(root, &workspace, &request, vec![(pool, searches)], 10).expect("response")
}

#[test]
fn touched_source_is_checked_once_per_response() {
    let (directory, file) = fixture();
    SOURCE_READS.set((0, 0));
    let result = response(directory.path(), &file);
    assert_eq!(result.items.len(), 20);
    assert_eq!(result.group_results.len(), 2);
    assert!(
        result
            .items
            .iter()
            .all(|item| item.status == ContextItemStatus::Fresh)
    );
    assert_eq!(SOURCE_READS.get(), (1, 4 * 1024 * 1024));
    SOURCE_READS.set((0, 0));
    fs::write(
        directory.path().join("source.txt"),
        vec![b'b'; 4 * 1024 * 1024],
    )
    .expect("same-size edit");
    let edited = response(directory.path(), &file);
    assert_eq!(edited.items.len(), 20);
    assert!(
        edited
            .items
            .iter()
            .all(|item| item.status == ContextItemStatus::PossiblyStale)
    );
    assert_eq!(SOURCE_READS.get(), (1, 4 * 1024 * 1024));
}
