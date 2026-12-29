use serde::{Deserialize, Serialize};

pub use core_env::addon_health::{AddonHealthRecord, AddonHealthStatus, addon_health_snapshot};

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CacheFileEntry {
    pub path: String,
    #[serde(rename = "sizeBytes")]
    pub size_bytes: u64,
    #[serde(rename = "modifiedAt")]
    pub modified_at: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CacheSummary {
    #[serde(rename = "totalBytes")]
    pub total_bytes: u64,
    #[serde(rename = "limitBytes")]
    pub limit_bytes: u64,
    #[serde(rename = "fileCount")]
    pub file_count: usize,
    #[serde(rename = "largestFiles")]
    pub largest_files: Vec<CacheFileEntry>,
}

/// Probes installed addon manifest URLs in parallel (bounded timeout) and
/// updates `core_env::addon_health`.
pub async fn probe_addons(manifest_urls: Vec<String>) -> Vec<AddonHealthRecord> {
    let futures = manifest_urls.into_iter().take(40).map(|url| async move {
        let start = std::time::Instant::now();
        let outcome = crate::http_clients::api()
            .get(&url)
            .timeout(std::time::Duration::from_secs(6))
            .send()
            .await;
        let elapsed_ms = start.elapsed().as_millis() as u64;
        match outcome {
            Ok(resp) => {
                core_env::addon_health::record_addon_outcome(
                    &url,
                    Some(resp.status().as_u16()),
                    elapsed_ms,
                );
            }
            Err(_) => {
                core_env::addon_health::record_addon_outcome(&url, None, elapsed_ms);
            }
        }
    });
    futures::future::join_all(futures).await;
    addon_health_snapshot()
}

pub fn format_health_summary(records: &[AddonHealthRecord]) -> String {
    if records.is_empty() {
        return "No addon activity recorded yet".to_owned();
    }
    let ok = records
        .iter()
        .filter(|r| r.status == AddonHealthStatus::Ok)
        .count();
    let failing = records.len().saturating_sub(ok);
    if failing == 0 {
        format!("{ok} addons healthy")
    } else {
        let top = records
            .iter()
            .filter(|r| r.status != AddonHealthStatus::Ok)
            .take(3)
            .map(|r| match r.last_http_status {
                Some(code) => format!("{} ({code})", r.host),
                None => format!("{} (unreachable)", r.host),
            })
            .collect::<Vec<_>>()
            .join(", ");
        format!("{ok} ok, {failing} issues: {top}")
    }
}

pub async fn fetch_cache_summary() -> Result<CacheSummary, String> {
    let origin = core_env::embedded_server_origin()
        .ok_or_else(|| "Embedded streaming server is not running".to_owned())?;
    let url = format!("{}/cache/summary", origin.trim_end_matches('/'));
    let mut req = crate::http_clients::api()
        .get(&url)
        .timeout(std::time::Duration::from_secs(8));
    if let Some(token) = core_env::embedded_server_token_for(&url) {
        req = req.header("x-stremio-token", token);
    }
    let resp = req.send().await.map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        return Err(format!("Cache summary failed (HTTP {})", resp.status()));
    }
    resp.json::<CacheSummary>().await.map_err(|e| e.to_string())
}

pub async fn purge_cached_file(relative_path: &str) -> Result<u64, String> {
    #[derive(Deserialize)]
    struct PurgeReply {
        #[serde(rename = "freedBytes")]
        freed_bytes: u64,
    }
    let origin = core_env::embedded_server_origin()
        .ok_or_else(|| "Embedded streaming server is not running".to_owned())?;
    let url = format!("{}/cache/purge", origin.trim_end_matches('/'));
    let mut req = crate::http_clients::api()
        .post(&url)
        .timeout(std::time::Duration::from_secs(10))
        .json(&serde_json::json!({ "path": relative_path }));
    if let Some(token) = core_env::embedded_server_token_for(&url) {
        req = req.header("x-stremio-token", token);
    }
    let resp = req.send().await.map_err(|e| e.to_string())?;
    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(format!("Cache purge failed (HTTP {status}): {body}"));
    }
    let reply = resp.json::<PurgeReply>().await.map_err(|e| e.to_string())?;
    Ok(reply.freed_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_health_summary_concisely() {
        assert_eq!(format_health_summary(&[]), "No addon activity recorded yet");
        let records = vec![
            AddonHealthRecord {
                host: "good.example".to_owned(),
                status: AddonHealthStatus::Ok,
                last_http_status: Some(200),
                last_latency_ms: 90,
                consecutive_failures: 0,
                last_checked_unix: 1,
            },
            AddonHealthRecord {
                host: "auth.example".to_owned(),
                status: AddonHealthStatus::Unauthorized,
                last_http_status: Some(401),
                last_latency_ms: 120,
                consecutive_failures: 2,
                last_checked_unix: 2,
            },
            AddonHealthRecord {
                host: "dead.example".to_owned(),
                status: AddonHealthStatus::Unreachable,
                last_http_status: None,
                last_latency_ms: 5000,
                consecutive_failures: 3,
                last_checked_unix: 3,
            },
        ];
        assert_eq!(
            format_health_summary(&records),
            "1 ok, 2 issues: auth.example (401), dead.example (unreachable)"
        );
    }
}
