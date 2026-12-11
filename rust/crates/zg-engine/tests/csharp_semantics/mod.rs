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

#[tokio::test]
async fn csharp_unmodeled_imports_and_bases_do_not_select_outer_decoys() {
    check_case(Case {
        name: "csharp_unmodeled_imports_and_bases_do_not_select_outer_decoys",
        files: vec![SourceFile { path: "Fallbacks.cs", source: r"namespace Production { public class Worker { public static void Run(){} } }
namespace Outer {
    public class Worker { public static void Run(){} }
    namespace Inner {
        using Production;
        class Caller { void Call(){ Worker.Run(); } void Explicit(){ global::Outer.Worker.Run(); } }
    }
    namespace Local {
        using Production;
        class Worker { public static void Run(){} }
        class Caller { void Call(){ Worker.Run(); } }
    }
}
class Base {
    protected void Run(){}
    protected Receiver w;
    protected class Nested { public static void Run(){} }
}
class Receiver { public void Run(){} }
class Container {
    static void Run(){}
    static Receiver w;
    class Nested { public static void Run(){} }
    class Inner : Base {
        void Call(){ Run(); w.Run(); Nested.Run(); }
        void Own(){ OwnMethod(); }
        void OwnMethod(){}
    }
}
" }],
        queries: vec![
            Query {operation:"callees",symbol:"Outer::Inner::Caller::Call",expected:json!([{"name":"Outer::Inner::Caller::Call","edges":[]}]),..Query::default()},
            Query {operation:"callees",symbol:"Outer::Inner::Caller::Explicit",expected:json!([{"name":"Outer::Inner::Caller::Explicit","edges":[{"symbol":{"name":"Outer::Worker::Run"}}]}]),..Query::default()},
            Query {operation:"callees",symbol:"Outer::Local::Caller::Call",expected:json!([{"name":"Outer::Local::Caller::Call","edges":[{"symbol":{"name":"Outer::Local::Worker::Run"}}]}]),..Query::default()},
            Query {operation:"callees",symbol:"Container::Inner::Call",expected:json!([{"name":"Container::Inner::Call","edges":[]}]),..Query::default()},
            Query {operation:"callees",symbol:"Container::Inner::Own",expected:json!([{"name":"Container::Inner::Own","edges":[{"symbol":{"name":"Container::Inner::OwnMethod"}}]}]),..Query::default()},
        ],
    }).await;
}

#[tokio::test]
async fn csharp_unknown_namespace_does_not_impersonate_global_file_local_types() {
    check_case(Case {
        name: "csharp_unknown_namespace_does_not_impersonate_global_file_local_types",
        files: vec![
            SourceFile {path:"Global.cs",source:"class Worker { public static void Run(){} }"},
            SourceFile {path:"Conditional.cs",source:"#if FEATURE\nnamespace A;\n#else\nnamespace B;\n#endif\nclass Worker { public static void Run(){} }\nclass Caller { void Call(){ global::Worker.Run(); } }\n"},
        ],
        queries:vec![Query{operation:"callers",symbol:"Worker::Run",file:Some("Global.cs"),expected:json!([{"name":"Worker::Run","edges":[{"symbol":{"filePath":"Conditional.cs"}}]}])}],
    }).await;
}

#[tokio::test]
async fn csharp_query_variables_block_fields_only_in_their_query_segment() {
    check_case(Case {
        name:"csharp_query_variables_block_fields_only_in_their_query_segment",
        files:vec![SourceFile{path:"Queries.cs",source:r"using System.Linq;
class Worker { public int Run()=>1; }
class Other { public int Run()=>2; public Worker[] Source()=>null; }
class Caller {
    Other w;
    object From()=>from w in w.Source() select w.Run();
    object Let(Worker[] items)=>from item in items let w=item select w.Run();
    object Join(Worker[] items)=>from item in items join w in items on w.Run() equals w.Run() select w.Run();
    object Group(Worker[] items)=>from w in items group w by w.Run() into grouped select w.Run();
    object Into(Worker[] items)=>from item in items select item into w select w.Run();
    object JoinInto(Worker[] items)=>from item in items join w in items on item.Run() equals w.Run() into groupItems select w.Run();
    void Outside(Worker[] items){ var q=from w in items select w.Run(); w.Run(); }
}
"}],
        queries:vec![
            Query{operation:"callees",symbol:"Caller::From",expected:json!([{"name":"Caller::From","edges":[{"symbol":{"name":"Other::Source"}}]}]),..Query::default()},
            Query{operation:"callees",symbol:"Caller::Let",expected:json!([{"name":"Caller::Let","edges":[]}]),..Query::default()},
            Query{operation:"callees",symbol:"Caller::Join",expected:json!([{"name":"Caller::Join","edges":[{"symbol":{"name":"Other::Run"}}]}]),..Query::default()},
            Query{operation:"callees",symbol:"Caller::Group",expected:json!([{"name":"Caller::Group","edges":[{"symbol":{"name":"Other::Run"}}]}]),..Query::default()},
            Query{operation:"callees",symbol:"Caller::Into",expected:json!([{"name":"Caller::Into","edges":[]}]),..Query::default()},
            Query{operation:"callees",symbol:"Caller::JoinInto",expected:json!([{"name":"Caller::JoinInto","edges":[{"symbol":{"name":"Other::Run"}}]}]),..Query::default()},
            Query{operation:"callees",symbol:"Caller::Outside",expected:json!([{"name":"Caller::Outside","edges":[{"symbol":{"name":"Other::Run"}}]}]),..Query::default()},
        ],
    }).await;
}

#[tokio::test]
async fn csharp_lookup_barriers_preserve_nearer_and_explicit_names() {
    check_case(Case {
        name:"csharp_lookup_barriers_preserve_nearer_and_explicit_names",
        files:vec![SourceFile{path:"Scopes.cs",source:r"using Nested = global::Decoy;
using Inherited = global::DecoyReceiver;
class DecoyReceiver { public void Run(){} }
class Decoy { public static void Run(){} }
class Imports { public class Worker { public static void Run(){} } }
class Base { protected class Nested { public static void Run(){} } protected class Inherited { public void Run(){} } }
namespace Outer {
    class Worker { public static void Run(){} }
    namespace Inner {
        using static global::Imports;
        class Imported { void Call(){ Worker.Run(); } }
    }
    namespace Inner { class Sibling { void Call(){ Worker.Run(); } } }
    namespace Disabled {
#if false
        using static global::Imports;
#endif
        class Caller { void Call(){ Worker.Run(); } }
    }
}
partial class Derived(Inherited n) {
    void FromParameter(){ n.Run(); }
    void Call(){ Nested.Run(); }
    void Explicit(){ global::Decoy.Run(); }
    class Own { public static void Run(){} }
    void OwnCall(){ Own.Run(); }
}
"},SourceFile{path:"BaseList.cs",source:"partial class Derived : Base {}"}],
        queries:vec![
            Query{operation:"callees",symbol:"Outer::Inner::Imported::Call",expected:json!([{"name":"Outer::Inner::Imported::Call","edges":[]}]),..Query::default()},
            Query{operation:"callees",symbol:"Outer::Inner::Sibling::Call",expected:json!([{"name":"Outer::Inner::Sibling::Call","edges":[{"symbol":{"name":"Outer::Worker::Run"}}]}]),..Query::default()},
            Query{operation:"callees",symbol:"Outer::Disabled::Caller::Call",expected:json!([{"name":"Outer::Disabled::Caller::Call","edges":[{"symbol":{"name":"Outer::Worker::Run"}}]}]),..Query::default()},
            Query{operation:"callees",symbol:"Derived::FromParameter",expected:json!([{"name":"Derived::FromParameter","edges":[]}]),..Query::default()},
            Query{operation:"callees",symbol:"Derived::Call",expected:json!([{"name":"Derived::Call","edges":[]}]),..Query::default()},
            Query{operation:"callees",symbol:"Derived::Explicit",expected:json!([{"name":"Derived::Explicit","edges":[{"symbol":{"name":"Decoy::Run"}}]}]),..Query::default()},
            Query{operation:"callees",symbol:"Derived::OwnCall",expected:json!([{"name":"Derived::OwnCall","edges":[{"symbol":{"name":"Derived::Own::Run"}}]}]),..Query::default()},
        ],
    }).await;
}

#[tokio::test]
async fn csharp_query_explicit_types_and_join_keys_keep_their_scopes() {
    check_case(Case {
        name:"csharp_query_explicit_types_and_join_keys_keep_their_scopes",
        files:vec![SourceFile{path:"TypedQueries.cs",source:r"using System.Linq;
class Worker { public int Run()=>1; }
class Other { public int Run()=>2; public Worker[] Source()=>null; }
class Caller {
    Other w;
    object Typed(Worker[] items)=>from Worker w in items select w.Run();
    object Join(Worker[] items)=>from item in items join Worker w in items on w.Run() equals w.Run() select w.Run();
    object Outer(Worker[] items)=>from Worker w in items join v in w.Source() on w.Run() equals w.Run() select w.Run();
    object Nested(Worker[] items)=>from Worker item in items select (from w in items select w.Run());
}
"}],
        queries:vec![
            Query{operation:"callees",symbol:"Caller::Typed",expected:json!([{"name":"Caller::Typed","edges":[{"symbol":{"name":"Worker::Run"}}]}]),..Query::default()},
            Query{operation:"callees",symbol:"Caller::Join",expected:json!([{"name":"Caller::Join","edges":[{"symbol":{"name":"Other::Run"}},{"symbol":{"name":"Worker::Run"}},{"symbol":{"name":"Worker::Run"}}]}]),..Query::default()},
            Query{operation:"callees",symbol:"Caller::Outer",expected:json!([{"name":"Caller::Outer","edges":[{"symbol":{"name":"Other::Source"}},{"symbol":{"name":"Worker::Run"}},{"symbol":{"name":"Other::Run"}},{"symbol":{"name":"Worker::Run"}}]}]),..Query::default()},
            Query{operation:"callees",symbol:"Caller::Nested",expected:json!([{"name":"Caller::Nested","edges":[]}]),..Query::default()},
        ],
    }).await;
}

#[tokio::test]
async fn csharp_partial_base_changes_requeue_unchanged_callers() {
    let directory = tempfile::tempdir().expect("workspace");
    let root = directory.path().canonicalize().expect("root");
    let server = EmbeddingServer::start().expect("server");
    configure_remote_model(&root, server.address).expect("configuration");
    fs::write(
        root.join("Caller.cs"),
        "partial class Outer { static void Run(){} partial class Inner { void Call(){ Run(); } } }",
    )
    .expect("caller");
    fs::write(
        root.join("Base.cs"),
        "class Base { protected void Run(){} }",
    )
    .expect("base");
    for (index, has_base) in [false, true, false].into_iter().enumerate() {
        let bases = if has_base { " : Base" } else { "" };
        fs::write(
            root.join("Parts.cs"),
            format!("partial class Outer {{ partial class Inner{bases} {{}} }}"),
        )
        .expect("partial declaration");
        let edges = if has_base {
            json!([])
        } else {
            json!([{"symbol":{"name":"Outer::Run"}}])
        };
        let queries = [Query {
            operation: "callees",
            symbol: "Outer::Inner::Call",
            expected: json!([{"name":"Outer::Inner::Call","edges":edges}]),
            ..Query::default()
        }];
        check_indexed_queries(&root, index == 0, "partial base refresh", &queries).await;
        check_indexed_queries(&root, true, "partial base rebuild", &queries).await;
    }
}

#[tokio::test]
async fn csharp_query_expression_locals_stay_in_their_implicit_lambda() {
    check_case(Case {
        name:"csharp_query_expression_locals_stay_in_their_implicit_lambda",
        files:vec![SourceFile{path:"QueryLocals.cs",source:r"using System.Linq;
class Worker { public int Run()=>1; }
class Other { public int Run()=>2; }
class Caller {
    Other w;
    bool Get(out Worker w) { w=null; return true; }
    object[] Source(out Worker w) { w=null; return null; }
    void Pattern(object[] items) { var q=from o in items where o is Worker w && w.Run()>0 select w.Run(); w.Run(); }
    void Out(object[] items) { var q=from o in items let ok=Get(out var w) && w.Run()>0 select w.Run(); w.Run(); }
    void Select(object[] items) { var q=from o in items select Get(out Worker w) && w.Run()>0; w.Run(); }
    void Initial() { var q=from o in Source(out Worker w) select w.Run(); w.Run(); }
}
"}],
        queries:vec![
            Query{operation:"callees",symbol:"Caller::Pattern",expected:json!([{"name":"Caller::Pattern","edges":[{"symbol":{"name":"Worker::Run"}},{"symbol":{"name":"Other::Run"}},{"symbol":{"name":"Other::Run"}}]}]),..Query::default()},
            Query{operation:"callees",symbol:"Caller::Out",expected:json!([{"name":"Caller::Out","edges":[{"symbol":{"name":"Caller::Get"}},{"symbol":{"name":"Other::Run"}},{"symbol":{"name":"Other::Run"}}]}]),..Query::default()},
            Query{operation:"callees",symbol:"Caller::Select",expected:json!([{"name":"Caller::Select","edges":[{"symbol":{"name":"Caller::Get"}},{"symbol":{"name":"Worker::Run"}},{"symbol":{"name":"Other::Run"}}]}]),..Query::default()},
            Query{operation:"callees",symbol:"Caller::Initial",expected:json!([{"name":"Caller::Initial","edges":[{"symbol":{"name":"Caller::Source"}},{"symbol":{"name":"Worker::Run"}},{"symbol":{"name":"Worker::Run"}}]}]),..Query::default()},
        ],
    }).await;
}

#[tokio::test]
async fn csharp_qualified_paths_bind_the_nearest_head_before_the_tail() {
    check_case(Case {
        name: "csharp_qualified_paths_bind_the_nearest_head_before_the_tail",
        files: vec![SourceFile {
            path: "Qualified.cs",
            source: r"using Q = global::Outer.Q;
class Base { public class Worker { public static void Run(){} } }
class Outer {
    public class Q { public class Worker { public static void Run(){} } }
    class Inner {
        public class Q : Base {}
        void Call(){ Q.Worker.Run(); }
    }
}
namespace N {
    namespace Q { class Other {} }
    class Caller { void Call(){ Q.Worker.Run(); } }
}
",
        }],
        queries: vec![
            Query {
                operation: "callees",
                symbol: "Outer::Inner::Call",
                expected: json!([{"name":"Outer::Inner::Call","edges":[]}]),
                ..Query::default()
            },
            Query {
                operation: "callees",
                symbol: "N::Caller::Call",
                expected: json!([{"name":"N::Caller::Call","edges":[]}]),
                ..Query::default()
            },
        ],
    })
    .await;
}

#[tokio::test]
async fn csharp_qualified_paths_respect_file_local_head_precedence() {
    check_case(Case {
        name:"csharp_qualified_paths_respect_file_local_head_precedence",
        files:vec![
            SourceFile{path:"Local.cs",source:"file class F : Base {} class Caller { void Call(){ F.Worker.Run(); } }"},
            SourceFile{path:"Other.cs",source:"class F { public class Worker { public static void Run(){} } } class Base { public class Worker { public static void Run(){} } }"},
        ],
        queries:vec![Query{operation:"callees",symbol:"Caller::Call",expected:json!([{"name":"Caller::Call","edges":[]}]),..Query::default()}],
    }).await;
}

#[tokio::test]
async fn csharp_type_and_namespace_heads_obey_project_precedence() {
    check_case(Case {
        name:"csharp_type_and_namespace_heads_obey_project_precedence",
        files:vec![
            SourceFile{path:"App/App.csproj",source:r#"<Project><ItemGroup><ProjectReference Include="../Lib/Lib.csproj"/><ProjectReference Include="../Types/Types.csproj"/></ItemGroup></Project>"#},
            SourceFile{path:"Lib/Lib.csproj",source:"<Project/>"},
            SourceFile{path:"Types/Types.csproj",source:"<Project/>"},
            SourceFile{path:"App/App.cs",source:"class Base { public class Worker { public static void Run(){} } } class F : Base {} namespace G { class Marker {} } class Caller { void Type(){ F.Worker.Run(); } void Namespace(){ G.Worker.Run(); } }"},
            SourceFile{path:"Lib/Lib.cs",source:"namespace F { public class Worker { public static void Run(){} } } namespace G { public class Worker { public static void Run(){} } }"},
            SourceFile{path:"Types/Types.cs",source:"class G { public class Worker { public static void Run(){} } }"},
        ],
        queries:vec![
            Query{operation:"callees",symbol:"Caller::Type",expected:json!([{"name":"Caller::Type","edges":[]}]),..Query::default()},
            Query{operation:"callees",symbol:"Caller::Namespace",expected:json!([{"name":"Caller::Namespace","edges":[{"symbol":{"name":"G::Worker::Run","filePath":Path::new("Lib").join("Lib.cs")}}]}]),..Query::default()},
        ],
    }).await;
}

#[tokio::test]
async fn csharp_dotted_namespace_changes_requeue_unchanged_alias_callers() {
    let directory = tempfile::tempdir().expect("workspace");
    let root = directory.path().canonicalize().expect("root");
    let server = EmbeddingServer::start().expect("server");
    configure_remote_model(&root, server.address).expect("configuration");
    fs::write(root.join("Caller.cs"), "using Q = global::Targets; namespace N { class Caller { void Call(){ Q.Worker.Run(); } } } namespace Targets { class Worker { public static void Run(){} } }").expect("caller");
    for (index, has_namespace) in [false, true, false].into_iter().enumerate() {
        fs::write(
            root.join("Existing.cs"),
            if has_namespace {
                "namespace N.Q { class Other {} }"
            } else {
                "class Unrelated {}"
            },
        )
        .expect("namespace declaration");
        let edges = if has_namespace {
            json!([])
        } else {
            json!([{"symbol":{"name":"Targets::Worker::Run"}}])
        };
        let queries = [Query {
            operation: "callees",
            symbol: "N::Caller::Call",
            expected: json!([{"name":"N::Caller::Call","edges":edges}]),
            ..Query::default()
        }];
        check_indexed_queries(&root, index == 0, "dotted namespace refresh", &queries).await;
        check_indexed_queries(&root, true, "dotted namespace rebuild", &queries).await;
    }
}

#[tokio::test]
async fn csharp_linked_sources_follow_the_return_type_at_the_declaration() {
    check_case(Case {
        name: "csharp_linked_sources_follow_the_return_type_at_the_declaration",
        files: vec![
            SourceFile { path: "Directory.Build.props", source: r"<Project><PropertyGroup><Common>$(MSBuildThisFileDirectory)Shared\</Common></PropertyGroup></Project>" },
            SourceFile { path: "App/App.csproj", source: r#"<Project>
<ItemGroup Condition="'$(Stub)' != 'true'"><Compile Include="$(Common)**\*.cs" /></ItemGroup>
<ItemGroup Condition="'$(Stub)' == 'true'"><Compile Remove="**\*.cs" /><Compile Include="Stub.cs" /></ItemGroup>
</Project>"# },
            SourceFile { path: "src/runtime.d.ts", source: "interface IDisposable { dispose(): void; }" },
            SourceFile { path: "Other/IDisposable.cs", source: "class IDisposable {}" },
            SourceFile { path: "Shared/Models/Address.cs", source: r"namespace Models;
class Address { public int Port() => 1; public static Address Copy() => new Address(); }
class Context : System.IDisposable {
    public void Dispose() {}
    protected Address? Read() => Address.Copy();
}" },
            SourceFile { path: "App/Parent.cs", source: "using Models; namespace Client; partial class Request : Context {}" },
            SourceFile { path: "App/Request.cs", source: r"namespace Client;
class Simple {
    Models.Address Local { get; }
    int Direct() => Local.Port();
}
partial class Request {
    Models.Address Local { get; }
    int Direct() => Local.Port();
    int ViaBase() { var addr = Read(); return addr.Port(); }
    int Shadow(System.Func<Other> Read) { var addr = Read(); return addr.Port(); }
}
class Other { public int Port() => 2; }" },
            SourceFile { path: "App/Stub.cs", source: "class Stub { void Skip(Models.Address a){ a.Port(); } }" },
            SourceFile { path: "Other/Other.csproj", source: "<Project/>" },
            SourceFile { path: "Other/Decoy.cs", source: "class Decoy { void Skip(Models.Address a){ a.Port(); } }" },
        ],
        queries: vec![
            Query {operation:"callers", symbol:"Models::Address::Port",expected:json!([{"name":"Models::Address::Port","edges":[{"symbol":{"name":"Client::Simple::Direct"}},{"symbol":{"name":"Client::Request::Direct"}},{"symbol":{"name":"Client::Request::ViaBase"}}]}]), ..Query::default()},
            Query {operation:"callers", symbol:"Models::Address::Copy",expected:json!([{"name":"Models::Address::Copy","edges":[{"symbol":{"name":"Models::Context::Read"}}]}]), ..Query::default()},
        ]
    }).await;
}

#[tokio::test]
async fn csharp_conditional_constructors_bind_only_the_unconditional_type() {
    check_case(Case {
        name: "csharp_conditional_constructors_bind_only_the_unconditional_type",
        files: vec![SourceFile {path:"Token.cs",source:r"class Token {
#if MODERN
    public Token(string[] parts) {}
#else
    public Token(System.Collections.Generic.IEnumerable<string> parts) {}
#endif
}
class User { void Build(string[] parts) { new Token(parts); } }
class Decoy { public Decoy(int i){} public Decoy(string s){} }
class Ambiguous { void Build(){ new Decoy(1); } }"}],
        queries:vec![
            Query {operation:"callees",symbol:"User::Build",expected:json!([{"name":"User::Build","edges":[{"symbol":{"name":"Token"},"line":8}]}]), ..Query::default()},
            Query {operation:"callees",symbol:"Ambiguous::Build",expected:json!([{"name":"Ambiguous::Build","edges":[]}]), ..Query::default()},
        ],
    }).await;
}

#[tokio::test]
async fn csharp_alias_and_ambiguous_factory_never_select_an_outer_namesake() {
    check_case(Case {
        name: "csharp_alias_and_ambiguous_factory_never_select_an_outer_namesake",
        files: vec![
            SourceFile {path:"Types.cs",source:r"namespace N;
class Address { public static void Copy() {} public void Port() {} }
class Base { protected class Address { public static void Copy() {} } }
class Root {
    Address Read(int n=0) => new Address();
    Address Read(string s=null) => new Address();
    void Use() { var addr = Read(); addr.Port(); }
}"},
            SourceFile {path:"Base.cs",source:"using IDisposable = N.Base; namespace N; partial class Owner : IDisposable {}"},
            SourceFile {path:"Site.cs",source:"namespace N; partial class Owner { void Run() { Address.Copy(); } }"},
        ],
        queries:vec![
            Query {operation:"callers",symbol:"N::Address::Copy",expected:json!([{"name":"N::Address::Copy","edges":[]}]), ..Query::default()},
            Query {operation:"callers",symbol:"N::Address::Port",expected:json!([{"name":"N::Address::Port","edges":[]}]), ..Query::default()},
        ],
    }).await;
}

#[tokio::test]
async fn csharp_outer_local_function_shadows_factory_in_nested_function() {
    check_case(Case {
        name: "csharp_outer_local_function_shadows_factory_in_nested_function",
        files: vec![SourceFile {
            path: "Root.cs",
            source: r"namespace N;
class Address { public int Port() => 1; public int Size() => 2; }
class Other { public int Port() => 3; }
class Root {
    Address Read() => new Address();
    void Use() {
        Other Read() => new Other();
        int Inner() { var addr = Read(); return addr.Port(); }
    }
    void Separate() {
        int Inner() { var addr = Read(); return addr.Size(); }
    }
}",
        }],
        queries: vec![
            Query {
                operation: "callers",
                symbol: "N::Address::Port",
                expected: json!([{"name":"N::Address::Port","edges":[]}]),
                ..Query::default()
            },
            Query {
                operation: "callers",
                symbol: "N::Address::Size",
                expected: json!([{"name":"N::Address::Size","edges":[{"symbol":{"name":"N::Root::Separate::Inner"},"line":11}]}]),
                ..Query::default()
            },
        ],
    }).await;
}
