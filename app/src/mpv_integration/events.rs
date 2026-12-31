use super::*;

#[expect(
    clippy::too_many_arguments,
    reason = "internal event dispatcher wiring independent subsystem handles; grouping them into a struct would add indirection without reuse"
)]
pub(super) fn handle_event(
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
            let controller_slot = controller.clone();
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
                runtime_handle.spawn(crate::rustysubs::maybe_provision_for_playback(
                    session.clone(),
                    state_slot.clone(),
                    controller_slot.clone(),
                    core.clone(),
                    ui.clone(),
                ));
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
