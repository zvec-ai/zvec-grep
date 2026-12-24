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
    ] {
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
            "package a; class Api { void save(){} void save(int x){} }",
            "Use.java",
            "package a; class Use { void run(Api x){x.save();} }",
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

#[tokio::test]
async fn cross_file_revision_stays_in_the_tree() -> Result<(), Box<dyn std::error::Error>> {
    let dir = fixture(&[
        (
            "main.ts",
            "import {save as write} from './api'; function run(){ write(); }",
        ),
        ("api.ts", "export function save(){}"),
    ]);
    for args in [
        &["init", "-q"][..],
        &["add", "main.ts", "api.ts"],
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
    fs::write(dir.path().join("api.ts"), "export function changed(){}")?;
    fs::write(dir.path().join("main.ts"), "function run(){}")?;
    let engine = ZvecGrep::new();
    for (direction, symbol, endpoint) in [
        (Direction::In, "save", "main.ts"),
        (Direction::Out, "run", "api.ts"),
    ] {
        let req = RelationshipOptions {
            revision: Some("HEAD".into()),
            kinds: Some(vec![crate::domain::GraphEdgeKind::Calls]),
            ..request(&dir, symbol)
        };
        let result = engine.relationships(direction, req.clone()).await?;
        assert_site(&result, "main.ts", endpoint);
        assert!(result.source_scan.and_then(|s| s.commit).is_some());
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
