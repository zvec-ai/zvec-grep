//! Regression checks for call targets across scopes, assignments and imports.
#[path = "csharp_semantics/mod.rs"]
mod csharp_semantics;
mod kotlin_semantics;
#[allow(dead_code)]
mod support;

use serde_json::{Value, json};
use std::{fs, path::Path};
use support::{EmbeddingServer, configure_remote_model, index_options};
use zg_engine::{ZvecGrep, api::relationships::RelationshipOptions};

#[tokio::test]
async fn go_narrowed_receiver_does_not_escape_its_branch_or_loop() {
    check_case(Case {
        name: "go_narrowed_receiver_does_not_escape_its_branch_or_loop",
        files: vec![SourceFile {
            path: "scope.go",
            source: "package scope\n\
                     type Left struct{}\n\
                     func (v Left) Work() {}\n\
                     type Right struct{}\n\
                     func (v Right) Work() {}\n\
                     func run(v Right, x any, things []Left) {\n\
                         v.Work()\n\
                         for _, v := range things { v.Work() }\n\
                         v.Work()\n\
                         switch v := x.(type) {\n\
                         case Left: v.Work()\n\
                         case Right: v.Work()\n\
                         }\n\
                         v.Work()\n\
                     }\n",
        }],
        queries: vec![Query {
            operation: "callees",
            symbol: "run",
            expected: json!([{"name": "run", "edges": [
                {"symbol": {"name": "Right::Work"}, "line": 7},
                {"symbol": {"name": "Left::Work"}, "line": 8},
                {"symbol": {"name": "Right::Work"}, "line": 9},
                {"symbol": {"name": "Left::Work"}, "line": 11},
                {"symbol": {"name": "Right::Work"}, "line": 12},
                {"symbol": {"name": "Right::Work"}, "line": 14}
            ]}]),
            ..Query::default()
        }],
    })
    .await;
}

#[tokio::test]
async fn jsx_respects_intrinsic_elements_and_parameter_shadowing() {
    check_case(Case {
        name: "jsx_respects_intrinsic_elements_and_parameter_shadowing",
        files: vec![SourceFile {
            path: "components.tsx",
            source: "function Button() { return null; }\nfunction button() { return null; }\nfunction render() { return <><button/><Button/></>; }\nfunction shadow(Button: () => any) { return <Button/>; }\n",
        }],
        queries: vec![
            Query { operation: "callees", symbol: "render", expected: json!([
                {"name": "render", "edges": [{"symbol": {"name": "Button"}}]}
            ]), ..Query::default() },
            Query { operation: "callees", symbol: "shadow", expected: json!([
                {"name": "shadow", "edges": []}
            ]), ..Query::default() },
            Query { operation: "callers", symbol: "button", expected: json!([
                {"name": "button", "edges": []}
            ]), ..Query::default() },
        ],
    }).await;
}

#[tokio::test]
async fn default_object_import_does_not_bind_properties_overwritten_by_unknown_spread() {
    check_case(Case {
        name: "default_object_import_does_not_bind_properties_overwritten_by_unknown_spread",
        files: vec![
            SourceFile { path: "api.ts", source: "export function original() {}\ndeclare const unknown: Record<string, () => void>;\nconst api = { run: original, ...unknown };\nexport default api;\n" },
            SourceFile { path: "use.ts", source: "import facade from './api';\nexport function invoke() { facade.run(); }\n" },
        ],
        queries: vec![Query { operation: "callees", symbol: "invoke", expected: json!([
            {"name": "invoke", "edges": []}
        ]), ..Query::default() }],
    }).await;
}

#[tokio::test]
async fn javascript_global_receivers_do_not_cross_module_or_parameter_boundaries() {
    check_case(Case {
        name: "javascript_global_receivers_do_not_cross_module_or_parameter_boundaries",
        files: vec![
            SourceFile { path: "global.js", source: "class Shared { run() {} }\n" },
            SourceFile { path: "module.js", source: "export class Shared { run() {} }\n" },
            SourceFile { path: "caller.js", source: "function invoke() { const x = new Shared(); x.run(); }\n" },
            SourceFile { path: "module_user.js", source: "export function moduleCaller() { const x = new Shared(); x.run(); }\n" },
            SourceFile { path: "cjs_user.js", source: "const external = require('external');\nfunction cjsCaller() { const x = new Shared(); x.run(); }\n" },
            SourceFile { path: "shadow.js", source: "function shadow(Shared) { const x = new Shared(); x.run(); }\n" },
            SourceFile { path: "commonjs.js", source: "class Private { run() {} }\nmodule.exports = Private;\n" },
            SourceFile { path: "private_user.js", source: "function noLeak() { const x = new Private(); x.run(); }\n" },
        ],
        queries: vec![
            Query { operation: "callers", symbol: "Shared::run", file: Some("global.js"), expected: json!([
                {"name": "Shared::run", "edges": [{"symbol": {"name": "invoke"}}]}
            ]) },
            Query { operation: "callers", symbol: "Shared::run", file: Some("module.js"), expected: json!([
                {"name": "Shared::run", "edges": []}
            ]) },
            Query { operation: "callers", symbol: "Private::run", expected: json!([
                {"name": "Private::run", "edges": []}
            ]), ..Query::default() },
        ],
    }).await;
}

#[tokio::test]
async fn javascript_static_initializer_keeps_nested_calls_and_repeated_sites() {
    check_case(Case {
        name: "javascript_static_initializer_keeps_nested_calls_and_repeated_sites",
        files: vec![SourceFile {
            path: "static.js",
            source: "class C {\n  static {\n    function nested() { target(); target(); }\n    nested();\n  }\n}\nfunction target() {}\n",
        }],
        queries: vec![
            Query { operation: "callees", symbol: "C::static {}", expected: json!([
                {"name": "C::static {}", "edges": [{"symbol": {"name": "C::nested"}, "line": 4}]}
            ]), ..Query::default() },
            Query { operation: "callers", symbol: "target", expected: json!([
                {"name": "target", "edges": [
                    {"symbol": {"name": "C::nested"}, "line": 3},
                    {"symbol": {"name": "C::nested"}, "line": 3}
                ]}
            ]), ..Query::default() },
        ],
    }).await;
}

struct SourceFile {
    path: &'static str,
    source: &'static str,
}

struct Case {
    name: &'static str,
    files: Vec<SourceFile>,
    queries: Vec<Query>,
}

#[derive(Default)]
struct Query {
    operation: &'static str,
    symbol: &'static str,
    file: Option<&'static str>,
    expected: Value,
}

async fn check_case(case: Case) {
    let directory = tempfile::tempdir().expect("source workspace");
    let root = directory.path().canonicalize().expect("canonical root");
    let server = EmbeddingServer::start().expect("local embedding server");
    configure_remote_model(&root, server.address).expect("embedding configuration");
    for file in &case.files {
        let path = root.join(file.path);
        fs::create_dir_all(path.parent().expect("source parent")).expect("source directory");
        fs::write(path, file.source).expect("write source");
    }
    check_indexed_queries(&root, true, case.name, &case.queries).await;
}

async fn check_indexed_queries(root: &Path, rebuild: bool, case: &str, queries: &[Query]) {
    let engine = ZvecGrep::new();
    let mut options = index_options(root);
    options.graph_indexing = Some(true);
    options.rebuild = rebuild;
    let indexed = engine.index(options).await;
    engine.close();
    let indexed = indexed.expect("index sources");
    assert_eq!(indexed.files_failed, 0, "{case}: {indexed:?}");

    // Query a reopened store directly so the assertions cover the rebuilt
    // relationships without relying on a follow-up settle pass.
    let engine = ZvecGrep::new();
    let mut errors = Vec::new();
    for query in queries {
        let options = RelationshipOptions {
            root: Some(root.to_path_buf()),
            symbol: query.symbol.into(),
            limit: Some(50),
            globs: query.file.into_iter().map(Into::into).collect(),
            ..RelationshipOptions::default()
        };
        let result = match query.operation {
            "callers" => engine.callers(options).await,
            "callees" => engine.callees(options).await,
            _ => panic!("unknown query operation"),
        }
        .expect("query relationships");
        assert!(result.matches.iter().all(|group| !group.truncated));
        let actual = serde_json::to_value(result.matches).expect("serialize matches");
        if !matches_expected(&actual, &query.expected) {
            errors.push(format!(
                "{} {}: expected {}, actual {actual}",
                query.operation, query.symbol, query.expected
            ));
        }
    }
    engine.close();
    assert!(errors.is_empty(), "{case}: {}", errors.join("\n"));
}

#[tokio::test]
async fn unrelated_language_types_preserve_inherited_and_typed_calls() {
    let directory = tempfile::tempdir().expect("source workspace");
    let root = directory.path().canonicalize().expect("canonical root");
    let server = EmbeddingServer::start().expect("local embedding server");
    configure_remote_model(&root, server.address).expect("embedding configuration");
    fs::write(
        root.join("example.py"),
        "class PyBase:
    def work(self): pass
class Child(PyBase):
    def emit(self): self.work()
class Client:
    def send(self): pass
class Unrelated:
    def work(self): pass
    def send(self): pass
def forward(client: Client): client.send()
def ambiguous(x: Shared): x.send()
",
    )
    .expect("write Python callers");
    for module in ["one.py", "two.py"] {
        fs::write(
            root.join(module),
            "class Shared:\n    def send(self): pass\n",
        )
        .expect("write same-language namesakes");
    }
    fs::write(
        root.join("Example.java"),
        "class Base { void notifyLater() {} }
class JavaChild extends Base { void emit() { super.notifyLater(); } }
class Unrelated { void notifyLater() {} }
",
    )
    .expect("write Java caller");
    let callees = |file, symbol, target| Query {
        operation: "callees",
        symbol,
        file: Some(file),
        expected: json!([{"name": symbol, "filePath": file, "edges": [
            {"symbol": {"name": target, "filePath": file}}
        ]}]),
    };
    let mut queries = vec![
        callees("example.py", "Child::emit", "PyBase::work"),
        callees("example.py", "forward", "Client::send"),
        Query {
            operation: "callees",
            symbol: "ambiguous",
            file: Some("example.py"),
            expected: json!([{"name": "ambiguous", "edges": []}]),
        },
        callees("Example.java", "JavaChild::emit", "Base::notifyLater"),
    ];
    check_indexed_queries(&root, true, "before addition", &queries).await;

    let cpp = root.join("example.cpp");
    fs::write(
        &cpp,
        "struct CppBase { void work() {} };
struct Child : CppBase { void emit() { this->work(); } };
struct Unrelated { void work() {} };
namespace decoy { struct Client {}; }
struct JavaChild {};
struct Base {};
struct Shared {};
",
    )
    .expect("add C++ namesakes");
    queries.push(callees("example.cpp", "Child::emit", "CppBase::work"));
    check_indexed_queries(&root, false, "incremental addition", &queries).await;
    check_indexed_queries(&root, true, "mixed-language rebuild", &queries).await;
    let csharp = root.join("Names.cs");
    fs::write(&csharp, "class Child {} class Client {} class JavaChild {} class Base {} class PyBase {} class CppBase {} class Shared {}").expect("add C# namesakes");
    check_indexed_queries(&root, false, "C# namesakes added", &queries).await;
    check_indexed_queries(&root, true, "C# mixed-language rebuild", &queries).await;
    fs::remove_file(csharp).expect("remove C# namesakes");
    check_indexed_queries(&root, false, "C# namesakes removed", &queries).await;
    fs::remove_file(cpp).expect("remove C++ namesakes");
    queries.pop();
    check_indexed_queries(&root, false, "incremental removal", &queries).await;
}

#[tokio::test]
async fn cpp_namespaces_and_using_members_ignore_python_classes() {
    let directory = tempfile::tempdir().expect("workspace");
    let root = directory.path().canonicalize().expect("canonical root");
    let server = EmbeddingServer::start().expect("embedding server");
    configure_remote_model(&root, server.address).expect("embedding configuration");
    for (path, source) in [
        ("api.h", "namespace service { void ping(); }\n"),
        (
            "api.cpp",
            "#include \"api.h\"\nnamespace service { void ping() {} }\n",
        ),
        (
            "caller.cpp",
            "#include \"api.h\"\nnamespace service { void invoke() { ping(); } }\ntemplate<class T> struct Caller : Base<T> { using Base<T>::Run; void Call() { Run(); } };\n",
        ),
    ] {
        fs::write(root.join(path), source).expect("write C++ sources");
    }
    let queries = [
        Query {
            operation: "callees",
            symbol: "service::invoke",
            expected: json!([{"edges":[{"symbol":{"name":"service::ping","filePath":"api.cpp"}}]}]),
            ..Query::default()
        },
        Query {
            operation: "callees",
            symbol: "Caller::Call",
            expected: json!([{"edges":[]}]),
            ..Query::default()
        },
    ];
    check_indexed_queries(&root, true, "C++ only", &queries).await;
    let names = root.join("names.py");
    fs::write(
        &names,
        "class service: pass\nclass Base:\n    def Run(self): pass\n",
    )
    .expect("write namesakes");
    check_indexed_queries(&root, false, "Python classes added", &queries).await;
    check_indexed_queries(&root, true, "mixed rebuild", &queries).await;
    fs::remove_file(names).expect("remove namesakes");
    check_indexed_queries(&root, false, "Python classes removed", &queries).await;
}

#[tokio::test]
async fn go_receiver_types_ignore_other_languages_in_package() {
    check_case(Case {
        name: "Go receiver types",
        files: vec![
            SourceFile {
                path: "go.mod",
                source: "module example.com/project\n\ngo 1.23\n",
            },
            SourceFile {
                path: "api/client.go",
                source: "package api\n\
                         type Client struct{}\nfunc (c Client) Run() {}\n\
                         type Other struct{}\nfunc (o Other) Run() {}\n\
                         func local(c Client) { c.Run() }\n",
            },
            SourceFile {
                path: "other/client.go",
                source: "package other\ntype Client struct{}\nfunc (c Client) Run() {}\n",
            },
            SourceFile {
                path: "api/names.py",
                source: "class Client: pass\n",
            },
            SourceFile {
                path: "app.go",
                source: "package app\nimport \"example.com/project/api\"\n\
                         func imported(c api.Client) { c.Run() }\n",
            },
        ],
        queries: ["local", "imported"]
            .map(|symbol| Query {
                operation: "callees",
                symbol,
                expected: json!([{"edges":[{"symbol":{
                    "name": "Client::Run", "filePath": Path::new("api").join("client.go")
                }}]}]),
                ..Query::default()
            })
            .into(),
    })
    .await;
}

#[tokio::test]
async fn template_base_lookup_preserves_compatible_headers_and_ambiguity() {
    check_case(Case {
        name: "template base lookup",
        files: vec![
            SourceFile {
                path: "include/base.h",
                source: "template<class T> struct Base { void work() {} };",
            },
            SourceFile {
                path: "child.cpp",
                source: r#"#include "include/base.h"
#include "one.hpp"
#include "two.hpp"
using namespace one;
using namespace two;
template<class T> struct Middle : Base<T> {};
struct Child : Middle<int> { void emit() { this->work(); } };
struct Other { void work() {} };
struct Uncertain : Missing<int> { void emit() { this->work(); } };
"#,
            },
            SourceFile {
                path: "one.hpp",
                source: "namespace one { template<class T> struct Missing { void work() {} }; }",
            },
            SourceFile {
                path: "two.hpp",
                source: "namespace two { template<class T> struct Missing { void work() {} }; }",
            },
            SourceFile {
                path: "names.py",
                source: "class Base: pass\nclass Middle: pass\n",
            },
        ],
        queries: vec![
            Query {
                operation: "callees",
                symbol: "Child::emit",
                expected: json!([{"name":"Child::emit", "edges":[{"symbol":{
                    "name":"Base::work", "filePath":Path::new("include").join("base.h")
                }}]}]),
                ..Query::default()
            },
            Query {
                operation: "callees",
                symbol: "Uncertain::emit",
                expected: json!([{"name":"Uncertain::emit", "edges":[]}]),
                ..Query::default()
            },
        ],
    })
    .await;
}

// Compare the declared fields without imposing result order. Consume each
// actual item once, preserving exact definition and call-site counts.
fn matches_expected(actual: &Value, expected: &Value) -> bool {
    match (actual, expected) {
        (Value::Object(actual), Value::Object(expected)) => expected.iter().all(|(key, wanted)| {
            actual
                .get(key)
                .is_some_and(|value| matches_expected(value, wanted))
        }),
        (Value::Array(actual), Value::Array(expected)) => {
            if actual.len() != expected.len() {
                return false;
            }
            let mut used = vec![false; actual.len()];
            expected.iter().all(|wanted| {
                let Some(index) = actual
                    .iter()
                    .enumerate()
                    .position(|(index, value)| !used[index] && matches_expected(value, wanted))
                else {
                    return false;
                };
                used[index] = true;
                true
            })
        }
        _ => actual == expected,
    }
}

#[tokio::test]
async fn export_alias_is_not_local() {
    check_case(Case { name: "export_alias_is_not_local", files: vec![
        SourceFile { path: "a.js", source: "function first() {}\nfunction second() {}\nexport { first as second };\nfunction caller() { second(); }\nlet selected = first;\nexport { selected as live };\nexport default selected;\nselected = second;\n" },
        SourceFile { path: "b.js", source: "import copied, { second, live } from './a';\nfunction imported() { second(); }\nfunction copiedCaller() { copied(); }\nfunction liveCaller() { live(); }\n" },
    ], queries: vec![
        Query { operation: "callees", symbol: "caller", expected: json!([{"name": "caller", "edges": [{"symbol": {"name": "second"}}]}]), ..Query::default() },
        Query { operation: "callees", symbol: "imported", expected: json!([{"name": "imported", "edges": [{"symbol": {"name": "first"}}]}]), ..Query::default() },
        Query { operation: "callees", symbol: "copiedCaller", expected: json!([{"name": "copiedCaller", "edges": [{"symbol": {"name": "first"}}]}]), ..Query::default() },
        Query { operation: "callees", symbol: "liveCaller", expected: json!([{"name": "liveCaller", "edges": [{"symbol": {"name": "second"}}]}]), ..Query::default() },
    ] }).await;
}

#[tokio::test]
async fn property_reassignment() {
    for path in ["a.js", "a.ts"] {
        check_case(Case { name: "property_reassignment", files: vec![
        SourceFile { path, source: "function original() {}\nfunction replacement() {}\nconst api = { run: original };\napi.run = replacement;\nfunction invoke() { api.run(); }\n" },
    ], queries: vec![
        Query { operation: "callees", symbol: "invoke", expected: json!([{"name": "invoke", "edges": [{"symbol": {"name": "replacement"}}]}]), ..Query::default() },
    ] }).await;
    }
}

#[tokio::test]
async fn initializer_position() {
    check_case(Case { name: "initializer_position", files: vec![
        SourceFile { path: "a.js", source: "function first() {}\nfunction second() {}\nlet cb = first;\nconst result = cb();\ncb = second;\n" },
    ], queries: vec![
        Query { operation: "callees", symbol: "result", expected: json!([{"name": "result", "edges": [{"symbol": {"name": "first"}}]}]), ..Query::default() },
    ] }).await;
}

#[tokio::test]
async fn typed_file_initializers_do_not_use_later_receiver_assignments() {
    check_case(Case { name: "typed_initializer_position", files: vec![
        SourceFile { path: "a.ts", source: "class First { run() {} }\nclass Second { run() {} }\nlet receiver = new First();\nconst result = receiver.run();\nreceiver = new Second();\nfunction deferred() { receiver.run(); }\n" },
    ], queries: vec![
        Query { operation: "callees", symbol: "result", expected: json!([{"name": "result", "edges": [{"symbol": {"name": "First::run"}}]}]), ..Query::default() },
        Query { operation: "callees", symbol: "deferred", expected: json!([{"name": "deferred", "edges": [{"symbol": {"name": "Second::run"}}]}]), ..Query::default() },
    ] }).await;
}

#[tokio::test]
async fn lexical_bindings_end_with_their_block_but_var_stays_in_the_function() {
    for path in ["scope.js", "scope.ts"] {
        check_case(Case { name: "lexical_binding_scope", files: vec![
            SourceFile { path, source: "function target() {}\nfunction other() {}\nfunction caller() { { const target = 0; } target(); }\nfunction restored() { let target = other; { let target = 0; } target(); }\nfunction hoisted() { target(); { var target = 0; } target(); }\nfunction loop() { for (let target = 0; target < 1; target++) {} target(); }\n" },
        ], queries: vec![
            Query { operation: "callees", symbol: "caller", expected: json!([{"name":"caller","edges":[{"symbol":{"name":"target"}}]}]), ..Query::default() },
            Query { operation: "callees", symbol: "restored", expected: json!([{"name":"restored","edges":[{"symbol":{"name":"other"}}]}]), ..Query::default() },
            Query { operation: "callees", symbol: "hoisted", expected: json!([{"name":"hoisted","edges":[]}]), ..Query::default() },
            Query { operation: "callees", symbol: "loop", expected: json!([{"name":"loop","edges":[{"symbol":{"name":"target"}}]}]), ..Query::default() },
        ] }).await;
    }
}

#[tokio::test]
async fn receiver_rebinding_replaces_or_invalidates_old_properties() {
    for path in ["rebind.js", "rebind.ts"] {
        check_case(Case { name: "receiver_rebinding", files: vec![
            SourceFile { path, source: "function original() {}\nfunction replacement() {}\nlet api = { run: original };\napi = { run: replacement };\nfunction invoke() { api.run(); }\nfunction removed() { let obj = { run: original }; obj = {}; obj.run(); }\nfunction local() { let obj = { run: original }; obj.run(); obj = { run: replacement }; obj.run(); }\nfunction overwritten() { let obj = { run: original }; obj = {}; obj.run = replacement; obj.run(); }\nfunction replacedMethod() { let obj = { run() { original(); } }; obj = { run() { replacement(); } }; obj.run(); }\n" },
        ], queries: vec![
            Query { operation: "callees", symbol: "invoke", expected: json!([{"name":"invoke","edges":[{"symbol":{"name":"replacement"}}]}]), ..Query::default() },
            Query { operation: "callees", symbol: "replacedMethod", expected: json!([{"name":"replacedMethod","edges":[]}]), ..Query::default() },
            Query { operation: "callees", symbol: "removed", expected: json!([{"name":"removed","edges":[]}]), ..Query::default() },
            Query { operation: "callees", symbol: "local", expected: json!([{"name":"local","edges":[{"symbol":{"name":"original"}},{"symbol":{"name":"replacement"}}]}]), ..Query::default() },
            Query { operation: "callees", symbol: "overwritten", expected: json!([{"name":"overwritten","edges":[{"symbol":{"name":"replacement"}}]}]), ..Query::default() },
        ] }).await;
    }
}

#[tokio::test]
async fn assignments_inherit_the_declared_binding_scope() {
    let source = "function target() {}\n\
                  function first() {}\n\
                  function second() {}\n\
                  const api = { run: first };\n\
                  function block() { { let target = 0; target = 1; } target(); }\n\
                  function restored() { let cb = first; { let cb = second; cb = 0; } cb(); }\n\
                  function outer() { let cb = first; { cb = second; } cb(); }\n\
                  function hoisted() { { cb = second; } var cb; cb(); }\n\
                  function properties() { { let api = { run: second }; api.run = second; } api.run(); }\n\
                  function replaced() { { let api = { run: second }; api = { run: second }; } api.run(); }\n\
                  function outerProperty() { let obj = { run: first }; { obj.run = second; } obj.run(); }\n\
                  function loop() { for (let target = 0; target < 1; target = target + 1) {} target(); }\n\
                  function parameter(cb) { { cb = second; } cb(); }\n\
                  function destructured() { { let { target } = { target: 0 }; target = 1; } target(); }\n\
                  function caught() { try { throw 0; } catch (target) { target = 1; } target(); }\n\
                  function each() { for (let target of [0]) { target = 1; } target(); }\n";
    for path in ["scope.js", "scope.ts"] {
        let queries = [
            ("block", "target", 1),
            ("restored", "first", 2),
            ("outer", "second", 3),
            ("hoisted", "second", 3),
            ("properties", "first", 2),
            ("replaced", "first", 2),
            ("outerProperty", "second", 3),
            ("loop", "target", 1),
            ("parameter", "second", 3),
            ("destructured", "target", 1),
            ("caught", "target", 1),
            ("each", "target", 1),
        ]
        .into_iter()
        .map(|(name, target, target_line)| {
            let start = source.find(&format!("function {name}(" )).expect("caller");
            let line = source[..start].bytes().filter(|byte| *byte == b'\n').count() + 1;
            Query {
                operation: "callees",
                symbol: name,
                expected: json!([{"name":name,"filePath":path,"startLine":line,"endLine":line,"edges":[
                    {"filePath":path,"line":line,"symbol":{"name":target,"filePath":path,"startLine":target_line,"endLine":target_line}}
                ]}]),
                ..Query::default()
            }
        }).collect();
        check_case(Case {
            name: "assignment_binding_scope",
            files: vec![SourceFile { path, source }],
            queries,
        })
        .await;
    }
}

#[tokio::test]
async fn nested_function_shadows_file_alias() {
    check_case(Case { name: "nested_function_shadows_file_alias", files: vec![
        SourceFile { path: "a.js", source: "function target() {}\nconst work = target;\nfunction outer() { function work() {} work(); }\n" },
    ], queries: vec![
        Query { operation: "callees", symbol: "outer", expected: json!([{"name": "outer", "edges": [{"symbol": {"name": "outer::work"}}]}]), ..Query::default() },
    ] }).await;
}

#[tokio::test]
async fn alias_of_shadowed_parameter() {
    check_case(Case { name: "alias_of_shadowed_parameter", files: vec![
        SourceFile { path: "a.ts", source: "function target() {}\nfunction caller(target: () => void) { const alias = target; alias(); }\nfunction later() { const api = { target }; const target = 0; api.target(); }\n" },
    ], queries: vec![
        Query { operation: "callees", symbol: "caller", expected: json!([{"name": "caller", "edges": []}]), ..Query::default() },
        Query { operation: "callees", symbol: "later", expected: json!([{"name": "later", "edges": []}]), ..Query::default() },
    ] }).await;
}

#[tokio::test]
async fn captured_parameters_shadow_imports() {
    check_case(Case { name: "captured_parameters_shadow_imports", files: vec![
        SourceFile { path: "lib.js", source: "export default function action() {}\nexport function run() {}\n" },
        SourceFile { path: "a.js", source: "import action from './lib';\nimport * as facade from './lib';\nfunction outer(action) { function inner() { action(); } }\nfunction other(facade) { function inner() { facade.run(); } }\n" },
    ], queries: vec![
        Query { operation: "callees", symbol: "outer::inner", expected: json!([{"name": "outer::inner", "edges": []}]), ..Query::default() },
        Query { operation: "callees", symbol: "other::inner", expected: json!([{"name": "other::inner", "edges": []}]), ..Query::default() },
    ] }).await;
}

#[tokio::test]
async fn enclosing_function_shadows_import() {
    check_case(Case { name: "enclosing_function_shadows_import", files: vec![
        SourceFile { path: "lib.js", source: "export function work() {}\n" },
        SourceFile { path: "a.js", source: "import { work } from './lib';\nfunction outer() { function work() {} function inner() { work(); } }\n" },
    ], queries: vec![
        Query { operation: "callees", symbol: "outer::inner", expected: json!([{"name": "outer::inner", "edges": [{"symbol": {"name": "outer::work"}}]}]), ..Query::default() },
    ] }).await;
}

#[tokio::test]
async fn copied_alias_keeps_value() {
    check_case(Case { name: "copied_alias_keeps_value", files: vec![
        SourceFile { path: "a.js", source: "function first() {}\nfunction second() {}\nfunction invoke() { let fn = first; const api = { run: fn }; fn = second; api.run(); }\nlet value = first;\nconst copy = value;\nconst again = copy;\nvalue = second;\nfunction copied() { again(); }\n" },
    ], queries: vec![
        Query { operation: "callees", symbol: "invoke", expected: json!([{"name": "invoke", "edges": [{"symbol": {"name": "first"}}]}]), ..Query::default() },
        Query { operation: "callees", symbol: "copied", expected: json!([{"name": "copied", "edges": [{"symbol": {"name": "first"}}]}]), ..Query::default() },
    ] }).await;
}

#[tokio::test]
async fn class_and_object_method_parameters_stay_in_their_scope() {
    for source in [
        "function target() {}\nconst C = class { method(target) {} };\nfunction caller() { target(); }\n",
        "function target() {}\nconst obj = { method(target) {} };\nfunction caller() { target(); }\n",
    ] {
        check_case(Case {
            name: "method_parameters_stay_in_their_scope",
            files: vec![SourceFile {
                path: "a.js",
                source,
            }],
            queries: vec![Query {
                operation: "callees",
                symbol: "caller",
                expected: json!([{"name": "caller", "edges": [{"symbol": {"name": "target"}}]}]),
                ..Query::default()
            }],
        })
        .await;
    }
}

#[tokio::test]
async fn go_named_non_struct_receivers() {
    for source in [
        "package count\ntype Count func()\nfunc (c Count) Work() {}\nfunc local(c Count) { c.Work() }\n",
        "package count\ntype Count int\nfunc (c Count) Work() {}\nfunc local(c Count) { c.Work() }\n",
        "package count\ntype Count []int\nfunc (c Count) Work() {}\nfunc local(c Count) { c.Work() }\n",
        "package count\ntype Count map[string]int\nfunc (c Count) Work() {}\nfunc local(c Count) { c.Work() }\n",
    ] {
        check_case(Case { name: "go_named_non_struct_receivers", files: vec![
        SourceFile { path: "go.mod", source: "module example.com/project\n\ngo 1.23\n" },
        SourceFile { path: "count/count.go", source },
        SourceFile { path: "app/app.go", source: "package app\nimport \"example.com/project/count\"\nfunc invoke(c count.Count) { c.Work() }\n" },
    ], queries: vec![
        Query { operation: "callees", symbol: "local", expected: json!([{"name": "local", "edges": [{"symbol": {"name": "Count::Work"}}]}]), ..Query::default() },
        Query { operation: "callees", symbol: "invoke", expected: json!([{"name": "invoke", "edges": [{"symbol": {"name": "Count::Work"}}]}]), ..Query::default() },
    ] }).await;
    }
}

#[tokio::test]
async fn require_binding() {
    check_case(Case {
        name: "require_binding",
        files: vec![
            SourceFile {
                path: "api.js",
                source: "export function work() {}\n",
            },
            SourceFile {
                path: "a.js",
                source: "const api = require('./api');\nfunction invoke() { api.work(); }\n",
            },
        ],
        queries: vec![Query {
            operation: "callees",
            symbol: "invoke",
            expected: json!([{"name": "invoke", "edges": [{"symbol": {"name": "work"}}]}]),
            ..Query::default()
        }],
    })
    .await;
}

#[tokio::test]
async fn require_destructuring_and_reexports_keep_separate_bindings() {
    for path in ["use.js", "use.ts"] {
        check_case(Case { name: "import_binding_kinds", files: vec![
            SourceFile { path: "api.js", source: "export function work() {}\n" },
            SourceFile { path: "bridge.js", source: "export { work /* name */ as\nrenamed } from './api';\nfunction missing() { renamed(); }\n" },
            SourceFile { path, source: "const { work: alias } = require /* module */ ('./api');\nconst { work: second } = require('./api');\nimport { renamed } from './bridge';\nfunction destructured() { alias(); second(); }\nfunction forwarded() { renamed(); }\n" },
        ], queries: vec![
            Query { operation: "callees", symbol: "destructured", expected: json!([{"name":"destructured","edges":[{"symbol":{"name":"work"}}, {"symbol":{"name":"work"}}]}]), ..Query::default() },
            Query { operation: "callees", symbol: "forwarded", expected: json!([{"name":"forwarded","edges":[{"symbol":{"name":"work"}}]}]), ..Query::default() },
            Query { operation: "callees", symbol: "missing", expected: json!([{"name":"missing","edges":[]}]), ..Query::default() },
        ] }).await;
    }
}

#[tokio::test]
async fn generators_do_not_publish_their_local_aliases_at_file_scope() {
    for path in ["scope.js", "scope.ts"] {
        check_case(Case { name: "generator_binding_scope", files: vec![
            SourceFile { path, source: "function target() {}\nfunction other() {}\nfunction* generator() { var target = other; yield target; }\nconst expression = function* () { var target = other; yield target; };\nfunction invoke() { target(); }\n" },
        ], queries: vec![Query { operation: "callees", symbol: "invoke", expected: json!([{"name":"invoke","edges":[{"symbol":{"name":"target"}}]}]), ..Query::default() }], }).await;
    }
}

#[tokio::test]
async fn go_grouped_import() {
    check_case(Case { name: "go_grouped_import", files: vec![
        SourceFile { path: "go.mod", source: "module example.com/project\n\ngo 1.23\n" },
        SourceFile { path: "service/service.go", source: "package service\nfunc Work() {}\ntype Client struct{}\nfunc (c Client) Run() {}\n" },
        SourceFile { path: "app/app.go", source: "package app\nimport (\n \"example.com/project/service\"\n)\nfunc invoke(c service.Client) { service.Work(); c.Run() }\n" },
    ], queries: vec![
        Query { operation: "callees", symbol: "invoke", expected: json!([{"name": "invoke", "edges": [{"symbol": {"name": "Work"}}, {"symbol": {"name": "Client::Run"}}]}]), ..Query::default() },
    ] }).await;
}

#[tokio::test]
async fn go_subdirectory_module_and_major_version_imports() {
    check_case(Case { name: "go_subdirectory_module", files: vec![
        SourceFile { path: "nested/go.mod", source: "module example.com/service/v2\n\ngo 1.23\n" },
        SourceFile { path: "nested/service.go", source: "package service\nfunc Work() {}\ntype Client struct{}\nfunc (c Client) Run() {}\n" },
        SourceFile { path: "nested/app/app.go", source: "package app\nimport \"example.com/service/v2\"\nfunc invoke(c service.Client) { service.Work(); c.Run() }\n" },
    ], queries: vec![Query { operation: "callees", symbol: "invoke", expected: json!([{"name":"invoke","edges":[{"symbol":{"name":"Work"}}, {"symbol":{"name":"Client::Run"}}]}]), ..Query::default() }], }).await;
}

#[tokio::test]
async fn object_initializers_keep_the_container_and_member_call_owners() {
    for path in ["config.js", "config.ts"] {
        check_case(Case { name: "object_initializer_owners", files: vec![
            SourceFile { path, source: "function makeX() {}\nfunction helper() {}\nconst cfg = { x: makeX(), run() { helper(); }, arrow: () => helper() };\n" },
        ], queries: vec![
            Query { operation: "callers", symbol: "makeX", expected: json!([{"name":"makeX","edges":[{"symbol":{"name":"cfg"},"line":3}]}]), ..Query::default() },
            Query { operation: "callees", symbol: "cfg", expected: json!([{"name":"cfg","edges":[{"symbol":{"name":"makeX"}}]}]), ..Query::default() },
            Query { operation: "callers", symbol: "helper", expected: json!([{"name":"helper","edges":[{"symbol":{"name":"cfg::run"}},{"symbol":{"name":"cfg::arrow"}}]}]), ..Query::default() },
        ] }).await;
    }
}

#[tokio::test]
async fn non_relative_type_imports_keep_unique_receiver_targets() {
    for source in [
        "import { Foo } from '@/foo'; export function u(x: Foo) { x.run(); }",
        "import { Foo } from '~/foo'; export function u(x: Foo) { x.run(); }",
        "import { Foo } from '@project/lib'; export function u(x: Foo) { x.run(); }",
        "import { Foo as Imported } from '@project/lib'; export function u(x: Imported) { x.run(); }",
        "import * as types from '@project/lib'; export function u(x: types.Foo) { x.run(); }",
    ] {
        check_case(Case { name: "non_relative_type_imports", files: vec![
            SourceFile { path: "tsconfig.json", source: r#"{"compilerOptions":{"baseUrl":".","paths":{"@/*":["src/*"],"~/*":["src/*"]}}}"# },
            SourceFile { path: "src/package.json", source: r#"{"name":"@project/lib"}"# },
            SourceFile { path: "src/foo.ts", source: "export class Foo { run() {} }" },
            SourceFile { path: "src/bar.ts", source: "export class Bar { run() {} }" },
            SourceFile { path: "unrelated.ts", source: "export class Foo { run() {} }" },
            SourceFile { path: "src/use.ts", source },
        ], queries: vec![
            Query { operation: "callees", symbol: "u", expected: json!([{"name":"u","edges":[{"symbol":{"name":"Foo::run","filePath":std::path::Path::new("src").join("foo.ts")}}]}]), ..Query::default() },
        ] }).await;
    }
}

#[tokio::test]
async fn typescript_config_comments_inheritance_and_invalid_boundaries() {
    for (config, base, expected_file) in [
        (
            r#"{ // generated by tsc --init
          "compilerOptions": {"baseUrl": ".", "paths": {"@/*": ["src/*",],},},
        }"#,
            "{}",
            Some("app/src/foo.ts"),
        ),
        (
            r#"{"extends":"../configs/base"}"#,
            r#"{"compilerOptions":{"paths":{"@/*":["../app/src/*"]}}}"#,
            Some("app/src/foo.ts"),
        ),
        (
            r#"{"extends":"../configs/base.json"}"#,
            r#"{/* inherited */ "compilerOptions":{"baseUrl":"../app", "paths":{"@/*":["src/*"]},},}"#,
            Some("app/src/foo.ts"),
        ),
        (
            r#"{"extends":"../configs/base.json","compilerOptions":{"baseUrl":".","paths":{"@/*":["other/*"]}}}"#,
            r#"{"compilerOptions":{"baseUrl":"../app", "paths":{"@/*":["src/*"]}}}"#,
            Some("app/other/foo.ts"),
        ),
        (
            r#"{"extends":"@tsconfig/node20/tsconfig.json","compilerOptions":{"baseUrl":".","paths":{"@/*":["src/*"]}}}"#,
            "{}",
            Some("app/src/foo.ts"),
        ),
        (
            r#"{"extends":["../configs/base.json"]}"#,
            r#"{"compilerOptions":{"baseUrl":"../app","paths":{"@/*":["src/*"]}}}"#,
            Some("app/src/foo.ts"),
        ),
        (
            r#"{"extends":"@tsconfig/node20/tsconfig.json","compilerOptions":{"paths":{"@/*":["src/*"]}}}"#,
            "{}",
            None,
        ),
        (r#"{"compilerOptions": broken}"#, "{}", None),
        (r#"{"extends":"../configs/base.json"}"#, "broken", None),
        (r#"{"extends":"./tsconfig.json"}"#, "{}", None),
        (r#"{"extends":"./missing.json"}"#, "{}", None),
    ] {
        let edges = expected_file.map_or_else(Vec::new, |path| {
            vec![json!({
                "symbol":{"name":"Foo::run", "filePath":path.split('/').collect::<std::path::PathBuf>()}
            })]
        });
        check_case(Case {
            name: "typescript_config",
            files: vec![
                // Invalid child configs must not silently use this parent mapping.
                SourceFile {
                    path: "tsconfig.json",
                    source: r#"{"compilerOptions":{"paths":{"@/*":["app/other/*"]}}}"#,
                },
                SourceFile {
                    path: "app/tsconfig.json",
                    source: config,
                },
                SourceFile {
                    path: "configs/base.json",
                    source: base,
                },
                SourceFile {
                    path: "app/src/foo.ts",
                    source: "export class Foo { run() {} }",
                },
                SourceFile {
                    path: "app/other/foo.ts",
                    source: "export class Foo { run() {} }",
                },
                SourceFile {
                    path: "app/use.ts",
                    source: "import { Foo } from '@/foo'; export function u(x: Foo) { x.run(); }",
                },
            ],
            queries: vec![Query {
                operation: "callees",
                symbol: "u",
                expected: json!([
                    {"name":"u", "edges":edges}
                ]),
                ..Query::default()
            }],
        })
        .await;
    }
}

#[tokio::test]
async fn ambient_types_keep_receiver_targets() {
    check_case(Case { name: "ambient_types", files: vec![
        SourceFile { path: "globals.d.ts", source: "declare class Foo { run(): void; }" },
        SourceFile { path: "bar.ts", source: "export class Bar { run() {} }" },
        SourceFile { path: "use.ts", source: "export function u(x: Foo) { x.run(); }" },
    ], queries: vec![
        Query { operation: "callees", symbol: "u", expected: json!([{"name":"u","edges":[{"symbol":{"name":"Foo::run","filePath":"globals.d.ts"}}]}]), ..Query::default() },
    ] }).await;
}

#[tokio::test]
async fn type_fallback_does_not_cross_known_module_or_ambiguity_boundaries() {
    for source in [
        "import { Foo } from '@project/lib'; export function u(x: Foo) { x.run(); }",
        "import type { Foo } from 'external-pkg'; export function u(x: Foo) { x.run(); }",
        "import { Foo } from './missing'; export function u(x: Foo) { x.run(); }",
        "export function u(x: Foo) { x.run(); }",
    ] {
        let mut files = vec![
            SourceFile {
                path: "one.ts",
                source: "export class Foo { run() {} }",
            },
            SourceFile {
                path: "use.ts",
                source,
            },
        ];
        if source.contains("@project/lib") {
            files.push(SourceFile {
                path: "package.json",
                source: r#"{"name":"@project/lib"}"#,
            });
            files.push(SourceFile {
                path: "two.ts",
                source: "export class Foo { run() {} }",
            });
        }
        check_case(Case {
            name: "type_fallback_boundaries",
            files,
            queries: vec![Query {
                operation: "callees",
                symbol: "u",
                expected: json!([{"name":"u","edges":[]}]),
                ..Query::default()
            }],
        })
        .await;
    }
    check_case(Case {
        name: "declaration_module_is_not_global",
        files: vec![
            SourceFile {
                path: "types.d.ts",
                source: "declare class Foo { run(): void; } export {};",
            },
            SourceFile {
                path: "use.ts",
                source: "export function u(x: Foo) { x.run(); }",
            },
        ],
        queries: vec![Query {
            operation: "callees",
            symbol: "u",
            expected: json!([{"name":"u","edges":[]}]),
            ..Query::default()
        }],
    })
    .await;
}

#[tokio::test]
async fn java_field_receiver_keeps_its_type_after_a_shadowing_parameter() {
    check_case(Case {
        name: "java_field_receiver_keeps_its_type_after_a_shadowing_parameter",
        files: vec![SourceFile { path: "Use.java", source: "class Left { void work() {} }\nclass Right { void work() {} }\nclass Use {\n void run(Right field) { field.work(); this.field.work(); }\n Left field;\n void bare() { work(); }\n void work() {}\n}\n" }],
        queries: vec![
            Query { operation: "callees", symbol: "run", expected: json!([{"name":"Use::run","edges":[{"symbol":{"name":"Left::work","filePath":"Use.java","startLine":1,"endLine":1},"filePath":"Use.java","line":4,"column":39},{"symbol":{"name":"Right::work","filePath":"Use.java","startLine":2,"endLine":2},"filePath":"Use.java","line":4,"column":25}],"filePath":"Use.java","startLine":4,"endLine":4}]), ..Query::default() },
            Query { operation: "callees", symbol: "bare", expected: json!([{"name":"Use::bare","edges":[{"symbol":{"name":"Use::work","filePath":"Use.java","startLine":7,"endLine":7},"filePath":"Use.java","line":6,"column":15}],"filePath":"Use.java","startLine":6,"endLine":6}]), ..Query::default() },
        ],
    }).await;
}

#[tokio::test]
async fn java_generic_receivers_respect_explicit_imports() {
    check_case(Case {
        name: "java_generic_receivers_respect_explicit_imports",
        files: vec![
            SourceFile { path: "base/Pair.java", source: "package base; public class Pair<T> { public void get() {} }\n" },
            SourceFile { path: "app/Decoys.java", source: "package app; class Pair<T> { void get() {} } class Missing { void get() {} }\n" },
            SourceFile { path: "app/Use.java", source: "package app; import base.Pair; import external.Missing; class Use { void run(Pair<String> pair) { pair.get(); } void blocked(Missing value) { value.get(); } void qualified(app.Pair<String> value) { value.get(); } }\n" },
        ],
        queries: vec![
            Query { operation: "callees", symbol: "run", expected: json!([{"edges":[{"symbol":{"name":"Pair::get","filePath":std::path::Path::new("base").join("Pair.java"),"startLine":1,"endLine":1},"filePath":std::path::Path::new("app").join("Use.java"),"line":1,"column":98}],"name":"Use::run","filePath":std::path::Path::new("app").join("Use.java"),"startLine":1,"endLine":1}]), ..Query::default() },
            Query { operation: "callees", symbol: "qualified", expected: json!([{"edges":[{"symbol":{"name":"Pair::get","filePath":std::path::Path::new("app").join("Decoys.java"),"startLine":1,"endLine":1},"filePath":std::path::Path::new("app").join("Use.java"),"line":1,"column":198}],"name":"Use::qualified","filePath":std::path::Path::new("app").join("Use.java"),"startLine":1,"endLine":1}]), ..Query::default() },
            Query { operation: "callees", symbol: "blocked", expected: json!([{"edges":[],"name":"Use::blocked","filePath":std::path::Path::new("app").join("Use.java"),"startLine":1,"endLine":1}]), ..Query::default() },
        ],
    }).await;
}

#[tokio::test]
async fn rust_self_uses_the_imported_type_across_split_impls() {
    check_case(Case {
        name: "rust_self_uses_the_imported_type_across_split_impls",
        files: vec![
            SourceFile { path: "src/state.rs", source: "pub struct Target;\n" },
            SourceFile { path: "src/apply.rs", source: "use crate::state::Target; impl Target { pub fn reset(&self) {} }\n" },
            SourceFile { path: "src/run.rs", source: "use crate::state::Target; impl Target { pub fn run(&self) { self.reset(); } }\n" },
            SourceFile { path: "src/decoy.rs", source: "pub struct Target; impl Target { pub fn orphan(&self) { self.reset(); } }\n" },
            SourceFile { path: "src/params.rs", source: "struct Left; impl Left { fn work(&self) {} } struct Right; impl Right { fn work(&self) {} } fn use_left(left: &mut Left) { left.work(); }\n" },
        ],
        queries: vec![
            Query { operation: "callees", symbol: "run", expected: json!([{"edges":[{"symbol":{"name":"Target::reset","filePath":std::path::Path::new("src").join("apply.rs"),"startLine":1,"endLine":1},"filePath":std::path::Path::new("src").join("run.rs"),"line":1,"column":60}],"name":"Target::run","filePath":std::path::Path::new("src").join("run.rs"),"startLine":1,"endLine":1}]), ..Query::default() },
            Query { operation: "callees", symbol: "orphan", expected: json!([{"edges":[],"name":"Target::orphan","filePath":std::path::Path::new("src").join("decoy.rs"),"startLine":1,"endLine":1}]), ..Query::default() },
            Query { operation: "callees", symbol: "use_left", expected: json!([{"edges":[{"symbol":{"name":"Left::work","filePath":std::path::Path::new("src").join("params.rs"),"startLine":1,"endLine":1},"filePath":std::path::Path::new("src").join("params.rs"),"line":1,"column":123}],"name":"use_left","filePath":std::path::Path::new("src").join("params.rs"),"startLine":1,"endLine":1}]), ..Query::default() },
        ],
    }).await;
}

#[tokio::test]
async fn java_type_bounds_enum_members_and_loop_bindings_keep_their_scope() {
    check_case(Case {
        name: "java_type_bounds_enum_members_and_loop_bindings_keep_their_scope",
        files: vec![SourceFile { path: "Scopes.java", source: "interface Bound { void work(); }\nclass Left { void work() {} Right[] items() { return null; } }\nclass Right { void work() {} Right[] items() { return null; } }\nenum Phase { ONE; void work() {} }\nclass Use<T extends Bound> {\n T typed; Left value;\n void bounded() { typed.work(); Phase.ONE.work(); }\n void loops(Right[] values) { for (Right value : values) { value.work(); Left local = null; local.work(); } value.work(); }\n void iterable() { for (Right value : value.items()) { value.work(); } }\n}\n" }],
        queries: vec![
            Query { operation: "callees", symbol: "bounded", expected: json!([{"edges":[{"symbol":{"name":"Bound::work","filePath":"Scopes.java","startLine":1,"endLine":1},"filePath":"Scopes.java","line":7,"column":18},{"symbol":{"name":"Phase::work","filePath":"Scopes.java","startLine":4,"endLine":4},"filePath":"Scopes.java","line":7,"column":32}],"name":"Use::bounded","filePath":"Scopes.java","startLine":7,"endLine":7}]), ..Query::default() },
            Query { operation: "callees", symbol: "iterable", expected: json!([{"edges":[{"symbol":{"name":"Left::items","filePath":"Scopes.java","startLine":2,"endLine":2},"filePath":"Scopes.java","line":9,"column":38},{"symbol":{"name":"Right::work","filePath":"Scopes.java","startLine":3,"endLine":3},"filePath":"Scopes.java","line":9,"column":55}],"name":"Use::iterable","filePath":"Scopes.java","startLine":9,"endLine":9}]), ..Query::default() },
            Query { operation: "callees", symbol: "loops", expected: json!([{"edges":[{"symbol":{"name":"Right::work","filePath":"Scopes.java","startLine":3,"endLine":3},"filePath":"Scopes.java","line":8,"column":59},{"symbol":{"name":"Left::work","filePath":"Scopes.java","startLine":2,"endLine":2},"filePath":"Scopes.java","line":8,"column":92},{"symbol":{"name":"Left::work","filePath":"Scopes.java","startLine":2,"endLine":2},"filePath":"Scopes.java","line":8,"column":108}],"name":"Use::loops","filePath":"Scopes.java","startLine":8,"endLine":8}]), ..Query::default() },
        ],
    }).await;
}

#[tokio::test]
async fn array_receivers_do_not_borrow_the_element_types_methods() {
    check_case(Case {
        name: "array_receivers_do_not_borrow_the_element_types_methods",
        files: vec![
            SourceFile { path: "arrays.rs", source: "struct Item; impl Item { fn len(&self) {} } fn slice(items: &[Item]) { items.len(); }\n" },
            SourceFile { path: "Arrays.java", source: "class Item { public Item clone() { return this; } } class Use { void array(Item[] items) { items.clone(); } }\n" },
        ],
        queries: vec![
            Query { operation: "callees", symbol: "slice", expected: json!([{"edges":[],"name":"slice","filePath":"arrays.rs","startLine":1,"endLine":1}]), ..Query::default() },
            Query { operation: "callees", symbol: "array", expected: json!([{"edges":[],"name":"Use::array","filePath":"Arrays.java","startLine":1,"endLine":1}]), ..Query::default() },
        ],
    }).await;
}

#[tokio::test]
async fn java_creation_selects_constructors_without_calling_same_named_methods() {
    check_case(Case {
        name: "java_creation_selects_constructors_without_calling_same_named_methods",
        files: vec![SourceFile { path: "Create.java", source: "class Target {\n Target() {}\n Target(int n) {}\n void Target(String s) {}\n}\nclass Implicit { void Implicit() {} }\nclass Ambiguous { Ambiguous(int n) {} Ambiguous(String s) {} }\nclass Use {\n void zero() { new Target(); }\n void one() { new Target(1); }\n void implicit() { new Implicit(); }\n void ambiguous() { new Ambiguous(1); }\n}\n" }],
        queries: vec![
            Query { operation: "callees", symbol: "zero", expected: json!([
                {"name":"Use::zero", "filePath":"Create.java", "startLine":9, "endLine":9, "edges":[
                    {"filePath":"Create.java", "line":9, "column":19, "symbol":{"name":"Target::Target", "filePath":"Create.java", "startLine":2, "endLine":2}}
                ]}
            ]), ..Query::default() },
            Query { operation: "callees", symbol: "one", expected: json!([
                {"name":"Use::one", "filePath":"Create.java", "startLine":10, "endLine":10, "edges":[
                    {"filePath":"Create.java", "line":10, "column":18, "symbol":{"name":"Target::Target", "filePath":"Create.java", "startLine":3, "endLine":3}}
                ]}
            ]), ..Query::default() },
            Query { operation: "callees", symbol: "implicit", expected: json!([
                {"name":"Use::implicit", "filePath":"Create.java", "startLine":11, "endLine":11, "edges":[
                    {"filePath":"Create.java", "line":11, "column":23, "symbol":{"name":"Implicit", "filePath":"Create.java", "startLine":6, "endLine":6}}
                ]}
            ]), ..Query::default() },
            Query { operation: "callees", symbol: "ambiguous", expected: json!([
                {"name":"Use::ambiguous", "filePath":"Create.java", "startLine":12, "endLine":12, "edges":[]}
            ]), ..Query::default() },
        ],
    }).await;
}

#[tokio::test]
async fn java_this_and_super_calls_select_the_current_and_direct_base_constructors() {
    check_case(Case {
        name: "java_this_and_super_calls_select_the_current_and_direct_base_constructors",
        files: vec![
            SourceFile { path: "base/Base.java", source: "package base;\npublic class Base {\n public Base() {}\n public Base(int n) {}\n}\n" },
            SourceFile { path: "decoy/Base.java", source: "package decoy;\npublic class Base { public Base(int n) {} }\n" },
            SourceFile { path: "app/Derived.java", source: "package app;\nimport base.Base;\nclass Derived extends Base {\n Derived() { this(1); }\n Derived(int n) { super(n); }\n}\n" },
        ],
        queries: vec![
            Query { operation: "callees", symbol: "Derived::Derived", expected: json!([
                {"name":"Derived::Derived", "filePath":std::path::Path::new("app").join("Derived.java"), "startLine":4, "endLine":4, "edges":[
                    {"filePath":std::path::Path::new("app").join("Derived.java"), "line":4, "column":13, "symbol":{"name":"Derived::Derived", "filePath":std::path::Path::new("app").join("Derived.java"), "startLine":5, "endLine":5}}
                ]},
                {"name":"Derived::Derived", "filePath":std::path::Path::new("app").join("Derived.java"), "startLine":5, "endLine":5, "edges":[
                    {"filePath":std::path::Path::new("app").join("Derived.java"), "line":5, "column":18, "symbol":{"name":"Base::Base", "filePath":std::path::Path::new("base").join("Base.java"), "startLine":4, "endLine":4}}
                ]}
            ]), ..Query::default() },
            Query { operation: "callers", symbol: "Base::Base", file: Some("base/Base.java"), expected: json!([
                {"name":"Base::Base", "filePath":std::path::Path::new("base").join("Base.java"), "startLine":3, "endLine":3, "edges":[]},
                {"name":"Base::Base", "filePath":std::path::Path::new("base").join("Base.java"), "startLine":4, "endLine":4, "edges":[
                    {"filePath":std::path::Path::new("app").join("Derived.java"), "line":5, "column":18, "symbol":{"name":"Derived::Derived", "filePath":std::path::Path::new("app").join("Derived.java"), "startLine":5, "endLine":5}}
                ]}
            ]) },
        ],
    }).await;
}

#[tokio::test]
async fn java_wildcard_imports_respect_package_and_explicit_import_precedence() {
    for (source, same_package, target) in [
        (
            "package com.c; import com.a.*; class Use { void u(Foo x) { x.run(); } }",
            false,
            Some("com/a/Foo.java"),
        ),
        (
            "package com.c; import com.a.*; import com.b.*; class Use { void u(Foo x) { x.run(); } }",
            false,
            None,
        ),
        (
            "package com.c; import com.a.*; import com.b.Foo; class Use { void u(Foo x) { x.run(); } }",
            false,
            Some("com/b/Foo.java"),
        ),
        (
            "package com.c; import com.a.*; class Use { void u(Foo x) { x.run(); } }",
            true,
            Some("com/c/Foo.java"),
        ),
        (
            "package com.c; import com.a.*; import missing.Foo; class Use { void u(Foo x) { x.run(); } }",
            false,
            None,
        ),
        (
            "package com.c; import missing.*; class Use { void u(Foo x) { x.run(); } }",
            false,
            None,
        ),
    ] {
        let mut files = vec![
            SourceFile {
                path: "com/a/Foo.java",
                source: "package com.a; public class Foo { public void run() {} }",
            },
            SourceFile {
                path: "com/b/Foo.java",
                source: "package com.b; public class Foo { public void run() {} }",
            },
            SourceFile {
                path: "com/c/Use.java",
                source,
            },
        ];
        if same_package {
            files.push(SourceFile {
                path: "com/c/Foo.java",
                source: "package com.c; public class Foo { public void run() {} }",
            });
        }
        let edges = target.map(|path| json!({
            "filePath":std::path::Path::new("com").join("c").join("Use.java"), "line":1,
            "column":source.find("x.run()").expect("call site"),
            "symbol":{"name":"Foo::run", "filePath":path.split('/').collect::<std::path::PathBuf>(), "startLine":1,"endLine":1}
        })).into_iter().collect::<Vec<_>>();
        check_case(Case {
            name: "java_wildcard_imports_respect_package_and_explicit_import_precedence", files,
            queries: vec![Query { operation:"callees", symbol:"u", expected:json!([
                {"name":"Use::u","filePath":std::path::Path::new("com").join("c").join("Use.java"),"startLine":1,"endLine":1,"edges":edges}
            ]), ..Query::default() }],
        }).await;
    }
}

#[tokio::test]
async fn cpp_type_aliases_and_explicit_ranges_preserve_lexical_scope() {
    check_case(Case {
        name:"cpp_type_aliases_and_explicit_ranges_preserve_lexical_scope",
        files:vec![SourceFile { path:"types.h",source:"#include <vector>\nstruct Item { void run() {} };\nnamespace api { struct Item { void run() {} }; }\nnamespace other { struct Item { void run() {} }; }\nusing Root = ::api::Item;\nvoid aliases(Root& value) { value.run(); }\nnamespace scoped {\nusing api::Item;\nvoid invoke(Item& value, std::vector<::other::Item>& items) {\n  value.run();\n  { ::other::Item value; value.run(); }\n  value.run();\n  for (::other::Item& value : items) { value.run(); }\n  value.run();\n}\n}\n" }],
        queries:vec![
            Query { operation:"callees",symbol:"aliases",expected:json!([{"name":"aliases","edges":[{"symbol":{"name":"api::Item::run"},"line":6}]}]),..Query::default() },
            Query { operation:"callees",symbol:"scoped::invoke",expected:json!([{"name":"scoped::invoke","edges":[
                {"symbol":{"name":"api::Item::run"},"line":10},
                {"symbol":{"name":"other::Item::run"},"line":11},
                {"symbol":{"name":"api::Item::run"},"line":12},
                {"symbol":{"name":"other::Item::run"},"line":13},
                {"symbol":{"name":"api::Item::run"},"line":14}
            ]}]),..Query::default() },
        ],
    }).await;
}

#[tokio::test]
async fn cpp_smart_pointers_keep_element_and_return_type_origins() {
    check_case(Case {
        name:"cpp_smart_pointers_keep_element_and_return_type_origins",
        files:vec![SourceFile { path:"smart.h",source:"#include <memory>\nstruct Item { void go() {} };\nstruct T { void go() {} };\nnamespace real {\nstruct Item { void go() {} };\nstruct Source { Item* begin() { return nullptr; } };\ntemplate<class T> struct Box { void run() {} };\n}\nnamespace decoy { struct Cache { void reset() {} }; struct Box { void run() {} }; }\nvoid pointers(real::Source source, real::Item* raw) {\n  std::unique_ptr<real::Item> p(raw);\n  p->go();\n  p.reset();\n  auto next = source.begin();\n  next->go();\n  auto boxed = real::Box<int>();\n  boxed.run();\n}\ntemplate<typename T> void unknown(std::unique_ptr<T>& p) { p->go(); }\n" }],
        queries:vec![
            Query { operation:"callees",symbol:"pointers",expected:json!([{"name":"pointers","edges":[
                {"symbol":{"name":"real::Item::go"},"line":12},
                {"symbol":{"name":"real::Source::begin"},"line":14},
                {"symbol":{"name":"real::Item::go"},"line":15},
                {"symbol":{"name":"real::Box::run"},"line":17}
            ]}]),..Query::default() },
            Query { operation:"callees",symbol:"unknown",expected:json!([{"name":"unknown","edges":[]}]),..Query::default() },
        ],
    }).await;
}

#[tokio::test]
async fn cpp_constructions_choose_explicit_constructors_without_guessing_aggregates() {
    check_case(Case {
        name:"cpp_constructions_choose_explicit_constructors_without_guessing_aggregates",
        files:vec![
            SourceFile { path:"construct.cpp",source:"struct X {\n    X() {}\n    X(int) {}\n};\nstruct Y { Y(int) {} Y(double) {} };\nstruct Plain { int value; };\nvoid invoke() {\n    new X();\n    auto x = X{1};\n    auto y = X{/* empty */};\n}\nvoid ambiguous() { new Y(1); }\nvoid aggregate() { auto value = Plain{1}; }\n" },
            SourceFile { path:"X.java",source:"class X { X(String value) {} }\n" },
        ],
        queries:vec![
            Query { operation:"callees",symbol:"invoke",expected:json!([
                {"name":"invoke","edges":[
                    {"symbol":{"name":"X::X","startLine":2},"line":8},
                    {"symbol":{"name":"X::X","startLine":3},"line":9},
                    {"symbol":{"name":"X::X","startLine":2},"line":10}
                ]}
            ]),..Query::default() },
            Query { operation:"callers",symbol:"X::X",file:Some("construct.cpp"),expected:json!([
                {"name":"X::X","startLine":2,"edges":[{"symbol":{"name":"invoke"},"line":8},{"symbol":{"name":"invoke"},"line":10}]},
                {"name":"X::X","startLine":3,"edges":[{"symbol":{"name":"invoke"},"line":9}]}
            ]) },
            Query { operation:"callees",symbol:"ambiguous",expected:json!([{"name":"ambiguous","edges":[]}]),..Query::default() },
            Query { operation:"callees",symbol:"aggregate",expected:json!([{"name":"aggregate","edges":[]}]),..Query::default() },
        ],
    }).await;
}

#[tokio::test]
async fn cpp_qualified_receivers_use_indexed_types_and_absolute_namespace_paths() {
    for (header, indexed) in [("types.hpp", true), ("descriptor.pb.h", false)] {
        let edges = |target: &str| {
            if indexed {
                json!([{"symbol":{"name":target}}])
            } else {
                json!([])
            }
        };
        check_case(Case {
            name:"cpp_qualified_receivers_use_indexed_types_and_absolute_namespace_paths",
            files:vec![
                SourceFile { path:header,source:"namespace google { namespace protobuf { class FileDescriptorProto { public: void Clear() {} }; } }\nnamespace app { namespace google { namespace protobuf { class FileDescriptorProto { public: void Clear() {} }; } } }\n" },
                SourceFile { path:"use.cpp",source:"namespace google { namespace protobuf { void Reset(google::protobuf::FileDescriptorProto& x) { x.Clear(); } } }\nnamespace app {\nvoid Absolute(::google::protobuf::FileDescriptorProto& x) { x.Clear(); }\nvoid Relative(google::protobuf::FileDescriptorProto& x) { x.Clear(); }\n}\n" },
            ],
            queries:vec![
                Query { operation:"callees",symbol:"google::protobuf::Reset",expected:json!([{"name":"google::protobuf::Reset","edges":edges("google::protobuf::FileDescriptorProto::Clear")}]),..Query::default() },
                Query { operation:"callees",symbol:"app::Absolute",expected:json!([{"name":"app::Absolute","edges":edges("google::protobuf::FileDescriptorProto::Clear")}]),..Query::default() },
                Query { operation:"callees",symbol:"app::Relative",expected:json!([{"name":"app::Relative","edges":edges("app::google::protobuf::FileDescriptorProto::Clear")}]),..Query::default() },
            ],
        }).await;
    }
}

#[tokio::test]
async fn cpp_prototypes_and_arity_resolution_respect_lexical_hiding() {
    check_case(Case {
        name:"cpp_prototypes_and_arity_resolution_respect_lexical_hiding",
        files:vec![SourceFile { path:"arity.cpp",source:"class Widget { public: void paint(); };\nWidget make();\nvoid send(int) {}\nvoid send(int, int) {}\nvoid invoke() { auto w = make(); w.paint(); send(/* comment */ 1, 2); }\nnamespace inner { void send(int) {} void invoke() { send(1, 2); } }\n" }],
        queries:vec![
            Query { operation:"callees",symbol:"::invoke",expected:json!([
                {"name":"invoke","edges":[{"symbol":{"name":"make"}},{"symbol":{"name":"Widget::paint"}},{"symbol":{"name":"send","startLine":4}}]}
            ]),..Query::default() },
            Query { operation:"callees",symbol:"inner::invoke",expected:json!([{"name":"inner::invoke","edges":[]}]),..Query::default() },
        ],
    }).await;
}

#[tokio::test]
async fn cpp_namespace_initializers_own_calls_without_expanding_local_variables() {
    check_case(Case {
        name:"cpp_namespace_initializers_own_calls_without_expanding_local_variables",
        files:vec![SourceFile { path:"initializers.cpp",source:"int target() { return 0; }\nint first = target();\nvoid invoke() { int local = target(); }\nnamespace ns { int second = target(); }\nint plain = 1;\nint pass(int (*fn)()) { return 0; }\nauto callback = pass([] { return target(); });\n" }],
        queries:vec![
            Query { operation:"callers",symbol:"target",expected:json!([
                {"name":"target","edges":[{"symbol":{"name":"first"},"line":2},{"symbol":{"name":"invoke"},"line":3},{"symbol":{"name":"ns::second"},"line":4}]}
            ]),..Query::default() },
            Query { operation:"callees",symbol:"first",expected:json!([{"name":"first","edges":[{"symbol":{"name":"target"}}]}]),..Query::default() },
            Query { operation:"callees",symbol:"ns::second",expected:json!([{"name":"ns::second","edges":[{"symbol":{"name":"target"}}]}]),..Query::default() },
            Query { operation:"callees",symbol:"local",expected:json!([]),..Query::default() },
            Query { operation:"callees",symbol:"plain",expected:json!([]),..Query::default() },
            Query { operation:"callees",symbol:"callback",expected:json!([]),..Query::default() },
        ],
    }).await;
}

#[tokio::test]
async fn rust_relationship_queries_match_declared_file_modules() {
    for (root, module, child, other, orphan, leaf) in [
        (
            "lib.rs",
            "foo/mod.rs",
            "foo/child.rs",
            "bar.rs",
            "orphan.rs",
            "inline/leaf.rs",
        ),
        (
            "crates/app/src/lib.rs",
            "crates/app/src/foo.rs",
            "crates/app/src/foo/child.rs",
            "crates/app/src/bar.rs",
            "crates/app/src/orphan.rs",
            "crates/app/src/inline/leaf.rs",
        ),
    ] {
        let path = |source: &str| source.split('/').collect::<std::path::PathBuf>();
        let empty = |name: &str, file: &str| {
            json!([
                {"name":name,"filePath":path(file),"edges":[]}
            ])
        };
        let mut queries: Vec<_> = ["foo::callee", "::foo::callee", "crate::foo::callee"]
            .into_iter()
            .map(|symbol| Query {
                operation: "callers",
                symbol,
                expected: json!([{"name":"callee","filePath":path(module),"startLine":1,"edges":[
                    {"symbol":{"name":"invoke","filePath":path(module)},"line":2}
                ]}]),
                ..Query::default()
            })
            .collect();
        queries.extend(
            [
                (
                    "foo::invoke",
                    json!([
                        {"name":"invoke","filePath":path(module),"edges":[
                            {"symbol":{"name":"callee","filePath":path(module)},"line":2}
                        ]}
                    ]),
                ),
                (
                    "callee",
                    json!([
                        {"name":"callee","filePath":path(module),"edges":[]},
                        {"name":"callee","filePath":path(other),"edges":[]},
                        {"name":"callee","filePath":path(orphan),"edges":[]}
                    ]),
                ),
                ("bar::callee", empty("callee", other)),
                ("foo::nested::inside", empty("nested::inside", module)),
                ("foo::Worker::run", empty("Worker::run", module)),
                ("Worker::run", empty("Worker::run", module)),
                ("foo::child::deep", empty("deep", child)),
                ("inline::leaf::deep", empty("deep", leaf)),
                ("orphan::callee", json!([])),
                ("wrong::foo::callee", json!([])),
            ]
            .into_iter()
            .map(|(symbol, expected)| Query {
                operation: "callees",
                symbol,
                expected,
                ..Query::default()
            }),
        );
        check_case(Case {
            name:"rust_relationship_queries_match_declared_file_modules",
            files:vec![
                SourceFile { path:root, source:"mod foo; mod bar;\nmod inline { mod leaf; }\nmod orphan {}\n" },
                SourceFile { path:module, source:"pub fn callee() {}\npub fn invoke() { callee(); }\npub mod nested { pub fn inside() {} }\npub struct Worker;\nimpl Worker { pub fn run(&self) {} }\nmod child;\n" },
                SourceFile { path:child, source:"pub fn deep() {}\n" },
                SourceFile { path:other, source:"pub fn callee() {}\n" },
                SourceFile { path:orphan, source:"pub fn callee() {}\n" },
                SourceFile { path:leaf, source:"pub fn deep() {}\n" },
            ],
            queries,
        }).await;
    }
}

#[tokio::test]
async fn rust_split_impls_resolve_relative_modules_within_each_cargo_crate() {
    check_case(Case {
        name:"rust_split_impls_resolve_relative_modules_within_each_cargo_crate",
        files:vec![
            SourceFile { path:"Cargo.toml", source:"[workspace]\nmembers = [\"crates/app\", \"crates/other\"]\n" },
            SourceFile { path:"crates/app/Cargo.toml", source:"[package]\nname = \"app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n" },
            SourceFile { path:"crates/app/src/lib.rs", source:"mod store;\n" },
            SourceFile { path:"crates/app/src/store/mod.rs", source:"pub struct Store;\nimpl Store { pub fn read(&self) {} }\npub struct Marker;\nmod extra; mod by_crate; mod by_alias; mod nested; mod self_call; mod by_glob; mod grouped_glob;\n" },
            SourceFile { path:"crates/app/src/store/extra.rs", source:"use super::{Store, Marker};\nimpl Store { pub fn super_go(&self) { self.read(); } }\n" },
            SourceFile { path:"crates/app/src/store/by_crate.rs", source:"use crate::store::Store;\nimpl Store { pub fn crate_go(&self) { self.read(); } }\n" },
            SourceFile { path:"crates/app/src/store/by_alias.rs", source:"use super::{Store as Shared, Marker};\nimpl Shared { pub fn alias_go(&self) { self.read(); } }\n" },
            SourceFile { path:"crates/app/src/store/by_glob.rs", source:"use super::*;\nimpl Store { pub fn glob_go(&self) { self.read(); } }\n" },
            SourceFile { path:"crates/app/src/store/grouped_glob.rs", source:"use super::{*};\nimpl Store { pub fn group_go(&self) { self.read(); } }\n" },
            SourceFile { path:"crates/app/src/store/nested.rs", source:"mod deeper;\n" },
            SourceFile { path:"crates/app/src/store/nested/deeper.rs", source:"use super::super::Store;\nimpl Store { pub fn deep_go(&self) { self.read(); } }\n" },
            SourceFile { path:"crates/app/src/store/self_call.rs", source:"mod actual;\nuse self::actual::Store;\nimpl Store { pub fn self_go(&self) { self.read(); } }\n" },
            SourceFile { path:"crates/app/src/store/self_call/actual.rs", source:"pub struct Store;\nimpl Store { pub fn read(&self) {} }\n" },
            SourceFile { path:"crates/other/Cargo.toml", source:"[package]\nname = \"other\"\nversion = \"0.1.0\"\nedition = \"2021\"\n" },
            SourceFile { path:"crates/other/src/lib.rs", source:"mod store; mod extra;\n" },
            SourceFile { path:"crates/other/src/store.rs", source:"pub struct Store;\nimpl Store { pub fn read(&self) {} }\nmod relative;\n" },
            SourceFile { path:"crates/other/src/extra.rs", source:"use crate::store::Store;\nimpl Store { pub fn other_go(&self) { self.read(); } }\n" },
            SourceFile { path:"crates/other/src/store/relative.rs", source:"use super::Store;\nimpl Store { pub fn relative_go(&self) { self.read(); } }\n" },
        ],
        queries:[
            ("super_go","Store::super_go","crates/app/src/store/extra.rs",2,"crates/app/src/store/mod.rs"),
            ("crate_go","Store::crate_go","crates/app/src/store/by_crate.rs",2,"crates/app/src/store/mod.rs"),
            ("alias_go","Shared::alias_go","crates/app/src/store/by_alias.rs",2,"crates/app/src/store/mod.rs"),
            ("glob_go","Store::glob_go","crates/app/src/store/by_glob.rs",2,"crates/app/src/store/mod.rs"),
            ("group_go","Store::group_go","crates/app/src/store/grouped_glob.rs",2,"crates/app/src/store/mod.rs"),
            ("deep_go","Store::deep_go","crates/app/src/store/nested/deeper.rs",2,"crates/app/src/store/mod.rs"),
            ("self_go","Store::self_go","crates/app/src/store/self_call.rs",3,"crates/app/src/store/self_call/actual.rs"),
            ("other_go","Store::other_go","crates/other/src/extra.rs",2,"crates/other/src/store.rs"),
            ("relative_go","Store::relative_go","crates/other/src/store/relative.rs",2,"crates/other/src/store.rs"),
        ].into_iter().map(|(query,name,path,line,target)| Query {
            operation:"callees",symbol:query,
            expected:json!([{"name":name,"filePath":path.split('/').collect::<std::path::PathBuf>(),"startLine":line,"endLine":line,"edges":[
                {"filePath":path.split('/').collect::<std::path::PathBuf>(),"line":line,"column":if query=="relative_go" {41} else if query=="alias_go" {39} else if query=="super_go" || query=="crate_go" || query=="other_go" || query=="group_go" {38} else {37},"symbol":{"name":"Store::read","filePath":target.split('/').collect::<std::path::PathBuf>(),"startLine":2,"endLine":2}}
            ]}]),..Query::default()
        }).collect(),
    }).await;
}

#[tokio::test]
async fn rust_glob_imports_respect_local_types_and_explicit_imports() {
    for (source, parent_type, target, target_line) in [
        (
            "use super::*;\npub union Store { value: u32 }\nimpl Store { pub fn read(&self) {} pub fn go(&self) { self.read(); } }\n",
            true,
            Some("src/store/extra.rs"),
            3,
        ),
        (
            "use super::*;\npub struct Store;\nimpl Store { pub fn read(&self) {} pub fn go(&self) { self.read(); } }\n",
            true,
            Some("src/store/extra.rs"),
            3,
        ),
        (
            "use super::*;\npub struct Store;\nimpl Store { pub fn go(&self) { self.read(); } }\n",
            true,
            None,
            0,
        ),
        (
            "use super::*;\nuse crate::alternate::Store;\nimpl Store { pub fn go(&self) { self.read(); } }\n",
            true,
            Some("src/alternate.rs"),
            2,
        ),
        (
            "use super::*;\nuse crate::alternate::*;\nimpl Store { pub fn go(&self) { self.read(); } }\n",
            true,
            None,
            0,
        ),
        (
            "use super::*;\nimpl Store { pub fn go(&self) { self.read(); } }\n",
            false,
            None,
            0,
        ),
    ] {
        let call = source.rfind("self.read()").expect("call site");
        let line = source[..call].bytes().filter(|byte| *byte == b'\n').count() + 1;
        let column = call - source[..call].rfind('\n').map_or(0, |at| at + 1);
        let path = std::path::Path::new("src").join("store").join("extra.rs");
        let edges = target.map(|target| json!({
            "filePath":path, "line":line, "column":column,
            "symbol":{"name":"Store::read", "filePath":target.split('/').collect::<std::path::PathBuf>(), "startLine":target_line, "endLine":target_line}
        })).into_iter().collect::<Vec<_>>();
        check_case(Case {
            name:"rust_glob_imports_respect_local_types_and_explicit_imports",
            files:vec![
                SourceFile { path:"Cargo.toml", source:"[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n" },
                SourceFile { path:"src/lib.rs", source:"mod store; mod alternate;\n" },
                SourceFile { path:"src/store/mod.rs", source:if parent_type {"pub struct Store;\nimpl Store { pub fn read(&self) {} }\nmod extra;\n"} else {"mod extra;\n"} },
                SourceFile { path:"src/store/extra.rs", source },
                SourceFile { path:"src/alternate.rs", source:"pub struct Store;\nimpl Store { pub fn read(&self) {} }\n" },
            ],
            queries:vec![Query { operation:"callees",symbol:"go",expected:json!([
                {"name":"Store::go","filePath":path,"startLine":line,"endLine":line,"edges":edges}
            ]),..Query::default() }],
        }).await;
    }
}

// A decorated class reaches the binding scan as its decorator's wrapper, and a
// member one method writes is read by the methods beside it: the step is
// stated as `member_of:(<type>,<member>)` and the resolver walks it.
#[tokio::test]
async fn python_self_member_chain_reaches_the_decorated_class_member() {
    check_case(Case {
        name: "python_self_member_chain_reaches_the_decorated_class_member",
        files: vec![SourceFile {
            path: "shapes.py",
            source: "class Fonts:\n    def render_glyph(self):\n        return 1\n\n@dataclass\nclass ParserState:\n    def __init__(self, fontset: Fonts):\n        self.fontset = fontset\n\n@dataclass\nclass Char:\n    def __init__(self, state: ParserState):\n        self.inner = state.fontset\n\n    def render(self):\n        return self.inner.render_glyph()\n",
        }],
        queries: vec![
            Query {
                operation: "callees",
                symbol: "render",
                expected: json!([{"name": "Char::render", "edges": [
                    {"symbol": {"name": "Fonts::render_glyph"}, "line": 16}
                ]}]),
                ..Query::default()
            },
            Query {
                operation: "callers",
                symbol: "render_glyph",
                expected: json!([{"name": "Fonts::render_glyph", "edges": [
                    {"symbol": {"name": "Char::render"}}
                ]}]),
                ..Query::default()
            },
        ],
    })
    .await;
}

// A bare name of a Python body is the parameter the body declares, not the
// class member another method stated under the same name.
#[tokio::test]
async fn python_bare_parameter_does_not_read_the_class_member() {
    check_case(Case {
        name: "python_bare_parameter_does_not_read_the_class_member",
        files: vec![SourceFile {
            path: "parser.py",
            source: "class Index:\n    def create_variables(self):\n        return 1\n\nclass Parser:\n    def __init__(self):\n        self.index = Index()\n\n    def run(self, index):\n        return index.create_variables()\n",
        }],
        queries: vec![Query {
            operation: "callees",
            symbol: "run",
            expected: json!([{"name": "Parser::run", "edges": []}]),
            ..Query::default()
        }],
    })
    .await;
}

#[tokio::test]
async fn review_type_namespace_item_must_not_steal_function_call() {
    // `pub trait save` shares `save`'s spelling but not its namespace: a bare
    // call names a value, so only the function may answer it.
    check_case(Case {
        name: "review_type_namespace_item_must_not_steal_function_call",
        files: vec![SourceFile {
            path: "lib.rs",
            source: "pub mod m {\n    pub fn save() {}\n    pub trait save {}\n    pub fn flush() { save(); }\n}\n",
        }],
        queries: vec![Query {
            operation: "callees",
            symbol: "m::flush",
            expected: json!([{"name":"m::flush","edges":[{"symbol":{"name":"m::save","startLine":2}}]}]),
            ..Query::default()
        }],
    })
    .await;
}

// A member a body writes with a value the index cannot place no longer holds
// what an earlier write stated, so the call through it stays undecided instead
// of answering with the type the constructor's first line named.
#[tokio::test]
async fn python_unknown_member_write_invalidates_the_earlier_type() {
    check_case(Case {
        name: "python_unknown_member_write_invalidates_the_earlier_type",
        files: vec![SourceFile {
            path: "use.py",
            source: "class Left:\n    def work(self):\n        return 'left'\n\nclass Right:\n    def work(self):\n        return 'right'\n\nclass Runner:\n    def __init__(self, client):\n        self.client = Left()\n        self.client = client\n\n    def run(self):\n        return self.client.work()\n",
        }],
        queries: vec![Query {
            operation: "callees",
            symbol: "Runner::run",
            expected: json!([{"name": "Runner::run", "edges": []}]),
            ..Query::default()
        }],
    })
    .await;
}

// `client: Left` states the parameter, and `client = clients[0]` takes it back:
// the element a container holds is not the annotated type.
#[tokio::test]
async fn python_parameter_reassignment_invalidates_its_annotation() {
    check_case(Case {
        name: "python_parameter_reassignment_invalidates_its_annotation",
        files: vec![SourceFile {
            path: "use.py",
            source: "class Left:\n    def work(self):\n        return 'left'\n\nclass Right:\n    def work(self):\n        return 'right'\n\ndef run(client: Left, clients):\n    client = clients[0]\n    return client.work()\n",
        }],
        queries: vec![Query {
            operation: "callees",
            symbol: "run",
            expected: json!([{"name": "run", "edges": []}]),
            ..Query::default()
        }],
    })
    .await;
}

// A union arm the reader cannot name (`right.Right` is a module) is no evidence
// that the arm it can name is the only shape the value takes.
#[tokio::test]
async fn python_union_with_an_unreadable_arm_stays_undecided() {
    check_case(Case {
        name: "python_union_with_an_unreadable_arm_stays_undecided",
        files: vec![
            SourceFile {
                path: "right.py",
                source: "class Right:\n    def send(self):\n        return 'right'\n",
            },
            SourceFile {
                path: "use.py",
                source: "import right\nclass Left:\n    def send(self):\n        return 'left'\n\ndef run(client: Left | right.Right):\n    return client.send()\n",
            },
        ],
        queries: vec![Query {
            operation: "callees",
            symbol: "run",
            expected: json!([{"name": "run", "edges": []}]),
            ..Query::default()
        }],
    })
    .await;
}

// A subclass that writes the member without stating one type decides its own
// answer; the base's member of the same name is a different declaration.
#[tokio::test]
async fn python_ambiguous_member_write_does_not_fall_back_to_a_base() {
    check_case(Case {
        name: "python_ambiguous_member_write_does_not_fall_back_to_a_base",
        files: vec![SourceFile {
            path: "use.py",
            source: "class Left:\n    def work(self):\n        return 'left'\n\nclass Right:\n    def work(self):\n        return 'right'\n\nclass Other:\n    def work(self):\n        return 'other'\n\nclass Base:\n    def __init__(self):\n        self.client = Left()\n\nclass Child(Base):\n    def __init__(self):\n        self.client = Right()\n\n    def switch(self):\n        self.client = Other()\n\n    def run(self):\n        return self.client.work()\n",
        }],
        queries: vec![Query {
            operation: "callees",
            symbol: "Child::run",
            expected: json!([{"name": "Child::run", "edges": []}]),
            ..Query::default()
        }],
    })
    .await;
}

// PR 435 review: `client = other` copies the value `other` holds, so the
// receiver reads that type from the assignment on instead of keeping the
// annotation the parameter stated for the whole body.
#[tokio::test]
async fn review435_receiver_alias_takes_the_target_type() {
    check_case(Case {
        name: "review435_receiver_alias_takes_the_target_type",
        files: vec![SourceFile {
            path: "use.py",
            source: "class Left:\n    def work(self):\n        return 'left'\n\nclass Right:\n    def work(self):\n        return 'right'\n\ndef run(client: Left, other: Right):\n    client = other\n    return client.work()\n",
        }],
        queries: vec![Query {
            operation: "callees",
            symbol: "run",
            expected: json!([{"name": "run", "edges": [
                {"symbol": {"name": "Right::work"}, "line": 11}
            ]}]),
            ..Query::default()
        }],
    })
    .await;
}

// PR 435 review: a copy of a name the body states no type for leaves the
// receiver undecided; the parameter's annotation described the value it held
// before the assignment, not the one it holds after.
#[tokio::test]
async fn review435_unknown_alias_clears_the_parameter_annotation() {
    check_case(Case {
        name: "review435_unknown_alias_clears_the_parameter_annotation",
        files: vec![SourceFile {
            path: "use.py",
            source: "class Left:\n    def work(self):\n        return 'left'\n\nclass Right:\n    def work(self):\n        return 'right'\n\ndef run(client: Left, replacement):\n    client = replacement\n    return client.work()\n",
        }],
        queries: vec![Query {
            operation: "callees",
            symbol: "run",
            expected: json!([{"name": "run", "edges": []}]),
            ..Query::default()
        }],
    })
    .await;
}

// PR 435 review: a Python method does not read class-body names as lexical
// bindings, so a member it assigns from such a name holds no type of the
// class body's making.
#[tokio::test]
async fn review435_class_body_names_are_not_method_bindings() {
    check_case(Case {
        name: "review435_class_body_names_are_not_method_bindings",
        files: vec![SourceFile {
            path: "use.py",
            source: "class Left:\n    def work(self):\n        return 'left'\n\nclass Runner:\n    client = Left()\n\n    def __init__(self):\n        self.actual = client\n\n    def run(self):\n        return self.actual.work()\n",
        }],
        queries: vec![Query {
            operation: "callees",
            symbol: "Runner::run",
            expected: json!([{"name": "Runner::run", "edges": []}]),
            ..Query::default()
        }],
    })
    .await;
}

// PR 435 review: `self.client = None` writes the member without stating a
// type. The write keeps the base's member from answering, but it states nothing
// the call can bind to.
#[tokio::test]
async fn review435_none_write_blocks_inherited_member_type() {
    check_case(Case {
        name: "review435_none_write_blocks_inherited_member_type",
        files: vec![SourceFile {
            path: "use.py",
            source: "class Left:\n    def work(self):\n        return 'left'\n\nclass Base:\n    def __init__(self):\n        self.client = Left()\n\nclass Child(Base):\n    def __init__(self):\n        self.client = None\n\n    def run(self):\n        return self.client.work()\n",
        }],
        queries: vec![Query {
            operation: "callees",
            symbol: "Child::run",
            expected: json!([{"name": "Child::run", "edges": []}]),
            ..Query::default()
        }],
    })
    .await;
}

// PR 435 review: a name a branch rebinds holds either value after the branch,
// so the member assigned from it stays undecided.
#[tokio::test]
async fn review435_branch_write_leaves_the_parameter_undecided() {
    check_case(Case {
        name: "review435_branch_write_leaves_the_parameter_undecided",
        files: vec![SourceFile {
            path: "use.py",
            source: "class Left:\n    def work(self):\n        return 'left'\n\nclass Right:\n    def work(self):\n        return 'right'\n\nclass Runner:\n    def run(self, client: Left, flag, other: Right):\n        if flag:\n            client = other\n        self.client = client\n        return self.client.work()\n",
        }],
        queries: vec![Query {
            operation: "callees",
            symbol: "Runner::run",
            expected: json!([{"name": "Runner::run", "edges": []}]),
            ..Query::default()
        }],
    })
    .await;
}

// PR 435 review: a nested function captures `self`, so the member it reads is
// the one the enclosing class states rather than a member of the function.
#[tokio::test]
async fn review435_nested_helper_reads_the_enclosing_class_member() {
    check_case(Case {
        name: "review435_nested_helper_reads_the_enclosing_class_member",
        files: vec![SourceFile {
            path: "use.py",
            source: "class Left:\n    def work(self):\n        return 'left'\n\nclass Runner:\n    def __init__(self):\n        self.client = Left()\n\n    def run(self):\n        def helper():\n            return self.client.work()\n\n        return helper()\n",
        }],
        queries: vec![Query {
            operation: "callees",
            symbol: "Runner::run::helper",
            expected: json!([{"name": "Runner::run::helper", "edges": [
                {"symbol": {"name": "Left::work"}, "line": 11}
            ]}]),
            ..Query::default()
        }],
    })
    .await;
}

// PR 435 review: `self = replacements[0]` no longer names this class's
// instance, so the member path does not fall back to the enclosing class.
#[tokio::test]
async fn review435_rebound_self_stays_undecided() {
    check_case(Case {
        name: "review435_rebound_self_stays_undecided",
        files: vec![SourceFile {
            path: "use.py",
            source: "class Left:\n    def work(self):\n        return 'left'\n\nclass Right:\n    def work(self):\n        return 'right'\n\nclass Runner:\n    def __init__(self):\n        self.client = Left()\n\n    def run(self, replacements):\n        self = replacements[0]\n        return self.client.work()\n",
        }],
        queries: vec![Query {
            operation: "callees",
            symbol: "Runner::run",
            expected: json!([{"name": "Runner::run", "edges": []}]),
            ..Query::default()
        }],
    })
    .await;
}

#[tokio::test]
async fn review_nested_block_item_must_not_leak_into_sibling_item() {
    // The `save` inside the block ends with that block; the sibling `inner`
    // written after it reaches the module's own `save`, not that one.
    check_case(Case {
        name: "review_nested_block_item_must_not_leak_into_sibling_item",
        files: vec![SourceFile {
            path: "lib.rs",
            source: "pub mod m {\n    pub fn save() -> i32 { 1 }\n    pub fn outer() -> i32 {\n        { fn save() -> i32 { 2 } }\n        fn inner() -> i32 { save() }\n        inner()\n    }\n}\n",
        }],
        queries: vec![Query {
            operation: "callees",
            symbol: "inner",
            expected: json!([{"name":"m::outer::inner","edges":[{"symbol":{"name":"m::save","startLine":2}}]}]),
            ..Query::default()
        }],
    })
    .await;
}

#[tokio::test]
async fn followup_named_field_struct_must_not_steal_value_call() {
    // A struct with named fields declares no constructor value, so `struct
    // save` beside `fn save` leaves the call to the function. A tuple struct
    // or a unit struct does declare one, and those stay value candidates.
    check_case(Case {
        name: "followup_named_field_struct_must_not_steal_value_call",
        files: vec![SourceFile {
            path: "lib.rs",
            source: "pub mod m {\n    pub fn save() -> i32 { 1 }\n    pub struct save { pub value: i32 }\n    pub fn flush() -> i32 { save() }\n}\n",
        }],
        queries: vec![Query {
            operation: "callees",
            symbol: "m::flush",
            expected: json!([{"name":"m::flush","edges":[{"symbol":{"name":"m::save","startLine":2}}]}]),
            ..Query::default()
        }],
    })
    .await;
}

#[tokio::test]
async fn followup_innermost_block_must_win_over_later_outer_item() {
    // Both the inner block and `outer`'s body hold a `save` in view at the
    // call site. The block that lies inside the other is the nearer one, so
    // the call leaves `outer` to the inner definition even though `outer`'s
    // own `save` is written later in the text.
    check_case(Case {
        name: "followup_innermost_block_must_win_over_later_outer_item",
        files: vec![SourceFile {
            path: "lib.rs",
            source: "pub mod m {\n    pub fn save() -> i32 { 0 }\n    pub fn outer() -> i32 {\n        let result = {\n            fn save() -> i32 { 1 }\n            fn inner() -> i32 { save() }\n            inner()\n        };\n        fn save() -> i32 { 2 }\n        result\n    }\n}\n",
        }],
        queries: vec![Query {
            operation: "callees",
            symbol: "inner",
            expected: json!([{"name":"m::outer::inner","edges":[{"symbol":{"name":"m::outer::save","startLine":5}}]}]),
            ..Query::default()
        }],
    })
    .await;
}

#[tokio::test]
async fn followup_block_end_position_is_exclusive() {
    // Tree-sitter's `end_position` points one past the block's last byte, so
    // a call written directly after the closing brace is outside that block
    // and reaches the module's own `save`.
    check_case(Case {
        name: "followup_block_end_position_is_exclusive",
        files: vec![SourceFile {
            path: "lib.rs",
            source: "pub mod m {\n    pub fn save() -> i32 { 1 }\n    pub fn outer() -> i32 {\n        {fn save() -> i32 {2}}save()\n    }\n}\n",
        }],
        queries: vec![Query {
            operation: "callees",
            symbol: "m::outer",
            expected: json!([{"name":"m::outer","edges":[{"symbol":{"name":"m::save","startLine":2}}]}]),
            ..Query::default()
        }],
    })
    .await;
}

#[tokio::test]
async fn followup_innermost_block_wins_regardless_of_declaration_order() {
    // The same call with `outer`'s own `save` written before the inner block:
    // the nearer block still answers it, so the innermost block decides the
    // target and the two declarations keep their relative text order.
    check_case(Case {
        name: "followup_innermost_block_wins_regardless_of_declaration_order",
        files: vec![SourceFile {
            path: "lib.rs",
            source: "pub mod m {\n    pub fn save() -> i32 { 0 }\n    pub fn outer() -> i32 {\n        fn save() -> i32 { 2 }\n        let result = {\n            fn save() -> i32 { 1 }\n            fn inner() -> i32 { save() }\n            inner()\n        };\n        result\n    }\n}\n",
        }],
        queries: vec![Query {
            operation: "callees",
            symbol: "inner",
            expected: json!([{"name":"m::outer::inner","edges":[{"symbol":{"name":"m::outer::save","startLine":6}}]}]),
            ..Query::default()
        }],
    })
    .await;
}

#[tokio::test]
async fn impl_block_does_not_take_a_bare_call_from_a_function() {
    // `impl save` names the type it implements and is a scope, not a value, so
    // the bare `save()` reaches the function declared beside it.
    check_case(Case {
        name: "impl_block_does_not_take_a_bare_call_from_a_function",
        files: vec![SourceFile {
            path: "lib.rs",
            source: "pub mod m {\n    pub fn save() -> i32 { 1 }\n    pub struct save { pub value: i32 }\n    impl save {\n        pub fn value(&self) -> i32 { self.value }\n    }\n    pub fn flush() -> i32 { save() }\n}\n",
        }],
        queries: vec![Query {
            operation: "callees",
            symbol: "m::flush",
            expected: json!([{"name":"m::flush","edges":[{"symbol":{"name":"m::save","startLine":2}}]}]),
            ..Query::default()
        }],
    })
    .await;
}

#[tokio::test]
async fn union_item_does_not_take_a_bare_call_from_a_function() {
    // A union declares a type and no constructor, so its spelling lives in the
    // type namespace and never answers a bare call.
    check_case(Case {
        name: "union_item_does_not_take_a_bare_call_from_a_function",
        files: vec![SourceFile {
            path: "lib.rs",
            source: "pub mod m {\n    pub fn save() -> i32 { 1 }\n    pub union save { pub value: i32 }\n    pub fn flush() -> i32 { save() }\n}\n",
        }],
        queries: vec![Query {
            operation: "callees",
            symbol: "m::flush",
            expected: json!([{"name":"m::flush","edges":[{"symbol":{"name":"m::save","startLine":2}}]}]),
            ..Query::default()
        }],
    })
    .await;
}

#[tokio::test]
async fn inner_module_does_not_reach_the_file_scope() {
    // A module's items need `super::` from inside it, so the file-level `save`
    // is not the target of the `save()` the module writes.
    check_case(Case {
        name: "inner_module_does_not_reach_the_file_scope",
        files: vec![SourceFile {
            path: "lib.rs",
            source: "pub fn save() -> i32 { 1 }\npub mod m {\n    pub fn f() -> i32 { save() }\n}\n",
        }],
        queries: vec![Query {
            operation: "callees",
            symbol: "m::f",
            expected: json!([{"name":"m::f","edges":[]}]),
            ..Query::default()
        }],
    })
    .await;
}

#[tokio::test]
async fn glob_import_keeps_the_file_scope_in_view() {
    // `use super::*;` puts the file's own names in the module's view without
    // spelling any of them, so the file-level `save` answers the call.
    check_case(Case {
        name: "glob_import_keeps_the_file_scope_in_view",
        files: vec![SourceFile {
            path: "lib.rs",
            source: "pub fn save() -> i32 { 1 }\npub mod m {\n    use super::*;\n    pub fn f() -> i32 { save() }\n}\n",
        }],
        queries: vec![Query {
            operation: "callees",
            symbol: "m::f",
            expected: json!([{"name":"m::f","edges":[{"symbol":{"name":"save","startLine":1}}]}]),
            ..Query::default()
        }],
    })
    .await;
}

#[tokio::test]
async fn grouped_import_with_a_comment_still_binds_the_name() {
    // The brace group is read by its tree shape, so a comment beside the
    // clause cannot hide the spelling: `use super::{save /* … */};` still
    // binds `save` in `m`, and the call written there reaches the import.
    // Without the binding nothing in `m` spells the name, so the call would
    // leave no edge at all.
    check_case(Case {
        name: "grouped_import_with_a_comment_still_binds_the_name",
        files: vec![SourceFile {
            path: "lib.rs",
            source: "pub fn save() -> i32 { 1 }\npub mod m {\n    use super::{save /* the outer one */};\n    pub fn f() -> i32 { save() }\n}\n",
        }],
        queries: vec![Query {
            operation: "callees",
            symbol: "m::f",
            expected: json!([{"name":"m::f","edges":[{"symbol":{"name":"save","startLine":1}}]}]),
            ..Query::default()
        }],
    })
    .await;
}

#[tokio::test]
async fn grouped_import_keeps_the_module_entry_beside_a_name() {
    // `use super::{self, save};` binds two spellings: `self` names the module
    // the group is written on, and `save` keeps its own segment. Reading the
    // group by shape tells them apart, so the call still reaches the file's
    // `save` instead of a module spelled `self`.
    check_case(Case {
        name: "grouped_import_keeps_the_module_entry_beside_a_name",
        files: vec![SourceFile {
            path: "lib.rs",
            source: "pub fn save() -> i32 { 1 }\npub mod m {\n    use super::{self, save};\n    pub fn f() -> i32 { save() }\n}\n",
        }],
        queries: vec![Query {
            operation: "callees",
            symbol: "m::f",
            expected: json!([{"name":"m::f","edges":[{"symbol":{"name":"save","startLine":1}}]}]),
            ..Query::default()
        }],
    })
    .await;
}

#[tokio::test]
async fn single_import_binds_the_name_in_the_module() {
    // `use super::save;` binds the spelling in this module, so the call reaches
    // whatever that import names: the file's own table stays out of it and the
    // cross-file resolver reads the import.
    check_case(Case {
        name: "single_import_binds_the_name_in_the_module",
        files: vec![SourceFile {
            path: "lib.rs",
            source: "pub fn save() -> i32 { 1 }\npub mod m {\n    use super::save;\n    pub fn f() -> i32 { save() }\n}\n",
        }],
        queries: vec![Query {
            operation: "callees",
            symbol: "m::f",
            expected: json!([{"name":"m::f","edges":[{"symbol":{"name":"save","startLine":1}}]}]),
            ..Query::default()
        }],
    })
    .await;
}

#[tokio::test]
async fn csharp_unreferenced_projects_do_not_supply_external_call_targets() {
    for project in [
        "<Project />",
        r#"<Project><ItemGroup><ProjectReference Include="../Other/Other.csproj" Exclude="../Other/Other.csproj" /></ItemGroup></Project>"#,
        r#"<Project><ItemDefinitionGroup><ProjectReference><ReferenceOutputAssembly>false</ReferenceOutputAssembly></ProjectReference></ItemDefinitionGroup><ItemGroup><ProjectReference Include="../Other/Other.csproj" /></ItemGroup></Project>"#,
    ] {
        check_case(Case {
        name: "csharp_unreferenced_projects_do_not_supply_external_call_targets",
        files: vec![
            SourceFile { path: "App/App.csproj", source: project },
            SourceFile { path: "App/Caller.cs", source: "class Caller { void Run() { global::System.IO.File.Exists(\"test\"); } }" },
            SourceFile { path: "Other/Other.csproj", source: "<Project />" },
            SourceFile { path: "Other/File.cs", source: "namespace System.IO; public class File { public static bool Exists(string path) => true; }" },
        ],
        queries: vec![Query { operation: "callees", symbol: "Caller::Run", expected: json!([{"name": "Caller::Run", "edges": []}]), ..Query::default() }],
    }).await;
    }
}

#[tokio::test]
async fn csharp_project_references_keep_visible_types_despite_unrelated_local_names() {
    check_case(Case {
        name: "csharp_project_references_keep_visible_types_despite_unrelated_local_names",
        files: vec![
            SourceFile { path: "App/App.csproj", source: "<Project><ItemGroup><ProjectReference Include=\"..\\Lib\\Lib.csproj\" /></ItemGroup></Project>" },
            SourceFile { path: "App/Caller.cs", source: "namespace Shared; class Caller { void Run(Worker worker) { worker.Run(); } }" },
            SourceFile { path: "App/Unrelated.cs", source: "namespace Unrelated; class Worker { public void Run() {} }" },
            SourceFile { path: "Lib/Lib.csproj", source: "<Project />" },
            SourceFile { path: "Lib/Worker.cs", source: "namespace Shared; public class Worker { public void Run() {} }" },
        ],
        queries: vec![Query { operation: "callees", symbol: "Shared::Caller::Run", expected: json!([{"name": "Shared::Caller::Run", "edges": [{"symbol": {"name": "Shared::Worker::Run", "filePath": std::path::Path::new("Lib").join("Worker.cs")}}]}]), ..Query::default() }],
    }).await;
}

#[tokio::test]
async fn csharp_namespace_alias_qualifiers_ignore_value_shadowing() {
    check_case(Case {
        name: "csharp_namespace_alias_qualifiers_ignore_value_shadowing",
        files: vec![SourceFile { path: "Aliases.cs", source: concat!(
            "using Alias = Lib;\n",
            "class Worker { public static void Run() {} }\n",
            "namespace Lib { public class Worker { public static void Run() {} } }\n",
            "class Caller {\n",
            "    void ViaAlias(int Alias) { Alias::Worker.Run(); }\n",
            "    void ViaGlobal(int global) { global::Worker.Run(); }\n",
            "    void ViaGeneric<Alias>() { Alias::Worker.Run(); }\n",
            "    void ViaValue(int Alias) { Alias.Worker.Run(); }\n",
            "}\n",
        ) }],
        queries: vec![
            Query { operation: "callees", symbol: "Caller::ViaAlias", expected: json!([{"name": "Caller::ViaAlias", "edges": [{"symbol": {"name": "Lib::Worker::Run"}}]}]), ..Query::default() },
            Query { operation: "callees", symbol: "Caller::ViaGlobal", expected: json!([{"name": "Caller::ViaGlobal", "edges": [{"symbol": {"name": "Worker::Run"}}]}]), ..Query::default() },
            Query { operation: "callees", symbol: "Caller::ViaGeneric", expected: json!([{"name": "Caller::ViaGeneric", "edges": [{"symbol": {"name": "Lib::Worker::Run"}}]}]), ..Query::default() },
            Query { operation: "callees", symbol: "Caller::ViaValue", expected: json!([{"name": "Caller::ViaValue", "edges": []}]), ..Query::default() },
        ],
    }).await;
}

#[tokio::test]
async fn csharp_project_reference_changes_requeue_unchanged_callers() {
    let directory = tempfile::tempdir().expect("workspace");
    let root = directory.path().canonicalize().expect("canonical root");
    let server = EmbeddingServer::start().expect("embedding server");
    configure_remote_model(&root, server.address).expect("embedding configuration");
    fs::create_dir(root.join("App")).expect("app directory");
    fs::create_dir(root.join("Lib")).expect("library directory");
    fs::write(
        root.join("App/Caller.cs"),
        "class Caller { void Run(Lib.Worker worker) { worker.Run(); } }",
    )
    .expect("caller");
    fs::write(
        root.join("Lib/Worker.cs"),
        "namespace Lib; public class Worker { public void Run() {} }",
    )
    .expect("worker");
    fs::write(root.join("Lib/Lib.csproj"), "<Project />").expect("library project");
    let app_project = root.join("App/App.csproj");
    let mut query = Query {
        operation: "callees",
        symbol: "Caller::Run",
        expected: json!([{"name": "Caller::Run", "edges": []}]),
        ..Query::default()
    };
    fs::write(&app_project, "<Project />").expect("app project");
    check_indexed_queries(
        &root,
        true,
        "unreferenced project",
        std::slice::from_ref(&query),
    )
    .await;
    fs::write(&app_project, r#"<Project><ItemGroup><ProjectReference Include="../Lib/Lib.csproj" /></ItemGroup></Project>"#).expect("add project reference");
    query.expected = json!([{"name": "Caller::Run", "edges": [{"symbol": {"name": "Lib::Worker::Run", "filePath": std::path::Path::new("Lib").join("Worker.cs")}}]}]);
    check_indexed_queries(
        &root,
        false,
        "reference added incrementally",
        std::slice::from_ref(&query),
    )
    .await;
    check_indexed_queries(
        &root,
        true,
        "referenced project rebuild",
        std::slice::from_ref(&query),
    )
    .await;
    fs::write(&app_project, r#"<Project><ItemGroup><ProjectReference Include="../Lib/Lib.csproj"><ReferenceOutputAssembly>false</ReferenceOutputAssembly></ProjectReference></ItemGroup></Project>"#).expect("disable assembly reference");
    query.expected = json!([{"name": "Caller::Run", "edges": []}]);
    check_indexed_queries(
        &root,
        false,
        "reference disabled incrementally",
        std::slice::from_ref(&query),
    )
    .await;
    check_indexed_queries(
        &root,
        true,
        "disabled reference rebuild",
        std::slice::from_ref(&query),
    )
    .await;
}

#[tokio::test]
async fn csharp_symbols_do_not_capture_cpp_using_members() {
    check_case(Case {
        name: "csharp_symbols_do_not_capture_cpp_using_members",
        files: vec![
            SourceFile {
                path: "caller.cpp",
                source: "template<class T> struct Caller : Base<T> { using Base<T>::Run; void Call() { Run(); } };\n",
            },
            SourceFile {
                path: "Decoy.cs",
                source: "class Base { public void Run() {} }\n",
            },
        ],
        queries: vec![Query {
            operation: "callees",
            symbol: "Caller::Call",
            expected: json!([{"name": "Caller::Call", "edges": []}]),
            ..Query::default()
        }],
    })
    .await;
}

#[tokio::test]
async fn csharp_symbols_do_not_hide_go_receiver_types() {
    check_case(Case {
        name: "csharp_symbols_do_not_hide_go_receiver_types",
        files: vec![
            SourceFile { path: "go.mod", source: "module example.com/project\n\ngo 1.23\n" },
            SourceFile {
                path: "count/count.go",
                source: "package count\ntype Count int\nfunc (c Count) Work() {}\nfunc local(c Count) { c.Work() }\n",
            },
            SourceFile {
                path: "count/Decoy.cs",
                source: "class Count { public void Work() {} }\n",
            },
            SourceFile {
                path: "app/app.go",
                source: "package app\nimport \"example.com/project/count\"\nfunc invoke(c count.Count) { c.Work() }\n",
            },
        ],
        queries: vec![
            Query {
                operation: "callees", symbol: "local",
                expected: json!([{"name": "local", "edges": [{"symbol": {"name": "Count::Work", "filePath": std::path::Path::new("count").join("count.go")}}]}]),
                ..Query::default()
            },
            Query {
                operation: "callees", symbol: "invoke",
                expected: json!([{"name": "invoke", "edges": [{"symbol": {"name": "Count::Work", "filePath": std::path::Path::new("count").join("count.go")}}]}]),
                ..Query::default()
            },
        ],
    })
    .await;
}

#[tokio::test]
async fn csharp_bare_calls_do_not_bind_type_declarations() {
    check_case(Case {
        name: "csharp_bare_calls_do_not_bind_type_declarations",
        files: vec![SourceFile {
            path: "Calls.cs",
            source: concat!(
                "class Save {}\n",
                "class Caller { void Run() { Save(); } void Construct() { new Save(); } }\n",
                "class Service { void Save() {} void Run() { Save(); } }\n",
            ),
        }],
        queries: vec![
            Query {
                operation: "callees", symbol: "Caller::Run",
                expected: json!([{"name": "Caller::Run", "edges": []}]),
                ..Query::default()
            },
            Query {
                operation: "callers", symbol: "::Save",
                expected: json!([{"name": "Save", "edges": [{"symbol": {"name": "Caller::Construct"}}]}]),
                ..Query::default()
            },
            Query {
                operation: "callees", symbol: "Service::Run",
                expected: json!([{"name": "Service::Run", "edges": [{"symbol": {"name": "Service::Save"}}]}]),
                ..Query::default()
            },
        ],
    })
    .await;
}

#[tokio::test]
async fn csharp_direct_construction_receivers_resolve_members() {
    check_case(Case {
        name: "csharp_direct_construction_receivers_resolve_members",
        files: vec![
            SourceFile {
                path: "Calls.cs",
                source: concat!(
                    "using Alias = N.Worker;\n",
                    "namespace N { class Worker { public int Id; public Worker(int value = 0) {} public void Run() {} } }\n",
                    "class Caller { int Worker => 0; int Seed() => 1; void Call(int Alias) {\n",
                    "new N.Worker().Run();\n",
                    "(new global::N.Worker()).Run();\n",
                    "new Alias().Run();\n",
                    "new N.Worker(Seed()) { Id = Seed() }.Run();\n",
                    "new N.Box<(int, int)>()?.Run();\n",
                    "new External.Worker().Run();\n",
                    "(new N.Box<int>[1]).Run();\n",
                    "} }\n",
                ),
            },
            SourceFile {
                path: "Generic.cs",
                source: "namespace N; class Box<T> { public Box() {} public void Run() {} }\n",
            },
            SourceFile {
                path: "Decoy.cs",
                source: "namespace N; class Box { public Box() {} public void Run() {} }\n",
            },
        ],
        queries: vec![Query {
            operation: "callees",
            symbol: "Caller::Call",
            expected: json!([{"name": "Caller::Call", "edges": [
                {"symbol": {"name": "N::Worker::Worker"}, "line": 4},
                {"symbol": {"name": "N::Worker::Run"}, "line": 4},
                {"symbol": {"name": "N::Worker::Worker"}, "line": 5},
                {"symbol": {"name": "N::Worker::Run"}, "line": 5},
                {"symbol": {"name": "N::Worker::Worker"}, "line": 6},
                {"symbol": {"name": "N::Worker::Run"}, "line": 6},
                {"symbol": {"name": "N::Worker::Worker"}, "line": 7},
                {"symbol": {"name": "Caller::Seed"}, "line": 7},
                {"symbol": {"name": "Caller::Seed"}, "line": 7},
                {"symbol": {"name": "N::Worker::Run"}, "line": 7},
                {"symbol": {"name": "N::Box::Box", "filePath": "Generic.cs"}, "line": 8},
                {"symbol": {"name": "N::Box::Run", "filePath": "Generic.cs"}, "line": 8}
            ]}]),
            ..Query::default()
        }],
    })
    .await;
}

#[tokio::test]
async fn csharp_type_parameters_do_not_bind_same_named_concrete_types() {
    check_case(Case {
        name: "csharp_type_parameters_do_not_bind_same_named_concrete_types",
        files: vec![SourceFile {
            path: "Generic.cs",
            source: concat!(
                "interface IWorker { void Work(); }\n",
                "class T { public void Work() {} }\n",
                "class Container<T> where T : IWorker, new() {\n",
                "    public void Run(T value) { value.Work(); }\n",
                "    public void Construct() { new T().Work(); }\n",
                "    public void Concrete(global::T value) { value.Work(); }\n",
                "}\n",
                "class Caller {\n",
                "    public void Run<T>(T value) where T : IWorker { value.Work(); }\n",
                "    public void Outer<T>(T value) where T : IWorker {\n",
                "        void Captured() { value.Work(); }\n",
                "        Captured();\n",
                "    }\n",
                "    public void Concrete(T value) { value.Work(); }\n",
                "    public void OuterConcrete(T value) {\n",
                "        void Captured<T>(T generic) where T : IWorker { value.Work(); generic.Work(); }\n",
                "    }\n",
                "}\n",
                "class Outer<T> { class Inner { public class T { public void Work() {} } void Run(T value) { value.Work(); } } }\n",
                "namespace Scoped { using T = global::T; class Caller<T> where T : IWorker { void Run(T value) { value.Work(); } } }\n",
            ),
        }],
        queries: vec![
            Query { operation: "callees", symbol: "Container::Run", expected: json!([{"name": "Container::Run", "edges": []}]), ..Query::default() },
            Query { operation: "callees", symbol: "Container::Construct", expected: json!([{"name": "Container::Construct", "edges": []}]), ..Query::default() },
            Query { operation: "callees", symbol: "Caller::Run", expected: json!([{"name": "Caller::Run", "edges": []}]), ..Query::default() },
            Query { operation: "callees", symbol: "Caller::Outer::Captured", expected: json!([{"name": "Caller::Outer::Captured", "edges": []}]), ..Query::default() },
            Query { operation: "callees", symbol: "Container::Concrete", expected: json!([{"name": "Container::Concrete", "edges": [{"symbol": {"name": "T::Work"}}]}]), ..Query::default() },
            Query { operation: "callees", symbol: "Caller::Concrete", expected: json!([{"name": "Caller::Concrete", "edges": [{"symbol": {"name": "T::Work"}}]}]), ..Query::default() },
            Query { operation: "callees", symbol: "Caller::OuterConcrete::Captured", expected: json!([{"name": "Caller::OuterConcrete::Captured", "edges": [{"symbol": {"name": "T::Work"}}]}]), ..Query::default() },
            Query { operation: "callees", symbol: "Outer::Inner::Run", expected: json!([{"name": "Outer::Inner::Run", "edges": [{"symbol": {"name": "Outer::Inner::T::Work"}}]}]), ..Query::default() },
            Query { operation: "callees", symbol: "Scoped::Caller::Run", expected: json!([{"name": "Scoped::Caller::Run", "edges": []}]), ..Query::default() },
        ],
    }).await;
}

#[tokio::test]
async fn csharp_file_local_types_shadow_global_types_only_in_their_file() {
    check_case(Case {
        name: "csharp_file_local_types_shadow_global_types_only_in_their_file",
        files: vec![
            SourceFile { path: "A.cs", source: "file static class Helper { public static void Run() {} } class A { void Call() { Helper.Run(); } }" },
            SourceFile { path: "B.cs", source: "file static class Helper { public static void Run() {} } class B { void Call() { Helper.Run(); } }" },
            SourceFile { path: "Global.cs", source: "static class Helper { public static void Run() {} } class Global { void Call() { Helper.Run(); } }" },
        ],
        queries: vec![
            Query { operation: "callees", symbol: "A::Call", expected: json!([{"name": "A::Call", "edges": [{"symbol": {"name": "Helper::Run", "filePath": "A.cs"}}]}]), ..Query::default() },
            Query { operation: "callees", symbol: "B::Call", expected: json!([{"name": "B::Call", "edges": [{"symbol": {"name": "Helper::Run", "filePath": "B.cs"}}]}]), ..Query::default() },
            Query { operation: "callees", symbol: "Global::Call", expected: json!([{"name": "Global::Call", "edges": [{"symbol": {"name": "Helper::Run", "filePath": "Global.cs"}}]}]), ..Query::default() },
        ],
    }).await;
}

#[tokio::test]
async fn csharp_primary_constructor_parameters_are_visible_to_members() {
    check_case(Case {
        name: "csharp_primary_constructor_parameters_are_visible_to_members",
        files: vec![SourceFile {
            path: "Primary.cs",
            source: concat!(
                "class Worker { public void Run() {} }\n",
                "class Caller(Worker worker) { void Call() { worker.Run(); } }\n",
                "record RecordCaller(Worker worker) { void Call() { worker.Run(); } }\n",
                "class Shadowed(Worker worker) { void Call(System.Action worker) { worker(); } }\n",
                "class NestedCaller(Worker worker) { public class Worker { public void Run() {} } void Call() { worker.Run(); } }\n",
            ),
        }],
        queries: vec![
            Query { operation: "callees", symbol: "Caller::Call", expected: json!([{"name": "Caller::Call", "edges": [{"symbol": {"name": "Worker::Run"}}]}]), ..Query::default() },
            Query { operation: "callees", symbol: "RecordCaller::Call", expected: json!([{"name": "RecordCaller::Call", "edges": [{"symbol": {"name": "Worker::Run"}}]}]), ..Query::default() },
            Query { operation: "callees", symbol: "Shadowed::Call", expected: json!([{"name": "Shadowed::Call", "edges": []}]), ..Query::default() },
            Query { operation: "callees", symbol: "NestedCaller::Call", expected: json!([{"name": "NestedCaller::Call", "edges": [{"symbol": {"name": "NestedCaller::Worker::Run"}}]}]), ..Query::default() },
        ],
    }).await;
}

#[tokio::test]
async fn csharp_nested_type_qualifiers_preserve_namespace_and_generic_identity() {
    check_case(Case {
        name: "csharp_nested_type_qualifiers_preserve_namespace_and_generic_identity",
        files: vec![
            SourceFile { path: "Generic.cs", source: "namespace A.B; partial class Outer<T> { public static void Work() {} void Implicit(Inner x) { x.Run(); } public partial class Inner { public void Run() {} void Call() { Work(); } } }" },
            SourceFile { path: "Plain.cs", source: "namespace A.B; partial class Outer { public partial class Inner { public void Run() {} public static void Work() {} } }" },
            SourceFile { path: "Caller.cs", source: "namespace A.B; class Caller { void Generic(A.B.Outer<int>.Inner x) { x.Run(); } void Plain(A.B.Outer.Inner x) { x.Run(); } }" },
        ],
        queries: vec![
            Query { operation: "callees", symbol: "A.B::Caller::Generic", expected: json!([{"name": "A.B::Caller::Generic", "edges": [{"symbol": {"name": "A.B::Outer::Inner::Run", "filePath": "Generic.cs"}}]}]), ..Query::default() },
            Query { operation: "callees", symbol: "A.B::Caller::Plain", expected: json!([{"name": "A.B::Caller::Plain", "edges": [{"symbol": {"name": "A.B::Outer::Inner::Run", "filePath": "Plain.cs"}}]}]), ..Query::default() },
            Query { operation: "callees", symbol: "A.B::Outer::Inner::Call", expected: json!([{"name": "A.B::Outer::Inner::Call", "edges": [{"symbol": {"name": "A.B::Outer::Work", "filePath": "Generic.cs"}}]}]), ..Query::default() },
            Query { operation: "callees", symbol: "A.B::Outer::Implicit", expected: json!([{"name": "A.B::Outer::Implicit", "edges": [{"symbol": {"name": "A.B::Outer::Inner::Run", "filePath": "Generic.cs"}}]}]), ..Query::default() },
        ],
    }).await;
}

#[tokio::test]
async fn csharp_resolves_same_class_generic_and_null_conditional_calls() {
    check_case(Case {
        name: "csharp_resolves_same_class_generic_and_null_conditional_calls",
        files: vec![
            SourceFile {
                path: "Worker.cs",
                source: concat!(
                    "namespace App;\n",
                    "class Worker {\n",
                    "    int seed = Seed();\n",
                    "    public int Value => Compute();\n",
                    "    public void Run(Other? other, string raw) {\n",
                    "        Tick();\n",
                    "        this?.Tick();\n",
                    "        Parse<int>(raw);\n",
                    "        other?.Flush();\n",
                    "        void Local() {\n",
                    "            Tick();\n",
                    "            this.Tick();\n",
                    "        }\n",
                    "        Local();\n",
                    "    }\n",
                    "    int Seed() => 1;\n",
                    "    int Compute() => 2;\n",
                    "    void Tick() {}\n",
                    "    T Parse<T>(string raw) => default!;\n",
                    "}\n",
                    "class Other {\n",
                    "    public void Flush() {}\n",
                    "    public void Run() { Missing(); Tick(); }\n",
                    "}\n",
                ),
            },
            SourceFile {
                path: "External.cs",
                source: "namespace App;\nclass Foreign {\n    public void Missing() {}\n}\n",
            },
        ],
        queries: vec![
            Query {
                operation: "callees",
                symbol: "App::Worker::Run",
                expected: json!([{"name": "App::Worker::Run", "edges": [
                    {"symbol": {"name": "App::Worker::Tick"}, "line": 6},
                    {"symbol": {"name": "App::Worker::Tick"}, "line": 7},
                    {"symbol": {"name": "App::Worker::Parse"}, "line": 8},
                    {"symbol": {"name": "App::Other::Flush"}, "line": 9},
                    {"symbol": {"name": "App::Worker::Run::Local"}, "line": 14}
                ]}]),
                ..Query::default()
            },
            Query {
                operation: "callees",
                symbol: "App::Worker::Run::Local",
                expected: json!([{"name": "App::Worker::Run::Local", "edges": [
                    {"symbol": {"name": "App::Worker::Tick"}, "line": 11},
                    {"symbol": {"name": "App::Worker::Tick"}, "line": 12}
                ]}]),
                ..Query::default()
            },
            Query {
                operation: "callees",
                symbol: "App::Worker::seed",
                expected: json!([{"name": "App::Worker::seed", "edges": [
                    {"symbol": {"name": "App::Worker::Seed"}, "line": 3}
                ]}]),
                ..Query::default()
            },
            Query {
                operation: "callees",
                symbol: "App::Worker::Value",
                expected: json!([{"name": "App::Worker::Value", "edges": [
                    {"symbol": {"name": "App::Worker::Compute"}, "line": 4}
                ]}]),
                ..Query::default()
            },
            Query {
                operation: "callers",
                symbol: "App::Worker::Tick",
                expected: json!([{"name": "App::Worker::Tick", "edges": [
                    {"symbol": {"name": "App::Worker::Run"}, "line": 6},
                    {"symbol": {"name": "App::Worker::Run"}, "line": 7},
                    {"symbol": {"name": "App::Worker::Run::Local"}, "line": 11},
                    {"symbol": {"name": "App::Worker::Run::Local"}, "line": 12}
                ]}]),
                ..Query::default()
            },
            Query {
                operation: "callees",
                symbol: "App::Other::Run",
                expected: json!([{"name": "App::Other::Run", "edges": []}]),
                ..Query::default()
            },
        ],
    })
    .await;
}

#[tokio::test]
async fn csharp_nested_types_and_local_functions_follow_enclosing_scope_precedence() {
    check_case(Case {
        name: "csharp_nested_types_and_local_functions_follow_enclosing_scope_precedence",
        files: vec![SourceFile {
            path: "Nested.cs",
            source: concat!(
                "namespace App;\n",
                "class Outer {\n",
                "    static void Shared() {}\n",
                "    static void OuterOnly() {}\n",
                "    class Inner {\n",
                "        void Shared() {}\n",
                "        public void Run() {\n",
                "            Shared();\n",
                "            OuterOnly();\n",
                "            void Shadowed() {\n",
                "                void Shared() {}\n",
                "                void InnerLocal() {\n",
                "                    Shared();\n",
                "                    this.Shared();\n",
                "                }\n",
                "                InnerLocal();\n",
                "            }\n",
                "            Shadowed();\n",
                "        }\n",
                "    }\n",
                "}\n",
            ),
        }],
        queries: vec![
            Query {
                operation: "callees",
                symbol: "App::Outer::Inner::Run",
                expected: json!([{"name": "App::Outer::Inner::Run", "edges": [
                    {"symbol": {"name": "App::Outer::Inner::Shared"}, "line": 8},
                    {"symbol": {"name": "App::Outer::OuterOnly"}, "line": 9},
                    {"symbol": {"name": "App::Outer::Inner::Run::Shadowed"}, "line": 18}
                ]}]),
                ..Query::default()
            },
            Query {
                operation: "callees",
                symbol: "App::Outer::Inner::Run::Shadowed::InnerLocal",
                expected: json!([{"name": "App::Outer::Inner::Run::Shadowed::InnerLocal", "edges": [
                    {"symbol": {"name": "App::Outer::Inner::Run::Shadowed::Shared"}, "line": 13},
                    {"symbol": {"name": "App::Outer::Inner::Shared"}, "line": 14}
                ]}]),
                ..Query::default()
            },
        ],
    })
    .await;
}

#[tokio::test]
async fn csharp_partial_types_resolve_across_files_without_merging_non_partial_types() {
    check_case(Case {
        name: "csharp_partial_types_resolve_across_files_without_merging_non_partial_types",
        files: vec![
            SourceFile {
                path: "Form.cs",
                source: concat!(
                    "namespace WinApp;\n",
                    "public partial class MainForm {\n",
                    "    public MainForm() {\n",
                    "        InitializeComponent();\n",
                    "        this.InitializeComponent();\n",
                    "        OnlyInNonPartial();\n",
                    "    }\n",
                    "}\n",
                ),
            },
            SourceFile {
                path: "Form.Designer.cs",
                source: concat!(
                    "namespace WinApp;\n",
                    "partial class MainForm {\n",
                    "    private void InitializeComponent() {}\n",
                    "}\n",
                ),
            },
            SourceFile {
                path: "Other/MainForm.cs",
                source: concat!(
                    "namespace WinApp;\n",
                    "class MainForm {\n",
                    "    public void Run() {\n",
                    "        InitializeComponent();\n",
                    "    }\n",
                    "    public void OnlyInNonPartial() {}\n",
                    "}\n",
                ),
            },
        ],
        queries: vec![
            Query {
                operation: "callees",
                symbol: "WinApp::MainForm::MainForm",
                expected: json!([{"name": "WinApp::MainForm::MainForm", "edges": [
                    {"symbol": {"name": "WinApp::MainForm::InitializeComponent"}, "line": 4},
                    {"symbol": {"name": "WinApp::MainForm::InitializeComponent"}, "line": 5}
                ]}]),
                ..Query::default()
            },
            Query {
                operation: "callers",
                symbol: "WinApp::MainForm::InitializeComponent",
                expected: json!([{"name": "WinApp::MainForm::InitializeComponent", "edges": [
                    {"symbol": {"name": "WinApp::MainForm::MainForm"}, "line": 4},
                    {"symbol": {"name": "WinApp::MainForm::MainForm"}, "line": 5}
                ]}]),
                ..Query::default()
            },
            Query {
                operation: "callees",
                symbol: "WinApp::MainForm::Run",
                expected: json!([{"name": "WinApp::MainForm::Run", "edges": []}]),
                ..Query::default()
            },
        ],
    })
    .await;
}

#[tokio::test]
async fn csharp_delegate_parameters_and_locals_shadow_same_named_methods() {
    check_case(Case {
        name: "csharp_delegate_parameters_and_locals_shadow_same_named_methods",
        files: vec![
            SourceFile {
                path: "Shadow.cs",
                source: concat!(
                    "namespace App;\n",
                    "delegate void Handler();\n",
                    "class Other {\n",
                    "    public void Flush() {}\n",
                    "}\n",
                    "class Worker {\n",
                    "    void Tick() {}\n",
                    "    System.Action GetAction() => Tick;\n",
                    "    public void WithDelegateParam(System.Action Tick) {\n",
                    "        Tick();\n",
                    "        this.Tick();\n",
                    "    }\n",
                    "    public void WithSameFileDelegate(Handler Tick) {\n",
                    "        Tick();\n",
                    "    }\n",
                    "    public void WithScopedLocal(bool flag) {\n",
                    "        if (flag) {\n",
                    "            var Tick = GetAction();\n",
                    "            Tick();\n",
                    "        }\n",
                    "        Tick();\n",
                    "    }\n",
                    "    public void WithLocalCapture(System.Action Tick, Other? other) {\n",
                    "        void Local() {\n",
                    "            Tick();\n",
                    "            this.Tick();\n",
                    "            other?.Flush();\n",
                    "        }\n",
                    "        Local();\n",
                    "    }\n",
                    "    public void WithTypedLocal() {\n",
                    "        var other = new Other();\n",
                    "        other.Flush();\n",
                    "    }\n",
                    "}\n",
                ),
            },
            SourceFile {
                path: "Legacy.cs",
                source: "namespace Legacy;\nclass Other {\n    public void Flush() {}\n}\n",
            },
        ],
        queries: vec![
            Query {
                operation: "callees",
                symbol: "App::Worker::WithDelegateParam",
                expected: json!([{"name": "App::Worker::WithDelegateParam", "edges": [
                    {"symbol": {"name": "App::Worker::Tick"}, "line": 11}
                ]}]),
                ..Query::default()
            },
            Query {
                operation: "callees",
                symbol: "App::Worker::WithSameFileDelegate",
                expected: json!([{"name": "App::Worker::WithSameFileDelegate", "edges": []}]),
                ..Query::default()
            },
            Query {
                operation: "callees",
                symbol: "App::Worker::WithScopedLocal",
                expected: json!([{"name": "App::Worker::WithScopedLocal", "edges": [
                    {"symbol": {"name": "App::Worker::GetAction"}, "line": 18},
                    {"symbol": {"name": "App::Worker::Tick"}, "line": 21}
                ]}]),
                ..Query::default()
            },
            Query {
                operation: "callees",
                symbol: "App::Worker::WithLocalCapture::Local",
                expected: json!([{"name": "App::Worker::WithLocalCapture::Local", "edges": [
                    {"symbol": {"name": "App::Worker::Tick"}, "line": 26},
                    {"symbol": {"name": "App::Other::Flush"}, "line": 27}
                ]}]),
                ..Query::default()
            },
            Query {
                operation: "callees",
                symbol: "App::Worker::WithTypedLocal",
                expected: json!([{"name": "App::Worker::WithTypedLocal", "edges": [
                    {"symbol": {"name": "App::Other"}, "line": 32},
                    {"symbol": {"name": "App::Other::Flush"}, "line": 33}
                ]}]),
                ..Query::default()
            },
        ],
    })
    .await;
}

#[tokio::test]
async fn csharp_partial_types_stay_isolated_across_csproj_assemblies() {
    let first_designer = std::path::Path::new("AppA").join("Form.Designer.cs");
    let second_designer = std::path::Path::new("AppB").join("Form.Designer.cs");
    let first_form = std::path::Path::new("AppA").join("Form.cs");
    let first_program = std::path::Path::new("AppA").join("Program.cs");
    check_case(Case {
        name: "csharp_partial_types_stay_isolated_across_csproj_assemblies",
        files: vec![
            SourceFile { path: "AppA/AppA.csproj", source: "<Project Sdk=\"Microsoft.NET.Sdk\"/>\n" },
            SourceFile {
                path: "AppA/Form.cs",
                source: "namespace App;\npublic partial class MainForm {\n    public MainForm() {\n        InitializeComponent();\n        this.InitializeComponent();\n    }\n}\n",
            },
            SourceFile {
                path: "AppA/Form.Designer.cs",
                source: "namespace App;\npartial class MainForm {\n    private void InitializeComponent() {}\n}\n",
            },
            SourceFile {
                path: "AppA/Program.cs",
                source: "namespace App;\nclass Program {\n    public void Show(MainForm form) { form.InitializeComponent(); }\n}\n",
            },
            SourceFile { path: "AppB/AppB.csproj", source: "<Project Sdk=\"Microsoft.NET.Sdk\"/>\n" },
            SourceFile {
                path: "AppB/Form.cs",
                source: "namespace App;\npublic partial class MainForm {\n    public MainForm() {\n        InitializeComponent();\n        this.InitializeComponent();\n    }\n}\n",
            },
            SourceFile {
                path: "AppB/Form.Designer.cs",
                source: "namespace App;\npartial class MainForm {\n    private void InitializeComponent() {}\n}\n",
            },
        ],
        queries: vec![
            Query {
                operation: "callees",
                symbol: "App::MainForm::MainForm",
                file: Some("AppA/Form.cs"),
                expected: json!([{"name": "App::MainForm::MainForm", "edges": [
                    {"symbol": {"name": "App::MainForm::InitializeComponent", "filePath": first_designer}, "line": 4},
                    {"symbol": {"name": "App::MainForm::InitializeComponent", "filePath": first_designer}, "line": 5}
                ]}]),
            },
            Query {
                operation: "callees",
                symbol: "App::MainForm::MainForm",
                file: Some("AppB/Form.cs"),
                expected: json!([{"name": "App::MainForm::MainForm", "edges": [
                    {"symbol": {"name": "App::MainForm::InitializeComponent", "filePath": second_designer}, "line": 4},
                    {"symbol": {"name": "App::MainForm::InitializeComponent", "filePath": second_designer}, "line": 5}
                ]}]),
            },
            Query {
                operation: "callees",
                symbol: "App::Program::Show",
                file: Some("AppA/Program.cs"),
                expected: json!([{"name": "App::Program::Show", "edges": [
                    {"symbol": {"name": "App::MainForm::InitializeComponent", "filePath": first_designer}, "line": 3}
                ]}]),
            },
            Query {
                operation: "callers",
                symbol: "App::MainForm::InitializeComponent",
                file: Some("AppA/Form.Designer.cs"),
                expected: json!([{"name": "App::MainForm::InitializeComponent", "edges": [
                    {"symbol": {"name": "App::MainForm::MainForm", "filePath": first_form}, "line": 4},
                    {"symbol": {"name": "App::MainForm::MainForm", "filePath": first_form}, "line": 5},
                    {"symbol": {"name": "App::Program::Show", "filePath": first_program}, "line": 3}
                ]}]),
            },
        ],
    })
    .await;
}

#[tokio::test]
async fn csharp_dotted_namespaces_and_same_named_properties_resolve_parameter_types() {
    check_case(Case {
        name: "csharp_dotted_namespaces_and_same_named_properties_resolve_parameter_types",
        files: vec![
            SourceFile {
                path: "Models.cs",
                source: "namespace Acme.Models;\npublic class Worker {\n    public void Flush() {}\n}\n",
            },
            SourceFile {
                path: "NestedNs.cs",
                source: "namespace Beta {\n    namespace Models {\n        public class Worker {\n            public void Flush() {}\n        }\n    }\n}\n",
            },
            SourceFile {
                path: "Runner.cs",
                source: concat!(
                    "namespace App;\n",
                    "class Client {\n",
                    "    public void Flush() {}\n",
                    "}\n",
                    "class Service {\n",
                    "    public Client Client { get; }\n",
                    "    public void RunDotted(Acme.Models.Worker worker) => worker.Flush();\n",
                    "    public void RunGlobal(global::Acme.Models.Worker worker) => worker.Flush();\n",
                    "    public void RunNestedNs(Beta.Models.Worker worker) => worker.Flush();\n",
                    "    public void RunSameNamedProperty(Client value) => value.Flush();\n",
                    "}\n",
                ),
            },
        ],
        queries: vec![
            Query {
                operation: "callees",
                symbol: "App::Service::RunDotted",
                expected: json!([{"name": "App::Service::RunDotted", "edges": [
                    {"symbol": {"name": "Acme.Models::Worker::Flush"}, "line": 7}
                ]}]),
                ..Query::default()
            },
            Query {
                operation: "callees",
                symbol: "App::Service::RunGlobal",
                expected: json!([{"name": "App::Service::RunGlobal", "edges": [
                    {"symbol": {"name": "Acme.Models::Worker::Flush"}, "line": 8}
                ]}]),
                ..Query::default()
            },
            Query {
                operation: "callees",
                symbol: "App::Service::RunNestedNs",
                expected: json!([{"name": "App::Service::RunNestedNs", "edges": [
                    {"symbol": {"name": "Beta::Models::Worker::Flush"}, "line": 9}
                ]}]),
                ..Query::default()
            },
            Query {
                operation: "callees",
                symbol: "App::Service::RunSameNamedProperty",
                expected: json!([{"name": "App::Service::RunSameNamedProperty", "edges": [
                    {"symbol": {"name": "App::Client::Flush"}, "line": 10}
                ]}]),
                ..Query::default()
            },
        ],
    })
    .await;
}

#[tokio::test]
async fn csharp_new_expression_reaches_the_type_not_a_same_named_method() {
    check_case(Case {
        name: "csharp_new_expression_reaches_the_type_not_a_same_named_method",
        files: vec![SourceFile {
            path: "Maker.cs",
            source: concat!(
                "namespace App;\n",
                "class Item {}\n",
                "class Maker {\n",
                "    Item Item() => new Item();\n",
                "}\n",
            ),
        }],
        queries: vec![Query {
            operation: "callees",
            symbol: "App::Maker::Item",
            expected: json!([{"name": "App::Maker::Item", "edges": [
                {"symbol": {"name": "App::Item"}, "line": 4}
            ]}]),
            ..Query::default()
        }],
    })
    .await;
}

#[tokio::test]
async fn csharp_calls_require_a_visible_owner_and_unambiguous_overload() {
    check_case(Case {
        name: "csharp_calls_require_a_visible_owner_and_unambiguous_overload",
        files: vec![SourceFile {
            path: "Calls.cs",
            source: concat!(
                "class Decoy { public static void Flush() {} }\n",
                "namespace App {\n",
                "using Decoy = System.IO.MemoryStream;\n",
                "using static Helpers;\n",
                "class Box<T> { public Box(T value) {} }\n",
                "class Other { public void Flush() {} }\n",
                "class C { void Flush() {} void Pick(string s) {} void Pick<T>(T value) {}\n",
                "void Run(Other @this, Decoy Decoy, C c) {\n",
                "@this.Flush();\n",
                "Decoy.Flush();\n",
                "c.Pick(1);\n",
                "new Box<int>(1);\n",
                "{ void Local() {} Local(); }\n",
                "Local();\n",
                "} } }\n",
                "static class Helpers { public static void Local() {} }\n",
            ),
        }],
        queries: vec![Query {
            operation: "callees",
            symbol: "App::C::Run",
            expected: json!([{"name": "App::C::Run", "edges": [
                {"symbol": {"name": "App::Other::Flush"}, "line": 9},
                {"symbol": {"name": "App::Box::Box"}, "line": 12},
                {"symbol": {"name": "App::C::Run::Local"}, "line": 13}
            ]}]),
            ..Query::default()
        }],
    })
    .await;
}

#[tokio::test]
async fn csharp_qualified_static_calls_and_implicit_construction() {
    check_case(Case {
        name: "csharp_qualified_static_calls_and_implicit_construction",
        files: vec![
            SourceFile {
                path: "Program.cs",
                source: concat!(
                    "using System.IO;\n",
                    "class Item { static Item() {} public int Id; }\n",
                    "class Program { void Call() {\n",
                    "File.Exists(\"x\");\n",
                    "N.Box<int>.Run();\n",
                    "new Item { Id = 1 };\n",
                    "new Item();\n",
                    "} }\n",
                    "class Result<T> { public static int Ok(T value) => 1; }\n",
                    "class View { int Result => 0; int Get() => Result<int>.Ok(1); }\n",
                    "class Tuples { void Call() { N.Box<(int, int)>.Run(); Parse<int[,]>(); } void Parse<T>() {} }\n",
                ),
            },
            SourceFile {
                path: "Generic.cs",
                source: "namespace N; public class Box<T> { public static void Run() {} }\n",
            },
            SourceFile {
                path: "Decoys.cs",
                source: "namespace Tools { public class File { public static bool Exists(string path) => false; } }\nnamespace N { public class Box { public static void Run() {} } }\n",
            },
        ],
        queries: vec![
            Query {
                operation: "callees",
                symbol: "Program::Call",
                expected: json!([{"name": "Program::Call", "edges": [
                    {"symbol": {"filePath": "Generic.cs", "name": "N::Box::Run"}, "line": 5},
                    {"symbol": {"name": "Item"}, "line": 6},
                    {"symbol": {"name": "Item"}, "line": 7}
                ]}]),
                ..Query::default()
            },
            Query {
                operation: "callees",
                symbol: "View::Get",
                expected: json!([{"name": "View::Get", "edges": [
                    {"symbol": {"name": "Result::Ok"}, "line": 10}
                ]}]),
                ..Query::default()
            },
            Query {
                operation: "callees",
                symbol: "Tuples::Call",
                expected: json!([{"name": "Tuples::Call", "edges": [
                    {"symbol": {"filePath": "Generic.cs", "name": "N::Box::Run"}, "line": 11},
                    {"symbol": {"name": "Tuples::Parse"}, "line": 11}
                ]}]),
                ..Query::default()
            },
        ],
    })
    .await;
}

#[tokio::test]
async fn csharp_aliases_primary_constructors_and_optional_overloads() {
    check_case(Case {
        name: "csharp_aliases_primary_constructors_and_optional_overloads",
        files: vec![
            SourceFile {
                path: "Global.cs",
                source: "public class Worker { public void Run() {} }",
            },
            SourceFile {
                path: "Caller.cs",
                source: concat!(
                    "namespace App;\nusing W = Worker;\nusing G = global::Worker;\n",
                    "class Worker { public void Run() {} }\n",
                    "record Row(int Id);\n",
                    "partial class Caller { void F() {} public void Call(W w, G g) {\n",
                    "w.Run();\ng.Run();\nnew Row(1);\nthis.F();\nthis.F(1);\n} }\n",
                ),
            },
            SourceFile {
                path: "Overload.cs",
                source: "namespace App; partial class Caller { void F(int x, int y = 0) {} }",
            },
        ],
        queries: vec![Query {
            operation: "callees",
            symbol: "App::Caller::Call",
            expected: json!([{"name":"App::Caller::Call","edges":[
                {"symbol":{"name":"App::Worker::Run"},"line":7},
                {"symbol":{"name":"Worker::Run"},"line":8},
                {"symbol":{"name":"App::Row"},"line":9},
                {"symbol":{"filePath":"Caller.cs","name":"App::Caller::F"},"line":10},
                {"symbol":{"filePath":"Overload.cs","name":"App::Caller::F"},"line":11}
            ]}]),
            ..Query::default()
        }],
    })
    .await;
}

#[tokio::test]
async fn csharp_member_types_reopened_namespaces_and_struct_constructors() {
    check_case(Case {
        name: "csharp_member_types_reopened_namespaces_and_struct_constructors",
        files: vec![
            SourceFile { path: "Caller.cs", source: concat!(
                "namespace N { using W = First; partial class Caller { partial void Changed(); partial void Log(string text); partial void Flush(int count = 0);\n",
                "void Call() { new W(); this.Changed(); worker.Run(); this.worker.Run(); Prop.Run(); this.Log(\"x\"); this.Flush(); } } }\n",
                "namespace N { using W = Second; class Other { void Call() { new W(); } } }\n",
                "class First {} class Second {}\n",
                "record struct Point(int X);\n",
                "class Make { global::System.String Get(int n = 0) => \"\"; void Run() { new Point(); new Point(1); this.Get(); } }",
            ) },
            SourceFile { path: "Impl.cs", source: concat!(
                "namespace N; using Alias = Worker;\n",
                "partial class Caller { partial void Changed() {} partial void Log(global::System.String text) {} partial void Flush(int count) {} readonly Alias worker = new Alias(); Alias Prop => worker; }\n",
                "class Worker { public void Run() {} }",
            ) },
            SourceFile { path: "Native.cpp", source: "namespace Native { void run(); void call() { run(); } }" },
            SourceFile { path: "Run.cpp", source: "namespace Native { void run() {} }" },
            SourceFile { path: "Native.cs", source: "class Native {}" },
            SourceFile { path: "Setter.cs", source: concat!(
                "class A { public void Run() {} } class B { public void Run() {} }\n",
                "class Setter { A value; B Item { set {\nvalue.Run();\nthis.value.Run();\n} get { value.Run(); return null; } } }",
            ) },
        ],
        queries: vec![
            Query { operation: "callees", symbol: "N::Caller::Call", expected: json!([{"name":"N::Caller::Call","edges":[
                {"symbol":{"name":"First"}},{"symbol":{"name":"N::Caller::Changed","filePath":"Impl.cs"}},
                {"symbol":{"name":"N::Caller::Log","filePath":"Impl.cs"}},{"symbol":{"name":"N::Caller::Flush","filePath":"Impl.cs"}},
                {"symbol":{"name":"N::Worker::Run"}},{"symbol":{"name":"N::Worker::Run"}},{"symbol":{"name":"N::Worker::Run"}}
            ]}]), ..Query::default() },
            Query { operation: "callees", symbol: "N::Other::Call", expected: json!([{"name":"N::Other::Call","edges":[{"symbol":{"name":"Second"}}]}]), ..Query::default() },
            Query { operation: "callees", symbol: "Make::Run", expected: json!([{"name":"Make::Run","edges":[{"symbol":{"name":"Point"}},{"symbol":{"name":"Point"}},{"symbol":{"name":"Make::Get"}}]}]), ..Query::default() },
            Query { operation: "callees", symbol: "Native::call", expected: json!([{"name":"Native::call","edges":[{"symbol":{"name":"Native::run","filePath":"Run.cpp"}}]}]), ..Query::default() },
            Query { operation: "callees", symbol: "Setter::Item", expected: json!([{"name":"Setter::Item","edges":[
                {"symbol":{"name":"B::Run"},"line":3},{"symbol":{"name":"A::Run"},"line":4},{"symbol":{"name":"A::Run"},"line":5}
            ]}]), ..Query::default() },
        ],
    }).await;
}

#[tokio::test]
async fn csharp_partial_shadowing_incrementally_matches_rebuild() {
    let directory = tempfile::tempdir().expect("source workspace");
    let root = directory.path().canonicalize().expect("canonical root");
    let server = EmbeddingServer::start().expect("embedding server");
    configure_remote_model(&root, server.address).expect("embedding configuration");
    let types = concat!(
        "class Box<T> { public static void Run() {} }\n",
        "class Parent { public static void Run() {} }\n",
        "class Logger { public static void Flush() {} }\n",
        "class Sink { public void Flush() {} }\n",
    );
    fs::write(root.join("Types.cs"), types).expect("types");
    let caller = "partial class C { void Call() { Box<int>.Run(); Logger.Flush(); } }";
    fs::write(root.join("Caller.cs"), caller).expect("caller");
    let partial = root.join("Partial.cs");
    for (rebuild, shadowed, nearer) in [
        (true, false, false),
        (false, true, false),
        (false, true, true),
        (true, true, true),
        (false, true, false),
        (false, false, false),
    ] {
        let declaration = if shadowed {
            "partial class C { class Box<T> : Parent {} Sink Logger = new Sink(); }"
        } else {
            "partial class C {}"
        };
        if fs::read_to_string(&partial).ok().as_deref() != Some(declaration) {
            fs::write(&partial, declaration).expect("partial declaration");
        }
        let nested = root.join("Nested.cs");
        if nearer && !nested.exists() {
            fs::write(&nested, "partial class C { class Sink {} }").expect("nested type");
        } else if !nearer && nested.exists() {
            fs::remove_file(&nested).expect("remove nested type");
        }
        let engine = ZvecGrep::new();
        let mut options = index_options(&root);
        options.graph_indexing = Some(true);
        options.rebuild = rebuild;
        let indexed = engine.index(options).await.expect("index");
        assert_eq!(indexed.files_failed, 0);
        let query = RelationshipOptions {
            root: Some(root.clone()),
            symbol: "C::Call".into(),
            ..RelationshipOptions::default()
        };
        let result = engine.callees(query).await.expect("callees");
        engine.close();
        let expected = if nearer {
            json!([])
        } else if shadowed {
            json!([{"symbol": {"name": "Sink::Flush"}}])
        } else {
            json!([{"symbol": {"name": "Box::Run"}}, {"symbol": {"name": "Logger::Flush"}}])
        };
        let actual = serde_json::to_value(&result.matches[0].edges).expect("serialize edges");
        assert!(
            matches_expected(&actual, &expected),
            "rebuild={rebuild} shadowed={shadowed}: {actual}"
        );
    }
}

#[tokio::test]
async fn csharp_conditional_namespace_branches_do_not_nest() {
    check_case(Case {
        name: "csharp_conditional_namespace_branches_do_not_nest",
        files: vec![SourceFile {
            path: "Conditional.cs",
            source: "#if false\nnamespace Wrong;\n#else\nnamespace Right;\nclass Item { public void Flush() {} }\n#endif\nclass C { void Run(global::Right.Item item) => item.Flush(); }\n",
        }],
        queries: vec![Query {
            operation: "callees",
            symbol: "Right::C::Run",
            expected: json!([{"name": "Right::C::Run", "edges": [
                {"symbol": {"name": "Right::Item::Flush"}, "line": 7}
            ]}]),
            ..Query::default()
        }],
    })
    .await;
}

#[tokio::test]
async fn csharp_self_is_an_ordinary_identifier_not_the_current_instance() {
    check_case(Case {
        name: "csharp_self_is_an_ordinary_identifier_not_the_current_instance",
        files: vec![SourceFile {
            path: "SelfParam.cs",
            source: concat!(
                "namespace App;\n",
                "class Other {\n",
                "    public void Flush() {}\n",
                "}\n",
                "class C {\n",
                "    public void Flush() {}\n",
                "    public void Run(Other self) => self.Flush();\n",
                "}\n",
            ),
        }],
        queries: vec![Query {
            operation: "callees",
            symbol: "App::C::Run",
            expected: json!([{"name": "App::C::Run", "edges": [
                {"symbol": {"name": "App::Other::Flush"}, "line": 7}
            ]}]),
            ..Query::default()
        }],
    })
    .await;
}

#[tokio::test]
async fn csharp_local_function_is_visible_only_inside_its_block() {
    check_case(Case {
        name: "csharp_local_function_is_visible_only_inside_its_block",
        files: vec![SourceFile {
            path: "Blocks.cs",
            source: concat!(
                "namespace App;\n",
                "class C {\n",
                "    void F() {}\n",
                "    void Run() {\n",
                "        {\n",
                "            void F() {}\n",
                "            F();\n",
                "        }\n",
                "        F();\n",
                "    }\n",
                "}\n",
            ),
        }],
        queries: vec![Query {
            operation: "callees",
            symbol: "App::C::Run",
            expected: json!([{"name": "App::C::Run", "edges": [
                {"symbol": {"name": "App::C::Run::F"}, "line": 7},
                {"symbol": {"name": "App::C::F"}, "line": 9}
            ]}]),
            ..Query::default()
        }],
    })
    .await;
}

#[tokio::test]
async fn csharp_captured_parameter_shadows_members_when_the_outer_method_is_overloaded() {
    check_case(Case {
        name: "csharp_captured_parameter_shadows_members_when_the_outer_method_is_overloaded",
        files: vec![SourceFile {
            path: "Overloads.cs",
            source: concat!(
                "namespace App;\n",
                "class C {\n",
                "    void Tick() {}\n",
                "    void Run(System.Action Tick) {\n",
                "        void Local() { Tick(); }\n",
                "        Local();\n",
                "    }\n",
                "    void Run(int value) {}\n",
                "}\n",
            ),
        }],
        queries: vec![Query {
            operation: "callees",
            symbol: "App::C::Run::Local",
            expected: json!([{"name": "App::C::Run::Local", "edges": []}]),
            ..Query::default()
        }],
    })
    .await;
}

#[tokio::test]
async fn external_config_refresh_matches_rebuild_after_unrelated_edit() {
    let directory = tempfile::tempdir().expect("workspace");
    let root = directory.path().canonicalize().expect("canonical root");
    let server = EmbeddingServer::start().expect("local embedding server");
    configure_remote_model(&root, server.address).expect("embedding configuration");

    for (path, content) in [
        ("go.mod", "module example.com/app/v1\n"),
        ("lib/lib.go", "package lib\nfunc Work() {}\n"),
        ("v1/lib/lib.go", "package lib\nfunc Work() {}\n"),
        (
            "cmd/main.go",
            "package main\nimport \"example.com/app/v1/lib\"\nfunc runGo() { lib.Work() }\n",
        ),
        (
            "app/tsconfig.json",
            r#"{"compilerOptions":{"baseUrl":".","paths":{"@/*":["src/*"]}}}"#,
        ),
        ("app/src/foo.ts", "export class Foo { run() {} }\n"),
        ("app/other/foo.ts", "export class Foo { run() {} }\n"),
        (
            "app/src/u.ts",
            "import { Foo } from '@/foo';\nexport function runTs(x: Foo) { x.run(); }\n",
        ),
        ("py/script.py", "def ping():\n    pass\n"),
    ] {
        let full = root.join(path);
        fs::create_dir_all(full.parent().expect("parent")).expect("dir");
        fs::write(full, content).expect("write fixture");
    }
    let callees = |symbol, edges| Query {
        operation: "callees",
        symbol,
        expected: json!([{"name": symbol, "edges": edges}]),
        ..Query::default()
    };

    let initial_queries = [
        callees(
            "runGo",
            json!([{"symbol": {"name": "Work", "filePath": Path::new("lib").join("lib.go")}}]),
        ),
        callees(
            "runTs",
            json!([{"symbol": {"name": "Foo::run", "filePath": Path::new("app").join("src").join("foo.ts")}}]),
        ),
    ];
    check_indexed_queries(&root, true, "initial config build", &initial_queries).await;

    // Unrelated Python edit must preserve Go and TS external config dependencies.
    fs::write(root.join("py/script.py"), "def ping():\n    return 1\n").expect("edit script.py");
    check_indexed_queries(&root, false, "unrelated python edit", &initial_queries).await;

    // Rename Go module (unresolvable) and switch TS alias to `other/*`.
    fs::write(root.join("go.mod"), "module example.com/wrong\n").expect("rename go.mod");
    fs::write(
        root.join("app/tsconfig.json"),
        r#"{"compilerOptions":{"baseUrl":".","paths":{"@/*":["other/*"]}}}"#,
    )
    .expect("retarget tsconfig.json");
    let step2_queries = [
        callees("runGo", json!([])),
        callees(
            "runTs",
            json!([{"symbol": {"name": "Foo::run", "filePath": Path::new("app").join("other").join("foo.ts")}}]),
        ),
    ];
    check_indexed_queries(&root, false, "config change refresh 1", &step2_queries).await;
    check_indexed_queries(&root, true, "config change rebuild 1", &step2_queries).await;

    // Switch Go module prefix (`v1/lib/lib.go`) and remove TS alias.
    fs::write(root.join("go.mod"), "module example.com/app\n").expect("rebind go.mod");
    fs::write(root.join("app/tsconfig.json"), r#"{"compilerOptions":{}}"#)
        .expect("clear tsconfig paths");
    let step3_queries = [
        callees(
            "runGo",
            json!([{"symbol": {"name": "Work", "filePath": Path::new("v1").join("lib").join("lib.go")}}]),
        ),
        callees("runTs", json!([])),
    ];
    check_indexed_queries(&root, false, "config change refresh 2", &step3_queries).await;
    check_indexed_queries(&root, true, "config change rebuild 2", &step3_queries).await;
}
