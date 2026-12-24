use super::*;

fn fixture(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("test fixture");
    for (path, source) in files {
        let path = dir.path().join(path);
        fs::create_dir_all(path.parent().expect("fixture parent")).expect("test fixture");
        fs::write(path, source).expect("test fixture");
    }
    dir
}

fn request(dir: &tempfile::TempDir, symbol: &str) -> RelationshipOptions {
    RelationshipOptions {
        root: Some(dir.path().to_owned()),
        symbol: symbol.into(),
        ..RelationshipOptions::default()
    }
}

#[tokio::test]
async fn source_preserves_call_coordinates_recursion_and_limits() {
    let dir = fixture(&[(
        "code.rs",
        "fn hit() { hit(); }\nfn run() {\n    hit(); hit();\n    let f = hit; // hit()\n    let s = \"hit()\";\n}\n",
    )]);
    let engine = ZvecGrep::new();
    let result = engine
        .callers(request(&dir, "hit"))
        .await
        .expect("source query");
    assert!(!result.source_scan.expect("scan diagnostics").incomplete);
    let edges = &result.matches[0].edges;
    assert_eq!(edges.len(), 3, "{edges:?}");
    assert_eq!(edges[0].direction, Direction::Both);
    assert_eq!((edges[1].line, edges[1].column), (Some(3), Some(4)));
    assert_eq!(edges[2].column, Some(11));
    let result = engine
        .callees(RelationshipOptions {
            limit: Some(1),
            ..request(&dir, "run")
        })
        .await
        .expect("test fixture");
    assert!(result.matches[0].truncated);
    assert_eq!(result.matches[0].edges.len(), 1);
    assert!(!dir.path().join(".zvec-grep").exists());
    engine.close();
}

async fn assert_cross_file_calls(
    engine: &ZvecGrep,
    target: &str,
    source: &str,
    caller: &str,
    body: &str,
    symbol: &str,
    extras: Vec<(&str, &str)>,
) {
    let mut files = vec![(target, source), (caller, body)];
    files.extend(extras);
    let dir = fixture(&files);
    let input = RelationshipOptions {
        globs: vec![format!("/{target}").as_str().into()],
        ..request(&dir, symbol)
    };
    let incoming = engine.callers(input).await.expect("source query");
    let outgoing = engine
        .callees(request(&dir, "run"))
        .await
        .expect("source query");
    assert_site(&incoming, caller, caller);
    assert_site(&outgoing, caller, target);
}

#[tokio::test]
async fn explicit_cross_file_bindings_work_in_both_directions() {
    let engine = ZvecGrep::new();
    for (target, source, caller, body, symbol, extras) in [
        (
            "api.py",
            "def save(): pass",
            "use.py",
            "from api import save as write\ndef run(): write()",
            "save",
            vec![("other.py", "def save(): pass")],
        ),
        (
            "api.ts",
            "export function save(){}",
            "use.ts",
            "import {save as write} from './api'; function run(){write();}",
            "save",
            vec![("other.ts", "export function save(){}")],
        ),
        (
            "api.js",
            "export function save(){}",
            "use.js",
            "import {save} from './api'; function run(){save();}",
            "save",
            vec![],
        ),
        (
            "api.rs",
            "pub fn save(){}",
            "lib.rs",
            "mod api; use crate::api::save as write; fn run(){write();}",
            "save",
            vec![("other.rs", "pub fn save(){}")],
        ),
        (
            "api.go",
            "package p\nfunc save(){}",
            "use.go",
            "package p\nfunc run(){save()}",
            "save",
            vec![("other/api.go", "package p\nfunc save(){}")],
        ),
        (
            "api/save.go",
            "package api\nfunc Save(){}",
            "use.go",
            "package p\nimport a \"example.org/lib/api\"\nfunc run(){a.Save()}",
            "Save",
            vec![("go.mod", "module example.org/lib\n")],
        ),
        (
            "Api.java",
            "package api; public class Api { public void save(){} }",
            "Use.java",
            "package use; import api.Api; class Use { void run(Api a){a.save();} }",
            "Api::save",
            vec![(
                "decoy/Api.java",
                "package decoy; class Api { void save(){} }",
            )],
        ),
    ] {
        assert_cross_file_calls(&engine, target, source, caller, body, symbol, extras).await;
    }
    engine.close();
}

#[tokio::test]
async fn cpp_includes_resolve_relative_paths_and_unique_project_suffixes() {
    let engine = ZvecGrep::new();
    for (target, source, caller, body, symbol, extras) in [
        (
            "api.c",
            "void save(void){}",
            "use.c",
            "#include \"api.h\"\nvoid run(){save();}",
            "save",
            vec![("api.h", "void save(void);")],
        ),
        (
            "api.cpp",
            "namespace api { void save(){} }",
            "use.cpp",
            "#include \"api.h\"\nvoid run(){api::save();}",
            "api::save",
            vec![("api.h", "namespace api { void save(); }")],
        ),
        (
            "core/api.c",
            "void save(int n){}",
            "app/use.c",
            "#include <lib/api.h>\nvoid run(){save(1);}",
            "save",
            vec![
                ("include/lib/api.h", "extern void save(int value);"),
                ("other/notlib/api.h", "void save(double value);"),
            ],
        ),
        (
            "core/api.cpp",
            "namespace api { void save(){} }",
            "app/use.cpp",
            "#include \"lib/api.hpp\"\nvoid run(){api::save();}",
            "api::save",
            vec![("include/lib/api.hpp", "namespace api {void save();}")],
        ),
        (
            "core/api.c",
            "void save(void){}",
            "app/use.c",
            "#include \"lib/api.h\"\nvoid run(){save();}",
            "save",
            vec![
                ("app/lib/api.h", "void save(void);"),
                ("third_party/lib/api.h", "void other(void);"),
            ],
        ),
    ] {
        assert_cross_file_calls(&engine, target, source, caller, body, symbol, extras).await;
    }
    engine.close();
}

#[tokio::test]
async fn header_suffix_requires_unambiguous_path_and_matching_declaration() {
    let engine = ZvecGrep::new();
    for (include, extra, header) in [
        (
            "#include \"lib/api.h\"",
            "app/lib/api.h",
            "void unrelated(void);",
        ),
        (
            "#include <lib/api.h>",
            "vendor/lib/api.h",
            "void unrelated(void);",
        ),
        (
            "#include <lib/api.h>",
            "vendor/lib/api.h",
            "void save(void);",
        ),
        (
            "#include <lib/api.h>",
            "vendor/lib/api.h",
            "#define save() other()",
        ),
        ("#include <lib/api.h>", "second.c", "void save(void){}"),
        ("#include <api.h>", "unused.h", ""),
        ("#if 0\n#include <lib/api.h>\n#endif", "unused.h", ""),
        ("#include <missing/api.h>", "unused.h", ""),
        ("#include \"../../lib/api.h\"", "unused.h", ""),
        (
            "#include <lib/api.h>",
            "core/api.c",
            "static void save(void){}",
        ),
        (
            "#include <lib/api.h>",
            "core/api.c",
            "void save(double n){}",
        ),
        (
            "#include <lib/api.h>",
            "include/lib/api.h",
            "void save(double n);",
        ),
        (
            "#include <lib/api.h>",
            "include/lib/api.h",
            "#define save() other()\nvoid save(void);",
        ),
    ] {
        let body = format!("{include}\nvoid run(){{save();}}");
        let dir = fixture(&[
            ("app/use.c", &body),
            ("core/api.c", "void save(void){}"),
            ("include/lib/api.h", "void save(void);"),
            (extra, header),
        ]);
        for result in [
            engine
                .callers(request(&dir, "save"))
                .await
                .expect("incoming"),
            engine
                .callees(request(&dir, "run"))
                .await
                .expect("outgoing"),
        ] {
            assert!(!result.matches.is_empty());
            assert!(
                result.matches.iter().all(|m| m.edges.is_empty()),
                "{include} {extra} {header}: {result:?}"
            );
        }
    }
    engine.close();
}

#[tokio::test]
async fn no_short_name_guesses_or_shadowed_imports() {
    let engine = ZvecGrep::new();
    for (target, source, caller, body) in [
        (
            "helper.c",
            "void helper(){}",
            "use.c",
            "void save(){}\nvoid run(){\n#if 0\nsave();\n#endif\n}",
        ),
        (
            "api.py",
            "def save(): pass",
            "use.py",
            "def run(obj): obj.save()",
        ),
        (
            "api.py",
            "def save(): pass",
            "use.py",
            "from api import save\ndef run(save): save()",
        ),
        (
            "api.ts",
            "export function save(){}",
            "use.ts",
            "import {save} from './api'; function run(save:()=>void){ save(); }",
        ),
        (
            "api.rs",
            "pub fn save(){}",
            "lib.rs",
            "#[path=\"real.rs\"] mod api; fn run(){ api::save(); }",
        ),
        (
            "api.go",
            "package q\nfunc save(){}",
            "use.go",
            "package p\nfunc run(){ save() }",
        ),
        (
            "api.cpp",
            "void save(){}",
            "use.cpp",
            "void run(){ save(); }",
        ),
        (
            "api.c",
            "static void save(void){}",
            "use.c",
            "#include \"api.h\"\nvoid run(){ save(); }",
        ),
        (
            "api.c",
            "void save(void){}",
            "use.c",
            "#include \"api.h\"\n#define save() other()\nvoid run(){save();}",
        ),
        (
            "Api.java",
            "package a; class Api { void save(int x){} void save(String x){} }",
            "Use.java",
            "package a; class Use { void run(Api x){x.save(1);} }",
        ),
    ] {
        let dir = fixture(&[
            (target, source),
            (caller, body),
            ("api.h", "void save(void);"),
        ]);
        let result = engine
            .callees(request(&dir, "run"))
            .await
            .expect("source query");
        assert_eq!(result.matches.len(), 1, "{body}: {result:?}");
        assert!(result.matches[0].edges.is_empty(), "{body}: {result:?}");
    }
    engine.close();
}

fn add_common_calls(dir: &tempfile::TempDir, source: &str) {
    for i in 0..130 {
        fs::write(dir.path().join(format!("common{i}.c")), source).expect("decoy");
    }
}

#[tokio::test]
async fn cpp_callees_check_all_implementations_of_included_declarations() {
    let dir = fixture(&[
        (
            "app/use.cpp",
            "#include \"lib/api.hpp\"\nvoid run(){log(); api::save(1);}",
        ),
        (
            "include/lib/api.hpp",
            "namespace api {void save(int value);}",
        ),
        (
            "src/store.cpp",
            "// log()\nnamespace api {void save(int n){}}",
        ),
    ]);
    add_common_calls(&dir, "void work(){log();}");
    let engine = ZvecGrep::new();
    let result = engine.callees(request(&dir, "run")).await.expect("callees");
    assert_site(&result, "app/use.cpp", "src/store.cpp");
    assert!(!result.source_scan.expect("scan").incomplete);

    fs::write(
        dir.path().join("other.cpp"),
        "namespace api {void save(int n){}}",
    )
    .expect("duplicate");
    let result = engine
        .callees(request(&dir, "run"))
        .await
        .expect("ambiguous");
    assert!(!result.source_scan.expect("scan").incomplete);
    assert!(result.matches[0].edges.is_empty());
    engine.close();
}

#[tokio::test]
async fn c_callees_keep_macro_and_ambiguous_include_checks() {
    let dir = fixture(&[
        (
            "use.c",
            "#include <lib/api.h>\n#include \"flags.h\"\nvoid local(){}\nvoid run(){log(); save(); local();}",
        ),
        ("include/lib/api.h", "void save(void);"),
        ("flags.h", "#define local() something_else()"),
        ("store.c", "void save(void){}"),
    ]);
    add_common_calls(&dir, "void work(){log();}");
    let engine = ZvecGrep::new();
    let result = engine.callees(request(&dir, "run")).await.expect("callees");
    assert_site(&result, "use.c", "store.c");
    assert!(!result.source_scan.expect("scan").incomplete);

    fs::create_dir_all(dir.path().join("other/lib")).expect("fixture");
    fs::write(dir.path().join("other/lib/api.h"), "void unrelated();").expect("shadow");
    let result = engine
        .callees(request(&dir, "run"))
        .await
        .expect("ambiguous");
    assert!(result.matches[0].edges.is_empty());
    engine.close();
}

#[tokio::test]
async fn c_callees_count_headers_and_implementations_in_one_budget() {
    let dir = fixture(&[
        ("use.c", "#include \"api.h\"\nvoid run(){log(); save();}"),
        ("api.h", "void save(void);"),
        ("api.c", "void save(void){}"),
    ]);
    add_common_calls(&dir, "// log");
    for i in 0..125 {
        fs::write(dir.path().join(format!("common{i}.c")), "// log save").expect("decoy");
    }
    let engine = ZvecGrep::new();
    let result = engine
        .callees(request(&dir, "run"))
        .await
        .expect("within limit");
    assert_site(&result, "use.c", "api.c");
    assert!(!result.source_scan.expect("scan").incomplete);
    fs::write(dir.path().join("extra.c"), "// save").expect("decoy");
    let result = engine
        .callees(request(&dir, "run"))
        .await
        .expect("over limit");
    assert!(result.source_scan.expect("scan").incomplete);
    assert!(result.matches[0].edges.is_empty());
    engine.close();
}

#[tokio::test]
async fn cpp_incomplete_callee_does_not_hide_a_proven_sibling() {
    let dir = fixture(&[
        (
            "app.cpp",
            "#include \"api.hpp\"\nvoid run(){common(); keep(); ambiguous();}",
        ),
        ("api.hpp", "void common(); void keep(); void ambiguous();"),
        (
            "src/first.cpp",
            "void common(){} void keep(){} void ambiguous(){}",
        ),
        ("src/second.cpp", "// common\nvoid ambiguous(){}"),
    ]);
    add_common_calls(&dir, "// common");
    let engine = ZvecGrep::new();
    let result = engine
        .callees(request(&dir, "run"))
        .await
        .expect("partial result");
    assert!(result.source_scan.as_ref().expect("scan").incomplete);
    assert_site(&result, "app.cpp", "src/first.cpp");
    assert_eq!(
        result.matches[0].edges[0].column,
        Some("void run(){common(); ".len())
    );
    engine.close();
}

#[tokio::test]
async fn cpp_rescans_are_bounded_even_when_names_share_a_file() -> std::fmt::Result {
    use super::super::unindexed::MAX_CALLEE_RESCANS;
    use std::fmt::Write;
    let mut calls = String::new();
    let mut declarations = String::new();
    let mut bodies = String::new();
    for i in 0..=MAX_CALLEE_RESCANS {
        write!(calls, "f{i:02}();")?;
        write!(declarations, "void f{i:02}(void);")?;
        write!(bodies, "void f{i:02}(void){{}}")?;
    }
    let dir = fixture(&[
        (
            "app.c",
            &format!("#include \"api.h\"\nvoid run(){{{calls} zcommon();}}"),
        ),
        ("api.h", &format!("{declarations} void zcommon(void);")),
        ("api.c", &bodies),
    ]);
    let engine = ZvecGrep::new();
    let complete = engine
        .callees(request(&dir, "run"))
        .await
        .expect("combined");
    assert!(!complete.source_scan.expect("scan").incomplete);
    assert_eq!(complete.matches[0].edges.len(), MAX_CALLEE_RESCANS + 1);

    add_common_calls(&dir, "// zcommon");
    let partial = engine.callees(request(&dir, "run")).await.expect("split");
    assert!(partial.source_scan.expect("scan").incomplete);
    assert_eq!(
        partial.matches[0].edges,
        complete.matches[0].edges[..MAX_CALLEE_RESCANS]
    );
    engine.close();
    Ok(())
}

#[tokio::test]
async fn macro_renamed_definitions_and_declarations_do_not_prove_calls() {
    let engine = ZvecGrep::new();
    for files in [
        vec![(
            "use.c",
            "#define save other\nvoid save(void){}\n#undef save\nvoid run(){save();}",
        )],
        vec![
            ("use.c", "#include \"api.h\"\nvoid run(){save();}"),
            ("api.h", "void save(void);"),
            ("api.c", "#include \"rename.h\"\nvoid save(void){}"),
            ("rename.h", "#define save other"),
        ],
        vec![
            (
                "use.c",
                "#define save other\n#include \"api.h\"\nvoid run(){save();}",
            ),
            ("api.h", "void save(void);\n#undef save"),
            ("api.c", "void save(void){}"),
        ],
        vec![
            ("use.c", "#include \"api.h\"\nvoid run(){save();}"),
            (
                "api.h",
                "#include \"rename.h\"\nvoid save(void);\n#undef save",
            ),
            ("rename.h", "#define save other"),
            ("api.c", "void save(void){}"),
        ],
    ] {
        let dir = fixture(&files);
        for result in [
            engine.callees(request(&dir, "run")).await.expect("callees"),
            engine
                .callers(request(&dir, "save"))
                .await
                .expect("callers"),
        ] {
            assert!(
                result.matches.iter().all(|m| m.edges.is_empty()),
                "{files:?}: {result:?}"
            );
            assert!(!result.source_scan.expect("scan").incomplete);
        }
    }
    assert_cross_file_calls(
        &engine,
        "api.c",
        "void save(void){}",
        "use.c",
        "#define save other\n#include \"api.h\"\nvoid run(){save();}",
        "save",
        vec![("api.h", "#undef save\nvoid save(void);")],
    )
    .await;
    engine.close();
}

#[tokio::test]
async fn ambiguous_includes_can_only_suppress_matching_active_macros() {
    let engine = ZvecGrep::new();
    for spec in ["\"lib/mac.h\"", "<lib/mac.h>", "<mac.h>"] {
        let dir = fixture(&[
            (
                "use.c",
                &format!(
                    "void save(){{}}\nvoid keep(){{}}\n#if 0\n#include {spec}\n#endif\nvoid before(){{save();}}\n#include {spec}\nvoid run(){{save(); keep();}}\n#undef save\nvoid after(){{save();}}"
                ),
            ),
            ("one/lib/mac.h", "#define save() other()"),
            ("two/lib/mac.h", "void unrelated(void);"),
        ]);
        let incoming = engine
            .callers(request(&dir, "save"))
            .await
            .expect("callers");
        assert_eq!(
            incoming.matches[0]
                .edges
                .iter()
                .map(|e| e.line)
                .collect::<Vec<_>>(),
            vec![Some(6), Some(10)],
            "{spec}: {incoming:?}"
        );
        let outgoing = engine.callees(request(&dir, "run")).await.expect("callees");
        assert_site(&outgoing, "use.c", "use.c");
        assert_eq!(
            outgoing.matches[0].edges[0].column,
            Some("void run(){save(); ".len())
        );
        assert!(!outgoing.source_scan.expect("scan").incomplete);
    }
    engine.close();
}

#[tokio::test]
async fn indirect_macro_timeline_respects_order_undef_and_cycles() {
    let dir = fixture(&[
        (
            "use.c",
            "void save(void){}\nvoid before(){save();}\n#include \"outer.h\"\nvoid hidden(){save();}\n#undef save\nvoid after(){save();}",
        ),
        (
            "outer.h",
            "#ifndef OUTER\n#define OUTER\n#include <lib/inner.h>\n#endif",
        ),
        (
            "inc/lib/inner.h",
            "#include \"outer.h\"\n#define save() other()",
        ),
    ]);
    let engine = ZvecGrep::new();
    let result = engine
        .callers(request(&dir, "save"))
        .await
        .expect("callers");
    assert_eq!(
        result.matches[0]
            .edges
            .iter()
            .map(|e| e.line)
            .collect::<Vec<_>>(),
        vec![Some(2), Some(6)]
    );
    for (name, count) in [("before", 1), ("hidden", 0), ("after", 1)] {
        let result = engine.callees(request(&dir, name)).await.expect("callees");
        assert_eq!(result.matches[0].edges.len(), count, "{name}: {result:?}");
    }
    engine.close();
}

#[tokio::test]
async fn conditional_headers_cannot_prove_a_call_or_hide_an_active_macro() {
    let engine = ZvecGrep::new();
    for (body, header, count) in [
        ("#if 0\n#include \"api.h\"\n#endif", "void save(void);", 0),
        ("#if 1\n#include \"api.h\"\n#endif", "void save(void);", 1),
        (
            "#if 0\n#if 1\n#include \"api.h\"\n#endif\n#endif",
            "void save(void);",
            0,
        ),
        (
            "#include \"decl.h\"\n#if defined(BUILD)\n#include \"api.h\"\n#endif",
            "#define save() other()",
            0,
        ),
        ("#include \"api.h\"", "#if 0\nvoid save(void);\n#endif", 0),
        (
            "#include \"api.h\"",
            "#ifndef GUARD\n#define GUARD\nvoid save(void);\n#endif",
            1,
        ),
        (
            "#include \"decl.h\"\n#ifdef BUILD\n#include \"api.h\"\n#endif",
            "#define save() other()",
            0,
        ),
        (
            "#if UNKNOWN\n#include \"api.h\"\n#endif",
            "void save(void);",
            0,
        ),
        (
            "#include \"decl.h\"\n#if 0\n#include \"api.h\"\n#endif",
            "#define save() other()",
            1,
        ),
        (
            "#include \"decl.h\"\n#if 1\n#include \"api.h\"\n#endif",
            "#define save() other()",
            0,
        ),
        (
            "#include \"decl.h\"\n#if UNKNOWN\n#include \"api.h\"\n#endif",
            "#define save() other()",
            0,
        ),
    ] {
        let dir = fixture(&[
            ("use.c", &format!("{body}\nvoid run(){{save();}}")),
            ("decl.h", "void save(void);"),
            ("api.h", header),
            ("api.c", "void save(void){}"),
        ]);
        for result in [
            engine.callees(request(&dir, "run")).await.expect("callees"),
            engine
                .callers(request(&dir, "save"))
                .await
                .expect("callers"),
        ] {
            assert_eq!(result.matches[0].edges.len(), count, "{body}: {result:?}");
        }
    }
    engine.close();
}

#[tokio::test]
async fn skipped_header_cannot_validate_a_local_call() {
    let dir = fixture(&[
        (
            "a.c",
            "void save(void){}\n#include \"z.h\"\nvoid run(){save();}",
        ),
        ("z.h", "#define save() other()"),
    ]);
    add_common_calls(&dir, "// save");
    let engine = ZvecGrep::new();
    let result = engine
        .callers(request(&dir, "save"))
        .await
        .expect("callers");
    assert!(result.source_scan.expect("scan").incomplete);
    assert!(result.matches[0].edges.is_empty());
    let result = engine.callees(request(&dir, "run")).await.expect("callees");
    assert!(result.matches[0].edges.is_empty());
    engine.close();
}

#[tokio::test]
async fn incomplete_scan_does_not_establish_uniqueness() {
    let dir = fixture(&[
        ("a.go", "package p\nfunc run(){save()}"),
        ("b.go", "package p\nfunc save(){}"),
    ]);
    for i in 0..130 {
        fs::write(dir.path().join(format!("x{i}.go")), "package p\n// save()")
            .expect("test fixture");
    }
    let engine = ZvecGrep::new();
    let result = engine
        .callers(request(&dir, "save"))
        .await
        .expect("source query");
    assert!(result.source_scan.expect("scan diagnostics").incomplete);
    assert!(result.matches[0].edges.is_empty());
    assert!(!result.matches[0].truncated);
    engine.close();
}

fn assert_site(result: &RelationshipResult, caller: &str, expected: &str) {
    assert_eq!(result.matches.len(), 1, "{caller}: {result:?}");
    let edges = &result.matches[0].edges;
    assert_eq!(edges.len(), 1, "{caller}: {result:?}");
    let edge = &edges[0];
    assert_eq!(edge.file_path, PathBuf::from(caller));
    assert_eq!(
        edge.symbol.as_ref().expect("resolved endpoint").file_path,
        PathBuf::from(expected)
    );
    assert!(edge.line.is_some() && edge.column.is_some());
}

#[tokio::test]
async fn qualified_calls_do_not_escape_their_lexical_owner() {
    let engine = ZvecGrep::new();
    for (path, source, expected) in [
        (
            "lib.py",
            "class A:\n    def save(self): pass\n    def run(self): self.save()\nclass B:\n    def save(self): pass",
            "A::save",
        ),
        (
            "lib.java",
            "class A { void run(){ this.save(); } void save(){} } class B {void save(){}}",
            "A::save",
        ),
        (
            "lib.c",
            "static void save(void);\nvoid run(){save();}\nstatic void save(void){}",
            "save",
        ),
        (
            "lib.go",
            "package p\ntype Api struct{}\nfunc (a *Api) Save(){}\nfunc run(a *Api){a.Save()}",
            "Api::Save",
        ),
    ] {
        let dir = fixture(&[(path, source)]);
        let result = engine
            .callees(request(&dir, "run"))
            .await
            .expect("source query");
        assert_site(&result, path, path);
        assert_eq!(
            result.matches[0].edges[0]
                .symbol
                .as_ref()
                .expect("target")
                .name,
            expected
        );
    }
    engine.close();
}

#[tokio::test]
async fn package_shadowing_and_nested_functions_do_not_claim_calls() {
    let dir = fixture(&[
        ("lib.py", "def save(): pass"),
        ("lib/__init__.py", "def other(): pass"),
        ("use.py", "from lib import save\ndef run(): save()"),
        ("nested.rs", "fn outer(){fn inner(){ hit(); }}\nfn hit(){}"),
    ]);
    let engine = ZvecGrep::new();
    for name in ["run", "outer"] {
        let result = engine
            .callees(request(&dir, name))
            .await
            .expect("source query");
        assert!(result.matches[0].edges.is_empty(), "{result:?}");
    }
    engine.close();
}

fn commit_fixture(dir: &tempfile::TempDir) -> std::io::Result<()> {
    for args in [
        &["init", "-q"][..],
        &["add", "."],
        &["commit", "-qm", "test"],
    ] {
        let mut cmd = std::process::Command::new("git");
        zg_testkit::isolate_git(&mut cmd, dir.path());
        let r = cmd
            .current_dir(dir.path())
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
            .args(args)
            .output()?;
        assert!(r.status.success(), "{r:?}");
    }
    Ok(())
}

async fn check_call_binding(
    engine: &ZvecGrep,
    files: &[(&str, &str)],
    expected: Option<(&str, usize)>,
) {
    let dir = fixture(files);
    commit_fixture(&dir).expect("commit fixture");
    for revision in [None, Some("HEAD")] {
        if revision.is_some() {
            for (path, _) in files {
                fs::write(dir.path().join(path), "").expect("clear worktree");
            }
        }
        let options = |name| RelationshipOptions {
            revision: revision.map(Into::into),
            ..request(&dir, name)
        };
        let incoming = engine.callers(options("sink")).await.expect("callers");
        let outgoing = engine.callees(options("run")).await.expect("callees");
        for (result, reverse) in [(&incoming, true), (&outgoing, false)] {
            assert!(!result.matches.is_empty(), "{files:?}: {result:?}");
            assert!(!result.source_scan.as_ref().expect("source").incomplete);
            let mut targets = Vec::new();
            for root in &result.matches {
                for edge in &root.edges {
                    let target = if reverse {
                        &root.symbol
                    } else {
                        edge.symbol.as_ref().expect("callee")
                    };
                    targets.push((target.file_path.to_str().expect("path"), target.start_line));
                }
            }
            assert_eq!(targets, expected.as_slice(), "{files:?}: {result:?}");
        }
    }
    assert!(!dir.path().join(".zvec-grep").exists());
}

#[tokio::test]
async fn java_fields_and_overloads_need_a_unique_compatible_target() {
    let engine = ZvecGrep::new();
    check_call_binding(
        &engine,
        &[
            (
                "Use.java",
                "package a; class Use { void run(Api x){x.sink();} }",
            ),
            (
                "Api.java",
                "package a; class Api {\nvoid sink(){}\nvoid sink(int x){} }",
            ),
        ],
        Some(("Api.java", 2)),
    )
    .await;
    for (field, methods, expected) in [
        (
            "B Service;",
            "static void sink(int a){}",
            Some(("B.java", 2)),
        ),
        ("B[] Service;", "static void sink(int a){}", None),
        (
            "",
            "static void sink(){}\nstatic void sink(int a){}",
            Some(("Service.java", 3)),
        ),
        (
            "",
            "static void sink(int a){}\nstatic void sink(String a){}",
            None,
        ),
        (
            "",
            "static void sink(int a){}\nstatic void sink(int... a){}",
            None,
        ),
    ] {
        check_call_binding(
            &engine,
            &[
                (
                    "X.java",
                    &format!("package c; class X {{ {field} void run(){{Service.sink(1);}} }}"),
                ),
                (
                    "Service.java",
                    &format!("package c; class Service {{\n{methods} }}"),
                ),
                ("B.java", "package c; class B {\nvoid sink(int a){} }"),
            ],
            expected,
        )
        .await;
    }
    engine.close();
}

#[tokio::test]
async fn java_shadowed_field_types_and_inherited_overloads_are_ambiguous() {
    let engine = ZvecGrep::new();
    for class in [
        "X { static class B { void sink(){} }",
        "X<B extends Actual> {",
    ] {
        check_call_binding(
            &engine,
            &[
                (
                    "X.java",
                    &format!(
                        "package c; class {class} B service; void run(){{service.sink();}} }}"
                    ),
                ),
                ("B.java", "package c; class B { void sink(){} }"),
                ("Actual.java", "package c; class Actual { void sink(){} }"),
            ],
            None,
        )
        .await;
    }
    check_call_binding(
        &engine,
        &[
            ("X.java", "package c; class X { void run(){ new sink(1); } }"),
            ("sink.java", "package c; class sink implements AutoCloseable {\nsink(int n){} public void close(){} }"),
        ],
        Some(("sink.java", 2)),
    )
    .await;
    for (class, methods, expected) in [
        (
            "Bar extends Base",
            "static void sink(){}\nstatic void sink(String s){}",
            None,
        ),
        ("Bar extends Base", "static void sink(String s){}", None),
        (
            "Bar",
            "static void sink(){}\nstatic void sink(int i){}",
            Some(("Bar.java", 3)),
        ),
    ] {
        let bar = format!("package c; class {class} {{\n{methods}\n}}");
        check_call_binding(
            &engine,
            &[
                (
                    "X.java",
                    "package c; class X { void run(){ Bar.sink(1); } }",
                ),
                ("Bar.java", &bar),
                (
                    "Base.java",
                    "package c; class Base { static void sink(int i){} }",
                ),
            ],
            expected,
        )
        .await;
    }
    engine.close();
}

#[tokio::test]
async fn python_local_keywords_and_annotations_preserve_the_binding() {
    let engine = ZvecGrep::new();
    for (params, extra, args, hit) in [
        ("*, opt=None", "", "opt='OK'", true),
        ("**kwargs", "", "opt='OK'", true),
        ("", "sink: object", "", true),
        ("*, opt=None", "", "wrong='no'", false),
        ("**kwargs", "", "1", false),
        ("arg", "", "", false),
        ("*, required", "", "", false),
    ] {
        let code = format!("def sink({params}): pass\n{extra}\ndef run(): sink({args})");
        check_call_binding(&engine, &[("x.py", &code)], hit.then_some(("x.py", 1))).await;
    }
    engine.close();
}

#[tokio::test]
async fn ts_mixed_imports_bind_only_named_exports_and_rest_tuples_are_not_unbounded() {
    let engine = ZvecGrep::new();
    for (imports, params, args, hit) in [
        ("sink, {obj}", "a?: number", "", false),
        ("other, {sink}", "a?: number", "", true),
        ("{sink}", "...args: [string, number]", "", false),
        ("{sink}", "...args: [string, number]", "'x'", false),
        ("{sink}", "...args: number[]", "", true),
    ] {
        let caller = format!("import {imports} from './y'; function run(){{sink({args})}}");
        let module = format!(
            "export function sink({params}){{}} export const obj=1; export default function other(){{}}"
        );
        check_call_binding(
            &engine,
            &[("x.ts", &caller), ("y.ts", &module)],
            hit.then_some(("y.ts", 1)),
        )
        .await;
    }
    engine.close();
}

#[tokio::test]
async fn python_rebinding_invalidates_stale_definitions() {
    let engine = ZvecGrep::new();
    check_call_binding(
        &engine,
        &[
            (
                "x.py",
                "from y import sink\nfrom z import other\nsink = other\ndef run(): sink()",
            ),
            ("y.py", "def sink(opt=None): pass"),
            ("z.py", "def other(): pass"),
        ],
        None,
    )
    .await;
    for binding in [
        "from z import sink",
        "from z import other as sink",
        "sink = other",
        "sink, foo = other, 1",
        "from z import *",
    ] {
        check_call_binding(
            &engine,
            &[
                ("x.py", "from y import sink\ndef run(): sink()"),
                (
                    "y.py",
                    &format!("def sink(opt=None): pass\ndef other(): pass\n{binding}"),
                ),
                ("z.py", "def sink(): pass\ndef other(): pass"),
            ],
            None,
        )
        .await;
    }
    check_call_binding(
        &engine,
        &[(
            "x.py",
            "def sink(): pass\ndef other(): pass\nsink = other\ndef run(): sink()",
        )],
        None,
    )
    .await;
    engine.close();
}

#[tokio::test]
async fn source_call_arity_respects_defaults_required_parameters_and_rest() {
    let engine = ZvecGrep::new();
    check_call_binding(
        &engine,
        &[
            ("x.py", "from y import sink\ndef run(): sink()"),
            ("y.py", "def sink(*, required): pass"),
        ],
        None,
    )
    .await;
    for (py, ts, args, hit) in [
        ("opt=None", "opt?: string", "", true),
        ("opt: int = 0", "opt = 0", "", true),
        ("a, b=2", "a: number, b?: number", "", false),
        ("a, b=2", "a: number, b?: number", "1", true),
        ("a, b=2", "a: number, b?: number", "1,2,3", false),
        ("a, *args", "a: number, ...args: number[]", "1,2,3", true),
        ("a, *args", "a: number, ...args: number[]", "", false),
    ] {
        check_call_binding(
            &engine,
            &[
                (
                    "x.py",
                    &format!("from y import sink\ndef run(): sink({args})"),
                ),
                ("y.py", &format!("def sink({py}): pass")),
            ],
            hit.then_some(("y.py", 1)),
        )
        .await;
        check_call_binding(
            &engine,
            &[
                (
                    "x.ts",
                    &format!("import {{sink}} from './y'; function run(){{sink({args})}}"),
                ),
                ("y.ts", &format!("export function sink({ts}) {{}}")),
            ],
            hit.then_some(("y.ts", 1)),
        )
        .await;
    }
    engine.close();
}

#[tokio::test]
async fn cross_file_revision_stays_in_the_tree() -> Result<(), Box<dyn std::error::Error>> {
    let dir = fixture(&[
        (
            "main.ts",
            "import {save as write} from './api'; function run(){ write(); }",
        ),
        ("api.ts", "export function save(){}"),
        (
            "use.c",
            "void local(){}\n#include <lib/write.h>\n#include \"outer.h\"\nvoid send(){log(); local(); write_value();}",
        ),
        ("inc/lib/write.h", "void log(void); void write_value(void);"),
        ("outer.h", "#include \"redirect.h\""),
        ("redirect.h", "#define local() other()"),
        ("write.c", "void write_value(void){}"),
        (
            "renamed.c",
            "#define masked other\nvoid masked(){}\n#undef masked\nvoid use_masked(){masked();}",
        ),
        ("actual.c", "void masked(){}"),
    ]);
    add_common_calls(&dir, "// log");
    commit_fixture(&dir)?;
    fs::write(dir.path().join("api.ts"), "export function changed(){}")?;
    fs::write(dir.path().join("redirect.h"), "#define local() changed()")?;
    fs::write(dir.path().join("renamed.c"), "void masked(){}")?;
    fs::write(dir.path().join("main.ts"), "function run(){}")?;
    fs::create_dir_all(dir.path().join("vendor/lib"))?;
    fs::write(dir.path().join("vendor/lib/write.h"), "void unrelated();")?;
    let engine = ZvecGrep::new();
    let incoming = engine
        .callers(RelationshipOptions {
            revision: Some("HEAD".into()),
            ..request(&dir, "masked")
        })
        .await?;
    assert_eq!(incoming.matches.len(), 1);
    assert_eq!(
        incoming.matches[0].symbol.file_path,
        PathBuf::from("actual.c")
    );
    assert!(incoming.matches[0].edges.is_empty());
    for (direction, symbol, caller, endpoint) in [
        (Direction::In, "save", "main.ts", "main.ts"),
        (Direction::Out, "run", "main.ts", "api.ts"),
        (Direction::In, "write_value", "use.c", "use.c"),
        (Direction::Out, "send", "use.c", "write.c"),
    ] {
        let req = RelationshipOptions {
            revision: Some("HEAD".into()),
            kinds: Some(vec![crate::domain::GraphEdgeKind::Calls]),
            ..request(&dir, symbol)
        };
        let result = engine.relationships(direction, req.clone()).await?;
        assert_site(&result, caller, endpoint);
        let scan = result.source_scan.expect("source query");
        assert!(scan.commit.is_some());
        assert_eq!(scan.incomplete, symbol == "send");
        assert!(
            engine
                .relationships(
                    direction,
                    RelationshipOptions {
                        revision: Some("not-a-commit".into()),
                        ..req
                    }
                )
                .await
                .is_err()
        );
    }
    assert!(
        engine.callees(request(&dir, "send")).await?.matches[0]
            .edges
            .is_empty()
    );
    assert!(
        engine.callees(request(&dir, "run")).await?.matches[0]
            .edges
            .is_empty()
    );
    engine.close();
    Ok(())
}

#[tokio::test]
async fn go_package_binding_does_not_spend_the_budget_on_unrelated_methods() {
    let dir = fixture(&[
        ("go.mod", "module example.org/lib\n"),
        (
            "pkg/api.go",
            "package pkg\ntype Service struct{}\nfunc (s *Service) Save(){}",
        ),
        (
            "app.go",
            "package app\nimport \"example.org/lib/pkg\"\nfunc run(service *pkg.Service){service.Save()}",
        ),
    ]);
    for i in 0..130 {
        fs::write(
            dir.path().join(format!("x{i}.go")),
            "package app\n// Save()",
        )
        .expect("decoy");
    }
    let engine = ZvecGrep::new();
    let result = engine
        .callees(request(&dir, "run"))
        .await
        .expect("source query");
    assert_site(&result, "app.go", "pkg/api.go");
    assert!(!result.source_scan.expect("diagnostics").incomplete);
    engine.close();
}

#[tokio::test]
async fn unscanned_includes_can_change_condition_flags() {
    let engine = ZvecGrep::new();
    for condition in ["#if FEATURE", "#ifdef FEATURE", "#if defined(FEATURE)"] {
        let dir = fixture(&[
            ("config.h", "#undef FEATURE"),
            (
                "use.c",
                &format!(
                    "#define FEATURE 1\n#include \"config.h\"\nvoid save(void){{}}\nvoid run(void){{\n{condition}\nsave();\n#endif\n#if 1\nsave();\n#endif\n}}"
                ),
            ),
        ]);
        for result in [
            engine.callees(request(&dir, "run")).await.expect("callees"),
            engine
                .callers(request(&dir, "save"))
                .await
                .expect("callers"),
        ] {
            assert_site(&result, "use.c", "use.c");
            assert_eq!(result.matches[0].edges[0].line, Some(9));
        }
    }
    engine.close();
}

#[tokio::test]
async fn cpp_this_calls_respect_conditionals() {
    let dir = fixture(&[(
        "use.cpp",
        "struct S {\nvoid save(){}\nvoid run(){\n#if 0\nthis->save();\n#elif 1\nthis->save();\n#endif\n#if UNKNOWN\nthis->save();\n#endif\n}\n};",
    )]);
    let engine = ZvecGrep::new();
    for result in [
        engine
            .callees(request(&dir, "S::run"))
            .await
            .expect("callees"),
        engine
            .callers(request(&dir, "S::save"))
            .await
            .expect("callers"),
    ] {
        assert_site(&result, "use.cpp", "use.cpp");
        assert_eq!(result.matches[0].edges[0].line, Some(7));
    }
    engine.close();
}

#[tokio::test]
async fn caller_macro_checks_cover_headers_without_the_callee_name() {
    let engine = ZvecGrep::new();
    for first in ["void save(){}", "#include \"api.h\""] {
        let body = format!(
            "{first}\n#include \"outer.h\"\nvoid run(){{save();}}\n#undef run\nvoid keep(){{save();}}"
        );
        let mut files = vec![
            ("outer.h", "#include \"name.h\""),
            ("name.h", "// run\n# define run rewritten"),
            ("use.c", body.as_str()),
        ];
        if first.starts_with("#include") {
            files.extend([
                ("api.h", "void save(void);"),
                ("api.c", "void save(void){}"),
            ]);
        }
        let dir = fixture(&files);
        let masked = engine.callees(request(&dir, "run")).await.expect("callees");
        assert!(masked.matches.is_empty());
        for i in 0..130 {
            fs::write(dir.path().join(format!("decoy{i}.h")), "// run keep").expect("decoy");
        }
        let incoming = engine
            .callers(request(&dir, "save"))
            .await
            .expect("callers");
        assert_site(&incoming, "use.c", "use.c");
        assert_eq!(incoming.matches[0].edges[0].line, Some(5));
        assert!(!incoming.source_scan.expect("scan").incomplete);
    }
    engine.close();
}

#[tokio::test]
async fn python_closures_and_conditional_imports_can_shadow_module_aliases() {
    let engine = ZvecGrep::new();
    for body in [
        "def outer():\n    from b import other as write\n    def run():\n        write()\n    run()",
        "try:\n    import optional_dependency\nexcept ImportError:\n    from b import other as write\ndef run():\n    write()",
    ] {
        let dir = fixture(&[
            ("use.py", &format!("from a import save as write\n{body}")),
            ("a.py", "def save(): pass"),
            ("b.py", "def other(): pass"),
        ]);
        for result in [
            engine.callees(request(&dir, "run")).await.expect("callees"),
            engine
                .callers(request(&dir, "save"))
                .await
                .expect("callers"),
        ] {
            assert_eq!(result.matches.len(), 1);
            assert!(result.matches[0].edges.is_empty(), "{body}: {result:?}");
        }
    }
    engine.close();
}

#[tokio::test]
async fn python_local_imports_only_shadow_calls_in_their_own_function() {
    let engine = ZvecGrep::new();
    for (global, local, call) in [
        ("from a import save", "from b import save", "save()"),
        (
            "from a import save as write",
            "from b import other as write",
            "write()",
        ),
        ("import a as api", "import b as api", "api.save()"),
    ] {
        let dir = fixture(&[
            (
                "use.py",
                &format!("{global}\ndef run():\n    {local}\n    {call}\ndef keep():\n    {call}"),
            ),
            ("a.py", "def save(): pass"),
            ("b.py", "def save(): pass\ndef other(): pass"),
        ]);
        let incoming = engine
            .callers(RelationshipOptions {
                globs: vec!["/a.py".into()],
                ..request(&dir, "save")
            })
            .await
            .expect("callers");
        assert_site(&incoming, "use.py", "use.py");
        assert_eq!(incoming.matches[0].edges[0].line, Some(6));
        let local = engine
            .callees(request(&dir, "run"))
            .await
            .expect("shadowed");
        assert!(local.matches[0].edges.is_empty(), "{local:?}");
        let global = engine
            .callees(request(&dir, "keep"))
            .await
            .expect("unshadowed");
        assert_site(&global, "use.py", "a.py");
    }
    engine.close();
}

#[tokio::test]
async fn declarations_do_not_consume_the_definition_limit() {
    use crate::api::relationships::MAX_SYMBOL_MATCHES;
    let dir = fixture(&[("use.c", "void save(void){}\nvoid run(){save();}")]);
    for i in 0..MAX_SYMBOL_MATCHES {
        fs::write(dir.path().join(format!("h{i}.h")), "void save(void);").expect("prototype");
    }
    let engine = ZvecGrep::new();
    let incoming = engine
        .callers(request(&dir, "save"))
        .await
        .expect("callers");
    assert_site(&incoming, "use.c", "use.c");
    for i in 0..MAX_SYMBOL_MATCHES {
        fs::write(
            dir.path().join(format!("f{i}.c")),
            "static void save(void){}",
        )
        .expect("body");
    }
    let error = engine
        .callers(request(&dir, "save"))
        .await
        .expect_err("too many definitions");
    assert!(error.message().contains("more than"), "{error:?}");
    engine.close();
}

#[tokio::test]
async fn rebound_names_do_not_claim_calls() {
    let engine = ZvecGrep::new();
    for files in [
        vec![(
            "a.py",
            "class A:\n    def save(self): pass\n    def run(self,other):\n        self = other\n        self.save()",
        )],
        vec![
            (
                "a.py",
                "from api import save\nsave = other\ndef run(): save()",
            ),
            ("api.py", "def save(): pass"),
        ],
        vec![(
            "a.c",
            "void save(void){}\nvoid run(void (*save)(void)){save();}",
        )],
        vec![
            (
                "a.c",
                "void save(void){}\n#include \"h.h\"\nvoid run(void){save();}",
            ),
            ("h.h", "#define save() other()"),
        ],
        vec![("a.c", "void save(void){}\nvoid run(void){save(1);}")],
    ] {
        let dir = fixture(&files);
        for (direction, name) in [(Direction::Out, "run"), (Direction::In, "save")] {
            let query = request(&dir, name);
            let result = if direction == Direction::Out {
                engine.callees(query).await
            } else {
                engine.callers(query).await
            }
            .expect("query");
            assert_eq!(result.matches.len(), 1, "{files:?}: {result:?}");
            assert!(result.matches[0].edges.is_empty(), "{files:?}: {result:?}");
        }
    }
    engine.close();
}
