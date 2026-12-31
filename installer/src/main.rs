#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod payload;
mod windows_integration;

use std::{
    fs::OpenOptions,
    io::Write as _,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::Context as _;
use payload::Payload;
use slint::winit_030::WinitWindowAccessor;
use slint::{ComponentHandle, Weak};
use windows_integration as win;

slint::include_modules!();

#[derive(Clone, Debug)]
struct InstallOptions {
    delete_old_data: bool,
    desktop_shortcut: bool,
    launch_after: bool,
}

#[derive(Debug, Default)]
struct Cli {
    uninstall: bool,
    silent: bool,
    delete_data: bool,
    install_dir: Option<PathBuf>,
}

fn parse_cli() -> Cli {
    let mut cli = Cli::default();
    let mut positional = Vec::new();
    for arg in std::env::args().skip(1) {
        let lower = arg.to_ascii_lowercase();
        if lower == "--uninstall" || lower == "/uninstall" {
            cli.uninstall = true;
        } else if matches!(
            lower.as_str(),
            "--silent" | "/silent" | "/verysilent" | "--verysilent"
        ) {
            cli.silent = true;
        } else if lower == "--delete-data" {
            cli.delete_data = true;
        } else if lower.starts_with("/dir=") || lower.starts_with("--dir=") {
            let value = arg
                .split_once('=')
                .map(|(_, value)| value.trim_matches('"'))
                .unwrap_or_default();
            if !value.is_empty() {
                cli.install_dir = Some(PathBuf::from(value));
            }
        } else if arg.starts_with('/') || arg.starts_with('-') {
            // Ignore Inno Setup compatibility switches used by older updaters
            // such as /SP-, /LOG, /NORESTART, /CLOSEAPPLICATIONS.
        } else {
            positional.push(PathBuf::from(arg));
        }
    }
    if cli.uninstall && cli.install_dir.is_none() {
        cli.install_dir = positional.into_iter().next();
    }
    cli
}

fn is_uninstaller_executable() -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|path| path.file_name().map(|name| name.to_owned()))
        .is_some_and(|name| name.eq_ignore_ascii_case("uninstall.exe"))
}

fn installer_log(message: &str) {
    let path = std::env::temp_dir().join("rusty-stremio-installer.log");
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let seconds = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or_default();
        let _ = writeln!(file, "[{seconds}] {message}");
    }
}

fn set_progress(ui: &Weak<InstallerWindow>, progress: f32, status: &str) {
    let progress = progress.clamp(0.0, 1.0);
    let status = status.to_owned();
    let _ = ui.upgrade_in_event_loop(move |ui| {
        ui.set_progress(progress);
        ui.set_status_text(status.into());
    });
}

fn show_error(ui: &Weak<InstallerWindow>, message: &str) {
    installer_log(&format!("error: {message}"));
    let message = message.to_owned();
    let _ = ui.upgrade_in_event_loop(move |ui| {
        ui.set_page(3);
        ui.set_error_message(message.into());
    });
}

fn install_payload(
    payload: &Payload,
    install_dir: &Path,
    options: &InstallOptions,
    progress: &mut dyn FnMut(f32, &str),
) -> anyhow::Result<()> {
    installer_log(&format!(
        "starting install to {} (delete_old_data={}, desktop={}, launch={})",
        install_dir.display(),
        options.delete_old_data,
        options.desktop_shortcut,
        options.launch_after
    ));
    if options.delete_old_data {
        progress(0.02, "Removing previous application data…");
        win::remove_app_data().map_err(anyhow::Error::msg)?;
    }

    progress(0.04, "Preparing installation folder…");
    win::kill_running_app();
    remove_existing_install(install_dir)?;
    std::fs::create_dir_all(install_dir)
        .with_context(|| format!("could not create {}", install_dir.display()))?;

    progress(0.06, "Verifying installation package…");
    payload
        .verify()
        .context("installer package verification failed")?;

    payload
        .extract_to(install_dir, &mut |fraction, label| {
            progress(0.10 + fraction * 0.78, label);
        })
        .context("could not extract application files")?;

    progress(0.90, "Creating uninstaller…");
    payload
        .extract_uninstaller(&install_dir.join("uninstall.exe"))
        .context("could not create uninstaller")?;

    progress(0.93, "Creating shortcuts and registering app…");
    win::create_shortcuts(install_dir, options.desktop_shortcut).map_err(anyhow::Error::msg)?;
    win::cleanup_legacy_install(install_dir);
    win::register_protocol(install_dir);
    win::register_uninstaller(install_dir, env!("RUSTYSTREMIO_INSTALLER_VERSION"));

    progress(0.99, "Finishing…");
    if options.launch_after
        && let Err(error) = win::launch_app(install_dir)
    {
        installer_log(&format!("launch after install failed: {error}"));
    }
    installer_log("install completed successfully");
    Ok(())
}

fn remove_existing_install(install_dir: &Path) -> anyhow::Result<()> {
    if !install_dir.exists() {
        return Ok(());
    }
    let mut last_error = None;
    for attempt in 0..5 {
        match std::fs::remove_dir_all(install_dir) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                last_error = Some(error);
                if attempt < 4 {
                    std::thread::sleep(Duration::from_millis(250));
                }
            }
        }
    }
    Err(last_error
        .map(anyhow::Error::from)
        .unwrap_or_else(|| anyhow::anyhow!("could not remove existing installation"))
        .context(format!(
            "could not replace the existing installation in {}",
            install_dir.display()
        )))
}

fn uninstall_payload(
    install_dir: &Path,
    delete_data: bool,
    progress: &mut dyn FnMut(f32, &str),
) -> anyhow::Result<()> {
    installer_log(&format!(
        "starting uninstall from {} (delete_data={delete_data})",
        install_dir.display()
    ));
    progress(0.08, "Stopping RustyStremio…");
    win::kill_running_app();
    progress(0.18, "Removing shortcuts…");
    win::remove_shortcuts();
    progress(0.30, "Removing registry entries…");
    win::remove_registry();
    if delete_data {
        progress(0.45, "Removing application data…");
        win::remove_app_data().map_err(anyhow::Error::msg)?;
    }
    progress(0.72, "Removing application files…");
    let current_exe = std::env::current_exe()?;
    win::remove_install_directory(install_dir, &current_exe).map_err(anyhow::Error::msg)?;
    progress(1.0, "Finishing…");
    installer_log("uninstall completed successfully");
    Ok(())
}

fn run_install(
    ui: Weak<InstallerWindow>,
    payload: Payload,
    install_dir: PathBuf,
    options: InstallOptions,
    running: Arc<Mutex<bool>>,
) {
    let result = install_payload(&payload, &install_dir, &options, &mut |fraction, label| {
        set_progress(&ui, fraction, label);
    });
    match result {
        Ok(()) => {
            let message = format!(
                "Version {} is installed in {}.",
                env!("RUSTYSTREMIO_INSTALLER_VERSION"),
                install_dir.display()
            );
            let _ = ui.upgrade_in_event_loop(move |ui| {
                ui.set_page(2);
                ui.set_progress(1.0);
                ui.set_status_text("Done".into());
                ui.set_done_title("RustyStremio is installed".into());
                ui.set_done_message(message.into());
            });
        }
        Err(error) => show_error(&ui, &format!("{error:#}")),
    }
    if let Ok(mut running) = running.lock() {
        *running = false;
    }
}

fn run_uninstall(
    ui: Weak<InstallerWindow>,
    install_dir: PathBuf,
    delete_data: bool,
    running: Arc<Mutex<bool>>,
) {
    let result = uninstall_payload(&install_dir, delete_data, &mut |fraction, label| {
        set_progress(&ui, fraction, label);
    });
    match result {
        Ok(()) => {
            let message = if delete_data {
                "The application and all of its data have been removed."
            } else {
                "The application files have been removed. Your library and settings were kept."
            };
            let _ = ui.upgrade_in_event_loop(move |ui| {
                ui.set_page(2);
                ui.set_progress(1.0);
                ui.set_status_text("Done".into());
                ui.set_done_title("RustyStremio was removed".into());
                ui.set_done_message(message.into());
            });
        }
        Err(error) => show_error(&ui, &format!("{error:#}")),
    }
    if let Ok(mut running) = running.lock() {
        *running = false;
    }
}

fn main() -> anyhow::Result<()> {
    let cli = parse_cli();
    let uninstall_mode = cli.uninstall || is_uninstaller_executable();
    let install_dir = cli
        .install_dir
        .clone()
        .unwrap_or_else(win::default_install_dir);

    let executable = std::env::current_exe().context("could not locate installer executable")?;
    let payload = if uninstall_mode {
        None
    } else {
        match Payload::discover(&executable) {
            Ok(Some(payload)) => Some(payload),
            Ok(None) => {
                installer_log("installer payload footer is missing");
                None
            }
            Err(error) => {
                installer_log(&format!("installer payload footer is invalid: {error}"));
                None
            }
        }
    };

    if cli.silent {
        installer_log(&format!(
            "silent mode started version={} mode={}",
            env!("RUSTYSTREMIO_INSTALLER_VERSION"),
            if uninstall_mode {
                "uninstall"
            } else {
                "install"
            }
        ));
        if uninstall_mode {
            uninstall_payload(&install_dir, cli.delete_data, &mut |_, label| {
                installer_log(label);
            })?;
            return Ok(());
        }
        let payload = payload
            .context("this installer file is incomplete or corrupted (missing package payload)")?;
        let desktop_shortcut = win::has_desktop_shortcut(&install_dir);
        let options = InstallOptions {
            delete_old_data: false,
            desktop_shortcut,
            launch_after: true,
        };
        install_payload(&payload, &install_dir, &options, &mut |_, label| {
            installer_log(label);
        })?;
        return Ok(());
    }

    slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name("skia-opengl".into())
        .select()
        .context("could not initialize the installer user interface")?;

    let ui = InstallerWindow::new()?;
    ui.set_app_version(env!("RUSTYSTREMIO_INSTALLER_VERSION").into());
    ui.set_mode(
        if uninstall_mode {
            "uninstall"
        } else {
            "install"
        }
        .into(),
    );
    ui.set_install_path(install_dir.to_string_lossy().to_string().into());
    ui.set_retry_enabled(true);
    if !uninstall_mode && payload.is_none() {
        ui.set_page(3);
        ui.set_retry_enabled(false);
        ui.set_error_message(
            "This installer file is incomplete or corrupted (missing package payload). Download RustyStremioSetup again from GitHub Releases."
                .into(),
        );
    }

    let running = Arc::new(Mutex::new(false));

    {
        let running = running.clone();
        ui.on_close_requested(move || {
            if let Ok(running) = running.lock()
                && *running
            {
                return;
            }
            let _ = slint::quit_event_loop();
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_minimize_requested(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.window().with_winit_window(|window| {
                    window.set_minimized(true);
                });
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_drag_requested(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.window().with_winit_window(|window| {
                    let _ = window.drag_window();
                });
            }
        });
    }
    {
        let ui_weak = ui.as_weak();
        ui.on_retry_requested(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_page(0);
                ui.set_error_message("".into());
                ui.set_progress(0.0);
                ui.set_status_text("".into());
            }
        });
    }

    if let Some(payload) = payload.clone() {
        let ui_weak = ui.as_weak();
        let running = running.clone();
        let install_dir = install_dir.clone();
        ui.on_install_requested(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            {
                let Ok(mut running) = running.lock() else {
                    return;
                };
                if *running {
                    return;
                }
                *running = true;
            }
            let options = InstallOptions {
                delete_old_data: ui.get_delete_old_data(),
                desktop_shortcut: ui.get_desktop_shortcut(),
                launch_after: ui.get_launch_after(),
            };
            ui.set_page(1);
            ui.set_progress(0.0);
            ui.set_status_text("Starting installation…".into());
            let ui_weak = ui.as_weak();
            let payload = payload.clone();
            let install_dir = install_dir.clone();
            let running = running.clone();
            std::thread::spawn(move || {
                run_install(ui_weak, payload, install_dir, options, running);
            });
        });
    }

    {
        let running = running.clone();
        let ui_weak = ui.as_weak();
        let install_dir = install_dir.clone();
        ui.on_uninstall_requested(move || {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            {
                let Ok(mut running) = running.lock() else {
                    return;
                };
                if *running {
                    return;
                }
                *running = true;
            }
            let delete_data = ui.get_delete_old_data();
            ui.set_page(1);
            ui.set_progress(0.0);
            ui.set_status_text("Starting uninstall…".into());
            let ui_weak = ui.as_weak();
            let install_dir = install_dir.clone();
            let running = running.clone();
            std::thread::spawn(move || {
                run_uninstall(ui_weak, install_dir, delete_data, running);
            });
        });
    }

    {
        let install_dir = install_dir.clone();
        ui.on_launch_requested(move || {
            if let Err(error) = win::launch_app(&install_dir) {
                installer_log(&format!("launch failed: {error}"));
            }
            let _ = slint::quit_event_loop();
        });
    }
    {
        let install_dir = install_dir.clone();
        ui.on_open_folder_requested(move || {
            win::open_folder(&install_dir);
        });
    }

    installer_log(&format!(
        "installer started version={} mode={}",
        env!("RUSTYSTREMIO_INSTALLER_VERSION"),
        if uninstall_mode {
            "uninstall"
        } else {
            "install"
        }
    ));
    ui.run()?;
    Ok(())
}
