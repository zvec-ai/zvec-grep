use std::{error::Error, fs, path::Path};

use zg_lite::{CaseMode, PatternQuery, pattern_search};

#[test]
fn queries_are_independent_and_preserve_bytes() -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    fs::create_dir(root.join("src"))?;
    let file = root.join("src/a.rs");
    fs::write(&file, b"skip\nFn needle\xff\n")?;
    fs::write(root.join("binary"), b"\0needle\n")?;

    let mut query = PatternQuery::new("NEEDLE");
    query.options.paths.push("./src".into());
    query.options.globs.push(("src/**".into(), false));
    query.options.search.case = CaseMode::Insensitive;
    let hits = pattern_search(root, query)?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].path, Path::new("src/a.rs"));
    assert_eq!(hits[0].line_number, 2);
    assert_eq!(hits[0].content, b"Fn needle\xff");

    assert!(pattern_search(root, PatternQuery::new("NEEDLE"))?.is_empty());
    assert_eq!(pattern_search(root, PatternQuery::new("needle"))?.len(), 1);
    let mut query = PatternQuery::new("needle");
    query.options.search.ban_nul = false;
    assert_eq!(pattern_search(root, query)?.len(), 2);

    let hits = pattern_search(&file, PatternQuery::new("needle"))?;
    assert_eq!(hits[0].path, Path::new("a.rs"));
    let size = file.metadata()?.len();
    for (limit, count) in [(0, 0), (1, 0), (size, 1)] {
        let mut query = PatternQuery::new("needle");
        query.options.walk.max_filesize = Some(limit);
        query.options.paths.push("src/a.rs".into());
        assert_eq!(pattern_search(root, query)?.len(), count);
    }
    Ok(())
}

#[test]
fn pattern_search_caps_the_hits_collected_per_file() -> Result<(), Box<dyn Error>> {
    let root = tempfile::tempdir()?;
    fs::write(
        root.path().join("a.rs"),
        "fn needle() {}\n".repeat(6).as_bytes(),
    )?;
    fs::write(root.path().join("b.rs"), b"fn needle() {}\n")?;

    let mut query = PatternQuery::new("needle");
    query.max_hits_per_file = Some(2);
    let capped = pattern_search(root.path(), query)?;
    assert_eq!(capped.len(), 3);
    assert_eq!(
        capped
            .iter()
            .filter(|hit| hit.path == Path::new("a.rs"))
            .count(),
        2
    );
    assert_eq!(
        capped.last().map(|hit| hit.path.as_path()),
        Some(Path::new("b.rs"))
    );

    // The default stays unbounded, as on the rg command line.
    assert_eq!(
        pattern_search(root.path(), PatternQuery::new("needle"))?.len(),
        7
    );
    Ok(())
}

#[test]
fn empty_pattern_file_still_checks_the_revision() -> Result<(), Box<dyn Error>> {
    let root = tempfile::tempdir()?;
    fs::write(root.path().join("patterns"), "")?;
    let mut query = PatternQuery::new("placeholder");
    query.patterns.clear();
    query.options.pattern_files.push("patterns".into());
    query.options.revision = Some("invalid:revision".into());
    assert!(pattern_search(root.path(), query).is_err());
    Ok(())
}
