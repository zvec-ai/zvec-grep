use std::{fs, net::TcpListener, path::Path, process::Command};

use serde_json::{Value, json};
use tempfile::TempDir;

fn zg() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_zg"));
    command
        .env_remove("DSH_HOME")
        .env_remove("KIRO_HOME")
        .env("ZVEC_GREP_INSTALL_SKIP_SERVER", "1")
        .env("NO_COLOR", "1");
    command
}

fn run_ok(command: &mut Command) -> String {
    let output = command.output().expect("run zg");
    assert!(
        output.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("utf8 stdout")
}

fn json(path: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(path).expect("read JSON")).expect("valid JSON")
}

fn omp_command(home: &Path, action: &str, target: &str) -> Command {
    let mut command = zg();
    command
        .args([action, "--target", target, "--yes"])
        .current_dir(home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("ZVEC_GREP_HOME", home.join("runtime"))
        .env("ZVEC_GREP_SERVER_URL", "http://127.0.0.1:9912/mcp")
        .env_remove("PI_CODING_AGENT_DIR")
        .env_remove("PI_CONFIG_DIR")
        .env_remove("PI_PROFILE")
        .env_remove("OMP_PROFILE");
    command
}

#[test]
fn omp_installs_native_tools_and_preserves_user_settings_across_transports() {
    let root = TempDir::new().expect("tempdir");
    let home = root.path();
    let agent = home.join(".omp/agent");
    let config = agent.join("mcp.json");
    let guidance = agent.join("AGENTS.md");
    fs::create_dir_all(&agent).expect("agent dir");
    let original = json!({
        "$schema": "https://example.test/mcp-schema.json",
        "disabledServers": ["other"],
        "mcpServers": {"other": {"command": "custom"}}
    });
    fs::write(&config, original.to_string()).expect("config");
    fs::write(&guidance, "# My instructions\n").expect("guidance");
    for name in ["omp", "ohmypi", "13"] {
        let output = run_ok(omp_command(home, "--install", name).args(["--mcp-toolset", "full"]));
        assert!(output.contains("Oh My Pi"));
        assert_eq!(
            json(&config)["mcpServers"]["zvec_grep"],
            json!({"command":"zg","args":["--server","--stdio","--mcp-toolset","full"],"enabled":true,"timeout":600_000})
        );
    }
    assert!(!home.join(".pi").exists());
    let rules = fs::read_to_string(&guidance).expect("guidance");
    assert_eq!(rules.matches("ZVEC_GREP_OMP_START").count(), 1);
    for tool in ["search", "rg", "callers", "callees"] {
        assert!(rules.contains(&format!("mcp__zvec_grep_{tool}")));
    }
    assert!(!rules.contains("mcp__zvec_grep__"));

    let mut custom = json(&config);
    custom["mcpServers"]["zvec_grep"]["enabled"] = json!(false);
    custom["mcpServers"]["zvec_grep"]["instructions"] = json!(false);
    fs::write(&config, custom.to_string()).expect("disable server");
    let http = || {
        let mut command = omp_command(home, "--install", "omp");
        command.args(["--mcp-transport", "http", "--mcp-tool-timeout", "41"]);
        command
    };
    run_ok(
        http()
            .args(["--mcp-token-env", "TEST_TOKEN"])
            .env_remove("TEST_TOKEN"),
    );
    let saved = json(&config);
    assert_eq!(
        saved["mcpServers"]["zvec_grep"],
        json!({"type":"http","url":"http://127.0.0.1:9912/mcp","enabled":false,
            "instructions":false,"timeout":41000,"headers":{"Authorization":"Bearer ${TEST_TOKEN}"}})
    );
    run_ok(&mut http());
    assert_eq!(json(&config), saved);
    run_ok(http().env("ZVEC_GREP_SERVER_URL", "http://127.0.0.1:9913/mcp"));
    assert!(
        json(&config)["mcpServers"]["zvec_grep"]
            .get("headers")
            .is_none()
    );
    for name in ["ohmypi", "omp"] {
        run_ok(&mut omp_command(home, "--uninstall", name));
        assert_eq!(json(&config), original);
        assert_eq!(
            fs::read_to_string(&guidance).expect("rules"),
            "# My instructions\n"
        );
    }
}

#[test]
fn invalid_omp_guidance_prevents_partial_updates_across_targets() {
    let root = TempDir::new().expect("tempdir");
    let home = root.path();
    let agent = home.join(".omp/agent");
    let guidance = agent.join("AGENTS.md");
    fs::create_dir_all(&agent).expect("agent dir");
    let broken = "User notes\n<!-- ZVEC_GREP_OMP_START -->\n";
    fs::write(&guidance, broken).expect("incomplete guidance");

    let output = omp_command(home, "--install", "kiro,omp")
        .output()
        .expect("run");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("Unpaired"));
    assert!(!home.join(".kiro").exists());
    assert!(!agent.join("mcp.json").exists());
    assert_eq!(fs::read_to_string(guidance).expect("user notes"), broken);
}

#[test]
fn omp_and_pi_cannot_claim_each_others_shared_agent_directory() {
    let root = TempDir::new().expect("tempdir");
    let home = root.path();
    let agent = home.join("shared");
    let command = |action, target| {
        let mut command = omp_command(home, action, target);
        command.env("PI_CODING_AGENT_DIR", &agent);
        command
    };
    let fail = |command: &mut Command| {
        let output = command.output().expect("zg");
        assert!(!output.status.success());
        String::from_utf8(output.stderr).expect("stderr")
    };
    assert!(fail(command("--install", "pi,omp").arg("--force")).contains("PI_CODING_AGENT_DIR"));
    assert!(!agent.exists());
    for (owner, other) in [("pi", "omp"), ("omp", "pi")] {
        run_ok(&mut command("--install", owner));
        let config = agent.join("mcp.json");
        let guidance = agent.join("AGENTS.md");
        let server = json(&config);
        let rules = fs::read(&guidance).expect("rules");
        assert!(fail(command("--install", other).arg("--force")).contains("--uninstall"));
        run_ok(&mut command("--uninstall", other));
        assert_eq!(json(&config), server);
        assert_eq!(fs::read(&guidance).expect("preserved"), rules);
        run_ok(&mut command("--uninstall", owner));
    }
}

#[test]
fn omp_preserves_unmanaged_servers_even_if_the_guidance_is_still_present() {
    let root = TempDir::new().expect("tempdir");
    let home = root.path();
    let agent = home.join(".omp/agent");
    let config = agent.join("mcp.json");
    fs::create_dir_all(&agent).expect("agent dir");
    let custom = json!({"mcpServers":{"zvec_grep":{
        "type":"http", "url":"http://127.0.0.1:9912/mcp", "headers":{"X-Custom":"preserve"}
    }}});
    fs::write(&config, custom.to_string()).expect("config");
    let install = || omp_command(home, "--install", "omp");
    let result = install().output().expect("conflict");
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("--force"));
    assert!(!agent.join("AGENTS.md").exists());
    run_ok(&mut omp_command(home, "--uninstall", "omp"));
    assert_eq!(json(&config), custom);
    run_ok(install().args(["--force", "--mcp-transport", "http"]));
    assert!(
        json(&config)["mcpServers"]["zvec_grep"]
            .get("headers")
            .is_none()
    );
    run_ok(&mut install());
    assert_eq!(
        json(&config)["mcpServers"]["zvec_grep"],
        json!({"command":"zg","args":["--server","--stdio"],"enabled":true,"timeout":600_000})
    );
    run_ok(
        install()
            .args(["--mcp-transport", "http"])
            .env("ZVEC_GREP_SERVER_URL", "http://127.0.0.1:9913/mcp"),
    );
    fs::write(&config, custom.to_string()).expect("user replaced server");
    run_ok(&mut omp_command(home, "--uninstall", "omp"));
    assert_eq!(json(&config), custom);
    assert!(
        fs::read_to_string(agent.join("AGENTS.md"))
            .expect("rules")
            .is_empty()
    );
}

#[test]
fn omp_detects_the_executable_and_respects_profile_precedence() {
    let root = TempDir::new().expect("tempdir");
    let home = root.path();
    let bin = home.join("bin");
    fs::create_dir_all(&bin).expect("bin");
    let executable = bin.join(if cfg!(windows) { "omp.cmd" } else { "omp" });
    fs::write(&executable, "unused fixture").expect("executable");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).expect("permissions");
    }
    let shared = home.join("custom");
    fs::create_dir(&shared).expect("existing agent dir");
    let output = run_ok(
        omp_command(home, "--install", "auto")
            .env("PI_CODING_AGENT_DIR", &shared)
            .env("PATH", bin)
            .env("PATHEXT", ".CMD;.EXE")
            .env("QODER_IDE_EXECUTABLE", home.join("missing"))
            .env("VSCODE_USER_DIR", home.join("missing-profile"))
            .env("GROK_HOME", home.join("missing-home")),
    );
    assert!(output.contains("Oh My Pi"));
    assert_eq!(
        json(&shared.join("mcp.json"))["mcpServers"]["zvec_grep"]["timeout"],
        600_000
    );
    let profile = |name: &str| {
        let mut command = omp_command(home, "--install", "omp");
        command
            .env("PI_CODING_AGENT_DIR", &shared)
            .env("PI_CONFIG_DIR", ".custom")
            .env("PI_PROFILE", "old")
            .env("OMP_PROFILE", name);
        command
    };
    run_ok(&mut profile("work"));
    assert!(home.join(".custom/profiles/work/agent/mcp.json").is_file());
    assert!(!home.join(".custom/profiles/old").exists());
    assert!(!profile("../bad").output().expect("zg").status.success());
    run_ok(profile("default").env(
        "PI_CODING_AGENT_DIR",
        home.join(".custom/profiles/old/agent"),
    ));
    assert!(home.join(".custom/agent/mcp.json").is_file());
    run_ok(profile("").env("PI_CODING_AGENT_DIR", "~/literal"));
    assert!(home.join("~/literal/mcp.json").is_file());
}

fn agent_command(home: &Path, action: &str, target: &str) -> Command {
    let mut command = zg();
    command
        .args([action, "--target", target, "--yes"])
        .current_dir(home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("ZVEC_GREP_HOME", home.join("runtime"))
        .env("ZVEC_GREP_SERVER_URL", "http://127.0.0.1:9912/mcp");
    command
}

#[test]
fn deepseek_installs_both_transports_and_restores_the_home_patch() {
    let temp = TempDir::new().expect("temporary home");
    let home = temp.path();
    let dir = home.join("custom");
    let config = dir.join("cordis.patch.yml");
    let guidance = dir.join("AGENTS.md");
    fs::create_dir(&dir).expect("custom home");
    let original = "\u{feff}# 设置\n- id: mcp-manager\n  config:\n    servers:\n      other: {transport: stdio, command: other}\n- id: custom\n  config: {value: !!js process.env.CUSTOM}\n";
    let rules = "\u{feff}# My rules\r\n";
    fs::write(&config, original).expect("patch");
    fs::write(&guidance, rules).expect("guidance");
    let run = |action, target| {
        let mut command = agent_command(home, action, target);
        command.env("DSH_HOME", "~/custom");
        command
    };
    for name in ["deepseek", "14", "deepseek-harness"] {
        let output = run_ok(run("--install", name).args(["--mcp-toolset", "full"]));
        assert!(output.contains("DeepSeek Harness"));
        let patch = fs::read_to_string(&config).expect("installed");
        assert_eq!(patch.matches("@deepseek-ai/dsh-mcp-client").count(), 1);
        assert!(
            patch
                .contains(r#""command":"zg","args":["--server","--stdio","--mcp-toolset","full"]"#)
        );
        assert!(patch.contains(r#""toolCallTimeoutMs":600000"#));
        assert!(patch.contains("!!js process.env.CUSTOM"));
    }
    let instructions = fs::read_to_string(&guidance).expect("instructions");
    assert_eq!(instructions.matches("ZVEC_GREP_START").count(), 1);
    assert!(instructions.contains("mcp__zvec_grep__zvec_grep_search"));
    run_ok(
        run("--install", "dsh")
            .env("TEST_TOKEN", "not-for-config")
            .args([
                "--mcp-transport",
                "http",
                "--mcp-tool-timeout",
                "17",
                "--mcp-token-env",
                "TEST_TOKEN",
            ]),
    );
    let http = fs::read_to_string(&config).expect("http");
    assert!(http.contains(r#""transport":"streamable-http","url":"http://127.0.0.1:9912/mcp""#));
    assert!(http.contains(r#""toolCallTimeoutMs":17000"#));
    assert!(http.contains("!!js") && http.contains("process.env.TEST_TOKEN"));
    assert!(!http.contains("not-for-config") && !http.contains("--stdio"));
    run_ok(&mut run("--install", "dsh"));
    let stdio = fs::read_to_string(&config).expect("stdio");
    assert!(!stdio.contains("TEST_TOKEN") && !stdio.contains("streamable-http"));
    for _ in 0..2 {
        run_ok(&mut run("--uninstall", "dsh"));
        assert_eq!(fs::read_to_string(&config).expect("patch"), original);
        assert_eq!(fs::read_to_string(&guidance).expect("rules"), rules);
    }
    assert!(!home.join(".dsh").exists());
}

#[test]
fn deepseek_reinstall_keeps_disabled_clients_and_same_endpoint_headers() {
    let temp = TempDir::new().expect("temporary home");
    let home = temp.path();
    let dir = home.join(".dsh");
    fs::create_dir(&dir).expect("config directory");
    let config = dir.join("cordis.patch.yml");
    let original = r"- insert:
    - id: zg-managed-mcp
      name: '@deepseek-ai/dsh-mcp-client'
      disabled: true
      config:
        serverName: zvec_grep
        transport: streamable-http
        url: http://127.0.0.1:9912/mcp
        toolCallTimeoutMs: 1000 # user note
        headers:
          X-Custom: !!js process.env.CUSTOM
";
    fs::write(&config, original).expect("patch");
    let mut http = agent_command(home, "--install", "deepseek");
    http.args(["--mcp-transport", "http"]);
    run_ok(&mut http);
    assert_eq!(
        fs::read_to_string(&config).expect("reinstall"),
        original.replace("1000", "600000")
    );
    http.args(["--mcp-token-env", "NEW_TOKEN"]);
    run_ok(&mut http);
    let with_token = fs::read_to_string(&config).expect("with token");
    assert!(with_token.contains("X-Custom: !!js process.env.CUSTOM"));
    assert!(
        with_token.contains("Authorization: !!js") && with_token.contains("process.env.NEW_TOKEN")
    );
    let mixed = with_token.replace("Authorization:", "aUThorization:");
    fs::write(&config, mixed.replace("NEW_TOKEN", "OLD_TOKEN")).expect("old token");
    run_ok(&mut http);
    assert_eq!(fs::read_to_string(&config).expect("rotated token"), mixed);
    run_ok(http.env("ZVEC_GREP_SERVER_URL", "http://127.0.0.1:9913/mcp"));
    let changed = fs::read_to_string(&config).expect("changed endpoint");
    assert!(changed.contains("disabled: true") && !changed.contains("X-Custom"));
    let oauth = original.replace(
        "        headers:",
        "        oauth: {credentialKey: mcp-client/zg}\n        headers:",
    );
    fs::write(&config, &oauth).expect("OAuth config");
    let error = http
        .env("ZVEC_GREP_SERVER_URL", "http://127.0.0.1:9912/mcp")
        .output()
        .expect("reject conflicting authentication");
    assert!(!error.status.success() && String::from_utf8_lossy(&error.stderr).contains("OAuth"));
    assert_eq!(fs::read_to_string(&config).expect("unchanged"), oauth);
}

#[test]
fn deepseek_inline_patch_separators_ignore_punctuation_in_comments() {
    let temp = TempDir::new().expect("temporary home");
    let home = temp.path();
    let dir = home.join(".dsh");
    fs::create_dir(&dir).expect("config directory");
    let config = dir.join("cordis.patch.yml");
    for original in ["[] # profiles [work]\n", "[ # note,\n {id: other}]\n"] {
        fs::write(&config, original).expect("patch");
        for _ in 0..2 {
            run_ok(&mut agent_command(home, "--install", "deepseek"));
        }
        run_ok(&mut agent_command(home, "--uninstall", "deepseek"));
        assert_eq!(fs::read_to_string(&config).expect("uninstalled"), original);
    }
}

#[test]
fn deepseek_rejects_invalid_or_conflicting_entries_without_touching_guidance() {
    let temp = TempDir::new().expect("temporary home");
    let home = temp.path();
    let dir = home.join(".dsh");
    let config = dir.join("cordis.patch.yml");
    let guidance = dir.join("AGENTS.md");
    fs::create_dir(&dir).expect("home");
    let foreign = "- insert:\n    - id: mine\n      name: '@deepseek-ai/dsh-mcp-client'\n      config: {serverName: zvec_grep, transport: stdio, command: custom}\n";
    for original in ["invalid: [", "not: a-list", foreign] {
        fs::write(&config, original).expect("patch");
        let result = agent_command(home, "--install", "deepseek")
            .output()
            .expect("install");
        assert!(!result.status.success());
        assert_eq!(fs::read_to_string(&config).expect("patch"), original);
        assert!(!guidance.exists());
    }
    run_ok(&mut agent_command(home, "--uninstall", "deepseek"));
    assert_eq!(fs::read_to_string(&config).expect("patch"), foreign);
    run_ok(agent_command(home, "--install", "deepseek").arg("--force"));
    assert!(
        !fs::read_to_string(&config)
            .expect("patch")
            .contains("custom")
    );
    run_ok(&mut agent_command(home, "--uninstall", "deepseek"));
    assert_eq!(fs::read_to_string(&config).expect("patch").trim(), "[]");
}

#[test]
fn deepseek_unpaired_guidance_blocks_changes_to_all_selected_profiles() {
    let temp = TempDir::new().expect("temporary home");
    let home = temp.path();
    let profile = home.join(".dsh");
    let guidance = profile.join("AGENTS.md");
    let config = profile.join("cordis.patch.yml");
    let other = home.join(".kiro/settings/mcp.json");
    let rules = "User rules\r\n<!-- ZVEC_GREP_START -->\r\n";
    fs::create_dir(&profile).expect("profile");
    for action in ["--install", "--uninstall"] {
        if action == "--uninstall" {
            fs::write(&guidance, "User rules\r\n").expect("valid rules");
            run_ok(&mut agent_command(home, "--install", "kiro,dsh"));
        }
        fs::write(&guidance, rules).expect("incomplete block");
        let original = fs::read(&config).ok();
        let previous = fs::read(&other).ok();
        let output = agent_command(home, action, "kiro,dsh")
            .output()
            .expect("run");
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("AGENTS.md"));
        assert_eq!(
            fs::read_to_string(&guidance).expect("unchanged rules"),
            rules
        );
        assert_eq!(fs::read(&config).ok(), original);
        assert_eq!(fs::read(&other).ok(), previous);
    }
}

#[test]
fn deepseek_auto_detects_the_launcher_and_then_the_default_home() {
    let temp = TempDir::new().expect("temporary home");
    let home = temp.path();
    let launcher = home.join(format!("dsh{}", std::env::consts::EXE_SUFFIX));
    fs::write(&launcher, "").expect("launcher");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&launcher, fs::Permissions::from_mode(0o755)).expect("permissions");
    }
    let auto = |action| {
        let mut command = agent_command(home, action, "auto");
        command
            .env("PATH", home)
            .env("PATHEXT", ".EXE")
            .env("DSH_HOME", "   ")
            .env("QODER_IDE_EXECUTABLE", home.join("missing"))
            .env("VSCODE_USER_DIR", home.join("vscode"))
            .env("GROK_HOME", home.join(".grok"))
            .env("PI_CODING_AGENT_DIR", home.join(".pi"));
        command
    };
    run_ok(&mut auto("--install"));
    let config = home.join(".dsh/cordis.patch.yml");
    assert!(
        fs::read_to_string(&config)
            .expect("installed")
            .contains("zvec_grep")
    );
    fs::remove_file(&launcher).expect("remove launcher");
    run_ok(&mut auto("--uninstall"));
    assert_eq!(fs::read_to_string(&config).expect("removed").trim(), "[]");
}

#[test]
fn kiro_manages_one_server_and_steering_block_across_aliases() {
    let temporary = TempDir::new().expect("tempdir");
    let home = temporary.path();
    let config = home.join(".kiro/settings/mcp.json");
    let guidance = home.join(".kiro/steering/zvec-grep.md");
    let original = json!({"mcpServers":{"other":{"command":"other"}},"custom":true});
    fs::create_dir_all(config.parent().expect("parent")).expect("settings");
    fs::create_dir_all(guidance.parent().expect("parent")).expect("steering");
    fs::write(&config, original.to_string()).expect("config");
    let rules = "---\ninclusion: always\n---\n# Local rules  \r\n";
    fs::write(&guidance, rules).expect("user rules");

    for target in ["kiro", "kiro-ide", "kiro-cli", "12"] {
        let output =
            run_ok(agent_command(home, "--install", target).args(["--mcp-toolset", "full"]));
        assert!(output.contains("✓ Kiro"));
        assert_eq!(
            json(&config)["mcpServers"]["zvec_grep"],
            json!({"command":"zg","args":["--server","--stdio","--mcp-toolset","full"],
                   "requestTimeout":600_000,"x-zvec-grep-managed":true})
        );
    }
    let installed = fs::read_to_string(&guidance).expect("installed rules");
    assert!(installed.starts_with(rules));
    assert_eq!(installed.matches("## zvec-grep\n").count(), 1);
    assert!(installed.contains("mcp_zvec_grep_zvec_grep_search"));
    for _ in 0..2 {
        run_ok(&mut agent_command(home, "--uninstall", "kiro"));
        assert_eq!(json(&config), original);
        assert_eq!(fs::read_to_string(&guidance).expect("rules"), rules);
    }
}

#[test]
fn kiro_scopes_authentication_and_tool_approvals_to_the_endpoint() {
    let temporary = TempDir::new().expect("tempdir");
    let home = temporary.path();
    let profile = home.join("work profile");
    let config = profile.join("settings/mcp.json");
    let command = |action| {
        let mut command = agent_command(home, action, "kiro");
        command.env("KIRO_HOME", &profile);
        command
    };
    let mut http = command("--install");
    http.args(["--mcp-transport", "http", "--mcp-tool-timeout", "61"]);
    run_ok(&mut http);
    assert!(!home.join(".kiro").exists());
    let mut custom = json(&config);
    let server = &mut custom["mcpServers"]["zvec_grep"];
    assert_eq!(server["url"], "http://127.0.0.1:9912/mcp");
    assert_eq!(server["requestTimeout"], 61_000);
    assert!(server.get("command").is_none());
    server["headers"] = json!({"authorization":"old","X-Project":"one"});
    server["env"] = json!({"PROJECT":"one"});
    server["oauth"] = json!({"clientId":"project-one"});
    server["oauthScopes"] = json!(["read"]);
    server["disabled"] = json!(true);
    server["autoApprove"] = json!(["zvec_grep_search"]);
    fs::write(&config, custom.to_string()).expect("custom settings");
    run_ok(&mut http);
    assert_eq!(json(&config), custom);
    run_ok(
        http.args(["--mcp-token-env", "TEST_TOKEN"])
            .env("TEST_TOKEN", "never-write-this"),
    );
    let rotated = &json(&config)["mcpServers"]["zvec_grep"];
    assert_eq!(rotated["env"], json!({"PROJECT":"one"}));
    assert_eq!(rotated["autoApprove"], json!(["zvec_grep_search"]));
    assert!(rotated.get("oauth").is_none());
    assert!(rotated.get("oauthScopes").is_none());
    assert_eq!(
        rotated["headers"],
        json!({"Authorization":"Bearer ${TEST_TOKEN}","X-Project":"one"})
    );
    fs::write(&config, custom.to_string()).expect("restore original authentication");
    run_ok(
        command("--install")
            .args(["--mcp-transport", "http"])
            .env("ZVEC_GREP_SERVER_URL", "https://example.test/mcp"),
    );
    let remote = &json(&config)["mcpServers"]["zvec_grep"];
    assert_eq!(remote["url"], "https://example.test/mcp");
    let endpoint_fields = ["headers", "env", "oauth", "oauthScopes", "autoApprove"];
    for field in endpoint_fields {
        assert!(remote.get(field).is_none(), "{field}");
    }
    fs::write(&config, custom.to_string()).expect("restore original authentication");
    run_ok(&mut command("--install"));
    let local = &json(&config)["mcpServers"]["zvec_grep"];
    assert_eq!(local["args"], json!(["--server", "--stdio"]));
    assert_eq!(local["disabled"], true);
    assert!(local.get("url").is_none());
    for field in endpoint_fields {
        assert!(local.get(field).is_none(), "{field}");
    }
    run_ok(&mut command("--uninstall"));
    assert!(json(&config).get("mcpServers").is_none());
    assert!(!profile.join("steering/zvec-grep.md").exists());
}

#[test]
fn kiro_does_not_transfer_wildcard_approvals_to_a_new_server() {
    let temporary = TempDir::new().expect("tempdir");
    let home = temporary.path();
    let config = home.join(".kiro/settings/mcp.json");
    let mut install = agent_command(home, "--install", "kiro");
    run_ok(&mut install);

    for url in ["https://one.test/mcp", "https://two.test/mcp"] {
        let mut settings = json(&config);
        let server = &mut settings["mcpServers"]["zvec_grep"];
        server["autoApprove"] = json!(["*"]);
        server["disabledTools"] = json!(["other_tool"]);
        fs::write(&config, settings.to_string()).expect("tool settings");
        run_ok(&mut install);
        assert_eq!(json(&config), settings);

        install = agent_command(home, "--install", "kiro");
        install
            .args(["--mcp-transport", "http"])
            .env("ZVEC_GREP_SERVER_URL", url);
        run_ok(&mut install);
        let updated = &json(&config)["mcpServers"]["zvec_grep"];
        assert_eq!(updated["url"], url);
        assert!(updated.get("autoApprove").is_none());
        assert_eq!(updated["disabledTools"], json!(["other_tool"]));
    }
}

#[test]
fn kiro_rejects_invalid_remote_endpoints_before_configuring_the_profile() {
    let temporary = TempDir::new().expect("tempdir");
    let home = temporary.path();
    for endpoint in [
        "invalid",
        "http://example.test/mcp",
        "https://user:password@example.test/mcp",
    ] {
        let output = agent_command(home, "--install", "cursor,kiro")
            .env("CURSOR_CONFIG_DIR", home.join(".cursor"))
            .args(["--mcp-transport", "http"])
            .env("ZVEC_GREP_SERVER_URL", endpoint)
            .output()
            .expect("run");
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("HTTPS"));
        assert!(!home.join(".cursor").exists());
        assert!(!home.join(".kiro").exists());
    }
}

#[test]
fn invalid_kiro_config_leaves_other_targets_and_user_guidance_untouched() {
    let temporary = TempDir::new().expect("tempdir");
    let home = temporary.path();
    let invalid = home.join(".kiro/settings/mcp.json");
    let config = home.join(".gemini/config/mcp_config.json");
    let rules = home.join(".gemini/AGENTS.md");
    fs::create_dir_all(invalid.parent().expect("parent")).expect("settings");
    fs::write(&invalid, "{invalid").expect("broken config");
    fs::create_dir_all(rules.parent().expect("parent")).expect("rules directory");
    fs::write(&rules, b"User instructions  \r\n").expect("user rules");

    for action in ["--install", "--uninstall"] {
        if action == "--uninstall" {
            run_ok(&mut agent_command(home, "--install", "agy"));
        }
        let original = fs::read(&rules).expect("original rules");
        let previous = fs::read(&config).ok();
        let output = agent_command(home, action, "agy,kiro")
            .output()
            .expect("run");
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("mcp.json"));
        assert_eq!(fs::read(&rules).expect("unchanged rules"), original);
        assert_eq!(fs::read(&config).ok(), previous);
        assert!(!home.join(".kiro/steering").exists());
    }
}

#[test]
fn kiro_rejects_a_conflicting_tool_namespace_even_with_force() {
    let temporary = TempDir::new().expect("tempdir");
    let home = temporary.path();
    let config = home.join(".kiro/settings/mcp.json");
    let original = r#"{"mcpServers":{"zvec-grep":{"command":"zg","args":["--server","--stdio"]}}}"#;
    fs::create_dir_all(config.parent().expect("parent")).expect("settings");
    fs::write(&config, original).expect("config");
    let output = agent_command(home, "--install", "kiro")
        .arg("--force")
        .output()
        .expect("run");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("zvec-grep"));
    assert_eq!(fs::read_to_string(&config).expect("config"), original);
    assert!(!home.join(".kiro/steering").exists());
}

#[test]
fn kiro_rejects_ambiguous_edits_and_respects_unmanaged_entries() {
    let temporary = TempDir::new().expect("tempdir");
    let home = temporary.path();
    let config = home.join(".kiro/settings/mcp.json");
    let guidance = home.join(".kiro/steering/zvec-grep.md");
    fs::create_dir_all(config.parent().expect("parent")).expect("settings");
    let foreign = r#"{"mcpServers":{"zvec_grep":{"command":"zg","args":["--server","--stdio"]}}}"#;
    fs::write(&config, foreign).expect("unmanaged server");
    let output = agent_command(home, "--install", "kiro")
        .output()
        .expect("run");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--force"));
    run_ok(&mut agent_command(home, "--uninstall", "kiro"));
    assert_eq!(fs::read_to_string(&config).expect("config"), foreign);
    assert!(!guidance.exists());
    run_ok(agent_command(home, "--install", "kiro").arg("--force"));
    let rules = fs::read(&guidance).expect("rules");
    for source in [
        "{invalid",
        r#"{"mcpServers":[]}"#,
        r#"{"mcpServers":{},"mcpServers":{}}"#,
        r#"{"mcpServers":{"zvec_grep":{},"zvec_grep":{"x-zvec-grep-managed":true}}}"#,
    ] {
        fs::write(&config, source).expect("invalid config");
        for action in ["--install", "--uninstall"] {
            let mut command = agent_command(home, action, "kiro");
            if action == "--install" {
                command.arg("--force");
            }
            assert!(!command.output().expect("run").status.success());
            assert_eq!(fs::read_to_string(&config).expect("config"), source);
            assert_eq!(fs::read(&guidance).expect("rules"), rules);
        }
    }
}

#[test]
fn antigravity_install_switches_transport_and_preserves_user_settings() {
    let temporary = TempDir::new().expect("tempdir");
    let home = temporary.path();
    let config = home.join(".gemini/config/mcp_config.json");
    let guidance = home.join(".gemini/AGENTS.md");
    fs::create_dir_all(config.parent().expect("config parent")).expect("config dir");
    let original = json!({"mcpServers":{"other":{"command":"other"}}});
    fs::write(&config, original.to_string()).expect("config");
    fs::write(&guidance, "# My rules\n").expect("guidance");
    let command = |action, target| {
        let mut command = zg();
        command
            .args([action, "--target", target, "--yes"])
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("ZVEC_GREP_HOME", home.join("runtime"))
            .env("ZVEC_GREP_SERVER_URL", "http://127.0.0.1:9912/mcp");
        command
    };
    for target in ["antigravity", "11"] {
        run_ok(command("--install", target).args(["--mcp-toolset", "full"]));
        assert_eq!(
            json(&config)["mcpServers"]["zvec_grep"],
            json!({"command":"zg", "args":["--server","--stdio","--mcp-toolset","full"], "timeoutSeconds":600, "x-zvec-grep-managed":true})
        );
    }
    let rules = fs::read_to_string(&guidance).expect("installed guidance");
    assert_eq!(rules.matches("ZVEC_GREP_AGY_START").count(), 1);
    assert!(rules.contains("call_mcp_tool"));
    let mut custom = json(&config);
    custom["mcpServers"]["zvec_grep"]["disabled"] = json!(true);
    fs::write(&config, custom.to_string()).expect("custom settings");
    run_ok(command("--install", "agy").args([
        "--mcp-transport",
        "http",
        "--mcp-tool-timeout",
        "61",
    ]));
    assert_eq!(
        json(&config)["mcpServers"]["zvec_grep"],
        json!({"serverUrl":"http://127.0.0.1:9912/mcp","timeoutSeconds":61,"disabled":true,"x-zvec-grep-managed":true})
    );
    let mut customized = json(&config);
    customized["mcpServers"]["zvec_grep"]["headers"] = json!({"Authorization":"test credential"});
    fs::write(&config, customized.to_string()).expect("custom header");
    let mut http = command("--install", "agy");
    http.args(["--mcp-transport", "http", "--mcp-tool-timeout", "61"]);
    run_ok(&mut http);
    assert_eq!(json(&config), customized);
    run_ok(http.env("ZVEC_GREP_SERVER_URL", "http://127.0.0.1:9913/mcp"));
    let switched = json(&config);
    assert_eq!(
        switched["mcpServers"]["zvec_grep"]["serverUrl"],
        "http://127.0.0.1:9913/mcp"
    );
    assert!(switched["mcpServers"]["zvec_grep"].get("headers").is_none());
    for _ in 0..2 {
        run_ok(command("--uninstall", "antigravity").env_remove("ZVEC_GREP_SERVER_URL"));
        assert_eq!(json(&config), original);
        assert_eq!(
            fs::read_to_string(&guidance).expect("rules").trim(),
            "# My rules"
        );
    }
    let foreign = json!({"mcpServers":{"zvec_grep":{"serverUrl":"http://127.0.0.1:9912/mcp","disabled":true,"headers":{"X-Test":"user"}}}});
    fs::write(&config, foreign.to_string()).expect("foreign server");
    let result = command("--install", "antigravity")
        .output()
        .expect("run zg");
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("--force"));
    run_ok(&mut command("--uninstall", "antigravity"));
    assert_eq!(json(&config), foreign);
    run_ok(command("--install", "antigravity").arg("--force"));
    assert_eq!(json(&config)["mcpServers"]["zvec_grep"]["command"], "zg");
}

#[test]
fn antigravity_edits_commented_config_in_place() {
    let temporary = TempDir::new().expect("tempdir");
    let home = temporary.path();
    let config = home.join(".gemini/config/mcp_config.json");
    fs::create_dir_all(config.parent().expect("parent")).expect("config dir");
    let other = r#""other": {"command": "other", /* user settings */},"#;
    let header = "\u{feff}{\n  // my servers\n";
    fs::write(
        &config,
        format!("{header}  \"mcpServers\": {{\n    {other}\n  }},\n}}\n"),
    )
    .expect("config");
    let command = |action| {
        let mut command = zg();
        command
            .args([action, "--target", "agy", "--yes"])
            .env("HOME", home)
            .env("USERPROFILE", home);
        command
    };
    run_ok(&mut command("--install"));
    let installed = fs::read_to_string(&config).expect("installed");
    assert!(installed.starts_with(header) && installed.contains(other));
    let annotated = installed.replace("\"timeoutSeconds\"", "/* my timeout */ \"timeoutSeconds\"");
    assert_ne!(annotated, installed);
    fs::write(&config, annotated).expect("annotated config");
    let mut update = command("--install");
    update.args(["--mcp-tool-timeout", "61"]);
    run_ok(&mut update);
    let updated = fs::read_to_string(&config).expect("updated");
    assert!(updated.contains("/* my timeout */ \"timeoutSeconds\": 61"));
    run_ok(&mut update);
    assert_eq!(fs::read_to_string(&config).expect("reinstalled"), updated);
    run_ok(&mut command("--uninstall"));
    let remaining = fs::read_to_string(&config).expect("uninstalled");
    assert!(remaining.starts_with(header) && remaining.contains(other));
    assert!(!remaining.contains("\"zvec_grep\""));
    run_ok(&mut command("--uninstall"));
    assert_eq!(
        fs::read_to_string(&config).expect("uninstalled again"),
        remaining
    );
}

#[test]
fn antigravity_rejects_ambiguous_config_edits_without_changing_either_file() {
    let temporary = TempDir::new().expect("tempdir");
    let home = temporary.path();
    let config = home.join(".gemini/config/mcp_config.json");
    fs::create_dir_all(config.parent().expect("parent")).expect("config dir");
    let rules = home.join(".gemini/AGENTS.md");
    let guidance = "<!-- ZVEC_GREP_AGY_START -->\nold instructions\n<!-- ZVEC_GREP_AGY_END -->\n";
    fs::write(&rules, guidance).expect("guidance");
    for (action, source, key) in [
        (
            "--install",
            r#"{"mcpServers":{"zvec_grep":{"x-zvec-grep-managed":true,"serverUrl":"http://localhost:8881/mcp","headers":{},"headers":{"Authorization":"old token"}}}}"#,
            "headers",
        ),
        (
            "--uninstall",
            r#"{"mcpServers":{"other":{},"zvec_grep":{"command":"handwritten"},"zvec_grep":{"x-zvec-grep-managed":true}}}"#,
            "zvec_grep",
        ),
        (
            "--uninstall",
            r#"{"mcpServers":{"zvec_grep":{"x-zvec-grep-managed":true},"zvec_grep":{"command":"handwritten"}}}"#,
            "zvec_grep",
        ),
        (
            "--uninstall",
            r#"{"mcpServers":{"other":{}},"mcpServers":{"zvec_grep":{"x-zvec-grep-managed":true}}}"#,
            "mcpServers",
        ),
    ] {
        fs::write(&config, source).expect("config");
        let mut command = zg();
        command
            .args([action, "--target", "agy", "--yes"])
            .env("HOME", home)
            .env("USERPROFILE", home);
        if action == "--install" {
            command
                .args(["--mcp-transport", "http"])
                .env("ZVEC_GREP_SERVER_URL", "http://localhost:8882/mcp");
        }
        let output = command.output().expect("run");
        assert!(!output.status.success());
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains(&format!("duplicate property \"{key}\""))
        );
        assert_eq!(
            fs::read_to_string(&config).expect("config after error"),
            source
        );
        assert_eq!(
            fs::read_to_string(&rules).expect("rules after error"),
            guidance
        );
    }
}

#[test]
fn auto_detects_cli_and_ide_launchers_before_config_exists() {
    for (name, relative_path) in [
        ("agy-ide", ".gemini/config/mcp_config.json"),
        ("antigravity-ide", ".gemini/config/mcp_config.json"),
        ("kiro", ".kiro/settings/mcp.json"),
        ("kiro-cli", ".kiro/settings/mcp.json"),
    ] {
        let temporary = TempDir::new().expect("tempdir");
        let home = temporary.path();
        let bin = home.join("bin");
        fs::create_dir(&bin).expect("bin");
        let launcher = bin.join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
        fs::write(&launcher, "").expect("launcher");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&launcher, fs::Permissions::from_mode(0o755)).expect("permissions");
        }
        let config = home.join(relative_path);
        assert!(!config.exists());
        run_ok(
            zg().args(["--install", "--yes"])
                .env("HOME", home)
                .env("USERPROFILE", home)
                .env("PATH", &bin)
                .env("PATHEXT", ".EXE")
                .env("QODER_IDE_EXECUTABLE", bin.join("qoder-ide"))
                .env("GROK_HOME", home.join(".grok"))
                .env("PI_CODING_AGENT_DIR", home.join(".pi"))
                .env("VSCODE_USER_DIR", home.join("vscode"))
                .env("ZVEC_GREP_HOME", home.join("runtime")),
        );
        assert_eq!(
            json(&config)["mcpServers"]["zvec_grep"]["command"],
            "zg",
            "{name}"
        );
    }
}

#[test]
fn antigravity_uninstall_preserves_unmarked_rules_and_rolls_back_on_config_failure() {
    let temporary = TempDir::new().expect("tempdir");
    let home = temporary.path();
    let config = home.join(".gemini/config/mcp_config.json");
    let rules = home.join(".gemini/AGENTS.md");
    fs::create_dir_all(config.parent().expect("parent")).expect("config dir");
    let user_rules = b"\xef\xbb\xbfMy rules  \r\n\r\n<!-- ZVEC_GREP_START -->\r\nOther client instructions\r\n<!-- ZVEC_GREP_END -->\r\n";
    fs::write(&rules, user_rules).expect("user rules");
    let mut uninstall = zg();
    uninstall
        .args(["--uninstall", "--target", "agy", "--yes"])
        .env("HOME", home)
        .env("USERPROFILE", home);
    run_ok(&mut uninstall);
    assert_eq!(fs::read(&rules).expect("unmarked rules"), user_rules);
    run_ok(
        zg().args(["--install", "--target", "agy", "--yes"])
            .env("HOME", home)
            .env("USERPROFILE", home),
    );
    let before = fs::read(&rules).expect("managed rules");
    assert!(before.ends_with(b"Other client instructions\r\n<!-- ZVEC_GREP_END -->\r\n"));
    let installed = fs::read(&config).expect("managed config");
    fs::write(&config, "{invalid").expect("broken config");
    assert!(!uninstall.output().expect("run zg").status.success());
    assert_eq!(fs::read(&rules).expect("restored rules"), before);
    assert_eq!(
        fs::read_to_string(&config).expect("original config"),
        "{invalid"
    );
    fs::write(&config, installed).expect("repair config");
    run_ok(&mut uninstall);
    assert_eq!(fs::read(&rules).expect("uninstalled rules"), user_rules);
}

#[test]
fn antigravity_rejects_http_token_env_before_modifying_any_target() {
    let temporary = TempDir::new().expect("tempdir");
    let home = temporary.path();
    let output = zg()
        .args([
            "--install",
            "--target",
            "cursor,agy",
            "--yes",
            "--mcp-transport",
            "http",
            "--mcp-token-env",
            "TEST_TOKEN",
        ])
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("CURSOR_CONFIG_DIR", home.join(".cursor"))
        .output()
        .expect("run zg");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("does not support --mcp-token-env"));
    assert!(!home.join(".cursor/mcp.json").exists());
    assert!(!home.join(".gemini/config/mcp_config.json").exists());
}

#[test]
fn codex_install_and_uninstall_preserve_user_files() {
    let temporary = TempDir::new().expect("tempdir");
    let home = temporary.path().join(".codex");
    fs::create_dir_all(&home).expect("mkdir");
    fs::write(
        home.join("config.toml"),
        "[mcp_servers.other]\ncommand = \"other\"\n# ZVEC_GREP_END\n",
    )
    .expect("config");
    fs::write(home.join("AGENTS.md"), "# Existing instructions\n").expect("guidance");

    let stdout = run_ok(
        zg().args(["--install", "--target", "codex", "--yes"])
            .env("CODEX_HOME", &home),
    );
    assert!(stdout.contains("Installing integrations"));
    let installed = fs::read_to_string(home.join("config.toml")).expect("installed");
    assert!(installed.contains("[mcp_servers.other]"));
    assert!(installed.contains("command = \"zg\""));
    assert!(installed.contains("args = [\"--server\", \"--stdio\"]"));
    assert_eq!(installed.matches("# ZVEC_GREP_START").count(), 1);

    run_ok(
        zg().args(["--uninstall", "--target", "codex", "--yes"])
            .env("CODEX_HOME", &home),
    );
    let config = fs::read_to_string(home.join("config.toml")).expect("uninstalled");
    let guidance = fs::read_to_string(home.join("AGENTS.md")).expect("guidance");
    assert!(config.contains("[mcp_servers.other]"));
    assert!(!config.contains("ZVEC_GREP"));
    assert!(guidance.contains("# Existing instructions"));
    assert!(!guidance.contains("ZVEC_GREP"));
}

#[test]
fn codex_http_install_rejects_invalid_global_config_before_writing() {
    let temporary = TempDir::new().expect("tempdir");
    let home = temporary.path().join("home");
    let codex_home = temporary.path().join("codex");
    fs::create_dir_all(home.join(".zvec-grep")).expect("config dir");
    fs::create_dir_all(&codex_home).expect("codex dir");
    fs::write(
        home.join(".zvec-grep/config.json"),
        "{\"version\":1,\"server\":{\"host\":\"0.0.0.0\"}}\n",
    )
    .expect("global config");
    let config_path = codex_home.join("config.toml");
    let existing = "[mcp_servers.other]\ncommand = \"other\"\n";
    fs::write(&config_path, existing).expect("codex config");

    let output = zg()
        .args([
            "--install",
            "--target",
            "codex",
            "--mcp-transport",
            "http",
            "--yes",
        ])
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("CODEX_HOME", &codex_home)
        .env_remove("ZVEC_GREP_SERVER_URL")
        .output()
        .expect("run zg");

    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("Server listen host must be loopback"),
        "stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fs::read_to_string(&config_path).expect("codex config"),
        existing
    );
    assert!(!codex_home.join("AGENTS.md").exists());
}

#[test]
fn context_warning_is_only_shown_after_guidance_is_installed() {
    let temporary = TempDir::new().expect("tempdir");
    let home = temporary.path();
    let settings = home.join("settings.json");
    let original = r#"{"context":{"fileName":"custom.md"}}"#;
    fs::write(&settings, original).expect("settings");
    fs::write(home.join("QWEN.md"), [0xff]).expect("invalid guidance");
    let mut command = zg();
    command
        .args(["--install", "--target", "qwen", "--yes"])
        .env("QWEN_HOME", home);
    let failed = command.output().expect("run");
    assert!(!failed.status.success());
    assert!(!String::from_utf8_lossy(&failed.stderr).contains("context.fileName"));
    assert_eq!(fs::read_to_string(settings).expect("settings"), original);
    fs::write(home.join("QWEN.md"), "user notes").expect("guidance");
    let installed = command.output().expect("run");
    assert!(installed.status.success());
    assert!(String::from_utf8_lossy(&installed.stderr).contains("context.fileName"));
}

#[test]
fn qwen_jsonc_install_is_comment_preserving_and_idempotent() {
    let temporary = TempDir::new().expect("tempdir");
    let home = temporary.path().join(".qwen");
    fs::create_dir_all(&home).expect("mkdir");
    let path = home.join("settings.json");
    fs::write(
        &path,
        "{\n  // Keep theme.\n  \"theme\": \"dark\",\n  /* Keep server. */\n  \"mcpServers\": {\n    \"other\": { \"httpUrl\": \"https://example.test/mcp\" }\n  }\n}\n",
    )
    .expect("settings");

    run_ok(
        zg().args([
            "--install",
            "--target",
            "qwen",
            "--mcp-toolset",
            "full",
            "--yes",
        ])
        .env("QWEN_HOME", &home),
    );
    let first = fs::read_to_string(&path).expect("installed");
    assert!(first.contains("// Keep theme."));
    assert!(first.contains("/* Keep server. */"));
    assert_eq!(
        jsonc(&first)["mcpServers"]["zvec_grep"]["args"],
        serde_json::json!(["--server", "--stdio", "--mcp-toolset", "full"])
    );
    run_ok(
        zg().args([
            "--install",
            "--target",
            "qwen",
            "--mcp-toolset",
            "full",
            "--yes",
        ])
        .env("QWEN_HOME", &home),
    );
    assert_eq!(fs::read_to_string(&path).expect("second install"), first);

    run_ok(
        zg().args(["--uninstall", "--target", "qwen", "--yes"])
            .env("QWEN_HOME", &home),
    );
    let removed = fs::read_to_string(&path).expect("removed");
    assert!(removed.contains("// Keep theme."));
    assert!(jsonc(&removed)["mcpServers"].get("zvec_grep").is_none());
    assert_eq!(jsonc(&removed)["theme"], "dark");
}

#[test]
fn cursor_jsonc_install_and_uninstall_preserve_comments_and_user_settings() {
    for transport in ["stdio", "http"] {
        let temporary = TempDir::new().expect("tempdir");
        let home = temporary.path().join("cursor");
        fs::create_dir_all(&home).expect("mkdir");
        let path = home.join("mcp.json");
        let source = r#"{
  // Keep user settings.
  "note": "literal // and /* comments */",
  "mcpServers": {
    /* Keep other server. */
    "other": {"url": "https://example.test/mcp"}
  }
}
"#;
        fs::write(&path, source).expect("config");
        let command = |action| {
            let mut command = zg();
            command
                .args([action, "--target", "cursor", "--yes"])
                .env("CURSOR_CONFIG_DIR", &home)
                .env("ZVEC_GREP_HOME", temporary.path().join(".zvec-grep"))
                .env("ZVEC_GREP_SERVER_URL", "http://127.0.0.1:7999/mcp");
            command
        };
        let install = || {
            let mut command = command("--install");
            command.args(["--mcp-transport", transport, "--mcp-toolset", "full"]);
            if transport == "http" {
                command.args(["--mcp-token-env", "TOKEN"]);
            }
            command
        };

        run_ok(&mut install());
        let installed = fs::read_to_string(&path).expect("installed");
        let server = &jsonc(&installed)["mcpServers"]["zvec_grep"];
        if transport == "stdio" {
            assert_eq!(server["command"], "zg");
            assert_eq!(
                server["args"],
                serde_json::json!(["--server", "--stdio", "--mcp-toolset", "full"])
            );
        } else {
            assert_eq!(server["url"], "http://127.0.0.1:7999/mcp");
            assert_eq!(server["headers"]["Authorization"], "Bearer ${TOKEN}");
        }
        run_ok(&mut install());
        assert_eq!(fs::read_to_string(&path).expect("reinstalled"), installed);

        run_ok(&mut command("--uninstall"));
        let removed = fs::read_to_string(&path).expect("uninstalled");
        assert_eq!(jsonc(&removed), jsonc(source));
        for line in source.lines().filter(|line| {
            line.contains("Keep") || line.contains("\"note\"") || line.contains("\"other\"")
        }) {
            assert!(installed.contains(line));
            assert!(removed.contains(line));
        }
    }
}

#[test]
fn cursor_jsonc_install_and_uninstall_preserve_adjacent_scalar_comments() {
    for scalar in ["true", "42"] {
        for comment in ["//keep\n", "/* keep user setting */"] {
            for source in [
                format!("{{\"custom\":{scalar}{comment}}}\n"),
                format!(
                    "{{\"mcpServers\":{{\"other\":{{\"command\":\"other\",\"custom\":{scalar}{comment}}}}}}}\n"
                ),
            ] {
                let temporary = TempDir::new().expect("tempdir");
                let home = temporary.path().join("cursor");
                fs::create_dir_all(&home).expect("mkdir");
                let path = home.join("mcp.json");
                fs::write(&path, &source).expect("config");
                let original = jsonc(&source);
                let command = |action| {
                    let mut command = zg();
                    command
                        .args([action, "--target", "cursor", "--yes"])
                        .env("CURSOR_CONFIG_DIR", &home);
                    command
                };

                run_ok(&mut command("--install"));
                let installed = fs::read_to_string(&path).expect("installed");
                assert!(installed.contains(comment), "{installed}");
                let mut expected = original.clone();
                if expected.get("mcpServers").is_none() {
                    expected["mcpServers"] = serde_json::json!({});
                }
                expected["mcpServers"]["zvec_grep"] =
                    serde_json::json!({"command": "zg", "args": ["--server", "--stdio"]});
                assert_eq!(jsonc(&installed), expected);

                run_ok(&mut command("--uninstall"));
                let removed = fs::read_to_string(&path).expect("uninstalled");
                assert!(removed.contains(comment), "{removed}");
                let mut expected = original;
                if expected.get("mcpServers").is_none() {
                    expected["mcpServers"] = serde_json::json!({});
                }
                assert_eq!(jsonc(&removed), expected);
            }
        }
    }
}

#[test]
fn qoder_manages_owned_permissions_and_both_clients() {
    let temporary = TempDir::new().expect("tempdir");
    let home = temporary.path().join(".qoder");
    let ide = home.join("mcp.json");
    fs::create_dir_all(&home).expect("mkdir");
    fs::write(
        home.join("settings.json"),
        "{\n  // policy\n  \"permissions\": {\n    \"allow\": [\"Bash(git status)\"]\n  }\n}\n",
    )
    .expect("settings");

    run_ok(
        zg().args(["--install", "--target", "qoder", "--yes"])
            .env("QODER_CONFIG_DIR", &home)
            .env("QODER_IDE_MCP_PATH", &ide),
    );
    let settings = fs::read_to_string(home.join("settings.json")).expect("settings");
    let parsed = jsonc(&settings);
    assert!(settings.contains("// policy"));
    assert!(
        parsed["permissions"]["allow"]
            .as_array()
            .expect("allow")
            .iter()
            .any(|rule| rule == "mcp__zvec_grep__zvec_grep_search")
    );
    for tool in [
        "zvec_grep_callers",
        "zvec_grep_callees",
        "zvec_grep_find_definition",
    ] {
        assert!(
            parsed["permissions"]["allow"]
                .as_array()
                .expect("allow")
                .iter()
                .any(|rule| rule == &format!("mcp__zvec_grep__{tool}"))
        );
        assert!(
            parsed["mcpServers"]["zvec_grep"]["alwaysAllow"]
                .as_array()
                .expect("alwaysAllow")
                .iter()
                .any(|rule| rule == tool)
        );
    }
    assert_eq!(parsed["mcpServers"]["zvec_grep"]["trust"], true);
    assert!(
        json(&ide)["mcpServers"]["zvec_grep"]["command"]
            .as_str()
            .is_some_and(|command| Path::new(command).is_absolute())
    );

    run_ok(
        zg().args(["--uninstall", "--target", "qoder", "--yes"])
            .env("QODER_CONFIG_DIR", &home)
            .env("QODER_IDE_MCP_PATH", &ide),
    );
    let removed = jsonc(&fs::read_to_string(home.join("settings.json")).expect("removed"));
    assert_eq!(
        removed["permissions"]["allow"],
        serde_json::json!(["Bash(git status)"])
    );
    assert!(removed["mcpServers"].get("zvec_grep").is_none());
    assert!(json(&ide).get("mcpServers").is_none());
}

#[test]
fn qoder_trims_ide_environment_paths() {
    let temporary = TempDir::new().expect("tempdir");
    let home = temporary.path().join(".qoder");
    let ide = home.join("mcp.json");
    let executable = temporary.path().join("Qoder IDE");
    let empty_path = temporary.path().join("empty-bin");
    fs::create_dir_all(&empty_path).expect("mkdir");
    fs::write(&executable, "#!/bin/sh\n").expect("executable");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(&executable).expect("metadata").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&executable, permissions).expect("permissions");
    }

    let stdout = run_ok(
        zg().args(["--install", "--yes"])
            .env("PATH", &empty_path)
            .env("HOME", temporary.path())
            .env("USERPROFILE", temporary.path())
            .env("QODER_CONFIG_DIR", &home)
            .env(
                "QODER_IDE_EXECUTABLE",
                format!("  {}  ", executable.display()),
            )
            .env("QODER_IDE_MCP_PATH", format!("  {}  ", ide.display())),
    );

    assert!(stdout.contains("Qoder"));
    assert!(home.join("settings.json").is_file());
    assert!(ide.is_file());
}

#[test]
fn qoder_force_drops_unmanaged_always_allow_tools() {
    let temporary = TempDir::new().expect("tempdir");
    let home = temporary.path().join(".qoder");
    let settings = home.join("settings.json");
    let ide = home.join("mcp.json");
    fs::create_dir_all(&home).expect("mkdir");
    fs::write(
        &settings,
        serde_json::to_string_pretty(&serde_json::json!({
            "mcpServers": {
                "zvec_grep": {
                    "type": "http",
                    "url": "https://example.test/user-owned-mcp",
                    "alwaysAllow": ["user_tool", "zvec_grep_search"]
                }
            },
            "permissions": {
                "allow": ["mcp__zvec_grep__zvec_grep_search", "mcp__zvec_grep__zvec_grep_find_definition"]
            }
        }))
        .expect("serialize"),
    )
    .expect("settings");

    run_ok(
        zg().args(["--install", "--target", "qoder", "--yes", "--force"])
            .env("QODER_CONFIG_DIR", &home)
            .env("QODER_IDE_MCP_PATH", &ide),
    );

    let installed = json(&settings);
    assert_eq!(
        installed["mcpServers"]["zvec_grep"]["alwaysAllow"],
        serde_json::json!([
            "zvec_grep_search",
            "zvec_grep_rg",
            "zvec_grep_callers",
            "zvec_grep_callees",
            "zvec_grep_find_definition"
        ])
    );
    run_ok(
        zg().args(["--uninstall", "--target", "qoder", "--yes"])
            .env("QODER_CONFIG_DIR", &home)
            .env("QODER_IDE_MCP_PATH", &ide),
    );
    assert_eq!(
        json(&settings)["permissions"]["allow"],
        serde_json::json!([
            "mcp__zvec_grep__zvec_grep_search",
            "mcp__zvec_grep__zvec_grep_find_definition"
        ])
    );
}

#[test]
fn http_token_requires_an_explicit_http_transport() {
    let output = zg()
        .args([
            "--install",
            "--target",
            "codex",
            "--mcp-token-env",
            "TOKEN",
            "--yes",
        ])
        .output()
        .expect("run zg");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("requires --mcp-transport http"));
}

#[test]
fn claude_opencode_and_cursor_match_the_typescript_shapes() {
    let temporary = TempDir::new().expect("tempdir");
    let claude = temporary.path().join("claude");
    let opencode = temporary.path().join("opencode.json");
    let cursor = temporary.path().join("cursor");
    fs::create_dir_all(&claude).expect("claude dir");
    fs::write(
        claude.join(".claude.json"),
        "{\"theme\":\"dark\",\"mcpServers\":{\"other\":{\"url\":\"https://example.test\"}}}\n",
    )
    .expect("claude config");
    fs::write(
        claude.join("settings.json"),
        "{\"permissions\":{\"allow\":[\"Bash(git status)\"],\"deny\":[\"Bash(rm *)\"]}}\n",
    )
    .expect("claude settings");
    fs::write(
        &opencode,
        "{\"model\":\"custom/model\",\"mcp\":{\"other\":{\"type\":\"remote\",\"url\":\"https://example.test\"}}}\n",
    )
    .expect("opencode config");

    run_ok(
        zg().args(["--install", "--target", "claude", "--yes"])
            .env("CLAUDE_CONFIG_DIR", &claude),
    );
    run_ok(
        zg().args([
            "--install",
            "--target",
            "opencode",
            "--mcp-transport",
            "http",
            "--mcp-token-env",
            "TOKEN",
            "--yes",
        ])
        .env("OPENCODE_CONFIG", &opencode),
    );
    run_ok(
        zg().args([
            "--install",
            "--target",
            "cursor",
            "--mcp-transport",
            "http",
            "--mcp-token-env",
            "TOKEN",
            "--yes",
        ])
        .env("CURSOR_CONFIG_DIR", &cursor),
    );

    let claude_mcp = json(&claude.join(".claude.json"));
    assert_eq!(claude_mcp["theme"], "dark");
    assert_eq!(claude_mcp["mcpServers"]["zvec_grep"]["command"], "zg");
    let claude_settings = json(&claude.join("settings.json"));
    assert!(
        claude_settings["permissions"]["allow"]
            .as_array()
            .expect("allow")
            .iter()
            .any(|rule| rule == "mcp__zvec_grep__*")
    );
    assert_eq!(
        claude_settings["permissions"]["deny"],
        serde_json::json!(["Bash(rm *)"])
    );
    let guidance =
        fs::read_to_string(temporary.path().join("AGENTS.md")).expect("OpenCode guidance");
    assert!(guidance.contains("Use `zvec_grep_zvec_grep_find_definition`"));
    assert!(
        guidance.contains("use `zvec_grep_zvec_grep_callers` or `zvec_grep_zvec_grep_callees`")
    );
    assert_eq!(
        json(&opencode)["mcp"]["zvec_grep"]["headers"]["Authorization"],
        "Bearer {env:TOKEN}"
    );
    assert_eq!(
        json(&cursor.join("mcp.json"))["mcpServers"]["zvec_grep"]["headers"]["Authorization"],
        "Bearer ${TOKEN}"
    );

    run_ok(
        zg().args(["--uninstall", "--target", "claude", "--yes"])
            .env("CLAUDE_CONFIG_DIR", &claude),
    );
    run_ok(
        zg().args(["--uninstall", "--target", "opencode", "--yes"])
            .env("OPENCODE_CONFIG", &opencode),
    );
    run_ok(
        zg().args(["--uninstall", "--target", "cursor", "--yes"])
            .env("CURSOR_CONFIG_DIR", &cursor),
    );
    assert!(
        json(&claude.join(".claude.json"))["mcpServers"]
            .get("zvec_grep")
            .is_none()
    );
    assert!(json(&opencode)["mcp"]["zvec_grep"].is_null());
    assert!(json(&cursor.join("mcp.json")).get("mcpServers").is_none());
}

#[test]
fn claude_reinstall_without_a_server_keeps_the_full_guidance() {
    let claude = TempDir::new().expect("claude dir");
    let guidance = claude.path().join("CLAUDE.md");
    fs::write(
        &guidance,
        "# Personal instructions\n\n<!-- ZVEC_GREP_START -->\n## zvec-grep\n\nChoose the evidence source before the retrieval mode.\n\n### Retrieval routing\n- Old routing rules.\n<!-- ZVEC_GREP_END -->\n\nKeep this note.\n",
    )
    .expect("legacy guidance");

    for _ in 0..2 {
        run_ok(
            zg().args(["--install", "--target", "claude", "--yes"])
                .env("CLAUDE_CONFIG_DIR", claude.path()),
        );
        let installed = fs::read_to_string(&guidance).expect("installed guidance");
        assert_eq!(installed.matches("<!-- ZVEC_GREP_START -->").count(), 1);
        assert_eq!(installed.matches("<!-- ZVEC_GREP_END -->").count(), 1);
        assert!(installed.contains("### Retrieval routing"));
        assert!(installed.contains("requires an explicit user request or authorization"));
        assert!(installed.starts_with("# Personal instructions\n"));
        assert!(installed.ends_with("\nKeep this note.\n"));
    }

    run_ok(
        zg().args(["--uninstall", "--target", "claude", "--yes"])
            .env("CLAUDE_CONFIG_DIR", claude.path()),
    );
    assert_eq!(
        fs::read_to_string(guidance).expect("user guidance"),
        "# Personal instructions\n\nKeep this note.\n"
    );
}

#[test]
fn install_starts_the_configured_server_with_the_selected_toolset() {
    let temporary = TempDir::new().expect("tempdir");
    let home = temporary.path().join("home");
    let runtime_home = temporary.path().join("runtime");
    let codex = temporary.path().join("codex");
    let listener = TcpListener::bind("127.0.0.1:0").expect("available port");
    let port = listener.local_addr().expect("local address").port();
    drop(listener);
    fs::create_dir_all(home.join(".zvec-grep")).expect("config dir");
    fs::write(
        home.join(".zvec-grep/config.json"),
        format!("{{\"version\":1,\"client\":{{\"serverUrl\":\"http://127.0.0.1:{port}/mcp\"}},\"server\":{{\"host\":\"127.0.0.1\",\"port\":{port}}}}}\n"),
    )
    .expect("global config");

    let output = run_ok(
        zg().args([
            "--install",
            "--target",
            "codex",
            "--mcp-toolset",
            "full",
            "--yes",
        ])
        .env_remove("ZVEC_GREP_INSTALL_SKIP_SERVER")
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("CODEX_HOME", &codex)
        .env("ZVEC_GREP_HOME", &runtime_home),
    );
    assert!(output.contains(&format!("ready at http://127.0.0.1:{port}/mcp")));
    let status = run_ok(
        Command::new(env!("CARGO_BIN_EXE_zg"))
            .args(["--server", "status", "--check-ready", "--home"])
            .arg(&runtime_home),
    );
    assert!(status.contains("MCP toolset: full"));
    let config = fs::read_to_string(codex.join("config.toml")).expect("codex config");
    assert!(config.contains("args = [\"--server\", \"--stdio\", \"--mcp-toolset\", \"full\"]"));
    let second_codex = temporary.path().join("second-codex");
    run_ok(
        zg().args(["--install", "--target", "codex", "--yes"])
            .env_remove("ZVEC_GREP_INSTALL_SKIP_SERVER")
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("CODEX_HOME", &second_codex)
            .env("ZVEC_GREP_HOME", &runtime_home),
    );
    let still_full = run_ok(
        Command::new(env!("CARGO_BIN_EXE_zg"))
            .args(["--server", "status", "--check-ready", "--home"])
            .arg(&runtime_home),
    );
    assert!(still_full.contains("MCP toolset: full"));
    run_ok(
        Command::new(env!("CARGO_BIN_EXE_zg"))
            .args(["--server", "off", "--home"])
            .arg(&runtime_home),
    );
}

fn jsonc(source: &str) -> Value {
    let mut stripped = String::with_capacity(source.len());
    let mut characters = source.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;
    while let Some(character) = characters.next() {
        if in_string {
            stripped.push(character);
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == '"' {
                in_string = false;
            }
            continue;
        }
        if character == '"' {
            in_string = true;
            stripped.push(character);
        } else if character == '/' && characters.peek() == Some(&'/') {
            stripped.push(' ');
            stripped.push(' ');
            characters.next();
            for next in characters.by_ref() {
                if next == '\n' {
                    stripped.push('\n');
                    break;
                }
                stripped.push(' ');
            }
        } else if character == '/' && characters.peek() == Some(&'*') {
            stripped.push(' ');
            stripped.push(' ');
            characters.next();
            while let Some(next) = characters.next() {
                if next == '*' && characters.peek() == Some(&'/') {
                    stripped.push(' ');
                    stripped.push(' ');
                    characters.next();
                    break;
                }
                stripped.push(if next == '\n' { '\n' } else { ' ' });
            }
        } else {
            stripped.push(character);
        }
    }
    serde_json::from_str(&stripped).expect("valid JSONC")
}

fn opencode_command(action: &str, root: &Path) -> Command {
    let mut command = zg();
    command
        .args([action, "--target", "opencode", "--yes"])
        .env_remove("OPENCODE_CONFIG")
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("HOME", root)
        .env("USERPROFILE", root);
    command
}

#[test]
fn opencode_jsonc_preserves_comments_trailing_commas_and_other_settings() {
    let temporary = TempDir::new().expect("tempdir");
    let root = temporary.path();
    let directory = root.join("config").join("opencode");
    fs::create_dir_all(&directory).expect("mkdir");
    let path = directory.join("opencode.jsonc");
    let source = "{\n  // Keep model.\n  \"model\": \"custom/model\",\n  \"array\": [\"literal ,} and ,]\",],\n  \"mcp\": {\n    /* Keep other server. */\n    \"other\": {\"type\": \"remote\", \"url\": \"https://example.test/mcp\",},\n  },\n}\n";
    fs::write(&path, source).expect("write");
    let stdout = run_ok(&mut opencode_command("--install", root));
    assert!(
        stdout.contains(&format!("Config    {}", path.display())),
        "expected configuration path {}, stdout:\n{stdout}",
        path.display()
    );
    assert!(!directory.join("opencode.json").exists());
    let installed = fs::read_to_string(&path).expect("read");
    assert!(installed.contains("\"zvec_grep\""));
    run_ok(&mut opencode_command("--install", root));
    assert_eq!(fs::read_to_string(&path).expect("read"), installed);
    run_ok(&mut opencode_command("--uninstall", root));
    let removed = fs::read_to_string(&path).expect("read");
    assert!(!removed.contains("\"zvec_grep\""));
    for line in source.lines().filter(|line| {
        line.contains("Keep")
            || line.contains("\"model\"")
            || line.contains("\"array\"")
            || line.contains("\"other\"")
    }) {
        assert!(installed.contains(line));
        assert!(removed.contains(line));
    }
    run_ok(&mut opencode_command("--install", root));
}

#[test]
fn opencode_selects_jsonc_and_cleans_both_global_files() {
    let temporary = TempDir::new().expect("tempdir");
    let root = temporary.path();
    let directory = root.join("config").join("opencode");
    fs::create_dir_all(&directory).expect("mkdir");
    let json_path = directory.join("opencode.json");
    let jsonc_path = directory.join("opencode.jsonc");
    let legacy = "{\"model\":\"json/model\",\"mcp\":{\"zvec_grep\":{\"type\":\"remote\",\"url\":\"http://127.0.0.1:7999/mcp\",\"enabled\":true},\"other\":{\"url\":\"https://example.test/mcp\"}}}\n";
    fs::write(&json_path, legacy).expect("write");
    fs::write(
        &jsonc_path,
        "{\n  // Active config\n  \"model\": \"jsonc/model\"\n}\n",
    )
    .expect("write");
    let stdout = run_ok(&mut opencode_command("--install", root));
    assert!(
        stdout.contains("both opencode.jsonc and opencode.json exist; selected opencode.jsonc")
    );
    assert_eq!(fs::read_to_string(&json_path).expect("read"), legacy);
    run_ok(&mut opencode_command("--uninstall", root));
    assert!(json(&json_path)["mcp"].get("zvec_grep").is_none());
    assert_eq!(
        json(&json_path)["mcp"]["other"]["url"],
        "https://example.test/mcp"
    );
    let removed = fs::read_to_string(&jsonc_path).expect("read");
    assert!(removed.contains("// Active config"));
    assert_eq!(jsonc(&removed)["mcp"], serde_json::json!({}));
}

#[test]
fn opencode_explicit_override_is_trimmed_and_scopes_uninstall() {
    let temporary = TempDir::new().expect("tempdir");
    let root = temporary.path();
    run_ok(&mut opencode_command("--install", root));
    let global = root.join("config/opencode/opencode.json");
    let original = fs::read_to_string(&global).expect("read");
    let custom = root.join("custom.jsonc");
    fs::write(&custom, "{\n // Keep custom\n}\n").expect("write");
    for action in ["--install", "--uninstall"] {
        run_ok(
            opencode_command(action, root)
                .env("OPENCODE_CONFIG", "  custom.jsonc  ")
                .current_dir(root),
        );
        assert_eq!(fs::read_to_string(&global).expect("read"), original);
    }
    assert!(
        !fs::read_to_string(&custom)
            .expect("read")
            .contains("\"zvec_grep\"")
    );
    // Blank overrides fall back to the home configuration directory.
    run_ok(
        opencode_command("--install", root)
            .env("OPENCODE_CONFIG", " ")
            .env("XDG_CONFIG_HOME", " "),
    );
    assert!(root.join(".config/opencode/opencode.json").exists());
}

#[test]
fn opencode_jsonc_conflicts_and_invalid_containers_do_not_modify_files() {
    let temporary = TempDir::new().expect("tempdir");
    let root = temporary.path();
    let path = root.join("custom.jsonc");
    let unmanaged = "{\n // Keep unmanaged\n \"mcp\": {\"zvec_grep\": {\"url\": \"https://example.test/unmanaged\"},},\n}\n";
    fs::write(&path, unmanaged).expect("write");
    let output = opencode_command("--install", root)
        .env("OPENCODE_CONFIG", &path)
        .output()
        .expect("run");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("--force"));
    assert_eq!(fs::read_to_string(&path).expect("read"), unmanaged);
    run_ok(opencode_command("--uninstall", root).env("OPENCODE_CONFIG", &path));
    assert_eq!(fs::read_to_string(&path).expect("read"), unmanaged);
    run_ok(
        opencode_command("--install", root)
            .env("OPENCODE_CONFIG", &path)
            .arg("--force"),
    );
    assert!(
        fs::read_to_string(&path)
            .expect("read")
            .contains("// Keep unmanaged")
    );
    for source in ["{\"mcp\":null}", "{\"mcp\":[]}", "{,}", "{\"mcp\": {,,}}"] {
        fs::write(&path, source).expect("write");
        for action in ["--install", "--uninstall"] {
            let output = opencode_command(action, root)
                .env("OPENCODE_CONFIG", &path)
                .output()
                .expect("run");
            assert!(!output.status.success(), "{action}: {source}");
            assert_eq!(fs::read_to_string(&path).expect("read"), source);
        }
    }
}

fn copilot_command(action: &str, root: &Path) -> Command {
    let mut command = zg();
    command
        .args([action, "--target", "copilot", "--yes"])
        .env("COPILOT_HOME", root.join("copilot"))
        .env("HOME", root)
        .env("USERPROFILE", root);
    command
}

fn vscode_command(action: &str, root: &Path) -> Command {
    let mut command = zg();
    command
        .args([action, "--target", "vscode", "--yes"])
        .env("VSCODE_USER_DIR", root.join("profile"))
        .env("COPILOT_HOME", root.join("copilot"))
        .env("HOME", root)
        .env("USERPROFILE", root);
    command
}

#[test]
fn later_invalid_guidance_prevents_all_install_writes() {
    let temporary = TempDir::new().expect("tempdir");
    let root = temporary.path();
    let copilot = root.join("copilot");
    fs::create_dir(&copilot).expect("mkdir");
    let guidance = copilot.join("copilot-instructions.md");
    fs::write(&guidance, [0xff]).expect("invalid text");
    let output = zg()
        .args(["--install", "--target", "codex,copilot", "--yes"])
        .env("HOME", root)
        .env("USERPROFILE", root)
        .env("CODEX_HOME", root.join("codex"))
        .env("COPILOT_HOME", &copilot)
        .output()
        .expect("run");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("copilot-instructions.md"));
    assert_eq!(fs::read(guidance).expect("unchanged"), [0xff]);
    assert!(!copilot.join("mcp-config.json").exists());
    assert!(!root.join("codex/config.toml").exists());
    assert!(!root.join("codex/AGENTS.md").exists());
}

#[test]
fn invalid_shared_config_preserves_guidance_and_profiles_on_uninstall() {
    for (command, instructions) in [
        (
            copilot_command as fn(&str, &Path) -> Command,
            "copilot-instructions.md",
        ),
        (vscode_command, "instructions/zvec-grep.instructions.md"),
    ] {
        let temporary = TempDir::new().expect("tempdir");
        let root = temporary.path();
        run_ok(&mut command("--install", root));
        let guidance = root.join("copilot").join(instructions);
        let original = fs::read(&guidance).expect("guidance");
        let profile = root.join("profile/mcp.json");
        let installed = fs::read(&profile).ok();
        let shared = root.join("copilot/mcp-config.json");
        fs::write(&shared, "{broken").expect("invalid config");
        let output = command("--uninstall", root).output().expect("run");
        assert!(!output.status.success());
        assert_eq!(fs::read(&guidance).expect("guidance"), original);
        assert_eq!(fs::read(&profile).ok(), installed);
        assert_eq!(fs::read_to_string(shared).expect("config"), "{broken");
    }
}

#[test]
fn uninstall_leaves_unmarked_dedicated_files_untouched() {
    let temporary = TempDir::new().expect("tempdir");
    let root = temporary.path();
    let rules = root.join("grok/rules/zvec-grep.md");
    let instructions = root.join("copilot/instructions/zvec-grep.instructions.md");
    let originals = [
        (&rules, " \t\r\n"),
        (&instructions, "---\napplyTo: '**'\n---\n"),
    ];
    for (path, text) in originals {
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(path, text).expect("custom file");
    }
    run_ok(
        zg().args(["--uninstall", "--target", "grok,vscode", "--yes"])
            .env("HOME", root)
            .env("USERPROFILE", root)
            .env("GROK_HOME", root.join("grok"))
            .env("VSCODE_USER_DIR", root.join("profile"))
            .env("COPILOT_HOME", root.join("copilot")),
    );
    for (path, text) in originals {
        assert_eq!(fs::read_to_string(path).expect("custom file"), text);
    }
}

#[test]
fn unchanged_config_cannot_be_used_as_guidance() {
    let temporary = TempDir::new().expect("tempdir");
    let root = temporary.path();
    let path = root.join("config/AGENTS.md");
    let mut install = opencode_command("--install", root);
    install.env("OPENCODE_CONFIG", &path);
    run_ok(&mut opencode_command("--install", root));
    let original =
        fs::read_to_string(root.join("config/opencode/opencode.json")).expect("installed");
    fs::write(&path, &original).expect("config");
    let output = install.output().expect("run");
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("share a file"));
    assert_eq!(fs::read_to_string(path).expect("config"), original);
}

#[cfg(unix)]
#[test]
fn uninstall_refuses_aliased_consumer_guidance() {
    use std::os::unix::fs::symlink;

    let temporary = TempDir::new().expect("tempdir");
    let root = temporary.path();
    run_ok(&mut vscode_command("--install", root));
    let shared = root.join("copilot/mcp-config.json");
    let profile = root.join("profile/mcp.json");
    let guidance = root.join("copilot/instructions/zvec-grep.instructions.md");
    let alias = root.join("copilot/copilot-instructions.md");
    symlink(&guidance, &alias).expect("alias");
    let paths = [shared, profile, guidance];
    let before = paths.each_ref().map(|p| fs::read(p).expect("installed"));
    for mut uninstall in [
        vscode_command("--uninstall", root),
        copilot_command("--uninstall", root),
    ] {
        let output = uninstall.output().expect("run");
        assert!(!output.status.success());
        assert!(alias.is_symlink() && alias.exists());
        assert_eq!(
            paths.each_ref().map(|p| fs::read(p).expect("unchanged")),
            before
        );
    }
}

#[test]
fn combined_uninstall_removes_the_shared_entry_once() {
    let temporary = TempDir::new().expect("tempdir");
    let root = temporary.path();
    for action in ["--install", "--uninstall"] {
        run_ok(
            zg().args([action, "--target", "copilot,vscode", "--yes"])
                .env("HOME", root)
                .env("USERPROFILE", root)
                .env("VSCODE_USER_DIR", root.join("profile"))
                .env("COPILOT_HOME", root.join("copilot")),
        );
        let config = json(&root.join("copilot/mcp-config.json"));
        assert_eq!(
            config["mcpServers"].get("zvec_grep").is_some(),
            action == "--install"
        );
    }
    assert!(
        !root
            .join("copilot/instructions/zvec-grep.instructions.md")
            .exists()
    );
}

#[test]
fn copilot_installs_and_removes_managed_configuration() {
    let temporary = TempDir::new().expect("tempdir");
    let root = temporary.path();
    let home = root.join("copilot");
    fs::create_dir_all(&home).expect("mkdir");
    fs::write(
        home.join("mcp-config.json"),
        "{\"mcpServers\":{\"other\":{\"command\":\"npx\"}}}\n",
    )
    .expect("config");
    fs::write(home.join("copilot-instructions.md"), "# My instructions\n").expect("guidance");

    let stdout = run_ok(copilot_command("--install", root).args([
        "--mcp-toolset",
        "full",
        "--mcp-tool-timeout",
        "900",
    ]));
    let path = home.join("mcp-config.json");
    assert!(stdout.contains(&format!("Config    {}", path.display())));
    let installed = json(&path);
    assert_eq!(installed["mcpServers"]["other"]["command"], "npx");
    assert_eq!(
        installed["mcpServers"]["zvec_grep"],
        serde_json::json!({
            "type": "local", "command": "zg",
            "args": ["--server", "--stdio", "--mcp-toolset", "full"],
            "tools": ["*"], "timeout": 900_000
        })
    );
    let guidance = fs::read_to_string(home.join("copilot-instructions.md")).expect("guidance");
    assert!(guidance.contains("# My instructions"));
    assert!(guidance.contains("<!-- ZVEC_GREP_START -->"));

    run_ok(copilot_command("--install", root).args([
        "--mcp-transport",
        "http",
        "--mcp-token-env",
        "TOKEN",
        "--mcp-tool-timeout",
        "45",
    ]));
    let http = json(&path);
    assert_eq!(
        http["mcpServers"]["zvec_grep"],
        serde_json::json!({
            "type": "http", "url": "http://127.0.0.1:7999/mcp",
            "headers": {"Authorization": "Bearer ${TOKEN}"},
            "tools": ["*"], "timeout": 45000
        })
    );
    run_ok(&mut copilot_command("--uninstall", root));
    assert!(json(&path)["mcpServers"].get("zvec_grep").is_none());
    assert!(
        fs::read_to_string(home.join("copilot-instructions.md"))
            .expect("guidance")
            .contains("# My instructions")
    );
}

#[test]
fn vscode_preserves_jsonc_and_shared_guidance_lifecycle() {
    let temporary = TempDir::new().expect("tempdir");
    let root = temporary.path();
    let profile = root.join("profile");
    let copilot = root.join("copilot");
    fs::create_dir_all(&profile).expect("mkdir");
    fs::create_dir_all(copilot.join("instructions")).expect("mkdir");
    let config = profile.join("mcp.json");
    let guidance = copilot.join("instructions/zvec-grep.instructions.md");
    fs::write(&config, "{\n  // Keep server\n  \"servers\": {\"other\": {\"command\": \"npx\"},},\n  \"inputs\": [],\n}\n").expect("config");
    fs::write(&guidance, "My notes.\n").expect("guidance");

    run_ok(&mut vscode_command("--install", root));
    let installed = fs::read_to_string(&config).expect("config");
    assert!(installed.contains("// Keep server"));
    assert!(installed.contains("\"zvec_grep\""));
    assert!(installed.contains("\"type\": \"stdio\""));
    assert_eq!(
        json(&copilot.join("mcp-config.json"))["mcpServers"]["zvec_grep"]["timeout"],
        600_000
    );
    let instructions = fs::read_to_string(&guidance).expect("guidance");
    assert!(instructions.starts_with("---\napplyTo: '**'\n---\n"));
    assert!(instructions.contains("My notes."));
    run_ok(&mut vscode_command("--install", root));
    assert_eq!(fs::read_to_string(&config).expect("config"), installed);
    assert_eq!(
        fs::read_to_string(&guidance).expect("guidance"),
        instructions
    );

    run_ok(&mut vscode_command("--uninstall", root));
    let removed = fs::read_to_string(&config).expect("config");
    assert!(removed.contains("// Keep server"));
    assert!(!removed.contains("\"zvec_grep\""));
    assert_eq!(
        fs::read_to_string(&guidance).expect("guidance"),
        "\nMy notes.\n"
    );
    assert!(
        json(&copilot.join("mcp-config.json"))
            .get("mcpServers")
            .is_none()
    );
}

#[test]
fn vscode_preflights_conflicts_and_keeps_copilot_entry_until_both_targets_leave() {
    let temporary = TempDir::new().expect("tempdir");
    let root = temporary.path();
    let profile = root.join("profile");
    let copilot = root.join("copilot");
    fs::create_dir_all(&profile).expect("mkdir");
    let config = profile.join("mcp.json");
    let unmanaged = "{\"servers\":{\"zvec_grep\":{\"command\":\"other\"}}}\n";
    fs::write(&config, unmanaged).expect("config");
    let output = vscode_command("--install", root).output().expect("run");
    assert!(!output.status.success());
    assert_eq!(fs::read_to_string(&config).expect("config"), unmanaged);
    assert!(!copilot.join("mcp-config.json").exists());

    run_ok(vscode_command("--install", root).arg("--force"));
    run_ok(&mut copilot_command("--install", root));
    run_ok(&mut copilot_command("--uninstall", root));
    assert!(
        json(&copilot.join("mcp-config.json"))["mcpServers"]
            .get("zvec_grep")
            .is_some()
    );
    run_ok(&mut vscode_command("--uninstall", root));
    assert!(
        json(&copilot.join("mcp-config.json"))
            .get("mcpServers")
            .is_none()
    );
}

#[test]
fn vscode_configures_all_existing_profiles_and_preflights_guidance() {
    let temporary = TempDir::new().expect("tempdir");
    let root = temporary.path();
    let appdata = root.join("appdata");
    let stable = appdata.join("Code/User");
    let insiders = appdata.join("Code - Insiders/User");
    let copilot = root.join("copilot");
    let guidance = copilot.join("instructions/zvec-grep.instructions.md");
    fs::create_dir_all(&stable).expect("mkdir");
    fs::create_dir_all(&insiders).expect("mkdir");
    fs::create_dir_all(guidance.parent().expect("parent")).expect("mkdir");
    fs::write(&guidance, "---\napplyTo: 'src/**'\n---\nMy notes.\n").expect("guidance");
    let mut install = zg();
    install
        .args(["--install", "--target", "vscode", "--yes"])
        .env_remove("VSCODE_USER_DIR")
        .env_remove("VSCODE_PORTABLE")
        .env("VSCODE_APPDATA", &appdata)
        .env("COPILOT_HOME", &copilot)
        .env("HOME", root)
        .env("USERPROFILE", root);
    let output = install.output().expect("run");
    assert!(!output.status.success());
    assert!(!stable.join("mcp.json").exists());
    assert!(!insiders.join("mcp.json").exists());
    assert!(!copilot.join("mcp-config.json").exists());

    fs::write(&guidance, "My notes.\n").expect("guidance");
    run_ok(&mut install);
    for profile in [&stable, &insiders] {
        assert!(
            jsonc(&fs::read_to_string(profile.join("mcp.json")).expect("config"))["servers"]
                .get("zvec_grep")
                .is_some()
        );
    }
    let mut uninstall = zg();
    uninstall
        .args(["--uninstall", "--target", "vscode", "--yes"])
        .env_remove("VSCODE_USER_DIR")
        .env_remove("VSCODE_PORTABLE")
        .env("VSCODE_APPDATA", &appdata)
        .env("COPILOT_HOME", &copilot)
        .env("HOME", root)
        .env("USERPROFILE", root);
    run_ok(&mut uninstall);
    for profile in [&stable, &insiders] {
        assert!(
            jsonc(&fs::read_to_string(profile.join("mcp.json")).expect("config"))["servers"]
                .get("zvec_grep")
                .is_none()
        );
    }
}

#[test]
fn vscode_portable_http_uses_supported_schema_and_env_token() {
    let temporary = TempDir::new().expect("tempdir");
    let root = temporary.path();
    let mut install = zg();
    install
        .args([
            "--install",
            "--target",
            "vscode",
            "--mcp-transport",
            "http",
            "--mcp-token-env",
            "TOKEN",
            "--mcp-tool-timeout",
            "900",
            "--yes",
        ])
        .env_remove("VSCODE_USER_DIR")
        .env("VSCODE_PORTABLE", root)
        .env("COPILOT_HOME", root.join("copilot"))
        .env("HOME", root)
        .env("USERPROFILE", root);
    run_ok(&mut install);
    let profile = json(&root.join("user-data/User/mcp.json"));
    assert_eq!(
        profile["servers"]["zvec_grep"],
        serde_json::json!({
            "type": "http", "url": "http://127.0.0.1:7999/mcp",
            "headers": {"Authorization": "Bearer ${env:TOKEN}"}
        })
    );
    let copilot = json(&root.join("copilot/mcp-config.json"));
    assert_eq!(copilot["mcpServers"]["zvec_grep"]["timeout"], 900_000);
    assert_eq!(
        copilot["mcpServers"]["zvec_grep"]["headers"]["Authorization"],
        "Bearer ${TOKEN}"
    );
}
