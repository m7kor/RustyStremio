//! Central window fullscreen controller.
//!
//! All fullscreen entry points (F/F11, the title-bar menu, player overlay,
//! command palette and gamepad shortcut) route through this module so the
//! windowed placement is preserved, multi-monitor transitions target the
//! monitor the window currently occupies, and `MainWindow.is-fullscreen`
//! stays synchronized with the native window state.

use std::sync::Mutex;

use slint::{
    ComponentHandle,
    winit_030::{
        WinitWindowAccessor,
        winit::{
            dpi::{PhysicalPosition, PhysicalSize},
            window::Fullscreen,
        },
    },
};

use crate::MainWindow;

#[derive(Clone, Copy, Debug)]
struct SavedWindowState {
    position: Option<PhysicalPosition<i32>>,
    size: Option<PhysicalSize<u32>>,
    maximized: bool,
}

static SAVED_WINDOW_STATE: Mutex<Option<SavedWindowState>> = Mutex::new(None);

fn take_saved_state() -> Option<SavedWindowState> {
    SAVED_WINDOW_STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take()
}

fn store_saved_state(state: SavedWindowState) {
    *SAVED_WINDOW_STATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(state);
}

/// Mirrors the native window's fullscreen flag into Slint. Call after either
/// native state changes or window events that may have changed it externally.
pub fn sync_from_window(ui: &MainWindow) {
    let fullscreen = ui.window().is_fullscreen();
    if ui.get_is_fullscreen() != fullscreen {
        ui.set_is_fullscreen(fullscreen);
    }
    if !fullscreen {
        // If the OS or another code path left fullscreen without going through
        // `exit`, drop the stale restore snapshot instead of reusing it later.
        let _ = take_saved_state();
    }
}

pub fn toggle(ui: &MainWindow) {
    if ui.window().is_fullscreen() {
        exit(ui);
    } else {
        enter(ui);
    }
}

pub fn enter(ui: &MainWindow) {
    if ui.window().is_fullscreen() {
        sync_from_window(ui);
        return;
    }
    let saved = ui.window().with_winit_window(|window| {
        let state = SavedWindowState {
            position: window.outer_position().ok(),
            size: Some(window.inner_size()),
            maximized: window.is_maximized(),
        };
        let monitor = window.current_monitor();
        window.set_fullscreen(Some(Fullscreen::Borderless(monitor)));
        state
    });
    if let Some(state) = saved {
        store_saved_state(state);
    }
    ui.set_is_fullscreen(true);
}

pub fn exit(ui: &MainWindow) {
    if !ui.window().is_fullscreen() {
        sync_from_window(ui);
        return;
    }
    let saved = take_saved_state();
    let _ = ui.window().with_winit_window(|window| {
        window.set_fullscreen(None);
        let Some(saved) = saved else {
            return;
        };
        if saved.maximized {
            window.set_maximized(true);
        } else {
            window.set_maximized(false);
            if let Some(size) = saved.size {
                let _ = window.request_inner_size(size);
            }
            if let Some(position) = saved.position {
                window.set_outer_position(position);
            }
        }
    });
    ui.set_is_fullscreen(false);
}
