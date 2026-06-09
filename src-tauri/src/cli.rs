use std::sync::Arc;

use serde_json::{json, Value};

use crate::database::Database;
use crate::error::AppError;
use crate::services::{s3_sync, webdav_sync};
use crate::settings::{self, S3SyncSettings, WebDavSyncSettings};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SyncBackend {
    WebDav,
    S3,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SyncAction {
    Upload,
    Download,
    Status,
    Help,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SyncCliArgs {
    backend: SyncBackend,
    action: SyncAction,
    json: bool,
}

pub fn run_from_env() -> Option<i32> {
    let mut args = std::env::args();
    let _bin = args.next();
    if args.next().as_deref() != Some("sync") {
        return None;
    }

    let args = args.collect::<Vec<_>>();
    let code = match run_sync_cli(&args) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("{err}");
            1
        }
    };
    Some(code)
}

fn run_sync_cli(args: &[String]) -> Result<(), AppError> {
    let cli = parse_sync_args(args)?;
    if cli.action == SyncAction::Help {
        print_usage();
        return Ok(());
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| AppError::Config(format!("Failed to initialize async runtime: {e}")))?;

    let value = runtime.block_on(async {
        match (cli.backend, cli.action) {
            (SyncBackend::WebDav, SyncAction::Upload) => {
                let db = Arc::new(Database::init()?);
                webdav_upload(&db).await
            }
            (SyncBackend::WebDav, SyncAction::Download) => {
                let db = Arc::new(Database::init()?);
                webdav_download(&db).await
            }
            (SyncBackend::WebDav, SyncAction::Status) => webdav_status().await,
            (SyncBackend::S3, SyncAction::Upload) => {
                let db = Arc::new(Database::init()?);
                s3_upload(&db).await
            }
            (SyncBackend::S3, SyncAction::Download) => {
                let db = Arc::new(Database::init()?);
                s3_download(&db).await
            }
            (SyncBackend::S3, SyncAction::Status) => s3_status().await,
            (_, SyncAction::Help) => Ok(json!({ "status": "help" })),
        }
    })?;

    print_result(value, cli.json)
}

fn parse_sync_args(args: &[String]) -> Result<SyncCliArgs, AppError> {
    let mut action = None;
    let mut backend = SyncBackend::WebDav;
    let mut json = false;
    let mut idx = 0;

    while idx < args.len() {
        let arg = args[idx].as_str();
        match arg {
            "-h" | "--help" => {
                return Ok(SyncCliArgs {
                    backend,
                    action: SyncAction::Help,
                    json,
                });
            }
            "--json" => json = true,
            "--backend" => {
                idx += 1;
                let Some(value) = args.get(idx) else {
                    return Err(invalid_cli("Missing value for --backend"));
                };
                backend = parse_backend(value)?;
            }
            value if value.starts_with("--backend=") => {
                backend = parse_backend(value.trim_start_matches("--backend="))?;
            }
            "upload" => set_action(&mut action, SyncAction::Upload)?,
            "download" => set_action(&mut action, SyncAction::Download)?,
            "status" => set_action(&mut action, SyncAction::Status)?,
            other => return Err(invalid_cli(format!("Unknown sync argument: {other}"))),
        }
        idx += 1;
    }

    Ok(SyncCliArgs {
        backend,
        action: action.unwrap_or(SyncAction::Help),
        json,
    })
}

fn parse_backend(raw: &str) -> Result<SyncBackend, AppError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "webdav" | "web-dav" => Ok(SyncBackend::WebDav),
        "s3" => Ok(SyncBackend::S3),
        other => Err(invalid_cli(format!("Unsupported sync backend: {other}"))),
    }
}

fn set_action(slot: &mut Option<SyncAction>, action: SyncAction) -> Result<(), AppError> {
    if slot.replace(action).is_some() {
        return Err(invalid_cli("Only one sync action can be specified"));
    }
    Ok(())
}

fn invalid_cli(message: impl Into<String>) -> AppError {
    AppError::InvalidInput(format!(
        "{}\n\n{}",
        message.into(),
        usage_text()
    ))
}

async fn webdav_upload(db: &Arc<Database>) -> Result<Value, AppError> {
    let mut settings = require_enabled_webdav_settings()?;
    let result = webdav_sync::run_with_sync_lock(webdav_sync::upload(db, &mut settings)).await;
    persist_webdav_cli_error_on_failure(result, &mut settings)
}

async fn webdav_download(db: &Arc<Database>) -> Result<Value, AppError> {
    let mut settings = require_enabled_webdav_settings()?;
    let _guard = crate::services::webdav_auto_sync::AutoSyncSuppressionGuard::new();
    let result = webdav_sync::run_with_sync_lock(webdav_sync::download(db, &mut settings)).await;
    let mut value = persist_webdav_cli_error_on_failure(result, &mut settings)?;
    attach_post_download_warning(&mut value, run_post_import_sync(Arc::clone(db)));
    Ok(value)
}

async fn webdav_status() -> Result<Value, AppError> {
    let settings = require_enabled_webdav_settings()?;
    let remote = match webdav_sync::fetch_remote_info(&settings).await {
        Ok(Some(value)) => value,
        Ok(None) => json!({ "empty": true }),
        Err(err) => json!({ "error": err.to_string() }),
    };
    Ok(json!({
        "backend": "webdav",
        "enabled": settings.enabled,
        "autoSync": settings.auto_sync,
        "profile": settings.profile,
        "remoteRoot": settings.remote_root,
        "status": settings.status,
        "remote": remote,
    }))
}

async fn s3_upload(db: &Arc<Database>) -> Result<Value, AppError> {
    let mut settings = require_enabled_s3_settings()?;
    let result = s3_sync::run_with_sync_lock(s3_sync::upload(db, &mut settings)).await;
    persist_s3_cli_error_on_failure(result, &mut settings)
}

async fn s3_download(db: &Arc<Database>) -> Result<Value, AppError> {
    let mut settings = require_enabled_s3_settings()?;
    let _guard = crate::services::s3_auto_sync::AutoSyncSuppressionGuard::new();
    let result = s3_sync::run_with_sync_lock(s3_sync::download(db, &mut settings)).await;
    let mut value = persist_s3_cli_error_on_failure(result, &mut settings)?;
    attach_post_download_warning(&mut value, run_post_import_sync(Arc::clone(db)));
    Ok(value)
}

async fn s3_status() -> Result<Value, AppError> {
    let settings = require_enabled_s3_settings()?;
    let remote = match s3_sync::fetch_remote_info(&settings).await {
        Ok(Some(value)) => value,
        Ok(None) => json!({ "empty": true }),
        Err(err) => json!({ "error": err.to_string() }),
    };
    Ok(json!({
        "backend": "s3",
        "enabled": settings.enabled,
        "autoSync": settings.auto_sync,
        "profile": settings.profile,
        "remoteRoot": settings.remote_root,
        "status": settings.status,
        "remote": remote,
    }))
}

fn require_enabled_webdav_settings() -> Result<WebDavSyncSettings, AppError> {
    let settings = settings::get_webdav_sync_settings().ok_or_else(|| {
        AppError::localized(
            "webdav.sync.not_configured",
            "未配置 WebDAV 同步",
            "WebDAV sync is not configured.",
        )
    })?;
    if !settings.enabled {
        return Err(AppError::localized(
            "webdav.sync.disabled",
            "WebDAV 同步未启用",
            "WebDAV sync is disabled.",
        ));
    }
    Ok(settings)
}

fn require_enabled_s3_settings() -> Result<S3SyncSettings, AppError> {
    let settings = settings::get_s3_sync_settings().ok_or_else(|| {
        AppError::localized(
            "s3.sync.not_configured",
            "未配置 S3 同步",
            "S3 sync is not configured.",
        )
    })?;
    if !settings.enabled {
        return Err(AppError::localized(
            "s3.sync.disabled",
            "S3 同步未启用",
            "S3 sync is disabled.",
        ));
    }
    Ok(settings)
}

fn persist_webdav_cli_error_on_failure(
    result: Result<Value, AppError>,
    settings: &mut WebDavSyncSettings,
) -> Result<Value, AppError> {
    match result {
        Ok(value) => Ok(value),
        Err(err) => {
            settings.status.last_error = Some(err.to_string());
            settings.status.last_error_source = Some("cli".to_string());
            let _ = settings::update_webdav_sync_status(settings.status.clone());
            Err(err)
        }
    }
}

fn persist_s3_cli_error_on_failure(
    result: Result<Value, AppError>,
    settings: &mut S3SyncSettings,
) -> Result<Value, AppError> {
    match result {
        Ok(value) => Ok(value),
        Err(err) => {
            settings.status.last_error = Some(err.to_string());
            settings.status.last_error_source = Some("cli".to_string());
            let _ = settings::update_s3_sync_status(settings.status.clone());
            Err(err)
        }
    }
}

fn run_post_import_sync(db: Arc<Database>) -> Result<(), AppError> {
    let app_state = crate::store::AppState::new(db);
    crate::services::provider::ProviderService::sync_current_to_live(&app_state)?;
    settings::reload_settings()?;
    Ok(())
}

fn attach_post_download_warning(value: &mut Value, result: Result<(), AppError>) {
    let Err(err) = result else {
        return;
    };
    if let Some(obj) = value.as_object_mut() {
        obj.insert(
            "warning".to_string(),
            Value::String(
                AppError::localized(
                    "sync.post_operation_sync_failed",
                    format!("后置同步状态失败: {err}"),
                    format!("Post-operation synchronization failed: {err}"),
                )
                .to_string(),
            ),
        );
    }
}

fn print_result(value: Value, as_json: bool) -> Result<(), AppError> {
    if as_json {
        let output =
            serde_json::to_string_pretty(&value).map_err(|e| AppError::JsonSerialize { source: e })?;
        println!("{output}");
        return Ok(());
    }

    if let Some(status) = value.get("status").and_then(|v| v.as_str()) {
        println!("sync {status}");
    } else {
        let output =
            serde_json::to_string_pretty(&value).map_err(|e| AppError::JsonSerialize { source: e })?;
        println!("{output}");
    }
    if let Some(warning) = value.get("warning").and_then(|v| v.as_str()) {
        eprintln!("warning: {warning}");
    }
    Ok(())
}

fn print_usage() {
    println!("{}", usage_text());
}

fn usage_text() -> &'static str {
    "Usage:
  cc-switch sync upload [--backend webdav|s3] [--json]
  cc-switch sync download [--backend webdav|s3] [--json]
  cc-switch sync status [--backend webdav|s3] [--json]

Defaults:
  --backend webdav"
}

#[cfg(test)]
mod tests {
    use super::{parse_sync_args, SyncAction, SyncBackend};

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn parse_defaults_to_webdav_upload() {
        let parsed = parse_sync_args(&args(&["upload"])).expect("parse");
        assert_eq!(parsed.action, SyncAction::Upload);
        assert_eq!(parsed.backend, SyncBackend::WebDav);
        assert!(!parsed.json);
    }

    #[test]
    fn parse_accepts_s3_json_status() {
        let parsed =
            parse_sync_args(&args(&["status", "--backend", "s3", "--json"])).expect("parse");
        assert_eq!(parsed.action, SyncAction::Status);
        assert_eq!(parsed.backend, SyncBackend::S3);
        assert!(parsed.json);
    }

    #[test]
    fn parse_rejects_multiple_actions() {
        let err = parse_sync_args(&args(&["upload", "download"]))
            .expect_err("multiple actions should be rejected");
        assert!(err.to_string().contains("Only one sync action"));
    }
}
