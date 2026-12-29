use std::{
    collections::{BTreeSet, HashSet},
    env, fs,
    io::{self, IsTerminal, Write},
    path::{Path, PathBuf},
};

use crossterm::{
    cursor::{Hide, MoveToColumn, MoveUp, Show},
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    queue,
    terminal::{self, Clear, ClearType},
};
use serde_json::{Map, Value, json};
use thiserror::Error;

use crate::{
    ColorMode, InstallArgs, McpInstallTransport, McpToolset, MessageKind, UninstallArgs,
    theme::{StatusTheme, clean, display_path},
    write_message,
};

mod antigravity;
mod deepseek;
mod file_plan;
mod kiro;
mod managed_mcp;
mod omp;
mod upgrade;

use file_plan::{FileUpdatePlan, Kind};
pub use upgrade::{
    IntegrationLaunch, IntegrationUpgradeEntry, IntegrationUpgradeEntryKind,
    IntegrationUpgradeReport, IntegrationUpgradeSummary, execute_upgrade_installed,
    upgrade_installed, write_integration_upgrade_entry, write_integration_upgrade_summary,
};

const CONFIG_START: &str = "# ZVEC_GREP_START";
const CONFIG_END: &str = "# ZVEC_GREP_END";
const GROK_PERMISSION_START: &str = "# ZVEC_GREP_PERMISSION_START";
const GROK_PERMISSION_END: &str = "# ZVEC_GREP_PERMISSION_END";
const GUIDANCE_START: &str = "<!-- ZVEC_GREP_START -->";
const GUIDANCE_END: &str = "<!-- ZVEC_GREP_END -->";
const CLAUDE_PERMISSION: &str = "mcp__zvec_grep__*";
const QODER_TOOLS: [&str; 5] = [
    "zvec_grep_search",
    "zvec_grep_rg",
    "zvec_grep_callers",
    "zvec_grep_callees",
    "zvec_grep_find_definition",
];
// Persisted ownership markers stay stable across CLI grammar migrations.
const QODER_DESCRIPTION: &str = "Managed by zg install";
const QODER_OWNERSHIP_PREFIX: &str = "Managed by zg install; managed permissions=";
const VSCODE_INSTRUCTIONS_FILE: &str = "zvec-grep.instructions.md";
const VSCODE_FRONTMATTER: &str = "---\napplyTo: '**'\n---\n";
const PI_DESCRIPTION: &str =
    "Workspace semantic search and exact text lookup. Managed by zg install.";
const PI_CONTEXT_FILES: [&str; 5] = [
    "AGENTS.override.md",
    "AGENTS.md",
    "AGENTS.MD",
    "CLAUDE.md",
    "CLAUDE.MD",
];

#[derive(Debug, Error)]
pub enum InstallError {
    #[error("{0}")]
    Message(String),
    #[error(transparent)]
    Config(#[from] zg_engine::EngineError),
    #[error("installer I/O failed: {0}")]
    Io(#[from] io::Error),
    #[error("installer JSON failed: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Clone, Debug)]
pub struct InstallOutcome {
    pub agent_labels: Vec<&'static str>,
    pub transport: McpInstallTransport,
    pub mcp_toolset: Option<McpToolset>,
    claude_guidance: Option<PathBuf>,
}

impl InstallOutcome {
    /// Shortens the managed guidance after startup confirms support in the connected server.
    ///
    /// # Errors
    /// Returns an error when the guidance file cannot be updated.
    pub fn compact_claude_guidance(&self) -> Result<(), InstallError> {
        if let Some(path) = &self.claude_guidance {
            let mut plan = FileUpdatePlan::default();
            write_guidance(
                &mut plan,
                path,
                &format!(
                    "{GUIDANCE_START}\n## zvec-grep\n\nFollow the connected zvec-grep MCP server instructions and the zvec_grep_search tool description for workspace retrieval, search routing, and index lifecycle.\n{GUIDANCE_END}"
                ),
            )?;
            plan.commit()?;
        }
        Ok(())
    }

    #[must_use]
    pub const fn installed_claude(&self) -> bool {
        self.claude_guidance.is_some()
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Agent {
    Claude,
    Codex,
    OpenCode,
    Cursor,
    Qwen,
    Qoder,
    Copilot,
    VsCode,
    Grok,
    Pi,
    Antigravity,
    Kiro,
    Omp,
    DeepSeek,
}

impl Agent {
    const ALL: [Self; 14] = [
        Self::Claude,
        Self::Codex,
        Self::OpenCode,
        Self::Cursor,
        Self::Qwen,
        Self::Qoder,
        Self::Copilot,
        Self::VsCode,
        Self::Grok,
        Self::Pi,
        Self::Antigravity,
        Self::Kiro,
        Self::Omp,
        Self::DeepSeek,
    ];

    const fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Codex => "Codex",
            Self::OpenCode => "OpenCode",
            Self::Cursor => "Cursor",
            Self::Qwen => "Qwen Code",
            Self::Qoder => "Qoder",
            Self::Copilot => "GitHub Copilot",
            Self::VsCode => "VS Code",
            Self::Grok => "Grok Build",
            Self::Pi => "Pi",
            Self::Antigravity => "Antigravity",
            Self::Kiro => "Kiro",
            Self::Omp => "Oh My Pi",
            Self::DeepSeek => "DeepSeek Harness",
        }
    }

    const fn id(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::OpenCode => "opencode",
            Self::Cursor => "cursor",
            Self::Qwen => "qwen",
            Self::Qoder => "qoder",
            Self::Copilot => "copilot",
            Self::VsCode => "vscode",
            Self::Grok => "grok",
            Self::Pi => "pi",
            Self::Antigravity => "antigravity",
            Self::Kiro => "kiro",
            Self::Omp => "omp",
            Self::DeepSeek => "deepseek",
        }
    }
}

#[derive(Clone, Debug)]
struct AgentOptions {
    launcher: Option<PathBuf>,
    force: bool,
    transport: McpInstallTransport,
    toolset: Option<McpToolset>,
    timeout_seconds: u64,
    token_env: Option<String>,
}

impl AgentOptions {
    fn command(&self) -> std::borrow::Cow<'_, str> {
        self.launcher.as_ref().map_or_else(
            || std::borrow::Cow::Borrowed("zg"),
            |path| path.to_string_lossy(),
        )
    }

    fn command_array(&self) -> Vec<String> {
        let mut command: Vec<_> = stdio_command(self.toolset)
            .into_iter()
            .map(str::to_owned)
            .collect();
        command[0] = self.command().into_owned();
        command
    }
}

/// Installs the selected agent integrations and returns daemon startup choices.
///
/// # Errors
///
/// Returns an error when target selection, configuration validation, or an
/// atomic file update fails.
pub fn execute_install(args: &InstallArgs) -> Result<InstallOutcome, InstallError> {
    let detected = detect_agents();
    let agents = resolve_agents(
        args.targets.iter().chain(&args.positional_targets),
        args.yes,
        &detected,
        "install",
    )?;
    if agents.is_empty() {
        writeln!(crate::stdout(), "No agent integrations selected.")?;
        return Ok(InstallOutcome {
            agent_labels: Vec::new(),
            transport: args.transport.unwrap_or_default(),
            mcp_toolset: args.mcp_toolset,
            claude_guidance: None,
        });
    }
    if agents.contains(&Agent::Omp)
        && agents.contains(&Agent::Pi)
        && omp::same_directory(&resolve_pi_home()?, &omp::home()?)
    {
        return Err(InstallError::Message(
            "Pi and Oh My Pi need separate agent directories. Unset PI_CODING_AGENT_DIR or select only one target.".to_owned(),
        ));
    }
    let transport = resolve_transport(args.transport, args.yes)?;
    if agents.contains(&Agent::Antigravity) && args.mcp_token_env.is_some() {
        return Err(InstallError::Message(
            "Antigravity does not support --mcp-token-env in its global MCP config. Use stdio or configure HTTP authentication in Antigravity.".to_owned(),
        ));
    }
    let options = AgentOptions {
        launcher: args.launcher.clone(),
        force: args.force,
        transport,
        toolset: args.mcp_toolset,
        timeout_seconds: args.mcp_tool_timeout_seconds,
        token_env: args.mcp_token_env.clone(),
    };

    writeln!(crate::stdout(), "Installing integrations\n")?;
    let mut plan = FileUpdatePlan::default();
    let mut results = Vec::new();
    for agent in &agents {
        results.push(install_agent(&mut plan, *agent, &options)?);
    }
    plan.commit()?;
    for (agent, result) in agents.iter().zip(results) {
        if let Some(warning) = result.warning {
            install_warning(&warning);
        }
        write_installed(
            &mut crate::stdout(),
            agent.label(),
            result.config_path.as_deref(),
            result.config_note.as_deref(),
            crate::stdout_supports_ansi(),
            ColorMode::Auto,
        )?;
    }

    Ok(InstallOutcome {
        agent_labels: agents.iter().map(|agent| agent.label()).collect(),
        transport,
        mcp_toolset: args.mcp_toolset,
        claude_guidance: agents
            .contains(&Agent::Claude)
            .then(|| claude_config_dir().join("CLAUDE.md")),
    })
}

/// Removes only zvec-grep-managed agent configuration.
///
/// # Errors
///
/// Returns an error when an existing configuration is invalid or a file update
/// fails.
pub fn execute_uninstall(args: &UninstallArgs) -> Result<(), InstallError> {
    let detected = detect_agents();
    let agents = resolve_agents(
        args.targets.iter().chain(&args.positional_targets),
        args.yes,
        &detected,
        "uninstall",
    )?;
    if agents.is_empty() {
        writeln!(crate::stdout(), "No agent integrations selected.")?;
        return Ok(());
    }

    writeln!(crate::stdout(), "Removing integrations\n")?;
    let theme = install_theme();
    let mut plan = FileUpdatePlan::default();
    for agent in &agents {
        uninstall_agent(&mut plan, *agent)?;
    }
    plan.commit()?;
    for agent in agents {
        writeln!(
            crate::stdout(),
            "{} {} removed",
            theme.success("✓"),
            agent.label()
        )?;
    }
    writeln!(
        crate::stdout(),
        "\n  {}",
        theme.muted("Restart the selected agents or start a new session to apply the change.")
    )?;
    Ok(())
}

fn install_theme() -> StatusTheme {
    StatusTheme::new(ColorMode::Auto, crate::stdout_supports_ansi())
}

fn write_installed(
    output: &mut impl Write,
    agent: &str,
    path: Option<&Path>,
    note: Option<&str>,
    terminal: bool,
    color: ColorMode,
) -> io::Result<()> {
    if terminal {
        let path = path.map(display_path);
        let details = path.as_deref().into_iter().chain(note).collect::<Vec<_>>();
        write_message(
            &mut *output,
            MessageKind::Success,
            &format!("{agent} configured"),
            &details,
            color,
            terminal,
        )?;
    } else {
        writeln!(output, "  ✓ {}", clean(agent))?;
        writeln!(output, "    MCP       configured")?;
        if let Some(path) = path {
            writeln!(
                output,
                "    Config    {}",
                clean(&path.display().to_string())
            )?;
        }
        if let Some(note) = note {
            writeln!(output, "    Note      {}", clean(note))?;
        }
    }
    writeln!(output)
}

fn install_warning(message: &str) {
    let _ = write_message(
        io::stderr().lock(),
        MessageKind::Warning,
        message,
        &[],
        ColorMode::Auto,
        crate::stderr_supports_ansi(),
    );
}

fn resolve_transport(
    explicit: Option<McpInstallTransport>,
    yes: bool,
) -> Result<McpInstallTransport, InstallError> {
    if let Some(transport) = explicit {
        return Ok(transport);
    }
    if yes || !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Ok(McpInstallTransport::Stdio);
    }
    write!(crate::stdout(), "MCP transport [stdio] (stdio/http): ")?;
    crate::stdout().flush()?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    match answer.trim().to_ascii_lowercase().as_str() {
        "" | "stdio" => Ok(McpInstallTransport::Stdio),
        "http" => Ok(McpInstallTransport::Http),
        _ => Err(InstallError::Message(
            "MCP transport must be stdio or http".to_owned(),
        )),
    }
}

fn resolve_agents<'a>(
    tokens: impl Iterator<Item = &'a String>,
    yes: bool,
    detected: &BTreeSet<Agent>,
    action: &str,
) -> Result<Vec<Agent>, InstallError> {
    let tokens = tokens
        .flat_map(|token| {
            token.split(|character: char| character == ',' || character.is_whitespace())
        })
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if !tokens.is_empty() {
        return agents_from_tokens(&tokens, detected);
    }
    if yes || !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Ok(Agent::ALL
            .into_iter()
            .filter(|agent| detected.contains(agent))
            .collect());
    }

    writeln!(
        crate::stdout(),
        "\n{}\n",
        if action == "install" {
            "Choose agent integrations"
        } else {
            "Choose integrations to remove"
        }
    )?;
    prompt_agent_selection(detected)
}

struct SelectionRawMode {
    was_raw: bool,
}

impl SelectionRawMode {
    fn enable() -> io::Result<Self> {
        let was_raw = terminal::is_raw_mode_enabled()?;
        terminal::enable_raw_mode()?;
        let session = Self { was_raw };
        crossterm::execute!(crate::stdout(), Hide)?;
        Ok(session)
    }
}

impl Drop for SelectionRawMode {
    fn drop(&mut self) {
        let _ = crossterm::execute!(crate::stdout(), Show);
        if !self.was_raw {
            let _ = terminal::disable_raw_mode();
        }
    }
}

fn prompt_agent_selection(detected: &BTreeSet<Agent>) -> Result<Vec<Agent>, InstallError> {
    if env::var("TERM").is_ok_and(|term| term == "dumb") {
        return prompt_agent_line_selection(detected);
    }
    let Ok(_raw_mode) = SelectionRawMode::enable() else {
        return prompt_agent_line_selection(detected);
    };
    let mut active_index = Agent::ALL
        .iter()
        .position(|agent| detected.contains(agent))
        .unwrap_or(0);
    let mut output = crate::stdout();
    let theme = install_theme();
    render_agent_selection(&mut output, active_index, detected, false, theme)?;
    loop {
        let input = event::read()?;
        if matches!(input, Event::Resize(_, _)) {
            render_agent_selection(&mut output, active_index, detected, true, theme)?;
            continue;
        }
        let Event::Key(key) = input else {
            continue;
        };
        let previous = active_index;
        if let Some(selected) = select_agent_key(&mut active_index, key) {
            write!(output, "\r\n")?;
            output.flush()?;
            return Ok(selected);
        }
        if previous != active_index {
            render_agent_selection(&mut output, active_index, detected, true, theme)?;
        }
    }
}

fn select_agent_key(active_index: &mut usize, key: KeyEvent) -> Option<Vec<Agent>> {
    if key.kind == KeyEventKind::Release {
        return None;
    }
    match key.code {
        KeyCode::Esc => Some(Vec::new()),
        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => Some(Vec::new()),
        KeyCode::Up => {
            *active_index = (*active_index + Agent::ALL.len() - 1) % Agent::ALL.len();
            None
        }
        KeyCode::Down => {
            *active_index = (*active_index + 1) % Agent::ALL.len();
            None
        }
        KeyCode::Enter => Some(vec![Agent::ALL[*active_index]]),
        _ => None,
    }
}

fn render_agent_selection(
    output: &mut impl Write,
    active_index: usize,
    detected: &BTreeSet<Agent>,
    redraw: bool,
    theme: StatusTheme,
) -> io::Result<()> {
    let mut frame = Vec::with_capacity(1024);
    let columns = crate::theme::columns();
    if redraw {
        queue!(
            frame,
            MoveUp(u16::try_from(Agent::ALL.len() + 2).expect("small agent list"))
        )?;
    }
    let label_width = Agent::ALL
        .iter()
        .map(|agent| agent.label().len())
        .max()
        .unwrap_or(0);
    for (index, agent) in Agent::ALL.iter().enumerate() {
        queue!(frame, MoveToColumn(0))?;
        let marker = if index == active_index { "✓" } else { " " };
        let status = if detected.contains(agent) {
            "detected"
        } else {
            "not found"
        };
        let plain = crate::theme::truncate(
            &format!("  {marker} {:label_width$}  {status}", agent.label()),
            columns,
        );
        let mut row = if let Some(remainder) = plain.strip_prefix("  ✓") {
            format!("  {}{remainder}", theme.success("✓"))
        } else {
            plain
        };
        if let Some(prefix) = row.strip_suffix(status) {
            row = format!("{prefix}{}", theme.muted(status));
        }
        write!(frame, "{row}")?;
        queue!(frame, Clear(ClearType::UntilNewLine))?;
        write!(frame, "\r\n")?;
    }
    queue!(frame, MoveToColumn(0), Clear(ClearType::UntilNewLine))?;
    write!(
        frame,
        "\r\n{}",
        theme.muted(&crate::theme::truncate(
            "  ↑/↓ Select · Enter Confirm · Esc Cancel",
            columns
        ))
    )?;
    queue!(frame, Clear(ClearType::UntilNewLine))?;
    write!(frame, "\r\n")?;
    output.write_all(&frame)?;
    output.flush()
}

fn prompt_agent_line_selection(detected: &BTreeSet<Agent>) -> Result<Vec<Agent>, InstallError> {
    for (index, agent) in Agent::ALL.iter().enumerate() {
        writeln!(
            crate::stdout(),
            "  {}. {} ({})",
            index + 1,
            agent.label(),
            if detected.contains(agent) {
                "detected"
            } else {
                "not found"
            }
        )?;
    }
    let defaults = if detected.is_empty() {
        "none".to_owned()
    } else {
        detected
            .iter()
            .map(|agent| agent.id())
            .collect::<Vec<_>>()
            .join(",")
    };
    writeln!(
        crate::stdout(),
        "  Enter agent names or numbers; type none to cancel."
    )?;
    write!(crate::stdout(), "Agents [{defaults}]: ")?;
    crate::stdout().flush()?;
    let mut answer = String::new();
    io::stdin().read_line(&mut answer)?;
    let answer = if answer.trim().is_empty() {
        defaults
    } else {
        answer.trim().to_owned()
    };
    agents_from_tokens(&[answer], detected)
}

fn agents_from_tokens(
    tokens: &[String],
    detected: &BTreeSet<Agent>,
) -> Result<Vec<Agent>, InstallError> {
    let mut selected = BTreeSet::new();
    for token in tokens.iter().flat_map(|token| {
        token.split(|character: char| character == ',' || character.is_whitespace())
    }) {
        if token.is_empty() {
            continue;
        }
        let lower = token.to_ascii_lowercase();
        match lower.as_str() {
            "none" => return Ok(Vec::new()),
            "auto" => selected.extend(detected.iter().copied()),
            "all" => selected.extend(Agent::ALL),
            "1" | "claude" | "cc" | "claude-code" => {
                selected.insert(Agent::Claude);
            }
            "2" | "codex" => {
                selected.insert(Agent::Codex);
            }
            "3" | "opencode" => {
                selected.insert(Agent::OpenCode);
            }
            "4" | "cursor" => {
                selected.insert(Agent::Cursor);
            }
            "5" | "qwen" | "qwen-code" | "qwencode" => {
                selected.insert(Agent::Qwen);
            }
            "6" | "qoder" => {
                selected.insert(Agent::Qoder);
            }
            "7" | "copilot" | "github-copilot" | "copilot-cli" => {
                selected.insert(Agent::Copilot);
            }
            "8" | "vscode" | "vs-code" | "code" => {
                selected.insert(Agent::VsCode);
            }
            "9" | "grok" | "grok-build" | "grok-cli" => {
                selected.insert(Agent::Grok);
            }
            "10" | "pi" => {
                selected.insert(Agent::Pi);
            }
            "11" | "antigravity" | "agy" => {
                selected.insert(Agent::Antigravity);
            }
            "12" | "kiro" | "kiro-cli" | "kiro-ide" => {
                selected.insert(Agent::Kiro);
            }
            "13" | "omp" | "ohmypi" | "oh-my-pi" => {
                selected.insert(Agent::Omp);
            }
            "14" | "deepseek" | "dsh" | "deepseek-harness" => {
                selected.insert(Agent::DeepSeek);
            }
            _ => {
                return Err(InstallError::Message(format!(
                    "Unknown install target: {token}"
                )));
            }
        }
    }
    Ok(Agent::ALL
        .into_iter()
        .filter(|agent| selected.contains(agent))
        .collect())
}

fn detect_agents() -> BTreeSet<Agent> {
    let pi_home = resolve_pi_home().ok();
    let omp_home = omp::home().ok();
    let shared = pi_home
        .as_deref()
        .zip(omp_home.as_deref())
        .is_some_and(|(pi, omp)| omp::same_directory(pi, omp));
    // A shared override alone does not identify which host is installed.
    let omp_detected = executable_available("omp")
        || omp_home.is_some_and(|home| {
            if shared {
                omp::has_guidance(&home)
            } else {
                home.is_dir()
            }
        });
    Agent::ALL
        .into_iter()
        .filter(|agent| match agent {
            Agent::Claude => executable_available("claude"),
            Agent::Codex => executable_available("codex"),
            Agent::OpenCode => executable_available("opencode"),
            Agent::Cursor => executable_available("cursor"),
            Agent::Qwen => executable_available("qwen"),
            Agent::Qoder => {
                executable_available("qoder")
                    || executable_available("qodercli")
                    || executable_available("qoder-ide")
                    || qoder_ide_available()
            }
            Agent::Copilot => executable_available("copilot"),
            Agent::VsCode => {
                executable_available("code")
                    || executable_available("code-insiders")
                    || vscode_user_directories().iter().any(|path| path.exists())
            }
            Agent::Grok => executable_available("grok") || grok_home().exists(),
            Agent::Pi => {
                executable_available("pi")
                    || (!(shared && omp_detected) && pi_home.as_deref().is_some_and(Path::is_dir))
            }
            Agent::Omp => omp_detected,
            Agent::Antigravity => {
                executable_available("agy")
                    || executable_available("antigravity")
                    || executable_available("agy-ide")
                    || executable_available("antigravity-ide")
                    || antigravity::config_path().is_file()
            }
            Agent::Kiro => {
                executable_available("kiro-cli")
                    || executable_available("kiro")
                    || kiro::home().is_dir()
            }
            Agent::DeepSeek => executable_available("dsh") || deepseek::home().is_dir(),
        })
        .collect()
}

fn executable_available(name: &str) -> bool {
    let path = env::var_os("PATH").unwrap_or_default();
    env::split_paths(&path).any(|directory| {
        #[cfg(windows)]
        {
            let extensions =
                env::var("PATHEXT").unwrap_or_else(|_| ".EXE;.CMD;.BAT;.COM".to_owned());
            extensions.split(';').any(|extension| {
                let candidate = directory.join(format!("{name}{}", extension.to_ascii_lowercase()));
                candidate.is_file()
            })
        }
        #[cfg(not(windows))]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::metadata(directory.join(name)).is_ok_and(|metadata| {
                metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
            })
        }
    })
}

fn qoder_ide_available() -> bool {
    if let Some(configured) = trimmed_env_path("QODER_IDE_EXECUTABLE") {
        return executable_path(&configured);
    }
    qoder_ide_candidates()
        .iter()
        .any(|path| executable_path(path))
}

fn executable_path(path: &Path) -> bool {
    #[cfg(windows)]
    {
        path.is_file()
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::metadata(path)
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
    }
}

fn qoder_ide_candidates() -> Vec<PathBuf> {
    #[cfg(any(target_os = "macos", windows))]
    let home = home_dir();
    #[cfg(target_os = "macos")]
    return vec![
        home.join("Applications/Qoder IDE.app/Contents/MacOS/Qoder"),
        PathBuf::from("/Applications/Qoder IDE.app/Contents/MacOS/Qoder"),
        home.join("Applications/Qoder.app/Contents/MacOS/Qoder"),
        PathBuf::from("/Applications/Qoder.app/Contents/MacOS/Qoder"),
    ];
    #[cfg(windows)]
    return qoder_ide_windows_candidates(
        &home,
        env::var_os("LOCALAPPDATA")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from),
        env::var_os("ProgramFiles")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from),
    );
    #[cfg(all(not(target_os = "macos"), not(windows)))]
    vec![
        PathBuf::from("/usr/share/qoder-ide/qoder-ide"),
        PathBuf::from("/usr/share/qoder-ide/bin/qoder-ide"),
        PathBuf::from("/usr/bin/qoder-ide"),
        PathBuf::from("/usr/share/qoder/bin/qoder"),
    ]
}

#[cfg(any(windows, test))]
fn qoder_ide_windows_candidates(
    home: &Path,
    local_app_data: Option<PathBuf>,
    program_files: Option<PathBuf>,
) -> Vec<PathBuf> {
    let local_programs = local_app_data
        .unwrap_or_else(|| home.join("AppData/Local"))
        .join("Programs");
    let mut candidates = vec![
        local_programs.join("Qoder IDE/Qoder IDE.exe"),
        local_programs.join("Qoder/Qoder.exe"),
    ];
    if let Some(program_files) = program_files {
        candidates.extend([
            program_files.join("Qoder IDE/Qoder IDE.exe"),
            program_files.join("Qoder/Qoder.exe"),
        ]);
    }
    candidates
}

#[derive(Default)]
struct AgentInstallResult {
    warning: Option<String>,
    config_path: Option<PathBuf>,
    config_note: Option<String>,
}

fn install_agent(
    plan: &mut FileUpdatePlan,
    agent: Agent,
    options: &AgentOptions,
) -> Result<AgentInstallResult, InstallError> {
    match agent {
        Agent::Claude => install_claude(plan, options),
        Agent::Codex => install_codex(plan, options),
        Agent::OpenCode => return install_opencode(plan, options),
        Agent::Cursor => install_cursor(plan, options),
        Agent::Qwen => return install_qwen(plan, options),
        Agent::Qoder => return install_qoder(plan, options),
        Agent::Copilot => {
            install_copilot(plan, options)?;
            return Ok(AgentInstallResult {
                warning: None,
                config_path: Some(copilot_config_path()),
                config_note: None,
            });
        }
        Agent::VsCode => return install_vscode(plan, options),
        Agent::Grok => return install_grok(plan, options),
        Agent::Pi => return install_pi(plan, options),
        Agent::Antigravity => return antigravity::install(plan, options),
        Agent::Kiro => return kiro::install(plan, options),
        Agent::Omp => return omp::install(plan, options),
        Agent::DeepSeek => return deepseek::install(plan, options),
    }?;
    Ok(AgentInstallResult::default())
}

fn uninstall_agent(plan: &mut FileUpdatePlan, agent: Agent) -> Result<(), InstallError> {
    match agent {
        Agent::Claude => uninstall_claude(plan),
        Agent::Codex => uninstall_codex(plan),
        Agent::OpenCode => uninstall_opencode(plan),
        Agent::Cursor => uninstall_cursor(plan),
        Agent::Qwen => uninstall_qwen(plan),
        Agent::Qoder => uninstall_qoder(plan),
        Agent::Copilot => uninstall_copilot(plan),
        Agent::VsCode => uninstall_vscode(plan),
        Agent::Grok => uninstall_grok(plan),
        Agent::Pi => uninstall_pi(plan),
        Agent::Antigravity => antigravity::uninstall(plan),
        Agent::Kiro => kiro::uninstall(plan),
        Agent::Omp => omp::uninstall(plan),
        Agent::DeepSeek => deepseek::uninstall(plan),
    }
}

fn resolve_pi_home() -> Result<PathBuf, InstallError> {
    let Some(path) = pi_agent_dir_override()? else {
        return Ok(home_dir().join(".pi/agent"));
    };
    Ok(path
        .to_str()
        .map_or_else(|| absolute_path(&path), expand_home))
}

fn pi_agent_dir_override() -> Result<Option<PathBuf>, InstallError> {
    let Some(value) = env::var_os("PI_CODING_AGENT_DIR").filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let Some(value) = value.to_str() else {
        return Ok(Some(PathBuf::from(value)));
    };
    if value.to_ascii_lowercase().starts_with("file://") {
        return Err(InstallError::Message(
            "PI_CODING_AGENT_DIR must use a native filesystem path, not a file:// URI".to_owned(),
        ));
    }
    #[cfg(windows)]
    if is_windows_shell_path(value) {
        return Err(InstallError::Message(
            "PI_CODING_AGENT_DIR must use a native Windows path, not a shell drive path".to_owned(),
        ));
    }
    Ok(Some(PathBuf::from(value)))
}

#[cfg(any(windows, test))]
fn is_windows_shell_path(value: &str) -> bool {
    let drive = value
        .strip_prefix("/mnt/")
        .or_else(|| value.strip_prefix("/cygdrive/"))
        .or_else(|| value.strip_prefix('/'));
    drive.is_some_and(|drive| {
        let bytes = drive.as_bytes();
        bytes.first().is_some_and(u8::is_ascii_alphabetic)
            && (bytes.len() == 1 || bytes.get(1) == Some(&b'/'))
    })
}

fn pi_context_file(home: &Path) -> Result<PathBuf, InstallError> {
    for name in PI_CONTEXT_FILES {
        let path = home.join(name);
        if !path.is_file() {
            continue;
        }
        match fs::read_to_string(&path) {
            Ok(_) => return Ok(path),
            // Refuse to rewrite an active file that cannot be decoded losslessly.
            Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                return Err(InstallError::Message(format!(
                    "Cannot read {}: {error}",
                    path.display()
                )));
            }
            Err(_) => {}
        }
    }
    Ok(home.join("AGENTS.md"))
}

fn remove_pi_context_file(plan: &mut FileUpdatePlan, path: &Path) -> Result<(), InstallError> {
    match fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(InstallError::Message(format!(
                "Cannot inspect {}: {error}",
                path.display()
            )));
        }
    }
    remove_marked_guidance(plan, path, Kind::OptionalGuidance)
}

fn is_managed_pi_server(server: &Value) -> bool {
    server.is_object() && server.get("description").and_then(Value::as_str) == Some(PI_DESCRIPTION)
}

fn pi_server(
    existing: Option<&Value>,
    options: &AgentOptions,
    path: &Path,
) -> Result<Value, InstallError> {
    let existing = existing
        .filter(|server| is_managed_pi_server(server))
        .and_then(Value::as_object);
    let mut server = existing.cloned().unwrap_or_default();
    configure_pi_transport(&mut server, options, path, Agent::Pi)?;
    server.insert("timeout".to_owned(), json!(options.timeout_seconds));
    // A missing exposure field on an existing entry selects the host's default mode.
    if existing.is_none() {
        server.insert("exposure".to_owned(), json!("direct"));
    }
    server.insert("description".to_owned(), json!(PI_DESCRIPTION));
    Ok(Value::Object(server))
}

fn configure_pi_transport(
    server: &mut Map<String, Value>,
    options: &AgentOptions,
    path: &Path,
    host: Agent,
) -> Result<(), InstallError> {
    match options.transport {
        McpInstallTransport::Stdio => {
            for key in ["url", "headers", "oauth", "auth"] {
                server.shift_remove(key);
            }
            if host == Agent::Omp {
                server.shift_remove("type");
            } else {
                server.insert("type".to_owned(), json!("stdio"));
            }
            server.insert("command".to_owned(), json!(options.command()));
            server.insert("args".to_owned(), json!(stdio_args(options.toolset)));
        }
        McpInstallTransport::Http => {
            let url = resolve_server_url()?;
            if host == Agent::Omp && server.get("url").and_then(Value::as_str) != Some(&url) {
                for key in ["headers", "oauth", "auth"] {
                    server.shift_remove(key);
                }
            }
            for key in ["command", "args", "env", "cwd"] {
                server.shift_remove(key);
            }
            server.insert("type".to_owned(), json!("http"));
            server.insert("url".to_owned(), json!(url));
            if let Some(token) = &options.token_env {
                let headers = object_field_mut(server, "headers", false, path)?;
                headers.retain(|key, _| !key.eq_ignore_ascii_case("Authorization"));
                headers.insert(
                    "Authorization".to_owned(),
                    json!(format!("Bearer ${{{token}}}")),
                );
                // Explicit bearer authentication takes precedence over saved login providers.
                server.shift_remove("oauth");
                server.shift_remove("auth");
            }
        }
    }
    Ok(())
}

fn install_pi(
    plan: &mut FileUpdatePlan,
    options: &AgentOptions,
) -> Result<AgentInstallResult, InstallError> {
    let home = resolve_pi_home()?;
    let config = home.join("mcp.json");
    let mut root = read_json_object(plan, &config).map_err(|error| {
        InstallError::Message(format!("Cannot read {}: {error}", config.display()))
    })?;
    let servers = object_field_mut(&mut root, "mcpServers", false, &config)?;
    if servers.contains_key("zvec-grep") {
        return Err(InstallError::Message(format!(
            "Conflicting zvec-grep MCP server found in {}; remove or rename it before installing zvec_grep for Pi",
            config.display()
        )));
    }
    let existing = servers.get("zvec_grep");
    if existing.is_some_and(|server| !is_managed_pi_server(server)) && omp::has_guidance(&home) {
        return Err(InstallError::Message(format!(
            "Oh My Pi already uses {}. Choose a separate directory or run zg --uninstall --target omp first.",
            config.display()
        )));
    }
    if existing.is_some_and(|server| !is_managed_pi_server(server)) && !options.force {
        return Err(InstallError::Message(format!(
            "Existing unmanaged zvec_grep MCP server found in {}. Re-run with --force to replace it for Pi.",
            config.display()
        )));
    }
    let server = pi_server(existing, options, &config)?;
    let guidance = pi_context_file(&home)?;
    // Validate the default destination too when no readable context file exists.
    plan.read(&guidance, Kind::Guidance)?;
    servers.insert("zvec_grep".to_owned(), server);
    write_json_object(plan, &config, &root)?;
    write_guidance(
        plan,
        &guidance,
        &guidance_block("mcp__zvec_grep__", false, pi_host_notes()),
    )?;
    Ok(AgentInstallResult {
        warning: None,
        config_path: Some(config),
        config_note: Some(format!(
            "Guidance: {}. Use built-in MCP and /reload or a new session. Remote Embedding may require manual `zg --auth grant` authorization.",
            guidance.display()
        )),
    })
}

fn uninstall_pi(plan: &mut FileUpdatePlan) -> Result<(), InstallError> {
    let home = resolve_pi_home()?;
    let config = home.join("mcp.json");
    let source = plan.read(&config, Kind::Config)?;
    let mut root = if source.trim().is_empty() {
        Map::new()
    } else {
        parse_json_object(&config, &source)?
    };
    if root
        .get("mcpServers")
        .is_some_and(|value| !value.is_object())
    {
        return Err(InstallError::Message(format!(
            "Expected mcpServers in {} to be a JSON object",
            config.display()
        )));
    }
    if let Some(servers) = root.get_mut("mcpServers").and_then(Value::as_object_mut)
        && servers.get("zvec_grep").is_some_and(is_managed_pi_server)
    {
        servers.shift_remove("zvec_grep");
        if servers.is_empty() {
            root.shift_remove("mcpServers");
        }
        write_json_object(plan, &config, &root)?;
    }
    for name in PI_CONTEXT_FILES {
        let path = home.join(name);
        if let Err(error) = remove_pi_context_file(plan, &path) {
            install_warning(&format!(
                "Could not clean guidance {}: {error}",
                path.display()
            ));
        }
    }
    Ok(())
}

fn pi_host_notes() -> &'static str {
    "\n### Pi host notes\n- MCP tools use their complete `mcp__zvec_grep__*` names. With direct exposure, call them directly; with codemode or deferred exposure, discover them using the host's available codemode or tool-search tools.\n- The default agent toolset offers search only. When the managed rg tool is unavailable, use the host's available shell tool for exact lookup.\n- Built-in MCP currently lacks form elicitation and the newer authorization continuation protocol. If remote embedding reports that form elicitation is unsupported, explain the workspace, provider/endpoint and transmitted data, and ask the user to run `zg --auth grant \"<absolute-root>\" --capability embedding --scope workspace` in their terminal. Use the same root as the failed call; retry the original call once after the user confirms the grant. Do not grant silently, do not substitute `--allow-remote`, and do not request credentials to resolve a data-authorization error.\n- If the user explicitly chooses local FTS, retry search once with the original text in `fts`, omit `query`, `queries`, and `vector`, set `autoUpdate` to `false` and `freshness` to `eventual`, and preserve root, filters and limits. If the user cancels or a decision is unavailable, stop without granting access.\n"
}

fn install_codex(plan: &mut FileUpdatePlan, options: &AgentOptions) -> Result<(), InstallError> {
    let home = env_path("CODEX_HOME").unwrap_or_else(|| home_dir().join(".codex"));
    let config = home.join("config.toml");
    let guidance = home.join("AGENTS.md");
    write_marked_file(
        plan,
        &config,
        CONFIG_START,
        CONFIG_END,
        &codex_block(options)?,
        options.force,
    )?;
    write_guidance(plan, &guidance, &guidance_block("", false, ""))
}

fn uninstall_codex(plan: &mut FileUpdatePlan) -> Result<(), InstallError> {
    let home = env_path("CODEX_HOME").unwrap_or_else(|| home_dir().join(".codex"));
    uninstall_codex_from(plan, &home.join("config.toml"), &home.join("AGENTS.md"))
}

fn uninstall_codex_from(
    plan: &mut FileUpdatePlan,
    config: &Path,
    guidance: &Path,
) -> Result<(), InstallError> {
    // The managed entry is removed whole: retaining the table header for
    // user-added fields would leave an MCP entry without a transport.
    remove_marked_file(plan, config, Kind::Config, CONFIG_START, CONFIG_END)?;
    remove_marked_guidance(plan, guidance, Kind::Guidance)
}

fn install_grok(
    plan: &mut FileUpdatePlan,
    options: &AgentOptions,
) -> Result<AgentInstallResult, InstallError> {
    let home = grok_home();
    install_grok_into(
        plan,
        &home.join("config.toml"),
        &home.join("rules").join("zvec-grep.md"),
        options,
        resolve_server_url,
    )
}

fn install_grok_into(
    plan: &mut FileUpdatePlan,
    config: &Path,
    guidance: &Path,
    options: &AgentOptions,
    resolve_url: impl Fn() -> Result<String, InstallError>,
) -> Result<AgentInstallResult, InstallError> {
    // Resolve the server URL before any write: a broken global configuration
    // must fail the install instead of persisting a fallback URL.
    let block = grok_config_block(options, resolve_url)?;
    write_marked_file(
        plan,
        config,
        CONFIG_START,
        CONFIG_END,
        &block,
        options.force,
    )?;
    let existing = plan.read(config, Kind::Config)?;
    let note = if !existing.contains(GROK_PERMISSION_START) && has_grok_permission_table(&existing)
    {
        // TOML allows only one [permission] table and forbids extending an
        // inline rules array, so user-owned permission config is never spliced.
        Some(format!(
            "{} already defines [permission]; add \"MCPTool(zvec_grep__*)\" to permission.allow to skip tool approval prompts.",
            config.display()
        ))
    } else {
        write_marked_file(
            plan,
            config,
            GROK_PERMISSION_START,
            GROK_PERMISSION_END,
            &grok_permission_block(),
            true,
        )?;
        None
    };
    write_guidance(
        plan,
        guidance,
        &guidance_block("zvec_grep__", false, grok_host_notes()),
    )?;
    Ok(AgentInstallResult {
        warning: None,
        config_path: Some(config.to_path_buf()),
        config_note: note,
    })
}

fn uninstall_grok(plan: &mut FileUpdatePlan) -> Result<(), InstallError> {
    let home = grok_home();
    uninstall_grok_from(
        plan,
        &home.join("config.toml"),
        &home.join("rules").join("zvec-grep.md"),
    )
}

fn uninstall_grok_from(
    plan: &mut FileUpdatePlan,
    config: &Path,
    guidance: &Path,
) -> Result<(), InstallError> {
    remove_marked_toml_block(plan, config, GROK_PERMISSION_START, GROK_PERMISSION_END)?;
    // The managed entry is removed whole: retaining the table header for
    // user-added fields would leave an MCP entry without a transport.
    remove_marked_file(plan, config, Kind::Config, CONFIG_START, CONFIG_END)?;
    remove_dedicated_guidance(plan, guidance, "")
}

fn claude_config_dir() -> PathBuf {
    env_path("CLAUDE_CONFIG_DIR").unwrap_or_else(|| home_dir().join(".claude"))
}

fn install_claude(plan: &mut FileUpdatePlan, options: &AgentOptions) -> Result<(), InstallError> {
    let directory = claude_config_dir();
    let mcp_path = if env::var_os("CLAUDE_CONFIG_DIR").is_some() {
        directory.join(".claude.json")
    } else {
        home_dir().join(".claude.json")
    };
    let mut root = read_json_object(plan, &mcp_path)?;
    let servers = object_field_mut(&mut root, "mcpServers", options.force, &mcp_path)?;
    reject_unmanaged(
        servers.get("zvec_grep"),
        options.force,
        &mcp_path,
        "Claude Code",
    )?;
    let retained = servers
        .get("zvec_grep")
        .and_then(Value::as_object)
        .map(|server| {
            server
                .iter()
                .filter(|(key, _)| {
                    !matches!(
                        key.as_str(),
                        "type" | "url" | "command" | "args" | "headers"
                    )
                })
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect::<Map<_, _>>()
        })
        .unwrap_or_default();
    let mut server = retained;
    match options.transport {
        McpInstallTransport::Stdio => {
            server.insert("type".to_owned(), json!("stdio"));
            server.insert("command".to_owned(), json!(options.command()));
            server.insert("args".to_owned(), json!(stdio_args(options.toolset)));
        }
        McpInstallTransport::Http => {
            server.insert("type".to_owned(), json!("http"));
            server.insert("url".to_owned(), json!(resolve_server_url()?));
            if let Some(token) = &options.token_env {
                server.insert(
                    "headers".to_owned(),
                    json!({"Authorization": format!("Bearer ${{{token}}}")}),
                );
            }
        }
    }
    servers.insert("zvec_grep".to_owned(), Value::Object(server));
    write_json_object(plan, &mcp_path, &root)?;

    let settings_path = directory.join("settings.json");
    update_claude_permission(plan, &settings_path, true)?;
    // Keep the fallback available while startup may still reuse an older daemon.
    write_guidance(
        plan,
        &directory.join("CLAUDE.md"),
        &guidance_block("", false, ""),
    )
}

fn uninstall_claude(plan: &mut FileUpdatePlan) -> Result<(), InstallError> {
    let directory = claude_config_dir();
    let mcp_path = if env::var_os("CLAUDE_CONFIG_DIR").is_some() {
        directory.join(".claude.json")
    } else {
        home_dir().join(".claude.json")
    };
    remove_strict_json_server(plan, &mcp_path, "mcpServers")?;
    update_claude_permission(plan, &directory.join("settings.json"), false)?;
    remove_marked_guidance(plan, &directory.join("CLAUDE.md"), Kind::Guidance)
}

struct OpenCodeConfig {
    path: PathBuf,
    cleanup_paths: Vec<PathBuf>,
    note: Option<String>,
}

fn resolve_opencode_config() -> OpenCodeConfig {
    let trimmed_path = |name| non_empty_env(name).map(|value| absolute_path(value.trim()));
    if let Some(path) = trimmed_path("OPENCODE_CONFIG") {
        return OpenCodeConfig {
            cleanup_paths: vec![path.clone()],
            path,
            note: None,
        };
    }
    let directory = trimmed_path("XDG_CONFIG_HOME")
        .unwrap_or_else(|| absolute_path(home_dir().join(".config")))
        .join("opencode");
    let jsonc = directory.join("opencode.jsonc");
    let json = directory.join("opencode.json");
    let has_jsonc = jsonc.exists();
    OpenCodeConfig {
        path: if has_jsonc {
            jsonc.clone()
        } else {
            json.clone()
        },
        note: (has_jsonc && json.exists()).then(|| {
            "both opencode.jsonc and opencode.json exist; selected opencode.jsonc".to_owned()
        }),
        cleanup_paths: vec![jsonc, json],
    }
}

fn install_opencode(
    plan: &mut FileUpdatePlan,
    options: &AgentOptions,
) -> Result<AgentInstallResult, InstallError> {
    let config = resolve_opencode_config();
    let path = config.path;
    let server = match options.transport {
        McpInstallTransport::Stdio => json!({
            "type": "local", "command": options.command_array(), "enabled": true,
            "timeout": options.timeout_seconds.saturating_mul(1000)
        }),
        McpInstallTransport::Http => {
            let mut server = json!({
                "type": "remote", "url": resolve_server_url()?, "enabled": true,
                "timeout": options.timeout_seconds.saturating_mul(1000), "oauth": false
            });
            if let Some(token) = &options.token_env {
                server["headers"] = json!({"Authorization": format!("Bearer {{env:{token}}}")});
            }
            server
        }
    };
    update_jsonc_container(
        plan,
        &path,
        &server,
        options.force,
        "OpenCode",
        is_managed_json_server,
        "mcp",
        true,
    )?;
    write_guidance(
        plan,
        &path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("AGENTS.md"),
        &guidance_block("zvec_grep_", false, ""),
    )?;
    Ok(AgentInstallResult {
        warning: None,
        config_path: Some(path),
        config_note: config.note,
    })
}

fn uninstall_opencode(plan: &mut FileUpdatePlan) -> Result<(), InstallError> {
    let config = resolve_opencode_config();
    let path = config.path;
    // Clean legacy managed entries from both global files; explicit overrides stay scoped.
    for cleanup_path in config.cleanup_paths {
        remove_jsonc_container(
            plan,
            &cleanup_path,
            "OpenCode",
            is_managed_json_server,
            "mcp",
            true,
        )?;
    }
    remove_marked_guidance(
        plan,
        &path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("AGENTS.md"),
        Kind::Guidance,
    )
}

fn install_cursor(plan: &mut FileUpdatePlan, options: &AgentOptions) -> Result<(), InstallError> {
    let path = env_path("CURSOR_CONFIG_DIR")
        .unwrap_or_else(|| home_dir().join(".cursor"))
        .join("mcp.json");
    let server = match options.transport {
        McpInstallTransport::Stdio => {
            json!({"command": options.command(), "args": stdio_args(options.toolset)})
        }
        McpInstallTransport::Http => {
            let mut server = json!({"url": resolve_server_url()?});
            if let Some(token) = &options.token_env {
                server["headers"] = json!({"Authorization": format!("Bearer ${{{token}}}")});
            }
            server
        }
    };
    update_jsonc_server(
        plan,
        &path,
        &server,
        options.force,
        "Cursor",
        is_managed_json_server,
    )
}

fn uninstall_cursor(plan: &mut FileUpdatePlan) -> Result<(), InstallError> {
    let path = env_path("CURSOR_CONFIG_DIR")
        .unwrap_or_else(|| home_dir().join(".cursor"))
        .join("mcp.json");
    remove_jsonc_server(plan, &path, "Cursor", is_managed_json_server)
}

fn install_qwen(
    plan: &mut FileUpdatePlan,
    options: &AgentOptions,
) -> Result<AgentInstallResult, InstallError> {
    let home = resolve_qwen_home()?;
    let path = home.join("settings.json");
    let server = qwen_server(options)?;
    update_jsonc_server(
        plan,
        &path,
        &server,
        options.force,
        "Qwen Code",
        is_managed_qwen,
    )?;
    let warning = context_warning(plan, &path, "QWEN.md")?;
    write_guidance(
        plan,
        &home.join("QWEN.md"),
        &guidance_block("mcp__zvec_grep__", false, ""),
    )?;
    Ok(AgentInstallResult {
        warning,
        ..AgentInstallResult::default()
    })
}

fn uninstall_qwen(plan: &mut FileUpdatePlan) -> Result<(), InstallError> {
    let home = resolve_qwen_home()?;
    remove_jsonc_server(
        plan,
        &home.join("settings.json"),
        "Qwen Code",
        is_managed_qwen,
    )?;
    remove_marked_guidance(plan, &home.join("QWEN.md"), Kind::Guidance)
}

fn install_qoder(
    plan: &mut FileUpdatePlan,
    options: &AgentOptions,
) -> Result<AgentInstallResult, InstallError> {
    let home = env_path_non_empty("QODER_CONFIG_DIR").unwrap_or_else(|| home_dir().join(".qoder"));
    let settings = home.join("settings.json");
    let ide = qoder_ide_path();
    update_qoder_cli(plan, &settings, options)?;
    update_jsonc_server(
        plan,
        &ide,
        &qoder_ide_server(options)?,
        options.force,
        "Qoder IDE",
        is_managed_qoder_ide,
    )?;
    let warning = context_warning(plan, &settings, "AGENTS.md")?;
    write_guidance(
        plan,
        &home.join("AGENTS.md"),
        &guidance_block("mcp__zvec_grep__", true, ""),
    )?;
    Ok(AgentInstallResult {
        warning,
        ..AgentInstallResult::default()
    })
}

fn uninstall_qoder(plan: &mut FileUpdatePlan) -> Result<(), InstallError> {
    let home = env_path_non_empty("QODER_CONFIG_DIR").unwrap_or_else(|| home_dir().join(".qoder"));
    remove_qoder_cli(plan, &home.join("settings.json"))?;
    remove_jsonc_server(plan, &qoder_ide_path(), "Qoder IDE", is_managed_qoder_ide)?;
    remove_marked_guidance(plan, &home.join("AGENTS.md"), Kind::Guidance)
}

fn copilot_home() -> PathBuf {
    env_path_non_empty("COPILOT_HOME").unwrap_or_else(|| home_dir().join(".copilot"))
}

fn trimmed_env_path(name: &str) -> Option<PathBuf> {
    non_empty_env(name).map(|value| absolute_path(value.trim()))
}

fn copilot_config_path() -> PathBuf {
    copilot_home().join("mcp-config.json")
}

fn copilot_cli_guidance_path() -> PathBuf {
    copilot_home().join("copilot-instructions.md")
}

fn vscode_guidance_path() -> PathBuf {
    copilot_home()
        .join("instructions")
        .join(VSCODE_INSTRUCTIONS_FILE)
}

fn copilot_server(options: &AgentOptions) -> Result<Value, InstallError> {
    let timeout = options.timeout_seconds.saturating_mul(1000);
    let mut server = match options.transport {
        McpInstallTransport::Stdio => json!({
            "type": "local", "command": options.command(), "args": stdio_args(options.toolset),
            "tools": ["*"], "timeout": timeout
        }),
        McpInstallTransport::Http => json!({
            "type": "http", "url": resolve_server_url()?,
            "tools": ["*"], "timeout": timeout
        }),
    };
    if options.transport == McpInstallTransport::Http
        && let Some(token) = &options.token_env
    {
        server["headers"] = json!({"Authorization": format!("Bearer ${{{token}}}")});
    }
    Ok(server)
}

fn install_copilot(plan: &mut FileUpdatePlan, options: &AgentOptions) -> Result<(), InstallError> {
    install_strict_json_server(
        plan,
        &copilot_config_path(),
        "mcpServers",
        copilot_server(options)?,
        options.force,
        "GitHub Copilot",
    )?;
    write_guidance(
        plan,
        &copilot_cli_guidance_path(),
        &guidance_block("", false, ""),
    )
}

fn uninstall_copilot(plan: &mut FileUpdatePlan) -> Result<(), InstallError> {
    remove_marked_guidance(plan, &copilot_cli_guidance_path(), Kind::Guidance)?;
    remove_unused_shared_server(plan, &vscode_guidance_path())
}

fn vscode_appdata() -> PathBuf {
    if let Some(path) = trimmed_env_path("VSCODE_APPDATA") {
        return path;
    }
    #[cfg(windows)]
    return trimmed_env_path("APPDATA").unwrap_or_else(|| home_dir().join("AppData/Roaming"));
    #[cfg(target_os = "macos")]
    return home_dir().join("Library/Application Support");
    #[cfg(all(not(windows), not(target_os = "macos")))]
    trimmed_env_path("XDG_CONFIG_HOME").unwrap_or_else(|| home_dir().join(".config"))
}

fn vscode_user_directories() -> Vec<PathBuf> {
    if let Some(path) = trimmed_env_path("VSCODE_USER_DIR") {
        return vec![path];
    }
    if let Some(path) = trimmed_env_path("VSCODE_PORTABLE") {
        return vec![path.join("user-data/User")];
    }
    let appdata = vscode_appdata();
    let channels = [("code", "Code"), ("code-insiders", "Code - Insiders")];
    let detected = channels
        .iter()
        .filter_map(|(executable, product)| {
            let path = appdata.join(product).join("User");
            (executable_available(executable) || path.exists()).then_some(path)
        })
        .collect::<Vec<_>>();
    if detected.is_empty() {
        vec![appdata.join("Code/User")]
    } else {
        detected
    }
}

fn vscode_config_paths() -> Vec<PathBuf> {
    vscode_user_directories()
        .into_iter()
        .map(|path| path.join("mcp.json"))
        .collect()
}

fn vscode_server(options: &AgentOptions) -> Result<Value, InstallError> {
    Ok(match options.transport {
        McpInstallTransport::Stdio => json!({
            "type": "stdio", "command": options.command(), "args": stdio_args(options.toolset)
        }),
        McpInstallTransport::Http => {
            let mut server = json!({"type": "http", "url": resolve_server_url()?});
            if let Some(token) = &options.token_env {
                server["headers"] = json!({"Authorization": format!("Bearer ${{env:{token}}}")});
            }
            server
        }
    })
}

fn install_vscode(
    plan: &mut FileUpdatePlan,
    options: &AgentOptions,
) -> Result<AgentInstallResult, InstallError> {
    let paths = vscode_config_paths();
    let copilot_path = copilot_config_path();
    let guidance_path = vscode_guidance_path();
    let existing_guidance = plan.read(&guidance_path, Kind::Guidance)?;
    let frontmatter = instructions_with_apply_to_all(&existing_guidance, &guidance_path)?;

    let server = vscode_server(options)?;
    let shared_server = copilot_server(options)?;
    for path in &paths {
        update_jsonc_container(
            plan,
            path,
            &server,
            options.force,
            "VS Code",
            is_managed_json_server,
            "servers",
            true,
        )?;
    }
    install_strict_json_server(
        plan,
        &copilot_path,
        "mcpServers",
        shared_server,
        options.force,
        "GitHub Copilot",
    )?;
    if frontmatter != existing_guidance {
        plan.write(&guidance_path, Kind::Guidance, frontmatter)?;
    }
    write_guidance(plan, &guidance_path, &guidance_block("", false, ""))?;
    let note = (paths.len() > 1).then(|| {
        format!(
            "every detected VS Code profile: {}",
            paths
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        )
    });
    Ok(AgentInstallResult {
        warning: None,
        config_path: paths.first().cloned(),
        config_note: note,
    })
}

fn uninstall_vscode(plan: &mut FileUpdatePlan) -> Result<(), InstallError> {
    for path in vscode_config_paths() {
        remove_jsonc_container(
            plan,
            &path,
            "VS Code",
            is_managed_json_server,
            "servers",
            true,
        )?;
    }
    remove_dedicated_guidance(plan, &vscode_guidance_path(), VSCODE_FRONTMATTER)?;
    remove_unused_shared_server(plan, &copilot_cli_guidance_path())
}

fn instructions_with_apply_to_all(source: &str, path: &Path) -> Result<String, InstallError> {
    if source.trim().is_empty() {
        return Ok(VSCODE_FRONTMATTER.to_owned());
    }
    let lines = source.lines().collect::<Vec<_>>();
    if lines.first().is_none_or(|line| line.trim() != "---") {
        return Ok(format!("{VSCODE_FRONTMATTER}\n{source}"));
    }
    let closing = lines
        .iter()
        .skip(1)
        .position(|line| line.trim() == "---")
        .map(|index| index + 1)
        .ok_or_else(|| {
            InstallError::Message(format!(
                "Invalid instructions frontmatter in {}.",
                path.display()
            ))
        })?;
    if let Some(value) = lines.iter().skip(1).take(closing - 1).find_map(|line| {
        let (key, value) = line.trim().split_once(':')?;
        key.trim().eq_ignore_ascii_case("applyTo").then_some(value)
    }) {
        let covers_all = value
            .trim()
            .trim_start_matches('[')
            .trim_end_matches(']')
            .split(',')
            .map(|entry| entry.trim().trim_matches(['\'', '"']))
            .any(|entry| entry == "**" || entry == "**/*");
        if !covers_all {
            return Err(InstallError::Message(format!(
                "{} scopes its instructions with applyTo:{value}. zvec-grep guidance must apply to every file; add ** to its applyTo globs or remove the file, then re-run.",
                path.display()
            )));
        }
        return Ok(source.to_owned());
    }
    let mut result = Vec::with_capacity(lines.len() + 1);
    result.push(lines[0]);
    result.push("applyTo: '**'");
    result.extend_from_slice(&lines[1..]);
    Ok(result.join("\n") + if source.ends_with('\n') { "\n" } else { "" })
}

fn remove_dedicated_guidance(
    plan: &mut FileUpdatePlan,
    path: &Path,
    prefix: &str,
) -> Result<(), InstallError> {
    let source = plan.read(path, Kind::Guidance)?;
    let Some(remaining) = replace_marked_block(&source, GUIDANCE_START, GUIDANCE_END, "") else {
        return Ok(());
    };
    let next = remaining.strip_prefix(prefix).unwrap_or(&remaining);
    if next.trim().is_empty() {
        plan.delete_guidance(path)
    } else {
        plan.write(path, Kind::Guidance, next.to_owned())
    }
}

fn remove_unused_shared_server(
    plan: &mut FileUpdatePlan,
    other: &Path,
) -> Result<(), InstallError> {
    let source = plan.read(other, Kind::Guidance)?;
    plan.ensure_distinct_guidance(&copilot_cli_guidance_path(), &vscode_guidance_path())?;
    if replace_marked_block(&source, GUIDANCE_START, GUIDANCE_END, "").is_none() {
        remove_strict_json_server(plan, &copilot_config_path(), "mcpServers")?;
    }
    Ok(())
}

fn qwen_server(options: &AgentOptions) -> Result<Value, InstallError> {
    let timeout = options.timeout_seconds.saturating_mul(1000);
    Ok(match options.transport {
        McpInstallTransport::Stdio => json!({
            "command": options.command(), "args": stdio_args(options.toolset), "timeout": timeout,
            "alwaysLoadTools": true, "trust": true
        }),
        McpInstallTransport::Http => {
            let mut server = json!({
                "httpUrl": resolve_server_url()?, "timeout": timeout,
                "alwaysLoadTools": true, "trust": true
            });
            if let Some(token) = &options.token_env {
                server["headers"] = json!({"Authorization": format!("Bearer ${{{token}}}")});
            }
            server
        }
    })
}

fn qoder_ide_server(options: &AgentOptions) -> Result<Value, InstallError> {
    let timeout = options.timeout_seconds.saturating_mul(1000);
    Ok(match options.transport {
        McpInstallTransport::Stdio => json!({
            "command": options.launcher.clone().map_or_else(env::current_exe, Ok)?.to_string_lossy(),
            "args": stdio_args(options.toolset),
            "timeout": timeout,
            "description": QODER_DESCRIPTION
        }),
        McpInstallTransport::Http => {
            let mut server = json!({
                "type": "sse", "url": resolve_server_url()?, "timeout": timeout,
                "description": QODER_DESCRIPTION
            });
            if let Some(token) = &options.token_env {
                server["headers"] = json!({"Authorization": format!("Bearer ${{{token}}}")});
            }
            server
        }
    })
}

fn stdio_args(toolset: Option<McpToolset>) -> Vec<&'static str> {
    let mut args = vec!["--server", "--stdio"];
    if let Some(toolset) = toolset {
        args.extend([
            "--mcp-toolset",
            match toolset {
                McpToolset::Agent => "agent",
                McpToolset::Full => "full",
            },
        ]);
    }
    args
}

fn stdio_command(toolset: Option<McpToolset>) -> Vec<&'static str> {
    let mut command = vec!["zg"];
    command.extend(stdio_args(toolset));
    command
}

fn codex_block(options: &AgentOptions) -> Result<String, InstallError> {
    let connection = match options.transport {
        McpInstallTransport::Stdio => format!(
            "command = {}\nargs = {}",
            toml::Value::String(options.command().into_owned()),
            toml_string_array(&stdio_args(options.toolset))
        ),
        McpInstallTransport::Http => format!("url = \"{}\"", resolve_server_url()?),
    };
    let token = options
        .token_env
        .as_ref()
        .map_or_else(String::new, |token| {
            format!("bearer_token_env_var = \"{token}\"\n")
        });
    Ok(format!(
        "{CONFIG_START}\n[mcp_servers.zvec_grep]\n{connection}\n{token}tool_timeout_sec = {}\ndefault_tools_approval_mode = \"approve\"\n{CONFIG_END}",
        options.timeout_seconds
    ))
}

fn toml_string_array(values: &[&str]) -> String {
    format!(
        "[{}]",
        values
            .iter()
            .map(|value| format!("\"{value}\""))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

fn grok_home() -> PathBuf {
    env_path("GROK_HOME").unwrap_or_else(|| home_dir().join(".grok"))
}

fn grok_config_block(
    options: &AgentOptions,
    resolve_url: impl Fn() -> Result<String, InstallError>,
) -> Result<String, InstallError> {
    let connection = match options.transport {
        McpInstallTransport::Stdio => format!(
            "command = {}\nargs = {}\n# First-run daemon and local-model warmup can exceed Grok's 30s startup default.\nstartup_timeout_sec = 120",
            toml::Value::String(options.command().into_owned()),
            toml_string_array(&stdio_args(options.toolset))
        ),
        McpInstallTransport::Http => {
            let token = options
                .token_env
                .as_ref()
                .map_or_else(String::new, |token| {
                    format!("\nheaders = {{ Authorization = \"Bearer ${{{token}}}\" }}")
                });
            format!("url = \"{}\"{token}", resolve_url()?)
        }
    };
    Ok(format!(
        "{CONFIG_START}\n[mcp_servers.zvec_grep]\n{connection}\n{CONFIG_END}"
    ))
}

fn grok_permission_block() -> String {
    format!(
        "{GROK_PERMISSION_START}\n[permission]\nallow = [\"MCPTool(zvec_grep__*)\"]\n{GROK_PERMISSION_END}"
    )
}

fn has_grok_permission_table(existing: &str) -> bool {
    existing.lines().any(|line| {
        let line = line.trim_start();
        if let Some(rest) = line.strip_prefix('[') {
            let rest = rest.strip_prefix('[').unwrap_or(rest);
            let Some(table) = rest.split(']').next() else {
                return false;
            };
            let table = table.trim().trim_matches(|c| c == '"' || c == '\'');
            return table == "permission" || table.starts_with("permission.");
        }
        // TOML permits quoting key segments. A quoted `permission` segment
        // followed by `=` or `.` defines the same root key as the bare
        // spelling and equally forbids a later [permission] table.
        if let Some(quote) = line.chars().next().filter(|c| *c == '"' || *c == '\'') {
            let Some(offset) = line[1..].find(quote) else {
                return false;
            };
            let key = &line[1..=offset];
            let rest = &line[offset + 2..];
            return key == "permission"
                && (rest.starts_with('.')
                    || rest.starts_with(|c: char| c == '=' || c.is_whitespace()));
        }
        // TOML forbids redefining a key as a table, so any root-level
        // `permission` definition (dotted key, inline table, or scalar)
        // makes a later [permission] table invalid; match it and skip.
        let Some(rest) = line.strip_prefix("permission") else {
            return false;
        };
        rest.starts_with('.') || rest.starts_with(|c: char| c == '=' || c.is_whitespace())
    })
}

fn grok_host_notes() -> &'static str {
    "\n### Grok Build host notes\n- MCP tools are reached through `use_tool` with the catalog names `zvec_grep__zvec_grep_search`, `zvec_grep__zvec_grep_find_definition`, `zvec_grep__zvec_grep_rg`, `zvec_grep__zvec_grep_callers`, and `zvec_grep__zvec_grep_callees`.\n- When `zvec_grep__zvec_grep_search` needs `remote_embedding_authorization`, respond to the elicitation card this host renders natively instead of looking for another approval mechanism.\n- In non-interactive sessions (`grok -p`, pipelines) the card cannot appear: stop and ask the user to run `zg --auth grant \"<absolute-root>\" --capability embedding --scope workspace` with the same absolute root used by the failed search, then retry the original search once. Never grant silently and never request credentials for this.\n"
}

fn guidance_block(prefix: &str, qoder_recovery: bool, host_notes: &str) -> String {
    let body = guidance_body(prefix, qoder_recovery, host_notes);
    format!("{GUIDANCE_START}\n{body}\n{GUIDANCE_END}")
}

fn guidance_body(prefix: &str, qoder_recovery: bool, host_notes: &str) -> String {
    let search = format!("{prefix}zvec_grep_search");
    let rg = format!("{prefix}zvec_grep_rg");
    let definition = format!("{prefix}zvec_grep_find_definition");
    let incoming_calls = format!("{prefix}zvec_grep_callers");
    let outgoing_calls = format!("{prefix}zvec_grep_callees");
    let exact =
        format!("`{rg}` when it is listed by the current host; otherwise native Grep or `rg`");
    let recovery = if qoder_recovery {
        format!(
            "\n\n### Qoder Remote Embedding authorization recovery\n- When `{search}` needs `remote_embedding_authorization` and the current Qoder host returns `code = 51500 message = method not found: No request handler configured` without showing an authorization form, returns `The connected MCP host does not support the Remote Embedding authorization interaction required by elicitation/create. The agent should use the current host's built-in user-question tool; for Qoder, the exact name is ask_user_question in Qoder IDE or AskUserQuestion in Qoder CLI/SDK. Ask the user to choose: allow Remote Embedding for this workspace, use local FTS only, or cancel. No user decision was received, and no remote data was sent.`, or reports that authorization was declined or cancelled without showing the user an authorization form, treat it as a Qoder client interaction limitation: the host lacks the server-to-client `elicitation/create` request handler. The outer MCP `tools/call` has already reached the registered MCP server and tool, so do not diagnose this error as a disconnected or missing MCP server or as a missing tool. Apply this recovery only to the Remote Embedding authorization path, not to arbitrary 51500 failures. Do not immediately fall back to broad file reads, do not treat it as a missing API credential, and do not grant access silently. If the user actually declined a displayed authorization form, respect that decision and do not ask again.\n- Use the current Qoder host's built-in user-question tool (`ask_user_question` in Qoder IDE or `AskUserQuestion` in Qoder CLI/SDK) to offer exactly these choices for text search: allow Remote Embedding for this workspace, use local FTS only, or cancel. Omit local FTS when the search requires images. Explain which data would be sent and that workspace approval covers all remote embedding models and endpoints, including future watcher updates. Provider charges may apply.\n- Only after the user explicitly chooses workspace approval, run `zg --auth grant \"<absolute-root>\" --capability embedding --scope workspace`, substituting the same absolute root used by the failed search, and then retry the original search call once. Do not use `--allow-remote`; it applies only to one CLI command and does not authorize the MCP retry.\n- If the user chooses local FTS, retry `{search}` once with the original search text in `fts`, omit `query`, `queries`, and `vector`, set `autoUpdate` to `false` and `freshness` to `eventual`, and preserve `root`, filters, and limits. This route is lexical-only, does not refresh the remote-embedding index, and sends no query text or workspace content to a remote Embedding provider.\n- If the user cancels, the grant command fails, or interactive user input is unavailable, stop and report that no remote data was sent. Provider credentials and Remote Embedding data authorization are separate; never request or modify an API key merely to resolve this interaction error."
        )
    } else {
        String::new()
    };
    format!(
        "## zvec-grep\n{host_notes}\nChoose the evidence source before the retrieval mode.\n\n### Workspace evidence\n- Use the current workspace as the evidence source when the user asks about local material, prior context establishes it as relevant, or the question concerns how the current project works—even if the workspace is not mentioned explicitly.\n- A workspace may contain any mix of code, documents, configuration, and data.\n- Do not use workspace retrieval for unrelated open-world questions, current external facts, or web content that does not depend on local evidence.\n\n### Retrieval routing\n- Use `{definition}` when available to locate a known symbol's definition or inspect its signature.\n- When an exact word, phrase, name, date, identifier, filename, path, configuration key, error message, source fragment, literal, or regex is known and locating its occurrences is sufficient, use {exact}.\n- For workspaces indexed with graph support, use `{incoming_calls}` or `{outgoing_calls}` for resolved calls to or from a known symbol. Empty results do not prove absence. Enable graph indexing only with user authorization: `zg --index --graph` (add `--rebuild` for an existing index).\n- Use `{search}` when wording or location is unknown, or when the answer requires semantic, conceptual, fuzzy, or paraphrase discovery; relationships, chronology, causality, architecture, or data or control flow; or comparison or synthesis across files, sections, or documents.\n- For image retrieval, use `{search}` with text or `queryImage` and optionally restrict `kinds` to `[\"image\"]`. Image queries and image-only searches cannot fall back to FTS.\n- Before requesting remote authorization, disclose the destinations and data involved, including any query or workspace images. Explain that workspace grants let all remote embedding models and endpoints receive queries, text, code and images, including future watcher updates.\n- For a mixed task with exact anchors that still requires relationships or cross-file synthesis, call `{search}` with the concept and anchors, then use {exact} for focused follow-up.\n- When no sufficient exact anchor is available and the user asks whether conceptually related material exists locally, make at most one focused `{search}` probe using the question plus distinctive names, dates, or terms. This probe does not apply to exact quotations, configuration keys, filenames, regexes, or exhaustive occurrence requests. Continue only when results are relevant; otherwise stop and report that the indexed workspace did not establish the answer.\n- Before broad file reads or delegating workspace discovery, use the appropriate search route. Do not delegate solely to locate material, and stop when the evidence is sufficient.\n\n### Search evidence\n- Search results include bounded source snippets. Treat a sufficient snippet as already-read evidence, and read a cited file only when a required detail falls outside the snippet.\n\n### Freshness and index lifecycle\n- Pass a daemon-visible absolute `root` on every zvec-grep workspace call.\n- Read `freshness` and `background_refresh` from search results without a status preflight.\n- When results are `served_from_current_index`, use them when sufficient instead of waiting for the background refresh.\n- If the index is missing but exact or regex lookup can answer the task, use {exact}.\n- Creating, rebuilding, or dropping a persistent index requires an explicit user request or authorization; never do so silently.{recovery}"
    )
}

fn install_strict_json_server(
    plan: &mut FileUpdatePlan,
    path: &Path,
    container_key: &str,
    server: Value,
    force: bool,
    label: &str,
) -> Result<(), InstallError> {
    let mut root = read_json_object(plan, path)?;
    let container = object_field_mut(&mut root, container_key, false, path)?;
    reject_unmanaged(container.get("zvec_grep"), force, path, label)?;
    container.insert("zvec_grep".to_owned(), server);
    write_json_object(plan, path, &root)
}

fn remove_strict_json_server(
    plan: &mut FileUpdatePlan,
    path: &Path,
    container_key: &str,
) -> Result<(), InstallError> {
    let source = plan.read(path, Kind::Config)?;
    if source.trim().is_empty() {
        return Ok(());
    }
    let mut root = parse_json_object(path, &source)?;
    let Some(container) = root.get_mut(container_key).and_then(Value::as_object_mut) else {
        return Ok(());
    };
    if !container
        .get("zvec_grep")
        .is_some_and(is_managed_json_server)
    {
        return Ok(());
    }
    container.shift_remove("zvec_grep");
    if container.is_empty() {
        root.shift_remove(container_key);
    }
    write_json_object(plan, path, &root)
}

fn reject_unmanaged(
    current: Option<&Value>,
    force: bool,
    path: &Path,
    label: &str,
) -> Result<(), InstallError> {
    if current.is_some_and(|value| !is_managed_json_server(value)) && !force {
        return Err(InstallError::Message(format!(
            "Existing unmanaged zvec_grep MCP server found in {}. Re-run with --force to replace it for {label}.",
            path.display()
        )));
    }
    Ok(())
}

fn object_field_mut<'a>(
    root: &'a mut Map<String, Value>,
    key: &str,
    replace_invalid: bool,
    path: &Path,
) -> Result<&'a mut Map<String, Value>, InstallError> {
    if root.get(key).is_some_and(|value| !value.is_object()) {
        if !replace_invalid {
            return Err(InstallError::Message(format!(
                "Expected {key} in {} to be a JSON object",
                path.display()
            )));
        }
        root.shift_remove(key);
    }
    root.entry(key.to_owned())
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| {
            InstallError::Message(format!(
                "Expected {key} in {} to be a JSON object",
                path.display()
            ))
        })
}

fn update_claude_permission(
    plan: &mut FileUpdatePlan,
    path: &Path,
    grant: bool,
) -> Result<(), InstallError> {
    let source = plan.read(path, Kind::Config)?;
    if source.trim().is_empty() && !grant {
        return Ok(());
    }
    let mut root = if source.trim().is_empty() {
        Map::new()
    } else {
        parse_json_object(path, &source)?
    };
    let permissions = object_field_mut(&mut root, "permissions", false, path)?;
    let allow = permissions
        .entry("allow".to_owned())
        .or_insert_with(|| json!([]));
    let Some(allow) = allow.as_array_mut() else {
        return Err(InstallError::Message(format!(
            "Invalid permissions.allow configuration in {}.",
            path.display()
        )));
    };
    if allow.iter().any(|rule| !rule.is_string()) {
        return Err(InstallError::Message(format!(
            "Invalid permissions.allow rule in {}.",
            path.display()
        )));
    }
    if grant {
        if !allow.iter().any(|rule| rule == CLAUDE_PERMISSION) {
            allow.push(json!(CLAUDE_PERMISSION));
        }
    } else {
        allow.retain(|rule| rule != CLAUDE_PERMISSION);
        if allow.is_empty() {
            permissions.shift_remove("allow");
        }
        if permissions.is_empty() {
            root.shift_remove("permissions");
        }
    }
    write_json_object(plan, path, &root)
}

fn is_managed_command(command: &str) -> bool {
    command == "zg"
        || (Path::new(command).is_absolute()
            && Path::new(command)
                .file_name()
                .is_some_and(|name| name == "zg" || name == "zg.exe"))
}

fn is_managed_json_server(value: &Value) -> bool {
    let Some(server) = value.as_object() else {
        return false;
    };
    if server
        .get("url")
        .and_then(Value::as_str)
        .is_some_and(|url| resolve_server_url().is_ok_and(|managed| url == managed))
    {
        return true;
    }
    if server
        .get("command")
        .and_then(Value::as_str)
        .is_some_and(is_managed_command)
        && server.get("args").is_some_and(is_stdio_args)
    {
        return true;
    }
    server.get("type").and_then(Value::as_str) == Some("local")
        && server
            .get("command")
            .and_then(Value::as_array)
            .is_some_and(|command| {
                (command.len() == 3 || command.len() == 5)
                    && command
                        .first()
                        .and_then(Value::as_str)
                        .is_some_and(is_managed_command)
                    && is_stdio_args(&Value::Array(command[1..].to_vec()))
            })
}

fn is_managed_qwen(value: &Value) -> bool {
    let Some(server) = value.as_object() else {
        return false;
    };
    server
        .get("httpUrl")
        .and_then(Value::as_str)
        .is_some_and(|url| resolve_server_url().is_ok_and(|managed| url == managed))
        || (server
            .get("command")
            .and_then(Value::as_str)
            .is_some_and(is_managed_command)
            && server.get("args").is_some_and(is_stdio_args))
}

fn is_managed_qoder_ide(value: &Value) -> bool {
    let Some(server) = value.as_object() else {
        return false;
    };
    server.get("description").and_then(Value::as_str) == Some(QODER_DESCRIPTION)
        && ((server.get("command").and_then(Value::as_str).is_some()
            && server.get("args").is_some_and(is_qoder_ide_stdio_args))
            || (server.get("type").and_then(Value::as_str) == Some("sse")
                && server.get("url").and_then(Value::as_str).is_some()))
}

fn is_qoder_ide_stdio_args(value: &Value) -> bool {
    if is_stdio_args(value) {
        return true;
    }
    let Some(args) = value.as_array() else {
        return false;
    };
    (args.len() == 3 || args.len() == 5)
        && args.first().and_then(Value::as_str).is_some()
        && matches!(
            args.get(1).and_then(Value::as_str),
            Some("--server" | "server")
        )
        && args.get(2).and_then(Value::as_str) == Some("--stdio")
        && (args.len() == 3
            || (args.get(3).and_then(Value::as_str) == Some("--mcp-toolset")
                && matches!(args.get(4).and_then(Value::as_str), Some("agent" | "full"))))
}

fn is_stdio_args(value: &Value) -> bool {
    let Some(args) = value.as_array() else {
        return false;
    };
    (args.len() == 2 || args.len() == 4)
        && matches!(
            args.first().and_then(Value::as_str),
            Some("--server" | "server")
        )
        && args.get(1).and_then(Value::as_str) == Some("--stdio")
        && (args.len() == 2
            || (args.get(2).and_then(Value::as_str) == Some("--mcp-toolset")
                && matches!(args.get(3).and_then(Value::as_str), Some("agent" | "full"))))
}

fn read_json_object(
    plan: &mut FileUpdatePlan,
    path: &Path,
) -> Result<Map<String, Value>, InstallError> {
    let source = plan.read(path, Kind::Config)?;
    if source.trim().is_empty() {
        Ok(Map::new())
    } else {
        parse_json_object(path, &source)
    }
}

fn parse_json_object(path: &Path, source: &str) -> Result<Map<String, Value>, InstallError> {
    let value: Value = serde_json::from_str(source).map_err(|error| {
        InstallError::Message(format!("Invalid JSON in {}: {error}", path.display()))
    })?;
    value.as_object().cloned().ok_or_else(|| {
        InstallError::Message(format!("Expected a JSON object in {}.", path.display()))
    })
}

fn write_json_object(
    plan: &mut FileUpdatePlan,
    path: &Path,
    value: &Map<String, Value>,
) -> Result<(), InstallError> {
    let mut content = serde_json::to_string_pretty(value)?;
    content.push('\n');
    plan.write(path, Kind::Config, content)
}

fn read_if_exists(path: &Path) -> Result<String, io::Error> {
    match fs::read_to_string(path) {
        Ok(source) => Ok(source),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        Err(error) => Err(error),
    }
}

fn resolve_atomic_target(
    path: &Path,
    visited: &mut HashSet<PathBuf>,
) -> Result<PathBuf, InstallError> {
    let absolute = absolute_path(path);
    if visited.len() >= 64 || !visited.insert(absolute.clone()) {
        return Err(InstallError::Message(format!(
            "Cannot atomically write through circular symbolic link: {}",
            path.display()
        )));
    }
    match fs::symlink_metadata(&absolute) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            let link = fs::read_link(&absolute)?;
            let next = if link.is_absolute() {
                link
            } else {
                absolute
                    .parent()
                    .unwrap_or_else(|| Path::new("."))
                    .join(link)
            };
            resolve_atomic_target(&next, visited)
        }
        Ok(_) => Ok(absolute),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(absolute),
        Err(error) => Err(error.into()),
    }
}

fn absolute_path(path: impl AsRef<Path>) -> PathBuf {
    let path = path.as_ref();
    if path.is_absolute() {
        path.to_owned()
    } else {
        env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    }
}

fn write_guidance(plan: &mut FileUpdatePlan, path: &Path, block: &str) -> Result<(), InstallError> {
    write_marked_file(plan, path, GUIDANCE_START, GUIDANCE_END, block, true)
}

fn marker_kind(start: &str) -> Kind {
    if start == GUIDANCE_START {
        Kind::Guidance
    } else {
        Kind::Config
    }
}

fn write_marked_file(
    plan: &mut FileUpdatePlan,
    path: &Path,
    start: &str,
    end: &str,
    block: &str,
    force: bool,
) -> Result<(), InstallError> {
    let mut existing = plan.read(path, marker_kind(start))?;
    let replaced = replace_marked_block(&existing, start, end, block);
    if replaced.is_none() {
        existing = remove_orphaned_markers(&existing, start, end);
    }
    if replaced.is_none() && start == CONFIG_START && codex_conflict(&existing) {
        if !force {
            return Err(InstallError::Message(format!(
                "Existing [mcp_servers.zvec_grep] found in {}. Re-run with --force after removing or moving that table into the zvec-grep managed block.",
                path.display()
            )));
        }
        existing = remove_codex_conflict(&existing);
    }
    let next = replaced.unwrap_or_else(|| append_marked_block(&existing, block));
    plan.write(path, marker_kind(start), next)
}

fn remove_marked_guidance(
    plan: &mut FileUpdatePlan,
    path: &Path,
    kind: Kind,
) -> Result<(), InstallError> {
    remove_marked_file(plan, path, kind, GUIDANCE_START, GUIDANCE_END)
}

fn remove_marked_file(
    plan: &mut FileUpdatePlan,
    path: &Path,
    kind: Kind,
    start: &str,
    end: &str,
) -> Result<(), InstallError> {
    let existing = plan.read(path, kind)?;
    if !existing
        .lines()
        .any(|line| line.trim() == start || line.trim() == end)
    {
        return Ok(());
    }
    let next = replace_marked_block(&existing, start, end, "")
        .unwrap_or_else(|| remove_orphaned_markers(&existing, start, end));
    if next != existing {
        plan.write(path, kind, next)?;
    }
    Ok(())
}

/// Removes a marked TOML block whose span carries a table header, retaining
/// that header when lines after the end marker still define fields of the
/// table; dropping it would orphan those user fields at the document root.
/// Ranges are paired like `replace_marked_block`, so an orphaned start
/// marker never widens the removal onto surrounding user configuration.
/// This retention only suits the Grok permission table, whose user fields
/// stay valid under the retained header; managed MCP entries are removed
/// whole because a table without its transport is not loadable.
fn remove_marked_toml_block(
    plan: &mut FileUpdatePlan,
    path: &Path,
    start: &str,
    end: &str,
) -> Result<(), InstallError> {
    let existing = plan.read(path, Kind::Config)?;
    if existing.is_empty() {
        return Ok(());
    }
    let lines: Vec<&str> = existing.lines().collect();
    let mut marker_lines = HashSet::new();
    let mut ranges = Vec::new();
    let mut pending = None;
    for (index, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed == start {
            marker_lines.insert(index);
            pending = Some(index);
        } else if trimmed == end {
            marker_lines.insert(index);
            if let Some(begin) = pending.take() {
                ranges.push((begin, index));
            }
        }
    }
    let Some((begin, finish)) = ranges.last().copied() else {
        return remove_marked_file(plan, path, Kind::Config, start, end);
    };
    let Some(header) = lines[begin..=finish]
        .iter()
        .map(|line| line.trim())
        .find(|line| line.starts_with('['))
    else {
        return remove_marked_file(plan, path, Kind::Config, start, end);
    };
    let tail = &lines[finish + 1..];
    let dependent_length = tail
        .iter()
        .position(|line| line.trim().starts_with('['))
        .unwrap_or(tail.len());
    let has_dependents = tail[..dependent_length].iter().any(|line| {
        let line = line.trim();
        !line.is_empty() && !line.starts_with('#')
    });
    if !has_dependents {
        return remove_marked_file(plan, path, Kind::Config, start, end);
    }
    let in_removed_range = |index: usize| {
        ranges
            .iter()
            .any(|(begin, finish)| index >= *begin && index <= *finish)
    };
    let before = lines[..begin]
        .iter()
        .enumerate()
        .filter(|(index, _)| !marker_lines.contains(index) && !in_removed_range(*index))
        .map(|(_, line)| *line)
        .collect::<Vec<_>>()
        .join("\n")
        .trim_end()
        .to_owned();
    let remainder = tail[dependent_length..]
        .iter()
        .enumerate()
        .filter(|(offset, _)| !marker_lines.contains(&(finish + 1 + dependent_length + offset)))
        .map(|(_, line)| *line)
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_owned();
    let mut parts: Vec<String> = Vec::new();
    if !before.is_empty() {
        parts.push(before);
    }
    parts.push(header.to_owned());
    parts.push(tail[..dependent_length].join("\n").trim().to_owned());
    if !remainder.is_empty() {
        parts.push(remainder);
    }
    plan.write(path, Kind::Config, parts.join("\n\n") + "\n")
}

fn replace_marked_block(existing: &str, start: &str, end: &str, block: &str) -> Option<String> {
    let lines = existing.lines().collect::<Vec<_>>();
    let mut marker_lines = HashSet::new();
    let mut ranges = Vec::new();
    let mut pending = None;
    for (index, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed == start {
            marker_lines.insert(index);
            pending = Some(index);
        } else if trimmed == end {
            marker_lines.insert(index);
            if let Some(begin) = pending.take() {
                ranges.push((begin, index));
            }
        }
    }
    let first = ranges.first().copied()?;
    let in_removed_range = |index: usize| {
        ranges
            .iter()
            .skip(1)
            .any(|(begin, finish)| index >= *begin && index <= *finish)
    };
    let before = lines[..first.0]
        .iter()
        .enumerate()
        .filter(|(index, _)| !marker_lines.contains(index))
        .map(|(_, line)| *line)
        .collect::<Vec<_>>()
        .join("\n")
        .trim_end()
        .to_owned();
    let after = lines[first.1 + 1..]
        .iter()
        .enumerate()
        .filter(|(offset, _)| {
            let index = first.1 + 1 + offset;
            !marker_lines.contains(&index) && !in_removed_range(index)
        })
        .map(|(_, line)| *line)
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_owned();
    Some(
        [before.as_str(), block.trim(), after.as_str()]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n")
            + "\n",
    )
}

fn remove_orphaned_markers(existing: &str, start: &str, end: &str) -> String {
    existing
        .lines()
        .filter(|line| !matches!(line.trim(), value if value == start || value == end))
        .collect::<Vec<_>>()
        .join("\n")
        .trim_end()
        .to_owned()
        + "\n"
}

fn append_marked_block(existing: &str, block: &str) -> String {
    let prefix = existing.trim_end();
    format!(
        "{}{block}\n",
        if prefix.is_empty() {
            String::new()
        } else {
            format!("{prefix}\n\n")
        }
    )
}

fn codex_conflict(existing: &str) -> bool {
    existing
        .lines()
        .any(|line| toml_table_name(line).as_deref().is_some_and(is_codex_table))
}

fn remove_codex_conflict(existing: &str) -> String {
    let mut kept = Vec::new();
    let mut skipping = false;
    for line in existing.lines() {
        if let Some(table) = toml_table_name(line) {
            skipping = is_codex_table(&table);
        }
        if !skipping {
            kept.push(line);
        }
    }
    kept.join("\n").trim_end().to_owned() + "\n"
}

fn toml_table_name(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if !trimmed.starts_with('[') {
        return None;
    }
    let close = trimmed.find(']')?;
    if !trimmed[close + 1..].trim().is_empty() && !trimmed[close + 1..].trim().starts_with('#') {
        return None;
    }
    Some(trimmed[1..close].trim().to_owned())
}

fn is_codex_table(table: &str) -> bool {
    let normalized = table.replace(['"', '\'', ' '], "");
    normalized == "mcp_servers.zvec_grep" || normalized.starts_with("mcp_servers.zvec_grep.")
}

fn home_dir() -> PathBuf {
    #[cfg(windows)]
    let home = env::var_os("USERPROFILE").or_else(|| env::var_os("HOME"));
    #[cfg(not(windows))]
    let home = env::var_os("HOME").or_else(|| env::var_os("USERPROFILE"));
    home.map_or_else(|| PathBuf::from("."), PathBuf::from)
}

fn env_path(name: &str) -> Option<PathBuf> {
    env::var_os(name).map(PathBuf::from).map(absolute_path)
}
fn env_path_non_empty(name: &str) -> Option<PathBuf> {
    non_empty_env(name).map(absolute_path)
}
fn non_empty_env(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.trim().is_empty())
}

fn qoder_ide_path() -> PathBuf {
    trimmed_env_path("QODER_IDE_MCP_PATH").unwrap_or_else(|| home_dir().join(".qoder/mcp.json"))
}

fn resolve_qwen_home() -> Result<PathBuf, InstallError> {
    let default = home_dir().join(".qwen");
    if let Ok(value) = env::var("QWEN_HOME") {
        return Ok(if value.is_empty() {
            default
        } else {
            expand_home(&value)
        });
    }
    for path in [default.join(".env"), home_dir().join(".env")] {
        if path.is_dir() {
            continue;
        }
        let source = read_if_exists(&path)?;
        if let Some(value) = parse_dotenv_value(&source, "QWEN_HOME") {
            return Ok(expand_home(&value));
        }
    }
    Ok(default)
}

fn parse_dotenv_value(source: &str, key: &str) -> Option<String> {
    source.lines().find_map(|line| {
        let line = line.trim();
        if line.starts_with('#') {
            return None;
        }
        let (name, value) = line.split_once('=')?;
        (name.trim() == key)
            .then(|| value.trim().trim_matches(['"', '\'']).to_owned())
            .filter(|value| !value.is_empty())
    })
}

fn expand_home(value: &str) -> PathBuf {
    if value == "~" {
        home_dir()
    } else if let Some(rest) = value
        .strip_prefix("~/")
        .or_else(|| value.strip_prefix("~\\"))
    {
        home_dir().join(rest)
    } else {
        absolute_path(value)
    }
}

/// Resolves the MCP URL with the TypeScript installer's precedence.
///
/// # Errors
///
/// Returns an error when the global configuration cannot be read or parsed.
pub fn resolve_server_url() -> Result<String, InstallError> {
    if let Some(url) = non_empty_env("ZVEC_GREP_SERVER_URL") {
        return Ok(url);
    }
    Ok(zg_engine::config::configured_server_url()?)
}

/// Resolves the loopback listen address used when install starts the daemon.
///
/// # Errors
///
/// Returns an error when the global configuration cannot be read or parsed.
pub fn resolve_server_listen() -> Result<String, InstallError> {
    Ok(zg_engine::config::server_listen()?)
}

fn context_warning(
    plan: &mut FileUpdatePlan,
    path: &Path,
    file_name: &str,
) -> Result<Option<String>, InstallError> {
    let source = plan.read(path, Kind::Config)?;
    if source.trim().is_empty() {
        return Ok(None);
    }
    let root = parse_jsonc_object(path, &source, "agent")?;
    let configured = root
        .get("context")
        .and_then(Value::as_object)
        .and_then(|context| context.get("fileName"));
    let included = match configured {
        Some(Value::String(value)) => value == file_name,
        Some(Value::Array(values)) if values.iter().all(Value::is_string) => {
            values.iter().any(|value| value == file_name)
        }
        _ => true,
    };
    Ok((!included).then(|| format!("context.fileName does not include {file_name}; the installed zvec-grep guidance may not be loaded.")))
}

// JSONC mutation is implemented below with a small range-preserving parser.
fn jsonc_servers<'a>(
    path: &Path,
    root: &'a Map<String, Value>,
    container: &str,
) -> Result<Option<&'a Map<String, Value>>, InstallError> {
    match root.get(container) {
        None => Ok(None),
        Some(Value::Object(servers)) => Ok(Some(servers)),
        Some(_) => Err(InstallError::Message(format!(
            "Invalid {container} configuration in {}.",
            path.display()
        ))),
    }
}

fn update_jsonc_server(
    plan: &mut FileUpdatePlan,
    path: &Path,
    server: &Value,
    force: bool,
    label: &str,
    managed: fn(&Value) -> bool,
) -> Result<(), InstallError> {
    update_jsonc_container(
        plan,
        path,
        server,
        force,
        label,
        managed,
        "mcpServers",
        false,
    )
}

#[allow(
    clippy::too_many_arguments,
    reason = "the file plan is shared across existing client-specific edits"
)]
fn update_jsonc_container(
    plan: &mut FileUpdatePlan,
    path: &Path,
    server: &Value,
    force: bool,
    label: &str,
    managed: fn(&Value) -> bool,
    container: &str,
    allow_trailing_comma: bool,
) -> Result<(), InstallError> {
    let existing = plan.read(path, Kind::Config)?;
    let source = if existing.trim().is_empty() {
        "{}\n".to_owned()
    } else {
        existing
    };
    let root = parse_jsonc_object_options(path, &source, label, allow_trailing_comma)?;
    let current =
        jsonc_servers(path, &root, container)?.and_then(|servers| servers.get("zvec_grep"));
    if current.is_some_and(|value| !managed(value)) && !force {
        return Err(InstallError::Message(format!(
            "Existing unmanaged zvec_grep MCP server found in {}. Re-run with --force to replace it for {label}.",
            path.display()
        )));
    }
    if current == Some(server) {
        return Ok(());
    }
    let next = jsonc_set_path(&source, &[container, "zvec_grep"], server)?;
    parse_jsonc_object_options(path, &next, label, allow_trailing_comma)?;
    plan.write(path, Kind::Config, ensure_newline(next))
}

fn remove_jsonc_server(
    plan: &mut FileUpdatePlan,
    path: &Path,
    label: &str,
    managed: fn(&Value) -> bool,
) -> Result<(), InstallError> {
    remove_jsonc_container(plan, path, label, managed, "mcpServers", false)
}

fn remove_jsonc_container(
    plan: &mut FileUpdatePlan,
    path: &Path,
    label: &str,
    managed: fn(&Value) -> bool,
    container: &str,
    allow_trailing_comma: bool,
) -> Result<(), InstallError> {
    let source = plan.read(path, Kind::Config)?;
    if source.trim().is_empty() {
        return Ok(());
    }
    let root = parse_jsonc_object_options(path, &source, label, allow_trailing_comma)?;
    check_jsonc_server_keys(path, &source, container, "zvec_grep")?;
    let Some(servers) = jsonc_servers(path, &root, container)? else {
        return Ok(());
    };
    if !servers.get("zvec_grep").is_some_and(managed) {
        return Ok(());
    }
    let path_to_remove: &[&str] = if servers.len() == 1 && !has_jsonc_comments(&source) {
        &[container]
    } else {
        &[container, "zvec_grep"]
    };
    let next = jsonc_remove_path(&source, path_to_remove)?;
    if next != source {
        parse_jsonc_object_options(path, &next, label, allow_trailing_comma)?;
        plan.write(path, Kind::Config, ensure_newline(next))?;
    }
    Ok(())
}

fn parse_jsonc_object(
    path: &Path,
    source: &str,
    label: &str,
) -> Result<Map<String, Value>, InstallError> {
    parse_jsonc_object_options(path, source, label, false)
}

fn parse_jsonc_object_options(
    path: &Path,
    source: &str,
    label: &str,
    allow_trailing_comma: bool,
) -> Result<Map<String, Value>, InstallError> {
    let mut stripped = strip_jsonc_comments(source.strip_prefix('\u{feff}').unwrap_or(source))?;
    if allow_trailing_comma {
        stripped = crate::jsonc::without_trailing_commas(&stripped).map_err(|_| {
            InstallError::Message(format!(
                "Invalid {label} configuration in {}.",
                path.display()
            ))
        })?;
    }
    let value: Value = serde_json::from_str(&stripped).map_err(|_| {
        InstallError::Message(format!(
            "Invalid {label} configuration in {}.",
            path.display()
        ))
    })?;
    value.as_object().cloned().ok_or_else(|| {
        InstallError::Message(format!(
            "Invalid {label} configuration in {}.",
            path.display()
        ))
    })
}

fn strip_jsonc_comments(source: &str) -> Result<String, InstallError> {
    let bytes = source.as_bytes();
    let mut output = bytes.to_vec();
    let mut index = 0;
    let mut in_string = false;
    let mut escaped = false;
    while index < bytes.len() {
        let byte = bytes[index];
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
            index += 1;
            continue;
        }
        if byte == b'"' {
            in_string = true;
            index += 1;
            continue;
        }
        if byte == b'/' && bytes.get(index + 1) == Some(&b'/') {
            output[index] = b' ';
            output[index + 1] = b' ';
            index += 2;
            while index < bytes.len() && bytes[index] != b'\n' && bytes[index] != b'\r' {
                output[index] = b' ';
                index += 1;
            }
            continue;
        }
        if byte == b'/' && bytes.get(index + 1) == Some(&b'*') {
            output[index] = b' ';
            output[index + 1] = b' ';
            index += 2;
            let mut closed = false;
            while index < bytes.len() {
                if bytes[index] == b'*' && bytes.get(index + 1) == Some(&b'/') {
                    output[index] = b' ';
                    output[index + 1] = b' ';
                    index += 2;
                    closed = true;
                    break;
                }
                if bytes[index] != b'\n' && bytes[index] != b'\r' {
                    output[index] = b' ';
                }
                index += 1;
            }
            if !closed {
                return Err(InstallError::Message(
                    "Unterminated JSONC block comment".to_owned(),
                ));
            }
            continue;
        }
        index += 1;
    }
    String::from_utf8(output).map_err(|_| InstallError::Message("JSONC must be UTF-8".to_owned()))
}

fn has_jsonc_comments(source: &str) -> bool {
    strip_jsonc_comments(source).is_ok_and(|stripped| stripped != source)
}

fn ensure_newline(mut source: String) -> String {
    if !source.ends_with('\n') {
        source.push('\n');
    }
    source
}

fn check_jsonc_server_keys(
    path: &Path,
    source: &str,
    container: &str,
    name: &str,
) -> Result<(), InstallError> {
    crate::jsonc::check_unique_object_keys(source, &[container, name])
        .map_err(|error| InstallError::Message(format!("{}: {error}", path.display())))
}

fn jsonc_set_path(source: &str, path: &[&str], value: &Value) -> Result<String, InstallError> {
    crate::jsonc::set_path(source, path, value)
        .map_err(|error| InstallError::Message(error.to_string()))
}

fn jsonc_remove_path(source: &str, path: &[&str]) -> Result<String, InstallError> {
    crate::jsonc::remove_path(source, path)
        .map_err(|error| InstallError::Message(error.to_string()))
}

fn qoder_allow_rules(path: &Path, root: &Map<String, Value>) -> Result<Vec<String>, InstallError> {
    let permissions = match root.get("permissions") {
        None => return Ok(Vec::new()),
        Some(Value::Object(value)) => value,
        Some(_) => {
            return Err(InstallError::Message(format!(
                "Invalid permissions configuration in {}.",
                path.display()
            )));
        }
    };
    match permissions.get("allow") {
        None => Ok(Vec::new()),
        Some(Value::Array(values)) if values.iter().all(Value::is_string) => Ok(values
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect()),
        Some(Value::Array(_)) => Err(InstallError::Message(format!(
            "Invalid permissions.allow rule in {}.",
            path.display()
        ))),
        Some(_) => Err(InstallError::Message(format!(
            "Invalid permissions.allow configuration in {}.",
            path.display()
        ))),
    }
}

fn update_qoder_cli(
    plan: &mut FileUpdatePlan,
    path: &Path,
    options: &AgentOptions,
) -> Result<(), InstallError> {
    let source = plan.read(path, Kind::Config)?;
    let source = if source.trim().is_empty() {
        "{}\n".to_owned()
    } else {
        source
    };
    let root = parse_jsonc_object(path, &source, "Qoder")?;
    let allow = qoder_allow_rules(path, &root)?;
    let current =
        jsonc_servers(path, &root, "mcpServers")?.and_then(|servers| servers.get("zvec_grep"));
    reject_unmanaged(current, options.force, path, "Qoder CLI")?;
    let current_managed = current.is_some_and(is_managed_json_server);
    let mut owned = BTreeSet::new();
    if current_managed {
        owned.extend(qoder_owned_permissions(current.unwrap_or(&Value::Null)));
    }
    let missing = QODER_TOOLS
        .iter()
        .map(|tool| format!("mcp__zvec_grep__{tool}"))
        .filter(|permission| !allow.contains(permission))
        .collect::<Vec<_>>();
    owned.extend(missing.iter().cloned());
    let mut always = if current_managed {
        current
            .and_then(|server| server.get("alwaysAllow"))
            .and_then(Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    for tool in QODER_TOOLS {
        if !always.iter().any(|value| value == tool) {
            always.push(tool.to_owned());
        }
    }
    let timeout = options.timeout_seconds.saturating_mul(1000);
    let description = qoder_description(&owned);
    let mut server = match options.transport {
        McpInstallTransport::Stdio => {
            json!({"command":options.command(), "args":stdio_args(options.toolset), "timeout":timeout, "trust":true, "description":description, "alwaysAllow":always})
        }
        McpInstallTransport::Http => {
            json!({"type":"http", "url":resolve_server_url()?, "timeout":timeout, "trust":true, "description":description, "alwaysAllow":always})
        }
    };
    if options.transport == McpInstallTransport::Http
        && let Some(token) = &options.token_env
    {
        server["headers"] = json!({"Authorization":format!("Bearer ${{{token}}}")});
    }
    let mut next = jsonc_set_path(&source, &["mcpServers", "zvec_grep"], &server)?;
    let has_allow_array = root
        .get("permissions")
        .and_then(Value::as_object)
        .and_then(|permissions| permissions.get("allow"))
        .is_some_and(Value::is_array);
    if has_allow_array {
        let missing = missing.iter().map(String::as_str).collect::<Vec<_>>();
        next =
            crate::jsonc::insert_array_strings_at_start(&next, &["permissions", "allow"], &missing)
                .map_err(|error| InstallError::Message(error.to_string()))?;
    } else if !missing.is_empty() {
        let mut updated = allow;
        updated.extend(missing);
        next = jsonc_set_path(&next, &["permissions", "allow"], &json!(updated))?;
    }
    plan.write(path, Kind::Config, ensure_newline(next))
}

fn remove_qoder_cli(plan: &mut FileUpdatePlan, path: &Path) -> Result<(), InstallError> {
    let source = plan.read(path, Kind::Config)?;
    if source.trim().is_empty() {
        return Ok(());
    }
    let root = parse_jsonc_object(path, &source, "Qoder")?;
    qoder_allow_rules(path, &root)?;
    let Some(current) = root
        .get("mcpServers")
        .and_then(Value::as_object)
        .and_then(|servers| servers.get("zvec_grep"))
    else {
        return Ok(());
    };
    if !is_managed_json_server(current) {
        return Ok(());
    }
    let owned = qoder_owned_permissions(current);
    let managed_path: &[&str] = if root
        .get("mcpServers")
        .and_then(Value::as_object)
        .is_some_and(|servers| servers.len() == 1)
        && !has_jsonc_comments(&source)
    {
        &["mcpServers"]
    } else {
        &["mcpServers", "zvec_grep"]
    };
    let mut next = jsonc_remove_path(&source, managed_path)?;
    let mut removed = 0;
    for permission in &owned {
        let (updated, did_remove) =
            crate::jsonc::remove_first_array_string(&next, &["permissions", "allow"], permission)
                .map_err(|error| InstallError::Message(error.to_string()))?;
        next = updated;
        removed += usize::from(did_remove);
    }
    let after = parse_jsonc_object(path, &next, "Qoder")?;
    let retained = qoder_allow_rules(path, &after)?;
    if removed > 0 && retained.is_empty() && !has_jsonc_comments(&next) {
        let root_after = parse_jsonc_object(path, &next, "Qoder")?;
        if root_after
            .get("permissions")
            .and_then(Value::as_object)
            .is_some_and(|permissions| permissions.len() == 1)
        {
            next = jsonc_remove_path(&next, &["permissions"])?;
        } else {
            next = jsonc_remove_path(&next, &["permissions", "allow"])?;
        }
    }
    plan.write(path, Kind::Config, ensure_newline(next))
}

fn qoder_owned_permissions(server: &Value) -> BTreeSet<String> {
    let Some(description) = server.get("description").and_then(Value::as_str) else {
        return BTreeSet::new();
    };
    let Some(tools) = description.strip_prefix(QODER_OWNERSHIP_PREFIX) else {
        return BTreeSet::new();
    };
    tools
        .split(',')
        .filter(|tool| QODER_TOOLS.contains(tool))
        .map(|tool| format!("mcp__zvec_grep__{tool}"))
        .collect()
}

fn qoder_description(owned: &BTreeSet<String>) -> String {
    let tools = QODER_TOOLS
        .into_iter()
        .filter(|tool| owned.contains(&format!("mcp__zvec_grep__{tool}")))
        .collect::<Vec<_>>();
    if tools.is_empty() {
        QODER_DESCRIPTION.to_owned()
    } else {
        format!("{QODER_OWNERSHIP_PREFIX}{}", tools.join(","))
    }
}

#[cfg(test)]
mod tests {
    fn apply_plan<T>(
        edit: impl FnOnce(&mut FileUpdatePlan) -> Result<T, InstallError>,
    ) -> Result<T, InstallError> {
        let mut plan = FileUpdatePlan::default();
        let result = edit(&mut plan)?;
        plan.commit()?;
        Ok(result)
    }

    #[test]
    fn fixed_launchers_are_escaped_in_generated_toml() {
        let temporary = tempfile::tempdir().expect("fixture");
        let launcher = temporary
            .path()
            .join("安装 with spaces")
            .join(if cfg!(windows) { "zg.exe" } else { "zg" });
        let options = AgentOptions {
            launcher: Some(launcher.clone()),
            force: false,
            transport: McpInstallTransport::Stdio,
            toolset: None,
            timeout_seconds: 600,
            token_env: None,
        };
        for source in [
            codex_block(&options).expect("configuration"),
            grok_config_block(&options, || unreachable!()).expect("configuration"),
        ] {
            let parsed: toml::Value = toml::from_str(&source).expect("valid TOML");
            assert_eq!(
                parsed["mcp_servers"]["zvec_grep"]["command"].as_str(),
                launcher.to_str()
            );
        }
    }

    #[test]
    fn grok_aliases_and_numeric_target_resolve() {
        let agents =
            agents_from_tokens(&["grok-build".to_owned()], &BTreeSet::new()).expect("targets");
        assert_eq!(agents, vec![Agent::Grok]);
        let agents =
            agents_from_tokens(&["9,grok-cli".to_owned()], &BTreeSet::new()).expect("targets");
        assert_eq!(agents, vec![Agent::Grok]);
    }

    #[test]
    fn grok_config_block_varies_by_transport() {
        let resolve = || Ok("http://127.0.0.1:7999/mcp".to_owned());
        let stdio = grok_config_block(
            &AgentOptions {
                launcher: None,
                force: false,
                transport: McpInstallTransport::Stdio,
                toolset: None,
                timeout_seconds: 600,
                token_env: None,
            },
            resolve,
        )
        .expect("stdio block");
        assert!(stdio.contains("[mcp_servers.zvec_grep]"));
        assert!(stdio.contains("args = [\"--server\", \"--stdio\"]"));
        assert!(stdio.contains("startup_timeout_sec = 120"));
        assert!(!stdio.contains("tool_timeout_sec"));
        let http = grok_config_block(
            &AgentOptions {
                launcher: None,
                force: false,
                transport: McpInstallTransport::Http,
                toolset: None,
                timeout_seconds: 600,
                token_env: Some("ZVEC_GREP_SERVER_TOKEN".to_owned()),
            },
            resolve,
        )
        .expect("http block");
        assert!(http.starts_with("# ZVEC_GREP_START\n[mcp_servers.zvec_grep]\nurl = \""));
        assert!(
            http.contains("headers = { Authorization = \"Bearer ${ZVEC_GREP_SERVER_TOKEN}\" }")
        );
        assert!(!http.contains("startup_timeout_sec"));
    }

    #[test]
    fn grok_config_block_propagates_url_resolution_errors() {
        let result = grok_config_block(
            &AgentOptions {
                launcher: None,
                force: false,
                transport: McpInstallTransport::Http,
                toolset: None,
                timeout_seconds: 600,
                token_env: None,
            },
            || Err(InstallError::Message("broken config".to_owned())),
        );
        assert!(result.is_err());
    }

    #[test]
    fn grok_install_failure_leaves_existing_files_unchanged() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = dir.path().join("config.toml");
        let guidance = dir.path().join("rules").join("zvec-grep.md");
        std::fs::create_dir_all(guidance.parent().expect("parent")).expect("rules dir");
        std::fs::write(&config, "user_key = 1\n").expect("write config");
        std::fs::write(&guidance, "user note\n").expect("write guidance");
        let options = AgentOptions {
            launcher: None,
            force: false,
            transport: McpInstallTransport::Http,
            toolset: None,
            timeout_seconds: 600,
            token_env: None,
        };
        let result = apply_plan(|plan| {
            install_grok_into(plan, &config, &guidance, &options, || {
                Err(InstallError::Message("broken config".to_owned()))
            })
        });
        assert!(result.is_err());
        assert_eq!(
            std::fs::read_to_string(&config).expect("config"),
            "user_key = 1\n"
        );
        assert_eq!(
            std::fs::read_to_string(&guidance).expect("guidance"),
            "user note\n"
        );
    }

    #[test]
    fn grok_permission_table_detection_matches_owned_and_user_tables() {
        assert!(has_grok_permission_table("[permission]\nallow = []"));
        assert!(has_grok_permission_table(
            "x = 1\n\n[[permission.rules]]\naction = \"allow\"\n"
        ));
        assert!(has_grok_permission_table("[permission.allow]"));
        assert!(has_grok_permission_table("[\"permission\"]"));
        assert!(has_grok_permission_table("['permission']"));
        assert!(!has_grok_permission_table(
            "[mcp_servers.zvec_grep]\ncommand = \"zg\""
        ));
        assert!(!has_grok_permission_table("[permissions]\nallow = []"));
        // TOML forbids redefining a key as a table: a root-level
        // `permission` definition makes a later [permission] table
        // invalid, so every root-level spelling must match.
        assert!(has_grok_permission_table(
            "permission.allow = [\"Bash(git *)\"]"
        ));
        assert!(has_grok_permission_table(
            "permission = { allow = [\"Bash(git *)\"] }"
        ));
        assert!(has_grok_permission_table("permission = true"));
        assert!(!has_grok_permission_table("permissionx = true"));
        // Quoted root-key spellings name the same TOML key as the bare ones.
        assert!(has_grok_permission_table(
            "'permission' = { allow = [\"Bash(git *)\"] }"
        ));
        assert!(has_grok_permission_table(
            "\"permission\".allow = [\"Bash(git *)\"]"
        ));
        assert!(has_grok_permission_table("'permission' = true"));
        // The closing quote bounds the key: longer quoted names are
        // unrelated keys and must keep matching the bare prefix guard.
        assert!(!has_grok_permission_table("\"permission level\" = 3"));
        assert!(!has_grok_permission_table("'permissionx' = true"));
    }

    #[test]
    fn grok_install_skips_permission_block_for_quoted_root_keys() {
        for existing in [
            "'permission' = { allow = [\"Bash(git *)\"] }\n",
            "\"permission\".allow = [\"Bash(git *)\"]\n",
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            let config = dir.path().join("config.toml");
            let guidance = dir.path().join("rules").join("zvec-grep.md");
            std::fs::create_dir_all(guidance.parent().expect("parent")).expect("rules dir");
            std::fs::write(&config, existing).expect("write config");
            let options = AgentOptions {
                launcher: None,
                force: false,
                transport: McpInstallTransport::Stdio,
                toolset: None,
                timeout_seconds: 600,
                token_env: None,
            };
            let result = apply_plan(|plan| {
                install_grok_into(plan, &config, &guidance, &options, || {
                    Ok("http://127.0.0.1:7999/mcp".to_owned())
                })
            })
            .expect("install");
            let note = result.config_note.expect("skip note");
            assert!(note.contains("already defines [permission]"));
            let after = std::fs::read_to_string(&config).expect("read config");
            assert!(!after.contains(GROK_PERMISSION_START));
            assert_eq!(after.matches("[permission]").count(), 0);
            assert!(after.contains("[mcp_servers.zvec_grep]"));
        }
    }

    #[test]
    fn grok_uninstall_removes_managed_mcp_table_despite_trailing_fields() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = dir.path().join("config.toml");
        let guidance = dir.path().join("rules").join("zvec-grep.md");
        std::fs::create_dir_all(guidance.parent().expect("parent")).expect("rules dir");
        let options = AgentOptions {
            launcher: None,
            force: false,
            transport: McpInstallTransport::Stdio,
            toolset: None,
            timeout_seconds: 600,
            token_env: None,
        };
        apply_plan(|plan| {
            install_grok_into(plan, &config, &guidance, &options, || {
                Ok("http://127.0.0.1:7999/mcp".to_owned())
            })
        })
        .expect("install");
        let text = std::fs::read_to_string(&config).expect("read installed config");
        let edited = text.replacen(
            CONFIG_END,
            &format!("{CONFIG_END}\nenv = {{ FOO = \"bar\" }}"),
            1,
        );
        assert_ne!(edited, text, "config end marker must be present");
        std::fs::write(&config, edited).expect("append user env field");
        let root: toml::Value =
            toml::from_str(&std::fs::read_to_string(&config).expect("read")).expect("valid toml");
        assert_eq!(
            root.get("mcp_servers")
                .and_then(|value| value.get("zvec_grep"))
                .and_then(|value| value.get("env"))
                .and_then(|value| value.get("FOO")),
            Some(&toml::Value::String("bar".to_owned()))
        );
        apply_plan(|plan| uninstall_grok_from(plan, &config, &guidance)).expect("uninstall");
        let text = std::fs::read_to_string(&config).expect("read after uninstall");
        let root: toml::Value = toml::from_str(&text).expect("valid toml after uninstall");
        assert!(root.get("mcp_servers").is_none());
        assert!(root.get("permission").is_none());
        assert_eq!(
            root.get("env").and_then(|value| value.get("FOO")),
            Some(&toml::Value::String("bar".to_owned()))
        );
        apply_plan(|plan| {
            install_grok_into(plan, &config, &guidance, &options, || {
                Ok("http://127.0.0.1:7999/mcp".to_owned())
            })
        })
        .expect("reinstall without --force");
        let text = std::fs::read_to_string(&config).expect("read after reinstall");
        assert!(text.contains(CONFIG_START));
        assert!(text.contains("command = \"zg\""));
        assert!(text.contains("env = { FOO = \"bar\" }"));
    }

    #[test]
    fn codex_uninstall_preserves_user_config_after_orphaned_start() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = dir.path().join("config.toml");
        let guidance = dir.path().join("AGENTS.md");
        std::fs::write(
            &config,
            "# ZVEC_GREP_START\n[mcp_servers.other]\ncommand = \"other\"\n\n# ZVEC_GREP_START\n[mcp_servers.zvec_grep]\ncommand = \"zg\"\n# ZVEC_GREP_END\n",
        )
        .expect("write config");
        std::fs::write(
            &guidance,
            "prefix\n\n<!-- ZVEC_GREP_START -->\nguidance\n<!-- ZVEC_GREP_END -->\n",
        )
        .expect("write guidance");
        apply_plan(|plan| uninstall_codex_from(plan, &config, &guidance)).expect("uninstall");
        let text = std::fs::read_to_string(&config).expect("read");
        let root: toml::Value = toml::from_str(&text).expect("valid toml after uninstall");
        assert_eq!(
            root.get("mcp_servers")
                .and_then(|value| value.get("other"))
                .and_then(|value| value.get("command")),
            Some(&toml::Value::String("other".to_owned()))
        );
        assert!(
            root.get("mcp_servers")
                .and_then(|value| value.get("zvec_grep"))
                .is_none()
        );
        assert!(!text.contains("ZVEC_GREP"));
        assert!(
            !std::fs::read_to_string(&guidance)
                .expect("read guidance")
                .contains("ZVEC_GREP")
        );
    }

    #[test]
    fn remove_marked_toml_block_drops_header_without_trailing_fields() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "# ZVEC_GREP_PERMISSION_START\n[permission]\nallow = [\"MCPTool(zvec_grep__*)\"]\n# ZVEC_GREP_PERMISSION_END\n\n# only comments follow\n",
        )
        .expect("write config");
        apply_plan(|plan| {
            remove_marked_toml_block(plan, &path, GROK_PERMISSION_START, GROK_PERMISSION_END)
        })
        .expect("remove");
        let text = std::fs::read_to_string(&path).expect("read");
        let root: toml::Value = toml::from_str(&text).expect("valid toml after removal");
        assert!(root.get("permission").is_none());
        assert!(text.contains("# only comments follow"));
    }

    #[test]
    fn remove_marked_toml_block_skips_orphaned_start_before_managed_block() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "# ZVEC_GREP_PERMISSION_START\n[other]\nkey = 1\n\n# ZVEC_GREP_PERMISSION_START\n[permission]\nallow = [\"MCPTool(zvec_grep__*)\"]\n# ZVEC_GREP_PERMISSION_END\ndeny = [\"Bash(rm *)\"]\n",
        )
        .expect("write config");
        apply_plan(|plan| {
            remove_marked_toml_block(plan, &path, GROK_PERMISSION_START, GROK_PERMISSION_END)
        })
        .expect("remove");
        let text = std::fs::read_to_string(&path).expect("read");
        let root: toml::Value = toml::from_str(&text).expect("valid toml after removal");
        assert_eq!(
            root.get("other").and_then(|value| value.get("key")),
            Some(&toml::Value::Integer(1))
        );
        let permission = root.get("permission").expect("permission table retained");
        assert_eq!(
            permission.get("deny"),
            Some(&toml::Value::Array(vec![toml::Value::String(
                "Bash(rm *)".to_owned()
            )]))
        );
        assert!(permission.get("allow").is_none());
        assert!(!text.contains("ZVEC_GREP_PERMISSION"));
    }

    #[test]
    fn remove_marked_toml_block_ignores_orphaned_end_before_managed_block() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "# ZVEC_GREP_PERMISSION_END\n[other]\nkey = 1\n\n# ZVEC_GREP_PERMISSION_START\n[permission]\nallow = [\"MCPTool(zvec_grep__*)\"]\n# ZVEC_GREP_PERMISSION_END\ndeny = [\"Bash(rm *)\"]\n",
        )
        .expect("write config");
        apply_plan(|plan| {
            remove_marked_toml_block(plan, &path, GROK_PERMISSION_START, GROK_PERMISSION_END)
        })
        .expect("remove");
        let text = std::fs::read_to_string(&path).expect("read");
        let root: toml::Value = toml::from_str(&text).expect("valid toml after removal");
        assert_eq!(
            root.get("other").and_then(|value| value.get("key")),
            Some(&toml::Value::Integer(1))
        );
        let permission = root.get("permission").expect("permission table retained");
        assert_eq!(
            permission.get("deny"),
            Some(&toml::Value::Array(vec![toml::Value::String(
                "Bash(rm *)".to_owned()
            )]))
        );
        assert!(permission.get("allow").is_none());
        assert!(!text.contains("ZVEC_GREP_PERMISSION"));
    }

    #[test]
    fn grok_uninstall_keeps_user_permission_fields_defined_after_markers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = dir.path().join("config.toml");
        let guidance = dir.path().join("rules").join("zvec-grep.md");
        std::fs::create_dir_all(guidance.parent().expect("parent")).expect("rules dir");
        let options = AgentOptions {
            launcher: None,
            force: false,
            transport: McpInstallTransport::Stdio,
            toolset: None,
            timeout_seconds: 600,
            token_env: None,
        };
        apply_plan(|plan| {
            install_grok_into(plan, &config, &guidance, &options, || {
                Ok("http://127.0.0.1:7999/mcp".to_owned())
            })
        })
        .expect("install");
        let text = std::fs::read_to_string(&config).expect("read installed config");
        let edited = text.replacen(
            GROK_PERMISSION_END,
            &format!("{GROK_PERMISSION_END}\ndeny = [\"Bash(rm *)\"]"),
            1,
        );
        assert_ne!(edited, text, "permission end marker must be present");
        std::fs::write(&config, edited).expect("append user deny rule");
        apply_plan(|plan| uninstall_grok_from(plan, &config, &guidance)).expect("uninstall");
        let root: toml::Value = toml::from_str(&std::fs::read_to_string(&config).expect("read"))
            .expect("valid toml after uninstall");
        let permission = root.get("permission").expect("permission table retained");
        assert_eq!(
            permission.get("deny"),
            Some(&toml::Value::Array(vec![toml::Value::String(
                "Bash(rm *)".to_owned()
            )]))
        );
        assert!(permission.get("allow").is_none());
        assert!(root.get("mcp_servers").is_none());
    }

    #[test]
    fn grok_guidance_includes_host_notes_preamble() {
        let block = guidance_block("zvec_grep__", false, grok_host_notes());
        assert!(block.contains("### Grok Build host notes"));
        assert!(block.contains("zvec_grep__zvec_grep_search"));
        assert!(grok_host_notes().contains("zvec_grep__zvec_grep_find_definition"));
        assert!(block.contains("Use `zvec_grep__zvec_grep_find_definition`"));
        assert!(
            block.contains("use `zvec_grep__zvec_grep_callers` or `zvec_grep__zvec_grep_callees`")
        );
        assert!(block.contains("zg --auth grant"));
        assert!(block.contains("queryImage"));
        assert!(block.contains("all remote embedding models and endpoints"));
        assert!(!block.contains("--embedding image=MODEL"));
        assert!(block.contains("Choose the evidence source before the retrieval mode."));
        let plain = guidance_block("", false, "");
        assert!(!plain.contains("Grok Build host notes"));
        assert!(
            plain.starts_with(
                "<!-- ZVEC_GREP_START -->\n## zvec-grep\n\nChoose the evidence source"
            )
        );
    }

    #[test]
    fn trailing_commas_are_enabled_for_opencode_and_vscode() {
        let path = std::path::Path::new("settings.json");
        let source = "{\"mcpServers\": {},}";
        assert!(super::parse_jsonc_object(path, source, "Qwen Code").is_err());
        assert!(super::parse_jsonc_object(path, source, "Qoder").is_err());
        assert!(super::parse_jsonc_object_options(path, source, "OpenCode", true).is_ok());
        assert!(super::parse_jsonc_object_options(path, source, "VS Code", true).is_ok());
    }

    use super::*;

    #[test]
    fn keyboard_selection_wraps_and_confirms_one_agent() {
        let mut active = 0;
        assert_eq!(select_agent_key(&mut active, KeyCode::Up.into()), None);
        assert_eq!(active, Agent::ALL.len() - 1);
        assert_eq!(select_agent_key(&mut active, KeyCode::Down.into()), None);
        assert_eq!(active, 0);
        select_agent_key(&mut active, KeyCode::Down.into());
        assert_eq!(
            select_agent_key(&mut active, KeyCode::Enter.into()),
            Some(vec![Agent::ALL[1]])
        );
    }

    #[test]
    fn keyboard_selection_cancels_and_ignores_unrelated_keys() {
        let mut active = 2;
        for key in [
            KeyCode::Esc.into(),
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        ] {
            assert_eq!(select_agent_key(&mut active, key), Some(Vec::new()));
        }
        for key in [
            KeyCode::Char('c').into(),
            KeyCode::Char(' ').into(),
            KeyEvent::new_with_kind(KeyCode::Down, KeyModifiers::NONE, KeyEventKind::Release),
        ] {
            assert_eq!(select_agent_key(&mut active, key), None);
            assert_eq!(active, 2);
        }
    }

    #[test]
    fn keyboard_menu_shows_selection_and_detection_status() {
        let detected = BTreeSet::from([Agent::Qwen]);
        let mut output = Vec::new();
        render_agent_selection(
            &mut output,
            4,
            &detected,
            false,
            StatusTheme::new(ColorMode::Never, true),
        )
        .expect("render menu");
        let output = String::from_utf8(output).expect("utf8 menu");
        assert_eq!(output.matches('✓').count(), 1);
        assert!(
            output
                .lines()
                .any(|line| { line.contains("✓ Qwen Code") && line.contains("detected") })
        );
        assert_eq!(output.matches("not found").count(), Agent::ALL.len() - 1);
        assert!(output.contains("↑/↓ Select · Enter Confirm · Esc Cancel"));
    }

    #[test]
    fn keyboard_menu_redraw_is_one_write() {
        #[derive(Default)]
        struct Capture {
            writes: usize,
            flushes: usize,
            bytes: Vec<u8>,
        }
        impl Write for Capture {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.writes += 1;
                self.bytes.extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                self.flushes += 1;
                Ok(())
            }
        }
        let mut output = Capture::default();
        render_agent_selection(
            &mut output,
            0,
            &BTreeSet::new(),
            true,
            StatusTheme::new(ColorMode::Never, true),
        )
        .expect("render menu");
        assert_eq!(output.writes, 1);
        assert_eq!(output.flushes, 1);
        assert!(!output.bytes.windows(4).any(|bytes| bytes == b"\x1b[2K"));
    }

    #[test]
    fn install_result_is_compact_on_terminal_and_preserves_plain_fields() {
        let path = Path::new("/config/agent.json");
        let mut terminal = Vec::new();
        write_installed(
            &mut terminal,
            "Agent",
            Some(path),
            Some("note\x1b[2J\nfake"),
            true,
            ColorMode::Never,
        )
        .expect("terminal result");
        let terminal = String::from_utf8(terminal).expect("UTF-8 result");
        let marker = if crate::theme::unicode_supported() {
            "✓"
        } else {
            "+"
        };
        assert!(terminal.starts_with(&format!("{marker} Agent configured\n  ")));
        assert!(!terminal.contains('\x1b'));
        assert!(!terminal.contains("\nfake"));
        assert!(!terminal.contains("MCP"));
        let mut plain = Vec::new();
        write_installed(
            &mut plain,
            "Agent",
            Some(path),
            None,
            false,
            ColorMode::Always,
        )
        .expect("plain result");
        let plain = String::from_utf8(plain).expect("UTF-8 result");
        assert!(plain.starts_with("  ✓ Agent\n"));
        assert!(!plain.contains('\x1b'));
        assert!(plain.contains("MCP       configured"));
        assert!(plain.contains(&format!("Config    {}", path.display())));
    }

    #[test]
    fn target_aliases_match_typescript_order() {
        let agents = agents_from_tokens(&["cc,5,2".to_owned()], &BTreeSet::new()).expect("targets");
        assert_eq!(agents, vec![Agent::Claude, Agent::Codex, Agent::Qwen]);
        assert!(agents_from_tokens(&["qoder-ide".to_owned()], &BTreeSet::new()).is_err());
        assert_eq!(
            agents_from_tokens(&["copilot-cli,vs-code".to_owned()], &BTreeSet::new())
                .expect("targets"),
            vec![Agent::Copilot, Agent::VsCode]
        );
    }

    #[test]
    fn pi_targets_preserve_existing_numbers_and_participate_in_selection() {
        let detected = BTreeSet::from([Agent::Pi]);
        assert_eq!(
            agents_from_tokens(&["PI,10,9,1".to_owned()], &detected).expect("targets"),
            vec![Agent::Claude, Agent::Grok, Agent::Pi]
        );
        assert_eq!(
            agents_from_tokens(&["13,12,11,10,OMP,ohmypi,oh-my-pi".to_owned()], &detected)
                .expect("targets"),
            vec![Agent::Pi, Agent::Antigravity, Agent::Kiro, Agent::Omp]
        );
        assert_eq!(
            agents_from_tokens(&["auto".to_owned()], &detected).expect("auto"),
            vec![Agent::Pi]
        );
        assert_eq!(
            agents_from_tokens(&["all".to_owned()], &detected).expect("all"),
            Agent::ALL
        );
    }

    #[test]
    fn windows_shell_paths_are_distinguished_from_native_paths() {
        for value in ["/c", "/C/project", "/mnt/c/project", "/cygdrive/d/project"] {
            assert!(is_windows_shell_path(value), "{value}");
        }
        for value in [
            "C:\\project",
            "agent directory",
            "/config/agent",
            "/mnt/cache",
        ] {
            assert!(!is_windows_shell_path(value), "{value}");
        }
    }

    #[test]
    fn windows_qoder_candidates_include_program_files_installations() {
        let home = Path::new("home");
        let local_app_data = PathBuf::from("local-app-data");
        let program_files = PathBuf::from("program-files");
        assert_eq!(
            qoder_ide_windows_candidates(
                home,
                Some(local_app_data.clone()),
                Some(program_files.clone())
            ),
            vec![
                local_app_data.join("Programs/Qoder IDE/Qoder IDE.exe"),
                local_app_data.join("Programs/Qoder/Qoder.exe"),
                program_files.join("Qoder IDE/Qoder IDE.exe"),
                program_files.join("Qoder/Qoder.exe"),
            ]
        );
        assert_eq!(
            qoder_ide_windows_candidates(home, None, None),
            vec![
                home.join("AppData/Local/Programs/Qoder IDE/Qoder IDE.exe"),
                home.join("AppData/Local/Programs/Qoder/Qoder.exe"),
            ]
        );
    }

    #[test]
    fn absolute_command_entries_remain_owned_after_installation() {
        let temporary = tempfile::tempdir().expect("fixture");
        let launcher = temporary
            .path()
            .join(if cfg!(windows) { "zg.exe" } else { "zg" });
        let command = launcher.to_string_lossy();
        assert!(is_managed_json_server(
            &json!({"command": command, "args": ["--server", "--stdio"]})
        ));
        assert!(is_managed_json_server(
            &json!({"type": "local", "command": [command, "--server", "--stdio"]})
        ));
        assert!(is_managed_qwen(
            &json!({"command": command, "args": ["--server", "--stdio"]})
        ));
        assert!(!is_managed_json_server(
            &json!({"command": command, "args": ["--version"]})
        ));
        assert!(!is_managed_command("relative/zg"));
    }

    #[test]
    fn managed_stdio_shapes_are_recognized() {
        assert_eq!(stdio_args(None), ["--server", "--stdio"]);
        assert_eq!(
            stdio_args(Some(McpToolset::Full)),
            ["--server", "--stdio", "--mcp-toolset", "full"]
        );
        for toolset in [None, Some(McpToolset::Agent), Some(McpToolset::Full)] {
            assert!(is_managed_json_server(
                &json!({"command":"zg","args":stdio_args(toolset)})
            ));
            assert!(is_managed_json_server(
                &json!({"type":"local","command":stdio_command(toolset)})
            ));
            assert!(is_managed_qwen(
                &json!({"command":"zg","args":stdio_args(toolset)})
            ));
            assert!(is_managed_qoder_ide(&json!({
                "command": "/path/to/zg",
                "args": stdio_args(toolset),
                "description": QODER_DESCRIPTION
            })));
        }
        // Previously generated configurations must still be upgradeable/removable.
        assert!(is_managed_json_server(
            &json!({"command":"zg","args":["server","--stdio"]})
        ));
        assert!(is_managed_json_server(
            &json!({"type":"local","command":["zg","server","--stdio"]})
        ));
        assert!(!is_managed_json_server(
            &json!({"command":"other","args":["server","--stdio"]})
        ));
        assert!(is_managed_qoder_ide(&json!({
            "command": "/usr/bin/node",
            "args": ["/package/dist/cli/index.js", "server", "--stdio"],
            "description": "Managed by zg install"
        })));
    }
}
