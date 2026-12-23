use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use super::{
    AgentInstallResult, AgentOptions, FileUpdatePlan, InstallError, Kind, McpInstallTransport,
    ensure_newline, guidance_body, home_dir, jsonc_remove_path, jsonc_set_path, object_field_mut,
    parse_jsonc_object_options, remove_jsonc_container, resolve_server_url, stdio_args,
};

const MANAGED_KEY: &str = "x-zvec-grep-managed";
const GUIDANCE_START: &str = "<!-- ZVEC_GREP_AGY_START -->";
const GUIDANCE_END: &str = "<!-- ZVEC_GREP_AGY_END -->";

pub(super) fn config_path() -> PathBuf {
    home_dir().join(".gemini/config/mcp_config.json")
}

fn is_managed(server: &Value) -> bool {
    server.get(MANAGED_KEY).and_then(Value::as_bool) == Some(true)
}

pub(super) fn install(
    plan: &mut FileUpdatePlan,
    options: &AgentOptions,
) -> Result<AgentInstallResult, InstallError> {
    let path = config_path();
    let body = guidance_body(
        "",
        false,
        "\nUse the tool names below with `call_mcp_tool` on the `zvec_grep` server when tools are lazy-loaded.\n",
    );
    let block = format!("{GUIDANCE_START}\n{body}\n{GUIDANCE_END}");
    plan_guidance(plan, &home_dir().join(".gemini/AGENTS.md"), Some(&block))?;
    install_server(plan, &path, options)?;
    Ok(AgentInstallResult {
        warning: None,
        config_path: Some(path),
        config_note: None,
    })
}

fn install_server(
    plan: &mut FileUpdatePlan,
    path: &Path,
    options: &AgentOptions,
) -> Result<(), InstallError> {
    let source = plan.read(path, Kind::Config)?;
    let source = if source.trim().is_empty() {
        "{}\n"
    } else {
        &source
    };
    let mut root = parse_jsonc_object_options(path, source, "Antigravity", true)?;
    super::check_jsonc_server_keys(path, source, "mcpServers", "zvec_grep")?;
    let servers = object_field_mut(&mut root, "mcpServers", false, path)?;
    let current = servers.get("zvec_grep");
    let managed = current.filter(|server| is_managed(server));
    if current.is_some() && managed.is_none() && !options.force {
        return Err(InstallError::Message(format!(
            "Existing unmanaged zvec_grep MCP server found in {}. Re-run with --force to replace it for Antigravity.",
            path.display()
        )));
    }
    let existing = managed.and_then(Value::as_object);
    let server = server_settings(existing, options)?;
    let mut next = source.to_owned();
    if let Some(existing) = existing {
        for key in existing.keys().filter(|key| !server.contains_key(*key)) {
            next = jsonc_remove_path(&next, &["mcpServers", "zvec_grep", key])?;
        }
        for (key, value) in &server {
            if existing.get(key) != Some(value) {
                next = jsonc_set_path(&next, &["mcpServers", "zvec_grep", key], value)?;
            }
        }
    } else {
        next = jsonc_set_path(source, &["mcpServers", "zvec_grep"], &Value::Object(server))?;
    }
    if next != source {
        parse_jsonc_object_options(path, &next, "Antigravity", true)?;
        plan.write(path, Kind::Config, ensure_newline(next))?;
    }
    Ok(())
}

fn server_settings(
    existing: Option<&Map<String, Value>>,
    options: &AgentOptions,
) -> Result<Map<String, Value>, InstallError> {
    let mut server = existing.cloned().unwrap_or_default();
    match options.transport {
        McpInstallTransport::Stdio => {
            for key in ["serverUrl", "url", "headers", "oauth", "authProviderType"] {
                server.shift_remove(key);
            }
            server.insert("command".to_owned(), json!(options.command()));
            server.insert("args".to_owned(), json!(stdio_args(options.toolset)));
        }
        McpInstallTransport::Http => {
            let url = resolve_server_url()?;
            let prior_url = server.get("serverUrl").or_else(|| server.get("url"));
            if prior_url.and_then(Value::as_str) != Some(url.as_str()) {
                for key in ["headers", "oauth", "authProviderType"] {
                    server.shift_remove(key);
                }
            }
            for key in ["command", "args", "cwd", "env", "url"] {
                server.shift_remove(key);
            }
            server.insert("serverUrl".to_owned(), json!(url));
        }
    }
    server.insert("timeoutSeconds".to_owned(), json!(options.timeout_seconds));
    server.insert(MANAGED_KEY.to_owned(), json!(true));
    Ok(server)
}

pub(super) fn uninstall(plan: &mut FileUpdatePlan) -> Result<(), InstallError> {
    plan_guidance(plan, &home_dir().join(".gemini/AGENTS.md"), None)?;
    remove_jsonc_container(
        plan,
        &config_path(),
        "Antigravity",
        is_managed,
        "mcpServers",
        true,
    )
}

fn plan_guidance(
    plan: &mut FileUpdatePlan,
    path: &Path,
    block: Option<&str>,
) -> Result<(), InstallError> {
    let source = plan.read(path, Kind::Guidance)?;
    let next = updated_guidance(&source, block).ok_or_else(|| {
        InstallError::Message(format!(
            "Unpaired zvec-grep guidance markers in {}",
            path.display()
        ))
    })?;
    // Keep guidance private until the config succeeds. A failed config must never
    // require restoring or deleting a path that an editor could have replaced.
    if next != source {
        plan.write(path, Kind::Guidance, next)?;
    }
    Ok(())
}

fn updated_guidance(source: &str, block: Option<&str>) -> Option<String> {
    let (bom, text) = source
        .strip_prefix('\u{feff}')
        .map_or(("", source), |s| ("\u{feff}", s));
    let mut result = String::from(bom);
    let mut replacement = block.map(|block| format!("{block}\n"));
    let mut inside = false;
    for line in text.split_inclusive('\n') {
        match line.trim() {
            GUIDANCE_START if !inside => {
                if let Some(block) = replacement.take() {
                    result.push_str(&block);
                }
                inside = true;
            }
            GUIDANCE_END if inside => inside = false,
            GUIDANCE_START | GUIDANCE_END => return None,
            _ if !inside => result.push_str(line),
            _ => {}
        }
    }
    if let Some(block) = replacement {
        result.insert_str(bom.len(), &block);
    }
    (!inside).then_some(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn failed_config_never_publishes_guidance_or_undoes_an_editor_save() {
        let block = format!("{GUIDANCE_START}\nmanaged\n{GUIDANCE_END}");
        let installed = format!("{block}\nuser notes\n");
        for (original, change) in [
            (None, Some(block.as_str())),
            (Some(installed.as_str()), None),
        ] {
            let home = tempfile::tempdir().expect("temporary home");
            let path = home.path().join("AGENTS.md");
            if let Some(original) = original {
                fs::write(&path, original).expect("original guidance");
            }
            // An editor can independently save the exact bytes the installer planned to write.
            let saved =
                updated_guidance(original.unwrap_or_default(), change).expect("valid block");
            let mut plan = FileUpdatePlan::default();
            plan_guidance(&mut plan, &path, change).expect("plan guidance");
            assert_eq!(fs::read_to_string(&path).ok().as_deref(), original);
            fs::write(&path, &saved).expect("concurrent save");
            let parent = home.path().join("config");
            plan.write(&parent.join("mcp.json"), Kind::Config, "{}".into())
                .expect("plan config");
            fs::write(&parent, "occupied").expect("block config directory");
            let error = plan.commit().expect_err("cannot stage config");
            assert!(error.to_string().contains("mcp.json"));
            assert_eq!(fs::read_to_string(&path).expect("user save"), saved);
            assert_eq!(fs::read_dir(home.path()).expect("directory").count(), 2);
        }
    }

    #[test]
    fn commit_reports_conflicts_with_editor_saves() {
        for existing in [false, true] {
            let home = tempfile::tempdir().expect("temporary home");
            let path = home.path().join("AGENTS.md");
            if existing {
                fs::write(&path, "old notes").expect("original guidance");
            }
            let mut plan = FileUpdatePlan::default();
            plan_guidance(&mut plan, &path, Some("managed")).expect("plan guidance");
            fs::write(&path, "new notes").expect("concurrent save");
            let error = plan.commit().expect_err("guidance conflict");
            assert!(error.to_string().contains("AGENTS.md"));
            assert_eq!(fs::read_to_string(&path).expect("user save"), "new notes");
            assert_eq!(fs::read_dir(home.path()).expect("directory").count(), 1);
        }
    }

    #[test]
    fn malformed_guidance_still_prevents_config_changes() {
        let home = tempfile::tempdir().expect("temporary home");
        let path = home.path().join("AGENTS.md");
        fs::write(&path, GUIDANCE_START).expect("unpaired marker");
        let error = plan_guidance(&mut FileUpdatePlan::default(), &path, None)
            .expect_err("unpaired marker");
        assert!(error.to_string().contains("Unpaired"));
        assert_eq!(fs::read_to_string(path).expect("guidance"), GUIDANCE_START);
    }
}
