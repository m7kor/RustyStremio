use crate::models::pagination::{PaginationIdentity, PaginationScope, gate as pagination_gate};
use crate::models::{Fingerprint, SyncFingerprint, sync_fingerprint_changed};
use crate::{
    AddonItem, AppModel, AppModelField, MainWindow, NavigationController, NavigationIntent,
};
use core_env::DesktopEnv;
use futures::StreamExt;
use slint::ComponentHandle;
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use stremio_core::{
    constants::PROFILE_STORAGE_KEY,
    models::{
        addon_details::{AddonDetails, Selected as AddonDetailsSelected},
        catalog_with_filters::CatalogWithFilters,
        common::Loadable,
    },
    runtime::{
        Env, Runtime, RuntimeAction,
        msg::{Action, ActionCatalogWithFilters, ActionCtx, ActionLoad},
    },
    types::{
        addon::{Descriptor, Manifest},
        api::{APIRequest, APIResult, SuccessResponse, fetch_api},
    },
};
use url::Url;

static LAST_SYNC_STATE: OnceLock<Mutex<Option<SyncFingerprint>>> = OnceLock::new();
static PENDING_ADDON_ORDER: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
static ADDON_REORDER_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
static ADDON_UPDATES: OnceLock<Mutex<HashMap<String, PendingAddonUpdate>>> = OnceLock::new();
static ADDON_CHECK_IN_PROGRESS: AtomicBool = AtomicBool::new(false);

#[derive(Clone)]
struct PendingAddonUpdate {
    latest_version: String,
    descriptor: Descriptor,
}

fn addon_updates() -> &'static Mutex<HashMap<String, PendingAddonUpdate>> {
    ADDON_UPDATES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn pending_update_for(transport_url: &str) -> Option<PendingAddonUpdate> {
    addon_updates()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(transport_url)
        .cloned()
}

fn is_newer_manifest_version(
    current: &stremio_core::types::addon::Version,
    candidate: &stremio_core::types::addon::Version,
) -> bool {
    candidate > current
}

fn pending_update_count() -> usize {
    addon_updates()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .len()
}
const ADDON_ORDER_STORAGE_KEY: &str = "rusty-stremio-addon-order";
const LEGACY_ADDON_ORDER_STORAGE_KEY: &str = "stremio-native-addon-order";

fn move_item<T>(items: &mut Vec<T>, from: i32, to: i32) -> bool {
    let (Ok(from), Ok(to)) = (usize::try_from(from), usize::try_from(to)) else {
        return false;
    };
    if from == to || from >= items.len() || to >= items.len() {
        return false;
    }
    let item = items.remove(from);
    items.insert(to, item);
    true
}

fn apply_transport_order(addons: &mut [Descriptor], order: &[String]) -> bool {
    if addons.len() != order.len() {
        return false;
    }
    let ranks = order
        .iter()
        .enumerate()
        .map(|(index, transport_url)| (transport_url.as_str(), index))
        .collect::<std::collections::HashMap<_, _>>();
    if addons
        .iter()
        .any(|addon| !ranks.contains_key(addon.transport_url.as_str()))
    {
        return false;
    }
    addons.sort_by_key(|addon| ranks[addon.transport_url.as_str()]);
    true
}

fn ordered_installed(addons: &[Descriptor]) -> Vec<Descriptor> {
    let mut ordered = addons.to_vec();
    let pending = PENDING_ADDON_ORDER
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    apply_transport_order(&mut ordered, &pending);
    ordered
}

fn hash_addon(fingerprint: &mut Fingerprint, descriptor: &Descriptor, installed: bool) {
    fingerprint.bool(installed);
    fingerprint.str(&descriptor.manifest.id);
    fingerprint.str(&descriptor.manifest.name);
    fingerprint.u64(descriptor.manifest.version.major);
    fingerprint.u64(descriptor.manifest.version.minor);
    fingerprint.u64(descriptor.manifest.version.patch);
    fingerprint.str(descriptor.manifest.version.pre.as_str());
    fingerprint.str(descriptor.manifest.version.build.as_str());
    fingerprint.optional_str(descriptor.manifest.description.as_deref());
    fingerprint.optional_str(descriptor.manifest.logo.as_ref().map(Url::as_str));
    fingerprint.optional_str(descriptor.manifest.background.as_ref().map(Url::as_str));
    fingerprint.str(descriptor.transport_url.as_str());
    for addon_type in &descriptor.manifest.types {
        fingerprint.str(addon_type);
    }
    fingerprint.bool(descriptor.manifest.behavior_hints.configurable);
    fingerprint.bool(descriptor.manifest.behavior_hints.configuration_required);
    fingerprint.bool(descriptor.manifest.behavior_hints.adult);
    fingerprint.bool(descriptor.manifest.behavior_hints.p2p);
}

fn addon_types_label(descriptor: &Descriptor) -> String {
    let types = &descriptor.manifest.types;
    match types.as_slice() {
        [] => "Other".to_owned(),
        [only] => title_case_type(only),
        many => {
            let labels = many
                .iter()
                .map(|value| title_case_type(value))
                .collect::<Vec<_>>();
            let Some(last) = labels.last() else {
                return "Other".to_owned();
            };
            format!("{} & {last}", labels[..labels.len() - 1].join(", "))
        }
    }
}

fn title_case_type(value: &str) -> String {
    match value {
        "movie" => "Movie".to_owned(),
        "series" => "Series".to_owned(),
        "channel" | "tv" => "TV Channel".to_owned(),
        "anime" => "Anime".to_owned(),
        other => {
            let mut result = other.to_owned();
            if let Some(first) = result.get_mut(0..1) {
                first.make_ascii_uppercase();
            }
            result
        }
    }
}

fn project_addon(
    descriptor: &Descriptor,
    installed: bool,
    ui_weak: &slint::Weak<MainWindow>,
) -> AddonItem {
    let supports = |kind: &str| {
        descriptor
            .manifest
            .types
            .iter()
            .any(|value| value.eq_ignore_ascii_case(kind))
    };
    let pending_update = pending_update_for(descriptor.transport_url.as_str());
    AddonItem {
        id: descriptor.manifest.id.as_str().into(),
        name: descriptor.manifest.name.as_str().into(),
        version: format!("v.{}", descriptor.manifest.version).into(),
        description: descriptor
            .manifest
            .description
            .clone()
            .unwrap_or_default()
            .into(),
        logo_url: descriptor
            .manifest
            .logo
            .as_ref()
            .map(Url::as_str)
            .unwrap_or_default()
            .into(),
        logo: crate::image_cache::get_poster_image(&descriptor.manifest.logo, ui_weak),
        is_installed: installed,
        transport_url: descriptor.transport_url.as_str().into(),
        configuration_url: descriptor
            .transport_url
            .as_str()
            .replace("manifest.json", "configure")
            .into(),
        types_label: addon_types_label(descriptor).into(),
        configurable: descriptor.manifest.behavior_hints.configurable,
        configuration_required: descriptor.manifest.behavior_hints.configuration_required,
        supports_movie: supports("movie"),
        supports_series: supports("series"),
        supports_anime: supports("anime"),
        supports_tv: supports("channel") || supports("tv"),
        background_url: descriptor
            .manifest
            .background
            .as_ref()
            .map(Url::as_str)
            .unwrap_or_default()
            .into(),
        background_image: crate::image_cache::get_poster_image(
            &descriptor.manifest.background,
            ui_weak,
        ),
        adult: descriptor.manifest.behavior_hints.adult,
        p2p: descriptor.manifest.behavior_hints.p2p,
        update_available: pending_update.is_some(),
        latest_version: pending_update
            .as_ref()
            .map(|update| update.latest_version.as_str())
            .unwrap_or_default()
            .into(),
        update_checking: ADDON_CHECK_IN_PROGRESS.load(Ordering::Relaxed),
    }
}

pub fn setup(
    ui: &MainWindow,
    runtime: &Arc<Runtime<DesktopEnv, AppModel>>,
    navigation: &NavigationController,
) {
    let ui_weak = ui.as_weak();

    {
        let runtime = runtime.clone();
        let ui_weak = ui_weak.clone();
        tokio::spawn(async move {
            let order = match DesktopEnv::get_storage::<Vec<String>>(ADDON_ORDER_STORAGE_KEY).await
            {
                Ok(Some(order)) => Some(order),
                _ => DesktopEnv::get_storage::<Vec<String>>(LEGACY_ADDON_ORDER_STORAGE_KEY)
                    .await
                    .ok()
                    .flatten(),
            };
            let Some(order) = order else {
                return;
            };
            *PENDING_ADDON_ORDER
                .get_or_init(|| Mutex::new(Vec::new()))
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = order;

            let Some((remote_addons, installed)) = runtime.model().ok().map(|model| {
                (
                    model.remote_addons.clone(),
                    model.ctx.profile.addons.clone(),
                )
            }) else {
                return;
            };
            let ui_weak_for_sync = ui_weak.clone();
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = ui_weak.upgrade() {
                    sync(&ui, &remote_addons, &installed, &ui_weak_for_sync, &runtime);
                }
            });
        });
    }

    ui.on_addons_load_next_page({
        let runtime = runtime.clone();
        move || {
            let identity = runtime.model().ok().and_then(|model| {
                model
                    .remote_addons
                    .selectable
                    .next_page
                    .as_ref()
                    .and_then(|next_page| {
                        PaginationIdentity::new(
                            PaginationScope::Addons,
                            model
                                .remote_addons
                                .selected
                                .as_ref()
                                .map(|selected| &selected.request),
                            &next_page.request,
                        )
                    })
            });
            if pagination_gate().try_begin(identity) {
                runtime.dispatch(RuntimeAction {
                    field: Some(AppModelField::RemoteAddons),
                    action: Action::CatalogWithFilters(ActionCatalogWithFilters::LoadNextPage),
                });
            }
        }
    });

    // Install addon callback
    ui.on_install_addon({
        let runtime = runtime.clone();
        let ui_weak = ui_weak.clone();
        move |manifest_url| {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_loading(true);
            }
            let rt = runtime.clone();
            let manifest_url = manifest_url.to_string();
            let ui_weak = ui_weak.clone();
            tokio::spawn(async move {
                match Url::parse(&manifest_url) {
                    Ok(url) => {
                        let Ok(request) = http::Request::get(url.as_str()).body(()) else {
                            let ui_weak = ui_weak.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = ui_weak.upgrade() {
                                    ui.set_loading(false);
                                }
                            });
                            return;
                        };
                        match DesktopEnv::fetch::<(), stremio_core::types::addon::Manifest>(request)
                            .await
                        {
                            Ok(manifest) => {
                                let descriptor = Descriptor {
                                    manifest,
                                    transport_url: url,
                                    flags: Default::default(),
                                };
                                let name = descriptor.manifest.name.clone();
                                rt.dispatch(RuntimeAction {
                                    field: None,
                                    action: Action::Ctx(ActionCtx::InstallAddon(descriptor)),
                                });
                                let message = if name.trim().is_empty() {
                                    "Addon installed".to_owned()
                                } else {
                                    format!("{} installed", name.trim())
                                };
                                crate::toast::success_weak(ui_weak.clone(), message);
                            }
                            Err(e) => {
                                tracing::error!("Failed to fetch manifest: {:?}", e);
                                let ui_weak = ui_weak.clone();
                                let _ = slint::invoke_from_event_loop(move || {
                                    if let Some(ui) = ui_weak.upgrade() {
                                        ui.set_loading(false);
                                        ui.set_error_message(
                                            format!("Failed to fetch manifest: {:?}", e).into(),
                                        );
                                    }
                                });
                            }
                        }
                    }
                    Err(e) => {
                        tracing::error!("Invalid manifest URL: {:?}", e);
                        let ui_weak = ui_weak.clone();
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_weak.upgrade() {
                                ui.set_loading(false);
                                ui.set_error_message("Invalid URL format".into());
                            }
                        });
                    }
                }
            });
        }
    });

    // Uninstall addon callback
    ui.on_uninstall_addon({
        let runtime = runtime.clone();
        let ui_weak = ui_weak.clone();
        move |transport_url| {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_loading(true);
            }
            let rt = runtime.clone();
            let ui_weak = ui_weak.clone();
            let transport_url = transport_url.to_string();
            tokio::spawn(async move {
                let Ok(model) = rt.model() else {
                    tracing::warn!("uninstall addon skipped: model unavailable");
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(ui) = ui_weak.upgrade() {
                            ui.set_loading(false);
                        }
                    });
                    return;
                };
                if let Ok(url) = Url::parse(&transport_url)
                    && let Some(descriptor) = model
                        .ctx
                        .profile
                        .addons
                        .iter()
                        .find(|a| a.transport_url == url)
                {
                    let name = descriptor.manifest.name.clone();
                    let descriptor = descriptor.clone();
                    drop(model);
                    rt.dispatch(RuntimeAction {
                        field: None,
                        action: Action::Ctx(ActionCtx::UninstallAddon(descriptor.clone())),
                    });
                    let message = if name.trim().is_empty() {
                        "Addon removed".to_owned()
                    } else {
                        format!("{} removed", name.trim())
                    };
                    let rt_undo = rt.clone();
                    crate::toast::undo_weak(ui_weak.clone(), message, move || {
                        rt_undo.dispatch(RuntimeAction {
                            field: None,
                            action: Action::Ctx(ActionCtx::InstallAddon(descriptor)),
                        });
                    });
                }
            });
        }
    });

    ui.on_reorder_addon({
        let runtime = runtime.clone();
        let ui_weak = ui_weak.clone();
        move |from, to| {
            let Some((mut profile, remote_addons)) = runtime
                .model()
                .ok()
                .map(|model| (model.ctx.profile.clone(), model.remote_addons.clone()))
            else {
                return;
            };

            {
                let mut pending = PENDING_ADDON_ORDER
                    .get_or_init(|| Mutex::new(Vec::new()))
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                apply_transport_order(&mut profile.addons, &pending);
                if !move_item(&mut profile.addons, from, to) {
                    return;
                }
                *pending = profile
                    .addons
                    .iter()
                    .map(|addon| addon.transport_url.to_string())
                    .collect();
            }

            if let Some(ui) = ui_weak.upgrade() {
                sync(&ui, &remote_addons, &profile.addons, &ui_weak, &runtime);
            }

            let runtime = runtime.clone();
            let ui_weak = ui_weak.clone();
            tokio::spawn(async move {
                let _reorder_guard = ADDON_REORDER_LOCK
                    .get_or_init(|| tokio::sync::Mutex::new(()))
                    .lock()
                    .await;

                let order = profile
                    .addons
                    .iter()
                    .map(|addon| addon.transport_url.to_string())
                    .collect::<Vec<_>>();
                if let Err(error) =
                    DesktopEnv::set_storage(ADDON_ORDER_STORAGE_KEY, Some(&order)).await
                {
                    tracing::error!(%error, "failed to persist addon order");
                }

                let Some(auth_key) = profile.auth_key().cloned() else {
                    let stored_profile = DesktopEnv::get_storage::<
                        stremio_core::types::profile::Profile,
                    >(PROFILE_STORAGE_KEY)
                    .await;
                    let mut stored_profile = match stored_profile {
                        Ok(Some(stored_profile)) => stored_profile,
                        Ok(None) => profile,
                        Err(error) => {
                            tracing::error!(%error, "failed to read the local addon profile");
                            return;
                        }
                    };
                    apply_transport_order(&mut stored_profile.addons, &order);
                    if let Err(error) =
                        DesktopEnv::set_storage(PROFILE_STORAGE_KEY, Some(&stored_profile)).await
                    {
                        tracing::error!(%error, "failed to persist the local addon profile");
                    }
                    return;
                };
                let request = APIRequest::AddonCollectionSet {
                    auth_key,
                    addons: profile.addons,
                };
                match fetch_api::<DesktopEnv, _, _, SuccessResponse>(&request).await {
                    Ok(APIResult::Ok(_)) => {
                        runtime.dispatch(RuntimeAction {
                            field: None,
                            action: Action::Ctx(ActionCtx::PullAddonsFromAPI),
                        });
                    }
                    Ok(APIResult::Err(error)) => {
                        tracing::error!(?error, "addon order was rejected by the API");
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_weak.upgrade() {
                                ui.set_error_message(
                                    "Could not sync the new addon order to your account.".into(),
                                );
                            }
                        });
                    }
                    Err(error) => {
                        tracing::error!(%error, "failed to sync addon order");
                        let _ = slint::invoke_from_event_loop(move || {
                            if let Some(ui) = ui_weak.upgrade() {
                                ui.set_error_message(
                                    "Could not sync the new addon order to your account.".into(),
                                );
                            }
                        });
                    }
                }
            });
        }
    });

    ui.on_open_addon_details({
        let runtime = runtime.clone();
        let ui_weak = ui_weak.clone();
        let navigation = navigation.clone();
        move |transport_url| {
            let Some(transport_url) = Url::parse(transport_url.as_str()).ok() else {
                return;
            };
            if !matches!(transport_url.scheme(), "http" | "https")
                || transport_url.host_str().is_none()
            {
                tracing::warn!("refused unsupported addon details URL scheme");
                return;
            }
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_addon_details_loading(true);
                ui.set_addon_details_error("".into());
                navigation.dispatch_and_project(
                    &ui,
                    NavigationIntent::OpenAddonDetails {
                        transport_url: transport_url.to_string(),
                    },
                );
            }
            runtime.dispatch(RuntimeAction {
                field: Some(AppModelField::AddonDetails),
                action: Action::Load(ActionLoad::AddonDetails(AddonDetailsSelected {
                    transport_url,
                })),
            });
        }
    });

    ui.on_close_addon_details({
        let runtime = runtime.clone();
        let ui_weak = ui_weak.clone();
        let navigation = navigation.clone();
        move || {
            if let Some(ui) = ui_weak.upgrade() {
                navigation.dispatch_and_project(&ui, NavigationIntent::Back);
            }
            runtime.dispatch(RuntimeAction {
                field: Some(AppModelField::AddonDetails),
                action: Action::Unload,
            });
        }
    });

    ui.on_configure_addon(move |configuration_url| {
        let Ok(configuration_url) = Url::parse(configuration_url.as_str()) else {
            tracing::warn!("refused invalid addon configuration URL");
            return;
        };
        let is_https = configuration_url.scheme() == "https";
        let is_local_http = configuration_url.scheme() == "http"
            && matches!(
                configuration_url.host_str(),
                Some("localhost" | "127.0.0.1")
            );
        if !is_https && !is_local_http {
            tracing::warn!("refused untrusted addon configuration URL");
            return;
        }
        if let Err(error) = crate::callbacks::open_safe_http_url(configuration_url.as_str()) {
            tracing::error!(%error, "failed to open addon configuration");
        }
    });

    ui.on_share_addon({
        let ui_weak = ui_weak.clone();
        move |transport_url| match arboard::Clipboard::new()
            .and_then(|mut clipboard| clipboard.set_text(transport_url.to_string()))
        {
            Ok(()) => {
                tracing::info!("addon link copied to clipboard");
                crate::toast::success_weak(ui_weak.clone(), "Addon link copied");
            }
            Err(error) => {
                tracing::error!(%error, "failed to copy addon link");
                crate::toast::error_weak(ui_weak.clone(), "Could not copy the addon link.");
            }
        }
    });

    ui.on_addon_share_social(|platform, transport_url| {
        let base = match platform.as_str() {
            "facebook" => "https://www.facebook.com/sharer/sharer.php",
            "x" => "https://twitter.com/intent/tweet",
            "reddit" => "https://www.reddit.com/submit",
            _ => return,
        };
        let Ok(mut share_url) = Url::parse(base) else {
            return;
        };
        share_url
            .query_pairs_mut()
            .append_pair("url", transport_url.as_str());
        if let Err(error) = crate::callbacks::open_safe_http_url(share_url.as_str()) {
            tracing::warn!(%error, %platform, "failed to open addon share URL");
        }
    });

    ui.on_addons_search_changed({
        let runtime = runtime.clone();
        let ui_weak = ui_weak.clone();
        move |query| {
            let Some(ui) = ui_weak.upgrade() else {
                return;
            };
            ui.set_addons_search_query(query);
            let Ok(model) = runtime.model() else {
                return;
            };
            sync(
                &ui,
                &model.remote_addons,
                &model.ctx.profile.addons,
                &ui_weak,
                &runtime,
            );
        }
    });

    ui.set_addons_auto_update(crate::config::load_config().addons_auto_update);
    ui.set_addons_update_checking(false);
    ui.set_addons_updates_available(pending_update_count() as i32);
    ui.set_addons_update_status("".into());

    ui.on_addons_toggle_auto_update({
        let ui_weak = ui_weak.clone();
        move |enabled| {
            let mut config = crate::config::load_config();
            config.addons_auto_update = enabled;
            crate::config::save_config(&config);
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_addons_update_status(
                    if enabled {
                        "Add-on auto-update enabled."
                    } else {
                        "Add-on auto-update disabled."
                    }
                    .into(),
                );
            }
        }
    });

    ui.on_addons_check_updates({
        let runtime = runtime.clone();
        let ui_weak = ui_weak.clone();
        move || {
            let runtime = runtime.clone();
            let ui_weak = ui_weak.clone();
            tokio::spawn(async move {
                check_addon_updates(runtime, ui_weak, false).await;
            });
        }
    });

    ui.on_addons_update_all({
        let runtime = runtime.clone();
        let ui_weak = ui_weak.clone();
        move || {
            let runtime = runtime.clone();
            let ui_weak = ui_weak.clone();
            tokio::spawn(async move {
                let applied = apply_pending_updates(&runtime, None);
                let status = if applied == 0 {
                    "No add-on updates pending. Run Check updates first.".to_owned()
                } else {
                    format!("Updated {applied} add-on(s).")
                };
                refresh_addons_ui(&runtime, &ui_weak, status);
                if applied > 0 {
                    crate::toast::success_weak(
                        ui_weak.clone(),
                        format!("Updated {applied} add-on(s)"),
                    );
                }
            });
        }
    });

    ui.on_addons_update_addon({
        let runtime = runtime.clone();
        let ui_weak = ui_weak.clone();
        move |transport_url| {
            let runtime = runtime.clone();
            let ui_weak = ui_weak.clone();
            let transport_url = transport_url.to_string();
            tokio::spawn(async move {
                let applied = apply_pending_updates(&runtime, Some(&transport_url));
                let status = if applied == 0 {
                    "This add-on is already up to date.".to_owned()
                } else {
                    "Add-on updated.".to_owned()
                };
                refresh_addons_ui(&runtime, &ui_weak, status);
                if applied > 0 {
                    crate::toast::success_weak(ui_weak.clone(), "Add-on updated");
                }
            });
        }
    });

    // Detect add-on updates in the background without delaying first paint.
    // When auto-update is enabled, outdated add-ons are upgraded in place and
    // synced to the Stremio account just like the regular install flow.
    {
        let runtime = runtime.clone();
        let ui_weak = ui_weak.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(15)).await;
            let auto_apply = crate::config::load_config().addons_auto_update;
            check_addon_updates(runtime, ui_weak, auto_apply).await;
        });
    }
}

fn apply_pending_updates(
    runtime: &Arc<Runtime<DesktopEnv, AppModel>>,
    only_transport_url: Option<&str>,
) -> usize {
    let updates: Vec<(String, PendingAddonUpdate)> = {
        let mut map = addon_updates()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match only_transport_url {
            Some(url) => map
                .remove(url)
                .map(|update| vec![(url.to_owned(), update)])
                .unwrap_or_default(),
            None => map.drain().collect(),
        }
    };
    let count = updates.len();
    for (_url, update) in updates {
        runtime.dispatch(RuntimeAction {
            field: None,
            action: Action::Ctx(ActionCtx::UpgradeAddon(update.descriptor)),
        });
    }
    count
}

async fn check_addon_updates(
    runtime: Arc<Runtime<DesktopEnv, AppModel>>,
    ui_weak: slint::Weak<MainWindow>,
    auto_apply: bool,
) {
    if ADDON_CHECK_IN_PROGRESS.swap(true, Ordering::AcqRel) {
        return;
    }
    let Some((remote_addons, installed)) = runtime.model().ok().map(|model| {
        (
            model.remote_addons.clone(),
            model.ctx.profile.addons.clone(),
        )
    }) else {
        ADDON_CHECK_IN_PROGRESS.store(false, Ordering::Release);
        return;
    };
    if installed.is_empty() {
        ADDON_CHECK_IN_PROGRESS.store(false, Ordering::Release);
        refresh_addons_ui(&runtime, &ui_weak, "No add-ons installed.".to_owned());
        return;
    }
    let total = installed.len();
    let _ = slint::invoke_from_event_loop({
        let ui_weak = ui_weak.clone();
        move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_addons_update_checking(true);
                ui.set_addons_update_status(format!("Checking {total} add-on(s)...").into());
            }
        }
    });
    let results = futures::stream::iter(installed.into_iter().map(|descriptor| async move {
        let url = descriptor.transport_url.as_str().to_owned();
        if descriptor.flags.protected {
            return (url, Ok::<Option<PendingAddonUpdate>, ()>(None));
        }
        let outcome = tokio::time::timeout(
            Duration::from_secs(8),
            core_env::fetch_json_uncached::<Manifest>(descriptor.transport_url.as_str()),
        )
        .await;
        match outcome {
            Ok(Ok(manifest))
                if is_newer_manifest_version(&descriptor.manifest.version, &manifest.version) =>
            {
                let latest_version = manifest.version.to_string();
                let updated = Descriptor {
                    manifest,
                    transport_url: descriptor.transport_url,
                    flags: descriptor.flags,
                };
                (
                    url,
                    Ok(Some(PendingAddonUpdate {
                        latest_version,
                        descriptor: updated,
                    })),
                )
            }
            Ok(Ok(_)) => (url, Ok(None)),
            Ok(Err(_)) | Err(_) => (url, Err(())),
        }
    }))
    .buffer_unordered(6)
    .collect::<Vec<_>>()
    .await;
    ADDON_CHECK_IN_PROGRESS.store(false, Ordering::Release);
    let mut found = HashMap::new();
    let mut failed = 0usize;
    for (url, result) in results {
        match result {
            Ok(Some(update)) => {
                found.insert(url, update);
            }
            Ok(None) => {}
            Err(()) => failed += 1,
        }
    }
    let updates = found.len();
    *addon_updates()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = found;
    let mut status = if updates == 0 {
        if failed > 0 {
            format!("All checked add-ons are up to date ({failed} unreachable).")
        } else {
            format!("All {total} add-ons are up to date.")
        }
    } else if failed > 0 {
        format!("{updates} update(s) available ({failed} add-on(s) unreachable).")
    } else {
        format!("{updates} update(s) available.")
    };
    if auto_apply && updates > 0 {
        let applied = apply_pending_updates(&runtime, None);
        if applied > 0 {
            status = format!("Auto-updated {applied} add-on(s).");
            crate::toast::success_weak(ui_weak.clone(), format!("Updated {applied} add-on(s)"));
        }
    }
    refresh_addons_ui_with(&runtime, &ui_weak, &remote_addons, status);
}

fn refresh_addons_ui(
    runtime: &Arc<Runtime<DesktopEnv, AppModel>>,
    ui_weak: &slint::Weak<MainWindow>,
    status: String,
) {
    let remote_addons = runtime
        .model()
        .ok()
        .map(|model| model.remote_addons.clone());
    let Some(remote_addons) = remote_addons else {
        return;
    };
    refresh_addons_ui_with(runtime, ui_weak, &remote_addons, status);
}

fn refresh_addons_ui_with(
    runtime: &Arc<Runtime<DesktopEnv, AppModel>>,
    ui_weak: &slint::Weak<MainWindow>,
    remote_addons: &CatalogWithFilters<Descriptor>,
    status: String,
) {
    let count = pending_update_count() as i32;
    let runtime = runtime.clone();
    let remote_addons = remote_addons.clone();
    let ui_weak = ui_weak.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui_weak.upgrade() {
            ui.set_addons_update_checking(false);
            ui.set_addons_updates_available(count);
            ui.set_addons_update_status(status.into());
            if let Ok(model) = runtime.model() {
                sync(
                    &ui,
                    &remote_addons,
                    &model.ctx.profile.addons,
                    &ui_weak,
                    &runtime,
                );
            }
        }
    });
}

#[tracing::instrument(skip_all)]
pub fn sync_details(ui: &MainWindow, details: &AddonDetails, ui_weak: &slint::Weak<MainWindow>) {
    let _span = tracing::info_span!("addon_details_mapping").entered();
    let mut loading = details.selected.is_some();
    let mut error = String::new();
    let mut descriptor = details.local_addon.as_ref();

    if let Some(remote) = details.remote_addon.as_ref() {
        match &remote.content {
            Loadable::Loading => loading = true,
            Loadable::Ready(remote_descriptor) => {
                loading = false;
                descriptor = Some(remote_descriptor);
            }
            Loadable::Err(load_error) => {
                loading = false;
                if descriptor.is_none() {
                    error = format!("Failed to load addon manifest: {load_error:?}");
                }
            }
        }
    }

    ui.set_addon_details_loading(loading);
    ui.set_addon_details_error(error.into());

    if let Some(descriptor) = descriptor {
        let installed = details.local_addon.is_some();
        ui.set_addon_details_addon(project_addon(descriptor, installed, ui_weak));
        ui.set_addon_details_configurable(descriptor.manifest.behavior_hints.configurable);
        ui.set_addon_details_configuration_required(
            descriptor.manifest.behavior_hints.configuration_required,
        );
    }
}

#[tracing::instrument(skip_all)]
pub fn sync(
    ui: &MainWindow,
    remote_addons: &CatalogWithFilters<Descriptor>,
    installed: &[Descriptor],
    ui_weak: &slint::Weak<MainWindow>,
    _runtime: &Arc<Runtime<DesktopEnv, AppModel>>,
) {
    let installed = ordered_installed(installed);
    let pagination_identity = remote_addons
        .selectable
        .next_page
        .as_ref()
        .and_then(|next_page| {
            PaginationIdentity::new(
                PaginationScope::Addons,
                remote_addons
                    .selected
                    .as_ref()
                    .map(|selected| &selected.request),
                &next_page.request,
            )
        });
    pagination_gate().observe(PaginationScope::Addons, pagination_identity);
    ui.set_addons_has_next_page(pagination_identity.is_some());

    let query = ui.get_addons_search_query().trim().to_lowercase();
    let mut fingerprint = Fingerprint::new();
    fingerprint.str(&query);
    fingerprint.bool(ADDON_CHECK_IN_PROGRESS.load(Ordering::Relaxed));
    {
        let updates = addon_updates()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut sorted = updates
            .iter()
            .map(|(url, update)| (url.as_str(), update.latest_version.as_str()))
            .collect::<Vec<_>>();
        sorted.sort_unstable();
        for (url, version) in sorted {
            fingerprint.str(url);
            fingerprint.str(version);
        }
    }
    for addon in &installed {
        hash_addon(&mut fingerprint, addon, true);
    }
    for page in &remote_addons.catalog {
        match &page.content {
            Some(Loadable::Ready(items)) => {
                fingerprint.u64(1);
                for addon in items {
                    hash_addon(&mut fingerprint, addon, false);
                }
            }
            _ => fingerprint.u64(0),
        }
    }
    if !sync_fingerprint_changed(&LAST_SYNC_STATE, fingerprint.finish()) {
        return;
    }

    let matches_query = |descriptor: &Descriptor| {
        query.is_empty()
            || descriptor.manifest.name.to_lowercase().contains(&query)
            || descriptor
                .manifest
                .description
                .as_deref()
                .unwrap_or_default()
                .to_lowercase()
                .contains(&query)
    };
    let estimated_count = {
        let _span = tracing::info_span!("filter_addon_catalogs").entered();
        installed.len()
            + remote_addons
                .catalog
                .iter()
                .filter_map(|page| {
                    if let Some(Loadable::Ready(items)) = &page.content {
                        Some(items.len())
                    } else {
                        None
                    }
                })
                .sum::<usize>()
    };

    let slint_addons = {
        let _span = tracing::info_span!("build_addon_items").entered();
        let mut slint_addons = Vec::with_capacity(estimated_count);
        let installed_urls = installed
            .iter()
            .map(|addon| addon.transport_url.as_str())
            .collect::<HashSet<_>>();

        // 1. Add all currently installed addons
        for addon in &installed {
            if matches_query(addon) {
                slint_addons.push(project_addon(addon, true, ui_weak));
            }
        }

        // 2. Add remote/discoverable addons that are not already installed
        for page in &remote_addons.catalog {
            if let Some(Loadable::Ready(items)) = &page.content {
                for addon in items {
                    // Avoid duplicating if already installed
                    if matches_query(addon)
                        && !installed_urls.contains(addon.transport_url.as_str())
                    {
                        slint_addons.push(project_addon(addon, false, ui_weak));
                    }
                }
            }
        }
        slint_addons
    };

    let addons_model = slint::VecModel::from(slint_addons);
    ui.set_addons_list(slint::ModelRc::new(addons_model));
}

#[cfg(test)]
mod tests {
    use super::{is_newer_manifest_version, move_item};
    use stremio_core::types::addon::Version;

    #[test]
    fn move_item_places_the_source_at_the_requested_index() {
        let mut items = vec!["one", "two", "three", "four"];

        move_item(&mut items, 0, 2);

        assert_eq!(items, vec!["two", "three", "one", "four"]);
    }

    #[test]
    fn move_item_rejects_an_out_of_bounds_target() {
        let mut items = vec![1, 2, 3];

        assert!(!move_item(&mut items, 1, 3));
    }

    #[test]
    fn addon_update_detection_uses_semver_ordering() {
        let installed = Version::new(1, 2, 0);
        assert!(is_newer_manifest_version(
            &installed,
            &Version::new(1, 2, 1)
        ));
        assert!(is_newer_manifest_version(
            &installed,
            &Version::new(2, 0, 0)
        ));
        assert!(!is_newer_manifest_version(
            &installed,
            &Version::new(1, 2, 0)
        ));
        assert!(!is_newer_manifest_version(
            &installed,
            &Version::new(1, 1, 9)
        ));
    }
}
