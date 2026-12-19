use std::{fmt::Write, path::PathBuf};

use serde_json::{Value, json};
use serde_saphyr::Spanned;

use super::{
    AgentInstallResult, AgentOptions, GUIDANCE_END, GUIDANCE_START, InstallError,
    McpInstallTransport, atomic_write, expand_home, guidance_block, home_dir, non_empty_env,
    read_if_exists, resolve_server_url, stdio_args, update_with_guidance,
};

const CLIENT: &str = "@deepseek-ai/dsh-mcp-client";
const ID: &str = "zg-managed-mcp";
const SERVER: &str = "zvec_grep";

pub(super) fn home() -> PathBuf {
    non_empty_env("DSH_HOME").map_or_else(|| home_dir().join(".dsh"), |s| expand_home(&s))
}

pub(super) fn config_path() -> PathBuf {
    home().join("cordis.patch.yml")
}

pub(super) fn install(options: &AgentOptions) -> Result<AgentInstallResult, InstallError> {
    let timeout = options
        .timeout_seconds
        .checked_mul(1000)
        .filter(|ms| i32::try_from(*ms).is_ok())
        .ok_or_else(|| InstallError::Message("MCP timeout exceeds the timer limit".to_owned()))?;
    let mut config = json!({"serverName": SERVER, "toolCallTimeoutMs": timeout});
    match options.transport {
        McpInstallTransport::Stdio => {
            config["transport"] = json!("stdio");
            config["command"] = json!(options.command());
            config["args"] = json!(stdio_args(options.toolset));
        }
        McpInstallTransport::Http => {
            config["transport"] = json!("streamable-http");
            config["url"] = json!(resolve_server_url()?);
        }
    }
    let row = server_row(&config, options.token_env.as_deref());
    let guidance = guidance_block("mcp__zvec_grep__", false, "");
    update(Some(&row), Some(&guidance), options.force)?;
    Ok(AgentInstallResult {
        config_path: Some(config_path()),
        config_note: None,
    })
}

pub(super) fn uninstall() -> Result<(), InstallError> {
    update(None, None, false)
}

fn update(row: Option<&str>, guidance: Option<&str>, force: bool) -> Result<(), InstallError> {
    let path = config_path();
    let source = read_if_exists(&path)?;
    let next = Patch::parse(&source)
        .and_then(|document| document.edit(row, force))
        .map_err(|error| InstallError::Message(format!("{}: {error}", path.display())))?;
    update_with_guidance(
        &home().join("AGENTS.md"),
        (GUIDANCE_START, GUIDANCE_END),
        guidance,
        || {
            if source != next {
                atomic_write(&path, &next)?;
            }
            Ok(())
        },
    )
}

// A separate insert leaves the manager's inherited server map intact. Flow
// mappings can be inserted into either a block list or an inline YAML list.
pub(super) fn server_row(config: &Value, token_env: Option<&str>) -> String {
    let mut fields = config.to_string();
    if let Some(name) = token_env {
        fields.pop();
        let _ = write!(
            fields,
            r#", "headers": {{Authorization: !!js '"Bearer " + process.env.{name}'}}}}"#
        );
    }
    format!("{{insert: [{{id: {ID}, name: '{CLIENT}', config: {fields}}}]}}")
}

pub(super) struct Patch<'a> {
    source: &'a str,
    rows: Vec<Spanned<Value>>,
    start: usize,
    flow: bool,
    managed: Option<usize>,
}

fn offset<T>(node: &Spanned<T>) -> Result<usize, InstallError> {
    node.referenced
        .span()
        .byte_offset()
        .and_then(|offset| usize::try_from(offset).ok())
        .ok_or_else(ambiguous)
}

fn ambiguous() -> InstallError {
    InstallError::Message(
        "Cannot safely edit the MCP patch. Check for conflicting zvec_grep entries.".to_owned(),
    )
}

impl<'a> Patch<'a> {
    pub(super) fn parse(source: &'a str) -> Result<Self, InstallError> {
        let empty = source
            .trim_start_matches('\u{feff}')
            .lines()
            .all(|line| line.trim().is_empty() || line.trim_start().starts_with('#'));
        let (rows, start) = if empty {
            (Vec::new(), source.len())
        } else {
            let root: Spanned<Vec<Spanned<Value>>> = serde_saphyr::from_str(source)
                .map_err(|_| InstallError::Message("Expected a YAML patch list".to_owned()))?;
            let start = offset(&root)?;
            (root.value, start)
        };
        let mut managed = None;
        for (index, row) in rows.iter().enumerate() {
            if !row.value.is_object() {
                return Err(InstallError::Message(
                    "Expected a list of YAML patch mappings".to_owned(),
                ));
            }
            let Some(entries) = row.value["insert"].as_array() else {
                continue;
            };
            for entry in entries {
                if entry["id"] == ID
                    && entry["name"] == CLIENT
                    && entry["config"]["serverName"] == SERVER
                    && (!dedicated(&row.value) || managed.replace(index).is_some())
                {
                    return Err(ambiguous());
                }
            }
        }
        Ok(Self {
            source,
            rows,
            start,
            flow: source.get(start..).is_some_and(|s| s.starts_with('[')),
            managed,
        })
    }

    pub(super) fn server(&self) -> Option<&Value> {
        self.managed
            .map(|i| &self.rows[i].value["insert"][0]["config"])
    }

    fn install_target(&self, force: bool) -> Result<Option<usize>, InstallError> {
        let mut target = self.managed;
        for (index, row) in self.rows.iter().enumerate() {
            if Some(index) == self.managed {
                continue;
            }
            let value = &row.value;
            let entries = value["insert"].as_array().map_or(&[][..], Vec::as_slice);
            for entry in std::iter::once(value).chain(entries) {
                let config = &entry["config"];
                if entry["id"] == ID || config["servers"].get(SERVER).is_some() {
                    return Err(ambiguous());
                }
                if config["serverName"] == SERVER {
                    if target.is_some() || !dedicated(value) || entry["name"] != CLIENT {
                        return Err(ambiguous());
                    }
                    if !force {
                        return Err(InstallError::Message(
                            "Unmanaged zvec_grep server found. Re-run with --force to replace it."
                                .to_owned(),
                        ));
                    }
                    target = Some(index);
                }
            }
        }
        Ok(target)
    }

    pub(super) fn edit(&self, row: Option<&str>, force: bool) -> Result<String, InstallError> {
        let target = if row.is_some() {
            self.install_target(force)?
        } else {
            self.managed
        };
        let mut next = self.source.to_owned();
        let mut expected: Vec<_> = self.rows.iter().map(|v| v.value.clone()).collect();
        if let Some(i) = target {
            self.replace(&mut next, i, row)?;
            expected.remove(i);
        } else if let Some(row) = row {
            if self.flow {
                let separator = if self.rows.is_empty() { "" } else { "," };
                next.insert_str(self.start + 1, &format!("{row}{separator}"));
            } else {
                let prefix = if self.rows.is_empty() && !next.is_empty() && !next.ends_with('\n') {
                    "\n"
                } else {
                    ""
                };
                let indent = self.source[..self.start]
                    .rsplit('\n')
                    .next()
                    .unwrap_or_default()
                    .trim_start_matches('\u{feff}');
                let indent = if indent.trim().is_empty() { indent } else { "" };
                next.insert_str(self.start, &format!("{prefix}- {row}\n{indent}"));
            }
        } else {
            return Ok(next);
        }
        if let Some(row) = row {
            expected.insert(
                target.unwrap_or(0),
                serde_saphyr::from_str(row).map_err(|_| ambiguous())?,
            );
        }
        // Confirm the edit changes only the intended entry, even with custom YAML syntax.
        let actual: Vec<Value> = serde_saphyr::from_str(&next).map_err(|_| ambiguous())?;
        if actual != expected {
            return Err(ambiguous());
        }
        Ok(next)
    }

    fn replace(&self, next: &mut String, i: usize, row: Option<&str>) -> Result<(), InstallError> {
        let start = offset(&self.rows[i])?;
        let following = self.rows.get(i + 1).map(offset).transpose()?;
        let text = self
            .source
            .get(start..following.unwrap_or(self.source.len()))
            .ok_or_else(ambiguous)?;
        if self.flow {
            let separator = if following.is_some() { ',' } else { ']' };
            let stop = text.rfind(separator).ok_or_else(ambiguous)?;
            let mut range = start..start + stop;
            if row.is_none() && following.is_some() {
                range.end += 1;
            } else if row.is_none() && i > 0 {
                range.start = self.source[..start].rfind(',').ok_or_else(ambiguous)?;
            }
            next.replace_range(range, row.unwrap_or_default());
        } else {
            let dash = self.source[..start]
                .trim_end()
                .strip_suffix('-')
                .ok_or_else(ambiguous)?
                .len();
            let mut stop = start;
            let mut pos = start;
            for line in text.split_inclusive('\n') {
                if line.trim() == "-" || line.trim() == "..." {
                    break;
                }
                pos += line.len();
                if !line.trim().is_empty() && !line.trim_start().starts_with('#') {
                    stop = pos;
                }
            }
            if let Some(row) = row {
                next.replace_range(dash..stop, &format!("- {row}\n"));
            } else if self.rows.len() == 1 {
                // An empty document fails to boot. Keep a valid empty patch list.
                next.replace_range(dash..stop, "[]\n");
            } else {
                let line = self.source[..dash].rfind('\n').map_or(0, |n| n + 1);
                let line = if self.source[line..dash].trim().is_empty() {
                    line
                } else {
                    dash
                };
                next.replace_range(line..stop, "");
            }
        }
        Ok(())
    }
}

fn dedicated(row: &Value) -> bool {
    row.as_object().is_some_and(|map| map.len() == 1)
        && row["insert"]
            .as_array()
            .is_some_and(|entries| entries.len() == 1)
}
