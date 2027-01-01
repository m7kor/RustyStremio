use std::{
    cell::RefCell,
    collections::HashSet,
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc, Mutex, OnceLock, RwLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, anyhow};
use playback_mpv::{
    EndReason, HdrMode, OmniphonyAudioSettings, PlaybackCommand, PlaybackController, PlaybackEvent,
    PlaybackRuntime, PlaybackState, PlayerConfig, PreviewConfig, PreviewRuntime, SpatialAudioMode,
    ThumbnailConfig, ThumbnailRuntime, ThumbnailSource,
};
use slint::{ComponentHandle, winit_030::WinitWindowAccessor};
use stremio_core::{
    models::{common::Loadable, player::Player},
    runtime::{
        Runtime, RuntimeAction,
        msg::{Action, ActionPlayer, ActionStreamingServer, PlayOnDeviceArgs},
    },
    types::{
        resource::StreamSource,
        streaming_server::StatisticsRequest,
        streams::{AudioTrack, StreamsBucket, StreamsItemKey, SubtitleTrack},
    },
};
use tokio_util::sync::CancellationToken;

use crate::models::Fingerprint;
use crate::{AppModel, AppModelField, MainWindow, NavigationController, NavigationIntent};
use core_env::DesktopEnv;

use crate::mpv_core_sync::{
    dispatch_player, dispatch_state_to_core, play_next, restore_stream_state, resume_time,
    update_stream_state,
};
use crate::mpv_render::{
    SharedShaderCoordinator, dispatch_shader_update, install_renderer, lock_shader_coordinator,
};
use crate::mpv_session::{
    PLAYER_DEVICE, PendingDroppedSubtitle, PlaybackEventInbox, RecoveryDisposition, SessionState,
    SharedPlaybackState, StatisticsPoll, cancel_sleep_timer, cancel_statistics_poll,
    consume_end_sleep_timer, embedded_server_load_token, lock_session, lock_statistics_poll,
    log_command, read_state, resolve_config_dir, resolve_spatial_audio_sofa_path,
    resolve_ytdl_path, schedule_automatic_recovery, send_or_show, unload_player, youtube_watch_url,
};
use crate::mpv_ui_sync::{
    UiStateScheduler, lock_autohide_task, mpv_sub_pos_from_offset, queue_player_status,
    reset_autohide_timer, schedule_ui_state, set_player_cursor_hidden, show_player_error,
};

use crate::mpv_episodes::{
    apply_player_episode_selector, clear_player_episode_selector, format_player_title,
    player_episode_selector_projection, selected_player_video_id,
};
use crate::mpv_subtitles::{apply_subtitle_style_to_mpv, project_subtitle_style_to_ui};

mod callbacks;
mod events;

use events::handle_event;

fn select_subtitle_sync_pair(
    state: &PlaybackState,
    session: &SessionState,
) -> Option<(String, String)> {
    let active_origin = core_env::embedded_server_origin();
    let target = crate::mpv_subtitles::selected_external_subtitle_url(state)?;
    let reference = session
        .subtitle_catalog
        .iter()
        .filter(|sub| sub.origin == STREAM_SUBTITLE_ORIGIN)
        .chain(
            session
                .subtitle_catalog
                .iter()
                .filter(|sub| sub.origin != STREAM_SUBTITLE_ORIGIN),
        )
        .map(|sub| rewrite_loopback_subtitle_url(&sub.url, active_origin))
        .find(|url| url != &target)?;
    Some((target, reference))
}

pub(crate) fn schedule_subtitle_auto_sync(
    session: Arc<Mutex<SessionState>>,
    state_slot: SharedPlaybackState,
    controller: PlaybackController,
    core: Arc<Runtime<DesktopEnv, AppModel>>,
    weak: slint::Weak<MainWindow>,
    force_once: bool,
) {
    let state_snapshot = read_state(&state_slot).clone();
    let current_time = read_state(&state_slot).time;
    let (generation, recheck, media_url, embedded_ordinal, target_and_ref) = {
        let mut guard = lock_session(&session);
        if let Some(task) = guard.subtitle_sync_task.take() {
            task.abort();
        }
        let target_url = crate::mpv_subtitles::selected_external_subtitle_url(&state_snapshot);
        let pair = select_subtitle_sync_pair(&state_snapshot, &guard);
        let media_url = guard.url.clone();
        let is_local = media_url
            .as_deref()
            .is_some_and(|u| u.starts_with("file://") || std::path::Path::new(u).is_file());
        let embedded_ordinal = if force_once || is_local {
            find_embedded_text_subtitle_ordinal(&state_snapshot)
        } else {
            None
        };
        (
            guard.playback_generation,
            guard.subtitle_sync.recheck_every_3m,
            media_url,
            embedded_ordinal,
            target_url.map(|t| (t, pair.map(|(_, r)| r))),
        )
    };

    let Some((target_url, reference_url)) = target_and_ref else {
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_player_subtitle_sync_status("No target subtitle track".into());
            }
        });
        return;
    };
    if reference_url.is_none() && embedded_ordinal.is_none() && media_url.is_none() {
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_player_subtitle_sync_status("No reference track available".into());
            }
        });
        return;
    }
    let voice_start = if current_time > 35.0 {
        ((current_time / 30.0).floor() * 30.0 - 30.0).max(0.0)
    } else {
        0.0
    };

    let task_session = session.clone();
    let task_state = state_slot.clone();
    let handle = tokio::spawn(async move {
        let mut is_first_pass = true;
        loop {
            let allow_forced = {
                let guard = lock_session(&task_session);
                if guard.playback_generation != generation {
                    return;
                }
                let allow_forced = force_once && is_first_pass;
                if !allow_forced
                    && (!guard.subtitle_sync.auto_sync || guard.subtitle_sync_manual_override)
                {
                    return;
                }
                allow_forced
            };
            is_first_pass = false;
            // A paused video does not need periodic sync analysis. Resume checks
            // on the next interval without waking ffmpeg while idle.
            let paused = read_state(&task_state).paused;
            if paused && !allow_forced {
                if !recheck || !lock_session(&task_session).subtitle_sync.auto_sync {
                    return;
                }
                tokio::time::sleep(Duration::from_secs(180)).await;
                continue;
            }
            let weak_status = weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak_status.upgrade() {
                    ui.set_player_subtitle_sync_status("Syncing.".into());
                }
            });
            let voice_enabled = crate::rustysubs::voice_sync_preferred().await;
            let mut used_voice = false;
            let mut result: Option<Result<crate::subtitle_sync::SyncEstimate, String>> = None;
            if let (Some(media_path), Some(ordinal)) = (media_url.as_deref(), embedded_ordinal) {
                match crate::subtitle_sync::compute_offset_against_embedded(
                    media_path,
                    ordinal,
                    &target_url,
                )
                .await
                {
                    Ok(estimate) => result = Some(Ok(estimate)),
                    Err(embedded_err) => {
                        let mut last_error = embedded_err;
                        if let Some(ref_url) = reference_url.as_deref() {
                            match crate::subtitle_sync::compute_offset_from_sources(
                                ref_url,
                                &target_url,
                            )
                            .await
                            {
                                Ok(estimate) => result = Some(Ok(estimate)),
                                Err(error) => last_error = error,
                            }
                        }
                        if result.is_none()
                            && voice_enabled
                            && let Some(media_source) = media_url.as_deref()
                        {
                            match crate::rustysubs::voice_sync_offset(
                                media_source,
                                &target_url,
                                voice_start,
                            )
                            .await
                            {
                                Ok(estimate) => {
                                    used_voice = true;
                                    result = Some(Ok(estimate));
                                }
                                Err(error) => last_error = error,
                            }
                        }
                        if result.is_none() {
                            result = Some(Err(last_error));
                        }
                    }
                }
            } else if let Some(ref_url) = reference_url.as_deref() {
                match crate::subtitle_sync::compute_offset_from_sources(ref_url, &target_url).await
                {
                    Ok(estimate) => result = Some(Ok(estimate)),
                    Err(mut last_error) => {
                        if voice_enabled && let Some(media_source) = media_url.as_deref() {
                            match crate::rustysubs::voice_sync_offset(
                                media_source,
                                &target_url,
                                voice_start,
                            )
                            .await
                            {
                                Ok(estimate) => {
                                    used_voice = true;
                                    result = Some(Ok(estimate));
                                }
                                Err(error) => last_error = error,
                            }
                        }
                        if result.is_none() {
                            result = Some(Err(last_error));
                        }
                    }
                }
            } else if voice_enabled && let Some(media_source) = media_url.as_deref() {
                match crate::rustysubs::voice_sync_offset(media_source, &target_url, voice_start)
                    .await
                {
                    Ok(estimate) => {
                        used_voice = true;
                        result = Some(Ok(estimate));
                    }
                    Err(error) => result = Some(Err(error)),
                }
            }
            let result = result.unwrap_or_else(|| Err("No reference track available".to_owned()));
            match result {
                Ok(est) => {
                    let still_valid = {
                        let guard = lock_session(&task_session);
                        guard.playback_generation == generation
                            && !guard.subtitle_sync_manual_override
                    };
                    if !still_valid {
                        return;
                    }
                    log_command(controller.send(PlaybackCommand::SetSubtitleDelay(est.offset_ms)));
                    update_stream_state(&core, |stream_state| {
                        stream_state.subtitle_delay = Some(est.offset_ms);
                    });
                    let secs = est.offset_ms as f32 / 1_000.0;
                    let status = if used_voice {
                        format!(
                            "Synced via voice: {} ({} cues)",
                            crate::subtitle_sync::format_offset_seconds(est.offset_ms),
                            est.matched_cues
                        )
                    } else {
                        format!(
                            "Synced: {} ({} cues)",
                            crate::subtitle_sync::format_offset_seconds(est.offset_ms),
                            est.matched_cues
                        )
                    };
                    crate::rustysubs::record_sync_result(&status);
                    let diagnostics = crate::rustysubs::diagnostics_text();
                    let weak_ui = weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_ui.upgrade() {
                            ui.set_player_subtitle_delay_seconds(secs);
                            ui.set_player_subtitle_sync_status(status.into());
                            ui.set_rustysubs_diagnostics(diagnostics.into());
                        }
                    });
                }
                Err(reason) => {
                    crate::rustysubs::record_sync_result(&format!("Failed: {reason}"));
                    let diagnostics = crate::rustysubs::diagnostics_text();
                    let weak_ui = weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_ui.upgrade() {
                            ui.set_player_subtitle_sync_status(reason.into());
                            ui.set_rustysubs_diagnostics(diagnostics.into());
                        }
                    });
                }
            }
            if !recheck || !lock_session(&task_session).subtitle_sync.auto_sync {
                return;
            }
            tokio::time::sleep(Duration::from_secs(180)).await;
        }
    });
    lock_session(&session).subtitle_sync_task = Some(handle);
}

fn auto_sync_allowed_for_generation(session: &SessionState, expected_generation: u64) -> bool {
    session.playback_generation == expected_generation
        && session.subtitle_sync.auto_sync
        && !session.subtitle_sync_manual_override
}

fn has_external_sync_target(state: &PlaybackState) -> bool {
    crate::mpv_subtitles::selected_external_subtitle_url(state).is_some()
}

/// Schedules automatic subtitle sync only after RustySubs provisioning has
/// finished and libmpv reports an active external subtitle track. This avoids
/// transient "No target subtitle track" statuses on `FileLoaded` while the
/// subtitle list is still being populated / RustySubs is still selecting.
pub(crate) async fn schedule_subtitle_auto_sync_when_ready(
    session: Arc<Mutex<SessionState>>,
    state_slot: SharedPlaybackState,
    controller: PlaybackController,
    core: Arc<Runtime<DesktopEnv, AppModel>>,
    weak: slint::Weak<MainWindow>,
    expected_generation: u64,
    max_wait: Duration,
) -> bool {
    let deadline = tokio::time::Instant::now() + max_wait;
    loop {
        {
            let guard = lock_session(&session);
            if !auto_sync_allowed_for_generation(&guard, expected_generation) {
                return false;
            }
        }
        let target_ready = {
            let snapshot = read_state(&state_slot);
            has_external_sync_target(&snapshot)
        };
        if target_ready {
            {
                let guard = lock_session(&session);
                if !auto_sync_allowed_for_generation(&guard, expected_generation) {
                    return false;
                }
            }
            schedule_subtitle_auto_sync(session, state_slot, controller, core, weak, false);
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

use crate::mpv_external_player::launch_external_player;
use crate::mpv_format::hdr_mode_index;
#[cfg(test)]
use crate::mpv_format::{language_label, subtitle_track_label};
use crate::mpv_subtitles::{
    DROPPED_SUBTITLE_LANGUAGE, DROPPED_SUBTITLE_ORIGIN, STREAM_SUBTITLE_ORIGIN,
    active_external_subtitle_url, collect_player_subtitles, fetch_sidecar_subtitles,
    find_embedded_text_subtitle_ordinal, normalize_subtitle_key, normalize_subtitle_path_key,
    pick_subtitle_file_dialog, rewrite_loopback_subtitle_url, secs_to_core_millis,
    send_external_subtitles, strip_windows_verbatim_prefix, subtitle_origins,
};
#[cfg(test)]
use crate::mpv_subtitles::{
    ExternalSubtitle, UNKNOWN_SUBTITLE_ORIGIN, addon_origin, core_resume_time_secs,
    filter_external_subtitles_for_send,
};

#[cfg(test)]
mod tests {
    use super::{
        ExternalSubtitle, PlaybackEvent, PlaybackEventInbox, PlaybackState, SessionState,
        UNKNOWN_SUBTITLE_ORIGIN, addon_origin, language_label, normalize_subtitle_path_key,
        strip_windows_verbatim_prefix, subtitle_track_label,
    };
    use std::sync::Arc;

    fn state_at(time: f64) -> PlaybackEvent {
        PlaybackEvent::State(Arc::new(PlaybackState {
            time,
            ..PlaybackState::default()
        }))
    }

    #[tokio::test]
    async fn inbox_coalesces_adjacent_states_without_reordering_control_events() {
        let inbox = PlaybackEventInbox::default();
        inbox.push(state_at(1.0));
        inbox.push(state_at(2.0));
        inbox.push(PlaybackEvent::FileLoaded);
        inbox.push(state_at(3.0));

        match inbox.recv().await {
            Some(PlaybackEvent::State(state)) => assert_eq!(state.time, 2.0),
            event => panic!("expected latest coalesced state, got {event:?}"),
        }
        assert!(matches!(
            inbox.recv().await,
            Some(PlaybackEvent::FileLoaded)
        ));
        match inbox.recv().await {
            Some(PlaybackEvent::State(state)) => assert_eq!(state.time, 3.0),
            event => panic!("expected state after control event, got {event:?}"),
        }
    }

    #[tokio::test]
    async fn shutdown_drains_then_closes_the_inbox() {
        let inbox = PlaybackEventInbox::default();
        inbox.push(PlaybackEvent::Warning("before shutdown".to_owned()));
        inbox.push(PlaybackEvent::Shutdown);

        assert!(matches!(
            inbox.recv().await,
            Some(PlaybackEvent::Warning(_))
        ));
        assert!(matches!(inbox.recv().await, Some(PlaybackEvent::Shutdown)));
        assert!(inbox.recv().await.is_none());
    }

    #[test]
    fn auto_sync_gate_checks_generation_setting_and_manual_override() {
        let mut session = SessionState {
            playback_generation: 7,
            ..SessionState::default()
        };
        assert!(super::auto_sync_allowed_for_generation(&session, 7));
        assert!(!super::auto_sync_allowed_for_generation(&session, 8));

        session.subtitle_sync.auto_sync = false;
        assert!(!super::auto_sync_allowed_for_generation(&session, 7));
        session.subtitle_sync.auto_sync = true;

        session.subtitle_sync_manual_override = true;
        assert!(!super::auto_sync_allowed_for_generation(&session, 7));
    }

    #[test]
    fn sync_target_requires_an_active_external_track() {
        let track =
            |id: &str, external: bool, source_url: Option<&str>| playback_mpv::SubtitleTrack {
                id: id.to_owned(),
                title: None,
                language: Some("ara".to_owned()),
                codec: None,
                selected: true,
                external,
                source_url: source_url.map(ToOwned::to_owned),
            };
        let external = PlaybackState {
            subtitle_tracks: std::sync::Arc::from([track(
                "1",
                true,
                Some("https://example.com/ar.srt"),
            )]),
            active_subtitle_track: Some("1".to_owned()),
            ..PlaybackState::default()
        };
        assert!(super::has_external_sync_target(&external));

        let not_active = PlaybackState {
            active_subtitle_track: None,
            ..external
        };
        assert!(!super::has_external_sync_target(&not_active));

        let embedded = PlaybackState {
            subtitle_tracks: std::sync::Arc::from([track("1", false, None)]),
            active_subtitle_track: Some("1".to_owned()),
            ..PlaybackState::default()
        };
        assert!(!super::has_external_sync_target(&embedded));
    }

    fn external_subtitle(url: &str) -> ExternalSubtitle {
        ExternalSubtitle {
            url: url.to_owned(),
            title: Some(url.to_owned()),
            language: Some("eng".to_owned()),
            origin: "OpenSubtitles v3".to_owned(),
        }
    }

    fn subtitle_track(title: Option<&str>, language: Option<&str>) -> playback_mpv::SubtitleTrack {
        playback_mpv::SubtitleTrack {
            id: "1".to_owned(),
            title: title.map(ToOwned::to_owned),
            language: language.map(ToOwned::to_owned),
            codec: None,
            selected: false,
            external: true,
            source_url: None,
        }
    }

    #[test]
    fn a_url_label_falls_back_to_the_language_name() {
        assert_eq!(
            subtitle_track_label(&subtitle_track(
                Some("https://opensubtitles.example/abc.srt"),
                Some("eng"),
            )),
            "English"
        );
    }

    #[test]
    fn local_filenames_starting_with_http_are_kept_verbatim() {
        assert_eq!(
            subtitle_track_label(&subtitle_track(Some("http_notes.srt"), Some("other"))),
            "http_notes.srt"
        );
    }

    #[test]
    fn other_language_label_is_capitalized() {
        assert_eq!(language_label(Some("other")), "Other");
        assert_eq!(language_label(Some("Other")), "Other");
        assert_eq!(language_label(Some("OTHER")), "Other");
    }

    #[test]
    fn subtitle_path_keys_normalize_separators_prefixes_and_case() {
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\?\D:\ترجمات\فيلم عربي.srt"),
            r"D:\ترجمات\فيلم عربي.srt"
        );
        assert_eq!(
            strip_windows_verbatim_prefix(r"\\?\UNC\server\share\sub.srt"),
            r"\\server\share\sub.srt"
        );
        assert_eq!(
            normalize_subtitle_path_key(r"\\?\D:\Subs\Movie.SRT", true),
            normalize_subtitle_path_key("d:/subs/movie.srt", true)
        );
        assert_ne!(
            normalize_subtitle_path_key("/subs/Movie.SRT", false),
            normalize_subtitle_path_key("/subs/movie.srt", false)
        );
    }

    #[test]
    fn a_real_label_is_kept_verbatim() {
        assert_eq!(
            subtitle_track_label(&subtitle_track(Some("English (SDH)"), Some("eng"))),
            "English (SDH)"
        );
    }

    #[test]
    fn a_blank_label_falls_back_to_the_language_name() {
        assert_eq!(
            subtitle_track_label(&subtitle_track(Some("   "), Some("spa"))),
            "Spanish"
        );
    }

    #[test]
    fn an_unknown_addon_transport_gets_a_neutral_origin() {
        let addons = [(
            "https://opensubtitles.example/manifest.json".to_owned(),
            "OpenSubtitles v3".to_owned(),
        )];

        assert_eq!(
            addon_origin("https://opensubtitles.example/manifest.json", &addons),
            "OpenSubtitles v3"
        );
        assert_eq!(
            addon_origin("https://removed.example/manifest.json", &addons),
            UNKNOWN_SUBTITLE_ORIGIN
        );
    }

    #[test]
    fn subtitles_wait_for_the_media_and_are_only_added_once_per_load() {
        let mut session = SessionState::default();
        session.register_subtitles([
            external_subtitle("https://example.com/english.srt"),
            external_subtitle("https://example.com/english.srt"),
        ]);

        assert!(session.take_pending_subtitles().is_empty());
        assert_eq!(session.on_file_loaded().len(), 1);
        assert!(session.take_pending_subtitles().is_empty());
    }

    #[test]
    fn subtitles_are_added_again_after_a_same_source_recovery() {
        let mut session = SessionState::default();
        session.register_subtitles([external_subtitle("https://example.com/addon-subtitle.srt")]);

        assert_eq!(session.on_file_loaded().len(), 1);
        session.begin_subtitle_reload();
        assert!(session.take_pending_subtitles().is_empty());
        assert_eq!(session.on_file_loaded().len(), 1);
    }

    #[test]
    fn dropped_subtitles_clear_when_switching_episode() {
        let mut session = SessionState::default();
        let key = "d:/subs/ep1.srt".to_owned();
        session.dropped_subtitle_keys.insert(key.clone());
        session.dropped_subtitle_last_key = Some(key.clone());
        session.pending_dropped_subtitles.insert(
            1,
            super::PendingDroppedSubtitle {
                key,
                url: r"D:\subs\ep1.srt".to_owned(),
                display_name: "ep1.srt".to_owned(),
            },
        );

        session.begin_subtitle_source();

        assert!(session.dropped_subtitle_keys.is_empty());
        assert!(session.pending_dropped_subtitles.is_empty());
        assert!(session.dropped_subtitle_last_key.is_none());
    }

    #[test]
    fn external_subtitles_are_prioritized_deduplicated_and_capped() {
        let make = |url: &str, language: Option<&str>| ExternalSubtitle {
            url: url.to_owned(),
            title: None,
            language: language.map(ToOwned::to_owned),
            origin: "OpenSubtitles".to_owned(),
        };
        let input = vec![
            make("https://example.com/fr.srt", Some("fre")),
            make("https://example.com/ar.srt", Some("ara")),
            make("https://example.com/ar.srt", Some("ara")),
            make("https://example.com/en.srt", Some("eng")),
            make("https://example.com/de.srt", Some("deu")),
        ];
        let (selected, capped) = super::filter_external_subtitles_for_send(input, 2, Some("ara"));
        assert_eq!(selected.len(), 2);
        assert_eq!(selected[0].url, "https://example.com/ar.srt");
        assert_eq!(selected[1].url, "https://example.com/en.srt");
        assert_eq!(capped, 2);
    }

    #[test]
    fn resume_time_converts_core_milliseconds_and_skips_completed_episodes() {
        assert_eq!(super::core_resume_time_secs(0, 2_916_308), None);
        assert_eq!(
            super::core_resume_time_secs(50_008, 2_916_308),
            Some(50.008)
        );
        assert_eq!(super::core_resume_time_secs(2_900_000, 2_916_308), None);
        assert_eq!(super::core_resume_time_secs(12_500, 0), Some(12.5));
        assert_eq!(super::secs_to_core_millis(50.008), 50_008);
        assert_eq!(super::secs_to_core_millis(-3.0), 0);
        assert_eq!(super::secs_to_core_millis(f64::NAN), 0);
    }

    #[test]
    fn loopback_subtitle_proxy_url_rewrites_only_when_on_alternate_port() {
        let raw = "http://127.0.0.1:11470/subtitles.ass?from=https%3A%2F%2Fexample.com%2Fa.ass";
        assert_eq!(
            super::rewrite_loopback_subtitle_url(raw, Some("http://127.0.0.1:11470")),
            raw
        );
        assert_eq!(
            super::rewrite_loopback_subtitle_url(raw, Some("http://127.0.0.1:54321")),
            "http://127.0.0.1:54321/subtitles.ass?from=https%3A%2F%2Fexample.com%2Fa.ass"
        );
        let remote = "https://subdl.strem.top/subtitles.srt";
        assert_eq!(
            super::rewrite_loopback_subtitle_url(remote, Some("http://127.0.0.1:54321")),
            remote
        );
    }

    #[test]
    fn active_subtitle_selection_is_deterministic_and_prefers_stream_reference() {
        let mut session = SessionState::default();
        session.subtitle_catalog.push(ExternalSubtitle {
            url: "https://addon.example/one.srt".to_owned(),
            title: None,
            language: Some("ara".to_owned()),
            origin: "SubDL".to_owned(),
        });
        session.subtitle_catalog.push(ExternalSubtitle {
            url: "https://stream.example/ref.srt".to_owned(),
            title: None,
            language: Some("eng".to_owned()),
            origin: super::STREAM_SUBTITLE_ORIGIN.to_owned(),
        });
        session.subtitle_catalog.push(ExternalSubtitle {
            url: "https://addon.example/two.srt".to_owned(),
            title: None,
            language: Some("ara".to_owned()),
            origin: "OpenSubtitles".to_owned(),
        });

        let state = PlaybackState {
            active_subtitle_track: Some("3".to_owned()),
            subtitle_tracks: std::sync::Arc::from([playback_mpv::SubtitleTrack {
                id: "3".to_owned(),
                title: None,
                language: Some("ara".to_owned()),
                codec: None,
                selected: true,
                external: true,
                source_url: Some("https://addon.example/two.srt".to_owned()),
            }]),
            ..PlaybackState::default()
        };

        assert_eq!(
            super::active_external_subtitle_url(&state, &session.subtitle_catalog).as_deref(),
            Some("https://addon.example/two.srt")
        );
        assert_eq!(
            super::select_subtitle_sync_pair(&state, &session),
            Some((
                "https://addon.example/two.srt".to_owned(),
                "https://stream.example/ref.srt".to_owned()
            ))
        );
    }
}

#[derive(Clone)]
pub struct NativePlaybackBridge {
    controller: PlaybackController,
    omniphony_decoder_available: bool,
    core: Arc<Runtime<DesktopEnv, AppModel>>,
    state: SharedPlaybackState,
    session: Arc<Mutex<SessionState>>,
    statistics_poll: Arc<Mutex<Option<StatisticsPoll>>>,
    discord_rpc: Arc<crate::discord::DiscordRpc>,
    media_session: Arc<crate::media_session::MediaSession>,
    autohide_task: Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
    runtime_handle: tokio::runtime::Handle,
    shaders: SharedShaderCoordinator,
    thumbnails: crate::thumbnail_preview::ThumbnailPreview,
    previews: crate::preview_player::PreviewPlayer,
    capture_directory: Arc<PathBuf>,
    capture_sequence: Arc<AtomicU64>,
    dropped_subtitle_sequence: Arc<AtomicU64>,
}

pub struct NativePlayback {
    runtime: PlaybackRuntime,
    thumbnail_runtime: Option<ThumbnailRuntime>,
    preview_runtime: Option<PreviewRuntime>,
    bridge: NativePlaybackBridge,
    event_task: tokio::task::JoinHandle<()>,
}

pub(crate) struct PreparedPlaybackFiles {
    config_dir: PathBuf,
    capture_directory: PathBuf,
    shader_readiness: [bool; crate::shaders::SHADER_PRESET_COUNT],
}

pub(crate) async fn prepare_playback_files() -> anyhow::Result<PreparedPlaybackFiles> {
    tokio::task::spawn_blocking(|| {
        let config_dir = resolve_config_dir();
        std::fs::create_dir_all(&config_dir).with_context(|| {
            format!(
                "could not create MPV config directory {}",
                config_dir.display()
            )
        })?;
        if let Err(error) = crate::shaders::ensure_anime4k_shaders(&config_dir) {
            tracing::warn!(%error, "could not prepare the bundled video shaders");
        }
        if let Err(error) = crate::thumbnail_preview::disable_legacy_script(&config_dir) {
            tracing::warn!(%error, "could not disable the obsolete generated ThumbFast script");
        }
        let shader_readiness = crate::shaders::preset_readiness(&config_dir.join("shaders"));
        let capture_directory = crate::player_features::prepare_capture_directory()
            .context("could not prepare the frame capture directory")?;
        Ok(PreparedPlaybackFiles {
            config_dir,
            capture_directory,
            shader_readiness,
        })
    })
    .await
    .context("MPV file preparation task stopped")?
}

impl NativePlayback {
    #[expect(
        clippy::too_many_arguments,
        reason = "startup wiring passes each independent collaborator (UI, core, navigation, presence integrations, runtime) once; a bundle struct would only be built and destructured at this single call site"
    )]
    pub fn start(
        ui: &MainWindow,
        core: &Arc<Runtime<DesktopEnv, AppModel>>,
        hardware_decoding: bool,
        navigation: NavigationController,
        discord_rpc: Arc<crate::discord::DiscordRpc>,
        media_session: Arc<crate::media_session::MediaSession>,
        runtime_handle: tokio::runtime::Handle,
        prepared_files: PreparedPlaybackFiles,
    ) -> anyhow::Result<Self> {
        let state = Arc::new(RwLock::new(Arc::new(PlaybackState::default())));
        let session = Arc::new(Mutex::new(SessionState::default()));
        crate::rustysubs::install_playback_state(state.clone());
        let statistics_poll = Arc::new(Mutex::new(None));
        let controller_slot = Arc::new(OnceLock::<PlaybackController>::new());
        let ui_state_scheduler = Arc::new(UiStateScheduler::default());
        let autohide_task = Arc::new(Mutex::new(None));

        let PreparedPlaybackFiles {
            config_dir,
            capture_directory,
            shader_readiness,
        } = prepared_files;
        tracing::info!(
            hardware_decoding,
            config_dir = %config_dir.display(),
            "initializing native MPV playback"
        );
        let app_config = crate::config::load_config();
        let thumbnails = crate::thumbnail_preview::ThumbnailPreview::new(
            app_config.thumbnail_previews_enabled,
            ui.as_weak(),
        );
        let thumbnail_events = thumbnails.clone();
        let thumbnail_runtime = match ThumbnailRuntime::start(
            ThumbnailConfig {
                hardware_decoding,
                ..ThumbnailConfig::default()
            },
            move |event| {
                thumbnail_events.handle_event(event);
            },
        ) {
            Ok(runtime) => {
                thumbnails.attach_controller(runtime.controller());
                Some(runtime)
            }
            Err(error) => {
                tracing::warn!(%error, "timeline thumbnail decoder could not be initialized");
                thumbnails.worker_failed(error.to_string());
                None
            }
        };
        let previews = crate::preview_player::PreviewPlayer::new(
            app_config.hover_trailer_previews_enabled,
            ui.as_weak(),
        );
        let preview_events = previews.clone();
        let preview_runtime = match PreviewRuntime::start(
            PreviewConfig {
                hardware_decoding,
                ytdl_path: resolve_ytdl_path(),
                ..PreviewConfig::default()
            },
            move |event| {
                preview_events.handle_event(event);
            },
        ) {
            Ok(runtime) => {
                previews.attach_controller(runtime.controller());
                Some(runtime)
            }
            Err(error) => {
                tracing::warn!(%error, "hover trailer preview decoder could not be initialized");
                previews.worker_failed(error.to_string());
                None
            }
        };
        let desired_shader_preset =
            crate::shaders::preset_from_config(app_config.active_shader_preset);
        let shader_coordinator = Arc::new(Mutex::new(
            crate::shaders::ShaderCoordinator::with_readiness(
                desired_shader_preset,
                shader_readiness,
            ),
        ));
        tracing::info!(
            desired_preset = ?desired_shader_preset,
            shaders_enabled = app_config.shaders_enabled,
            "loaded video shader preference"
        );
        let download_config_dir = config_dir.clone();
        let spatial_audio_sofa_path = resolve_spatial_audio_sofa_path(&config_dir);
        let omniphony_config_path = config_dir.join("omniphony").join("config.yaml");
        let event_inbox = Arc::new(PlaybackEventInbox::default());
        let runtime_event_inbox = event_inbox.clone();
        let runtime = PlaybackRuntime::start(
            PlayerConfig {
                config_dir: Some(config_dir),
                hardware_decoding,
                spatial_audio_sofa_path,
                omniphony_config_path: Some(omniphony_config_path),
                ytdl_path: resolve_ytdl_path(),
            },
            move |event| {
                runtime_event_inbox.push(event);
            },
        )
        .context("could not initialize the MPV playback engine")?;
        let omniphony_decoder_available = runtime.omniphony_decoder_available();
        let controller = runtime.controller();
        controller_slot
            .set(controller.clone())
            .map_err(|_| anyhow!("MPV controller was initialized twice"))?;
        if let Ok(model) = core.model() {
            let settings = &model.ctx.profile.settings;
            log_command(controller.send(PlaybackCommand::SetSubtitleScale(
                f64::from(settings.subtitles_size) / 100.0,
            )));
            log_command(controller.send(PlaybackCommand::SetSubtitlePosition(
                mpv_sub_pos_from_offset(f64::from(settings.subtitles_offset)),
            )));
            ui.set_player_seek_step_seconds(settings.seek_time_duration as f32 / 1_000.0);
            ui.set_player_short_seek_step_seconds(
                settings.seek_short_time_duration as f32 / 1_000.0,
            );
            ui.set_player_subtitle_size_percent(f32::from(settings.subtitles_size));
            ui.set_player_subtitle_offset_percent(f32::from(settings.subtitles_offset));
        }
        {
            let controller = controller.clone();
            let weak = ui.as_weak();
            let session = session.clone();
            tokio::spawn(async move {
                let style = crate::subtitle_sync::load_style_for_active_profile().await;
                let sync = crate::subtitle_sync::load_sync_for_active_profile().await;
                {
                    let mut guard = lock_session(&session);
                    guard.subtitle_style = style.clone();
                    guard.subtitle_sync = sync.clone();
                }
                apply_subtitle_style_to_mpv(&controller, &style);
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak.upgrade() {
                        project_subtitle_style_to_ui(&ui, &style);
                        ui.set_player_subtitle_auto_sync(sync.auto_sync);
                        ui.set_player_subtitle_sync_recheck(sync.recheck_every_3m);
                        ui.set_player_subtitle_voice_sync(sync.voice_sync);
                        ui.set_player_subtitle_sync_status(
                            if sync.auto_sync {
                                "Auto-sync ready"
                            } else {
                                "Auto-sync off"
                            }
                            .into(),
                        );
                    }
                });
            });
        }
        let shader_ui = ui.as_weak();
        let initial_shader_update = {
            let mut coordinator = lock_shader_coordinator(&shader_coordinator);
            coordinator.initial_update()
        };
        dispatch_shader_update(&controller, &shader_ui, initial_shader_update);

        if !crate::shaders::anime4k_presets_ready(&shader_readiness) {
            let download_started = {
                let mut coordinator = lock_shader_coordinator(&shader_coordinator);
                coordinator.set_download_state(true, None)
            };
            dispatch_shader_update(&controller, &shader_ui, download_started);

            let download_controller = controller.clone();
            let download_coordinator = shader_coordinator.clone();
            let download_ui = shader_ui.clone();
            runtime_handle.spawn(async move {
                let error = crate::shaders::download_shaders_if_needed(&download_config_dir)
                    .await
                    .err()
                    .map(|error| error.to_string());
                let update = {
                    let mut coordinator = lock_shader_coordinator(&download_coordinator);
                    coordinator
                        .complete_download(&download_config_dir.join("shaders"), error.clone())
                };
                if let Some(error) = error {
                    tracing::warn!(%error, "Anime4K shader download failed");
                }
                dispatch_shader_update(&download_controller, &download_ui, update);
            });
        }
        let load_requested_at = {
            let session = session.clone();
            move || lock_session(&session).load_requested_at
        };
        install_renderer(
            ui,
            runtime.render_source(),
            state.clone(),
            load_requested_at,
            controller.clone(),
            shader_coordinator.clone(),
        )?;

        let event_state = state.clone();
        let event_session = session.clone();
        let event_core = core.clone();
        let event_ui = ui.as_weak();
        let event_controller = controller_slot.clone();
        let event_scheduler = ui_state_scheduler.clone();
        let event_discord_rpc = discord_rpc.clone();
        let event_media_session = media_session.clone();
        let event_autohide_task = autohide_task.clone();
        let event_runtime_handle = runtime_handle.clone();
        let event_shader_coordinator = shader_coordinator.clone();
        let event_thumbnails = thumbnails.clone();
        let event_task = runtime_handle.spawn(async move {
            while let Some(event) = event_inbox.recv().await {
                handle_event(
                    event,
                    &event_state,
                    &event_session,
                    &event_core,
                    &event_controller,
                    &event_ui,
                    &event_scheduler,
                    &event_discord_rpc,
                    &event_media_session,
                    &event_autohide_task,
                    &event_runtime_handle,
                    &event_shader_coordinator,
                    &event_thumbnails,
                );
            }
            tracing::debug!("MPV application event pump stopped");
        });
        tracing::info!("native MPV playback initialized");

        let bridge = NativePlaybackBridge {
            controller,
            omniphony_decoder_available,
            core: core.clone(),
            state,
            session,
            statistics_poll,
            discord_rpc,
            media_session,
            autohide_task: autohide_task.clone(),
            runtime_handle,
            shaders: shader_coordinator,
            thumbnails,
            previews,
            capture_directory: Arc::new(capture_directory),
            capture_sequence: Arc::new(AtomicU64::new(1)),
            dropped_subtitle_sequence: Arc::new(AtomicU64::new(1)),
        };
        bridge.install_callbacks(ui, core, navigation);
        Ok(Self {
            runtime,
            thumbnail_runtime,
            preview_runtime,
            bridge,
            event_task,
        })
    }

    pub fn bridge(&self) -> NativePlaybackBridge {
        self.bridge.clone()
    }

    pub fn shutdown(self) -> anyhow::Result<()> {
        self.bridge.cancel_statistics_poll();
        self.bridge.cancel_background_tasks();
        let _ = self.bridge.discord_rpc.disconnect();
        let thumbnail_result = self
            .thumbnail_runtime
            .map(ThumbnailRuntime::shutdown)
            .transpose();
        let preview_result = self
            .preview_runtime
            .map(PreviewRuntime::shutdown)
            .transpose();
        let result = self.runtime.shutdown().map_err(Into::into);
        self.event_task.abort();
        thumbnail_result.context("thumbnail worker did not shut down cleanly")?;
        preview_result.context("hover preview worker did not shut down cleanly")?;
        result
    }
}

impl NativePlaybackBridge {
    pub fn omniphony_decoder_available(&self) -> bool {
        self.omniphony_decoder_available
    }

    /// Handle onto the hover trailer preview engine for UI callback wiring.
    pub fn previews(&self) -> crate::preview_player::PreviewPlayer {
        self.previews.clone()
    }

    pub fn set_spatial_audio_mode(&self, mode: SpatialAudioMode) {
        log_command(
            self.controller
                .send(PlaybackCommand::SetSpatialAudioMode(mode)),
        );
    }

    pub fn configure_omniphony_audio(&self, settings: OmniphonyAudioSettings) {
        log_command(
            self.controller
                .send(PlaybackCommand::ConfigureOmniphonyAudio(settings)),
        );
    }

    pub fn recenter_omniphony_head(&self) {
        log_command(self.controller.send(PlaybackCommand::RecenterOmniphonyHead));
    }

    pub fn stop_for_profile_switch(&self) {
        self.cancel_statistics_poll();
        self.cancel_background_tasks();
        {
            let mut session = lock_session(&self.session);
            cancel_sleep_timer(&mut session);
            if let Some(task) = session.subtitle_sync_task.take() {
                task.abort();
            }
            let next_generation = session.playback_generation.wrapping_add(1);
            let preserved_style = session.subtitle_style.clone();
            let preserved_sync = session.subtitle_sync.clone();
            *session = SessionState {
                playback_generation: next_generation,
                subtitle_style: preserved_style,
                subtitle_sync: preserved_sync,
                ..SessionState::default()
            };
        }
        log_command(self.controller.send(PlaybackCommand::Stop));
        self.thumbnails.leave();
    }

    pub fn current_source(&self) -> Option<String> {
        lock_session(&self.session).url.clone()
    }

    pub fn current_external_subtitle(&self) -> Option<String> {
        let state = read_state(&self.state).clone();
        let session = lock_session(&self.session);
        active_external_subtitle_url(&state, &session.subtitle_catalog)
    }

    pub(crate) fn load_dropped_subtitle(
        &self,
        ui: &slint::Weak<MainWindow>,
        path: PathBuf,
        kind: crate::window_events::DroppedSubtitleKind,
    ) {
        let has_session = {
            let session = lock_session(&self.session);
            session.url.is_some()
        };
        let is_loaded = read_state(&self.state).loaded;
        if !has_session {
            tracing::debug!(
                path = %path.display(),
                "ignoring dropped subtitle because no video is playing"
            );
            return;
        }
        if !is_loaded {
            queue_player_status(
                ui,
                "Video is still loading. Try adding the subtitle again once playback starts.",
            );
            return;
        }

        if let crate::window_events::DroppedSubtitleKind::Unsupported { extension } = kind {
            queue_player_status(
                ui,
                format!(
                    "Subtitle format (.{extension}) is not supported by FFmpeg/libmpv. Convert it to .srt and try again."
                ),
            );
            return;
        }

        let initial_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("subtitle")
            .to_owned();
        if !path.is_file() {
            queue_player_status(
                ui,
                format!("Could not load subtitle '{initial_name}': file not found."),
            );
            return;
        }

        let resolved_path = match crate::window_events::resolve_subtitle_path(&path) {
            Ok(resolved) => resolved,
            Err(message) => {
                queue_player_status(ui, message);
                return;
            }
        };
        let Some(raw_url) = resolved_path.to_str() else {
            queue_player_status(
                ui,
                format!("Could not load subtitle '{initial_name}': path is not valid Unicode."),
            );
            return;
        };
        let url = strip_windows_verbatim_prefix(raw_url);
        let display_name = resolved_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(&url)
            .to_owned();
        let key = normalize_subtitle_key(&resolved_path);

        let existing_track_id = read_state(&self.state)
            .subtitle_tracks
            .iter()
            .find(|track| {
                track
                    .source_url
                    .as_deref()
                    .is_some_and(|source| normalize_subtitle_path_key(source, cfg!(windows)) == key)
            })
            .map(|track| track.id.clone());

        if let Some(track_id) = existing_track_id {
            let pending_empty = {
                let mut session = lock_session(&self.session);
                session.dropped_subtitle_keys.insert(key.clone());
                if session.pending_dropped_subtitles.is_empty() {
                    session.dropped_subtitle_last_key = None;
                    true
                } else {
                    session.dropped_subtitle_last_key = Some(key);
                    false
                }
            };
            if pending_empty {
                log_command(
                    self.controller
                        .send(PlaybackCommand::SetSubtitleTrack(Some(track_id))),
                );
            }
            return;
        }

        let request_id = {
            let mut session = lock_session(&self.session);
            session.dropped_subtitle_last_key = Some(key.clone());
            if !session.dropped_subtitle_keys.insert(key.clone()) {
                tracing::debug!(
                    path = %resolved_path.display(),
                    "subtitle already queued for current episode; waiting to select"
                );
                return;
            }
            let request_id = self
                .dropped_subtitle_sequence
                .fetch_add(1, Ordering::Relaxed);
            session.pending_dropped_subtitles.insert(
                request_id,
                PendingDroppedSubtitle {
                    key: key.clone(),
                    url: url.clone(),
                    display_name: display_name.clone(),
                },
            );
            request_id
        };

        subtitle_origins()
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(url.clone(), DROPPED_SUBTITLE_ORIGIN.to_owned());

        if let Err(error) = self.controller.send(PlaybackCommand::AddSubtitle {
            url: url.clone(),
            title: Some(display_name.clone()),
            language: Some(DROPPED_SUBTITLE_LANGUAGE.to_owned()),
            select: true,
            request_id: Some(request_id),
        }) {
            let mut session = lock_session(&self.session);
            session.pending_dropped_subtitles.remove(&request_id);
            session.dropped_subtitle_keys.remove(&key);
            if session.dropped_subtitle_last_key.as_deref() == Some(key.as_str()) {
                session.dropped_subtitle_last_key = None;
            }
            drop(session);
            subtitle_origins()
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .remove(&url);
            queue_player_status(
                ui,
                format!("Could not load subtitle '{display_name}': {error}"),
            );
        }
    }

    pub fn play_local_file(
        &self,
        ui: &MainWindow,
        navigation: &NavigationController,
        path: &std::path::Path,
        title: &str,
    ) {
        let Some(url) = path.to_str().map(ToOwned::to_owned) else {
            ui.set_error_message("The local media path is not valid Unicode.".into());
            return;
        };
        if !path.is_file() {
            ui.set_error_message("The downloaded media file is no longer available.".into());
            return;
        }
        {
            let mut session = lock_session(&self.session);
            if let Some(task) = session.recovery_task.take() {
                task.abort();
            }
            if let Some(task) = session.tidb_task.take() {
                task.abort();
            }
            if let Some(task) = session.aniskip_task.take() {
                task.abort();
            }
            session.aniskip_segments.clear();
            session.silence_skip_active = false;
            session.last_skip_button_state = None;
            cancel_sleep_timer(&mut session);
            session.playback_generation = session.playback_generation.wrapping_add(1);
            session.url = Some(url.clone());
            session.begin_subtitle_source();
            session.last_time = 0;
            session.last_paused = None;
            session.load_requested_at = Some(Instant::now());
            session.recovery.reset_for_source();
            session.episode_selector_meta_id = None;
            session.episode_selector_video_id = None;
            session.episode_selector_fingerprint = None;
        }
        navigation.dispatch_and_project(ui, NavigationIntent::OpenPlayer);
        ui.set_player_title(title.into());
        ui.set_player_stream_name("Local media".into());
        ui.set_player_is_series(false);
        ui.set_player_loading(true);
        ui.set_player_error("".into());
        ui.set_player_video_frame(slint::Image::default());
        ui.set_player_has_video_frame(false);
        ui.set_player_ab_loop_a(-1.0);
        ui.set_player_ab_loop_b(-1.0);
        log_command(
            self.controller
                .send(PlaybackCommand::SetAbLoop { a: None, b: None }),
        );
        let auth_token = embedded_server_load_token(&url);
        log_command(self.controller.send(PlaybackCommand::Load {
            url,
            start_at: None,
            auth_token,
        }));
    }

    #[cfg_attr(feature = "profiling", hotpath::measure)]
    fn sync_episode_selector(
        &self,
        player: &Player,
        streams: &StreamsBucket,
        ui: &slint::Weak<MainWindow>,
    ) {
        let meta_id = player
            .meta_item
            .as_ref()
            .and_then(|resource| resource.content.as_ref().and_then(Loadable::ready))
            .map(|meta_item| meta_item.preview.id.clone());
        let Some(meta_id) = meta_id else {
            return;
        };
        let active_video_id = selected_player_video_id(player);

        let requested_season = {
            let mut session = lock_session(&self.session);
            if session.episode_selector_meta_id.as_deref() != Some(meta_id.as_str())
                || session.episode_selector_video_id.as_deref() != Some(active_video_id.as_str())
            {
                session.episode_selector_meta_id = Some(meta_id.clone());
                session.episode_selector_video_id = Some(active_video_id);
                session.episode_selector_season =
                    player.series_info.as_ref().map(|info| info.season as i32);
                session.episode_selector_fingerprint = None;
            }
            session.episode_selector_season
        };
        let Some(projection) =
            player_episode_selector_projection(player, streams, requested_season)
        else {
            let mut fingerprint = Fingerprint::new();
            fingerprint.str(&meta_id);
            fingerprint.bool(false);
            let fingerprint = fingerprint.finish();
            {
                let mut session = lock_session(&self.session);
                session.episode_selector_season = None;
                if session.episode_selector_fingerprint == Some(fingerprint) {
                    return;
                }
                session.episode_selector_fingerprint = Some(fingerprint);
            }
            let expected_video_id = selected_player_video_id(player);
            let session = self.session.clone();
            let ui_weak = ui.clone();
            let _ = slint::invoke_from_event_loop(move || {
                let selector_is_current = {
                    let session = lock_session(&session);
                    session.episode_selector_meta_id.as_deref() == Some(meta_id.as_str())
                        && session.episode_selector_video_id.as_deref()
                            == Some(expected_video_id.as_str())
                        && session.episode_selector_season.is_none()
                };
                if selector_is_current && let Some(ui) = ui_weak.upgrade() {
                    clear_player_episode_selector(&ui);
                }
            });
            return;
        };

        {
            let mut session = lock_session(&self.session);
            session.episode_selector_season = Some(projection.active_season);
            if session.episode_selector_fingerprint == Some(projection.fingerprint) {
                return;
            }
            session.episode_selector_fingerprint = Some(projection.fingerprint);
        }

        let expected_meta_id = projection.meta_id.clone();
        let expected_season = projection.active_season;
        let expected_video_id = projection.active_video_id.clone();
        let session = self.session.clone();
        let ui_weak = ui.clone();
        let _ = slint::invoke_from_event_loop(move || {
            let selector_is_current = {
                let session = lock_session(&session);
                session.episode_selector_meta_id.as_deref() == Some(expected_meta_id.as_str())
                    && session.episode_selector_video_id.as_deref()
                        == Some(expected_video_id.as_str())
                    && session.episode_selector_season == Some(expected_season)
            };
            if selector_is_current && let Some(ui) = ui_weak.upgrade() {
                apply_player_episode_selector(&ui, &ui_weak, projection);
            }
        });
    }

    fn select_episode_season(
        &self,
        player: &Player,
        streams: &StreamsBucket,
        season: i32,
        ui: &slint::Weak<MainWindow>,
    ) {
        let Some(projection) = player_episode_selector_projection(player, streams, Some(season))
        else {
            return;
        };
        {
            let mut session = lock_session(&self.session);
            session.episode_selector_meta_id = Some(projection.meta_id);
            session.episode_selector_video_id = Some(projection.active_video_id.clone());
            session.episode_selector_season = Some(projection.active_season);
            session.episode_selector_fingerprint = None;
        }
        self.sync_episode_selector(player, streams, ui);
    }

    fn step_episode_season(
        &self,
        player: &Player,
        streams: &StreamsBucket,
        direction: i32,
        ui: &slint::Weak<MainWindow>,
    ) {
        let requested_season = lock_session(&self.session).episode_selector_season;
        let Some(projection) =
            player_episode_selector_projection(player, streams, requested_season)
        else {
            return;
        };
        let season = crate::models::details::adjacent_series_season(
            &projection.seasons,
            projection.active_season,
            direction,
        );
        self.select_episode_season(player, streams, season, ui);
    }

    #[tracing::instrument(skip_all)]
    #[cfg_attr(feature = "profiling", hotpath::measure)]
    pub fn sync_player(
        &self,
        player: &Player,
        streams: &StreamsBucket,
        addon_names: &[(String, String)],
        ui: &slint::Weak<MainWindow>,
        navigation: &NavigationController,
    ) {
        // Per-model-update while the player is visible, so it is a `debug_span!`
        // for the same reason as the event loop's spans.
        let _span = tracing::debug_span!("sync_player").entered();
        if !navigation.is_player_visible() {
            return;
        }
        let route_revision = navigation.snapshot().revision;
        self.sync_statistics_poll(player);
        if let Some(ui_upgraded) = ui.upgrade() {
            let model_guard = self.core.model().ok();
            let library = model_guard.as_ref().map(|m| &m.ctx.library);
            if let Some(formatted_title) = format_player_title(player, library)
                && ui_upgraded.get_player_title().as_str() != formatted_title
            {
                ui_upgraded.set_player_title(formatted_title.into());
            }
        }
        let Some(Loadable::Ready((stream_urls, converted))) = player.stream.as_ref() else {
            self.sync_episode_selector(player, streams, ui);
            if let Some(Loadable::Err(error)) = player.stream.as_ref() {
                show_player_error(ui, format!("Could not resolve this stream: {error}"));
            }
            return;
        };
        let Some(url) = youtube_watch_url(converted)
            .or_else(|| stream_urls.streaming_url.as_ref().map(ToString::to_string))
        else {
            show_player_error(
                ui,
                "This stream does not provide a playable URL.".to_owned(),
            );
            return;
        };

        if !crate::callbacks::is_safe_http_url(&url) {
            show_player_error(
                ui,
                "Refused stream URL with an unsupported scheme.".to_owned(),
            );
            return;
        }

        let resume_at = resume_time(player);
        let pending_load = {
            let mut session = lock_session(&self.session);
            if navigation.snapshot().revision != route_revision || !navigation.is_player_visible() {
                return;
            }
            if session.url.as_deref() == Some(url.as_str()) {
                None
            } else {
                if let Some(task) = session.tidb_task.take() {
                    task.abort();
                }
                if let Some(task) = session.aniskip_task.take() {
                    task.abort();
                }
                session.aniskip_segments.clear();
                session.silence_skip_active = false;
                session.last_skip_button_state = None;
                if let Some(task) = session.recovery_task.take() {
                    task.abort();
                }
                session.recovery.reset_for_source();
                let preserve_end_timer = session.preserve_end_timer_for_next_load;
                session.preserve_end_timer_for_next_load = false;
                if !preserve_end_timer
                    && session.sleep_timer.as_ref().is_some_and(|timer| {
                        matches!(
                            timer.mode,
                            crate::player_features::SleepMode::EndOfCurrent
                                | crate::player_features::SleepMode::EndOfNext
                        )
                    })
                {
                    cancel_sleep_timer(&mut session);
                }
                session.playback_generation = session.playback_generation.wrapping_add(1);
                session.url = Some(url.clone());
                session.begin_subtitle_source();
                let start_at = session.stream_switch_position.take().or(resume_at);
                session.last_time = start_at.unwrap_or_default().round().max(0.0) as u64;
                session.last_time_dispatch = None;
                session.last_paused = None;
                session.last_video_params = None;
                session.video_hash_resolved = false;
                session.cached_video_hash = None;
                session.load_requested_at = Some(Instant::now());
                session.last_discord_activity = None;
                session.last_discord_projection_at = None;
                session.last_discord_paused = None;
                session.tidb_fetched_id = None;
                session.tidb_segments.clear();
                Some((session.playback_generation, url.clone(), start_at))
            }
        };
        if let Some((generation, url, start_at)) = pending_load {
            log_command(
                self.controller
                    .send(PlaybackCommand::SetAbLoop { a: None, b: None }),
            );
            self.thumbnails.begin_load(generation);
            let auth_token = embedded_server_load_token(&url);
            send_or_show(
                &self.controller,
                PlaybackCommand::Load {
                    url,
                    start_at,
                    auth_token,
                },
                ui,
            );
            let ui_for_update = ui.clone();
            let navigation_for_update = navigation.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if navigation_for_update.snapshot().revision != route_revision
                    || !navigation_for_update.is_player_visible()
                {
                    return;
                }
                if let Some(ui) = ui_for_update.upgrade() {
                    ui.set_player_error("".into());
                    ui.set_player_video_frame(slint::Image::default());
                    ui.set_player_has_video_frame(false);
                    ui.set_player_loading(true);
                    ui.set_player_buffering(false);
                    ui.set_player_buffering_percent(0.0);
                    ui.set_player_ab_loop_a(-1.0);
                    ui.set_player_ab_loop_b(-1.0);
                }
            });
        }
        self.sync_episode_selector(player, streams, ui);
        if !navigation.is_player_visible() {
            return;
        }
        let pending_subtitles = {
            let mut session = lock_session(&self.session);
            session.register_subtitles(collect_player_subtitles(player, addon_names));
            session.take_pending_subtitles()
        };
        let preferred_lang = self
            .core
            .model()
            .ok()
            .and_then(|model| model.ctx.profile.settings.subtitles_language.clone());
        let proxy_external = {
            let session = lock_session(&self.session);
            session
                .url
                .as_deref()
                .is_some_and(|url| embedded_server_load_token(url).is_some())
        };
        send_external_subtitles(
            &self.controller,
            pending_subtitles,
            ui,
            preferred_lang.as_deref(),
            proxy_external,
        );
    }

    fn sync_statistics_poll(&self, player: &Player) {
        let request = player.selected.as_ref().and_then(|selected| {
            let StreamSource::Torrent {
                info_hash,
                file_idx,
                ..
            } = &selected.stream.source
            else {
                return None;
            };
            Some(StatisticsRequest {
                info_hash: info_hash.iter().map(|byte| format!("{byte:02x}")).collect(),
                file_idx: file_idx.unwrap_or_default(),
            })
        });
        let Some(request) = request else {
            self.cancel_statistics_poll();
            return;
        };
        let key = (request.info_hash.clone(), request.file_idx);
        {
            let current = lock_statistics_poll(&self.statistics_poll);
            if current.as_ref().is_some_and(|poll| poll.key == key) {
                return;
            }
        }
        self.cancel_statistics_poll();
        let cancellation = CancellationToken::new();
        *lock_statistics_poll(&self.statistics_poll) = Some(StatisticsPoll {
            key,
            cancellation: cancellation.clone(),
        });
        let core_request = request.clone();
        let core = self.core.clone();
        self.runtime_handle.spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(2));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = cancellation.cancelled() => break,
                    _ = interval.tick() => core.dispatch(RuntimeAction {
                        field: None,
                        action: Action::StreamingServer(
                            ActionStreamingServer::GetStatistics(core_request.clone())
                        ),
                    }),
                }
            }
        });
    }

    fn cancel_statistics_poll(&self) {
        cancel_statistics_poll(&self.statistics_poll);
    }

    pub fn set_thumbnail_previews_enabled(&self, enabled: bool) {
        let current_source = if enabled && read_state(&self.state).loaded {
            let session = lock_session(&self.session);
            session.url.as_ref().map(|url| ThumbnailSource {
                generation: session.playback_generation,
                url: url.clone(),
                initial_position: session.last_time as f64,
            })
        } else {
            None
        };
        self.thumbnails.set_enabled(enabled, current_source);
    }

    /// Preserve same-media playback state across an explicit in-player source
    /// change. The next resolved URL consumes this snapshot exactly once.
    pub fn prepare_stream_switch(&self) {
        let state = read_state(&self.state).clone();
        let mut session = lock_session(&self.session);
        session.stream_switch_position = Some(state.time.max(0.0));
        session.pending_pause_restore = Some(state.paused);
        session.last_time = state.time.round().max(0.0) as u64;
        session.recovery.reset_for_source();
    }

    fn cancel_background_tasks(&self) {
        let mut session = lock_session(&self.session);
        if let Some(task) = session.tidb_task.take() {
            task.abort();
        }
        if let Some(task) = session.aniskip_task.take() {
            task.abort();
        }
        if let Some(task) = session.subtitle_sync_task.take() {
            task.abort();
        }
        session.stream_switch_position = None;
        session.pending_pause_restore = None;
        if let Some(task) = session.recovery_task.take() {
            task.abort();
        }
        cancel_sleep_timer(&mut session);
        drop(session);
        if let Some(task) = lock_autohide_task(&self.autohide_task).take() {
            task.abort();
        }
    }
}

#[cfg(test)]
mod player_title_tests {
    use super::format_player_title;
    use stremio_core::{
        models::{
            common::{Loadable, ResourceLoadable},
            player::{Player, Selected},
        },
        types::{
            addon::{ResourcePath, ResourceRequest},
            library::{LibraryBucket, LibraryItem, LibraryItemState},
            resource::{
                MetaItem, MetaItemBehaviorHints, MetaItemPreview, SeriesInfo, Stream, StreamSource,
                Video,
            },
        },
    };
    use url::Url;

    fn mock_stream() -> Stream {
        Stream {
            source: StreamSource::Url {
                url: Url::parse("https://example.com/video.mp4").expect("valid stream URL"),
            },
            name: None,
            description: None,
            thumbnail: None,
            subtitles: vec![],
            behavior_hints: Default::default(),
        }
    }

    fn mock_request(resource: &str, r#type: &str, id: &str) -> ResourceRequest {
        ResourceRequest::new(
            Url::parse("https://example.com/manifest.json").expect("valid manifest URL"),
            ResourcePath::without_extra(resource, r#type, id),
        )
    }

    fn mock_player_with_meta(
        meta_name: &str,
        is_movie: bool,
        videos: Vec<Video>,
        video_id: &str,
    ) -> Player {
        let default_video_id = if is_movie {
            Some(video_id.to_string())
        } else {
            None
        };

        let meta_item = MetaItem {
            preview: MetaItemPreview {
                id: "tt12345".to_string(),
                r#type: if is_movie { "movie" } else { "series" }.to_string(),
                name: meta_name.to_string(),
                poster: None,
                background: None,
                logo: None,
                description: None,
                release_info: None,
                runtime: None,
                released: None,
                poster_shape: Default::default(),
                links: vec![],
                trailer_streams: vec![],
                behavior_hints: MetaItemBehaviorHints {
                    default_video_id,
                    ..Default::default()
                },
            },
            videos,
        };

        let media_type = if is_movie { "movie" } else { "series" };
        let stream_request = mock_request("stream", media_type, video_id);
        let meta_request = mock_request("meta", media_type, "tt12345");

        let selected = Selected {
            stream: mock_stream(),
            stream_request: Some(stream_request),
            meta_request: Some(meta_request.clone()),
            subtitles_path: None,
        };

        Player {
            selected: Some(selected),
            meta_item: Some(ResourceLoadable {
                request: meta_request,
                content: Some(Loadable::Ready(meta_item)),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn movie_title_returns_meta_name() {
        let player = mock_player_with_meta("Tenet", true, vec![], "tt6723592");
        let title = format_player_title(&player, None);
        assert_eq!(title, Some("Tenet".to_string()));
    }

    #[test]
    fn series_episode_formats_with_title_and_season_episode() {
        let video = Video {
            id: "tt12345:1:1".to_string(),
            title: "Pilot".to_string(),
            released: None,
            overview: None,
            thumbnail: None,
            streams: vec![],
            series_info: Some(SeriesInfo {
                season: 1,
                episode: 1,
            }),
            trailer_streams: vec![],
        };
        let player = mock_player_with_meta("Breaking Bad", false, vec![video], "tt12345:1:1");
        let title = format_player_title(&player, None);
        assert_eq!(title, Some("Breaking Bad · S1E1 · Pilot".to_string()));
    }

    #[test]
    fn series_episode_title_is_kept_when_default_video_id_is_present() {
        let video = Video {
            id: "tt12345:1:1".to_string(),
            title: "The Old Grist Mill".to_string(),
            released: None,
            overview: None,
            thumbnail: None,
            streams: vec![],
            series_info: Some(SeriesInfo {
                season: 1,
                episode: 1,
            }),
            trailer_streams: vec![],
        };
        let mut player =
            mock_player_with_meta("Over the Garden Wall", false, vec![video], "tt12345:1:1");
        if let Some(Loadable::Ready(meta_item)) =
            player.meta_item.as_mut().and_then(|m| m.content.as_mut())
        {
            meta_item.preview.behavior_hints.default_video_id = Some("tt12345:1:1".to_string());
        }
        let title = format_player_title(&player, None);
        assert_eq!(
            title,
            Some("Over the Garden Wall · S1E1 · The Old Grist Mill".to_string())
        );
    }

    #[test]
    fn series_episode_without_unique_title_formats_season_episode() {
        let video = Video {
            id: "tt12345:1:2".to_string(),
            title: "Breaking Bad".to_string(),
            released: None,
            overview: None,
            thumbnail: None,
            streams: vec![],
            series_info: Some(SeriesInfo {
                season: 1,
                episode: 2,
            }),
            trailer_streams: vec![],
        };
        let player = mock_player_with_meta("Breaking Bad", false, vec![video], "tt12345:1:2");
        let title = format_player_title(&player, None);
        assert_eq!(title, Some("Breaking Bad · S1E2".to_string()));
    }

    #[test]
    fn fallback_to_library_item_name_when_meta_not_ready() {
        let stream_request = mock_request("stream", "series", "tt999:1:1");
        let selected = Selected {
            stream: mock_stream(),
            stream_request: Some(stream_request),
            meta_request: None,
            subtitles_path: None,
        };
        let player = Player {
            selected: Some(selected),
            ..Default::default()
        };
        let mut library = LibraryBucket::new(None, vec![]);
        library.items.insert(
            "tt999".to_string(),
            LibraryItem {
                id: "tt999".to_string(),
                r#type: "series".to_string(),
                name: "The Mandalorian".to_string(),
                poster: None,
                poster_shape: Default::default(),
                removed: false,
                temp: false,
                ctime: None,
                mtime: chrono::Utc::now(),
                state: LibraryItemState::default(),
                behavior_hints: Default::default(),
            },
        );

        let title = format_player_title(&player, Some(&library));
        assert_eq!(title, Some("The Mandalorian · S1E1".to_string()));
    }
}
