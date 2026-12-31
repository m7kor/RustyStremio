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

async fn save_settings_for(profile_id: &str, settings: &RustySubsSettings) {
    let Ok(profile_id) = crate::profiles::ProfileId::parse(profile_id.to_owned()) else {
        return;
    };
    let clean = sanitize_settings(settings.clone());
    match serde_json::to_string(&clean) {
        Ok(json) => {
            if let Err(error) = crate::profiles::set_setting(&profile_id, SETTINGS_KEY, &json).await
            {
                tracing::warn!(%error, "failed to persist RustySubs settings");
            }
        }
        Err(error) => tracing::warn!(%error, "failed to serialize RustySubs settings"),
    }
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
            ui.set_player_rustysubs_status(text.into());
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
}

fn extract_year_from_text(text: &str) -> u32 {
    let bytes = text.as_bytes();
    for index in 0..bytes.len().saturating_sub(3) {
        if bytes[index].is_ascii_digit()
            && bytes[index + 1].is_ascii_digit()
            && bytes[index + 2].is_ascii_digit()
            && bytes[index + 3].is_ascii_digit()
            && let Ok(year) = text[index..index + 4].parse::<u32>()
            && (1900..=2100).contains(&year)
        {
            return year;
        }
    }
    0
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
        .or_else(|| preview.release_info.as_deref().map(extract_year_from_text))
        .unwrap_or_else(|| extract_year_from_text(&source_name));
    let fps = regex_fps()
        .captures(&source_name)
        .and_then(|caps| caps.get(1).and_then(|m| m.as_str().parse::<f32>().ok()))
        .unwrap_or(0.0);
    let mut aliases = Vec::new();
    for key in [Some(selected_id), Some(preview.id.as_str())]
        .into_iter()
        .flatten()
    {
        if let Some(library_item) = model.ctx.library.items.get(key)
            && !library_item.name.eq_ignore_ascii_case(&preview.name)
            && !aliases
                .iter()
                .any(|alias: &String| alias.eq_ignore_ascii_case(&library_item.name))
        {
            aliases.push(library_item.name.clone());
        }
    }
    if let Some(library_item) = player.library_item.as_ref()
        && !library_item.name.eq_ignore_ascii_case(&preview.name)
        && !aliases
            .iter()
            .any(|alias| alias.eq_ignore_ascii_case(&library_item.name))
    {
        aliases.push(library_item.name.clone());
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
    })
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

pub(crate) fn install(ui: &MainWindow) {
    let ui_weak = ui.as_weak();
    ui.on_rustysubs_refresh({
        let ui_weak = ui_weak.clone();
        move || {
            let ui_weak = ui_weak.clone();
            tokio::spawn(async move {
                let Some(profile_id) = active_profile_id().await else {
                    return;
                };
                let connected = subdl_key_for(&profile_id).await.is_some();
                let (settings, index) = load_or_scan_library().await;
                let voice = load_voice_sync_for_active_profile().await;
                let ui_voice = ui_weak.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_voice.upgrade() {
                        ui.set_rustysubs_voice_sync(voice);
                    }
                });
                project_state(&ui_weak, settings, connected, index, None);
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
                return;
            };
            match subdl::validate_key(&key).await {
                Ok(()) => match store_subdl_key(&profile_id, &key).await {
                    Ok(()) => {
                        clear_key_input(&ui_weak);
                        pipeline::clear_failures();
                        set_status(&ui_weak, "SubDL connected. Arabic subtitles are ready.");
                        crate::toast::success_weak(ui_weak.clone(), "SubDL connected");
                        let (settings, index) = load_or_scan_library().await;
                        project_state(&ui_weak, settings, true, index, None);
                    }
                    Err(_) => {
                        clear_key_input(&ui_weak);
                        set_status(&ui_weak, "Could not save the SubDL key in the OS vault.");
                    }
                },
                Err(error) => {
                    clear_key_input(&ui_weak);
                    set_status(&ui_weak, format!("{error}"));
                }
            }
        });
    });

    let ui_weak = ui.as_weak();
    ui.on_rustysubs_disconnect(move || {
        let ui_weak = ui_weak.clone();
        tokio::spawn(async move {
            let Some(profile_id) = active_profile_id().await else {
                return;
            };
            match remove_subdl_key(&profile_id).await {
                Ok(()) => {
                    pipeline::clear_failures();
                    set_status(&ui_weak, "SubDL key removed from this device.");
                    let (settings, index) = load_or_scan_library().await;
                    project_state(&ui_weak, settings, false, index, None);
                }
                Err(_) => set_status(&ui_weak, "Could not remove the SubDL key."),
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
            settings.auto_download = enabled;
            save_settings_for(&profile_id, &settings).await;
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_rustysubs_auto_download(enabled);
                }
            });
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
            settings.prefer_local = enabled;
            save_settings_for(&profile_id, &settings).await;
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_rustysubs_prefer_local(enabled);
                }
            });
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
            settings.save_to_library = enabled;
            save_settings_for(&profile_id, &settings).await;
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_rustysubs_save_to_library(enabled);
                }
            });
        });
    });

    let ui_weak = ui.as_weak();
    ui.on_rustysubs_toggle_voice_sync(move |enabled| {
        let ui_weak = ui_weak.clone();
        tokio::spawn(async move {
            let mut sync = crate::subtitle_sync::load_sync_for_active_profile().await;
            sync.voice_sync = enabled;
            crate::subtitle_sync::save_sync_for_active_profile(sync).await;
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_rustysubs_voice_sync(enabled);
                    ui.set_player_subtitle_voice_sync(enabled);
                }
            });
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
                return;
            };
            let mut settings = load_settings_for(&profile_id).await;
            settings
                .roots
                .push(directory.to_string_lossy().into_owned());
            settings = sanitize_settings(settings);
            save_settings_for(&profile_id, &settings).await;
            cache::invalidate_provider(&data_cache_dir(), "Local library");
            let connected = subdl_key_for(&profile_id).await.is_some();
            let (_, index) = scan_active_library().await;
            project_state(
                &ui_weak,
                settings,
                connected,
                index,
                Some("Folder added and scanned.".to_owned()),
            );
        });
    });

    let ui_weak = ui.as_weak();
    ui.on_rustysubs_remove_root(move |path| {
        let path = path.to_string();
        let ui_weak = ui_weak.clone();
        tokio::spawn(async move {
            let Some(profile_id) = active_profile_id().await else {
                return;
            };
            let mut settings = load_settings_for(&profile_id).await;
            settings.roots.retain(|root| root != &path);
            save_settings_for(&profile_id, &settings).await;
            cache::invalidate_provider(&data_cache_dir(), "Local library");
            let connected = subdl_key_for(&profile_id).await.is_some();
            let (_, index) = scan_active_library().await;
            project_state(
                &ui_weak,
                settings,
                connected,
                index,
                Some("Folder removed.".to_owned()),
            );
        });
    });

    let ui_weak = ui.as_weak();
    ui.on_rustysubs_scan(move || {
        let ui_weak = ui_weak.clone();
        {
            let ui_weak = ui_weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_rustysubs_scanning(true);
                    ui.set_rustysubs_status("Scanning subtitle folders...".into());
                }
            });
        }
        tokio::spawn(async move {
            let Some(profile_id) = active_profile_id().await else {
                return;
            };
            let connected = subdl_key_for(&profile_id).await.is_some();
            cache::invalidate_provider(&data_cache_dir(), "Local library");
            let (settings, index) = scan_active_library().await;
            let count = index.as_ref().map(|index| index.items.len()).unwrap_or(0);
            {
                let ui_weak = ui_weak.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_rustysubs_scanning(false);
                    }
                });
            }
            project_state(
                &ui_weak,
                settings,
                connected,
                index,
                Some(format!("Library ready: {count} subtitles indexed.")),
            );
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
                return;
            };
            let connected = subdl_key_for(&profile_id).await.is_some();
            let (settings, index) = load_or_scan_library().await;
            set_status(&ui_weak, "Subtitle cache cleared.");
            project_state(&ui_weak, settings, connected, index, None);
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
    let normalized = stripped.replace('\\', "/");
    if cfg!(windows) {
        normalized.to_ascii_lowercase()
    } else {
        normalized
    }
}

async fn wait_for_subtitle_selection(
    state_slot: &crate::mpv_session::SharedPlaybackState,
    session: &Arc<std::sync::Mutex<crate::mpv_session::SessionState>>,
    generation: u64,
    media_url: &str,
    subtitle_url: &str,
) -> bool {
    let target = normalize_track_path(subtitle_url);
    let deadline = tokio::time::Instant::now() + Duration::from_millis(1600);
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
    provision_for_playback(session, state_slot, controller, core, ui, false).await;
}

pub(crate) async fn fetch_subtitles_now(
    session: Arc<std::sync::Mutex<crate::mpv_session::SessionState>>,
    state_slot: crate::mpv_session::SharedPlaybackState,
    controller: playback_mpv::PlaybackController,
    core: Arc<Runtime<DesktopEnv, AppModel>>,
    ui: slint::Weak<MainWindow>,
) {
    provision_for_playback(session, state_slot, controller, core, ui, true).await;
}

async fn provision_for_playback(
    session: Arc<std::sync::Mutex<crate::mpv_session::SessionState>>,
    state_slot: crate::mpv_session::SharedPlaybackState,
    controller: playback_mpv::PlaybackController,
    core: Arc<Runtime<DesktopEnv, AppModel>>,
    ui: slint::Weak<MainWindow>,
    manual: bool,
) {
    let (generation, media_url) = {
        let guard = crate::mpv_session::lock_session(&session);
        (guard.playback_generation, guard.url.clone())
    };
    let Some(media_url) = media_url else {
        return;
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
    for attempt in 0..8 {
        if let Some(query) =
            playback_subtitle_query(&core, &media_url, filename_hint.as_deref(), duration_secs)
        {
            playback_query = Some(query);
            break;
        }
        if attempt == 7 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
        if !playback_is_current(&session, generation, &media_url) {
            return;
        }
    }
    let Some(playback_query) = playback_query else {
        tracing::debug!("RustySubs: metadata unavailable for subtitle provisioning");
        pipeline::record_failure("Metadata", "metadata unavailable for playback");
        update_player_status(&ui, "RustySubs: metadata unavailable.");
        update_diagnostics_ui(&ui);
        return;
    };
    let Some(profile_id) = active_profile_id().await else {
        return;
    };
    let settings = load_settings_for(&profile_id).await;
    if !manual && !settings.prefer_local && !settings.auto_download {
        pipeline::record_skipped("RustySubs disabled for this profile");
        publish_attempt(&ui, "RustySubs: disabled");
        return;
    }

    let fingerprint = cache::ResolutionFingerprint::new(
        &playback_query.query,
        &settings,
        playback_query.download_duration,
        playback_query.fps,
    );
    let failure_key = format!("{}:{}", profile_id, fingerprint.key());
    let cache_root = data_cache_dir();
    let library_root = library_cache_root(&cache_root, &profile_id);
    update_player_status(&ui, "RustySubs: finding Arabic subtitle...");
    tracing::debug!("RustySubs: evaluating playback metadata for subtitle provisioning");

    let mut resolved = lookup_cached_resolution(cache_root.clone(), fingerprint.clone()).await;
    let mut from_cache = resolved.is_some();
    if resolved.is_none() {
        let _flight = pipeline::acquire_single_flight(&fingerprint.key()).await;
        if !playback_is_current(&session, generation, &media_url) {
            return;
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
                return;
            }
            match subdl_key_for(&profile_id).await {
                Some(api_key) => {
                    update_player_status(&ui, "RustySubs: searching SubDL...");
                    let download_query = to_subdl_query(&playback_query);
                    let save_root = if settings.save_to_library {
                        settings.roots.first().map(PathBuf::from)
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
                    let search_result = async {
                        let download = search.await?;
                        let stats = formats::inspect_subtitle_bytes(&download.bytes)
                            .ok()
                            .map(|inspected| inspected.stats)
                            .unwrap_or_default();
                        if let Some(root) = save_root {
                            let _ = library::save_download_to_library(
                                &root,
                                &playback_query.query,
                                &download.bytes,
                                &download.format,
                            );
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
                        return;
                    }
                    match search_result {
                        Ok(found) => {
                            pipeline::clear_failures();
                            remember_resolution(
                                cache_root.clone(),
                                fingerprint.clone(),
                                found.clone(),
                                cache::REMOTE_RESOLUTION_TTL_SECS,
                            )
                            .await;
                            resolved = Some(found);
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
                            return;
                        }
                    }
                }
                None => {
                    pipeline::record_failure("SubDL", "API key not connected");
                    publish_attempt(&ui, "RustySubs: add a SubDL key in RustySubs settings.");
                    return;
                }
            }
        }
    }

    let Some(resolved) = resolved else {
        if !settings.auto_download {
            pipeline::record_failure("Local library", "no matching Arabic subtitle");
            publish_attempt(&ui, "RustySubs: no matching local Arabic subtitle.");
        } else {
            pipeline::record_failure("RustySubs", "no matching Arabic subtitle");
            update_diagnostics_ui(&ui);
        }
        return;
    };
    if !playback_is_current(&session, generation, &media_url) {
        return;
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
        return;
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
        "RustySubs: loaded {} · {} cues · {:.0}% Arabic{}",
        resolved.label,
        resolved.cues,
        resolved.arabic_ratio.clamp(0.0, 1.0) * 100.0,
        if from_cache { " (cached)" } else { "" }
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
        return;
    }
    if manual && already_loaded {
        publish_attempt(&ui, "RustySubs: subtitle already loaded (F4)");
        return;
    }
    crate::mpv_subtitles::record_subtitle_origins(std::slice::from_ref(&subtitle));
    let player_controller = controller;
    crate::mpv_session::log_command(player_controller.send(
        playback_mpv::PlaybackCommand::AddSubtitle {
            url: subtitle.url.clone(),
            title: subtitle.title.clone(),
            language: subtitle.language.clone(),
            select: true,
            request_id: None,
        },
    ));
    let selected =
        wait_for_subtitle_selection(&state_slot, &session, generation, &media_url, &subtitle.url)
            .await;
    if !selected {
        tracing::debug!("RustySubs: timed out waiting for mpv subtitle track selection");
    }
    if !playback_is_current(&session, generation, &media_url) {
        return;
    }
    let auto_sync = crate::mpv_session::lock_session(&session)
        .subtitle_sync
        .auto_sync;
    if auto_sync {
        crate::mpv_integration::schedule_subtitle_auto_sync(
            session,
            state_slot,
            player_controller,
            core,
            ui,
            false,
        );
    }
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
