use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
};

use crate::mpv_session::{SharedPlaybackState, read_state};

const SAMPLE_PREVIEW: &str = "مرحباً بك في RustySubs";
const MAX_PREVIEW_SOURCE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_PREVIEW_CUES: usize = 20_000;
const MAX_PREVIEW_TEXT_CHARS: usize = 220;

static PLAYBACK_STATE: OnceLock<Mutex<Option<SharedPlaybackState>>> = OnceLock::new();
static CUE_CACHE: OnceLock<Mutex<Option<CueCache>>> = OnceLock::new();

#[derive(Clone, Debug)]
pub(crate) struct PreviewSnapshot {
    pub(crate) text: String,
    pub(crate) source: String,
}

#[derive(Clone, Debug)]
struct CueCache {
    source: String,
    file_size: u64,
    modified_secs: i64,
    cues: Vec<(f64, f64, String)>,
}

fn modified_secs(metadata: &fs::Metadata) -> i64 {
    metadata
        .modified()
        .ok()
        .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or_default()
}

pub(crate) fn install_playback_state(state: SharedPlaybackState) {
    let slot = PLAYBACK_STATE.get_or_init(|| Mutex::new(None));
    *slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(state);
}

fn playback_snapshot() -> Option<(Arc<playback_mpv::PlaybackState>, Option<PreviewTrack>)> {
    let slot = PLAYBACK_STATE.get()?;
    let state = {
        let guard = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.clone()?
    };
    let snapshot = {
        let guard = read_state(&state);
        Arc::clone(&guard)
    };
    let active = snapshot
        .active_subtitle_track
        .as_deref()
        .and_then(|active_id| {
            snapshot
                .subtitle_tracks
                .iter()
                .find(|track| track.id == active_id)
        })
        .map(|track| PreviewTrack {
            title: track.title.clone(),
            language: track.language.clone(),
            source_url: track.source_url.clone(),
            external: track.external,
        });
    Some((snapshot, active))
}

#[derive(Clone, Debug)]
struct PreviewTrack {
    title: Option<String>,
    language: Option<String>,
    source_url: Option<String>,
    external: bool,
}

fn local_subtitle_path(source_url: &str) -> Option<PathBuf> {
    let trimmed = source_url.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(parsed) = url::Url::parse(trimmed) {
        if parsed.scheme() == "file" {
            let path = parsed.to_file_path().ok()?;
            return path.is_file().then_some(path);
        }
        if matches!(parsed.scheme(), "http" | "https") {
            return None;
        }
    }
    let path = PathBuf::from(trimmed);
    path.is_file().then_some(path)
}

fn clean_preview_text(raw: &str) -> String {
    let mut text = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(character) = chars.next() {
        match character {
            '{' => {
                for skipped in chars.by_ref() {
                    if skipped == '}' {
                        break;
                    }
                }
            }
            '<' => {
                for skipped in chars.by_ref() {
                    if skipped == '>' {
                        break;
                    }
                }
            }
            '\\' => {
                if let Some(next) = chars.next()
                    && matches!(next, 'N' | 'n' | 'h' | '\\')
                {
                    text.push(' ');
                }
            }
            '\r' | '\n' | '\t' => text.push(' '),
            _ => text.push(character),
        }
    }
    let mut collapsed = String::with_capacity(text.len());
    for word in text.split_whitespace() {
        if !collapsed.is_empty() {
            collapsed.push(' ');
        }
        collapsed.push_str(word);
    }
    if collapsed.chars().count() > MAX_PREVIEW_TEXT_CHARS {
        let mut shortened: String = collapsed.chars().take(MAX_PREVIEW_TEXT_CHARS - 1).collect();
        shortened.push('…');
        shortened
    } else {
        collapsed
    }
}

fn cue_from_path(path: &Path, time: f64) -> Option<String> {
    let key = path.to_string_lossy().into_owned();
    let metadata = fs::metadata(path).ok()?;
    if metadata.len() == 0 || metadata.len() > MAX_PREVIEW_SOURCE_BYTES {
        return None;
    }
    let file_size = metadata.len();
    let modified = modified_secs(&metadata);
    {
        let guard = CUE_CACHE.get_or_init(|| Mutex::new(None));
        let cache = guard
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(cached) = cache.as_ref()
            && cached.source == key
            && cached.file_size == file_size
            && cached.modified_secs == modified
        {
            return choose_cue(&cached.cues, time).map(ToOwned::to_owned);
        }
    }
    let bytes = fs::read(path).ok()?;
    let inspected = crate::rustysubs::formats::inspect_subtitle_bytes(&bytes).ok()?;
    let cues: Vec<(f64, f64, String)> = crate::rustysubs::formats::cue_intervals(&inspected.text)
        .into_iter()
        .take(MAX_PREVIEW_CUES)
        .map(|(start, end, body)| (start, end, clean_preview_text(&body)))
        .filter(|(_, _, body)| !body.is_empty())
        .collect();
    let selected = choose_cue(&cues, time).map(ToOwned::to_owned);
    let guard = CUE_CACHE.get_or_init(|| Mutex::new(None));
    *guard
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(CueCache {
        source: key,
        file_size,
        modified_secs: modified,
        cues,
    });
    selected
}

fn choose_cue(cues: &[(f64, f64, String)], time: f64) -> Option<&str> {
    if cues.is_empty() {
        return None;
    }
    let time = if time.is_finite() { time.max(0.0) } else { 0.0 };
    if let Some((_, _, body)) = cues
        .iter()
        .find(|(start, end, body)| time >= *start - 0.15 && time <= *end + 0.15 && !body.is_empty())
    {
        return Some(body.as_str());
    }
    cues.iter()
        .min_by(|(left_start, left_end, _), (right_start, right_end, _)| {
            let left_distance = if time < *left_start {
                left_start - time
            } else if time > *left_end {
                time - left_end
            } else {
                0.0
            };
            let right_distance = if time < *right_start {
                right_start - time
            } else if time > *right_end {
                time - right_end
            } else {
                0.0
            };
            left_distance.total_cmp(&right_distance)
        })
        .map(|(_, _, body)| body.as_str())
}

fn track_label(track: Option<&PreviewTrack>) -> String {
    let Some(track) = track else {
        return "No active subtitle".to_owned();
    };
    if let Some(title) = track
        .title
        .as_deref()
        .map(str::trim)
        .filter(|title| !title.is_empty())
    {
        return title.to_owned();
    }
    if let Some(language) = track
        .language
        .as_deref()
        .map(str::trim)
        .filter(|language| !language.is_empty())
    {
        return language.to_ascii_uppercase();
    }
    if track.external {
        "External subtitle".to_owned()
    } else {
        "Embedded subtitle".to_owned()
    }
}

pub(crate) fn snapshot() -> PreviewSnapshot {
    let Some((state, active)) = playback_snapshot() else {
        return PreviewSnapshot {
            text: SAMPLE_PREVIEW.to_owned(),
            source: "No playback · sample preview".to_owned(),
        };
    };
    let label = track_label(active.as_ref());
    // mpv's `sub-text` is the exact line currently rendered, including
    // embedded/remote tracks and subtitle-delay/voice-sync offsets.
    let live_text = clean_preview_text(&state.subtitle_text);
    if !live_text.is_empty() {
        return PreviewSnapshot {
            text: live_text,
            source: format!("{label} · live subtitle"),
        };
    }
    let Some(track) = active.as_ref() else {
        return PreviewSnapshot {
            text: SAMPLE_PREVIEW.to_owned(),
            source: "No active subtitle · sample preview".to_owned(),
        };
    };
    if let Some(source_url) = track.source_url.as_deref()
        && let Some(path) = local_subtitle_path(source_url)
        && let Some(text) = cue_from_path(&path, state.time)
    {
        return PreviewSnapshot {
            text,
            source: format!("{label} · subtitle preview"),
        };
    }
    PreviewSnapshot {
        text: SAMPLE_PREVIEW.to_owned(),
        source: format!("{label} · sample preview"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_ass_and_html_markup_from_preview_lines() {
        assert_eq!(
            clean_preview_text("{\\an8\\b1}مرحبا\\N<b>بالعالم</b>"),
            "مرحبا بالعالم"
        );
        assert_eq!(
            clean_preview_text("  line   one\r\nline two  "),
            "line one line two"
        );
    }

    #[test]
    fn chooses_active_or_nearest_cue_and_handles_empty_lists() {
        let cues = vec![
            (1.0, 2.0, "first".to_owned()),
            (10.0, 12.0, "second".to_owned()),
        ];
        assert_eq!(choose_cue(&cues, 0.0), Some("first"));
        assert_eq!(choose_cue(&cues, 1.5), Some("first"));
        assert_eq!(choose_cue(&cues, 9.5), Some("second"));
        assert_eq!(choose_cue(&[], 3.0), None);
    }

    #[test]
    fn bounds_preview_text_length() {
        let long = "كلمة ".repeat(200);
        let cleaned = clean_preview_text(&long);
        assert!(cleaned.chars().count() <= MAX_PREVIEW_TEXT_CHARS);
    }
}
