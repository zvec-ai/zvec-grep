use zg_engine::authorization::{AuthorizationDataScope, IndexAuthorization};

/// Describe every data category covered by a setup prompt for one destination.
#[must_use]
pub fn setup_authorization_data(target: &IndexAuthorization, query_after: bool) -> String {
    let mut categories = vec!["selected workspace text"];
    if target.images {
        categories.push("images from standalone files");
    }
    if target
        .data_scopes
        .contains(&AuthorizationDataScope::DocumentMedia)
    {
        categories.push("embedded document images and rendered formula PNGs (document_media)");
    }
    if query_after {
        categories.push("query text");
    }
    categories.join(", ")
}

/// Converts every route to FTS and prevents any refresh from sending file data.
pub fn use_fts_only(request: &mut zg_engine::api::context::ContextOptions) {
    use zg_engine::api::context::options::{
        CollectionKind, ContextRoute, ContextRouteMode, RefreshPolicy,
    };
    let queries = request
        .query
        .take()
        .into_iter()
        .chain(std::mem::take(&mut request.queries));
    request.routes.extend(queries.map(|query| ContextRoute {
        mode: ContextRouteMode::Fts,
        query,
    }));
    for route in &mut request.routes {
        route.mode = ContextRouteMode::Fts;
    }
    request
        .target_kinds
        .retain(|kind| *kind != CollectionKind::Image);
    request.refresh = Some(RefreshPolicy::Off);
    request.auto_update = false;
    request.allow_remote = false;
    request.allow_remote_media = false;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_discloses_each_category_at_a_shared_destination() {
        let mut target = IndexAuthorization {
            images: false,
            index_dir: None,
            root: std::path::PathBuf::new(),
            workspace_roots: vec![],
            model: "vision".into(),
            endpoint: "https://example.test".into(),
            endpoint_host: "example.test".into(),
            data_scopes: vec![AuthorizationDataScope::TextCode],
        };
        assert_eq!(
            setup_authorization_data(&target, false),
            "selected workspace text"
        );
        target
            .data_scopes
            .push(AuthorizationDataScope::DocumentMedia);
        for images in [false, true] {
            target.images = images;
            for query_after in [false, true] {
                let data = setup_authorization_data(&target, query_after);
                assert!(data.contains("selected workspace text"));
                assert!(data.contains("embedded document images"));
                assert!(data.contains("rendered formula PNGs (document_media)"));
                assert_eq!(data.contains("standalone files"), images);
                assert_eq!(data.contains("query text"), query_after);
            }
        }
    }

    #[test]
    fn fts_fallback_preserves_queries_and_filters_and_disables_refresh() {
        use zg_engine::api::context::{
            ContextOptions,
            options::{CollectionKind, ContextRoute, ContextRouteMode, RefreshPolicy},
        };
        let mut request = ContextOptions {
            query: Some("primary".into()),
            target_kinds: vec![CollectionKind::Image, CollectionKind::Text],
            queries: vec!["second".into()],
            routes: vec![ContextRoute {
                mode: ContextRouteMode::Vector,
                query: "vector".into(),
            }],
            limit: Some(7),
            filter: zg_engine::api::context::options::QueryFilter {
                globs: vec!["*.rs".into()],
                ..Default::default()
            },
            fuse: true,
            refresh: Some(RefreshPolicy::Wait),
            ..ContextOptions::default()
        };
        assert!(request.can_use_fts_only());
        use_fts_only(&mut request);
        assert_eq!(request.target_kinds, [CollectionKind::Text]);
        assert!(request.query.is_none() && request.queries.is_empty());
        assert_eq!(
            request
                .routes
                .iter()
                .map(|r| r.query.as_str())
                .collect::<Vec<_>>(),
            ["vector", "primary", "second"]
        );
        assert!(
            request
                .routes
                .iter()
                .all(|r| r.mode == ContextRouteMode::Fts)
        );
        assert_eq!(request.limit, Some(7));
        assert_eq!(request.filter.globs[0].pattern, "*.rs");
        assert!(request.fuse);
        assert!(!request.auto_update && !request.allow_remote);
        assert_eq!(request.refresh, Some(RefreshPolicy::Off));
    }
}
