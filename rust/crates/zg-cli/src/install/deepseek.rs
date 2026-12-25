use std::{collections::BTreeMap, fmt::Write, ops::Range, path::PathBuf};

use serde::Deserialize;
use serde_json::{Value, json};
use serde_saphyr::{
    Spanned,
    granit_parser::{Event, Parser},
};

use super::{
    Agent, AgentInstallResult, AgentOptions, FileUpdatePlan, GUIDANCE_END, GUIDANCE_START,
    InstallError, Kind, McpInstallTransport, expand_home, guidance_block, home_dir,
    managed_mcp::ManagedMcp, non_empty_env, resolve_server_url, stdio_args,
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

fn integration() -> ManagedMcp {
    ManagedMcp {
        agent: Agent::DeepSeek,
        config: config_path(),
        guidance: home().join("AGENTS.md"),
        start: GUIDANCE_START,
        end: GUIDANCE_END,
        dedicated: false,
    }
}

pub(super) fn install(
    plan: &mut FileUpdatePlan,
    options: &AgentOptions,
) -> Result<AgentInstallResult, InstallError> {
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
    let settings = render_config(&config, options.token_env.as_deref());
    let files = integration();
    update(plan, &files, Some(&settings), options.force)?;
    Ok(AgentInstallResult {
        config_path: Some(files.config),
        ..AgentInstallResult::default()
    })
}

pub(super) fn uninstall(plan: &mut FileUpdatePlan) -> Result<(), InstallError> {
    update(plan, &integration(), None, false)
}

fn update(
    plan: &mut FileUpdatePlan,
    files: &ManagedMcp,
    settings: Option<&str>,
    force: bool,
) -> Result<(), InstallError> {
    let guidance = settings.map(|_| guidance_block("mcp__zvec_grep__", false, ""));
    files.plan_guidance(plan, guidance.as_deref())?;
    let path = &files.config;
    let source = plan.read(path, Kind::Config)?;
    let next = Patch::parse(&source)
        .and_then(|document| document.edit(settings, force))
        .map_err(|error| InstallError::Message(format!("{}: {error}", path.display())))?;
    if source != next {
        plan.write(path, Kind::Config, next)?;
    }
    Ok(())
}

fn render_config(config: &Value, token_env: Option<&str>) -> String {
    let mut fields = config.to_string();
    if let Some(name) = token_env {
        fields.pop();
        let expression = json!(format!(r#""Bearer " + process.env.{name}"#));
        let _ = write!(
            fields,
            r#", "headers": {{Authorization: !!js {expression}}}}}"#
        );
    }
    fields
}

type Fields = BTreeMap<String, Spanned<Value>>;

#[derive(Deserialize)]
struct Insert {
    insert: [Client; 1],
}

#[derive(Deserialize)]
struct Client {
    config: Spanned<Fields>,
}

// Collection start spans cover only the opening token. Follow the matching end
// event, ignoring synthetic block ends that point past trailing comments.
fn node_range(source: &str, start: usize) -> Result<Range<usize>, InstallError> {
    let mut depth = 0;
    let mut end = start;
    for item in Parser::new_from_str(source) {
        let (event, span) = item.map_err(|_| ambiguous())?;
        let range = span.byte_range().ok_or_else(ambiguous)?;
        if range.start < start {
            continue;
        }
        if depth == 0 && range.start != start {
            return Err(ambiguous());
        }
        if !range.is_empty() {
            end = range.end;
        }
        match event {
            Event::MappingStart { .. } | Event::SequenceStart { .. } => depth += 1,
            Event::MappingEnd { .. } | Event::SequenceEnd { .. } if depth > 0 => depth -= 1,
            Event::Scalar { .. } => {}
            _ if depth == 0 => continue,
            _ => {}
        }
        if depth == 0 && end > start {
            return Ok(start..end);
        }
    }
    Err(ambiguous())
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
                if entry["id"] != ID
                    || entry["name"] != CLIENT
                    || entry["config"]["serverName"] != SERVER
                {
                    continue;
                }
                if !dedicated(&row.value) || managed.is_some() {
                    return Err(ambiguous());
                }
                managed = Some(index);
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

    pub(super) fn edit(&self, settings: Option<&str>, force: bool) -> Result<String, InstallError> {
        let target = if settings.is_some() {
            self.install_target(force)?
        } else {
            self.managed
        };
        let mut next = self.source.to_owned();
        let mut expected: Vec<_> = self.rows.iter().map(|v| v.value.clone()).collect();
        // A dedicated insert leaves inherited manager settings intact.
        let row = settings.map(|config| {
            format!("{{insert: [{{id: {ID}, name: '{CLIENT}', config: {config}}}]}}")
        });
        if let Some(i) = target {
            let range = node_range(self.source, offset(&self.rows[i])?)?;
            if let Some(settings) = settings
                && self.managed.is_some()
            {
                let current = &mut expected[i]["insert"][0]["config"];
                self.update_settings(&mut next, range, current, settings)?;
                return checked(next, &expected);
            }
            if let Some(row) = &row {
                next.replace_range(range, row);
            } else {
                self.remove(&mut next, i, range)?;
            }
            expected.remove(i);
        } else if let Some(row) = &row {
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
                serde_saphyr::from_str(&row).map_err(|_| ambiguous())?,
            );
        }
        checked(next, &expected)
    }

    fn update_settings(
        &self,
        next: &mut String,
        range: Range<usize>,
        current: &mut Value,
        settings: &str,
    ) -> Result<(), InstallError> {
        let row: Insert =
            serde_saphyr::from_str(&self.source[range.clone()]).map_err(|_| ambiguous())?;
        let fields = &row.insert[0].config;
        let start = range.start + offset(fields)?;
        let desired: Value = serde_saphyr::from_str(settings).map_err(|_| ambiguous())?;
        if current["transport"] != desired["transport"] || current["url"] != desired["url"] {
            // Never carry authentication or subprocess settings across endpoints.
            next.replace_range(node_range(self.source, start)?, settings);
            *current = desired;
            return Ok(());
        }

        // Edit only requested fields. In particular, reserializing a user-supplied
        // environment or header would turn tagged expressions into plain strings.
        let mut edits = Vec::new();
        let wanted: Fields = serde_saphyr::from_str(settings).map_err(|_| ambiguous())?;
        for (key, field) in wanted {
            if key == "headers" {
                if current.get("oauth").is_some() {
                    return Err(InstallError::Message(
                        "Cannot set --mcp-token-env while OAuth is configured for zvec_grep."
                            .to_owned(),
                    ));
                }
                if let Some(old) = fields.value.get(&key) {
                    edits.push(authorization_edit(
                        self.source,
                        range.start + offset(old)?,
                        &mut current[&key],
                        &field.value["Authorization"],
                    )?);
                    continue;
                }
            }
            if current.get(&key) == Some(&field.value) {
                continue;
            }
            let value = &settings[node_range(settings, offset(&field)?)?];
            if let Some(old) = fields.value.get(&key) {
                let at = range.start + offset(old)?;
                edits.push((node_range(self.source, at)?, value.to_owned()));
            } else {
                edits.push(insert_field(self.source, start, &key, value)?);
            }
            current[key] = field.value;
        }
        edits.sort_by_key(|(range, _)| std::cmp::Reverse(range.start));
        for (range, value) in edits {
            next.replace_range(range, &value);
        }
        Ok(())
    }

    fn remove(
        &self,
        next: &mut String,
        i: usize,
        mut range: Range<usize>,
    ) -> Result<(), InstallError> {
        if self.flow {
            let after = self.source[range.end..].trim_start();
            if after.starts_with(',') {
                range.end = self.source.len() - after.len() + 1;
            } else if i > 0 {
                let before = self.source[..range.start].trim_end();
                range.start = before.strip_suffix(',').ok_or_else(ambiguous)?.len();
            }
            next.replace_range(range, "");
            return Ok(());
        }
        let dash = self.source[..range.start]
            .trim_end()
            .strip_suffix('-')
            .ok_or_else(ambiguous)?
            .len();
        if self.rows.len() == 1 {
            // An empty document fails to boot. Keep a valid empty patch list.
            next.replace_range(dash..range.end, "[]");
        } else {
            let line = self.source[..dash].rfind('\n').map_or(0, |n| n + 1);
            range.start = if self.source[line..dash].trim().is_empty() {
                line
            } else {
                dash
            };
            let rest = &self.source[range.end..];
            range.end += if rest.starts_with("\r\n") {
                2
            } else {
                usize::from(rest.starts_with('\n'))
            };
            next.replace_range(range, "");
        }
        Ok(())
    }
}

fn insert_field(
    source: &str,
    start: usize,
    key: &str,
    value: &str,
) -> Result<(Range<usize>, String), InstallError> {
    if source[start..].starts_with('{') {
        return Ok((start + 1..start + 1, format!("{key}: {value}, ")));
    }
    let indent = source[..start].rsplit('\n').next().unwrap_or_default();
    if !indent.trim().is_empty() {
        return Err(ambiguous());
    }
    Ok((start..start, format!("{key}: {value}\n{indent}")))
}

fn authorization_edit(
    source: &str,
    start: usize,
    headers: &mut Value,
    expression: &Value,
) -> Result<(Range<usize>, String), InstallError> {
    let range = node_range(source, start)?;
    let base = if source[start..].starts_with('{') {
        start
    } else {
        source[..start].rfind('\n').map_or(0, |n| n + 1)
    };
    let fields: Fields =
        serde_saphyr::from_str(&source[base..range.end]).map_err(|_| ambiguous())?;
    let mut matches = fields
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("Authorization"));
    let Some((name, old)) = matches.next() else {
        headers["Authorization"] = expression.clone();
        return insert_field(
            source,
            start,
            "Authorization",
            &format!("!!js {expression}"),
        );
    };
    if matches.next().is_some() || !old.value.is_string() {
        return Err(ambiguous());
    }
    // Scalar spans start after the tag. Keep a pre-existing expression tag exactly once.
    let at = base + offset(old)?;
    let before = source[..at].trim_end();
    let value = if before.ends_with("!!js") {
        expression.to_string()
    } else if before.ends_with(':') {
        format!("!!js {expression}")
    } else {
        return Err(ambiguous());
    };
    headers[name] = expression.clone();
    Ok((node_range(source, at)?, value))
}

// Confirm the edit changes only the intended entry, even with custom YAML syntax.
fn checked(next: String, expected: &[Value]) -> Result<String, InstallError> {
    let actual: Vec<Value> = serde_saphyr::from_str(&next).map_err(|_| ambiguous())?;
    if actual != expected {
        return Err(ambiguous());
    }
    Ok(next)
}

fn dedicated(row: &Value) -> bool {
    row.as_object().is_some_and(|map| map.len() == 1)
        && row["insert"]
            .as_array()
            .is_some_and(|entries| entries.len() == 1)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn concurrent_saves_prevent_publishing_either_profile_file() {
        let settings = r#"{"serverName":"zvec_grep","transport":"stdio","command":"zg"}"#;
        let dir = tempfile::tempdir().expect("temporary profile");
        let files = ManagedMcp {
            config: dir.path().join("cordis.patch.yml"),
            guidance: dir.path().join("AGENTS.md"),
            ..integration()
        };
        fs::write(&files.guidance, "User notes\n").expect("guidance");
        let mut plan = FileUpdatePlan::default();
        update(&mut plan, &files, Some(settings), false).expect("plan install");
        assert_eq!(
            fs::read(&files.guidance).expect("unpublished"),
            b"User notes\n"
        );
        fs::write(&files.guidance, "New notes\n").expect("editor save");
        let error = plan.commit().expect_err("guidance changed");
        assert!(error.to_string().contains("AGENTS.md"));
        assert_eq!(fs::read(&files.guidance).expect("saved"), b"New notes\n");
        assert!(!files.config.exists());

        let mut plan = FileUpdatePlan::default();
        update(&mut plan, &files, Some(settings), false).expect("retry install");
        plan.commit().expect("install");
        let installed = fs::read(&files.guidance).expect("installed guidance");
        let mut plan = FileUpdatePlan::default();
        update(&mut plan, &files, None, false).expect("plan uninstall");
        fs::write(&files.config, "[] # saved\n").expect("editor save");
        let error = plan.commit().expect_err("config changed");
        assert!(error.to_string().contains("cordis.patch.yml"));
        assert_eq!(fs::read(&files.config).expect("user save"), b"[] # saved\n");
        assert_eq!(fs::read(&files.guidance).expect("unchanged"), installed);
    }
}
