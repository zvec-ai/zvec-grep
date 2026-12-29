use super::*;

#[tokio::test]
async fn adjacent_windows_keep_the_original_line_but_not_the_next_section() {
    let dir = fixture_with_files(&[], &[]);
    let root = dir.path();
    // The last word fits a full window but leaves too little room for the overlap.
    let prefix = format!("# H\n{}", "alpha ".repeat(1800));
    let text = format!("{prefix}nextitem{}\n# H\nsecond", "x".repeat(14_000));
    index_files(root, vec![(1, text)]).await;
    let engine = ZvecGrep::new();
    for pattern in ["^nextitem", r"x\s*# H"] {
        let mut request = options(root, pattern);
        request.rg_options.multiline = true;
        let result = engine.context(request).await.expect("PDF search");
        assert!(result.items.is_empty(), "{pattern}");
    }
    let phrase = "alpha nextitem";
    let result = engine.context(options(root, phrase)).await.expect("phrase");
    let [item] = result.items.as_slice() else {
        panic!("one phrase across the cut")
    };
    assert_eq!(pages(&item.range), [1]);
    assert_eq!(item.match_ranges, std::slice::from_ref(&item.range));
    let start = prefix.len() - "alpha ".len();
    assert_eq!(item.range.start_byte_offset(), Some(start));
    assert_eq!(item.range.end_byte_offset(), Some(start + phrase.len()));
    assert!(item.content.contains(phrase));
    assert!(item.content.encode_utf16().count() <= 14_400);
    let offset = item
        .content_range
        .start_byte_offset()
        .expect("context start");
    assert_eq!(
        &item.content[start - offset..start - offset + phrase.len()],
        phrase
    );

    // A match larger than the budget still has to be returned in full.
    let mut request = options(root, "alpha .*nextitemx+");
    request.limit = Some(1);
    let result = engine.context(request).await.expect("whole line");
    engine.close();
    let mut next = "# H\n".len();
    for item in &result.items {
        assert!(item.content.encode_utf16().count() <= 14_400);
        assert_eq!(item.range.start_byte_offset(), Some(next));
        assert_eq!(item.match_ranges, std::slice::from_ref(&item.range));
        next += item.content.len();
        assert_eq!(item.range.end_byte_offset(), Some(next));
    }
    assert_eq!(next, prefix.len() + "nextitem".len() + 14_000);
}

#[tokio::test]
async fn compound_terms_before_long_padding_remain_visible_to_both_tokenizers() {
    for config in [
        FtsConfig::default(),
        FtsConfig {
            tokenizer: "whitespace".into(),
            filters: vec![],
            extra_params: serde_json::Map::new(),
        },
    ] {
        let dir = tempfile::tempdir().expect("workspace");
        let root = dir.path();
        write_fixture(root, &[], &[], &[], config);
        let path = "directory/".repeat(53) + "lib/quasarx";
        let words = ["red-blue", "lib/diagram", "high-level", path.as_str()];
        for (i, word) in words.iter().enumerate() {
            let text = format!("# H\n{word}{}after", " ".repeat(30_000));
            fs::write(root.join(format!("pad{i}.md")), text).expect("compound term");
        }
        index_files(root, vec![]).await;
        let engine = ZvecGrep::new();
        for (i, word) in words.iter().enumerate() {
            let hits = engine
                .context(fts(root, word))
                .await
                .expect("compound query");
            let file = PathBuf::from(format!("pad{i}.md"));
            let mut local = hits.items.iter().filter(|hit| hit.relative_path == file);
            let hit = local.next().expect("compound hit");
            assert!(hit.content.contains(word), "missing full term in {file:?}");
            assert!(local.next().is_none(), "split compound in {file:?}");
        }
        engine.close();
    }
}

#[tokio::test]
async fn ngram_hits_stay_in_the_fragment_containing_the_suffix() {
    let dir = tempfile::tempdir().expect("workspace");
    let root = dir.path();
    let config = FtsConfig {
        tokenizer: "ngram".into(),
        filters: vec![],
        extra_params: serde_json::from_str(r#"{"ngram_min":2,"ngram_max":3}"#).expect("ngram"),
    };
    write_fixture(root, &[], &[], &[], config);
    let prefix = format!("# H\n{}", "x".repeat(14_500));
    fs::write(root.join("long.md"), format!("{prefix}needle")).expect("source");
    // The first cut falls between q and v. The next fragment's overlap
    // already contains the complete trigram.
    let crossing = format!("# H\n{}qvk{}", "x".repeat(14_395), "x".repeat(400));
    fs::write(root.join("crossing.md"), crossing).expect("overlapping fragments");
    index_files(root, vec![]).await;
    let engine = ZvecGrep::new();
    for query in ["needle", "dle"] {
        let result = engine.context(fts(root, query)).await.expect("ngram");
        let [item] = result.items.as_slice() else {
            panic!("one suffix hit for {query}")
        };
        assert!(item.content.ends_with("needle"));
        let fragment = item.excerpt_range.as_ref().unwrap_or(&item.range);
        assert_eq!(fragment.end_byte_offset(), Some(prefix.len() + 6));
    }
    let crossing = engine.context(fts(root, "qvk")).await.expect("trigram");
    assert!(
        crossing
            .items
            .iter()
            .any(|item| item.content.contains("qvk"))
    );
    engine.close();
}

#[tokio::test]
async fn intersecting_contexts_show_each_source_byte_once_and_keep_both_highlights() {
    let dir = fixture_with_files(&[], &[]);
    let root = dir.path();
    index_files(
        root,
        vec![
            (1, "# Survey\nAlpha".into()),
            (2, "Beta Delta".into()),
            (3, "Gamma\nAfter".into()),
        ],
    )
    .await;
    let engine = ZvecGrep::new();
    for (pattern, context, expected, highlights) in [
        (
            "Alpha|Gamma",
            2,
            "# Survey\nAlpha\n\nBeta Delta\n\nGamma\nAfter",
            ["Alpha", "Gamma"],
        ),
        (
            r"Alpha\s+Beta|Delta\s+Gamma",
            0,
            "Alpha\n\nBeta Delta\n\nGamma\n",
            ["Alpha\n\nBeta", "Delta\n\nGamma"],
        ),
    ] {
        let mut request = options(root, pattern);
        request.rg_options.multiline = context == 0;
        request.rg_options.before_context = context;
        request.rg_options.after_context = context;
        let result = engine.context(request).await.expect("PDF search");
        let visible: String = result
            .items
            .iter()
            .flat_map(ContextItem::visible_content)
            .map(|(_, text)| text)
            .collect();
        assert_eq!(visible, expected);
        assert_eq!(
            result
                .items
                .iter()
                .flat_map(ContextItem::visible_content)
                .filter(|(_, text)| text.contains("Beta Delta"))
                .count(),
            1,
            "a shared line must be visible intact in a single result"
        );
        let mut found = Vec::new();
        for item in &result.items {
            let origin = item.content_range.start_byte_offset().expect("origin");
            for span in &item.match_ranges {
                let start = span.start_byte_offset().expect("start") - origin;
                let end = span.end_byte_offset().expect("end") - origin;
                found.push(&item.content[start..end]);
            }
        }
        assert_eq!(found, highlights);
    }
    let mut request = options(root, "Alpha|Beta|Delta|Gamma");
    request.rg_options.before_context = 3;
    request.rg_options.after_context = 3;
    let result = engine.context(request).await.expect("overlapping lines");
    let visible: String = result
        .items
        .iter()
        .flat_map(ContextItem::visible_content)
        .map(|(_, text)| text)
        .collect();
    assert_eq!(visible, "# Survey\nAlpha\n\nBeta Delta\n\nGamma\nAfter");
    assert_eq!(
        result
            .items
            .iter()
            .map(|i| i.match_ranges.len())
            .sum::<usize>(),
        4
    );
    // The second hit would overlap the first one's context. Truncating
    // it must not shorten the first hit's requested trailing context.
    let mut request = options(root, "Alpha|Beta");
    request.limit = Some(1);
    request.rg_options.after_context = 2;
    let limited = engine.context(request).await.expect("first hit");
    assert_eq!(limited.items.len(), 1);
    assert_eq!(limited.items[0].content, "Alpha\n\nBeta Delta\n");
    engine.close();
}

#[tokio::test]
async fn blank_line_page_is_independent_of_the_context_window() {
    let dir = fixture_with_files(&[], &[]);
    let root = dir.path();
    index_files(
        root,
        vec![
            (1, "# Survey\nAlpha".into()),
            (2, "x".repeat(600)),
            (3, "Gamma".into()),
        ],
    )
    .await;
    let engine = ZvecGrep::new();
    for after in [0, 1] {
        let mut request = options(root, "^$");
        request.rg_options.after_context = after;
        let result = engine.context(request).await.expect("empty lines");
        let found = result
            .items
            .iter()
            .flat_map(|item| pages(&item.range).iter().copied())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(found, [1, 2].into_iter().collect());
        assert!(result.items.iter().all(|item| item.match_ranges.is_empty()));
        if after == 1 {
            let last = result.items.last().expect("second page break");
            assert!(last.content.ends_with("Gamma"));
            assert_eq!(pages(last.excerpt_range.as_ref().expect("empty line")), [2]);
            assert_eq!(last.range.start_byte_offset(), Some(617));
        }
    }
    engine.close();
}

#[tokio::test]
async fn inherited_titles_leave_room_for_real_hits_and_distinct_sections() {
    let dir = fixture_with_files(&[], &[]);
    let root = dir.path();
    fs::write(
        root.join("also.md"),
        format!("# Other\nJuniper {}", "ordinary body ".repeat(80)),
    )
    .expect("independent body");
    let mut pdf = vec![
        (1, format!("# Survey\n{}", "noise ".repeat(100))),
        (2, "x".into()),
        (3, "tail".into()),
        (4, "# Juniper\nordinary body".into()),
    ];
    pdf.extend((5..=14).map(|page| (page, format!("ordinary body {page}"))));
    pdf.extend([
        (15, "Juniper in the body".into()),
        (16, "# Juniper\nOther section".into()),
    ]);
    index_files(root, pdf).await;
    let engine = ZvecGrep::new();
    let mut first = fts(root, "Survey");
    first.limit = Some(1);
    let top = engine.context(first).await.expect("title");
    assert!(pages(&top.items[0].range).contains(&1));
    for limit in [10, 11] {
        let mut query = fts(root, "Juniper");
        query.limit = Some(limit);
        let result = engine.context(query).await.expect("title and body");
        assert!(
            result
                .items
                .iter()
                .any(|i| i.relative_path == Path::new("also.md"))
        );
        let pdf: Vec<_> = result
            .items
            .iter()
            .filter(|i| i.relative_path == Path::new("survey.pdf"))
            .collect();
        assert_eq!(pdf.len(), 3);
        for page in [4, 15, 16] {
            assert!(
                pdf.iter()
                    .any(|i| pages(&i.range).contains(&page) && i.content.contains("Juniper"))
            );
        }
    }
    engine.close();
}

#[tokio::test]
async fn long_unicode_matches_keep_source_offsets_and_per_slice_pages() {
    let dir = fixture_with_files(&[], &[]);
    let root = dir.path();
    let first = format!("# H\nstart{}", "😀".repeat(7500));
    let second = format!("{}end", "正".repeat(14_500));
    let source = format!("{first}\n\n{second}");
    index_files(root, vec![(116, first.clone()), (117, second)]).await;
    let engine = ZvecGrep::new();
    let mut request = options(root, r"start😀+\s+正+end");
    request.rg_options.multiline = true;
    request.limit = Some(1);
    let result = engine.context(request).await.expect("unicode match");
    let mut next = "# H\n".len();
    for item in &result.items {
        let end = next + item.content.len();
        assert_eq!(item.content, source[next..end]);
        assert!(item.content.encode_utf16().count() <= 14_400);
        assert_eq!(item.range.start_byte_offset(), Some(next));
        assert_eq!(item.range.end_byte_offset(), Some(end));
        assert_eq!(item.match_ranges, std::slice::from_ref(&item.range));
        let expected: &[u32] = if end <= first.len() {
            &[116]
        } else if next >= first.len() + 2 {
            &[117]
        } else {
            &[116, 117]
        };
        assert_eq!(pages(&item.range), expected);
        next = end;
    }
    assert_eq!(next, source.len());
    // A short hit with a very long prefix stays whole even at a page break.
    let mut request = options(root, r"😀{5}\s+正{3}");
    request.rg_options.multiline = true;
    let result = engine
        .context(request)
        .await
        .expect("short cross-page match");
    let [item] = result.items.as_slice() else {
        panic!("one phrase")
    };
    assert_eq!(pages(&item.range), [116, 117]);
    assert!(item.content.encode_utf16().count() <= 14_400);
    assert_eq!(item.match_ranges, std::slice::from_ref(&item.range));
    let start = item
        .content_range
        .start_byte_offset()
        .expect("context start");
    assert_eq!(item.content, source[start..start + item.content.len()]);
    engine.close();
}
