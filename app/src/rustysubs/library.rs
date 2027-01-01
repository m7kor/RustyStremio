use std::{
    collections::HashMap,
    fs,
    io::{Cursor, Read},
    path::{Path, PathBuf},
    sync::OnceLock,
    time::{SystemTime, UNIX_EPOCH},
};

use regex::Regex;
use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

use super::formats::inspect_subtitle_bytes;

const MAX_SCAN_FILES: usize = 4000;
const MAX_SCAN_ENTRIES: usize = 250_000;
const MAX_SCAN_DEPTH: usize = 8;
const INDEX_STALE_AFTER_SECS: i64 = 6 * 60 * 60;
pub(crate) const MAX_LOCAL_SUBTITLE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_LOCAL_ARCHIVE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_ARCHIVE_MEMBERS: usize = 200;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct LocalSubtitle {
    pub(crate) path: String,
    pub(crate) title: String,
    pub(crate) title_key: String,
    pub(crate) year: u32,
    pub(crate) season: u32,
    pub(crate) episode: u32,
    pub(crate) has_episode: bool,
    pub(crate) format: String,
    pub(crate) cues: usize,
    pub(crate) arabic_ratio: f32,
    pub(crate) score: i32,
    pub(crate) source_name: String,
    #[serde(default)]
    pub(crate) file_size: u64,
    #[serde(default)]
    pub(crate) file_modified_secs: i64,
    #[serde(default)]
    pub(crate) archive_path: Option<String>,
    #[serde(default)]
    pub(crate) archive_size: u64,
    #[serde(default)]
    pub(crate) archive_modified_secs: i64,
    #[serde(default)]
    pub(crate) content_hash: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct LocalIndex {
    pub(crate) roots: Vec<String>,
    pub(crate) scanned_at: i64,
    pub(crate) items: Vec<LocalSubtitle>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct MediaQuery {
    pub(crate) title: String,
    pub(crate) aliases: Vec<String>,
    pub(crate) year: u32,
    pub(crate) season: u32,
    pub(crate) episode: u32,
    pub(crate) is_series: bool,
    pub(crate) source_name: String,
}

#[derive(Clone, Debug)]
pub(crate) struct LocalMatch {
    pub(crate) subtitle: LocalSubtitle,
    pub(crate) score: i32,
}

pub(crate) fn normalize_title_key(value: &str) -> String {
    let trimmed = value.trim();
    let article_stripped = trimmed
        .get(..4)
        .filter(|prefix| prefix.eq_ignore_ascii_case("the "))
        .map(|_| &trimmed[4..])
        .unwrap_or(trimmed);
    article_stripped
        .chars()
        .filter_map(|character| {
            let lowered = character.to_lowercase().next().unwrap_or(character);
            let normalized = normalize_arabic_letter(lowered);
            normalized.is_alphanumeric().then_some(normalized)
        })
        .collect()
}

fn normalize_arabic_letter(character: char) -> char {
    match character {
        '\u{0640}' | '\u{064B}'..='\u{065F}' | '\u{0670}' => '\0',
        '\u{0623}' | '\u{0625}' | '\u{0622}' | '\u{0671}' => '\u{0627}',
        '\u{0649}' => '\u{064A}',
        '\u{0629}' => '\u{0647}',
        _ => character,
    }
}

fn normalize_spaces(value: &str) -> String {
    value
        .replace(['_', '.'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn strip_brackets(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut depth = 0i32;
    for character in value.chars() {
        match character {
            '[' | '(' | '{' => depth += 1,
            ']' | ')' | '}' => depth = (depth - 1).max(0),
            _ if depth == 0 => out.push(character),
            _ => {}
        }
    }
    out
}

fn regex_season_episode() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\bS(?:eason)?\s*0*(\d{1,2})[\s._-]*E(?:p(?:isode)?)?\s*0*(\d{1,4})\b")
            .expect("season episode regex")
    })
}
fn regex_x_episode() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\b(\d{1,2})x(\d{1,3})\b").expect("x episode regex"))
}
fn regex_season() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\b(?:season|s)[\s._-]*0*(\d{1,2})\b").expect("season regex"))
}
fn regex_episode() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b(?:episode|ep|e)[\s._-]*0*(\d{1,4})\b").expect("episode regex")
    })
}
fn regex_trailing_episode() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|\s)-\s*0*(\d{1,4})(?:\s*v\d+)?\s*$").expect("trailing episode regex")
    })
}
fn regex_year() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[\s._(\[-])((?:19|20)\d{2})(?:$|[\s._)\]])").expect("year regex")
    })
}
fn regex_leading_number() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*\d{1,4}\s*$").expect("number regex"))
}
fn regex_language_suffix() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\s*[-_. ]+(?:ar|ara|arabic|العربية|عربي|عربية)\s*$")
            .expect("language suffix regex")
    })
}

struct ParsedName {
    title: String,
    year: u32,
    season: u32,
    episode: u32,
    has_episode: bool,
}

fn parse_identity(stem: &str, parent_names: &[String], origin_name: &str) -> Option<ParsedName> {
    // Keep brackets during identity parsing so "(2010)", "[Group]" and
    // "Season 1" metadata remain available for the parsers below. Title
    // cleanup strips decorations only after identity has been extracted.
    let cleaned_stem = normalize_spaces(stem);
    let parent_joined = parent_names.join(" ");
    let combined = format!("{parent_joined} {cleaned_stem}");
    let mut season = 0u32;
    let mut episode = 0u32;
    let mut has_episode = false;
    if let Some(caps) = regex_season_episode().captures(&combined) {
        season = caps
            .get(1)
            .and_then(|m| m.as_str().parse().ok())
            .unwrap_or(0);
        episode = caps
            .get(2)
            .and_then(|m| m.as_str().parse().ok())
            .unwrap_or(0);
        has_episode = episode > 0;
    } else if let Some(caps) = regex_x_episode().captures(&combined) {
        season = caps
            .get(1)
            .and_then(|m| m.as_str().parse().ok())
            .unwrap_or(0);
        episode = caps
            .get(2)
            .and_then(|m| m.as_str().parse().ok())
            .unwrap_or(0);
        has_episode = episode > 0;
    }
    if season == 0 {
        for name in parent_names.iter().chain(std::iter::once(&cleaned_stem)) {
            if let Some(caps) = regex_season().captures(name) {
                season = caps
                    .get(1)
                    .and_then(|m| m.as_str().parse().ok())
                    .unwrap_or(0);
                if season > 0 {
                    break;
                }
            }
        }
    }
    if episode == 0 || !has_episode {
        if let Some(caps) = regex_episode().captures(&cleaned_stem) {
            episode = caps
                .get(1)
                .and_then(|m| m.as_str().parse().ok())
                .unwrap_or(0);
            has_episode = episode > 0;
        } else if let Some(caps) = regex_trailing_episode().captures(&cleaned_stem) {
            episode = caps
                .get(1)
                .and_then(|m| m.as_str().parse().ok())
                .unwrap_or(0);
            has_episode = episode > 0 && episode < 1900;
        } else if regex_leading_number().is_match(&cleaned_stem) && season > 0 {
            episode = cleaned_stem.trim().parse().unwrap_or(0);
            has_episode = episode > 0;
        }
    }
    let raw_title = clean_title(&cleaned_stem);
    let origin_key = normalize_title_key(origin_name);
    let parent_title = parent_names
        .iter()
        .rev()
        .map(|name| clean_title(&normalize_spaces(name)))
        .find(|name| {
            let key = normalize_title_key(name);
            key.len() >= 2
                && key != origin_key
                && !matches!(
                    key.as_str(),
                    "movies"
                        | "movie"
                        | "series"
                        | "shows"
                        | "show"
                        | "subs"
                        | "sub"
                        | "subtitles"
                        | "subtitle"
                        | "arabic"
                        | "english"
                        | "season"
                        | "episodes"
                        | "episode"
                        | "downloads"
                        | "download"
                        | "users"
                        | "temp"
                        | "data"
                )
        });
    let title = if raw_title.is_empty()
        || regex_leading_number().is_match(&raw_title)
        || (!has_episode && raw_title.len() < 2)
    {
        parent_title.unwrap_or_else(|| clean_title(&normalize_spaces(&strip_brackets(origin_name))))
    } else {
        raw_title
    };
    if title.is_empty() {
        return None;
    }
    let mut year = 0u32;
    // Prefer the year embedded in the subtitle/media filename, then fall back
    // to the containing folder names (e.g. "Show (2020)/Season 1").
    let mut year_candidates = vec![cleaned_stem.clone()];
    year_candidates.extend(parent_names.iter().rev().cloned());
    for candidate in year_candidates {
        if let Some(caps) = regex_year().captures(&candidate)
            && let Some(value) = caps.get(1).and_then(|m| m.as_str().parse().ok())
        {
            year = value;
            break;
        }
    }
    Some(ParsedName {
        title,
        year,
        season,
        episode,
        has_episode,
    })
}

fn clean_title(value: &str) -> String {
    let mut text = value.trim().to_owned();
    while text.starts_with('[') {
        if let Some(end) = text.find(']') {
            text = text[end + 1..].trim_start().to_owned();
        } else {
            break;
        }
    }
    text = regex_language_suffix().replace(&text, "").into_owned();
    let episode_marker = regex_season_episode()
        .captures(&text)
        .and_then(|caps| caps.get(0).map(|m| m.start()))
        .or_else(|| {
            regex_x_episode()
                .captures(&text)
                .and_then(|caps| caps.get(0).map(|m| m.start()))
        })
        .or_else(|| {
            regex_episode()
                .captures(&text)
                .and_then(|caps| caps.get(0).map(|m| m.start()))
        })
        .or_else(|| {
            regex_trailing_episode()
                .captures(&text)
                .and_then(|caps| caps.get(0).map(|m| m.start()))
        })
        .or_else(|| {
            // Standalone season markers ("Show Season 2", "Season 1") are not
            // part of the title.
            regex_season()
                .captures(&text)
                .and_then(|caps| caps.get(0).map(|m| m.start()))
        });
    if let Some(index) = episode_marker {
        text.truncate(index);
    }
    for marker in [
        " bluray", " blu-ray", " web-dl", " webdl", " webrip", " web rip", " 720p", " 1080p",
        " 2160p", " 480p", " x264", " x265", " hevc", " 10bit", " hdtv", " dvdrip", " bdrip",
    ] {
        if let Some(index) = text.to_ascii_lowercase().find(marker) {
            text.truncate(index);
        }
    }
    if let Some(range) = regex_year()
        .captures(&text)
        .and_then(|caps| caps.get(1).map(|m| m.range()))
    {
        // Keep the year out of the title key; it is parsed separately.
        text.replace_range(range, " ");
    }
    regex_language_suffix()
        .replace(
            text.trim_matches(|character: char| {
                character.is_whitespace()
                    || matches!(character, '-' | '_' | '.' | '(' | ')' | '[' | ']')
            }),
            "",
        )
        .trim()
        .to_owned()
}

fn file_modified_secs(metadata: &fs::Metadata) -> i64 {
    metadata
        .modified()
        .ok()
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_default()
}

fn inspect_local_file(path: &Path) -> Option<LocalSubtitle> {
    let metadata = fs::metadata(path).ok()?;
    if metadata.len() == 0 || metadata.len() > MAX_LOCAL_SUBTITLE_BYTES {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    let installed = inspect_subtitle_bytes(&bytes).ok()?;
    let stats = &installed.stats;
    if stats.cues < 2 || stats.arabic_cues == 0 {
        return None;
    }
    let content_hash = blake3::hash(&bytes).to_hex().to_string();
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let parent_names: Vec<String> = path
        .parent()
        .map(|parent| {
            parent
                .components()
                .filter_map(|component| component.as_os_str().to_str().map(ToOwned::to_owned))
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .take(3)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect()
        })
        .unwrap_or_default();
    let origin_name = path
        .parent()
        .and_then(|parent| parent.file_name())
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_owned();
    let parsed = parse_identity(stem, &parent_names, &origin_name)?;
    let title_key = normalize_title_key(&parsed.title);
    if title_key.is_empty() {
        return None;
    }
    let score = (stats.cues.min(800) as f32 * 0.06).min(36.0)
        + ((stats.span_secs.min(7200.0) / 180.0) as f32).min(25.0)
        + stats.arabic_ratio() * 35.0
        + if installed.format == "ass" || installed.format == "ssa" {
            8.0
        } else {
            0.0
        }
        - stats.bad_cues as f32 * 2.0;
    Some(LocalSubtitle {
        path: path.to_string_lossy().into_owned(),
        title: parsed.title,
        title_key,
        year: parsed.year,
        season: parsed.season,
        episode: parsed.episode,
        has_episode: parsed.has_episode,
        format: installed.format,
        cues: stats.cues,
        arabic_ratio: stats.arabic_ratio(),
        score: score.round().max(0.0) as i32,
        source_name: stem.to_owned(),
        file_size: metadata.len(),
        file_modified_secs: file_modified_secs(&metadata),
        archive_path: None,
        archive_size: 0,
        archive_modified_secs: 0,
        content_hash,
    })
}

fn archive_member_path(
    cache_root: &Path,
    archive: &Path,
    index: usize,
    ext: &str,
    bytes: &[u8],
) -> PathBuf {
    let mut hasher = blake3::Hasher::new();
    hasher.update(archive.to_string_lossy().as_bytes());
    hasher.update(&(index as u64).to_le_bytes());
    hasher.update(bytes);
    let digest = hasher.finalize();
    cache_root
        .join("extracted")
        .join(format!("{}.{ext}", &digest.to_hex()[..20]))
}

fn scan_archive(
    archive_path: &Path,
    cache_root: &Path,
    previous_by_archive: &HashMap<String, Vec<LocalSubtitle>>,
    items: &mut Vec<LocalSubtitle>,
) {
    let Ok(metadata) = fs::metadata(archive_path) else {
        return;
    };
    if metadata.len() == 0 || metadata.len() > MAX_LOCAL_ARCHIVE_BYTES {
        return;
    }
    let archive_key = archive_path.to_string_lossy().into_owned();
    let archive_size = metadata.len();
    let archive_modified_secs = file_modified_secs(&metadata);
    if let Some(previous) = previous_by_archive.get(&archive_key)
        && !previous.is_empty()
        && previous.iter().all(|item| {
            !item.content_hash.is_empty()
                && item.archive_size == archive_size
                && item.archive_modified_secs == archive_modified_secs
                && Path::new(&item.path).is_file()
        })
    {
        items.extend(previous.iter().cloned());
        return;
    }
    let Ok(bytes) = fs::read(archive_path) else {
        return;
    };
    let Ok(mut archive) = zip::ZipArchive::new(Cursor::new(bytes)) else {
        return;
    };
    let archive_stem = archive_path
        .file_stem()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_owned();
    let archive_parent = archive_path
        .parent()
        .map(|parent| {
            parent
                .components()
                .filter_map(|component| component.as_os_str().to_str().map(ToOwned::to_owned))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let mut extracted = 0usize;
    for index in 0..archive.len().min(MAX_ARCHIVE_MEMBERS) {
        let Ok(mut entry) = archive.by_index(index) else {
            continue;
        };
        if entry.is_symlink() || !entry.is_file() || entry.size() > 3 * 1024 * 1024 {
            continue;
        }
        let Some(member_path) = entry.enclosed_name() else {
            continue;
        };
        let Some(ext) = member_path.extension().and_then(|ext| ext.to_str()) else {
            continue;
        };
        let ext_lower = ext.to_ascii_lowercase();
        if !matches!(ext_lower.as_str(), "ass" | "ssa" | "srt" | "vtt") {
            continue;
        }
        let mut member_bytes = Vec::new();
        if std::io::Read::take(&mut entry, 3 * 1024 * 1024 + 1)
            .read_to_end(&mut member_bytes)
            .is_err()
            || member_bytes.len() > 3 * 1024 * 1024
        {
            continue;
        }
        let inspected = match inspect_subtitle_bytes(&member_bytes) {
            Ok(inspected) => inspected,
            Err(_) => continue,
        };
        if inspected.stats.cues < 2 || inspected.stats.arabic_cues == 0 {
            continue;
        }
        let content_hash = blake3::hash(&member_bytes).to_hex().to_string();
        let member_name = member_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_owned();
        let member_stem = member_path
            .file_stem()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        let mut parents: Vec<String> = archive_parent.clone();
        let member_parents: Vec<String> = member_path
            .parent()
            .map(|parent| {
                parent
                    .components()
                    .filter_map(|component| component.as_os_str().to_str().map(ToOwned::to_owned))
                    .take(2)
                    .collect()
            })
            .unwrap_or_default();
        parents.extend(member_parents);
        let parsed = parse_identity(member_stem, &parents, &archive_stem);
        let Some(parsed) = parsed else {
            continue;
        };
        let title_key = normalize_title_key(&parsed.title);
        if title_key.is_empty() {
            continue;
        }
        let target =
            archive_member_path(cache_root, archive_path, index, &ext_lower, &member_bytes);
        if !target.exists() {
            if let Some(parent) = target.parent() {
                let _ = fs::create_dir_all(parent);
            }
            if fs::write(&target, &member_bytes).is_err() {
                continue;
            }
        }
        let stats = &inspected.stats;
        let score = (stats.cues.min(800) as f32 * 0.06).min(36.0)
            + ((stats.span_secs.min(7200.0) / 180.0) as f32).min(25.0)
            + stats.arabic_ratio() * 35.0
            + if inspected.format == "ass" || inspected.format == "ssa" {
                8.0
            } else {
                0.0
            }
            - stats.bad_cues as f32 * 2.0;
        let _ = member_name;
        items.push(LocalSubtitle {
            path: target.to_string_lossy().into_owned(),
            title: parsed.title,
            title_key,
            year: parsed.year,
            season: parsed.season,
            episode: parsed.episode,
            has_episode: parsed.has_episode,
            format: inspected.format,
            cues: stats.cues,
            arabic_ratio: stats.arabic_ratio(),
            score: score.round().max(0.0) as i32,
            source_name: format!("{archive_stem} > {}", member_path.to_string_lossy()),
            file_size: member_bytes.len() as u64,
            file_modified_secs: 0,
            archive_path: Some(archive_key.clone()),
            archive_size,
            archive_modified_secs,
            content_hash,
        });
        extracted += 1;
        if extracted >= 100 {
            break;
        }
    }
}

fn gc_extracted_cache(cache_root: &Path, index: &LocalIndex) {
    let referenced: std::collections::HashSet<&str> = index
        .items
        .iter()
        .filter(|item| item.archive_path.is_some())
        .map(|item| item.path.as_str())
        .collect();
    let directory = cache_root.join("extracted");
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let keep = path
            .to_str()
            .is_some_and(|candidate| referenced.contains(candidate));
        if !keep {
            let _ = fs::remove_file(path);
        }
    }
}

fn preferred_duplicate(candidate: &LocalSubtitle, existing: &LocalSubtitle) -> bool {
    let candidate_direct = candidate.archive_path.is_none();
    let existing_direct = existing.archive_path.is_none();
    if candidate_direct != existing_direct {
        return candidate_direct;
    }
    if candidate.score != existing.score {
        return candidate.score > existing.score;
    }
    candidate.path.to_lowercase() < existing.path.to_lowercase()
}

pub(crate) fn scan_roots_with_previous(
    roots: &[String],
    cache_root: &Path,
    previous: Option<&LocalIndex>,
) -> LocalIndex {
    let previous_by_path: HashMap<&str, &LocalSubtitle> = previous
        .map(|index| {
            index
                .items
                .iter()
                .filter(|item| item.archive_path.is_none())
                .map(|item| (item.path.as_str(), item))
                .collect()
        })
        .unwrap_or_default();
    let previous_by_archive: HashMap<String, Vec<LocalSubtitle>> = {
        let mut map: HashMap<String, Vec<LocalSubtitle>> = HashMap::new();
        if let Some(index) = previous {
            for item in &index.items {
                if let Some(archive) = item.archive_path.as_ref() {
                    map.entry(archive.clone()).or_default().push(item.clone());
                }
            }
        }
        map
    };
    let mut items = Vec::new();
    let mut seen_entries = 0usize;
    let mut candidate_files = 0usize;
    'roots: for root in roots {
        let root_path = Path::new(root);
        if !root_path.is_dir() {
            continue;
        }
        for entry in WalkDir::new(root_path)
            .max_depth(MAX_SCAN_DEPTH)
            .follow_links(false)
            .into_iter()
            .filter_map(Result::ok)
        {
            if !entry.file_type().is_file() {
                continue;
            }
            seen_entries += 1;
            if seen_entries > MAX_SCAN_ENTRIES {
                break 'roots;
            }
            let path = entry.path();
            let ext = path
                .extension()
                .and_then(|ext| ext.to_str())
                .unwrap_or_default()
                .to_ascii_lowercase();
            let is_subtitle = matches!(ext.as_str(), "srt" | "ass" | "ssa" | "vtt");
            if !is_subtitle && ext != "zip" {
                continue;
            }
            candidate_files += 1;
            if candidate_files > MAX_SCAN_FILES {
                break 'roots;
            }
            if is_subtitle {
                let path_text = path.to_string_lossy();
                let reused = previous_by_path.get(path_text.as_ref()).and_then(|cached| {
                    let metadata = fs::metadata(path).ok()?;
                    (cached.cues > 0
                        && !cached.content_hash.is_empty()
                        && cached.file_size == metadata.len()
                        && cached.file_modified_secs == file_modified_secs(&metadata))
                    .then(|| (*cached).clone())
                });
                if let Some(item) = reused {
                    items.push(item);
                } else if let Some(item) = inspect_local_file(path) {
                    items.push(item);
                }
            } else {
                scan_archive(path, cache_root, &previous_by_archive, &mut items);
            }
        }
    }
    // Deduplicate by normalized path while preserving the best-scored duplicate.
    let mut by_path: HashMap<String, LocalSubtitle> = HashMap::new();
    for item in items {
        by_path
            .entry(item.path.clone())
            .and_modify(|existing| {
                if item.score > existing.score {
                    *existing = item.clone();
                }
            })
            .or_insert(item);
    }
    // Identical subtitle bytes (for example a sidecar mirrored inside a ZIP
    // pack) are collapsed to one canonical entry so rankings and the UI list
    // are not flooded with duplicates.
    let mut by_hash: HashMap<String, LocalSubtitle> = HashMap::new();
    let mut hashed_out = Vec::new();
    for item in by_path.into_values() {
        if item.content_hash.is_empty() {
            hashed_out.push(item);
            continue;
        }
        match by_hash.entry(item.content_hash.clone()) {
            std::collections::hash_map::Entry::Vacant(slot) => {
                slot.insert(item);
            }
            std::collections::hash_map::Entry::Occupied(mut slot) => {
                if preferred_duplicate(&item, slot.get()) {
                    slot.insert(item);
                }
            }
        }
    }
    hashed_out.extend(by_hash.into_values());
    let mut items: Vec<LocalSubtitle> = hashed_out;
    items.sort_by(|left, right| {
        right
            .score
            .cmp(&left.score)
            .then_with(|| left.path.to_lowercase().cmp(&right.path.to_lowercase()))
    });
    let index = LocalIndex {
        roots: roots.to_vec(),
        scanned_at: unix_now(),
        items,
    };
    gc_extracted_cache(cache_root, &index);
    index
}

pub(crate) fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_default()
}

pub(crate) fn index_path(data_root: &Path) -> PathBuf {
    data_root.join("library-index.json")
}

fn index_backup_path(path: &Path) -> PathBuf {
    path.with_extension("json.bak")
}

pub(crate) fn load_index(data_root: &Path) -> Option<LocalIndex> {
    let path = index_path(data_root);
    for candidate in [&path, &index_backup_path(&path)] {
        let Ok(raw) = fs::read_to_string(candidate) else {
            continue;
        };
        if let Ok(index) = serde_json::from_str::<LocalIndex>(&raw) {
            return Some(index);
        }
    }
    None
}

pub(crate) fn save_index(data_root: &Path, index: &LocalIndex) -> Result<(), String> {
    let path = index_path(data_root);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let serialized = serde_json::to_vec(index).map_err(|error| error.to_string())?;
    let temporary = path.with_extension(format!("json.tmp-{}", uuid::Uuid::new_v4()));
    fs::write(&temporary, serialized).map_err(|error| error.to_string())?;
    let backup = index_backup_path(&path);
    if path.exists() {
        let _ = fs::remove_file(&backup);
        if fs::rename(&path, &backup).is_err() {
            let _ = fs::remove_file(&temporary);
            return Err("could not rotate previous library index".to_owned());
        }
    }
    if let Err(error) = fs::rename(&temporary, &path) {
        let _ = fs::rename(&backup, &path);
        let _ = fs::remove_file(&temporary);
        return Err(error.to_string());
    }
    let _ = fs::remove_file(&backup);
    Ok(())
}

pub(crate) fn index_is_stale(index: &LocalIndex, roots: &[String]) -> bool {
    index.roots != roots || unix_now().saturating_sub(index.scanned_at) > INDEX_STALE_AFTER_SECS
}

fn title_matches(query: &MediaQuery, item: &LocalSubtitle) -> Option<i32> {
    let mut keys = vec![normalize_title_key(&query.title)];
    keys.extend(query.aliases.iter().map(|alias| normalize_title_key(alias)));
    keys.retain(|key| key.len() >= 2);
    let item_key = &item.title_key;
    let mut best = 0;
    for key in keys {
        if key == *item_key {
            best = best.max(100);
        } else if key.len() >= 5
            && item_key.len() >= 5
            && (key.contains(item_key.as_str()) || item_key.contains(key.as_str()))
        {
            let shorter = key.len().min(item_key.len());
            let longer = key.len().max(item_key.len());
            if longer - shorter <= 4 {
                best = best.max(82);
            }
        }
    }
    (best > 0).then_some(best)
}

pub(crate) fn best_local_match(index: &LocalIndex, query: &MediaQuery) -> Option<LocalMatch> {
    let source_kind = super::subdl::source_kind_from_name(&query.source_name);
    let group = super::subdl::release_group_from_name(&query.source_name);
    let query_resolution = super::subdl::resolution_from_name(&query.source_name);
    let mut best: Option<LocalMatch> = None;
    for item in &index.items {
        let Some(title_score) = title_matches(query, item) else {
            continue;
        };
        if query.is_series {
            if item.season != query.season || item.episode != query.episode || !item.has_episode {
                continue;
            }
        } else if item.has_episode || item.season != 0 {
            continue;
        }
        if query.year > 0 && item.year > 0 {
            let year_diff = (i64::from(item.year) - i64::from(query.year)).abs();
            if year_diff > 1 {
                continue;
            }
        }
        if item.cues < 12 || item.arabic_ratio < 0.25 {
            continue;
        }
        let mut score = title_score + item.score;
        if query.year > 0 && item.year == 0 {
            score -= 4;
        }
        if let Some(kind) = source_kind {
            match super::subdl::source_kind_from_name(&item.source_name) {
                Some(item_kind) if item_kind == kind => score += 14,
                Some(_) => score -= 8,
                None => {}
            }
        }
        if !group.is_empty()
            && item
                .source_name
                .to_ascii_lowercase()
                .contains(&group.to_ascii_lowercase())
        {
            score += 15;
        }
        if let (Some(wanted), Some(item_resolution)) = (
            query_resolution,
            super::subdl::resolution_from_name(&item.source_name),
        ) {
            score += if wanted == item_resolution { 6 } else { -2 };
        }
        let candidate = LocalMatch {
            subtitle: item.clone(),
            score,
        };
        let better = match best.as_ref() {
            None => true,
            Some(current) => {
                candidate.score > current.score
                    || (candidate.score == current.score
                        && candidate.subtitle.path < current.subtitle.path)
            }
        };
        if better {
            best = Some(candidate);
        }
    }
    best
}

fn safe_component(value: &str) -> String {
    let mut text: String = value
        .chars()
        .map(|character| match character {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' | '\0'..='\u{1f}' => ' ',
            _ => character,
        })
        .collect();
    text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    text = text.trim_matches([' ', '.']).to_owned();
    if text.chars().count() > 80 {
        text = text.chars().take(80).collect();
        text = text
            .trim_end_matches(|character: char| character == ' ' || character == '.')
            .to_owned();
    }
    if text.is_empty() || text == "." || text == ".." {
        return String::new();
    }
    let upper = text.to_ascii_uppercase();
    if matches!(
        upper.split('.').next().unwrap_or_default(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    ) {
        return String::new();
    }
    text
}

/// Saves a downloaded subtitle into the configured library folder using a
/// predictable series/movie structure. Existing files are never overwritten.
pub(crate) fn save_download_to_library(
    library_root: &Path,
    query: &MediaQuery,
    bytes: &[u8],
    format: &str,
) -> Option<PathBuf> {
    let title = safe_component(&query.title);
    if title.is_empty() {
        return None;
    }
    let base = library_root.join(if query.is_series { "Shows" } else { "Movies" });
    let (folder, file_stem) = if query.is_series {
        let show = if query.year > 0 {
            format!("{title} ({})", query.year)
        } else {
            title.clone()
        };
        let season = base.join(show).join(format!("Season {:02}", query.season));
        let file_stem = format!("{} S{:02}E{:02} ar", title, query.season, query.episode);
        (season, file_stem)
    } else {
        let movie = if query.year > 0 {
            format!("{title} ({})", query.year)
        } else {
            title.clone()
        };
        (base.join(&movie), format!("{movie} ar"))
    };
    let ext = match format {
        "ass" | "ssa" | "vtt" => format,
        _ => "srt",
    };
    let metadata = fs::metadata(library_root).ok()?;
    if !metadata.is_dir() {
        return None;
    }
    fs::create_dir_all(&folder).ok()?;
    for suffix in 1..=99 {
        let name = if suffix == 1 {
            format!("{file_stem}.{ext}")
        } else {
            format!("{file_stem} ({suffix}).{ext}")
        };
        let destination = folder.join(name);
        if destination.is_file() {
            if fs::metadata(&destination)
                .ok()
                .is_some_and(|metadata| metadata.len() == bytes.len() as u64)
                && fs::read(&destination).ok().as_deref() == Some(bytes)
            {
                return Some(destination);
            }
            continue;
        }
        // create_new guarantees existing subtitles are never overwritten even
        // if another process creates the same file concurrently.
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&destination)
        {
            Ok(mut file) => {
                use std::io::Write as _;
                if file.write_all(bytes).is_err() {
                    let _ = fs::remove_file(&destination);
                    return None;
                }
                return Some(destination);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_series_and_movie_names() {
        let parsed = parse_identity(
            "Breaking.Bad.S02E05.1080p.WEB-DL.ar",
            &["Breaking Bad".to_owned(), "Series".to_owned()],
            "Series",
        )
        .expect("parsed");
        assert_eq!(parsed.title, "Breaking Bad");
        assert_eq!(parsed.season, 2);
        assert_eq!(parsed.episode, 5);
        assert!(parsed.has_episode);

        let movie = parse_identity("Inception (2010) 1080p", &["Movies".to_owned()], "Movies")
            .expect("movie");
        assert_eq!(movie.title, "Inception");
        assert_eq!(movie.year, 2010);
        assert!(!movie.has_episode);

        let trailing = parse_identity(
            "Breaking Bad - 05",
            &["Breaking Bad (2008)".to_owned(), "Season 2".to_owned()],
            "Season 2",
        )
        .expect("trailing episode");
        assert_eq!(trailing.title, "Breaking Bad");
        assert_eq!(trailing.season, 2);
        assert_eq!(trailing.episode, 5);
        assert_eq!(trailing.year, 2008);
    }

    #[test]
    fn normalizes_titles_without_leading_article() {
        assert_eq!(
            normalize_title_key("The Office"),
            normalize_title_key("Office")
        );
        assert_eq!(normalize_title_key("Theater"), "theater");
        assert_eq!(normalize_title_key("Monster 2004"), "monster2004");
        assert_eq!(normalize_title_key("أحمد"), normalize_title_key("احمد"));
        assert_eq!(normalize_title_key("مدرسة"), normalize_title_key("مدرسه"));
        assert_eq!(
            normalize_title_key("العربيَّة"),
            normalize_title_key("العربيه")
        );
    }

    #[test]
    fn safe_component_handles_long_arabic_titles_without_panicking() {
        let title = "فيلم عربي طويل جداً ".repeat(20);
        let safe = safe_component(&title);
        assert!(!safe.is_empty());
        assert!(safe.chars().count() <= 80);
        assert!(!safe.contains(['/', '\\', ':']));
        assert_eq!(safe_component("CON.txt"), "");
        assert_eq!(safe_component("../../escape"), "escape");
    }

    #[test]
    fn duplicate_content_is_collapsed_preferring_direct_files() {
        let base = std::env::temp_dir().join(format!("rustysubs-dedupe-{}", uuid::Uuid::new_v4()));
        let library_root = base.join("library");
        let cache_root = base.join("cache");
        fs::create_dir_all(&library_root).expect("library dir");
        let body = {
            let mut text = String::new();
            for index in 1..=16 {
                text.push_str(&format!(
                    "{index}\n00:00:{:02},000 --> 00:00:{:02},900\nمرحبا بالعالم\n\n",
                    index * 3,
                    index * 3 + 2
                ));
            }
            text
        };
        fs::write(library_root.join("Movie.2024.ar.srt"), &body).expect("sidecar");
        let zip_path = library_root.join("pack.zip");
        let file = fs::File::create(&zip_path).expect("zip create");
        let mut zip = zip::ZipWriter::new(file);
        let options = zip::write::SimpleFileOptions::default();
        zip.start_file("Movie.2024.ar.srt", options)
            .expect("zip member");
        use std::io::Write as _;
        zip.write_all(body.as_bytes()).expect("zip write");
        zip.finish().expect("zip finish");
        let roots = vec![library_root.to_string_lossy().into_owned()];
        let index = scan_roots_with_previous(&roots, &cache_root, None);
        assert_eq!(index.items.len(), 1);
        assert_eq!(index.items[0].archive_path, None);
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn picks_matching_local_subtitle_without_crossing_episodes() {
        let index = LocalIndex {
            items: vec![
                LocalSubtitle {
                    path: "a.srt".to_owned(),
                    title: "Breaking Bad".to_owned(),
                    title_key: "breakingbad".to_owned(),
                    year: 2008,
                    season: 2,
                    episode: 4,
                    has_episode: true,
                    format: "srt".to_owned(),
                    cues: 300,
                    arabic_ratio: 0.95,
                    score: 80,
                    source_name: "Breaking.Bad.S02E04.WEB-DL".to_owned(),
                    ..LocalSubtitle::default()
                },
                LocalSubtitle {
                    path: "b.srt".to_owned(),
                    title: "Breaking Bad".to_owned(),
                    title_key: "breakingbad".to_owned(),
                    year: 2008,
                    season: 2,
                    episode: 5,
                    has_episode: true,
                    format: "srt".to_owned(),
                    cues: 320,
                    arabic_ratio: 0.98,
                    score: 84,
                    source_name: "Breaking.Bad.S02E05.WEB-DL".to_owned(),
                    ..LocalSubtitle::default()
                },
            ],
            ..LocalIndex::default()
        };
        let query = MediaQuery {
            title: "Breaking Bad".to_owned(),
            year: 2008,
            season: 2,
            episode: 5,
            is_series: true,
            source_name: "Breaking.Bad.S02E05.1080p.WEB-DL".to_owned(),
            ..MediaQuery::default()
        };
        let best = best_local_match(&index, &query).expect("local match");
        assert_eq!(best.subtitle.path, "b.srt");
        let wrong_episode = MediaQuery {
            episode: 9,
            ..query
        };
        assert!(best_local_match(&index, &wrong_episode).is_none());
    }

    #[test]
    fn incremental_scan_reuses_unchanged_files_and_refreshes_modified_ones() {
        let base = std::env::temp_dir().join(format!("rustysubs-scan-{}", uuid::Uuid::new_v4()));
        let library_root = base.join("library");
        let cache_root = base.join("cache");
        let show_dir = library_root.join("Breaking Bad (2008)").join("Season 2");
        fs::create_dir_all(&show_dir).expect("show dir");
        let subtitle_path = show_dir.join("Breaking.Bad.S02E05.ar.srt");
        let make_srt = |count: usize| -> String {
            let mut text = String::new();
            for index in 1..=count {
                let start = index * 10;
                text.push_str(&format!(
                    "{index}\n00:{:02}:{:02},000 --> 00:{:02}:{:02},900\nمرحبا بالعالم\n\n",
                    (start / 60) % 60,
                    start % 60,
                    (start / 60) % 60,
                    (start % 60) + 3
                ));
            }
            text
        };
        fs::write(&subtitle_path, make_srt(20)).expect("write subtitle");
        let roots = vec![library_root.to_string_lossy().into_owned()];
        let first = scan_roots_with_previous(&roots, &cache_root, None);
        assert_eq!(first.items.len(), 1);
        let first_item = first.items[0].clone();
        assert_eq!(first_item.cues, 20);
        assert!(first_item.file_size > 0);
        assert!(first_item.file_modified_secs > 0);

        let second = scan_roots_with_previous(&roots, &cache_root, Some(&first));
        assert_eq!(second.items.len(), 1);
        assert_eq!(second.items[0].cues, 20);
        assert_eq!(second.items[0].file_size, first_item.file_size);

        fs::write(&subtitle_path, make_srt(30)).expect("rewrite subtitle");
        let third = scan_roots_with_previous(&roots, &cache_root, Some(&second));
        assert_eq!(third.items.len(), 1);
        assert_eq!(third.items[0].cues, 30);
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn organizer_never_overwrites_and_rejects_unsafe_titles() {
        let root = std::env::temp_dir().join(format!("rustysubs-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).expect("temp dir");
        let query = MediaQuery {
            title: "Breaking Bad".to_owned(),
            year: 2008,
            season: 2,
            episode: 5,
            is_series: true,
            ..MediaQuery::default()
        };
        let first = save_download_to_library(&root, &query, b"first", "srt").expect("first saved");
        let second =
            save_download_to_library(&root, &query, b"second", "srt").expect("second saved");
        assert_ne!(first, second);
        assert_eq!(fs::read(&first).expect("first bytes"), b"first");
        assert_eq!(fs::read(&second).expect("second bytes"), b"second");
        assert!(first.to_string_lossy().contains("Shows"));
        assert!(first.to_string_lossy().contains("Season 02"));

        let traversal = MediaQuery {
            title: "../../escape".to_owned(),
            is_series: false,
            year: 0,
            ..MediaQuery::default()
        };
        let saved = save_download_to_library(&root, &traversal, b"x", "srt").expect("safe save");
        let canonical_root = fs::canonicalize(&root).expect("canonical root");
        let canonical_saved = fs::canonicalize(&saved).expect("canonical saved");
        assert!(canonical_saved.starts_with(&canonical_root));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn organizer_reuses_identical_file_and_rejects_wrong_year_series() {
        let root = std::env::temp_dir().join(format!("rustysubs-save-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&root).expect("temp dir");
        let query = MediaQuery {
            title: "فيلم عربي طويل ".repeat(12),
            year: 2024,
            is_series: false,
            ..MediaQuery::default()
        };
        let first = save_download_to_library(&root, &query, b"same", "srt").expect("first");
        let second = save_download_to_library(&root, &query, b"same", "srt").expect("second");
        assert_eq!(first, second);
        let _ = fs::remove_dir_all(&root);

        let index = LocalIndex {
            items: vec![LocalSubtitle {
                path: "old.srt".to_owned(),
                title: "Breaking Bad".to_owned(),
                title_key: "breakingbad".to_owned(),
                year: 2008,
                season: 1,
                episode: 1,
                has_episode: true,
                format: "srt".to_owned(),
                cues: 300,
                arabic_ratio: 0.95,
                score: 80,
                source_name: "Breaking.Bad.S01E01.WEB-DL".to_owned(),
                ..LocalSubtitle::default()
            }],
            ..LocalIndex::default()
        };
        let wrong_series = MediaQuery {
            title: "Breaking Bad".to_owned(),
            year: 2022,
            season: 1,
            episode: 1,
            is_series: true,
            ..MediaQuery::default()
        };
        assert!(best_local_match(&index, &wrong_series).is_none());
    }
}
