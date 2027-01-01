use std::{
    collections::{HashMap, HashSet},
    io::{Cursor, Read},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

use regex::Regex;
use serde::Deserialize;
use serde_json::Value;

use super::formats::{AssessedSubtitle, assess_subdl_subtitle, contains_arabic};

const SUBDL_API_URL: &str = "https://api.subdl.com/api/v1/subtitles";
const SUBDL_DOWNLOAD_HOST: &str = "dl.subdl.com";
const MAX_API_BYTES: usize = 5 * 1024 * 1024;
const MAX_SUBTITLE_DOWNLOAD_BYTES: usize = 10 * 1024 * 1024;
const MAX_ARCHIVE_ENTRY_BYTES: usize = 3 * 1024 * 1024;
const MAX_ARCHIVE_ENTRIES: usize = 200;
const MAX_API_ATTEMPTS: u32 = 3;
const API_TIMEOUT: Duration = Duration::from_secs(10);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_RATE_LIMIT_COOLDOWN_SECS: u64 = 30;
const MIN_RATE_LIMIT_COOLDOWN_SECS: u64 = 5;
const MAX_RATE_LIMIT_COOLDOWN_SECS: u64 = 300;
const MAX_SEARCH_PLANS: usize = 4;
const MAX_DOWNLOAD_CANDIDATES: usize = 4;
const MAX_TOTAL_DOWNLOAD_ATTEMPTS: usize = 6;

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
        match self {
            Self::MissingKey => formatter
                .write_str("Add a SubDL API key in RustySubs to download Arabic subtitles."),
            Self::InvalidKey => {
                formatter.write_str("SubDL rejected this API key. Check it and reconnect.")
            }
            Self::RateLimited => {
                let seconds = last_rate_limit_remaining_secs()
                    .unwrap_or(DEFAULT_RATE_LIMIT_COOLDOWN_SECS)
                    .max(1);
                write!(
                    formatter,
                    "SubDL rate limit reached. Try again in {seconds}s."
                )
            }
            Self::Offline => {
                formatter.write_str("Couldn't reach SubDL. Check your connection and try again.")
            }
            Self::NoMatch => formatter.write_str(
                "No reliable Arabic subtitle match was found on SubDL for this title/episode.",
            ),
            Self::InvalidArchive => formatter.write_str(
                "The SubDL download could not be read or contained no usable Arabic subtitle.",
            ),
        }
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
    pub imdb_id: Option<String>,
}

static RATE_LIMITS: OnceLock<Mutex<HashMap<String, Instant>>> = OnceLock::new();
static LAST_RATE_LIMIT_UNTIL: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();

fn rate_limit_key(api_key: &str) -> String {
    blake3::hash(api_key.trim().as_bytes()).to_hex().to_string()
}

fn rate_limit_map() -> std::sync::MutexGuard<'static, HashMap<String, Instant>> {
    RATE_LIMITS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn rate_limit_remaining_for(api_key: &str) -> Option<Duration> {
    let key = rate_limit_key(api_key);
    let now = Instant::now();
    let mut map = rate_limit_map();
    map.retain(|_, until| *until > now);
    map.get(&key)
        .map(|until| until.saturating_duration_since(now))
        .filter(|remaining| !remaining.is_zero())
}

fn remember_rate_limit(api_key: &str, cooldown: Duration) {
    let cooldown = cooldown.clamp(
        Duration::from_secs(MIN_RATE_LIMIT_COOLDOWN_SECS),
        Duration::from_secs(MAX_RATE_LIMIT_COOLDOWN_SECS),
    );
    let until = Instant::now() + cooldown;
    rate_limit_map().insert(rate_limit_key(api_key), until);
    let mut last = LAST_RATE_LIMIT_UNTIL
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *last = Some(until);
}

fn last_rate_limit_remaining_secs() -> Option<u64> {
    let last = LAST_RATE_LIMIT_UNTIL
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let until = (*last)?;
    let remaining = until.saturating_duration_since(Instant::now());
    Some(remaining.as_secs().max(1))
}

fn retry_after_seconds(headers: &reqwest::header::HeaderMap) -> u64 {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_RATE_LIMIT_COOLDOWN_SECS)
        .clamp(MIN_RATE_LIMIT_COOLDOWN_SECS, MAX_RATE_LIMIT_COOLDOWN_SECS)
}

fn retry_delay(attempt: u32) -> Duration {
    let base_ms = 300u64.saturating_mul(1u64 << attempt.min(4));
    let jitter_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| u64::from(duration.subsec_nanos()) % 150)
        .unwrap_or(0);
    Duration::from_millis(base_ms + jitter_ms)
}

fn remember_rate_limited_response(
    api_key: &str,
    response: &reqwest::Response,
) -> Option<SubdlError> {
    if response.status().as_u16() == 429 {
        let seconds = retry_after_seconds(response.headers());
        remember_rate_limit(api_key, Duration::from_secs(seconds));
        Some(SubdlError::RateLimited)
    } else {
        None
    }
}

async fn send_get_with_retries<F>(
    client: &reqwest::Client,
    url: &url::Url,
    timeout: Duration,
    cancelled: &F,
) -> Result<reqwest::Response, SubdlError>
where
    F: Fn() -> bool,
{
    for attempt in 0..MAX_API_ATTEMPTS {
        if cancelled() {
            return Err(SubdlError::NoMatch);
        }
        match client.get(url.clone()).timeout(timeout).send().await {
            Ok(response) => {
                if response.status().is_server_error() && attempt + 1 < MAX_API_ATTEMPTS {
                    drop(response);
                    tokio::time::sleep(retry_delay(attempt)).await;
                    if cancelled() {
                        return Err(SubdlError::NoMatch);
                    }
                    continue;
                }
                return Ok(response);
            }
            Err(_) => {
                if attempt + 1 < MAX_API_ATTEMPTS {
                    tokio::time::sleep(retry_delay(attempt)).await;
                    if cancelled() {
                        return Err(SubdlError::NoMatch);
                    }
                    continue;
                }
                return Err(SubdlError::Offline);
            }
        }
    }
    Err(SubdlError::Offline)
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
    if rate_limit_remaining_for(api_key).is_some() {
        return Err(SubdlError::RateLimited);
    }
    let mut url = url::Url::parse(SUBDL_API_URL).map_err(|_| SubdlError::Offline)?;
    url.query_pairs_mut()
        .append_pair("api_key", api_key)
        .append_pair("imdb_id", "tt1375666")
        .append_pair("type", "movie");
    let cancelled = || false;
    let response = send_get_with_retries(http_client()?, &url, API_TIMEOUT, &cancelled).await?;
    if let Some(error) = remember_rate_limited_response(api_key, &response) {
        return Err(error);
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

#[derive(Clone, Debug)]
struct SearchPlan {
    imdb_id: Option<String>,
    film_name: Option<String>,
}

fn is_valid_imdb_id(value: &str) -> bool {
    let lower = value.trim().to_ascii_lowercase();
    lower.len() >= 9
        && lower.starts_with("tt")
        && lower[2..].bytes().all(|byte| byte.is_ascii_digit())
}

fn search_plans(query: &SubdlQuery, names: &[String]) -> Vec<SearchPlan> {
    let mut plans = Vec::new();
    if let Some(imdb_id) = query
        .imdb_id
        .as_deref()
        .map(str::trim)
        .filter(|value| is_valid_imdb_id(value))
    {
        plans.push(SearchPlan {
            imdb_id: Some(imdb_id.to_ascii_lowercase()),
            film_name: None,
        });
    }
    for name in names {
        if plans.len() >= MAX_SEARCH_PLANS {
            break;
        }
        plans.push(SearchPlan {
            imdb_id: None,
            film_name: Some(name.clone()),
        });
    }
    plans
}

fn build_search_url(
    api_key: &str,
    query: &SubdlQuery,
    plan: &SearchPlan,
) -> Result<url::Url, SubdlError> {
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
            .append_pair("languages", "AR")
            .append_pair("unpack", "1")
            .append_pair("releases", "1")
            .append_pair("comment", "1")
            .append_pair("prefer_followed", "1")
            .append_pair("subs_per_page", "30");
        if let Some(imdb_id) = plan.imdb_id.as_deref() {
            pairs.append_pair("imdb_id", imdb_id);
        } else if let Some(film_name) = plan.film_name.as_deref() {
            pairs.append_pair("film_name", film_name);
        }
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
    Ok(url)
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
    let plans = search_plans(query, &names);
    if plans.is_empty() {
        return Err(SubdlError::NoMatch);
    }
    let mut tried_downloads: HashSet<String> = HashSet::new();
    let mut saw_candidates = false;
    let mut last_error: Option<SubdlError> = None;

    for plan in plans {
        if cancelled() {
            return Err(SubdlError::NoMatch);
        }
        if rate_limit_remaining_for(api_key).is_some() {
            return Err(SubdlError::RateLimited);
        }
        let url = build_search_url(api_key, query, &plan)?;
        let response =
            match send_get_with_retries(http_client()?, &url, API_TIMEOUT, &cancelled).await {
                Ok(response) => response,
                Err(SubdlError::NoMatch) => return Err(SubdlError::NoMatch),
                Err(error) => {
                    last_error = Some(error);
                    continue;
                }
            };
        if let Some(error) = remember_rate_limited_response(api_key, &response) {
            return Err(error);
        }
        if matches!(response.status().as_u16(), 401 | 403) {
            return Err(SubdlError::InvalidKey);
        }
        if !response.status().is_success() {
            if response.status().is_server_error() {
                last_error = Some(SubdlError::Offline);
            }
            continue;
        }
        let body = match read_limited(response, MAX_API_BYTES).await {
            Ok(body) => body,
            Err(error) => {
                last_error = Some(error);
                continue;
            }
        };
        if cancelled() {
            return Err(SubdlError::NoMatch);
        }
        let parsed: ApiResponse = match serde_json::from_slice(&body) {
            Ok(parsed) => parsed,
            Err(_) => {
                last_error = Some(SubdlError::NoMatch);
                continue;
            }
        };
        if !parsed.status || parsed.results.is_empty() || parsed.subtitles.is_empty() {
            continue;
        }
        let trusted_id = plan.imdb_id.is_some();
        if !result_matches_query(&parsed.results, query, &names, trusted_id) {
            continue;
        }
        let candidates = score_candidates(&parsed.subtitles, query, &names);
        if candidates.is_empty() {
            continue;
        }
        saw_candidates = true;
        if let Some(download) = try_download_candidates(
            api_key,
            &candidates,
            query,
            &cancelled,
            &mut tried_downloads,
        )
        .await?
        {
            return Ok(download);
        }
        if tried_downloads.len() >= MAX_TOTAL_DOWNLOAD_ATTEMPTS {
            break;
        }
    }

    if !saw_candidates && let Some(SubdlError::Offline) = last_error {
        return Err(SubdlError::Offline);
    }
    if saw_candidates {
        Err(SubdlError::InvalidArchive)
    } else {
        Err(SubdlError::NoMatch)
    }
}

async fn try_download_candidates<F>(
    api_key: &str,
    candidates: &[Candidate],
    query: &SubdlQuery,
    cancelled: &F,
    tried_downloads: &mut HashSet<String>,
) -> Result<Option<SubdlDownload>, SubdlError>
where
    F: Fn() -> bool,
{
    let mut best: Option<SubdlDownload> = None;
    for candidate in candidates.iter().take(MAX_DOWNLOAD_CANDIDATES) {
        if cancelled() {
            return Err(SubdlError::NoMatch);
        }
        if tried_downloads.len() >= MAX_TOTAL_DOWNLOAD_ATTEMPTS {
            break;
        }
        let Some(path) = sanitize_subdl_path(&candidate.url) else {
            continue;
        };
        if !tried_downloads.insert(path.clone()) {
            continue;
        }
        if rate_limit_remaining_for(api_key).is_some() {
            return Err(SubdlError::RateLimited);
        }
        // The download host authorizes API-key downloads through the query
        // parameter. The key is re-attached here only to the fixed provider
        // host; response-supplied query strings are always discarded.
        let download_url = format!("https://{SUBDL_DOWNLOAD_HOST}{path}?api_key={api_key}");
        let Ok(parsed_url) = url::Url::parse(&download_url) else {
            continue;
        };
        let response =
            match send_get_with_retries(http_client()?, &parsed_url, DOWNLOAD_TIMEOUT, cancelled)
                .await
            {
                Ok(response) => response,
                Err(SubdlError::NoMatch) => return Err(SubdlError::NoMatch),
                Err(SubdlError::Offline) => return Err(SubdlError::Offline),
                Err(_) => continue,
            };
        if let Some(error) = remember_rate_limited_response(api_key, &response) {
            return Err(error);
        }
        if matches!(response.status().as_u16(), 401 | 403) {
            return Err(SubdlError::InvalidKey);
        }
        if !response.status().is_success() {
            continue;
        }
        let raw = match read_limited(response, MAX_SUBTITLE_DOWNLOAD_BYTES).await {
            Ok(raw) => raw,
            Err(SubdlError::Offline) => return Err(SubdlError::Offline),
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
    Ok(best)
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

fn title_keys_match(left: &str, right: &str) -> bool {
    if left.is_empty() || right.is_empty() {
        return false;
    }
    if left == right {
        return true;
    }
    if left.len() < 4 || right.len() < 4 {
        return false;
    }
    let (shorter, longer) = if left.len() <= right.len() {
        (left, right)
    } else {
        (right, left)
    };
    longer.contains(shorter) && longer.len() - shorter.len() <= 6
}

fn year_compatible(query_year: u32, row_year: u32) -> bool {
    query_year == 0 || row_year == 0 || (i64::from(row_year) - i64::from(query_year)).abs() <= 1
}

fn result_matches_query(
    results: &[ApiResult],
    query: &SubdlQuery,
    names: &[String],
    trusted_id: bool,
) -> bool {
    let wanted_names: Vec<String> = names
        .iter()
        .map(|name| normalize_key(name))
        .filter(|key| !key.is_empty())
        .collect();
    let mut matching = 0usize;
    let mut first_matches = false;
    for (index, row) in results.iter().enumerate() {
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
        let year_ok = year_compatible(query.year, row_year);
        let name_ok = trusted_id
            || [&row.name, &row.original_name, &row.title]
                .into_iter()
                .flatten()
                .map(|name| normalize_key(name))
                .any(|name| {
                    wanted_names
                        .iter()
                        .any(|wanted| title_keys_match(wanted, &name))
                });
        if year_ok && name_ok {
            matching += 1;
            if index == 0 {
                first_matches = true;
            }
        }
    }
    if matching == 0 {
        return false;
    }
    // If the caller provided a year or an IMDb id, one matching row is enough
    // even when SubDL returns duplicate TV/movie rows. Without those anchors,
    // require the first result to match so unrelated fan-out results stay out.
    query.year > 0 || trusted_id || results.len() <= 1 || matching == 1 || first_matches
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
            && !year_compatible(query.year, year)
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
    if !is_arabic_language(fields.language) {
        return;
    }
    let Some(path) = sanitize_subdl_path(fields.url) else {
        return;
    };
    let mut episode_bonus = 0i32;
    if query.media_type != "movie" {
        if fields.release_name.is_empty() && fields.name.is_empty() {
            return;
        }
        let text = format!("{} {}", fields.name, fields.release_name).replace('_', " ");
        let metadata = candidate_episode_metadata(fields, &text);
        if let Some(season) = metadata.season
            && season != query.season
        {
            return;
        }
        if metadata.season.is_none() {
            episode_bonus -= 8;
        } else {
            episode_bonus += 3;
        }
        if query.episode > 0 {
            let episode_ok = match (metadata.episode_start, metadata.episode_end) {
                (Some(start), Some(end)) if end > start => {
                    query.episode >= start && query.episode <= end
                }
                (Some(start), _) => start == query.episode,
                _ => metadata.full_season,
            };
            if !episode_ok {
                return;
            }
            if metadata.episode_start == Some(query.episode) {
                episode_bonus += 10;
            } else if metadata.episode_start.is_some() {
                episode_bonus += 4;
            } else if metadata.full_season {
                episode_bonus -= 8;
            }
        } else if metadata.full_season {
            episode_bonus += 2;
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
    let mut score = episode_bonus;
    let compact_title_text = normalize_key(&text);
    if wanted_names
        .iter()
        .any(|name| name.len() >= 3 && compact_title_text.contains(name))
    {
        score += 8;
    }
    let release_source = release_kind(&text);
    if let (Some(source), Some(wanted)) = (release_source, query_source_kind(query)) {
        score += if source == wanted { 35 } else { -45 };
    }
    if query.group.len() >= 2 && lower.contains(&query.group.to_lowercase()) {
        score += 20;
    }
    if let (Some(candidate_res), Some(wanted_res)) = (
        resolution_from_name(&text),
        resolution_from_name(&query.source_name),
    ) {
        score += if candidate_res == wanted_res { 6 } else { -3 };
    }
    if let Some(candidate_fps) = value_f32(&fields.fps)
        && candidate_fps > 0.0
        && query.fps > 0.0
    {
        score += if (candidate_fps - query.fps).abs() < 0.08 {
            12
        } else {
            -18
        };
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
    let candidate = Candidate {
        url: path,
        name: fields.name.to_owned(),
        score,
    };
    match by_url.get(&candidate.url) {
        Some(existing) if existing.score >= candidate.score => {}
        _ => {
            let url = candidate.url.clone();
            by_url.insert(url, candidate);
        }
    }
}

fn is_arabic_language(language: &str) -> bool {
    let lowered = language.trim().to_ascii_lowercase();
    matches!(lowered.as_str(), "" | "ar" | "ara" | "arabic")
        || lowered.contains("arab")
        || contains_arabic(language)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct EpisodeMetadata {
    season: Option<u32>,
    episode_start: Option<u32>,
    episode_end: Option<u32>,
    full_season: bool,
}

fn parse_episode_info_from_text(text: &str) -> EpisodeMetadata {
    let normalized = text.replace('_', " ");
    let lower = normalized.to_ascii_lowercase();
    let full_season = lower.contains("complete")
        || lower.contains("full season")
        || lower.contains("full-season")
        || lower.contains("season pack");
    if let Some(caps) = regex_sxxexx_range().captures(&normalized) {
        let season = caps.get(1).and_then(|m| m.as_str().parse::<u32>().ok());
        let start = caps.get(2).and_then(|m| m.as_str().parse::<u32>().ok());
        let end = caps
            .get(4)
            .and_then(|m| m.as_str().parse::<u32>().ok())
            .or(start);
        if start.is_some() {
            return EpisodeMetadata {
                season,
                episode_start: start,
                episode_end: end,
                full_season,
            };
        }
    }
    if let Some(caps) = regex_x_episode().captures(&normalized) {
        let season = caps.get(1).and_then(|m| m.as_str().parse::<u32>().ok());
        let start = caps.get(2).and_then(|m| m.as_str().parse::<u32>().ok());
        if start.is_some() {
            return EpisodeMetadata {
                season,
                episode_start: start,
                episode_end: start,
                full_season,
            };
        }
    }
    let mut season = regex_season()
        .captures(&normalized)
        .and_then(|caps| caps.get(1))
        .and_then(|m| m.as_str().parse::<u32>().ok());
    let mut episode_start = None;
    if let Some(caps) = regex_episode().captures(&normalized) {
        if let Some(value) = caps.get(1).and_then(|m| m.as_str().parse::<u32>().ok()) {
            season.get_or_insert(value);
        }
        episode_start = caps.get(2).and_then(|m| m.as_str().parse::<u32>().ok());
    }
    if episode_start.is_none()
        && let Some(caps) = regex_dash_episode().captures(&normalized)
        && let Some(value) = caps.get(1).and_then(|m| m.as_str().parse::<u32>().ok())
        && value < 1900
    {
        episode_start = Some(value);
    }
    EpisodeMetadata {
        season,
        episode_start,
        episode_end: episode_start,
        full_season,
    }
}

fn candidate_episode_metadata(fields: &CandidateFields<'_>, text: &str) -> EpisodeMetadata {
    let parsed = parse_episode_info_from_text(text);
    let season = value_u32(&fields.season).or(parsed.season);
    let explicit_episode = value_u32(&fields.episode).filter(|value| *value > 0);
    let from = value_u32(&fields.episode_from).filter(|value| *value > 0);
    let meta_end = value_u32(&fields.episode_end).filter(|value| *value > 0);
    let (episode_start, episode_end) = if let Some(episode) = explicit_episode {
        let range_end = if parsed.season == season && parsed.episode_start == Some(episode) {
            parsed.episode_end
        } else {
            None
        };
        (Some(episode), meta_end.or(range_end))
    } else if let Some(start) = from {
        (Some(start), Some(meta_end.unwrap_or(start)))
    } else {
        (parsed.episode_start, parsed.episode_end.or(meta_end))
    };
    EpisodeMetadata {
        season,
        episode_start,
        episode_end,
        full_season: fields.full_season || parsed.full_season,
    }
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
        let info = parse_episode_info_from_text(&combined);
        if let Some(start) = info.episode_start {
            let end = info.episode_end.unwrap_or(start);
            if query.episode > 0 && !(query.episode >= start && query.episode <= end) {
                return false;
            }
        } else if query.episode > 0 {
            let mut explicit_episodes = Vec::new();
            for cap in regex_episode().captures_iter(&combined) {
                let season = cap.get(1).and_then(|m| m.as_str().parse::<u32>().ok());
                if season.is_some_and(|season| season != query.season) {
                    return false;
                }
                if let Some(episode) = cap.get(2).and_then(|m| m.as_str().parse::<u32>().ok()) {
                    explicit_episodes.push(episode);
                }
            }
            if !explicit_episodes.is_empty() && !explicit_episodes.contains(&query.episode) {
                return false;
            }
        }
        let stem = name.trim();
        if let Some(cap) = regex_trailing_episode().captures(stem) {
            let episode = cap
                .get(1)
                .and_then(|m| m.as_str().parse::<u32>().ok())
                .unwrap_or(0);
            if episode > 0 && episode < 1900 && query.episode > 0 && episode != query.episode {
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
fn regex_sxxexx_range() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\bs(\d{1,2})[ ._-]*e(\d{1,4})(?:\s*[-~]\s*(?:s(\d{1,2})[ ._-]*)?e?(\d{1,4})(?:[^0-9A-Za-z]|$))?")
            .expect("sxxexx range regex")
    })
}
fn regex_x_episode() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\b(\d{1,2})x(\d{1,4})\b").expect("x episode regex"))
}
fn regex_dash_episode() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|\s-\s)0*(\d{1,4})(?:v\d+)?\s*(?:\.[a-z0-9]{2,4})*$")
            .expect("dash episode regex")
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
    } else if [
        "web-dl",
        "webdl",
        "webrip",
        "web rip",
        "crunchyroll",
        "hdtv",
        "amzn",
        "nf",
        "dsnp",
        "hmax",
        "atvp",
        "hulu",
    ]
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

pub(crate) fn resolution_from_name(name: &str) -> Option<&'static str> {
    let lower = name.to_ascii_lowercase();
    if lower.contains("2160p") || lower.contains("4k") {
        Some("2160p")
    } else if lower.contains("1080p") || lower.contains("1080i") {
        Some("1080p")
    } else if lower.contains("720p") {
        Some("720p")
    } else if lower.contains("576p") {
        Some("576p")
    } else if lower.contains("480p") {
        Some("480p")
    } else {
        None
    }
}

fn strip_media_extension(name: &str) -> &str {
    static RE: OnceLock<Regex> = OnceLock::new();
    let regex = RE.get_or_init(|| {
        Regex::new(r"(?i)\.(?:mkv|mp4|avi|mov|wmv|webm|m4v|ts|m2ts|srt|ass|ssa|vtt)$")
            .expect("media extension regex")
    });
    regex.find(name).map(|m| &name[..m.start()]).unwrap_or(name)
}

fn has_release_marker(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "480p", "576p", "720p", "1080p", "1080i", "2160p", "4k", "web", "bluray", "blu-ray",
        "brrip", "bdrip", "hdtv", "x264", "x265", "h264", "h265", "hevc", "remux", "dvdrip",
        "amzn", "nf", "dsnp", "hmax", "atvp", "hulu",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
        || regex_year_like().is_match(&lower)
}

fn regex_year_like() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?:^|[ ._(\[-])(?:19|20)\d{2}(?:$|[ ._)\]-])").expect("year regex")
    })
}

pub(crate) fn release_group_from_name(name: &str) -> String {
    static LEADING: OnceLock<Regex> = OnceLock::new();
    let trimmed = name.trim();
    let leading = LEADING.get_or_init(|| Regex::new(r"^\[([^\]]{2,32})\]").expect("group regex"));
    if let Some(caps) = leading.captures(trimmed) {
        return caps
            .get(1)
            .map(|m| m.as_str().to_owned())
            .unwrap_or_default();
    }
    let stem = strip_media_extension(trimmed);
    if let Some((prefix, group)) = stem.rsplit_once('-') {
        let group = group.trim();
        let lower = group.to_ascii_lowercase();
        let plausible = (2..=32).contains(&group.len())
            && group.chars().all(|character| {
                character.is_ascii_alphanumeric() || matches!(character, '_' | '.')
            })
            && !matches!(
                lower.as_str(),
                "dl" | "web"
                    | "rip"
                    | "ray"
                    | "x264"
                    | "x265"
                    | "h264"
                    | "h265"
                    | "hevc"
                    | "10bit"
                    | "ar"
                    | "ara"
                    | "arabic"
                    | "srt"
                    | "ass"
                    | "vtt"
                    | "mp4"
                    | "mkv"
            )
            && prefix.chars().last().is_some_and(|character| {
                character.is_alphanumeric() || matches!(character, ')' | ']')
            })
            && has_release_marker(prefix);
        if plausible {
            return group.to_owned();
        }
    }
    String::new()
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
            let matches_episode = archive_entry_matches_episode(&internal_name, query);
            entries.push((file_name, bytes, matches_episode));
        }
        for (_, bytes, matches_episode) in &entries {
            if !matches_episode {
                continue;
            }
            consider(bytes);
        }
    } else if raw.len() <= MAX_ARCHIVE_ENTRY_BYTES {
        consider(&raw);
    }
    best
}

fn archive_entry_matches_episode(internal_name: &str, query: &SubdlQuery) -> bool {
    if query.media_type == "movie" || query.episode == 0 {
        return true;
    }
    let info = parse_episode_info_from_text(internal_name);
    if let Some(season) = info.season
        && season != query.season
    {
        return false;
    }
    if let Some(start) = info.episode_start {
        let end = info.episode_end.unwrap_or(start);
        return query.episode >= start && query.episode <= end;
    }
    if regex_episode_in_name(&query.episode).is_match(internal_name) {
        return true;
    }
    // If the filename carries no episode marker at all, let content selection
    // decide; if it carries another explicit episode number, reject above.
    let lower = internal_name.to_ascii_lowercase();
    !regex_episode().is_match(&lower) && !regex_dash_episode().is_match(&lower)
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

    #[test]
    fn retry_after_headers_are_parsed_and_clamped() {
        let mut headers = reqwest::header::HeaderMap::new();
        assert_eq!(
            retry_after_seconds(&headers),
            DEFAULT_RATE_LIMIT_COOLDOWN_SECS
        );
        headers.insert(
            reqwest::header::RETRY_AFTER,
            "90".parse().expect("valid header"),
        );
        assert_eq!(retry_after_seconds(&headers), 90);
        headers.insert(
            reqwest::header::RETRY_AFTER,
            "1".parse().expect("valid header"),
        );
        assert_eq!(retry_after_seconds(&headers), MIN_RATE_LIMIT_COOLDOWN_SECS);
        headers.insert(
            reqwest::header::RETRY_AFTER,
            "9999".parse().expect("valid header"),
        );
        assert_eq!(retry_after_seconds(&headers), MAX_RATE_LIMIT_COOLDOWN_SECS);
    }

    #[test]
    fn retry_delays_back_off_and_stay_bounded() {
        for attempt in 0..4 {
            let delay = retry_delay(attempt).as_millis() as u64;
            let base = 300u64 * (1u64 << attempt);
            assert!(delay >= base, "attempt {attempt} delayed {delay}ms");
            assert!(
                delay <= base + 150,
                "attempt {attempt} delayed too long: {delay}ms"
            );
        }
    }

    #[test]
    fn search_plans_try_imdb_then_bounded_aliases() {
        let query = SubdlQuery {
            title: "Attack on Titan".to_owned(),
            aliases: vec![
                "Shingeki no Kyojin".to_owned(),
                "進撃の巨人".to_owned(),
                "AoT".to_owned(),
            ],
            imdb_id: Some("tt2560140".to_owned()),
            ..SubdlQuery::default()
        };
        let names = query_names(&query);
        let plans = search_plans(&query, &names);
        assert_eq!(
            plans.first().and_then(|plan| plan.imdb_id.as_deref()),
            Some("tt2560140")
        );
        assert!(plans.len() <= MAX_SEARCH_PLANS);
        assert!(plans.iter().skip(1).all(|plan| plan.film_name.is_some()));

        let invalid_id = SubdlQuery {
            imdb_id: Some("not-an-imdb-id".to_owned()),
            ..query
        };
        let plans = search_plans(&invalid_id, &names);
        assert!(plans.iter().all(|plan| plan.imdb_id.is_none()));
    }

    #[test]
    fn result_matching_tolerates_year_offsets_and_trusted_imdb_ids() {
        let query = SubdlQuery {
            title: "Dune".to_owned(),
            media_type: "movie".to_owned(),
            year: 2021,
            ..SubdlQuery::default()
        };
        let names = vec!["Dune".to_owned()];
        let row = |name: &str, year: u32| ApiResult {
            name: Some(name.to_owned()),
            year: Some(Value::from(year)),
            media_type: Some("movie".to_owned()),
            ..ApiResult::default()
        };
        assert!(result_matches_query(
            &[row("Dune", 2020)],
            &query,
            &names,
            false
        ));
        assert!(!result_matches_query(
            &[row("Dune", 1984)],
            &query,
            &names,
            false
        ));
        assert!(result_matches_query(
            &[row("Different Localized Title", 2021)],
            &query,
            &names,
            true
        ));
        assert!(!result_matches_query(
            &[row("Dune: Part Two", 2024)],
            &query,
            &names,
            false
        ));
    }

    #[test]
    fn candidate_scoring_accepts_name_only_episode_ranges_and_full_seasons() {
        let query = SubdlQuery {
            title: "Test Show".to_owned(),
            media_type: "tv".to_owned(),
            year: 2024,
            season: 2,
            episode: 5,
            source_name: "Test.Show.S02E05.1080p.WEB-DL".to_owned(),
            source_kind: "web".to_owned(),
            ..SubdlQuery::default()
        };
        let names = vec!["Test Show".to_owned()];
        let pack = |name: &str, url: &str| ApiPack {
            name: Some(name.to_owned()),
            language: Some("Arabic".to_owned()),
            url: Some(url.to_owned()),
            ..ApiPack::default()
        };
        let packs = vec![
            pack("Test.Show.S02E05.WEB-DL.ar.srt", "/subtitle/a/ar.srt"),
            pack("Test.Show.S02E06.WEB-DL.ar.srt", "/subtitle/b/ar.srt"),
            pack("Test.Show.S02E01-E08.WEB-DL.ar.srt", "/subtitle/c/ar.srt"),
            ApiPack {
                name: Some("Test Show Season 2 Complete".to_owned()),
                language: Some("Arabic".to_owned()),
                url: Some("/subtitle/d/ar.zip".to_owned()),
                full_season: Some(Value::from(true)),
                ..ApiPack::default()
            },
        ];
        let urls: Vec<String> = score_candidates(&packs, &query, &names)
            .into_iter()
            .map(|candidate| candidate.url)
            .collect();
        assert!(urls.contains(&"/subtitle/a/ar.srt".to_owned()));
        assert!(urls.contains(&"/subtitle/c/ar.srt".to_owned()));
        assert!(urls.contains(&"/subtitle/d/ar.zip".to_owned()));
        assert!(!urls.contains(&"/subtitle/b/ar.srt".to_owned()));
    }

    #[test]
    fn episode_metadata_parses_ranges_and_season_packs() {
        let info = parse_episode_info_from_text("Show.S01E01-E12.WEB-DL");
        assert_eq!(info.season, Some(1));
        assert_eq!(info.episode_start, Some(1));
        assert_eq!(info.episode_end, Some(12));

        let info = parse_episode_info_from_text("Show 2x05");
        assert_eq!(info.season, Some(2));
        assert_eq!(info.episode_start, Some(5));

        let info = parse_episode_info_from_text("Show Season 3 Complete");
        assert_eq!(info.season, Some(3));
        assert!(info.full_season);
        assert_eq!(info.episode_start, None);
    }

    #[test]
    fn archive_entries_reject_conflicting_episodes() {
        let query = SubdlQuery {
            media_type: "tv".to_owned(),
            season: 2,
            episode: 5,
            ..SubdlQuery::default()
        };
        assert!(archive_entry_matches_episode("show.s02e05.ar.srt", &query));
        assert!(archive_entry_matches_episode("Show - 05.ar.srt", &query));
        assert!(!archive_entry_matches_episode("show.s02e06.ar.srt", &query));
        assert!(!archive_entry_matches_episode("show.s03e05.ar.srt", &query));
        assert!(archive_entry_matches_episode("arabic.srt", &query));
    }

    #[test]
    fn extracts_release_groups_without_false_positives() {
        assert_eq!(
            release_group_from_name("[SubsPlease] Show - 05 (1080p)"),
            "SubsPlease"
        );
        assert_eq!(
            release_group_from_name("Show.S02E05.1080p.WEB-DL-RARBG.mkv"),
            "RARBG"
        );
        assert_eq!(release_group_from_name("Show.S02E05.1080p.WEB-DL"), "");
        assert_eq!(release_group_from_name("Spider-Man"), "");
        assert_eq!(
            resolution_from_name("Movie.2024.1080p.WEB-DL"),
            Some("1080p")
        );
    }
}
