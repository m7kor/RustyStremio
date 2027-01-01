use std::{
    cmp::Ordering,
    collections::{BTreeSet, HashMap},
    path::Path,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

use core_env::DesktopEnv;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::Deserialize;
use slint::{ComponentHandle, Image, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel};
use stremio_core::{
    models::player::Selected as PlayerSelected,
    runtime::Runtime,
    types::{
        addon::{ResourcePath, ResourceRequest},
        resource::{Stream, StreamBehaviorHints, StreamSource},
    },
};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::{
    AppModel, EpisodeItem, MainWindow, NavigationController, NavigationIntent, TorrentEpisodeItem,
};

const METADATA_POLL_INTERVAL: Duration = Duration::from_millis(500);
const METADATA_TIMEOUT: Duration = Duration::from_secs(60);
const STATS_REFRESH_INTERVAL: Duration = Duration::from_secs(2);
const CINEMETA_BASE: &str = "https://v3-cinemeta.strem.io";
const CINEMETA_MANIFEST: &str = "https://v3-cinemeta.strem.io/manifest.json";

const VIDEO_EXTENSIONS: &[&str] = &[
    "mkv", "mp4", "avi", "mov", "wmv", "webm", "m4v", "mpg", "mpeg", "ts", "m2ts", "flv", "ogv",
    "divx", "vob", "iso",
];

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MagnetRequest {
    pub raw_url: String,
    pub info_hash: [u8; 20],
    pub info_hash_hex: String,
    pub name: Option<String>,
    pub announce: Vec<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RawTorrentFile {
    pub index: Option<usize>,
    pub name: String,
    #[serde(default)]
    pub path: Option<String>,
    pub length: u64,
    #[serde(default)]
    pub downloaded: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DisplayTorrentFile {
    pub index: usize,
    pub name: String,
    pub size_bytes: u64,
    pub size_label: String,
}

#[derive(Clone, Debug)]
struct EnrichedTorrentEntry {
    file_idx: usize,
    id: String,
    raw_name: String,
    display_title: String,
    released: String,
    size_bytes: u64,
    size_label: String,
    season: Option<u32>,
    episode: Option<u32>,
    progress: f32,
    thumbnail_url: Option<String>,
    thumbnail: Option<SharedPixelBuffer<Rgba8Pixel>>,
}

#[derive(Clone, Debug, Default)]
struct CinemetaMeta {
    id: String,
    media_type: String,
    name: String,
    description: Option<String>,
    release_info: Option<String>,
    runtime: Option<String>,
    imdb_rating: Option<String>,
    genres: Vec<String>,
    cast: Vec<String>,
    logo_url: Option<String>,
    background_url: Option<String>,
    episodes: HashMap<(u32, u32), CinemetaVideo>,
}

#[derive(Clone, Debug)]
struct CinemetaVideo {
    title: String,
    released: String,
    thumbnail: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EngineStatsResponse {
    name: Option<String>,
    #[serde(alias = "info_hash")]
    info_hash: Option<String>,
    #[serde(default)]
    files: Vec<RawTorrentFile>,
    #[serde(default)]
    has_metadata: bool,
    #[serde(default)]
    peers: u64,
    #[serde(default)]
    download_speed: f64,
    error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CinemetaCatalogResponse {
    #[serde(default)]
    metas: Vec<CinemetaCatalogItem>,
}

#[derive(Debug, Deserialize)]
struct CinemetaCatalogItem {
    id: String,
    #[serde(rename = "type")]
    media_type: String,
    name: String,
    #[serde(rename = "releaseInfo")]
    release_info: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CinemetaMetaResponse {
    meta: Option<CinemetaMetaPayload>,
}

#[derive(Debug, Deserialize)]
struct CinemetaMetaPayload {
    id: String,
    #[serde(rename = "type")]
    media_type: String,
    name: String,
    description: Option<String>,
    #[serde(rename = "releaseInfo")]
    release_info: Option<String>,
    runtime: Option<String>,
    #[serde(rename = "imdbRating")]
    imdb_rating: Option<String>,
    #[serde(default)]
    genres: Vec<String>,
    #[serde(default)]
    cast: Vec<String>,
    logo: Option<String>,
    background: Option<String>,
    #[serde(default)]
    videos: Vec<CinemetaVideoPayload>,
}

#[derive(Debug, Deserialize)]
struct CinemetaVideoPayload {
    name: Option<String>,
    title: Option<String>,
    season: Option<u32>,
    episode: Option<u32>,
    released: Option<String>,
    thumbnail: Option<String>,
}

#[derive(Default)]
struct TorrentPageSession {
    generation: u64,
    cancel: Option<CancellationToken>,
    server_url: Option<String>,
    info_hash_hex: Option<String>,
    existed_before: Option<bool>,
    active_magnet: Option<MagnetRequest>,
    resolved_title: String,
    raw_name: String,
    entries: Vec<EnrichedTorrentEntry>,
    seasons: Vec<i32>,
    active_season: i32,
    search_query: String,
    cinemeta: Option<CinemetaMeta>,
    current_playing_file_idx: Option<usize>,
    player_playlist_active: bool,
}

static PICKER_STATE: OnceLock<Mutex<TorrentPageSession>> = OnceLock::new();

fn picker_state() -> &'static Mutex<TorrentPageSession> {
    PICKER_STATE.get_or_init(Default::default)
}

fn lock_state() -> std::sync::MutexGuard<'static, TorrentPageSession> {
    picker_state()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub fn extract_magnet_from_text(text: &str) -> Option<String> {
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("magnet:"))
        {
            return Some(trimmed.to_owned());
        }
        return None;
    }
    None
}

pub fn is_video_file(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            VIDEO_EXTENSIONS
                .iter()
                .any(|supported| ext.eq_ignore_ascii_case(supported))
        })
}

pub fn is_sample_file(name: &str) -> bool {
    for segment in name.split(['/', '\\']) {
        if segment.eq_ignore_ascii_case("sample") {
            return true;
        }
    }
    let stem = Path::new(name)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(name);
    stem.split(|ch: char| !ch.is_ascii_alphanumeric())
        .any(|token| token.eq_ignore_ascii_case("sample"))
}

pub fn parse_season_episode(name: &str) -> Option<(u32, u32)> {
    let file_name = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let bytes = file_name.as_bytes();
    let len = bytes.len();

    // Match S01E02 / s1e2 (with non-alphanumeric boundary before 'S')
    for i in 0..len {
        if !matches!(bytes[i], b's' | b'S') {
            continue;
        }
        if i > 0 && bytes[i - 1].is_ascii_alphanumeric() {
            continue;
        }
        let mut j = i + 1;
        while j < len && bytes[j].is_ascii_digit() {
            j += 1;
        }
        if j == i + 1 || j - (i + 1) > 2 || j >= len || !matches!(bytes[j], b'e' | b'E') {
            continue;
        }
        let mut k = j + 1;
        while k < len && bytes[k].is_ascii_digit() {
            k += 1;
        }
        if k == j + 1 || k - (j + 1) > 3 {
            continue;
        }
        let season = std::str::from_utf8(&bytes[i + 1..j]).ok()?.parse().ok()?;
        let episode = std::str::from_utf8(&bytes[j + 1..k]).ok()?.parse().ok()?;
        return Some((season, episode));
    }

    // Match 1x02 / 01x10 (with non-digit boundaries so 1080x720 is ignored)
    for i in 0..len {
        if !bytes[i].is_ascii_digit() {
            continue;
        }
        if i > 0 && bytes[i - 1].is_ascii_alphanumeric() {
            continue;
        }
        let mut j = i;
        while j < len && bytes[j].is_ascii_digit() {
            j += 1;
        }
        if j - i > 2 || j >= len || !matches!(bytes[j], b'x' | b'X') {
            continue;
        }
        let mut k = j + 1;
        while k < len && bytes[k].is_ascii_digit() {
            k += 1;
        }
        if k == j + 1 || k - (j + 1) > 3 {
            continue;
        }
        if k < len && bytes[k].is_ascii_alphanumeric() {
            continue;
        }
        let season = std::str::from_utf8(&bytes[i..j]).ok()?.parse().ok()?;
        let episode = std::str::from_utf8(&bytes[j + 1..k]).ok()?.parse().ok()?;
        return Some((season, episode));
    }

    None
}

pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let mut ai = a.chars().peekable();
    let mut bi = b.chars().peekable();

    loop {
        match (ai.peek(), bi.peek()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(ac), Some(bc)) if ac.is_ascii_digit() && bc.is_ascii_digit() => {
                let mut a_digits = String::new();
                while let Some(&c) = ai.peek() {
                    if c.is_ascii_digit() {
                        a_digits.push(c);
                        ai.next();
                    } else {
                        break;
                    }
                }
                let mut b_digits = String::new();
                while let Some(&c) = bi.peek() {
                    if c.is_ascii_digit() {
                        b_digits.push(c);
                        bi.next();
                    } else {
                        break;
                    }
                }
                let a_trim = a_digits.trim_start_matches('0');
                let b_trim = b_digits.trim_start_matches('0');
                let ord = a_trim
                    .len()
                    .cmp(&b_trim.len())
                    .then_with(|| a_trim.cmp(b_trim))
                    .then_with(|| a_digits.len().cmp(&b_digits.len()));
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            (Some(_), Some(_)) => {
                let (Some(ac), Some(bc)) = (ai.next(), bi.next()) else {
                    break Ordering::Equal;
                };
                let ord = ac
                    .to_lowercase()
                    .cmp(bc.to_lowercase())
                    .then_with(|| ac.cmp(&bc));
                if ord != Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}

pub fn format_size(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    const TIB: f64 = GIB * 1024.0;
    let b = bytes as f64;
    if b >= TIB {
        format!("{:.2} TB", b / TIB)
    } else if b >= GIB {
        format!("{:.2} GB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

fn format_speed(bytes_per_sec: f64) -> String {
    if !bytes_per_sec.is_finite() || bytes_per_sec < 1024.0 {
        return String::new();
    }
    format!("{}/s", format_size(bytes_per_sec as u64))
}

pub fn filter_and_sort_files(files: &[RawTorrentFile]) -> Vec<DisplayTorrentFile> {
    let mut entries = files
        .iter()
        .enumerate()
        .filter(|(_, file)| {
            let full_path = file.path.as_deref().unwrap_or(&file.name);
            is_video_file(&file.name) && !is_sample_file(full_path) && !is_sample_file(&file.name)
        })
        .map(|(fallback_idx, file)| {
            let full_path = file.path.as_deref().unwrap_or(&file.name);
            let display_name = file
                .name
                .rsplit(['/', '\\'])
                .next()
                .filter(|name| !name.is_empty())
                .unwrap_or(&file.name)
                .to_owned();
            let ep = parse_season_episode(&file.name).or_else(|| parse_season_episode(full_path));
            (
                ep,
                DisplayTorrentFile {
                    index: file.index.unwrap_or(fallback_idx),
                    name: display_name,
                    size_bytes: file.length,
                    size_label: format_size(file.length),
                },
            )
        })
        .collect::<Vec<_>>();

    entries.sort_by(|(ep_a, file_a), (ep_b, file_b)| match (ep_a, ep_b) {
        (Some(a), Some(b)) => a
            .cmp(b)
            .then_with(|| natural_cmp(&file_a.name, &file_b.name)),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => natural_cmp(&file_a.name, &file_b.name),
    });

    entries.into_iter().map(|(_, file)| file).collect()
}

pub fn should_auto_play_single(files: &[DisplayTorrentFile]) -> Option<&DisplayTorrentFile> {
    (files.len() == 1).then(|| &files[0])
}

pub fn should_remove_on_cancel(existed_before: Option<bool>) -> bool {
    matches!(existed_before, Some(false))
}

/// Cleans a raw torrent/release name into a Cinemeta-friendly search title and optional year.
pub fn clean_torrent_title(raw: &str) -> (String, Option<u16>) {
    // Strip leading/trailing bracketed release tags like [SubsPlease] or (Dual Audio)
    let mut s = raw.to_owned();
    for (open, close) in [('[', ']'), ('(', ')')] {
        let mut out = String::with_capacity(s.len());
        let mut depth = 0usize;
        for ch in s.chars() {
            if ch == open {
                depth += 1;
            } else if ch == close && depth > 0 {
                depth -= 1;
            } else if depth == 0 {
                out.push(ch);
            }
        }
        s = out;
    }

    // Remove common video file extension at the end without slicing mid-UTF-8 character
    if let Some((stem, ext)) = s.rsplit_once('.')
        && !stem.is_empty()
        && VIDEO_EXTENSIONS
            .iter()
            .any(|supported| ext.eq_ignore_ascii_case(supported))
    {
        s.truncate(stem.len());
    }

    let normalized = s.replace(['.', '_', '+'], " ");
    let mut tokens = Vec::new();
    let mut year = None;

    for raw_tok in normalized.split_whitespace() {
        let tok = raw_tok.trim_matches(|c: char| matches!(c, '-' | ',' | ':' | ';'));
        if tok.is_empty() {
            continue;
        }
        let lower = tok.to_ascii_lowercase();

        // Stop at obvious technical / season tokens
        let is_season_tag = lower.len() >= 2
            && lower.starts_with('s')
            && lower[1..].chars().all(|c| c.is_ascii_digit())
            && lower.len() <= 3;
        let is_se_tag = parse_season_episode(tok).is_some();
        if is_season_tag
            || is_se_tag
            || matches!(
                lower.as_str(),
                "season"
                    | "complete"
                    | "batch"
                    | "collection"
                    | "series"
                    | "2160p"
                    | "1080p"
                    | "720p"
                    | "480p"
                    | "4k"
                    | "uhd"
                    | "bluray"
                    | "bdrip"
                    | "brrip"
                    | "webrip"
                    | "web"
                    | "webdl"
                    | "hdtv"
                    | "remux"
                    | "x264"
                    | "x265"
                    | "h264"
                    | "h265"
                    | "hevc"
                    | "av1"
                    | "10bit"
                    | "8bit"
                    | "hdr"
                    | "hdr10"
                    | "dv"
                    | "aac"
                    | "ac3"
                    | "eac3"
                    | "dts"
                    | "flac"
                    | "truehd"
                    | "atmos"
                    | "dual"
                    | "multi"
                    | "sub"
                    | "subs"
                    | "dub"
                    | "eng"
                    | "jpn"
            )
            || lower.starts_with("web-")
        {
            break;
        }

        if tok.len() == 4
            && tok.chars().all(|c| c.is_ascii_digit())
            && let Ok(parsed) = tok.parse::<u16>()
            && (1920..=2035).contains(&parsed)
            && !tokens.is_empty()
        {
            year = Some(parsed);
            break;
        }

        tokens.push(tok);
    }

    (tokens.join(" ").trim().to_owned(), year)
}

fn normalize_for_match(input: &str) -> String {
    input
        .chars()
        .filter(|ch| ch.is_alphanumeric() || ch.is_whitespace())
        .flat_map(|ch| ch.to_lowercase())
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn cinemeta_title_matches(query: &str, candidate: &str) -> bool {
    let q = normalize_for_match(query);
    let c = normalize_for_match(candidate);
    if q.is_empty() || c.is_empty() {
        return false;
    }
    q == c || c.starts_with(&format!("{q} ")) || q.starts_with(&format!("{c} "))
}

fn format_release_date(raw: Option<&str>) -> String {
    let Some(raw) = raw else {
        return String::new();
    };
    raw.split('T').next().unwrap_or(raw).to_owned()
}

fn streaming_server_base_url(runtime: &Runtime<DesktopEnv, AppModel>) -> String {
    runtime
        .model()
        .ok()
        .map(|model| {
            model
                .ctx
                .profile
                .settings
                .streaming_server_url
                .as_str()
                .trim_end_matches('/')
                .to_owned()
        })
        .filter(|url| !url.is_empty())
        .unwrap_or_else(|| "http://127.0.0.1:11470".to_owned())
}

fn http_client() -> reqwest::Client {
    crate::http_clients::local_fast().clone()
}

fn decode_info_hash(hex_str: &str) -> Option<[u8; 20]> {
    let bytes = hex::decode(hex_str.trim()).ok()?;
    let mut hash = [0u8; 20];
    if bytes.len() == 20 {
        hash.copy_from_slice(&bytes);
        Some(hash)
    } else {
        None
    }
}

fn with_server_auth(req: reqwest::RequestBuilder, url: &str) -> reqwest::RequestBuilder {
    if let Some(token) = core_env::embedded_server_token_for(url) {
        req.header("x-stremio-token", token)
    } else {
        req
    }
}

fn format_create_http_error(status: reqwest::StatusCode, body: &str) -> String {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        format!("Streaming server rejected request (HTTP {status})")
    } else {
        let snippet: String = trimmed.chars().take(240).collect();
        format!("Streaming server rejected request (HTTP {status}): {snippet}")
    }
}

async fn remove_torrent(server_url: String, info_hash_hex: String) {
    let remove_url = format!("{server_url}/{info_hash_hex}/remove");
    match with_server_auth(http_client().get(&remove_url), &remove_url)
        .send()
        .await
    {
        Ok(resp) if resp.status().is_success() => {
            tracing::info!(info_hash = %info_hash_hex, "removed torrent from streaming server");
        }
        Ok(resp) => {
            tracing::warn!(
                info_hash = %info_hash_hex,
                status = %resp.status(),
                "streaming server rejected torrent removal"
            );
        }
        Err(error) => {
            tracing::warn!(
                info_hash = %info_hash_hex,
                %error,
                "failed to reach streaming server for torrent removal"
            );
        }
    }
}

async fn remove_torrent_if_new(
    server_url: String,
    info_hash_hex: String,
    existed_before: Option<bool>,
) {
    if !should_remove_on_cancel(existed_before) {
        tracing::debug!(
            info_hash = %info_hash_hex,
            ?existed_before,
            "keeping torrent after cancel/timeout (pre-existing or unknown state)"
        );
        return;
    }
    remove_torrent(server_url, info_hash_hex).await;
}

async fn fetch_cinemeta_match(
    client: &reqwest::Client,
    cleaned_title: &str,
    year: Option<u16>,
    prefer_series: bool,
) -> Option<CinemetaMeta> {
    if cleaned_title.len() < 2 {
        return None;
    }
    let encoded = utf8_percent_encode(cleaned_title, NON_ALPHANUMERIC).to_string();
    let types = if prefer_series {
        ["series", "movie"]
    } else {
        ["movie", "series"]
    };

    for media_type in types {
        let search_url = format!("{CINEMETA_BASE}/catalog/{media_type}/top/search={encoded}.json");
        let Ok(resp) = client
            .get(&search_url)
            .timeout(Duration::from_secs(6))
            .send()
            .await
        else {
            continue;
        };
        let Ok(catalog) = resp.json::<CinemetaCatalogResponse>().await else {
            continue;
        };
        let matched = catalog.metas.into_iter().find(|item| {
            if !cinemeta_title_matches(cleaned_title, &item.name) {
                return false;
            }
            if let (Some(want_year), Some(info)) = (year, item.release_info.as_deref()) {
                return info.contains(&want_year.to_string());
            }
            true
        });
        let Some(candidate) = matched else {
            continue;
        };
        let meta_url = format!(
            "{CINEMETA_BASE}/meta/{}/{}.json",
            candidate.media_type, candidate.id
        );
        let Ok(meta_resp) = client
            .get(&meta_url)
            .timeout(Duration::from_secs(6))
            .send()
            .await
        else {
            continue;
        };
        let Ok(meta_body) = meta_resp.json::<CinemetaMetaResponse>().await else {
            continue;
        };
        let Some(meta) = meta_body.meta else {
            continue;
        };
        let mut episodes = HashMap::new();
        for video in meta.videos {
            if let (Some(season), Some(episode)) = (video.season, video.episode) {
                let title = video
                    .name
                    .or(video.title)
                    .filter(|t| !t.trim().is_empty())
                    .unwrap_or_else(|| format!("Episode {episode}"));
                episodes.insert(
                    (season, episode),
                    CinemetaVideo {
                        title,
                        released: format_release_date(video.released.as_deref()),
                        thumbnail: video.thumbnail,
                    },
                );
            }
        }
        return Some(CinemetaMeta {
            id: meta.id,
            media_type: meta.media_type,
            name: meta.name,
            description: meta.description,
            release_info: meta.release_info,
            runtime: meta.runtime,
            imdb_rating: meta.imdb_rating,
            genres: meta.genres.into_iter().take(4).collect(),
            cast: meta.cast.into_iter().take(4).collect(),
            logo_url: meta.logo,
            background_url: meta.background,
            episodes,
        });
    }
    None
}

fn reset_page_ui(ui: &MainWindow, title: &str, hash_short: &str) {
    ui.set_torrent_details_title(title.into());
    ui.set_torrent_details_raw_name(title.into());
    crate::models::set_torrent_details_logo_url("");
    crate::models::set_torrent_details_background_url("");
    crate::models::clear_torrent_episode_thumbnail_urls();
    crate::models::set_player_next_episode_poster_url("");
    ui.set_torrent_details_logo(Image::default());
    ui.set_torrent_details_background(Image::default());
    ui.set_torrent_details_description("".into());
    ui.set_torrent_details_release_year("".into());
    ui.set_torrent_details_runtime("".into());
    ui.set_torrent_details_rating("".into());
    ui.set_torrent_details_is_ended(false);
    ui.set_torrent_details_genres(Default::default());
    ui.set_torrent_details_cast(Default::default());
    ui.set_torrent_details_info_hash_short(hash_short.into());
    ui.set_torrent_details_total_size("".into());
    ui.set_torrent_details_file_count(0);
    ui.set_torrent_details_peers(0);
    ui.set_torrent_details_speed("".into());
    ui.set_torrent_details_status("Fetching torrent metadata…".into());
    ui.set_torrent_details_error("".into());
    ui.set_torrent_details_loading(true);
    ui.set_torrent_details_can_remove(false);
    ui.set_torrent_details_seasons(Default::default());
    ui.set_torrent_details_active_season(1);
    ui.set_torrent_details_search_query("".into());
    ui.set_torrent_details_episodes(ModelRc::new(VecModel::from(
        Vec::<TorrentEpisodeItem>::new(),
    )));
}

fn filtered_ui_episodes(
    state: &TorrentPageSession,
    ui_weak: &slint::Weak<MainWindow>,
) -> Vec<TorrentEpisodeItem> {
    let query = state.search_query.trim().to_ascii_lowercase();
    let has_seasons = !state.seasons.is_empty();
    state
        .entries
        .iter()
        .filter(|entry| {
            if has_seasons && query.is_empty() && entry.season != Some(state.active_season as u32) {
                return false;
            }
            if !query.is_empty() {
                return entry.display_title.to_ascii_lowercase().contains(&query)
                    || entry.raw_name.to_ascii_lowercase().contains(&query);
            }
            true
        })
        .map(|entry| {
            let thumbnail = if let Some(buffer) = entry.thumbnail.clone() {
                Image::from_rgba8(buffer)
            } else if let Some(url) = entry.thumbnail_url.as_deref() {
                let parsed = Url::parse(url).ok();
                let normalized = parsed.as_ref().map(Url::as_str).unwrap_or("");
                crate::models::set_torrent_episode_thumbnail_url(&entry.id, normalized);
                crate::image_cache::get_poster_image(&parsed, ui_weak)
            } else {
                Image::default()
            };
            TorrentEpisodeItem {
                index: entry.file_idx as i32,
                id: entry.id.clone().into(),
                title: entry.display_title.clone().into(),
                released: entry.released.clone().into(),
                size_label: entry.size_label.clone().into(),
                thumbnail,
                season: entry.season.unwrap_or(0) as i32,
                episode_num: entry.episode.unwrap_or(0) as i32,
                progress: entry.progress,
            }
        })
        .collect()
}

fn update_entries_progress(
    entries: &mut [EnrichedTorrentEntry],
    stats: &EngineStatsResponse,
) -> bool {
    let mut map = HashMap::new();
    for (idx, file) in stats.files.iter().enumerate() {
        let f_idx = file.index.unwrap_or(idx);
        let pct = if file.length > 0 {
            (file.downloaded as f32 / file.length as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        map.insert(f_idx, pct);
    }
    let mut changed = false;
    for entry in entries {
        if let Some(&pct) = map.get(&entry.file_idx)
            && (entry.progress - pct).abs() > 1e-4
        {
            entry.progress = pct;
            changed = true;
        }
    }
    changed
}

fn project_episode_progress(ui: &MainWindow, state: &TorrentPageSession) {
    let ui_weak = ui.as_weak();
    let items = filtered_ui_episodes(state, &ui_weak);
    let current = ui.get_torrent_details_episodes();
    if current.row_count() == items.len()
        && let Some(vec_model) = current
            .as_any()
            .downcast_ref::<VecModel<TorrentEpisodeItem>>()
    {
        for (idx, mut next) in items.into_iter().enumerate() {
            let needs_update = vec_model.row_data(idx).is_none_or(|prev| {
                prev.id != next.id || (prev.progress - next.progress).abs() > 1e-4
            });
            if needs_update {
                if next.thumbnail.size().width == 0
                    && let Some(prev) = vec_model.row_data(idx)
                    && prev.thumbnail.size().width > 0
                {
                    next.thumbnail = prev.thumbnail;
                }
                vec_model.set_row_data(idx, next);
            }
        }
        return;
    }
    ui.set_torrent_details_episodes(ModelRc::new(VecModel::from(items)));
}

fn project_episodes(ui: &MainWindow, state: &TorrentPageSession) {
    let ui_weak = ui.as_weak();
    let items = filtered_ui_episodes(state, &ui_weak);
    ui.set_torrent_details_episodes(ModelRc::new(VecModel::from(items)));
    ui.set_torrent_details_seasons(ModelRc::new(VecModel::from(state.seasons.clone())));
    ui.set_torrent_details_active_season(state.active_season);
}

fn project_player_playlist(ui: &MainWindow, state: &TorrentPageSession, active_file_idx: usize) {
    let Some(pos) = state
        .entries
        .iter()
        .position(|entry| entry.file_idx == active_file_idx)
    else {
        return;
    };
    let active = &state.entries[pos];
    let next = state.entries.get(pos + 1);
    let is_series = !state.seasons.is_empty() || state.entries.len() > 1;
    let ui_weak = ui.as_weak();
    let player_eps = state
        .entries
        .iter()
        .map(|entry| {
            let thumbnail_url = entry
                .thumbnail_url
                .as_deref()
                .and_then(|url| Url::parse(url).ok());
            EpisodeItem {
                id: entry.id.clone().into(),
                title: entry.display_title.clone().into(),
                released: entry.released.clone().into(),
                thumbnail_url: thumbnail_url
                    .as_ref()
                    .map(Url::as_str)
                    .unwrap_or_default()
                    .into(),
                thumbnail: crate::image_cache::get_poster_image(&thumbnail_url, &ui_weak),
                season: entry.season.unwrap_or(1) as i32,
                episode_num: entry.episode.unwrap_or(0) as i32,
                is_upcoming: false,
                is_watched: false,
                is_scheduled: false,
                progress: entry.progress,
                can_play: true,
            }
        })
        .collect::<Vec<_>>();

    ui.set_player_is_series(is_series);
    ui.set_player_series_name(state.resolved_title.clone().into());
    ui.set_player_seasons(ModelRc::new(VecModel::from(state.seasons.clone())));
    ui.set_player_episodes(ModelRc::new(VecModel::from(player_eps)));
    ui.set_player_active_video_id(active.id.clone().into());
    ui.set_player_active_episode_idx(pos as i32);
    ui.set_player_has_next_episode(next.is_some());
    ui.set_player_next_episode_title(
        next.map(|e| e.display_title.clone())
            .unwrap_or_default()
            .into(),
    );
    let next_episode_poster_url = next
        .and_then(|entry| entry.thumbnail_url.as_deref())
        .and_then(|url| Url::parse(url).ok());
    crate::models::set_player_next_episode_poster_url(
        next_episode_poster_url
            .as_ref()
            .map(Url::as_str)
            .unwrap_or(""),
    );
    ui.set_player_next_episode_poster(crate::image_cache::get_poster_image(
        &next_episode_poster_url,
        &ui_weak,
    ));
}

fn build_player_selected(
    magnet: &MagnetRequest,
    file_idx: usize,
    title: &str,
    cinemeta: Option<&CinemetaMeta>,
    entry: Option<&EnrichedTorrentEntry>,
) -> PlayerSelected {
    let (meta_request, subtitles_path) = if let Some(meta) = cinemeta
        && let Ok(manifest_url) = Url::parse(CINEMETA_MANIFEST)
    {
        let video_id = if meta.media_type == "series" {
            if let Some(entry) = entry
                && let (Some(season), Some(episode)) = (entry.season, entry.episode)
            {
                format!("{}:{season}:{episode}", meta.id)
            } else {
                meta.id.clone()
            }
        } else {
            meta.id.clone()
        };
        (
            Some(ResourceRequest::new(
                manifest_url.clone(),
                ResourcePath::without_extra("meta", &meta.media_type, &meta.id),
            )),
            Some(ResourcePath::without_extra(
                "subtitles",
                &meta.media_type,
                &video_id,
            )),
        )
    } else {
        (None, None)
    };

    PlayerSelected {
        stream: Stream {
            source: StreamSource::Torrent {
                info_hash: magnet.info_hash,
                file_idx: u16::try_from(file_idx).ok(),
                announce: magnet.announce.clone(),
                file_must_include: Vec::new(),
            },
            name: Some(title.to_owned()),
            description: entry.map(|e| e.display_title.clone()),
            thumbnail: entry.and_then(|e| e.thumbnail_url.clone()),
            subtitles: Vec::new(),
            behavior_hints: StreamBehaviorHints::default(),
        },
        stream_request: None,
        meta_request,
        subtitles_path,
    }
}

fn play_torrent_file(
    ui: &MainWindow,
    runtime: &Arc<Runtime<DesktopEnv, AppModel>>,
    navigation: &NavigationController,
    file_idx: usize,
) {
    let (magnet, title, cinemeta, entry) = {
        let mut state = lock_state();
        let Some(magnet) = state.active_magnet.clone() else {
            return;
        };
        state.current_playing_file_idx = Some(file_idx);
        state.player_playlist_active = true;
        let entry = state
            .entries
            .iter()
            .find(|e| e.file_idx == file_idx)
            .cloned();
        let title = if state.resolved_title.is_empty() {
            magnet
                .name
                .clone()
                .unwrap_or_else(|| format!("Torrent {}", &magnet.info_hash_hex[..8]))
        } else {
            state.resolved_title.clone()
        };
        (magnet, title, state.cinemeta.clone(), entry)
    };

    let selected =
        build_player_selected(&magnet, file_idx, &title, cinemeta.as_ref(), entry.as_ref());
    crate::deep_link::open_player_selected(ui, runtime, navigation, selected, Some(title));
    let state = lock_state();
    project_player_playlist(ui, &state, file_idx);
}

pub fn try_play_next_episode(
    ui: &MainWindow,
    runtime: &Arc<Runtime<DesktopEnv, AppModel>>,
    navigation: &NavigationController,
) -> bool {
    let next_file_idx = {
        let state = lock_state();
        if !state.player_playlist_active {
            return false;
        }
        let Some(current_idx) = state.current_playing_file_idx else {
            return false;
        };
        let Some(pos) = state.entries.iter().position(|e| e.file_idx == current_idx) else {
            return false;
        };
        state.entries.get(pos + 1).map(|e| e.file_idx)
    };
    let Some(next_file_idx) = next_file_idx else {
        return false;
    };
    play_torrent_file(ui, runtime, navigation, next_file_idx);
    true
}

pub fn setup(
    ui: &MainWindow,
    runtime: Arc<Runtime<DesktopEnv, AppModel>>,
    navigation: NavigationController,
) {
    ui.on_torrent_details_close({
        let ui_weak = ui.as_weak();
        let navigation = navigation.clone();
        move || {
            {
                let mut state = lock_state();
                if let Some(cancel) = state.cancel.take() {
                    cancel.cancel();
                }
                // Closing the picker keeps the torrent alive in the server, so
                // forget `existed_before` to prevent a later torrent open from
                // silently deleting the torrent the user chose to keep.
                if !state.player_playlist_active {
                    state.server_url = None;
                    state.info_hash_hex = None;
                    state.existed_before = None;
                }
            }
            if let Some(ui) = ui_weak.upgrade() {
                navigation.dispatch_and_project(&ui, NavigationIntent::Back);
            }
        }
    });

    ui.on_torrent_details_cancel({
        let ui_weak = ui.as_weak();
        let navigation = navigation.clone();
        move || {
            let cleanup = {
                let mut state = lock_state();
                if let Some(cancel) = state.cancel.take() {
                    cancel.cancel();
                }
                let server = state.server_url.take();
                let hash = state.info_hash_hex.take();
                let existed = state.existed_before;
                state.existed_before = None;
                state.active_magnet = None;
                state.player_playlist_active = false;
                state.generation = state.generation.wrapping_add(1);
                server.zip(hash).map(|(s, h)| (s, h, existed))
            };
            if let Some(ui) = ui_weak.upgrade() {
                navigation.dispatch_and_project(&ui, NavigationIntent::Back);
            }
            if let Some((server, hash, existed)) = cleanup {
                tokio::spawn(remove_torrent_if_new(server, hash, existed));
            }
        }
    });

    ui.on_torrent_details_retry({
        let ui_weak = ui.as_weak();
        let runtime = runtime.clone();
        let navigation = navigation.clone();
        move || {
            let magnet = lock_state().active_magnet.clone();
            let Some(magnet) = magnet else {
                return;
            };
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            open_magnet(&ui, &runtime, &navigation, magnet);
        }
    });

    ui.on_torrent_details_remove({
        let ui_weak = ui.as_weak();
        let navigation = navigation.clone();
        move || {
            let cleanup = {
                let mut state = lock_state();
                if let Some(cancel) = state.cancel.take() {
                    cancel.cancel();
                }
                let server = state.server_url.take();
                let hash = state.info_hash_hex.take();
                state.existed_before = None;
                state.active_magnet = None;
                state.player_playlist_active = false;
                state.generation = state.generation.wrapping_add(1);
                server.zip(hash)
            };
            if let Some(ui) = ui_weak.upgrade() {
                navigation.dispatch_and_project(&ui, NavigationIntent::Back);
            }
            if let Some((server, hash)) = cleanup {
                tokio::spawn(remove_torrent(server, hash));
            }
        }
    });

    ui.on_torrent_details_copy_magnet({
        move || {
            let link = lock_state()
                .active_magnet
                .as_ref()
                .map(|m| m.raw_url.clone())
                .unwrap_or_default();
            if !link.is_empty()
                && let Ok(mut cb) = arboard::Clipboard::new()
            {
                let _ = cb.set_text(link);
            }
        }
    });

    ui.on_torrent_details_play_first({
        let ui_weak = ui.as_weak();
        let runtime = runtime.clone();
        let navigation = navigation.clone();
        move || {
            let first_idx = {
                let state = lock_state();
                filtered_ui_episodes(&state, &ui_weak)
                    .first()
                    .map(|e| e.index as usize)
                    .or_else(|| state.entries.first().map(|e| e.file_idx))
            };
            if let (Some(ui), Some(idx)) = (ui_weak.upgrade(), first_idx) {
                play_torrent_file(&ui, &runtime, &navigation, idx);
            }
        }
    });

    ui.on_torrent_details_play_file({
        let ui_weak = ui.as_weak();
        let runtime = runtime.clone();
        let navigation = navigation.clone();
        move |file_idx| {
            let (Some(ui), Ok(file_idx)) = (ui_weak.upgrade(), usize::try_from(file_idx)) else {
                return;
            };
            play_torrent_file(&ui, &runtime, &navigation, file_idx);
        }
    });

    ui.on_torrent_details_season_changed({
        let ui_weak = ui.as_weak();
        move |season| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let mut state = lock_state();
            state.active_season = season;
            project_episodes(&ui, &state);
        }
    });

    ui.on_torrent_details_season_step({
        let ui_weak = ui.as_weak();
        move |delta| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let mut state = lock_state();
            if let Some(pos) = state.seasons.iter().position(|&s| s == state.active_season) {
                let next_pos =
                    (pos as i32 + delta).clamp(0, state.seasons.len() as i32 - 1) as usize;
                state.active_season = state.seasons[next_pos];
                project_episodes(&ui, &state);
            }
        }
    });

    ui.on_torrent_details_search_changed({
        let ui_weak = ui.as_weak();
        move |query| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            let mut state = lock_state();
            state.search_query = query.to_string();
            project_episodes(&ui, &state);
        }
    });
}

fn begin_session(
    ui: &MainWindow,
    runtime: &Arc<Runtime<DesktopEnv, AppModel>>,
    navigation: &NavigationController,
    title: &str,
    info_hash_hex: &str,
    magnet: Option<MagnetRequest>,
) -> (u64, CancellationToken, String) {
    let cancel = CancellationToken::new();
    let server_url = streaming_server_base_url(runtime);
    let (generation, prev_cleanup) = {
        let mut state = lock_state();
        if let Some(prev) = state.cancel.take() {
            prev.cancel();
        }
        let prev_cleanup =
            if !state.player_playlist_active && should_remove_on_cancel(state.existed_before) {
                match (state.server_url.take(), state.info_hash_hex.take()) {
                    (Some(prev_server), Some(prev_hash))
                        if info_hash_hex.is_empty()
                            || !prev_hash.eq_ignore_ascii_case(info_hash_hex) =>
                    {
                        Some((prev_server, prev_hash))
                    }
                    _ => None,
                }
            } else {
                None
            };
        let next_gen = state.generation.wrapping_add(1);
        *state = TorrentPageSession {
            generation: next_gen,
            cancel: Some(cancel.clone()),
            server_url: Some(server_url.clone()),
            info_hash_hex: (!info_hash_hex.is_empty()).then(|| info_hash_hex.to_owned()),
            active_magnet: magnet,
            raw_name: title.to_owned(),
            resolved_title: title.to_owned(),
            ..TorrentPageSession::default()
        };
        (next_gen, prev_cleanup)
    };
    if let Some((prev_server, prev_hash)) = prev_cleanup {
        tokio::spawn(remove_torrent(prev_server, prev_hash));
    }

    let hash_short = info_hash_hex
        .get(..8)
        .unwrap_or(info_hash_hex)
        .to_ascii_uppercase();
    reset_page_ui(ui, title, &hash_short);
    navigation.dispatch_and_project(
        ui,
        NavigationIntent::OpenTorrentDetails {
            info_hash: info_hash_hex.to_owned(),
        },
    );
    (generation, cancel, server_url)
}

pub fn open_magnet(
    ui: &MainWindow,
    runtime: &Arc<Runtime<DesktopEnv, AppModel>>,
    navigation: &NavigationController,
    magnet: MagnetRequest,
) {
    let title = magnet
        .name
        .clone()
        .unwrap_or_else(|| format!("Torrent {}", &magnet.info_hash_hex[..8]));
    let (generation, cancel, server_url) = begin_session(
        ui,
        runtime,
        navigation,
        &title,
        &magnet.info_hash_hex,
        Some(magnet.clone()),
    );

    let ui_weak = ui.as_weak();
    let runtime = runtime.clone();
    let navigation = navigation.clone();
    tokio::spawn(async move {
        let client = http_client();
        let existed_before = check_exists(&client, &server_url, &magnet.info_hash_hex).await;
        {
            let mut state = lock_state();
            if state.generation != generation {
                return;
            }
            state.existed_before = existed_before;
        }

        let create_body = serde_json::json!({
            "from": magnet.raw_url,
            "announce": magnet.announce,
        });
        let create_url = format!("{server_url}/create");
        let create_resp = tokio::select! {
            _ = cancel.cancelled() => return,
            resp = with_server_auth(client.post(&create_url), &create_url).json(&create_body).send() => resp,
        };
        let stats = match parse_create_response(create_resp, &ui_weak, generation).await {
            Some(stats) => stats,
            None => return,
        };

        await_and_populate(
            client,
            cancel,
            ui_weak,
            runtime,
            navigation,
            generation,
            server_url,
            magnet,
            existed_before,
            stats,
            title,
        )
        .await;
    });
}

pub fn open_torrent_file(
    ui: &MainWindow,
    runtime: &Arc<Runtime<DesktopEnv, AppModel>>,
    navigation: &NavigationController,
    bytes: Vec<u8>,
    fallback_name: Option<String>,
) {
    let initial_title = fallback_name
        .clone()
        .unwrap_or_else(|| "Local Torrent".to_owned());
    let (generation, cancel, server_url) =
        begin_session(ui, runtime, navigation, &initial_title, "", None);

    let ui_weak = ui.as_weak();
    let runtime = runtime.clone();
    let navigation = navigation.clone();
    tokio::spawn(async move {
        let client = http_client();
        let list_url = format!("{server_url}/list");
        let existing_list = with_server_auth(client.get(&list_url), &list_url)
            .send()
            .await
            .ok()
            .and_then(|r| r.error_for_status().ok());
        let existing_hashes: Option<Vec<String>> = match existing_list {
            Some(resp) => resp.json::<Vec<String>>().await.ok(),
            None => None,
        };

        let create_body = serde_json::json!({
            "blob": hex::encode(&bytes),
        });
        let create_url = format!("{server_url}/create");
        let create_resp = tokio::select! {
            _ = cancel.cancelled() => return,
            resp = with_server_auth(client.post(&create_url), &create_url).json(&create_body).send() => resp,
        };
        let stats = match parse_create_response(create_resp, &ui_weak, generation).await {
            Some(stats) => stats,
            None => return,
        };

        let Some(info_hash_hex) = stats
            .info_hash
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| s.len() == 40)
        else {
            show_error(
                &ui_weak,
                generation,
                "Could not determine torrent info hash from file.".to_owned(),
            );
            return;
        };
        let Some(info_hash) = decode_info_hash(&info_hash_hex) else {
            show_error(
                &ui_weak,
                generation,
                "Torrent file returned an invalid info hash.".to_owned(),
            );
            return;
        };

        let existed_before = existing_hashes
            .as_ref()
            .map(|list| list.iter().any(|h| h.eq_ignore_ascii_case(&info_hash_hex)));
        let magnet = MagnetRequest {
            raw_url: format!("magnet:?xt=urn:btih:{info_hash_hex}"),
            info_hash,
            info_hash_hex: info_hash_hex.clone(),
            name: stats
                .name
                .clone()
                .filter(|n| !n.trim().is_empty())
                .or(fallback_name),
            announce: Vec::new(),
        };
        {
            let mut state = lock_state();
            if state.generation != generation {
                return;
            }
            state.info_hash_hex = Some(info_hash_hex.clone());
            state.existed_before = existed_before;
            state.active_magnet = Some(magnet.clone());
        }
        let hash_short = info_hash_hex[..8].to_ascii_uppercase();
        let ui_weak_hash = ui_weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if lock_state().generation == generation
                && let Some(ui) = ui_weak_hash.upgrade()
            {
                ui.set_torrent_details_info_hash_short(hash_short.into());
            }
        });

        await_and_populate(
            client,
            cancel,
            ui_weak,
            runtime,
            navigation,
            generation,
            server_url,
            magnet,
            existed_before,
            stats,
            initial_title,
        )
        .await;
    });
}

async fn check_exists(
    client: &reqwest::Client,
    server_url: &str,
    info_hash_hex: &str,
) -> Option<bool> {
    let list_url = format!("{server_url}/list");
    let resp = with_server_auth(client.get(&list_url), &list_url)
        .send()
        .await
        .ok()
        .and_then(|resp| resp.error_for_status().ok())?;
    resp.json::<Vec<String>>()
        .await
        .ok()
        .map(|list| list.iter().any(|h| h.eq_ignore_ascii_case(info_hash_hex)))
}

async fn parse_create_response(
    resp: Result<reqwest::Response, reqwest::Error>,
    ui_weak: &slint::Weak<MainWindow>,
    generation: u64,
) -> Option<EngineStatsResponse> {
    let stats = match resp {
        Ok(resp) => {
            let status = resp.status();
            if !status.is_success() {
                let body = resp.text().await.unwrap_or_default();
                show_error(ui_weak, generation, format_create_http_error(status, &body));
                return None;
            }
            match resp.json::<EngineStatsResponse>().await {
                Ok(stats) => stats,
                Err(error) => {
                    show_error(
                        ui_weak,
                        generation,
                        format!("Could not parse torrent response: {error}"),
                    );
                    return None;
                }
            }
        }
        Err(error) => {
            show_error(
                ui_weak,
                generation,
                format!("Could not reach streaming server: {error}"),
            );
            return None;
        }
    };
    if let Some(error) = stats.error {
        show_error(ui_weak, generation, error);
        return None;
    }
    Some(stats)
}

#[allow(clippy::too_many_arguments)]
async fn await_and_populate(
    client: reqwest::Client,
    cancel: CancellationToken,
    ui_weak: slint::Weak<MainWindow>,
    runtime: Arc<Runtime<DesktopEnv, AppModel>>,
    navigation: NavigationController,
    generation: u64,
    server_url: String,
    mut magnet: MagnetRequest,
    existed_before: Option<bool>,
    mut stats: EngineStatsResponse,
    fallback_title: String,
) {
    let deadline = tokio::time::Instant::now() + METADATA_TIMEOUT;
    let stats_url = format!("{server_url}/{}/stats.json", magnet.info_hash_hex);

    while !stats.has_metadata {
        if tokio::time::Instant::now() >= deadline {
            remove_torrent_if_new(server_url, magnet.info_hash_hex.clone(), existed_before).await;
            show_error(
                &ui_weak,
                generation,
                "Timed out fetching torrent metadata (60s).".to_owned(),
            );
            return;
        }
        let remaining = deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .as_secs();
        update_status(
            &ui_weak,
            generation,
            format!("Fetching torrent metadata… ({remaining}s left)"),
        );
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = tokio::time::sleep(METADATA_POLL_INTERVAL) => {}
        }
        let polled = tokio::select! {
            _ = cancel.cancelled() => return,
            resp = with_server_auth(client.get(&stats_url), &stats_url).send() => resp,
        };
        if let Ok(resp) = polled
            && let Ok(next_stats) = resp.json::<EngineStatsResponse>().await
        {
            if let Some(error) = next_stats.error {
                remove_torrent_if_new(server_url, magnet.info_hash_hex.clone(), existed_before)
                    .await;
                show_error(&ui_weak, generation, error);
                return;
            }
            stats = next_stats;
        }
    }

    let display_files = filter_and_sort_files(&stats.files);
    let raw_name = stats
        .name
        .clone()
        .filter(|name| !name.trim().is_empty())
        .or_else(|| magnet.name.clone())
        .unwrap_or_else(|| fallback_title.clone());
    let (cleaned_title, year) = clean_torrent_title(&raw_name);
    let resolved_title = if cleaned_title.is_empty() {
        raw_name.clone()
    } else {
        cleaned_title.clone()
    };
    magnet.name = Some(resolved_title.clone());

    if let Some(single) = should_auto_play_single(&display_files) {
        let single_idx = single.index;
        let single_size = single.size_bytes;
        let single_size_label = single.size_label.clone();
        let single_raw_name = single.name.clone();
        let entry = EnrichedTorrentEntry {
            file_idx: single_idx,
            id: format!("{}:{single_idx}", magnet.info_hash_hex),
            raw_name: single_raw_name,
            display_title: resolved_title.clone(),
            released: String::new(),
            size_bytes: single_size,
            size_label: single_size_label,
            season: None,
            episode: None,
            progress: 0.0,
            thumbnail_url: None,
            thumbnail: None,
        };
        {
            let mut state = lock_state();
            if state.generation != generation {
                return;
            }
            state.cancel = None;
            state.active_magnet = Some(magnet.clone());
            state.resolved_title = resolved_title.clone();
            state.entries = vec![entry];
            state.cinemeta = None;
        }
        // Start playback immediately for single-file torrents instead of
        // blocking up to 12s on optional Cinemeta metadata enrichment.
        let ui_play = ui_weak.clone();
        let rt_play = runtime.clone();
        let nav_play = navigation.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if lock_state().generation != generation {
                return;
            }
            if let Some(ui) = ui_play.upgrade() {
                play_torrent_file(&ui, &rt_play, &nav_play, single_idx);
            }
        });
        let cinemeta_client = client.clone();
        let cinemeta_title = cleaned_title.clone();
        tokio::spawn(async move {
            let cinemeta =
                fetch_cinemeta_match(&cinemeta_client, &cinemeta_title, year, false).await;
            let mut state = lock_state();
            if state.generation != generation {
                return;
            }
            if let Some(ref meta) = cinemeta {
                state.resolved_title = meta.name.clone();
            }
            state.cinemeta = cinemeta;
        });
        return;
    }

    if display_files.is_empty() {
        remove_torrent_if_new(server_url, magnet.info_hash_hex.clone(), existed_before).await;
        show_error(
            &ui_weak,
            generation,
            "No playable video files were found in this torrent.".to_owned(),
        );
        return;
    }

    let mut progress_map = HashMap::new();
    for (idx, file) in stats.files.iter().enumerate() {
        let f_idx = file.index.unwrap_or(idx);
        let pct = if file.length > 0 {
            (file.downloaded as f32 / file.length as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        progress_map.insert(f_idx, pct);
    }

    let mut season_set = BTreeSet::new();
    let entries = display_files
        .iter()
        .map(|file| {
            let parsed = parse_season_episode(&file.name);
            if let Some((s, _)) = parsed {
                season_set.insert(s as i32);
            }
            EnrichedTorrentEntry {
                file_idx: file.index,
                id: format!("{}:{}", magnet.info_hash_hex, file.index),
                raw_name: file.name.clone(),
                display_title: file.name.clone(),
                released: String::new(),
                size_bytes: file.size_bytes,
                size_label: file.size_label.clone(),
                season: parsed.map(|(s, _)| s),
                episode: parsed.map(|(_, e)| e),
                progress: *progress_map.get(&file.index).unwrap_or(&0.0),
                thumbnail_url: None,
                thumbnail: None,
            }
        })
        .collect::<Vec<_>>();
    let seasons = season_set.into_iter().collect::<Vec<_>>();
    let active_season = seasons.first().copied().unwrap_or(1);
    let total_bytes: u64 = entries.iter().map(|e| e.size_bytes).sum();
    let total_size_label = format_size(total_bytes);
    let file_count = entries.len() as i32;
    let peers = stats.peers as i32;
    let speed_label = format_speed(stats.download_speed);
    let prefer_series = !seasons.is_empty() || entries.len() > 2;

    {
        let mut state = lock_state();
        if state.generation != generation {
            return;
        }
        state.active_magnet = Some(magnet.clone());
        state.raw_name = raw_name.clone();
        state.resolved_title = resolved_title.clone();
        state.entries = entries;
        state.seasons = seasons;
        state.active_season = active_season;
    }

    let ui_weak_initial = ui_weak.clone();
    let raw_name_initial = raw_name.clone();
    let resolved_title_initial = resolved_title.clone();
    let _ = slint::invoke_from_event_loop(move || {
        let state = lock_state();
        if state.generation != generation {
            return;
        }
        if let Some(ui) = ui_weak_initial.upgrade() {
            ui.set_torrent_details_title(resolved_title_initial.into());
            ui.set_torrent_details_raw_name(raw_name_initial.into());
            ui.set_torrent_details_total_size(total_size_label.into());
            ui.set_torrent_details_file_count(file_count);
            ui.set_torrent_details_peers(peers);
            ui.set_torrent_details_speed(speed_label.into());
            ui.set_torrent_details_can_remove(true);
            ui.set_torrent_details_loading(false);
            ui.set_torrent_details_error("".into());
            ui.set_torrent_details_status("".into());
            project_episodes(&ui, &state);
        }
    });

    // Best-effort Cinemeta enrichment in background (never blocks torrent listing)
    if let Some(meta) = fetch_cinemeta_match(&client, &cleaned_title, year, prefer_series).await {
        let bg_image_url = meta.background_url.clone().filter(|url| !url.is_empty());
        let logo_image_url = meta.logo_url.clone().filter(|url| !url.is_empty());

        let title = meta.name.clone();
        let description = meta.description.clone().unwrap_or_default();
        let release_year = meta.release_info.clone().unwrap_or_default();
        let runtime_label = meta.runtime.clone().unwrap_or_default();
        let rating = meta.imdb_rating.clone().unwrap_or_default();
        let is_ended =
            crate::models::is_series_ended(&meta.media_type, meta.release_info.as_deref());
        let genres = meta.genres.clone();
        let cast = meta.cast.clone();

        {
            let mut state = lock_state();
            if state.generation != generation {
                return;
            }
            state.resolved_title = title.clone();
            for entry in &mut state.entries {
                if let (Some(s), Some(e)) = (entry.season, entry.episode)
                    && let Some(ep) = meta.episodes.get(&(s, e))
                {
                    entry.display_title = ep.title.clone();
                    entry.released = ep.released.clone();
                    entry.thumbnail_url = ep.thumbnail.clone();
                    entry.id = format!("{}:{s}:{e}", meta.id);
                }
            }
            state.cinemeta = Some(meta);
        }

        let ui_weak_meta = ui_weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            let state = lock_state();
            if state.generation != generation {
                return;
            }
            if let Some(ui) = ui_weak_meta.upgrade() {
                ui.set_torrent_details_title(title.into());
                ui.set_torrent_details_description(description.into());
                ui.set_torrent_details_release_year(release_year.into());
                ui.set_torrent_details_runtime(runtime_label.into());
                ui.set_torrent_details_rating(rating.into());
                ui.set_torrent_details_is_ended(is_ended);
                ui.set_torrent_details_genres(ModelRc::new(VecModel::from(
                    genres.into_iter().map(Into::into).collect::<Vec<_>>(),
                )));
                ui.set_torrent_details_cast(ModelRc::new(VecModel::from(
                    cast.into_iter().map(Into::into).collect::<Vec<_>>(),
                )));
                let bg_parsed = bg_image_url.as_deref().and_then(|url| Url::parse(url).ok());
                crate::models::set_torrent_details_background_url(
                    bg_parsed.as_ref().map(Url::as_str).unwrap_or(""),
                );
                let logo_parsed = logo_image_url
                    .as_deref()
                    .and_then(|url| Url::parse(url).ok());
                crate::models::set_torrent_details_logo_url(
                    logo_parsed.as_ref().map(Url::as_str).unwrap_or(""),
                );
                let ui_weak_images = ui.as_weak();
                ui.set_torrent_details_background(crate::image_cache::get_poster_image(
                    &bg_parsed,
                    &ui_weak_images,
                ));
                ui.set_torrent_details_logo(crate::image_cache::get_poster_image(
                    &logo_parsed,
                    &ui_weak_images,
                ));
                project_episodes(&ui, &state);
            }
        });
    }

    // Live peers / speed / progress refresh while the torrent details page stays open
    loop {
        tokio::select! {
            _ = cancel.cancelled() => return,
            _ = tokio::time::sleep(STATS_REFRESH_INTERVAL) => {}
        }
        if lock_state().generation != generation {
            return;
        }
        let Ok(resp) = with_server_auth(client.get(&stats_url), &stats_url)
            .send()
            .await
        else {
            continue;
        };
        let Ok(next_stats) = resp.json::<EngineStatsResponse>().await else {
            continue;
        };
        let peers = next_stats.peers as i32;
        let speed_label = format_speed(next_stats.download_speed);
        let ui_weak_stats = ui_weak.clone();
        let progress_changed = {
            let mut state = lock_state();
            if state.generation != generation {
                return;
            }
            update_entries_progress(&mut state.entries, &next_stats)
        };
        let _ = slint::invoke_from_event_loop(move || {
            let state = lock_state();
            if state.generation != generation {
                return;
            }
            if let Some(ui) = ui_weak_stats.upgrade() {
                if ui.get_torrent_details_peers() != peers {
                    ui.set_torrent_details_peers(peers);
                }
                if ui.get_torrent_details_speed().as_str() != speed_label.as_str() {
                    ui.set_torrent_details_speed(speed_label.into());
                }
                if progress_changed {
                    project_episode_progress(&ui, &state);
                }
            }
        });
    }
}

fn update_status(ui_weak: &slint::Weak<MainWindow>, generation: u64, status: String) {
    let ui_weak = ui_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if lock_state().generation != generation {
            return;
        }
        if let Some(ui) = ui_weak.upgrade() {
            ui.set_torrent_details_status(status.into());
        }
    });
}

fn show_error(ui_weak: &slint::Weak<MainWindow>, generation: u64, message: String) {
    {
        let mut state = lock_state();
        if state.generation != generation {
            return;
        }
        state.cancel = None;
    }
    let ui_weak = ui_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if lock_state().generation != generation {
            return;
        }
        if let Some(ui) = ui_weak.upgrade() {
            ui.set_torrent_details_loading(false);
            ui.set_torrent_details_error(message.into());
        }
    });
}

#[cfg(test)]
mod tests {
    use super::{
        RawTorrentFile, cinemeta_title_matches, clean_torrent_title, extract_magnet_from_text,
        filter_and_sort_files, format_size, is_sample_file, is_video_file, natural_cmp,
        parse_season_episode, should_auto_play_single, should_remove_on_cancel,
    };
    use std::cmp::Ordering;

    #[test]
    fn extracts_magnet_links_and_rejects_other_urls() {
        assert_eq!(
            extract_magnet_from_text(
                "  magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567  "
            ),
            Some("magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567".to_owned())
        );
        assert_eq!(
            extract_magnet_from_text("# comment\nMAGNET:?xt=urn:btih:abc\n"),
            Some("MAGNET:?xt=urn:btih:abc".to_owned())
        );
        assert_eq!(extract_magnet_from_text("https://example.com/file"), None);
        assert_eq!(extract_magnet_from_text(""), None);
    }

    #[test]
    fn filters_non_video_and_sample_files_without_false_positives() {
        assert!(is_video_file("movie.mkv"));
        assert!(is_video_file("movie.MP4"));
        assert!(!is_video_file("info.nfo"));
        assert!(!is_video_file("readme.txt"));
        assert!(!is_video_file("cover.jpg"));
        assert!(!is_video_file("subtitles.srt"));

        assert!(is_sample_file("sample.mkv"));
        assert!(is_sample_file("Movie.2024.Sample.1080p.mkv"));
        assert!(is_sample_file("Sample/clip.mp4"));
        assert!(!is_sample_file("The.Sampler.2024.mkv"));
        assert!(!is_sample_file("Resampled.Audio.mkv"));
    }

    #[test]
    fn natural_order_puts_2_before_10() {
        assert_eq!(natural_cmp("Part 2.mkv", "Part 10.mkv"), Ordering::Less);
        assert_eq!(natural_cmp("ep02.mkv", "ep10.mkv"), Ordering::Less);
        assert_eq!(natural_cmp("film 1.mp4", "film 1.mp4"), Ordering::Equal);
    }

    #[test]
    fn parses_season_and_episode_without_matching_resolution() {
        assert_eq!(parse_season_episode("Show.S02E07.1080p.mkv"), Some((2, 7)));
        assert_eq!(parse_season_episode("Show 1x03.mp4"), Some((1, 3)));
        assert_eq!(parse_season_episode("Movie.1080x720.x265.mkv"), None);
    }

    #[test]
    fn sorts_series_by_season_and_episode_and_non_series_naturally() {
        let series = vec![
            RawTorrentFile {
                index: Some(0),
                name: "Show.S01E10.mkv".to_owned(),
                path: Some("Show/Show.S01E10.mkv".to_owned()),
                length: 1_000,
                downloaded: 0,
            },
            RawTorrentFile {
                index: Some(1),
                name: "Show.S02E01.mkv".to_owned(),
                path: Some("Show/Show.S02E01.mkv".to_owned()),
                length: 2_000,
                downloaded: 0,
            },
            RawTorrentFile {
                index: Some(2),
                name: "Show.S01E02.mkv".to_owned(),
                path: Some("Show/Show.S01E02.mkv".to_owned()),
                length: 1_500,
                downloaded: 0,
            },
            RawTorrentFile {
                index: Some(3),
                name: "clip.mkv".to_owned(),
                path: Some("Show/Sample/clip.mkv".to_owned()),
                length: 50,
                downloaded: 0,
            },
            RawTorrentFile {
                index: Some(4),
                name: "readme.nfo".to_owned(),
                path: Some("Show/readme.nfo".to_owned()),
                length: 10,
                downloaded: 0,
            },
            RawTorrentFile {
                index: Some(5),
                name: "cover.png".to_owned(),
                path: Some("Show/cover.png".to_owned()),
                length: 20,
                downloaded: 0,
            },
        ];
        let sorted = filter_and_sort_files(&series);
        let names = sorted.iter().map(|f| f.name.as_str()).collect::<Vec<_>>();
        assert_eq!(
            names,
            vec!["Show.S01E02.mkv", "Show.S01E10.mkv", "Show.S02E01.mkv"]
        );
        assert_eq!(sorted[0].index, 2);

        let movies = vec![
            RawTorrentFile {
                index: Some(0),
                name: "Part 10.mp4".to_owned(),
                path: None,
                length: 500,
                downloaded: 0,
            },
            RawTorrentFile {
                index: Some(1),
                name: "Part 2.mp4".to_owned(),
                path: None,
                length: 500,
                downloaded: 0,
            },
            RawTorrentFile {
                index: Some(2),
                name: "notes.txt".to_owned(),
                path: None,
                length: 100,
                downloaded: 0,
            },
        ];
        let sorted_movies = filter_and_sort_files(&movies);
        let movie_names = sorted_movies
            .iter()
            .map(|f| f.name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(movie_names, vec!["Part 2.mp4", "Part 10.mp4"]);
    }

    #[test]
    fn formats_sizes_human_readably() {
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(1536), "1.5 KB");
        assert_eq!(format_size(10 * 1024 * 1024), "10.0 MB");
        assert_eq!(format_size(2 * 1024 * 1024 * 1024), "2.00 GB");
    }

    #[test]
    fn auto_plays_only_when_exactly_one_video_file_exists() {
        let single = filter_and_sort_files(&[
            RawTorrentFile {
                index: Some(3),
                name: "Movie.mkv".to_owned(),
                path: None,
                length: 1000,
                downloaded: 0,
            },
            RawTorrentFile {
                index: Some(4),
                name: "Movie.nfo".to_owned(),
                path: None,
                length: 20,
                downloaded: 0,
            },
        ]);
        assert_eq!(should_auto_play_single(&single).map(|f| f.index), Some(3));

        let multi = filter_and_sort_files(&[
            RawTorrentFile {
                index: Some(0),
                name: "A.mkv".to_owned(),
                path: None,
                length: 100,
                downloaded: 0,
            },
            RawTorrentFile {
                index: Some(1),
                name: "B.mkv".to_owned(),
                path: None,
                length: 100,
                downloaded: 0,
            },
        ]);
        assert!(should_auto_play_single(&multi).is_none());
    }

    #[test]
    fn cancel_never_removes_pre_existing_or_unknown_torrent() {
        assert!(!should_remove_on_cancel(None));
        assert!(!should_remove_on_cancel(Some(true)));
        assert!(should_remove_on_cancel(Some(false)));
    }

    #[test]
    fn update_entries_progress_reports_only_meaningful_changes() {
        use super::{EngineStatsResponse, EnrichedTorrentEntry, update_entries_progress};
        let mut entries = vec![EnrichedTorrentEntry {
            file_idx: 0,
            id: "tt1:1:1".to_owned(),
            raw_name: "Ep1.mkv".to_owned(),
            display_title: "Ep1".to_owned(),
            released: String::new(),
            size_bytes: 100,
            size_label: "100 B".to_owned(),
            season: Some(1),
            episode: Some(1),
            progress: 0.25,
            thumbnail_url: None,
            thumbnail: None,
        }];
        let unchanged = EngineStatsResponse {
            name: None,
            info_hash: None,
            files: vec![RawTorrentFile {
                index: Some(0),
                name: "Ep1.mkv".to_owned(),
                path: None,
                length: 100,
                downloaded: 25,
            }],
            has_metadata: true,
            peers: 1,
            download_speed: 0.0,
            error: None,
        };
        assert!(!update_entries_progress(&mut entries, &unchanged));

        let changed = EngineStatsResponse {
            files: vec![RawTorrentFile {
                index: Some(0),
                name: "Ep1.mkv".to_owned(),
                path: None,
                length: 100,
                downloaded: 50,
            }],
            ..unchanged
        };
        assert!(update_entries_progress(&mut entries, &changed));
        assert!((entries[0].progress - 0.5).abs() < 1e-6);
    }

    #[test]
    fn format_create_http_error_surfaces_status_and_body_snippet() {
        use super::format_create_http_error;
        let msg = format_create_http_error(reqwest::StatusCode::FORBIDDEN, "Missing auth token");
        assert!(msg.contains("403"));
        assert!(msg.contains("Missing auth token"));
        let empty = format_create_http_error(reqwest::StatusCode::UNAUTHORIZED, "   ");
        assert!(empty.contains("401"));
    }

    #[test]
    fn arabic_and_unicode_inputs_never_panic() {
        assert_eq!(extract_magnet_from_text("مرحبا"), None);
        assert_eq!(extract_magnet_from_text("مسلسل الاختيار"), None);
        assert_eq!(
            extract_magnet_from_text(
                "MAGNET:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567"
            ),
            Some("MAGNET:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567".to_owned())
        );
        assert_eq!(
            clean_torrent_title("فيلم تجريبي.mkv"),
            ("فيلم تجريبي".to_owned(), None)
        );
        assert_eq!(clean_torrent_title("أب.mkv"), ("أب".to_owned(), None));
    }

    #[test]
    fn cleans_release_names_for_cinemeta_matching() {
        assert_eq!(
            clean_torrent_title("[SubsPlease] Yu-Gi-Oh! S01 1080p WEB-DL x264"),
            ("Yu-Gi-Oh!".to_owned(), None)
        );
        assert_eq!(
            clean_torrent_title("Interstellar.2014.2160p.BluRay.REMUX.HEVC.mkv"),
            ("Interstellar".to_owned(), Some(2014))
        );
        assert!(cinemeta_title_matches("Yu-Gi-Oh!", "Yu-Gi-Oh!"));
        assert!(cinemeta_title_matches("Breaking Bad", "Breaking Bad"));
        assert!(!cinemeta_title_matches("Naruto", "One Piece"));
    }
}
