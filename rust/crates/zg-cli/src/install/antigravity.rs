use std::path::PathBuf;

use serde_json::{Value, json};

use super::{
    AgentInstallResult, AgentOptions, GUIDANCE_END, GUIDANCE_START, InstallError,
    McpInstallTransport, guidance_block, home_dir, is_managed_command, is_stdio_args,
    object_field_mut, read_if_exists, read_json_object, remove_marked_file,
    remove_strict_json_server, resolve_server_url, stdio_args, write_json_object,
    write_marked_file,
};

pub(super) fn config_path() -> PathBuf {
    home_dir().join(".gemini/config/mcp_config.json")
}

fn guidance_path() -> PathBuf {
    config_path().with_file_name("AGENTS.md")
}

fn is_managed(server: &Value) -> bool {
    if let Some(command) = server.get("command") {
        return command.as_str().is_some_and(is_managed_command)
            && server.get("args").is_some_and(is_stdio_args);
    }
    server
        .get("serverUrl")
        .and_then(Value::as_str)
        .is_some_and(|url| resolve_server_url().is_ok_and(|configured| url == configured))
}

pub(super) fn install(options: &AgentOptions) -> Result<AgentInstallResult, InstallError> {
    let path = config_path();
    let mut root = read_json_object(&path)?;
    let servers = object_field_mut(&mut root, "mcpServers", false, &path)?;
    let current = servers.get("zvec_grep");
    let managed = current.filter(|server| is_managed(server));
    if current.is_some() && managed.is_none() && !options.force {
        return Err(InstallError::Message(format!(
            "Existing unmanaged zvec_grep MCP server found in {}. Re-run with --force to replace it for Antigravity.",
            path.display()
        )));
    }
    let mut server = managed
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    match options.transport {
        McpInstallTransport::Stdio => {
            for key in ["serverUrl", "url", "headers", "oauth", "authProviderType"] {
                server.shift_remove(key);
            }
            server.insert("command".to_owned(), json!(options.command()));
            server.insert("args".to_owned(), json!(stdio_args(options.toolset)));
        }
        McpInstallTransport::Http => {
            for key in ["command", "args", "cwd", "env"] {
                server.shift_remove(key);
            }
            server.insert("serverUrl".to_owned(), json!(resolve_server_url()?));
        }
    }
    server.insert("timeoutSeconds".to_owned(), json!(options.timeout_seconds));
    let guidance = guidance_path();
    read_if_exists(&guidance)?;
    servers.insert("zvec_grep".to_owned(), Value::Object(server));
    write_json_object(&path, &root)?;
    write_marked_file(
        &guidance,
        GUIDANCE_START,
        GUIDANCE_END,
        &guidance_block(
            "",
            false,
            "\nUse the tool names below with `call_mcp_tool` on the `zvec_grep` server when tools are lazy-loaded.\n",
        ),
        true,
        None,
        None,
    )?;
    Ok(AgentInstallResult {
        config_path: Some(path),
        config_note: None,
    })
}

pub(super) fn uninstall() -> Result<(), InstallError> {
    remove_strict_json_server(&config_path(), is_managed)?;
    remove_marked_file(&guidance_path(), GUIDANCE_START, GUIDANCE_END)
}
