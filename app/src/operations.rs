//! Backup, restore, diagnostics, Stream Doctor, Performance Lab, network
//! speed test, and customization import/export callbacks.
//!
//! Extracted from `main.rs` to keep the startup/orchestration file focused and
//! make these operational flows independently testable and reviewable.

use std::{path::PathBuf, sync::Arc};

use core_env::DesktopEnv;
use slint::ComponentHandle;
use stremio_core::runtime::Runtime;

use crate::{
    AppModel, MainWindow, addon_health, apply_theme, apply_theme_manifest, backup, config,
    customization, diagnostics, downloads, integrations, layout_preset, network_tools, paths,
    performance_lab, profiles, stream_doctor,
};

pub(crate) fn setup(
    ui: &MainWindow,
    downloads: Arc<downloads::DownloadManager>,
    runtime: Arc<Runtime<DesktopEnv, AppModel>>,
) {
    let restore_confirmation = Arc::new(std::sync::Mutex::new(None::<(PathBuf, String)>));
    let ui_weak = ui.as_weak();
    ui.on_operations_create_backup({
        let ui_weak = ui_weak.clone();
        move |path, include_secrets, passphrase| {
            let ui_weak = ui_weak.clone();
            let path = PathBuf::from(path.as_str());
            let passphrase = passphrase.to_string();
            tokio::spawn(async move {
                let result: anyhow::Result<backup::BackupManifestV1> = async {
                    let secrets = if include_secrets {
                        let entries = integrations::exportable_secrets()
                            .await?
                            .into_iter()
                            .map(|(credential_ref, kind, value)| backup::SecretExportEntry {
                                credential_ref,
                                kind,
                                value,
                            })
                            .collect();
                        Some(backup::SecretExport {
                            passphrase,
                            entries,
                        })
                    } else {
                        None
                    };
                    Ok(backup::create_backup(&path, secrets).await?)
                }
                .await;
                match result {
                    Ok(manifest) => {
                        set_operations_status(
                            ui_weak,
                            format!(
                                "Backup created · {} tables · secrets: {}",
                                manifest.table_rows.len(),
                                manifest.includes_secrets
                            ),
                            false,
                        );
                    }
                    Err(error) => set_operations_status(ui_weak, error.to_string(), false),
                }
            });
        }
    });
    ui.on_operations_preview_restore({
        let confirmation = restore_confirmation.clone();
        let ui_weak = ui_weak.clone();
        move |path, passphrase| {
            let path = PathBuf::from(path.as_str());
            let passphrase = passphrase.to_string();
            let confirmation = confirmation.clone();
            let ui_weak = ui_weak.clone();
            tokio::spawn(async move {
                let result = async {
                    let preview = backup::preview_restore(&path).await?;
                    if preview.manifest.includes_secrets {
                        backup::read_secret_export(&path, &passphrase).await?;
                    }
                    Ok::<_, backup::BackupError>(preview)
                }
                .await;
                match result {
                    Ok(preview) => {
                        *confirmation
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((
                            path,
                            preview.manifest.payload_checksum.clone(),
                        ));
                        set_operations_status(
                            ui_weak,
                            format!(
                                "Validated restore preview · {} profiles · {} downloads · {} local items",
                                preview.profile_count, preview.download_count, preview.local_media_count
                            ),
                            true,
                        );
                    }
                    Err(error) => {
                        *confirmation
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
                        set_operations_status(ui_weak, error.to_string(), false);
                    }
                }
            });
        }
    });
    ui.on_operations_apply_restore({
        let confirmation = restore_confirmation;
        let ui_weak = ui_weak.clone();
        move |path, passphrase| {
            let path = PathBuf::from(path.as_str());
            let passphrase = passphrase.to_string();
            let expected = confirmation
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            let ui_weak = ui_weak.clone();
                tokio::spawn(async move {
                let result = async {
                    let Some((confirmed_path, expected_checksum)) = expected else {
                        return Err(anyhow::anyhow!("restore confirmation expired; preview the archive again"));
                    };
                    if confirmed_path != path {
                        return Err(anyhow::anyhow!("restore confirmation expired; preview the archive again"));
                    }
                    let preview = backup::preview_restore(&path).await?;
                    if preview.manifest.payload_checksum != expected_checksum {
                        return Err(anyhow::anyhow!(
                            "restore archive changed since preview; preview the archive again"
                        ));
                    }
                    let secrets = if preview.manifest.includes_secrets {
                        Some(backup::read_secret_export(&path, &passphrase).await?)
                    } else {
                        None
                    };
                    let safety = paths::get()
                        .root()
                        .join("backups")
                        .join(format!("pre-restore-{}.zip", chrono::Utc::now().format("%Y%m%d-%H%M%S")));
                    backup::create_backup(&safety, None).await?;
                    let restored = backup::restore(&path, &expected_checksum).await?;
                    if let Some(secrets) = secrets
                        && let Err(secret_error) = integrations::restore_secrets(secrets).await
                    {
                        tracing::error!(
                            %secret_error,
                            safety_backup = %safety.display(),
                            "secret restore failed; attempting database rollback from safety backup"
                        );
                        if let Ok(safety_preview) = backup::preview_restore(&safety).await
                            && let Err(rollback_error) =
                                backup::restore(&safety, &safety_preview.manifest.payload_checksum)
                                    .await
                        {
                            tracing::error!(
                                %rollback_error,
                                safety_backup = %safety.display(),
                                "database rollback after secret restore failure also failed"
                            );
                        }
                        return Err(secret_error.into());
                    }
                    Ok::<_, anyhow::Error>(restored)
                }
                .await;
                match result {
                    Ok(preview) => {
                        // The restored database replaced the live file after the
                        // database handles were closed for safety. The message
                        // already asks for a restart; avoid touching the closed
                        // database pool before that.
                        set_operations_status(
                            ui_weak,
                            format!("Restore applied for {} profiles. Restart the app to rebuild every runtime.", preview.profile_count),
                            false,
                        );
                    }
                    Err(error) => set_operations_status(ui_weak, error.to_string(), false),
                }
            });
        }
    });
    ui.on_operations_create_diagnostics({
        let ui_weak = ui_weak.clone();
        move |path| {
            let ui_weak = ui_weak.clone();
            let path = PathBuf::from(path.as_str());
            tokio::spawn(async move {
                match diagnostics::create_redacted_zip(&path).await {
                    Ok(path) => set_operations_status(
                        ui_weak,
                        format!("Redacted diagnostics created at {}", path.display()),
                        false,
                    ),
                    Err(error) => set_operations_status(ui_weak, error.to_string(), false),
                }
            });
        }
    });
    ui.on_operations_run_stream_doctor({
        let ui_weak = ui_weak.clone();
        let runtime = runtime.clone();
        move || {
            let ui_weak = ui_weak.clone();
            let runtime = runtime.clone();
            set_operations_status(
                ui_weak.clone(),
                "Stream Doctor: running checks...".to_owned(),
                false,
            );
            tokio::spawn(async move {
                let manifest_urls = runtime
                    .model()
                    .ok()
                    .map(|model| {
                        model
                            .ctx
                            .profile
                            .addons
                            .iter()
                            .filter_map(|addon| {
                                let url = addon.transport_url.to_string();
                                let parsed = url::Url::parse(&url).ok()?;
                                let host = parsed.host_str()?;
                                let loopback = host.eq_ignore_ascii_case("localhost")
                                    || host
                                        .trim_matches(['[', ']'])
                                        .parse::<std::net::IpAddr>()
                                        .is_ok_and(|ip| ip.is_loopback());
                                (!loopback).then_some(url)
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                if !manifest_urls.is_empty() {
                    let _ = addon_health::probe_addons(manifest_urls).await;
                }
                let report = stream_doctor::run().await;
                set_operations_status(ui_weak, report.summary, false);
            });
        }
    });
    ui.on_operations_run_performance_benchmark({
        let ui_weak = ui_weak.clone();
        move || {
            let ui_weak = ui_weak.clone();
            set_operations_status(
                ui_weak.clone(),
                "Performance Lab: running benchmark...".to_owned(),
                false,
            );
            tokio::spawn(async move {
                match tokio::task::spawn_blocking(performance_lab::run_benchmark_blocking).await {
                    Ok(Ok(message)) => set_operations_status(ui_weak, message, false),
                    Ok(Err(error)) => {
                        set_operations_status(ui_weak, format!("Performance Lab: {error}"), false)
                    }
                    Err(error) => set_operations_status(
                        ui_weak,
                        format!("Performance Lab task failed: {error}"),
                        false,
                    ),
                }
            });
        }
    });
    ui.on_operations_run_speed_test({
        let ui_weak = ui_weak.clone();
        let downloads = downloads.clone();
        move |endpoint| {
            let ui_weak = ui_weak.clone();
            let downloads = downloads.clone();
            let disclosure = network_tools::SpeedTestDisclosure::accept(endpoint.as_str());
            set_operations_status(
                ui_weak.clone(),
                "Speed test: measuring latency and download throughput...".to_owned(),
                false,
            );
            tokio::spawn(async move {
                let result = match disclosure {
                    Ok(disclosure) => network_tools::run_speed_test(disclosure).await,
                    Err(error) => Err(error),
                };
                match result {
                    Ok(result) => {
                        let mut applied_limit = None;
                        let recommended = result.recommended_download_limit_bps();
                        if recommended > 0
                            && config::with_config(|cfg| cfg.auto_apply_speed_test_limit)
                            && config::update_config(|cfg| {
                                if !cfg.auto_apply_speed_test_limit {
                                    return false;
                                }
                                cfg.download_bandwidth_limit_bps = recommended;
                                true
                            })
                        {
                            downloads.set_bandwidth_limit(Some(recommended));
                            applied_limit = Some(recommended);
                            let mbps = recommended as f64 * 8.0 / 1_000_000.0;
                            let ui_for_bandwidth = ui_weak.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = ui_for_bandwidth.upgrade() {
                                    ui.set_operations_bandwidth_mbps(format!("{mbps:.1}").into());
                                }
                            });
                        }
                        let message = performance_lab::record_speed_test(&result, applied_limit);
                        set_operations_status(ui_weak, message, false);
                    }
                    Err(error) => {
                        set_operations_status(ui_weak, error.to_string(), false);
                    }
                }
            });
        }
    });
    ui.on_operations_toggle_speed_auto_apply({
        let ui_weak = ui_weak.clone();
        move |enabled| {
            config::update_config(|cfg| {
                cfg.auto_apply_speed_test_limit = enabled;
            });
            set_operations_status(
                ui_weak.clone(),
                if enabled {
                    "Speed tests will automatically apply an 80% download limit.".to_owned()
                } else {
                    "Speed tests will report results without changing your download limit."
                        .to_owned()
                },
                false,
            );
        }
    });
    ui.on_operations_save_network({
        let downloads = downloads.clone();
        let ui_weak = ui_weak.clone();
        move |region, bandwidth| {
            let Ok(mbps) = bandwidth.as_str().trim().parse::<f64>() else {
                set_operations_status(
                    ui_weak.clone(),
                    "Bandwidth must be a non-negative number".to_owned(),
                    false,
                );
                return;
            };
            let Some(limit_bps) = network_tools::mbps_to_bytes_per_second(mbps) else {
                set_operations_status(
                    ui_weak.clone(),
                    "Bandwidth must be a finite non-negative number within range".to_owned(),
                    false,
                );
                return;
            };
            let region = region.as_str().trim().to_ascii_uppercase();
            config::update_config(|config| {
                config.region = region;
                config.download_bandwidth_limit_bps = limit_bps;
            });
            downloads.set_bandwidth_limit((limit_bps > 0).then_some(limit_bps));
            set_operations_status(
                ui_weak.clone(),
                "Network and region settings saved".to_owned(),
                false,
            );
        }
    });
    ui.on_operations_apply_layout({
        let ui_weak = ui_weak.clone();
        move |preset| {
            let ui_weak = ui_weak.clone();
            let preset = preset.to_string();
            tokio::spawn(async move {
                let result = async {
                    let profile = profiles::active_profile_id().await?;
                    profiles::set_setting(&profile, "home-layout-preset", &preset).await
                }
                .await;
                match result {
                    Ok(()) => {
                        let weak = ui_weak.clone();
                        let preset_for_ui = preset.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak.upgrade() {
                                ui.set_home_layout_preset(preset_for_ui.into());
                            }
                        });
                        set_operations_status(ui_weak, format!("{preset} layout applied"), false);
                    }
                    Err(error) => set_operations_status(ui_weak, error.to_string(), false),
                }
            });
        }
    });
    install_customization_callbacks(ui, ui_weak);
}

fn set_operations_status(ui_weak: slint::Weak<MainWindow>, message: String, restore_ready: bool) {
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui_weak.upgrade() {
            ui.set_operations_status(message.into());
            ui.set_operations_restore_ready(restore_ready);
        }
    });
}

fn install_customization_callbacks(ui: &MainWindow, ui_weak: slint::Weak<MainWindow>) {
    ui.on_operations_import_theme({
        let ui_weak = ui_weak.clone();
        move |path| {
            let ui_weak = ui_weak.clone();
            let path = PathBuf::from(path.as_str());
            tokio::spawn(async move {
                let result = async {
                    let profile = profiles::active_profile_id().await?;
                    let managed = paths::get().root().join("themes").join(profile.as_str());
                    let manifest = customization::import_theme_manifest(&path, &managed)?;
                    profiles::set_setting(
                        &profile,
                        "theme-manifest-v1",
                        &serde_json::to_string(&manifest)?,
                    )
                    .await?;
                    Ok::<_, anyhow::Error>(manifest)
                }
                .await;
                match result {
                    Ok(manifest) => {
                        let weak = ui_weak.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak.upgrade() {
                                apply_theme_manifest(&ui, &manifest);
                            }
                        });
                        set_operations_status(
                            ui_weak,
                            "Theme imported and applied".to_owned(),
                            false,
                        );
                    }
                    Err(error) => set_operations_status(ui_weak, error.to_string(), false),
                }
            });
        }
    });
    ui.on_operations_export_theme({
        let ui_weak = ui_weak.clone();
        move |path| {
            let ui_weak = ui_weak.clone();
            let path = PathBuf::from(path.as_str());
            tokio::spawn(async move {
                let result = async {
                    let profile = profiles::active_profile_id().await?;
                    let preset = profiles::setting(&profile, "home-layout-preset")
                        .await?
                        .unwrap_or_else(|| "Side Rail".to_owned());
                    let manifest = profiles::setting(&profile, "theme-manifest-v1")
                        .await?
                        .and_then(|value| serde_json::from_str(&value).ok())
                        .unwrap_or_else(|| customization::default_theme(layout_preset(&preset)));
                    customization::export_theme_manifest(&path, &manifest)?;
                    Ok::<_, anyhow::Error>(())
                }
                .await;
                match result {
                    Ok(()) => {
                        set_operations_status(ui_weak, "Theme manifest exported".to_owned(), false)
                    }
                    Err(error) => set_operations_status(ui_weak, error.to_string(), false),
                }
            });
        }
    });
    ui.on_operations_import_player_layout({
        let ui_weak = ui_weak.clone();
        move |path| {
            let ui_weak = ui_weak.clone();
            let path = PathBuf::from(path.as_str());
            tokio::spawn(async move {
                let result = async {
                    let profile = profiles::active_profile_id().await?;
                    let layout = customization::import_player_layout(&path)?;
                    profiles::set_setting(
                        &profile,
                        "player-layout-v1",
                        &serde_json::to_string(&layout)?,
                    )
                    .await?;
                    Ok::<_, anyhow::Error>(())
                }
                .await;
                match result {
                    Ok(()) => {
                        set_operations_status(ui_weak, "Player layout imported".to_owned(), false)
                    }
                    Err(error) => set_operations_status(ui_weak, error.to_string(), false),
                }
            });
        }
    });
    ui.on_operations_export_player_layout({
        let ui_weak = ui_weak.clone();
        move |path| {
            let ui_weak = ui_weak.clone();
            let path = PathBuf::from(path.as_str());
            tokio::spawn(async move {
                let result = async {
                    let profile = profiles::active_profile_id().await?;
                    let layout = profiles::setting(&profile, "player-layout-v1")
                        .await?
                        .and_then(|value| serde_json::from_str(&value).ok())
                        .unwrap_or_else(customization::default_player_layout);
                    customization::export_player_layout(&path, &layout)?;
                    Ok::<_, anyhow::Error>(())
                }
                .await;
                match result {
                    Ok(()) => {
                        set_operations_status(ui_weak, "Player layout exported".to_owned(), false)
                    }
                    Err(error) => set_operations_status(ui_weak, error.to_string(), false),
                }
            });
        }
    });
    ui.on_operations_reset_customization({
        let ui_weak = ui_weak.clone();
        move || {
            let ui_weak = ui_weak.clone();
            tokio::spawn(async move {
                let result = async {
                    let profile = profiles::active_profile_id().await?;
                    profiles::delete_setting(&profile, "theme-manifest-v1").await?;
                    profiles::delete_setting(&profile, "player-layout-v1").await?;
                    profiles::delete_setting(&profile, "home-layout-preset").await?;
                    Ok::<_, profiles::ProfileError>(())
                }
                .await;
                match result {
                    Ok(()) => {
                        let weak = ui_weak.clone();
                        let config = config::load_config();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = weak.upgrade() {
                                apply_theme(&ui, &config);
                                ui.set_home_layout_preset("Side Rail".into());
                            }
                        });
                        set_operations_status(
                            ui_weak,
                            "Customization reset safely".to_owned(),
                            false,
                        );
                    }
                    Err(error) => set_operations_status(ui_weak, error.to_string(), false),
                }
            });
        }
    });
}
