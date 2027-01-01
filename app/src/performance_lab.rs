//! Performance Lab: per-version startup/session baselines and deterministic
//! micro-benchmarks persisted as bounded JSON Lines history.
//!
//! Records are kept per build so regressions can be detected against the
//! previous run without sending any telemetry off the device.

use std::{
    io::Write as _,
    path::PathBuf,
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

use crate::reliability::ReliabilitySnapshot;

const SCHEMA_VERSION: u32 = 1;
const MAX_HISTORY_RECORDS: usize = 200;
const BENCHMARK_JSON_ITEMS: usize = 2_000;
const BENCHMARK_JSON_ROUNDTRIPS: usize = 8;
const BENCHMARK_COPY_CHUNK: usize = 16 * 1024 * 1024;
const BENCHMARK_COPY_ROUNDS: usize = 16;
const BENCHMARK_HASH_CHUNK: usize = 64 * 1024;
const BENCHMARK_HASH_ROUNDS: usize = 1024;

const STARTUP_REGRESSION_RATIO: f64 = 0.20;
const STARTUP_REGRESSION_MIN_MS: f64 = 50.0;
const MEMORY_REGRESSION_RATIO: f64 = 0.20;
const MEMORY_REGRESSION_MIN_BYTES: u64 = 64 * 1024 * 1024;
const BENCHMARK_REGRESSION_RATIO: f64 = 0.15;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct NetworkMetrics {
    pub download_mbps: f64,
    /// Time to first byte (request start through response headers).
    pub latency_ms: u64,
    pub bytes_received: u64,
    pub endpoint_host: String,
    pub recommended_limit_mbps: f64,
    pub applied_limit_mbps: Option<f64>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct BenchmarkMetrics {
    pub score: f64,
    pub hash_bytes_per_sec: f64,
    pub json_roundtrips_per_sec: f64,
    pub copy_bytes_per_sec: f64,
    pub duration_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PerformanceRecord {
    pub schema: u32,
    pub recorded_at: i64,
    pub version: String,
    pub build_version: String,
    pub platform: String,
    pub kind: String,
    pub startup_ms: Option<u64>,
    pub uptime_secs: Option<u64>,
    pub working_set_bytes: Option<u64>,
    pub peak_working_set_bytes: Option<u64>,
    pub private_bytes: Option<u64>,
    pub cpu_time_ms: Option<u64>,
    pub peak_cpu_percent: Option<f32>,
    pub sample_count: Option<usize>,
    pub warnings: Vec<String>,
    pub benchmark: Option<BenchmarkMetrics>,
    #[serde(default)]
    pub network: Option<NetworkMetrics>,
    pub regressions: Vec<RegressionAlert>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct RegressionAlert {
    pub metric: String,
    pub previous: f64,
    pub current: f64,
    pub change_percent: f64,
    pub message: String,
}

#[derive(Default)]
struct LabState {
    regressions: Vec<RegressionAlert>,
    last_benchmark_message: Option<String>,
}

static LAB: OnceLock<Mutex<LabState>> = OnceLock::new();

fn lab() -> &'static Mutex<LabState> {
    LAB.get_or_init(|| Mutex::new(LabState::default()))
}

fn lock_lab() -> std::sync::MutexGuard<'static, LabState> {
    lab()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn history_path() -> PathBuf {
    crate::paths::get()
        .root()
        .join("performance")
        .join("lab.jsonl")
}

fn now_unix() -> i64 {
    chrono::Utc::now().timestamp()
}

fn platform_id() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}

fn base_record(kind: &str) -> PerformanceRecord {
    PerformanceRecord {
        schema: SCHEMA_VERSION,
        recorded_at: now_unix(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
        build_version: env!("STREMIO_BUILD_VERSION").to_owned(),
        platform: platform_id(),
        kind: kind.to_owned(),
        startup_ms: None,
        uptime_secs: None,
        working_set_bytes: None,
        peak_working_set_bytes: None,
        private_bytes: None,
        cpu_time_ms: None,
        peak_cpu_percent: None,
        sample_count: None,
        warnings: Vec::new(),
        benchmark: None,
        network: None,
        regressions: Vec::new(),
    }
}

fn load_history() -> Vec<PerformanceRecord> {
    let raw = match std::fs::read_to_string(history_path()) {
        Ok(raw) => raw,
        Err(_) => return Vec::new(),
    };
    raw.lines()
        .filter_map(|line| serde_json::from_str::<PerformanceRecord>(line).ok())
        .collect()
}

fn write_history_to(path: &std::path::Path, records: &[PerformanceRecord]) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension(format!("jsonl.{}.tmp", uuid::Uuid::new_v4().simple()));
    let write_result = (|| -> std::io::Result<()> {
        let mut file = std::fs::File::create(&temporary)?;
        for record in records {
            serde_json::to_writer(&mut file, record)
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
            file.write_all(b"\n")?;
        }
        file.flush()?;
        file.sync_all()?;
        drop(file);
        // Rename replaces an existing history file atomically on both Unix
        // and Windows, so a crash before the rename keeps the old history.
        std::fs::rename(&temporary, path)
    })();
    if write_result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    write_result
}

fn write_history(records: &[PerformanceRecord]) -> std::io::Result<()> {
    write_history_to(&history_path(), records)
}

fn compact_history(history: &mut Vec<PerformanceRecord>) -> bool {
    if history.len() <= MAX_HISTORY_RECORDS {
        return false;
    }
    let keep_from = history.len().saturating_sub(MAX_HISTORY_RECORDS / 2);
    history.drain(..keep_from);
    true
}

fn append_record_file(record: &PerformanceRecord) {
    let path = history_path();
    if let Some(parent) = path.parent()
        && let Err(error) = std::fs::create_dir_all(parent)
    {
        tracing::debug!(%error, "could not create Performance Lab directory");
        return;
    }
    match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        Ok(mut file) => {
            if let Err(error) = serde_json::to_writer(&mut file, record)
                .map_err(std::io::Error::other)
                .and_then(|()| file.write_all(b"\n"))
            {
                tracing::debug!(%error, "could not append Performance Lab record");
            }
        }
        Err(error) => tracing::debug!(%error, "could not open Performance Lab history"),
    }
}

fn append_record_with_history(mut history: Vec<PerformanceRecord>, record: &PerformanceRecord) {
    history.push(record.clone());
    if compact_history(&mut history) {
        if let Err(error) = write_history(&history) {
            tracing::debug!(%error, "could not compact Performance Lab history");
        }
    } else {
        append_record_file(record);
    }
}

fn previous_record<'a>(
    history: &'a [PerformanceRecord],
    kind: &str,
    platform: &str,
) -> Option<&'a PerformanceRecord> {
    history
        .iter()
        .rev()
        .find(|record| record.kind == kind && record.platform == platform)
}

fn compare_startup(
    previous: &PerformanceRecord,
    current: &PerformanceRecord,
) -> Vec<RegressionAlert> {
    let mut alerts = Vec::new();
    if let (Some(previous_ms), Some(current_ms)) = (previous.startup_ms, current.startup_ms)
        && previous_ms > 0
    {
        let previous = previous_ms as f64;
        let current = current_ms as f64;
        let change = (current - previous) / previous;
        if change > STARTUP_REGRESSION_RATIO
            && (current - previous).abs() >= STARTUP_REGRESSION_MIN_MS
        {
            alerts.push(RegressionAlert {
                metric: "startup_ms".to_owned(),
                previous,
                current,
                change_percent: change * 100.0,
                message: format!(
                    "startup regressed from {previous_ms} ms to {current_ms} ms (+{:.0}%)",
                    change * 100.0
                ),
            });
        }
    }
    if let (Some(previous_bytes), Some(current_bytes)) =
        (previous.working_set_bytes, current.working_set_bytes)
    {
        let change = if previous_bytes == 0 {
            0.0
        } else {
            current_bytes as f64 / previous_bytes as f64 - 1.0
        };
        if change > MEMORY_REGRESSION_RATIO
            && current_bytes.saturating_sub(previous_bytes) >= MEMORY_REGRESSION_MIN_BYTES
        {
            alerts.push(RegressionAlert {
                metric: "startup_working_set_bytes".to_owned(),
                previous: previous_bytes as f64,
                current: current_bytes as f64,
                change_percent: change * 100.0,
                message: format!(
                    "startup working set regressed from {} to {} MiB (+{:.0}%)",
                    previous_bytes / (1024 * 1024),
                    current_bytes / (1024 * 1024),
                    change * 100.0
                ),
            });
        }
    }
    alerts
}

fn compare_session(
    previous: &PerformanceRecord,
    current: &PerformanceRecord,
) -> Vec<RegressionAlert> {
    let mut alerts = Vec::new();
    if let (Some(previous_bytes), Some(current_bytes)) = (
        previous.peak_working_set_bytes,
        current.peak_working_set_bytes,
    ) {
        let change = if previous_bytes == 0 {
            0.0
        } else {
            current_bytes as f64 / previous_bytes as f64 - 1.0
        };
        if change > MEMORY_REGRESSION_RATIO
            && current_bytes.saturating_sub(previous_bytes) >= MEMORY_REGRESSION_MIN_BYTES
        {
            alerts.push(RegressionAlert {
                metric: "peak_working_set_bytes".to_owned(),
                previous: previous_bytes as f64,
                current: current_bytes as f64,
                change_percent: change * 100.0,
                message: format!(
                    "peak working set regressed from {} to {} MiB (+{:.0}%)",
                    previous_bytes / (1024 * 1024),
                    current_bytes / (1024 * 1024),
                    change * 100.0
                ),
            });
        }
    }
    alerts
}

fn compare_benchmark(
    previous: &PerformanceRecord,
    current: &PerformanceRecord,
) -> Vec<RegressionAlert> {
    let mut alerts = Vec::new();
    let (Some(previous), Some(current)) = (&previous.benchmark, &current.benchmark) else {
        return alerts;
    };
    let compare = |metric: &str, previous: f64, current: f64, alerts: &mut Vec<RegressionAlert>| {
        if previous <= 0.0 {
            return;
        }
        let change = current / previous - 1.0;
        if change < -BENCHMARK_REGRESSION_RATIO {
            alerts.push(RegressionAlert {
                metric: metric.to_owned(),
                previous,
                current,
                change_percent: change * 100.0,
                message: format!(
                    "{metric} regressed {:.1}% ({previous:.1} -> {current:.1})",
                    change * 100.0
                ),
            });
        }
    };
    compare(
        "benchmark_score",
        previous.score,
        current.score,
        &mut alerts,
    );
    compare(
        "hash_bytes_per_sec",
        previous.hash_bytes_per_sec,
        current.hash_bytes_per_sec,
        &mut alerts,
    );
    compare(
        "json_roundtrips_per_sec",
        previous.json_roundtrips_per_sec,
        current.json_roundtrips_per_sec,
        &mut alerts,
    );
    compare(
        "copy_bytes_per_sec",
        previous.copy_bytes_per_sec,
        current.copy_bytes_per_sec,
        &mut alerts,
    );
    alerts
}

fn compare_records(
    previous: &PerformanceRecord,
    current: &PerformanceRecord,
) -> Vec<RegressionAlert> {
    match current.kind.as_str() {
        "startup" => compare_startup(previous, current),
        "session" => compare_session(previous, current),
        "benchmark" => compare_benchmark(previous, current),
        _ => Vec::new(),
    }
}

fn record_with_regression(mut record: PerformanceRecord) -> Vec<RegressionAlert> {
    let history = load_history();
    let alerts = previous_record(&history, &record.kind, &record.platform)
        .map(|previous| compare_records(previous, &record))
        .unwrap_or_default();
    record.regressions = alerts.clone();
    for alert in &alerts {
        tracing::warn!(
            metric = %alert.metric,
            "Performance Lab regression detected: {}",
            alert.message
        );
    }
    if !alerts.is_empty() {
        let mut state = lock_lab();
        state.regressions = alerts.clone();
    }
    append_record_with_history(history, &record);
    alerts
}

/// Records the shell-ready startup baseline. Call after the first reliability
/// sample exists so startup memory is captured too.
pub fn record_startup(startup_ms: u64) {
    let snapshot = crate::reliability::snapshot();
    let mut record = base_record("startup");
    record.startup_ms = Some(startup_ms);
    if let Some(snapshot) = &snapshot {
        record.working_set_bytes = snapshot
            .latest
            .as_ref()
            .map(|sample| sample.working_set_bytes);
        record.private_bytes = snapshot
            .latest
            .as_ref()
            .and_then(|sample| sample.private_bytes);
        record.cpu_time_ms = snapshot.latest.as_ref().map(|sample| sample.cpu_time_ms);
        record.peak_working_set_bytes = Some(snapshot.peak_working_set_bytes);
    }
    let _ = record_with_regression(record);
}

/// Records a session summary at clean shutdown so peak memory and reliability
/// warnings are preserved per version.
pub fn record_session(snapshot: &ReliabilitySnapshot) {
    let mut record = base_record("session");
    record.startup_ms = Some(snapshot.startup_ms);
    record.uptime_secs = snapshot.latest.as_ref().map(|sample| sample.elapsed_secs);
    record.working_set_bytes = snapshot
        .latest
        .as_ref()
        .map(|sample| sample.working_set_bytes);
    record.private_bytes = snapshot
        .latest
        .as_ref()
        .and_then(|sample| sample.private_bytes);
    record.peak_working_set_bytes = Some(snapshot.peak_working_set_bytes);
    record.cpu_time_ms = snapshot.latest.as_ref().map(|sample| sample.cpu_time_ms);
    record.peak_cpu_percent = Some(snapshot.peak_cpu_percent);
    record.sample_count = Some(snapshot.sample_count);
    record.warnings = snapshot.warnings.clone();
    let _ = record_with_regression(record);
}

/// Stores a network speed-test result in the same bounded per-version history
/// used by startup/session baselines, making connectivity regressions visible
/// in diagnostics alongside memory/CPU data.
pub fn record_speed_test(
    result: &crate::network_tools::SpeedTestResult,
    applied_limit_bps: Option<u64>,
) -> String {
    let download_mbps = result.download_mbps();
    let recommended_bps = result.recommended_download_limit_bps();
    let network = NetworkMetrics {
        download_mbps,
        latency_ms: result.latency_ms,
        bytes_received: result.bytes_received,
        endpoint_host: result.endpoint_host.clone(),
        recommended_limit_mbps: recommended_bps as f64 * 8.0 / 1_000_000.0,
        applied_limit_mbps: applied_limit_bps.map(|bps| bps as f64 * 8.0 / 1_000_000.0),
    };
    let mut record = base_record("speed_test");
    record.network = Some(network.clone());
    let _ = record_with_regression(record);
    format!(
        "Speed test: {:.1} Mbps, {} ms latency - recommended download cap {:.1} Mbps{}",
        network.download_mbps,
        network.latency_ms,
        network.recommended_limit_mbps,
        network
            .applied_limit_mbps
            .map(|mbps| format!(" (applied {mbps:.1} Mbps)"))
            .unwrap_or_default()
    )
}

#[derive(Serialize)]
struct BenchmarkItem {
    id: u64,
    title: String,
    year: u32,
    rating: f64,
    tags: Vec<String>,
}

fn benchmark_item(index: usize) -> BenchmarkItem {
    BenchmarkItem {
        id: index as u64,
        title: format!("Benchmark media item {index}"),
        year: 2000 + (index % 25) as u32,
        rating: 6.0 + (index % 40) as f64 / 10.0,
        tags: vec!["action".to_owned(), "drama".to_owned(), "hd".to_owned()],
    }
}

fn geometric_score(
    hash_bytes_per_sec: f64,
    json_roundtrips_per_sec: f64,
    copy_bytes_per_sec: f64,
) -> f64 {
    let hash_mib = (hash_bytes_per_sec / (1024.0 * 1024.0)).max(0.001);
    let json = json_roundtrips_per_sec.max(0.001);
    let copy_gib = (copy_bytes_per_sec / (1024.0 * 1024.0 * 1024.0)).max(0.001);
    (hash_mib * json * copy_gib).cbrt()
}

pub fn run_benchmark_blocking() -> Result<String, String> {
    let started = Instant::now();

    // BLAKE3 streaming throughput over 64 MiB of deterministic repeated data.
    let mut chunk = vec![0u8; BENCHMARK_HASH_CHUNK];
    for (index, byte) in chunk.iter_mut().enumerate() {
        *byte = (index as u8).wrapping_mul(31).wrapping_add(7);
    }
    let hash_started = Instant::now();
    let mut hasher = blake3::Hasher::new();
    for _ in 0..BENCHMARK_HASH_ROUNDS {
        hasher.update(&chunk);
    }
    let _hash = hasher.finalize();
    let hash_elapsed = hash_started.elapsed().max(Duration::from_nanos(1));
    let hash_bytes = (BENCHMARK_HASH_CHUNK * BENCHMARK_HASH_ROUNDS) as f64;
    let hash_bytes_per_sec = hash_bytes / hash_elapsed.as_secs_f64();

    // JSON serialization round-trips through a representative metadata list.
    let items = (0..BENCHMARK_JSON_ITEMS)
        .map(benchmark_item)
        .collect::<Vec<_>>();
    let json_started = Instant::now();
    for _ in 0..BENCHMARK_JSON_ROUNDTRIPS {
        let encoded = serde_json::to_vec(&items).map_err(|error| error.to_string())?;
        let decoded: Vec<serde_json::Value> =
            serde_json::from_slice(&encoded).map_err(|error| error.to_string())?;
        std::hint::black_box(decoded);
    }
    let json_elapsed = json_started.elapsed().max(Duration::from_nanos(1));
    let json_roundtrips_per_sec = BENCHMARK_JSON_ROUNDTRIPS as f64 / json_elapsed.as_secs_f64();

    // Memory copy throughput using bounded 16 MiB buffers.
    let source = vec![0x5Au8; BENCHMARK_COPY_CHUNK];
    let mut destination = vec![0u8; BENCHMARK_COPY_CHUNK];
    let copy_started = Instant::now();
    for _ in 0..BENCHMARK_COPY_ROUNDS {
        destination.copy_from_slice(&source);
        std::hint::black_box(&destination);
    }
    let copy_elapsed = copy_started.elapsed().max(Duration::from_nanos(1));
    let copy_bytes_per_sec =
        (BENCHMARK_COPY_CHUNK * BENCHMARK_COPY_ROUNDS) as f64 / copy_elapsed.as_secs_f64();

    let metrics = BenchmarkMetrics {
        score: geometric_score(
            hash_bytes_per_sec,
            json_roundtrips_per_sec,
            copy_bytes_per_sec,
        ),
        hash_bytes_per_sec,
        json_roundtrips_per_sec,
        copy_bytes_per_sec,
        duration_ms: started.elapsed().as_millis() as u64,
    };
    let mut record = base_record("benchmark");
    record.benchmark = Some(metrics);
    let alerts = record_with_regression(record.clone());
    let message = format_benchmark_status(&record, &alerts);
    lock_lab().last_benchmark_message = Some(message.clone());
    tracing::info!("{message}");
    Ok(message)
}

fn format_benchmark_status(record: &PerformanceRecord, alerts: &[RegressionAlert]) -> String {
    let Some(metrics) = &record.benchmark else {
        return "Performance Lab: benchmark recorded".to_owned();
    };
    let baseline = if alerts.is_empty() {
        "baseline recorded".to_owned()
    } else {
        alerts
            .iter()
            .map(|alert| alert.message.clone())
            .collect::<Vec<_>>()
            .join("; ")
    };
    format!(
        "Performance Lab: score {:.2}, hash {:.0} MiB/s, JSON {:.0} rt/s, copy {:.1} GiB/s — {}",
        metrics.score,
        metrics.hash_bytes_per_sec / (1024.0 * 1024.0),
        metrics.json_roundtrips_per_sec,
        metrics.copy_bytes_per_sec / (1024.0 * 1024.0 * 1024.0),
        baseline
    )
}

pub fn summary_json() -> serde_json::Value {
    let history = load_history();
    let latest = |kind: &str| {
        history
            .iter()
            .rev()
            .find(|record| record.kind == kind)
            .cloned()
    };
    let state = lock_lab();
    serde_json::json!({
        "enabled": true,
        "history_file": history_path().to_string_lossy(),
        "record_count": history.len(),
        "latest_startup": latest("startup"),
        "latest_session": latest("session"),
        "latest_benchmark": latest("benchmark"),
        "latest_speed_test": latest("speed_test"),
        "last_benchmark_message": state.last_benchmark_message,
        "last_regressions": state.regressions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(kind: &str) -> PerformanceRecord {
        let mut record = base_record(kind);
        record.recorded_at = 1;
        record
    }

    #[test]
    fn startup_regression_requires_ratio_and_absolute_delta() {
        let mut previous = record("startup");
        previous.startup_ms = Some(500);
        previous.working_set_bytes = Some(200 * 1024 * 1024);
        let mut within_noise = previous.clone();
        within_noise.startup_ms = Some(560); // +12%
        within_noise.working_set_bytes = Some(210 * 1024 * 1024);
        assert!(compare_startup(&previous, &within_noise).is_empty());

        let mut regressed = previous.clone();
        regressed.startup_ms = Some(700); // +40%
        regressed.working_set_bytes = Some(300 * 1024 * 1024); // +50%
        let alerts = compare_startup(&previous, &regressed);
        assert_eq!(alerts.len(), 2);
        assert!(alerts.iter().any(|alert| alert.metric == "startup_ms"));
        assert!(
            alerts
                .iter()
                .any(|alert| alert.metric == "startup_working_set_bytes")
        );
    }

    #[test]
    fn session_memory_regression_uses_peak() {
        let mut previous = record("session");
        previous.peak_working_set_bytes = Some(500 * 1024 * 1024);
        let mut current = previous.clone();
        current.peak_working_set_bytes = Some(700 * 1024 * 1024);
        assert_eq!(compare_session(&previous, &current).len(), 1);
        current.peak_working_set_bytes = Some(540 * 1024 * 1024);
        assert!(compare_session(&previous, &current).is_empty());
    }

    #[test]
    fn benchmark_regression_detects_throughput_drop() {
        let metrics = BenchmarkMetrics {
            score: 100.0,
            hash_bytes_per_sec: 1_000_000_000.0,
            json_roundtrips_per_sec: 100.0,
            copy_bytes_per_sec: 10_000_000_000.0,
            duration_ms: 100,
        };
        let mut previous = record("benchmark");
        previous.benchmark = Some(metrics.clone());
        let mut current = previous.clone();
        if let Some(current_metrics) = current.benchmark.as_mut() {
            current_metrics.score = 70.0;
            current_metrics.hash_bytes_per_sec = 1_000_000_000.0;
        }
        let alerts = compare_benchmark(&previous, &current);
        assert!(alerts.iter().any(|alert| alert.metric == "benchmark_score"));
        assert!(
            !alerts
                .iter()
                .any(|alert| alert.metric == "hash_bytes_per_sec")
        );
    }

    #[test]
    fn legacy_performance_records_without_network_field_remain_readable() {
        let mut value = serde_json::to_value(base_record("startup")).expect("serialize");
        value.as_object_mut().expect("object").remove("network");
        let parsed: PerformanceRecord =
            serde_json::from_value(value).expect("legacy record should parse");
        assert!(parsed.network.is_none());
        assert_eq!(parsed.kind, "startup");
    }

    #[test]
    fn geometric_score_is_monotonic() {
        assert!(geometric_score(2.0, 2.0, 2.0) > geometric_score(1.0, 1.0, 1.0));
        assert!(geometric_score(0.0, 0.0, 0.0).is_finite());
    }

    #[test]
    fn history_compaction_keeps_the_newest_half() {
        let mut history = (0..=MAX_HISTORY_RECORDS)
            .map(|index| {
                let mut item = record("session");
                item.recorded_at = index as i64;
                item
            })
            .collect::<Vec<_>>();
        assert!(compact_history(&mut history));
        assert_eq!(history.len(), MAX_HISTORY_RECORDS / 2);
        assert_eq!(
            history.last().map(|item| item.recorded_at),
            Some(MAX_HISTORY_RECORDS as i64)
        );
        let mut short = vec![record("session")];
        assert!(!compact_history(&mut short));
        assert_eq!(short.len(), 1);
    }

    #[test]
    fn history_writes_replace_atomically_without_leaving_temp_files() {
        let dir = std::env::temp_dir().join(format!(
            "rustystremio-performance-lab-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("lab.jsonl");
        let first = vec![record("startup")];
        write_history_to(&path, &first).expect("write initial history");
        let second = vec![record("benchmark"), record("session")];
        write_history_to(&path, &second).expect("replace history");

        let loaded = std::fs::read_to_string(&path).expect("read history");
        assert_eq!(loaded.lines().count(), 2);
        assert!(loaded.contains("\"kind\":\"benchmark\""));
        let entries: Vec<String> = std::fs::read_dir(&dir)
            .expect("read temp dir")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(entries, vec!["lab.jsonl".to_owned()]);
        let _ = std::fs::remove_dir_all(dir);
    }
}
