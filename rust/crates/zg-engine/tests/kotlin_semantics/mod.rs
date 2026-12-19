use super::*;

fn callees(symbol: &'static str, expected: &[&str]) -> Query {
    let edges = expected
        .iter()
        .map(|name| json!({"symbol":{"name":name}}))
        .collect::<Vec<_>>();
    Query {
        operation: "callees",
        symbol,
        expected: json!([{"name":symbol,"edges":edges}]),
        ..Query::default()
    }
}

#[tokio::test]
async fn kotlin_calls_use_imports_typed_receivers_and_inheritance() {
    check_case(Case {
        name: "Kotlin package visibility",
        files: vec![
            SourceFile {
                path: "Client.kt",
                source: r"package api
open class Base { fun flush() {} }
class Worker : Base() {
    fun save(key: Int = 1) {}
    companion object Factory { fun create() = Worker() }
}
fun Worker.report() = this.flush()
object Audit { fun record() {} }
fun publish() {}
private fun hidden() {}
",
            },
            SourceFile {
                path: "Other.kt",
                source: r"package other
class Worker { fun save() {} }
fun publish() {}
fun missing() {}
",
            },
            SourceFile {
                path: "Worker.java",
                source: "package api; class Worker { void save() {} }",
            },
            SourceFile {
                path: "app.kt",
                source: r"package app
import api.Worker as Client
import api.publish as send
import api.*
class Service(private val worker: Client?) {
    fun run() {
        worker?.save()
        this.worker?.report()
        send()
        Audit.record()
        Client.create()
        hidden()
        missing()
    }
}
fun invoke(client: Client) {
    client.flush()
    val other = Client()
    other.save(5)
    Client().save()
}
fun shadow(client: Client, send: () -> Unit) {
    send()
    if (true) {
        val client = unknown()
        client.save()
    }
    client.save()
}
",
            },
        ],
        queries: vec![
            callees(
                "Service::run",
                &[
                    "Worker::save",
                    "report",
                    "publish",
                    "Audit::record",
                    "Worker.Factory::create",
                ],
            ),
            callees("report", &["Base::flush"]),
            callees(
                "invoke",
                &[
                    "Base::flush",
                    "Worker",
                    "Worker::save",
                    "Worker",
                    "Worker::save",
                ],
            ),
            callees("shadow", &["Worker::save"]),
            Query {
                operation: "callers",
                symbol: "Worker::save",
                file: Some("Other.kt"),
                expected: json!([{"name":"Worker::save","edges":[]}]),
            },
        ],
    })
    .await;
}

#[tokio::test]
async fn kotlin_scripts_local_functions_and_overloads_have_separate_owners() {
    check_case(Case {
        name: "Kotlin lexical scopes",
        files: vec![
            SourceFile {
                path: "build.gradle.kts",
                source: r"fun task(action: () -> Unit) { action() }
fun configure() {
    fun nested() = prepare()
    nested()
}
val job = Job()
task { configure(); job.execute() }
",
            },
            SourceFile {
                path: "main.kt",
                source: r"fun prepare() {}
fun nested() {}
fun run() {}
class Job {
    fun run() {}
    fun execute() { run(); this.run() }
}
fun choose(i: Int) {}
fun choose(s: String) {}
fun call() { choose(1); configure(); run() }
",
            },
        ],
        queries: vec![
            callees("<top-level>", &["task", "configure", "Job::execute"]),
            callees("job", &["Job"]),
            callees("configure", &["configure::nested"]),
            callees("configure::nested", &["prepare"]),
            callees("Job::execute", &["Job::run", "Job::run"]),
            callees("call", &["run"]),
        ],
    })
    .await;
}

#[tokio::test]
async fn kotlin_shadowing_and_inherited_member_visibility() {
    check_case(Case {
        name: "Kotlin receiver precedence",
        files: vec![
            SourceFile {
                path: "Base.kt",
                source: "open class Base { protected fun save() {} }\n",
            },
            SourceFile {
                path: "Use.kt",
                source: r"fun save() {}
class Child : Base() { fun trigger() = save() }
class A { fun run() {} }
class B { fun run() {} }
val client = B()
class Job(client: A) {
    val result = client.run()
    fun use() = client.run()
}
class T { fun save() {} }
interface Writer { fun save() }
fun <T : Writer> generic(w: T) = w.save()
fun scoped(it: A, b: B) { b.let { it.run() }; it.run() }
fun publish() {}
interface Listener { fun onEvent() }
val globalListener = object : Listener { override fun onEvent() { publish() } }
fun notifyListener() = globalListener.onEvent()
class Host {
    fun publish() {}
    fun done() {}
    private val listener = object {
        fun publish() {}
        fun onEvent() { publish(); this.publish(); done() }
    }
    fun use() { listener.onEvent(); this.listener.onEvent() }
}
",
            },
        ],
        queries: vec![
            callees("Child::trigger", &["Base::save"]),
            callees("Job::result", &["A::run"]),
            callees("Job::use", &["B::run"]),
            callees("generic", &[]),
            callees("scoped", &["A::run"]),
            callees("globalListener", &[]),
            callees("globalListener::onEvent", &["publish"]),
            callees("notifyListener", &["globalListener::onEvent"]),
            callees(
                "Host::use",
                &["Host.listener::onEvent", "Host.listener::onEvent"],
            ),
            callees(
                "Host.listener::onEvent",
                &[
                    "Host.listener::publish",
                    "Host.listener::publish",
                    "Host::done",
                ],
            ),
        ],
    })
    .await;
}

#[tokio::test]
async fn kotlin_incremental_import_changes_match_rebuild() {
    let directory = tempfile::tempdir().expect("source workspace");
    let root = directory.path().canonicalize().expect("canonical root");
    let server = EmbeddingServer::start().expect("local embedding server");
    configure_remote_model(&root, server.address).expect("embedding configuration");
    fs::write(
        root.join("caller.kt"),
        "package app\nimport api.work as run\nfun invoke() = run()\n",
    )
    .expect("caller");
    fs::write(root.join("worker.kt"), "package api\nfun work() {}\n").expect("target");
    let resolved = [callees("invoke", &["work"])];
    let unresolved = [callees("invoke", &[])];
    check_indexed_queries(&root, true, "initial", &resolved).await;
    let other = root.join("other.kt");
    fs::write(&other, "package api\nfun work() {}\n").expect("add ambiguous target");
    check_indexed_queries(&root, false, "ambiguous refresh", &unresolved).await;
    check_indexed_queries(&root, true, "ambiguous rebuild", &unresolved).await;
    fs::remove_file(other).expect("remove duplicate");
    check_indexed_queries(&root, false, "recover", &resolved).await;
}

#[tokio::test]
async fn kotlin_incremental_property_removal_requeues_unchanged_callers() {
    let directory = tempfile::tempdir().expect("source workspace");
    let root = directory.path().canonicalize().expect("canonical root");
    let server = EmbeddingServer::start().expect("local embedding server");
    configure_remote_model(&root, server.address).expect("embedding configuration");
    fs::write(root.join("Types.kt"), "class A { fun run() {} }\n").expect("type");
    fs::write(root.join("Use.kt"), "fun use() = worker.run()\n").expect("caller");
    let binding = root.join("Binding.kt");
    fs::write(&binding, "val worker = A()\n").expect("property");
    let resolved = [callees("use", &["A::run"])];
    let unresolved = [callees("use", &[])];
    check_indexed_queries(&root, true, "initial", &resolved).await;
    fs::write(&binding, "val other = A()\n").expect("rename property");
    check_indexed_queries(&root, false, "rename", &unresolved).await;
    check_indexed_queries(&root, true, "rename rebuild", &unresolved).await;
    fs::write(&binding, "val worker = A()\n").expect("restore");
    check_indexed_queries(&root, false, "restore", &resolved).await;
    fs::remove_file(binding).expect("remove property");
    check_indexed_queries(&root, false, "delete", &unresolved).await;
    check_indexed_queries(&root, true, "delete rebuild", &unresolved).await;
}
