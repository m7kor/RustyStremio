use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{OnceLock, RwLock},
};

use playback_mpv::{PlaybackCommand, PlaybackController, PlaybackState};
use stremio_core::{
    models::{common::Loadable, player::Player},
    types::resource::Subtitles,
};

use crate::{MainWindow, mpv_format::expand_language_code};

/// Shown for subtitles carried on the stream itself rather than fetched from an
/// add-on's subtitles resource.
pub(super) const STREAM_SUBTITLE_ORIGIN: &str = "Stream";
/// Shown for external sidecar subtitle files discovered inside the torrent pack.
pub(super) const TORRENT_SIDECAR_ORIGIN: &str = "Torrent";
/// Shown for subtitles dragged and dropped onto the player window.
pub(super) const DROPPED_SUBTITLE_ORIGIN: &str = "Local";
/// Language tag passed to `sub-add` so dropped files group under `"Other"` in
/// the Subtitles Languages column.
pub(super) const DROPPED_SUBTITLE_LANGUAGE: &str = "other";
/// Fallback when an add-on's transport URL is no longer in the profile.
pub(super) const UNKNOWN_SUBTITLE_ORIGIN: &str = "Addon";
/// Cap optional addon subtitle tracks pushed in a single burst so a popular
/// episode with hundreds of addon entries never floods libmpv, the embedded
/// subtitle proxy or third-party subtitle hosts (which rate-limit with 429).
pub(super) const MAX_EXTERNAL_SUBTITLES_PER_BURST: usize = 16;

static SUBTITLE_ORIGINS: OnceLock<RwLock<HashMap<String, String>>> = OnceLock::new();

pub(super) fn subtitle_origins() -> &'static RwLock<HashMap<String, String>> {
    SUBTITLE_ORIGINS.get_or_init(Default::default)
}

pub(super) fn apply_subtitle_style_to_mpv(
    controller: &PlaybackController,
    style: &crate::subtitle_sync::SubtitleStyle,
) {
    fn log_result(result: Result<(), playback_mpv::MpvError>) {
        if let Err(error) = result {
            tracing::warn!(%error, "MPV command failed");
        }
    }
    let clean = style.sanitized();
    log_result(controller.send(PlaybackCommand::SetSubtitleFont(clean.font.clone())));
    log_result(controller.send(PlaybackCommand::SetSubtitleColor(clean.text_color.clone())));
    log_result(controller.send(PlaybackCommand::SetSubtitleBorderColor(
        clean.border_color.clone(),
    )));
    log_result(
        controller.send(PlaybackCommand::SetSubtitleBorderSize(f64::from(
            clean.border_size,
        ))),
    );
    log_result(
        controller.send(PlaybackCommand::SetSubtitleShadowOffset(f64::from(
            clean.shadow_offset,
        ))),
    );
    log_result(controller.send(PlaybackCommand::SetSubtitleBorderStyle(
        clean.mpv_border_style().to_owned(),
    )));
    log_result(controller.send(PlaybackCommand::SetSubtitleBackColor(
        clean.mpv_back_color(),
    )));
    log_result(controller.send(PlaybackCommand::SetSubtitleAssOverride(
        clean.mpv_ass_override().to_owned(),
    )));
}

pub(super) fn project_subtitle_style_to_ui(
    ui: &MainWindow,
    style: &crate::subtitle_sync::SubtitleStyle,
) {
    let clean = style.sanitized();
    ui.set_player_subtitle_font_idx(clean.font_index());
    ui.set_player_subtitle_text_color_idx(
        crate::subtitle_sync::SUBTITLE_TEXT_COLORS
            .iter()
            .position(|c| c.eq_ignore_ascii_case(&clean.text_color))
            .unwrap_or(0) as i32,
    );
    ui.set_player_subtitle_border_color_idx(
        crate::subtitle_sync::SUBTITLE_BORDER_COLORS
            .iter()
            .position(|c| c.eq_ignore_ascii_case(&clean.border_color))
            .unwrap_or(0) as i32,
    );
    ui.set_player_subtitle_border_size(clean.border_size);
    ui.set_player_subtitle_shadow_offset(clean.shadow_offset);
    ui.set_player_subtitle_back_color_idx(
        crate::subtitle_sync::SUBTITLE_BACK_COLORS
            .iter()
            .position(|c| c.eq_ignore_ascii_case(&clean.back_color))
            .unwrap_or(0) as i32,
    );
    ui.set_player_subtitle_back_opacity(clean.back_opacity);
    ui.set_player_subtitle_override_ass(clean.override_ass);
    ui.set_player_subtitle_show_style_panel(clean.show_style_panel);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ExternalSubtitle {
    pub url: String,
    pub title: Option<String>,
    pub language: Option<String>,
    pub origin: String,
}

impl ExternalSubtitle {
    pub(super) fn from_resource(subtitle: &Subtitles, origin: &str) -> Self {
        let url = subtitle.url.to_string();
        let title = subtitle
            .label
            .as_deref()
            .map(str::trim)
            .filter(|label| !label.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| Some(url.clone()));
        let language = Some(subtitle.lang.trim())
            .filter(|language| !language.is_empty())
            .map(ToOwned::to_owned);
        Self {
            url,
            title,
            language,
            origin: origin.to_owned(),
        }
    }
}

pub(super) fn record_subtitle_origins(subtitles: &[ExternalSubtitle]) {
    let mut origins = subtitle_origins()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for subtitle in subtitles {
        origins.insert(subtitle.url.clone(), subtitle.origin.clone());
    }
}

pub(super) fn addon_origin(base: &str, addon_names: &[(String, String)]) -> String {
    addon_names
        .iter()
        .find(|(transport_url, _)| transport_url == base)
        .map_or_else(
            || UNKNOWN_SUBTITLE_ORIGIN.to_owned(),
            |(_, name)| name.clone(),
        )
}

pub(super) fn subtitle_origin(source_url: Option<&str>) -> Option<String> {
    let source_url = source_url?;
    subtitle_origins()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(source_url)
        .cloned()
}

pub(super) fn strip_windows_verbatim_prefix(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        raw.to_owned()
    }
}

pub(super) fn normalize_subtitle_path_key(raw: &str, case_insensitive: bool) -> String {
    let normalized = strip_windows_verbatim_prefix(raw).replace('\\', "/");
    if case_insensitive {
        normalized.to_lowercase()
    } else {
        normalized
    }
}

pub(super) fn normalize_subtitle_key(path: &std::path::Path) -> String {
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    normalize_subtitle_path_key(&canonical.to_string_lossy(), cfg!(windows))
}

#[cfg(target_os = "windows")]
pub(super) fn pick_subtitle_file_dialog() -> Option<PathBuf> {
    use windows::{
        Win32::{
            System::Com::{
                CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
                CoTaskMemFree, CoUninitialize,
            },
            UI::Shell::{
                Common::COMDLG_FILTERSPEC, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FileOpenDialog,
                IFileOpenDialog, SIGDN_FILESYSPATH,
            },
        },
        core::w,
    };

    // SAFETY: Standard STA COM initialization on a dedicated worker thread.
    unsafe {
        let init_hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let should_uninit = init_hr.is_ok();
        let result = (|| -> Option<PathBuf> {
            let dialog: IFileOpenDialog =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
            let mut opts = dialog.GetOptions().ok()?;
            opts |= FOS_FORCEFILESYSTEM | FOS_FILEMUSTEXIST;
            let _ = dialog.SetOptions(opts);
            let _ = dialog.SetTitle(w!("Select Subtitle File"));
            let filters = [
                COMDLG_FILTERSPEC {
                    pszName: w!("Subtitle files"),
                    pszSpec: w!(
                        "*.srt;*.ass;*.ssa;*.vtt;*.sub;*.idx;*.sup;*.smi;*.sami;*.mpl2;*.lrc;*.scc;*.stl;*.jss;*.rt;*.pjs;*.aqt;*.mks;*.txt"
                    ),
                },
                COMDLG_FILTERSPEC {
                    pszName: w!("All files"),
                    pszSpec: w!("*.*"),
                },
            ];
            let _ = dialog.SetFileTypes(&filters);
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
pub(super) fn pick_subtitle_file_dialog() -> Option<PathBuf> {
    None
}

pub(super) fn collect_player_subtitles(
    player: &Player,
    addon_names: &[(String, String)],
) -> Vec<ExternalSubtitle> {
    let mut subtitles = Vec::new();
    if let Some(selected) = player.selected.as_ref() {
        subtitles.extend(
            selected
                .stream
                .subtitles
                .iter()
                .map(|subtitle| ExternalSubtitle::from_resource(subtitle, STREAM_SUBTITLE_ORIGIN)),
        );
    }
    for resource in &player.subtitles {
        let Some(Loadable::Ready(addon_subtitles)) = resource.content.as_ref() else {
            continue;
        };
        let origin = addon_origin(resource.request.base.as_str(), addon_names);
        subtitles.extend(
            addon_subtitles
                .iter()
                .map(|subtitle| ExternalSubtitle::from_resource(subtitle, &origin)),
        );
    }
    subtitles
}

fn subtitle_priority(language: Option<&str>, preferred: Option<&str>) -> u8 {
    let Some(lang) = language.map(|s| s.trim().to_ascii_lowercase()) else {
        return 3;
    };
    if let Some(pref) = preferred.filter(|p| !p.is_empty() && *p != "none") {
        let expanded = expand_language_code(pref);
        if expanded
            .split(',')
            .any(|candidate| candidate.eq_ignore_ascii_case(&lang))
        {
            return 0;
        }
    }
    if matches!(
        lang.as_str(),
        "ar" | "ara" | "arabic" | "ar-sa" | "ar-eg" | "ar-ae" | "ar-sy"
    ) || lang.contains("arab")
    {
        return 1;
    }
    if matches!(lang.as_str(), "en" | "eng" | "english") {
        return 2;
    }
    3
}

pub(super) fn rewrite_loopback_subtitle_url(raw: &str, active_origin: Option<&str>) -> String {
    let Some(target_origin) = active_origin else {
        return raw.to_owned();
    };
    let Ok(parsed) = url::Url::parse(raw) else {
        return raw.to_owned();
    };
    let path = parsed.path();
    if path != "/subtitles.vtt" && !path.starts_with("/subtitles.") {
        return raw.to_owned();
    }
    let is_default_loopback = parsed.scheme() == "http"
        && parsed.port() == Some(11470)
        && parsed
            .host_str()
            .is_some_and(|h| h == "127.0.0.1" || h.eq_ignore_ascii_case("localhost"));
    if !is_default_loopback || parsed.origin().ascii_serialization() == target_origin {
        return raw.to_owned();
    }
    let mut rewritten = String::with_capacity(raw.len() + 16);
    rewritten.push_str(target_origin.trim_end_matches('/'));
    rewritten.push_str(path);
    if let Some(query) = parsed.query() {
        rewritten.push('?');
        rewritten.push_str(query);
    }
    rewritten
}

pub(super) fn secs_to_core_millis(secs: f64) -> u64 {
    if !secs.is_finite() || secs <= 0.0 {
        return 0;
    }
    (secs * 1_000.0).round() as u64
}

pub(super) fn core_resume_time_secs(time_offset_ms: u64, duration_ms: u64) -> Option<f64> {
    if time_offset_ms == 0 {
        return None;
    }
    if duration_ms > 0 && time_offset_ms >= duration_ms.saturating_mul(95) / 100 {
        return None;
    }
    Some(time_offset_ms as f64 / 1_000.0)
}

pub(super) fn filter_external_subtitles_for_send(
    subtitles: Vec<ExternalSubtitle>,
    limit: usize,
    preferred_lang: Option<&str>,
) -> (Vec<ExternalSubtitle>, usize) {
    let mut seen = HashSet::new();
    let mut deduped = Vec::with_capacity(subtitles.len());
    for subtitle in subtitles {
        if seen.insert(subtitle.url.clone()) {
            deduped.push(subtitle);
        }
    }
    deduped.sort_by_key(|sub| subtitle_priority(sub.language.as_deref(), preferred_lang));
    let capped = deduped.len().saturating_sub(limit);
    deduped.truncate(limit);
    (deduped, capped)
}

/// Routes an external HTTP/HTTPS subtitle URL through the embedded server's
/// header-stripping `/subtitles.<ext>?from=...` proxy when `proxy_external` is
/// active (i.e. libmpv's `http-header-fields` carries our loopback auth token).
/// This guarantees the token never leaves `127.0.0.1` toward subtitle hosts.
pub(super) fn proxy_external_subtitle_url(
    url_str: &str,
    active_origin: Option<&str>,
    proxy_external: bool,
) -> String {
    if !proxy_external {
        return url_str.to_owned();
    }
    let Some(origin) = active_origin else {
        return url_str.to_owned();
    };
    let Ok(parsed) = url::Url::parse(url_str) else {
        return url_str.to_owned();
    };
    if !matches!(parsed.scheme(), "http" | "https") {
        return url_str.to_owned();
    }
    if parsed.origin().ascii_serialization() == origin {
        return url_str.to_owned();
    }
    let path_lower = parsed.path().to_ascii_lowercase();
    let ext = if path_lower.ends_with(".srt") {
        "srt"
    } else if path_lower.ends_with(".ass") {
        "ass"
    } else if path_lower.ends_with(".ssa") {
        "ssa"
    } else {
        "vtt"
    };
    let encoded: String = url::form_urlencoded::byte_serialize(url_str.as_bytes()).collect();
    format!("{origin}/subtitles.{ext}?from={encoded}")
}

pub(super) fn send_external_subtitles(
    controller: &PlaybackController,
    subtitles: Vec<ExternalSubtitle>,
    _ui: &slint::Weak<MainWindow>,
    preferred_lang: Option<&str>,
    proxy_external: bool,
) {
    let active_origin = core_env::embedded_server_origin();
    let subtitles = subtitles
        .into_iter()
        .map(|mut subtitle| {
            let rewritten = rewrite_loopback_subtitle_url(&subtitle.url, active_origin);
            subtitle.url = proxy_external_subtitle_url(&rewritten, active_origin, proxy_external);
            subtitle
        })
        .collect::<Vec<_>>();
    let (subtitles, capped) = filter_external_subtitles_for_send(
        subtitles,
        MAX_EXTERNAL_SUBTITLES_PER_BURST,
        preferred_lang,
    );
    if !subtitles.is_empty() {
        tracing::info!(
            count = subtitles.len(),
            capped,
            preferred_lang = ?preferred_lang,
            "sending external addon subtitles to MPV"
        );
    }
    record_subtitle_origins(&subtitles);
    let mut dropped = 0usize;
    for subtitle in subtitles {
        if let Err(error) = controller.send(PlaybackCommand::AddSubtitle {
            url: subtitle.url,
            title: subtitle.title,
            language: subtitle.language,
            select: false,
            request_id: None,
        }) {
            if matches!(error, playback_mpv::MpvError::CommandQueueFull) {
                dropped += 1;
                break;
            }
            tracing::warn!(%error, "optional addon subtitle command failed");
        }
    }
    if dropped > 0 {
        tracing::warn!(
            dropped,
            "MPV command queue full; skipped remaining optional addon subtitles without interrupting playback"
        );
    }
}

/// Extracts `(info_hash, file_idx)` when `stream_url` points to our embedded
/// stream-server (either `/{hash}/{idx}` or `/stream/{hash}/{idx}`).
pub(super) fn parse_stream_server_file_ref(
    stream_url: &str,
    embedded_origin: &str,
) -> Option<(String, usize)> {
    let parsed = url::Url::parse(stream_url).ok()?;
    if parsed.origin().ascii_serialization() != embedded_origin {
        return None;
    }
    let segments: Vec<&str> = parsed.path_segments()?.filter(|s| !s.is_empty()).collect();
    let (hash, idx) = match segments.as_slice() {
        [hash, idx] => (*hash, *idx),
        ["stream", hash, idx] => (*hash, *idx),
        _ => return None,
    };
    if hash.len() != 40 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let file_idx = idx.parse::<usize>().ok()?;
    Some((hash.to_ascii_lowercase(), file_idx))
}

#[derive(serde::Deserialize)]
struct SidecarListPayload {
    #[serde(default)]
    subtitles: Vec<SidecarEntry>,
}

#[derive(serde::Deserialize)]
struct SidecarEntry {
    name: String,
    lang: Option<String>,
    url: String,
}

pub(super) fn parse_sidecar_subtitles_json(
    body: &[u8],
    embedded_origin: &str,
) -> Vec<ExternalSubtitle> {
    let Ok(payload) = serde_json::from_slice::<SidecarListPayload>(body) else {
        return Vec::new();
    };
    let origin = embedded_origin.trim_end_matches('/');
    payload
        .subtitles
        .into_iter()
        .filter(|entry| entry.url.starts_with('/'))
        .map(|entry| ExternalSubtitle {
            url: format!("{origin}{}", entry.url),
            title: Some(entry.name),
            language: entry.lang,
            origin: TORRENT_SIDECAR_ORIGIN.to_owned(),
        })
        .collect()
}

pub(super) async fn fetch_sidecar_subtitles(stream_url: &str) -> Vec<ExternalSubtitle> {
    let Some(origin) = core_env::embedded_server_origin() else {
        return Vec::new();
    };
    let Some((info_hash, file_idx)) = parse_stream_server_file_ref(stream_url, origin) else {
        return Vec::new();
    };
    let endpoint = format!(
        "{}/{info_hash}/{file_idx}/sidecarSubtitles",
        origin.trim_end_matches('/')
    );
    let mut request = crate::http_clients::api()
        .get(&endpoint)
        .timeout(std::time::Duration::from_secs(5));
    if let Some(token) = core_env::embedded_server_token_for(&endpoint) {
        request = request.header("x-stremio-token", token);
    }
    let Ok(resp) = request.send().await else {
        return Vec::new();
    };
    if !resp.status().is_success() {
        return Vec::new();
    }
    let Ok(bytes) = resp.bytes().await else {
        return Vec::new();
    };
    parse_sidecar_subtitles_json(&bytes, origin)
}

/// Returns the URL of the external subtitle track that is actually selected
/// in libmpv right now. Never guesses from the catalog: auto-sync must not
/// download random remote subtitles before the user (or RustySubs) selects one.
/// Returns a short label when the currently selected subtitle track is already
/// Arabic, so RustySubs auto-provisioning can avoid downloading over a track
/// the player already selected (for example an embedded or torrent sidecar
/// Arabic subtitle). Manual F4 fetch ignores this and always resolves again.
pub(super) fn active_arabic_subtitle_label(state: &PlaybackState) -> Option<String> {
    let active_id = state.active_subtitle_track.as_deref()?;
    let track = state
        .subtitle_tracks
        .iter()
        .find(|track| track.id == active_id)?;
    let lang = track
        .language
        .as_deref()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let title = track.title.as_deref().unwrap_or_default().trim();
    let arabic_lang = matches!(
        lang.as_str(),
        "ar" | "ara"
            | "arabic"
            | "ar-sa"
            | "ar-eg"
            | "ar-ae"
            | "ar-sy"
            | "ar-lb"
            | "ar-iq"
            | "ar-ma"
            | "ar-tn"
            | "ar-dz"
            | "ar-jo"
    ) || lang.contains("arab");
    let arabic_title = title.to_ascii_lowercase().contains("arabic")
        || title.contains("عربي")
        || title.chars().any(|character| {
            ('\u{0600}'..='\u{06FF}').contains(&character)
                || ('\u{0750}'..='\u{077F}').contains(&character)
                || ('\u{08A0}'..='\u{08FF}').contains(&character)
                || ('\u{FB50}'..='\u{FDFF}').contains(&character)
                || ('\u{FE70}'..='\u{FEFF}').contains(&character)
        });
    if !arabic_lang && !arabic_title {
        return None;
    }
    if !title.is_empty() {
        let label: String = title.chars().take(60).collect();
        return Some(label);
    }
    if !lang.is_empty() {
        return Some(lang.to_ascii_uppercase());
    }
    Some("Arabic subtitle".to_owned())
}

pub(super) fn selected_external_subtitle_url(state: &PlaybackState) -> Option<String> {
    state
        .active_subtitle_track
        .as_deref()
        .and_then(|active_id| {
            state
                .subtitle_tracks
                .iter()
                .find(|track| track.id == active_id && track.external)
                .and_then(|track| track.source_url.as_deref())
                .filter(|url| !url.trim().is_empty())
                .map(ToOwned::to_owned)
        })
}

pub(super) fn active_external_subtitle_url(
    state: &PlaybackState,
    subtitle_catalog: &[ExternalSubtitle],
) -> Option<String> {
    selected_external_subtitle_url(state).or_else(|| {
        let active_origin = core_env::embedded_server_origin();
        subtitle_catalog
            .first()
            .map(|sub| rewrite_loopback_subtitle_url(&sub.url, active_origin))
    })
}

pub(super) fn find_embedded_text_subtitle_ordinal(state: &PlaybackState) -> Option<usize> {
    state
        .subtitle_tracks
        .iter()
        .filter(|track| !track.external)
        .enumerate()
        .find(|(_, track)| crate::subtitle_sync::is_text_subtitle_codec(track.codec.as_deref()))
        .map(|(ordinal, _)| ordinal)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_stream_server_file_references_strictly() {
        let origin = "http://127.0.0.1:11470";
        assert_eq!(
            parse_stream_server_file_ref(
                "http://127.0.0.1:11470/7882835021e2df0efc04748fb44e82dffd7f2050/12?tr=udp://x",
                origin
            ),
            Some(("7882835021e2df0efc04748fb44e82dffd7f2050".to_owned(), 12))
        );
        assert_eq!(
            parse_stream_server_file_ref(
                "http://127.0.0.1:11470/stream/7882835021E2DF0EFC04748FB44E82DFFD7F2050/3",
                origin
            ),
            Some(("7882835021e2df0efc04748fb44e82dffd7f2050".to_owned(), 3))
        );
        assert_eq!(
            parse_stream_server_file_ref(
                "https://evil.example/7882835021e2df0efc04748fb44e82dffd7f2050/1",
                origin
            ),
            None
        );
        assert_eq!(
            parse_stream_server_file_ref("http://127.0.0.1:11470/notahash/1", origin),
            None
        );
    }

    #[test]
    fn parses_sidecar_subtitles_json_with_torrent_origin() {
        let raw =
            br#"{"subtitles":[{"name":"Ep01.ar.ass","lang":"ara","url":"/abc/5/subtitles.ass"}]}"#;
        let parsed = parse_sidecar_subtitles_json(raw, "http://127.0.0.1:54321");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].url, "http://127.0.0.1:54321/abc/5/subtitles.ass");
        assert_eq!(parsed[0].origin, TORRENT_SIDECAR_ORIGIN);
        assert_eq!(parsed[0].language.as_deref(), Some("ara"));
    }

    #[test]
    fn detects_active_arabic_subtitle_tracks() {
        let track =
            |id: &str, language: Option<&str>, title: Option<&str>| playback_mpv::SubtitleTrack {
                id: id.to_owned(),
                title: title.map(ToOwned::to_owned),
                language: language.map(ToOwned::to_owned),
                codec: Some("subrip".to_owned()),
                selected: true,
                external: false,
                source_url: None,
            };
        let state = PlaybackState {
            subtitle_tracks: std::sync::Arc::from([
                track("1", Some("eng"), Some("English")),
                track("2", Some("ara"), Some("RustySubs · SubDL · AR")),
            ]),
            active_subtitle_track: Some("1".to_owned()),
            ..PlaybackState::default()
        };
        assert_eq!(active_arabic_subtitle_label(&state), None);
        let state = PlaybackState {
            active_subtitle_track: Some("2".to_owned()),
            ..state
        };
        assert_eq!(
            active_arabic_subtitle_label(&state).as_deref(),
            Some("RustySubs · SubDL · AR")
        );
        let title_only = PlaybackState {
            subtitle_tracks: std::sync::Arc::from([track("3", None, Some("عربي"))]),
            active_subtitle_track: Some("3".to_owned()),
            ..PlaybackState::default()
        };
        assert_eq!(
            active_arabic_subtitle_label(&title_only).as_deref(),
            Some("عربي")
        );
    }

    #[test]
    fn detects_only_text_embedded_subtitle_ordinal() {
        let state = PlaybackState {
            subtitle_tracks: std::sync::Arc::from([
                playback_mpv::SubtitleTrack {
                    id: "1".to_owned(),
                    title: None,
                    language: Some("eng".to_owned()),
                    codec: Some("hdmv_pgs_subtitle".to_owned()),
                    selected: false,
                    external: false,
                    source_url: None,
                },
                playback_mpv::SubtitleTrack {
                    id: "2".to_owned(),
                    title: None,
                    language: Some("eng".to_owned()),
                    codec: Some("subrip".to_owned()),
                    selected: false,
                    external: false,
                    source_url: None,
                },
            ]),
            ..PlaybackState::default()
        };
        assert_eq!(find_embedded_text_subtitle_ordinal(&state), Some(1));
    }

    #[test]
    fn proxies_external_subtitles_only_when_loopback_token_is_active() {
        let origin = Some("http://127.0.0.1:11470");
        assert_eq!(
            proxy_external_subtitle_url("https://subs.example.com/ar.srt", origin, false),
            "https://subs.example.com/ar.srt"
        );
        let proxied = proxy_external_subtitle_url("https://subs.example.com/ar.srt", origin, true);
        assert!(proxied.starts_with("http://127.0.0.1:11470/subtitles.srt?from="));
        assert!(proxied.contains("https%3A%2F%2Fsubs.example.com%2Far.srt"));
        // Already on embedded server -> leave untouched.
        assert_eq!(
            proxy_external_subtitle_url("http://127.0.0.1:11470/abc/0/subtitles.vtt", origin, true),
            "http://127.0.0.1:11470/abc/0/subtitles.vtt"
        );
        // Local file path -> leave untouched.
        assert_eq!(
            proxy_external_subtitle_url(r"C:\Subs\movie.srt", origin, true),
            r"C:\Subs\movie.srt"
        );
    }
}
