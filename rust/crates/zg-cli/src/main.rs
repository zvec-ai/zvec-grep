use std::{
    error::Error,
    io::{self, IsTerminal, Write},
    path::Path,
    process::ExitCode,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
};

#[cfg(unix)]
use std::{os::unix::process::CommandExt, process::Command};

use tokio::runtime::Builder;
use tracing_subscriber::EnvFilter;
use zg_cli::{
    Cli, CliPlan, ClientMode, Direction, IndexOperation, InstallOutcome, McpInstallTransport,
    McpToolset, ServerPlan, ServerStartArgs,
};
use zg_daemon::{DaemonStatus, ListenAddress, McpToolset as DaemonMcpToolset, ServerConfig};
use zg_daemon_protocol::{DaemonCommand, DaemonReply};
use zg_engine::{
    EngineError, ZvecGrep,
    api::{
        context::ContextOptions, definitions::DefinitionOptions, relationships::RelationshipOptions,
    },
};

static DAEMON_LOGGING: AtomicBool = AtomicBool::new(false);
static OUTPUT_OPTIONS: OnceLock<zg_app::OutputOptions> = OnceLock::new();

fn output_options() -> zg_app::OutputOptions {
    OUTPUT_OPTIONS.get().copied().unwrap_or_default()
}

fn report_error(error: &(dyn Error + 'static)) {
    let options = output_options();
    let terminal = zg_cli::stderr_supports_ansi();
    let report = if let Some(error) = error.downcast_ref::<EngineError>() {
        Some((error.report(), None))
    } else {
        match error.downcast_ref::<zg_daemon::DaemonError>() {
            Some(zg_daemon::DaemonError::Remote { report, retryable }) => {
                Some(((**report).clone(), Some(*retryable)))
            }
            Some(zg_daemon::DaemonError::Engine(error)) => Some((error.report(), None)),
            _ => None,
        }
    };
    if let Some((report, retryable)) = report {
        let _ =
            zg_cli::write_error_report(io::stderr().lock(), &report, retryable, options, terminal);
    } else {
        let _ =
            zg_cli::write_error_message(io::stderr().lock(), &error.to_string(), options, terminal);
    }
}

fn report_warning(message: &str) {
    let _ = zg_cli::write_message(
        io::stderr().lock(),
        zg_cli::MessageKind::Warning,
        message
            .trim_start_matches("Warning: ")
            .trim_start_matches("warning: "),
        &[],
        output_options().color,
        zg_cli::stderr_supports_ansi(),
    );
}

fn animated_progress(options: zg_app::OutputOptions) -> bool {
    zg_cli::stderr_supports_ansi() && !options.debug && std::env::var_os("RUST_LOG").is_none()
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(error) if is_engine_error(error.as_ref(), EngineError::CANCELLED) => {
            if zg_cli::stderr_supports_ansi() {
                let _ = zg_cli::write_message(
                    io::stderr().lock(),
                    zg_cli::MessageKind::Info,
                    "Cancelled",
                    &[],
                    output_options().color,
                    true,
                );
            }
            ExitCode::from(130)
        }
        Err(error) => {
            report_error(error.as_ref());
            if DAEMON_LOGGING.load(Ordering::Relaxed) {
                tracing::error!(%error, "daemon failed");
            }
            ExitCode::FAILURE
        }
    }
}

fn parse_cli() -> (Cli, Option<String>) {
    let arguments = std::env::args_os().collect::<Vec<_>>();
    let warning = zg_cli::compatibility_warning_for_args(&arguments[1..]);
    let diagnostic_color = zg_cli::diagnostic_color_for_args(&arguments[1..]);
    let cli = Cli::try_parse_from(arguments).unwrap_or_else(|error| {
        if let Some(warning) = &warning {
            let _ = zg_cli::write_warning(
                io::stderr().lock(),
                warning,
                diagnostic_color,
                zg_cli::stderr_supports_ansi(),
            );
        }
        zg_cli::exit_parse_error(&error, diagnostic_color);
    });
    (cli, warning)
}

mod standalone;

fn run() -> Result<ExitCode, Box<dyn Error>> {
    #[cfg(unix)]
    {
        // Pin executable-relative resources before a later update changes a command symlink.
        let executable = std::env::current_exe()?;
        let resolved = executable.canonicalize()?;
        if executable != resolved {
            return Err(Command::new(resolved)
                .args(std::env::args_os().skip(1))
                .exec()
                .into());
        }
    }
    let (cli, warning) = parse_cli();
    let _ = OUTPUT_OPTIONS.set(cli.output_options());
    let warn = || {
        if let Some(warning) = &warning {
            let _ = zg_cli::write_warning(
                io::stderr().lock(),
                warning,
                output_options().color,
                zg_cli::stderr_supports_ansi(),
            );
        }
    };
    let positional_warning = cli.positional_query_warning();
    let mut plan = cli
        .into_plan(std::env::current_dir()?)
        .inspect_err(|_| warn())?;
    if let CliPlan::Install(args) = &mut plan
        && args.launcher.is_none()
    {
        args.launcher = standalone::installed_launcher()?;
    }
    match &plan {
        CliPlan::Rg(args) => {
            warn();
            return Ok(ZvecGrep::run_pattern_cli(args));
        }
        CliPlan::Help(topic) => {
            warn();
            zg_cli::print_help(topic.as_deref())?;
            return Ok(ExitCode::SUCCESS);
        }
        CliPlan::Version => {
            warn();
            writeln!(zg_cli::stdout(), "{}", env!("CARGO_PKG_VERSION"))?;
            return Ok(ExitCode::SUCCESS);
        }
        CliPlan::Install(args) if args.upgrade_installed => {
            zg_cli::execute_upgrade_installed(args)?;
            return Ok(ExitCode::SUCCESS);
        }
        CliPlan::Standalone(args) => {
            Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(standalone::execute(args))?;
            return Ok(ExitCode::SUCCESS);
        }
        _ => {}
    }
    #[cfg(target_os = "macos")]
    if may_initialize_metal(&plan) {
        install_darwin_metal_residency_mitigation()?;
    }
    // Emit after a possible re-exec so macOS prints each warning only once.
    warn();
    if let Some(warning) = positional_warning {
        report_warning(&warning);
    }
    run_with_tracing(plan)
}

fn run_with_tracing(plan: CliPlan) -> Result<ExitCode, Box<dyn Error>> {
    let (error_presentation, explicit_index_dir) = match &plan {
        CliPlan::Index {
            output,
            operation: IndexOperation::Build(options),
            ..
        } => (Some(*output), options.index_dir.clone()),
        CliPlan::Query { output, .. }
        | CliPlan::Status { output, .. }
        | CliPlan::Index { output, .. } => (Some(*output), None),
        _ => (None, None),
    };
    if !matches!(plan, CliPlan::Server(ServerPlan::Run(_))) {
        init_tracing(
            error_presentation
                .as_ref()
                .is_some_and(|output| output.debug),
        );
    }

    #[cfg(unix)]
    match &plan {
        CliPlan::Index { mode, .. }
        | CliPlan::Query { mode, .. }
        | CliPlan::Relationships { mode, .. }
        | CliPlan::Status { mode, .. }
            if *mode != ClientMode::Server =>
        {
            raise_open_file_limit();
        }
        CliPlan::Server(ServerPlan::Run(_)) => raise_open_file_limit(),
        _ => {}
    }

    let result = execute_plan_with_runtime(plan);
    if let Err(error) = &result
        && let Some(output) = error_presentation
        && let Some(report) = engine_error_report(error.as_ref())
        && report.code == EngineError::INDEX_INCOMPATIBLE
    {
        zg_cli::write_index_incompatible_error(
            io::stderr().lock(),
            &report,
            explicit_index_dir.as_deref(),
            output,
            zg_cli::stderr_supports_ansi(),
        )?;
        return Ok(ExitCode::FAILURE);
    }
    result
}

#[cfg(unix)]
fn raise_open_file_limit() {
    use rustix::process::{Resource, getrlimit, setrlimit};

    // RocksDB can hold more than 256 descriptors while optimizing even a small image index.
    let mut limit = getrlimit(Resource::Nofile);
    if let Some(target) = higher_file_limit(limit.current, limit.maximum) {
        limit.current = Some(target);
        if let Err(error) = setrlimit(Resource::Nofile, limit) {
            tracing::debug!(%error, target, "could not raise the open file limit");
        }
    }
}

#[cfg(unix)]
fn higher_file_limit(soft: Option<u64>, hard: Option<u64>) -> Option<u64> {
    const TARGET: u64 = 4096;
    let target = hard.unwrap_or(TARGET).min(TARGET);
    (soft? < target).then_some(target)
}

fn execute_plan_with_runtime(plan: CliPlan) -> Result<ExitCode, Box<dyn Error>> {
    let runtime = Builder::new_multi_thread().enable_all().build()?;
    let stdio_bridge = matches!(&plan, CliPlan::Server(ServerPlan::Stdio(_)));
    let result = runtime.block_on(Box::pin(execute_plan(plan)));
    if stdio_bridge {
        // Tokio's blocking stdin read cannot be cancelled. Once the relay ends,
        // exit without waiting for a client that is itself waiting for our EOF.
        runtime.shutdown_background();
    }
    result
}

#[cfg(target_os = "macos")]
fn may_initialize_metal(plan: &CliPlan) -> bool {
    match plan {
        CliPlan::Query {
            mode,
            request,
            path_lookup,
            ..
        } => {
            if *mode == ClientMode::Server || *path_lookup {
                return false;
            }
            // Pure FTS queries run strictly offline: never build indexes or load local models (S01 / T25).
            if request.is_pure_fts() {
                return false;
            }
            // Positional and hybrid queries both include a vector route.
            true
        }
        CliPlan::Index {
            mode, operation, ..
        } => *mode != ClientMode::Server && matches!(operation, IndexOperation::Build(_)),
        // A launcher or stdio bridge starts a separate server-run process.
        CliPlan::Server(ServerPlan::Run(_)) => true,
        CliPlan::Server(
            ServerPlan::Stdio(_) | ServerPlan::On(_) | ServerPlan::Off(_) | ServerPlan::Status(_),
        )
        | CliPlan::Rg(_)
        | CliPlan::FindDefinition { .. }
        | CliPlan::Relationships { .. }
        | CliPlan::ReadMedia { .. }
        | CliPlan::Status { .. }
        | CliPlan::Auth(_)
        | CliPlan::Config(_)
        | CliPlan::Install(_)
        | CliPlan::Standalone(_)
        | CliPlan::Uninstall(_)
        | CliPlan::Help(_)
        | CliPlan::Version => false,
    }
}

#[cfg(target_os = "macos")]
fn install_darwin_metal_residency_mitigation() -> io::Result<()> {
    if std::env::var_os("GGML_METAL_NO_RESIDENCY").is_some()
        || std::env::var_os("ZVEC_GREP_METAL_KEEP_RESIDENCY").as_deref()
            == Some(std::ffi::OsStr::new("1"))
    {
        return Ok(());
    }

    // Native libraries may already have started work. Supply the default to
    // the new process image without modifying the current process environment.
    let executable = std::env::current_exe()?;
    let error = Command::new(executable)
        .args(std::env::args_os().skip(1))
        .env("GGML_METAL_NO_RESIDENCY", "1")
        .exec();
    Err(error)
}

async fn execute_plan(plan: CliPlan) -> Result<ExitCode, Box<dyn Error>> {
    match plan {
        CliPlan::FindDefinition {
            color,
            mode,
            home,
            request,
        } => execute_find_definition(mode, home.as_deref(), request, color).await,
        CliPlan::Relationships {
            direction,
            color,
            mode,
            home,
            request,
        } => execute_relationships(direction, mode, home.as_deref(), request, color).await,
        CliPlan::ReadMedia {
            mode,
            home,
            request,
            output,
        } => execute_read_media(mode, home.as_deref(), request, output.as_deref()).await,
        CliPlan::Query {
            mode,
            home,
            request,
            path_lookup,
            prompt_for_missing_index,
            export_media,
            output,
        } => {
            Box::pin(execute_request(
                mode,
                home.as_deref(),
                *request,
                path_lookup,
                prompt_for_missing_index,
                export_media.as_deref(),
                output,
            ))
            .await
        }
        CliPlan::Index {
            mode,
            home,
            operation,
            output,
        } => return execute_index(mode, home.as_deref(), operation, output).await,
        CliPlan::Status {
            mode,
            home,
            request,
            check_ready,
            output,
        } => execute_status(mode, home.as_deref(), request, check_ready, output).await,
        CliPlan::Config(args) => execute_config(args),
        CliPlan::Auth(args) => execute_auth(&args),
        CliPlan::Server(plan) => execute_server_plan(plan).await,
        CliPlan::Install(args) => execute_install_plan(&args).await,
        CliPlan::Uninstall(args) => zg_cli::execute_uninstall(&args).map_err(Into::into),
        CliPlan::Rg(_) | CliPlan::Standalone(_) | CliPlan::Help(_) | CliPlan::Version => Ok(()),
    }?;
    Ok(ExitCode::SUCCESS)
}

fn execute_auth(args: &zg_cli::AuthArgs) -> Result<(), Box<dyn Error>> {
    let root = args
        .root
        .as_deref()
        .ok_or_else(|| io::Error::other("auth root is required"))?;
    if matches!(args.action, zg_cli::AuthAction::Revoke) {
        let count = zg_engine::authorization::revoke_all(root)?;
        zg_cli::write_authorization_revoke_with_options(
            zg_cli::stdout(),
            count,
            output_options().color,
            zg_cli::stdout_supports_ansi(),
        )?;
        return Ok(());
    }
    if let zg_cli::AuthAction::Grant { allow_media, .. } = args.action {
        if !allow_media && args.embedding.is_some() != args.endpoint.is_some() {
            return Err(io::Error::other(
                "Specify both --embedding and --endpoint for a destination-specific grant",
            )
            .into());
        }
        if !allow_media && args.embedding.is_none() && args.endpoint.is_none() {
            zg_engine::authorization::grant(root)?;
        } else {
            let scopes = if allow_media {
                vec![
                    zg_engine::authorization::AuthorizationDataScope::TextCode,
                    zg_engine::authorization::AuthorizationDataScope::DocumentMedia,
                ]
            } else {
                vec![zg_engine::authorization::AuthorizationDataScope::TextCode]
            };
            zg_engine::authorization::grant_with_scopes(
                root,
                args.embedding.as_deref(),
                args.endpoint.as_deref(),
                &scopes,
            )?;
        }
    }
    let status = zg_engine::authorization::status_snapshot(root)?;
    zg_cli::write_authorization_status(
        zg_cli::stdout(),
        &status,
        args.color.unwrap_or_default(),
        zg_cli::stdout_supports_ansi(),
    )?;
    Ok(())
}

fn execute_config(args: zg_cli::ConfigArgs) -> Result<(), Box<dyn Error>> {
    use zg_cli::{ConfigAction, FtsAction, ModelAction, ProviderAction};
    let (label, reference, path) = match args.action {
        ConfigAction::Fts {
            action: FtsAction::Set(args),
        } => {
            let update = args.into_update()?.ok_or_else(|| {
                zg_engine::EngineError::invalid_argument("at least one FTS option is required")
            })?;
            let path = zg_engine::config::set_fts(&update)?;
            ("FTS", "defaults for new indexes".to_owned(), path)
        }
        ConfigAction::Fts {
            action: FtsAction::Langs,
        } => {
            for preset in zg_engine::config::fts_languages::list()? {
                let source = preset.source.as_deref().map_or_else(
                    || "built-in".to_owned(),
                    |path| path.to_string_lossy().into_owned(),
                );
                writeln!(
                    zg_cli::stdout(),
                    "{}  {}  source={}",
                    preset.name,
                    serde_json::to_string(&preset.config)?,
                    serde_json::to_string(&source)?
                )?;
            }
            return Ok(());
        }
        ConfigAction::Provider {
            action: ProviderAction::Set { reference, api_key },
        } => {
            let path = zg_engine::config::set_provider(&reference, &api_key)?;
            ("Provider", reference, path)
        }
        ConfigAction::Model {
            action:
                ModelAction::Set {
                    reference,
                    endpoint,
                    device,
                    default_model,
                },
        } => {
            let path = zg_engine::config::set_model(
                &reference,
                endpoint.as_deref(),
                device.map(Into::into),
                default_model,
            )?;
            ("Model", reference, path)
        }
    };
    zg_cli::write_config_result(
        zg_cli::stdout(),
        label,
        &reference,
        &path,
        output_options().color,
        zg_cli::stdout_supports_ansi(),
    )?;
    Ok(())
}

async fn execute_install_plan(args: &zg_cli::InstallArgs) -> Result<(), Box<dyn Error>> {
    let outcome = zg_cli::execute_install(args)?;
    if outcome.agent_labels.is_empty() {
        return Ok(());
    }

    let status = if std::env::var("ZVEC_GREP_INSTALL_SKIP_SERVER").as_deref() == Ok("1") {
        None
    } else {
        Some(start_installed_server(&outcome).await?)
    };
    if let Some(status) = &status
        && status.ready
        && outcome.installed_claude()
        && (outcome.transport == McpInstallTransport::Stdio
            || status.server_url.as_deref() == Some(zg_cli::resolve_server_url()?.as_str()))
    {
        if status.compact_claude_instructions {
            outcome.compact_claude_guidance()?;
        } else {
            report_warning(
                "Kept the full Claude guidance. Restart the daemon with the updated zg, then rerun this install command to enable compact guidance.",
            );
        }
    }
    if zg_cli::stdout_supports_ansi() {
        if let Some(status) = &status {
            write_server_status(status)?;
        } else {
            zg_cli::write_message(
                zg_cli::stdout(),
                zg_cli::MessageKind::Info,
                "Server stopped",
                &["Run: zg --server on"],
                zg_app::ColorMode::Auto,
                true,
            )?;
        }
        let agents = format!("Agents: {}", outcome.agent_labels.join(", "));
        let mut details = vec![agents.as_str()];
        if outcome.transport == McpInstallTransport::Stdio {
            details.push("stdio · reconnecting starts the server automatically");
        }
        details.push("Remote data access requires authorization on first use");
        details.push("Restart the selected agents or start a new session to load the integration");
        zg_cli::write_message(
            zg_cli::stdout(),
            zg_cli::MessageKind::Success,
            "Integration installed",
            &details,
            zg_app::ColorMode::Auto,
            true,
        )?;
        return Ok(());
    }
    if let Some(status) = &status {
        if status.ready {
            writeln!(zg_cli::stdout(), "  ✓ Server")?;
            writeln!(
                zg_cli::stdout(),
                "    ready at {}",
                status
                    .server_url
                    .as_deref()
                    .unwrap_or("http://127.0.0.1:7999/mcp")
            )?;
        } else {
            writeln!(zg_cli::stdout(), "  ○ Server")?;
            writeln!(zg_cli::stdout(), "    not started; run `zg --server on`")?;
        }
    } else {
        writeln!(zg_cli::stdout(), "  ○ Server")?;
        writeln!(zg_cli::stdout(), "    not started; run `zg --server on`")?;
    }
    if outcome.transport == McpInstallTransport::Stdio {
        writeln!(zg_cli::stdout(), "  ✓ Connection")?;
        writeln!(
            zg_cli::stdout(),
            "    stdio; reconnects start the server automatically"
        )?;
    }
    writeln!(zg_cli::stdout(), "\nzvec-grep is ready\n")?;
    writeln!(
        zg_cli::stdout(),
        "  Agents       {}",
        outcome.agent_labels.join(", ")
    )?;
    writeln!(
        zg_cli::stdout(),
        "  Remote data  Authorization requested on first remote use"
    )?;
    writeln!(
        zg_cli::stdout(),
        "\nRestart the selected agents or start a new session to load the integration."
    )?;
    Ok(())
}

async fn start_installed_server(outcome: &InstallOutcome) -> Result<DaemonStatus, Box<dyn Error>> {
    let listen = zg_cli::resolve_server_listen()?.parse::<ListenAddress>()?;
    let home = zg_daemon::resolve_home(None)?;
    let mut config = ServerConfig::new(listen, home);
    config.mcp_toolset = match outcome.mcp_toolset {
        Some(McpToolset::Agent) => Some(DaemonMcpToolset::Agent),
        Some(McpToolset::Full) => Some(DaemonMcpToolset::Full),
        None => std::env::var_os("ZVEC_GREP_MCP_TOOLSET")
            .map(|environment| match environment.to_string_lossy().as_ref() {
                "agent" => Ok(DaemonMcpToolset::Agent),
                "full" => Ok(DaemonMcpToolset::Full),
                _ => Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "ZVEC_GREP_MCP_TOOLSET must be agent or full",
                )),
            })
            .transpose()?,
    };
    let executable = std::env::current_exe()?;
    Ok(zg_daemon::start_server(&executable, &config).await?)
}

async fn execute_find_definition(
    mode: ClientMode,
    home: Option<&Path>,
    request: DefinitionOptions,
    color: zg_app::ColorMode,
) -> Result<(), Box<dyn Error>> {
    let result = if use_server(mode, home).await? {
        let home = zg_daemon::resolve_home(home.map(Path::to_owned))?;
        match zg_daemon::execute_command(&home, DaemonCommand::FindDefinition(request)).await? {
            DaemonReply::FindDefinition(result) => result,
            _ => return Err(protocol_mismatch("find_definition")),
        }
    } else {
        let engine = ZvecGrep::new();
        let result = engine.find_definition(request).await;
        engine.close();
        result?
    };
    zg_app::write_definitions(
        zg_cli::stdout(),
        &result,
        color,
        zg_cli::stdout_supports_ansi(),
    )?;
    Ok(())
}

async fn execute_relationships(
    direction: Direction,
    mode: ClientMode,
    home: Option<&Path>,
    request: RelationshipOptions,
    color: zg_app::ColorMode,
) -> Result<(), Box<dyn Error>> {
    let result = if use_server(mode, home).await? {
        let home = zg_daemon::resolve_home(home.map(Path::to_owned))?;
        let command = match direction {
            Direction::In => DaemonCommand::Callers(request),
            Direction::Out => DaemonCommand::Callees(request),
            Direction::Both => {
                return Err(EngineError::unsupported(
                    "daemon relationship commands require a single direction",
                )
                .into());
            }
        };
        match (direction, zg_daemon::execute_command(&home, command).await?) {
            (Direction::In, DaemonReply::Callers(result))
            | (Direction::Out, DaemonReply::Callees(result)) => result,
            _ => return Err(protocol_mismatch("relationships")),
        }
    } else {
        let engine = ZvecGrep::new();
        let result = engine.relationships(direction, request).await;
        engine.close();
        result?
    };
    zg_app::write_relationships(
        zg_cli::stdout(),
        &result,
        direction,
        color,
        zg_cli::stdout_supports_ansi(),
    )?;
    Ok(())
}

/// Publish a complete image without overwriting an existing file or following a destination symlink.
fn save_media(dest: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(bytes)?;
    file.persist_noclobber(dest).map_err(|err| err.error)?;
    Ok(())
}

async fn execute_read_media(
    mode: ClientMode,
    home: Option<&Path>,
    request: zg_engine::api::media::ReadMediaOptions,
    output: Option<&Path>,
) -> Result<(), Box<dyn Error>> {
    let media = fetch_media(mode, home, request).await?;
    let mut stdout = zg_cli::stdout();
    if let Some(dest) = output {
        if let Some(parent) = dest.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        save_media(dest, &media.bytes)?;
        writeln!(
            stdout,
            "Saved {} ({}, {}x{}, {} bytes, resized={}) -> {}",
            media.occurrence_id,
            media.mime,
            media.width,
            media.height,
            media.byte_size,
            media.resized,
            dest.display()
        )?;
    } else {
        writeln!(
            stdout,
            "file: {}\noccurrence: {}\nmime: {}\ndimensions: {}x{}\nbytes: {}\nresized: {}",
            media.relative_path.display(),
            media.occurrence_id,
            media.mime,
            media.width,
            media.height,
            media.byte_size,
            media.resized
        )?;
    }
    Ok(())
}

async fn fetch_media(
    mode: ClientMode,
    home: Option<&Path>,
    request: zg_engine::api::media::ReadMediaOptions,
) -> Result<zg_engine::api::media::ReadMediaResult, Box<dyn Error>> {
    if use_server(mode, home).await? {
        let home = zg_daemon::resolve_home(home.map(Path::to_owned))?;
        let reply = zg_daemon::execute_command(&home, DaemonCommand::ReadMedia(request)).await?;
        let DaemonReply::ReadMedia(result) = reply else {
            return Err(protocol_mismatch("read_media"));
        };
        Ok(*result)
    } else {
        let engine = ZvecGrep::new();
        let result = engine.read_media(request).await;
        engine.close();
        Ok(result?)
    }
}

async fn export_result_media(
    result: &zg_engine::api::context::ContextResult,
    export_dir: &Path,
    server: bool,
    home: Option<&Path>,
) -> Result<(), Box<dyn Error>> {
    let mode = if server {
        ClientMode::Server
    } else {
        ClientMode::Direct
    };
    let mut stderr = io::stderr().lock();
    export_result_media_with_fetcher(result, export_dir, &mut stderr, |opts| async move {
        fetch_media(mode, home, opts)
            .await
            .map_err(|err| err.to_string())
    })
    .await
}

/// Export all unique readable media referenced by `result` into `export_dir` using the unified
/// response-level [`zg_app::MediaDeliveryPlan`] ordering and `M1..MN` references (S08 / T17).
///
/// Single-blob fetch or write failures are reported locally to `stderr` without aborting export
/// of remaining healthy media.
async fn export_result_media_with_fetcher<F, Fut>(
    result: &zg_engine::api::context::ContextResult,
    export_dir: &Path,
    stderr: &mut impl io::Write,
    mut fetcher: F,
) -> Result<(), Box<dyn Error>>
where
    F: FnMut(zg_engine::api::media::ReadMediaOptions) -> Fut,
    Fut: std::future::Future<Output = Result<zg_engine::api::media::ReadMediaResult, String>>,
{
    std::fs::create_dir_all(export_dir)?;
    let plan = zg_app::MediaDeliveryPlan::for_text_output(result);
    for (group_idx, item_idx, media_idx, item, media) in
        zg_app::MediaDeliveryPlan::iter_result_media(result)
    {
        let Some(planned) = plan.get(group_idx, item_idx, media_idx) else {
            continue;
        };
        let zg_app::MediaDeliveryStatus::AvailableByHandle { index } = planned.status else {
            continue;
        };
        let Some(handle) = media.handle.as_deref() else {
            continue;
        };
        let owner_root = media
            .workspace_root
            .clone()
            .unwrap_or_else(|| result.root.clone());
        let payload = match fetcher(zg_engine::api::media::ReadMediaOptions {
            root: Some(owner_root),
            handle: handle.to_owned(),
            rendition: zg_engine::api::media::MediaRendition::Persisted,
            max_bytes: None,
            max_dimension: None,
        })
        .await
        {
            Ok(payload) => payload,
            Err(error) => {
                writeln!(
                    stderr,
                    "warning: failed to export media M{index} ({} in {}): {error}",
                    media.occurrence_id,
                    item.relative_path.display(),
                )?;
                continue;
            }
        };
        let ext = match payload.mime.as_str() {
            "image/jpeg" => "jpg",
            "image/webp" => "webp",
            _ => "png",
        };
        let safe_occ = payload.occurrence_id.replace(
            |c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_',
            "_",
        );
        let base = format!("{index:02}_{safe_occ}");
        let mut dest = export_dir.join(format!("{base}.{ext}"));
        let mut suffix = 1;
        let saved = loop {
            match save_media(&dest, &payload.bytes) {
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    suffix += 1;
                    dest = export_dir.join(format!("{base}-{suffix}.{ext}"));
                }
                result => break result,
            }
        };
        if let Err(error) = saved {
            writeln!(
                stderr,
                "warning: failed to write exported media M{index} ({}) to {}: {error}",
                payload.occurrence_id,
                dest.display(),
            )?;
            continue;
        }
        writeln!(
            stderr,
            "exported media M{index}: {} ({}) -> {}",
            payload.occurrence_id,
            payload.relative_path.display(),
            dest.display()
        )?;
    }
    Ok(())
}

async fn execute_request(
    mode: ClientMode,
    home: Option<&Path>,
    mut request: ContextOptions,
    path_lookup: bool,
    prompt_for_missing_index: bool,
    export_media: Option<&Path>,
    output: zg_app::OutputOptions,
) -> Result<(), Box<dyn Error>> {
    if path_lookup {
        // Current-file lookup is local in every client mode, before index or model admission.
        report_warning(
            "Warning: automatically performing path lookup; use --hybrid to force hybrid search.",
        );
        let engine = ZvecGrep::new();
        let result = engine
            .lookup_path(zg_engine::api::paths::PathsOptions {
                query: request.queries[0].clone(),
                root: request.root.clone(),
                limit: request.limit,
                filter: request.filter.clone(),
                signal: request.signal.clone(),
            })
            .await;
        engine.close();
        zg_app::write_path_lookup(
            zg_cli::stdout(),
            io::stderr().lock(),
            &result?,
            output,
            zg_cli::stdout_supports_ansi(),
            zg_cli::stderr_supports_ansi(),
        )?;
        return Ok(());
    }
    let server = use_server(mode, home).await?;
    zg_cli::finalize_refresh(&mut request, server);
    // Validate pure-FTS offline constraints uniformly BEFORE authorization or execution (S01 / T25).
    zg_engine::authorization::resolve_search_refresh_policy(
        &request,
        if server {
            zg_engine::api::context::options::RefreshPolicy::Background
        } else {
            zg_engine::api::context::options::RefreshPolicy::Wait
        },
    )?;
    authorize_query(&mut request, server, home).await?;
    match execute_context(request.clone(), server, home, export_media, output).await {
        Err(error) if is_engine_error(error.as_ref(), EngineError::NOT_FOUND) => {
            // Pure FTS queries run strictly offline and must never enter implicit index setup (S01 / T25).
            if request.is_pure_fts() {
                let root = request
                    .root
                    .as_deref()
                    .map(zg_app::output_path)
                    .map_or_else(|| ".".to_owned(), |p| p.display().to_string());
                return Err(EngineError::not_found(format!(
                    "No index found in {root}. Pure FTS queries run offline and do not build indexes automatically. Run `zg --index --embedding <model>` to build an index first, then retry."
                ))
                .into());
            }
            // Probing first would block searches that can borrow an active writer.
            if !ensure_query_index(&mut request, server, home, prompt_for_missing_index, output)
                .await?
            {
                return Err(error);
            }
            authorize_query(&mut request, server, home).await?;
            execute_context(request, server, home, export_media, output).await
        }
        result => result,
    }
}

fn is_engine_error(error: &(dyn Error + 'static), code: &str) -> bool {
    if let Some(error) = error.downcast_ref::<EngineError>() {
        return error.code() == code;
    }
    match error.downcast_ref::<zg_daemon::DaemonError>() {
        Some(zg_daemon::DaemonError::Remote { report, .. }) => report.code == code,
        Some(zg_daemon::DaemonError::Engine(error)) => error.code() == code,
        _ => false,
    }
}

fn engine_error_report(error: &(dyn Error + 'static)) -> Option<zg_engine::ErrorReport> {
    if let Some(error) = error.downcast_ref::<EngineError>() {
        return Some(error.report());
    }
    match error.downcast_ref::<zg_daemon::DaemonError>() {
        Some(zg_daemon::DaemonError::Remote { report, .. }) => Some((**report).clone()),
        Some(zg_daemon::DaemonError::Engine(error)) => Some(error.report()),
        _ => None,
    }
}

async fn execute_context(
    request: ContextOptions,
    server: bool,
    home: Option<&Path>,
    export_media: Option<&Path>,
    output: zg_app::OutputOptions,
) -> Result<(), Box<dyn Error>> {
    if server {
        let home_dir = zg_daemon::resolve_home(home.map(Path::to_owned))?;
        let reply = zg_daemon::execute_command(&home_dir, DaemonCommand::Context(request)).await?;
        let DaemonReply::Context(reply) = reply else {
            return Err(protocol_mismatch("context"));
        };
        let result = &reply.result;
        zg_app::write_context_with_options(
            zg_cli::stdout(),
            result,
            output,
            zg_cli::stdout_supports_ansi(),
        )?;
        if let Some(dir) = export_media {
            export_result_media(result, dir, true, home).await?;
        }
        if output.workspace_status == zg_app::WorkspaceStatus::Check {
            // The daemon reports watcher and hit evidence. Cached scan counts may predate this read.
            writeln!(
                io::stderr().lock(),
                "status: {}",
                reply.checked_workspace_status()
            )?;
        }
        if output.debug {
            eprintln!(
                "Diagnostics: {}",
                serde_json::to_string(&result.diagnostics)?
            );
        }
        let _ = write_stage_traces(result);
        return Ok(());
    }
    execute_direct_context(request, export_media, output).await
}

async fn ensure_query_index(
    request: &mut ContextOptions,
    server: bool,
    home: Option<&Path>,
    prompt_for_missing_index: bool,
    output: zg_app::OutputOptions,
) -> Result<bool, Box<dyn Error>> {
    use zg_engine::api::info::{InfoOptions, result::WorkspaceIndexPolicy};

    let server_home = if server {
        Some(zg_daemon::resolve_home(home.map(Path::to_owned))?)
    } else {
        None
    };
    let info_request = InfoOptions {
        root: request.root.clone(),
        ..InfoOptions::default()
    };
    let info = read_workspace_info(server, home, info_request).await?;
    if info.indexed || info.index_policy == WorkspaceIndexPolicy::Disabled {
        return Ok(false);
    }
    info.compatibility
        .ensure_compatible()
        .map_err(|error| error.with_workspace_root(&info.root))?;
    if matches!(
        info.compatibility,
        zg_engine::api::info::result::IndexCompatibility::Compatible { .. }
    ) {
        return Err(EngineError::storage_failure(
            "Index storage is missing; rebuild it with `zg --index --rebuild`",
        )
        .into());
    }
    if let Some(error) = zg_app::missing_image_index_error(request, &info.root) {
        return Err(error.into());
    }
    if !prompt_for_missing_index {
        return Err(EngineError::not_found(format!(
            "No index found in {}. Run `zg --index --embedding <model>` to build it, then retry the query. Run `zg --help models` to list supported models.",
            zg_app::output_path(&info.root).display()
        )).into());
    }
    let engine = ZvecGrep::new();
    let setup = query_index_setup(&engine, request, &info.root, server_home.as_deref()).await?;
    let mut index_request = select_query_index(
        request,
        &info.root,
        &setup,
        server_home.as_deref(),
        output.color,
    )
    .await?;
    zg_cli::write_message(
        io::stderr().lock(),
        zg_cli::MessageKind::Info,
        "Building index",
        &[
            &zg_app::output_path(&info.root).display().to_string(),
            index_request
                .embedding
                .as_ref()
                .map_or("", |model| model.reference.as_str()),
            "Esc Cancel · Ctrl+C Cancel",
        ],
        output.color,
        zg_cli::stderr_supports_ansi(),
    )?;
    let cancellation = zg_cli::IndexCancellation::new()?;
    index_request.signal = Some(cancellation.signal());
    let ansi = zg_cli::stderr_supports_ansi();
    let progress =
        zg_cli::IndexProgressDisplay::new(io::stderr(), animated_progress(output), output.color);
    let reporter = progress.reporter();
    let result: Result<_, Box<dyn Error>> = if let Some(home) = &server_home {
        zg_daemon::index_with_progress(home, index_request, &reporter)
            .await
            .map_err(Into::into)
    } else {
        index_request.on_progress = Some(reporter.prioritize_model_progress());
        engine.index(index_request).await.map_err(Into::into)
    };
    engine.close();
    progress.finish();
    drop(cancellation);
    let mut result = result?;
    progress.remove_reported_warnings(&mut result.warnings);
    zg_cli::write_index_with_options(io::stderr().lock(), &info.root, &result, None, output, ansi)?;
    Ok(true)
}

async fn query_index_setup(
    engine: &ZvecGrep,
    request: &ContextOptions,
    root: &Path,
    server_home: Option<&Path>,
) -> Result<zg_engine::api::index::setup::IndexSetup, Box<dyn Error>> {
    let options = zg_engine::api::index::setup::IndexSetupOptions {
        root: Some(root.to_owned()),
        model_cache: request.model_cache.clone(),
        credential_available: request
            .api_key
            .as_ref()
            .is_some_and(|key| !key.trim().is_empty()),
        signal: request.signal.clone(),
        ..Default::default()
    };
    // Analyze in the calling process; the daemon request stays catalog-only.
    let local_setup = engine.index_setup(options.clone()).await?;
    let Some(home) = server_home else {
        return Ok(local_setup);
    };
    let DaemonReply::IndexSetup(mut setup) = zg_daemon::execute_command(
        home,
        DaemonCommand::IndexSetup(zg_engine::api::index::setup::IndexSetupOptions {
            preferred_model: local_setup.default_model.clone(),
            ..options
        }),
    )
    .await?
    else {
        return Err(protocol_mismatch("index_setup"));
    };
    setup.selection = local_setup.selection;
    Ok(setup)
}

async fn select_query_index(
    request: &mut ContextOptions,
    root: &Path,
    setup: &zg_engine::api::index::setup::IndexSetup,
    server_home: Option<&Path>,
    color: zg_app::ColorMode,
) -> Result<zg_engine::api::index::IndexOptions, Box<dyn Error>> {
    use zg_engine::api::index::{IndexOptions, options::EmbeddingModelSpec};
    let mut selection = zg_cli::ModelSelection::new(setup);
    loop {
        let Some(model) = selection.select(root, color)? else {
            return Err(EngineError::cancelled("Index creation cancelled").into());
        };
        if !model.available() && model.reference.starts_with("http/") {
            return Err(EngineError::invalid_argument(
                "Pass --api-key or set the environment variable named by this HTTP model's apiKeyEnv before selecting it",
            ).into());
        }
        if !model.available()
            && request
                .api_key
                .as_ref()
                .is_none_or(|key| key.trim().is_empty())
        {
            let Some(api_key) = zg_cli::prompt_setup_credential(&model.reference, color)? else {
                return Err(EngineError::cancelled(
                    "Index creation cancelled; no API Key was saved",
                )
                .into());
            };
            let provider = model.reference.split('/').next().unwrap_or_default();
            zg_engine::config::set_provider(provider, &api_key)?;
            // Re-selection can switch providers. Resolve the saved credential for
            // the chosen destination just like any other provider key.
            selection.set_provider_credential_available(provider);
        }
        let mut index_request = IndexOptions {
            root: Some(root.to_path_buf()),
            embedding: Some(EmbeddingModelSpec {
                reference: model.reference,
                revision: None,
                cache_dir: None,
                endpoint: None,
                device: zg_engine::api::index::options::Device::Auto,
            }),
            // Query credentials remain temporary during the implicit build.
            runtime_api_key: if model.local {
                None
            } else {
                request.api_key.clone()
            },
            allow_remote: request.allow_remote,
            allow_remote_media: request.allow_remote_media,
            runtime_device: if model.local { request.device } else { None },
            runtime_model_cache: request.model_cache.clone(),
            embedding_concurrency: request.embedding_concurrency,
            lock_timeout_ms: request.lock_timeout_ms,
            ..IndexOptions::default()
        };
        let targets = index_authorization_targets(&index_request, server_home).await?;
        let mut back = false;
        for target in &targets {
            match zg_cli::prompt_setup_authorization(target, true, color)? {
                zg_cli::SetupAuthorizationDecision::Back => {
                    back = true;
                    break;
                }
                zg_cli::SetupAuthorizationDecision::Cancel => {
                    return Err(EngineError::cancelled(
                        "Index creation cancelled; no remote data was sent",
                    )
                    .into());
                }
                zg_cli::SetupAuthorizationDecision::Once => {
                    index_request.authorized_remote.push(target.clone());
                }
                zg_cli::SetupAuthorizationDecision::Workspace => {
                    grant_authorization(target, server_home).await?;
                }
            }
        }
        if back {
            continue;
        }
        // Revalidate the disclosed destination before any remote operation.
        if !index_authorization_targets(&index_request, server_home)
            .await?
            .is_empty()
        {
            return Err(EngineError::permission_denied(
                "Remote destination changed while awaiting consent; retry index setup",
            )
            .into());
        }
        request.device = index_request.runtime_device;
        request
            .authorized_remote
            .extend(index_request.authorized_remote.clone());
        return Ok(index_request);
    }
}

async fn authorize_query(
    request: &mut ContextOptions,
    server: bool,
    home: Option<&Path>,
) -> Result<(), Box<dyn Error>> {
    // Redirected input must never block waiting for interactive consent.
    // Note: Do NOT bypass on `request.allow_remote` alone — legacy `--allow-remote` only covers
    // `TextCode` and `query_authorization_targets` still checks `DocumentMedia` when needed (S02).
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Ok(());
    }
    authorize_query_with_io(
        request,
        server,
        home,
        io::stdin().lock(),
        io::stderr().lock(),
    )
    .await
}

async fn authorize_query_with_io(
    request: &mut ContextOptions,
    server: bool,
    home: Option<&Path>,
    mut input: impl io::BufRead,
    mut output: impl io::Write,
) -> Result<(), Box<dyn Error>> {
    use zg_cli::QueryAuthorizationDecision;
    request.snapshot_query_image().await?;
    let server_home = if server {
        Some(zg_daemon::resolve_home(home.map(Path::to_owned))?)
    } else {
        None
    };
    let targets = query_authorization_targets(request, server_home.as_deref()).await?;
    if targets.is_empty() {
        return Ok(());
    }
    let decision = zg_cli::prompt_query_authorization(
        &targets,
        request.can_use_fts_only(),
        &mut input,
        &mut output,
    )?;
    match decision {
        QueryAuthorizationDecision::Cancel => {
            return Err(io::Error::other(
                "Remote Embedding authorization was declined. No remote data was sent.",
            )
            .into());
        }
        QueryAuthorizationDecision::FtsOnly => {
            zg_app::use_fts_only(request);
            return Ok(());
        }
        QueryAuthorizationDecision::Once | QueryAuthorizationDecision::Workspace => {}
    }
    if query_authorization_targets(request, server_home.as_deref()).await? != targets {
        return Err(io::Error::other("Workspace authorization scope changed while awaiting consent; retry to review all destinations").into());
    }
    if decision == QueryAuthorizationDecision::Workspace {
        grant_authorization(&targets[0].target, server_home.as_deref()).await?;
    } else {
        for target in &targets {
            request.authorize_once(target);
        }
    }
    Ok(())
}

async fn query_authorization_targets(
    request: &ContextOptions,
    server_home: Option<&Path>,
) -> Result<Vec<zg_engine::authorization::QueryAuthorization>, Box<dyn Error>> {
    if let Some(home) = server_home {
        let reply =
            zg_daemon::execute_command(home, DaemonCommand::QueryAuthorization(request.clone()))
                .await?;
        let DaemonReply::QueryAuthorization(targets) = reply else {
            return Err(protocol_mismatch("query_authorization"));
        };
        Ok(targets)
    } else {
        Ok(zg_engine::authorization::preflight_query(request.clone()).await?)
    }
}

async fn grant_authorization(
    target: &zg_engine::authorization::IndexAuthorization,
    server_home: Option<&Path>,
) -> Result<(), Box<dyn Error>> {
    if let Some(home) = server_home {
        let reply = zg_daemon::execute_command(
            home,
            DaemonCommand::GrantIndexAuthorization(target.clone()),
        )
        .await?;
        if !matches!(reply, DaemonReply::GrantIndexAuthorization) {
            return Err(protocol_mismatch("grant_index_authorization"));
        }
    } else {
        zg_engine::authorization::grant_index(target)?;
    }
    Ok(())
}

async fn execute_direct_context(
    mut request: ContextOptions,
    export_media: Option<&Path>,
    output: zg_app::OutputOptions,
) -> Result<(), Box<dyn Error>> {
    let engine = ZvecGrep::new();
    // A short-lived direct process cannot retain a background refresh job.
    zg_cli::finalize_refresh(&mut request, false);
    request.inspect_index_status = output.workspace_status == zg_app::WorkspaceStatus::Check;
    let result = engine.context(request).await?;
    engine.close();
    let mut stdout = io::BufWriter::new(zg_cli::stdout());
    zg_app::write_context_with_options(
        &mut stdout,
        &result,
        output,
        zg_cli::stdout_supports_ansi(),
    )?;
    stdout.flush()?;
    if let Some(dir) = export_media {
        export_result_media(&result, dir, false, None).await?;
    }
    zg_app::write_context_status_with_options(
        io::stderr().lock(),
        &result,
        output,
        zg_cli::stderr_supports_ansi(),
    )?;
    if output.debug {
        eprintln!(
            "Diagnostics: {}",
            serde_json::to_string(&result.diagnostics)?
        );
    }
    let _ = write_stage_traces(&result);
    Ok(())
}

fn write_stage_traces(result: &zg_engine::api::context::ContextResult) -> io::Result<()> {
    if result.stage_traces.is_empty() {
        return Ok(());
    }
    let mut stderr = io::stderr().lock();
    for trace in &result.stage_traces {
        writeln!(stderr, "[ZG_STAGE] {}", serde_json::to_string(trace)?)?;
    }
    Ok(())
}

async fn execute_index(
    mode: ClientMode,
    home: Option<&Path>,
    operation: IndexOperation,
    output: zg_app::OutputOptions,
) -> Result<ExitCode, Box<dyn Error>> {
    let root = match &operation {
        IndexOperation::Build(request) => request.root.clone(),
        IndexOperation::Drop(request) => request.root.clone(),
    }
    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "index root is required"))?;
    let server = use_server(mode, home).await?;
    match operation {
        IndexOperation::Build(mut request) => {
            resolve_cli_index_embedding(&mut request).await?;
            authorize_index(&mut request, server, home).await?;
            let progress = zg_cli::IndexProgressDisplay::new(
                io::stderr(),
                animated_progress(output),
                output.color,
            );
            let reporter = progress.reporter();
            let mut result = if server {
                let home = zg_daemon::resolve_home(home.map(Path::to_owned))?;
                zg_daemon::index_with_progress(&home, *request, &reporter).await?
            } else {
                let engine = ZvecGrep::new();
                request.on_progress = Some(reporter.prioritize_model_progress());
                let result = engine.index(*request).await?;
                engine.close();
                result
            };
            // Inspect saved metadata so omitted flags and --reset-paths are
            // reflected in the summary without rescanning workspace files.
            let info = read_workspace_info(
                server,
                home,
                zg_engine::api::info::InfoOptions {
                    root: Some(root.clone()),
                    include_status: false,
                    include_counts: false,
                },
            )
            .await?;
            progress.finish();
            progress.remove_reported_warnings(&mut result.warnings);
            if output.debug {
                eprintln!("Index diagnostics: {}", serde_json::to_string(&result)?);
            }
            // Explicit indexing has a separate stderr channel. Do not repeat
            // notices in the summary written to stdout.
            for warning in result.warnings.drain(..) {
                report_warning(&warning);
            }
            zg_cli::write_index_with_options(
                zg_cli::stdout(),
                &info.root,
                &result,
                info.workspace_index.as_ref().map(|index| &index.scan),
                output,
                zg_cli::stdout_supports_ansi(),
            )?;
            if result.files_failed > 0 {
                if zg_cli::stdout_supports_ansi() && !output.debug {
                    return Ok(ExitCode::FAILURE);
                }
                return Err(io::Error::other(format!(
                    "indexing completed with {} failed {}; successful files remain searchable",
                    result.files_failed,
                    if result.files_failed == 1 {
                        "file"
                    } else {
                        "files"
                    }
                ))
                .into());
            }
        }
        IndexOperation::Drop(request) => {
            let removed = if server {
                let home = zg_daemon::resolve_home(home.map(Path::to_owned))?;
                let reply =
                    zg_daemon::execute_command(&home, DaemonCommand::DropIndex(request)).await?;
                let DaemonReply::DropIndex(removed) = reply else {
                    return Err(protocol_mismatch("drop_index"));
                };
                removed
            } else {
                let engine = ZvecGrep::new();
                let removed = engine.drop_index(request).await?;
                engine.close();
                removed
            };
            zg_cli::write_index_drop_with_options(
                zg_cli::stdout(),
                &root,
                &removed,
                output.color,
                zg_cli::stdout_supports_ansi(),
            )?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
#[path = "embedding_policy_tests.rs"]
mod embedding_policy_tests;

async fn resolve_cli_index_embedding(
    request: &mut zg_engine::api::index::IndexOptions,
) -> Result<(), Box<dyn Error>> {
    use zg_engine::api::index::embedding::EmbeddingSelectionSource;

    if request.embedding.is_some() {
        return Ok(());
    }
    let engine = ZvecGrep::new();
    let selection = engine.resolve_index_embedding(request.clone()).await;
    engine.close();
    let selection = selection?;
    if selection.source != EmbeddingSelectionSource::ExistingIndex {
        // Keep defaults distinct from explicit overrides. Another writer may
        // publish an index after preflight; its saved model must still win.
        request.embedding_default = Some(selection);
    }
    Ok(())
}

async fn authorize_index(
    request: &mut zg_engine::api::index::IndexOptions,
    server: bool,
    home: Option<&Path>,
) -> Result<(), Box<dyn Error>> {
    // Do NOT bypass on `request.allow_remote` alone: `index_authorization_targets` returns empty
    // when all required scopes are covered, and still prompts if `DocumentMedia` is uncovered (S02).
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Ok(());
    }
    let server_home = if server {
        Some(zg_daemon::resolve_home(home.map(Path::to_owned))?)
    } else {
        None
    };
    let targets = index_authorization_targets(request, server_home.as_deref()).await?;
    if targets.is_empty() {
        return Ok(());
    }
    let decision =
        zg_cli::prompt_index_authorization(&targets, io::stdin().lock(), io::stderr().lock())?;
    if decision == zg_cli::AuthorizationDecision::Cancel {
        return Err(io::Error::other(
            "Remote Embedding authorization was declined. No remote data was sent.",
        )
        .into());
    }
    if index_authorization_targets(request, server_home.as_deref()).await? != targets {
        return Err(io::Error::other("Workspace authorization scope changed while awaiting consent; retry to review all destinations").into());
    }
    request.root = Some(targets[0].root.clone());
    let workspace = decision == zg_cli::AuthorizationDecision::Workspace;
    if workspace && request.index_dir.is_none() {
        grant_authorization(&targets[0], server_home.as_deref()).await?;
    } else {
        request.save_workspace_grant = workspace;
        request.authorized_remote.extend(targets);
    }
    Ok(())
}

async fn index_authorization_targets(
    request: &zg_engine::api::index::IndexOptions,
    server_home: Option<&Path>,
) -> Result<Vec<zg_engine::authorization::IndexAuthorization>, Box<dyn Error>> {
    if let Some(home) = server_home {
        let reply =
            zg_daemon::execute_command(home, DaemonCommand::IndexAuthorization(request.clone()))
                .await?;
        let DaemonReply::IndexAuthorization(targets) = reply else {
            return Err(protocol_mismatch("index_authorization"));
        };
        Ok(targets)
    } else {
        Ok(zg_engine::authorization::index_authorizations(request)?)
    }
}

async fn execute_status(
    mode: ClientMode,
    home: Option<&Path>,
    request: zg_engine::api::info::InfoOptions,
    check_ready: bool,
    output: zg_app::OutputOptions,
) -> Result<(), Box<dyn Error>> {
    let result = read_workspace_info(use_server(mode, home).await?, home, request).await?;
    zg_cli::write_info_with_options(
        zg_cli::stdout(),
        &result,
        output,
        zg_cli::stdout_supports_ansi(),
    )?;
    if output.debug {
        match status_diagnostics(&result) {
            Ok(diagnostics) => {
                let _ = writeln!(io::stderr().lock(), "Status diagnostics: {diagnostics}");
            }
            Err(error) => {
                report_warning(&format!("Could not serialize status diagnostics: {error}"));
            }
        }
    }
    let ready = result.index_status() == zg_engine::api::info::result::IndexStatus::Ready;
    if check_ready && !ready {
        return Err(io::Error::other("workspace index is not ready").into());
    }
    Ok(())
}

fn status_diagnostics(result: &zg_engine::api::info::InfoResult) -> serde_json::Result<String> {
    // JSON requires Unicode paths. Use display text only in this diagnostic copy;
    // keep native paths intact in the engine result and transport protocol.
    let mut info = result.clone();
    for path in [&mut info.root, &mut info.home, &mut info.index_path] {
        *path = path.to_string_lossy().into_owned().into();
    }
    if let Some(workspace) = &mut info.workspace_index {
        for path in [&mut workspace.path, &mut workspace.root] {
            *path = path.to_string_lossy().into_owned().into();
        }
    }
    if let Some(status) = &mut info.status {
        for failed in &mut status.failed_files {
            failed.path = failed.path.to_string_lossy().into_owned().into();
        }
    }
    let diagnostics = serde_json::Map::from_iter([
        ("state".into(), result.index_status().as_str().into()),
        ("info".into(), serde_json::to_value(info)?),
    ]);
    serde_json::to_string(&diagnostics)
}

async fn read_workspace_info(
    server: bool,
    home: Option<&Path>,
    request: zg_engine::api::info::InfoOptions,
) -> Result<zg_engine::api::info::InfoResult, Box<dyn Error>> {
    if server {
        let home = zg_daemon::resolve_home(home.map(Path::to_owned))?;
        let reply = zg_daemon::execute_command(&home, DaemonCommand::Info(request)).await?;
        let DaemonReply::Info(result) = reply else {
            return Err(protocol_mismatch("info"));
        };
        Ok(*result)
    } else {
        let engine = ZvecGrep::new();
        let result = engine.info(request).await;
        engine.close();
        Ok(result?)
    }
}

async fn use_server(mode: ClientMode, home: Option<&Path>) -> Result<bool, Box<dyn Error>> {
    match mode {
        ClientMode::Direct => Ok(false),
        ClientMode::Server => Ok(true),
        ClientMode::Auto => {
            let home = zg_daemon::resolve_home(home.map(Path::to_owned))?;
            Ok(zg_daemon::server_status(&home).await?.ready)
        }
    }
}

fn protocol_mismatch(expected: &str) -> Box<dyn Error> {
    io::Error::other(format!("daemon returned a reply other than {expected}")).into()
}

async fn execute_server_plan(plan: ServerPlan) -> Result<(), Box<dyn Error>> {
    match plan {
        ServerPlan::Stdio(args) => {
            let config = server_config(args)?;
            let executable = std::env::current_exe()?;
            zg_daemon::run_stdio_bridge(&executable, &config).await?;
        }
        ServerPlan::On(args) => {
            let config = server_config(args)?;
            let executable = std::env::current_exe()?;
            let status = zg_daemon::start_server(&executable, &config).await?;
            write_server_status(&status)?;
        }
        ServerPlan::Off(args) => {
            let home = zg_daemon::resolve_home(args.home)?;
            let status = zg_daemon::stop_server_with_token(
                &home,
                zg_daemon::default_stop_timeout(),
                args.token_file.as_deref(),
            )
            .await?;
            write_server_status(&status)?;
        }
        ServerPlan::Status(args) => {
            let home = zg_daemon::resolve_home(args.home)?;
            let status = zg_daemon::server_status(&home).await?;
            write_server_status(&status)?;
            if args.check_ready && !status.ready {
                return Err(io::Error::other("server is not ready").into());
            }
        }
        ServerPlan::Run(args) => {
            let config = server_config(args)?;
            zg_daemon::run_server_with_logging(config, Arc::new(ZvecGrep::new()), |home| {
                let options = zg_engine::config::daemon_log_options()?;
                let log = zg_daemon::rolling_log::RollingLog::open(home, options)?;
                init_daemon_tracing(log, options.debug);
                DAEMON_LOGGING.store(true, Ordering::Relaxed);
                Ok(())
            })
            .await?;
        }
    }
    Ok(())
}

fn server_config(args: ServerStartArgs) -> Result<ServerConfig, Box<dyn Error>> {
    zg_daemon::resolve_token(args.token_file.as_deref())?;
    let address = match args.listen {
        Some(listen) => listen,
        None => zg_engine::config::server_listen()?,
    };
    let listen = address.parse::<ListenAddress>()?;
    let home = zg_daemon::resolve_home(args.home)?;
    let mut config = ServerConfig::new(listen, home);
    config.token_file = args.token_file;
    config.mcp_toolset = args.mcp_toolset.map(|toolset| match toolset {
        McpToolset::Agent => DaemonMcpToolset::Agent,
        McpToolset::Full => DaemonMcpToolset::Full,
    });
    Ok(config)
}

fn write_server_status(status: &DaemonStatus) -> io::Result<()> {
    let mut output = zg_cli::stdout();
    let label = if status.ready {
        "ready"
    } else if status.running {
        "starting"
    } else {
        "stopped"
    };
    if zg_cli::stdout_supports_ansi() {
        let mut details = Vec::new();
        if let Some(url) = &status.server_url {
            details.push(url.clone());
        }
        let mut metadata = Vec::new();
        if let Some(pid) = status.pid {
            metadata.push(format!("PID {pid}"));
        }
        if let Some(toolset) = &status.mcp_toolset {
            metadata.push(format!("MCP tools: {toolset}"));
        }
        if !metadata.is_empty() {
            details.push(metadata.join(" · "));
        }
        return zg_cli::write_message(
            output,
            if status.ready {
                zg_cli::MessageKind::Success
            } else if status.running {
                zg_cli::MessageKind::Warning
            } else {
                zg_cli::MessageKind::Info
            },
            &format!("Server {label}"),
            &details.iter().map(String::as_str).collect::<Vec<_>>(),
            output_options().color,
            true,
        );
    }
    writeln!(output, "Server: {label}")?;
    if let Some(pid) = status.pid {
        writeln!(output, "PID: {pid}")?;
    }
    if let Some(url) = &status.server_url {
        writeln!(output, "URL: {url}")?;
    }
    if let Some(toolset) = &status.mcp_toolset {
        writeln!(output, "MCP toolset: {toolset}")?;
    }
    Ok(())
}

fn init_tracing(debug: bool) {
    let options = output_options();
    let color = options.color == zg_app::ColorMode::Always
        || (options.color == zg_app::ColorMode::Auto
            && zg_cli::stderr_supports_ansi()
            && std::env::var_os("NO_COLOR").is_none());
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        EnvFilter::new(if debug {
            "zg=debug,zg_engine=debug,zg_daemon=debug"
        } else {
            // Native font fallbacks can log entire PDF dictionaries repeatedly.
            // Preserve errors; detailed dependency logs remain opt-in via RUST_LOG.
            "warn,lopdf=error"
        })
    });
    if animated_progress(options) {
        let _ = tracing_subscriber::fmt()
            .with_writer(|| TerminalLogWriter(b"\r\x1b[K".to_vec()))
            .with_ansi(color)
            .with_env_filter(filter)
            .try_init();
    } else {
        let _ = tracing_subscriber::fmt()
            .with_writer(io::stderr)
            .with_ansi(color)
            .with_env_filter(filter)
            .try_init();
    }
}

// tracing constructs one writer per event. Buffer the event until it is complete,
// then replace the live line and print the log under one stderr lock. The next
// progress tick starts on the following line, keeping warnings in scrollback.
struct TerminalLogWriter(Vec<u8>);

impl Write for TerminalLogWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for TerminalLogWriter {
    fn drop(&mut self) {
        if self.0.len() > 4 {
            let mut output = io::stderr().lock();
            let _ = output.write_all(&self.0);
            let _ = output.flush();
        }
    }
}

fn init_daemon_tracing(log: zg_daemon::rolling_log::RollingLog, debug: bool) {
    let filter = EnvFilter::new(if debug {
        "zg=debug,zg_engine=debug,zg_daemon=debug,zg_transport_mcp=debug"
    } else {
        "zg=info,zg_engine=info,zg_daemon=info,zg_transport_mcp=info"
    });
    let _ = tracing_subscriber::fmt()
        .json()
        .with_ansi(false)
        .with_writer(move || log.writer())
        .with_env_filter(filter)
        .try_init();
}

#[cfg(all(test, unix))]
#[test]
fn open_file_limit_respects_hard_and_unlimited_limits() {
    assert_eq!(higher_file_limit(Some(256), None), Some(4096));
    assert_eq!(higher_file_limit(Some(256), Some(1024)), Some(1024));
    assert_eq!(higher_file_limit(Some(256), Some(256)), None);
    assert_eq!(higher_file_limit(Some(4096), None), None);
    assert_eq!(higher_file_limit(Some(8192), None), None);
    assert_eq!(higher_file_limit(None, None), None);
}

#[cfg(all(test, target_os = "macos"))]
#[test]
fn metal_startup_follows_the_process_that_runs_the_model() {
    for (args, expected) in [
        (&["--server", "run"][..], true),
        (&["--server", "on"], false),
        (&["--server", "--stdio"], false),
        (&["--index", "--mode", "direct"], true),
        (&["--index", "--mode", "auto"], true),
        (&["--index", "--mode", "server"], false),
        (&["--index", "--drop", "--mode", "direct"], false),
        (&["--rg", "--rev", "HEAD", "needle"], false),
        (&["--mode", "server", "--vector", "needle"], false),
        (&["--mode", "auto", "--vector", "needle"], true),
        (&["--mode", "direct", "needle"], true),
        (&["--mode", "direct", "src/main.rs"], false),
    ] {
        let arguments = std::iter::once("zg").chain(args.iter().copied());
        let plan = Cli::try_parse_from(arguments)
            .expect("parse")
            .into_plan(std::env::temp_dir())
            .expect("plan");
        assert_eq!(may_initialize_metal(&plan), expected, "{args:?}");
    }
}

#[cfg(test)]
mod status_diagnostics_tests {
    use super::status_diagnostics;
    use zg_engine::api::info::result::{
        IndexCompatibility, IndexStats, InfoResult, InfoSource, WorkspaceIndexEmbedding,
        WorkspaceIndexInfo, WorkspaceIndexPolicy,
    };

    fn info() -> InfoResult {
        InfoResult {
            root: "/workspace".into(),
            indexed: true,
            compatibility: IndexCompatibility::Compatible { version: 1 },
            index_policy: WorkspaceIndexPolicy::Enabled,
            home: "/home".into(),
            index_path: "/workspace/.zvec-grep/index".into(),
            source: InfoSource::Index,
            workspace_index: Some(WorkspaceIndexInfo {
                image_indexing: zg_engine::api::index::options::ImageIndexing::Auto,
                image_embedding: None,
                path: "/workspace/.zvec-grep".into(),
                root: "/workspace".into(),
                scan: zg_engine::api::index::options::ScanRules::default(),
                policy: WorkspaceIndexPolicy::Enabled,
                embedding: Some(WorkspaceIndexEmbedding {
                    provider: "local".into(),
                    model: "potion-code-16m-v2".into(),
                    dimension: 128,
                    metric: "cosine".into(),
                    input_budget: None,
                }),
                fts: None,
                index_version: Some(1),
                created_epoch_ms: 1,
                updated_epoch_ms: 2,
            }),
            status: Some(IndexStats::default()),
            suggestion: None,
        }
    }

    #[test]
    fn unicode_paths_preserve_the_diagnostic_schema() {
        let info = info();
        let actual: serde_json::Value =
            serde_json::from_str(&status_diagnostics(&info).expect("diagnostics")).expect("JSON");
        assert_eq!(
            actual,
            serde_json::json!({ "state": "ready", "info": &info })
        );
    }

    #[test]
    fn native_diagnostics_preserve_explicit_input_budgets_and_omit_absent_ones() {
        let mut info = info();
        let plain: serde_json::Value =
            serde_json::from_str(&status_diagnostics(&info).expect("diagnostics")).expect("JSON");
        assert!(
            plain
                .pointer("/info/workspace_index/embedding/input_budget")
                .is_none()
        );
        let expected = serde_json::json!({
            "max_input_tokens": 1024,
            "unit": "utf16_code_units",
            "rounding": "floor",
            "overlap_percent": 15,
            "normal": {"chars_per_100_tokens": 185, "max_length": 1894, "overlap": 284},
            "dense": {"chars_per_100_tokens": 100, "max_length": 1024, "overlap": 153}
        });
        info.workspace_index
            .as_mut()
            .expect("workspace")
            .embedding
            .as_mut()
            .expect("embedding")
            .input_budget = Some(serde_json::from_value(expected.clone()).expect("input budget"));
        let explicit: serde_json::Value =
            serde_json::from_str(&status_diagnostics(&info).expect("diagnostics")).expect("JSON");
        assert_eq!(
            explicit["info"]["workspace_index"]["embedding"]["input_budget"],
            expected
        );
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_paths_are_lossy_only_in_diagnostics() {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt, path::PathBuf};
        use zg_engine::api::info::result::FailedFile;

        let native = PathBuf::from(OsString::from_vec(b"/workspace-\xff".to_vec()));
        let mut info = info();
        info.root = native.clone();
        info.home = native.join("home");
        info.index_path = native.join("index");
        let workspace = info.workspace_index.as_mut().expect("workspace");
        workspace.path = native.join(".zvec-grep");
        workspace.root = native.clone();
        let status = info.status.as_mut().expect("status");
        status.files_failed = 1;
        status.failed_files.push(FailedFile {
            path: native.join("failed.rs"),
            reason: "test failure".into(),
        });
        let original = info.clone();
        let actual: serde_json::Value =
            serde_json::from_str(&status_diagnostics(&info).expect("diagnostics")).expect("JSON");
        assert_eq!(info, original, "diagnostics must not mutate native paths");
        assert_eq!(actual["state"], "failed");
        for (pointer, suffix) in [
            ("/info/root", ""),
            ("/info/home", "/home"),
            ("/info/index_path", "/index"),
            ("/info/workspace_index/path", "/.zvec-grep"),
            ("/info/workspace_index/root", ""),
            ("/info/status/failed_files/0/path", "/failed.rs"),
        ] {
            assert_eq!(
                actual.pointer(pointer).and_then(serde_json::Value::as_str),
                Some(format!("/workspace-\u{fffd}{suffix}").as_str()),
                "{pointer}"
            );
        }
    }
}

#[cfg(test)]
mod error_tests {
    use super::*;

    #[test]
    fn cancellation_is_recognized_in_direct_and_daemon_errors() {
        let error = EngineError::cancelled("Index creation cancelled");
        let report = error.report();
        let errors: [Box<dyn Error>; 3] = [
            Box::new(error),
            Box::new(zg_daemon::DaemonError::Engine(EngineError::from_report(
                report.clone(),
            ))),
            Box::new(zg_daemon::DaemonError::Remote {
                report: Box::new(report),
                retryable: false,
            }),
        ];
        for error in errors {
            assert!(is_engine_error(error.as_ref(), EngineError::CANCELLED));
            assert!(!is_engine_error(error.as_ref(), EngineError::NOT_FOUND));
        }
    }

    #[test]
    fn failures_are_not_treated_as_cancellation() {
        let error = EngineError::not_found("No index found");
        let report = error.report();
        let errors: [Box<dyn Error>; 4] = [
            Box::new(error),
            Box::new(zg_daemon::DaemonError::Engine(EngineError::from_report(
                report.clone(),
            ))),
            Box::new(zg_daemon::DaemonError::Remote {
                report: Box::new(report),
                retryable: false,
            }),
            Box::new(io::Error::other("Index creation failed")),
        ];
        for (index, error) in errors.iter().enumerate() {
            assert!(!is_engine_error(error.as_ref(), EngineError::CANCELLED));
            assert_eq!(
                is_engine_error(error.as_ref(), EngineError::NOT_FOUND),
                index < 3
            );
        }
    }
}

#[cfg(test)]
#[path = "../tests/support/embedding.rs"]
mod embedding_server;

#[cfg(test)]
mod query_authorization_tests {
    use super::*;

    #[tokio::test]
    async fn query_choices_apply_to_execution_and_workspace_consent_is_reused() {
        const FIXTURE_ENV: &str = "ZG_QUERY_AUTHORIZATION_TEST_ROOT";
        let Some(root) = std::env::var_os(FIXTURE_ENV) else {
            // Isolate global configuration without mutating process environment.
            let workspace = tempfile::tempdir().expect("workspace");
            let state = tempfile::tempdir().expect("state");
            let output = std::process::Command::new(std::env::current_exe().expect("test executable"))
                .args(["--exact", "query_authorization_tests::query_choices_apply_to_execution_and_workspace_consent_is_reused", "--nocapture"])
                .env(FIXTURE_ENV, workspace.path())
                .env("HOME", state.path()).env("USERPROFILE", state.path())
                .env_remove("ZVEC_GREP_API_KEY").env_remove("ZVEC_GREP_ENDPOINT")
                .env_remove("ZVEC_GREP_EMBEDDING").env_remove("DASHSCOPE_API_KEY").env_remove("QWEN_API_KEY")
                .output().expect("isolated test");
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        };
        let root = std::path::PathBuf::from(root);
        std::fs::write(root.join("guide.txt"), "bookstore").expect("document");
        let provider = embedding_server::EmbeddingServer::start().expect("embedding provider");
        let endpoint = format!("http://{}/embeddings", provider.address);
        let engine = ZvecGrep::new();
        engine
            .index(zg_engine::api::index::IndexOptions {
                root: Some(root.clone()),
                allow_remote: true,
                api_key: Some("test-key".into()),
                embedding: Some(zg_engine::api::index::options::EmbeddingModelSpec {
                    reference: "qwen/text-embedding-v4".into(),
                    revision: None,
                    cache_dir: None,
                    endpoint: None,
                    device: zg_engine::api::index::options::Device::Auto,
                }),
                endpoint: Some(endpoint.clone()),
                ..zg_engine::api::index::IndexOptions::default()
            })
            .await
            .expect("remote index");
        assert_eq!(
            provider.requests.load(std::sync::atomic::Ordering::Acquire),
            1
        );
        let make = || ContextOptions {
            root: Some(root.clone()),
            query: Some("bookstore".into()),
            refresh: Some(zg_engine::api::context::options::RefreshPolicy::Off),
            ..ContextOptions::default()
        };
        let mut once = make();
        let mut prompt = Vec::new();
        authorize_query_with_io(&mut once, false, None, "1\n".as_bytes(), &mut prompt)
            .await
            .expect("once");
        assert!(
            !once.allow_remote,
            "interactive consent must be destination scoped"
        );
        assert_eq!(once.authorized_remote.len(), 1);
        assert_eq!(once.authorized_remote[0].model, "qwen/text-embedding-v4");
        assert_eq!(once.authorized_remote[0].endpoint, endpoint);
        assert!(!root.join(".zvec-grep/authorization.json").exists());
        assert!(
            String::from_utf8(prompt)
                .expect("prompt")
                .contains("Send query text?")
        );
        let mut cancelled = make();
        assert!(
            authorize_query_with_io(&mut cancelled, false, None, "4\n".as_bytes(), Vec::new())
                .await
                .is_err()
        );
        assert!(!cancelled.allow_remote);
        assert!(cancelled.authorized_remote.is_empty());
        let mut fts = make();
        authorize_query_with_io(&mut fts, false, None, "3\n".as_bytes(), Vec::new())
            .await
            .expect("FTS");
        engine
            .context(fts)
            .await
            .expect("FTS executes without remote credentials");
        assert!(!root.join(".zvec-grep/authorization.json").exists());
        let mut workspace = make();
        authorize_query_with_io(&mut workspace, false, None, "2\n".as_bytes(), Vec::new())
            .await
            .expect("workspace");
        assert!(!workspace.allow_remote);
        assert!(root.join(".zvec-grep/authorization.json").exists());
        let mut repeated = make();
        let mut prompt = Vec::new();
        authorize_query_with_io(&mut repeated, false, None, "".as_bytes(), &mut prompt)
            .await
            .expect("existing grant");
        assert!(prompt.is_empty());
        engine.close();
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn s08_cli_export_isolates_single_blob_failure_and_continues_remaining_media() {
        use std::path::PathBuf;
        use zg_engine::api::{
            context::result::{
                ContentRange, ContextCoverage, ContextDiagnostics, ContextItem, ContextItemKind,
                ContextItemStatus, ContextMediaItem, ContextResult, ContextSource,
                LocalPageLocation, MatchedBy, MediaKind, MediaRenderStatus, WordPageLocatorMethod,
            },
            media::{MediaRendition, ReadMediaResult},
        };

        let dir = tempfile::tempdir().expect("export tempdir");
        let make_media =
            |occ: &str, sha: &str, handle: &str, ws_root: Option<&str>| ContextMediaItem {
                anchor_byte_offset: None,
                occurrence_id: occ.to_owned(),
                kind: MediaKind::Image,
                handle: Some(handle.to_owned()),
                workspace_root: ws_root.map(PathBuf::from),
                blob_sha256: Some(sha.to_owned()),
                mime: Some("image/png".to_owned()),
                width: Some(64),
                height: Some(64),
                byte_size: Some(12),
                alt_text: None,
                title: None,
                caption: None,
                formula_linear: None,
                formula_label: None,
                location: zg_engine::api::context::result::MediaLocation::Word(
                    LocalPageLocation::VerifiedSpan {
                        pages: vec![1],
                        method: WordPageLocatorMethod::DirectLayout,
                    },
                ),
                render_status: MediaRenderStatus::Ready,
                projection_status: None,
            };
        let make_item = |rank: usize, path: &str, media: Vec<ContextMediaItem>| ContextItem {
            kind: ContextItemKind::IndexedEntity,
            rank,
            absolute_path: PathBuf::from(format!("/ws/{path}")),
            relative_path: PathBuf::from(path),
            range: ContentRange::File,
            excerpt_range: None,
            content_range: ContentRange::File,
            match_ranges: Vec::new(),
            content_windows: Vec::new(),
            pdf_boxes: Vec::new(),
            source_page_spans: Vec::new(),
            media,
            retrieval_evidence: Vec::new(),
            embedding_truncated: false,
            content: "body".into(),
            outline: None,
            content_role: None,
            status: ContextItemStatus::Fresh,
            score: Some(1.0),
            matched_by: MatchedBy::Fts,
            metadata: None,
            entity_id: None,
            container: None,
            trace: None,
            query_groups: Vec::new(),
            selection_reason: None,
            coverage_group: None,
        };
        let result = ContextResult {
            query: "q".into(),
            freshness: Some("fresh".into()),
            background_refresh: None,
            indexing: None,
            root: PathBuf::from("/ws"),
            source: ContextSource::Index,
            coverage: ContextCoverage::RankedSample,
            workspace_index: None,
            items: vec![
                make_item(
                    1,
                    "a.docx",
                    vec![make_media("occ-bad", "sha-1", "h-bad", Some("/ws/sub_a"))],
                ),
                make_item(
                    2,
                    "b.docx",
                    vec![
                        make_media("occ-good", "sha-2", "h-good", Some("/ws/sub_b")),
                        make_media("occ-copy", "sha-2", "h-copy", Some("/ws/sub_b")),
                    ],
                ),
            ],
            group_results: Vec::new(),
            stage_traces: Vec::new(),
            diagnostics: ContextDiagnostics::default(),
        };

        let mut stderr_buf = Vec::new();
        let existing = dir.path().join("02_occ-good.png");
        std::fs::write(&existing, b"keep").expect("existing file");
        assert_eq!(
            save_media(&existing, b"new")
                .expect_err("must preserve existing file")
                .kind(),
            io::ErrorKind::AlreadyExists
        );
        let mut seen_roots = Vec::new();
        export_result_media_with_fetcher(&result, dir.path(), &mut stderr_buf, |opts| {
            seen_roots.push((opts.handle.clone(), opts.root.clone()));
            async move {
                if opts.handle == "h-bad" {
                    Err("[media:missing] blob gone".to_owned())
                } else {
                    Ok(ReadMediaResult {
                        relative_path: PathBuf::from("b.docx"),
                        occurrence_id: "occ-good".into(),
                        kind: MediaKind::Image,
                        blob_sha256: "sha-2".into(),
                        mime: "image/png".into(),
                        width: 64,
                        height: 64,
                        byte_size: 4,
                        rendition: MediaRendition::Persisted,
                        resized: false,
                        bytes: vec![0x89, b'P', b'N', b'G'],
                        alt_text: None,
                        title: None,
                        caption: None,
                        formula_linear: None,
                        formula_label: None,
                        section_path: None,
                        nearby_context: None,
                        location: zg_engine::api::context::result::MediaLocation::Word(
                            LocalPageLocation::VerifiedSpan {
                                pages: vec![1],
                                method: WordPageLocatorMethod::DirectLayout,
                            },
                        ),
                    })
                }
            }
        })
        .await
        .expect("export continues despite single-blob failure");

        assert_eq!(
            seen_roots,
            vec![
                ("h-bad".to_owned(), Some(PathBuf::from("/ws/sub_a"))),
                ("h-good".to_owned(), Some(PathBuf::from("/ws/sub_b"))),
            ],
            "S05: CLI media export must route each media handle to its owning workspace_root"
        );

        let log = String::from_utf8(stderr_buf).expect("utf8");
        assert!(
            log.contains("warning: failed to export media M1 (occ-bad in a.docx)"),
            "bad blob must report local warning with global M1: {log}"
        );
        assert!(
            log.contains("exported media M2: occ-good"),
            "subsequent healthy blob must still export with global M2: {log}"
        );
        assert_eq!(std::fs::read(existing).expect("existing png"), b"keep");
        assert!(log.contains("02_occ-good-2.png"), "{log}");
        let exported_file = dir.path().join("02_occ-good-2.png");
        assert_eq!(
            std::fs::read(&exported_file).expect("exported png"),
            vec![0x89, b'P', b'N', b'G']
        );
    }
}
