use slint::{ModelRc, VecModel};
use stremio_core::{
    models::{common::Loadable, player::Player},
    types::streams::{StreamsBucket, StreamsItemKey},
};

use crate::{
    EpisodeItem, MainWindow,
    models::{Fingerprint, SyncFingerprint},
};

#[derive(Clone)]
pub(super) struct PlayerEpisodeProjection {
    pub(super) id: String,
    pub(super) title: String,
    pub(super) released: String,
    pub(super) thumbnail_url: String,
    pub(super) season: i32,
    pub(super) episode_num: i32,
    pub(super) is_upcoming: bool,
    pub(super) is_watched: bool,
    pub(super) is_scheduled: bool,
    pub(super) progress: f32,
    pub(super) can_play: bool,
}

pub(super) struct PlayerEpisodeSelectorProjection {
    pub(super) fingerprint: SyncFingerprint,
    pub(super) meta_id: String,
    pub(super) seasons: Vec<i32>,
    pub(super) active_season: i32,
    pub(super) active_episode_idx: i32,
    pub(super) active_video_id: String,
    pub(super) has_next_episode: bool,
    pub(super) next_episode_title: String,
    pub(super) next_episode_thumbnail_url: String,
    pub(super) series_name: String,
    pub(super) series_runtime: String,
    pub(super) series_release_year: String,
    pub(super) series_description: String,
    pub(super) series_logo_url: String,
    pub(super) active_season_watched: bool,
    pub(super) episodes: Vec<PlayerEpisodeProjection>,
}

pub(crate) fn format_series_episode_title(
    series_name: &str,
    episode_title: &str,
    season: i32,
    episode: i32,
) -> String {
    let series = series_name.trim();
    let episode_title = episode_title.trim();
    let code = format!("S{season}E{episode}");
    if episode_title.is_empty() || episode_title.eq_ignore_ascii_case(series) {
        format!("{series} · {code}")
    } else {
        format!("{series} · {code} · {episode_title}")
    }
}

fn parse_series_episode_from_video_id(video_id: &str) -> Option<(i32, i32)> {
    let (prefix, episode) = video_id.rsplit_once(':')?;
    let (_, season) = prefix.rsplit_once(':')?;
    let season = season.parse::<u32>().ok()?;
    let episode = episode.parse::<u32>().ok()?;
    Some((i32::try_from(season).ok()?, i32::try_from(episode).ok()?))
}

#[cfg_attr(feature = "profiling", hotpath::measure)]
pub(crate) fn format_player_title(
    player: &Player,
    library: Option<&stremio_core::types::library::LibraryBucket>,
) -> Option<String> {
    let selected = player.selected.as_ref()?;
    let stream_request = selected.stream_request.as_ref()?;
    let video_id = &stream_request.path.id;

    if let Some(Loadable::Ready(meta_item)) =
        player.meta_item.as_ref().and_then(|m| m.content.as_ref())
    {
        let meta_name = &meta_item.preview.name;
        if let Some(video) = meta_item.videos.iter().find(|v| v.id == *video_id) {
            if let Some(series_info) = &video.series_info {
                return Some(format_series_episode_title(
                    meta_name,
                    &video.title,
                    i32::try_from(series_info.season).unwrap_or(0),
                    i32::try_from(series_info.episode).unwrap_or(0),
                ));
            }
            if !video.title.is_empty() && video.title != *meta_name {
                return Some(format!("{meta_name} · {}", video.title));
            }
            return Some(meta_name.clone());
        }
        if let Some((season, episode)) = parse_series_episode_from_video_id(video_id) {
            return Some(format!("{meta_name} · S{season}E{episode}"));
        }
        return Some(meta_name.clone());
    }

    if let Some(library) = library {
        let meta_id = stream_request
            .path
            .id
            .split(':')
            .next()
            .unwrap_or(&stream_request.path.id);
        if let Some(lib_item) = library
            .items
            .get(&stream_request.path.id)
            .or_else(|| library.items.get(meta_id))
        {
            let mut title = lib_item.name.clone();
            if lib_item.r#type == "series"
                && let Some((season, episode)) = parse_series_episode_from_video_id(video_id)
            {
                title.push_str(&format!(" · S{season}E{episode}"));
            }
            return Some(title);
        }
    }

    None
}

pub(super) fn selected_player_video_id(player: &Player) -> String {
    player
        .selected
        .as_ref()
        .and_then(|selected| selected.stream_request.as_ref())
        .map(|request| request.path.id.clone())
        .unwrap_or_default()
}

pub(super) fn player_episode_selector_projection(
    player: &Player,
    streams: &StreamsBucket,
    requested_season: Option<i32>,
) -> Option<PlayerEpisodeSelectorProjection> {
    let meta_item = player
        .meta_item
        .as_ref()?
        .content
        .as_ref()
        .and_then(Loadable::ready)?;
    let seasons = crate::models::details::ordered_series_seasons(meta_item);
    if seasons.is_empty() {
        return None;
    }

    let active_video_id = selected_player_video_id(player);
    let selected_season = player
        .series_info
        .as_ref()
        .map(|info| info.season as i32)
        .or_else(|| {
            meta_item
                .videos
                .iter()
                .find(|video| video.id == active_video_id)
                .and_then(|video| video.series_info.as_ref())
                .map(|info| info.season as i32)
        });
    let active_season = requested_season
        .filter(|season| seasons.contains(season))
        .or_else(|| selected_season.filter(|season| seasons.contains(season)))
        .unwrap_or(seasons[0]);
    let videos = crate::models::details::series_videos(meta_item, active_season);
    let is_scheduled = meta_item.preview.behavior_hints.has_scheduled_videos;
    let now = chrono::Utc::now();
    let mut fingerprint = Fingerprint::new();
    fingerprint.str(&meta_item.preview.id);
    fingerprint.usize(seasons.len());
    for season in &seasons {
        fingerprint.u64(*season as u64);
    }
    fingerprint.u64(active_season as u64);
    fingerprint.str(&active_video_id);
    fingerprint.bool(player.next_video.is_some());
    let next_episode_title = player
        .next_video
        .as_ref()
        .map(|video| {
            let base_title = if video.title.is_empty() {
                format!(
                    "Episode {}",
                    video.series_info.as_ref().map(|i| i.episode).unwrap_or(1)
                )
            } else {
                video.title.clone()
            };
            if let Some(info) = &video.series_info {
                format!("{base_title} (S{}E{})", info.season, info.episode)
            } else {
                base_title
            }
        })
        .unwrap_or_default();
    let next_episode_thumbnail_url = player
        .next_video
        .as_ref()
        .and_then(|video| video.thumbnail.clone())
        .or_else(|| meta_item.preview.poster.as_ref().map(ToString::to_string))
        .unwrap_or_default();
    let series_name = meta_item.preview.name.clone();
    let series_runtime = meta_item.preview.runtime.clone().unwrap_or_default();
    let series_release_year = meta_item
        .preview
        .released
        .map(|released| released.format("%Y").to_string())
        .unwrap_or_default();
    let series_description = meta_item.preview.description.clone().unwrap_or_default();
    let series_logo_url = meta_item
        .preview
        .logo
        .as_ref()
        .map(ToString::to_string)
        .unwrap_or_default();
    fingerprint.str(&next_episode_title);
    fingerprint.str(&next_episode_thumbnail_url);
    fingerprint.str(&series_name);
    fingerprint.str(&series_runtime);
    fingerprint.str(&series_release_year);
    fingerprint.str(&series_description);
    fingerprint.str(&series_logo_url);

    let episodes = videos
        .into_iter()
        .map(|video| {
            let episode_num = video
                .series_info
                .as_ref()
                .map(|info| info.episode as i32)
                .unwrap_or_default();
            let released = video
                .released
                .map(|date| date.format("%b %d, %Y").to_string())
                .unwrap_or_default();
            let thumbnail_url = video
                .thumbnail
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_default();
            let is_upcoming = is_scheduled
                && video
                    .released
                    .map(|released| released > now)
                    .unwrap_or(false);
            let is_watched = player
                .watched
                .as_ref()
                .map(|watched| watched.get_video(&video.id))
                .unwrap_or_default();
            let progress = player
                .library_item
                .as_ref()
                .filter(|item| item.state.video_id.as_deref() == Some(video.id.as_str()))
                .map(|item| item.progress() as f32)
                .unwrap_or_default();
            let can_play = streams.items.contains_key(&StreamsItemKey {
                meta_id: meta_item.preview.id.clone(),
                video_id: video.id.clone(),
            });

            fingerprint.str(&video.id);
            fingerprint.str(&video.title);
            fingerprint.str(&released);
            fingerprint.str(&thumbnail_url);
            fingerprint.u64(episode_num as u64);
            fingerprint.bool(is_upcoming);
            fingerprint.bool(is_watched);
            fingerprint.bool(is_scheduled);
            fingerprint.bool(can_play);

            PlayerEpisodeProjection {
                id: video.id.clone(),
                title: video.title.clone(),
                released,
                thumbnail_url,
                season: active_season,
                episode_num,
                is_upcoming,
                is_watched,
                is_scheduled,
                progress,
                can_play,
            }
        })
        .collect::<Vec<_>>();
    let active_episode_idx = episodes
        .iter()
        .position(|episode| episode.id == active_video_id)
        .unwrap_or_default() as i32;
    let active_season_watched =
        !episodes.is_empty() && episodes.iter().all(|episode| episode.is_watched);

    Some(PlayerEpisodeSelectorProjection {
        fingerprint: fingerprint.finish(),
        meta_id: meta_item.preview.id.clone(),
        seasons,
        active_season,
        active_episode_idx,
        active_video_id,
        has_next_episode: player.next_video.is_some(),
        next_episode_title,
        next_episode_thumbnail_url,
        series_name,
        series_runtime,
        series_release_year,
        series_description,
        series_logo_url,
        active_season_watched,
        episodes,
    })
}

pub(super) fn apply_player_episode_selector(
    ui: &MainWindow,
    ui_weak: &slint::Weak<MainWindow>,
    projection: PlayerEpisodeSelectorProjection,
) {
    let next_episode_thumbnail_url = url::Url::parse(&projection.next_episode_thumbnail_url).ok();
    crate::models::set_player_next_episode_poster_url(
        next_episode_thumbnail_url
            .as_ref()
            .map(url::Url::as_str)
            .unwrap_or(""),
    );
    let next_episode_poster =
        crate::image_cache::get_poster_image(&next_episode_thumbnail_url, ui_weak);
    let series_logo_url = url::Url::parse(&projection.series_logo_url).ok();
    let series_logo = crate::image_cache::get_poster_image(&series_logo_url, ui_weak);
    let episodes = projection
        .episodes
        .into_iter()
        .map(|episode| {
            let thumbnail_url = url::Url::parse(&episode.thumbnail_url).ok();
            EpisodeItem {
                id: episode.id.into(),
                title: episode.title.into(),
                released: episode.released.into(),
                thumbnail_url: thumbnail_url
                    .as_ref()
                    .map(url::Url::as_str)
                    .unwrap_or_default()
                    .into(),
                thumbnail: crate::image_cache::get_poster_image(&thumbnail_url, ui_weak),
                season: episode.season,
                episode_num: episode.episode_num,
                is_upcoming: episode.is_upcoming,
                is_watched: episode.is_watched,
                is_scheduled: episode.is_scheduled,
                progress: episode.progress,
                can_play: episode.can_play,
            }
        })
        .collect::<Vec<_>>();

    ui.set_player_is_series(true);
    ui.set_player_seasons(ModelRc::new(VecModel::from(projection.seasons)));
    ui.set_player_active_season(projection.active_season);
    ui.set_player_episodes(ModelRc::new(VecModel::from(episodes)));
    ui.set_player_active_episode_idx(projection.active_episode_idx);
    ui.set_player_active_video_id(projection.active_video_id.into());
    ui.set_player_has_next_episode(projection.has_next_episode);
    ui.set_player_next_episode_title(projection.next_episode_title.into());
    ui.set_player_next_episode_poster(next_episode_poster);
    ui.set_player_series_name(projection.series_name.as_str().into());
    ui.set_player_next_series_name(projection.series_name.into());
    ui.set_player_series_runtime(projection.series_runtime.into());
    ui.set_player_series_release_year(projection.series_release_year.into());
    ui.set_player_series_description(projection.series_description.into());
    ui.set_player_series_logo_url(projection.series_logo_url.into());
    ui.set_player_series_logo(series_logo);
    ui.set_player_active_season_watched(projection.active_season_watched);
}

pub(super) fn clear_player_episode_selector(ui: &MainWindow) {
    ui.set_player_is_series(false);
    ui.set_player_seasons(ModelRc::new(VecModel::from(Vec::<i32>::new())));
    ui.set_player_episodes(ModelRc::new(VecModel::from(Vec::<EpisodeItem>::new())));
    ui.set_player_active_video_id("".into());
    ui.set_player_active_episode_idx(0);
    ui.set_player_has_next_episode(false);
    ui.set_player_next_episode_title("".into());
    crate::models::set_player_next_episode_poster_url("");
    ui.set_player_next_episode_poster(slint::Image::default());
    ui.set_player_series_name("".into());
    ui.set_player_next_series_name("".into());
    ui.set_player_series_runtime("".into());
    ui.set_player_series_release_year("".into());
    ui.set_player_series_description("".into());
    ui.set_player_series_logo_url("".into());
    ui.set_player_series_logo(slint::Image::default());
    ui.set_player_active_season_watched(false);
    ui.set_player_show_playlist_drawer(false);
}
