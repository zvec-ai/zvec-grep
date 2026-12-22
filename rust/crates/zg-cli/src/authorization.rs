use std::io::{self, BufRead, Write};
use zg_engine::authorization::{IndexAuthorization, QueryAuthorization};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AuthorizationDecision {
    Once,
    Workspace,
    Cancel,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum QueryAuthorizationDecision {
    Once,
    Workspace,
    FtsOnly,
    Cancel,
}

pub(super) const WORKSPACE_SCOPE: [&str; 2] = [
    "Workspace access lets all remote embedding models and endpoints receive",
    "queries, text, code and images, including future watcher updates.",
];

/// Displays the remote indexing disclosure and reads one explicit decision.
///
/// # Errors
/// Returns terminal I/O errors. Empty, invalid, and EOF input cancel the operation.
pub fn prompt_index_authorization(
    targets: &[IndexAuthorization],
    input: impl BufRead,
    mut output: impl Write,
) -> io::Result<AuthorizationDecision> {
    writeln!(output, "Remote embedding authorization")?;
    for target in targets {
        let data = if target.images {
            "selected workspace files including images"
        } else {
            "selected workspace files"
        };
        write_destination(&mut output, target, data)?;
    }
    Ok(match read_decision(input, output, false)? {
        QueryAuthorizationDecision::Once => AuthorizationDecision::Once,
        QueryAuthorizationDecision::Workspace => AuthorizationDecision::Workspace,
        QueryAuthorizationDecision::Cancel | QueryAuthorizationDecision::FtsOnly => {
            AuthorizationDecision::Cancel
        }
    })
}

/// Displays query-specific consent choices before any remote operation.
/// # Errors
/// Returns terminal I/O errors. Empty, invalid, and EOF input cancel.
pub fn prompt_query_authorization(
    authorizations: &[QueryAuthorization],
    fts_fallback: bool,
    input: impl BufRead,
    mut output: impl Write,
) -> io::Result<QueryAuthorizationDecision> {
    writeln!(output, "Remote embedding authorization")?;
    for authorization in authorizations {
        let data = [
            authorization.query_text.then_some("query text"),
            authorization.query_image.then_some("query image"),
            authorization
                .workspace_content
                .then_some("selected workspace files"),
            authorization.workspace_images.then_some("workspace images"),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" and ");
        write_destination(&mut output, &authorization.target, &data)?;
    }
    read_decision(input, output, fts_fallback)
}

fn write_destination(
    output: &mut impl Write,
    target: &IndexAuthorization,
    data: &str,
) -> io::Result<()> {
    use crate::theme::{clean, display_path};
    writeln!(
        output,
        "  Send {data}?\n\n  Workspace  {}\n  Model      {}\n  Endpoint   {}\n",
        clean(&display_path(&target.root)),
        clean(&target.model),
        clean(&target.endpoint_host)
    )
}

fn read_decision(
    mut input: impl BufRead,
    mut output: impl Write,
    fts_fallback: bool,
) -> io::Result<QueryAuthorizationDecision> {
    let (choices, last) = if fts_fallback {
        ("3. Use FTS only\n  4. Cancel", 4)
    } else {
        ("3. Cancel", 3)
    };
    for line in WORKSPACE_SCOPE {
        writeln!(output, "  {line}")?;
    }
    writeln!(
        output,
        "  ! API charges may apply.\n\n  1. Allow once\n  2. Allow for this workspace\n  {choices}"
    )?;
    write!(output, "Choose [1-{last}] (blank cancels): ")?;
    output.flush()?;
    let mut answer = String::new();
    input.read_line(&mut answer)?;
    Ok(match answer.trim() {
        "1" => QueryAuthorizationDecision::Once,
        "2" => QueryAuthorizationDecision::Workspace,
        "3" if fts_fallback => QueryAuthorizationDecision::FtsOnly,
        _ => QueryAuthorizationDecision::Cancel,
    })
}

/// Converts every route to FTS and prevents any refresh from sending file data.
pub fn use_fts_only(request: &mut zg_engine::api::context::ContextOptions) {
    use zg_engine::api::context::options::{ContextRoute, ContextRouteMode, RefreshPolicy};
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
    request.refresh = Some(RefreshPolicy::Off);
    request.auto_update = false;
    request.allow_remote = false;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fts_fallback_preserves_queries_and_filters_and_disables_refresh() {
        use zg_engine::api::context::{
            ContextOptions,
            options::{ContextRoute, ContextRouteMode, RefreshPolicy},
        };
        let mut request = ContextOptions {
            query: Some("primary".into()),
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
        use_fts_only(&mut request);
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

    #[test]
    fn query_prompt_offers_fts_without_granting_remote_consent() {
        let target = IndexAuthorization {
            images: false,
            index_dir: None,
            root: std::env::temp_dir().join("docs"),
            workspace_roots: vec![std::env::temp_dir().join("docs")],
            model: "qwen/text-embedding-v4".into(),
            endpoint: "https://dashscope.aliyuncs.com/embeddings".into(),
            endpoint_host: "dashscope.aliyuncs.com".into(),
        };
        let authorization = QueryAuthorization {
            target,
            query_text: true,
            query_image: false,
            workspace_images: false,
            workspace_content: false,
        };
        for (answer, expected) in [
            ("1\n", QueryAuthorizationDecision::Once),
            ("2\n", QueryAuthorizationDecision::Workspace),
            ("3\n", QueryAuthorizationDecision::FtsOnly),
            ("4\n", QueryAuthorizationDecision::Cancel),
            ("invalid\n", QueryAuthorizationDecision::Cancel),
            ("\n", QueryAuthorizationDecision::Cancel),
            ("", QueryAuthorizationDecision::Cancel),
        ] {
            let mut output = Vec::new();
            assert_eq!(
                prompt_query_authorization(
                    std::slice::from_ref(&authorization),
                    true,
                    answer.as_bytes(),
                    &mut output
                )
                .expect("prompt"),
                expected
            );
        }
        let mut output = Vec::new();
        let decision = prompt_query_authorization(
            std::slice::from_ref(&authorization),
            true,
            "3\n".as_bytes(),
            &mut output,
        )
        .expect("prompt");
        assert_eq!(decision, QueryAuthorizationDecision::FtsOnly);
        let text = String::from_utf8(output).expect("UTF-8");
        assert!(text.contains("Send query text?"));
        assert!(text.contains("all remote embedding models and endpoints"));
        assert!(text.contains("images, including future watcher updates"));
        assert!(text.contains("  3. Use FTS only\n  4. Cancel\nChoose [1-4] (blank cancels): "));

        let image = QueryAuthorization {
            target: IndexAuthorization {
                images: true,
                model: "qwen/qwen3-vl-embedding".into(),
                endpoint: "https://images.example.test/embeddings".into(),
                endpoint_host: "images.example.test".into(),
                ..authorization.target.clone()
            },
            query_image: true,
            workspace_images: true,
            query_text: false,
            workspace_content: false,
        };
        let mut output = Vec::new();
        let decision = prompt_query_authorization(
            &[authorization, image],
            false,
            "3\n".as_bytes(),
            &mut output,
        )
        .expect("image prompt");
        assert_eq!(decision, QueryAuthorizationDecision::Cancel);
        let text = String::from_utf8(output).expect("UTF-8");
        assert!(text.contains("Send query text?"));
        assert!(text.contains("dashscope.aliyuncs.com"));
        assert!(text.contains("Send query image and workspace images?"));
        assert!(text.contains("images.example.test"));
        assert_eq!(text.matches("Choose [").count(), 1);
        assert!(text.contains("3. Cancel\nChoose [1-3]"));
        assert!(!text.contains("Use FTS only"));
    }

    #[test]
    fn index_prompt_discloses_target_and_requires_explicit_consent() {
        let target = IndexAuthorization {
            images: false,
            index_dir: None,
            root: "/workspace/docs".into(),
            workspace_roots: vec!["/workspace/docs".into()],
            model: "qwen/text-embedding-v4".into(),
            endpoint: "https://dashscope.aliyuncs.com/embeddings".into(),
            endpoint_host: "dashscope.aliyuncs.com".into(),
        };
        let vision = IndexAuthorization {
            images: true,
            model: "qwen/qwen3-vl-embedding".into(),
            endpoint: "https://images.example.test/embeddings".into(),
            endpoint_host: "images.example.test".into(),
            ..target.clone()
        };
        let targets = [target, vision];
        for (answer, expected) in [
            ("1\n", AuthorizationDecision::Once),
            ("2\n", AuthorizationDecision::Workspace),
            ("3\n", AuthorizationDecision::Cancel),
            ("\n", AuthorizationDecision::Cancel),
            ("invalid\n", AuthorizationDecision::Cancel),
            ("", AuthorizationDecision::Cancel),
        ] {
            let mut output = Vec::new();
            assert_eq!(
                prompt_index_authorization(&targets, answer.as_bytes(), &mut output)
                    .expect("prompt"),
                expected
            );
            let text = String::from_utf8(output).expect("UTF-8 prompt");
            assert!(text.contains("Send selected workspace files?\n\n  Workspace  /workspace/docs\n  Model      qwen/text-embedding-v4\n  Endpoint   dashscope.aliyuncs.com"));
            assert!(text.contains("Send selected workspace files including images?"));
            assert!(text.contains("qwen/qwen3-vl-embedding"));
            assert!(text.contains("images.example.test"));
            assert_eq!(text.matches("Choose [").count(), 1);
            assert!(text.ends_with(
                "  1. Allow once\n  2. Allow for this workspace\n  3. Cancel\nChoose [1-3] (blank cancels): "
            ));
        }
    }

    #[test]
    fn authorization_disclosure_does_not_execute_terminal_controls() {
        let target = IndexAuthorization {
            images: false,
            index_dir: None,
            root: "/workspace/docs".into(),
            workspace_roots: vec!["/workspace/docs".into()],
            model: "remote/\x1b[2Jmodel".into(),
            endpoint: "https://example.test/embeddings".into(),
            endpoint_host: "example.test\r\nfake prompt".into(),
        };
        let mut output = Vec::new();
        assert_eq!(
            prompt_index_authorization(
                std::slice::from_ref(&target),
                "\x1b\n".as_bytes(),
                &mut output
            )
            .expect("prompt"),
            AuthorizationDecision::Cancel
        );
        let text = String::from_utf8(output).expect("UTF-8 prompt");
        assert!(!text.contains('\x1b'));
        assert!(!text.contains("\nfake prompt"));
    }
}
