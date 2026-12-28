use std::{sync::OnceLock, time::Duration};

use playback_mpv::PlaybackState;

const MIN_CHAPTER_DURATION_SECS: f64 = 10.0;
const MAX_INTRO_CHAPTER_DURATION_SECS: f64 = 240.0;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SkipSegmentKind {
    Intro,
    Recap,
    Credits,
    Outro,
    Preview,
}

impl SkipSegmentKind {
    pub fn button_state(self) -> SkipButtonState {
        match self {
            Self::Intro => SkipButtonState::Intro,
            Self::Recap => SkipButtonState::Recap,
            Self::Credits => SkipButtonState::Credits,
            Self::Outro => SkipButtonState::Outro,
            Self::Preview => SkipButtonState::Preview,
        }
    }

    pub fn from_tidb_type(segment_type: &str) -> Option<Self> {
        match segment_type {
            "intro" => Some(Self::Intro),
            "recap" => Some(Self::Recap),
            "credits" => Some(Self::Credits),
            "outro" => Some(Self::Outro),
            "preview" => Some(Self::Preview),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SkipSource {
    TheIntroDb,
    AniSkip,
    EmbeddedChapter,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SkipSegment {
    pub kind: SkipSegmentKind,
    pub start_secs: f64,
    pub end_secs: f64,
    pub source: SkipSource,
}

impl SkipSegment {
    pub fn from_tidb(segment: &crate::theintrodb::TidbSegment) -> Option<Self> {
        let kind = SkipSegmentKind::from_tidb_type(segment.segment_type.as_str())?;
        (segment.end_secs > segment.start_secs).then_some(Self {
            kind,
            start_secs: segment.start_secs,
            end_secs: segment.end_secs,
            source: SkipSource::TheIntroDb,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SkipButtonState {
    Hidden,
    Intro,
    Recap,
    Credits,
    Outro,
    Preview,
    SilenceScanning,
}

impl SkipButtonState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Hidden => "",
            Self::Intro => "Skip Intro",
            Self::Recap => "Skip Recap",
            Self::Credits => "Skip Credits",
            Self::Outro => "Skip Outro",
            Self::Preview => "Skip Preview",
            Self::SilenceScanning => "Cancel Skip",
        }
    }

    pub fn is_visible(self) -> bool {
        self != Self::Hidden
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum SkipAction {
    None,
    SeekTo {
        end_secs: f64,
        kind: SkipSegmentKind,
        source: SkipSource,
    },
    ToggleSilenceSkip,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedSkip {
    pub button: SkipButtonState,
    pub action: SkipAction,
}

impl ResolvedSkip {
    pub const HIDDEN: Self = Self {
        button: SkipButtonState::Hidden,
        action: SkipAction::None,
    };
}

/// Checks whether `lower` matches an anime OP/ED token pattern such as:
/// `op`, `op1`, `op 1`, `op01`, `op (tv size)`, `ncop`, `ed`, `ed1`, `ed 1`,
/// `ed01`, `nced`, without matching unrelated words like `open`, `drop`, `stop`,
/// `edited`, `red`, or `episode 1`.
fn matches_anime_marker(lower: &str, short: &str, nc_short: &str) -> bool {
    let stripped = lower
        .split(['(', '['])
        .next()
        .unwrap_or(lower)
        .trim_end_matches(|ch: char| ch.is_ascii_punctuation() || ch.is_whitespace());
    if stripped == short || stripped == nc_short {
        return true;
    }
    if let Some(rest) = stripped.strip_prefix(short) {
        let rest = rest.trim_start_matches([' ', '-', '_']);
        return !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) && rest.len() <= 2;
    }
    false
}

pub fn classify_chapter_kind(title: &str) -> Option<SkipSegmentKind> {
    let lower = title.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return None;
    }
    if lower.contains("recap") || lower.contains("previously") {
        Some(SkipSegmentKind::Recap)
    } else if lower.contains("intro")
        || lower.contains("opening")
        || matches_anime_marker(&lower, "op", "ncop")
    {
        Some(SkipSegmentKind::Intro)
    } else if lower.contains("outro") {
        Some(SkipSegmentKind::Outro)
    } else if lower.contains("credit")
        || lower.contains("ending")
        || matches_anime_marker(&lower, "ed", "nced")
    {
        Some(SkipSegmentKind::Credits)
    } else if lower.contains("preview") {
        Some(SkipSegmentKind::Preview)
    } else {
        None
    }
}

pub fn is_valid_chapter_duration(kind: SkipSegmentKind, start_secs: f64, end_secs: f64) -> bool {
    if !start_secs.is_finite() || !end_secs.is_finite() {
        return false;
    }
    let duration = end_secs - start_secs;
    if duration < MIN_CHAPTER_DURATION_SECS {
        return false;
    }
    if matches!(
        kind,
        SkipSegmentKind::Intro | SkipSegmentKind::Recap | SkipSegmentKind::Preview
    ) && duration > MAX_INTRO_CHAPTER_DURATION_SECS
    {
        return false;
    }
    true
}

pub fn active_embedded_chapter(
    state: &PlaybackState,
    show_intro: bool,
    show_recap: bool,
    show_credits: bool,
    show_preview: bool,
) -> Option<SkipSegment> {
    state
        .chapters
        .iter()
        .find(|chapter| state.time >= chapter.start && state.time < chapter.end)
        .and_then(|chapter| {
            let kind = classify_chapter_kind(&chapter.title)?;
            let enabled = match kind {
                SkipSegmentKind::Intro => show_intro,
                SkipSegmentKind::Recap => show_recap,
                SkipSegmentKind::Credits | SkipSegmentKind::Outro => show_credits,
                SkipSegmentKind::Preview => show_preview,
            };
            if !enabled || !is_valid_chapter_duration(kind, chapter.start, chapter.end) {
                return None;
            }
            Some(SkipSegment {
                kind,
                start_secs: chapter.start,
                end_secs: chapter.end,
                source: SkipSource::EmbeddedChapter,
            })
        })
}

fn find_active_segment(time: f64, segments: &[SkipSegment]) -> Option<&SkipSegment> {
    segments
        .iter()
        .find(|segment| time >= segment.start_secs && time < segment.end_secs)
}

/// Single source of truth used by both the player skip-button UI projection and
/// the skip action handler (button click / `Tab` hotkey).
///
/// Priority: TheIntroDB → AniSkip → EmbeddedChapter → SilenceFallback (opt-in).
#[expect(
    clippy::too_many_arguments,
    reason = "pure decision function combining independent visibility flags and candidate sources"
)]
pub fn resolve_active_skip(
    loaded: bool,
    time: f64,
    tidb_segments: &[crate::theintrodb::TidbSegment],
    aniskip_segments: &[SkipSegment],
    state: &PlaybackState,
    show_intro: bool,
    show_recap: bool,
    show_credits: bool,
    show_preview: bool,
    silence_fallback_enabled: bool,
    silence_scanning: bool,
) -> ResolvedSkip {
    if !loaded {
        return ResolvedSkip::HIDDEN;
    }
    if silence_scanning {
        return ResolvedSkip {
            button: SkipButtonState::SilenceScanning,
            action: SkipAction::ToggleSilenceSkip,
        };
    }

    let enabled = |kind: SkipSegmentKind| match kind {
        SkipSegmentKind::Intro => show_intro,
        SkipSegmentKind::Recap => show_recap,
        SkipSegmentKind::Credits | SkipSegmentKind::Outro => show_credits,
        SkipSegmentKind::Preview => show_preview,
    };

    if let Some(tidb) = crate::theintrodb::check_active_segment(time, tidb_segments)
        .and_then(SkipSegment::from_tidb)
        .filter(|segment| enabled(segment.kind))
    {
        return ResolvedSkip {
            button: tidb.kind.button_state(),
            action: SkipAction::SeekTo {
                end_secs: tidb.end_secs,
                kind: tidb.kind,
                source: SkipSource::TheIntroDb,
            },
        };
    }

    if let Some(aniskip) =
        find_active_segment(time, aniskip_segments).filter(|segment| enabled(segment.kind))
    {
        return ResolvedSkip {
            button: aniskip.kind.button_state(),
            action: SkipAction::SeekTo {
                end_secs: aniskip.end_secs,
                kind: aniskip.kind,
                source: SkipSource::AniSkip,
            },
        };
    }

    if let Some(chapter) =
        active_embedded_chapter(state, show_intro, show_recap, show_credits, show_preview)
    {
        return ResolvedSkip {
            button: chapter.kind.button_state(),
            action: SkipAction::SeekTo {
                end_secs: chapter.end_secs,
                kind: chapter.kind,
                source: SkipSource::EmbeddedChapter,
            },
        };
    }

    if silence_fallback_enabled {
        // Keep the UI clean during normal playback (matching stremio-community-v5):
        // no permanent pill button is shown, while pressing Tab starts silence skip.
        return ResolvedSkip {
            button: SkipButtonState::Hidden,
            action: SkipAction::ToggleSilenceSkip,
        };
    }

    ResolvedSkip::HIDDEN
}

pub fn extract_direct_mal_id(source_id: &str) -> Option<u32> {
    source_id
        .strip_prefix("mal:")
        .or_else(|| source_id.strip_prefix("myanimelist:"))
        .and_then(|value| value.parse::<u32>().ok())
}

pub fn extract_anilist_id(source_id: &str) -> Option<u32> {
    source_id
        .strip_prefix("anilist:")
        .and_then(|value| value.parse::<u32>().ok())
}

fn http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(8))
            .timeout(Duration::from_secs(15))
            .build()
            .unwrap_or_default()
    })
}

#[derive(serde::Deserialize)]
struct AniListResponse {
    data: Option<AniListData>,
}

#[derive(serde::Deserialize)]
struct AniListData {
    #[serde(rename = "Media")]
    media: Option<AniListMedia>,
}

#[derive(serde::Deserialize)]
struct AniListMedia {
    #[serde(rename = "idMal")]
    id_mal: Option<u32>,
}

#[derive(serde::Deserialize)]
struct AniSkipResponse {
    found: bool,
    #[serde(default)]
    results: Vec<AniSkipResult>,
}

#[derive(serde::Deserialize)]
struct AniSkipResult {
    interval: AniSkipInterval,
    #[serde(rename = "skipType")]
    skip_type: String,
}

#[derive(serde::Deserialize)]
struct AniSkipInterval {
    #[serde(rename = "startTime")]
    start_time: f64,
    #[serde(rename = "endTime")]
    end_time: f64,
}

async fn resolve_mal_id_from_anilist(anilist_id: u32) -> Option<u32> {
    let body = serde_json::json!({
        "query": "query ($id: Int) { Media(id: $id, type: ANIME) { idMal } }",
        "variables": { "id": anilist_id }
    });
    let resp = http_client()
        .post("https://graphql.anilist.co")
        .json(&body)
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?;
    let decoded = resp.json::<AniListResponse>().await.ok()?;
    decoded.data?.media?.id_mal
}

fn map_aniskip_type(skip_type: &str) -> Option<SkipSegmentKind> {
    match skip_type {
        "op" | "mixed-op" => Some(SkipSegmentKind::Intro),
        "ed" | "mixed-ed" => Some(SkipSegmentKind::Credits),
        "recap" => Some(SkipSegmentKind::Recap),
        _ => None,
    }
}

pub fn fetch_aniskip_segments(
    runtime_handle: &tokio::runtime::Handle,
    source_id: String,
    episode: u32,
    duration_secs: i64,
    on_complete: impl FnOnce(Vec<SkipSegment>) + Send + 'static,
) -> Option<tokio::task::JoinHandle<()>> {
    let direct_mal = extract_direct_mal_id(&source_id);
    let anilist_id = extract_anilist_id(&source_id);
    if direct_mal.is_none() && anilist_id.is_none() {
        return None;
    }

    Some(runtime_handle.spawn(async move {
        let mal_id = match direct_mal {
            Some(id) => Some(id),
            None => match anilist_id {
                Some(id) => resolve_mal_id_from_anilist(id).await,
                None => None,
            },
        };
        let Some(mal_id) = mal_id else {
            on_complete(Vec::new());
            return;
        };
        let segments = request_aniskip(mal_id, episode, duration_secs)
            .await
            .unwrap_or_else(|error| {
                tracing::debug!(%error, mal_id, episode, "AniSkip request failed");
                Vec::new()
            });
        on_complete(segments);
    }))
}

async fn request_aniskip(
    mal_id: u32,
    episode: u32,
    duration_secs: i64,
) -> anyhow::Result<Vec<SkipSegment>> {
    let mut url = url::Url::parse(&format!(
        "https://api.aniskip.com/v2/skip-times/{mal_id}/{episode}"
    ))?;
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("types", "op");
        query.append_pair("types", "mixed-op");
        query.append_pair("types", "ed");
        query.append_pair("types", "mixed-ed");
        query.append_pair("types", "recap");
        if duration_secs > 0 {
            query.append_pair("episodeLength", &duration_secs.to_string());
        }
    }

    let response = http_client()
        .get(url)
        .send()
        .await?
        .error_for_status()?
        .json::<AniSkipResponse>()
        .await?;
    if !response.found {
        return Ok(Vec::new());
    }
    Ok(response
        .results
        .into_iter()
        .filter_map(|item| {
            let kind = map_aniskip_type(&item.skip_type)?;
            (item.interval.end_time > item.interval.start_time).then_some(SkipSegment {
                kind,
                start_secs: item.interval.start_time,
                end_secs: item.interval.end_time,
                source: SkipSource::AniSkip,
            })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use playback_mpv::Chapter;

    fn state_with_chapter(title: &str, start: f64, end: f64, time: f64) -> PlaybackState {
        PlaybackState {
            loaded: true,
            time,
            duration: 1440.0,
            chapters: std::sync::Arc::from([Chapter {
                index: 0,
                title: title.to_owned(),
                start,
                end,
            }]),
            ..PlaybackState::default()
        }
    }

    #[test]
    fn anime_op_and_ed_markers_match_cleanly_without_false_positives() {
        for op in [
            "OP",
            "op",
            "  OP  ",
            "OP1",
            "OP 1",
            "OP01",
            "OP (TV Size)",
            "NCOP",
        ] {
            assert_eq!(
                classify_chapter_kind(op),
                Some(SkipSegmentKind::Intro),
                "expected {op:?} to match Intro"
            );
        }
        for ed in ["ED", "ed", "ED1", "ED 1", "ED01", "ED (TV Size)", "NCED"] {
            assert_eq!(
                classify_chapter_kind(ed),
                Some(SkipSegmentKind::Credits),
                "expected {ed:?} to match Credits"
            );
        }
        for non_match in [
            "Open Door",
            "Drop",
            "Stop",
            "Top",
            "Operation",
            "Edited",
            "Red",
            "Edge",
            "Bed",
            "Episode 1",
            "OPQRST",
            "EDGAR",
        ] {
            assert_eq!(
                classify_chapter_kind(non_match),
                None,
                "expected {non_match:?} NOT to match OP/ED"
            );
        }
    }

    #[test]
    fn chapter_duration_guard_rejects_noise_and_full_episodes() {
        assert!(!is_valid_chapter_duration(SkipSegmentKind::Intro, 0.0, 5.0));
        assert!(!is_valid_chapter_duration(
            SkipSegmentKind::Intro,
            0.0,
            600.0
        ));
        assert!(is_valid_chapter_duration(SkipSegmentKind::Intro, 0.0, 90.0));
        assert!(is_valid_chapter_duration(
            SkipSegmentKind::Credits,
            1200.0,
            1500.0
        ));
        assert!(!is_valid_chapter_duration(
            SkipSegmentKind::Credits,
            1200.0,
            1204.0
        ));
    }

    #[test]
    fn resolve_active_skip_follows_priority_order() {
        let state = state_with_chapter("OP", 60.0, 150.0, 75.0);
        let tidb = [crate::theintrodb::TidbSegment {
            segment_type: "intro".to_owned(),
            start_secs: 60.0,
            end_secs: 145.0,
        }];
        let aniskip = [SkipSegment {
            kind: SkipSegmentKind::Intro,
            start_secs: 60.0,
            end_secs: 148.0,
            source: SkipSource::AniSkip,
        }];

        // TheIntroDB wins
        let r1 = resolve_active_skip(
            true, 75.0, &tidb, &aniskip, &state, true, true, true, true, true, false,
        );
        assert_eq!(
            r1.action,
            SkipAction::SeekTo {
                end_secs: 145.0,
                kind: SkipSegmentKind::Intro,
                source: SkipSource::TheIntroDb
            }
        );

        // AniSkip wins over chapter when TheIntroDB is absent
        let r2 = resolve_active_skip(
            true,
            75.0,
            &[],
            &aniskip,
            &state,
            true,
            true,
            true,
            true,
            true,
            false,
        );
        assert_eq!(
            r2.action,
            SkipAction::SeekTo {
                end_secs: 148.0,
                kind: SkipSegmentKind::Intro,
                source: SkipSource::AniSkip
            }
        );

        // Embedded chapter wins over silence fallback
        let r3 = resolve_active_skip(
            true,
            75.0,
            &[],
            &[],
            &state,
            true,
            true,
            true,
            true,
            true,
            false,
        );
        assert_eq!(
            r3.action,
            SkipAction::SeekTo {
                end_secs: 150.0,
                kind: SkipSegmentKind::Intro,
                source: SkipSource::EmbeddedChapter
            }
        );

        // Silence fallback appears only when enabled and no other source matches
        let no_chapter = state_with_chapter("Part A", 0.0, 500.0, 75.0);
        let r4 = resolve_active_skip(
            true,
            75.0,
            &[],
            &[],
            &no_chapter,
            true,
            true,
            true,
            true,
            true,
            false,
        );
        assert_eq!(r4.button, SkipButtonState::Hidden);
        assert_eq!(r4.action, SkipAction::ToggleSilenceSkip);

        let r5 = resolve_active_skip(
            true,
            75.0,
            &[],
            &[],
            &no_chapter,
            true,
            true,
            true,
            true,
            false,
            false,
        );
        assert_eq!(r5, ResolvedSkip::HIDDEN);

        // Active scanning always exposes Cancel Skip
        let r6 = resolve_active_skip(
            true,
            75.0,
            &[],
            &[],
            &no_chapter,
            true,
            true,
            true,
            true,
            true,
            true,
        );
        assert_eq!(r6.button, SkipButtonState::SilenceScanning);
        assert_eq!(r6.action, SkipAction::ToggleSilenceSkip);
    }

    #[test]
    fn extracts_mal_and_anilist_ids() {
        assert_eq!(extract_direct_mal_id("mal:5114"), Some(5114));
        assert_eq!(extract_direct_mal_id("myanimelist:1"), Some(1));
        assert_eq!(extract_direct_mal_id("tt0903747"), None);
        assert_eq!(extract_anilist_id("anilist:16498"), Some(16498));
        assert_eq!(extract_anilist_id("mal:5114"), None);
    }
}
