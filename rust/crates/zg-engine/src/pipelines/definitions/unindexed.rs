//! Schedule the same source lookup used by Lite.
use crate::{
    EngineResult,
    api::definitions::{DefinitionOptions, DefinitionResult},
    pipelines::pattern_search::PatternSearchService,
};

pub(super) async fn search(
    pattern: &PatternSearchService,
    options: &DefinitionOptions,
) -> EngineResult<DefinitionResult> {
    let root = options.root.clone();
    let lookup = options.lookup_options();
    pattern
        .run_source_lookup(options.signal.as_ref(), move |threads, signal| {
            zg_code::find::search_definitions(root.as_deref(), &lookup, Some(threads), || {
                signal.is_cancelled()
            })
        })
        .await
}
