use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
};

use serde_json::{Map, Value, json};

use super::{
    AgentInstallResult, AgentOptions, InstallError, McpInstallTransport, atomic_write,
    ensure_newline, guidance_body, home_dir, jsonc_remove_path, jsonc_set_path, object_field_mut,
    parse_jsonc_object_options, read_if_exists, remove_jsonc_container, resolve_atomic_target,
    resolve_server_url, stdio_args,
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

pub(super) fn install(options: &AgentOptions) -> Result<AgentInstallResult, InstallError> {
    let path = config_path();
    let body = guidance_body(
        "",
        false,
        "\nUse the tool names below with `call_mcp_tool` on the `zvec_grep` server when tools are lazy-loaded.\n",
    );
    let block = format!("{GUIDANCE_START}\n{body}\n{GUIDANCE_END}");
    update_files(Some(&block), || install_server(&path, options))?;
    Ok(AgentInstallResult {
        config_path: Some(path),
        config_note: None,
    })
}

fn install_server(path: &Path, options: &AgentOptions) -> Result<(), InstallError> {
    let source = read_if_exists(path)?;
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
        atomic_write(path, &ensure_newline(next))?;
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

pub(super) fn uninstall() -> Result<(), InstallError> {
    update_files(None, || {
        remove_jsonc_container(
            &config_path(),
            "Antigravity",
            is_managed,
            "mcpServers",
            true,
        )
    })
}

fn update_files(
    block: Option<&str>,
    write_config: impl FnOnce() -> Result<(), InstallError>,
) -> Result<(), InstallError> {
    let path = resolve_atomic_target(&home_dir().join(".gemini/AGENTS.md"), &mut HashSet::new())?;
    let original = match fs::read_to_string(&path) {
        Ok(source) => Some(source),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(err.into()),
    };
    let source = original.as_deref().unwrap_or_default();
    let next = updated_guidance(source, block).ok_or_else(|| {
        InstallError::Message(format!(
            "Unpaired zvec-grep guidance markers in {}",
            path.display()
        ))
    })?;
    if next == source {
        return write_config();
    }
    atomic_write(&path, &next)?;
    if let Err(err) = write_config() {
        // Restore only our own write if another process edited the rules in the meantime.
        if read_if_exists(&path)? == next {
            match original {
                Some(original) => atomic_write(&path, &original)?,
                None => fs::remove_file(&path)?,
            }
        }
        return Err(err);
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
