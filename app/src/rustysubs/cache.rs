use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{Mutex, MutexGuard, OnceLock},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use super::{RustySubsSettings, library, subdl};

const RESOLUTION_INDEX_FILE: &str = "resolutions.json";
const RESOLUTION_INDEX_VERSION: u32 = 2;
const CONTENT_DIR_NAME: &str = "SubDL";
const MAX_RESOLUTION_ENTRIES: usize = 2000;
const MAX_CONTENT_TOTAL_BYTES: u64 = 256 * 1024 * 1024;
const CONTENT_GC_INTERVAL_SECS: u64 = 60 * 60;
const UNREFERENCED_CONTENT_MAX_AGE_SECS: i64 = 7 * 24 * 60 * 60;

pub(crate) const LOCAL_RESOLUTION_TTL_SECS: i64 = 24 * 60 * 60;
pub(crate) const REMOTE_RESOLUTION_TTL_SECS: i64 = 7 * 24 * 60 * 60;

static INDEX_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static LAST_CONTENT_GC: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();

#[derive(Clone, Debug)]
pub(crate) struct ResolutionFingerprint {
    profile_id: String,
    title_key: String,
    aliases_key: String,
    year: u32,
    season: u32,
    episode: u32,
    is_series: bool,
    source_kind: String,
    release_group: String,
    duration_bucket: i64,
    fps_bucket: i32,
    prefer_local: bool,
    auto_download: bool,
    roots_digest: String,
}

impl ResolutionFingerprint {
    pub(crate) fn new(
        query: &library::MediaQuery,
        settings: &RustySubsSettings,
        duration_secs: f64,
        fps: f32,
    ) -> Self {
        let mut aliases: Vec<String> = query
            .aliases
            .iter()
            .map(|alias| library::normalize_title_key(alias))
            .filter(|alias| !alias.is_empty())
            .collect();
        aliases.sort();
        aliases.dedup();
        let mut roots: Vec<String> = settings
            .roots
            .iter()
            .map(|root| root.trim().replace('\\', "/").to_lowercase())
            .collect();
        roots.sort();
        roots.dedup();
        let roots_digest = blake3::hash(roots.join("\n").as_bytes())
            .to_hex()
            .to_string();
        let duration_bucket = if duration_secs.is_finite() && duration_secs > 0.0 {
            (duration_secs / 30.0).round() as i64
        } else {
            0
        };
        let fps_bucket = if fps.is_finite() && fps > 0.0 {
            (fps * 100.0).round() as i32
        } else {
            0
        };
        Self {
            profile_id: String::new(),
            title_key: library::normalize_title_key(&query.title),
            aliases_key: aliases.join("|"),
            year: query.year,
            season: if query.is_series { query.season } else { 0 },
            episode: if query.is_series { query.episode } else { 0 },
            is_series: query.is_series,
            source_kind: subdl::source_kind_from_name(&query.source_name)
                .unwrap_or_default()
                .to_owned(),
            release_group: subdl::release_group_from_name(&query.source_name).to_lowercase(),
            duration_bucket,
            fps_bucket,
            prefer_local: settings.prefer_local,
            auto_download: settings.auto_download,
            roots_digest,
        }
    }

    pub(crate) fn with_profile(mut self, profile_id: &str) -> Self {
        self.profile_id = profile_id.trim().to_owned();
        self
    }

    pub(crate) fn key(&self) -> String {
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"rustysubs-resolution-v2\0");
        for value in [
            self.profile_id.as_str(),
            self.title_key.as_str(),
            self.aliases_key.as_str(),
            self.source_kind.as_str(),
            self.release_group.as_str(),
            self.roots_digest.as_str(),
        ] {
            hasher.update(&(value.len() as u64).to_le_bytes());
            hasher.update(value.as_bytes());
        }
        for value in [self.year, self.season, self.episode] {
            hasher.update(&value.to_le_bytes());
        }
        for flag in [self.is_series, self.prefer_local, self.auto_download] {
            hasher.update(&[u8::from(flag)]);
        }
        hasher.update(&self.duration_bucket.to_le_bytes());
        hasher.update(&self.fps_bucket.to_le_bytes());
        hasher.finalize().to_hex().to_string()
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ResolvedSubtitle {
    pub(crate) bytes: Vec<u8>,
    pub(crate) format: String,
    pub(crate) label: String,
    pub(crate) provider: String,
    pub(crate) score: Option<i32>,
    pub(crate) cues: usize,
    pub(crate) arabic_ratio: f32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ResolutionEntry {
    fingerprint_key: String,
    content_hash: String,
    format: String,
    label: String,
    provider: String,
    score: Option<i32>,
    cues: usize,
    arabic_ratio: f32,
    created_at: i64,
    ttl_secs: i64,
}

impl ResolutionEntry {
    fn is_expired(&self, now: i64) -> bool {
        now.saturating_sub(self.created_at) >= self.ttl_secs.max(1)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ResolutionIndex {
    version: u32,
    entries: HashMap<String, ResolutionEntry>,
}

impl Default for ResolutionIndex {
    fn default() -> Self {
        Self {
            version: RESOLUTION_INDEX_VERSION,
            entries: HashMap::new(),
        }
    }
}

fn lock_index() -> MutexGuard<'static, ()> {
    INDEX_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn index_path(data_root: &Path) -> PathBuf {
    data_root.join(RESOLUTION_INDEX_FILE)
}

fn index_backup_path(path: &Path) -> PathBuf {
    path.with_extension("json.bak")
}

fn load_index(data_root: &Path) -> ResolutionIndex {
    let path = index_path(data_root);
    for candidate in [&path, &index_backup_path(&path)] {
        let Ok(raw) = fs::read_to_string(candidate) else {
            continue;
        };
        if let Ok(index) = serde_json::from_str::<ResolutionIndex>(&raw)
            && index.version == RESOLUTION_INDEX_VERSION
        {
            return index;
        }
    }
    ResolutionIndex::default()
}

fn save_index(data_root: &Path, index: &ResolutionIndex) -> Result<(), String> {
    fs::create_dir_all(data_root).map_err(|error| error.to_string())?;
    let serialized = serde_json::to_vec(index).map_err(|error| error.to_string())?;
    let destination = index_path(data_root);
    let temporary = data_root.join(format!(
        ".{RESOLUTION_INDEX_FILE}.{}.tmp",
        uuid::Uuid::new_v4()
    ));
    fs::write(&temporary, serialized).map_err(|error| error.to_string())?;
    let backup = index_backup_path(&destination);
    if destination.exists() {
        let _ = fs::remove_file(&backup);
        if fs::rename(&destination, &backup).is_err() {
            let _ = fs::remove_file(&temporary);
            return Err("could not rotate previous resolution index".to_owned());
        }
    }
    if let Err(error) = fs::rename(&temporary, &destination) {
        let _ = fs::rename(&backup, &destination);
        let _ = fs::remove_file(&temporary);
        return Err(error.to_string());
    }
    let _ = fs::remove_file(&backup);
    Ok(())
}

pub(crate) fn extension_for_format(format: &str) -> &'static str {
    match format.to_ascii_lowercase().as_str() {
        "ass" => "ass",
        "ssa" => "ssa",
        "vtt" => "vtt",
        _ => "srt",
    }
}

pub(crate) fn content_path(data_root: &Path, content_hash: &str, format: &str) -> PathBuf {
    data_root
        .join(CONTENT_DIR_NAME)
        .join(format!("{content_hash}.{}", extension_for_format(format)))
}

pub(crate) fn store_content(
    data_root: &Path,
    bytes: &[u8],
    format: &str,
) -> Result<(String, PathBuf), String> {
    let content_hash = blake3::hash(bytes).to_hex().to_string();
    let destination = content_path(data_root, &content_hash, format);
    if destination.is_file() {
        return Ok((content_hash, destination));
    }
    let directory = data_root.join(CONTENT_DIR_NAME);
    fs::create_dir_all(&directory).map_err(|error| error.to_string())?;
    let temporary = directory.join(format!(".{content_hash}.{}.tmp", uuid::Uuid::new_v4()));
    fs::write(&temporary, bytes).map_err(|error| error.to_string())?;
    match fs::rename(&temporary, &destination) {
        Ok(()) => Ok((content_hash, destination)),
        Err(_) if destination.is_file() => {
            let _ = fs::remove_file(&temporary);
            Ok((content_hash, destination))
        }
        Err(error) => {
            let _ = fs::remove_file(&temporary);
            Err(error.to_string())
        }
    }
}

fn load_content(data_root: &Path, content_hash: &str, format: &str) -> Option<Vec<u8>> {
    let path = content_path(data_root, content_hash, format);
    let bytes = fs::read(path).ok()?;
    if bytes.is_empty() {
        return None;
    }
    let actual = blake3::hash(&bytes).to_hex().to_string();
    (actual == content_hash).then_some(bytes)
}

pub(crate) fn lookup(
    data_root: &Path,
    fingerprint: &ResolutionFingerprint,
    now: i64,
) -> Option<ResolvedSubtitle> {
    let key = fingerprint.key();
    let _guard = lock_index();
    let mut index = load_index(data_root);
    let entry = index.entries.get(&key)?.clone();
    if entry.is_expired(now) {
        return None;
    }
    let Some(bytes) = load_content(data_root, &entry.content_hash, &entry.format) else {
        index.entries.remove(&key);
        let _ = save_index(data_root, &index);
        return None;
    };
    Some(ResolvedSubtitle {
        bytes,
        format: entry.format,
        label: entry.label,
        provider: entry.provider,
        score: entry.score,
        cues: entry.cues,
        arabic_ratio: entry.arabic_ratio,
    })
}

pub(crate) fn invalidate_provider(data_root: &Path, provider: &str) {
    let _guard = lock_index();
    let mut index = load_index(data_root);
    let before = index.entries.len();
    index.entries.retain(|_, entry| entry.provider != provider);
    if index.entries.len() != before {
        let _ = save_index(data_root, &index);
    }
}

pub(crate) fn remember(
    data_root: &Path,
    fingerprint: &ResolutionFingerprint,
    resolved: &ResolvedSubtitle,
    ttl_secs: i64,
    now: i64,
) -> Result<(), String> {
    if resolved.bytes.is_empty() {
        return Err("refusing to cache an empty subtitle".to_owned());
    }
    let (content_hash, _) = store_content(data_root, &resolved.bytes, &resolved.format)?;
    let key = fingerprint.key();
    {
        let _guard = lock_index();
        let mut index = load_index(data_root);
        index.entries.retain(|_, entry| !entry.is_expired(now));
        index.entries.insert(
            key.clone(),
            ResolutionEntry {
                fingerprint_key: key,
                content_hash,
                format: resolved.format.clone(),
                label: resolved.label.clone(),
                provider: resolved.provider.clone(),
                score: resolved.score,
                cues: resolved.cues,
                arabic_ratio: resolved.arabic_ratio,
                created_at: now,
                ttl_secs,
            },
        );
        if index.entries.len() > MAX_RESOLUTION_ENTRIES {
            let mut order: Vec<(i64, String)> = index
                .entries
                .values()
                .map(|entry| (entry.created_at, entry.fingerprint_key.clone()))
                .collect();
            order.sort_unstable();
            let remove_count = index.entries.len().saturating_sub(MAX_RESOLUTION_ENTRIES);
            for (_, stale_key) in order.into_iter().take(remove_count) {
                index.entries.remove(&stale_key);
            }
        }
        save_index(data_root, &index)?;
    }
    maybe_gc_content(data_root, now);
    Ok(())
}

fn directory_usage(directory: &Path) -> (usize, u64) {
    let Ok(entries) = fs::read_dir(directory) else {
        return (0, 0);
    };
    let mut files = 0usize;
    let mut bytes = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() {
            files += 1;
            bytes =
                bytes.saturating_add(entry.metadata().map(|metadata| metadata.len()).unwrap_or(0));
        }
    }
    (files, bytes)
}

pub(crate) fn usage(data_root: &Path) -> (usize, usize, u64) {
    let entries = {
        let _guard = lock_index();
        let index = load_index(data_root);
        index.entries.len()
    };
    let (files, bytes) = directory_usage(&data_root.join(CONTENT_DIR_NAME));
    (entries, files, bytes)
}

pub(crate) fn clear_download_cache(data_root: &Path) {
    {
        let _guard = lock_index();
        let path = index_path(data_root);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(index_backup_path(&path));
    }
    let _ = fs::remove_dir_all(data_root.join(CONTENT_DIR_NAME));
}

fn maybe_gc_content(data_root: &Path, now: i64) {
    let slot = LAST_CONTENT_GC.get_or_init(|| Mutex::new(None));
    let mut last = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(previous) = *last
        && previous.elapsed().as_secs() < CONTENT_GC_INTERVAL_SECS
    {
        return;
    }
    *last = Some(Instant::now());
    drop(last);
    gc_content_once(data_root, now);
}

fn gc_content_once(data_root: &Path, now: i64) {
    let directory = data_root.join(CONTENT_DIR_NAME);
    let Ok(entries) = fs::read_dir(&directory) else {
        return;
    };
    let mut files = HashMap::<String, (PathBuf, u64)>::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let metadata = entry.metadata().ok();
        let size = metadata
            .as_ref()
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        let modified = metadata
            .and_then(|metadata| metadata.modified().ok())
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|duration| duration.as_secs() as i64)
            .unwrap_or(now);
        if name.starts_with('.') && name.ends_with(".tmp") {
            if now.saturating_sub(modified) > 3600 {
                let _ = fs::remove_file(&path);
            }
            continue;
        }
        let content_hash = name.split('.').next().unwrap_or_default().to_owned();
        files.insert(content_hash, (path, size));
    }

    let _guard = lock_index();
    let mut index = load_index(data_root);
    let before = index.entries.len();
    index.entries.retain(|_, entry| !entry.is_expired(now));
    let referenced: HashSet<String> = index
        .entries
        .values()
        .map(|entry| entry.content_hash.clone())
        .collect();
    for (content_hash, (path, _)) in &files {
        if !referenced.contains(content_hash) {
            let modified = fs::metadata(path)
                .ok()
                .and_then(|metadata| metadata.modified().ok())
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|duration| duration.as_secs() as i64)
                .unwrap_or(now);
            if now.saturating_sub(modified) > UNREFERENCED_CONTENT_MAX_AGE_SECS {
                let _ = fs::remove_file(path);
            }
        }
    }

    let mut total: u64 = referenced
        .iter()
        .filter_map(|content_hash| files.get(content_hash).map(|(_, size)| *size))
        .sum();
    if total > MAX_CONTENT_TOTAL_BYTES {
        let mut order: Vec<(i64, String, String)> = index
            .entries
            .iter()
            .map(|(key, entry)| (entry.created_at, key.clone(), entry.content_hash.clone()))
            .collect();
        order.sort_unstable();
        for (_, key, content_hash) in order {
            if total <= MAX_CONTENT_TOTAL_BYTES {
                break;
            }
            index.entries.remove(&key);
            if !index
                .entries
                .values()
                .any(|entry| entry.content_hash == content_hash)
                && let Some((path, size)) = files.get(&content_hash)
                && fs::remove_file(path).is_ok()
            {
                total = total.saturating_sub(*size);
            }
        }
    }
    if index.entries.len() != before {
        let _ = save_index(data_root, &index);
    }
}

pub(crate) fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> RustySubsSettings {
        RustySubsSettings {
            auto_download: true,
            prefer_local: true,
            save_to_library: false,
            roots: vec!["C:\\Subs".to_owned()],
        }
    }

    fn query() -> library::MediaQuery {
        library::MediaQuery {
            title: "Breaking Bad".to_owned(),
            year: 2008,
            season: 2,
            episode: 5,
            is_series: true,
            source_name: "Breaking.Bad.S02E05.1080p.WEB-DL".to_owned(),
            ..library::MediaQuery::default()
        }
    }

    #[test]
    fn fingerprint_changes_with_media_and_settings_but_is_stable() {
        let query = query();
        let settings = settings();
        let first = ResolutionFingerprint::new(&query, &settings, 2700.0, 23.976);
        let second = ResolutionFingerprint::new(&query, &settings, 2700.0, 23.976);
        assert_eq!(first.key(), second.key());

        let mut different_episode = query.clone();
        different_episode.episode = 6;
        let episode_key =
            ResolutionFingerprint::new(&different_episode, &settings, 2700.0, 23.976).key();
        assert_ne!(first.key(), episode_key);

        let mut no_local = settings.clone();
        no_local.prefer_local = false;
        let settings_key = ResolutionFingerprint::new(&query, &no_local, 2700.0, 23.976).key();
        assert_ne!(first.key(), settings_key);

        let mut other_root = settings;
        other_root.roots = vec!["D:\\Subs".to_owned()];
        let root_key = ResolutionFingerprint::new(&query, &other_root, 2700.0, 23.976).key();
        assert_ne!(first.key(), root_key);

        let profile_a =
            ResolutionFingerprint::new(&query, &other_root, 2700.0, 23.976).with_profile("a");
        let profile_b =
            ResolutionFingerprint::new(&query, &other_root, 2700.0, 23.976).with_profile("b");
        assert_ne!(profile_a.key(), profile_b.key());
    }

    #[test]
    fn resolution_cache_roundtrips_and_rejects_corrupt_content() {
        let root = std::env::temp_dir().join(format!("rustysubs-cache-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).expect("temp root");
        let fingerprint = ResolutionFingerprint::new(&query(), &settings(), 0.0, 0.0);
        let resolved = ResolvedSubtitle {
            bytes: b"1\n00:00:01,000 --> 00:00:02,000\nHello\n".to_vec(),
            format: "srt".to_owned(),
            label: "Local SRT".to_owned(),
            provider: "Local library".to_owned(),
            score: Some(82),
            cues: 1,
            arabic_ratio: 0.0,
        };
        assert!(lookup(&root, &fingerprint, 100).is_none());
        remember(&root, &fingerprint, &resolved, 60, 100).expect("remember");
        let cached = lookup(&root, &fingerprint, 120).expect("cached");
        assert_eq!(cached.bytes, resolved.bytes);
        assert_eq!(cached.label, "Local SRT");
        assert_eq!(cached.score, Some(82));
        assert!(lookup(&root, &fingerprint, 200).is_none());

        let (hash, path) = store_content(&root, &resolved.bytes, "srt").expect("store content");
        let digest_path = content_path(&root, &hash, "srt");
        assert_eq!(path, digest_path);
        fs::write(&digest_path, b"corrupted").expect("corrupt");
        assert!(lookup(&root, &fingerprint, 120).is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn usage_and_clear_remove_cached_content_and_decisions() {
        let root = std::env::temp_dir().join(format!("rustysubs-usage-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).expect("temp root");
        let fingerprint = ResolutionFingerprint::new(&query(), &settings(), 0.0, 0.0);
        let resolved = ResolvedSubtitle {
            bytes: b"subtitle bytes".to_vec(),
            format: "srt".to_owned(),
            label: "Test".to_owned(),
            provider: "Local library".to_owned(),
            score: Some(50),
            cues: 12,
            arabic_ratio: 1.0,
        };
        let now = unix_now();
        remember(&root, &fingerprint, &resolved, 3600, now).expect("remember");
        let (decisions, files, bytes) = usage(&root);
        assert_eq!(decisions, 1);
        assert_eq!(files, 1);
        assert!(bytes >= resolved.bytes.len() as u64);
        clear_download_cache(&root);
        assert_eq!(usage(&root), (0, 0, 0));
        assert!(lookup(&root, &fingerprint, now).is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn gc_removes_old_unreferenced_content_and_keeps_referenced_files() {
        let root = std::env::temp_dir().join(format!("rustysubs-gc-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).expect("temp root");
        let fingerprint = ResolutionFingerprint::new(&query(), &settings(), 0.0, 0.0);
        let resolved = ResolvedSubtitle {
            bytes: b"referenced subtitle".to_vec(),
            format: "srt".to_owned(),
            label: "Local SRT".to_owned(),
            provider: "Local library".to_owned(),
            score: Some(70),
            cues: 10,
            arabic_ratio: 1.0,
        };
        let now = unix_now();
        remember(&root, &fingerprint, &resolved, 1_000_000_000, now).expect("remember");
        let referenced_hash = blake3::hash(&resolved.bytes).to_hex().to_string();
        let referenced_path = content_path(&root, &referenced_hash, "srt");
        let (_, orphan_path) = store_content(&root, b"orphan subtitle", "srt").expect("orphan");
        assert!(referenced_path.exists());
        assert!(orphan_path.exists());
        gc_content_once(&root, now + UNREFERENCED_CONTENT_MAX_AGE_SECS + 10);
        assert!(referenced_path.exists());
        assert!(!orphan_path.exists());
        let _ = fs::remove_dir_all(&root);
    }
}
