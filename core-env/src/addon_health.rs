use std::{
    collections::HashMap,
    sync::{OnceLock, RwLock},
    time::{SystemTime, UNIX_EPOCH},
};

const MAX_TRACKED_ADDONS: usize = 200;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AddonHealthStatus {
    Ok,
    Unauthorized,
    NotFound,
    RateLimited,
    ServerError,
    Unreachable,
}

impl AddonHealthStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Unauthorized => "auth_error",
            Self::NotFound => "not_found",
            Self::RateLimited => "rate_limited",
            Self::ServerError => "server_error",
            Self::Unreachable => "unreachable",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AddonHealthRecord {
    pub host: String,
    pub status: AddonHealthStatus,
    pub last_http_status: Option<u16>,
    pub last_latency_ms: u64,
    pub consecutive_failures: u32,
    pub last_checked_unix: u64,
}

static HEALTH_MAP: OnceLock<RwLock<HashMap<String, AddonHealthRecord>>> = OnceLock::new();

fn health_map() -> &'static RwLock<HashMap<String, AddonHealthRecord>> {
    HEALTH_MAP.get_or_init(Default::default)
}

fn classify_outcome(http_status: Option<u16>) -> AddonHealthStatus {
    match http_status {
        None => AddonHealthStatus::Unreachable,
        Some(200..=399) => AddonHealthStatus::Ok,
        Some(401 | 403) => AddonHealthStatus::Unauthorized,
        Some(404 | 410) => AddonHealthStatus::NotFound,
        Some(429) => AddonHealthStatus::RateLimited,
        Some(_) => AddonHealthStatus::ServerError,
    }
}

fn extract_external_host(url_str: &str) -> Option<String> {
    let parsed = url::Url::parse(url_str).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?;
    let bare = host.trim_matches(['[', ']']);
    if bare.eq_ignore_ascii_case("localhost")
        || bare
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
    {
        return None;
    }
    Some(bare.to_ascii_lowercase())
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn record_addon_outcome(url_str: &str, http_status: Option<u16>, latency_ms: u64) {
    let Some(host) = extract_external_host(url_str) else {
        return;
    };
    let status = classify_outcome(http_status);
    let now = now_unix_secs();
    let mut map = health_map()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if !map.contains_key(&host)
        && map.len() >= MAX_TRACKED_ADDONS
        && let Some(oldest_key) = map
            .iter()
            .min_by_key(|(_, rec)| rec.last_checked_unix)
            .map(|(key, _)| key.clone())
    {
        map.remove(&oldest_key);
    }
    let entry = map.entry(host.clone()).or_insert(AddonHealthRecord {
        host,
        status,
        last_http_status: http_status,
        last_latency_ms: latency_ms,
        consecutive_failures: 0,
        last_checked_unix: now,
    });
    entry.status = status;
    entry.last_http_status = http_status;
    entry.last_latency_ms = latency_ms;
    entry.last_checked_unix = now;
    if status == AddonHealthStatus::Ok {
        entry.consecutive_failures = 0;
    } else {
        entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
    }
}

pub fn addon_health_snapshot() -> Vec<AddonHealthRecord> {
    let mut records: Vec<AddonHealthRecord> = health_map()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .values()
        .cloned()
        .collect();
    records.sort_by(|a, b| {
        b.consecutive_failures
            .cmp(&a.consecutive_failures)
            .then_with(|| a.host.cmp(&b.host))
    });
    records
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracks_addon_health_resets_on_success_and_skips_loopback() {
        record_addon_outcome("http://127.0.0.1:11470/subtitles.vtt", Some(500), 10);
        assert!(
            !addon_health_snapshot()
                .iter()
                .any(|r| r.host == "127.0.0.1")
        );

        let url = "https://unit-test-addon.example.invalid/manifest.json";
        record_addon_outcome(url, Some(401), 120);
        record_addon_outcome(url, None, 5000);
        let rec = addon_health_snapshot()
            .into_iter()
            .find(|r| r.host == "unit-test-addon.example.invalid")
            .expect("tracked host");
        assert_eq!(rec.status, AddonHealthStatus::Unreachable);
        assert_eq!(rec.consecutive_failures, 2);

        record_addon_outcome(url, Some(200), 85);
        let rec = addon_health_snapshot()
            .into_iter()
            .find(|r| r.host == "unit-test-addon.example.invalid")
            .expect("tracked host");
        assert_eq!(rec.status, AddonHealthStatus::Ok);
        assert_eq!(rec.consecutive_failures, 0);
        assert_eq!(rec.last_latency_ms, 85);
    }
}
