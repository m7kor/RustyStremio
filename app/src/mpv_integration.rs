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

fn select_subtitle_sync_pair(
    state: &PlaybackState,
    session: &SessionState,
) -> Option<(String, String)> {
    let active_origin = core_env::embedded_server_origin();
    let target = active_external_subtitle_url(state, &session.subtitle_catalog)?;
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

fn schedule_subtitle_auto_sync(
    session: Arc<Mutex<SessionState>>,
    state_slot: SharedPlaybackState,
    controller: PlaybackController,
    core: Arc<Runtime<DesktopEnv, AppModel>>,
    weak: slint::Weak<MainWindow>,
    force_once: bool,
) {
    let state_snapshot = read_state(&state_slot).clone();
    let (generation, recheck, media_url, embedded_ordinal, target_and_ref) = {
        let mut guard = lock_session(&session);
        if let Some(task) = guard.subtitle_sync_task.take() {
            task.abort();
        }
        let target_url = active_external_subtitle_url(&state_snapshot, &guard.subtitle_catalog);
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
    if reference_url.is_none() && embedded_ordinal.is_none() {
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_player_subtitle_sync_status("No reference track available".into());
            }
        });
        return;
    }

    let task_session = session.clone();
    let handle = tokio::spawn(async move {
        let mut is_first_pass = true;
        loop {
            {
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
            }
            is_first_pass = false;
            let weak_status = weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak_status.upgrade() {
                    ui.set_player_subtitle_sync_status("Syncing…".into());
                }
            });
            let result = if let (Some(media_path), Some(ordinal)) =
                (media_url.as_deref(), embedded_ordinal)
            {
                match crate::subtitle_sync::compute_offset_against_embedded(
                    media_path,
                    ordinal,
                    &target_url,
                )
                .await
                {
                    Ok(est) => Ok(est),
                    Err(embedded_err) => {
                        if let Some(ref ref_url) = reference_url {
                            tracing::debug!(error = %embedded_err, "embedded subtitle reference unavailable; falling back to external reference");
                            crate::subtitle_sync::compute_offset_from_sources(ref_url, &target_url)
                                .await
                        } else {
                            Err(embedded_err)
                        }
                    }
                }
            } else if let Some(ref ref_url) = reference_url {
                crate::subtitle_sync::compute_offset_from_sources(ref_url, &target_url).await
            } else {
                Err("No reference track available".to_owned())
            };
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
                    let status = format!(
                        "Synced: {} ({} cues)",
                        crate::subtitle_sync::format_offset_seconds(est.offset_ms),
                        est.matched_cues
                    );
                    let weak_ui = weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_ui.upgrade() {
                            ui.set_player_subtitle_delay_seconds(secs);
                            ui.set_player_subtitle_sync_status(status.into());
                        }
                    });
                }
                Err(reason) => {
                    let weak_ui = weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_ui.upgrade() {
                            ui.set_player_subtitle_sync_status(reason.into());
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

    fn parental_block_message(player: &Player) -> Option<&'static str> {
        let active_role = crate::profiles::cached_active_role();
        if active_role != crate::profiles::ProfileRole::Kids {
            return None;
        }
        let content_rating = player
            .meta_item
            .as_ref()
            .and_then(|resource| resource.content.as_ref().and_then(Loadable::ready))
            .and_then(|meta| {
                meta.preview.links.iter().find_map(|link| {
                    let cat = link.category.to_ascii_lowercase();
                    (cat == "certification" || cat == "rating" || cat == "content_rating")
                        .then_some(link.name.as_str())
                })
            });
        (crate::profiles::parental_decision(active_role, content_rating)
            == crate::profiles::ParentalDecision::RequireOwnerPin)
            .then_some(
                "Parental control: this title requires an Owner profile or verified family rating.",
            )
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
        if let Some(reason) = Self::parental_block_message(player) {
            show_player_error(ui, reason.to_owned());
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

    fn install_callbacks(
        &self,
        ui: &MainWindow,
        core: &Arc<Runtime<DesktopEnv, AppModel>>,
        navigation: NavigationController,
    ) {
        let pip_controller = Rc::new(RefCell::new(
            crate::player_features::PipController::default(),
        ));

        ui.on_player_activity({
            let bridge = self.clone();
            let weak_ui = ui.as_weak();
            move || {
                if let Some(ui) = weak_ui.upgrade() {
                    reset_autohide_timer(&ui, &bridge.autohide_task, &bridge.runtime_handle);
                }
            }
        });

        ui.on_player_toggle_pause({
            let controller = self.controller.clone();
            move || log_command(controller.send(PlaybackCommand::TogglePaused))
        });

        ui.on_player_seek({
            let controller = self.controller.clone();
            let state = self.state.clone();
            let session = self.session.clone();
            let core = core.clone();
            move |progress| {
                let state = read_state(&state).clone();
                let time = state.duration * f64::from(progress.clamp(0.0, 1.0));
                log_command(controller.send(PlaybackCommand::SeekAbsolute(time)));
                lock_session(&session).last_time = time.round().max(0.0) as u64;
                dispatch_player(
                    &core,
                    ActionPlayer::Seek {
                        time: secs_to_core_millis(time),
                        duration: secs_to_core_millis(state.duration),
                        device: PLAYER_DEVICE.to_owned(),
                    },
                );
            }
        });

        ui.on_player_seek_relative({
            let controller = self.controller.clone();
            let state = self.state.clone();
            let session = self.session.clone();
            let core = core.clone();
            move |seconds| {
                let state = read_state(&state).clone();
                let time = (state.time + f64::from(seconds)).clamp(0.0, state.duration.max(0.0));
                log_command(controller.send(PlaybackCommand::SeekRelative(f64::from(seconds))));
                lock_session(&session).last_time = time.round().max(0.0) as u64;
                dispatch_player(
                    &core,
                    ActionPlayer::Seek {
                        time: secs_to_core_millis(time),
                        duration: secs_to_core_millis(state.duration),
                        device: PLAYER_DEVICE.to_owned(),
                    },
                );
            }
        });

        ui.on_player_change_volume({
            let controller = self.controller.clone();
            move |volume| {
                log_command(controller.send(PlaybackCommand::SetVolume(f64::from(volume))))
            }
        });

        ui.on_player_toggle_mute({
            let controller = self.controller.clone();
            let state = self.state.clone();
            move || {
                let muted = !read_state(&state).muted;
                log_command(controller.send(PlaybackCommand::SetMuted(muted)));
            }
        });

        ui.on_player_change_audio({
            let controller = self.controller.clone();
            let state = self.state.clone();
            let core = core.clone();
            move |index| {
                let track = usize::try_from(index)
                    .ok()
                    .and_then(|index| read_state(&state).audio_tracks.get(index).cloned());
                let track_id = track.as_ref().map(|track| track.id.clone());
                log_command(controller.send(PlaybackCommand::SetAudioTrack(track_id)));
                update_stream_state(&core, |stream_state| {
                    stream_state.audio_track = track.map(|track| AudioTrack {
                        id: track.id,
                        language: track.language,
                    });
                });
            }
        });

        ui.on_player_add_subtitle_file({
            let weak = ui.as_weak();
            let bridge = self.clone();
            move || {
                let weak = weak.clone();
                let bridge = bridge.clone();
                std::thread::spawn(move || {
                    let Some(path) = pick_subtitle_file_dialog() else {
                        return;
                    };
                    let kind = crate::window_events::classify_dropped_subtitle(&path)
                        .unwrap_or(crate::window_events::DroppedSubtitleKind::Supported);
                    let weak_for_load = weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        bridge.load_dropped_subtitle(&weak_for_load, path, kind);
                    });
                });
            }
        });

        ui.on_player_change_subtitle({
            let controller = self.controller.clone();
            let state = self.state.clone();
            let session = self.session.clone();
            let core = core.clone();
            move |index| {
                lock_session(&session).pending_restore_subtitle_id = None;
                let track = usize::try_from(index)
                    .ok()
                    .and_then(|index| read_state(&state).subtitle_tracks.get(index).cloned());
                let track_id = track.as_ref().map(|track| track.id.clone());
                log_command(controller.send(PlaybackCommand::SetSubtitleTrack(track_id)));
                update_stream_state(&core, |stream_state| {
                    stream_state.subtitle_track = track.map(|track| SubtitleTrack {
                        id: track.id,
                        embedded: !track.external,
                        language: track.language,
                    });
                });
            }
        });

        ui.on_player_change_subtitle_delay({
            let controller = self.controller.clone();
            let core = core.clone();
            let session = self.session.clone();
            let weak = ui.as_weak();
            move |seconds| {
                let milliseconds = (f64::from(seconds) * 1_000.0).round() as i64;
                log_command(controller.send(PlaybackCommand::SetSubtitleDelay(milliseconds)));
                update_stream_state(&core, |stream_state| {
                    stream_state.subtitle_delay = Some(milliseconds);
                });
                let auto_enabled = {
                    let mut guard = lock_session(&session);
                    guard.subtitle_sync_manual_override = true;
                    guard.subtitle_sync.auto_sync
                };
                if auto_enabled && let Some(ui) = weak.upgrade() {
                    ui.set_player_subtitle_sync_status("Manual override (F5 resets)".into());
                }
            }
        });

        ui.on_player_change_subtitle_size({
            let controller = self.controller.clone();
            let core = core.clone();
            move |percent| {
                let percent = percent.clamp(50.0, 250.0);
                log_command(controller.send(PlaybackCommand::SetSubtitleScale(
                    f64::from(percent) / 100.0,
                )));
                update_stream_state(&core, |stream_state| {
                    stream_state.subtitle_size = Some(percent);
                });
            }
        });

        ui.on_player_change_subtitle_offset({
            let controller = self.controller.clone();
            let core = core.clone();
            move |percent| {
                let percent = percent.clamp(0.0, 100.0);
                log_command(
                    controller.send(PlaybackCommand::SetSubtitlePosition(f64::from(
                        100.0 - percent,
                    ))),
                );
                update_stream_state(&core, |stream_state| {
                    stream_state.subtitle_offset = Some(percent);
                });
            }
        });

        ui.on_player_change_subtitle_font({
            let controller = self.controller.clone();
            let session = self.session.clone();
            move |idx| {
                let font = crate::subtitle_sync::SUBTITLE_FONT_OPTIONS
                    .get(idx.max(0) as usize)
                    .copied()
                    .unwrap_or("")
                    .to_owned();
                let style = {
                    let mut guard = lock_session(&session);
                    guard.subtitle_style.font = font;
                    guard.subtitle_style.override_ass = true;
                    guard.subtitle_style.sanitized()
                };
                apply_subtitle_style_to_mpv(&controller, &style);
                tokio::spawn(crate::subtitle_sync::save_style_for_active_profile(style));
            }
        });

        ui.on_player_change_subtitle_text_color({
            let controller = self.controller.clone();
            let session = self.session.clone();
            move |idx| {
                let color = crate::subtitle_sync::SUBTITLE_TEXT_COLORS
                    .get(idx.max(0) as usize)
                    .copied()
                    .unwrap_or("#FFFFFF")
                    .to_owned();
                let style = {
                    let mut guard = lock_session(&session);
                    guard.subtitle_style.text_color = color;
                    guard.subtitle_style.override_ass = true;
                    guard.subtitle_style.sanitized()
                };
                apply_subtitle_style_to_mpv(&controller, &style);
                tokio::spawn(crate::subtitle_sync::save_style_for_active_profile(style));
            }
        });

        ui.on_player_change_subtitle_border_color({
            let controller = self.controller.clone();
            let session = self.session.clone();
            move |idx| {
                let color = crate::subtitle_sync::SUBTITLE_BORDER_COLORS
                    .get(idx.max(0) as usize)
                    .copied()
                    .unwrap_or("#000000")
                    .to_owned();
                let style = {
                    let mut guard = lock_session(&session);
                    guard.subtitle_style.border_color = color;
                    guard.subtitle_style.override_ass = true;
                    guard.subtitle_style.sanitized()
                };
                apply_subtitle_style_to_mpv(&controller, &style);
                tokio::spawn(crate::subtitle_sync::save_style_for_active_profile(style));
            }
        });

        ui.on_player_change_subtitle_border_size({
            let controller = self.controller.clone();
            let session = self.session.clone();
            move |size| {
                let style = {
                    let mut guard = lock_session(&session);
                    guard.subtitle_style.border_size = size;
                    guard.subtitle_style.override_ass = true;
                    guard.subtitle_style.sanitized()
                };
                apply_subtitle_style_to_mpv(&controller, &style);
                tokio::spawn(crate::subtitle_sync::save_style_for_active_profile(style));
            }
        });

        ui.on_player_change_subtitle_shadow_offset({
            let controller = self.controller.clone();
            let session = self.session.clone();
            move |offset| {
                let style = {
                    let mut guard = lock_session(&session);
                    guard.subtitle_style.shadow_offset = offset;
                    guard.subtitle_style.override_ass = true;
                    guard.subtitle_style.sanitized()
                };
                apply_subtitle_style_to_mpv(&controller, &style);
                tokio::spawn(crate::subtitle_sync::save_style_for_active_profile(style));
            }
        });

        ui.on_player_change_subtitle_back_color({
            let controller = self.controller.clone();
            let session = self.session.clone();
            move |idx| {
                let color = crate::subtitle_sync::SUBTITLE_BACK_COLORS
                    .get(idx.max(0) as usize)
                    .copied()
                    .unwrap_or("#000000")
                    .to_owned();
                let style = {
                    let mut guard = lock_session(&session);
                    guard.subtitle_style.back_color = color;
                    guard.subtitle_style.override_ass = true;
                    guard.subtitle_style.sanitized()
                };
                apply_subtitle_style_to_mpv(&controller, &style);
                tokio::spawn(crate::subtitle_sync::save_style_for_active_profile(style));
            }
        });

        ui.on_player_change_subtitle_back_opacity({
            let controller = self.controller.clone();
            let session = self.session.clone();
            move |opacity| {
                let style = {
                    let mut guard = lock_session(&session);
                    guard.subtitle_style.back_opacity = opacity;
                    guard.subtitle_style.override_ass = true;
                    guard.subtitle_style.sanitized()
                };
                apply_subtitle_style_to_mpv(&controller, &style);
                tokio::spawn(crate::subtitle_sync::save_style_for_active_profile(style));
            }
        });

        ui.on_player_toggle_subtitle_override_ass({
            let controller = self.controller.clone();
            let session = self.session.clone();
            move |enabled| {
                let style = {
                    let mut guard = lock_session(&session);
                    guard.subtitle_style.override_ass = enabled;
                    guard.subtitle_style.sanitized()
                };
                apply_subtitle_style_to_mpv(&controller, &style);
                tokio::spawn(crate::subtitle_sync::save_style_for_active_profile(style));
            }
        });

        ui.on_settings_change_subtitle_style_panel({
            let session = self.session.clone();
            let weak = ui.as_weak();
            move |enabled| {
                let style = {
                    let mut guard = lock_session(&session);
                    guard.subtitle_style.show_style_panel = enabled;
                    guard.subtitle_style.sanitized()
                };
                if let Some(ui) = weak.upgrade() {
                    ui.set_player_subtitle_show_style_panel(enabled);
                }
                tokio::spawn(crate::subtitle_sync::save_style_for_active_profile(style));
            }
        });

        ui.on_player_reset_subtitle_style({
            let controller = self.controller.clone();
            let session = self.session.clone();
            let weak = ui.as_weak();
            move || {
                let style = {
                    let mut guard = lock_session(&session);
                    let show_style_panel = guard.subtitle_style.show_style_panel;
                    let reset = crate::subtitle_sync::SubtitleStyle {
                        show_style_panel,
                        ..Default::default()
                    };
                    guard.subtitle_style = reset.clone();
                    reset
                };
                apply_subtitle_style_to_mpv(&controller, &style);
                if let Some(ui) = weak.upgrade() {
                    project_subtitle_style_to_ui(&ui, &style);
                }
                tokio::spawn(crate::subtitle_sync::save_style_for_active_profile(style));
            }
        });

        ui.on_player_toggle_subtitle_auto_sync({
            let controller = self.controller.clone();
            let session = self.session.clone();
            let state = self.state.clone();
            let core = core.clone();
            let weak = ui.as_weak();
            move |enabled| {
                let settings = {
                    let mut guard = lock_session(&session);
                    guard.subtitle_sync.auto_sync = enabled;
                    if enabled {
                        guard.subtitle_sync_manual_override = false;
                    }
                    if let Some(task) = guard.subtitle_sync_task.take() {
                        task.abort();
                    }
                    guard.subtitle_sync.clone()
                };
                tokio::spawn(crate::subtitle_sync::save_sync_for_active_profile(
                    settings.clone(),
                ));
                if enabled {
                    schedule_subtitle_auto_sync(
                        session.clone(),
                        state.clone(),
                        controller.clone(),
                        core.clone(),
                        weak.clone(),
                        false,
                    );
                } else if let Some(ui) = weak.upgrade() {
                    ui.set_player_subtitle_sync_status("Auto-sync off".into());
                }
            }
        });

        ui.on_player_toggle_subtitle_sync_recheck({
            let controller = self.controller.clone();
            let session = self.session.clone();
            let state = self.state.clone();
            let core = core.clone();
            let weak = ui.as_weak();
            move |enabled| {
                let (settings, auto_active) = {
                    let mut guard = lock_session(&session);
                    guard.subtitle_sync.recheck_every_3m = enabled;
                    (guard.subtitle_sync.clone(), guard.subtitle_sync.auto_sync)
                };
                tokio::spawn(crate::subtitle_sync::save_sync_for_active_profile(settings));
                if auto_active {
                    schedule_subtitle_auto_sync(
                        session.clone(),
                        state.clone(),
                        controller.clone(),
                        core.clone(),
                        weak.clone(),
                        false,
                    );
                }
            }
        });

        ui.on_player_run_subtitle_sync_now({
            let controller = self.controller.clone();
            let session = self.session.clone();
            let state = self.state.clone();
            let core = core.clone();
            let weak = ui.as_weak();
            move || {
                {
                    let mut guard = lock_session(&session);
                    guard.subtitle_sync_manual_override = false;
                }
                schedule_subtitle_auto_sync(
                    session.clone(),
                    state.clone(),
                    controller.clone(),
                    core.clone(),
                    weak.clone(),
                    true,
                );
            }
        });

        ui.on_player_change_audio_delay({
            let controller = self.controller.clone();
            let core = core.clone();
            move |seconds| {
                let milliseconds = (f64::from(seconds) * 1_000.0).round() as i64;
                log_command(controller.send(PlaybackCommand::SetAudioDelay(milliseconds)));
                update_stream_state(&core, |stream_state| {
                    stream_state.audio_delay = Some(milliseconds);
                });
            }
        });

        ui.on_player_change_speed({
            let controller = self.controller.clone();
            let core = core.clone();
            move |speed| {
                log_command(controller.send(PlaybackCommand::SetSpeed(f64::from(speed))));
                update_stream_state(&core, |stream_state| {
                    stream_state.playback_speed = Some(speed);
                });
            }
        });

        ui.on_player_change_video_scale({
            let controller = self.controller.clone();
            move |mode| {
                let mode = u8::try_from(mode).unwrap_or_default() % 3;
                log_command(controller.send(PlaybackCommand::SetVideoScale(mode)));
            }
        });

        ui.on_player_change_shader_preset({
            let controller = self.controller.clone();
            let ui_weak = ui.as_weak();
            let shader_coordinator = self.shaders.clone();
            move |preset_idx| {
                let preset = crate::shaders::preset_from_ui(preset_idx);
                let update = {
                    let mut coordinator = lock_shader_coordinator(&shader_coordinator);
                    coordinator.select(preset)
                };
                let Some(update) = update else {
                    return;
                };
                dispatch_shader_update(&controller, &ui_weak, update);

                let mut cfg = crate::config::load_config();
                cfg.active_shader_preset = preset as u8;
                cfg.shaders_enabled = preset != crate::shaders::ShaderPreset::Off;
                crate::config::save_config(&cfg);
            }
        });

        ui.on_player_set_ab_loop_point({
            let controller = self.controller.clone();
            let state = self.state.clone();
            let weak = ui.as_weak();
            move |action| {
                let snapshot = read_state(&state).clone();
                let time = snapshot.time.max(0.0);
                let (a, b) = match action {
                    0 => {
                        let b = snapshot.ab_loop_b.filter(|b| *b - time >= 0.25);
                        (Some(time), b)
                    }
                    1 => {
                        let Some(a) = snapshot.ab_loop_a else {
                            queue_player_status(&weak, "Set point A before point B");
                            return;
                        };
                        if time - a < 0.25 {
                            queue_player_status(
                                &weak,
                                "Point B must be at least 0.25 seconds after A",
                            );
                            return;
                        }
                        (Some(a), Some(time))
                    }
                    2 => (None, None),
                    _ => return,
                };
                log_command(controller.send(PlaybackCommand::SetAbLoop { a, b }));
            }
        });

        ui.on_player_set_sleep_timer({
            let controller = self.controller.clone();
            let session = self.session.clone();
            let runtime_handle = self.runtime_handle.clone();
            let weak = ui.as_weak();
            move |value| {
                let mode = crate::player_features::SleepMode::from_ui_value(value);
                {
                    let mut current = lock_session(&session);
                    cancel_sleep_timer(&mut current);
                }
                let Some(mode) = mode else {
                    if let Some(ui) = weak.upgrade() {
                        ui.set_player_sleep_timer_label("".into());
                        ui.set_player_status_message("Sleep timer cancelled".into());
                    }
                    return;
                };

                let timer = crate::player_features::SleepTimerState::new(mode);
                let cancellation = timer.cancellation.clone();
                let label = timer.mode.label();
                lock_session(&session).sleep_timer = Some(timer);
                if let Some(ui) = weak.upgrade() {
                    ui.set_player_sleep_timer_label(label.into());
                    ui.set_player_status_message("Sleep timer set".into());
                }

                let crate::player_features::SleepMode::After(duration) = mode else {
                    return;
                };
                let controller = controller.clone();
                let session_for_task = session.clone();
                let weak_for_task = weak.clone();
                let task = runtime_handle.spawn(async move {
                    tokio::select! {
                        _ = cancellation.cancelled() => return,
                        _ = tokio::time::sleep(duration) => {}
                    }
                    log_command(controller.send(PlaybackCommand::SetPaused(true)));
                    {
                        let mut current = lock_session(&session_for_task);
                        current.sleep_timer = None;
                        current.sleep_task = None;
                    }
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = weak_for_task.upgrade() {
                            ui.set_player_sleep_timer_label("".into());
                            ui.set_player_status_message("Sleep timer finished".into());
                        }
                    });
                });
                lock_session(&session).sleep_task = Some(task);
            }
        });

        ui.on_player_capture_frame({
            let controller = self.controller.clone();
            let directory = self.capture_directory.clone();
            let sequence = self.capture_sequence.clone();
            let weak = ui.as_weak();
            move || {
                let Some(ui) = weak.upgrade() else {
                    return;
                };
                let request_id = sequence.fetch_add(1, Ordering::Relaxed);
                let episode = ui.get_player_active_video_id();
                let path = crate::player_features::capture_path(
                    directory.as_path(),
                    ui.get_player_title().as_str(),
                    (!episode.is_empty()).then_some(episode.as_str()),
                    chrono::Utc::now(),
                    request_id,
                );
                log_command(controller.send(PlaybackCommand::CaptureFrame {
                    request_id,
                    path,
                    include_subtitles: true,
                }));
            }
        });

        ui.on_player_reveal_last_capture({
            let session = self.session.clone();
            move || {
                let path = lock_session(&session).last_capture_path.clone();
                let Some(path) = path else {
                    return;
                };
                let reveal_target = path.parent().unwrap_or(path.as_path());
                if let Err(error) = open::that(reveal_target) {
                    tracing::error!(%error, path = %reveal_target.display(), "failed to reveal frame capture");
                }
            }
        });

        ui.on_player_cycle_hdr_mode({
            let controller = self.controller.clone();
            let weak = ui.as_weak();
            move || {
                let Some(ui) = weak.upgrade() else {
                    return;
                };
                let (mode, index) = match ui.get_player_hdr_mode() {
                    0 => (HdrMode::Passthrough, 1),
                    1 => (HdrMode::ToneMap, 2),
                    2 => (HdrMode::Disabled, 3),
                    _ => (HdrMode::Auto, 0),
                };
                ui.set_player_hdr_mode(index);
                log_command(controller.send(PlaybackCommand::SetHdrMode(mode)));
            }
        });

        ui.on_player_toggle_pip({
            let weak = ui.as_weak();
            let pip_controller = pip_controller.clone();
            move || {
                let Some(ui) = weak.upgrade() else {
                    return;
                };
                let active = ui
                    .window()
                    .with_winit_window(|window| pip_controller.borrow_mut().toggle(window))
                    .unwrap_or(false);
                ui.set_player_pip_active(active);
                ui.set_is_fullscreen(false);
                ui.invoke_close_player_menus();
            }
        });

        ui.on_player_retry_playback({
            let controller = self.controller.clone();
            let state = self.state.clone();
            let session = self.session.clone();
            let weak = ui.as_weak();
            move || {
                let snapshot = read_state(&state).clone();
                let (url, last_time) = {
                    let current = lock_session(&session);
                    (current.url.clone(), current.last_time)
                };
                let Some(url) = url else {
                    return;
                };
                let start_at =
                    (snapshot.duration > 0.0).then_some(last_time.saturating_sub(3) as f64);
                if let Some(ui) = weak.upgrade() {
                    ui.set_player_error("".into());
                    ui.set_player_loading(true);
                    ui.set_player_status_message("Retrying the same source…".into());
                }
                let auth_token = embedded_server_load_token(&url);
                log_command(controller.send(PlaybackCommand::Load {
                    url,
                    start_at,
                    auth_token,
                }));
            }
        });

        ui.on_player_choose_another_stream({
            let weak = ui.as_weak();
            move || {
                if let Some(ui) = weak.upgrade() {
                    ui.invoke_player_close();
                }
            }
        });

        ui.on_player_return_to_details({
            let weak = ui.as_weak();
            move || {
                if let Some(ui) = weak.upgrade() {
                    ui.set_detail_in_stream_view(false);
                    ui.invoke_player_close();
                }
            }
        });

        ui.on_player_seek_hover({
            let state = self.state.clone();
            let thumbnails = self.thumbnails.clone();
            move |progress| {
                let duration = read_state(&state).duration;
                thumbnails.hover(progress, duration);
            }
        });

        ui.on_player_seek_leave({
            let thumbnails = self.thumbnails.clone();
            move || thumbnails.leave()
        });

        ui.on_player_copy_stream_link({
            let session = self.session.clone();
            move || {
                let url = lock_session(&session).url.clone();
                let Some(url) = url else {
                    tracing::warn!("cannot copy stream link before a stream is loaded");
                    return;
                };
                match arboard::Clipboard::new().and_then(|mut clipboard| clipboard.set_text(url)) {
                    Ok(()) => tracing::info!("stream link copied to clipboard"),
                    Err(error) => tracing::error!(%error, "failed to copy stream link"),
                }
            }
        });

        ui.on_player_copy_magnet_link({
            let core = core.clone();
            move || {
                let link = core.model().ok().and_then(|model| {
                    let selected = model.player.selected.as_ref()?;
                    let deep_links = stremio_core::deep_links::StreamDeepLinks::from((
                        &selected.stream,
                        model.streaming_server.base_url.as_ref(),
                        &model.ctx.profile.settings,
                    ));
                    deep_links.external_player.magnet.clone().or_else(|| {
                        if let StreamSource::Torrent { info_hash, .. } = &selected.stream.source {
                            Some(format!("magnet:?xt=urn:btih:{}", hex::encode(info_hash)))
                        } else {
                            None
                        }
                    })
                });
                let Some(link) = link else {
                    tracing::warn!("no magnet link is available for the current stream");
                    return;
                };
                match arboard::Clipboard::new().and_then(|mut clipboard| clipboard.set_text(link)) {
                    Ok(()) => tracing::info!("magnet link copied to clipboard"),
                    Err(error) => tracing::error!(%error, "failed to copy magnet link"),
                }
            }
        });

        ui.on_player_download_subs({
            let session = self.session.clone();
            let state = self.state.clone();
            move || {
                let snapshot = read_state(&state).clone();
                let subtitle_url = {
                    let guard = lock_session(&session);
                    active_external_subtitle_url(&snapshot, &guard.subtitle_catalog)
                };
                let Some(subtitle_url) = subtitle_url else {
                    tracing::warn!("no downloadable external subtitle is loaded");
                    return;
                };
                if let Err(error) = crate::callbacks::open_safe_http_url(&subtitle_url) {
                    tracing::error!(%error, %subtitle_url, "failed to open subtitle URL");
                }
            }
        });

        ui.on_player_open_external_player({
            let core = core.clone();
            let weak = ui.as_weak();
            let session = self.session.clone();
            let state = self.state.clone();
            let controller = self.controller.clone();
            move || {
                let preferred_player = core
                    .model()
                    .ok()
                    .and_then(|model| model.ctx.profile.settings.player_type.clone());
                if let Ok(model) = core.model()
                    && let Some(reason) = Self::parental_block_message(&model.player)
                {
                    show_player_error(&weak, reason.to_owned());
                    return;
                }
                let snapshot = read_state(&state).clone();
                let (url, start_secs, sub_url) = {
                    let guard = lock_session(&session);
                    (
                        guard.url.clone(),
                        guard.last_time as f64,
                        active_external_subtitle_url(&snapshot, &guard.subtitle_catalog),
                    )
                };
                let Some(url) = url else {
                    tracing::warn!("cannot open an external player before a stream is loaded");
                    return;
                };
                match launch_external_player(
                    preferred_player.as_deref(),
                    &url,
                    start_secs,
                    sub_url.as_deref(),
                ) {
                    Ok(true) => {
                        log_command(controller.send(PlaybackCommand::SetPaused(true)));
                    }
                    Ok(false) => {
                        if let Err(error) = crate::callbacks::open_safe_http_url(&url) {
                            tracing::error!(
                                %error,
                                %url,
                                "failed to open stream in default external handler"
                            );
                        }
                    }
                    Err(error) => {
                        tracing::error!(%error, %url, "failed to launch external player");
                        show_player_error(
                            &weak,
                            format!("Could not open external player: {error}"),
                        );
                    }
                }
            }
        });

        ui.on_player_refresh_cast_devices({
            let core = core.clone();
            move || {
                core.dispatch(RuntimeAction {
                    field: Some(AppModelField::StreamingServer),
                    action: Action::StreamingServer(ActionStreamingServer::RefreshPlaybackDevices),
                });
            }
        });

        ui.on_player_cast_device({
            let core = core.clone();
            let session = self.session.clone();
            move |device| {
                let session = lock_session(&session);
                let Some(source) = session.url.clone() else {
                    tracing::warn!("cannot cast before a stream is loaded");
                    return;
                };
                let time = Some(session.last_time);
                drop(session);
                core.dispatch(RuntimeAction {
                    field: Some(AppModelField::StreamingServer),
                    action: Action::StreamingServer(ActionStreamingServer::PlayOnDevice(
                        PlayOnDeviceArgs {
                            device: device.to_string(),
                            source,
                            time,
                        },
                    )),
                });
            }
        });

        ui.on_player_download_video({
            let core = core.clone();
            let weak = ui.as_weak();
            let session = self.session.clone();
            move || {
                if let Ok(model) = core.model()
                    && let Some(reason) = Self::parental_block_message(&model.player)
                {
                    show_player_error(&weak, reason.to_owned());
                    return;
                }
                let url = lock_session(&session).url.clone();
                let Some(url) = url else {
                    tracing::warn!("cannot download video before a stream is loaded");
                    return;
                };
                if let Err(error) = crate::callbacks::open_safe_http_url(&url) {
                    tracing::error!(%error, %url, "failed to open video download URL");
                }
            }
        });

        ui.on_player_season_changed({
            let bridge = self.clone();
            let core = core.clone();
            let weak = ui.as_weak();
            move |season| {
                let snapshot = core
                    .model()
                    .ok()
                    .map(|model| (model.player.clone(), model.ctx.streams.clone()));
                if let Some((player, streams)) = snapshot {
                    bridge.select_episode_season(&player, &streams, season, &weak);
                }
            }
        });

        ui.on_player_season_step({
            let bridge = self.clone();
            let core = core.clone();
            let weak = ui.as_weak();
            move |direction| {
                let snapshot = core
                    .model()
                    .ok()
                    .map(|model| (model.player.clone(), model.ctx.streams.clone()));
                if let Some((player, streams)) = snapshot {
                    bridge.step_episode_season(&player, &streams, direction, &weak);
                }
            }
        });

        ui.on_player_toggle_episode_watched({
            let core = core.clone();
            move |video_id| {
                let selection = core.model().ok().and_then(|model| {
                    let player = &model.player;
                    let meta_item = player
                        .meta_item
                        .as_ref()?
                        .content
                        .as_ref()
                        .and_then(Loadable::ready)?;
                    let video = meta_item
                        .videos
                        .iter()
                        .find(|video| video.id == video_id.as_str())?
                        .clone();
                    let watched = player
                        .watched
                        .as_ref()
                        .map(|watched| watched.get_video(&video.id))
                        .unwrap_or_default();
                    Some((video, !watched))
                });
                if let Some((video, watched)) = selection {
                    dispatch_player(&core, ActionPlayer::MarkVideoAsWatched(video, watched));
                }
            }
        });

        ui.on_player_mark_season_watched({
            let core = core.clone();
            move |season| {
                if season <= 0 {
                    return;
                }
                let season_u32 = season as u32;
                let selection = core.model().ok().and_then(|model| {
                    let player = &model.player;
                    let meta_item = player
                        .meta_item
                        .as_ref()?
                        .content
                        .as_ref()
                        .and_then(Loadable::ready)?;
                    let season_videos: Vec<_> = meta_item
                        .videos
                        .iter()
                        .filter(|v| {
                            v.series_info
                                .as_ref()
                                .map(|info| info.season == season_u32)
                                .unwrap_or(false)
                        })
                        .cloned()
                        .collect();
                    if season_videos.is_empty() {
                        return None;
                    }
                    let all_watched = season_videos.iter().all(|v| {
                        player
                            .watched
                            .as_ref()
                            .map(|w| w.get_video(&v.id))
                            .unwrap_or_default()
                    });
                    Some((season_videos, !all_watched))
                });
                if let Some((videos, target_watched)) = selection {
                    for video in videos {
                        dispatch_player(
                            &core,
                            ActionPlayer::MarkVideoAsWatched(video, target_watched),
                        );
                    }
                }
            }
        });

        ui.on_player_next_episode({
            let core = core.clone();
            let controller = self.controller.clone();
            let weak = ui.as_weak();
            let statistics_poll = self.statistics_poll.clone();
            let session = self.session.clone();
            let navigation = navigation.clone();
            let discord_rpc = self.discord_rpc.clone();
            let thumbnails = self.thumbnails.clone();
            let pip_controller = pip_controller.clone();
            move || {
                if let Some(ui) = weak.upgrade()
                    && crate::torrent_picker::try_play_next_episode(&ui, &core, &navigation)
                {
                    return;
                }
                if play_next(&core) {
                    return;
                }
                let selection = core.model().ok().and_then(|model| {
                    let player = &model.player;
                    let next_video = player.next_video.as_ref()?;
                    let video_id = next_video.id.clone();
                    let meta_id = player
                        .meta_item
                        .as_ref()?
                        .content
                        .as_ref()
                        .and_then(Loadable::ready)?
                        .preview
                        .id
                        .clone();
                    let saved_stream = model
                        .ctx
                        .streams
                        .items
                        .get(&StreamsItemKey {
                            meta_id: meta_id.clone(),
                            video_id: video_id.clone(),
                        })
                        .cloned();
                    let (season, index) = player
                        .meta_item
                        .as_ref()
                        .and_then(|resource| resource.content.as_ref().and_then(Loadable::ready))
                        .and_then(|meta_item| {
                            meta_item
                                .videos
                                .iter()
                                .enumerate()
                                .find(|(_, video)| video.id == video_id)
                        })
                        .map(|(idx, video)| {
                            let s = video.series_info.as_ref().map(|info| info.season as i32);
                            (s, idx as i32)
                        })
                        .unwrap_or((None, 0));
                    Some((meta_id, video_id, saved_stream, season, index))
                });
                let Some((meta_id, video_id, saved_stream, season, index)) = selection else {
                    return;
                };
                if let (Some(ui), Some(saved_stream)) = (weak.upgrade(), saved_stream) {
                    crate::deep_link::open_saved_stream(&ui, &core, &navigation, saved_stream);
                    return;
                }

                unload_player(
                    &controller,
                    &core,
                    &statistics_poll,
                    &session,
                    &discord_rpc,
                    &thumbnails,
                );
                if let Some(ui) = weak.upgrade() {
                    if !navigation.is_player_visible() {
                        return;
                    }
                    let _ = ui.window().with_winit_window(|window| {
                        pip_controller.borrow_mut().exit(window);
                    });
                    ui.set_player_pip_active(false);
                    if let Some(season) = season {
                        ui.set_detail_active_season(season);
                        ui.invoke_details_season_changed(season);
                    }
                    navigation.dispatch_and_project(
                        &ui,
                        NavigationIntent::OpenDetails { media_id: meta_id },
                    );
                    ui.set_player_active_episode_idx(index);
                    ui.set_detail_active_episode_idx(index);
                    ui.invoke_details_episode_changed(index, video_id.into());
                    ui.set_player_loading(false);
                    ui.set_player_buffering(false);
                    ui.set_player_has_video_frame(false);
                    ui.set_player_video_frame(slint::Image::default());
                    clear_player_episode_selector(&ui);
                    if ui.window().is_fullscreen() {
                        ui.window().set_fullscreen(false);
                    }
                }
            }
        });

        ui.on_player_play_saved_episode({
            let core = core.clone();
            let controller = self.controller.clone();
            let weak = ui.as_weak();
            let statistics_poll = self.statistics_poll.clone();
            let session = self.session.clone();
            let navigation = navigation.clone();
            let discord_rpc = self.discord_rpc.clone();
            let thumbnails = self.thumbnails.clone();
            let pip_controller = pip_controller.clone();
            move |video_id| {
                let video_id = video_id.to_string();
                let selection = core.model().ok().and_then(|model| {
                    let player = &model.player;
                    let is_current = selected_player_video_id(player) == video_id;
                    let is_next = player
                        .next_video
                        .as_ref()
                        .is_some_and(|video| video.id == video_id);
                    let meta_id = player
                        .meta_item
                        .as_ref()?
                        .content
                        .as_ref()
                        .and_then(Loadable::ready)?
                        .preview
                        .id
                        .clone();
                    let saved_stream = model
                        .ctx
                        .streams
                        .items
                        .get(&StreamsItemKey {
                            meta_id: meta_id.clone(),
                            video_id: video_id.clone(),
                        })
                        .cloned();
                    let (season, index) = player
                        .meta_item
                        .as_ref()
                        .and_then(|resource| resource.content.as_ref().and_then(Loadable::ready))
                        .and_then(|meta_item| {
                            meta_item
                                .videos
                                .iter()
                                .enumerate()
                                .find(|(_, video)| video.id == video_id)
                        })
                        .map(|(idx, video)| {
                            let s = video.series_info.as_ref().map(|info| info.season as i32);
                            (s, idx as i32)
                        })
                        .unwrap_or((None, 0));
                    Some((is_current, is_next, meta_id, saved_stream, season, index))
                });
                let Some((is_current, is_next, meta_id, saved_stream, season, index)) = selection
                else {
                    return;
                };
                if is_current {
                    return;
                }
                if is_next && play_next(&core) {
                    return;
                }
                if let (Some(ui), Some(saved_stream)) = (weak.upgrade(), saved_stream) {
                    crate::deep_link::open_saved_stream(&ui, &core, &navigation, saved_stream);
                    return;
                }

                // Fallback: If no saved stream or play_next returned false, switch to Details for this episode
                unload_player(
                    &controller,
                    &core,
                    &statistics_poll,
                    &session,
                    &discord_rpc,
                    &thumbnails,
                );
                if let Some(ui) = weak.upgrade() {
                    if !navigation.is_player_visible() {
                        return;
                    }
                    let _ = ui.window().with_winit_window(|window| {
                        pip_controller.borrow_mut().exit(window);
                    });
                    ui.set_player_pip_active(false);
                    if let Some(season) = season {
                        ui.set_detail_active_season(season);
                        ui.invoke_details_season_changed(season);
                    }
                    navigation.dispatch_and_project(
                        &ui,
                        NavigationIntent::OpenDetails { media_id: meta_id },
                    );
                    ui.set_player_active_episode_idx(index);
                    ui.set_detail_active_episode_idx(index);
                    ui.invoke_details_episode_changed(index, video_id.into());
                    ui.set_player_loading(false);
                    ui.set_player_buffering(false);
                    ui.set_player_has_video_frame(false);
                    ui.set_player_video_frame(slint::Image::default());
                    clear_player_episode_selector(&ui);
                    if ui.window().is_fullscreen() {
                        ui.window().set_fullscreen(false);
                    }
                }
            }
        });

        ui.on_player_play_episode({
            let core = core.clone();
            let controller = self.controller.clone();
            let weak = ui.as_weak();
            let statistics_poll = self.statistics_poll.clone();
            let session = self.session.clone();
            let navigation = navigation.clone();
            let discord_rpc = self.discord_rpc.clone();
            let thumbnails = self.thumbnails.clone();
            let pip_controller = pip_controller.clone();
            move |index, video_id| {
                let video_id = video_id.to_string();
                let selection = core.model().ok().map(|model| {
                    let player = &model.player;
                    let is_current = selected_player_video_id(player) == video_id;
                    let is_next = player
                        .next_video
                        .as_ref()
                        .is_some_and(|video| video.id == video_id);
                    let meta_id = player
                        .meta_item
                        .as_ref()
                        .and_then(|resource| resource.content.as_ref().and_then(Loadable::ready))
                        .map(|meta_item| meta_item.preview.id.clone());
                    let season = player
                        .meta_item
                        .as_ref()
                        .and_then(|resource| resource.content.as_ref().and_then(Loadable::ready))
                        .and_then(|meta_item| {
                            meta_item.videos.iter().find(|video| video.id == video_id)
                        })
                        .and_then(|video| video.series_info.as_ref())
                        .map(|info| info.season as i32);
                    (is_current, is_next, meta_id, season)
                });
                let (is_current, is_next, meta_id, season) = selection.unwrap_or_default();
                if is_current {
                    return;
                }
                if is_next && play_next(&core) {
                    return;
                }

                unload_player(
                    &controller,
                    &core,
                    &statistics_poll,
                    &session,
                    &discord_rpc,
                    &thumbnails,
                );
                if let Some(ui) = weak.upgrade() {
                    if !navigation.is_player_visible() {
                        return;
                    }
                    let _ = ui.window().with_winit_window(|window| {
                        pip_controller.borrow_mut().exit(window);
                    });
                    ui.set_player_pip_active(false);
                    if let Some(season) = season {
                        ui.set_detail_active_season(season);
                        ui.invoke_details_season_changed(season);
                    }
                    if let Some(meta_id) = meta_id {
                        navigation.dispatch_and_project(
                            &ui,
                            NavigationIntent::OpenDetails { media_id: meta_id },
                        );
                    } else {
                        navigation.dispatch_and_project(&ui, NavigationIntent::Back);
                    }
                    ui.set_player_active_episode_idx(index);
                    ui.set_detail_active_episode_idx(index);
                    ui.invoke_details_episode_changed(index, video_id.into());
                    ui.set_player_loading(false);
                    ui.set_player_buffering(false);
                    ui.set_player_has_video_frame(false);
                    ui.set_player_video_frame(slint::Image::default());
                    clear_player_episode_selector(&ui);
                    if ui.window().is_fullscreen() {
                        ui.window().set_fullscreen(false);
                    }
                }
            }
        });

        ui.on_player_close({
            let controller = self.controller.clone();
            let core = core.clone();
            let weak = ui.as_weak();
            let statistics_poll = self.statistics_poll.clone();
            let session = self.session.clone();
            let navigation = navigation.clone();
            let discord_rpc = self.discord_rpc.clone();
            let media_session = self.media_session.clone();
            let autohide_task = self.autohide_task.clone();
            let thumbnails = self.thumbnails.clone();
            let pip_controller = pip_controller.clone();
            move || {
                // Release the OS media controls and wake lock up front, so an exit
                // that emits no further playback state can't strand either.
                media_session.clear();
                crate::taskbar_media::set_state(crate::taskbar_media::ButtonState::Hidden);
                if let Some(ui) = weak.upgrade() {
                    if !navigation.is_player_visible() {
                        return;
                    }
                    let _ = ui.window().with_winit_window(|window| {
                        pip_controller.borrow_mut().exit(window);
                    });
                    ui.set_player_pip_active(false);
                    navigation.dispatch_and_project(&ui, NavigationIntent::Back);
                    ui.invoke_close_player_menus();
                    // Never leave the player with the pointer hidden after exit.
                    set_player_cursor_hidden(&ui, false);
                    ui.set_player_loading(false);
                    ui.set_player_buffering(false);
                    ui.set_player_has_video_frame(false);
                    ui.set_player_video_frame(slint::Image::default());
                    clear_player_episode_selector(&ui);
                    if ui.window().is_fullscreen() {
                        ui.window().set_fullscreen(false);
                        ui.set_is_fullscreen(false);
                    }
                }
                if let Some(handle) = lock_autohide_task(&autohide_task).take() {
                    handle.abort();
                }
                unload_player(
                    &controller,
                    &core,
                    &statistics_poll,
                    &session,
                    &discord_rpc,
                    &thumbnails,
                );
            }
        });

        ui.on_player_skip_segment({
            let controller = self.controller.clone();
            let state = self.state.clone();
            let session = self.session.clone();
            let core = core.clone();
            move || {
                let state_val = read_state(&state).clone();
                let mut session_lock = lock_session(&session);
                let resolved = crate::config::with_config(|config| {
                    crate::skip::resolve_active_skip(
                        state_val.loaded,
                        state_val.time,
                        &session_lock.tidb_segments,
                        &session_lock.aniskip_segments,
                        &state_val,
                        config.tidb_show_intro,
                        config.tidb_show_recap,
                        config.tidb_show_credits,
                        config.tidb_show_preview,
                        config.skip_silence_fallback,
                        session_lock.silence_skip_active,
                    )
                });

                match resolved.action {
                    crate::skip::SkipAction::SeekTo {
                        end_secs,
                        kind,
                        source,
                    } => {
                        tracing::info!(?kind, ?source, end_secs, "skipping active segment");
                        log_command(controller.send(PlaybackCommand::SeekAbsolute(end_secs)));
                        session_lock.last_time = end_secs.round().max(0.0) as u64;
                        dispatch_player(
                            &core,
                            ActionPlayer::Seek {
                                time: secs_to_core_millis(end_secs),
                                duration: secs_to_core_millis(state_val.duration),
                                device: PLAYER_DEVICE.to_owned(),
                            },
                        );
                    }
                    crate::skip::SkipAction::ToggleSilenceSkip => {
                        let threshold_db =
                            crate::config::with_config(|config| config.skip_silence_threshold_db);
                        log_command(controller.send(PlaybackCommand::ToggleSilenceSkip {
                            threshold_db,
                            min_duration_secs: 0.5,
                        }));
                    }
                    crate::skip::SkipAction::None => {}
                }
            }
        });

        ui.on_player_toggle_fullscreen({
            let weak = ui.as_weak();
            let pip_controller = pip_controller.clone();
            move || {
                if let Some(ui) = weak.upgrade() {
                    if pip_controller.borrow().is_active() {
                        let _ = ui.window().with_winit_window(|window| {
                            pip_controller.borrow_mut().exit(window);
                        });
                        ui.set_player_pip_active(false);
                    }
                    let fs = !ui.window().is_fullscreen();
                    ui.window().set_fullscreen(fs);
                    ui.set_is_fullscreen(fs);
                }
            }
        });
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

#[expect(
    clippy::too_many_arguments,
    reason = "internal event dispatcher wiring independent subsystem handles; grouping them into a struct would add indirection without reuse"
)]
fn handle_event(
    event: PlaybackEvent,
    state_slot: &SharedPlaybackState,
    session: &Arc<Mutex<SessionState>>,
    core: &Arc<Runtime<DesktopEnv, AppModel>>,
    controller: &Arc<OnceLock<PlaybackController>>,
    ui: &slint::Weak<MainWindow>,
    ui_state_scheduler: &Arc<UiStateScheduler>,
    discord_rpc: &Arc<crate::discord::DiscordRpc>,
    media_session: &Arc<crate::media_session::MediaSession>,
    autohide_task: &Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
    runtime_handle: &tokio::runtime::Handle,
    shader_coordinator: &SharedShaderCoordinator,
    thumbnails: &crate::thumbnail_preview::ThumbnailPreview,
) {
    match event {
        PlaybackEvent::State(state) => {
            let previous = read_state(state_slot).clone();
            if previous.loading != state.loading
                || previous.loaded != state.loaded
                || previous.paused != state.paused
                || previous.buffering != state.buffering
                || previous.seeking != state.seeking
            {
                tracing::info!(
                    loading = state.loading,
                    loaded = state.loaded,
                    paused = state.paused,
                    buffering = state.buffering,
                    seeking = state.seeking,
                    duration_seconds = state.duration,
                    "MPV playback state changed"
                );
            }
            match state_slot.write() {
                Ok(mut current) => *current = state.clone(),
                Err(poisoned) => *poisoned.into_inner() = state.clone(),
            }
            lock_session(session).recovery.observe_playback(
                state.loaded,
                state.paused,
                state.buffering,
                Instant::now(),
            );
            let select_dropped_track_id = {
                let mut current = lock_session(session);
                if !current.pending_dropped_subtitles.is_empty() {
                    let loaded_keys = state
                        .subtitle_tracks
                        .iter()
                        .filter_map(|track| track.source_url.as_deref())
                        .map(|source| normalize_subtitle_path_key(source, cfg!(windows)))
                        .collect::<HashSet<_>>();
                    current
                        .pending_dropped_subtitles
                        .retain(|_, pending| !loaded_keys.contains(&pending.key));
                }
                if current.pending_dropped_subtitles.is_empty()
                    && let Some(target_key) = current.dropped_subtitle_last_key.take()
                {
                    state
                        .subtitle_tracks
                        .iter()
                        .find(|track| {
                            track.source_url.as_deref().is_some_and(|source| {
                                normalize_subtitle_path_key(source, cfg!(windows)) == target_key
                            })
                        })
                        .filter(|track| {
                            state.active_subtitle_track.as_deref() != Some(track.id.as_str())
                        })
                        .map(|track| track.id.clone())
                } else if let Some(pending_id) = current.pending_restore_subtitle_id.as_deref()
                    && state
                        .subtitle_tracks
                        .iter()
                        .any(|track| track.id == pending_id)
                {
                    current.pending_restore_subtitle_id.take()
                } else {
                    None
                }
            };
            if let (Some(controller), Some(track_id)) = (controller.get(), select_dropped_track_id)
            {
                log_command(controller.send(PlaybackCommand::SetSubtitleTrack(Some(track_id))));
            }
            dispatch_state_to_core(
                &state,
                session,
                core,
                discord_rpc,
                media_session,
                ui,
                runtime_handle,
            );
            schedule_ui_state(
                ui,
                state_slot,
                ui_state_scheduler,
                autohide_task,
                runtime_handle,
            );
        }
        PlaybackEvent::FileLoaded => {
            let (load_elapsed_ms, thumbnail_source, pause_restore, pending_subtitles) = {
                let mut session = lock_session(session);
                (
                    session
                        .load_requested_at
                        .map(|started_at| started_at.elapsed().as_millis()),
                    session.url.as_ref().map(|url| ThumbnailSource {
                        generation: session.playback_generation,
                        url: url.clone(),
                        initial_position: session.last_time as f64,
                    }),
                    session.pending_pause_restore.take(),
                    session.on_file_loaded(),
                )
            };
            tracing::info!(?load_elapsed_ms, "MPV file loaded");
            if let Some(source) = thumbnail_source {
                thumbnails.prewarm(source);
            }
            restore_stream_state(core, controller, ui, session, state_slot);
            if let Some(controller) = controller.get() {
                let preferred_lang = core
                    .model()
                    .ok()
                    .and_then(|m| m.ctx.profile.settings.subtitles_language.clone());
                let proxy_external = lock_session(session)
                    .url
                    .as_deref()
                    .is_some_and(|url| embedded_server_load_token(url).is_some());
                send_external_subtitles(
                    controller,
                    pending_subtitles,
                    ui,
                    preferred_lang.as_deref(),
                    proxy_external,
                );
                // Discover sidecar `.srt`/`.ass`/`.ssa`/`.vtt` subtitles inside
                // the same torrent pack (read-only, zero piece-priority impact).
                let (sidecar_gen, sidecar_url) = {
                    let guard = lock_session(session);
                    (guard.playback_generation, guard.url.clone())
                };
                if let Some(stream_url) = sidecar_url {
                    let sidecar_session = session.clone();
                    let sidecar_controller = controller.clone();
                    let sidecar_ui = ui.clone();
                    let sidecar_lang = preferred_lang.clone();
                    runtime_handle.spawn(async move {
                        let discovered = fetch_sidecar_subtitles(&stream_url).await;
                        if discovered.is_empty() {
                            return;
                        }
                        let pending = {
                            let mut guard = lock_session(&sidecar_session);
                            if guard.playback_generation != sidecar_gen {
                                return;
                            }
                            guard.register_subtitles(discovered);
                            guard.take_pending_subtitles()
                        };
                        if !pending.is_empty() {
                            let proxy_external = embedded_server_load_token(&stream_url).is_some();
                            send_external_subtitles(
                                &sidecar_controller,
                                pending,
                                &sidecar_ui,
                                sidecar_lang.as_deref(),
                                proxy_external,
                            );
                        }
                    });
                }
                let (style, auto_sync) = {
                    let mut guard = lock_session(session);
                    guard.subtitle_sync_manual_override = false;
                    (guard.subtitle_style.clone(), guard.subtitle_sync.auto_sync)
                };
                apply_subtitle_style_to_mpv(controller, &style);
                if auto_sync {
                    schedule_subtitle_auto_sync(
                        session.clone(),
                        state_slot.clone(),
                        controller.clone(),
                        core.clone(),
                        ui.clone(),
                        false,
                    );
                }
            }
            if let (Some(controller), Some(paused)) = (controller.get(), pause_restore) {
                log_command(controller.send(PlaybackCommand::SetPaused(paused)));
            }
            // Binge/autoplay advances episodes with no user interaction, so the
            // UI-side activity hooks never fire to reclaim keyboard focus. Anchor
            // it here: every started file routes through FileLoaded.
            {
                let ui = ui.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui.upgrade() {
                        ui.invoke_focus_app_shortcuts();
                    }
                });
            }
        }
        PlaybackEvent::Ended { reason, error } => {
            tracing::info!(?reason, error = error.as_deref(), "MPV playback ended");
            if reason == EndReason::Eof {
                dispatch_player(core, ActionPlayer::Ended);
                if consume_end_sleep_timer(session) {
                    if let Some(controller) = controller.get() {
                        log_command(controller.send(PlaybackCommand::SetPaused(true)));
                    }
                    queue_player_status(ui, "Sleep timer finished at the episode boundary");
                    let ui = ui.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui.upgrade() {
                            ui.set_player_sleep_timer_label("".into());
                            if ui.get_player_pip_active() {
                                ui.invoke_player_toggle_pip();
                            }
                        }
                    });
                    return;
                }
                let binge = core
                    .model()
                    .ok()
                    .map(|model| model.ctx.profile.settings.binge_watching)
                    .unwrap_or(false);
                let advanced = binge && play_next(core);
                if advanced {
                    let ui = ui.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui.upgrade() {
                            ui.set_player_active_episode_idx(
                                ui.get_player_active_episode_idx() + 1,
                            );
                        }
                    });
                } else {
                    let ui = ui.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui.upgrade()
                            && ui.get_player_pip_active()
                        {
                            ui.invoke_player_toggle_pip();
                        }
                    });
                }
            } else if reason == EndReason::Error {
                match schedule_automatic_recovery(
                    &read_state(state_slot),
                    session,
                    controller,
                    ui,
                    runtime_handle,
                ) {
                    RecoveryDisposition::Scheduled | RecoveryDisposition::InFlight => {}
                    RecoveryDisposition::Exhausted | RecoveryDisposition::Unavailable => {
                        show_player_error(
                            ui,
                            error.unwrap_or_else(|| {
                                "Playback failed after retrying this source".to_owned()
                            }),
                        );
                    }
                }
            } else {
                // `Stopped`, `Quit`, and `Redirect` occur during normal close or
                // stream/episode switches and must not consume retry budgets or
                // show a spurious failure screen.
                tracing::debug!(?reason, "ignoring non-error playback end event");
            }
        }
        PlaybackEvent::FrameCaptured { request_id, path } => {
            tracing::info!(request_id, path = %path.display(), "frame captured");
            lock_session(session).last_capture_path = Some(path.clone());
            let ui = ui.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui.upgrade() {
                    ui.set_player_last_capture_path(path.to_string_lossy().into_owned().into());
                    ui.set_player_status_message("Frame captured".into());
                }
            });
        }
        PlaybackEvent::FrameCaptureFailed {
            request_id,
            path,
            message,
        } => {
            tracing::error!(request_id, path = %path.display(), %message, "frame capture failed");
            queue_player_status(ui, format!("Frame capture failed: {message}"));
        }
        PlaybackEvent::ChaptersUpdated(chapters) => {
            tracing::debug!(chapter_count = chapters.len(), "embedded chapters updated");
        }
        PlaybackEvent::HdrStateChanged {
            requested,
            applied,
            content_hdr,
            passthrough_available,
        } => {
            tracing::info!(
                ?requested,
                ?applied,
                content_hdr,
                passthrough_available,
                "HDR state changed"
            );
            let ui = ui.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui.upgrade() {
                    ui.set_player_hdr_mode(hdr_mode_index(applied));
                    ui.set_player_hdr_content(content_hdr);
                    ui.set_player_hdr_passthrough_available(passthrough_available);
                    if requested == HdrMode::Passthrough && applied != requested {
                        ui.set_player_status_message(
                            "HDR passthrough is unavailable; tone mapping is active".into(),
                        );
                    }
                }
            });
        }
        PlaybackEvent::SpatialAudioChanged {
            requested,
            applied,
            message,
        } => {
            tracing::info!(?requested, ?applied, %message, "spatial audio state changed");
            let fallback = requested != applied;
            let ui = ui.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui.upgrade() {
                    ui.set_settings_spatial_audio_status(message.clone().into());
                    if fallback {
                        ui.set_player_status_message(message.into());
                    }
                }
            });
        }
        PlaybackEvent::ClientMessage(args) => {
            tracing::debug!(argument_count = args.len(), "MPV client message received");
        }
        PlaybackEvent::VideoShadersConfigured { request_id } => {
            let update = {
                let mut coordinator = lock_shader_coordinator(shader_coordinator);
                coordinator.configured(request_id)
            };
            if let (Some(controller), Some(update)) = (controller.get(), update) {
                tracing::info!(
                    request_id,
                    effective_preset = ?update.projection.active_preset,
                    "MPV video shaders configured"
                );
                dispatch_shader_update(controller, ui, update);
            } else {
                tracing::debug!(request_id, "ignored stale video shader acknowledgement");
            }
        }
        PlaybackEvent::VideoShadersRejected {
            request_id,
            message,
        } => {
            let update = {
                let mut coordinator = lock_shader_coordinator(shader_coordinator);
                coordinator.rejected(request_id, message.clone())
            };
            if let (Some(controller), Some(update)) = (controller.get(), update) {
                tracing::warn!(request_id, %message, "MPV rejected video shader configuration");
                dispatch_shader_update(controller, ui, update);
            } else {
                tracing::debug!(request_id, "ignored stale video shader rejection");
            }
        }
        PlaybackEvent::SubtitleAddFailed {
            request_id,
            message,
        } => {
            let pending = {
                let mut current = lock_session(session);
                let pending = current.pending_dropped_subtitles.remove(&request_id);
                if let Some(ref item) = pending {
                    current.dropped_subtitle_keys.remove(&item.key);
                    if current.dropped_subtitle_last_key.as_deref() == Some(item.key.as_str()) {
                        current.dropped_subtitle_last_key = None;
                    }
                }
                pending
            };
            if let Some(item) = pending {
                subtitle_origins()
                    .write()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .remove(&item.url);
                tracing::warn!(
                    request_id,
                    subtitle = %item.display_name,
                    %message,
                    "dropped subtitle failed to load"
                );
                queue_player_status(
                    ui,
                    format!("Could not load subtitle '{}': {message}", item.display_name),
                );
            } else {
                tracing::warn!(request_id, %message, "subtitle failed to load");
            }
        }
        PlaybackEvent::SilenceSkipChanged { active, message } => {
            lock_session(session).silence_skip_active = active;
            if let Some(message) = message {
                queue_player_status(ui, message);
            }
            let state_snapshot = read_state(state_slot).clone();
            let resolved = {
                let mut current = lock_session(session);
                let next = crate::config::with_config(|config| {
                    crate::skip::resolve_active_skip(
                        state_snapshot.loaded,
                        state_snapshot.time,
                        &current.tidb_segments,
                        &current.aniskip_segments,
                        &state_snapshot,
                        config.tidb_show_intro,
                        config.tidb_show_recap,
                        config.tidb_show_credits,
                        config.tidb_show_preview,
                        config.skip_silence_fallback,
                        current.silence_skip_active,
                    )
                    .button
                });
                current.last_skip_button_state = Some(next);
                next
            };
            let ui = ui.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui.upgrade() {
                    ui.set_player_show_skip_button(resolved.is_visible());
                    ui.set_player_skip_button_label(resolved.label().into());
                }
            });
        }
        PlaybackEvent::Warning(error) => tracing::warn!(%error, "MPV command failed"),
        PlaybackEvent::Error(error) => {
            tracing::error!(%error, "MPV playback error");
            match schedule_automatic_recovery(
                &read_state(state_slot),
                session,
                controller,
                ui,
                runtime_handle,
            ) {
                RecoveryDisposition::Scheduled | RecoveryDisposition::InFlight => {}
                RecoveryDisposition::Exhausted | RecoveryDisposition::Unavailable => {
                    show_player_error(ui, error);
                }
            }
        }
        PlaybackEvent::Shutdown => tracing::info!("MPV playback shutdown event received"),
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
        assert_eq!(title, Some("Breaking Bad - Pilot (1x1)".to_string()));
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
        assert_eq!(title, Some("Breaking Bad (1x2)".to_string()));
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
        assert_eq!(title, Some("The Mandalorian".to_string()));
    }
}
