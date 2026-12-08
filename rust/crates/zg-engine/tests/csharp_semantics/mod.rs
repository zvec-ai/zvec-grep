//! C# semantic contracts: execution owners, project identity, conditional
//! visibility and local-name shadowing. See coverage.md for the test matrix.
use super::*;

#[tokio::test]
async fn csharp_top_level_calls_have_an_isolated_owner() {
    check_case(Case {
        name: "csharp_top_level_calls_have_an_isolated_owner",
        files: vec![SourceFile { path: "Program.cs", source: r"Run();
if (true) { Run(); }
void Run() { Next(); }
void Next() {}
class Other { void Call() { Run(); } }
class Local { void Run() {} void Call() { Run(); } }
" }],
        queries: vec![
            Query { operation: "callers", symbol: "<top-level>::Run", expected: json!([{"name":"<top-level>::Run","edges":[{"symbol":{"name":"<top-level>"},"line":1},{"symbol":{"name":"<top-level>"},"line":2}]}]), ..Query::default() },
            Query { operation: "callers", symbol: "<top-level>::Next", expected: json!([{"name":"<top-level>::Next","edges":[{"symbol":{"name":"<top-level>::Run"},"line":3}]}]), ..Query::default() },
            Query { operation: "callees", symbol: "Other::Call", expected: json!([{"name":"Other::Call","edges":[]}]), ..Query::default() },
            Query { operation: "callees", symbol: "Local::Call", expected: json!([{"name":"Local::Call","edges":[{"symbol":{"name":"Local::Run"}}]}]), ..Query::default() },
        ],
    }).await;
}

#[tokio::test]
async fn csharp_conditional_aliases_and_calls_use_only_active_branches() {
    check_case(Case {
        name: "csharp_conditional_aliases_and_calls_use_only_active_branches",
        files: vec![SourceFile { path: "Branches.cs", source: r"#if true
using W = Production;
#else
using W = Mock;
#endif
#if false
using V = Mock;
#elif !false && (true || UNKNOWN)
using V = Production;
#else
using V = Mock;
#endif
class Production { public static void Run() {} }
class Mock { public static void Run() {} }
class Caller {
    void Alias() { W.Run(); V.Run(); }
    void Body() {
#if false
        Mock.Run();
#else
        Production.Run();
#endif
    }
}
" }],
        queries: vec![
            Query { operation: "callees", symbol: "Caller::Alias", expected: json!([{"name":"Caller::Alias","edges":[{"symbol":{"name":"Production::Run"}},{"symbol":{"name":"Production::Run"}}]}]), ..Query::default() },
            Query { operation: "callees", symbol: "Caller::Body", expected: json!([{"name":"Caller::Body","edges":[{"symbol":{"name":"Production::Run"}}]}]), ..Query::default() },
        ],
    }).await;
}

#[tokio::test]
async fn csharp_unknown_conditional_aliases_do_not_guess_or_escape_namespace() {
    check_case(Case {
        name: "csharp_unknown_conditional_aliases_do_not_guess_or_escape_namespace",
        files: vec![SourceFile { path: "Unknown.cs", source: r"namespace A {
#if FEATURE
using W = Production;
#else
using W = Mock;
#endif
class Caller { void Run() { W.Run(); } }
}
namespace B { using W = Production; class Caller { void Run() { W.Run(); } } }
class Production { public static void Run() {} }
class Mock { public static void Run() {} }
" }],
        queries: vec![
            Query { operation: "callees", symbol: "A::Caller::Run", expected: json!([{"name":"A::Caller::Run","edges":[]}]), ..Query::default() },
            Query { operation: "callees", symbol: "B::Caller::Run", expected: json!([{"name":"B::Caller::Run","edges":[{"symbol":{"name":"Production::Run"}}]}]), ..Query::default() },
        ],
    }).await;
}

#[tokio::test]
async fn csharp_patterns_shadow_fields_with_known_or_unknown_types() {
    check_case(Case {
        name: "csharp_patterns_shadow_fields_with_known_or_unknown_types",
        files: vec![SourceFile { path: "Patterns.cs", source: r"class Worker { public bool Ready; public int Run() => 1; public void Deconstruct(out bool ready) { ready = true; } }
class Other { public int Run() => 2; }
class Caller {
    Other w;
    void Property(object o) { if (o is Worker { Ready: true } w) { w.Run(); this.w.Run(); } }
    void Positional(object o) { if (o is Worker(true) w) w.Run(); }
    void Unknown(object o) { if (o is {} w) w.Run(); }
    void List(object[] o) { if (o is [var w]) w.Run(); }
    int Arm(object o) => o switch { Worker {} w => w.Run(), _ => w.Run() };
    void Scoped(object o) { { if (o is Worker {} w) w.Run(); } w.Run(); }
    void Guard(object o) { if (o is not Worker {} w) return; w.Run(); }
    void Nested(object o) { if (o is Worker { Ready: var w }) w.Run(); }
    void Tuple((Worker, int) value) { var (w, _) = value; w.Run(); }
    void Switch(object o) { switch(o) { case Worker { Ready: true } w when w.Ready: w.Run(); break; default: w.Run(); break; } }
    void Loop(object o) { while (o is Worker {} w) { w.Run(); break; } w.Run(); }
}
" }],
        queries: vec![
            Query { operation: "callees", symbol: "Caller::Tuple", expected: json!([{"name":"Caller::Tuple","edges":[]}]), ..Query::default() },
            Query { operation: "callees", symbol: "Caller::Switch", expected: json!([{"name":"Caller::Switch","edges":[{"symbol":{"name":"Worker::Run"}},{"symbol":{"name":"Other::Run"}}]}]), ..Query::default() },
            Query { operation: "callees", symbol: "Caller::Loop", expected: json!([{"name":"Caller::Loop","edges":[{"symbol":{"name":"Worker::Run"}},{"symbol":{"name":"Other::Run"}}]}]), ..Query::default() },

            Query { operation: "callees", symbol: "Caller::Property", expected: json!([{"name":"Caller::Property","edges":[{"symbol":{"name":"Worker::Run"}},{"symbol":{"name":"Other::Run"}}]}]), ..Query::default() },
            Query { operation: "callees", symbol: "Caller::Positional", expected: json!([{"name":"Caller::Positional","edges":[{"symbol":{"name":"Worker::Run"}}]}]), ..Query::default() },
            Query { operation: "callees", symbol: "Caller::Unknown", expected: json!([{"name":"Caller::Unknown","edges":[]}]), ..Query::default() },
            Query { operation: "callees", symbol: "Caller::List", expected: json!([{"name":"Caller::List","edges":[]}]), ..Query::default() },
            Query { operation: "callees", symbol: "Caller::Arm", expected: json!([{"name":"Caller::Arm","edges":[{"symbol":{"name":"Worker::Run"}},{"symbol":{"name":"Other::Run"}}]}]), ..Query::default() },
            Query { operation: "callees", symbol: "Caller::Scoped", expected: json!([{"name":"Caller::Scoped","edges":[{"symbol":{"name":"Worker::Run"}},{"symbol":{"name":"Other::Run"}}]}]), ..Query::default() },
            Query { operation: "callees", symbol: "Caller::Guard", expected: json!([{"name":"Caller::Guard","edges":[{"symbol":{"name":"Worker::Run"}}]}]), ..Query::default() },
            Query { operation: "callees", symbol: "Caller::Nested", expected: json!([{"name":"Caller::Nested","edges":[]}]), ..Query::default() },
        ],
    }).await;
}

#[tokio::test]
async fn csharp_deep_project_references_ignore_unrelated_item_mutations() {
    check_case(Case {
        name: "csharp_deep_project_references_ignore_unrelated_item_mutations",
        files: vec![
            SourceFile {path:"src/Apps/App/App.csproj", source:r#"<Project><ItemGroup><ProjectReference Include="..\..\Lib\Lib.csproj"/><ProjectReference Update="../../Tools/Tools.csproj" Private="false"/><ProjectReference Remove="../../Unused/Unused.csproj"/></ItemGroup></Project>"#},
            SourceFile {path:"src/Apps/App/Caller.cs", source:"class Caller { void Call(Lib.Worker w) { w.Run(); } }"},
            SourceFile {path:"src/Lib/Lib.csproj", source:"<Project/>"},
            SourceFile {path:"src/Lib/Worker.cs", source:"namespace Lib; public class Worker { public void Run(){} }"},
        ],
        queries:vec![Query {operation:"callees",symbol:"Caller::Call",expected:json!([{"name":"Caller::Call","edges":[{"symbol":{"name":"Lib::Worker::Run","filePath":Path::new("src").join("Lib").join("Worker.cs")}}]}]),..Query::default()}],
    }).await;
}

#[tokio::test]
async fn csharp_unknown_declarations_cannot_supply_certain_targets() {
    check_case(Case {
        name: "csharp_unknown_declarations_cannot_supply_certain_targets",
        files: vec![SourceFile {
            path: "Definitions.cs",
            source: r"#if FEATURE
class Worker { public void Run() {} }
#endif
class C {
#if FEATURE
    void Hidden() {}
#endif
    void Call(Worker w) { w.Run(); Hidden(); }
}
class Local {
    void Run() {}
    void Call() {
        Run();
#if FEATURE
        void Run() {}
#endif
    }
}
",
        }],
        queries: vec![
            Query {
                operation: "callees",
                symbol: "Local::Call",
                expected: json!([{"name":"Local::Call","edges":[]}]),
                ..Query::default()
            },
            Query {
                operation: "callees",
                symbol: "C::Call",
                expected: json!([{"name":"C::Call","edges":[]}]),
                ..Query::default()
            },
        ],
    })
    .await;
}

#[tokio::test]
async fn csharp_semantic_refresh_matches_rebuild() {
    let directory = tempfile::tempdir().expect("workspace");
    let root = directory.path().canonicalize().expect("root");
    let server = EmbeddingServer::start().expect("server");
    configure_remote_model(&root, server.address).expect("configuration");
    for (index, condition) in ["true", "false", "FEATURE"].into_iter().enumerate() {
        fs::write(root.join("Program.cs"), format!("#if {condition}\nusing W = Production;\n#else\nusing W = Mock;\n#endif\nRun();\nvoid Run() {{ W.Run(); }}\nclass Production {{ public static void Run() {{}} }}\nclass Mock {{ public static void Run() {{}} }}\n")).expect("source");
        let edges = match condition {
            "true" => json!([{"symbol":{"name":"Production::Run"}}]),
            "false" => json!([{"symbol":{"name":"Mock::Run"}}]),
            _ => json!([]),
        };
        let queries = [Query {
            operation: "callees",
            symbol: "<top-level>::Run",
            expected: json!([{"name":"<top-level>::Run","edges":edges}]),
            ..Query::default()
        }];
        check_indexed_queries(&root, index == 0, "conditional source refresh", &queries).await;
        check_indexed_queries(&root, true, "conditional source rebuild", &queries).await;
    }
}

#[tokio::test]
async fn csharp_entry_locals_and_program_members_keep_distinct_scopes() {
    check_case(Case {
        name: "csharp_entry_locals_and_program_members_keep_distinct_scopes",
        files:vec![SourceFile{path:"Program.cs",source:r"Worker worker = new Worker();
Captured();
void Captured() { worker.Run(); }
FromProgram();
{ void Inner() {} Inner(); }
{ void Inner() {} Inner(); }
class Worker { public void Run() {} }
partial class Program { static void FromProgram() {} }
"},SourceFile{path:"Other.cs",source:"class Other { void Call() { Captured(); } }"}],
        queries:vec![
            Query{operation:"callees",symbol:"<top-level>::Captured",expected:json!([{"name":"<top-level>::Captured","edges":[{"symbol":{"name":"Worker::Run"}}]}]),..Query::default()},
            Query{operation:"callers",symbol:"Program::FromProgram",expected:json!([{"name":"Program::FromProgram","edges":[{"symbol":{"name":"<top-level>"}}]}]),..Query::default()},
            Query{operation:"callers",symbol:"<top-level>::Inner",expected:json!([
                {"name":"<top-level>::Inner","startLine":5,"edges":[{"symbol":{"name":"<top-level>"},"line":5}]},
                {"name":"<top-level>::Inner","startLine":6,"edges":[{"symbol":{"name":"<top-level>"},"line":6}]}
            ]),..Query::default()},
            Query{operation:"callees",symbol:"Other::Call",expected:json!([{"name":"Other::Call","edges":[]}]),..Query::default()},
        ],
    }).await;
}

#[tokio::test]
async fn csharp_conditional_target_refresh_requeues_unchanged_callers() {
    let directory = tempfile::tempdir().expect("workspace");
    let root = directory.path().canonicalize().expect("root");
    let server = EmbeddingServer::start().expect("server");
    configure_remote_model(&root, server.address).expect("configuration");
    fs::write(
        root.join("Caller.cs"),
        "class Caller { void Run(Worker w) { w.Run(); } }",
    )
    .expect("caller");
    for (index, condition) in ["true", "false", "FEATURE", "true"].into_iter().enumerate() {
        fs::write(root.join("Targets.cs"), format!("#if {condition}\nclass Worker {{ public void Run() {{}} }}\n#else\nclass Worker {{ public void Run() {{}} }}\n#endif\n")).expect("targets");
        let edges = match condition {
            "true" => json!([{"symbol":{"name":"Worker::Run","startLine":2}}]),
            "false" => json!([{"symbol":{"name":"Worker::Run","startLine":4}}]),
            _ => json!([]),
        };
        let queries = [Query {
            operation: "callees",
            symbol: "Caller::Run",
            expected: json!([{"name":"Caller::Run","edges":edges}]),
            ..Query::default()
        }];
        check_indexed_queries(&root, index == 0, "conditional target refresh", &queries).await;
        check_indexed_queries(&root, true, "conditional target rebuild", &queries).await;
    }
}
