//! Stream Doctor: on-demand diagnostics for the streaming pipeline.
//!
//! Combines loopback streaming-server settings, cache utilization, free disk
//! space, add-on health, download failures and Reliability Monitor warnings
//! into one structured report saved locally for support bundles.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use serde::{Deserialize, Serialize};

const MIN_FREE_DISK_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const WARN_FREE_DISK_BYTES: u64 = 10 * 1024 * 1024 * 1024;
const CACHE_WARN_RATIO: f64 = 0.90;
const CACHE_HARD_RATIO: f64 = 1.0;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    Ok,
    Warn,
    Fail,
}

impl CheckStatus {
    fn rank(self) -> u8 {
        match self {
            Self::Ok => 0,
            Self::Warn => 1,
            Self::Fail => 2,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DoctorCheck {
    pub id: String,
    pub title: String,
    pub status: CheckStatus,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recommendation: Option<String>,
}

impl DoctorCheck {
    fn new(
        id: &str,
        title: &str,
        status: CheckStatus,
        detail: impl Into<String>,
        recommendation: Option<&str>,
    ) -> Self {
        Self {
            id: id.to_owned(),
            title: title.to_owned(),
            status,
            detail: detail.into(),
            recommendation: recommendation.map(ToOwned::to_owned),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DoctorReport {
    pub generated_at: i64,
    pub version: &'static str,
    pub overall: CheckStatus,
    pub checks: Vec<DoctorCheck>,
    pub summary: String,
}

fn format_bytes(bytes: u64) -> String {
    let gib = bytes as f64 / (1024.0 * 1024.0 * 1024.0);
    if gib >= 1.0 {
        format!("{gib:.1} GiB")
    } else {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    }
}

fn overall_status(checks: &[DoctorCheck]) -> CheckStatus {
    checks
        .iter()
        .map(|check| check.status)
        .max_by_key(|status| status.rank())
        .unwrap_or(CheckStatus::Ok)
}

fn evaluate_disk_space(available_bytes: u64, total_bytes: u64) -> (CheckStatus, String) {
    let percent = if total_bytes == 0 {
        0.0
    } else {
        available_bytes as f64 / total_bytes as f64 * 100.0
    };
    let detail = format!(
        "{} free of {} ({percent:.0}%)",
        format_bytes(available_bytes),
        format_bytes(total_bytes)
    );
    if available_bytes < MIN_FREE_DISK_BYTES {
        (CheckStatus::Fail, detail)
    } else if available_bytes < WARN_FREE_DISK_BYTES || percent < 10.0 {
        (CheckStatus::Warn, detail)
    } else {
        (CheckStatus::Ok, detail)
    }
}

fn evaluate_cache_usage(total_bytes: u64, limit_bytes: u64) -> (CheckStatus, String) {
    if limit_bytes == 0 {
        return (
            CheckStatus::Warn,
            format!(
                "{} cached, cache limit is unlimited (set a finite limit)",
                format_bytes(total_bytes)
            ),
        );
    }
    let ratio = total_bytes as f64 / limit_bytes as f64;
    let detail = format!(
        "{} cached of {} limit ({:.0}%)",
        format_bytes(total_bytes),
        format_bytes(limit_bytes),
        ratio * 100.0
    );
    if ratio >= CACHE_HARD_RATIO {
        (
            CheckStatus::Warn,
            format!("{detail}; cache is at or above its configured limit"),
        )
    } else if ratio >= CACHE_WARN_RATIO {
        (CheckStatus::Warn, format!("{detail}; cache is nearly full"))
    } else {
        (CheckStatus::Ok, detail)
    }
}

fn evaluate_settings_values(values: &serde_json::Value) -> Vec<DoctorCheck> {
    let mut checks = Vec::new();
    let cache_size = values.get("cacheSize").and_then(serde_json::Value::as_f64);
    let cache_root = values
        .get("cacheRoot")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("")
        .to_owned();
    if let Some(cache_size) = cache_size {
        let detail = format!(
            "cacheSize={} root={}",
            format_bytes(cache_size.max(0.0) as u64),
            if cache_root.is_empty() {
                "(default)"
            } else {
                &cache_root
            }
        );
        checks.push(DoctorCheck::new(
            "streaming_cache_policy",
            "Streaming cache policy",
            CheckStatus::Ok,
            detail,
            None,
        ));
    }
    if values
        .get("seedingEnabled")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
    {
        checks.push(DoctorCheck::new(
            "legacy_seeding",
            "Legacy seeding flag",
            CheckStatus::Warn,
            "seedingEnabled=true is present in stream-server settings.json, but seeding is ignored in this build",
            Some("Remove the legacy seedingEnabled key or post any settings update to normalize the file"),
        ));
    }
    checks
}

fn settings_checks(settings_response: &serde_json::Value) -> Vec<DoctorCheck> {
    let values = settings_response.get("values").unwrap_or(settings_response);
    evaluate_settings_values(values)
}

fn disk_for_path(path: &Path) -> Option<(u64, u64)> {
    let candidate = if path.exists() {
        path.to_path_buf()
    } else {
        path.parent().unwrap_or(path).to_path_buf()
    };
    let normalized = candidate
        .to_string_lossy()
        .replace('/', "\\")
        .to_ascii_lowercase();
    let disks = sysinfo::Disks::new_with_refreshed_list();
    disks
        .list()
        .iter()
        .filter(|disk| {
            let mount = disk
                .mount_point()
                .to_string_lossy()
                .replace('/', "\\")
                .to_ascii_lowercase();
            !mount.is_empty() && normalized.starts_with(&mount)
        })
        .max_by_key(|disk| disk.mount_point().as_os_str().len())
        .map(|disk| (disk.available_space(), disk.total_space()))
}

async fn fetch_settings() -> Result<serde_json::Value, String> {
    let origin = core_env::embedded_server_origin()
        .ok_or_else(|| "Embedded streaming server is not running".to_owned())?;
    let url = format!("{}/settings", origin.trim_end_matches('/'));
    let mut request = crate::http_clients::local_fast()
        .get(&url)
        .timeout(Duration::from_secs(5));
    if let Some(token) = core_env::embedded_server_token_for(&url) {
        request = request.header("x-stremio-token", token);
    }
    let response = request.send().await.map_err(|error| error.to_string())?;
    if !response.status().is_success() {
        return Err(format!(
            "settings endpoint returned HTTP {}",
            response.status()
        ));
    }
    response.json().await.map_err(|error| error.to_string())
}

async fn collect_checks() -> Vec<DoctorCheck> {
    let mut checks = Vec::new();

    let settings = fetch_settings().await;
    let cache_root = match &settings {
        Ok(response) => {
            let values = response.get("values").unwrap_or(response);
            let cache_root = values
                .get("cacheRoot")
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.is_empty())
                .map(PathBuf::from);
            checks.push(DoctorCheck::new(
                "streaming_server",
                "Streaming server",
                CheckStatus::Ok,
                format!(
                    "Reachable at {}",
                    core_env::embedded_server_origin().unwrap_or("loopback")
                ),
                None,
            ));
            let settings_checks = settings_checks(response);
            let settings_ok = settings_checks
                .iter()
                .all(|check| check.status == CheckStatus::Ok);
            checks.extend(settings_checks);
            if settings_ok {
                checks.push(DoctorCheck::new(
                    "streaming_settings",
                    "Streaming settings",
                    CheckStatus::Ok,
                    "Loopback settings are readable and no legacy seeding flag is active",
                    None,
                ));
            }
            cache_root
        }
        Err(error) => {
            checks.push(DoctorCheck::new(
                "streaming_server",
                "Streaming server",
                CheckStatus::Fail,
                format!("Settings endpoint unavailable: {error}"),
                Some("Restart the app or check the embedded streaming-server log"),
            ));
            None
        }
    };

    match crate::addon_health::fetch_cache_summary().await {
        Ok(cache) => {
            let (status, detail) = evaluate_cache_usage(cache.total_bytes, cache.limit_bytes);
            checks.push(DoctorCheck::new(
                "streaming_cache",
                "Streaming cache usage",
                status,
                format!("{detail}; {} files", cache.file_count),
                (status != CheckStatus::Ok)
                    .then_some("Purge unused cached files or raise the disk budget"),
            ));
        }
        Err(error) => {
            checks.push(DoctorCheck::new(
                "streaming_cache",
                "Streaming cache usage",
                CheckStatus::Warn,
                format!("Cache summary unavailable: {error}"),
                Some("Run this check while the streaming server is healthy"),
            ));
        }
    }

    let data_root = crate::paths::get().root().to_path_buf();
    let disk_target = cache_root.clone().unwrap_or(data_root);
    if let Some((available, total)) = disk_for_path(&disk_target) {
        let (status, detail) = evaluate_disk_space(available, total);
        checks.push(DoctorCheck::new(
            "disk_space",
            "Disk space",
            status,
            format!("{}: {detail}", disk_target.display()),
            (status != CheckStatus::Ok)
                .then_some("Free disk space before streaming large torrents or downloading media"),
        ));
    } else {
        checks.push(DoctorCheck::new(
            "disk_space",
            "Disk space",
            CheckStatus::Warn,
            format!("Could not resolve the volume for {}", disk_target.display()),
            None,
        ));
    }

    let addon_records = crate::addon_health::addon_health_snapshot();
    let failing = addon_records
        .iter()
        .filter(|record| record.status != core_env::addon_health::AddonHealthStatus::Ok)
        .count();
    checks.push(DoctorCheck::new(
        "addons",
        "Add-on health",
        if failing == 0 {
            CheckStatus::Ok
        } else {
            CheckStatus::Warn
        },
        crate::addon_health::format_health_summary(&addon_records),
        (failing > 0).then_some(
            "Retry from Add-ons (Check updates) and verify DNS/VPN/network reachability for failing hosts; cached catalogs remain available offline",
        ),
    ));

    if let Ok(profile_id) = crate::profiles::active_profile_id().await
        && let Ok(jobs) = crate::downloads::list_jobs(profile_id.as_str()).await
    {
        let failing_downloads = jobs
            .iter()
            .filter(|job| job.state == crate::downloads::DownloadState::Failed)
            .count();
        let active_downloads = jobs
            .iter()
            .filter(|job| {
                matches!(
                    job.state,
                    crate::downloads::DownloadState::Queued
                        | crate::downloads::DownloadState::Resolving
                        | crate::downloads::DownloadState::Downloading
                        | crate::downloads::DownloadState::Paused
                )
            })
            .count();
        checks.push(DoctorCheck::new(
            "downloads",
            "Download queue",
            if failing_downloads > 0 {
                CheckStatus::Warn
            } else {
                CheckStatus::Ok
            },
            format!("{active_downloads} active/paused, {failing_downloads} failed"),
            (failing_downloads > 0)
                .then_some("Resume or cancel failed downloads in the Downloads page"),
        ));
    }

    if let Some(snapshot) = crate::reliability::snapshot() {
        let mut details = vec![format!(
            "peak working set {}",
            format_bytes(snapshot.peak_working_set_bytes)
        )];
        details.extend(snapshot.warnings.iter().cloned());
        if snapshot.unclean_shutdowns > 0 {
            details.push(format!(
                "{} previous unclean shutdown(s) recorded",
                snapshot.unclean_shutdowns
            ));
        }
        let status = if snapshot
            .warnings
            .iter()
            .any(|warning| warning.contains("memory growth"))
        {
            CheckStatus::Warn
        } else {
            CheckStatus::Ok
        };
        checks.push(DoctorCheck::new(
            "reliability",
            "Runtime stability",
            status,
            details.join("; "),
            (status != CheckStatus::Ok)
                .then_some("Restart the app and include diagnostics if memory growth persists"),
        ));
    }

    checks
}

fn build_summary(overall: CheckStatus, checks: &[DoctorCheck]) -> String {
    let ok = checks
        .iter()
        .filter(|check| check.status == CheckStatus::Ok)
        .count();
    let warns = checks
        .iter()
        .filter(|check| check.status == CheckStatus::Warn)
        .count();
    let failed = checks
        .iter()
        .filter(|check| check.status == CheckStatus::Fail)
        .count();
    let label = match overall {
        CheckStatus::Ok => "healthy",
        CheckStatus::Warn => "needs attention",
        CheckStatus::Fail => "failed",
    };
    let issues = checks
        .iter()
        .filter(|check| check.status != CheckStatus::Ok)
        .take(3)
        .map(|check| format!("{}: {}", check.title, check.detail))
        .collect::<Vec<_>>()
        .join(" | ");
    if issues.is_empty() {
        format!("Stream Doctor: {label} ({ok} ok, {warns} warnings, {failed} failed)")
    } else {
        format!("Stream Doctor: {label} ({ok} ok, {warns} warnings, {failed} failed) — {issues}")
    }
}

fn report_path() -> PathBuf {
    crate::paths::get()
        .root()
        .join("diagnostics")
        .join("stream-doctor.json")
}

fn write_report(report: &DoctorReport) -> Result<(), String> {
    let path = report_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let temporary = path.with_extension(format!("json.{}.tmp", uuid::Uuid::new_v4().simple()));
    let bytes = serde_json::to_vec_pretty(report).map_err(|error| error.to_string())?;
    std::fs::write(&temporary, bytes).map_err(|error| error.to_string())?;
    if path.exists() {
        let _ = std::fs::remove_file(&path);
    }
    std::fs::rename(&temporary, &path).map_err(|error| {
        let _ = std::fs::remove_file(&temporary);
        error.to_string()
    })
}

pub async fn run() -> DoctorReport {
    let checks = collect_checks().await;
    let overall = overall_status(&checks);
    let summary = build_summary(overall, &checks);
    let report = DoctorReport {
        generated_at: chrono::Utc::now().timestamp(),
        version: env!("CARGO_PKG_VERSION"),
        overall,
        checks,
        summary: summary.clone(),
    };
    if let Err(error) = write_report(&report) {
        tracing::debug!(%error, "could not persist Stream Doctor report");
    }
    match overall {
        CheckStatus::Ok => tracing::info!("{summary}"),
        CheckStatus::Warn => tracing::warn!("{summary}"),
        CheckStatus::Fail => tracing::error!("{summary}"),
    }
    report
}

pub fn summary_json() -> serde_json::Value {
    match std::fs::read_to_string(report_path()) {
        Ok(raw) => {
            serde_json::from_str(&raw).unwrap_or_else(|_| serde_json::json!({ "available": false }))
        }
        Err(_) => serde_json::json!({ "available": false }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_space_thresholds_are_actionable() {
        let total = 100 * 1024 * 1024 * 1024;
        assert_eq!(
            evaluate_disk_space(1024 * 1024 * 1024, total).0,
            CheckStatus::Fail
        );
        assert_eq!(
            evaluate_disk_space(5 * 1024 * 1024 * 1024, total).0,
            CheckStatus::Warn
        );
        assert_eq!(
            evaluate_disk_space(50 * 1024 * 1024 * 1024, total).0,
            CheckStatus::Ok
        );
    }

    #[test]
    fn cache_usage_warns_when_near_or_over_limit() {
        assert_eq!(evaluate_cache_usage(50, 100).0, CheckStatus::Ok);
        assert_eq!(evaluate_cache_usage(95, 100).0, CheckStatus::Warn);
        assert_eq!(evaluate_cache_usage(100, 100).0, CheckStatus::Warn);
        assert_eq!(evaluate_cache_usage(10, 0).0, CheckStatus::Warn);
    }

    #[test]
    fn legacy_seeding_flag_is_flagged_without_treating_absent_key_as_issue() {
        let legacy = serde_json::json!({ "cacheSize": 1024.0, "seedingEnabled": true });
        let checks = evaluate_settings_values(&legacy);
        assert!(checks.iter().any(|check| check.id == "legacy_seeding"));
        let normalized = serde_json::json!({ "cacheSize": 1024.0 });
        let checks = evaluate_settings_values(&normalized);
        assert!(!checks.iter().any(|check| check.id == "legacy_seeding"));
    }

    #[test]
    fn overloaded_check_is_worst_status() {
        let checks = vec![
            DoctorCheck::new("a", "A", CheckStatus::Ok, "ok", None),
            DoctorCheck::new("b", "B", CheckStatus::Warn, "warn", None),
        ];
        assert_eq!(overall_status(&checks), CheckStatus::Warn);
        let mut checks = checks;
        checks.push(DoctorCheck::new("c", "C", CheckStatus::Fail, "fail", None));
        assert_eq!(overall_status(&checks), CheckStatus::Fail);
    }
}
