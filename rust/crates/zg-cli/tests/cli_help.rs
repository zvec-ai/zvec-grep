use std::process::{Command, Output};

fn zg(arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_zg"))
        .args(arguments)
        .output()
        .expect("zg should run")
}

fn stdout(arguments: &[&str]) -> String {
    let output = zg(arguments);
    assert!(
        output.status.success(),
        "zg {arguments:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("help output should be UTF-8")
}

#[test]
fn main_help_aliases_have_one_stable_surface() {
    let main = stdout(&[]);
    assert_eq!(main, stdout(&["-h"]));
    assert_eq!(main, stdout(&["--help"]));
    assert!(main.starts_with("zvec-grep "));
    assert!(main.contains("\n\nUsage:\n  zg <query> [options]\n"));
    assert!(main.contains("Run zg --help environment for all variables"));
    assert!(!main.contains("--compact"));
    assert!(main.contains("short"));
    assert!(!main.contains("--human"));
}

#[test]
fn command_help_and_topic_aliases_are_identical() {
    assert_eq!(stdout(&["--index", "--help"]), stdout(&["--help", "index"]));
    assert_eq!(
        stdout(&["--find-definition", "--help"]),
        stdout(&["--help", "find-definition"])
    );
    assert_eq!(stdout(&["-h", "search"]), stdout(&["--help", "search"]));
    assert_eq!(
        stdout(&["--help", "environment"]),
        stdout(&["--help", "env"])
    );
}

#[test]
fn every_documented_help_topic_is_available() {
    for topic in [
        "search",
        "find-definition",
        "callers",
        "callees",
        "index",
        "status",
        "config",
        "auth",
        "server",
        "install",
        "uninstall",
        "help",
        "models",
        "file-types",
        "environment",
        "env",
        "version",
    ] {
        let output = stdout(&["--help", topic]);
        assert!(output.starts_with("Usage:\n"), "missing usage for {topic}");
    }
}

#[test]
fn deepseek_help_lists_the_target_and_shared_home_override() {
    for topic in ["install", "uninstall"] {
        let help = stdout(&["--help", topic]);
        assert!(help.contains("|deepseek|") && help.contains("dsh"));
    }
    assert!(stdout(&["--help", "install"]).contains("cordis.patch.yml"));
    assert!(stdout(&["--help", "environment"]).contains("DSH_HOME"));
}

#[test]
fn auth_help_describes_workspace_and_command_permissions() {
    let help = stdout(&["--help", "auth"]);
    assert!(help.contains("zg --auth grant [root] --capability embedding --scope workspace\n"));
    assert!(help.contains("all remote embedding models and endpoints"));
    assert!(help.contains("images, including future watcher updates"));
    assert!(help.contains("--allow-remote"));
    assert!(!help.contains("--embedding") && !help.contains("--endpoint"));
}

#[test]
fn integration_help_documents_pi_and_its_configuration_directory() {
    for topic in ["install", "uninstall"] {
        let help = stdout(&["--help", topic]);
        assert!(help.contains("|pi|"));
        assert!(help.contains("|omp|"));
        assert!(help.contains("ohmypi"));
    }
    let install = stdout(&["--help", "install"]);
    assert!(install.contains("PI_CODING_AGENT_DIR"));
    assert!(install.contains("timeout in seconds"));
    assert!(install.contains("~/.omp/agent/mcp.json"));
    assert!(install.contains("milliseconds"));
    assert!(install.contains("zg --auth grant"));
    assert!(stdout(&["--help", "environment"]).contains("PI_CODING_AGENT_DIR"));
}

#[test]
fn integration_help_describes_kiro_profile_selection() {
    for topic in ["install", "uninstall"] {
        let help = stdout(&["--help", topic]);
        assert!(help.contains("|kiro|"));
        assert!(help.contains("KIRO_HOME"));
    }
    let install = stdout(&["--help", "install"]);
    assert!(install.contains("~/.kiro/settings/mcp.json"));
    assert!(install.contains("~/.kiro/steering/zvec-grep.md"));
    assert!(stdout(&["--help", "environment"]).contains("KIRO_HOME"));
}

#[test]
fn search_help_describes_preview_modes_and_stable_defaults() {
    let help = stdout(&["--help", "search"]);
    assert!(help.starts_with("Usage:\n  zg <query> [options]\n"));
    assert!(!help.contains("--compact"));
    assert!(help.contains("none|short|full|detail"));
    assert!(help.contains("--check-workspace"));
    assert!(help.contains("zg --rg --files [discovery-options] [path...]"));
    assert!(help.contains("-0/--null"));
    assert!(help.contains("zg --rg --help"));
    assert!(help.contains("--sort path"));
    assert!(help.contains("Recursive discovery skips workspace storage"));
    assert!(help.contains("Ripgrep treats .git as hidden"));
    assert!(help.contains("default: short"));
    assert!(help.contains("Image hits show one ranked path per line by default"));
    assert!(help.contains("--preview detail for image format and byte count"));
    assert!(!help.contains("--human"));
    assert!(!help.contains("zg query"));
}

#[test]
fn rg_help_is_provided_by_the_embedded_ripgrep() {
    let help = stdout(&["--rg", "--help"]);
    assert!(help.contains("ripgrep"));
    for flag in ["--json", "--pcre2", "--count-matches", "--type-list"] {
        assert!(help.contains(flag), "{flag}");
    }
    assert!(stdout(&["--rg", "--version"]).starts_with("ripgrep "));
}

#[test]
fn models_help_uses_the_rust_transformers_backend_name() {
    let help = stdout(&["--help", "models"]);
    assert!(help.contains("local/all-minilm-l6-v2"));
    for model in ["local/embeddinggemma-2", "qwen/qwen3-vl-embedding"] {
        assert!(
            help.lines()
                .any(|line| line.contains(model) && line.contains("text,image"))
        );
    }
    assert!(help.contains("555 MB of additional vision weights"));
    assert!(help.contains("  transformers\n"));
    assert!(!help.contains("transformers-js"));
}

#[test]
fn index_help_uses_root_paths_without_workspace_names() {
    let help = stdout(&["--index", "--help"]);
    assert!(help.contains("zg --index [root] --drop\n"));
    assert!(!help.contains("--yes"));
    assert!(help.contains("Dropping an index runs immediately without a confirmation prompt."));
    assert!(!help.contains("--name"));
    assert!(help.contains("identified by their root paths"));
    assert!(help.contains("Scan rules:"));
    assert!(help.contains("-t, --type <format>"));
    assert!(help.contains("-T, --type-not <format>"));
    assert!(help.contains("same file-name rules as indexed queries"));
    assert!(!help.contains("--category"));
}

#[test]
fn index_help_distinguishes_explicit_indexing_from_automatic_search_indexing() {
    let help = stdout(&["--help", "index"]);
    for option in [
        "text=<model|default>",
        "image=<model|default>",
        "--image[=auto|true|false]",
        "--image=false",
        "local/embeddinggemma-2",
    ] {
        assert!(help.contains(option), "{help}");
    }
    assert!(
        help.contains("workspace recommendation: local/potion-code-16m-v2"),
        "{help}"
    );
    assert!(help.contains("local/bekko-256-int8 for text"), "{help}");
    assert!(
        help.contains("file sizes capped at 64 KiB per file"),
        "{help}"
    );
    assert!(
        help.contains("Rebuilding a compatible index keeps saved"),
        "{help}"
    );
    assert!(
        help.contains("zg --index --rebuild with the options you want. It uses new-index defaults"),
        "{help}"
    );
    assert!(
        help.contains("Interactive searches prompt to select an embedding model"),
        "{help}"
    );
    assert!(
        help.contains("Remote models require data authorization"),
        "{help}"
    );
    assert!(
        help.contains("Non-interactive searches never create an index"),
        "{help}"
    );
}

#[test]
fn version_flags_print_the_same_nonempty_output() {
    let version = stdout(&["--version"]);
    assert!(!version.trim().is_empty());
    assert_eq!(stdout(&["-v"]), version);
}

#[test]
fn unknown_help_topics_including_old_query_alias_are_user_errors() {
    for topic in ["not-a-topic", "query"] {
        let output = zg(&["--help", topic]);
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(
            String::from_utf8(output.stderr).expect("error should be UTF-8"),
            format!("Error: Unknown help topic: {topic}\n")
        );
    }
}

#[test]
fn relationship_help_explains_persisted_edges_and_limit() {
    for command in ["callers", "callees"] {
        let help = stdout(&[&format!("--{command}"), "--help"]);
        assert_eq!(help, stdout(&["--help", command]));
        assert!(help.contains("--limit <N>"));
        assert!(help.contains("truncation notice"));
        assert!(help.contains("readable text"));
        assert!(help.contains("--color <auto|always|never>"));
        assert!(help.contains("does not refresh or build"));
    }
}
