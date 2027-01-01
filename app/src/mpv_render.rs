use std::{
    sync::{Arc, Mutex, RwLock},
    time::{Duration, Instant},
};

use anyhow::anyhow;
use playback_mpv::{
    PlaybackCommand, PlaybackController, PlaybackState, RenderContext, RenderOutcome, RenderSource,
};
use slint::{
    BorrowedOpenGLTextureBuilder, BorrowedOpenGLTextureOrigin, ComponentHandle, ModelRc,
    SharedString, VecModel,
};

use crate::MainWindow;

pub(super) type SharedShaderCoordinator = Arc<Mutex<crate::shaders::ShaderCoordinator>>;

pub(super) fn dispatch_shader_update(
    controller: &PlaybackController,
    ui: &slint::Weak<MainWindow>,
    update: crate::shaders::ShaderUpdate,
) {
    if let Some(command) = update.command {
        tracing::info!(
            request_id = command.request_id,
            shader_count = command.paths.len(),
            "configuring MPV video shaders"
        );
        if let Err(error) = controller.send(PlaybackCommand::ConfigureVideoShaders {
            request_id: command.request_id,
            paths: command.paths,
        }) {
            tracing::error!(%error, "MPV command failed");
        }
    }

    let projection = update.projection;
    let ui = ui.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui.upgrade() {
            ui.set_player_active_shader_preset(projection.active_preset.index() as i32);
            ui.set_player_shader_preset_available(ModelRc::new(VecModel::from(
                projection.availability.to_vec(),
            )));
            ui.set_player_shader_status(SharedString::from(projection.status));
        }
    });
}

pub(super) fn lock_shader_coordinator(
    coordinator: &SharedShaderCoordinator,
) -> std::sync::MutexGuard<'_, crate::shaders::ShaderCoordinator> {
    coordinator
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(super) fn install_renderer(
    ui: &MainWindow,
    source: RenderSource,
    playback_state: Arc<RwLock<Arc<PlaybackState>>>,
    load_requested_at: impl Fn() -> Option<Instant> + 'static,
    controller: PlaybackController,
    shader_coordinator: SharedShaderCoordinator,
) -> anyhow::Result<()> {
    tracing::info!(
        backend = "winit",
        renderer = "skia-opengl",
        "installing MPV renderer"
    );
    let window_weak = ui.as_weak();
    let mut context: Option<RenderContext> = None;
    let mut prewarm_spawned = false;
    let mut render_target_ready = false;
    let mut initial_surface_logged = false;
    let mut last_reported_load = None;
    let mut last_player_visible = None;
    let mut context_initialization_attempted = false;
    let mut missing_context_logged = false;
    let mut allocated_size: Option<(i32, i32)> = None;
    let mut pending_size: Option<(i32, i32)> = None;
    let mut pending_size_since = Instant::now();
    i_slint_renderer_skia::enable_external_gl_reset_tracking();
    ui.window()
        .set_rendering_notifier(move |state, graphics_api| {
            let is_rendering_setup = matches!(&state, slint::RenderingState::RenderingSetup);
            let is_after_rendering = matches!(&state, slint::RenderingState::AfterRendering);

            if is_rendering_setup {
                tracing::info!(?graphics_api, "Slint rendering setup started");
                context_initialization_attempted = false;
            }

            // Slint's GL context is live once the notifier runs, so this is the
            // safe point to warm the driver on a background thread without
            // blocking the UI thread's own context creation. Creating the MPV
            // context below waits on `gpu_prewarm::is_ready()`.
            if !prewarm_spawned {
                prewarm_spawned = true;
                let redraw_weak = window_weak.clone();
                crate::gpu_prewarm::spawn(move || {
                    let redraw_weak = redraw_weak.clone();
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = redraw_weak.upgrade() {
                            ui.window().request_redraw();
                        }
                    });
                });
            }

            // Fast startup deliberately installs MPV after the first window is
            // visible. In that case Slint's one-shot RenderingSetup notification
            // has already occurred, but its OpenGL context is equally current in
            // AfterRendering. Initialize there once, then request a new frame so
            // MPV draws in BeforeRendering and Slint composites the texture in
            // that same frame.
            if context.is_none()
                && !context_initialization_attempted
                && (is_rendering_setup || is_after_rendering)
                && crate::gpu_prewarm::is_ready()
            {
                context_initialization_attempted = true;
                if !is_rendering_setup {
                    tracing::info!(
                        ?graphics_api,
                        "initializing deferred MPV render context after Slint rendering"
                    );
                }
                if let Some(ui) = window_weak.upgrade() {
                    match create_render_context(&source, &window_weak, graphics_api) {
                        Ok(mut render_context) => {
                            let diagnostics = render_context.open_gl_diagnostics();
                            let capability = match diagnostics.video_shader_support() {
                                playback_mpv::VideoShaderSupport::Supported => {
                                    crate::shaders::ShaderContextCapability::Supported
                                }
                                playback_mpv::VideoShaderSupport::Unsupported(reason) => {
                                    crate::shaders::ShaderContextCapability::Unsupported(reason)
                                }
                            };
                            let shader_update = {
                                let mut coordinator = lock_shader_coordinator(&shader_coordinator);
                                coordinator.set_context_capability(capability)
                            };
                            tracing::info!(
                                backend = "winit",
                                renderer = "skia-opengl",
                                profile = ?diagnostics.profile,
                                context_profile = ?diagnostics.context_profile,
                                gl_major = diagnostics.major,
                                gl_minor = diagnostics.minor,
                                shader_support = ?diagnostics.video_shader_support(),
                                desired_preset = ?lock_shader_coordinator(&shader_coordinator)
                                    .desired_preset(),
                                effective_preset = ?shader_update.projection.active_preset,
                                "validated shared OpenGL shader capability"
                            );
                            dispatch_shader_update(&controller, &window_weak, shader_update);
                            i_slint_renderer_skia::mark_external_gl_state_dirty();
                            match ensure_render_target(&ui, &mut render_context) {
                                Ok(ready) => render_target_ready = ready,
                                Err(error) => tracing::error!(
                                    %error,
                                    "MPV video render target creation failed"
                                ),
                            }
                            let size = ui.window().size();
                            allocated_size = Some((
                                i32::try_from(size.width).unwrap_or(i32::MAX),
                                i32::try_from(size.height).unwrap_or(i32::MAX),
                            ));
                            pending_size = allocated_size;
                            pending_size_since = Instant::now();
                            context = Some(render_context);
                            missing_context_logged = false;
                            tracing::info!("MPV OpenGL render context created");
                            if !is_rendering_setup {
                                ui.window().request_redraw();
                            }
                        }
                        Err(error) => {
                            tracing::error!(%error, "could not create MPV render context")
                        }
                    }
                } else {
                    context_initialization_attempted = false;
                }
            }

            match state {
                slint::RenderingState::RenderingSetup => {}
                slint::RenderingState::BeforeRendering => {
                    let Some(ui) = window_weak.upgrade() else {
                        return;
                    };
                    let player_visible = ui.get_show_player();
                    if last_player_visible != Some(player_visible) {
                        last_player_visible = Some(player_visible);
                        tracing::info!(player_visible, "player render visibility changed");
                    }
                    if context.is_none() && player_visible && !missing_context_logged {
                        missing_context_logged = true;
                        tracing::warn!(
                            "player is visible but the MPV render context is unavailable"
                        );
                    }
                    if !player_visible {
                        if let Some(context) = context.as_mut() {
                            match context.process_updates(false) {
                                Ok(true) => {
                                    // `process_updates(false)` drained pending updates and
                                    // called `prepare_for_mpv` / `render_update`.
                                    i_slint_renderer_skia::mark_external_gl_state_dirty();
                                }
                                Ok(false) => {}
                                Err(error) => {
                                    tracing::error!(
                                        %error,
                                        "MPV hidden-frame update processing failed"
                                    );
                                }
                            }
                        }
                        return;
                    }

                    if let Some(context) = context.as_mut() {
                        let size = ui.window().size();
                        let requested_size = (
                            i32::try_from(size.width).unwrap_or(i32::MAX),
                            i32::try_from(size.height).unwrap_or(i32::MAX),
                        );
                        let is_minimized = requested_size.0 <= 0 || requested_size.1 <= 0;
                        if is_minimized {
                            // Keep the existing render target allocated across minimize/restore
                            // so restoring the window paints immediately without a 100ms stall.
                            return;
                        }
                        if pending_size != Some(requested_size) {
                            pending_size = Some(requested_size);
                            pending_size_since = Instant::now();
                        }
                        let resize_settled =
                            pending_size_since.elapsed() >= Duration::from_millis(100);
                        if !context.has_video_textures()
                            || (allocated_size != Some(requested_size) && resize_settled)
                        {
                            i_slint_renderer_skia::mark_external_gl_state_dirty();
                            match ensure_render_target_size(&ui, context, requested_size) {
                                Ok(ready) => {
                                    render_target_ready = ready;
                                    if ready {
                                        allocated_size = Some(requested_size);
                                    }
                                }
                                Err(error) => tracing::error!(
                                    %error,
                                    "MPV video render target creation failed"
                                ),
                            }
                        } else if allocated_size != Some(requested_size) {
                            ui.window().request_redraw();
                        }
                    } else {
                        render_target_ready = false;
                    }
                    if !render_target_ready {
                        return;
                    }
                    let size = ui.window().size();
                    if let Some(context) = context.as_mut() {
                        i_slint_renderer_skia::mark_external_gl_state_dirty();
                        let render_result = context.render();
                        if let Some(code) = context.take_gl_error() {
                            tracing::error!(
                                code = format_args!("{code:#x}"),
                                "OpenGL error after MPV render"
                            );
                        }
                        match render_result {
                            Ok(RenderOutcome::Rendered {
                                texture,
                                frame_ready,
                            }) => {
                                // SAFETY: `texture` was rendered into the live
                                // OpenGL texture owned by the GUI-thread render
                                // context when the Slint renderer's GL context is
                                // current; Slint borrows it only for this frame.
                                let image = unsafe {
                                    BorrowedOpenGLTextureBuilder::new_gl_2d_rgba_texture(
                                        texture.texture_id(),
                                        (texture.width(), texture.height()).into(),
                                    )
                                }
                                .origin(BorrowedOpenGLTextureOrigin::TopLeft)
                                .build();
                                ui.set_player_video_frame(image);
                                crate::performance::counters().record_mpv_frame_published();

                                if frame_ready {
                                    ui.set_player_has_video_frame(true);
                                }

                                let loaded = playback_state
                                    .read()
                                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                                    .loaded;
                                let playable_frame = frame_ready && loaded;

                                if !initial_surface_logged {
                                    initial_surface_logged = true;
                                    tracing::info!(
                                        width = size.width,
                                        height = size.height,
                                        texture_id = texture.texture_id().get(),
                                        "initial MPV video surface submitted to Slint"
                                    );
                                }
                                let load_started_at =
                                    playable_frame.then(&load_requested_at).flatten();
                                if load_started_at.is_some()
                                    && load_started_at != last_reported_load
                                {
                                    last_reported_load = load_started_at;
                                    tracing::info!(
                                        width = size.width,
                                        height = size.height,
                                        texture_id = texture.texture_id().get(),
                                        load_to_first_frame_ms = load_started_at
                                            .map(|started_at| started_at.elapsed().as_millis()),
                                        "first post-load MPV video frame submitted to Slint"
                                    );
                                }
                            }
                            Ok(RenderOutcome::NoFrame) => {
                                tracing::trace!("MPV has no new frame to render");
                            }
                            Err(error) => {
                                tracing::error!(
                                    %error,
                                    width = size.width,
                                    height = size.height,
                                    "MPV frame rendering failed"
                                );
                            }
                        }
                    }
                }
                slint::RenderingState::AfterRendering => {}
                slint::RenderingState::RenderingTeardown => {
                    tracing::info!("Slint rendering teardown started");
                    let teardown_window = window_weak.clone();
                    if let Err(error) = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = teardown_window.upgrade() {
                            ui.set_player_video_frame(slint::Image::default());
                            ui.set_player_has_video_frame(false);
                        }
                    }) {
                        tracing::debug!(%error, "could not queue MPV surface teardown update");
                    }
                    context = None;
                    let shader_update = {
                        let mut coordinator = lock_shader_coordinator(&shader_coordinator);
                        coordinator.context_torn_down()
                    };
                    dispatch_shader_update(&controller, &window_weak, shader_update);
                    render_target_ready = false;
                    initial_surface_logged = false;
                    last_reported_load = None;
                    last_player_visible = None;
                    context_initialization_attempted = false;
                    missing_context_logged = false;
                    allocated_size = None;
                    pending_size = None;
                }
                _ => {}
            }
        })
        .map_err(|error| anyhow!("Slint renderer cannot host MPV: {error}"))?;
    // Installing the notifier after first paint must still produce a callback,
    // even when the loading page is otherwise static.
    ui.window().request_redraw();
    Ok(())
}

fn create_render_context(
    source: &RenderSource,
    window_weak: &slint::Weak<MainWindow>,
    graphics_api: &slint::GraphicsAPI<'_>,
) -> anyhow::Result<RenderContext> {
    let slint::GraphicsAPI::NativeOpenGL { get_proc_address } = graphics_api else {
        return Err(anyhow!(
            "MPV requires Slint's NativeOpenGL renderer, got {graphics_api:?}"
        ));
    };
    let redraw_weak = window_weak.clone();
    let render_context = source.create_context(get_proc_address, move || {
        crate::performance::counters().record_mpv_redraw_post();
        let redraw_weak = redraw_weak.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = redraw_weak.upgrade()
                && ui.get_show_player()
            {
                ui.window().request_redraw();
            }
        });
    })?;
    let diagnostics = render_context.open_gl_diagnostics();
    tracing::info!(
        vendor = %diagnostics.vendor,
        renderer = %diagnostics.renderer,
        version = %diagnostics.version,
        gl_major = diagnostics.major,
        gl_minor = diagnostics.minor,
        profile = ?diagnostics.profile,
        context_profile = ?diagnostics.context_profile,
        glsl_version = %diagnostics.shading_language_version,
        shader_support = ?diagnostics.video_shader_support(),
        "MPV is sharing Slint's OpenGL context"
    );
    Ok(render_context)
}

fn ensure_render_target(ui: &MainWindow, context: &mut RenderContext) -> anyhow::Result<bool> {
    let size = ui.window().size();
    let width = i32::try_from(size.width)?;
    let height = i32::try_from(size.height)?;
    ensure_render_target_size(ui, context, (width, height))
}

fn ensure_render_target_size(
    ui: &MainWindow,
    context: &mut RenderContext,
    (width, height): (i32, i32),
) -> anyhow::Result<bool> {
    let start = Instant::now();
    if context.ensure_video_textures(width, height)? {
        // A previous borrowed image must not outlive targets discarded by a
        // resize. The next completed frame installs the new texture.
        ui.set_player_video_frame(slint::Image::default());
        tracing::info!(
            width,
            height,
            elapsed_ms = start.elapsed().as_millis(),
            "double-buffered MPV video targets created"
        );
    }
    Ok(context.has_video_textures())
}
