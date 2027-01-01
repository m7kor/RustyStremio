//! Native window-event handlers for focus sync and drag-and-drop imports
//! (`.torrent`, subtitle files, and browser-dragged `magnet:` links).
//!
//! Note: `winit 0.30` does not support file drag-and-drop (`DroppedFile`) on
//! Wayland. Drag-and-drop works on Windows and Linux under X11 (or XWayland).

#[cfg(not(target_os = "windows"))]
use crate::torrent_picker::extract_magnet_from_text;
use crate::{
    AppModel, AppModelField, MainWindow, NavigationController,
    mpv_integration::NativePlaybackBridge, single_instance::AppCommand,
};
use core_env::DesktopEnv;
#[cfg(target_os = "windows")]
use slint::winit_030::WinitWindowAccessor;
use slint::{
    ComponentHandle,
    winit_030::{EventResult, winit},
};
use std::{
    cell::Cell,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};
use stremio_core::runtime::{
    Runtime, RuntimeAction,
    msg::{Action, ActionCtx},
};

const FOCUS_SYNC_DEBOUNCE: Duration = Duration::from_secs(2);

/// Subtitle extensions verified to load via the bundled `libmpv`/FFmpeg build.
pub(crate) const SUPPORTED_SUBTITLE_EXTENSIONS: &[&str] = &[
    "srt", "ass", "ssa", "vtt", "sub", "idx", "sup", "smi", "sami", "mpl2", "lrc", "scc", "stl",
    "jss", "rt", "pjs", "aqt", "mks", "txt",
];

/// Subtitle extensions recognized as subtitles but not supported by the bundled
/// FFmpeg demuxer; dropping one during playback shows a conversion hint.
pub(crate) const UNSUPPORTED_SUBTITLE_EXTENSIONS: &[&str] = &["ttml", "dfxp"];

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum DroppedSubtitleKind {
    Supported,
    Unsupported { extension: String },
}

fn dispatch_focus_sync(runtime: &Runtime<DesktopEnv, AppModel>) {
    for action in [
        ActionCtx::PullAddonsFromAPI,
        ActionCtx::PullUserFromAPI { token: None },
        ActionCtx::SyncLibraryWithAPI,
        ActionCtx::PullNotifications,
    ] {
        runtime.dispatch(RuntimeAction {
            field: Some(AppModelField::Ctx),
            action: Action::Ctx(action),
        });
    }
}

fn is_torrent(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("torrent"))
}

pub(crate) fn classify_dropped_subtitle(path: &Path) -> Option<DroppedSubtitleKind> {
    let extension = path.extension()?.to_str()?;
    if SUPPORTED_SUBTITLE_EXTENSIONS
        .iter()
        .any(|supported| extension.eq_ignore_ascii_case(supported))
    {
        return Some(DroppedSubtitleKind::Supported);
    }
    if UNSUPPORTED_SUBTITLE_EXTENSIONS
        .iter()
        .any(|unsupported| extension.eq_ignore_ascii_case(unsupported))
    {
        return Some(DroppedSubtitleKind::Unsupported {
            extension: extension.to_ascii_lowercase(),
        });
    }
    None
}

/// Finds a sibling file with the same stem and `target_extension` (case-insensitive),
/// preserving the actual filename casing stored on disk.
fn find_companion_file(path: &Path, target_extension: &str) -> Option<PathBuf> {
    let parent = path.parent()?;
    let stem = path.file_stem()?.to_str()?;
    let mut entries = std::fs::read_dir(parent)
        .ok()?
        .flatten()
        .collect::<Vec<_>>();
    entries.sort_by_key(|entry| entry.file_name());
    entries.into_iter().find_map(|entry| {
        let candidate = entry.path();
        if !candidate.is_file() {
            return None;
        }
        let candidate_stem = candidate.file_stem()?.to_str()?;
        let candidate_ext = candidate.extension()?.to_str()?;
        (candidate_stem.eq_ignore_ascii_case(stem)
            && candidate_ext.eq_ignore_ascii_case(target_extension))
        .then_some(candidate)
    })
}

/// Resolves VobSub `.idx`/`.sub` pairs so FFmpeg always receives the `.idx`
/// index file and fails clearly if a companion `.sub` is missing.
pub(crate) fn resolve_subtitle_path(path: &Path) -> Result<PathBuf, String> {
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default();
    if extension.eq_ignore_ascii_case("sub")
        && let Some(idx_path) = find_companion_file(path, "idx")
    {
        return Ok(idx_path);
    }
    if extension.eq_ignore_ascii_case("idx") && find_companion_file(path, "sub").is_none() {
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("subtitle");
        return Err(format!(
            "Could not load subtitle '{name}': companion .sub file is missing."
        ));
    }
    Ok(path.to_path_buf())
}

fn import_torrent(
    ui_weak: &slint::Weak<MainWindow>,
    runtime: &Arc<Runtime<DesktopEnv, AppModel>>,
    navigation: &NavigationController,
    path: PathBuf,
) {
    let ui_weak = ui_weak.clone();
    let runtime = runtime.clone();
    let navigation = navigation.clone();
    tokio::spawn(async move {
        let display_path = path.display().to_string();
        let fallback_name = path
            .file_stem()
            .and_then(|name| name.to_str())
            .map(ToOwned::to_owned);
        let read_result = tokio::task::spawn_blocking(move || {
            const MAX_TORRENT_BYTES: u64 = 32 * 1024 * 1024;
            let len = std::fs::metadata(&path)?.len();
            if len > MAX_TORRENT_BYTES {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "torrent file exceeds 32 MiB limit",
                ));
            }
            std::fs::read(path)
        })
        .await;
        match read_result {
            Ok(Ok(bytes)) => {
                tracing::info!(path = %display_path, "opening dropped torrent file in torrent details page");
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = ui_weak.upgrade() else {
                        return;
                    };
                    crate::torrent_picker::open_torrent_file(
                        &ui,
                        &runtime,
                        &navigation,
                        bytes,
                        fallback_name,
                    );
                });
            }
            Ok(Err(error)) => {
                tracing::warn!(path = %display_path, %error, "failed to read dropped torrent file");
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui_weak.upgrade() {
                        ui.set_error_message(
                            format!("Could not read torrent file: {error}").into(),
                        );
                    }
                });
            }
            Err(error) => {
                tracing::warn!(path = %display_path, %error, "torrent import task stopped");
            }
        }
    });
}

fn handle_dropped_file(
    ui_weak: &slint::Weak<MainWindow>,
    runtime: &Arc<Runtime<DesktopEnv, AppModel>>,
    navigation: &NavigationController,
    playback: Option<&NativePlaybackBridge>,
    path: PathBuf,
) {
    if is_torrent(&path) {
        import_torrent(ui_weak, runtime, navigation, path);
    } else if let (Some(kind), Some(playback)) = (classify_dropped_subtitle(&path), playback) {
        playback.load_dropped_subtitle(ui_weak, path, kind);
    }
}

fn open_magnet_link(
    ui_weak: &slint::Weak<MainWindow>,
    runtime: &Arc<Runtime<DesktopEnv, AppModel>>,
    navigation: &NavigationController,
    magnet: String,
) {
    let ui_weak = ui_weak.clone();
    let runtime = runtime.clone();
    let navigation = navigation.clone();
    let _ = slint::invoke_from_event_loop(move || {
        let Some(ui) = ui_weak.upgrade() else {
            return;
        };
        crate::deep_link::handle(AppCommand::Open(magnet), &ui, &runtime, &navigation);
    });
}

#[cfg(target_os = "windows")]
mod windows_drop {
    use std::{
        path::PathBuf,
        sync::{Arc, Mutex},
    };

    use core_env::DesktopEnv;
    use slint::winit_030::winit;
    use stremio_core::runtime::Runtime;
    use windows::{
        Win32::{
            Foundation::{HGLOBAL, HWND, POINTL},
            System::{
                Com::{DVASPECT_CONTENT, FORMATETC, IDataObject, STGMEDIUM, TYMED_HGLOBAL},
                DataExchange::RegisterClipboardFormatW,
                Memory::{GlobalLock, GlobalUnlock},
                Ole::{
                    CF_HDROP, CF_UNICODETEXT, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK,
                    DROPEFFECT_NONE, IDropTarget, IDropTarget_Impl, RegisterDragDrop,
                    ReleaseStgMedium, RevokeDragDrop,
                },
                SystemServices::MODIFIERKEYS_FLAGS,
            },
            UI::Shell::{DragQueryFileW, HDROP},
        },
        core::{Result, implement, w},
    };

    use super::{handle_dropped_file, open_magnet_link};
    use crate::{
        AppModel, MainWindow, NavigationController, mpv_integration::NativePlaybackBridge,
        torrent_picker::extract_magnet_from_text,
    };

    fn cf_url_w() -> u16 {
        // SAFETY: static NUL-terminated UTF-16 format name.
        unsafe { RegisterClipboardFormatW(w!("UniformResourceLocatorW")) as u16 }
    }

    fn make_formatetc(cf_format: u16) -> FORMATETC {
        FORMATETC {
            cfFormat: cf_format,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        }
    }

    /// Owns a COM `STGMEDIUM` and always releases it through `ReleaseStgMedium`.
    struct OwnedStgMedium(STGMEDIUM);

    impl Drop for OwnedStgMedium {
        fn drop(&mut self) {
            // SAFETY: The medium was returned by `IDataObject::GetData` and has
            // not been released by any other owner; release it exactly once.
            unsafe { ReleaseStgMedium(&mut self.0) };
        }
    }

    fn read_wide_from_hglobal(hglobal: HGLOBAL) -> Option<String> {
        // SAFETY: `hglobal` comes from a valid TYMED_HGLOBAL STGMEDIUM and is
        // alive for the duration of this call.
        let byte_len = unsafe { windows::Win32::System::Memory::GlobalSize(hglobal) };
        let max_units = byte_len / std::mem::size_of::<u16>();
        if max_units == 0 {
            return None;
        }
        // SAFETY: `hglobal` is a live global memory handle returned by COM.
        let ptr = unsafe { GlobalLock(hglobal) } as *const u16;
        if ptr.is_null() {
            return None;
        }
        // SAFETY: The lock succeeded and `GlobalSize` bounds the readable
        // `max_units` UTF-16 units; the scan stops at the first NUL or the end
        // of that bounded region, so the slice never exceeds the allocation.
        let result = unsafe {
            let mut len = 0usize;
            while len < max_units && *ptr.add(len) != 0 {
                len += 1;
            }
            String::from_utf16(std::slice::from_raw_parts(ptr, len)).ok()
        };
        // SAFETY: Balances the successful `GlobalLock` call above exactly once.
        let _ = unsafe { GlobalUnlock(hglobal) };
        result
    }

    fn read_text(data_obj: &IDataObject, cf_format: u16) -> Option<String> {
        let fmt = make_formatetc(cf_format);
        // SAFETY: COM call on a valid IDataObject reference; ownership of the
        // returned STGMEDIUM transfers to the RAII guard on success.
        let medium = OwnedStgMedium(unsafe { data_obj.GetData(&fmt).ok()? });
        if medium.0.tymed == TYMED_HGLOBAL.0 as u32 {
            // SAFETY: The active union member is `hGlobal` because tymed is
            // TYMED_HGLOBAL, and the guard keeps the medium alive here.
            read_wide_from_hglobal(unsafe { medium.0.u.hGlobal })
        } else {
            None
        }
    }

    fn read_hdrop_files(data_obj: &IDataObject) -> Option<Vec<PathBuf>> {
        // Deep paths can approach the extended-length limit; reject absurd
        // lengths from malformed shell data before allocating.
        const MAX_DROP_PATH_UNITS: u32 = 32_768;
        let fmt = make_formatetc(CF_HDROP.0);
        // SAFETY: COM call on a valid IDataObject reference; ownership of the
        // returned STGMEDIUM transfers to the RAII guard on success.
        let medium = OwnedStgMedium(unsafe { data_obj.GetData(&fmt).ok()? });
        let mut paths = Vec::new();
        if medium.0.tymed == TYMED_HGLOBAL.0 as u32 {
            // SAFETY: The active union member is `hGlobal` because tymed is
            // TYMED_HGLOBAL, and the guard keeps the medium alive here.
            let hdrop = HDROP(unsafe { medium.0.u.hGlobal.0 });
            // SAFETY: `hdrop` is a live CF_HDROP inside the owned STGMEDIUM;
            // the sentinel index returns the file count.
            let count = unsafe { DragQueryFileW(hdrop, 0xFFFF_FFFF, None) };
            for index in 0..count {
                // SAFETY: `index < count` and `hdrop` is live; a null buffer
                // queries the required UTF-16 length without writing.
                let len = unsafe { DragQueryFileW(hdrop, index, None) };
                if len == 0 || len > MAX_DROP_PATH_UNITS {
                    continue;
                }
                let Some(capacity) = (len as usize).checked_add(1) else {
                    continue;
                };
                let mut buf = vec![0u16; capacity];
                // SAFETY: `buf` is writable for its full length and `index` is
                // valid; Windows writes at most `buf.len()` UTF-16 units.
                let written = unsafe { DragQueryFileW(hdrop, index, Some(&mut buf)) };
                let written = written as usize;
                if written > 0 && written <= buf.len() {
                    paths.push(PathBuf::from(String::from_utf16_lossy(&buf[..written])));
                }
            }
        }
        (!paths.is_empty()).then_some(paths)
    }

    fn extract_magnet(data_obj: &IDataObject) -> Option<String> {
        for format in [cf_url_w(), CF_UNICODETEXT.0] {
            if let Some(text) = read_text(data_obj, format)
                && let Some(magnet) = extract_magnet_from_text(&text)
            {
                return Some(magnet);
            }
        }
        None
    }

    fn classify_effect(data_obj: &IDataObject) -> DROPEFFECT {
        // SAFETY: COM call on valid IDataObject reference.
        if unsafe { data_obj.QueryGetData(&make_formatetc(CF_HDROP.0)) }.is_ok() {
            return DROPEFFECT_COPY;
        }
        if extract_magnet(data_obj).is_some() {
            return DROPEFFECT_LINK;
        }
        DROPEFFECT_NONE
    }

    #[implement(IDropTarget)]
    struct WindowDropTarget {
        ui_weak: slint::Weak<MainWindow>,
        runtime: Arc<Runtime<DesktopEnv, AppModel>>,
        navigation: NavigationController,
        playback: Option<NativePlaybackBridge>,
        cached_effect: Mutex<DROPEFFECT>,
    }

    impl IDropTarget_Impl for WindowDropTarget_Impl {
        fn DragEnter(
            &self,
            pdataobj: windows::core::Ref<'_, IDataObject>,
            _grfkeystate: MODIFIERKEYS_FLAGS,
            _pt: &POINTL,
            pdweffect: *mut DROPEFFECT,
        ) -> Result<()> {
            let effect = pdataobj
                .as_ref()
                .map(classify_effect)
                .unwrap_or(DROPEFFECT_NONE);
            *self
                .cached_effect
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = effect;
            if !pdweffect.is_null() {
                // SAFETY: COM provides a valid writable DROPEFFECT pointer for
                // the duration of this callback when it is non-null.
                unsafe { *pdweffect = effect };
            }
            Ok(())
        }

        fn DragOver(
            &self,
            _grfkeystate: MODIFIERKEYS_FLAGS,
            _pt: &POINTL,
            pdweffect: *mut DROPEFFECT,
        ) -> Result<()> {
            if !pdweffect.is_null() {
                let effect = *self
                    .cached_effect
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                // SAFETY: COM provides a valid writable DROPEFFECT pointer for
                // the duration of this callback when it is non-null.
                unsafe { *pdweffect = effect };
            }
            Ok(())
        }

        fn DragLeave(&self) -> Result<()> {
            *self
                .cached_effect
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = DROPEFFECT_NONE;
            Ok(())
        }

        fn Drop(
            &self,
            pdataobj: windows::core::Ref<'_, IDataObject>,
            _grfkeystate: MODIFIERKEYS_FLAGS,
            _pt: &POINTL,
            pdweffect: *mut DROPEFFECT,
        ) -> Result<()> {
            let mut applied = DROPEFFECT_NONE;
            if let Some(data_obj) = pdataobj.as_ref() {
                if let Some(files) = read_hdrop_files(data_obj) {
                    for path in files {
                        handle_dropped_file(
                            &self.ui_weak,
                            &self.runtime,
                            &self.navigation,
                            self.playback.as_ref(),
                            path,
                        );
                    }
                    applied = DROPEFFECT_COPY;
                } else if let Some(magnet) = extract_magnet(data_obj) {
                    open_magnet_link(&self.ui_weak, &self.runtime, &self.navigation, magnet);
                    applied = DROPEFFECT_LINK;
                }
            }
            *self
                .cached_effect
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = DROPEFFECT_NONE;
            if !pdweffect.is_null() {
                // SAFETY: COM provides a valid writable DROPEFFECT pointer for
                // the duration of this callback when it is non-null.
                unsafe { *pdweffect = applied };
            }
            Ok(())
        }
    }

    pub fn install(
        window: &winit::window::Window,
        ui_weak: slint::Weak<MainWindow>,
        runtime: Arc<Runtime<DesktopEnv, AppModel>>,
        navigation: NavigationController,
        playback: Option<NativePlaybackBridge>,
    ) -> bool {
        let Some(raw_hwnd) = crate::window_style::window_hwnd(window) else {
            return false;
        };
        let hwnd = HWND(raw_hwnd as *mut core::ffi::c_void);
        let drop_target: IDropTarget = WindowDropTarget {
            ui_weak,
            runtime,
            navigation,
            playback,
            cached_effect: Mutex::new(DROPEFFECT_NONE),
        }
        .into();

        // winit 0.30 registers its own CF_HDROP-only IDropTarget; replace it so
        // browser-dragged magnet links work while CF_HDROP file drops (.torrent
        // and subtitles) continue routing through the same handler.
        // SAFETY: `hwnd` belongs to the live winit window on the UI thread,
        // where winit already called OleInitialize.
        unsafe {
            let _ = RevokeDragDrop(hwnd);
            if let Err(error) = RegisterDragDrop(hwnd, &drop_target) {
                tracing::warn!(%error, "could not register custom Windows IDropTarget");
                return false;
            }
        }
        tracing::info!("registered Windows IDropTarget for magnet links, torrents, and subtitles");
        true
    }
}

pub fn install(
    ui: &MainWindow,
    runtime: Arc<Runtime<DesktopEnv, AppModel>>,
    navigation: NavigationController,
    playback: Option<NativePlaybackBridge>,
) {
    let last_focus_sync = Cell::new(Instant::now());
    let ui_weak = ui.as_weak();
    #[cfg(target_os = "windows")]
    let mut windows_drop_installed = false;
    #[cfg(not(target_os = "windows"))]
    let mut modifiers = winit::keyboard::ModifiersState::empty();
    #[cfg(not(target_os = "windows"))]
    let mut ime_editing = false;

    crate::window_hooks::register(ui, move |window, event| {
        #[cfg(not(target_os = "windows"))]
        let _ = window;
        #[cfg(target_os = "windows")]
        if !windows_drop_installed {
            windows_drop_installed = window
                .with_winit_window(|winit_window| {
                    windows_drop::install(
                        winit_window,
                        ui_weak.clone(),
                        runtime.clone(),
                        navigation.clone(),
                        playback.clone(),
                    )
                })
                .unwrap_or(false);
        }

        match event {
            winit::event::WindowEvent::Resized(_) | winit::event::WindowEvent::Focused(true) => {
                if let Some(ui) = ui_weak.upgrade() {
                    crate::fullscreen::sync_from_window(&ui);
                }
                if matches!(event, winit::event::WindowEvent::Focused(true))
                    && last_focus_sync.get().elapsed() >= FOCUS_SYNC_DEBOUNCE
                {
                    last_focus_sync.set(Instant::now());
                    dispatch_focus_sync(&runtime);
                }
            }
            winit::event::WindowEvent::DroppedFile(path) => {
                handle_dropped_file(
                    &ui_weak,
                    &runtime,
                    &navigation,
                    playback.as_ref(),
                    path.clone(),
                );
            }
            #[cfg(not(target_os = "windows"))]
            winit::event::WindowEvent::ModifiersChanged(state) => {
                modifiers = state.state();
            }
            #[cfg(not(target_os = "windows"))]
            winit::event::WindowEvent::Ime(winit::event::Ime::Enabled) => {
                ime_editing = true;
            }
            #[cfg(not(target_os = "windows"))]
            winit::event::WindowEvent::Ime(winit::event::Ime::Disabled) => {
                ime_editing = false;
            }
            #[cfg(not(target_os = "windows"))]
            winit::event::WindowEvent::Focused(false) => {
                modifiers = winit::keyboard::ModifiersState::empty();
                ime_editing = false;
            }
            #[cfg(not(target_os = "windows"))]
            winit::event::WindowEvent::KeyboardInput { event, .. }
                if !ime_editing
                    && event.state == winit::event::ElementState::Pressed
                    && !event.repeat
                    && modifiers.control_key()
                    && !modifiers.alt_key()
                    && !modifiers.shift_key()
                    && matches!(
                        &event.logical_key,
                        winit::keyboard::Key::Character(ch) if ch.eq_ignore_ascii_case("v")
                    ) =>
            {
                if let Ok(mut cb) = arboard::Clipboard::new()
                    && let Ok(text) = cb.get_text()
                    && let Some(magnet) = extract_magnet_from_text(&text)
                {
                    open_magnet_link(&ui_weak, &runtime, &navigation, magnet);
                    return EventResult::PreventDefault;
                }
            }
            _ => {}
        }
        EventResult::Propagate
    });
}

#[cfg(test)]
mod tests {
    use super::{
        DroppedSubtitleKind, SUPPORTED_SUBTITLE_EXTENSIONS, UNSUPPORTED_SUBTITLE_EXTENSIONS,
        classify_dropped_subtitle, is_torrent, resolve_subtitle_path,
    };
    use std::path::Path;

    #[test]
    fn recognizes_torrent_extension_case_insensitively() {
        assert!(is_torrent(Path::new("movie.torrent")));
        assert!(is_torrent(Path::new("show.TORRENT")));
        assert!(!is_torrent(Path::new("video.mp4")));
    }

    #[test]
    fn recognizes_all_supported_subtitle_extensions_case_insensitively() {
        for ext in SUPPORTED_SUBTITLE_EXTENSIONS {
            let lower = format!("movie.{ext}");
            let upper = format!("movie.{}", ext.to_ascii_uppercase());
            assert_eq!(
                classify_dropped_subtitle(Path::new(&lower)),
                Some(DroppedSubtitleKind::Supported),
                "expected {lower} to be supported"
            );
            assert_eq!(
                classify_dropped_subtitle(Path::new(&upper)),
                Some(DroppedSubtitleKind::Supported),
                "expected {upper} to be supported"
            );
        }
    }

    #[test]
    fn flags_unsupported_subtitle_extensions_with_lowercase_name() {
        for ext in UNSUPPORTED_SUBTITLE_EXTENSIONS {
            let upper = format!("show.{}", ext.to_ascii_uppercase());
            assert_eq!(
                classify_dropped_subtitle(Path::new(&upper)),
                Some(DroppedSubtitleKind::Unsupported {
                    extension: (*ext).to_owned()
                })
            );
        }
    }

    #[test]
    fn ignores_non_subtitle_files_and_supports_arabic_paths_with_spaces() {
        assert_eq!(classify_dropped_subtitle(Path::new("video.mp4")), None);
        assert_eq!(classify_dropped_subtitle(Path::new("movie.torrent")), None);
        assert_eq!(classify_dropped_subtitle(Path::new("README")), None);
        assert_eq!(
            classify_dropped_subtitle(Path::new("ترجمات/فيلم عربي تجريبي.SRT")),
            Some(DroppedSubtitleKind::Supported)
        );
    }

    #[test]
    fn resolves_vobsub_sub_to_companion_idx_and_keeps_microdvd_sub() {
        let dir =
            std::env::temp_dir().join(format!("rusty_stremio_vobsub_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp test dir");

        let vobsub_idx = dir.join("movie.idx");
        let vobsub_sub = dir.join("movie.sub");
        std::fs::write(&vobsub_idx, b"# VobSub").expect("write idx");
        std::fs::write(&vobsub_sub, b"subdata").expect("write sub");

        assert_eq!(
            resolve_subtitle_path(&vobsub_sub).expect("resolve .sub with .idx"),
            vobsub_idx
        );
        assert_eq!(
            resolve_subtitle_path(&vobsub_idx).expect("resolve .idx with .sub"),
            vobsub_idx
        );

        let microdvd = dir.join("standalone.sub");
        std::fs::write(&microdvd, b"{25}{100}hello").expect("write microdvd");
        assert_eq!(
            resolve_subtitle_path(&microdvd).expect("keep standalone .sub"),
            microdvd
        );

        let orphan_idx = dir.join("missing_sub.idx");
        std::fs::write(&orphan_idx, b"# VobSub").expect("write orphan idx");
        assert!(resolve_subtitle_path(&orphan_idx).is_err());

        let upper_idx = dir.join("UPPER.IDX");
        let upper_sub = dir.join("UPPER.SUB");
        std::fs::write(&upper_idx, b"# VobSub").expect("write upper idx");
        std::fs::write(&upper_sub, b"subdata").expect("write upper sub");
        assert_eq!(
            resolve_subtitle_path(&upper_sub).expect("resolve uppercase .SUB"),
            upper_idx
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
