use std::sync::{
    Arc, Mutex, RwLock,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

use playback_mpv::PlaybackState;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel, winit_030::WinitWindowAccessor};

use crate::{
    MainWindow,
    mpv_format::{format_time, hdr_mode_index, language_label, subtitle_track_label, track_label},
    mpv_subtitles::subtitle_origin,
};

#[derive(Default)]
struct PlayerUiProjectionCache {
    previous: Option<Arc<PlaybackState>>,
}

#[derive(Default)]
pub(super) struct UiStateScheduler {
    pending: AtomicBool,
    generation: AtomicU64,
    projection: Mutex<PlayerUiProjectionCache>,
}

/// Converts Stremio's bottom-up subtitle offset (`0` = bottom, `100` = top) to
/// libmpv's top-down `sub-pos` (`0` = top, `100` = bottom).
pub(crate) fn mpv_sub_pos_from_offset(offset_from_bottom: f64) -> f64 {
    (100.0 - offset_from_bottom.clamp(0.0, 100.0)).clamp(0.0, 100.0)
}

pub(super) fn queue_player_status(ui: &slint::Weak<MainWindow>, message: impl Into<SharedString>) {
    let message = message.into();
    let ui = ui.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui.upgrade() {
            ui.set_player_status_message(message);
        }
    });
}

pub(super) fn show_player_error(ui: &slint::Weak<MainWindow>, message: String) {
    tracing::error!(error = %message, "player error shown in UI");
    let ui = ui.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui.upgrade() {
            ui.set_player_loading(false);
            ui.set_player_buffering(false);
            ui.set_player_has_video_frame(false);
            ui.set_player_error(message.into());
        }
    });
}

pub(super) fn schedule_ui_state(
    ui: &slint::Weak<MainWindow>,
    state: &Arc<RwLock<Arc<PlaybackState>>>,
    scheduler: &Arc<UiStateScheduler>,
    autohide_task: &Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
    runtime_handle: &tokio::runtime::Handle,
) {
    scheduler.generation.fetch_add(1, Ordering::AcqRel);
    enqueue_ui_state(ui, state, scheduler, autohide_task, runtime_handle);
}

fn enqueue_ui_state(
    ui: &slint::Weak<MainWindow>,
    state: &Arc<RwLock<Arc<PlaybackState>>>,
    scheduler: &Arc<UiStateScheduler>,
    autohide_task: &Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
    runtime_handle: &tokio::runtime::Handle,
) {
    if scheduler.pending.swap(true, Ordering::AcqRel) {
        return;
    }
    let ui = ui.clone();
    let state = state.clone();
    let scheduler = scheduler.clone();
    let failed_scheduler = scheduler.clone();
    let autohide_task = autohide_task.clone();
    let runtime_handle = runtime_handle.clone();
    let result = slint::invoke_from_event_loop(move || {
        let applied_generation = scheduler.generation.load(Ordering::Acquire);
        let snapshot = state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(ui) = ui.upgrade() {
            let mut projection = scheduler
                .projection
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            apply_state_to_ui(
                &ui,
                snapshot,
                &mut projection,
                &autohide_task,
                &runtime_handle,
            );
        }
        scheduler.pending.store(false, Ordering::Release);
        if scheduler.generation.load(Ordering::Acquire) != applied_generation {
            enqueue_ui_state(&ui, &state, &scheduler, &autohide_task, &runtime_handle);
        }
    });
    if let Err(error) = result {
        failed_scheduler.pending.store(false, Ordering::Release);
        tracing::error!(%error, "could not enqueue MPV state projection on the Slint event loop");
    }
}

fn apply_state_to_ui(
    ui: &MainWindow,
    state: Arc<PlaybackState>,
    projection: &mut PlayerUiProjectionCache,
    autohide_task: &Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
    runtime_handle: &tokio::runtime::Handle,
) {
    let previous = projection.previous.as_deref();
    let was_paused = previous
        .map(|previous| previous.paused)
        .unwrap_or_else(|| ui.get_player_paused());
    let is_paused = state.paused;

    if previous.is_none_or(|previous| previous.loading != state.loading) {
        ui.set_player_loading(state.loading);
    }
    if previous.is_none_or(|previous| previous.buffering != state.buffering) {
        ui.set_player_buffering(state.buffering);
    }
    if previous
        .is_none_or(|previous| previous.cache_buffering_percent != state.cache_buffering_percent)
    {
        ui.set_player_buffering_percent(state.cache_buffering_percent as f32);
    }
    if previous.is_none_or(|previous| previous.paused != is_paused) {
        ui.set_player_paused(is_paused);
    }
    if previous.is_none_or(|previous| previous.volume != state.volume) {
        ui.set_player_volume(state.volume as f32);
    }
    if previous.is_none_or(|previous| previous.muted != state.muted) {
        ui.set_player_muted(state.muted);
    }
    if previous.is_none_or(|previous| previous.speed != state.speed) {
        ui.set_player_playback_speed(state.speed as f32);
    }

    let progress = if state.duration > 0.0 {
        (state.time / state.duration).clamp(0.0, 1.0) as f32
    } else {
        0.0
    };
    let previous_progress = previous.map(|previous| {
        if previous.duration > 0.0 {
            (previous.time / previous.duration).clamp(0.0, 1.0) as f32
        } else {
            0.0
        }
    });
    if previous_progress != Some(progress) {
        ui.set_player_progress(progress);
    }

    let elapsed_second = state.time.round().max(0.0) as u64;
    if previous.is_none_or(|previous| previous.time.round().max(0.0) as u64 != elapsed_second) {
        ui.set_player_elapsed_time_str(format_time(state.time).into());
    }
    let duration_second = state.duration.round().max(0.0) as u64;
    if previous.is_none_or(|previous| previous.duration.round().max(0.0) as u64 != duration_second)
    {
        ui.set_player_total_time_str(format_time(state.duration).into());
        ui.set_player_duration_seconds(state.duration.max(0.0) as f32);
    }

    let audio_tracks_changed =
        previous.is_none_or(|previous| previous.audio_tracks != state.audio_tracks);
    if audio_tracks_changed {
        let audio_labels = state
            .audio_tracks
            .iter()
            .map(|track| track_label(&track.title, &track.language, &track.codec))
            .map(SharedString::from)
            .collect::<Vec<_>>();
        ui.set_player_audio_tracks(ModelRc::new(VecModel::from(audio_labels)));
        let audio_language_labels = state
            .audio_tracks
            .iter()
            .map(|track| language_label(track.language.as_deref()))
            .map(SharedString::from)
            .collect::<Vec<_>>();
        ui.set_player_audio_track_languages(ModelRc::new(VecModel::from(audio_language_labels)));
        let audio_detail_labels = state
            .audio_tracks
            .iter()
            .map(|track| {
                track
                    .title
                    .as_deref()
                    .or(track.codec.as_deref())
                    .unwrap_or("Audio track")
            })
            .map(SharedString::from)
            .collect::<Vec<_>>();
        ui.set_player_audio_track_labels(ModelRc::new(VecModel::from(audio_detail_labels)));
    }
    if audio_tracks_changed
        || previous.is_none_or(|previous| previous.active_audio_track != state.active_audio_track)
    {
        ui.set_player_active_audio_idx(
            state
                .active_audio_track
                .as_ref()
                .and_then(|active| {
                    state
                        .audio_tracks
                        .iter()
                        .position(|track| &track.id == active)
                })
                .and_then(|index| i32::try_from(index).ok())
                .unwrap_or(-1),
        );
    }

    let subtitle_tracks_changed =
        previous.is_none_or(|previous| previous.subtitle_tracks != state.subtitle_tracks);
    if subtitle_tracks_changed {
        tracing::info!(
            subtitle_track_count = state.subtitle_tracks.len(),
            active_subtitle_track = ?state.active_subtitle_track,
            "projected MPV subtitle tracks to UI"
        );
        let subtitle_labels = state
            .subtitle_tracks
            .iter()
            .map(subtitle_track_label)
            .map(SharedString::from)
            .collect::<Vec<_>>();
        ui.set_player_subtitles_tracks(ModelRc::new(VecModel::from(subtitle_labels)));
        let subtitle_track_languages = state
            .subtitle_tracks
            .iter()
            .map(|track| language_label(track.language.as_deref()))
            .collect::<Vec<_>>();
        ui.set_player_subtitle_track_languages(ModelRc::new(VecModel::from(
            subtitle_track_languages
                .iter()
                .map(|label| SharedString::from(label.as_str()))
                .collect::<Vec<_>>(),
        )));
        let subtitle_track_origins = state
            .subtitle_tracks
            .iter()
            .map(|track| {
                if !track.external {
                    return "Embedded".to_owned();
                }
                subtitle_origin(track.source_url.as_deref())
                    .unwrap_or_else(|| "External".to_owned())
            })
            .map(SharedString::from)
            .collect::<Vec<_>>();
        ui.set_player_subtitle_track_origins(ModelRc::new(VecModel::from(subtitle_track_origins)));
        let mut subtitle_languages = Vec::<SharedString>::new();
        let mut subtitle_language_track_indices = Vec::<i32>::new();
        for (index, language) in subtitle_track_languages.iter().enumerate() {
            if subtitle_languages
                .iter()
                .any(|existing| existing.as_str() == language)
            {
                continue;
            }
            subtitle_languages.push(language.as_str().into());
            if let Ok(index) = i32::try_from(index) {
                subtitle_language_track_indices.push(index);
            }
        }
        ui.set_player_subtitle_languages(ModelRc::new(VecModel::from(subtitle_languages)));
        ui.set_player_subtitle_language_track_indices(ModelRc::new(VecModel::from(
            subtitle_language_track_indices,
        )));
    }
    if subtitle_tracks_changed
        || previous
            .is_none_or(|previous| previous.active_subtitle_track != state.active_subtitle_track)
    {
        ui.set_player_active_subtitle_idx(
            state
                .active_subtitle_track
                .as_ref()
                .and_then(|active| {
                    state
                        .subtitle_tracks
                        .iter()
                        .position(|track| &track.id == active)
                })
                .and_then(|index| i32::try_from(index).ok())
                .unwrap_or(-1),
        );
    }
    if previous.is_none_or(|previous| previous.ab_loop_a != state.ab_loop_a) {
        ui.set_player_ab_loop_a(state.ab_loop_a.unwrap_or(-1.0) as f32);
    }
    if previous.is_none_or(|previous| previous.ab_loop_b != state.ab_loop_b) {
        ui.set_player_ab_loop_b(state.ab_loop_b.unwrap_or(-1.0) as f32);
    }
    if previous.is_none_or(|previous| previous.hdr_mode != state.hdr_mode) {
        ui.set_player_hdr_mode(hdr_mode_index(state.hdr_mode));
    }
    if previous.is_none_or(|previous| previous.hdr_content != state.hdr_content) {
        ui.set_player_hdr_content(state.hdr_content);
    }
    if previous.is_none_or(|previous| {
        previous.hdr_passthrough_available != state.hdr_passthrough_available
    }) {
        ui.set_player_hdr_passthrough_available(state.hdr_passthrough_available);
    }

    if previous.is_none_or(|previous| previous.video_format != state.video_format) {
        ui.set_player_video_format(state.video_format.as_deref().unwrap_or_default().into());
    }
    if previous.is_none_or(|previous| previous.audio_format != state.audio_format) {
        ui.set_player_audio_format(state.audio_format.as_deref().unwrap_or_default().into());
    }
    if previous.is_none_or(|previous| previous.file_format != state.file_format) {
        ui.set_player_file_format(state.file_format.as_deref().unwrap_or_default().into());
    }
    if previous.is_none_or(|previous| previous.hardware_decoder != state.hardware_decoder) {
        ui.set_player_hwdec(state.hardware_decoder.as_deref().unwrap_or_default().into());
    }

    let buffered_percent = if state.duration > 0.0 {
        ((state.buffered_until / state.duration) * 100.0).clamp(0.0, 100.0) as f32
    } else {
        0.0
    };
    let previous_buffered_percent = previous.map(|previous| {
        if previous.duration > 0.0 {
            ((previous.buffered_until / previous.duration) * 100.0).clamp(0.0, 100.0) as f32
        } else {
            0.0
        }
    });
    if previous_buffered_percent != Some(buffered_percent) {
        ui.set_player_buffered_percent(buffered_percent);
    }

    if was_paused && !is_paused {
        reset_autohide_timer(ui, autohide_task, runtime_handle);
    }
    projection.previous = Some(state);
}

pub(super) fn lock_autohide_task(
    task: &Mutex<Option<tokio::task::JoinHandle<()>>>,
) -> std::sync::MutexGuard<'_, Option<tokio::task::JoinHandle<()>>> {
    task.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Whether we have hidden the OS pointer for the player's idle state.
///
/// The cursor is global window state — one main window, one pointer — so a
/// single flag lets both the activity and the autohide-timer paths flip it
/// without threading extra state through the event plumbing. It also coalesces
/// calls: `set_player_cursor_hidden` only touches winit on an actual
/// transition, never on every mouse-move activity tick.
static PLAYER_CURSOR_HIDDEN: AtomicBool = AtomicBool::new(false);

/// Show or hide the OS pointer over the video surface.
///
/// Slint's declarative `mouse-cursor` (see `player.slint`) is only pushed to
/// the OS while a pointer event is being dispatched — the core recomputes the
/// cursor exclusively inside `process_mouse_input`. The inactivity timer fires
/// with no pointer event, so the `mouse-cursor: none` binding never reaches the
/// window on its own; we have to drive it here instead.
///
/// winit's `set_cursor_visible` is not free — on Windows it hops to the window
/// thread and blocks on the reply — so skip it whenever the state already
/// matches, and only remember the new state once the window actually applied it.
pub(super) fn set_player_cursor_hidden(ui: &MainWindow, hidden: bool) {
    if PLAYER_CURSOR_HIDDEN.load(Ordering::Relaxed) == hidden {
        return;
    }
    let applied = ui
        .window()
        .with_winit_window(|window| window.set_cursor_visible(!hidden))
        .is_some();
    if applied {
        PLAYER_CURSOR_HIDDEN.store(hidden, Ordering::Relaxed);
    }
}

pub(super) fn reset_autohide_timer(
    ui: &MainWindow,
    autohide_task: &Arc<Mutex<Option<tokio::task::JoinHandle<()>>>>,
    runtime_handle: &tokio::runtime::Handle,
) {
    let is_paused = ui.get_player_paused();

    // 1. Ensure controls and the pointer are visible when activity is triggered
    ui.set_player_controls_visible(true);
    set_player_cursor_hidden(ui, false);

    // 2. Abort the previous timer task if any
    if let Some(handle) = lock_autohide_task(autohide_task).take() {
        handle.abort();
    }

    // 3. If playing, spawn a new timer to auto-hide controls after 3 seconds
    if !is_paused {
        let weak_ui = ui.as_weak();
        *lock_autohide_task(autohide_task) = Some(runtime_handle.spawn(async move {
            tokio::time::sleep(tokio::time::Duration::from_secs(3)).await;
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak_ui.upgrade()
                    && !ui.get_player_paused()
                    && !ui.get_player_show_subtitles_menu()
                    && !ui.get_player_show_audio_menu()
                    && !ui.get_player_show_speed_menu()
                    && !ui.get_player_show_stats_menu()
                    && !ui.get_player_show_options_menu()
                    && !ui.get_player_show_playlist_drawer()
                    && !ui.get_player_show_context_menu()
                {
                    ui.set_player_controls_visible(false);
                    ui.invoke_player_seek_leave();
                    set_player_cursor_hidden(&ui, true);
                }
            });
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::mpv_sub_pos_from_offset;

    #[test]
    fn subtitle_offset_maps_bottom_up_to_mpv_sub_pos() {
        assert_eq!(mpv_sub_pos_from_offset(5.0), 95.0);
        assert_eq!(mpv_sub_pos_from_offset(0.0), 100.0);
        assert_eq!(mpv_sub_pos_from_offset(100.0), 0.0);
        assert_eq!(mpv_sub_pos_from_offset(-10.0), 100.0);
        assert_eq!(mpv_sub_pos_from_offset(150.0), 0.0);
    }
}
