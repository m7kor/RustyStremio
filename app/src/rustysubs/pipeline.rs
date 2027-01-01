use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, OnceLock, Weak},
    time::{Duration, Instant},
};

use tokio::sync::OwnedMutexGuard;

type ProvisionLockMap = Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>;

static PROVISION_LOCKS: OnceLock<ProvisionLockMap> = OnceLock::new();
static LAST_ATTEMPT: OnceLock<Mutex<Option<String>>> = OnceLock::new();
static LAST_SYNC: OnceLock<Mutex<Option<String>>> = OnceLock::new();
static FAILURE_CACHE: OnceLock<Mutex<HashMap<String, RecentFailure>>> = OnceLock::new();

#[derive(Clone, Copy, Debug)]
pub(crate) enum FailureClass {
    Key,
    RateLimited,
    Offline,
    NoMatch,
}

impl FailureClass {
    fn ttl(self) -> Duration {
        match self {
            Self::Key => Duration::from_secs(10 * 60),
            // The SubDL client enforces the provider's actual Retry-After
            // cooldown; this per-item cache only avoids hammering between
            // playback retries.
            Self::RateLimited => Duration::from_secs(45),
            Self::Offline => Duration::from_secs(30),
            Self::NoMatch => Duration::from_secs(3 * 60),
        }
    }

    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::Key => "SubDL rejected the API key. Reconnect it in RustySubs.",
            Self::RateLimited => "SubDL rate limit reached. Wait a moment or press F4 to retry.",
            Self::Offline => "Couldn't reach SubDL. Check your connection.",
            Self::NoMatch => "No reliable Arabic subtitle match was found on SubDL for this media.",
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct RecentFailure {
    class: FailureClass,
    recorded_at: Instant,
}

fn failure_slot() -> &'static Mutex<HashMap<String, RecentFailure>> {
    FAILURE_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(crate) fn recent_failure(key: &str) -> Option<FailureClass> {
    let now = Instant::now();
    let mut failures = failure_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    failures.retain(|_, failure| now.duration_since(failure.recorded_at) < failure.class.ttl());
    failures.get(key).map(|failure| failure.class)
}

pub(crate) fn remember_failure(key: &str, class: FailureClass) {
    let mut failures = failure_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let now = Instant::now();
    failures.retain(|_, failure| now.duration_since(failure.recorded_at) < failure.class.ttl());
    failures.insert(
        key.to_owned(),
        RecentFailure {
            class,
            recorded_at: now,
        },
    );
}

pub(crate) fn clear_failures() {
    failure_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clear();
}

fn lock_map() -> MutexGuard<'static, HashMap<String, Weak<tokio::sync::Mutex<()>>>> {
    PROVISION_LOCKS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Serializes provisioning for the same media fingerprint so duplicate file
/// loads cannot launch overlapping searches or downloads.
pub(crate) async fn acquire_single_flight(key: &str) -> OwnedMutexGuard<()> {
    let lock = {
        let mut map = lock_map();
        map.retain(|_, weak| weak.strong_count() > 0);
        if let Some(existing) = map.get(key).and_then(Weak::upgrade) {
            existing
        } else {
            let created = Arc::new(tokio::sync::Mutex::new(()));
            map.insert(key.to_owned(), Arc::downgrade(&created));
            created
        }
    };
    lock.lock_owned().await
}

fn attempt_slot() -> &'static Mutex<Option<String>> {
    LAST_ATTEMPT.get_or_init(|| Mutex::new(None))
}

fn sync_slot() -> &'static Mutex<Option<String>> {
    LAST_SYNC.get_or_init(|| Mutex::new(None))
}

fn timestamp() -> String {
    chrono::Local::now().format("%H:%M:%S").to_string()
}

fn sanitize_detail(value: &str) -> String {
    let cleaned: String = value
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect();
    let trimmed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if trimmed.chars().count() > 160 {
        let mut shortened: String = trimmed.chars().take(157).collect();
        shortened.push_str("...");
        shortened
    } else {
        trimmed
    }
}

fn store_attempt(line: String) {
    let mut slot = attempt_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *slot = Some(line);
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn record_loaded(
    provider: &str,
    format: &str,
    cues: usize,
    arabic_ratio: f32,
    score: Option<i32>,
    from_cache: bool,
) {
    let cached = if from_cache { " (cached)" } else { "" };
    let score_text = score
        .map(|value| format!(" · score {value}"))
        .unwrap_or_default();
    store_attempt(format!(
        "{} · {} · {}{} · {} cues{} · {:.0}% Arabic",
        timestamp(),
        sanitize_detail(provider),
        sanitize_detail(format).to_ascii_uppercase(),
        cached,
        cues,
        score_text,
        arabic_ratio.clamp(0.0, 1.0) * 100.0
    ));
}

pub(crate) fn record_failure(stage: &str, detail: &str) {
    store_attempt(format!(
        "{} · Failed · {}: {}",
        timestamp(),
        sanitize_detail(stage),
        sanitize_detail(detail)
    ));
}

pub(crate) fn record_skipped(detail: &str) {
    store_attempt(format!(
        "{} · Skipped · {}",
        timestamp(),
        sanitize_detail(detail)
    ));
}

pub(crate) fn record_sync(detail: &str) {
    let mut slot = sync_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *slot = Some(format!("{} · {}", timestamp(), sanitize_detail(detail)));
}

pub(crate) fn diagnostics_text() -> String {
    let attempt = attempt_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    let sync = sync_slot()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    match (attempt, sync) {
        (Some(attempt), Some(sync)) => format!("Last attempt: {attempt}\nSync: {sync}"),
        (Some(attempt), None) => format!("Last attempt: {attempt}"),
        (None, Some(sync)) => format!("Sync: {sync}"),
        (None, None) => "No playback attempts recorded yet.".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failure_cache_suppresses_recent_network_failures_until_cleared() {
        let key = format!("test-profile:{}", uuid::Uuid::new_v4());
        clear_failures();
        assert!(recent_failure(&key).is_none());
        remember_failure(&key, FailureClass::RateLimited);
        assert!(matches!(
            recent_failure(&key),
            Some(FailureClass::RateLimited)
        ));
        clear_failures();
        assert!(recent_failure(&key).is_none());
    }

    #[test]
    fn diagnostics_details_are_single_line_and_bounded() {
        let sanitized = sanitize_detail("line one\nline two\t\u{0007}end");
        assert_eq!(sanitized, "line one line two end");
        let long = sanitize_detail(&"x".repeat(400));
        assert_eq!(long.chars().count(), 160);
        assert!(long.ends_with("..."));
    }
}
