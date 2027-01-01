# FFI & Unsafe Code Safety Notes

This document summarizes the boundaries where the application calls native libraries
and the invariants that keep those calls sound.

## Compile-time enforcement

- `playback-mpv` and the desktop `rusty-stremio` binary both deny
  `unsafe_op_in_unsafe_fn`, so every unsafe operation inside an `unsafe fn` must be
  wrapped in an explicit `unsafe { ... }` block with its own justification.
- Dynamic MPV entry points are loaded once through `libloading` and validated against
  the pinned client API version before any call is made.

## libmpv runtime (`playback-mpv`)

- **Handle ownership:** `MpvClient` owns a non-null handle (`NonNull<MpvHandle>`);
  create/initialize failures return `MpvError` instead of constructing a wrapper
  around a null pointer.
- **Execution serialization:** normal commands are sent to one actor thread through a
  bounded channel; `MpvClient` is only shared where libmpv documents thread safety.
- **Event and node data:** `MpvEvent` payloads are checked for null before casting to
  their event-specific structs. Node parsing is isolated in `actor/nodes.rs`, validates
  format tags, rejects null key/value/string pointers, and caps list/map sizes at
  `MAX_MPV_NODE_LIST_ENTRIES` (65,536) before creating slices.
- **Wakeup callbacks:** `WakeupCallbackGuard` owns an `Arc<ActorWake>` for the entire
  registered callback lifetime and unregisters the callback in `Drop`, including on
  unwinding, before the `Arc` can be released.
- **Render update callback:** `RenderContext` keeps the redraw callback allocation
  alive until `Drop` removes the render update callback and frees the render context.
- **Thumbnail/preview workers:** wakeup callbacks are registered inside the worker
  thread through an RAII `WakeupGuard` that owns clones of both the `MpvClient` and
  `Arc<SharedMailbox>` until `Drop` unregisters the callback. This keeps the callback
  context alive and clears the callback before shared state is released, including
  when the worker unwinds after a panic; terminal result mailboxes drain pending
  requests on shutdown.
- **Screenshot parsing:** returned byte arrays and map entries are validated for null,
  dimensions, negative/huge counts, and checked multiplication before constructing
  slices; stride and RGBA rotation copies stay within the validated buffer.

## Windows native integration (`app`)

- **Taskbar (`taskbar_media.rs`):** subclass state is allocated once, passed as an
  opaque `usize`, removed before `Box::from_raw` on `WM_NCDESTROY`, and ignored when
  `refdata == 0`. One-time global state uses `compare_exchange` so a repeat `init`
  cannot overwrite a live window handle. Icon handles are destroyed on every failure
  and teardown path, including partial icon creation, message registration failure,
  subclass failure, and window destruction.
- **Window events/drop targets (`window_events.rs`):** COM `IDropTarget` methods null
  check output pointers before writes. `STGMEDIUM` values from `GetData` are owned by
  an RAII guard that calls `ReleaseStgMedium` exactly once, every `GlobalLock` is
  paired with `GlobalUnlock`, and `DragQueryFileW` lengths are bounded and checked
  before allocation.
- **Crash/database lock helpers (`crash_handler.rs`, `lock_handler.rs`):**
  `OpenProcess` handles are closed on every path, Restart Manager sessions are owned
  by RAII, and `RmGetList` results are parsed only after a complete successful call.
  UTF-16 buffers passed to Win32 are NUL-terminated and outlive each synchronous call.
- **GPU pre-warm (`gpu_prewarm.rs`):** the throwaway D3D11 device is intentionally kept
  alive for the process lifetime so the driver stays warm; it is created and forgotten
  once on the background thread with valid output pointers.

## Residual boundaries

- `MpvClient` is `Send + Sync` because libmpv's client API is thread-safe, but
  `mpv_wait_event` must be drained by a single owning worker thread per handle. The
  actor, preview worker, and thumbnail worker each own a separate client and respect
  that rule.
- Dynamic MPV/Orender modules are user- or bundle-supplied native code loaded into the
  process; their ABI signatures are validated and pinned, but a malicious or broken DLL
  still executes with full process privileges.
- `RenderContext` must be created, used, and dropped on Slint's GUI thread with its
  OpenGL context current; it is `!Send` and unregisters the update callback before
  releasing the render context.
- `media_session.rs` passes the live window handle to `souvlaki`; the media worker is
  torn down with the session, so the handle must outlive the attached media controls.

## Verification

- Unit tests cover malformed MPV nodes, null pointers, chapter normalization, native
  runtime start/stop, and format/argument validation for external tools.
- `cargo clippy -- -D warnings` runs with `unsafe_op_in_unsafe_fn` denied for the
  playback crate and app binary.
- `scripts/check-unsafe-safety.ps1` flags `unsafe` blocks/calls without a nearby
  `// SAFETY:` comment and `unsafe fn`/`unsafe impl`/foreign-block declarations without
  a `# Safety` justification. It is compatible with Windows PowerShell 5.1 and
  PowerShell 7. A default repository-wide run reports only (exit 0) so legacy sites do
  not break CI; pass `-Strict` with `-Paths` to enforce a scoped set. The current
  repository-wide run (`powershell -NoProfile -ExecutionPolicy Bypass -File
  scripts/check-unsafe-safety.ps1`) reports 0 missing justifications; the playback/FFI
  modules can also be enforced alone with `pwsh scripts/check-unsafe-safety.ps1 -Strict
  -Paths playback-mpv/src/ffi.rs,playback-mpv/src/render.rs,playback-mpv/src/preview.rs,playback-mpv/src/thumbnail.rs,playback-mpv/src/spatial_audio.rs,playback-mpv/src/actor/nodes.rs,playback-mpv/src/actor/properties.rs,playback-mpv/src/actor/silence.rs,playback-mpv/src/actor/subtitles.rs,playback-mpv/src/actor/options.rs,app/src/taskbar_media.rs,app/src/window_events.rs,app/src/window_style.rs,app/src/window_hooks.rs,app/src/fullscreen.rs,app/src/crash_handler.rs,app/src/lock_handler.rs,app/src/gpu_prewarm.rs,app/src/media_session.rs`
