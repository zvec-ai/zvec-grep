use std::path::PathBuf;

use serde_json::{Map, Value, json};

use super::{
    Agent, AgentInstallResult, FileUpdatePlan, InstallError, Kind, check_jsonc_server_keys,
    ensure_newline, jsonc_remove_path, jsonc_set_path, object_field_mut,
    parse_jsonc_object_options, remove_jsonc_container,
};

const MANAGED_KEY: &str = "x-zvec-grep-managed";

pub(super) struct ManagedMcp {
    pub agent: Agent,
    pub config: PathBuf,
    pub guidance: PathBuf,
    pub start: &'static str,
    pub end: &'static str,
    pub dedicated: bool,
}

fn is_managed(server: &Value) -> bool {
    server.get(MANAGED_KEY).and_then(Value::as_bool) == Some(true)
}

impl ManagedMcp {
    pub fn install(
        self,
        plan: &mut FileUpdatePlan,
        force: bool,
        body: &str,
        configure: impl FnOnce(&mut Map<String, Value>) -> Result<(), InstallError>,
    ) -> Result<AgentInstallResult, InstallError> {
        let block = format!("{}\n{body}\n{}", self.start, self.end);
        self.plan_guidance(plan, Some(&block))?;
        let original = plan.read(&self.config, Kind::Config)?;
        let next = self.server_config(&original, force, configure)?;
        if next != original {
            plan.write(&self.config, Kind::Config, next)?;
        }
        Ok(AgentInstallResult {
            warning: None,
            config_path: Some(self.config),
            config_note: None,
        })
    }

    pub fn uninstall(self, plan: &mut FileUpdatePlan) -> Result<(), InstallError> {
        self.plan_guidance(plan, None)?;
        remove_jsonc_container(
            plan,
            &self.config,
            self.agent.label(),
            is_managed,
            "mcpServers",
            true,
        )
    }

    fn server_config(
        &self,
        source: &str,
        force: bool,
        configure: impl FnOnce(&mut Map<String, Value>) -> Result<(), InstallError>,
    ) -> Result<String, InstallError> {
        let path = &self.config;
        let label = self.agent.label();
        let source = if source.trim().is_empty() {
            "{}\n"
        } else {
            source
        };
        let mut root = parse_jsonc_object_options(path, source, label, true)?;
        check_jsonc_server_keys(path, source, "mcpServers", "zvec_grep")?;
        let servers = object_field_mut(&mut root, "mcpServers", false, path)?;
        if self.agent == Agent::Kiro && servers.contains_key("zvec-grep") {
            return Err(InstallError::Message(format!(
                "Conflicting zvec-grep MCP server in {}. Rename or remove it before installing zvec_grep for {label}.",
                path.display()
            )));
        }
        let current = servers.get("zvec_grep");
        let managed = current.filter(|server| is_managed(server));
        if current.is_some() && managed.is_none() && !force {
            return Err(InstallError::Message(format!(
                "Existing unmanaged zvec_grep MCP server found in {}. Re-run with --force to replace it for {label}.",
                path.display()
            )));
        }
        let existing = managed.and_then(Value::as_object);
        let mut server = existing.cloned().unwrap_or_default();
        configure(&mut server)?;
        server.insert(MANAGED_KEY.to_owned(), json!(true));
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
            parse_jsonc_object_options(path, &next, label, true)?;
            next = ensure_newline(next);
        }
        Ok(next)
    }

    pub(super) fn plan_guidance(
        &self,
        plan: &mut FileUpdatePlan,
        block: Option<&str>,
    ) -> Result<(), InstallError> {
        let path = &self.guidance;
        let source = plan.read(path, Kind::Guidance)?;
        let next = self.updated_guidance(&source, block).ok_or_else(|| {
            InstallError::Message(format!(
                "Unpaired zvec-grep guidance markers in {}",
                path.display()
            ))
        })?;
        // Keep guidance private until the config succeeds. A failed config must never
        // require restoring or deleting a path that an editor could have replaced.
        if next != source {
            if self.dedicated && next.is_empty() {
                plan.delete_guidance(path)?;
            } else {
                plan.write(path, Kind::Guidance, next)?;
            }
        }
        Ok(())
    }

    pub(super) fn updated_guidance(&self, source: &str, block: Option<&str>) -> Option<String> {
        let (bom, text) = source
            .strip_prefix('\u{feff}')
            .map_or(("", source), |s| ("\u{feff}", s));
        let mut result = String::from(bom);
        let mut replacement = block.map(|block| format!("{block}\n"));
        let mut inside = false;
        for line in text.split_inclusive('\n') {
            match line.trim() {
                marker if marker == self.start && !inside => {
                    if let Some(block) = replacement.take() {
                        result.push_str(&block);
                    }
                    inside = true;
                }
                marker if marker == self.end && inside => inside = false,
                marker if marker == self.start || marker == self.end => return None,
                _ if !inside => result.push_str(line),
                _ => {}
            }
        }
        if let Some(block) = replacement {
            if self.dedicated && !text.is_empty() {
                if !result.ends_with('\n') {
                    result.push('\n');
                }
                result.push_str(&block);
            } else {
                result.insert_str(bom.len(), &block);
            }
        }
        (!inside).then_some(result)
    }
}
