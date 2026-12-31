use super::*;

fn apply_style_and_project(
    controller: &PlaybackController,
    weak: &slint::Weak<MainWindow>,
    style: &crate::subtitle_sync::SubtitleStyle,
) {
    apply_subtitle_style_to_mpv(controller, style);
    if let Some(ui) = weak.upgrade() {
        project_subtitle_style_to_ui(&ui, style);
    }
}

impl NativePlaybackBridge {
    pub(super) fn install_callbacks(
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
            let weak = ui.as_weak();
            move |percent| {
                let percent = percent.clamp(50.0, 200.0);
                log_command(controller.send(PlaybackCommand::SetSubtitleScale(
                    f64::from(percent) / 100.0,
                )));
                update_stream_state(&core, |stream_state| {
                    stream_state.subtitle_size = Some(percent);
                });
                crate::models::settings::update_profile_settings(&core, |settings| {
                    settings.subtitles_size = percent.round().clamp(50.0, 200.0) as u8;
                });
                if let Some(ui) = weak.upgrade() {
                    ui.set_player_subtitle_size_percent(percent);
                }
            }
        });

        ui.on_player_change_subtitle_offset({
            let controller = self.controller.clone();
            let core = core.clone();
            let weak = ui.as_weak();
            move |percent| {
                let percent = percent.clamp(0.0, 100.0);
                log_command(controller.send(PlaybackCommand::SetSubtitlePosition(
                    mpv_sub_pos_from_offset(f64::from(percent)),
                )));
                update_stream_state(&core, |stream_state| {
                    stream_state.subtitle_offset = Some(percent);
                });
                crate::models::settings::update_profile_settings(&core, |settings| {
                    settings.subtitles_offset = percent.round().clamp(0.0, 100.0) as u8;
                });
                if let Some(ui) = weak.upgrade() {
                    ui.set_player_subtitle_offset_percent(percent);
                }
            }
        });

        ui.on_player_change_subtitle_font({
            let controller = self.controller.clone();
            let session = self.session.clone();
            let weak = ui.as_weak();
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
                apply_style_and_project(&controller, &weak, &style);
                crate::subtitle_sync::schedule_style_save(style);
            }
        });

        ui.on_player_change_subtitle_text_color({
            let controller = self.controller.clone();
            let session = self.session.clone();
            let weak = ui.as_weak();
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
                apply_style_and_project(&controller, &weak, &style);
                crate::subtitle_sync::schedule_style_save(style);
            }
        });

        ui.on_player_change_subtitle_border_color({
            let controller = self.controller.clone();
            let session = self.session.clone();
            let weak = ui.as_weak();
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
                apply_style_and_project(&controller, &weak, &style);
                crate::subtitle_sync::schedule_style_save(style);
            }
        });

        ui.on_player_change_subtitle_border_size({
            let controller = self.controller.clone();
            let session = self.session.clone();
            let weak = ui.as_weak();
            move |size| {
                let style = {
                    let mut guard = lock_session(&session);
                    guard.subtitle_style.border_size = size;
                    guard.subtitle_style.override_ass = true;
                    guard.subtitle_style.sanitized()
                };
                apply_style_and_project(&controller, &weak, &style);
                crate::subtitle_sync::schedule_style_save(style);
            }
        });

        ui.on_player_change_subtitle_shadow_offset({
            let controller = self.controller.clone();
            let session = self.session.clone();
            let weak = ui.as_weak();
            move |offset| {
                let style = {
                    let mut guard = lock_session(&session);
                    guard.subtitle_style.shadow_offset = offset;
                    guard.subtitle_style.override_ass = true;
                    guard.subtitle_style.sanitized()
                };
                apply_style_and_project(&controller, &weak, &style);
                crate::subtitle_sync::schedule_style_save(style);
            }
        });

        ui.on_player_change_subtitle_back_color({
            let controller = self.controller.clone();
            let session = self.session.clone();
            let weak = ui.as_weak();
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
                apply_style_and_project(&controller, &weak, &style);
                crate::subtitle_sync::schedule_style_save(style);
            }
        });

        ui.on_player_change_subtitle_back_opacity({
            let controller = self.controller.clone();
            let session = self.session.clone();
            let weak = ui.as_weak();
            move |opacity| {
                let style = {
                    let mut guard = lock_session(&session);
                    guard.subtitle_style.back_opacity = opacity;
                    guard.subtitle_style.override_ass = true;
                    guard.subtitle_style.sanitized()
                };
                apply_style_and_project(&controller, &weak, &style);
                crate::subtitle_sync::schedule_style_save(style);
            }
        });

        ui.on_player_toggle_subtitle_override_ass({
            let controller = self.controller.clone();
            let session = self.session.clone();
            let weak = ui.as_weak();
            move |enabled| {
                let style = {
                    let mut guard = lock_session(&session);
                    guard.subtitle_style.override_ass = enabled;
                    guard.subtitle_style.sanitized()
                };
                apply_style_and_project(&controller, &weak, &style);
                crate::subtitle_sync::schedule_style_save(style);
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
                crate::subtitle_sync::schedule_style_save(style);
            }
        });

        ui.on_player_reset_subtitle_style({
            let controller = self.controller.clone();
            let core = core.clone();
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
                log_command(controller.send(PlaybackCommand::SetSubtitleScale(1.0)));
                log_command(controller.send(PlaybackCommand::SetSubtitlePosition(
                    mpv_sub_pos_from_offset(5.0),
                )));
                update_stream_state(&core, |stream_state| {
                    stream_state.subtitle_size = Some(100.0);
                    stream_state.subtitle_offset = Some(5.0);
                });
                crate::models::settings::update_profile_settings(&core, |settings| {
                    settings.subtitles_size = 100;
                    settings.subtitles_offset = 5;
                });
                if let Some(ui) = weak.upgrade() {
                    project_subtitle_style_to_ui(&ui, &style);
                    ui.set_player_subtitle_size_percent(100.0);
                    ui.set_player_subtitle_offset_percent(5.0);
                }
                crate::toast::success_weak(weak.clone(), "Subtitle style restored");
                crate::subtitle_sync::schedule_style_save(style);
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

        ui.on_player_toggle_subtitle_voice_sync({
            let controller = self.controller.clone();
            let session = self.session.clone();
            let state = self.state.clone();
            let core = core.clone();
            let weak = ui.as_weak();
            move |enabled| {
                let (settings, auto_active) = {
                    let mut guard = lock_session(&session);
                    guard.subtitle_sync.voice_sync = enabled;
                    (guard.subtitle_sync.clone(), guard.subtitle_sync.auto_sync)
                };
                tokio::spawn(crate::subtitle_sync::save_sync_for_active_profile(settings));
                if enabled && auto_active {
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

        ui.on_player_fetch_subtitles({
            let controller = self.controller.clone();
            let session = self.session.clone();
            let state = self.state.clone();
            let core = core.clone();
            let weak = ui.as_weak();
            move || {
                tokio::spawn(crate::rustysubs::fetch_subtitles_now(
                    session.clone(),
                    state.clone(),
                    controller.clone(),
                    core.clone(),
                    weak.clone(),
                ));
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
                if active {
                    ui.set_is_fullscreen(false);
                } else if let Some(ui) = weak.upgrade() {
                    crate::fullscreen::sync_from_window(&ui);
                }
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
            let weak = ui.as_weak();
            move || {
                let url = lock_session(&session).url.clone();
                let Some(url) = url else {
                    tracing::warn!("cannot copy stream link before a stream is loaded");
                    crate::toast::error_weak(
                        weak.clone(),
                        "Cannot copy the link before a stream is loaded.",
                    );
                    return;
                };
                match arboard::Clipboard::new().and_then(|mut clipboard| clipboard.set_text(url)) {
                    Ok(()) => {
                        tracing::info!("stream link copied to clipboard");
                        crate::toast::success_weak(weak.clone(), "Stream link copied");
                    }
                    Err(error) => {
                        tracing::error!(%error, "failed to copy stream link");
                        crate::toast::error_weak(weak.clone(), "Could not copy the stream link.");
                    }
                }
            }
        });

        ui.on_player_copy_magnet_link({
            let core = core.clone();
            let weak = ui.as_weak();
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
                    crate::toast::error_weak(
                        weak.clone(),
                        "No magnet link is available for this stream.",
                    );
                    return;
                };
                match arboard::Clipboard::new().and_then(|mut clipboard| clipboard.set_text(link)) {
                    Ok(()) => {
                        tracing::info!("magnet link copied to clipboard");
                        crate::toast::success_weak(weak.clone(), "Magnet link copied");
                    }
                    Err(error) => {
                        tracing::error!(%error, "failed to copy magnet link");
                        crate::toast::error_weak(weak.clone(), "Could not copy the magnet link.");
                    }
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
                    tracing::error!(%error, "failed to open subtitle URL");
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
                                "failed to open stream in default external handler"
                            );
                        }
                    }
                    Err(error) => {
                        tracing::error!(%error, "failed to launch external player");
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
            let session = self.session.clone();
            move || {
                let url = lock_session(&session).url.clone();
                let Some(url) = url else {
                    tracing::warn!("cannot download video before a stream is loaded");
                    return;
                };
                if let Err(error) = crate::callbacks::open_safe_http_url(&url) {
                    tracing::error!(%error, "failed to open video download URL");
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
                        crate::fullscreen::exit(&ui);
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
                        crate::fullscreen::exit(&ui);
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
                        crate::fullscreen::exit(&ui);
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
                        crate::fullscreen::exit(&ui);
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
                    crate::fullscreen::toggle(&ui);
                }
            }
        });
    }
}
