//! Reliability Monitor: bounded, low-overhead runtime telemetry.
//!
//! Samples the application process (working set, private bytes, CPU time,
//! handles and threads) every 30 seconds, writes a bounded JSON Lines journal
//! under `logs/reliability/`, and detects sustained memory growth across the
//! session without keeping unbounded history in memory.

use std::{
    io::Write as _,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, OnceLock},
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};

pub(crate) const SAMPLE_INTERVAL: Duration = Duration::from_secs(30);
const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;
const JOURNAL_ROTATION_SAMPLE_INTERVAL: u32 = 120; // check the journal size about once an hour
const MAX_RETAINED_SAMPLES: usize = 480; // 4 hours at 30 s; disk journal is rotated separately
const GROWTH_WARMUP: Duration = Duration::from_secs(60);
const GROWTH_STREAK_REQUIRED: u32 = 4;
const GROWTH_ABSOLUTE_MIN_BYTES: u64 = 64 * 1024 * 1024;
const GROWTH_RATIO: f64 = 0.30;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ReliabilitySample {
    pub timestamp: i64,
    pub elapsed_secs: u64,
    pub working_set_bytes: u64,
    pub private_bytes: Option<u64>,
    pub virtual_bytes: u64,
    pub cpu_percent: f32,
    pub cpu_time_ms: u64,
    pub threads: Option<u32>,
    pub handles: Option<u32>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ReliabilitySnapshot {
    pub session_id: String,
    pub version: &'static str,
    pub build_version: &'static str,
    pub started_at: i64,
    pub startup_ms: u64,
    pub baseline_working_set_bytes: u64,
    pub peak_working_set_bytes: u64,
    pub peak_cpu_percent: f32,
    pub latest: Option<ReliabilitySample>,
    pub sample_count: usize,
    pub warnings: Vec<String>,
    pub unclean_shutdowns: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SessionMarker {
    session_id: String,
    pid: u32,
    started_at: i64,
    clean: bool,
}

struct Sampler {
    system: System,
    pid: Pid,
}

impl Sampler {
    fn new() -> Self {
        let pid = Pid::from_u32(std::process::id());
        let mut system = System::new();
        let kind = Self::refresh_kind();
        system.refresh_processes_specifics(ProcessesToUpdate::Some(&[pid]), true, kind);
        Self { system, pid }
    }

    fn refresh_kind() -> ProcessRefreshKind {
        ProcessRefreshKind::nothing().with_cpu().with_memory()
    }

    fn sample(&mut self) -> ProcessMetrics {
        let kind = Self::refresh_kind();
        self.system
            .refresh_processes_specifics(ProcessesToUpdate::Some(&[self.pid]), true, kind);
        let process = self.system.process(self.pid);
        let (mut working_set, mut virtual_bytes, mut cpu_percent, mut cpu_time_ms) =
            (0u64, 0u64, 0.0f32, 0u64);
        if let Some(process) = process {
            working_set = process.memory();
            virtual_bytes = process.virtual_memory();
            cpu_percent = process.cpu_usage();
            cpu_time_ms = process.accumulated_cpu_time();
        }
        let (handles, threads, private_bytes) = os_process_details();
        if working_set == 0
            && let Some(private) = private_bytes
        {
            working_set = private;
        }
        ProcessMetrics {
            working_set_bytes: working_set,
            private_bytes,
            virtual_bytes,
            cpu_percent,
            cpu_time_ms,
            threads,
            handles,
        }
    }
}

struct ProcessMetrics {
    working_set_bytes: u64,
    private_bytes: Option<u64>,
    virtual_bytes: u64,
    cpu_percent: f32,
    cpu_time_ms: u64,
    threads: Option<u32>,
    handles: Option<u32>,
}

#[derive(Default)]
struct MonitorState {
    inner: Option<InnerState>,
}

struct InnerState {
    session_id: String,
    startup_ms: u64,
    started_at: i64,
    started_instant: Instant,
    baseline_working_set: u64,
    peak_working_set: u64,
    peak_cpu_percent: f32,
    samples: Vec<ReliabilitySample>,
    warnings: Vec<String>,
    unclean_shutdowns: u32,
    growth_streak: u32,
    growth_warned: bool,
    samples_since_rotation_check: u32,
    sampler: Sampler,
    task: Option<tokio::task::JoinHandle<()>>,
}

static MONITOR: OnceLock<Mutex<MonitorState>> = OnceLock::new();

fn monitor() -> &'static Mutex<MonitorState> {
    MONITOR.get_or_init(|| Mutex::new(MonitorState::default()))
}

fn lock_monitor() -> MutexGuard<'static, MonitorState> {
    monitor()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn reliability_dir() -> PathBuf {
    crate::paths::get().logs().join("reliability")
}

fn samples_path() -> PathBuf {
    reliability_dir().join("samples.jsonl")
}

fn marker_path() -> PathBuf {
    reliability_dir().join("session.json")
}

fn unix_timestamp() -> i64 {
    chrono::Utc::now().timestamp()
}

fn format_bytes(bytes: u64) -> String {
    let mib = bytes as f64 / (1024.0 * 1024.0);
    if mib >= 1024.0 {
        format!("{:.2} GiB", mib / 1024.0)
    } else {
        format!("{mib:.1} MiB")
    }
}

fn append_json_line(path: &Path, value: &impl Serialize) {
    let Ok(line) = serde_json::to_string(value) else {
        return;
    };
    if let Some(parent) = path.parent()
        && let Err(error) = std::fs::create_dir_all(parent)
    {
        tracing::debug!(%error, path = %parent.display(), "could not create reliability directory");
        return;
    }
    match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        Ok(mut file) => {
            if let Err(error) = writeln!(file, "{line}") {
                tracing::debug!(%error, path = %path.display(), "could not append reliability sample");
            }
        }
        Err(error) => {
            tracing::debug!(%error, path = %path.display(), "could not open reliability journal");
        }
    }
}

fn rotate_if_exceeds(path: &Path, max_bytes: u64) {
    let Ok(metadata) = std::fs::metadata(path) else {
        return;
    };
    if metadata.len() <= max_bytes {
        return;
    }
    let rotated = path.with_extension("jsonl.1");
    if rotated.exists() {
        let _ = std::fs::remove_file(&rotated);
    }
    if let Err(error) = std::fs::rename(path, &rotated) {
        tracing::debug!(%error, "could not rotate reliability journal");
    }
}

fn rotate_if_needed(path: &Path) {
    rotate_if_exceeds(path, MAX_LOG_BYTES);
}

fn write_marker(marker: &SessionMarker) -> anyhow::Result<()> {
    let dir = reliability_dir();
    std::fs::create_dir_all(&dir)?;
    let path = marker_path();
    let temporary = dir.join(format!(".session-{}.tmp", uuid::Uuid::new_v4().simple()));
    let bytes = serde_json::to_vec_pretty(marker)?;
    std::fs::write(&temporary, bytes)?;
    if let Err(error) = std::fs::rename(&temporary, &path) {
        let _ = std::fs::remove_file(&temporary);
        return Err(error.into());
    }
    Ok(())
}

fn previous_unclean_shutdown() -> (bool, u32) {
    let path = marker_path();
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return (false, 0);
    };
    match serde_json::from_str::<SessionMarker>(&raw) {
        Ok(marker) => {
            let unclean = !marker.clean;
            (unclean, if unclean { 1 } else { 0 })
        }
        Err(_) => (true, 1),
    }
}

/// Starts the background sampler once per process.
pub fn start(startup_ms: u64) {
    let mut state = lock_monitor();
    if state.inner.is_some() {
        return;
    }

    let _ = std::fs::create_dir_all(reliability_dir());
    rotate_if_needed(&samples_path());
    let (previous_unclean, unclean_shutdowns) = previous_unclean_shutdown();
    let session_id = uuid::Uuid::new_v4().to_string();
    let started_at = unix_timestamp();
    let mut sampler = Sampler::new();
    let initial = sampler.sample();
    let first_sample = ReliabilitySample {
        timestamp: started_at,
        elapsed_secs: 0,
        working_set_bytes: initial.working_set_bytes,
        private_bytes: initial.private_bytes,
        virtual_bytes: initial.virtual_bytes,
        cpu_percent: initial.cpu_percent,
        cpu_time_ms: initial.cpu_time_ms,
        threads: initial.threads,
        handles: initial.handles,
    };
    if previous_unclean {
        tracing::warn!(
            session_id = %session_id,
            "previous session ended without a clean Reliability Monitor shutdown"
        );
    }
    let marker = SessionMarker {
        session_id: session_id.clone(),
        pid: std::process::id(),
        started_at,
        clean: false,
    };
    if let Err(error) = write_marker(&marker) {
        tracing::debug!(%error, "could not write reliability session marker");
    }
    append_json_line(
        &samples_path(),
        &serde_json::json!({
            "event": "session_start",
            "session_id": session_id,
            "pid": std::process::id(),
            "version": env!("CARGO_PKG_VERSION"),
            "build_version": env!("STREMIO_BUILD_VERSION"),
            "startup_ms": startup_ms,
            "unclean_previous": previous_unclean,
        }),
    );
    append_json_line(&samples_path(), &first_sample);

    let baseline = first_sample.working_set_bytes;
    state.inner = Some(InnerState {
        session_id,
        startup_ms,
        started_at,
        started_instant: Instant::now(),
        baseline_working_set: baseline,
        peak_working_set: baseline,
        peak_cpu_percent: first_sample.cpu_percent,
        samples: vec![first_sample],
        warnings: Vec::new(),
        unclean_shutdowns,
        growth_streak: 0,
        growth_warned: false,
        samples_since_rotation_check: 0,
        sampler,
        task: Some(tokio::spawn(monitor_loop())),
    });
}

async fn monitor_loop() {
    let mut interval = tokio::time::interval(SAMPLE_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // The first tick resolves immediately; the startup sample already exists.
    interval.tick().await;
    loop {
        interval.tick().await;
        record_sample();
    }
}

fn record_sample() {
    let (sample, trim_warning, rotate_journal) = {
        let mut state = lock_monitor();
        let Some(inner) = state.inner.as_mut() else {
            return;
        };
        inner.samples_since_rotation_check = inner.samples_since_rotation_check.saturating_add(1);
        let rotate_journal = inner.samples_since_rotation_check >= JOURNAL_ROTATION_SAMPLE_INTERVAL;
        if rotate_journal {
            inner.samples_since_rotation_check = 0;
        }
        let metrics = inner.sampler.sample();
        let sample = ReliabilitySample {
            timestamp: unix_timestamp(),
            elapsed_secs: inner.started_instant.elapsed().as_secs(),
            working_set_bytes: metrics.working_set_bytes,
            private_bytes: metrics.private_bytes,
            virtual_bytes: metrics.virtual_bytes,
            cpu_percent: metrics.cpu_percent,
            cpu_time_ms: metrics.cpu_time_ms,
            threads: metrics.threads,
            handles: metrics.handles,
        };
        inner.peak_working_set = inner.peak_working_set.max(sample.working_set_bytes);
        inner.peak_cpu_percent = inner.peak_cpu_percent.max(sample.cpu_percent);
        if inner.samples.len() >= MAX_RETAINED_SAMPLES {
            inner.samples.remove(0);
        }
        inner.samples.push(sample.clone());
        let warning = evaluate_growth(
            inner.baseline_working_set,
            sample.working_set_bytes,
            inner.started_instant.elapsed() >= GROWTH_WARMUP,
            &mut inner.growth_streak,
            &mut inner.growth_warned,
        );
        let trim_warning = warning.map(|warning| {
            if !inner.warnings.contains(&warning) {
                inner.warnings.push(warning.clone());
            }
            (warning, inner.baseline_working_set)
        });
        (sample, trim_warning, rotate_journal)
    };
    if let Some((warning, baseline_bytes)) = trim_warning {
        // Trim outside the monitor lock so telemetry reads/writes do not block
        // while cached image buffers are invalidated.
        crate::image_cache::trim_memory_cache();
        tracing::warn!(
            working_set_bytes = sample.working_set_bytes,
            baseline_bytes,
            "{warning}"
        );
    }
    let path = samples_path();
    append_json_line(&path, &sample);
    if rotate_journal {
        rotate_if_needed(&path);
    }
}

/// Pure leak/growth heuristic: sustained growth over both an absolute floor
/// and a relative ratio, after a warm-up period, emits a single warning until
/// memory returns below the threshold.
fn evaluate_growth(
    baseline_bytes: u64,
    current_bytes: u64,
    warmup_complete: bool,
    streak: &mut u32,
    warned: &mut bool,
) -> Option<String> {
    if !warmup_complete {
        return None;
    }
    let threshold = baseline_bytes
        .saturating_add(GROWTH_ABSOLUTE_MIN_BYTES)
        .max((baseline_bytes as f64 * (1.0 + GROWTH_RATIO)) as u64);
    if current_bytes > threshold {
        *streak = streak.saturating_add(1);
        if *streak >= GROWTH_STREAK_REQUIRED && !*warned {
            *warned = true;
            return Some(format!(
                "sustained memory growth: working set {} above baseline {} for {} samples",
                format_bytes(current_bytes),
                format_bytes(baseline_bytes),
                *streak
            ));
        }
    } else {
        *streak = 0;
        if *warned && current_bytes <= baseline_bytes {
            *warned = false;
        }
    }
    None
}

pub fn snapshot() -> Option<ReliabilitySnapshot> {
    let state = lock_monitor();
    let inner = state.inner.as_ref()?;
    Some(ReliabilitySnapshot {
        session_id: inner.session_id.clone(),
        version: env!("CARGO_PKG_VERSION"),
        build_version: env!("STREMIO_BUILD_VERSION"),
        started_at: inner.started_at,
        startup_ms: inner.startup_ms,
        baseline_working_set_bytes: inner.baseline_working_set,
        peak_working_set_bytes: inner.peak_working_set,
        peak_cpu_percent: inner.peak_cpu_percent,
        latest: inner.samples.last().cloned(),
        sample_count: inner.samples.len(),
        warnings: inner.warnings.clone(),
        unclean_shutdowns: inner.unclean_shutdowns,
    })
}

pub fn summary_json() -> serde_json::Value {
    match snapshot() {
        Some(snapshot) => serde_json::to_value(snapshot).unwrap_or_else(|_| serde_json::json!({})),
        None => serde_json::json!({ "enabled": false }),
    }
}

pub fn summary_line() -> String {
    let Some(snapshot) = snapshot() else {
        return "Reliability Monitor is not active".to_owned();
    };
    let latest_rss = snapshot
        .latest
        .as_ref()
        .map(|sample| sample.working_set_bytes)
        .unwrap_or(snapshot.baseline_working_set_bytes);
    format!(
        "Reliability: {} now, {} peak, {} samples, {} warning(s), {} unclean shutdown(s)",
        format_bytes(latest_rss),
        format_bytes(snapshot.peak_working_set_bytes),
        snapshot.sample_count,
        snapshot.warnings.len(),
        snapshot.unclean_shutdowns
    )
}

/// Records a final sample, logs the summary, aborts the sampler and marks the
/// session as cleanly shut down.
pub fn shutdown() {
    let mut state = lock_monitor();
    let Some(inner) = state.inner.as_mut() else {
        return;
    };
    let metrics = inner.sampler.sample();
    let final_sample = ReliabilitySample {
        timestamp: unix_timestamp(),
        elapsed_secs: inner.started_instant.elapsed().as_secs(),
        working_set_bytes: metrics.working_set_bytes,
        private_bytes: metrics.private_bytes,
        virtual_bytes: metrics.virtual_bytes,
        cpu_percent: metrics.cpu_percent,
        cpu_time_ms: metrics.cpu_time_ms,
        threads: metrics.threads,
        handles: metrics.handles,
    };
    inner.peak_working_set = inner.peak_working_set.max(final_sample.working_set_bytes);
    inner.peak_cpu_percent = inner.peak_cpu_percent.max(final_sample.cpu_percent);
    let session_id = inner.session_id.clone();
    let summary = format!(
        "Reliability session ended: {} peak working set, {:.1}% peak CPU, {} samples, {} warning(s)",
        format_bytes(inner.peak_working_set),
        inner.peak_cpu_percent,
        inner.samples.len().saturating_add(1),
        inner.warnings.len()
    );
    if let Some(task) = inner.task.take() {
        task.abort();
    }
    append_json_line(&samples_path(), &final_sample);
    append_json_line(
        &samples_path(),
        &serde_json::json!({
            "event": "session_end",
            "session_id": session_id,
            "clean": true,
            "peak_working_set_bytes": inner.peak_working_set,
            "peak_cpu_percent": inner.peak_cpu_percent,
            "warnings": inner.warnings,
            "unclean_shutdowns": inner.unclean_shutdowns,
        }),
    );
    if let Err(error) = write_marker(&SessionMarker {
        session_id,
        pid: std::process::id(),
        started_at: inner.started_at,
        clean: true,
    }) {
        tracing::debug!(%error, "could not mark reliability session clean");
    }
    tracing::info!("{summary}");
    state.inner = None;
}

#[cfg(windows)]
fn os_process_details() -> (Option<u32>, Option<u32>, Option<u64>) {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::ProcessStatus::{
        K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};

    // SAFETY: `GetCurrentProcess` returns a read-only pseudo-handle that needs
    // no closing and is valid for the calling process.
    let process = unsafe { GetCurrentProcess() };
    let mut handles = None;
    let mut handles_value = 0u32;
    // SAFETY: `process` is the valid pseudo-handle and `handles_value` is a
    // valid writable u32 out-parameter for the synchronous call.
    if unsafe { GetProcessHandleCount(process, &mut handles_value) } != 0 {
        handles = Some(handles_value);
    }
    let mut counters = PROCESS_MEMORY_COUNTERS_EX {
        cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        ..Default::default()
    };
    let mut private = None;
    // SAFETY: `counters` is properly sized via `cb` and writable for the call;
    // `process` is the current-process pseudo-handle.
    if unsafe {
        K32GetProcessMemoryInfo(
            process,
            (&mut counters as *mut PROCESS_MEMORY_COUNTERS_EX).cast(),
            counters.cb,
        )
    } != 0
    {
        private = Some(counters.PrivateUsage as u64);
    }
    // SAFETY: The snapshot handle is checked against INVALID_HANDLE_VALUE and
    // closed before returning; `entry` is a correctly sized THREADENTRY32.
    let threads = unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            None
        } else {
            let pid = std::process::id();
            let mut entry = THREADENTRY32 {
                dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
                ..Default::default()
            };
            let mut count = 0u32;
            if Thread32First(snapshot, &mut entry) != 0 {
                loop {
                    if entry.th32OwnerProcessID == pid {
                        count = count.saturating_add(1);
                    }
                    if Thread32Next(snapshot, &mut entry) == 0 {
                        break;
                    }
                }
            }
            CloseHandle(snapshot);
            Some(count)
        }
    };
    (handles, threads, private)
}

#[cfg(not(windows))]
fn os_process_details() -> (Option<u32>, Option<u32>, Option<u64>) {
    let threads = std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status.lines().find_map(|line| {
                line.strip_prefix("Threads:")
                    .and_then(|value| value.trim().parse::<u32>().ok())
            })
        });
    let handles = std::fs::read_dir("/proc/self/fd")
        .ok()
        .map(|entries| entries.count() as u32);
    (handles, threads, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn growth_warns_only_after_warmup_and_sustained_samples() {
        let mut streak = 0;
        let mut warned = false;
        let baseline = 200 * 1024 * 1024;
        let high = baseline + GROWTH_ABSOLUTE_MIN_BYTES + 1;
        assert!(evaluate_growth(baseline, high, false, &mut streak, &mut warned).is_none());
        for _ in 0..(GROWTH_STREAK_REQUIRED - 1) {
            assert!(evaluate_growth(baseline, high, true, &mut streak, &mut warned).is_none());
        }
        assert!(evaluate_growth(baseline, high, true, &mut streak, &mut warned).is_some());
        assert!(warned);
        assert!(evaluate_growth(baseline, high, true, &mut streak, &mut warned).is_none());
        assert!(evaluate_growth(baseline, baseline, true, &mut streak, &mut warned).is_none());
        assert!(!warned);
    }

    #[test]
    fn growth_threshold_respects_relative_ratio() {
        let mut streak = 0;
        let mut warned = false;
        let baseline = 4 * 1024 * 1024 * 1024; // 4 GiB
        let just_below = (baseline as f64 * (1.0 + GROWTH_RATIO)) as u64 - 1;
        let above = (baseline as f64 * (1.0 + GROWTH_RATIO)) as u64 + 1;
        assert!(evaluate_growth(baseline, just_below, true, &mut streak, &mut warned).is_none());
        assert_eq!(streak, 0);
        for _ in 0..GROWTH_STREAK_REQUIRED {
            let _ = evaluate_growth(baseline, above, true, &mut streak, &mut warned);
        }
        assert!(warned);
    }

    #[test]
    fn oversized_reliability_journal_rotates_to_a_single_backup() {
        let dir = std::env::temp_dir().join(format!(
            "rustystremio-reliability-rotate-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("samples.jsonl");
        std::fs::write(&path, b"0123456789").expect("write journal");
        rotate_if_exceeds(&path, 4);
        assert!(!path.exists());
        assert_eq!(
            std::fs::read_to_string(dir.join("samples.jsonl.1")).expect("rotated"),
            "0123456789"
        );
        std::fs::write(&path, b"abcdef").expect("second journal");
        rotate_if_exceeds(&path, 4);
        assert!(!path.exists());
        assert_eq!(
            std::fs::read_to_string(dir.join("samples.jsonl.1")).expect("rotated"),
            "abcdef"
        );
        std::fs::write(&path, b"ok").expect("small journal");
        rotate_if_exceeds(&path, 4);
        assert!(path.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn session_marker_round_trip_marks_unclean() {
        let dir = std::env::temp_dir().join(format!(
            "rustystremio-reliability-test-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let marker = SessionMarker {
            session_id: "test".to_owned(),
            pid: 1,
            started_at: 2,
            clean: false,
        };
        let path = dir.join("session.json");
        std::fs::write(&path, serde_json::to_vec(&marker).expect("serialize")).expect("write");
        let parsed: SessionMarker =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read")).expect("parse");
        assert!(!parsed.clean);
        let _ = std::fs::remove_dir_all(dir);
    }
}
