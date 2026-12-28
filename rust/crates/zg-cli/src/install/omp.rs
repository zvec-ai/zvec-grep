use std::{
    env, fs,
    path::{Path, PathBuf},
};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use super::{
    Agent, AgentInstallResult, AgentOptions, FileUpdatePlan, InstallError, Kind, absolute_path,
    check_jsonc_server_keys, configure_pi_transport, guidance_body, home_dir, is_managed_command,
    is_managed_pi_server, is_stdio_args, managed_mcp::ManagedMcp, object_field_mut,
    parse_json_object, pi_agent_dir_override, write_json_object,
};

const START: &str = "<!-- ZVEC_GREP_OMP_START -->";
const END: &str = "<!-- ZVEC_GREP_OMP_END -->";

pub(super) struct ResolvedHome {
    pub path: PathBuf,
    pub ignored_inherited_dir: bool,
}

pub(super) fn home() -> Result<PathBuf, InstallError> {
    Ok(resolve_home()?.path)
}

pub(super) fn resolve_home() -> Result<ResolvedHome, InstallError> {
    let fallback = env::var("PI_PROFILE").unwrap_or_default();
    let profile = env::var("OMP_PROFILE").unwrap_or_else(|_| fallback.clone());
    let profile = profile.trim();
    let config = env::var("PI_CONFIG_DIR")
        .ok()
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| ".omp".to_owned());
    // The config directory is a name relative to the user's home, even with a leading slash.
    let root = home_dir().join(config.trim_start_matches(std::path::is_separator));
    if profile.is_empty() || profile == "default" {
        let fallback = fallback.trim();
        let override_dir = pi_agent_dir_override()?;
        // Resetting to the default profile ignores a parent profile's exported path.
        let ignored_inherited_dir = !matches!(fallback, "" | "default")
            && override_dir
                .as_deref()
                .is_some_and(|dir| dir == root.join("profiles").join(fallback).join("agent"));
        // The host resolves relative paths against cwd, including a literal tilde.
        let path = match override_dir {
            Some(dir) if !ignored_inherited_dir => absolute_path(dir),
            _ => root.join("agent"),
        };
        return Ok(ResolvedHome {
            path,
            ignored_inherited_dir,
        });
    }
    let basename = profile.split('.').next().unwrap_or_default();
    let reserved = matches!(basename, "con" | "prn" | "aux" | "nul")
        || matches!(
            basename.as_bytes(),
            [b'c', b'o', b'm', b'0'..=b'9'] | [b'l', b'p', b't', b'0'..=b'9']
        );
    if reserved
        || profile.len() > 64
        || profile.ends_with('.')
        || !profile.as_bytes()[0].is_ascii_alphanumeric()
        || !profile
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || b"._-".contains(&c))
    {
        return Err(InstallError::Message(
            "Invalid Oh My Pi profile in OMP_PROFILE or PI_PROFILE".to_owned(),
        ));
    }
    Ok(ResolvedHome {
        path: root.join("profiles").join(profile).join("agent"),
        ignored_inherited_dir: false,
    })
}

pub(super) fn same_directory(pi: &Path, omp: &Path) -> bool {
    pi == omp || fs::canonicalize(pi).is_ok_and(|p| fs::canonicalize(omp).is_ok_and(|o| p == o))
}

pub(super) fn has_guidance(home: &Path) -> bool {
    fs::read_to_string(home.join("AGENTS.md")).is_ok_and(|text| text.contains(START))
}

// The native schema rejects extra server properties. Keep ownership in the adjacent
// guidance and bind HTTP entries to their endpoint without copying URLs into prompts.
fn ownership(server: &Map<String, Value>) -> Option<String> {
    if let Some(url) = server.get("url").and_then(Value::as_str) {
        if server.get("type")? != "http" || server.contains_key("command") {
            return None;
        }
        let hash = hex::encode(Sha256::digest(url.as_bytes()));
        return Some(format!("<!-- zg http {hash} -->"));
    }
    (is_managed_command(server.get("command")?.as_str()?) && is_stdio_args(server.get("args")?))
        .then(|| "<!-- zg stdio -->".to_owned())
}

pub(super) fn install(
    plan: &mut FileUpdatePlan,
    options: &AgentOptions,
) -> Result<AgentInstallResult, InstallError> {
    let config = update(plan, Some(options))?;
    Ok(AgentInstallResult {
        warning: None,
        config_path: Some(config),
        config_note: None,
    })
}

pub(super) fn uninstall(plan: &mut FileUpdatePlan) -> Result<(), InstallError> {
    update(plan, None).map(|_| ())
}

fn update(
    plan: &mut FileUpdatePlan,
    options: Option<&AgentOptions>,
) -> Result<PathBuf, InstallError> {
    let home = home()?;
    let integration = ManagedMcp {
        agent: Agent::Omp,
        config: home.join("mcp.json"),
        guidance: home.join("AGENTS.md"),
        start: START,
        end: END,
        dedicated: false,
    };
    let config = &integration.config;
    let guidance = plan.read(&integration.guidance, Kind::Guidance)?;
    let source = plan.read(config, Kind::Config)?;
    let mut root = if source.trim().is_empty() {
        Map::new()
    } else {
        let root = parse_json_object(config, &source)?;
        check_jsonc_server_keys(config, &source, "mcpServers", "zvec_grep")?;
        root
    };
    let servers = object_field_mut(&mut root, "mcpServers", false, config)?;
    let current = servers.get("zvec_grep");
    let saved_marker = guidance
        .trim_start_matches('\u{feff}')
        .lines()
        .skip_while(|line| line.trim() != START)
        .nth(1)
        .map(str::trim);
    let managed = current.and_then(Value::as_object).filter(|server| {
        ownership(server).is_some_and(|marker| Some(marker.as_str()) == saved_marker)
    });
    let mut changed = false;
    let block = if let Some(options) = options {
        if current.is_some_and(is_managed_pi_server) {
            return Err(InstallError::Message(format!(
                "Pi already uses {}. Choose a separate directory or run zg --uninstall --target pi first.",
                config.display()
            )));
        }
        if servers.contains_key("zvec-grep") {
            return Err(InstallError::Message(format!(
                "Conflicting zvec-grep MCP server in {}. Remove or rename it before installing zvec_grep for Oh My Pi.",
                config.display()
            )));
        }
        if current.is_some() && managed.is_none() && !options.force {
            return Err(InstallError::Message(format!(
                "Existing unmanaged zvec_grep MCP server found in {}. Re-run with --force to replace it for Oh My Pi.",
                config.display()
            )));
        }
        let mut server = managed.cloned().unwrap_or_default();
        configure_pi_transport(&mut server, options, config, Agent::Omp)?;
        server.entry("enabled").or_insert(json!(true));
        server.insert(
            "timeout".to_owned(),
            json!(options.timeout_seconds.saturating_mul(1000)),
        );
        let marker = ownership(&server).ok_or_else(|| {
            InstallError::Message("Cannot identify the Oh My Pi server launcher".to_owned())
        })?;
        if managed != Some(&server) {
            servers.insert("zvec_grep".to_owned(), Value::Object(server));
            changed = true;
        }
        let body = guidance_body("mcp__", false, "");
        Some(format!("{START}\n{marker}\n{body}\n{END}"))
    } else {
        if managed.is_some() {
            servers.shift_remove("zvec_grep");
            if servers.is_empty() {
                root.shift_remove("mcpServers");
            }
            changed = true;
        }
        None
    };
    if changed {
        write_json_object(plan, config, &root)?;
    }
    integration.plan_guidance(plan, block.as_deref())?;
    Ok(integration.config)
}
