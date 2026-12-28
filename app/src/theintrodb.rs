use std::{sync::OnceLock, time::Duration};

use anyhow::Context;

#[derive(Clone, Debug, PartialEq)]
pub struct TidbSegment {
    pub segment_type: String,
    pub start_secs: f64,
    pub end_secs: f64,
}

#[derive(serde::Deserialize)]
struct TidbResponseSegment {
    start_ms: Option<f64>,
    end_ms: Option<f64>,
}

#[derive(serde::Deserialize)]
struct TidbResponse {
    intro: Option<Vec<TidbResponseSegment>>,
    recap: Option<Vec<TidbResponseSegment>>,
    credits: Option<Vec<TidbResponseSegment>>,
    preview: Option<Vec<TidbResponseSegment>>,
}

fn client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(20))
            .build()
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "could not configure TheIntroDB HTTP client; using defaults");
                reqwest::Client::new()
            })
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "mirrors the TheIntroDB query parameters one-to-one; a request struct would be built and destructured at a single call site"
)]
pub fn fetch_segments(
    runtime_handle: &tokio::runtime::Handle,
    api_key: String,
    id_type: &'static str,
    media_id: String,
    season: Option<u32>,
    episode: Option<u32>,
    duration_secs: i64,
    on_complete: impl FnOnce(Vec<TidbSegment>) + Send + 'static,
) -> tokio::task::JoinHandle<()> {
    runtime_handle.spawn(async move {
        let segments =
            request_segments(&api_key, id_type, &media_id, season, episode, duration_secs)
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!(%error, "TheIntroDB request failed");
                    Vec::new()
                });
        on_complete(segments);
    })
}

const THEINTRODB_MEDIA_ENDPOINT: &str = "https://api.theintrodb.org/v4/media";

fn build_media_url(
    id_type: &str,
    media_id: &str,
    season: Option<u32>,
    episode: Option<u32>,
    duration_secs: i64,
) -> anyhow::Result<url::Url> {
    let mut url =
        url::Url::parse(THEINTRODB_MEDIA_ENDPOINT).context("invalid TheIntroDB endpoint")?;
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("duration_ms", &(duration_secs * 1_000).to_string());
        query.append_pair(id_type, media_id);
        if let Some(season) = season {
            query.append_pair("season", &season.to_string());
        }
        if let Some(episode) = episode {
            query.append_pair("episode", &episode.to_string());
        }
    }
    Ok(url)
}

async fn request_segments(
    api_key: &str,
    id_type: &str,
    media_id: &str,
    season: Option<u32>,
    episode: Option<u32>,
    duration_secs: i64,
) -> anyhow::Result<Vec<TidbSegment>> {
    let url = build_media_url(id_type, media_id, season, episode, duration_secs)?;

    tracing::info!(%url, "fetching TheIntroDB segments");
    let mut request = client()
        .get(url)
        .header("User-Agent", "TheIntroDB Stremio Native Client");
    if !api_key.is_empty() {
        request = request.bearer_auth(api_key);
    }
    let response = request
        .send()
        .await
        .context("could not reach TheIntroDB")?
        .error_for_status()
        .context("TheIntroDB returned an error status")?;
    let response = response
        .json::<TidbResponse>()
        .await
        .context("could not decode TheIntroDB response")?;

    let mut segments = Vec::new();
    append_segments(&mut segments, response.intro, "intro", duration_secs);
    append_segments(&mut segments, response.recap, "recap", duration_secs);
    append_segments(&mut segments, response.credits, "credits", duration_secs);
    append_segments(&mut segments, response.preview, "preview", duration_secs);
    tracing::info!(count = segments.len(), "loaded TheIntroDB segments");
    Ok(segments)
}

fn append_segments(
    segments: &mut Vec<TidbSegment>,
    source: Option<Vec<TidbResponseSegment>>,
    segment_type: &str,
    duration_secs: i64,
) {
    let Some(source) = source else {
        return;
    };
    segments.extend(source.into_iter().map(|segment| {
        TidbSegment {
            segment_type: segment_type.to_owned(),
            start_secs: segment.start_ms.unwrap_or_default() / 1_000.0,
            end_secs: segment
                .end_ms
                .map(|milliseconds| milliseconds / 1_000.0)
                .unwrap_or(duration_secs as f64),
        }
    }));
}

pub fn check_active_segment(current_time: f64, segments: &[TidbSegment]) -> Option<&TidbSegment> {
    segments
        .iter()
        .find(|segment| current_time >= segment.start_secs && current_time < segment.end_secs)
}

#[cfg(test)]
mod tests {
    use super::{TidbSegment, build_media_url, check_active_segment};

    #[test]
    fn media_url_uses_v4_endpoint_and_preserves_query_params() {
        let url =
            build_media_url("imdb_id", "tt0249327", Some(1), Some(3), 1380).expect("build v4 url");
        assert_eq!(url.scheme(), "https");
        assert_eq!(url.host_str(), Some("api.theintrodb.org"));
        assert_eq!(url.path(), "/v4/media");
        let pairs = url
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect::<Vec<_>>();
        assert!(pairs.contains(&("imdb_id".to_owned(), "tt0249327".to_owned())));
        assert!(pairs.contains(&("season".to_owned(), "1".to_owned())));
        assert!(pairs.contains(&("episode".to_owned(), "3".to_owned())));
        assert!(pairs.contains(&("duration_ms".to_owned(), "1380000".to_owned())));
    }

    #[test]
    fn active_segment_uses_inclusive_start_and_exclusive_end() {
        let segments = [TidbSegment {
            segment_type: "intro".to_owned(),
            start_secs: 10.0,
            end_secs: 20.0,
        }];

        assert_eq!(
            check_active_segment(10.0, &segments).map(|segment| segment.segment_type.as_str()),
            Some("intro")
        );
        assert!(check_active_segment(20.0, &segments).is_none());
    }
}
