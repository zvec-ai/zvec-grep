//! Shared per-user global configuration for CLI and resident execution.

pub mod fts_languages;

use crate::{
    EngineError,
    api::index::{FtsConfig, FtsConfigUpdate},
    domain::model::{Device, HttpEmbeddingConfig, HttpHeaders, ModelConfig},
    utils::{atomic_write, sync_directory},
};
use serde_json::{Map, Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
};

use zg_pattern::selection::{self, ConfigError};

impl From<ConfigError> for EngineError {
    fn from(error: ConfigError) -> Self {
        match error {
            ConfigError::Io(error) => Self::internal(error.to_string()),
            ConfigError::Invalid(message) => Self::invalid_argument(message),
        }
    }
}

/// Returns the per-user configuration path, independently of the daemon home.
/// # Errors
/// Returns an error when the user home cannot be resolved.
pub fn global_config_path() -> Result<PathBuf, EngineError> {
    selection::global_config_path()
        .ok_or_else(|| EngineError::invalid_argument("Cannot determine user home directory"))
}

pub(crate) fn read() -> Result<Value, EngineError> {
    read_at(&global_config_path()?)
}

/// Reads default full-text analysis for a newly created workspace index.
/// # Errors
/// Returns configuration I/O or validation errors.
pub fn fts_defaults() -> Result<FtsConfig, EngineError> {
    read_fts_at(&global_config_path()?.with_file_name("fts.json"))
}

fn read_fts_at(path: &Path) -> Result<FtsConfig, EngineError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(FtsConfig::default());
        }
        Err(error) => {
            return Err(EngineError::from_io(
                format!("read '{}'", path.display()),
                &error,
            ));
        }
    };
    FtsConfig::from_defaults_json(&bytes).map_err(|error| {
        EngineError::invalid_argument(format!(
            "invalid FTS defaults in '{}': {error}",
            path.display()
        ))
    })
}

/// Updates defaults for new indexes, retaining fields omitted by the caller.
/// # Errors
/// Returns configuration I/O or validation errors. Existing indexes are untouched.
pub fn set_fts(update: &FtsConfigUpdate) -> Result<PathBuf, EngineError> {
    let path = global_config_path()?.with_file_name("fts.json");
    update_config_file(&path, || {
        let config = update.apply(&read_fts_at(&path)?)?;
        crate::storage::validate_fts(&config)?;
        Ok(config)
    })?;
    Ok(path)
}

/// Reads the configured client mode after validating the global configuration.
/// # Errors
/// Returns configuration I/O and validation errors.
pub fn client_mode() -> Result<Option<String>, EngineError> {
    Ok(string(&read()?, &["client", "mode"]))
}

/// Resolves the configured loopback listen address with server defaults.
/// # Errors
/// Returns configuration I/O, validation, or non-loopback host errors.
pub fn server_listen() -> Result<String, EngineError> {
    listen_from_config(&read()?)
}

/// Resolves the configured MCP URL, preferring the explicit client URL.
/// # Errors
/// Returns configuration I/O, validation, or non-loopback host errors.
pub fn configured_server_url() -> Result<String, EngineError> {
    server_url_from_config(&read()?)
}

fn server_url_from_config(config: &Value) -> Result<String, EngineError> {
    if let Some(url) = string(config, &["client", "serverUrl"]) {
        return Ok(url);
    }
    Ok(format!("http://{}/mcp", listen_from_config(config)?))
}

fn listen_from_config(config: &Value) -> Result<String, EngineError> {
    let host = string(config, &["server", "host"]).unwrap_or_else(|| "127.0.0.1".to_owned());
    let unbracketed = host
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(&host);
    let normalized = unbracketed.to_ascii_lowercase();
    if !matches!(normalized.as_str(), "127.0.0.1" | "::1" | "localhost") {
        return Err(EngineError::invalid_argument(
            "Server listen host must be loopback",
        ));
    }
    let host = if normalized == "localhost" {
        &normalized
    } else {
        unbracketed
    };
    let port = config["server"]["port"].as_u64().unwrap_or(7999);
    if host.contains(':') {
        Ok(format!("[{host}]:{port}"))
    } else {
        Ok(format!("{host}:{port}"))
    }
}

pub(crate) fn read_at(path: &Path) -> Result<Value, EngineError> {
    parse_global_config(&selection::read_config(path)?)
}

fn parse_global_config(value: &Value) -> Result<Value, EngineError> {
    let fields = selection::config_fields(value)?;
    check_known_fields(
        fields,
        &[
            "version",
            "defaults",
            "providers",
            "models",
            "client",
            "server",
            "log",
            "workspaceStorage",
        ],
        "config",
    )?;

    let mut parsed = Map::new();
    parsed.insert("version".to_owned(), json!(1));
    for (name, parser) in [
        (
            "defaults",
            parse_defaults as fn(&Map<String, Value>) -> Result<Option<Value>, EngineError>,
        ),
        ("providers", parse_providers),
        ("models", parse_models),
        ("client", parse_client),
        ("server", parse_server),
        ("log", parse_log),
    ] {
        if let Some(section) = fields.get(name) {
            let section = section.as_object().ok_or_else(|| invalid_field(name))?;
            if let Some(section) = parser(section)? {
                parsed.insert(name.to_owned(), section);
            }
        }
    }
    if let Some(storage) = selection::workspace_storage(fields)? {
        parsed.insert(
            "workspaceStorage".to_owned(),
            Value::Object(storage.clone()),
        );
    }
    Ok(Value::Object(parsed))
}

/// Hold the existing configuration lock through index publication and optional registration.
pub(crate) async fn with_workspace_storage<T>(
    wait: &crate::workspace::lock::LockWait<'_>,
    update: impl FnOnce(&mut Value) -> Result<T, EngineError>,
    publish: impl FnOnce() -> Result<(), EngineError>,
) -> Result<T, EngineError> {
    let path = global_config_path()?;
    let lock = loop {
        wait.check_cancelled()?;
        match lock_config_file(&path) {
            Err(error) if error.code() == EngineError::RESOURCE_BUSY => {
                wait.wait_for_retry(&path, "workspace.publish").await?;
            }
            result => break result?,
        }
    };
    let mut config = read_at(&path)?;
    let previous = config.clone();
    let result = update(&mut config)?;
    // Default storage participates in arbitration without creating a configuration entry.
    if config != previous {
        write_config_file(&path, &parse_global_config(&config)?)?;
    }
    // Registration precedes publication so interruption always leaves a discoverable target.
    // Retain it on publication failure: the next writer can recover or rebuild that target.
    publish()?;
    drop(lock);
    Ok(result)
}

fn parse_defaults(fields: &Map<String, Value>) -> Result<Option<Value>, EngineError> {
    check_known_fields(fields, &["embedding", "modelCacheDir"], "defaults")?;
    let mut parsed = Map::new();
    for name in ["embedding", "modelCacheDir"] {
        if let Some(value) = non_empty_string(fields, name, &format!("defaults.{name}"))? {
            parsed.insert(name.to_owned(), json!(value));
        }
    }
    Ok(non_empty_object(parsed))
}

fn parse_providers(fields: &Map<String, Value>) -> Result<Option<Value>, EngineError> {
    let mut parsed = Map::new();
    for (provider, value) in fields {
        let path = format!("providers.{provider}");
        if !valid_provider_name(provider) {
            return Err(invalid_field(&path));
        }
        let provider_fields = value.as_object().ok_or_else(|| invalid_field(&path))?;
        check_known_fields(provider_fields, &["apiKey"], &path)?;
        if let Some(api_key) =
            non_empty_string(provider_fields, "apiKey", &format!("{path}.apiKey"))?
        {
            parsed.insert(provider.to_owned(), json!({ "apiKey": api_key }));
        }
    }
    Ok(non_empty_object(parsed))
}

const HTTP_MODEL_FIELDS: &[&str] = &[
    "endpoint",
    "model",
    "dimension",
    "metric",
    "maxInputTokens",
    "maxBatchSize",
    "timeoutMs",
    "auth",
    "apiKeyEnv",
    "queryPrefix",
    "documentPrefix",
    "sendDimensions",
    "sendEncodingFormat",
    "singleInput",
    "headers",
];

fn parse_models(fields: &Map<String, Value>) -> Result<Option<Value>, EngineError> {
    let mut parsed = Map::new();
    for (reference, value) in fields {
        let path = format!("models.{reference}");
        if !valid_model_reference(reference) {
            return Err(invalid_field(&path));
        }
        let model_fields = value.as_object().ok_or_else(|| invalid_field(&path))?;
        if reference.starts_with("http/") {
            let model = parse_http_model(reference, model_fields, &path)?;
            parsed.insert(reference.to_owned(), Value::Object(model));
            continue;
        }
        check_known_fields(model_fields, &["endpoint", "device"], &path)?;
        let endpoint = non_empty_string(model_fields, "endpoint", &format!("{path}.endpoint"))?;
        if let Some(endpoint) = &endpoint {
            let valid = reqwest::Url::parse(endpoint)
                .is_ok_and(|url| matches!(url.scheme(), "http" | "https"));
            if !valid || reference.starts_with("local/") {
                return Err(invalid_field(&format!("{path}.endpoint")));
            }
        }
        let device = model_fields.get("device");
        if device.is_some_and(|device| {
            !matches!(
                device.as_str(),
                Some("auto" | "cpu" | "metal" | "vulkan" | "cuda")
            ) || !reference.starts_with("local/")
        }) {
            return Err(invalid_field(&format!("{path}.device")));
        }
        let mut model = Map::new();
        if let Some(endpoint) = endpoint {
            model.insert("endpoint".to_owned(), json!(endpoint));
        }
        if let Some(device) = device {
            model.insert("device".to_owned(), device.clone());
        }
        if !model.is_empty() {
            parsed.insert(reference.to_owned(), Value::Object(model));
        }
    }
    Ok(non_empty_object(parsed))
}

fn parse_http_model(
    reference: &str,
    model_fields: &Map<String, Value>,
    path: &str,
) -> Result<Map<String, Value>, EngineError> {
    check_known_fields(model_fields, HTTP_MODEL_FIELDS, path)?;
    let endpoint = non_empty_string(model_fields, "endpoint", &format!("{path}.endpoint"))?
        .ok_or_else(|| invalid_field(&format!("{path}.endpoint")))?;
    crate::authorization::canonical_remote_endpoint(reference, &endpoint)?;
    http_headers(model_fields, path)?;
    let mut descriptor_fields = model_fields.clone();
    descriptor_fields.remove("endpoint");
    let headers = descriptor_fields.remove("headers");
    let descriptor: HttpEmbeddingConfig = serde_json::from_value(Value::Object(descriptor_fields))
        .map_err(|_| invalid_field(path))?;
    descriptor.validate()?;
    let Value::Object(mut model) =
        serde_json::to_value(descriptor).map_err(|_| invalid_field(path))?
    else {
        return Err(invalid_field(path));
    };
    model.insert("endpoint".to_owned(), json!(endpoint));
    if let Some(headers) = headers {
        model.insert("headers".to_owned(), headers);
    }
    Ok(model)
}

fn http_headers(model_fields: &Map<String, Value>, path: &str) -> Result<HttpHeaders, EngineError> {
    let mut headers = HttpHeaders::default();
    let Some(value) = model_fields.get("headers") else {
        return Ok(headers);
    };
    let fields = value
        .as_object()
        .ok_or_else(|| invalid_field(&format!("{path}.headers")))?;
    for (name, value) in fields {
        if !value
            .as_str()
            .is_some_and(|value| headers.insert(name, value))
        {
            return Err(invalid_field(&format!("{path}.headers.{name}")));
        }
    }
    Ok(headers)
}

fn parse_client(fields: &Map<String, Value>) -> Result<Option<Value>, EngineError> {
    check_known_fields(fields, &["mode", "serverUrl"], "client")?;
    let mut parsed = Map::new();
    if let Some(mode) = fields.get("mode") {
        if !matches!(mode.as_str(), Some("direct" | "server" | "auto")) {
            return Err(invalid_field("client.mode"));
        }
        parsed.insert("mode".to_owned(), mode.clone());
    }
    if let Some(server_url) = non_empty_string(fields, "serverUrl", "client.serverUrl")? {
        parsed.insert("serverUrl".to_owned(), json!(server_url));
    }
    Ok(non_empty_object(parsed))
}

fn parse_server(fields: &Map<String, Value>) -> Result<Option<Value>, EngineError> {
    check_known_fields(fields, &["host", "port"], "server")?;
    let mut parsed = Map::new();
    if let Some(host) = non_empty_string(fields, "host", "server.host")? {
        parsed.insert("host".to_owned(), json!(host));
    }
    if let Some(port) = fields.get("port") {
        let port =
            json_integer_in_range(port, 1, 65_535).ok_or_else(|| invalid_field("server.port"))?;
        parsed.insert("port".to_owned(), json!(port));
    }
    Ok(non_empty_object(parsed))
}

fn parse_log(fields: &Map<String, Value>) -> Result<Option<Value>, EngineError> {
    check_known_fields(fields, &["maxBytes", "keep", "level"], "log")?;
    let mut parsed = Map::new();
    for (name, minimum) in [("maxBytes", 1_u64), ("keep", 0)] {
        if let Some(value) = fields.get(name) {
            let number = json_integer_in_range(value, minimum, 9_007_199_254_740_991)
                .ok_or_else(|| invalid_field(&format!("log.{name}")))?;
            parsed.insert(name.to_owned(), json!(number));
        }
    }
    if let Some(level) = fields.get("level") {
        if !matches!(level.as_str(), Some("info" | "debug")) {
            return Err(invalid_field("log.level"));
        }
        parsed.insert("level".to_owned(), level.clone());
    }
    Ok(non_empty_object(parsed))
}

fn json_integer_in_range(value: &Value, minimum: u64, maximum: u64) -> Option<u64> {
    let number = if let Some(number) = value.as_u64() {
        number
    } else {
        let float = value.as_f64()?;
        if !float.is_finite() || float.fract() != 0.0 {
            return None;
        }
        if float == 0.0 {
            0
        } else {
            format!("{float:.0}").parse().ok()?
        }
    };
    (minimum..=maximum).contains(&number).then_some(number)
}

fn check_known_fields(
    fields: &Map<String, Value>,
    allowed: &[&str],
    path: &str,
) -> Result<(), EngineError> {
    for name in fields.keys() {
        if !allowed.contains(&name.as_str()) {
            return Err(invalid_field(&format!("{path}.{name}")));
        }
    }
    Ok(())
}

fn non_empty_string(
    fields: &Map<String, Value>,
    name: &str,
    path: &str,
) -> Result<Option<String>, EngineError> {
    let Some(value) = fields.get(name) else {
        return Ok(None);
    };
    value
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| Some(value.to_owned()))
        .ok_or_else(|| invalid_field(path))
}

fn valid_provider_name(value: &str) -> bool {
    let mut characters = value.bytes();
    characters
        .next()
        .is_some_and(|value| value.is_ascii_lowercase())
        && characters.all(|value| {
            value.is_ascii_lowercase() || value.is_ascii_digit() || matches!(value, b'_' | b'-')
        })
}

fn valid_model_reference(value: &str) -> bool {
    let Some((provider, model)) = value.split_once('/') else {
        return false;
    };
    valid_provider_name(provider)
        && !model.is_empty()
        && model
            .bytes()
            .all(|value| value.is_ascii_alphanumeric() || matches!(value, b'.' | b'_' | b'-'))
}

fn non_empty_object(fields: Map<String, Value>) -> Option<Value> {
    (!fields.is_empty()).then_some(Value::Object(fields))
}

fn invalid_field(path: &str) -> EngineError {
    EngineError::invalid_argument(format!("Invalid global config field: {path}"))
}

/// Size-based daemon log limits shared with the TypeScript server.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DaemonLogOptions {
    pub max_bytes: u64,
    pub keep: u64,
    pub debug: bool,
}

/// Reads the daemon logging settings from the per-user global configuration.
/// # Errors
/// Returns configuration I/O and validation errors.
pub fn daemon_log_options() -> Result<DaemonLogOptions, EngineError> {
    let config = read()?;
    let log = &config["log"];
    Ok(DaemonLogOptions {
        max_bytes: log["maxBytes"].as_u64().unwrap_or(10 * 1024 * 1024),
        keep: log["keep"].as_u64().unwrap_or(5),
        debug: log["level"] == "debug",
    })
}

pub(crate) fn string(value: &Value, path: &[&str]) -> Option<String> {
    let mut current = value;
    for key in path {
        current = current.get(*key)?;
    }
    current.as_str().map(str::to_owned)
}

pub(crate) fn device(value: &Value, reference: &str) -> Option<Device> {
    serde_json::from_value(value["models"][reference]["device"].clone()).ok()
}

pub(crate) fn http_model(
    config: &Value,
    reference: &str,
) -> Result<Option<ModelConfig>, EngineError> {
    if !reference.starts_with("http/") {
        return Ok(None);
    }
    let Some(value) = config["models"].get(reference) else {
        return Ok(None);
    };
    let fields = value.as_object().ok_or_else(|| {
        EngineError::invalid_argument("Invalid HTTP embedding model configuration")
    })?;
    let endpoint = non_empty_string(fields, "endpoint", &format!("models.{reference}.endpoint"))?;
    let mut descriptor_fields = fields.clone();
    descriptor_fields.remove("endpoint");
    descriptor_fields.remove("headers");
    let descriptor: HttpEmbeddingConfig = serde_json::from_value(Value::Object(descriptor_fields))
        .map_err(|_| EngineError::invalid_argument("Invalid HTTP embedding model configuration"))?;
    descriptor.model_info(reference)?;
    Ok(Some(ModelConfig {
        endpoint,
        http: Some(descriptor),
        ..Default::default()
    }))
}

/// Saved HTTP definitions remain authoritative until an explicit rebuild.
/// This resolver is also used by consent preflight, without loading API keys.
pub(crate) fn resolve_http_model<Key>(
    config: &Value,
    reference: &str,
    saved: Option<&ModelConfig<Key>>,
    endpoint: Option<&str>,
    rebuild: bool,
) -> Result<Option<ModelConfig>, EngineError> {
    if !reference.starts_with("http/") {
        return Ok(None);
    }
    let saved_options = saved.map(|saved| ModelConfig {
        http: saved.http.clone(),
        endpoint: saved.endpoint.clone(),
        ..Default::default()
    });
    let selected = if rebuild || saved_options.is_none() {
        http_model(config, reference)?.or(saved_options)
    } else {
        saved_options
    };
    let mut selected = selected
        .ok_or_else(|| EngineError::invalid_argument("HTTP embedding model is not configured"))?;
    let descriptor = selected.http.as_ref().ok_or_else(|| {
        EngineError::invalid_argument(
            "Saved HTTP embedding descriptor is missing; rebuild the index",
        )
    })?;
    descriptor.model_info(reference)?;
    let endpoint = endpoint
        .or(selected.endpoint.as_deref())
        .ok_or_else(|| EngineError::invalid_argument("HTTP embedding endpoint is missing"))?;
    let endpoint = crate::authorization::canonical_remote_endpoint(reference, endpoint)?;
    if !rebuild && let Some(saved) = saved {
        let saved_endpoint = saved.endpoint.as_deref().ok_or_else(|| {
            EngineError::invalid_argument(
                "Saved HTTP embedding endpoint is missing; rebuild the index",
            )
        })?;
        if endpoint != crate::authorization::canonical_remote_endpoint(reference, saved_endpoint)? {
            return Err(EngineError::invalid_argument(format!(
                "Changing the HTTP embedding endpoint for {reference} requires an index rebuild"
            )));
        }
    }
    // Header values can be credentials, so they only go to the endpoint they are configured with.
    let configured = crate::authorization::configured_endpoint(config, reference)?;
    selected.headers = match config["models"].get(reference).and_then(Value::as_object) {
        Some(fields) if configured.as_ref() == Some(&endpoint) => {
            http_headers(fields, &format!("models.{reference}"))?
        }
        _ => HttpHeaders::default(),
    };
    selected.endpoint = Some(endpoint);
    Ok(Some(selected))
}

pub(crate) fn runtime_device(
    config: &Value,
    reference: &str,
    explicit: Option<Device>,
    workspace: Option<Device>,
) -> Result<Option<Device>, EngineError> {
    if let Some(device) = explicit {
        return Ok(Some(device));
    }
    let Some(value) = std::env::var("ZVEC_GREP_DEVICE")
        .ok()
        .filter(|value| !value.trim().is_empty())
    else {
        return Ok(workspace
            .or_else(|| device(config, reference))
            .or_else(default_runtime_device));
    };
    serde_json::from_value(json!(value.trim().to_lowercase()))
        .map(Some)
        .map_err(|_| EngineError::invalid_argument("Invalid ZVEC_GREP_DEVICE"))
}

pub(crate) const fn default_runtime_device() -> Option<Device> {
    if cfg!(all(
        feature = "cuda",
        any(target_os = "linux", target_os = "windows"),
        target_arch = "x86_64"
    )) {
        Some(Device::Auto)
    } else {
        None
    }
}

pub(crate) fn model_cache(
    config: &Value,
    explicit: Option<PathBuf>,
    workspace: Option<PathBuf>,
) -> Option<PathBuf> {
    explicit
        .or_else(|| std::env::var_os("ZVEC_GREP_MODEL_CACHE").map(PathBuf::from))
        .or_else(|| workspace.filter(|path| path.is_absolute() && path.is_dir()))
        .or_else(|| string(config, &["defaults", "modelCacheDir"]).map(PathBuf::from))
}

/// Saves provider credentials without displaying their value.
/// # Errors
/// Returns validation and configuration I/O errors.
pub fn set_provider(reference: &str, api_key: &str) -> Result<PathBuf, EngineError> {
    if reference != "qwen" {
        return Err(EngineError::invalid_argument(
            "Unsupported remote embedding provider",
        ));
    }
    update(json!({"providers": {reference: {"apiKey": api_key}}}))
}

/// Saves validated model defaults shared with the TypeScript implementation.
/// # Errors
/// Returns validation and configuration I/O errors.
pub fn set_model(
    reference: &str,
    endpoint: Option<&str>,
    device: Option<Device>,
    default_model: bool,
) -> Result<PathBuf, EngineError> {
    if crate::models::get_embedding_model_catalog_entry(reference).is_none()
        && http_model(&read()?, reference)?.is_none()
    {
        return Err(EngineError::invalid_argument(
            "Unsupported embedding model; run zg --help models",
        ));
    }
    if endpoint.is_none() && device.is_none() && !default_model {
        return Err(EngineError::invalid_argument(
            "zg --config model set requires --endpoint, --device, or --default",
        ));
    }
    let local = reference.starts_with("local/");
    if local && endpoint.is_some() {
        return Err(EngineError::invalid_argument(
            "--endpoint is only supported for remote embedding models",
        ));
    }
    if !local && device.is_some() {
        return Err(EngineError::invalid_argument(
            "--device is only supported for local embedding models",
        ));
    }
    let mut patch = json!({});
    if let Some(endpoint) = endpoint {
        crate::authorization::remote_endpoint(reference, Some(endpoint))?;
        patch["models"][reference]["endpoint"] = json!(endpoint);
    }
    if let Some(device) = device {
        patch["models"][reference]["device"] = json!(device);
    }
    if default_model {
        patch["defaults"]["embedding"] = json!(reference);
    }
    update(patch)
}

fn update(changes: Value) -> Result<PathBuf, EngineError> {
    let path = global_config_path()?;
    update_at(&path, changes)?;
    Ok(path)
}

fn update_at(path: &Path, changes: Value) -> Result<(), EngineError> {
    update_config_file(path, || {
        let current = read_at(path)?;
        let mut value = current.clone();
        merge(&mut value, changes);
        let updated = parse_global_config(&value)?;
        reject_headers_for_changed_endpoint(&current, &updated)?;
        Ok(updated)
    })
}

/// Headers may hold credentials for the current endpoint, so an update must not pair them with
/// another one.
fn reject_headers_for_changed_endpoint(
    current: &Value,
    updated: &Value,
) -> Result<(), EngineError> {
    for (reference, model) in current["models"].as_object().into_iter().flatten() {
        let has_headers = model["headers"]
            .as_object()
            .is_some_and(|headers| !headers.is_empty());
        if has_headers
            && crate::authorization::configured_endpoint(current, reference)?
                != crate::authorization::configured_endpoint(updated, reference)?
        {
            return Err(EngineError::invalid_argument(format!(
                "Cannot change the endpoint for {reference} while models.{reference}.headers is set for the current one. Edit the endpoint and headers together in the global configuration file."
            )));
        }
    }
    Ok(())
}

fn update_config_file<T: serde::Serialize>(
    path: &Path,
    update: impl FnOnce() -> Result<T, EngineError>,
) -> Result<(), EngineError> {
    let _lock = lock_config_file_with_retry(path)?;
    // Each file is read, updated, and atomically replaced under the configuration lock.
    write_config_file(path, &update()?)
}

fn lock_config_file_with_retry(
    path: &Path,
) -> Result<crate::workspace::lock::LockGuard, EngineError> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        match lock_config_file(path) {
            Err(error) if error.code() == EngineError::RESOURCE_BUSY => {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    return Err(error);
                }
                std::thread::sleep(std::time::Duration::from_millis(5).min(remaining));
            }
            result => return result,
        }
    }
}

fn lock_config_file(path: &Path) -> Result<crate::workspace::lock::LockGuard, EngineError> {
    let parent = path
        .parent()
        .ok_or_else(|| EngineError::invalid_argument("Invalid config path"))?;
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let mut builder = fs::DirBuilder::new();
    builder.recursive(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    if let Err(error) = builder.create(parent)
        && !(error.kind() == std::io::ErrorKind::AlreadyExists && parent.is_dir())
    {
        return Err(EngineError::from_io(
            format!(
                "create config directory '{}' (parent must already exist)",
                parent.display()
            ),
            &error,
        ));
    }
    crate::workspace::lock::try_acquire_file_lock(
        &parent.join("locks/config"),
        crate::workspace::lock::LockMode::Exclusive,
        "global-config.update",
    )
}

fn write_config_file(path: &Path, value: &impl serde::Serialize) -> Result<(), EngineError> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|error| EngineError::internal(error.to_string()))?;
    if fs::read(path).ok().as_deref() != Some(bytes.as_slice()) {
        atomic_write(path, &bytes)?;
    }
    // Retry this sync even when a previous attempt left the directory in place.
    if parent.file_name().is_some() {
        sync_directory(parent.parent().unwrap_or(parent))?;
    }
    Ok(())
}

fn merge(target: &mut Value, patch: Value) {
    if let Value::Object(fields) = patch {
        if !target.is_object() {
            *target = json!({});
        }
        for (key, value) in fields {
            merge(&mut target[&key], value);
        }
    } else {
        *target = patch;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fts_defaults_file_inherits_omitted_fields_and_preserves_empty_filters() {
        let home = tempfile::tempdir().expect("home");
        let file = home.path().join("fts.json");
        assert_eq!(
            read_fts_at(&file).expect("missing defaults"),
            FtsConfig::default()
        );
        fs::write(&file, "{}").expect("write empty defaults");
        assert_eq!(
            read_fts_at(&file).expect("inherit all defaults"),
            FtsConfig::default()
        );
        fs::write(&file, r#"{"filters":[]}"#).expect("write defaults");
        let fts = read_fts_at(&file).expect("partial defaults");
        assert_eq!(fts.tokenizer, "standard");
        assert!(fts.filters.is_empty());
    }

    #[test]
    fn http_descriptor_is_accepted_without_a_catalog_entry() {
        let value = json!({"version": 1, "models": {"http/private": {
            "endpoint": "http://127.0.0.1:8080/v1",
            "model": "private-embedding",
            "dimension": 3,
            "maxInputTokens": 512,
            "auth": "none"
        }}});
        let parsed = parse_global_config(&value).expect("runtime HTTP descriptor");
        assert_eq!(
            parsed["models"]["http/private"]["model"],
            "private-embedding"
        );
        assert!(parsed["models"]["http/private"].get("http").is_none());
        let runtime = http_model(&parsed, "http/private")
            .expect("resolve flat HTTP model")
            .expect("HTTP model options");
        let saved = serde_json::to_value(runtime).expect("serialize options");
        assert_eq!(saved["endpoint"], "http://127.0.0.1:8080/v1");
        assert_eq!(saved["http"]["model"], "private-embedding");
        assert_eq!(saved["http"]["maxBatchSize"], 1);
        assert_eq!(saved["http"]["timeoutMs"], 60_000);

        let root = tempfile::tempdir().expect("temporary directory");
        let path = root.path().join("config.json");
        fs::write(&path, serde_json::to_vec(&value).expect("json")).expect("write flat config");
        update_at(&path, json!({"defaults": {"embedding": "http/private"}}))
            .expect("update preserves flat HTTP model");
        let updated = read_at(&path).expect("re-read flat config");
        assert_eq!(updated["defaults"]["embedding"], "http/private");
        assert_eq!(
            updated["models"]["http/private"]["model"],
            "private-embedding"
        );
        assert!(updated["models"]["http/private"].get("http").is_none());
    }

    #[test]
    fn http_headers_are_read_from_global_config() {
        let model = |headers: Value| {
            json!({"version": 1, "models": {"http/private": {
                "endpoint": "http://127.0.0.1:8080/v1",
                "model": "private-embedding",
                "dimension": 3,
                "maxInputTokens": 512,
                "auth": "none",
                "headers": headers
            }}})
        };
        let parsed = parse_global_config(&model(json!({"X-Route": "route-a"}))).expect("headers");
        assert_eq!(
            parsed["models"]["http/private"]["headers"],
            json!({"X-Route": "route-a"})
        );
        let saved = http_model(&parsed, "http/private")
            .expect("HTTP model")
            .expect("HTTP model options");
        let resolved = resolve_http_model(&parsed, "http/private", Some(&saved), None, false)
            .expect("saved definition")
            .expect("HTTP definition");
        assert_eq!(resolved.headers.header_map()["x-route"], "route-a");

        for (headers, field) in [
            (json!(["X-Route"]), "models.http/private.headers"),
            (json!({"X-Route": 1}), "models.http/private.headers.X-Route"),
        ] {
            let error = parse_global_config(&model(headers)).expect_err(field);
            assert_eq!(
                error.message(),
                format!("Invalid global config field: {field}")
            );
        }
    }

    #[test]
    fn http_headers_apply_only_to_the_configured_endpoint() {
        const A: &str = "http://127.0.0.1:8080/v1";
        const B: &str = "http://127.0.0.1:9090/v1";
        let config = |endpoint: &str, route: &str| {
            json!({"version": 1, "models": {"http/private": {
                "endpoint": endpoint,
                "model": "private-embedding",
                "dimension": 3,
                "maxInputTokens": 512,
                "auth": "none",
                "headers": {"X-Route": route}
            }}})
        };
        let saved = http_model(&config(A, "route-a"), "http/private")
            .expect("HTTP model")
            .expect("HTTP model options");
        let route = |config: &Value, saved, endpoint, rebuild| {
            resolve_http_model(config, "http/private", saved, endpoint, rebuild)
                .expect("resolve")
                .expect("HTTP definition")
                .headers
                .header_map()
                .get("x-route")
                .map(|value| value.to_str().expect("header value").to_owned())
        };

        // The index still points to A after the alias moved to B.
        let moved = config(B, "route-b");
        assert_eq!(route(&moved, Some(&saved), None, false), None);
        assert_eq!(
            route(&moved, Some(&saved), None, true).as_deref(),
            Some("route-b")
        );
        // A one-off endpoint is not the configured one on a new build or a rebuild.
        let current = config(A, "route-a");
        assert_eq!(route(&current, None, Some(B), false), None);
        assert_eq!(route(&current, Some(&saved), Some(B), true), None);
        // Rotation on the same endpoint applies, whichever form the URL is written in.
        let rotated = config(&format!("{A}/embeddings"), "route-a2");
        assert_eq!(
            route(&rotated, Some(&saved), None, false).as_deref(),
            Some("route-a2")
        );
    }

    #[test]
    fn endpoint_updates_do_not_carry_headers_to_another_service() {
        let root = tempfile::tempdir().expect("temporary directory");
        let path = root.path().join("config.json");
        let mut config = json!({"version": 1, "models": {"http/private": {
            "endpoint": "http://127.0.0.1:8080/v1",
            "model": "private-embedding",
            "dimension": 3,
            "maxInputTokens": 512,
            "auth": "none",
            "headers": {"X-API-Key": "header-secret"}
        }}});
        let write = |config: &Value| {
            fs::write(&path, serde_json::to_vec(config).expect("json")).expect("write config");
        };
        let set_endpoint = |endpoint: &str| {
            update_at(
                &path,
                json!({"models": {"http/private": {"endpoint": endpoint}}}),
            )
        };
        write(&config);
        let before = fs::read(&path).expect("config");
        let error = set_endpoint("http://127.0.0.1:9090/v1").expect_err("different service");
        assert_eq!(error.code(), EngineError::INVALID_ARGUMENT);
        assert!(error.message().contains("models.http/private.headers"));
        assert!(!error.message().contains("header-secret"));
        assert_eq!(fs::read(&path).expect("unchanged config"), before);

        // Another spelling of the same endpoint keeps the headers.
        set_endpoint("http://127.0.0.1:8080/v1/embeddings").expect("same service");
        assert_eq!(
            read_at(&path).expect("config")["models"]["http/private"]["headers"],
            json!({"X-API-Key": "header-secret"})
        );

        config["models"]["http/private"]["headers"] = json!({});
        write(&config);
        set_endpoint("http://127.0.0.1:9090/v1").expect("no headers to carry over");
    }

    #[test]
    fn http_saved_endpoint_requires_rebuild_to_change() {
        let saved: ModelConfig = serde_json::from_value(json!({
            "endpoint": "http://localhost:8080/v1",
            "http": {"model": "private-embedding", "dimension": 3,
                     "maxInputTokens": 512, "auth": "none"}
        }))
        .expect("saved definition");
        let global = json!({});
        let resolve = |endpoint, rebuild| {
            resolve_http_model(
                &global,
                "http/private",
                Some(&saved),
                Some(endpoint),
                rebuild,
            )
        };
        let canonical = "http://localhost:8080/v1/embeddings";
        assert_eq!(
            resolve(canonical, false)
                .expect("equivalent endpoint")
                .expect("HTTP definition")
                .endpoint
                .as_deref(),
            Some(canonical)
        );
        let changed = "http://localhost:9090/v1/embeddings";
        let error = resolve(changed, false).expect_err("cannot mix endpoints");
        assert_eq!(
            error.message(),
            "Changing the HTTP embedding endpoint for http/private requires an index rebuild"
        );
        assert_eq!(
            resolve(changed, true)
                .expect("explicit rebuild")
                .expect("HTTP definition")
                .endpoint
                .as_deref(),
            Some(changed)
        );
    }

    #[test]
    fn http_descriptor_rejects_invalid_limits_auth_and_credentials() {
        let base = json!({"version": 1, "models": {"http/private": {
            "endpoint": "https://example.test/v1",
            "model": "private-embedding",
            "dimension": 3,
            "maxInputTokens": 512,
            "auth": "none"
        }}});
        let nested = json!({"version": 1, "models": {"http/private": {
            "endpoint": "https://example.test/v1",
            "http": {"model": "private-embedding", "dimension": 3,
                     "maxInputTokens": 512, "auth": "none"}
        }}});
        assert!(
            parse_global_config(&nested)
                .expect_err("nested http object must be rejected")
                .message()
                .contains("models.http/private.http")
        );
        for (field, value) in [
            ("dimension", json!(0)),
            ("maxInputTokens", json!(0)),
            ("maxBatchSize", json!(0)),
            ("timeoutMs", json!(0)),
            ("model", json!("   ")),
            ("auth", json!("basic")),
            ("metric", json!("unknown")),
            ("device", json!("cpu")),
            ("http", json!({})),
            ("apiKey", json!("private-token")),
            ("apiKeyEnv", json!("PRIVATE_TOKEN")),
        ] {
            let mut invalid = base.clone();
            invalid["models"]["http/private"][field] = value;
            let error = parse_global_config(&invalid).expect_err(field);
            assert!(!error.to_string().contains("private-token"));
        }
        for (reference, field, value) in [
            ("qwen/model", "model", json!("served")),
            ("qwen/model", "http", json!({})),
            ("local/model", "auth", json!("none")),
        ] {
            let invalid = json!({"version": 1, "models": {reference: {field: value}}});
            assert!(
                parse_global_config(&invalid)
                    .expect_err(reference)
                    .message()
                    .contains(&format!("models.{reference}.{field}"))
            );
        }
        let mut missing_auth = base.clone();
        missing_auth["models"]["http/private"]
            .as_object_mut()
            .expect("valid test fixture")
            .remove("auth");
        assert!(parse_global_config(&missing_auth).is_err());
        for endpoint in [
            "https://user:private-token@example.test/v1",
            "https://example.test/v1?api_key=private-token",
            "https://example.test/v1#private-token",
        ] {
            let mut invalid = base.clone();
            invalid["models"]["http/private"]["endpoint"] = json!(endpoint);
            let error = parse_global_config(&invalid).expect_err("endpoint credentials");
            assert!(!error.to_string().contains("private-token"));
        }
        let mut bearer = base.clone();
        bearer["models"]["http/private"]["auth"] = json!("bearer");
        assert!(parse_global_config(&bearer).is_ok());
        for name in [
            "",
            "Bearer private-token",
            "1TOKEN",
            "$TOKEN",
            "TOKEN=private-token",
        ] {
            bearer["models"]["http/private"]["apiKeyEnv"] = json!(name);
            assert!(parse_global_config(&bearer).is_err());
        }
        bearer["models"]["http/private"]["apiKeyEnv"] = json!("PRIVATE_TOKEN");
        assert!(parse_global_config(&bearer).is_ok());
        bearer["models"]["http/private"]["singleInput"] = json!(true);
        bearer["models"]["http/private"]["maxBatchSize"] = json!(2);
        assert!(parse_global_config(&bearer).is_err());
    }

    #[test]
    fn model_cache_skips_unusable_workspace_preferences() {
        const CHILD: &str = "ZG_TEST_MODEL_CACHE_RESOLUTION";
        if std::env::var_os(CHILD).is_none() {
            for environment in [None, Some("environment-models")] {
                let mut command =
                    std::process::Command::new(std::env::current_exe().expect("test executable"));
                command
                    .args([
                        "--exact",
                        "config::tests::model_cache_skips_unusable_workspace_preferences",
                    ])
                    .env(CHILD, "1")
                    .env_remove("ZVEC_GREP_MODEL_CACHE");
                if let Some(environment) = environment {
                    command.env("ZVEC_GREP_MODEL_CACHE", environment);
                }
                let output = command.output().expect("isolated cache resolution test");
                assert!(
                    output.status.success(),
                    "{}\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                );
                assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            }
            return;
        }

        let directory = tempfile::tempdir().expect("cache preferences");
        let existing = directory.path().join("existing");
        fs::create_dir(&existing).expect("empty saved cache");
        let file = directory.path().join("file");
        fs::write(&file, b"not a directory").expect("invalid saved cache");
        let missing = directory.path().join("missing");
        let global = directory.path().join("global");
        let explicit = directory.path().join("explicit");
        let config = json!({"defaults": {"modelCacheDir": global}});
        let environment = std::env::var_os("ZVEC_GREP_MODEL_CACHE").map(PathBuf::from);

        assert_eq!(
            model_cache(&config, Some(explicit.clone()), Some(existing.clone())),
            Some(explicit.clone())
        );
        assert_eq!(
            model_cache(&config, None, Some(existing.clone())),
            environment.clone().or(Some(existing.clone()))
        );
        for saved in [
            missing.clone(),
            file.clone(),
            PathBuf::from("relative-models"),
        ] {
            assert_eq!(
                model_cache(&config, None, Some(saved.clone())),
                environment.clone().or(Some(global.clone()))
            );
            assert_eq!(model_cache(&json!({}), None, Some(saved)), environment);
        }
        assert!(!explicit.exists());
        assert!(!global.exists());
        assert!(!missing.exists());
        assert_eq!(fs::read(&file).expect("saved file"), b"not a directory");
        assert_eq!(fs::read_dir(existing).expect("saved cache").count(), 0);
    }

    #[test]
    fn cuda_release_defaults_to_automatic_device_selection() {
        let expected = if cfg!(all(
            feature = "cuda",
            any(target_os = "linux", target_os = "windows"),
            target_arch = "x86_64"
        )) {
            Some(Device::Auto)
        } else {
            None
        };
        assert_eq!(default_runtime_device(), expected);
    }

    #[test]
    fn defaults_accept_only_current_single_model_settings() {
        let directory = tempfile::tempdir().expect("config directory");
        let path = directory.path().join("config.json");
        for defaults in [
            json!({"unknownDefault": "value"}),
            json!({"embeddingRoutes": {"text": "one", "image": "two"}}),
            json!({"embedding": ["one", "two"]}),
        ] {
            fs::write(
                &path,
                serde_json::to_vec(&json!({"version":1,"defaults":defaults})).expect("json"),
            )
            .expect("configuration");
            assert!(read_at(&path).is_err());
        }
        fs::write(
            &path,
            serde_json::to_vec(&json!({
                "version":1,"defaults":{"embedding":"local/test", "modelCacheDir":"cache"}
            }))
            .expect("json"),
        )
        .expect("configuration");
        read_at(&path).expect("single model defaults");
    }

    #[test]
    fn global_config_rejects_invalid_nested_fields() {
        let invalid = [
            (json!({"version": 1, "unknown": true}), "config.unknown"),
            (
                json!({"version": 1, "defaults": {"embedding": null}}),
                "defaults.embedding",
            ),
            (
                json!({"version": 1, "defaults": {"modelCacheDir": "  "}}),
                "defaults.modelCacheDir",
            ),
            (json!({"version": 1, "providers": []}), "providers"),
            (
                json!({"version": 1, "providers": {"Qwen": {}}}),
                "providers.Qwen",
            ),
            (
                json!({"version": 1, "providers": {"qwen": null}}),
                "providers.qwen",
            ),
            (
                json!({"version": 1, "providers": {"qwen": {"apiKey": "  "}}}),
                "providers.qwen.apiKey",
            ),
            (
                json!({"version": 1, "providers": {"qwen": {"apiKey": 12345}}}),
                "providers.qwen.apiKey",
            ),
            (
                json!({"version": 1, "providers": {"qwen": {"secret": true}}}),
                "providers.qwen.secret",
            ),
        ];
        assert_invalid_configs(&invalid);
    }

    #[test]
    fn global_config_rejects_invalid_models() {
        let invalid = [
            (json!({"version": 1, "models": []}), "models"),
            (
                json!({"version": 1, "models": {"bad/reference/extra": {}}}),
                "models.bad/reference/extra",
            ),
            (
                json!({"version": 1, "models": {"qwen/model": null}}),
                "models.qwen/model",
            ),
            (
                json!({"version": 1, "models": {"qwen/model": {"unknown": true}}}),
                "models.qwen/model.unknown",
            ),
            (
                json!({"version": 1, "models": {"qwen/model": {"endpoint": "  "}}}),
                "models.qwen/model.endpoint",
            ),
            (
                json!({"version": 1, "models": {"qwen/model": {"endpoint": "ftp://example.test"}}}),
                "models.qwen/model.endpoint",
            ),
            (
                json!({"version": 1, "models": {"qwen/model": {"device": "cpu"}}}),
                "models.qwen/model.device",
            ),
            (
                json!({"version": 1, "models": {"local/model": {"endpoint": "https://example.test"}}}),
                "models.local/model.endpoint",
            ),
            (
                json!({"version": 1, "models": {"local/model": {"device": "gpu"}}}),
                "models.local/model.device",
            ),
        ];
        assert_invalid_configs(&invalid);
    }

    #[test]
    fn global_config_rejects_invalid_client_fields() {
        let invalid = [
            (json!({"version": 1, "client": []}), "client"),
            (
                json!({"version": 1, "client": {"mode": "invalid"}}),
                "client.mode",
            ),
            (
                json!({"version": 1, "client": {"serverUrl": null}}),
                "client.serverUrl",
            ),
            (
                json!({"version": 1, "client": {"serverUrl": "  "}}),
                "client.serverUrl",
            ),
            (
                json!({"version": 1, "client": {"unknown": true}}),
                "client.unknown",
            ),
        ];
        assert_invalid_configs(&invalid);
    }

    #[test]
    fn global_config_rejects_invalid_server_fields() {
        let invalid = [
            (json!({"version": 1, "server": []}), "server"),
            (
                json!({"version": 1, "server": {"host": "  "}}),
                "server.host",
            ),
            (json!({"version": 1, "server": {"port": 0}}), "server.port"),
            (json!({"version": 1, "server": {"port": -1}}), "server.port"),
            (
                json!({"version": 1, "server": {"port": 1.5}}),
                "server.port",
            ),
            (
                json!({"version": 1, "server": {"port": 65_536}}),
                "server.port",
            ),
            (
                json!({"version": 1, "server": {"port": "8123"}}),
                "server.port",
            ),
            (
                json!({"version": 1, "server": {"port": null}}),
                "server.port",
            ),
            (
                json!({"version": 1, "server": {"unknown": true}}),
                "server.unknown",
            ),
        ];
        assert_invalid_configs(&invalid);
    }

    fn assert_invalid_configs(invalid: &[(Value, &str)]) {
        for (value, field) in invalid {
            let error = parse_global_config(value).expect_err(field);
            assert!(
                error.message().contains(field),
                "{field}: {}",
                error.message()
            );
            assert!(!error.message().contains("12345"));
        }
    }

    #[test]
    fn global_config_normalizes_strings_and_omits_empty_sections() {
        let value = parse_global_config(&json!({
            "version": 1.0,
            "defaults": {"embedding": " local/model ", "modelCacheDir": " cache "},
            "providers": {"qwen": {"apiKey": " secret "}, "unused": {}},
            "models": {
                "qwen/model": {"endpoint": " https://example.test/embeddings "},
                "local/model": {"device": "cpu"},
                "local/empty": {}
            },
            "client": {"mode": "server", "serverUrl": " custom-url "},
            "server": {"host": " ::1 ", "port": 8123.0},
            "log": {}
        }))
        .expect("valid global config");
        assert_eq!(
            value,
            json!({
                "version": 1,
                "defaults": {"embedding": "local/model", "modelCacheDir": "cache"},
                "providers": {"qwen": {"apiKey": "secret"}},
                "models": {
                    "qwen/model": {"endpoint": "https://example.test/embeddings"},
                    "local/model": {"device": "cpu"}
                },
                "client": {"mode": "server", "serverUrl": "custom-url"},
                "server": {"host": "::1", "port": 8123}
            })
        );
        assert_eq!(listen_from_config(&value).expect("listen"), "[::1]:8123");
        assert_eq!(server_url_from_config(&value).expect("url"), "custom-url");
    }

    #[test]
    fn configured_server_url_uses_listen_when_client_url_is_absent() {
        let defaults = parse_global_config(&json!({"version": 1})).expect("default config");
        assert_eq!(
            listen_from_config(&defaults).expect("listen"),
            "127.0.0.1:7999"
        );
        assert_eq!(
            server_url_from_config(&defaults).expect("url"),
            "http://127.0.0.1:7999/mcp"
        );

        let ipv6 =
            parse_global_config(&json!({"version": 1, "server": {"host": "::1", "port": 8123}}))
                .expect("IPv6 config");
        assert_eq!(
            server_url_from_config(&ipv6).expect("url"),
            "http://[::1]:8123/mcp"
        );

        let bracketed =
            parse_global_config(&json!({"version": 1, "server": {"host": "[::1]", "port": 8123}}))
                .expect("bracketed IPv6 config");
        assert_eq!(
            listen_from_config(&bracketed).expect("bracketed listen"),
            "[::1]:8123"
        );
        assert_eq!(
            server_url_from_config(&bracketed).expect("bracketed URL"),
            "http://[::1]:8123/mcp"
        );

        let localhost = parse_global_config(
            &json!({"version": 1, "server": {"host": "LOCALHOST", "port": 8124}}),
        )
        .expect("localhost config");
        assert_eq!(
            listen_from_config(&localhost).expect("listen"),
            "localhost:8124"
        );

        let invalid = parse_global_config(&json!({"version": 1, "server": {"host": "0.0.0.0"}}))
            .expect("host passes schema validation");
        assert!(listen_from_config(&invalid).is_err());
        let explicit_url = parse_global_config(&json!({"version": 1, "client": {"serverUrl": "http://server.test/mcp"}, "server": {"host": "0.0.0.0"}}))
            .expect("client URL config");
        assert_eq!(
            server_url_from_config(&explicit_url).expect("client URL"),
            "http://server.test/mcp"
        );
    }

    #[test]
    fn daemon_log_settings_match_the_global_config_contract() {
        let directory = tempfile::tempdir().expect("config directory");
        let path = directory.path().join("config.json");
        for log in [
            json!({"maxBytes": 0}),
            json!({"keep": -1}),
            json!({"keep": 9_007_199_254_740_992_u64}),
            json!({"level": "trace"}),
            json!({"unknown": true}),
        ] {
            fs::write(
                &path,
                serde_json::to_vec(&json!({"version": 1, "log": log})).expect("json"),
            )
            .expect("configuration");
            assert!(read_at(&path).is_err());
        }
        fs::write(
            &path,
            br#"{"version":1,"log":{"maxBytes":1024,"keep":0,"level":"debug"}}"#,
        )
        .expect("configuration");
        assert!(read_at(&path).is_ok());
        fs::write(&path, br#"{"version":1,"log":{"maxBytes":1.0,"keep":0e0}}"#)
            .expect("configuration");
        assert_eq!(
            read_at(&path).expect("integral numbers")["log"]["maxBytes"],
            1
        );
    }

    #[test]
    fn config_directory_requires_an_existing_outer_directory() {
        let root = tempfile::tempdir().expect("temporary directory");
        let outer = root.path().join("missing");
        let directory = outer.join("settings");
        let path = directory.join("config.json");
        let error = update_at(&path, json!({"client":{"mode":"direct"}}))
            .expect_err("outer directory must already exist");
        assert_eq!(error.code(), EngineError::NOT_FOUND);
        assert!(error.message().contains("config directory"));
        assert!(!outer.exists());

        fs::create_dir(&outer).expect("user prepares outer directory");
        fs::write(&directory, b"existing file").expect("conflicting file");
        assert!(update_at(&path, json!({})).is_err());
        assert_eq!(
            fs::read(&directory).expect("unchanged file"),
            b"existing file"
        );

        fs::remove_file(&directory).expect("remove conflict");
        update_at(&path, json!({"client":{"mode":"direct"}})).expect("retry config update");
        assert_eq!(read_at(&path).expect("config")["client"]["mode"], "direct");
    }

    #[test]
    fn updates_preserve_other_settings_and_do_not_erase_model_fields() {
        let root = tempfile::tempdir().expect("temporary directory");
        let path = root.path().join("config.json");
        update_at(
            &path,
            json!({"client":{"mode":"direct"},"models":{"local/test":{"device":"cpu"}}}),
        )
        .expect("first update");
        update_at(&path, json!({"defaults":{"embedding":"local/test"}})).expect("second update");
        let value = read_at(&path).expect("read");
        assert_eq!(value["client"]["mode"], "direct");
        assert_eq!(value["models"]["local/test"]["device"], "cpu");
        assert_eq!(value["defaults"]["embedding"], "local/test");
    }

    #[cfg(unix)]
    #[test]
    fn config_permissions_are_private_on_creation_and_preserved_on_update() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().expect("temporary directory");
        let directory = root.path().join("settings");
        let path = directory.join("config.json");
        update_at(&path, json!({"client":{"mode":"direct"}})).expect("initial config");
        assert_eq!(
            fs::metadata(&directory)
                .expect("directory metadata")
                .permissions()
                .mode()
                & 0o077,
            0
        );
        assert_eq!(
            fs::metadata(&path)
                .expect("config metadata")
                .permissions()
                .mode()
                & 0o077,
            0
        );

        fs::set_permissions(&directory, fs::Permissions::from_mode(0o750))
            .expect("custom directory permissions");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640))
            .expect("custom config permissions");
        update_at(&path, json!({"defaults":{"embedding":"local/test"}}))
            .expect("update existing config");

        assert_eq!(
            fs::metadata(&directory)
                .expect("directory metadata")
                .permissions()
                .mode()
                & 0o777,
            0o750
        );
        assert_eq!(
            fs::metadata(&path)
                .expect("config metadata")
                .permissions()
                .mode()
                & 0o777,
            0o640
        );
        let value = read_at(&path).expect("updated config");
        assert_eq!(value["client"]["mode"], "direct");
        assert_eq!(value["defaults"]["embedding"], "local/test");
    }
}
