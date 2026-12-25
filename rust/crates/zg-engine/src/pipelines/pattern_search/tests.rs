use std::{
    fs,
    path::{Path, PathBuf},
};

use super::types::{PatternMatch, PatternSearchReply, PatternSearchRequest, ScanOptions};
use tempfile::TempDir;

use super::{
    DEFAULT_MAX_SEARCH_THREADS, PatternSearchService, TextRange, default_worker_threads,
    expand_context, worker_threads_for_search,
};

fn request(pattern: &str) -> PatternSearchRequest {
    PatternSearchRequest {
        patterns: vec![pattern.to_owned()],
        ..PatternSearchRequest::default()
    }
}

async fn search(
    service: &PatternSearchService,
    root: &Path,
    request: &PatternSearchRequest,
) -> PatternSearchReply {
    service
        .search(root, request)
        .await
        .expect("embedded search")
}

#[tokio::test]
async fn candidate_hints_merge_matching_lines_and_reset_between_files() {
    let dir = TempDir::new().expect("workspace");
    let root = dir.path();
    for (file, text) in [
        ("a.rs", "target();\r\nfn target() {}\r\n"),
        ("b.rs", "target();\ntarget();\nfn target() {}"),
        ("c.rs", "fn target() {}\ntarget();"),
        ("d.rs", "unrelated"),
        ("e.rs", "target();"),
    ] {
        fs::write(root.join(file), text).expect("source");
    }
    // A long use must not hide the next matching line or leave text in the next file's hint.
    fs::write(
        root.join("long.rs"),
        format!("// target {}\nfn target() {{}}\n", "x".repeat(1024 * 1024)),
    )
    .expect("long matching line");
    let mut request = request("target");
    request.options.matching.fixed_strings = true;
    request.options.matching.max_count = Some(2);
    let (files, _) = PatternSearchService::new()
        .with_worker_threads(1)
        .search_candidates(root, request, |line, _| line == "fn target() {}")
        .await
        .expect("collect candidates");
    let hints: Vec<_> = files
        .iter()
        .map(|file| (file.relative_path.as_path(), file.preferred))
        .collect();
    assert_eq!(
        hints,
        [
            (Path::new("a.rs"), true),
            (Path::new("b.rs"), false),
            (Path::new("c.rs"), true),
            (Path::new("e.rs"), false),
            (Path::new("long.rs"), true),
        ]
    );
}

#[tokio::test]
async fn file_filter_excludes_both_text_matches_and_deferred_documents() {
    let dir = TempDir::new().expect("workspace");
    let root = dir.path();
    fs::write(root.join("test.py"), "def known(): pass").expect("source");
    fs::write(root.join("asset.json"), r#"{"known":1}"#).expect("JSON");
    fs::write(root.join("asset.pdf"), "known").expect("PDF");

    let service = PatternSearchService::new();
    let mut request = request("known");
    let all = search(&service, root, &request).await;
    assert_eq!(all.matches.len(), 2);
    assert_eq!(all.deferred.expect("deferred PDF").paths.len(), 1);

    request.file_filter = Some(|path| path.extension().is_some_and(|ext| ext == "py"));
    let filtered = search(&service, root, &request).await;
    assert_eq!(filtered.matches.len(), 1);
    assert_eq!(filtered.matches[0].relative_path(), Path::new("test.py"));
    assert!(filtered.deferred.is_none());
}

#[tokio::test]
async fn deferred_documents_use_the_pattern_file_from_the_original_walk() {
    use super::extracted::{ExtractedFileState, ExtractedMatcher};
    let dir = TempDir::new().expect("workspace");
    let root = dir.path();
    fs::write(root.join("patterns"), "first\n").expect("pattern file");
    fs::write(root.join("a.pdf"), "first\nsecond\n").expect("raw PDF");
    let mut request = PatternSearchRequest {
        paths: vec!["a.pdf".into()],
        ..PatternSearchRequest::default()
    };
    request
        .options
        .matching
        .pattern_files
        .push("patterns".into());
    let service = PatternSearchService::new();
    let sources = search(&service, root, &request)
        .await
        .deferred
        .expect("deferred PDF");
    fs::write(root.join("patterns"), "second\n").expect("change pattern file");
    let hits = ExtractedMatcher::new(&sources.plan, &request)
        .expect("matcher")
        .search("first\nsecond\n", 0, &mut ExtractedFileState::default())
        .expect("indexed text");
    let raw = service
        .search_raw(root, &request, sources.paths, sources.plan)
        .await
        .expect("raw fallback");
    for matches in [hits, raw.matches] {
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].content(), "first");
    }
}

#[test]
fn default_threads_match_ripgrep_heuristic() {
    let expected = std::thread::available_parallelism()
        .map_or(1, std::num::NonZeroUsize::get)
        .min(DEFAULT_MAX_SEARCH_THREADS);
    assert_eq!(default_worker_threads(), expected);
}

#[test]
fn single_file_search_forces_one_worker() {
    let root = TempDir::new().expect("temp dir");
    fs::write(root.path().join("a.txt"), "needle\n").expect("fixture");
    fs::create_dir(root.path().join("src")).expect("fixture directory");

    let mut single_file = request("needle");
    single_file.paths = vec![PathBuf::from("a.txt")];
    assert_eq!(worker_threads_for_search(root.path(), &single_file, 8), 1);

    let mut single_directory = request("needle");
    single_directory.paths = vec![PathBuf::from("src")];
    assert_eq!(
        worker_threads_for_search(root.path(), &single_directory, 8),
        8
    );

    let mut multiple_paths = request("needle");
    multiple_paths.paths = vec![PathBuf::from("a.txt"), PathBuf::from("src")];
    assert_eq!(
        worker_threads_for_search(root.path(), &multiple_paths, 8),
        8
    );
    assert_eq!(
        worker_threads_for_search(&root.path().join("a.txt"), &request("needle"), 8),
        1
    );
}

#[tokio::test]
async fn size_limit_applies_to_explicit_and_discovered_files() {
    let root = TempDir::new().expect("workspace");
    fs::write(root.path().join("source.txt"), "needle\n").expect("source file");
    fs::write(root.path().join("empty.txt"), "").expect("empty file");
    for threads in [1, 2] {
        let service = PatternSearchService::new().with_worker_threads(threads);
        for paths in [
            Vec::new(),
            vec![PathBuf::from("source.txt"), PathBuf::from("empty.txt")],
        ] {
            let mut request = request("needle");
            request.paths = paths;
            for (limit, count) in [(0, 0), (1, 0), (7, 1)] {
                request.options.max_file_size_bytes = Some(limit);
                let reply = search(&service, root.path(), &request).await;
                assert_eq!(reply.matches.len(), count);
            }
        }
    }
}

#[tokio::test]
async fn searches_in_process_and_reports_utf8_byte_columns() {
    let root = TempDir::new().expect("temp dir");
    std::fs::write(
        root.path().join("a.txt"),
        "before\nlet x = \"😀你好\";\nafter\n",
    )
    .expect("fixture");
    let reply = search(&PatternSearchService::new(), root.path(), &request("你好")).await;

    assert_eq!(reply.diagnostics.backend, "grep");
    assert_eq!(reply.matches.len(), 1);
    assert_eq!(reply.matches[0].relative_path(), Path::new("a.txt"));
    let range = reply.matches[0].range;
    assert_eq!(range.start_line(), 2);
    assert_eq!(range.start_byte_column(), 13);
    assert_eq!(range.end_byte_column(), 19);
    assert_eq!(range.start_byte_offset(), 20);
    assert_eq!(range.end_byte_offset(), 26);
}

#[tokio::test]
async fn multiline_matches_preserve_crlf_and_half_open_coordinates() {
    let root = TempDir::new().expect("temp dir");
    let text = "before\r\n中😀\r\n尾\r\nafter\r\n";
    fs::write(root.path().join("a.txt"), text).expect("fixture");
    let mut request = request("中😀\\r\\n|尾");
    request.options.matching.multiline = true;
    let reply = search(&PatternSearchService::new(), root.path(), &request).await;
    assert_eq!(reply.matches.len(), 2);
    let start = text.find('中').expect("first match");
    let end = text.find('尾').expect("second match");
    assert_eq!(
        reply.matches[0].range,
        TextRange::from_coordinates(start, end, 2, 3, 0, 0).expect("half-open range")
    );
    assert_eq!(reply.matches[0].content(), "中😀");
    assert_eq!(
        reply.matches[1].range,
        TextRange::from_coordinates(end, end + '尾'.len_utf8(), 3, 3, 0, 3)
            .expect("next line range")
    );
    assert_eq!(reply.matches[1].content(), "尾");
}

#[tokio::test]
async fn byte_matches_skip_partial_characters_without_losing_later_lines() {
    let root = TempDir::new().expect("temp dir");
    let text = "中😀\r\nneedle\r\n";
    fs::write(root.path().join("a.txt"), text).expect("fixture");
    let mut request = request("\\xE4|needle");
    request.options.matching.no_unicode = true;
    let reply = search(&PatternSearchService::new(), root.path(), &request).await;
    assert_eq!(reply.matches.len(), 1);
    let start = text.find("needle").expect("complete match");
    assert_eq!(
        reply.matches[0].range,
        TextRange::from_coordinates(start, start + 6, 2, 2, 0, 6).expect("complete range")
    );
    assert_eq!(reply.matches[0].content(), "needle");
}

#[tokio::test]
async fn inverted_matches_keep_valid_lines_and_honor_count_before_invalid_utf8() {
    let root = TempDir::new().expect("temp dir");
    fs::write(
        root.path().join("a.txt"),
        b"skip\r\nfirst\r\n\xff\r\nlast\r\n",
    )
    .expect("fixture");
    let mut request = request("skip");
    request.options.matching.invert_match = true;
    request.options.matching.crlf = true;
    let service = PatternSearchService::new();
    let reply = search(&service, root.path(), &request).await;
    assert_eq!(reply.matches.len(), 2);
    for (item, (start, end, line, content)) in reply
        .matches
        .iter()
        .zip([(6, 11, 2, "first"), (16, 20, 4, "last")])
    {
        assert_eq!(
            item.range,
            TextRange::from_coordinates(start, end, line, line, 0, content.len())
                .expect("valid line range")
        );
        assert_eq!(item.content(), content);
    }
    request.options.matching.max_count = Some(1);
    let limited = search(&service, root.path(), &request).await;
    assert_eq!(limited.matches.len(), 1);
    assert_eq!(limited.matches[0].content(), "first");
    assert!(limited.diagnostics.truncated);
}

#[tokio::test]
async fn decodes_unicode_sources_strictly_and_preserves_context_line_endings() {
    let root = TempDir::new().expect("temp dir");
    let text = "前😀\r\nlet x = \"😀你好\";\r\n尾巴\r\n";
    let fixtures = [
        [b"\xef\xbb\xbf".as_slice(), text.as_bytes()].concat(),
        [
            b"\xff\xfe".as_slice(),
            &text
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>(),
        ]
        .concat(),
        [
            b"\xfe\xff".as_slice(),
            &text
                .encode_utf16()
                .flat_map(u16::to_be_bytes)
                .collect::<Vec<_>>(),
        ]
        .concat(),
        [
            b"\xff\xfe\0\0".as_slice(),
            &text
                .chars()
                .flat_map(|character| u32::from(character).to_le_bytes())
                .collect::<Vec<_>>(),
        ]
        .concat(),
        [
            b"\0\0\xfe\xff".as_slice(),
            &text
                .chars()
                .flat_map(|character| u32::from(character).to_be_bytes())
                .collect::<Vec<_>>(),
        ]
        .concat(),
    ];
    for (index, bytes) in fixtures.iter().enumerate() {
        fs::write(root.path().join(format!("source-{index}.txt")), bytes).expect("fixture");
    }
    fs::write(
        root.path().join("invalid.txt"),
        b"\xff\xfe\x60\x4f\x7d\x59\x00\xd8",
    )
    .expect("invalid UTF-16 fixture");
    let mut request = request("你好");
    request.options.matching.before_context = 1;
    request.options.matching.after_context = 1;
    let reply = search(&PatternSearchService::new(), root.path(), &request).await;
    assert_eq!(reply.matches.len(), fixtures.len());
    for item in reply.matches {
        assert_eq!(
            item.content(),
            text.strip_suffix("\r\n").expect("final newline")
        );
        assert_eq!(item.range.start_line(), 1);
        assert_eq!(item.range.end_line(), 3);
        assert_eq!(item.range.end_byte_column(), "尾巴".len());
        assert_eq!(item.content_range, item.range);
        assert_eq!(
            crate::utils::slice_text(
                text,
                item.range.start_byte_offset(),
                item.range.end_byte_offset()
            )
            .expect("context range"),
            item.content()
        );
        let excerpt = item.excerpt_range.expect("matched span");
        assert_eq!(excerpt.start_line(), 2);
        assert_eq!(excerpt.start_byte_column(), 13);
        assert_eq!(excerpt.end_byte_column(), 19);
        assert_eq!(
            crate::utils::slice_text(text, excerpt.start_byte_offset(), excerpt.end_byte_offset())
                .expect("matched range"),
            "你好"
        );
        let line = text.lines().nth(1).expect("matched line");
        assert_eq!(
            &line[excerpt.start_byte_column()..excerpt.end_byte_column()],
            "你好"
        );
    }
}

#[test]
fn context_preserves_a_half_open_match_ending_at_the_next_line() {
    let root = TempDir::new().expect("temp dir");
    let text = "前😀\r\nlet x = \"😀你好\";\r\n尾巴\r\n";
    fs::write(root.path().join("source-0.txt"), text).expect("fixture");
    let mut request = request("你好");
    request.options.matching.before_context = 1;
    let start = text.find("let").expect("matched line");
    let end = text.find("尾巴").expect("following line");
    let range =
        TextRange::from_coordinates(start, end, 2, 3, 0, 0).expect("span including newline");
    let mut items = [PatternMatch::new(
        root.path().join("source-0.txt"),
        "source-0.txt".into(),
        range,
        crate::utils::text_range_from_offsets(
            text,
            &crate::utils::line_byte_offsets(text),
            start,
            start + text[start..end].trim_end_matches("\r\n").len(),
        )
        .expect("visible source range"),
        text[start..end].trim_end_matches("\r\n").to_owned(),
    )];
    items[0].rank = 1;
    request.options.matching.after_context = 0;
    expand_context(&mut items, &request);
    assert_eq!(items[0].content(), &text[..end]);
    assert_eq!(items[0].content_range, items[0].range);
    assert_eq!(items[0].excerpt_range, Some(range));
    assert_eq!(items[0].range.end_line(), 3);
    assert_eq!(items[0].range.end_byte_column(), 0);
    assert_eq!(
        crate::utils::slice_text(
            text,
            items[0].range.start_byte_offset(),
            items[0].range.end_byte_offset(),
        )
        .expect("context range"),
        items[0].content()
    );
}

#[test]
fn revision_context_keeps_match_offsets_and_real_blank_lines() {
    let text = "before\nneedle \t\r\n\n";
    let lines = crate::utils::line_byte_offsets(text);
    let span = |start, end| {
        crate::utils::text_range_from_offsets(text, &lines, start, end).expect("valid range")
    };
    let excerpt = span(lines[1], lines[2]);
    let mut request = request(r"needle \t\r\n");
    request.revision = Some("HEAD".into());
    request.options.matching.before_context = 1;
    for (after, expected) in [(0, "before\nneedle \t\r"), (1, "before\nneedle \t\r\n")] {
        request.options.matching.after_context = after;
        let mut item = PatternMatch::new(
            "file".into(),
            "file".into(),
            excerpt,
            span(lines[1], lines[2] - 1),
            "needle \t\r".to_owned(),
        );
        item.match_ranges.push(excerpt);
        super::expand_context_with(std::slice::from_mut(&mut item), &request, |_| {
            super::ContextSource::from_bytes(text.as_bytes())
        });
        assert_eq!(item.content(), expected);
        assert_eq!(item.content_range, span(0, expected.len()));
        assert_eq!(item.range, span(0, lines[2]));
        assert_eq!(item.excerpt_range, Some(excerpt));
        assert_eq!(item.match_ranges, [excerpt]);
    }
}

#[tokio::test]
async fn honors_ignore_hidden_glob_type_and_hard_exclusions() {
    let root = TempDir::new().expect("temp dir");
    fs::create_dir_all(root.path().join(".git")).expect("git dir");
    fs::create_dir_all(root.path().join(".hidden")).expect("hidden dir");
    fs::write(root.path().join(".git/config"), "needle").expect("git fixture");
    fs::write(root.path().join(".hidden/keep.rs"), "needle").expect("hidden fixture");
    fs::write(root.path().join("keep.rs"), "needle").expect("rust fixture");
    fs::write(root.path().join("drop.txt"), "needle").expect("text fixture");
    fs::write(root.path().join(".gitignore"), "ignored.rs\n").expect("ignore fixture");
    fs::write(root.path().join("ignored.rs"), "needle").expect("ignored fixture");

    let mut typed = request("needle");
    typed.options = ScanOptions {
        hidden: true,
        file_types: vec!["rust".to_owned()],
        ..ScanOptions::default()
    };
    let reply = search(&PatternSearchService::new(), root.path(), &typed).await;
    let paths = reply
        .matches
        .iter()
        .map(PatternMatch::relative_path)
        .collect::<Vec<_>>();
    assert_eq!(paths, [Path::new(".hidden/keep.rs"), Path::new("keep.rs")]);

    typed.options.globs = vec!["!/keep.rs".to_owned()];
    let reply = search(&PatternSearchService::new(), root.path(), &typed).await;
    assert_eq!(reply.matches.len(), 1);
    assert_eq!(
        reply.matches[0].relative_path(),
        Path::new(".hidden/keep.rs")
    );
}

#[tokio::test]
async fn supports_fixed_word_case_patterns_files_context_and_limits() {
    let root = TempDir::new().expect("temp dir");
    fs::write(
        root.path().join("a.txt"),
        "before\nNeedle.+ exact\nneedle.+ suffix\nafter\n",
    )
    .expect("fixture");
    fs::write(root.path().join("patterns"), "needle.+\n").expect("patterns");
    let mut request = PatternSearchRequest {
        limit: Some(1),
        ..PatternSearchRequest::default()
    };
    request.options = ScanOptions {
        matching: crate::api::context::options::RgOptions {
            pattern_files: vec![Path::new("patterns").to_path_buf()],
            fixed_strings: true,
            ignore_case: true,
            word_regexp: true,
            before_context: 1,
            after_context: 1,
            ..Default::default()
        },
        ..ScanOptions::default()
    };

    let reply = search(&PatternSearchService::new(), root.path(), &request).await;
    assert_eq!(reply.matches.len(), 1);
    assert!(reply.diagnostics.truncated);
    assert_eq!(reply.matches[0].range.start_line(), 1);
    assert_eq!(
        reply.matches[0]
            .excerpt_range
            .as_ref()
            .expect("excerpt")
            .start_line(),
        2
    );
    assert_eq!(
        reply.matches[0].content(),
        "before\nNeedle.+ exact\nneedle.+ suffix"
    );
}

#[tokio::test]
async fn supports_line_anchors_and_deduplicates_patterns() {
    let root = TempDir::new().expect("temp dir");
    fs::write(root.path().join("a.txt"), "prefix foo\nfoo\nfoo suffix\n").expect("fixture");
    fs::write(root.path().join("patterns"), "^foo$\n^foo$\n").expect("patterns");
    let mut request = request("^foo$");
    request
        .options
        .matching
        .pattern_files
        .push(PathBuf::from("patterns"));

    let reply = search(&PatternSearchService::new(), root.path(), &request).await;
    assert_eq!(reply.matches.len(), 1);
    assert_eq!(reply.matches[0].range.start_line(), 2);
    assert_eq!(reply.matches[0].content(), "foo");
}

#[tokio::test]
async fn parallel_search_keeps_results_in_deterministic_path_order() {
    let root = TempDir::new().expect("temp dir");
    for index in (0..32).rev() {
        let directory = root.path().join(format!("dir-{index:02}"));
        fs::create_dir(&directory).expect("fixture directory");
        fs::write(directory.join("match.txt"), "needle\n").expect("fixture file");
    }

    let reply = search(
        &PatternSearchService::new().with_worker_threads(4),
        root.path(),
        &request("needle"),
    )
    .await;
    let actual = reply
        .matches
        .iter()
        .map(|item| item.relative_path().to_path_buf())
        .collect::<Vec<_>>();
    let expected = (0..32)
        .map(|index| PathBuf::from(format!("dir-{index:02}/match.txt")))
        .collect::<Vec<_>>();
    assert_eq!(actual, expected);
}

#[tokio::test]
async fn no_ignore_disables_gitignore_ignore_and_rgignore_files() {
    let root = TempDir::new().expect("temp dir");
    fs::create_dir(root.path().join(".git")).expect("git repository marker");
    fs::write(root.path().join(".gitignore"), "git.txt\n").expect("gitignore");
    fs::write(root.path().join(".ignore"), "ignore.txt\n").expect("ignore");
    fs::write(root.path().join(".rgignore"), "rg.txt\n").expect("rgignore");
    for name in ["git.txt", "ignore.txt", "rg.txt"] {
        fs::write(root.path().join(name), "needle\n").expect("fixture");
    }

    let ignored = search(
        &PatternSearchService::new(),
        root.path(),
        &request("needle"),
    )
    .await;
    assert!(ignored.matches.is_empty());

    let mut unfiltered = request("needle");
    unfiltered.options.no_ignore = true;
    let reply = search(&PatternSearchService::new(), root.path(), &unfiltered).await;
    assert_eq!(reply.matches.len(), 3);
}

#[tokio::test]
async fn path_rules_match_search_paths_with_a_current_directory_prefix() {
    let root = TempDir::new().expect("temp dir");
    fs::create_dir(root.path().join("src")).expect("src dir");
    fs::create_dir(root.path().join("docs")).expect("docs dir");
    fs::write(root.path().join("src/keep.rs"), "needle\n").expect("src fixture");
    fs::write(root.path().join("docs/drop.rs"), "needle\n").expect("docs fixture");
    fs::write(root.path().join("custom.ignore"), "docs/*.rs\n").expect("ignore fixture");

    let mut failures = Vec::new();
    for (paths, rule) in [
        (&[][..], "src/**"),
        (&["."][..], "src/**"),
        (&["./"][..], "src/**"),
        (&["./."][..], "src/**"),
        (&["./src"][..], "src/*.rs"),
        (&["."][..], "!docs/**"),
        (&["./docs", "./src"][..], "!docs/**"),
        (&[][..], "--ignore-file custom.ignore"),
        (&["."][..], "--ignore-file custom.ignore"),
    ] {
        let mut filtered = request("needle");
        filtered.paths = paths.iter().map(PathBuf::from).collect();
        match rule.strip_prefix("--ignore-file ") {
            Some(file) => filtered.options.ignore_files = vec![PathBuf::from(file)],
            None => filtered.options.globs = vec![rule.to_owned()],
        }
        let reply = search(&PatternSearchService::new(), root.path(), &filtered).await;
        let found = reply
            .matches
            .iter()
            .map(|item| item.relative_path().to_path_buf())
            .collect::<Vec<_>>();
        if found != [Path::new("src/keep.rs")] {
            failures.push(format!("paths {paths:?} {rule}: {found:?}"));
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}
