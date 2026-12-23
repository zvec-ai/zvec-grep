use std::path::PathBuf;

use serde_json::{Value, json};

use super::{
    Agent, AgentInstallResult, AgentOptions, FileUpdatePlan, InstallError, McpInstallTransport,
    guidance_body, home_dir, managed_mcp::ManagedMcp, resolve_server_url, stdio_args,
};

const GUIDANCE_START: &str = "<!-- ZVEC_GREP_AGY_START -->";
const GUIDANCE_END: &str = "<!-- ZVEC_GREP_AGY_END -->";

pub(super) fn config_path() -> PathBuf {
    home_dir().join(".gemini/config/mcp_config.json")
}

fn integration() -> ManagedMcp {
    ManagedMcp {
        agent: Agent::Antigravity,
        config: config_path(),
        guidance: home_dir().join(".gemini/AGENTS.md"),
        start: GUIDANCE_START,
        end: GUIDANCE_END,
        dedicated: false,
    }
}

pub(super) fn install(
    plan: &mut FileUpdatePlan,
    options: &AgentOptions,
) -> Result<AgentInstallResult, InstallError> {
    let body = guidance_body(
        "",
        false,
        "\nUse the tool names below with `call_mcp_tool` on the `zvec_grep` server when tools are lazy-loaded.\n",
    );
    integration().install(plan, options.force, &body, |server| {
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

pub(super) fn uninstall(plan: &mut FileUpdatePlan) -> Result<(), InstallError> {
    integration().uninstall(plan)
}

#[cfg(test)]
mod tests {
    use super::super::Kind;
    use super::*;
    use std::{fs, path::Path};

    fn files(path: &Path) -> ManagedMcp {
        ManagedMcp {
            guidance: path.to_owned(),
            ..integration()
        }
    }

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
            let saved = files(&path)
                .updated_guidance(original.unwrap_or_default(), change)
                .expect("valid block");
            let mut plan = FileUpdatePlan::default();
            files(&path)
                .plan_guidance(&mut plan, change)
                .expect("plan guidance");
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
            files(&path)
                .plan_guidance(&mut plan, Some("managed"))
                .expect("plan guidance");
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
        let error = files(&path)
            .plan_guidance(&mut FileUpdatePlan::default(), None)
            .expect_err("unpaired marker");
        assert!(error.to_string().contains("Unpaired"));
        assert_eq!(fs::read_to_string(path).expect("guidance"), GUIDANCE_START);
    }
}
