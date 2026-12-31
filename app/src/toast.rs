use std::{
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use slint::{ComponentHandle, Weak};

use crate::MainWindow;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ToastKind {
    Info,
    Success,
    Error,
}

impl ToastKind {
    fn code(self) -> i32 {
        match self {
            Self::Info => 0,
            Self::Success => 1,
            Self::Error => 2,
        }
    }
}

type ToastAction = Box<dyn FnOnce() + Send + 'static>;

fn pending_action() -> &'static Mutex<Option<ToastAction>> {
    static PENDING: OnceLock<Mutex<Option<ToastAction>>> = OnceLock::new();
    PENDING.get_or_init(|| Mutex::new(None))
}

fn last_notice() -> &'static Mutex<Option<(ToastKind, String, Instant)>> {
    static LAST: OnceLock<Mutex<Option<(ToastKind, String, Instant)>>> = OnceLock::new();
    LAST.get_or_init(|| Mutex::new(None))
}

static GENERATION: AtomicU64 = AtomicU64::new(0);

fn clear_pending() {
    let mut guard = pending_action()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.take();
}

pub(crate) fn install(ui: &MainWindow) {
    let ui_weak = ui.as_weak();
    ui.on_toast_action(move || {
        GENERATION.fetch_add(1, Ordering::SeqCst);
        let action = {
            let mut guard = pending_action()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.take()
        };
        if let Some(ui) = ui_weak.upgrade() {
            ui.set_toast_open(false);
        }
        if let Some(action) = action {
            action();
        }
    });

    let ui_weak = ui.as_weak();
    ui.on_toast_dismiss(move || {
        GENERATION.fetch_add(1, Ordering::SeqCst);
        clear_pending();
        if let Some(ui) = ui_weak.upgrade() {
            ui.set_toast_open(false);
        }
    });

    // Surface errors that were previously only visible on the auth screen.
    // Clearing the root property keeps AuthPage clean and allows the same
    // message to trigger a fresh toast later.
    let ui_weak = ui.as_weak();
    ui.on_toast_show_error(move |message| {
        let message = message.to_string();
        if message.trim().is_empty() {
            return;
        }
        if let Some(ui) = ui_weak.upgrade() {
            if ui.get_error_message() == message {
                ui.set_error_message("".into());
            }
            error_weak(ui.as_weak(), message);
        }
    });
}

fn show_weak(
    ui: Weak<MainWindow>,
    kind: ToastKind,
    message: String,
    action_label: Option<String>,
    action: Option<ToastAction>,
    duration: Duration,
) {
    // One toast at a time plus a short identical-message cooldown keeps
    // background retries from turning into a stream of noise.
    if action.is_none() && !message.is_empty() {
        let now = Instant::now();
        let mut guard = last_notice()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some((last_kind, last_message, last_at)) = guard.as_ref()
            && *last_kind == kind
            && last_message == &message
            && now.duration_since(*last_at) < Duration::from_secs(3)
        {
            return;
        }
        *guard = Some((kind, message.clone(), now));
    }
    let generation = GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    {
        let mut guard = pending_action()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = action;
    }
    let action_label = action_label.unwrap_or_default();
    let display_ui = ui.clone();
    let _ = display_ui.upgrade_in_event_loop(move |ui| {
        if GENERATION.load(Ordering::SeqCst) != generation {
            return;
        }
        ui.set_toast_kind(kind.code());
        ui.set_toast_message(message.into());
        ui.set_toast_action_label(action_label.into());
        ui.set_toast_open(true);
    });

    let timeout_ui = ui;
    let _ = std::thread::Builder::new()
        .name("toast-timer".into())
        .spawn(move || {
            std::thread::sleep(duration);
            if GENERATION.load(Ordering::SeqCst) != generation {
                return;
            }
            let _ = timeout_ui.upgrade_in_event_loop(move |ui| {
                if GENERATION.load(Ordering::SeqCst) != generation {
                    return;
                }
                clear_pending();
                ui.set_toast_open(false);
            });
        });
}

pub(crate) fn info_weak(ui: Weak<MainWindow>, message: impl Into<String>) {
    show_weak(
        ui,
        ToastKind::Info,
        message.into(),
        None,
        None,
        Duration::from_secs(4),
    );
}

pub(crate) fn success_weak(ui: Weak<MainWindow>, message: impl Into<String>) {
    show_weak(
        ui,
        ToastKind::Success,
        message.into(),
        None,
        None,
        Duration::from_secs(4),
    );
}

pub(crate) fn error_weak(ui: Weak<MainWindow>, message: impl Into<String>) {
    show_weak(
        ui,
        ToastKind::Error,
        message.into(),
        None,
        None,
        Duration::from_secs(5),
    );
}

pub(crate) fn error_action_weak(
    ui: Weak<MainWindow>,
    message: impl Into<String>,
    action_label: impl Into<String>,
    action: impl FnOnce() + Send + 'static,
) {
    show_weak(
        ui,
        ToastKind::Error,
        message.into(),
        Some(action_label.into()),
        Some(Box::new(action)),
        Duration::from_secs(10),
    );
}

pub(crate) fn undo_weak(
    ui: Weak<MainWindow>,
    message: impl Into<String>,
    action: impl FnOnce() + Send + 'static,
) {
    show_weak(
        ui,
        ToastKind::Info,
        message.into(),
        Some("Undo".into()),
        Some(Box::new(action)),
        Duration::from_secs(8),
    );
}
