use std::{env, path::PathBuf};

use serde_json::{Value, json};
use url::{Host, Url};

use super::{
    Agent, AgentInstallResult, AgentOptions, GUIDANCE_END, GUIDANCE_START, InstallError,
    guidance_body, home_dir, managed_mcp::ManagedMcp, object_field_mut, resolve_server_url,
    stdio_args,
};

pub(super) fn home() -> PathBuf {
    let user = home_dir();
    env::var_os("KIRO_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute() && path.parent().is_some() && !user.starts_with(path))
        .unwrap_or_else(|| user.join(".kiro"))
}

pub(super) fn config_path() -> PathBuf {
    home().join("settings/mcp.json")
}

fn integration() -> ManagedMcp {
    ManagedMcp {
        agent: Agent::Kiro,
        config: config_path(),
        guidance: home().join("steering/zvec-grep.md"),
        start: GUIDANCE_START,
        end: GUIDANCE_END,
        dedicated: true,
    }
}

pub(super) fn endpoint() -> Result<String, InstallError> {
    let url = resolve_server_url()?;
    let valid = Url::parse(&url).is_ok_and(|parsed| {
        let local = match parsed.host() {
            Some(Host::Domain(name)) => name == "localhost",
            Some(Host::Ipv4(address)) => address.is_loopback(),
            Some(Host::Ipv6(address)) => address.is_loopback(),
            None => false,
        };
        parsed.username().is_empty()
            && parsed.password().is_none()
            && (parsed.scheme() == "https" || (parsed.scheme() == "http" && local))
    });
    if !valid {
        return Err(InstallError::Message(
            "Kiro requires an HTTPS or loopback HTTP MCP URL without embedded credentials."
                .to_owned(),
        ));
    }
    Ok(url)
}

pub(super) fn install(
    options: &AgentOptions,
    endpoint: Option<&str>,
) -> Result<AgentInstallResult, InstallError> {
    let body = guidance_body(
        "mcp_zvec_grep_",
        false,
        "\nLook for the tools below on the @zvec_grep MCP server. If only search is available, use the host's own tools for exact lookup.\n",
    );
    let files = integration();
    let path = files.config.clone();
    files.install(options.force, &body, |server| {
        let same_endpoint = server.get("url").and_then(Value::as_str) == endpoint;
        if !same_endpoint {
            // Environment values belong to the original server, even for remote connections.
            server.shift_remove("env");
        }
        if !same_endpoint || endpoint.is_none() {
            server.shift_remove("headers");
            server.shift_remove("oauth");
            server.shift_remove("oauthScopes");
        }
        if let Some(url) = endpoint {
            for key in ["command", "args", "cwd"] {
                server.shift_remove(key);
            }
            server.insert("url".to_owned(), json!(url));
            if let Some(token) = &options.token_env {
                let headers = object_field_mut(server, "headers", false, &path)?;
                headers.retain(|name, _| !name.eq_ignore_ascii_case("Authorization"));
                headers.insert(
                    "Authorization".to_owned(),
                    json!(format!("Bearer ${{{token}}}")),
                );
                server.shift_remove("oauth");
                server.shift_remove("oauthScopes");
            }
        } else {
            server.shift_remove("url");
            server.insert("command".to_owned(), json!(options.command()));
            server.insert("args".to_owned(), json!(stdio_args(options.toolset)));
        }
        server.insert(
            "requestTimeout".to_owned(),
            json!(options.timeout_seconds.saturating_mul(1000)),
        );
        Ok(())
    })
}

pub(super) fn uninstall() -> Result<(), InstallError> {
    integration().uninstall()
}
