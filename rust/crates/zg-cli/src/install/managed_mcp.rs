use std::{collections::HashSet, fs, io, path::PathBuf};

use serde_json::{Map, Value, json};

use super::{
    Agent, AgentInstallResult, InstallError, atomic_write, check_jsonc_server_keys, ensure_newline,
    jsonc_remove_path, jsonc_set_path, object_field_mut, parse_jsonc_object_options,
    read_if_exists, remove_jsonc_container, resolve_atomic_target,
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
        force: bool,
        body: &str,
        configure: impl FnOnce(&mut Map<String, Value>) -> Result<(), InstallError>,
    ) -> Result<AgentInstallResult, InstallError> {
        let block = format!("{}\n{body}\n{}", self.start, self.end);
        let original = read_if_exists(&self.config)?;
        let next = self.server_config(&original, force, configure)?;
        self.update_files(Some(&block), || {
            if read_if_exists(&self.config)? != original {
                return Err(InstallError::Message(format!(
                    "Configuration changed during installation: {}",
                    self.config.display()
                )));
            }
            if next != original {
                atomic_write(&self.config, &next)?;
            }
            Ok(())
        })?;
        Ok(AgentInstallResult {
            config_path: Some(self.config),
            config_note: None,
        })
    }

    pub fn uninstall(self) -> Result<(), InstallError> {
        self.update_files(None, || {
            remove_jsonc_container(
                &self.config,
                self.agent.label(),
                is_managed,
                "mcpServers",
                true,
            )
        })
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

    fn update_files(
        &self,
        block: Option<&str>,
        write_config: impl FnOnce() -> Result<(), InstallError>,
    ) -> Result<(), InstallError> {
        let path = resolve_atomic_target(&self.guidance, &mut HashSet::new())?;
        let original = match fs::read_to_string(&path) {
            Ok(source) => Some(source),
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(err.into()),
        };
        let source = original.as_deref().unwrap_or_default();
        let next = self.updated_guidance(source, block).ok_or_else(|| {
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
        if self.dedicated
            && next.is_empty()
            && path == self.guidance
            && read_if_exists(&path)?.is_empty()
        {
            fs::remove_file(path)?;
        }
        Ok(())
    }

    fn updated_guidance(&self, source: &str, block: Option<&str>) -> Option<String> {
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
