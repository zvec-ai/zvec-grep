use std::path::PathBuf;

use serde_json::{Value, json};

use super::{
    Agent, AgentInstallResult, AgentOptions, InstallError, McpInstallTransport, guidance_body,
    home_dir, managed_mcp::ManagedMcp, resolve_server_url, stdio_args,
};

pub(super) fn config_path() -> PathBuf {
    home_dir().join(".gemini/config/mcp_config.json")
}

fn integration() -> ManagedMcp {
    ManagedMcp {
        agent: Agent::Antigravity,
        config: config_path(),
        guidance: home_dir().join(".gemini/AGENTS.md"),
        start: "<!-- ZVEC_GREP_AGY_START -->",
        end: "<!-- ZVEC_GREP_AGY_END -->",
        dedicated: false,
    }
}

pub(super) fn install(options: &AgentOptions) -> Result<AgentInstallResult, InstallError> {
    let body = guidance_body(
        "",
        false,
        "\nUse the tool names below with `call_mcp_tool` on the `zvec_grep` server when tools are lazy-loaded.\n",
    );
    integration().install(options.force, &body, |server| {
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
        Ok(())
    })
}

pub(super) fn uninstall() -> Result<(), InstallError> {
    integration().uninstall()
}
