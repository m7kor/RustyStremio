use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

pub const SUBTITLE_STYLE_SETTING_KEY: &str = "subtitle_style_v1";
pub const SUBTITLE_SYNC_SETTING_KEY: &str = "subtitle_sync_v1";

pub const SUBTITLE_FONT_OPTIONS: &[&str] = &[
    "",
    "Arial",
    "Segoe UI",
    "Tahoma",
    "Noto Sans Arabic",
    "Noto Sans",
    "Roboto",
    "Cairo",
    "Tajawal",
    "Amiri",
    "Dubai",
    "Times New Roman",
    "Verdana",
];

pub const SUBTITLE_FONT_LABELS: &[&str] = &[
    "Default",
    "Arial",
    "Segoe UI",
    "Tahoma",
    "Noto Sans Arabic",
    "Noto Sans",
    "Roboto",
    "Cairo",
    "Tajawal",
    "Amiri",
    "Dubai",
    "Times New Roman",
    "Verdana",
];

pub const SUBTITLE_TEXT_COLORS: &[&str] = &[
    "#FFFFFF", "#FFE066", "#7FE3FF", "#98F5B1", "#FFB86C", "#FF9ECD",
];

pub const SUBTITLE_BORDER_COLORS: &[&str] = &["#000000", "#1F2937", "#0B3D91", "#3B0764"];

pub const SUBTITLE_BACK_COLORS: &[&str] = &["#000000", "#0F172A", "#1E1E2E", "#374151"];

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct SubtitleStyle {
    pub font: String,
    pub text_color: String,
    pub border_color: String,
    pub border_size: f32,
    pub shadow_offset: f32,
    pub back_color: String,
    pub back_opacity: f32,
    pub override_ass: bool,
    pub show_style_panel: bool,
}

impl Default for SubtitleStyle {
    fn default() -> Self {
        Self {
            font: String::new(),
            text_color: "#FFFFFF".to_owned(),
            border_color: "#000000".to_owned(),
            border_size: 2.0,
            shadow_offset: 1.0,
            back_color: "#000000".to_owned(),
            back_opacity: 0.0,
            override_ass: false,
            show_style_panel: false,
        }
    }
}

impl SubtitleStyle {
    pub fn sanitized(&self) -> Self {
        let sanitize_hex = |raw: &str, fallback: &str| -> String {
            let trimmed = raw.trim();
            if trimmed.len() == 7
                && trimmed.starts_with('#')
                && trimmed[1..].bytes().all(|b| b.is_ascii_hexdigit())
            {
                trimmed.to_ascii_uppercase()
            } else {
                fallback.to_owned()
            }
        };
        let font = if SUBTITLE_FONT_OPTIONS.iter().any(|opt| *opt == self.font) {
            self.font.clone()
        } else {
            String::new()
        };
        Self {
            font,
            text_color: sanitize_hex(&self.text_color, "#FFFFFF"),
            border_color: sanitize_hex(&self.border_color, "#000000"),
            border_size: self.border_size.clamp(0.0, 6.0),
            shadow_offset: self.shadow_offset.clamp(0.0, 6.0),
            back_color: sanitize_hex(&self.back_color, "#000000"),
            back_opacity: self.back_opacity.clamp(0.0, 100.0),
            override_ass: self.override_ass,
            show_style_panel: self.show_style_panel,
        }
    }

    pub fn mpv_ass_override(&self) -> &'static str {
        if self.override_ass { "force" } else { "no" }
    }

    pub fn font_index(&self) -> i32 {
        SUBTITLE_FONT_OPTIONS
            .iter()
            .position(|opt| *opt == self.font)
            .unwrap_or(0) as i32
    }

    /// Formats `sub-back-color` as `#AARRGGBB` for libmpv.
    pub fn mpv_back_color(&self) -> String {
        let clean = self.sanitized();
        let alpha = ((clean.back_opacity / 100.0) * 255.0)
            .round()
            .clamp(0.0, 255.0) as u8;
        let rgb = clean.back_color.trim_start_matches('#');
        format!("#{alpha:02X}{rgb}")
    }

    pub fn mpv_border_style(&self) -> &'static str {
        if self.back_opacity > 0.5 {
            "background-box"
        } else {
            "outline-and-shadow"
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct SubtitleSyncSettings {
    pub auto_sync: bool,
    pub recheck_every_3m: bool,
    pub voice_sync: bool,
}

impl Default for SubtitleSyncSettings {
    fn default() -> Self {
        Self {
            auto_sync: true,
            recheck_every_3m: true,
            voice_sync: true,
        }
    }
}

pub async fn load_style_for_active_profile() -> SubtitleStyle {
    let Ok(profile_id) = crate::profiles::active_profile_id().await else {
        return SubtitleStyle::default();
    };
    let Ok(Some(raw)) = crate::profiles::setting(&profile_id, SUBTITLE_STYLE_SETTING_KEY).await
    else {
        return SubtitleStyle::default();
    };
    serde_json::from_str::<SubtitleStyle>(&raw)
        .map(|style| style.sanitized())
        .unwrap_or_default()
}

static STYLE_SAVE_SEQUENCE: AtomicU64 = AtomicU64::new(0);
static STYLE_WRITTEN_SEQUENCE: AtomicU64 = AtomicU64::new(0);
static STYLE_SAVE_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

fn style_save_lock() -> &'static tokio::sync::Mutex<()> {
    STYLE_SAVE_LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

/// Coalesces rapid appearance edits so an older spawned write cannot finish
/// after a newer one and resurrect a stale subtitle style.
pub fn schedule_style_save(style: SubtitleStyle) {
    let sequence = STYLE_SAVE_SEQUENCE.fetch_add(1, Ordering::AcqRel) + 1;
    tokio::spawn(async move {
        let _guard = style_save_lock().lock().await;
        if sequence < STYLE_WRITTEN_SEQUENCE.load(Ordering::Acquire) {
            return;
        }
        save_style_for_active_profile(style).await;
        STYLE_WRITTEN_SEQUENCE.fetch_max(sequence, Ordering::AcqRel);
    });
}

pub async fn save_style_for_active_profile(style: SubtitleStyle) {
    let Ok(profile_id) = crate::profiles::active_profile_id().await else {
        return;
    };
    let clean = style.sanitized();
    if let Ok(json) = serde_json::to_string(&clean)
        && let Err(error) =
            crate::profiles::set_setting(&profile_id, SUBTITLE_STYLE_SETTING_KEY, &json).await
    {
        tracing::warn!(%error, "failed to persist subtitle style");
    }
}

pub async fn load_sync_for_active_profile() -> SubtitleSyncSettings {
    let Ok(profile_id) = crate::profiles::active_profile_id().await else {
        return SubtitleSyncSettings::default();
    };
    let Ok(Some(raw)) = crate::profiles::setting(&profile_id, SUBTITLE_SYNC_SETTING_KEY).await
    else {
        return SubtitleSyncSettings::default();
    };
    serde_json::from_str::<SubtitleSyncSettings>(&raw).unwrap_or_default()
}

pub async fn save_sync_for_active_profile(settings: SubtitleSyncSettings) {
    let Ok(profile_id) = crate::profiles::active_profile_id().await else {
        return;
    };
    if let Ok(json) = serde_json::to_string(&settings)
        && let Err(error) =
            crate::profiles::set_setting(&profile_id, SUBTITLE_SYNC_SETTING_KEY, &json).await
    {
        tracing::warn!(%error, "failed to persist subtitle sync settings");
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SyncEstimate {
    pub offset_ms: i64,
    pub matched_cues: usize,
    pub confidence: f64,
}

/// Decodes UTF-8 (with optional BOM) or falls back cleanly to lossy ASCII/Latin-1
/// for timestamp extraction. Timestamps in SRT/VTT/ASS are always ASCII, so
/// cue start times are always preserved even for legacy Windows-1256 Arabic files.
pub fn parse_subtitle_cue_starts(bytes: &[u8]) -> Vec<f64> {
    let text = String::from_utf8_lossy(bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let mut starts = Vec::new();

    for line in text.lines() {
        let trimmed = line.trim();
        if let Some((left, right)) = trimmed.split_once("-->") {
            let right_time = right.split_whitespace().next().unwrap_or(right);
            if let (Some(start), Some(end)) = (parse_timestamp(left), parse_timestamp(right_time))
                && end - start >= 0.35
            {
                starts.push(start);
            }
        } else if let Some(rest) = trimmed.strip_prefix("Dialogue:") {
            let mut fields = rest.splitn(4, ',');
            let _layer = fields.next();
            if let (Some(start_raw), Some(end_raw)) = (fields.next(), fields.next())
                && let (Some(start), Some(end)) =
                    (parse_timestamp(start_raw), parse_timestamp(end_raw))
                && end - start >= 0.35
            {
                starts.push(start);
            }
        }
    }

    starts.sort_by(|a, b| a.total_cmp(b));
    starts.dedup_by(|a, b| (*a - *b).abs() < 0.05);
    starts
}

fn parse_timestamp(raw: &str) -> Option<f64> {
    let cleaned = raw.trim().replace(',', ".");
    let mut parts = cleaned.split(':');
    let first = parts.next()?;
    let second = parts.next()?;
    let (hours, minutes, seconds) = match parts.next() {
        Some(third) => (
            first.parse::<f64>().ok()?,
            second.parse::<f64>().ok()?,
            third.parse::<f64>().ok()?,
        ),
        None => (0.0, first.parse::<f64>().ok()?, second.parse::<f64>().ok()?),
    };
    if !hours.is_finite() || !minutes.is_finite() || !seconds.is_finite() {
        return None;
    }
    Some(hours * 3600.0 + minutes * 60.0 + seconds)
}

/// Estimates the delay (in milliseconds) to apply to `target` so its dialogue
/// onsets align with `reference`. Uses 100 ms histogram voting over ±15 s
/// followed by median refinement and a strict confidence check.
pub fn estimate_subtitle_offset_ms(reference: &[f64], target: &[f64]) -> Option<SyncEstimate> {
    const MAX_SHIFT_SECS: f64 = 15.0;
    const BIN_WIDTH_SECS: f64 = 0.1;
    const NUM_BINS: usize = ((MAX_SHIFT_SECS * 2.0) / BIN_WIDTH_SECS) as usize + 1;
    const MIN_MATCHED_CUES: usize = 8;
    const MIN_PEAK_RATIO: f64 = 2.0;

    if reference.len() < MIN_MATCHED_CUES || target.len() < MIN_MATCHED_CUES {
        return None;
    }

    let ref_sample = &reference[..reference.len().min(300)];
    let tgt_sample = &target[..target.len().min(300)];
    let mut bins = vec![0u32; NUM_BINS];

    // Two-pointer window over sorted cue starts avoids O(n^2) work.
    let mut start_idx = 0usize;
    for &t in tgt_sample {
        while start_idx < ref_sample.len() && ref_sample[start_idx] < t - MAX_SHIFT_SECS {
            start_idx += 1;
        }
        let mut idx = start_idx;
        while idx < ref_sample.len() && ref_sample[idx] <= t + MAX_SHIFT_SECS {
            let delta = ref_sample[idx] - t;
            let bin = ((delta + MAX_SHIFT_SECS) / BIN_WIDTH_SECS).round() as isize;
            if (0..NUM_BINS as isize).contains(&bin) {
                bins[bin as usize] = bins[bin as usize].saturating_add(1);
            }
            idx += 1;
        }
    }

    // Score each bin with a 3-bin kernel so slight jitter doesn't split a peak.
    let mut best_bin = 0usize;
    let mut best_score = 0u32;
    let mut scores = Vec::with_capacity(NUM_BINS);
    for i in 0..NUM_BINS {
        let left = if i > 0 { bins[i - 1] } else { 0 };
        let right = if i + 1 < NUM_BINS { bins[i + 1] } else { 0 };
        let score = left + bins[i] * 2 + right;
        scores.push(score);
        if score > best_score {
            best_score = score;
            best_bin = i;
        }
    }
    if best_score == 0 {
        return None;
    }

    let mut sorted_scores = scores;
    sorted_scores.sort_unstable();
    let median_noise = sorted_scores[sorted_scores.len() / 2].max(1) as f64;
    let confidence = best_score as f64 / median_noise;
    if confidence < MIN_PEAK_RATIO {
        return None;
    }

    let coarse_shift = best_bin as f64 * BIN_WIDTH_SECS - MAX_SHIFT_SECS;
    let mut inliers = Vec::new();
    let mut r_idx = 0usize;
    for &t in tgt_sample {
        let shifted = t + coarse_shift;
        while r_idx < ref_sample.len() && ref_sample[r_idx] < shifted - 0.5 {
            r_idx += 1;
        }
        let mut best_delta: Option<f64> = None;
        let mut scan = r_idx;
        while scan < ref_sample.len() && ref_sample[scan] <= shifted + 0.5 {
            let delta = ref_sample[scan] - t;
            if best_delta
                .is_none_or(|prev| (delta - coarse_shift).abs() < (prev - coarse_shift).abs())
            {
                best_delta = Some(delta);
            }
            scan += 1;
        }
        if let Some(delta) = best_delta {
            inliers.push(delta);
        }
    }
    if inliers.len() < MIN_MATCHED_CUES {
        return None;
    }

    inliers.sort_by(|a, b| a.total_cmp(b));
    let median_secs = inliers[inliers.len() / 2];
    let rounded_ms = ((median_secs * 1000.0) / 50.0).round() as i64 * 50;
    Some(SyncEstimate {
        offset_ms: rounded_ms.clamp(-15_000, 15_000),
        matched_cues: inliers.len(),
        confidence,
    })
}

pub fn format_offset_seconds(offset_ms: i64) -> String {
    let secs = offset_ms as f64 / 1000.0;
    if offset_ms == 0 {
        "0.00s".to_owned()
    } else if offset_ms > 0 {
        format!("+{secs:.2}s")
    } else {
        format!("{secs:.2}s")
    }
}

pub async fn compute_offset_from_sources(
    reference_url: &str,
    target_url: &str,
) -> Result<SyncEstimate, String> {
    let ref_bytes = read_subtitle_source(reference_url).await?;
    let tgt_bytes = read_subtitle_source(target_url).await?;
    let ref_cues = parse_subtitle_cue_starts(&ref_bytes);
    let tgt_cues = parse_subtitle_cue_starts(&tgt_bytes);
    estimate_subtitle_offset_ms(&ref_cues, &tgt_cues)
        .ok_or_else(|| "Not enough matching dialogue cues to auto-sync reliably".to_owned())
}

const MAX_REMOTE_SUBTITLE_BYTES: usize = 8 * 1024 * 1024;
const MAX_REMOTE_SUBTITLE_ENTRIES: usize = 32;
const MAX_REMOTE_SUBTITLE_TOTAL_BYTES: usize = 32 * 1024 * 1024;
const REMOTE_SUBTITLE_TTL: Duration = Duration::from_secs(30 * 60);
const DEFAULT_RATE_LIMIT_COOLDOWN: Duration = Duration::from_secs(30);
const MIN_RATE_LIMIT_COOLDOWN: Duration = Duration::from_secs(5);
const MAX_RATE_LIMIT_COOLDOWN: Duration = Duration::from_secs(300);

struct CachedRemoteSubtitle {
    bytes: Vec<u8>,
    stored_at: Instant,
    last_used: Instant,
}

#[derive(Default)]
struct RemoteSubtitleCache {
    entries: HashMap<String, CachedRemoteSubtitle>,
    cooldowns: HashMap<String, Instant>,
    total_bytes: usize,
}

static REMOTE_SUBTITLE_CACHE: OnceLock<Mutex<RemoteSubtitleCache>> = OnceLock::new();
static REMOTE_SUBTITLE_LOCKS: OnceLock<Mutex<HashMap<String, Weak<tokio::sync::Mutex<()>>>>> =
    OnceLock::new();

fn remote_cache() -> std::sync::MutexGuard<'static, RemoteSubtitleCache> {
    REMOTE_SUBTITLE_CACHE
        .get_or_init(|| Mutex::new(RemoteSubtitleCache::default()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn cached_remote_subtitle(url: &str) -> Option<Vec<u8>> {
    let mut cache = remote_cache();
    let now = Instant::now();
    let expired = cache
        .entries
        .iter()
        .filter(|(_, entry)| now.duration_since(entry.stored_at) >= REMOTE_SUBTITLE_TTL)
        .map(|(key, _)| key.clone())
        .collect::<Vec<_>>();
    for key in expired {
        if let Some(entry) = cache.entries.remove(&key) {
            cache.total_bytes = cache.total_bytes.saturating_sub(entry.bytes.len());
        }
    }
    if let Some(entry) = cache.entries.get_mut(url) {
        entry.last_used = now;
        return Some(entry.bytes.clone());
    }
    None
}

fn store_remote_subtitle(url: String, bytes: Vec<u8>) {
    let mut cache = remote_cache();
    let now = Instant::now();
    if cache.entries.contains_key(&url) {
        return;
    }
    while cache.entries.len() >= MAX_REMOTE_SUBTITLE_ENTRIES
        || cache.total_bytes.saturating_add(bytes.len()) > MAX_REMOTE_SUBTITLE_TOTAL_BYTES
    {
        let Some(oldest) = cache
            .entries
            .iter()
            .min_by_key(|(_, entry)| entry.last_used)
            .map(|(key, _)| key.clone())
        else {
            break;
        };
        if let Some(removed) = cache.entries.remove(&oldest) {
            cache.total_bytes = cache.total_bytes.saturating_sub(removed.bytes.len());
        }
    }
    cache.total_bytes = cache.total_bytes.saturating_add(bytes.len());
    cache.entries.insert(
        url,
        CachedRemoteSubtitle {
            bytes,
            stored_at: now,
            last_used: now,
        },
    );
}

fn remote_rate_limit_remaining(url: &str) -> Option<Duration> {
    let mut cache = remote_cache();
    let now = Instant::now();
    let until = *cache.cooldowns.get(url)?;
    if until <= now {
        cache.cooldowns.remove(url);
        None
    } else {
        Some(until.saturating_duration_since(now))
    }
}

fn remember_remote_rate_limit(url: &str, cooldown: Duration) {
    let cooldown = cooldown.clamp(MIN_RATE_LIMIT_COOLDOWN, MAX_RATE_LIMIT_COOLDOWN);
    remote_cache()
        .cooldowns
        .insert(url.to_owned(), Instant::now() + cooldown);
}

fn retry_after_duration(headers: &reqwest::header::HeaderMap) -> Duration {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or(DEFAULT_RATE_LIMIT_COOLDOWN)
        .clamp(MIN_RATE_LIMIT_COOLDOWN, MAX_RATE_LIMIT_COOLDOWN)
}

async fn remote_subtitle_lock(url: &str) -> tokio::sync::OwnedMutexGuard<()> {
    let lock = {
        let mut map = REMOTE_SUBTITLE_LOCKS
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.retain(|_, weak| weak.strong_count() > 0);
        if let Some(existing) = map.get(url).and_then(Weak::upgrade) {
            existing
        } else {
            let created = Arc::new(tokio::sync::Mutex::new(()));
            map.insert(url.to_owned(), Arc::downgrade(&created));
            created
        }
    };
    lock.lock_owned().await
}

async fn fetch_remote_subtitle(source: &str, parsed: &url::Url) -> Result<Vec<u8>, String> {
    let key = parsed.as_str().to_owned();
    if let Some(bytes) = cached_remote_subtitle(&key) {
        return Ok(bytes);
    }
    if let Some(remaining) = remote_rate_limit_remaining(&key) {
        return Err(format!(
            "Subtitle server rate-limited this download; retrying in {}s",
            remaining.as_secs().max(1)
        ));
    }
    let _flight = remote_subtitle_lock(&key).await;
    if let Some(bytes) = cached_remote_subtitle(&key) {
        return Ok(bytes);
    }
    if let Some(remaining) = remote_rate_limit_remaining(&key) {
        return Err(format!(
            "Subtitle server rate-limited this download; retrying in {}s",
            remaining.as_secs().max(1)
        ));
    }
    let mut req = crate::http_clients::api()
        .get(parsed.clone())
        .timeout(Duration::from_secs(12));
    if let Some(token) = core_env::embedded_server_token_for(source) {
        req = req.header("x-stremio-token", token);
    }
    let mut resp = req.send().await.map_err(|e| e.to_string())?;
    let status = resp.status();
    if status.as_u16() == 429 {
        let cooldown = retry_after_duration(resp.headers());
        remember_remote_rate_limit(&key, cooldown);
        return Err(format!(
            "Subtitle server rate-limited the download (HTTP 429). Retrying in {}s.",
            cooldown.as_secs()
        ));
    }
    if !status.is_success() {
        return Err(format!("Subtitle download failed (HTTP {status})"));
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
        if buf.len().saturating_add(chunk.len()) > MAX_REMOTE_SUBTITLE_BYTES {
            return Err("Subtitle file exceeds 8 MiB limit".to_owned());
        }
        buf.extend_from_slice(&chunk);
    }
    store_remote_subtitle(key, buf.clone());
    Ok(buf)
}

pub(crate) async fn read_subtitle_source(source: &str) -> Result<Vec<u8>, String> {
    if let Ok(parsed) = url::Url::parse(source) {
        if parsed.scheme() == "file" {
            let path = parsed
                .to_file_path()
                .map_err(|()| "Invalid local subtitle path".to_owned())?;
            return read_local_capped(&path, MAX_REMOTE_SUBTITLE_BYTES).await;
        }
        if matches!(parsed.scheme(), "http" | "https") {
            return fetch_remote_subtitle(source, &parsed).await;
        }
    }
    let path = std::path::Path::new(source);
    if path.is_file() {
        return read_local_capped(path, MAX_REMOTE_SUBTITLE_BYTES).await;
    }
    Err("Unsupported subtitle source".to_owned())
}

pub fn is_text_subtitle_codec(codec: Option<&str>) -> bool {
    let Some(codec) = codec.map(|c| c.trim().to_ascii_lowercase()) else {
        return false;
    };
    matches!(
        codec.as_str(),
        "subrip" | "srt" | "ass" | "ssa" | "webvtt" | "mov_text" | "text" | "utf8"
    )
}

pub fn find_ffmpeg_executable() -> Option<std::path::PathBuf> {
    let name = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    let tools_candidate = crate::paths::get()
        .streaming_server()
        .join("tools")
        .join(name);
    if tools_candidate.is_file() {
        return Some(tools_candidate);
    }
    std::env::var_os("PATH").and_then(|path_var| {
        std::env::split_paths(&path_var)
            .map(|dir| dir.join(name))
            .find(|candidate| candidate.is_file())
    })
}

/// Extracts up to the first 10 minutes of cue start times from an embedded text
/// subtitle track (`subtitle_ordinal` = 0-based subtitle stream index) using
/// `ffmpeg`. Never blocks indefinitely or consumes unbounded memory.
pub async fn extract_embedded_subtitle_cues(
    media_path: &str,
    subtitle_ordinal: usize,
) -> Result<Vec<f64>, String> {
    use tokio::io::AsyncReadExt;
    const MAX_FFMPEG_SUB_BYTES: usize = 2 * 1024 * 1024;
    const FFMPEG_TIMEOUT_SECS: u64 = 15;

    if media_path.starts_with('-') || media_path.trim().is_empty() {
        return Err("Invalid media path".to_owned());
    }
    let ffmpeg = find_ffmpeg_executable().ok_or_else(|| "ffmpeg not available".to_owned())?;
    let mut cmd = tokio::process::Command::new(ffmpeg);
    cmd.args([
        "-nostdin",
        "-loglevel",
        "error",
        "-i",
        media_path,
        "-t",
        "600",
        "-map",
        &format!("0:s:{subtitle_ordinal}"),
        "-f",
        "srt",
        "pipe:1",
    ])
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::null())
    .kill_on_drop(true);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("failed to spawn ffmpeg: {e}"))?;
    let Some(mut stdout) = child.stdout.take() else {
        return Err("ffmpeg stdout pipe unavailable".to_owned());
    };
    let read_result =
        tokio::time::timeout(std::time::Duration::from_secs(FFMPEG_TIMEOUT_SECS), async {
            let mut buf = Vec::new();
            (&mut stdout)
                .take((MAX_FFMPEG_SUB_BYTES + 1) as u64)
                .read_to_end(&mut buf)
                .await
                .map_err(|e| e.to_string())?;
            if buf.len() > MAX_FFMPEG_SUB_BYTES {
                return Err("Embedded subtitle output exceeded 2 MiB limit".to_owned());
            }
            let status = child.wait().await.map_err(|e| e.to_string())?;
            if !status.success() {
                return Err(format!("ffmpeg exited with status {status}"));
            }
            Ok::<Vec<u8>, String>(buf)
        })
        .await
        .map_err(|_| "Embedded subtitle extraction timed out".to_owned())??;

    let cues = parse_subtitle_cue_starts(&read_result);
    if cues.is_empty() {
        return Err("No text cues found in embedded track".to_owned());
    }
    Ok(cues)
}

pub async fn compute_offset_against_embedded(
    media_path: &str,
    embedded_subtitle_ordinal: usize,
    target_source: &str,
) -> Result<SyncEstimate, String> {
    let ref_cues = extract_embedded_subtitle_cues(media_path, embedded_subtitle_ordinal).await?;
    let target_bytes = read_subtitle_source(target_source).await?;
    let target_cues = parse_subtitle_cue_starts(&target_bytes);
    estimate_subtitle_offset_ms(&ref_cues, &target_cues)
        .ok_or_else(|| "Not enough matching cues vs embedded track".to_owned())
}

async fn read_local_capped(path: &std::path::Path, max_bytes: usize) -> Result<Vec<u8>, String> {
    let meta = tokio::fs::metadata(path).await.map_err(|e| e.to_string())?;
    if meta.len() as usize > max_bytes {
        return Err("Subtitle file exceeds 8 MiB limit".to_owned());
    }
    tokio::fs::read(path).await.map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_after_header_is_parsed_and_clamped() {
        let mut headers = reqwest::header::HeaderMap::new();
        assert_eq!(retry_after_duration(&headers), DEFAULT_RATE_LIMIT_COOLDOWN);
        headers.insert(reqwest::header::RETRY_AFTER, "120".parse().expect("header"));
        assert_eq!(retry_after_duration(&headers), Duration::from_secs(120));
        headers.insert(reqwest::header::RETRY_AFTER, "1".parse().expect("header"));
        assert_eq!(retry_after_duration(&headers), MIN_RATE_LIMIT_COOLDOWN);
        headers.insert(
            reqwest::header::RETRY_AFTER,
            "9999".parse().expect("header"),
        );
        assert_eq!(retry_after_duration(&headers), MAX_RATE_LIMIT_COOLDOWN);
    }

    #[test]
    fn remote_subtitle_cache_is_bounded_and_expires() {
        let url = format!("https://test.invalid/{}", uuid::Uuid::new_v4());
        let payload = b"1\n00:00:01,000 --> 00:00:02,000\nHello\n".to_vec();
        store_remote_subtitle(url.clone(), payload.clone());
        assert_eq!(cached_remote_subtitle(&url), Some(payload));
        for index in 0..(MAX_REMOTE_SUBTITLE_ENTRIES + 4) {
            store_remote_subtitle(
                format!("https://test.invalid/cache-{index}"),
                vec![b'x'; 1024],
            );
        }
        let cache = remote_cache();
        assert!(cache.entries.len() <= MAX_REMOTE_SUBTITLE_ENTRIES);
        assert!(cache.total_bytes <= MAX_REMOTE_SUBTITLE_TOTAL_BYTES);
    }

    #[test]
    fn parses_srt_vtt_and_ass_cue_starts() {
        let srt = "\u{feff}1\n00:00:01,500 --> 00:00:03,000\nHello\n\n2\n00:00:05,000 --> 00:00:05,100\nnoise\n\n3\n00:00:10,250 --> 00:00:12,000\nWorld\n";
        assert_eq!(parse_subtitle_cue_starts(srt.as_bytes()), vec![1.5, 10.25]);

        let vtt = "WEBVTT\n\n00:02.000 --> 00:04.000\nShort\n";
        assert_eq!(parse_subtitle_cue_starts(vtt.as_bytes()), vec![2.0]);

        let ass = "Dialogue: 0,0:01:02.50,0:01:05.00,Default,,0,0,0,,Line\n";
        assert_eq!(parse_subtitle_cue_starts(ass.as_bytes()), vec![62.5]);
    }

    #[test]
    fn legacy_non_utf8_arabic_srt_still_parses_timestamps() {
        let mut bytes = b"1\n00:00:04,200 --> 00:00:06,000\n".to_vec();
        bytes.extend_from_slice(&[0xc7, 0xe1, 0xd3, 0xe1, 0xc7, 0xe3]);
        bytes.push(b'\n');
        assert_eq!(parse_subtitle_cue_starts(&bytes), vec![4.2]);
    }

    #[test]
    fn estimates_positive_and_negative_subtitle_offsets_with_outliers() {
        let reference = vec![
            10.0, 14.2, 18.7, 23.1, 27.5, 32.0, 36.4, 41.0, 45.8, 50.3, 55.1, 60.0,
        ];
        // Target runs 1.75s early, so positive +1750ms delay aligns it.
        let mut early: Vec<f64> = reference.iter().map(|t| t - 1.75).collect();
        early.push(90.0); // outlier
        let est = estimate_subtitle_offset_ms(&reference, &early).expect("positive estimate");
        assert!((est.offset_ms - 1750).abs() <= 50, "got {}", est.offset_ms);

        // Target runs 2.40s late, so negative -2400ms delay aligns it.
        let late: Vec<f64> = reference.iter().map(|t| t + 2.40).collect();
        let est = estimate_subtitle_offset_ms(&reference, &late).expect("negative estimate");
        assert!(
            (est.offset_ms - (-2400)).abs() <= 50,
            "got {}",
            est.offset_ms
        );
    }

    #[test]
    fn rejects_insufficient_or_uncorrelated_cues() {
        assert!(estimate_subtitle_offset_ms(&[1.0, 2.0], &[1.0, 2.0]).is_none());
        let a = vec![1.0, 5.0, 11.0, 19.0, 29.0, 43.0, 61.0, 83.0, 109.0];
        let b = vec![2.3, 8.7, 17.9, 31.2, 47.4, 67.8, 91.1, 118.6, 149.9];
        assert!(estimate_subtitle_offset_ms(&a, &b).is_none());
    }

    #[test]
    fn style_formats_mpv_back_color_and_border_style() {
        let mut style = SubtitleStyle::default();
        assert_eq!(style.mpv_border_style(), "outline-and-shadow");
        assert_eq!(style.mpv_back_color(), "#00000000");

        style.back_color = "#1e1e2e".to_owned();
        style.back_opacity = 50.0;
        assert_eq!(style.mpv_border_style(), "background-box");
        assert_eq!(style.mpv_back_color(), "#801E1E2E");
        assert_eq!(style.mpv_ass_override(), "no");
        style.override_ass = true;
        assert_eq!(style.mpv_ass_override(), "force");
    }

    #[test]
    fn distinguishes_text_and_bitmap_subtitle_codecs() {
        assert!(is_text_subtitle_codec(Some("subrip")));
        assert!(is_text_subtitle_codec(Some("ASS")));
        assert!(is_text_subtitle_codec(Some("webvtt")));
        assert!(!is_text_subtitle_codec(Some("hdmv_pgs_subtitle")));
        assert!(!is_text_subtitle_codec(Some("dvd_subtitle")));
        assert!(!is_text_subtitle_codec(None));
    }
}
