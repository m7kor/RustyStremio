# FFI & Unsafe Code Safety Notes

This document summarizes the boundaries where the application calls native libraries
and the invariants that keep those calls sound.

## Compile-time enforcement

- `playback-mpv` and the desktop `stremio-native` binary both deny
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
  thread and explicitly cleared before shared state is released; terminal result
  mailboxes drain pending requests on shutdown.
- **Screenshot parsing:** returned byte arrays are validated for null, dimensions, and
  checked multiplication before constructing slices.

## Windows native integration (`app`)

- **Taskbar (`taskbar_media.rs`):** subclass state is allocated once, passed as an
  opaque `usize`, removed before `Box::from_raw` on `WM_NCDESTROY`, and ignored when
  `refdata == 0`. Icon handles are destroyed on every failure and teardown path.
- **Window events/drop targets (`window_events.rs`):** COM `IDropTarget` methods null
  check output pointers before writes, release `STGMEDIUM` values through
  `ReleaseStgMedium`, and pair every `GlobalLock` with `GlobalUnlock`.
- **Tray/crash helper:** shell/process calls operate on owned handles and UTF-16
  buffers that live for the duration of the synchronous call.

## Verification

- Unit tests cover malformed MPV nodes, null pointers, chapter normalization, native
  runtime start/stop, and format/argument validation for external tools.
- `cargo clippy -- -D warnings` runs with `unsafe_op_in_unsafe_fn` denied for the
  playback crate and app binary.
