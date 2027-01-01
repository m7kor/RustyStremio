mod cache;
mod formats;
mod library;
mod pipeline;
mod preview;
mod subdl;
mod sync;

use std::{
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::Duration,
};

use credential_store::{CredentialRef, CredentialStore, SecretKind, SecretValue};
use serde::{Deserialize, Serialize};
use slint::{ComponentHandle, ModelRc, VecModel};

use crate::{AppModel, MainWindow, RustySubsItem};
use core_env::DesktopEnv;
use stremio_core::{models::common::Loadable, runtime::Runtime};

const SETTINGS_KEY: &str = "rustysubs_v1";
const CACHE_DIR_NAME: &str = "rustysubs";

static CREDENTIAL_STORE: OnceLock<Arc<dyn CredentialStore>> = OnceLock::new();
static SCAN_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct RustySubsSettings {
    pub auto_download: bool,
    pub prefer_local: bool,
    pub save_to_library: bool,
    pub roots: Vec<String>,
}

impl Default for RustySubsSettings {
    fn default() -> Self {
        Self {
            auto_download: true,
            prefer_local: true,
            save_to_library: false,
            roots: Vec::new(),
        }
    }
}

pub(crate) fn install_credentials(store: Arc<dyn CredentialStore>) {
    let _ = CREDENTIAL_STORE.set(store);
}

fn credential_store() -> Option<&'static Arc<dyn CredentialStore>> {
    CREDENTIAL_STORE.get()
}

fn subdl_reference(profile_id: &str) -> Result<CredentialRef, String> {
    CredentialRef::new(format!("provider/{profile_id}/subdl")).map_err(|error| error.to_string())
}

async fn active_profile_id() -> Option<String> {
    crate::profiles::active_profile_id()
        .await
        .ok()
        .map(|profile| profile.as_str().to_owned())
}

async fn load_settings_for(profile_id: &str) -> RustySubsSettings {
    let Ok(profile_id) = crate::profiles::ProfileId::parse(profile_id.to_owned()) else {
        return RustySubsSettings::default();
    };
    match crate::profiles::setting(&profile_id, SETTINGS_KEY).await {
        Ok(Some(raw)) => serde_json::from_str::<RustySubsSettings>(&raw)
            .map(sanitize_settings)
            .unwrap_or_default(),
        _ => RustySubsSettings::default(),
    }
}

async fn save_settings_for(profile_id: &str, settings: &RustySubsSettings) -> Result<(), String> {
    let profile_id = crate::profiles::ProfileId::parse(profile_id.to_owned())
        .map_err(|error| error.to_string())?;
    let clean = sanitize_settings(settings.clone());
    let json = serde_json::to_string(&clean).map_err(|error| error.to_string())?;
    crate::profiles::set_setting(&profile_id, SETTINGS_KEY, &json)
        .await
        .map_err(|error| {
            tracing::warn!(%error, "failed to persist RustySubs settings");
            error.to_string()
        })
}

fn display_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        raw.into_owned()
    }
}

fn sanitize_settings(mut settings: RustySubsSettings) -> RustySubsSettings {
    let mut roots: Vec<String> = Vec::new();
    for raw in settings.roots {
        let candidate = PathBuf::from(raw.trim());
        if !candidate.is_absolute() || !candidate.is_dir() {
            continue;
        }
        let canonical = std::fs::canonicalize(&candidate).unwrap_or(candidate);
        let text = display_path(&canonical);
        if !roots
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&text))
        {
            roots.push(text);
        }
        if roots.len() >= 10 {
            break;
        }
    }
    settings.roots = roots;
    settings
}

async fn subdl_key_for(profile_id: &str) -> Option<String> {
    let store = credential_store()?;
    let reference = subdl_reference(profile_id).ok()?;
    let secret = store.get(&reference).await.ok()?;
    let value = String::from_utf8(secret.expose().to_vec()).ok()?;
    let value = value.trim().to_owned();
    (!value.is_empty()).then_some(value)
}

async fn store_subdl_key(profile_id: &str, key: &str) -> Result<(), String> {
    let store = credential_store().ok_or_else(|| "Credential vault unavailable".to_owned())?;
    let reference = subdl_reference(profile_id)?;
    store
        .put(
            &reference,
            SecretKind::ProviderApiKey,
            SecretValue::new(key.trim().as_bytes().to_vec()),
        )
        .await
        .map_err(|error| error.to_string())
}

async fn remove_subdl_key(profile_id: &str) -> Result<(), String> {
    let store = credential_store().ok_or_else(|| "Credential vault unavailable".to_owned())?;
    let reference = subdl_reference(profile_id)?;
    match store.delete(&reference).await {
        Ok(()) | Err(credential_store::CredentialError::Missing) => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

async fn load_voice_sync_for_active_profile() -> bool {
    crate::subtitle_sync::load_sync_for_active_profile()
        .await
        .voice_sync
}

pub(crate) async fn voice_sync_preferred() -> bool {
    load_voice_sync_for_active_profile().await
}

pub(crate) use sync::voice_sync_offset;

pub(crate) fn record_sync_result(detail: &str) {
    pipeline::record_sync(detail);
}

pub(crate) fn diagnostics_text() -> String {
    pipeline::diagnostics_text()
}

pub(crate) fn install_playback_state(state: crate::mpv_session::SharedPlaybackState) {
    preview::install_playback_state(state);
}

fn data_cache_dir() -> PathBuf {
    let root = crate::paths::get().root().join(CACHE_DIR_NAME);
    let _ = std::fs::create_dir_all(&root);
    root
}

/// Library indexes and extracted archive entries are profile-scoped. Sharing
/// them made one profile's scan overwrite another's index and garbage-collect
/// archive extractions still needed by the other profile.
fn library_cache_root(cache_root: &Path, profile_id: &str) -> PathBuf {
    let digest = blake3::hash(profile_id.as_bytes()).to_hex().to_string();
    cache_root.join("libraries").join(&digest[..16])
}

fn update_player_status(ui: &slint::Weak<MainWindow>, text: impl Into<String>) {
    let text = text.into();
    let ui = ui.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui.upgrade() {
            ui.set_player_rustysubs_status(text.clone().into());
            ui.set_rustysubs_status(text.into());
        }
    });
}

fn update_diagnostics_ui(ui: &slint::Weak<MainWindow>) {
    let text = pipeline::diagnostics_text();
    let ui = ui.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui.upgrade() {
            ui.set_rustysubs_diagnostics(text.into());
        }
    });
}

fn cache_status_text() -> String {
    let (decisions, files, bytes) = cache::usage(&data_cache_dir());
    if files == 0 && decisions == 0 {
        return "Subtitle cache is empty.".to_owned();
    }
    let size = if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    };
    format!("Subtitle cache: {size} · {files} files · {decisions} saved decisions")
}

fn publish_attempt(ui: &slint::Weak<MainWindow>, status: impl Into<String>) {
    update_player_status(ui, status);
    update_diagnostics_ui(ui);
}

#[derive(Clone, Debug)]
struct PlaybackSubtitleQuery {
    query: library::MediaQuery,
    download_duration: f64,
    fps: f32,
    imdb_id: Option<String>,
}

fn year_tokens(text: &str) -> Vec<u32> {
    let bytes = text.as_bytes();
    let mut years = Vec::new();
    let mut index = 0usize;
    while index + 4 <= bytes.len() {
        if bytes[index..index + 4].iter().all(u8::is_ascii_digit) {
            let before_ok = index == 0 || !bytes[index - 1].is_ascii_alphanumeric();
            let after_ok = index + 4 == bytes.len() || !bytes[index + 4].is_ascii_alphanumeric();
            if before_ok
                && after_ok
                && let Ok(year) = text[index..index + 4].parse::<u32>()
                && (1900..=2100).contains(&year)
            {
                years.push(year);
            }
            index += 4;
        } else {
            index += 1;
        }
    }
    years
}

fn extract_year_from_text(text: &str) -> u32 {
    year_tokens(text).into_iter().next().unwrap_or(0)
}

fn extract_release_year_from_source(text: &str) -> u32 {
    year_tokens(text).into_iter().last().unwrap_or(0)
}

fn extract_imdb_id(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    for index in 0..bytes.len().saturating_sub(7) {
        if (bytes[index] == b't' || bytes[index] == b'T')
            && (bytes[index + 1] == b't' || bytes[index + 1] == b'T')
            && (index == 0 || !bytes[index - 1].is_ascii_alphanumeric())
        {
            let digits_start = index + 2;
            let mut end = digits_start;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            if end - digits_start >= 7 {
                return Some(text[index..end].to_ascii_lowercase());
            }
        }
    }
    None
}

fn regex_title_cut() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| {
        regex::Regex::new(
            r"(?i)(?:\bS\d{1,2}E\d{1,4}\b|\bS\d{1,2}\b|\bSeason[ ._-]*\d{1,2}\b|\b\d{1,2}x\d{1,4}\b|\bEpisode[ ._-]*\d{1,4}\b|\s-\s0*\d{1,4}(?:\s|$)|\b(?:480p|576p|720p|1080p|1080i|2160p|4K|WEB[- .]?DL|WEBRip|Blu[- .]?Ray|BRRip|BDRip|HDTV|DVDRip|REMUX|x264|x265|H\.?264|H\.?265|HEVC|AVC|10bit|8bit|HDR|DV)\b)",
        )
        .expect("title cut regex")
    })
}

fn title_from_source_name(source_name: &str) -> Option<String> {
    let mut text = source_name.trim();
    if text.is_empty() {
        return None;
    }
    let parsed_segment = url::Url::parse(text)
        .ok()
        .filter(|parsed| matches!(parsed.scheme(), "http" | "https" | "file"))
        .and_then(|parsed| {
            parsed
                .path_segments()
                .and_then(|mut segments| segments.next_back())
                .filter(|segment| !segment.is_empty())
                .map(ToOwned::to_owned)
        });
    if let Some(segment) = parsed_segment.as_deref() {
        text = segment;
    }
    static LEADING_BRACKET: OnceLock<regex::Regex> = OnceLock::new();
    let leading = LEADING_BRACKET.get_or_init(|| {
        regex::Regex::new(r"^(?:\s*[\[\(\{][^\]\)\}]*[\]\)\}])+").expect("leading tags regex")
    });
    let without_leading = leading.replace(text, "");
    static EXTENSION: OnceLock<regex::Regex> = OnceLock::new();
    let extension = EXTENSION.get_or_init(|| {
        regex::Regex::new(r"(?i)\.(?:mkv|mp4|avi|mov|wmv|webm|m4v|ts|m2ts|srt|ass|ssa|vtt)$")
            .expect("extension regex")
    });
    let stem = extension.replace(without_leading.trim(), "");
    let spaced = stem.replace(['_', '.'], " ");
    let cut_at = regex_title_cut()
        .find(&spaced)
        .map(|found| found.start())
        .unwrap_or(spaced.len());
    let mut title = spaced[..cut_at].to_owned();
    static TRAILING_YEAR: OnceLock<regex::Regex> = OnceLock::new();
    let trailing_year = TRAILING_YEAR.get_or_init(|| {
        regex::Regex::new(r"(?i)(?:^|[ ._-])(?:19|20)\d{2}\s*$").expect("trailing year regex")
    });
    if let Some(found) = trailing_year.find(&title) {
        title.truncate(found.start());
    }
    let title = title
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_matches(|character: char| {
            character.is_whitespace()
                || matches!(
                    character,
                    '-' | '_' | '.' | '(' | ')' | '[' | ']' | '{' | '}'
                )
        })
        .to_owned();
    let chars = title.chars().count();
    if !(2..=80).contains(&chars) || !title.chars().any(char::is_alphanumeric) {
        return None;
    }
    Some(title)
}

fn parse_episode_from_id(id: &str) -> (u32, u32) {
    let parts: Vec<&str> = id.split(':').collect();
    if parts.len() >= 3
        && let (Ok(season), Ok(episode)) = (
            parts[parts.len() - 2].parse::<u32>(),
            parts[parts.len() - 1].parse::<u32>(),
        )
    {
        return (season, episode);
    }
    (0, 0)
}

fn url_file_name(url: &str) -> String {
    if let Ok(parsed) = url::Url::parse(url)
        && let Some(segment) = parsed
            .path_segments()
            .and_then(|mut segments| segments.next_back())
    {
        let decoded: String = url::form_urlencoded::parse(format!("f={segment}").as_bytes())
            .map(|(_, value)| value.into_owned())
            .collect();
        if !decoded.is_empty() && !segment.chars().all(|character| character.is_ascii_digit()) {
            return decoded;
        }
    }
    Path::new(url)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_owned()
}

fn playback_subtitle_query(
    core: &Arc<Runtime<DesktopEnv, AppModel>>,
    url: &str,
    filename_override: Option<&str>,
    duration_secs: f64,
) -> Option<PlaybackSubtitleQuery> {
    let model = core.model().ok()?;
    let details_selected = model.meta_details.selected.as_ref();
    let player = &model.player;
    let player_meta_request_id = player
        .selected
        .as_ref()
        .and_then(|selected| selected.meta_request.as_ref())
        .map(|request| request.path.id.as_str());
    let selected_id = details_selected
        .map(|selected| selected.meta_path.id.as_str())
        .or(player_meta_request_id)
        .or_else(|| {
            player
                .meta_item
                .as_ref()
                .map(|resource| resource.request.path.id.as_str())
        })?;
    let meta = model
        .meta_details
        .meta_items
        .iter()
        .find_map(|resource| match &resource.content {
            Some(Loadable::Ready(meta))
                if resource.request.path.id == selected_id || meta.preview.id == selected_id =>
            {
                Some(meta)
            }
            _ => None,
        })
        .or_else(|| {
            player
                .meta_item
                .as_ref()
                .and_then(|resource| resource.content.as_ref())
                .and_then(Loadable::ready)
        })
        .or_else(|| {
            let wanted = player_meta_request_id?;
            model.meta_details.meta_items.iter().find_map(|resource| {
                (resource.request.path.id == wanted)
                    .then(|| resource.content.as_ref().and_then(Loadable::ready))
                    .flatten()
            })
        })?;
    let preview = &meta.preview;
    let is_series =
        preview.r#type == "series" || meta.videos.iter().any(|video| video.series_info.is_some());
    let video_id = details_selected
        .and_then(|selected| selected.stream_path.as_ref())
        .map(|path| path.id.clone())
        .or_else(|| {
            player
                .selected
                .as_ref()
                .and_then(|selected| selected.stream_request.as_ref())
                .map(|request| request.path.id.clone())
        });
    let mut season = 0u32;
    let mut episode = 0u32;
    if is_series {
        if let Some(info) = player.series_info.as_ref() {
            season = info.season;
            episode = info.episode;
        }
        if season == 0
            && episode == 0
            && let Some(video_id) = video_id.as_deref()
        {
            if let Some(info) = meta
                .videos
                .iter()
                .find(|video| video.id == video_id)
                .and_then(|video| video.series_info.as_ref())
            {
                season = info.season;
                episode = info.episode;
            }
            if season == 0 && episode == 0 {
                let (parsed_season, parsed_episode) = parse_episode_from_id(video_id);
                season = parsed_season;
                episode = parsed_episode;
            }
        }
        if season == 0
            && episode == 0
            && let Some(default_id) = preview.behavior_hints.default_video_id.as_deref()
        {
            if let Some(info) = meta
                .videos
                .iter()
                .find(|video| video.id == default_id)
                .and_then(|video| video.series_info.as_ref())
            {
                season = info.season;
                episode = info.episode;
            }
            if season == 0 && episode == 0 {
                let (parsed_season, parsed_episode) = parse_episode_from_id(default_id);
                season = parsed_season;
                episode = parsed_episode;
            }
        }
    }
    let stream_name = player
        .selected
        .as_ref()
        .and_then(|selected| selected.stream.name.as_deref())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(ToOwned::to_owned);
    let source_name = filename_override
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(ToOwned::to_owned)
        .or_else(|| {
            player
                .video_params
                .as_ref()
                .and_then(|params| params.filename.clone())
                .filter(|name| !name.trim().is_empty())
        })
        .or_else(|| {
            player
                .selected
                .as_ref()
                .and_then(|selected| selected.stream.behavior_hints.filename.clone())
                .filter(|name| !name.trim().is_empty())
        })
        .or_else(|| stream_name.filter(|name| name.contains('.') || name.contains(' ')))
        .unwrap_or_else(|| url_file_name(url));
    let year = preview
        .released
        .map(|date| date.format("%Y").to_string().parse::<u32>().unwrap_or(0))
        .filter(|year| *year > 0)
        .or_else(|| preview.release_info.as_deref().map(extract_year_from_text))
        .filter(|year| *year > 0)
        .unwrap_or_else(|| extract_release_year_from_source(&source_name));
    let fps = regex_fps()
        .captures(&source_name)
        .and_then(|caps| caps.get(1).and_then(|m| m.as_str().parse::<f32>().ok()))
        .unwrap_or(0.0);
    let imdb_id = extract_imdb_id(selected_id)
        .or_else(|| extract_imdb_id(&preview.id))
        .or_else(|| video_id.as_deref().and_then(extract_imdb_id));
    let mut aliases = Vec::new();
    for key in [Some(selected_id), Some(preview.id.as_str())]
        .into_iter()
        .flatten()
    {
        if let Some(library_item) = model.ctx.library.items.get(key) {
            push_title_alias(&mut aliases, &preview.name, &library_item.name);
        }
    }
    if let Some(library_item) = player.library_item.as_ref() {
        push_title_alias(&mut aliases, &preview.name, &library_item.name);
    }
    if let Some(source_title) = title_from_source_name(&source_name) {
        push_title_alias(&mut aliases, &preview.name, &source_title);
    }
    Some(PlaybackSubtitleQuery {
        query: library::MediaQuery {
            title: preview.name.clone(),
            aliases,
            year,
            season: season.max(1),
            episode,
            is_series,
            source_name,
        },
        download_duration: if duration_secs.is_finite() && duration_secs > 0.0 {
            duration_secs
        } else {
            0.0
        },
        fps,
        imdb_id,
    })
}

fn push_title_alias(aliases: &mut Vec<String>, primary: &str, alias: &str) {
    let alias = alias.trim();
    let key = library::normalize_title_key(alias);
    if key.len() < 2
        || alias.eq_ignore_ascii_case(primary)
        || aliases
            .iter()
            .any(|existing| library::normalize_title_key(existing) == key)
    {
        return;
    }
    aliases.push(alias.to_owned());
}

fn regex_fps() -> &'static regex::Regex {
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    RE.get_or_init(|| regex::Regex::new(r"(?i)(\d{2,3}(?:\.\d+)?)\s*fps").expect("fps regex"))
}

fn to_subdl_query(playback: &PlaybackSubtitleQuery) -> subdl::SubdlQuery {
    subdl::SubdlQuery {
        title: playback.query.title.clone(),
        aliases: playback.query.aliases.clone(),
        media_type: if playback.query.is_series {
            "tv".to_owned()
        } else {
            "movie".to_owned()
        },
        year: playback.query.year,
        season: playback.query.season,
        episode: playback.query.episode,
        duration_secs: playback.download_duration,
        fps: playback.fps,
        group: subdl::release_group_from_name(&playback.query.source_name),
        source_kind: subdl::source_kind_from_name(&playback.query.source_name)
            .unwrap_or_default()
            .to_owned(),
        source_name: playback.query.source_name.clone(),
        imdb_id: playback.imdb_id.clone(),
    }
}

async fn scan_active_library() -> (RustySubsSettings, Option<library::LocalIndex>) {
    let Some(profile_id) = active_profile_id().await else {
        return (RustySubsSettings::default(), None);
    };
    let settings = load_settings_for(&profile_id).await;
    if settings.roots.is_empty() {
        return (settings, None);
    }
    let lock = SCAN_LOCK.get_or_init(|| tokio::sync::Mutex::new(()));
    let _guard = lock.lock().await;
    let roots = settings.roots.clone();
    let cache_root = data_cache_dir();
    let library_root = library_cache_root(&cache_root, &profile_id);
    let scan_root = library_root.clone();
    let index = tokio::task::spawn_blocking(move || {
        let previous = library::load_index(&scan_root);
        library::scan_roots_with_previous(&roots, &scan_root, previous.as_ref())
    })
    .await
    .ok();
    if let Some(index) = &index {
        let _ = library::save_index(&library_root, index);
    }
    (settings, index)
}

async fn load_or_scan_library() -> (RustySubsSettings, Option<library::LocalIndex>) {
    let Some(profile_id) = active_profile_id().await else {
        return (RustySubsSettings::default(), None);
    };
    let settings = load_settings_for(&profile_id).await;
    let library_root = library_cache_root(&data_cache_dir(), &profile_id);
    if settings.roots.is_empty() {
        let _ = library::save_index(&library_root, &library::LocalIndex::default());
        return (settings, Some(library::LocalIndex::default()));
    }
    let existing = library::load_index(&library_root);
    if let Some(index) = existing
        && !library::index_is_stale(&index, &settings.roots)
    {
        return (settings, Some(index));
    }
    scan_active_library().await
}

fn subtitle_item_from_local(item: &library::LocalSubtitle, index: usize) -> RustySubsItem {
    let episode = if item.has_episode {
        format!("S{:02}E{:02}", item.season.max(1), item.episode)
    } else if item.year > 0 {
        item.year.to_string()
    } else {
        "Movie".to_owned()
    };
    let detail = format!(
        "{episode} · {} cues · {:.0}% Arabic",
        item.cues,
        item.arabic_ratio * 100.0
    );
    let meta = format!(
        "{} · score {}",
        item.format.to_ascii_uppercase(),
        item.score
    );
    RustySubsItem {
        id: format!("{index}:{}", item.path).into(),
        title: item.title.clone().into(),
        detail: detail.into(),
        meta: meta.into(),
        quality: item.score,
    }
}

fn project_state(
    ui_weak: &slint::Weak<MainWindow>,
    settings: RustySubsSettings,
    connected: bool,
    index: Option<library::LocalIndex>,
    status: Option<String>,
) {
    let items = index
        .as_ref()
        .map(|index| {
            index
                .items
                .iter()
                .take(100)
                .enumerate()
                .map(|(position, item)| subtitle_item_from_local(item, position))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let total = index
        .as_ref()
        .map(|index| index.items.len() as i32)
        .unwrap_or(0);
    let diagnostics = pipeline::diagnostics_text();
    let cache_status = cache_status_text();
    let ui_weak = ui_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui_weak.upgrade() {
            ui.set_rustysubs_subdl_connected(connected);
            ui.set_rustysubs_auto_download(settings.auto_download);
            ui.set_rustysubs_prefer_local(settings.prefer_local);
            ui.set_rustysubs_save_to_library(settings.save_to_library);
            ui.set_rustysubs_roots(ModelRc::new(VecModel::from(
                settings
                    .roots
                    .into_iter()
                    .map(Into::into)
                    .collect::<Vec<slint::SharedString>>(),
            )));
            ui.set_rustysubs_items(ModelRc::new(VecModel::from(items)));
            ui.set_rustysubs_total(total);
            ui.set_rustysubs_diagnostics(diagnostics.into());
            ui.set_rustysubs_cache_status(cache_status.into());
            if let Some(status) = status {
                ui.set_rustysubs_status(status.into());
            }
        }
    });
}

fn set_status(ui_weak: &slint::Weak<MainWindow>, text: impl Into<String>) {
    let text = text.into();
    let ui_weak = ui_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui_weak.upgrade() {
            ui.set_rustysubs_status(text.into());
        }
    });
}

fn clear_key_input(ui_weak: &slint::Weak<MainWindow>) {
    let ui_weak = ui_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui_weak.upgrade() {
            ui.set_rustysubs_subdl_key("".into());
        }
    });
}

fn set_scanning(ui_weak: &slint::Weak<MainWindow>, scanning: bool) {
    let ui_weak = ui_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui_weak.upgrade() {
            ui.set_rustysubs_scanning(scanning);
        }
    });
}

pub(crate) fn install(ui: &MainWindow) {
    let ui_weak = ui.as_weak();
    ui.on_rustysubs_refresh({
        let ui_weak = ui_weak.clone();
        move || {
            let ui_weak = ui_weak.clone();
            tokio::spawn(async move {
                let Some(profile_id) = active_profile_id().await else {
                    set_status(&ui_weak, "Profile is not ready yet.");
                    return;
                };
                let connected = subdl_key_for(&profile_id).await.is_some();
                let (settings, index) = load_or_scan_library().await;
                let count = index.as_ref().map(|index| index.items.len()).unwrap_or(0);
                let voice = load_voice_sync_for_active_profile().await;
                let ui_voice = ui_weak.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_voice.upgrade() {
                        ui.set_rustysubs_voice_sync(voice);
                    }
                });
                let summary = if !connected && settings.roots.is_empty() {
                    "Get started: add a subtitle folder or connect SubDL.".to_owned()
                } else if !connected {
                    format!(
                        "Local library ready: {count} Arabic subtitles indexed. Connect SubDL for automatic downloads."
                    )
                } else if count == 0 {
                    "SubDL connected. Add folders or press F4 during playback to fetch Arabic subtitles."
                        .to_owned()
                } else {
                    format!("Ready · SubDL connected · {count} local Arabic subtitles indexed.")
                };
                project_state(&ui_weak, settings, connected, index, Some(summary));
            });
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_rustysubs_save_key(move |key| {
        let key = key.trim().to_owned();
        if key.is_empty() {
            set_status(&ui_weak, "Enter a SubDL API key first.");
            return;
        }
        set_status(&ui_weak, "Checking SubDL key...");
        let ui_weak = ui_weak.clone();
        tokio::spawn(async move {
            let Some(profile_id) = active_profile_id().await else {
                set_status(&ui_weak, "Profile is not ready yet.");
                return;
            };
            match subdl::validate_key(&key).await {
                Ok(()) => match store_subdl_key(&profile_id, &key).await {
                    Ok(()) => {
                        clear_key_input(&ui_weak);
                        pipeline::clear_failures();
                        crate::toast::success_weak(ui_weak.clone(), "SubDL connected");
                        let (settings, index) = load_or_scan_library().await;
                        project_state(
                            &ui_weak,
                            settings,
                            true,
                            index,
                            Some("SubDL connected. Arabic subtitles are ready.".to_owned()),
                        );
                    }
                    Err(error) => {
                        set_status(
                            &ui_weak,
                            format!("Could not save the SubDL key in the OS vault: {error}"),
                        );
                    }
                },
                Err(error) => {
                    set_status(&ui_weak, error.to_string());
                }
            }
        });
    });

    let ui_weak = ui.as_weak();
    ui.on_rustysubs_disconnect(move || {
        let ui_weak = ui_weak.clone();
        tokio::spawn(async move {
            let Some(profile_id) = active_profile_id().await else {
                set_status(&ui_weak, "Profile is not ready yet.");
                return;
            };
            match remove_subdl_key(&profile_id).await {
                Ok(()) => {
                    pipeline::clear_failures();
                    let (settings, index) = load_or_scan_library().await;
                    project_state(
                        &ui_weak,
                        settings,
                        false,
                        index,
                        Some("SubDL key removed from this device.".to_owned()),
                    );
                }
                Err(error) => {
                    set_status(&ui_weak, format!("Could not remove the SubDL key: {error}"))
                }
            }
        });
    });

    let ui_weak = ui.as_weak();
    ui.on_rustysubs_toggle_auto_download(move |enabled| {
        let ui_weak = ui_weak.clone();
        tokio::spawn(async move {
            let Some(profile_id) = active_profile_id().await else {
                return;
            };
            let mut settings = load_settings_for(&profile_id).await;
            let previous = settings.auto_download;
            settings.auto_download = enabled;
            match save_settings_for(&profile_id, &settings).await {
                Ok(()) => {
                    let ui_weak_update = ui_weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_weak_update.upgrade() {
                            ui.set_rustysubs_auto_download(enabled);
                        }
                    });
                    set_status(
                        &ui_weak,
                        if enabled {
                            "Auto-download enabled. Press F4 during playback to fetch immediately."
                        } else {
                            "Auto-download disabled. Press F4 to fetch manually."
                        },
                    );
                }
                Err(error) => {
                    let ui_weak_update = ui_weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_weak_update.upgrade() {
                            ui.set_rustysubs_auto_download(previous);
                        }
                    });
                    set_status(
                        &ui_weak,
                        format!("Could not save RustySubs settings: {error}"),
                    );
                }
            }
        });
    });

    let ui_weak = ui.as_weak();
    ui.on_rustysubs_toggle_prefer_local(move |enabled| {
        let ui_weak = ui_weak.clone();
        tokio::spawn(async move {
            let Some(profile_id) = active_profile_id().await else {
                return;
            };
            let mut settings = load_settings_for(&profile_id).await;
            let previous = settings.prefer_local;
            settings.prefer_local = enabled;
            match save_settings_for(&profile_id, &settings).await {
                Ok(()) => {
                    let ui_weak_update = ui_weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_weak_update.upgrade() {
                            ui.set_rustysubs_prefer_local(enabled);
                        }
                    });
                    set_status(
                        &ui_weak,
                        if enabled {
                            "Local library checked before SubDL."
                        } else {
                            "SubDL checked before the local library."
                        },
                    );
                }
                Err(error) => {
                    let ui_weak_update = ui_weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_weak_update.upgrade() {
                            ui.set_rustysubs_prefer_local(previous);
                        }
                    });
                    set_status(
                        &ui_weak,
                        format!("Could not save RustySubs settings: {error}"),
                    );
                }
            }
        });
    });

    let ui_weak = ui.as_weak();
    ui.on_rustysubs_toggle_save_to_library(move |enabled| {
        let ui_weak = ui_weak.clone();
        tokio::spawn(async move {
            let Some(profile_id) = active_profile_id().await else {
                return;
            };
            let mut settings = load_settings_for(&profile_id).await;
            let previous = settings.save_to_library;
            settings.save_to_library = enabled;
            match save_settings_for(&profile_id, &settings).await {
                Ok(()) => {
                    let ui_weak_update = ui_weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_weak_update.upgrade() {
                            ui.set_rustysubs_save_to_library(enabled);
                        }
                    });
                    set_status(
                        &ui_weak,
                        if enabled {
                            "Downloads will also be saved into the first library folder under Movies/Shows."
                        } else {
                            "Downloads will only be kept in the subtitle cache."
                        },
                    );
                }
                Err(error) => {
                    let ui_weak_update = ui_weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_weak_update.upgrade() {
                            ui.set_rustysubs_save_to_library(previous);
                        }
                    });
                    set_status(
                        &ui_weak,
                        format!("Could not save RustySubs settings: {error}"),
                    );
                }
            }
        });
    });

    let ui_weak = ui.as_weak();
    ui.on_rustysubs_toggle_voice_sync(move |enabled| {
        let ui_weak = ui_weak.clone();
        tokio::spawn(async move {
            let mut sync = crate::subtitle_sync::load_sync_for_active_profile().await;
            sync.voice_sync = enabled;
            crate::subtitle_sync::save_sync_for_active_profile(sync).await;
            let ui_weak_update = ui_weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_weak_update.upgrade() {
                    ui.set_rustysubs_voice_sync(enabled);
                    ui.set_player_subtitle_voice_sync(enabled);
                }
            });
            set_status(
                &ui_weak,
                if enabled {
                    "Voice sync enabled for automatic subtitle timing."
                } else {
                    "Voice sync disabled. Cue-based and embedded sync still run."
                },
            );
        });
    });

    let ui_weak = ui.as_weak();
    ui.on_rustysubs_add_root(move || {
        let ui_weak = ui_weak.clone();
        tokio::spawn(async move {
            let Some(directory) = tokio::task::spawn_blocking(pick_folder_dialog)
                .await
                .ok()
                .flatten()
            else {
                return;
            };
            let Some(profile_id) = active_profile_id().await else {
                set_status(&ui_weak, "Profile is not ready yet.");
                return;
            };
            let mut settings = load_settings_for(&profile_id).await;
            let before = settings.roots.len();
            settings
                .roots
                .push(directory.to_string_lossy().into_owned());
            settings = sanitize_settings(settings);
            if settings.roots.len() == before {
                set_status(&ui_weak, "That folder is already in your subtitle library.");
                return;
            }
            if let Err(error) = save_settings_for(&profile_id, &settings).await {
                set_status(
                    &ui_weak,
                    format!("Could not save the folder in RustySubs: {error}"),
                );
                return;
            }
            cache::invalidate_provider(&data_cache_dir(), "Local library");
            let connected = subdl_key_for(&profile_id).await.is_some();
            let (_, index) = scan_active_library().await;
            let count = index.as_ref().map(|index| index.items.len()).unwrap_or(0);
            project_state(
                &ui_weak,
                settings,
                connected,
                index,
                Some(format!(
                    "Folder added and scanned: {count} Arabic subtitles indexed."
                )),
            );
        });
    });

    let ui_weak = ui.as_weak();
    ui.on_rustysubs_remove_root(move |path| {
        let path = path.to_string();
        let ui_weak = ui_weak.clone();
        tokio::spawn(async move {
            let Some(profile_id) = active_profile_id().await else {
                set_status(&ui_weak, "Profile is not ready yet.");
                return;
            };
            let mut settings = load_settings_for(&profile_id).await;
            settings.roots.retain(|root| root != &path);
            if let Err(error) = save_settings_for(&profile_id, &settings).await {
                set_status(
                    &ui_weak,
                    format!("Could not save the folder change: {error}"),
                );
                return;
            }
            cache::invalidate_provider(&data_cache_dir(), "Local library");
            let connected = subdl_key_for(&profile_id).await.is_some();
            let (_, index) = scan_active_library().await;
            let count = index.as_ref().map(|index| index.items.len()).unwrap_or(0);
            project_state(
                &ui_weak,
                settings,
                connected,
                index,
                Some(format!("Folder removed: {count} Arabic subtitles indexed.")),
            );
        });
    });

    let ui_weak = ui.as_weak();
    ui.on_rustysubs_scan(move || {
        let ui_weak = ui_weak.clone();
        set_scanning(&ui_weak, true);
        set_status(&ui_weak, "Scanning subtitle folders...");
        tokio::spawn(async move {
            let Some(profile_id) = active_profile_id().await else {
                set_scanning(&ui_weak, false);
                set_status(&ui_weak, "Profile is not ready yet.");
                return;
            };
            let connected = subdl_key_for(&profile_id).await.is_some();
            cache::invalidate_provider(&data_cache_dir(), "Local library");
            let (settings, index) = scan_active_library().await;
            set_scanning(&ui_weak, false);
            let status = match index.as_ref() {
                Some(index) => format!(
                    "Library ready: {} Arabic subtitles indexed.",
                    index.items.len()
                ),
                None => "Library scan failed or was interrupted.".to_owned(),
            };
            project_state(&ui_weak, settings, connected, index, Some(status));
        });
    });

    let ui_weak = ui.as_weak();
    ui.on_rustysubs_preview_tick(move || {
        let snapshot = preview::snapshot();
        if let Some(ui) = ui_weak.upgrade() {
            let text: slint::SharedString = snapshot.text.into();
            let source: slint::SharedString = snapshot.source.into();
            if ui.get_rustysubs_preview_text() != text {
                ui.set_rustysubs_preview_text(text);
            }
            if ui.get_rustysubs_preview_source() != source {
                ui.set_rustysubs_preview_source(source);
            }
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_rustysubs_clear_cache(move || {
        let ui_weak = ui_weak.clone();
        tokio::spawn(async move {
            let cache_root = data_cache_dir();
            let _ =
                tokio::task::spawn_blocking(move || cache::clear_download_cache(&cache_root)).await;
            pipeline::clear_failures();
            let Some(profile_id) = active_profile_id().await else {
                set_status(&ui_weak, "Subtitle cache cleared.");
                return;
            };
            let connected = subdl_key_for(&profile_id).await.is_some();
            let (settings, index) = load_or_scan_library().await;
            project_state(
                &ui_weak,
                settings,
                connected,
                index,
                Some(
                    "Subtitle cache cleared. Downloads will be fetched again when needed."
                        .to_owned(),
                ),
            );
        });
    });
}

fn pick_folder_dialog() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        use windows::{
            Win32::{
                System::Com::{
                    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance,
                    CoInitializeEx, CoTaskMemFree, CoUninitialize,
                },
                UI::Shell::{
                    FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog,
                    SIGDN_FILESYSPATH,
                },
            },
            core::w,
        };
        // SAFETY: COM is initialized on this thread for the dialogs, balanced by
        // CoUninitialize; the returned path pointer is owned by CoTaskMemFree
        // and freed exactly once on every return path.
        unsafe {
            let init_hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let should_uninit = init_hr.is_ok();
            let result = (|| -> Option<PathBuf> {
                let dialog: IFileOpenDialog =
                    CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
                let mut options = dialog.GetOptions().ok()?;
                options |= FOS_FORCEFILESYSTEM | FOS_PICKFOLDERS;
                let _ = dialog.SetOptions(options);
                let _ = dialog.SetTitle(w!("Select subtitle library folder"));
                dialog.Show(None).ok()?;
                let item = dialog.GetResult().ok()?;
                let path_ptr = item.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
                let path = path_ptr.to_string().ok().map(PathBuf::from);
                CoTaskMemFree(Some(path_ptr.0 as *const core::ffi::c_void));
                path
            })();
            if should_uninit {
                CoUninitialize();
            }
            result
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

fn playback_is_current(
    session: &Arc<std::sync::Mutex<crate::mpv_session::SessionState>>,
    generation: u64,
    media_url: &str,
) -> bool {
    let guard = crate::mpv_session::lock_session(session);
    guard.playback_generation == generation && guard.url.as_deref() == Some(media_url)
}

async fn lookup_cached_resolution(
    cache_root: PathBuf,
    fingerprint: cache::ResolutionFingerprint,
) -> Option<cache::ResolvedSubtitle> {
    let now = cache::unix_now();
    tokio::task::spawn_blocking(move || cache::lookup(&cache_root, &fingerprint, now))
        .await
        .ok()
        .flatten()
}

async fn remember_resolution(
    cache_root: PathBuf,
    fingerprint: cache::ResolutionFingerprint,
    resolved: cache::ResolvedSubtitle,
    ttl_secs: i64,
) {
    let now = cache::unix_now();
    let result = tokio::task::spawn_blocking(move || {
        cache::remember(&cache_root, &fingerprint, &resolved, ttl_secs, now)
    })
    .await;
    match result {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::warn!(%error, "failed to persist RustySubs resolution cache"),
        Err(error) => tracing::warn!(%error, "RustySubs cache task failed"),
    }
}

async fn find_local_match(
    roots: Vec<String>,
    library_root: PathBuf,
    query: library::MediaQuery,
) -> Option<cache::ResolvedSubtitle> {
    tokio::task::spawn_blocking(move || -> Option<cache::ResolvedSubtitle> {
        let existing = library::load_index(&library_root);
        let index = match existing {
            Some(index) if !library::index_is_stale(&index, &roots) => index,
            previous => {
                let index =
                    library::scan_roots_with_previous(&roots, &library_root, previous.as_ref());
                let _ = library::save_index(&library_root, &index);
                index
            }
        };
        let matched = library::best_local_match(&index, &query)?;
        let metadata = std::fs::metadata(&matched.subtitle.path).ok()?;
        if metadata.len() == 0 || metadata.len() > library::MAX_LOCAL_SUBTITLE_BYTES {
            return None;
        }
        let bytes = std::fs::read(&matched.subtitle.path).ok()?;
        let label = format!(
            "RustySubs · Local · {}",
            matched.subtitle.format.to_ascii_uppercase()
        );
        Some(cache::ResolvedSubtitle {
            bytes,
            format: matched.subtitle.format,
            label,
            provider: "Local library".to_owned(),
            score: Some(matched.score),
            cues: matched.subtitle.cues,
            arabic_ratio: matched.subtitle.arabic_ratio,
        })
    })
    .await
    .ok()
    .flatten()
}

fn normalize_track_path(value: &str) -> String {
    let stripped = crate::mpv_subtitles::strip_windows_verbatim_prefix(value);
    let resolved = if stripped.to_ascii_lowercase().starts_with("file:") {
        url::Url::parse(&stripped)
            .ok()
            .and_then(|parsed| parsed.to_file_path().ok())
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or(stripped)
    } else {
        stripped
    };
    let normalized = resolved.replace('\\', "/");
    if cfg!(windows) {
        normalized.to_ascii_lowercase()
    } else {
        normalized
    }
}

fn external_track_id_for_url(
    state: &playback_mpv::PlaybackState,
    subtitle_url: &str,
) -> Option<String> {
    let target = normalize_track_path(subtitle_url);
    state
        .subtitle_tracks
        .iter()
        .find(|track| {
            track.external
                && track
                    .source_url
                    .as_deref()
                    .is_some_and(|source| normalize_track_path(source) == target)
        })
        .map(|track| track.id.clone())
}

async fn wait_for_subtitle_selection(
    state_slot: &crate::mpv_session::SharedPlaybackState,
    session: &Arc<std::sync::Mutex<crate::mpv_session::SessionState>>,
    generation: u64,
    media_url: &str,
    subtitle_url: &str,
) -> bool {
    let target = normalize_track_path(subtitle_url);
    let deadline = tokio::time::Instant::now() + Duration::from_millis(2500);
    loop {
        if !playback_is_current(session, generation, media_url) {
            return false;
        }
        let (active_matches, selected_matches) = {
            let state = crate::mpv_session::read_state(state_slot);
            let active_matches = state
                .active_subtitle_track
                .as_deref()
                .and_then(|active_id| {
                    state
                        .subtitle_tracks
                        .iter()
                        .find(|track| track.id == active_id && track.external)
                })
                .and_then(|track| track.source_url.as_deref())
                .is_some_and(|source| normalize_track_path(source) == target);
            let selected_matches = state.subtitle_tracks.iter().any(|track| {
                track.external
                    && track.selected
                    && track
                        .source_url
                        .as_deref()
                        .is_some_and(|source| normalize_track_path(source) == target)
            });
            (active_matches, selected_matches)
        };
        if active_matches || selected_matches {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

pub(crate) async fn maybe_provision_for_playback(
    session: Arc<std::sync::Mutex<crate::mpv_session::SessionState>>,
    state_slot: crate::mpv_session::SharedPlaybackState,
    controller: Arc<OnceLock<playback_mpv::PlaybackController>>,
    core: Arc<Runtime<DesktopEnv, AppModel>>,
    ui: slint::Weak<MainWindow>,
) {
    let Some(controller) = controller.get().cloned() else {
        return;
    };
    let generation = {
        let guard = crate::mpv_session::lock_session(&session);
        guard.playback_generation
    };
    provision_for_playback(
        session.clone(),
        state_slot.clone(),
        controller.clone(),
        core.clone(),
        ui.clone(),
        false,
    )
    .await;
    let _ = crate::mpv_integration::schedule_subtitle_auto_sync_when_ready(
        session,
        state_slot,
        controller,
        core,
        ui,
        generation,
        Duration::from_millis(2500),
    )
    .await;
}

pub(crate) async fn fetch_subtitles_now(
    session: Arc<std::sync::Mutex<crate::mpv_session::SessionState>>,
    state_slot: crate::mpv_session::SharedPlaybackState,
    controller: playback_mpv::PlaybackController,
    core: Arc<Runtime<DesktopEnv, AppModel>>,
    ui: slint::Weak<MainWindow>,
) {
    let generation = {
        let guard = crate::mpv_session::lock_session(&session);
        guard.playback_generation
    };
    let selected = provision_for_playback(
        session.clone(),
        state_slot.clone(),
        controller.clone(),
        core.clone(),
        ui.clone(),
        true,
    )
    .await;
    if selected {
        let _ = crate::mpv_integration::schedule_subtitle_auto_sync_when_ready(
            session,
            state_slot,
            controller,
            core,
            ui,
            generation,
            Duration::from_millis(2000),
        )
        .await;
    }
}

async fn provision_for_playback(
    session: Arc<std::sync::Mutex<crate::mpv_session::SessionState>>,
    state_slot: crate::mpv_session::SharedPlaybackState,
    controller: playback_mpv::PlaybackController,
    core: Arc<Runtime<DesktopEnv, AppModel>>,
    ui: slint::Weak<MainWindow>,
    manual: bool,
) -> bool {
    let (generation, media_url) = {
        let guard = crate::mpv_session::lock_session(&session);
        (guard.playback_generation, guard.url.clone())
    };
    let Some(media_url) = media_url else {
        if manual {
            pipeline::record_skipped("Manual fetch with no active playback");
            publish_attempt(&ui, "RustySubs: start a movie or episode first.");
        }
        return false;
    };
    if manual {
        update_player_status(&ui, "RustySubs: fetching Arabic subtitle (F4)...");
    }
    let (filename_hint, duration_secs) = {
        let snapshot = crate::mpv_session::read_state(&state_slot);
        (snapshot.filename.clone(), snapshot.duration)
    };
    // Metadata can still be resolving when a local/library file opens; retry
    // briefly while the same playback generation remains active.
    let mut playback_query = None;
    for attempt in 0..12 {
        if !playback_is_current(&session, generation, &media_url) {
            return false;
        }
        if let Some(query) =
            playback_subtitle_query(&core, &media_url, filename_hint.as_deref(), duration_secs)
        {
            playback_query = Some(query);
            break;
        }
        if attempt == 11 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let Some(playback_query) = playback_query else {
        tracing::debug!("RustySubs: metadata unavailable for subtitle provisioning");
        pipeline::record_failure("Metadata", "metadata unavailable for playback");
        publish_attempt(
            &ui,
            "RustySubs: metadata unavailable. Open a movie or episode from the catalog.",
        );
        return false;
    };
    let Some(profile_id) = active_profile_id().await else {
        if manual {
            publish_attempt(&ui, "RustySubs: profile is not ready yet.");
        }
        return false;
    };
    let settings = load_settings_for(&profile_id).await;
    if !manual && !settings.prefer_local && !settings.auto_download {
        pipeline::record_skipped("RustySubs disabled for this profile");
        publish_attempt(&ui, "RustySubs: disabled in settings.");
        return false;
    }
    if !manual {
        let active_arabic = {
            let snapshot = crate::mpv_session::read_state(&state_slot);
            crate::mpv_subtitles::active_arabic_subtitle_label(&snapshot)
        };
        if let Some(label) = active_arabic {
            pipeline::record_skipped(&format!("Arabic subtitle already active: {label}"));
            publish_attempt(
                &ui,
                format!("RustySubs: Arabic subtitle already active ({label})."),
            );
            return false;
        }
    }

    let fingerprint = cache::ResolutionFingerprint::new(
        &playback_query.query,
        &settings,
        playback_query.download_duration,
        playback_query.fps,
    )
    .with_profile(&profile_id);
    let failure_key = format!("{}:{}", profile_id, fingerprint.key());
    let cache_root = data_cache_dir();
    let library_root = library_cache_root(&cache_root, &profile_id);
    update_player_status(&ui, "RustySubs: finding Arabic subtitle...");
    tracing::debug!("RustySubs: evaluating playback metadata for subtitle provisioning");

    let mut resolved = lookup_cached_resolution(cache_root.clone(), fingerprint.clone()).await;
    let mut from_cache = resolved.is_some();
    let mut saved_library_path: Option<PathBuf> = None;
    if resolved.is_none() {
        let _flight = pipeline::acquire_single_flight(&fingerprint.key()).await;
        if !playback_is_current(&session, generation, &media_url) {
            return false;
        }
        resolved = lookup_cached_resolution(cache_root.clone(), fingerprint.clone()).await;
        from_cache = resolved.is_some();
        if resolved.is_none() && (settings.prefer_local || manual) && !settings.roots.is_empty() {
            update_player_status(&ui, "RustySubs: checking local library...");
            resolved = find_local_match(
                settings.roots.clone(),
                library_root.clone(),
                playback_query.query.clone(),
            )
            .await;
            if let Some(found) = resolved.as_ref() {
                remember_resolution(
                    cache_root.clone(),
                    fingerprint.clone(),
                    found.clone(),
                    cache::LOCAL_RESOLUTION_TTL_SECS,
                )
                .await;
            }
        }
        if resolved.is_none() && (settings.auto_download || manual) {
            if !manual && let Some(class) = pipeline::recent_failure(&failure_key) {
                let error = class.message();
                pipeline::record_failure("SubDL", &format!("{error} (recent failure)"));
                publish_attempt(&ui, format!("RustySubs: {error}"));
                return false;
            }
            match subdl_key_for(&profile_id).await {
                Some(api_key) => {
                    update_player_status(&ui, "RustySubs: searching SubDL...");
                    let download_query = to_subdl_query(&playback_query);
                    let save_root = if settings.save_to_library {
                        settings
                            .roots
                            .iter()
                            .map(PathBuf::from)
                            .find(|path| path.is_dir())
                    } else {
                        None
                    };
                    let cancel_session = session.clone();
                    let cancel_media_url = media_url.clone();
                    let search = subdl::search_and_download_with_cancel(
                        &api_key,
                        &download_query,
                        move || {
                            !playback_is_current(&cancel_session, generation, &cancel_media_url)
                        },
                    );
                    let mut saved_to_library = None;
                    let search_result = async {
                        let download = search.await?;
                        let stats = formats::inspect_subtitle_bytes(&download.bytes)
                            .ok()
                            .map(|inspected| inspected.stats)
                            .unwrap_or_default();
                        if let Some(root) = save_root.as_deref() {
                            match library::save_download_to_library(
                                root,
                                &playback_query.query,
                                &download.bytes,
                                &download.format,
                            ) {
                                Some(path) => saved_to_library = Some(path),
                                None => tracing::warn!(
                                    "RustySubs could not save downloaded subtitle to library folder"
                                ),
                            }
                        }
                        let label = format!("RustySubs · {}", download.label);
                        Ok::<cache::ResolvedSubtitle, subdl::SubdlError>(cache::ResolvedSubtitle {
                            bytes: download.bytes,
                            format: download.format,
                            label,
                            provider: "SubDL Arabic".to_owned(),
                            score: Some(download.score),
                            cues: stats.cues,
                            arabic_ratio: stats.arabic_ratio(),
                        })
                    }
                    .await;
                    if !playback_is_current(&session, generation, &media_url) {
                        return false;
                    }
                    match search_result {
                        Ok(found) => {
                            pipeline::clear_failures();
                            if let Some(path) = saved_to_library.as_ref() {
                                tracing::info!(path = %display_path(path), "RustySubs saved subtitle to library");
                            }
                            remember_resolution(
                                cache_root.clone(),
                                fingerprint.clone(),
                                found.clone(),
                                cache::REMOTE_RESOLUTION_TTL_SECS,
                            )
                            .await;
                            resolved = Some(found);
                            saved_library_path = saved_to_library;
                        }
                        Err(error) => {
                            let error_text = error.to_string();
                            let class = match error {
                                subdl::SubdlError::InvalidKey | subdl::SubdlError::MissingKey => {
                                    pipeline::FailureClass::Key
                                }
                                subdl::SubdlError::RateLimited => {
                                    pipeline::FailureClass::RateLimited
                                }
                                subdl::SubdlError::Offline => pipeline::FailureClass::Offline,
                                subdl::SubdlError::NoMatch | subdl::SubdlError::InvalidArchive => {
                                    pipeline::FailureClass::NoMatch
                                }
                            };
                            if !manual {
                                pipeline::remember_failure(&failure_key, class);
                            }
                            tracing::warn!(error = %error_text, "RustySubs SubDL provisioning failed");
                            pipeline::record_failure("SubDL", &error_text);
                            publish_attempt(&ui, format!("RustySubs: {error_text}"));
                            return false;
                        }
                    }
                }
                None => {
                    pipeline::record_failure("SubDL", "API key not connected");
                    publish_attempt(&ui, "RustySubs: add a SubDL key in RustySubs settings.");
                    return false;
                }
            }
        }
    }

    let Some(resolved) = resolved else {
        if !settings.auto_download {
            pipeline::record_failure("Local library", "no matching Arabic subtitle");
            publish_attempt(
                &ui,
                "RustySubs: no matching local Arabic subtitle. Press F4 to try SubDL or add a folder.",
            );
        } else {
            pipeline::record_failure("RustySubs", "no matching Arabic subtitle");
            publish_attempt(&ui, "RustySubs: no matching Arabic subtitle found.");
        }
        return false;
    };
    if !playback_is_current(&session, generation, &media_url) {
        return false;
    }

    let store_root = cache_root;
    let store_bytes = resolved.bytes.clone();
    let store_format = resolved.format.clone();
    let stored = tokio::task::spawn_blocking(move || {
        cache::store_content(&store_root, &store_bytes, &store_format)
    })
    .await
    .ok()
    .and_then(Result::ok);
    let Some((_content_hash, cache_path)) = stored else {
        pipeline::record_failure("Cache", "could not store subtitle file");
        publish_attempt(&ui, "RustySubs: could not store subtitle file.");
        return false;
    };

    tracing::info!(
        provider = %resolved.provider,
        format = %resolved.format,
        from_cache,
        "RustySubs selected playback subtitle"
    );
    pipeline::record_loaded(
        &resolved.provider,
        &resolved.format,
        resolved.cues,
        resolved.arabic_ratio,
        resolved.score,
        from_cache,
    );
    let loaded_status = format!(
        "RustySubs: loaded {} · {} cues · {:.0}% Arabic{}{}",
        resolved.label,
        resolved.cues,
        resolved.arabic_ratio.clamp(0.0, 1.0) * 100.0,
        if from_cache { " (cached)" } else { "" },
        if saved_library_path.is_some() {
            " · saved to library"
        } else {
            ""
        }
    );
    publish_attempt(&ui, loaded_status);

    let subtitle = crate::mpv_subtitles::ExternalSubtitle {
        url: cache_path.to_string_lossy().into_owned(),
        title: Some(resolved.label.clone()),
        language: Some("ara".to_owned()),
        origin: "RustySubs".to_owned(),
    };
    let (should_send, already_loaded) = {
        let mut guard = crate::mpv_session::lock_session(&session);
        if guard.playback_generation != generation || guard.url.as_deref() != Some(&media_url) {
            (false, false)
        } else {
            let already_loaded = guard.loaded_subtitle_urls.contains(&subtitle.url);
            guard.register_subtitles([subtitle.clone()]);
            guard.loaded_subtitle_urls.insert(subtitle.url.clone());
            (true, already_loaded)
        }
    };
    if !should_send {
        return false;
    }
    let player_controller = controller;
    if already_loaded {
        if manual {
            let existing_track = {
                let snapshot = crate::mpv_session::read_state(&state_slot);
                external_track_id_for_url(&snapshot, &subtitle.url)
            };
            if let Some(track_id) = existing_track {
                if let Err(error) = player_controller.send(
                    playback_mpv::PlaybackCommand::SetSubtitleTrack(Some(track_id)),
                ) {
                    let detail = format!("could not select existing subtitle: {error}");
                    pipeline::record_failure("Playback", &detail);
                    publish_attempt(&ui, format!("RustySubs: {detail}."));
                    return false;
                }
                let selected = wait_for_subtitle_selection(
                    &state_slot,
                    &session,
                    generation,
                    &media_url,
                    &subtitle.url,
                )
                .await;
                if !playback_is_current(&session, generation, &media_url) {
                    return false;
                }
                publish_attempt(
                    &ui,
                    if selected {
                        "RustySubs: selected existing Arabic subtitle (F4)"
                    } else {
                        "RustySubs: could not confirm subtitle selection (F4)"
                    },
                );
                return selected;
            }
            publish_attempt(&ui, "RustySubs: subtitle already loaded (F4)");
        }
        return false;
    }
    crate::mpv_subtitles::record_subtitle_origins(std::slice::from_ref(&subtitle));
    if let Err(error) = player_controller.send(playback_mpv::PlaybackCommand::AddSubtitle {
        url: subtitle.url.clone(),
        title: subtitle.title.clone(),
        language: subtitle.language.clone(),
        select: true,
        request_id: None,
    }) {
        {
            let mut guard = crate::mpv_session::lock_session(&session);
            if guard.playback_generation == generation {
                guard.loaded_subtitle_urls.remove(&subtitle.url);
            }
        }
        let detail = format!("could not add subtitle to player: {error}");
        pipeline::record_failure("Playback", &detail);
        publish_attempt(&ui, format!("RustySubs: {detail}."));
        return false;
    }
    let selected =
        wait_for_subtitle_selection(&state_slot, &session, generation, &media_url, &subtitle.url)
            .await;
    if !playback_is_current(&session, generation, &media_url) {
        return false;
    }
    if !selected {
        tracing::debug!("RustySubs: timed out waiting for mpv subtitle track selection");
        publish_attempt(
            &ui,
            "RustySubs: subtitle added but not selected yet. Choose it from Subtitles if needed.",
        );
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_episode_ids_and_years_from_metadata_text() {
        assert_eq!(parse_episode_from_id("tt0903747:2:5"), (2, 5));
        assert_eq!(parse_episode_from_id("series-id:10:21"), (10, 21));
        assert_eq!(parse_episode_from_id("movie-id"), (0, 0));
        assert_eq!(extract_year_from_text("Show.Name.2024.1080p"), 2024);
        assert_eq!(extract_year_from_text("Show Name (2008)"), 2008);
        assert_eq!(extract_year_from_text("no year here"), 0);
        assert_eq!(extract_year_from_text("Movie.1920x1080.x264"), 0);
        assert_eq!(extract_year_from_text("Blade.Runner.2049.2017.1080p"), 2049);
        assert_eq!(
            extract_release_year_from_source("Blade.Runner.2049.2017.1080p"),
            2017
        );
        assert_eq!(
            extract_release_year_from_source("1917.2019.1080p.WEB-DL"),
            2019
        );
    }

    #[test]
    fn extracts_imdb_ids_and_source_title_aliases() {
        assert_eq!(
            extract_imdb_id("tt0903747:2:5").as_deref(),
            Some("tt0903747")
        );
        assert_eq!(
            extract_imdb_id("series-tt1234567").as_deref(),
            Some("tt1234567")
        );
        assert_eq!(extract_imdb_id("not-an-id"), None);
        assert_eq!(
            title_from_source_name("Show.Name.S02E05.1080p.WEB-DL.mkv").as_deref(),
            Some("Show Name")
        );
        assert_eq!(
            title_from_source_name("Blade.Runner.2049.2017.1080p.BluRay.mkv").as_deref(),
            Some("Blade Runner 2049")
        );
        assert_eq!(
            title_from_source_name("1917.2019.1080p.WEB-DL").as_deref(),
            Some("1917")
        );
        assert_eq!(
            title_from_source_name("[SubsPlease] Attack on Titan - 05 (1080p).mkv").as_deref(),
            Some("Attack on Titan")
        );
        assert_eq!(title_from_source_name("1080p.mkv"), None);
    }

    #[test]
    fn strips_windows_verbatim_prefixes_for_display() {
        assert_eq!(
            display_path(Path::new(r"\\?\C:\Media\Subs")),
            r"C:\Media\Subs"
        );
        assert_eq!(
            display_path(Path::new(r"\\?\UNC\server\share\Subs")),
            r"\\server\share\Subs"
        );
        assert_eq!(display_path(Path::new(r"C:\Media\Subs")), r"C:\Media\Subs");
    }
}
