use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use playback_mpv::{PlaybackCommand, PlaybackController, PlaybackEvent, PlaybackState};
use stremio_core::{
    models::player::VideoParams,
    runtime::{Runtime, RuntimeAction, msg::Action},
};
use tokio_util::sync::CancellationToken;

use crate::{
    AppModel, AppModelField, MainWindow,
    models::SyncFingerprint,
    mpv_subtitles::{ExternalSubtitle, subtitle_origins},
    mpv_ui_sync::show_player_error,
};
use core_env::DesktopEnv;

pub(super) const PLAYER_DEVICE: &str = "libmpv";

pub(super) type SharedPlaybackState = Arc<RwLock<Arc<PlaybackState>>>;

#[derive(Default)]
pub(super) struct PlaybackEventInbox {
    queue: Mutex<VecDeque<PlaybackEvent>>,
    notify: tokio::sync::Notify,
    closed: AtomicBool,
}

impl PlaybackEventInbox {
    pub(super) fn push(&self, event: PlaybackEvent) {
        let closes_inbox = matches!(&event, PlaybackEvent::Shutdown);
        let mut queue = self
            .queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if matches!(&event, PlaybackEvent::State(_))
            && matches!(queue.back(), Some(PlaybackEvent::State(_)))
        {
            if let Some(latest) = queue.back_mut() {
                *latest = event;
            }
        } else {
            queue.push_back(event);
        }
        drop(queue);

        if closes_inbox {
            self.closed.store(true, Ordering::Release);
            self.notify.notify_waiters();
        } else {
            self.notify.notify_one();
        }
    }

    pub(super) async fn recv(&self) -> Option<PlaybackEvent> {
        loop {
            let notified = self.notify.notified();
            if let Some(event) = self
                .queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .pop_front()
            {
                return Some(event);
            }
            if self.closed.load(Ordering::Acquire) {
                return None;
            }
            notified.await;
        }
    }
}

#[derive(Clone, PartialEq)]
pub(super) struct DiscordActivity {
    pub(super) state: String,
    pub(super) details: String,
    pub(super) image: Option<String>,
    pub(super) start_timestamp: Option<i64>,
    pub(super) end_timestamp: Option<i64>,
}

pub(super) struct PendingDroppedSubtitle {
    pub(super) key: String,
    pub(super) url: String,
    pub(super) display_name: String,
}

#[derive(Default)]
pub(super) struct SessionState {
    pub(super) url: Option<String>,
    pub(super) subtitle_catalog: Vec<ExternalSubtitle>,
    pub(super) loaded_subtitle_urls: HashSet<String>,
    pub(super) dropped_subtitle_keys: HashSet<String>,
    pub(super) pending_dropped_subtitles: HashMap<u64, PendingDroppedSubtitle>,
    pub(super) dropped_subtitle_last_key: Option<String>,
    pub(super) pending_restore_subtitle_id: Option<String>,
    pub(super) media_loaded: bool,
    pub(super) last_time: u64,
    pub(super) last_time_dispatch: Option<Instant>,
    pub(super) last_paused: Option<bool>,
    pub(super) last_video_params: Option<VideoParams>,
    pub(super) load_requested_at: Option<Instant>,
    pub(super) last_discord_enabled: Option<bool>,
    pub(super) last_discord_activity: Option<DiscordActivity>,
    pub(super) last_discord_projection_at: Option<Instant>,
    pub(super) last_discord_paused: Option<bool>,
    // OS media-session throttle: metadata is keyed on (generation, duration, title, image) so
    // it refreshes on an episode switch, duration update, or when metadata/poster arrives.
    pub(super) last_media_meta_key: Option<(u64, i64, String, Option<String>)>,
    pub(super) last_media_meta_projection_at: Option<Instant>,
    pub(super) last_media_playing: Option<bool>,
    pub(super) last_media_push_at: Option<Instant>,
    pub(super) tidb_segments: Vec<crate::theintrodb::TidbSegment>,
    pub(super) tidb_fetched_id: Option<String>,
    pub(super) tidb_task: Option<tokio::task::JoinHandle<()>>,
    pub(super) aniskip_segments: Vec<crate::skip::SkipSegment>,
    pub(super) aniskip_task: Option<tokio::task::JoinHandle<()>>,
    pub(super) silence_skip_active: bool,
    pub(super) playback_generation: u64,
    pub(super) last_skip_button_state: Option<crate::skip::SkipButtonState>,
    pub(super) video_hash_resolved: bool,
    pub(super) cached_video_hash: Option<String>,
    pub(super) episode_selector_meta_id: Option<String>,
    pub(super) episode_selector_video_id: Option<String>,
    pub(super) episode_selector_season: Option<i32>,
    pub(super) episode_selector_fingerprint: Option<SyncFingerprint>,
    pub(super) recovery: crate::player_features::RecoveryState,
    pub(super) recovery_task: Option<tokio::task::JoinHandle<()>>,
    pub(super) sleep_timer: Option<crate::player_features::SleepTimerState>,
    pub(super) sleep_task: Option<tokio::task::JoinHandle<()>>,
    pub(super) preserve_end_timer_for_next_load: bool,
    pub(super) last_capture_path: Option<PathBuf>,
    pub(super) stream_switch_position: Option<f64>,
    pub(super) pending_pause_restore: Option<bool>,
    pub(super) subtitle_style: crate::subtitle_sync::SubtitleStyle,
    pub(super) subtitle_sync: crate::subtitle_sync::SubtitleSyncSettings,
    pub(super) subtitle_sync_manual_override: bool,
    pub(super) subtitle_sync_task: Option<tokio::task::JoinHandle<()>>,
}

impl SessionState {
    pub(super) fn begin_subtitle_source(&mut self) {
        self.subtitle_catalog.clear();
        self.dropped_subtitle_keys.clear();
        self.pending_dropped_subtitles.clear();
        self.dropped_subtitle_last_key = None;
        self.pending_restore_subtitle_id = None;
        self.last_media_meta_key = None;
        self.last_media_meta_projection_at = None;
        self.begin_subtitle_reload();
    }

    pub(super) fn begin_subtitle_reload(&mut self) {
        self.loaded_subtitle_urls.clear();
        self.dropped_subtitle_keys.clear();
        self.pending_dropped_subtitles.clear();
        self.pending_restore_subtitle_id = None;
        self.media_loaded = false;
        subtitle_origins()
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }

    pub(super) fn register_subtitles(
        &mut self,
        subtitles: impl IntoIterator<Item = ExternalSubtitle>,
    ) {
        for subtitle in subtitles {
            if !self
                .subtitle_catalog
                .iter()
                .any(|known| known.url == subtitle.url)
            {
                self.subtitle_catalog.push(subtitle);
            }
        }
    }

    pub(super) fn on_file_loaded(&mut self) -> Vec<ExternalSubtitle> {
        self.media_loaded = true;
        self.take_pending_subtitles()
    }

    pub(super) fn take_pending_subtitles(&mut self) -> Vec<ExternalSubtitle> {
        if !self.media_loaded {
            return Vec::new();
        }
        let mut pending = Vec::new();
        for subtitle in &self.subtitle_catalog {
            if self.loaded_subtitle_urls.insert(subtitle.url.clone()) {
                pending.push(subtitle.clone());
            }
        }
        pending
    }
}

pub(super) struct StatisticsPoll {
    pub(super) key: (String, u16),
    pub(super) cancellation: CancellationToken,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum RecoveryDisposition {
    Scheduled,
    InFlight,
    Exhausted,
    Unavailable,
}

pub(super) fn schedule_automatic_recovery(
    state: &PlaybackState,
    session: &Arc<Mutex<SessionState>>,
    controller: &Arc<OnceLock<PlaybackController>>,
    ui: &slint::Weak<MainWindow>,
    runtime_handle: &tokio::runtime::Handle,
) -> RecoveryDisposition {
    let Some(controller) = controller.get().cloned() else {
        return RecoveryDisposition::Unavailable;
    };
    let (generation, url, start_at) = {
        let mut current = lock_session(session);
        if current
            .recovery_task
            .as_ref()
            .is_some_and(|task| !task.is_finished())
        {
            return RecoveryDisposition::InFlight;
        }
        current.recovery_task = None;
        if !current.recovery.claim_automatic_retry() {
            return RecoveryDisposition::Exhausted;
        }
        let Some(url) = current.url.clone() else {
            return RecoveryDisposition::Unavailable;
        };
        let start_at = (state.duration > 0.0).then_some(current.last_time.saturating_sub(3) as f64);
        (current.playback_generation, url, start_at)
    };

    let task_session = session.clone();
    let task_ui = ui.clone();
    let task = runtime_handle.spawn(async move {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let current_source = {
            let mut current = lock_session(&task_session);
            let current_source = current.playback_generation == generation
                && current.url.as_deref() == Some(url.as_str());
            if current_source {
                current.load_requested_at = Some(Instant::now());
                current.begin_subtitle_reload();
            }
            current.recovery_task = None;
            current_source
        };
        if !current_source {
            tracing::debug!(generation, "discarded stale playback recovery callback");
            return;
        }
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = task_ui.upgrade() {
                ui.set_player_error("".into());
                ui.set_player_loading(true);
                ui.set_player_status_message("Retrying the same source (1/1)…".into());
            }
        });
        let auth_token = embedded_server_load_token(&url);
        log_command(controller.send(PlaybackCommand::Load {
            url,
            start_at,
            auth_token,
        }));
    });
    lock_session(session).recovery_task = Some(task);
    RecoveryDisposition::Scheduled
}

/// Returns the embedded stream server's auth token strictly when `url_str`
/// targets that server's origin AND hits a token-protected media route.
/// Plain torrent `/{hash}/{idx}` streams intentionally return `None` so
/// `http-header-fields` is not attached unnecessarily.
pub(super) fn embedded_server_load_token(url_str: &str) -> Option<String> {
    let token = core_env::embedded_server_token_for(url_str)?;
    let parsed = url::Url::parse(url_str).ok()?;
    let path = parsed.path();
    let protected = path.starts_with("/proxy")
        || path.starts_with("/ftp")
        || path.starts_with("/zip")
        || path.starts_with("/rar")
        || path.starts_with("/7zip")
        || path.starts_with("/tar")
        || path.starts_with("/tgz")
        || path.starts_with("/nzb")
        || path.starts_with("/yt")
        || path.starts_with("/hlsv2");
    protected.then(|| token.to_owned())
}

pub(super) fn consume_end_sleep_timer(session: &Arc<Mutex<SessionState>>) -> bool {
    let mut current = lock_session(session);
    let should_stop = current
        .sleep_timer
        .as_mut()
        .is_some_and(crate::player_features::SleepTimerState::consume_episode_end);
    if should_stop {
        cancel_sleep_timer(&mut current);
    } else if current.sleep_timer.as_ref().is_some_and(|timer| {
        matches!(
            timer.mode,
            crate::player_features::SleepMode::EndOfCurrent
                | crate::player_features::SleepMode::EndOfNext
        )
    }) {
        current.preserve_end_timer_for_next_load = true;
    }
    should_stop
}

pub(super) fn resolve_config_dir() -> PathBuf {
    crate::paths::get().mpv().to_path_buf()
}

/// Rewrites a YouTube selection back to its watch URL so MPV's `ytdl_hook`
/// resolves it instead of the streaming server.
///
/// The server can only redirect to a single progressive rendition, and YouTube
/// caps those at 360p; the hook merges the separate adaptive video and audio
/// tracks and so reaches the source quality.
pub(super) fn youtube_watch_url(
    stream: &stremio_core::types::resource::Stream<
        stremio_core::types::streams::ConvertedStreamSource,
    >,
) -> Option<String> {
    match &stream.source {
        stremio_core::types::streams::ConvertedStreamSource::YouTube { yt_id, .. } => {
            Some(format!("https://www.youtube.com/watch?v={yt_id}"))
        }
        _ => None,
    }
}

/// Where MPV's `ytdl_hook` should look for `yt-dlp`.
///
/// The streaming server owns the binary — it downloads and refreshes it — so the
/// path is taken from there rather than guessed, and [`None`] simply means the
/// hook can find `yt-dlp` on `PATH` without help.
pub(super) fn resolve_ytdl_path() -> Option<PathBuf> {
    stream_server::ytdlp::player_path(crate::paths::get().streaming_server())
}

pub(super) fn resolve_spatial_audio_sofa_path(config_dir: &Path) -> Option<PathBuf> {
    std::env::var_os("STREMIO_SOFA_PATH")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| Some(config_dir.join("hrtf").join("default.sofa")))
}

pub(super) fn send_or_show(
    controller: &PlaybackController,
    command: PlaybackCommand,
    ui: &slint::Weak<MainWindow>,
) {
    if let Err(error) = controller.send(command) {
        show_player_error(ui, error.to_string());
    }
}

pub(super) fn log_command(result: Result<(), playback_mpv::MpvError>) {
    if let Err(error) = result {
        tracing::error!(%error, "MPV command failed");
    }
}

pub(super) fn lock_session(
    session: &Mutex<SessionState>,
) -> std::sync::MutexGuard<'_, SessionState> {
    session
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(super) fn cancel_sleep_timer(session: &mut SessionState) {
    if let Some(timer) = session.sleep_timer.take() {
        timer.cancellation.cancel();
    }
    if let Some(task) = session.sleep_task.take() {
        task.abort();
    }
    session.preserve_end_timer_for_next_load = false;
}

pub(super) fn read_state(
    state: &RwLock<Arc<PlaybackState>>,
) -> std::sync::RwLockReadGuard<'_, Arc<PlaybackState>> {
    state
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(super) fn lock_statistics_poll(
    poll: &Mutex<Option<StatisticsPoll>>,
) -> std::sync::MutexGuard<'_, Option<StatisticsPoll>> {
    poll.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(super) fn cancel_statistics_poll(poll: &Mutex<Option<StatisticsPoll>>) {
    if let Some(poll) = lock_statistics_poll(poll).take() {
        poll.cancellation.cancel();
    }
}

pub(super) fn unload_player(
    controller: &PlaybackController,
    core: &Arc<Runtime<DesktopEnv, AppModel>>,
    statistics_poll: &Mutex<Option<StatisticsPoll>>,
    session: &Mutex<SessionState>,
    discord_rpc: &Arc<crate::discord::DiscordRpc>,
    thumbnails: &crate::thumbnail_preview::ThumbnailPreview,
) {
    cancel_statistics_poll(statistics_poll);
    let mut current = lock_session(session);
    if let Some(task) = current.tidb_task.take() {
        task.abort();
    }
    if let Some(task) = current.aniskip_task.take() {
        task.abort();
    }
    if let Some(task) = current.recovery_task.take() {
        task.abort();
    }
    if let Some(task) = current.subtitle_sync_task.take() {
        task.abort();
    }
    cancel_sleep_timer(&mut current);
    let next_generation = current.playback_generation.wrapping_add(1);
    let preserved_style = current.subtitle_style.clone();
    let preserved_sync = current.subtitle_sync.clone();
    *current = SessionState {
        playback_generation: next_generation,
        subtitle_style: preserved_style,
        subtitle_sync: preserved_sync,
        ..SessionState::default()
    };
    drop(current);
    thumbnails.unload(next_generation);
    let _ = discord_rpc.clear_activity();
    log_command(controller.send(PlaybackCommand::CancelSilenceSkip));
    log_command(controller.send(PlaybackCommand::Stop));
    core.dispatch(RuntimeAction {
        field: Some(AppModelField::Player),
        action: Action::Unload,
    });
}
