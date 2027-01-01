//! Native gamepad support.
//!
//! Polls XInput controllers directly (no extra crates) on Windows and maps the
//! standard Xbox layout to RustyStremio's navigation and playback controls.
//! Keyboard-style navigation is injected through `SendInput` so Slint's real
//! focus/keyboard pipeline is used instead of duplicating page-specific logic.

use std::{
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use slint::ComponentHandle;

use crate::{MainWindow, NavigationController};

const POLL_INTERVAL: Duration = Duration::from_millis(16);
const STICK_THRESHOLD: f32 = 0.52;
const STICK_RELEASE_THRESHOLD: f32 = 0.28;
const TRIGGER_THRESHOLD: u8 = 110;
const REPEAT_DELAY: Duration = Duration::from_millis(360);
const REPEAT_INTERVAL: Duration = Duration::from_millis(95);

static ENABLED: AtomicBool = AtomicBool::new(false);
static ENABLED_NOTIFY: OnceLock<tokio::sync::Notify> = OnceLock::new();

fn enabled_notify() -> &'static tokio::sync::Notify {
    ENABLED_NOTIFY.get_or_init(tokio::sync::Notify::new)
}

pub fn set_enabled(enabled: bool) {
    let was_enabled = ENABLED.swap(enabled, Ordering::AcqRel);
    if enabled && !was_enabled {
        enabled_notify().notify_one();
    }
}

pub fn is_enabled() -> bool {
    ENABLED.load(Ordering::Acquire)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Direction {
    Up,
    Down,
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Action {
    Navigate(Direction),
    Confirm,
    Back,
    Fullscreen,
    Guide,
    PrevTab,
    NextTab,
    Menu,
    SeekBackward,
    SeekForward,
    VolumeUp,
    VolumeDown,
}

const ACTION_COUNT: usize = 15;

impl Action {
    fn repeatable(self) -> bool {
        matches!(
            self,
            Self::Navigate(_)
                | Self::SeekBackward
                | Self::SeekForward
                | Self::VolumeUp
                | Self::VolumeDown
        )
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Inputs {
    up: bool,
    down: bool,
    left: bool,
    right: bool,
    confirm: bool,
    back: bool,
    fullscreen: bool,
    guide: bool,
    prev_tab: bool,
    next_tab: bool,
    menu: bool,
    seek_backward: bool,
    seek_forward: bool,
    volume_up: bool,
    volume_down: bool,
}

impl Inputs {
    fn action(self, index: usize) -> Option<Action> {
        Some(match index {
            0 => self.up.then_some(Action::Navigate(Direction::Up))?,
            1 => self.down.then_some(Action::Navigate(Direction::Down))?,
            2 => self.left.then_some(Action::Navigate(Direction::Left))?,
            3 => self.right.then_some(Action::Navigate(Direction::Right))?,
            4 => self.confirm.then_some(Action::Confirm)?,
            5 => self.back.then_some(Action::Back)?,
            6 => self.fullscreen.then_some(Action::Fullscreen)?,
            7 => self.guide.then_some(Action::Guide)?,
            8 => self.prev_tab.then_some(Action::PrevTab)?,
            9 => self.next_tab.then_some(Action::NextTab)?,
            10 => self.menu.then_some(Action::Menu)?,
            11 => self.seek_backward.then_some(Action::SeekBackward)?,
            12 => self.seek_forward.then_some(Action::SeekForward)?,
            13 => self.volume_up.then_some(Action::VolumeUp)?,
            14 => self.volume_down.then_some(Action::VolumeDown)?,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug)]
struct RepeatSlot {
    held: bool,
    next_repeat: Instant,
}

impl Default for RepeatSlot {
    fn default() -> Self {
        Self {
            held: false,
            next_repeat: Instant::now(),
        }
    }
}

#[derive(Clone)]
struct Tracker {
    slots: [RepeatSlot; ACTION_COUNT],
    left_stick: Option<Direction>,
    right_stick_x: Option<bool>,
    right_stick_y: Option<bool>,
}

impl Default for Tracker {
    fn default() -> Self {
        Self {
            slots: [RepeatSlot::default(); ACTION_COUNT],
            left_stick: None,
            right_stick_x: None,
            right_stick_y: None,
        }
    }
}

impl Tracker {
    fn reset(&mut self) {
        self.slots = [RepeatSlot::default(); ACTION_COUNT];
        self.left_stick = None;
        self.right_stick_x = None;
        self.right_stick_y = None;
    }

    fn update(&mut self, reading: Reading, now: Instant) -> Vec<Action> {
        let inputs = self.inputs_from_reading(reading);
        let mut emitted = Vec::new();
        for index in 0..ACTION_COUNT {
            let Some(action) = inputs.action(index) else {
                self.slots[index].held = false;
                continue;
            };
            let slot = &mut self.slots[index];
            if !slot.held {
                slot.held = true;
                slot.next_repeat = now + REPEAT_DELAY;
                emitted.push(action);
            } else if action.repeatable() && now >= slot.next_repeat {
                slot.next_repeat = now + REPEAT_INTERVAL;
                emitted.push(action);
            }
        }
        emitted
    }

    fn inputs_from_reading(&mut self, reading: Reading) -> Inputs {
        let buttons = reading.buttons;
        let up = buttons & 0x0001 != 0;
        let down = buttons & 0x0002 != 0;
        let left = buttons & 0x0004 != 0;
        let right = buttons & 0x0008 != 0;

        let stick_dir = direction_from_stick(reading.left_x, reading.left_y, self.left_stick);
        self.left_stick = stick_dir;
        let (s_up, s_down, s_left, s_right) = match stick_dir {
            Some(Direction::Up) => (true, false, false, false),
            Some(Direction::Down) => (false, true, false, false),
            Some(Direction::Left) => (false, false, true, false),
            Some(Direction::Right) => (false, false, false, true),
            None => (false, false, false, false),
        };

        let right_x = axis_with_hysteresis(reading.right_x, self.right_stick_x);
        self.right_stick_x = right_x;
        let right_y = axis_with_hysteresis(reading.right_y, self.right_stick_y);
        self.right_stick_y = right_y;

        Inputs {
            up: up || s_up,
            down: down || s_down,
            left: left || s_left,
            right: right || s_right,
            confirm: buttons & 0x1000 != 0,
            back: buttons & 0x2000 != 0,
            guide: buttons & 0x4000 != 0,
            fullscreen: buttons & 0x8000 != 0,
            prev_tab: buttons & 0x0100 != 0,
            next_tab: buttons & 0x0200 != 0,
            menu: buttons & 0x0010 != 0,
            seek_backward: matches!(right_x, Some(false)),
            seek_forward: matches!(right_x, Some(true)) || reading.buttons & 0x0040 != 0,
            volume_up: matches!(right_y, Some(false)) || reading.right_trigger >= TRIGGER_THRESHOLD,
            volume_down: matches!(right_y, Some(true)) || reading.left_trigger >= TRIGGER_THRESHOLD,
        }
    }
}

fn direction_from_stick(x: f32, y: f32, previous: Option<Direction>) -> Option<Direction> {
    let magnitude = x.abs().max(y.abs());
    if magnitude
        < if previous.is_some() {
            STICK_RELEASE_THRESHOLD
        } else {
            STICK_THRESHOLD
        }
    {
        return None;
    }
    if x.abs() >= y.abs() {
        Some(if x > 0.0 {
            Direction::Right
        } else {
            Direction::Left
        })
    } else {
        Some(if y > 0.0 {
            Direction::Down
        } else {
            Direction::Up
        })
    }
}

fn axis_with_hysteresis(value: f32, previous: Option<bool>) -> Option<bool> {
    let threshold = if previous.is_some() {
        STICK_RELEASE_THRESHOLD
    } else {
        STICK_THRESHOLD
    };
    if value.abs() < threshold {
        return None;
    }
    Some(value > 0.0)
}

#[derive(Clone, Copy, Debug, Default)]
struct Reading {
    buttons: u16,
    left_trigger: u8,
    right_trigger: u8,
    left_x: f32,
    left_y: f32,
    right_x: f32,
    right_y: f32,
}

#[cfg(target_os = "windows")]
mod platform {
    use std::{mem::size_of, sync::OnceLock};

    use windows::Gaming::Input::{Gamepad, GamepadButtons};
    use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput, VIRTUAL_KEY, VK_DOWN,
        VK_ESCAPE, VK_LEFT, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_TAB, VK_UP,
    };
    use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
    use windows_sys::Win32::Foundation::HMODULE;
    use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct XInputGamepad {
        buttons: u16,
        left_trigger: u8,
        right_trigger: u8,
        thumb_lx: i16,
        thumb_ly: i16,
        thumb_rx: i16,
        thumb_ry: i16,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct XInputState {
        packet_number: u32,
        gamepad: XInputGamepad,
    }

    type XInputGetState = unsafe extern "system" fn(u32, *mut XInputState) -> u32;

    struct XInputApi {
        get_state: XInputGetState,
    }

    // SAFETY: `get_state` points into a DLL that is kept loaded for the process
    // lifetime and is a plain function pointer with no thread-affine state.
    unsafe impl Send for XInputApi {}
    // SAFETY: XInputGetState is documented thread-safe and only reads through
    // the caller-supplied state pointer; sharing the function pointer is sound.
    unsafe impl Sync for XInputApi {}

    fn xinput() -> Option<&'static XInputApi> {
        static API: OnceLock<Option<XInputApi>> = OnceLock::new();
        API.get_or_init(load_xinput).as_ref()
    }

    fn load_xinput() -> Option<XInputApi> {
        for dll in ["xinput1_4.dll", "xinput1_3.dll", "xinput9_1_0.dll"] {
            let wide: Vec<u16> = dll.encode_utf16().chain(std::iter::once(0)).collect();
            // SAFETY: `wide` is a NUL-terminated UTF-16 DLL name that outlives
            // the synchronous LoadLibraryW call; the module stays loaded for the
            // process lifetime once cached in `XInputApi`.
            let module: HMODULE = unsafe { LoadLibraryW(wide.as_ptr()) };
            if module.is_null() {
                continue;
            }
            // SAFETY: `module` is a live HMODULE from LoadLibraryW and the
            // exported name is a valid NUL-terminated ASCII C string.
            let Some(procedure) =
                (unsafe { GetProcAddress(module, c"XInputGetState".as_ptr().cast()) })
            else {
                continue;
            };
            // SAFETY: Windows guarantees XInputGetState has this C ABI.
            let get_state: XInputGetState = unsafe { std::mem::transmute(procedure) };
            tracing::info!(dll, "loaded XInput controller backend");
            return Some(XInputApi { get_state });
        }
        None
    }

    pub(super) fn init() {
        // Windows.Gaming.Input is a WinRT API and supports Xbox, PlayStation and
        // generic HID gamepads exposed through the Windows controller stack.
        // SAFETY: initializes the current worker thread for WinRT; an already
        // initialized thread (RPC_E_CHANGED_MODE) is harmless for our polling.
        let _ = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
    }

    fn poll_wgi() -> Option<(u32, super::Reading)> {
        let gamepads = Gamepad::Gamepads().ok()?;
        let count = gamepads.Size().ok()?;
        for index in 0..count {
            let Ok(gamepad) = gamepads.GetAt(index) else {
                continue;
            };
            let Ok(reading) = gamepad.GetCurrentReading() else {
                continue;
            };
            let b = reading.Buttons;
            let mut buttons = 0u16;
            if b.contains(GamepadButtons::DPadUp) {
                buttons |= 0x0001;
            }
            if b.contains(GamepadButtons::DPadDown) {
                buttons |= 0x0002;
            }
            if b.contains(GamepadButtons::DPadLeft) {
                buttons |= 0x0004;
            }
            if b.contains(GamepadButtons::DPadRight) {
                buttons |= 0x0008;
            }
            if b.contains(GamepadButtons::Menu) {
                buttons |= 0x0010;
            }
            if b.contains(GamepadButtons::View) {
                buttons |= 0x0020;
            }
            if b.contains(GamepadButtons::LeftThumbstick) {
                buttons |= 0x0040;
            }
            if b.contains(GamepadButtons::RightThumbstick) {
                buttons |= 0x0080;
            }
            if b.contains(GamepadButtons::LeftShoulder) {
                buttons |= 0x0100;
            }
            if b.contains(GamepadButtons::RightShoulder) {
                buttons |= 0x0200;
            }
            if b.contains(GamepadButtons::A) {
                buttons |= 0x1000;
            }
            if b.contains(GamepadButtons::B) {
                buttons |= 0x2000;
            }
            if b.contains(GamepadButtons::X) {
                buttons |= 0x4000;
            }
            if b.contains(GamepadButtons::Y) {
                buttons |= 0x8000;
            }
            return Some((
                index + 1,
                super::Reading {
                    buttons,
                    left_trigger: (reading.LeftTrigger.clamp(0.0, 1.0) * 255.0).round() as u8,
                    right_trigger: (reading.RightTrigger.clamp(0.0, 1.0) * 255.0).round() as u8,
                    left_x: reading.LeftThumbstickX as f32,
                    left_y: reading.LeftThumbstickY as f32,
                    right_x: reading.RightThumbstickX as f32,
                    right_y: reading.RightThumbstickY as f32,
                },
            ));
        }
        None
    }

    fn poll_xinput() -> Option<(u32, super::Reading)> {
        let api = xinput()?;
        for user_index in 0..4u32 {
            let mut state = XInputState::default();
            // SAFETY: `state` is a valid writable XInputState buffer.
            let result = unsafe { (api.get_state)(user_index, &mut state) };
            if result != 0 {
                continue;
            }
            let pad = state.gamepad;
            return Some((
                user_index + 1,
                super::Reading {
                    buttons: pad.buttons,
                    left_trigger: pad.left_trigger,
                    right_trigger: pad.right_trigger,
                    left_x: f32::from(pad.thumb_lx) / 32767.0,
                    left_y: f32::from(pad.thumb_ly) / 32767.0,
                    right_x: f32::from(pad.thumb_rx) / 32767.0,
                    right_y: f32::from(pad.thumb_ry) / 32767.0,
                },
            ));
        }
        None
    }

    pub(super) fn poll() -> Option<(u32, super::Reading)> {
        poll_wgi().or_else(poll_xinput)
    }

    fn key_input(vk: VIRTUAL_KEY, key_up: bool) -> INPUT {
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: windows::Win32::UI::Input::KeyboardAndMouse::INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: vk,
                    wScan: 0,
                    dwFlags: if key_up {
                        KEYEVENTF_KEYUP
                    } else {
                        windows::Win32::UI::Input::KeyboardAndMouse::KEYBD_EVENT_FLAGS(0)
                    },
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        }
    }

    fn send_chord(keys: &[(VIRTUAL_KEY, bool)]) {
        let mut inputs = Vec::with_capacity(keys.len() * 2);
        for (vk, hold) in keys {
            if *hold {
                inputs.push(key_input(*vk, false));
            }
        }
        for (vk, _) in keys.iter().rev() {
            inputs.push(key_input(*vk, true));
        }
        if inputs.is_empty() {
            return;
        }
        // SAFETY: `inputs` is a contiguous initialized slice of INPUT values.
        unsafe {
            SendInput(&inputs, size_of::<INPUT>() as i32);
        }
    }

    pub(super) fn foreground_matches(hwnd: Option<isize>) -> bool {
        let Some(hwnd) = hwnd else {
            return true;
        };
        // SAFETY: GetForegroundWindow takes no arguments and returns an HWND.
        let foreground = unsafe { GetForegroundWindow() };
        foreground.0 as isize == hwnd
    }

    pub(super) fn inject_navigation(
        direction: super::Direction,
        profile_picker: bool,
        player: bool,
    ) {
        let vk = match (profile_picker || player, direction) {
            (true, super::Direction::Up) => VK_UP,
            (true, super::Direction::Down) => VK_DOWN,
            (true, super::Direction::Left) => VK_LEFT,
            (true, super::Direction::Right) => VK_RIGHT,
            // Outside the picker/player Slint uses Tab traversal for focus
            // movement; left/up walk backwards, right/down walk forwards.
            (false, super::Direction::Left | super::Direction::Up) => {
                send_chord(&[(VK_SHIFT, true), (VK_TAB, true)]);
                return;
            }
            (false, _) => VK_TAB,
        };
        send_chord(&[(vk, true)]);
    }

    pub(super) fn inject_confirm() {
        send_chord(&[(VK_RETURN, true)]);
    }

    pub(super) fn inject_back() {
        send_chord(&[(VK_ESCAPE, true)]);
    }
}

#[cfg(not(target_os = "windows"))]
mod platform {
    use super::{Direction, Reading};

    pub(super) fn init() {}
    pub(super) fn poll() -> Option<(u32, Reading)> {
        None
    }
    pub(super) fn foreground_matches(_hwnd: Option<isize>) -> bool {
        false
    }
    pub(super) fn inject_navigation(_direction: Direction, _profile_picker: bool, _player: bool) {}
    pub(super) fn inject_confirm() {}
    pub(super) fn inject_back() {}
}

fn apply_action(ui: &MainWindow, action: Action, tab_order: &[i32], hwnd: Option<isize>) {
    let player = ui.get_show_player();
    let picker = ui.get_show_profile_picker();
    match action {
        Action::Navigate(direction) => {
            if picker {
                let delta = match direction {
                    Direction::Left | Direction::Up => -1,
                    Direction::Right | Direction::Down => 1,
                };
                ui.invoke_profile_picker_move(delta);
            } else if platform::foreground_matches(hwnd) {
                platform::inject_navigation(direction, picker, player);
            }
        }
        Action::Confirm => {
            if picker {
                ui.invoke_profile_picker_activate();
            } else if platform::foreground_matches(hwnd) {
                platform::inject_confirm();
            }
        }
        Action::Back => {
            if picker {
                if ui.get_profile_picker_can_close() {
                    ui.invoke_profile_picker_close();
                }
            } else if platform::foreground_matches(hwnd) {
                platform::inject_back();
            }
        }
        Action::Fullscreen => {
            if player {
                ui.invoke_player_toggle_fullscreen();
            } else {
                crate::fullscreen::toggle(ui);
            }
        }
        Action::Guide => {
            if player {
                ui.invoke_player_toggle_pause();
            } else {
                let open = !ui.get_gamepad_modal_open();
                ui.set_gamepad_modal_open(open);
            }
        }
        Action::PrevTab | Action::NextTab => {
            if !player && !picker {
                let current = ui.get_active_tab();
                let current = if current == 10 { 4 } else { current };
                let index = tab_order
                    .iter()
                    .position(|tab| *tab == current)
                    .unwrap_or(0);
                let delta = if matches!(action, Action::NextTab) {
                    1
                } else {
                    -1
                };
                let next_index =
                    (index as isize + delta).rem_euclid(tab_order.len() as isize) as usize;
                ui.set_theme_studio_open(false);
                ui.invoke_tab_changed(tab_order[next_index]);
            }
        }
        Action::Menu => {
            if !picker {
                ui.invoke_command_palette_toggle();
            }
        }
        Action::SeekBackward => {
            if player {
                let step = ui.get_player_seek_step_seconds();
                ui.invoke_player_seek_relative(-step);
            }
        }
        Action::SeekForward => {
            if player {
                let step = ui.get_player_seek_step_seconds();
                ui.invoke_player_seek_relative(step);
            }
        }
        Action::VolumeUp => {
            if player {
                let volume = (ui.get_player_volume() + 0.05).min(2.0);
                ui.set_player_volume(volume);
                ui.invoke_player_change_volume(volume);
            }
        }
        Action::VolumeDown => {
            if player {
                let volume = (ui.get_player_volume() - 0.05).max(0.0);
                ui.set_player_volume(volume);
                ui.invoke_player_change_volume(volume);
            }
        }
    }
}

pub fn setup(ui: &MainWindow, _navigation: NavigationController) {
    use slint::winit_030::WinitWindowAccessor;

    let ui_weak = ui.as_weak();
    let hwnd = ui
        .window()
        .with_winit_window(crate::window_style::window_hwnd)
        .flatten()
        .map(|hwnd| hwnd as isize);
    let tab_order = [0, 1, 2, 5, 3, 4, 7];
    tokio::spawn(async move {
        platform::init();
        let mut tracker = Tracker::default();
        let mut last_status = None::<(bool, String)>;
        loop {
            if !is_enabled() {
                tracker.reset();
                let status = (false, "No controller detected".to_owned());
                if last_status.as_ref() != Some(&status) {
                    last_status = Some(status.clone());
                    publish_status(&ui_weak, status);
                }
                // Sleep until the user enables gamepad support. No periodic
                // timer wakeups happen while the feature is off.
                enabled_notify().notified().await;
                continue;
            }
            let polled = platform::poll();
            let connected = polled.is_some();
            let status = if connected {
                let (index, _) = polled.as_ref().expect("connected reading");
                (true, format!("Controller {index} connected"))
            } else {
                (false, "No controller detected".to_owned())
            };
            if last_status.as_ref() != Some(&status) {
                last_status = Some(status.clone());
                publish_status(&ui_weak, status);
            }
            let Some((_, reading)) = polled else {
                tracker.reset();
                // Poll slowly while waiting for a controller to be plugged in.
                tokio::time::sleep(Duration::from_millis(250)).await;
                continue;
            };
            if !platform::foreground_matches(hwnd) {
                tracker.reset();
                tokio::time::sleep(Duration::from_millis(120)).await;
                continue;
            }
            let actions = tracker.update(reading, Instant::now());
            if !actions.is_empty() {
                let weak = ui_weak.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    let Some(ui) = weak.upgrade() else {
                        return;
                    };
                    let order = tab_order;
                    for action in actions {
                        apply_action(&ui, action, &order, hwnd);
                    }
                });
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    });
}

fn publish_status(ui_weak: &slint::Weak<MainWindow>, status: (bool, String)) {
    let weak = ui_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = weak.upgrade() {
            ui.set_gamepad_connected(status.0);
            ui.set_gamepad_status(status.1.into());
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reading_with_buttons(buttons: u16) -> Reading {
        Reading {
            buttons,
            ..Reading::default()
        }
    }

    #[test]
    fn face_buttons_emit_edges_once_no_repeat() {
        let mut tracker = Tracker::default();
        let start = Instant::now();
        let pressed = tracker.update(reading_with_buttons(0x1000), start);
        assert_eq!(pressed, vec![Action::Confirm]);
        let held = tracker.update(reading_with_buttons(0x1000), start + Duration::from_secs(1));
        assert!(held.is_empty());
        let released = tracker.update(reading_with_buttons(0), start + Duration::from_secs(2));
        assert!(released.is_empty());
        let pressed_again =
            tracker.update(reading_with_buttons(0x1000), start + Duration::from_secs(3));
        assert_eq!(pressed_again, vec![Action::Confirm]);
    }

    #[test]
    fn dpad_repeats_after_initial_delay() {
        let mut tracker = Tracker::default();
        let start = Instant::now();
        assert_eq!(
            tracker.update(reading_with_buttons(0x0008), start),
            vec![Action::Navigate(Direction::Right)]
        );
        assert!(
            tracker
                .update(
                    reading_with_buttons(0x0008),
                    start + Duration::from_millis(200)
                )
                .is_empty()
        );
        assert_eq!(
            tracker.update(
                reading_with_buttons(0x0008),
                start + Duration::from_millis(370)
            ),
            vec![Action::Navigate(Direction::Right)]
        );
        assert_eq!(
            tracker.update(
                reading_with_buttons(0x0008),
                start + Duration::from_millis(480)
            ),
            vec![Action::Navigate(Direction::Right)]
        );
    }

    #[test]
    fn shoulder_triggers_and_sticks_map_to_tabs_and_playback() {
        let mut tracker = Tracker::default();
        let now = Instant::now();
        assert_eq!(
            tracker.update(reading_with_buttons(0x0100), now),
            vec![Action::PrevTab]
        );
        assert_eq!(
            tracker.update(
                reading_with_buttons(0x0200),
                now + Duration::from_millis(20)
            ),
            vec![Action::NextTab]
        );
        let reading = Reading {
            right_x: 1.0,
            ..Reading::default()
        };
        assert_eq!(
            tracker.update(reading, now + Duration::from_millis(40)),
            vec![Action::SeekForward]
        );
        let reading = Reading {
            right_trigger: 255,
            ..Reading::default()
        };
        assert_eq!(
            tracker.update(reading, now + Duration::from_millis(60)),
            vec![Action::VolumeUp]
        );
    }

    #[test]
    fn right_stick_down_lowers_volume_and_up_raises_it() {
        let mut tracker = Tracker::default();
        let now = Instant::now();
        let down = Reading {
            right_y: 1.0,
            ..Reading::default()
        };
        assert_eq!(tracker.update(down, now), vec![Action::VolumeDown]);
        let up = Reading {
            right_y: -1.0,
            ..Reading::default()
        };
        assert_eq!(
            tracker.update(up, now + Duration::from_millis(20)),
            vec![Action::VolumeUp]
        );
    }

    #[test]
    fn stick_hysteresis_avoids_chatter_near_threshold() {
        let mut tracker = Tracker::default();
        let now = Instant::now();
        let push = Reading {
            left_x: 0.7,
            ..Reading::default()
        };
        assert_eq!(
            tracker.update(push, now),
            vec![Action::Navigate(Direction::Right)]
        );
        let drift = Reading {
            left_x: 0.35,
            ..Reading::default()
        };
        assert!(
            tracker
                .update(drift, now + Duration::from_millis(20))
                .is_empty()
        );
        let released = Reading {
            left_x: 0.1,
            ..Reading::default()
        };
        tracker.update(released, now + Duration::from_millis(40));
        assert_eq!(
            tracker.update(push, now + Duration::from_millis(60)),
            vec![Action::Navigate(Direction::Right)]
        );
    }
}
