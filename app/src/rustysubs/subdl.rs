use std::{
    collections::HashSet,
    io::{Cursor, Read},
    sync::OnceLock,
    time::Duration,
};

use regex::Regex;
use serde::Deserialize;
use serde_json::Value;

use super::formats::{AssessedSubtitle, assess_subdl_subtitle, contains_arabic};

const SUBDL_API_URL: &str = "https://api.subdl.com/api/v1/subtitles";
const SUBDL_DOWNLOAD_HOST: &str = "dl.subdl.com";
const MAX_API_BYTES: usize = 5 * 1024 * 1024;
const MAX_SUBTITLE_DOWNLOAD_BYTES: usize = 6 * 1024 * 1024;
const MAX_ARCHIVE_ENTRY_BYTES: usize = 3 * 1024 * 1024;
const MAX_ARCHIVE_ENTRIES: usize = 200;

#[derive(Clone, Debug)]
pub(crate) enum SubdlError {
    MissingKey,
    InvalidKey,
    RateLimited,
    Offline,
    NoMatch,
    InvalidArchive,
}

impl std::fmt::Display for SubdlError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::MissingKey => "Add a SubDL API key to download Arabic subtitles.",
            Self::InvalidKey => "SubDL rejected the API key.",
            Self::RateLimited => "SubDL rate limit reached. Try again shortly.",
            Self::Offline => "Couldn't reach SubDL. Check your connection.",
            Self::NoMatch => "No reliable Arabic subtitle match was found on SubDL.",
            Self::InvalidArchive => "The downloaded subtitle archive was invalid.",
        })
    }
}

impl std::error::Error for SubdlError {}

#[derive(Clone, Debug, Default)]
pub(crate) struct SubdlQuery {
    pub title: String,
    pub aliases: Vec<String>,
    pub media_type: String,
    pub year: u32,
    pub season: u32,
    pub episode: u32,
    pub duration_secs: f64,
    pub fps: f32,
    pub group: String,
    pub source_name: String,
    pub source_kind: String,
}

#[derive(Clone, Debug)]
pub(crate) struct SubdlDownload {
    pub bytes: Vec<u8>,
    pub format: String,
    pub label: String,
    pub score: i32,
}

#[derive(Default, Deserialize)]
struct ApiResponse {
    #[serde(default)]
    status: bool,
    #[serde(default)]
    results: Vec<ApiResult>,
    #[serde(default)]
    subtitles: Vec<ApiPack>,
}

#[derive(Default, Deserialize)]
struct ApiResult {
    name: Option<String>,
    original_name: Option<String>,
    title: Option<String>,
    #[serde(rename = "type")]
    media_type: Option<String>,
    year: Option<Value>,
    first_air_date: Option<String>,
}

#[derive(Default, Deserialize)]
struct ApiPack {
    name: Option<String>,
    release_name: Option<String>,
    language: Option<String>,
    lang: Option<String>,
    url: Option<String>,
    unpack_files: Option<Vec<ApiSubtitleFile>>,
    full_season: Option<Value>,
    season: Option<Value>,
    episode: Option<Value>,
    episode_from: Option<Value>,
    episode_end: Option<Value>,
    followed: Option<Value>,
    comment: Option<String>,
    releases: Option<Value>,
    hi: Option<Value>,
    format: Option<String>,
    fps: Option<Value>,
    muted: Option<Value>,
    #[serde(rename = "type")]
    media_type: Option<String>,
    year: Option<Value>,
}

#[derive(Default, Deserialize)]
struct ApiSubtitleFile {
    name: Option<String>,
    release_name: Option<String>,
    language: Option<String>,
    lang: Option<String>,
    url: Option<String>,
    season: Option<Value>,
    episode: Option<Value>,
    episode_from: Option<Value>,
    episode_end: Option<Value>,
    hi: Option<Value>,
    format: Option<String>,
    fps: Option<Value>,
}

fn http_client() -> Result<&'static reqwest::Client, SubdlError> {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client);
    }
    let client = reqwest::Client::builder()
        .user_agent(format!("RustyStremio/{}", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(10))
        .connect_timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .https_only(true)
        .build()
        .map_err(|_| SubdlError::Offline)?;
    let _ = CLIENT.set(client);
    CLIENT.get().ok_or(SubdlError::Offline)
}

pub(crate) fn validate_key_format(key: &str) -> bool {
    let key = key.trim();
    (8..=256).contains(&key.len())
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'~' | b'-'))
}

async fn read_limited(mut response: reqwest::Response, max: usize) -> Result<Vec<u8>, SubdlError> {
    let mut buffer = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| SubdlError::Offline)? {
        if buffer.len().saturating_add(chunk.len()) > max {
            return Err(SubdlError::InvalidArchive);
        }
        buffer.extend_from_slice(&chunk);
    }
    Ok(buffer)
}

pub(crate) async fn validate_key(api_key: &str) -> Result<(), SubdlError> {
    let api_key = api_key.trim();
    if api_key.is_empty() {
        return Err(SubdlError::MissingKey);
    }
    if !validate_key_format(api_key) {
        return Err(SubdlError::InvalidKey);
    }
    let mut url = url::Url::parse(SUBDL_API_URL).map_err(|_| SubdlError::Offline)?;
    url.query_pairs_mut()
        .append_pair("api_key", api_key)
        .append_pair("imdb_id", "tt1375666")
        .append_pair("type", "movie");
    let response = http_client()?
        .get(url)
        .send()
        .await
        .map_err(|_| SubdlError::Offline)?;
    if response.status().as_u16() == 429 {
        return Err(SubdlError::RateLimited);
    }
    if matches!(response.status().as_u16(), 401 | 403) {
        return Err(SubdlError::InvalidKey);
    }
    if !response.status().is_success() {
        return Err(SubdlError::Offline);
    }
    let body = read_limited(response, MAX_API_BYTES).await?;
    let parsed: Value = serde_json::from_slice(&body).map_err(|_| SubdlError::Offline)?;
    if parsed.get("status").and_then(Value::as_bool) == Some(true) {
        Ok(())
    } else {
        Err(SubdlError::InvalidKey)
    }
}

#[cfg(test)]
pub(crate) async fn search_and_download(
    api_key: &str,
    query: &SubdlQuery,
) -> Result<SubdlDownload, SubdlError> {
    search_and_download_with_cancel(api_key, query, || false).await
}

pub(crate) async fn search_and_download_with_cancel<F>(
    api_key: &str,
    query: &SubdlQuery,
    cancelled: F,
) -> Result<SubdlDownload, SubdlError>
where
    F: Fn() -> bool,
{
    if cancelled() {
        return Err(SubdlError::NoMatch);
    }
    let api_key = api_key.trim();
    if api_key.is_empty() {
        return Err(SubdlError::MissingKey);
    }
    if !validate_key_format(api_key) {
        return Err(SubdlError::InvalidKey);
    }
    let names = query_names(query);
    let primary_name = names.first().ok_or(SubdlError::NoMatch)?;
    let mut url = url::Url::parse(SUBDL_API_URL).map_err(|_| SubdlError::Offline)?;
    {
        let mut pairs = url.query_pairs_mut();
        pairs
            .append_pair("api_key", api_key)
            .append_pair(
                "type",
                if query.media_type == "movie" {
                    "movie"
                } else {
                    "tv"
                },
            )
            .append_pair("film_name", primary_name)
            .append_pair("languages", "AR")
            .append_pair("unpack", "1")
            .append_pair("releases", "1")
            .append_pair("comment", "1")
            .append_pair("prefer_followed", "1")
            .append_pair("subs_per_page", "30");
        if query.year > 0 {
            pairs.append_pair("year", &query.year.to_string());
        }
        if query.media_type != "movie" {
            if query.season > 0 {
                pairs.append_pair("season_number", &query.season.to_string());
            }
            if query.episode > 0 {
                pairs.append_pair("episode_number", &query.episode.to_string());
            }
        }
    }
    let response = http_client()?
        .get(url)
        .send()
        .await
        .map_err(|_| SubdlError::Offline)?;
    if response.status().as_u16() == 429 {
        return Err(SubdlError::RateLimited);
    }
    if matches!(response.status().as_u16(), 401 | 403) {
        return Err(SubdlError::InvalidKey);
    }
    if !response.status().is_success() {
        return Err(SubdlError::Offline);
    }
    let body = read_limited(response, MAX_API_BYTES).await?;
    let parsed: ApiResponse = serde_json::from_slice(&body).map_err(|_| SubdlError::NoMatch)?;
    if !parsed.status || parsed.results.is_empty() || parsed.subtitles.is_empty() {
        return Err(SubdlError::NoMatch);
    }
    if !result_matches_query(&parsed.results, query, &names) {
        return Err(SubdlError::NoMatch);
    }
    let candidates = score_candidates(&parsed.subtitles, query, &names);
    if candidates.is_empty() {
        return Err(SubdlError::NoMatch);
    }
    let mut best: Option<SubdlDownload> = None;
    for candidate in candidates.into_iter().take(3) {
        // A playback switch may have happened while searching or downloading;
        // stop instead of fetching candidate archives nobody will use.
        if cancelled() {
            return Err(SubdlError::NoMatch);
        }
        let Some(path) = sanitize_subdl_path(&candidate.url) else {
            continue;
        };
        // The download host authorizes API-key downloads through the query
        // parameter. The key is re-attached here only to the fixed provider
        // host; response-supplied query strings are always discarded.
        let download_url = format!("https://{SUBDL_DOWNLOAD_HOST}{path}?api_key={api_key}");
        let response = match http_client()?
            .get(download_url)
            .timeout(Duration::from_secs(12))
            .send()
            .await
        {
            Ok(response) if response.status().is_success() => response,
            Ok(response) if response.status().as_u16() == 429 => {
                return Err(SubdlError::RateLimited);
            }
            _ => continue,
        };
        let raw = match read_limited(response, MAX_SUBTITLE_DOWNLOAD_BYTES).await {
            Ok(raw) => raw,
            Err(_) => continue,
        };
        if cancelled() {
            return Err(SubdlError::NoMatch);
        }
        let Some(assessed) = choose_subtitle_from_payload(raw, &candidate.name, query) else {
            continue;
        };
        let total = candidate.score + assessed.grade;
        let format = assessed.format.clone();
        let label = format!(
            "SubDL · AR · {} · {} cues",
            format.to_ascii_uppercase(),
            assessed.stats.cues
        );
        let download = SubdlDownload {
            bytes: assessed.bytes,
            format,
            label,
            score: total,
        };
        if best
            .as_ref()
            .is_none_or(|current| download.score > current.score)
        {
            best = Some(download);
        }
    }
    best.ok_or(SubdlError::NoMatch)
}

fn query_names(query: &SubdlQuery) -> Vec<String> {
    let mut names = Vec::new();
    push_clean_name(&mut names, &query.title);
    for alias in &query.aliases {
        push_clean_name(&mut names, alias);
    }
    names
}

fn push_clean_name(names: &mut Vec<String>, value: &str) {
    let name = value.trim();
    if name.len() < 2 || name.len() > 100 {
        return;
    }
    if !name.chars().any(char::is_alphabetic) {
        return;
    }
    if name.contains(['/', '\\', '@', '?', '%', '#', '='])
        || name.to_ascii_lowercase().starts_with("http:")
        || name.to_ascii_lowercase().starts_with("https:")
    {
        return;
    }
    if !names
        .iter()
        .any(|existing| normalize_key(existing) == normalize_key(name))
    {
        names.push(name.to_owned());
    }
}

pub(crate) fn normalize_key(value: &str) -> String {
    value
        .chars()
        .filter_map(|character| {
            let lowered = character.to_lowercase().next().unwrap_or(character);
            lowered.is_alphanumeric().then_some(lowered)
        })
        .collect()
}

fn media_kind_matches(actual: Option<&str>, query: &SubdlQuery) -> bool {
    let Some(actual) = actual else {
        return true;
    };
    if query.media_type == "movie" {
        actual.eq_ignore_ascii_case("movie")
    } else {
        actual.eq_ignore_ascii_case("tv") || actual.eq_ignore_ascii_case("series")
    }
}

fn result_matches_query(results: &[ApiResult], query: &SubdlQuery, names: &[String]) -> bool {
    let wanted_names: HashSet<String> = names.iter().map(|name| normalize_key(name)).collect();
    let mut matching = 0usize;
    for row in results {
        if !media_kind_matches(row.media_type.as_deref(), query) {
            continue;
        }
        let row_year = value_u32(&row.year).unwrap_or_else(|| {
            row.first_air_date
                .as_deref()
                .and_then(|date| date.get(..4))
                .and_then(|year| year.parse().ok())
                .unwrap_or(0)
        });
        let year_ok = query.year == 0 || row_year == 0 || row_year == query.year;
        let name_ok = [&row.name, &row.original_name, &row.title]
            .into_iter()
            .flatten()
            .map(|name| normalize_key(name))
            .any(|name| wanted_names.contains(&name));
        if year_ok && name_ok {
            matching += 1;
        }
    }
    if matching == 0 {
        return false;
    }
    // If the caller provided a year, one matching title/year row is enough even
    // if SubDL returns duplicate TV/movie rows. Without a year, require that
    // the first result is a matching one so unrelated fan-out results stay out.
    query.year > 0 || results.len() <= 1 || matching == 1
}

#[derive(Debug)]
struct Candidate {
    url: String,
    name: String,
    score: i32,
}

#[derive(Default)]
struct CandidateFields<'a> {
    name: &'a str,
    release_name: &'a str,
    comment: &'a str,
    releases: &'a str,
    language: &'a str,
    url: &'a str,
    season: Option<Value>,
    episode: Option<Value>,
    episode_from: Option<Value>,
    episode_end: Option<Value>,
    followed: bool,
    hi: bool,
    full_season: bool,
    format: &'a str,
    fps: Option<Value>,
}

fn score_candidates(packs: &[ApiPack], query: &SubdlQuery, names: &[String]) -> Vec<Candidate> {
    let wanted_names: HashSet<String> = names.iter().map(|name| normalize_key(name)).collect();
    let mut by_url = std::collections::HashMap::new();
    for pack in packs {
        if value_bool(&pack.muted).unwrap_or(false) {
            continue;
        }
        if !media_kind_matches(pack.media_type.as_deref(), query) {
            continue;
        }
        if let Some(year) = value_u32(&pack.year)
            && query.year > 0
            && year != query.year
        {
            continue;
        }
        if pack
            .unpack_files
            .as_ref()
            .is_some_and(|files| !files.is_empty())
        {
            for file in pack.unpack_files.as_ref().into_iter().flatten() {
                let fields = CandidateFields {
                    name: file.name.as_deref().or(pack.name.as_deref()).unwrap_or(""),
                    release_name: file
                        .release_name
                        .as_deref()
                        .or(pack.release_name.as_deref())
                        .unwrap_or(""),
                    comment: pack.comment.as_deref().unwrap_or(""),
                    releases: pack.releases.as_ref().and_then(value_text).unwrap_or(""),
                    language: file
                        .language
                        .as_deref()
                        .or(file.lang.as_deref())
                        .or(pack.language.as_deref())
                        .or(pack.lang.as_deref())
                        .unwrap_or(""),
                    url: file.url.as_deref().or(pack.url.as_deref()).unwrap_or(""),
                    season: file.season.clone().or_else(|| pack.season.clone()),
                    episode: file.episode.clone().or_else(|| pack.episode.clone()),
                    episode_from: file
                        .episode_from
                        .clone()
                        .or_else(|| pack.episode_from.clone()),
                    episode_end: file
                        .episode_end
                        .clone()
                        .or_else(|| pack.episode_end.clone()),
                    followed: value_bool(&pack.followed).unwrap_or(false),
                    hi: value_bool(&file.hi)
                        .or_else(|| value_bool(&pack.hi))
                        .unwrap_or(false),
                    full_season: value_bool(&pack.full_season).unwrap_or(false),
                    format: file
                        .format
                        .as_deref()
                        .or(pack.format.as_deref())
                        .unwrap_or(""),
                    fps: file.fps.clone().or_else(|| pack.fps.clone()),
                };
                consider_candidate(&mut by_url, &fields, query, &wanted_names);
            }
        } else {
            let fields = CandidateFields {
                name: pack.name.as_deref().unwrap_or(""),
                release_name: pack.release_name.as_deref().unwrap_or(""),
                comment: pack.comment.as_deref().unwrap_or(""),
                releases: pack.releases.as_ref().and_then(value_text).unwrap_or(""),
                language: pack
                    .language
                    .as_deref()
                    .or(pack.lang.as_deref())
                    .unwrap_or(""),
                url: pack.url.as_deref().unwrap_or(""),
                season: pack.season.clone(),
                episode: pack.episode.clone(),
                episode_from: pack.episode_from.clone(),
                episode_end: pack.episode_end.clone(),
                followed: value_bool(&pack.followed).unwrap_or(false),
                hi: value_bool(&pack.hi).unwrap_or(false),
                full_season: value_bool(&pack.full_season).unwrap_or(false),
                format: pack.format.as_deref().unwrap_or(""),
                fps: pack.fps.clone(),
            };
            consider_candidate(&mut by_url, &fields, query, &wanted_names);
        }
    }
    let mut candidates: Vec<Candidate> = by_url.into_values().collect();
    candidates.sort_by(|left, right| {
        right
            .score
            .cmp(&left.score)
            .then_with(|| left.url.cmp(&right.url))
    });
    candidates
}

fn consider_candidate(
    by_url: &mut std::collections::HashMap<String, Candidate>,
    fields: &CandidateFields<'_>,
    query: &SubdlQuery,
    wanted_names: &HashSet<String>,
) {
    let _ = wanted_names;
    if !is_arabic_language(fields.language) {
        return;
    }
    let Some(path) = sanitize_subdl_path(fields.url) else {
        return;
    };
    if query.media_type != "movie" {
        if fields.release_name.is_empty() && fields.name.is_empty() {
            return;
        }
        let season = value_u32(&fields.season).unwrap_or(query.season);
        let episode = value_u32(&fields.episode).unwrap_or(0);
        let episode_from = value_u32(&fields.episode_from).unwrap_or(0);
        let episode_end = value_u32(&fields.episode_end).unwrap_or(0);
        let episode_ok = if episode > 0 {
            episode == query.episode
        } else if episode_from > 0 || episode_end > 0 {
            (episode_from == 0 || episode_from <= query.episode)
                && (episode_end == 0 || query.episode <= episode_end)
        } else {
            fields.full_season
        };
        if season != query.season || !episode_ok {
            return;
        }
    }
    let text = format!(
        "{} {} {} {}",
        fields.name, fields.release_name, fields.comment, fields.releases
    )
    .replace('_', " ");
    let lower = text.to_lowercase();
    if [
        "machine translat",
        "google translate",
        "chatgpt",
        "ai generated",
        "ai translated",
        "ai-generated",
        "ai-translated",
        "forced",
        "signs only",
        "songs only",
        "ترجمة آلية",
        "ترجمة الية",
        "مترجمة آليا",
        "مترجم آليا",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        return;
    }
    if query.media_type == "movie"
        && [
            "extended",
            "unrated",
            "uncut",
            "director's cut",
            "directors cut",
            "cd1",
            "cd2",
        ]
        .iter()
        .any(|needle| lower.contains(needle))
    {
        return;
    }
    if !episode_name_ok(fields.name, query, fields.release_name) {
        return;
    }
    let mut score = 0i32;
    let release_source = release_kind(&text);
    if let (Some(source), Some(wanted)) = (release_source, query_source_kind(query)) {
        score += if source == wanted { 35 } else { -45 };
    }
    if query.group.len() >= 2 && text.to_lowercase().contains(&query.group.to_lowercase()) {
        score += 20;
    }
    if fields.followed {
        score += 8;
    }
    if fields.hi {
        score -= 4;
    }
    if fields.format.eq_ignore_ascii_case("ass") {
        score += 4;
    }
    if query.fps > 0.0
        && let Some(value) = value_f32(&fields.fps)
        && value > 0.0
    {
        score += if (value - query.fps).abs() < 0.08 {
            12
        } else {
            -18
        };
    }
    let candidate = Candidate {
        url: path,
        name: fields.name.to_owned(),
        score,
    };
    match by_url.get(&candidate.url) {
        Some(existing) if existing.score >= candidate.score => {}
        _ => {
            by_url.insert(candidate.url.clone(), candidate);
        }
    }
}

fn is_arabic_language(language: &str) -> bool {
    let lowered = language.trim().to_ascii_lowercase();
    matches!(lowered.as_str(), "" | "ar" | "ara" | "arabic")
        || lowered.contains("arab")
        || contains_arabic(language)
}

fn episode_name_ok(name: &str, query: &SubdlQuery, release_name: &str) -> bool {
    let combined = format!("{name} {release_name}").replace('_', " ");
    if query.media_type != "movie" {
        for cap in regex_season().captures_iter(&combined) {
            if let Some(value) = cap.get(1).and_then(|m| m.as_str().parse::<u32>().ok())
                && value != query.season
            {
                return false;
            }
        }
        for cap in regex_episode().captures_iter(&combined) {
            let season = cap.get(1).and_then(|m| m.as_str().parse::<u32>().ok());
            let episode = cap
                .get(2)
                .and_then(|m| m.as_str().parse::<u32>().ok())
                .unwrap_or(0);
            if season.is_some_and(|season| season != query.season) || episode != query.episode {
                return false;
            }
        }
        let stem = name.trim();
        if let Some(cap) = regex_trailing_episode().captures(stem) {
            let episode = cap
                .get(1)
                .and_then(|m| m.as_str().parse::<u32>().ok())
                .unwrap_or(0);
            if episode != query.episode {
                return false;
            }
        }
    } else if regex_season_episode().is_match(&combined) {
        return false;
    }
    true
}

fn regex_season() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[ ._\[-])(?:s|season[ _.-]*)(\d{1,2})(?:\D|$)").expect("season regex")
    })
}
fn regex_episode() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:s(\d{1,2})[ ._-]*)?ep?(\d{1,4})(?:\D|$)").expect("episode regex")
    })
}
fn regex_trailing_episode() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^| - )(\d{1,4})(?:v\d)?(?:\s*\[[^\]]+\])*\.(?:ass|ssa|srt|vtt)$")
            .expect("trailing regex")
    })
}
fn regex_season_episode() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)s\d+e\d+").expect("sxxe regex"))
}

fn release_kind(text: &str) -> Option<&'static str> {
    let lower = text.to_lowercase();
    if ["bluray", "blu-ray", "blu ray", "bdrip", "brrip"]
        .iter()
        .any(|needle| lower.contains(needle))
        || regex_bd().is_match(&lower)
    {
        Some("bd")
    } else if ["web-dl", "webdl", "webrip", "web rip", "crunchyroll"]
        .iter()
        .any(|needle| lower.contains(needle))
    {
        Some("web")
    } else if lower.contains("dvdrip") || lower.contains("dvd") {
        Some("dvd")
    } else {
        None
    }
}
fn regex_bd() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b(?:bd|bdrip|brrip)\b").expect("bd regex"))
}

pub(crate) fn source_kind_from_name(name: &str) -> Option<&'static str> {
    release_kind(name)
}

pub(crate) fn release_group_from_name(name: &str) -> String {
    static LEADING: OnceLock<Regex> = OnceLock::new();
    let leading = LEADING.get_or_init(|| Regex::new(r"^\[([^\]]{2,32})\]").expect("group regex"));
    if let Some(caps) = leading.captures(name.trim()) {
        return caps
            .get(1)
            .map(|m| m.as_str().to_owned())
            .unwrap_or_default();
    }
    let stem = name.rsplit('.').nth(1).unwrap_or(name);
    stem.rsplit_once('-')
        .map(|(_, group)| group.to_owned())
        .unwrap_or_default()
}

fn query_source_kind(query: &SubdlQuery) -> Option<&'static str> {
    if !query.source_kind.is_empty() {
        return Some(match query.source_kind.as_str() {
            "bd" => "bd",
            "web" => "web",
            "dvd" => "dvd",
            _ => return None,
        });
    }
    let source = release_kind(&query.source_name)?;
    Some(source)
}

fn sanitize_subdl_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let path = if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
        let parsed = url::Url::parse(trimmed).ok()?;
        if parsed.scheme() != "https"
            || parsed.host_str() != Some(SUBDL_DOWNLOAD_HOST)
            || parsed.port().is_some()
        {
            return None;
        }
        parsed.path().to_owned()
    } else {
        // Provider responses sign links with the account key. Keep only the
        // validated path so credentials never reach logs or another request.
        trimmed
            .split(['?', '#'])
            .next()
            .unwrap_or_default()
            .to_owned()
    };
    if path.contains("..") || path.contains('\\') {
        return None;
    }
    static PATH_RE: OnceLock<Regex> = OnceLock::new();
    let valid = PATH_RE
        .get_or_init(|| {
            Regex::new(r"^/subtitle/[A-Za-z0-9._-]+(?:/[A-Za-z0-9._-]+)?$").expect("path regex")
        })
        .is_match(&path);
    valid.then_some(path)
}

fn choose_subtitle_from_payload(
    raw: Vec<u8>,
    _name: &str,
    query: &SubdlQuery,
) -> Option<AssessedSubtitle> {
    let mut best: Option<AssessedSubtitle> = None;
    let mut consider = |bytes: &[u8]| {
        if let Some(assessed) = assess_subdl_subtitle(bytes, query.duration_secs)
            && best
                .as_ref()
                .is_none_or(|current| assessed.grade > current.grade)
        {
            best = Some(assessed);
        }
    };
    if raw.starts_with(b"PK") {
        let Ok(mut archive) = zip::ZipArchive::new(Cursor::new(&raw)) else {
            return None;
        };
        if archive.len() > MAX_ARCHIVE_ENTRIES {
            return None;
        }
        let mut entries = Vec::new();
        for index in 0..archive.len() {
            let Ok(mut entry) = archive.by_index(index) else {
                continue;
            };
            if entry.is_symlink() || !entry.is_file() {
                continue;
            }
            let Some(path) = entry.enclosed_name() else {
                continue;
            };
            let Some(ext) = path.extension().and_then(|ext| ext.to_str()) else {
                continue;
            };
            if !matches!(
                ext.to_ascii_lowercase().as_str(),
                "ass" | "ssa" | "srt" | "vtt"
            ) {
                continue;
            }
            if entry.size() > MAX_ARCHIVE_ENTRY_BYTES as u64 {
                continue;
            }
            let mut bytes = Vec::new();
            if std::io::Read::take(&mut entry, MAX_ARCHIVE_ENTRY_BYTES as u64 + 1)
                .read_to_end(&mut bytes)
                .is_err()
                || bytes.len() > MAX_ARCHIVE_ENTRY_BYTES
            {
                continue;
            }
            let file_name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default()
                .to_owned();
            let internal_name = path.to_string_lossy().to_ascii_lowercase();
            let matches_episode = query.media_type == "movie"
                || query.episode == 0
                || regex_episode_in_name(&query.episode).is_match(&internal_name);
            entries.push((file_name, bytes, matches_episode));
        }
        let single = entries.len() == 1;
        let mut any_episode_match = false;
        for (_, bytes, matches_episode) in &entries {
            if !single && !matches_episode {
                continue;
            }
            any_episode_match = true;
            consider(bytes);
        }
        if !any_episode_match && single {
            for (_, bytes, _) in &entries {
                consider(bytes);
            }
        }
    } else if raw.len() <= MAX_ARCHIVE_ENTRY_BYTES {
        consider(&raw);
    }
    best
}

fn regex_episode_in_name(episode: &u32) -> Regex {
    Regex::new(&format!(
        r"(?i)(?:e(?:p)?|^|[ /_.-])0*{episode}(?:[ ._\[-]|$)"
    ))
    .expect("episode name regex")
}

fn value_u32(value: &Option<Value>) -> Option<u32> {
    match value.as_ref()? {
        Value::Number(number) => number.as_u64().and_then(|value| u32::try_from(value).ok()),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}
fn value_bool(value: &Option<Value>) -> Option<bool> {
    match value.as_ref()? {
        Value::Bool(value) => Some(*value),
        Value::Number(number) => Some(number.as_i64().unwrap_or_default() != 0),
        Value::String(text) => Some(matches!(text.trim(), "1" | "true" | "True")),
        _ => None,
    }
}
fn value_text(value: &Value) -> Option<&str> {
    value.as_str()
}
fn value_f32(value: &Option<Value>) -> Option<f32> {
    match value.as_ref()? {
        Value::Number(number) => number.as_f64().map(|value| value as f32),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_only_dl_subdl_paths() {
        assert_eq!(
            sanitize_subdl_path("/subtitle/abc-123/ar.srt").as_deref(),
            Some("/subtitle/abc-123/ar.srt")
        );
        assert!(sanitize_subdl_path("https://evil.example/subtitle/x.srt").is_none());
        assert!(sanitize_subdl_path("/subtitle/../secret").is_none());
    }

    #[tokio::test]
    #[ignore = "requires SUBDL_API_KEY and network access"]
    async fn live_subdl_search_returns_arabic_subtitles() {
        let key = std::env::var("SUBDL_API_KEY").expect("SUBDL_API_KEY");
        validate_key(&key).await.expect("key validates");
        let query = SubdlQuery {
            title: "Breaking Bad".to_owned(),
            media_type: "tv".to_owned(),
            year: 2008,
            season: 2,
            episode: 5,
            duration_secs: 0.0,
            source_name: "Breaking.Bad.S02E05.720p.WEB-DL".to_owned(),
            source_kind: "web".to_owned(),
            ..SubdlQuery::default()
        };
        let download = search_and_download(&key, &query)
            .await
            .expect("Arabic subtitle downloaded");
        let inspected =
            super::super::formats::inspect_subtitle_bytes(&download.bytes).expect("valid subtitle");
        assert!(inspected.stats.arabic_cues > 0);
    }

    #[test]
    fn zip_episode_name_matching_handles_common_release_names() {
        let matcher = regex_episode_in_name(&5);
        assert!(matcher.is_match("show.s02e05.ar.srt"));
        assert!(matcher.is_match("Show - 05.srt"));
        assert!(!matcher.is_match("show.s02e06.ar.srt"));
        assert!(!matcher.is_match("show.s02e15.ar.srt"));
    }

    #[test]
    fn strips_signed_query_parameters_from_relative_download_links() {
        assert_eq!(
            sanitize_subdl_path("/subtitle/abc/def?api_key=secret").as_deref(),
            Some("/subtitle/abc/def")
        );
        assert_eq!(
            sanitize_subdl_path("https://dl.subdl.com/subtitle/abc/def.srt?api_key=secret")
                .as_deref(),
            Some("/subtitle/abc/def.srt")
        );
    }

    #[test]
    fn candidate_scoring_prefers_matching_episode_and_source() {
        let query = SubdlQuery {
            title: "Test Show".to_owned(),
            media_type: "tv".to_owned(),
            year: 2024,
            season: 2,
            episode: 5,
            duration_secs: 1800.0,
            source_name: "Test.Show.S02E05.1080p.WEB-DL".to_owned(),
            source_kind: "web".to_owned(),
            ..SubdlQuery::default()
        };
        let packs = vec![
            ApiPack {
                name: Some("Test.Show.S02E05.WEB-DL.ar.srt".to_owned()),
                language: Some("Arabic".to_owned()),
                url: Some("/subtitle/good/ar.srt".to_owned()),
                season: Some(Value::from(2)),
                episode: Some(Value::from(5)),
                ..ApiPack::default()
            },
            ApiPack {
                name: Some("Test.Show.S02E06.WEB-DL.ar.srt".to_owned()),
                language: Some("Arabic".to_owned()),
                url: Some("/subtitle/wrong/ar.srt".to_owned()),
                season: Some(Value::from(2)),
                episode: Some(Value::from(6)),
                ..ApiPack::default()
            },
        ];
        let names = vec!["Test Show".to_owned()];
        let candidates = score_candidates(&packs, &query, &names);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].url, "/subtitle/good/ar.srt");
    }
}
