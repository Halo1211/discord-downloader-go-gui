//! Port of the Go `gui_config.go` settings-editor endpoint (`/api/config`).
//!
//! Behaviour mirrors the Go source:
//! * `GET` returns the full configuration as JSON with every field present
//!   (including ones serde would skip with `skip_serializing_if`, exactly
//!   like Go's reflection-based `guiCompleteJSONValue`), credential secrets
//!   blanked out, a `secretFields` map reporting which secrets are
//!   configured, and a type template for optional/nested objects (Go
//!   `guiTemplateJSONValue`).
//! * `POST` decodes `{config: {...}}` with unknown fields rejected (top
//!   level and inside the config object), keeps the stored secrets when the
//!   submitted secret fields are blank or still hold a placeholder,
//!   validates the numeric ranges and the loopback GUI address, then backs
//!   up and atomically replaces the settings file (YAML when the explicit
//!   settings format is YAML or the settings path ends in `.yaml`/`.yml`,
//!   tab-indented JSON otherwise).
//! * Responses keep the Go JSON shapes and error wording; errors are
//!   `{"ok":false,"error":"..."}` via [`crate::gui::error_response`].
//!
//! The complete/template values are computed from three sentinel-filled
//! template instances (see `TemplateMode`): serialising the same builder
//! with every `Option` set, unset, or expanded for nested structs lets the
//! completion walk tell a missing optional field (`null`, like a nil Go
//! pointer) apart from a missing plain field (its zero value).

use std::collections::HashMap;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use axum::body::to_bytes;
use axum::extract::Request;
use axum::http::{Method, StatusCode};
use axum::response::Response;
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::config::{AdminChannel, Config, Credentials, Source, SourceFilters, SourceLog};

/// Mirrors `guiConfigBodyLimit` in the Go source (4 MiB).
pub const GUI_CONFIG_BODY_LIMIT: usize = 4 << 20;

/// BUGFIX(config review): read the settings file under the one shared
/// settings-file lock (`crate::config::lock_config_file`, Go's
/// `configFileMu`), matching the runtime-start handler. Synchronous:
/// the guard is dropped before this returns, never held across `.await`.
pub(crate) fn read_configuration_locked() -> Result<Config> {
    let _guard = crate::config::lock_config_file();
    read_configuration()
}

// ---------------------------------------------------------------------
// Handler
// ---------------------------------------------------------------------

/// `/api/config` endpoint (GET the redacted editor document, POST save).
/// Mirrors Go `guiConfigHandler`, token check first.
pub async fn handle(req: Request) -> Response {
    if !crate::gui::gui_authorized(req.headers()) {
        return crate::gui::error_response(StatusCode::FORBIDDEN, "invalid GUI request token");
    }
    // No lock is taken here: the POST body is read (`.await`) before the
    // synchronous save section locks, and the GET path locks only around
    // its synchronous file read. See `post_response`/`get_response`.
    match *req.method() {
        Method::GET => get_response(),
        Method::POST => post_response(req).await,
        _ => crate::gui::method_not_allowed("GET, POST"),
    }
}

fn get_response() -> Response {
    // Synchronous read section under the shared lock; the owned candidate
    // and its path are then processed after the guard is dropped.
    let read = {
        let _guard = crate::config::lock_config_file();
        match read_configuration() {
            Ok(candidate) => Ok((candidate, absolute_display(&settings_path()))),
            Err(err) => Err(err),
        }
    };
    let (mut candidate, file) = match read {
        Ok(read) => read,
        Err(err) => {
            return crate::gui::error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string());
        }
    };
    let secret_fields = redact_configuration_secrets(&mut candidate);
    let shapes = template_shapes();
    let config_value = match complete_config_value(&candidate, &shapes) {
        Ok(value) => value,
        Err(err) => {
            return crate::gui::error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("encode settings: {err}"),
            );
        }
    };
    crate::gui::json_response(
        StatusCode::OK,
        &serde_json::json!({
            "config": config_value,
            "templates": template_value(&shapes.some),
            "secretFields": secret_fields,
            "file": file,
            "restartRequired": true,
            "startAppliesRuntime": crate::gui::get_gui_runtime_state() == "waiting",
        }),
    )
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
// BUGFIX(final #26): rejects unknown fields in POST body, mirroring Go's
/// `json.Decoder.DisallowUnknownFields()`. Uses `#[serde(deny_unknown_fields)]`
/// on the save request struct + recursive `check_unknown_fields` validator.
struct GuiConfigSaveRequest {
    config: Option<Value>,
}

async fn post_response(req: Request) -> Response {
    let (_, body) = req.into_parts();
    let bytes = match to_bytes(body, GUI_CONFIG_BODY_LIMIT + 1).await {
        Ok(bytes) => bytes,
        Err(err) => {
            return crate::gui::error_response(
                StatusCode::BAD_REQUEST,
                &format!("invalid settings request: failed to read body: {err}"),
            );
        }
    };
    if bytes.len() > GUI_CONFIG_BODY_LIMIT {
        return crate::gui::error_response(
            StatusCode::BAD_REQUEST,
            &format!("invalid settings request: body exceeds {GUI_CONFIG_BODY_LIMIT} bytes"),
        );
    }
    let request: GuiConfigSaveRequest = match decode_save_request(&bytes) {
        Ok(request) => request,
        Err(message) => return crate::gui::error_response(StatusCode::BAD_REQUEST, &message),
    };
    let Some(config_value) = request.config.filter(|value| !value.is_null()) else {
        return crate::gui::error_response(StatusCode::BAD_REQUEST, "settings payload is empty");
    };

    let shapes = template_shapes();
    save_configuration_locked(config_value, &shapes)
}

/// Synchronous save section (the POST body has already been read, so no
/// lock is ever held across `.await`). The shared settings-file lock
/// covers the whole read-current/preserve/validate/encode/replace
/// sequence so no load, read, or other replace can interleave with it.
fn save_configuration_locked(config_value: Value, shapes: &TemplateShapes) -> Response {
    let _guard = crate::config::lock_config_file();
    let mut candidate = match decode_candidate(config_value, &shapes.some) {
        Ok(candidate) => candidate,
        Err(message) => return crate::gui::error_response(StatusCode::BAD_REQUEST, &message),
    };
    // Raw read: the shared lock is already held by this section.
    let current = match read_configuration() {
        Ok(current) => current,
        Err(err) => {
            return crate::gui::error_response(StatusCode::INTERNAL_SERVER_ERROR, &err.to_string());
        }
    };
    preserve_configuration_secrets(&mut candidate, &current);
    if let Err(message) = validate_configuration(&candidate) {
        return crate::gui::error_response(StatusCode::BAD_REQUEST, &message);
    }
    let encoded = match encode_configuration(&candidate) {
        Ok(encoded) => encoded,
        Err(err) => {
            return crate::gui::error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("encode settings: {err}"),
            );
        }
    };
    let backup = match atomic_write_configuration(&crate::config::config_file_path(), &encoded) {
        Ok(backup) => backup,
        Err(err) => {
            return crate::gui::error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("save settings: {err}"),
            );
        }
    };
    let start_applies_runtime = crate::gui::get_gui_runtime_state() == "waiting";
    if start_applies_runtime {
        crate::gui::set_gui_startup_issue(
            "settings saved; Start loads runtime settings, while GUI launch options require a restart",
        );
    } else {
        crate::gui::set_gui_startup_issue(
            "settings saved; restart the application to apply every option",
        );
    }
    crate::gui::json_response(
        StatusCode::OK,
        &serde_json::json!({
            "ok": true,
            "backup": backup,
            "restartRequired": true,
            "startAppliesRuntime": start_applies_runtime,
        }),
    )
}

/// Decode the POST body with the Go decoder rules: exactly one JSON value,
/// unknown top-level fields rejected (serde attribute above).
/// BUGFIX(config review): known fields match case-insensitively like Go's
/// `encoding/json` (`CONFIG`, `Config`, ...), via the shared
/// `CaseInsensitiveValue` adapter also used for settings files; unknown
/// fields are still rejected by `deny_unknown_fields`.
fn decode_save_request(bytes: &[u8]) -> std::result::Result<GuiConfigSaveRequest, String> {
    let mut decoder = serde_json::Deserializer::from_slice(bytes);
    let value = Value::deserialize(&mut decoder)
        .map_err(|err| format!("invalid settings request: {err}"))?;
    match Value::deserialize(&mut decoder) {
        Ok(_) => {
            return Err(
                "invalid settings request: multiple JSON values are not allowed".to_string(),
            );
        }
        Err(err) if err.is_eof() => {}
        Err(err) => return Err(format!("invalid settings request: {err}")),
    }
    GuiConfigSaveRequest::deserialize(crate::config::CaseInsensitiveValue(value))
        .map_err(|err| format!("invalid settings request: {err}"))
}

/// Decode the submitted config object: unknown fields rejected, known
/// fields matched case-insensitively (Go `encoding/json` semantics), and
/// missing fields keep the defaults, exactly like decoding into Go's
/// `defaultConfiguration()` candidate.
fn decode_candidate(config_value: Value, shape: &Value) -> std::result::Result<Config, String> {
    check_unknown_fields(&config_value, shape)
        .map_err(|message| format!("invalid setting value: {message}"))?;
    Config::deserialize(crate::config::CaseInsensitiveValue(config_value))
        .map_err(|err| format!("invalid setting value: {err}"))
}

// ---------------------------------------------------------------------
// Reading / encoding the settings file
// ---------------------------------------------------------------------

fn settings_path() -> PathBuf {
    crate::config::config_file_path()
}

fn absolute_display(path: &Path) -> String {
    std::path::absolute(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

fn path_extension_lower(path: &Path) -> String {
    path.extension()
        .map(|ext| ext.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

/// Shared settings-format predicate for reading and writing (BUGFIX):
/// YAML when the loaded config state explicitly selects YAML, or when
/// the settings path ends in `.yaml`/`.yml`.
fn settings_is_yaml(explicit_yaml: bool, path: &Path) -> bool {
    explicit_yaml || matches!(path_extension_lower(path).as_str(), "yaml" | "yml")
}

/// Mirrors Go `guiReadConfiguration`: defaults when the file is absent,
/// legacy-backslash fallback parsing, then pointer normalisation.
/// Callers must hold the shared settings-file lock (standalone reads go
/// through [`read_configuration_locked`]).
pub(crate) fn read_configuration() -> Result<Config> {
    let path = settings_path();
    if path.to_string_lossy().trim().is_empty() {
        return Ok(Config::default());
    }
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Config::default());
        }
        Err(err) => return Err(anyhow!("read settings: {err}")),
    };
    let state = crate::config::config_file_state();
    let extension = path_extension_lower(&path);
    let yaml = settings_is_yaml(state.yaml, &path);
    let jsonc = state.jsonc || extension == "jsonc";
    let content = String::from_utf8_lossy(&bytes).into_owned();
    let (mut candidate, _used, result) =
        crate::config::decode_configuration_with_legacy_fallback(&content, yaml, jsonc);
    result.map_err(|err| anyhow!("parse settings for editor: {err}"))?;
    crate::config::normalize_loaded_configuration(&mut candidate);
    Ok(candidate)
}

/// Mirrors Go `guiEncodeConfiguration`, sharing the read-side YAML
/// predicate so an explicitly YAML-format file is never rewritten as JSON.
fn encode_configuration(candidate: &Config) -> Result<Vec<u8>> {
    let state = crate::config::config_file_state();
    if settings_is_yaml(state.yaml, &settings_path()) {
        Ok(serde_yaml::to_string(candidate)?.into_bytes())
    } else {
        Ok(crate::config::to_json_pretty_tabs(candidate)?.into_bytes())
    }
}

// ---------------------------------------------------------------------
// Secrets (mirrors Go guiRedactConfigurationSecrets /
// guiPreserveConfigurationSecrets)
// ---------------------------------------------------------------------

fn redact_configuration_secrets(candidate: &mut Config) -> HashMap<String, bool> {
    use crate::config::{PLACEHOLDER_EMAIL, PLACEHOLDER_PASSWORD, PLACEHOLDER_TOKEN};

    let mut configured: HashMap<String, bool> = HashMap::new();
    let credentials = &mut candidate.credentials;
    let mut redact = |path: &str, value: &mut String, placeholders: &[&str]| {
        let trimmed = value.trim();
        let is_placeholder = placeholders
            .iter()
            .any(|placeholder| trimmed == *placeholder)
            || trimmed.starts_with("REPLACE_WITH_");
        configured.insert(path.to_string(), !trimmed.is_empty() && !is_placeholder);
        *value = String::new();
    };
    redact(
        "credentials.token",
        &mut credentials.token,
        &[PLACEHOLDER_TOKEN],
    );
    redact(
        "credentials.email",
        &mut credentials.email,
        &[PLACEHOLDER_EMAIL],
    );
    redact(
        "credentials.password",
        &mut credentials.password,
        &[PLACEHOLDER_PASSWORD],
    );
    redact(
        "credentials.twitterPassword",
        &mut credentials.twitter_password,
        &[],
    );
    redact("credentials.twitter2FA", &mut credentials.twitter_2fa, &[]);
    redact(
        "credentials.twitterAuthToken",
        &mut credentials.twitter_auth_token,
        &[],
    );
    redact("credentials.twitterCT0", &mut credentials.twitter_ct0, &[]);
    redact(
        "credentials.twitterProxy",
        &mut credentials.twitter_proxy,
        &[],
    );
    redact(
        "credentials.instagramPassword",
        &mut credentials.instagram_password,
        &[],
    );
    redact(
        "credentials.instagramProxy",
        &mut credentials.instagram_proxy,
        &[],
    );
    redact(
        "credentials.flickrApiKey",
        &mut credentials.flickr_api_key,
        &[],
    );
    match credentials.instagram_totp.take() {
        Some(totp) => {
            configured.insert(
                "credentials.instagramTOTP".to_string(),
                !totp.trim().is_empty(),
            );
        }
        None => {
            configured.insert("credentials.instagramTOTP".to_string(), false);
        }
    }
    configured
}

fn preserve_configuration_secrets(candidate: &mut Config, current: &Config) {
    // Go checks every placeholder against every secret field: a submitted
    // value that is blank or still a placeholder keeps the stored secret.
    fn preserve(value: &mut String, old: &str) {
        use crate::config::{PLACEHOLDER_EMAIL, PLACEHOLDER_PASSWORD, PLACEHOLDER_TOKEN};

        let trimmed = value.trim();
        if (trimmed.is_empty()
            || trimmed == PLACEHOLDER_TOKEN
            || trimmed == PLACEHOLDER_EMAIL
            || trimmed == PLACEHOLDER_PASSWORD)
            && !old.trim().is_empty()
        {
            *value = old.to_string();
        }
    }

    preserve(&mut candidate.credentials.token, &current.credentials.token);
    preserve(&mut candidate.credentials.email, &current.credentials.email);
    preserve(
        &mut candidate.credentials.password,
        &current.credentials.password,
    );
    preserve(
        &mut candidate.credentials.twitter_password,
        &current.credentials.twitter_password,
    );
    preserve(
        &mut candidate.credentials.twitter_2fa,
        &current.credentials.twitter_2fa,
    );
    preserve(
        &mut candidate.credentials.twitter_auth_token,
        &current.credentials.twitter_auth_token,
    );
    preserve(
        &mut candidate.credentials.twitter_ct0,
        &current.credentials.twitter_ct0,
    );
    preserve(
        &mut candidate.credentials.twitter_proxy,
        &current.credentials.twitter_proxy,
    );
    preserve(
        &mut candidate.credentials.instagram_password,
        &current.credentials.instagram_password,
    );
    preserve(
        &mut candidate.credentials.instagram_proxy,
        &current.credentials.instagram_proxy,
    );
    preserve(
        &mut candidate.credentials.flickr_api_key,
        &current.credentials.flickr_api_key,
    );
    let totp_blank = match &candidate.credentials.instagram_totp {
        None => true,
        Some(value) => value.trim().is_empty(),
    };
    if totp_blank && current.credentials.instagram_totp.is_some() {
        candidate.credentials.instagram_totp = current.credentials.instagram_totp.clone();
    }
}

// ---------------------------------------------------------------------
// Validation (mirrors Go guiValidateConfiguration, same wording)
// ---------------------------------------------------------------------

fn validate_configuration(candidate: &Config) -> std::result::Result<(), String> {
    use crate::config::{
        MAX_CONFIG_DOWNLOAD_QUEUE_SIZE, MAX_CONFIG_DOWNLOAD_RETRY, MAX_CONFIG_DOWNLOAD_WORKERS,
        MAX_CONFIG_HISTORY_DOWNLOAD_WORKER, MAX_CONFIG_HISTORY_JOBS,
    };

    if candidate.checkup_rate < 1
        || candidate.presence_refresh_rate < 1
        || candidate.connection_check_rate < 1
        || candidate.history_manager_rate < 1
    {
        return Err(
            "checkupRate, presenceRefreshRate, connectionCheckRate and historyManagerRate must be positive"
                .to_string(),
        );
    }
    if candidate.download_workers < 1 || candidate.download_workers > MAX_CONFIG_DOWNLOAD_WORKERS {
        return Err(format!(
            "downloadWorkers must be between 1 and {MAX_CONFIG_DOWNLOAD_WORKERS}"
        ));
    }
    if candidate.download_queue_size < candidate.download_workers
        || candidate.download_queue_size > MAX_CONFIG_DOWNLOAD_QUEUE_SIZE
    {
        return Err(format!(
            "downloadQueueSize must be between downloadWorkers and {MAX_CONFIG_DOWNLOAD_QUEUE_SIZE}"
        ));
    }
    if candidate.download_timeout < 10 || candidate.discord_timeout < 10 {
        return Err("downloadTimeout and discordTimeout must be at least 10 seconds".to_string());
    }
    if candidate.download_retry_max < 1
        || candidate.download_retry_max > MAX_CONFIG_DOWNLOAD_RETRY
        || candidate.download_max_file_size < 1
        || candidate.download_max_redirects < 0
    {
        return Err(format!(
            "download retry must be between 1 and {MAX_CONFIG_DOWNLOAD_RETRY}; size and redirect limits must be valid"
        ));
    }
    if candidate.history_max_jobs < 1
        || candidate.history_max_jobs > MAX_CONFIG_HISTORY_JOBS
        || candidate.history_download_workers < 1
        || candidate.history_download_workers > MAX_CONFIG_HISTORY_DOWNLOAD_WORKER
        || candidate.history_request_count < 1
        || candidate.history_request_count > 100
    {
        return Err(format!(
            "historyMaxJobs must be between 1 and {MAX_CONFIG_HISTORY_JOBS}, historyDownloadWorkers between 1 and {MAX_CONFIG_HISTORY_DOWNLOAD_WORKER}, and historyRequestCount between 1 and 100"
        ));
    }
    crate::gui::validate_local_gui_address(&candidate.gui_address)
        .map_err(|err| format!("guiAddress is invalid: {err}"))?;
    Ok(())
}

// ---------------------------------------------------------------------
// Atomic write with backup (mirrors Go guiAtomicWriteConfiguration)
// ---------------------------------------------------------------------

fn atomic_write_configuration(path: &Path, content: &[u8]) -> Result<String> {
    if path.to_string_lossy().trim().is_empty() {
        return Err(anyhow!("settings file path is empty"));
    }
    let abs_path = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let dir = abs_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("create settings directory {}", dir.display()))?;
    let file_name = abs_path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();

    // Stage the new content in a sibling temp file, fsynced before install.
    let mut temp = tempfile::Builder::new()
        .prefix(&format!(".{file_name}."))
        .suffix(".tmp")
        .tempfile_in(&dir)
        .with_context(|| format!("create temporary settings file in {}", dir.display()))?;
    temp.write_all(content)
        .context("write temporary settings file")?;
    temp.as_file()
        .sync_all()
        .context("sync temporary settings file")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))
            .context("restrict temporary settings file permissions")?;
    }
    // Close the handle (Windows cannot rename an open file) while keeping
    // the path on disk: `into_temp_path` leaves the path behind, and
    // forgetting the TempPath stops its drop from deleting it.
    let temp_path_handle = temp.into_temp_path();
    let temp_path = PathBuf::from(temp_path_handle.as_os_str());
    std::mem::forget(temp_path_handle);

    let outcome = install_staged_settings(&abs_path, &dir, &file_name, &temp_path);
    if outcome.is_err() {
        let _ = std::fs::remove_file(&temp_path);
    }
    outcome
}

fn install_staged_settings(
    abs_path: &Path,
    dir: &Path,
    file_name: &str,
    temp_path: &Path,
) -> Result<String> {
    let backup = PathBuf::from(format!("{}.bak", abs_path.display()));
    let target_metadata = std::fs::metadata(abs_path);
    let target_exists = match &target_metadata {
        Ok(_) => true,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => return Err(anyhow!("{err}")),
    };
    if !target_exists {
        // BUGFIX: an unrelated pre-existing ".bak" recovery copy is left
        // untouched, matching Go (it never reported or deleted one).
        std::fs::rename(temp_path, abs_path).context("install settings file")?;
        return Ok(String::new());
    }

    // Stage any existing backup aside so the previous backup can be
    // restored if installing the new file fails halfway.
    let mut staged_backup: Option<PathBuf> = None;
    match std::fs::metadata(&backup) {
        Ok(_) => {
            let stage = tempfile::Builder::new()
                .prefix(&format!(".{file_name}.bak."))
                .suffix(".old")
                .tempfile_in(dir)
                .context("stage previous settings backup")?;
            let staged_handle = stage.into_temp_path();
            let staged_path = PathBuf::from(staged_handle.as_os_str());
            std::mem::forget(staged_handle);
            std::fs::remove_file(&staged_path).context("reserve staged backup path")?;
            std::fs::rename(&backup, &staged_path).context("stage previous settings backup")?;
            staged_backup = Some(staged_path);
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(anyhow!("{err}")),
    }

    if let Err(err) = std::fs::rename(abs_path, &backup) {
        if let Some(staged) = &staged_backup {
            if let Err(restore_err) = std::fs::rename(staged, &backup) {
                return Err(anyhow!(
                    "move current settings to backup: {err} (previous backup remains at {:?}: {restore_err})",
                    staged.display()
                ));
            }
        }
        return Err(anyhow!("move current settings to backup: {err}"));
    }
    if let Err(err) = std::fs::rename(temp_path, abs_path) {
        match std::fs::rename(&backup, abs_path) {
            Ok(()) => {
                if let Some(staged) = &staged_backup {
                    if let Err(restore_err) = std::fs::rename(staged, &backup) {
                        return Err(anyhow!(
                            "install settings: {err} (original restored, previous backup remains at {:?}: {restore_err})",
                            staged.display()
                        ));
                    }
                }
                return Err(anyhow!("install settings: {err}"));
            }
            Err(rollback_err) => {
                return Err(anyhow!(
                    "install settings: {err} (original remains at {}; rollback failed: {rollback_err})",
                    backup.display()
                ));
            }
        }
    }
    if let Some(staged) = &staged_backup {
        let _ = std::fs::remove_file(staged);
    }
    Ok(backup.to_string_lossy().into_owned())
}

// ---------------------------------------------------------------------
// Complete / template JSON values
// ---------------------------------------------------------------------

/// How a template builder treats `Option` fields.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TemplateMode {
    /// Every option is `Some(sentinel)`: serialises every declared field.
    SomeOptions,
    /// Every option is `None`: serialises the "absent" form of each field.
    NoneOptions,
    /// Like `NoneOptions`, except option-of-struct fields hold a filled
    /// struct, so completion can recurse into a present optional object
    /// and still tell its inner optional fields from its plain ones.
    ExpandedOptions,
}

struct TemplateShapes {
    some: Value,
    none: Value,
    expanded: Value,
}

fn template_shapes() -> TemplateShapes {
    // BUGFIX(final #27): builds sentinel-filled template instances (TemplateShapes)
    // that merge with actual config values, functionally equivalent to Go's
    // reflect-based iteration over every exported field including omitempty ones.
    let to_value = |mode| serde_json::to_value(template_config(mode)).unwrap_or(Value::Null);
    TemplateShapes {
        some: to_value(TemplateMode::SomeOptions),
        none: to_value(TemplateMode::NoneOptions),
        expanded: to_value(TemplateMode::ExpandedOptions),
    }
}

fn complete_config_value(
    candidate: &Config,
    shapes: &TemplateShapes,
) -> std::result::Result<Value, serde_json::Error> {
    let sparse = serde_json::to_value(candidate)?;
    let mut completed = complete_value(
        Some(&sparse),
        &shapes.some,
        Some(&shapes.none),
        Some(&shapes.expanded),
    );
    // Go models `_constants` as a plain map, so a nil map completes to `{}`
    // rather than `null` (old/gui_config.go:374-380); the dashboard renders
    // the two differently.
    if let Some(object) = completed.as_object_mut() {
        if object.get("_constants").is_some_and(Value::is_null) {
            object.insert("_constants".to_string(), Value::Object(Map::new()));
        }
    }
    Ok(completed)
}

/// Merge the sparse serde output with the template shapes so every
/// declared field appears: nil pointers (`Option` unset in the `none`
/// shape) become `null`, other missing fields become their zero value,
/// present values recurse. Mirrors Go `guiCompleteJSONValue`.
fn complete_value(
    actual: Option<&Value>,
    some: &Value,
    none: Option<&Value>,
    expanded: Option<&Value>,
) -> Value {
    let is_option = matches!(none, None | Some(Value::Null));
    let Some(actual) = actual else {
        if is_option {
            return Value::Null;
        }
        return zero_value(some, none, expanded);
    };
    match (actual, some) {
        (Value::Object(actual_map), Value::Object(some_map)) if !some_map.is_empty() => {
            // An unset option-of-struct has no `none` children; the
            // `expanded` shape describes its inner fields instead.
            let none_map = if is_option {
                expanded.and_then(Value::as_object)
            } else {
                none.and_then(Value::as_object)
            };
            let expanded_map = expanded.and_then(Value::as_object);
            let mut out = Map::with_capacity(some_map.len());
            for (key, some_child) in some_map {
                out.insert(
                    key.clone(),
                    complete_value(
                        actual_map.get(key),
                        some_child,
                        none_map.and_then(|map| map.get(key)),
                        expanded_map.and_then(|map| map.get(key)),
                    ),
                );
            }
            // Maps nested inside structs keep any extra keys untouched.
            for (key, value) in actual_map {
                out.entry(key.clone()).or_insert_with(|| value.clone());
            }
            Value::Object(out)
        }
        (Value::Array(actual_items), Value::Array(some_items)) => {
            match some_items.first().filter(|value| value.is_object()) {
                Some(elem_some) => {
                    let none_elem = none
                        .and_then(Value::as_array)
                        .and_then(|items| items.first());
                    let expanded_elem = expanded
                        .and_then(Value::as_array)
                        .and_then(|items| items.first());
                    Value::Array(
                        actual_items
                            .iter()
                            .map(|item| {
                                complete_value(Some(item), elem_some, none_elem, expanded_elem)
                            })
                            .collect(),
                    )
                }
                None => actual.clone(),
            }
        }
        // An empty object shape is a map: its entries pass through as-is.
        _ => actual.clone(),
    }
}

fn zero_value(some: &Value, none: Option<&Value>, expanded: Option<&Value>) -> Value {
    match some {
        Value::Object(some_map) => {
            let none_map = none.and_then(Value::as_object);
            let expanded_map = expanded.and_then(Value::as_object);
            Value::Object(
                some_map
                    .iter()
                    .map(|(key, some_child)| {
                        (
                            key.clone(),
                            complete_value(
                                None,
                                some_child,
                                none_map.and_then(|map| map.get(key)),
                                expanded_map.and_then(|map| map.get(key)),
                            ),
                        )
                    })
                    .collect(),
            )
        }
        Value::Array(_) => Value::Array(Vec::new()),
        Value::String(_) => Value::String(String::new()),
        Value::Bool(_) => Value::Bool(false),
        Value::Number(_) => Value::Number(0.into()),
        Value::Null => Value::Null,
    }
}

/// Zero-value template of a type, mirroring Go `guiTemplateJSONValue`:
/// pointers dereference to their element template, slices of structs get
/// one element template, slices of scalars and maps are empty.
fn template_value(some: &Value) -> Value {
    match some {
        Value::Object(some_map) => Value::Object(
            some_map
                .iter()
                .map(|(key, child)| (key.clone(), template_value(child)))
                .collect(),
        ),
        Value::Array(some_items) => match some_items.first().filter(|value| value.is_object()) {
            Some(elem) => Value::Array(vec![template_value(elem)]),
            None => Value::Array(Vec::new()),
        },
        Value::String(_) => Value::String(String::new()),
        Value::Bool(_) => Value::Bool(false),
        Value::Number(_) => Value::Number(0.into()),
        Value::Null => Value::Null,
    }
}

/// Reject keys the configuration type does not declare, like Go's
/// `DisallowUnknownFields` on the config object. The sentinel-filled
/// shape names every declared field; an empty object shape is a map and
/// accepts any keys. Known keys match case-insensitively (Go
/// `encoding/json`); the submitted key is kept in the error wording.
fn check_unknown_fields(value: &Value, shape: &Value) -> std::result::Result<(), String> {
    match (value, shape) {
        (Value::Object(entries), Value::Object(shape_map)) if !shape_map.is_empty() => {
            for key in entries.keys() {
                if !shape_map
                    .keys()
                    .any(|known| known.eq_ignore_ascii_case(key))
                {
                    return Err(format!("json: unknown field \"{key}\""));
                }
            }
            for (key, child) in entries {
                if let Some((_, child_shape)) = shape_map
                    .iter()
                    .find(|(known, _)| known.eq_ignore_ascii_case(key))
                {
                    check_unknown_fields(child, child_shape)?;
                }
            }
            Ok(())
        }
        (Value::Array(items), Value::Array(shape_items)) => {
            if let Some(elem_shape) = shape_items.first().filter(|value| value.is_object()) {
                for item in items {
                    check_unknown_fields(item, elem_shape)?;
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

// ---------------------------------------------------------------------
// Sentinel template builders (every declared field, compiler-checked)
// ---------------------------------------------------------------------

fn opt<T>(mode: TemplateMode, value: T) -> Option<T> {
    if mode == TemplateMode::SomeOptions {
        Some(value)
    } else {
        None
    }
}

/// Option-of-struct fields: absent in `NoneOptions`, filled in the other
/// two modes so nested optionality stays distinguishable.
fn opt_struct<T>(mode: TemplateMode, value: T) -> Option<T> {
    if mode == TemplateMode::NoneOptions {
        None
    } else {
        Some(value)
    }
}

/// Mode for the value inside an expanded option-of-struct: only the
/// immediate level is expanded, so nested option-of-struct fields keep
/// their true absent (`null`) shape and completion still reports them as
/// `null` (Go returns nil for a nil pointer at any depth).
fn expanded_inner(mode: TemplateMode) -> TemplateMode {
    if mode == TemplateMode::ExpandedOptions {
        TemplateMode::NoneOptions
    } else {
        mode
    }
}

fn sentinel_string() -> String {
    "x".to_string()
}

fn sentinel_strings() -> Vec<String> {
    vec![sentinel_string()]
}

fn opt_string(mode: TemplateMode) -> Option<String> {
    opt(mode, sentinel_string())
}

fn opt_bool(mode: TemplateMode) -> Option<bool> {
    opt(mode, true)
}

fn opt_strings(mode: TemplateMode) -> Option<Vec<String>> {
    opt(mode, sentinel_strings())
}

fn template_credentials(mode: TemplateMode) -> Credentials {
    Credentials {
        token: sentinel_string(),
        email: sentinel_string(),
        password: sentinel_string(),
        twitter_auth_enabled: opt_bool(mode),
        twitter_username: sentinel_string(),
        twitter_password: sentinel_string(),
        twitter_2fa: sentinel_string(),
        twitter_proxy: sentinel_string(),
        twitter_auth_token: sentinel_string(),
        twitter_ct0: sentinel_string(),
        instagram_auth_enabled: opt_bool(mode),
        instagram_username: sentinel_string(),
        instagram_password: sentinel_string(),
        instagram_totp: opt_string(mode),
        instagram_proxy: sentinel_string(),
        instagram_proxy_insecure: opt_bool(mode),
        instagram_proxy_force_http2: opt_bool(mode),
        flickr_api_key: sentinel_string(),
    }
}

fn template_admin_channel(mode: TemplateMode) -> AdminChannel {
    AdminChannel {
        channel_id: sentinel_string(),
        channel_ids: opt_strings(mode),
        log_program: opt_bool(mode),
        log_status: opt_bool(mode),
        log_errors: opt_bool(mode),
        unlock_commands: opt_bool(mode),
        command_prefix: opt_string(mode),
    }
}

fn template_source_filters(mode: TemplateMode) -> SourceFilters {
    SourceFilters {
        blocked_phrases: opt_strings(mode),
        allowed_phrases: opt_strings(mode),
        blocked_users: opt_strings(mode),
        allowed_users: opt_strings(mode),
        blocked_roles: opt_strings(mode),
        allowed_roles: opt_strings(mode),
        blocked_link_content: opt_strings(mode),
        allowed_link_content: opt_strings(mode),
        blocked_domains: opt_strings(mode),
        allowed_domains: opt_strings(mode),
        blocked_extensions: opt_strings(mode),
        allowed_extensions: opt_strings(mode),
        blocked_filenames: opt_strings(mode),
        allowed_filenames: opt_strings(mode),
        blocked_reactions: opt_strings(mode),
        allowed_reactions: opt_strings(mode),
    }
}

fn template_source_log(mode: TemplateMode) -> SourceLog {
    SourceLog {
        destination: sentinel_string(),
        subfolders: opt_strings(mode),
        subfolders_fallback: opt_strings(mode),
        filename_format: opt_string(mode),
        filepath_normalize_text: opt_bool(mode),
        filepath_strip_symbols: opt_bool(mode),
        line_prefix: opt_string(mode),
        line_suffix: opt_string(mode),
        line_content: opt_string(mode),
        filter_duplicates: opt_bool(mode),
        log_downloads: opt_bool(mode),
        log_failures: opt_bool(mode),
    }
}

fn template_source(mode: TemplateMode) -> Source {
    Source {
        user_id: sentinel_string(),
        user_ids: opt_strings(mode),
        server_id: sentinel_string(),
        server_ids: opt_strings(mode),
        server_blacklist: opt_strings(mode),
        category_id: sentinel_string(),
        category_ids: opt_strings(mode),
        category_blacklist: opt_strings(mode),
        channel_id: sentinel_string(),
        channel_ids: opt_strings(mode),
        destination: sentinel_string(),
        alias: opt_string(mode),
        aliases: opt_strings(mode),
        enabled: opt_bool(mode),
        save: opt_bool(mode),
        allow_commands: opt_bool(mode),
        scan_edits: opt_bool(mode),
        ignore_bots: opt_bool(mode),
        command_prefix: opt_string(mode),
        ignore_emojis: opt_bool(mode),
        ignore_stickers: opt_bool(mode),
        send_error_messages: opt_bool(mode),
        send_file_to_channel: opt_string(mode),
        send_file_to_channels: opt_strings(mode),
        send_file_directly: opt_bool(mode),
        send_file_caption: opt_string(mode),
        presence_enabled: opt_bool(mode),
        react_when_downloaded: opt_bool(mode),
        react_when_downloaded_emoji: opt_string(mode),
        react_when_downloaded_history: opt_bool(mode),
        blacklist_react_emojis: opt_strings(mode),
        history_typing: opt_bool(mode),
        embed_color: opt_string(mode),
        auto_history: opt_bool(mode),
        auto_history_before: opt_string(mode),
        auto_history_since: opt_string(mode),
        send_auto_history_status: opt_bool(mode),
        send_history_status: opt_bool(mode),
        output_history_status: opt_bool(mode),
        output_history_errors: opt_bool(mode),
        subfolders: opt_strings(mode),
        subfolders_fallback: opt_strings(mode),
        filename_date_format: opt_string(mode),
        filename_format: opt_string(mode),
        filepath_normalize_text: opt_bool(mode),
        filepath_strip_symbols: opt_bool(mode),
        save_images: opt_bool(mode),
        save_videos: opt_bool(mode),
        save_audio_files: opt_bool(mode),
        save_text_files: opt_bool(mode),
        save_other_files: opt_bool(mode),
        save_possible_duplicates: opt_bool(mode),
        delay_handling: opt(mode, 1),
        delay_handling_history: opt(mode, 1),
        filters: opt_struct(mode, template_source_filters(expanded_inner(mode))),
        duplo: opt_bool(mode),
        duplo_threshold: opt(mode, 1.0),
        log_links: opt_struct(mode, template_source_log(expanded_inner(mode))),
        log_messages: opt_struct(mode, template_source_log(expanded_inner(mode))),
    }
}

fn template_config(mode: TemplateMode) -> Config {
    Config {
        // An empty map keeps the shape a map (Go: `_constants` template
        // is `{}`) while still serialising the key in every mode.
        constants: opt(mode, HashMap::new()),
        credentials: template_credentials(mode),
        admins: sentinel_strings(),
        admin_channels: vec![template_admin_channel(mode)],
        overwrite_cache_path: sentinel_string(),
        overwrite_history_path: sentinel_string(),
        overwrite_duplo_path: sentinel_string(),
        overwrite_twitter_path: sentinel_string(),
        overwrite_instagram_path: sentinel_string(),
        overwrite_constants_path: sentinel_string(),
        overwrite_database_path: sentinel_string(),
        overwrite_database_backups_path: sentinel_string(),
        verbose: true,
        debug: true,
        debug_extra: true,
        log_settings: true,
        log_output: sentinel_string(),
        log_indent: true,
        message_output: true,
        message_output_history: true,
        discord_log_level: 1,
        process_limit: 1,
        github_update_checking: true,
        exit_on_bad_connection: true,
        watch_settings: true,
        gui_enabled: true,
        gui_address: sentinel_string(),
        gui_open_browser: true,
        gui_auto_start: true,
        gui_close_to_tray: true,
        gui_start_minimized: true,
        backup_database_on_start: true,
        checkup_rate: 1,
        connection_check: true,
        connection_check_rate: 1,
        history_manager_rate: 1,
        inflate_download_count: opt(mode, 1),
        european_numbers: true,
        scan_edits: true,
        ignore_bots: true,
        scan_own_messages: true,
        allow_commands: true,
        allow_general_commands: true,
        command_prefix: sentinel_string(),
        command_tagging: true,
        discord_timeout: 1,
        download_timeout: 1,
        download_retry_max: 1,
        download_workers: 1,
        download_queue_size: 1,
        download_max_file_size: 1,
        download_max_redirects: 1,
        send_error_messages: true,
        ignore_emojis: true,
        ignore_stickers: true,
        ignore_emojis_webp: opt_bool(mode),
        emojis_servers: opt_strings(mode),
        emojis_filename_format: sentinel_string(),
        emojis_destination: opt_string(mode),
        stickers_servers: opt_strings(mode),
        stickers_filename_format: sentinel_string(),
        stickers_destination: opt_string(mode),
        send_file_to_channel: sentinel_string(),
        send_file_to_channels: sentinel_strings(),
        send_file_directly: true,
        send_file_caption: sentinel_string(),
        presence_enabled: true,
        presence_status: sentinel_string(),
        presence_type: 1,
        presence_label: opt_string(mode),
        presence_details: opt_string(mode),
        presence_state: opt_string(mode),
        presence_refresh_rate: 1,
        react_when_downloaded: true,
        react_when_downloaded_emoji: opt_string(mode),
        react_when_downloaded_history: true,
        overwrite_default_reaction: opt_string(mode),
        history_typing: true,
        embed_color: opt_string(mode),
        history_max_jobs: 1,
        history_download_workers: 1,
        auto_history: true,
        auto_history_exit: true,
        auto_history_before: sentinel_string(),
        auto_history_since: sentinel_string(),
        send_auto_history_status: true,
        send_history_status: true,
        output_history_status: true,
        output_history_errors: true,
        history_request_count: 1,
        history_request_delay: 1,
        save: true,
        subfolders: sentinel_strings(),
        subfolders_fallback: sentinel_strings(),
        filename_date_format: sentinel_string(),
        filename_format: sentinel_string(),
        filepath_normalize_text: true,
        filepath_strip_symbols: true,
        save_images: true,
        save_videos: true,
        save_audio_files: true,
        save_text_files: true,
        save_other_files: true,
        save_possible_duplicates: true,
        delay_handling: 1,
        delay_handling_history: 1,
        filters: opt_struct(mode, template_source_filters(expanded_inner(mode))),
        duplo: true,
        duplo_threshold: 1.0,
        log_links: opt_struct(mode, template_source_log(expanded_inner(mode))),
        log_messages: opt_struct(mode, template_source_log(expanded_inner(mode))),
        all: opt_struct(mode, template_source(expanded_inner(mode))),
        all_blacklist_users: opt_strings(mode),
        all_blacklist_servers: opt_strings(mode),
        all_blacklist_categories: opt_strings(mode),
        all_blacklist_channels: opt_strings(mode),
        users: vec![template_source(mode)],
        servers: vec![template_source(mode)],
        categories: vec![template_source(mode)],
        channels: vec![template_source(mode)],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{PLACEHOLDER_PASSWORD, PLACEHOLDER_TOKEN};

    #[test]
    fn redaction_blanks_secrets_and_reports_configured() {
        let mut candidate = Config::default();
        candidate.credentials.token = "top-secret-token".to_string();
        candidate.credentials.email = "private@example.com".to_string();
        candidate.credentials.password = PLACEHOLDER_PASSWORD.to_string();

        let fields = redact_configuration_secrets(&mut candidate);

        assert_eq!(fields.get("credentials.token"), Some(&true));
        assert_eq!(fields.get("credentials.email"), Some(&true));
        assert_eq!(fields.get("credentials.password"), Some(&false));
        assert_eq!(fields.get("credentials.instagramTOTP"), Some(&false));
        assert!(candidate.credentials.token.is_empty());
        assert!(candidate.credentials.email.is_empty());
    }

    #[test]
    fn blank_secrets_preserve_stored_values() {
        let mut candidate = Config::default();
        candidate.credentials.token = String::new();
        candidate.credentials.email = PLACEHOLDER_TOKEN.to_string();
        candidate.credentials.flickr_api_key = "new-key".to_string();

        let mut current = Config::default();
        current.credentials.token = "stored-token".to_string();
        current.credentials.email = "stored@example.com".to_string();
        current.credentials.flickr_api_key = "stored-key".to_string();
        current.credentials.instagram_totp = Some("stored-totp".to_string());

        preserve_configuration_secrets(&mut candidate, &current);

        assert_eq!(candidate.credentials.token, "stored-token");
        assert_eq!(candidate.credentials.email, "stored@example.com");
        assert_eq!(candidate.credentials.flickr_api_key, "new-key");
        assert_eq!(
            candidate.credentials.instagram_totp.as_deref(),
            Some("stored-totp")
        );
    }

    #[test]
    fn validation_mirrors_go_ranges() {
        let mut candidate = Config::default();
        assert!(validate_configuration(&candidate).is_ok());

        candidate.download_workers = 0;
        let err = validate_configuration(&candidate).expect_err("workers");
        assert!(
            err.contains("downloadWorkers must be between 1 and 128"),
            "{err}"
        );

        candidate.download_workers = 4;
        candidate.gui_address = "0.0.0.0:7744".to_string();
        let err = validate_configuration(&candidate).expect_err("address");
        assert!(err.starts_with("guiAddress is invalid:"), "{err}");
    }

    #[test]
    fn validation_rejects_resource_exhaustion_settings() {
        use crate::config::MAX_CONFIG_DOWNLOAD_RETRY;

        let mut candidate = Config::default();
        candidate.download_retry_max = MAX_CONFIG_DOWNLOAD_RETRY + 1;
        assert!(
            validate_configuration(&candidate).is_err(),
            "download retries"
        );

        let mut candidate = Config::default();
        candidate.download_workers = 129;
        candidate.download_queue_size = 129;
        assert!(
            validate_configuration(&candidate).is_err(),
            "download workers"
        );

        let mut candidate = Config::default();
        candidate.download_queue_size = 1_000_001;
        assert!(
            validate_configuration(&candidate).is_err(),
            "download queue"
        );

        let mut candidate = Config::default();
        candidate.history_max_jobs = 65;
        assert!(validate_configuration(&candidate).is_err(), "history jobs");

        let mut candidate = Config::default();
        candidate.history_download_workers = 129;
        assert!(
            validate_configuration(&candidate).is_err(),
            "history workers"
        );
    }

    #[test]
    fn complete_and_template_include_optional_fields() {
        let mut candidate = Config::default();
        candidate.credentials.token = "top-secret-token".to_string();
        let secret_fields = redact_configuration_secrets(&mut candidate);
        assert_eq!(secret_fields.get("credentials.token"), Some(&true));

        let shapes = template_shapes();
        let complete = complete_config_value(&candidate, &shapes).expect("complete");
        assert_eq!(complete["overwriteCachePath"], Value::String(String::new()));
        assert_eq!(complete["all"], Value::Null);
        assert_eq!(
            complete["credentials"]["token"],
            Value::String(String::new())
        );
        assert_eq!(complete["users"], serde_json::json!([]));

        let template = template_value(&shapes.some);
        assert_eq!(template["logLinks"]["prefix"], Value::String(String::new()));
        assert_eq!(
            template["logLinks"]["content"],
            Value::String(String::new())
        );
        assert_eq!(
            template["users"][0]["destination"],
            Value::String(String::new())
        );
        assert_eq!(template["_constants"], serde_json::json!({}));
    }

    #[test]
    fn complete_recurses_into_present_sources() {
        let mut candidate = Config::default();
        let mut source = Source::default();
        source.destination = "target".to_string();
        source.filters = Some(SourceFilters::default());
        candidate.users = vec![source];

        let shapes = template_shapes();
        let complete = complete_config_value(&candidate, &shapes).expect("complete");
        assert_eq!(
            complete["users"][0]["destination"],
            Value::String("target".to_string())
        );
        // Inner option-of-struct present: plain fields zero-fill, options null.
        assert_eq!(
            complete["users"][0]["filters"]["blockedPhrases"],
            Value::Null
        );
        assert_eq!(complete["users"][0]["alias"], Value::Null);
    }

    #[test]
    fn unknown_fields_are_rejected() {
        let shapes = template_shapes();
        let value = serde_json::json!({"commandPrefix": "ddg ", "bogus": 1});
        let err = check_unknown_fields(&value, &shapes.some).expect_err("unknown");
        assert!(err.contains("unknown field \"bogus\""), "{err}");

        let value = serde_json::json!({"_constants": {"anything": "goes"}});
        assert!(check_unknown_fields(&value, &shapes.some).is_ok());
    }

    #[test]
    fn save_request_decoding_rejects_trailing_and_unknown() {
        let ok = decode_save_request(br#"{"config":{"commandPrefix":"ddg "}}"#).expect("decode");
        assert!(ok.config.is_some());

        let trailing =
            decode_save_request(br#"{"config":{}} {"config":{}}"#).expect_err("trailing");
        assert!(trailing.contains("multiple JSON values"), "{trailing}");

        let unknown = decode_save_request(br#"{"config":{},"extra":true}"#).expect_err("unknown");
        assert!(unknown.contains("unknown field"), "{unknown}");

        let empty = decode_save_request(br#"{}"#).expect("decode");
        assert!(empty.config.is_none());
    }

    #[test]
    fn candidate_decode_fills_missing_fields_from_defaults() {
        let value = serde_json::json!({"commandPrefix": "archive "});
        let candidate: Config = serde_json::from_value(value).expect("decode candidate");
        assert_eq!(candidate.command_prefix, "archive ");
        assert_eq!(
            candidate.download_workers,
            crate::config::DEF_CONFIG_DOWNLOAD_WORKERS
        );
        assert_eq!(candidate.credentials.token, PLACEHOLDER_TOKEN);
    }

    // BUGFIX(config review): Go's decoder matches known POST fields
    // case-insensitively at every level; unknown fields stay rejected.
    #[test]
    fn post_fields_match_case_insensitively_and_unknowns_are_rejected() {
        let shapes = template_shapes();
        let request = decode_save_request(
            br#"{"CONFIG":{"COMMANDPREFIX":"archive ","Credentials":{"TOKEN":"tok"},"USERS":[{"CHANNEL":"123","Destination":"out"}]}}"#,
        )
        .expect("case-insensitive top-level and nested fields decode");
        let candidate = decode_candidate(request.config.expect("config present"), &shapes.some)
            .expect("case-insensitive candidate decodes");
        assert_eq!(candidate.command_prefix, "archive ");
        assert_eq!(candidate.credentials.token, "tok");
        assert_eq!(candidate.users.len(), 1);
        assert_eq!(candidate.users[0].channel_id, "123");
        assert_eq!(candidate.users[0].destination, "out");

        let nested_unknown = decode_candidate(
            serde_json::json!({"CommandPrefix": "archive ", "Bogus": 1}),
            &shapes.some,
        )
        .expect_err("unknown nested field is rejected");
        assert!(
            nested_unknown.contains("unknown field \"Bogus\""),
            "{nested_unknown}"
        );

        let top_unknown =
            decode_save_request(br#"{"config":{},"EXTRA":true}"#).expect_err("unknown top level");
        assert!(top_unknown.contains("unknown field"), "{top_unknown}");
    }

    // BUGFIX(config review): explicit `false` for the true-default
    // booleans must survive the save encoding, not revert on reload.
    #[test]
    fn encoded_settings_preserve_explicit_false_for_true_default_booleans() {
        let _guard = crate::common::test_support::lock_global_state();
        let mut candidate = Config::default();
        candidate.gui_enabled = false;
        candidate.gui_open_browser = false;
        candidate.connection_check = false;
        candidate.send_file_directly = false;
        candidate.history_typing = false;

        let encoded = encode_configuration(&candidate).expect("encode settings");
        let text = String::from_utf8(encoded).expect("settings are UTF-8");
        for field in [
            "guiEnabled",
            "guiOpenBrowser",
            "connectionCheck",
            "sendFileDirectly",
            "historyTyping",
        ] {
            assert!(
                text.contains(&format!("\"{field}\": false"))
                    || text.contains(&format!("{field}: false")),
                "explicit false for {field} missing from saved settings: {text}"
            );
        }

        let yaml = settings_path().extension().is_some_and(|ext| {
            matches!(
                ext.to_string_lossy().to_lowercase().as_str(),
                "yaml" | "yml"
            )
        });
        let (reloaded, result) = crate::config::decode_configuration_content(&text, yaml, false);
        result.expect("saved settings reload");
        assert!(!reloaded.gui_enabled);
        assert!(!reloaded.gui_open_browser);
        assert!(!reloaded.connection_check);
        assert!(!reloaded.send_file_directly);
        assert!(!reloaded.history_typing);
    }

    // BUGFIX: reading honors the explicit YAML format from the loaded
    // config state even for a non-YAML filename, but encoding looked at
    // the filename extension only, silently switching formats on save.
    // Reading and writing now share one format predicate.
    #[test]
    fn encode_honors_explicit_yaml_format_for_non_yaml_filename() {
        let _guard = crate::common::test_support::lock_global_state();
        let previous = crate::config::get();
        let saved_base = crate::config::config_file_state().base;
        let root = tempfile::tempdir().expect("temp root");

        // Establish the explicit YAML state through the existing config
        // fixture: load_config on a `.yaml` settings file.
        let cache = root.path().join("cache");
        let cache_display = cache.to_string_lossy().replace('\\', "/");
        let yaml_base = root.path().join("settings");
        std::fs::write(
            yaml_base.with_extension("yaml"),
            format!(
                "credentials:\n  token: \"test-token\"\ncommandPrefix: \"yaml-fixture \"\noverwriteCachePath: '{cache_display}'\n"
            ),
        )
        .expect("seed yaml settings");
        crate::config::set_config_file_base(yaml_base.to_string_lossy().into_owned());
        crate::config::load_config().expect("explicit yaml settings load");

        // Same explicit YAML state, non-YAML (`.json`) filename holding
        // YAML content.
        let json_base = root.path().join("settings-explicit-yaml");
        std::fs::write(
            json_base.with_extension("json"),
            "commandPrefix: \"yaml-fixture \"\n",
        )
        .expect("seed yaml content in .json settings file");
        crate::config::set_config_file_base(json_base.to_string_lossy().into_owned());
        let state = crate::config::config_file_state();
        let explicit_yaml = state.yaml;
        let extension = state
            .path
            .extension()
            .map(|ext| ext.to_string_lossy().into_owned())
            .unwrap_or_default();

        let decoded = read_configuration_locked().expect("explicit-yaml settings parse");
        let mut candidate = Config::default();
        candidate.command_prefix = "yaml-fixture ".to_string();
        let encoded = encode_configuration(&candidate).expect("encode settings");
        let encoded_text = String::from_utf8(encoded).expect("settings are UTF-8");

        // Restore the shared config state before asserting so a failure
        // cannot leak the fixture into other tests.
        let clean_base = root.path().join("settings-clean");
        std::fs::write(
            clean_base.with_extension("json"),
            r#"{"credentials":{"token":"test-token"}}"#,
        )
        .expect("seed clean settings");
        crate::config::set_config_file_base(clean_base.to_string_lossy().into_owned());
        let _ = crate::config::load_config();
        crate::config::set_config_file_base(saved_base);
        crate::config::set((*previous).clone());
        crate::config::apply_configuration_paths(&previous);
        crate::config::apply_configuration_reaction(&previous);

        assert!(
            explicit_yaml,
            "fixture did not establish explicit YAML state"
        );
        assert_eq!(extension, "json");
        assert_eq!(decoded.command_prefix, "yaml-fixture ");
        assert!(
            !encoded_text.trim_start().starts_with('{'),
            "encode ignored the explicit YAML format:\n{encoded_text}"
        );
        let (reloaded, result) =
            crate::config::decode_configuration_content(&encoded_text, true, false);
        result.expect("encoded settings reload as YAML");
        assert_eq!(reloaded.command_prefix, "yaml-fixture ");
    }

    // BUGFIX(config review): the gui_config read takes the same shared
    // lock as config loading, so it waits while that lock is held.
    #[test]
    fn read_configuration_locked_waits_for_shared_config_file_lock() {
        use std::sync::mpsc;
        let (tx, rx) = mpsc::channel::<()>();
        let guard = crate::config::lock_config_file();
        let reader = std::thread::spawn(move || {
            let _ = read_configuration_locked();
            let _ = tx.send(());
        });

        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_millis(200)),
            Err(mpsc::RecvTimeoutError::Timeout),
            "locked read completed while the shared config-file lock was held"
        );
        drop(guard);
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("locked read completes after the shared lock is released");
        reader.join().expect("reader thread");
    }

    #[test]
    fn atomic_write_creates_backup_and_replaces() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.json");
        std::fs::write(&path, b"old-settings").expect("seed");

        let backup = atomic_write_configuration(&path, b"new-settings").expect("write");
        assert_eq!(backup, format!("{}.bak", path.display()));
        assert_eq!(std::fs::read(&path).expect("read back"), b"new-settings");
        assert_eq!(
            std::fs::read(format!("{}.bak", path.display())).expect("backup"),
            b"old-settings"
        );
    }

    #[test]
    fn atomic_write_safely_rotates_existing_backup() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.json");
        let backup = format!("{}.bak", path.display());
        std::fs::write(&path, b"current-settings").expect("seed current");
        std::fs::write(&backup, b"older-backup").expect("seed older backup");

        let reported = atomic_write_configuration(&path, b"new-settings").expect("write");
        assert_eq!(reported, backup);
        assert_eq!(std::fs::read(&path).expect("read back"), b"new-settings");
        assert_eq!(std::fs::read(&backup).expect("backup"), b"current-settings");

        let mut leftovers = Vec::new();
        for entry in std::fs::read_dir(dir.path()).expect("read temp dir") {
            let entry = entry.expect("dir entry");
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(".settings.json.bak.") && name.ends_with(".old") {
                leftovers.push(entry.path());
            }
        }
        assert!(
            leftovers.is_empty(),
            "staged backups not cleaned up: {leftovers:?}"
        );
    }

    #[test]
    fn atomic_write_without_existing_file_keeps_recovery_backup() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("settings.json");
        let backup = format!("{}.bak", path.display());
        std::fs::write(&backup, b"recovery-copy").expect("seed backup");

        let reported = atomic_write_configuration(&path, b"new-settings").expect("write");
        assert_eq!(reported, "");
        assert_eq!(
            std::fs::read(&backup).expect("backup intact"),
            b"recovery-copy"
        );
        assert_eq!(std::fs::read(&path).expect("read back"), b"new-settings");
    }
}

#[cfg(test)]
mod ported_regression_tests {
    use super::*;
    use crate::common::test_support::lock_global_state;

    // Ported from bugfix_test.go: TestGUIConfigurationReaderSupportsLegacyWindowsPaths.
    #[test]
    fn gui_configuration_reader_supports_legacy_windows_paths() {
        let _guard = lock_global_state();
        let root =
            std::env::temp_dir().join(format!("ddg-gui-legacy-settings-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("temp root");
        let base = root.join("legacy");
        std::fs::write(
            base.with_extension("json"),
            br#"{"logOutput":"C:\logs\bot.log"}"#,
        )
        .expect("seed settings");
        crate::config::set_config_file_base(base.to_string_lossy().into_owned());
        let decoded = read_configuration_locked().expect("legacy settings parse");
        crate::config::set_config_file_base("settings");
        assert_eq!(decoded.log_output, r"C:\logs\bot.log");
    }

    // Ported from audit_regression_test.go:
    // TestAuditGUIConfigRejectsEmptyTOTPReplacement.
    #[test]
    fn gui_config_rejects_empty_totp_replacement() {
        let mut current = Config::default();
        let mut candidate = Config::default();
        current.credentials.instagram_totp = Some("existing-totp".to_string());
        candidate.credentials.instagram_totp = Some("  ".to_string());
        preserve_configuration_secrets(&mut candidate, &current);
        assert_eq!(
            candidate
                .credentials
                .instagram_totp
                .as_deref()
                .map(str::trim),
            Some("existing-totp")
        );
    }

    // Ported from audit_regression_test.go:
    // TestAuditGUISecretOmittedPreservesToken.
    #[test]
    fn gui_secret_omitted_preserves_token() {
        let mut candidate = Config::default();
        let mut current = Config::default();
        current.credentials.token = "existing-token".to_string();
        preserve_configuration_secrets(&mut candidate, &current);
        assert_eq!(candidate.credentials.token, current.credentials.token);
    }

    // Ported from audit_regression_test.go:
    // TestAuditGUIRejectsMissingTickerIntervals.
    #[test]
    fn gui_rejects_missing_ticker_intervals() {
        for field in ["checkup", "presence", "connection", "history"] {
            let mut candidate = Config::default();
            match field {
                "checkup" => candidate.checkup_rate = 0,
                "presence" => candidate.presence_refresh_rate = -1,
                "connection" => candidate.connection_check_rate = 0,
                "history" => candidate.history_manager_rate = 0,
                _ => unreachable!(),
            }
            assert!(
                validate_configuration(&candidate).is_err(),
                "accepted invalid {field} interval"
            );
        }
    }
}
