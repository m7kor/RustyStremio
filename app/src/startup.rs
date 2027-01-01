//! Startup-only profile selection and storage hydration helpers.

use anyhow::Context as _;
use core_env::DesktopEnv;
use stremio_core::constants::{
    DISMISSED_EVENTS_STORAGE_KEY, LIBRARY_RECENT_STORAGE_KEY, LIBRARY_STORAGE_KEY,
    NOTIFICATIONS_STORAGE_KEY, PROFILE_STORAGE_KEY, SEARCH_HISTORY_STORAGE_KEY,
    STREAMING_SERVER_URLS_STORAGE_KEY, STREAMS_STORAGE_KEY,
};
use stremio_core::runtime::Env;

use crate::{MainWindow, ProfileItem, avatars, profiles, remove_profile_for_picker};

enum PickerStartupEvent {
    Select(String),
    Add,
    Edit(String),
    Remove(String),
    Quit,
}

pub(super) enum PickerPendingAction {
    Add,
    Edit(String),
}

pub(super) fn should_auto_select_startup_profile(profile_exists: bool, preflight_ok: bool) -> bool {
    profile_exists && preflight_ok
}

pub(super) async fn select_startup_profile(
    ui: &MainWindow,
    profiles: Vec<profiles::LocalProfile>,
    active_profile: profiles::ProfileId,
) -> anyhow::Result<(profiles::ProfileId, Option<PickerPendingAction>)> {
    let mut current_profiles = profiles;
    let items = profile_items(&current_profiles);
    let mut selected_index = current_profiles
        .iter()
        .position(|profile| profile.id.as_str() == active_profile.as_str())
        .unwrap_or(0) as i32;
    ui.set_local_profiles(slint::ModelRc::new(slint::VecModel::from(items)));
    ui.set_active_profile_id(active_profile.as_str().into());
    ui.set_profile_picker_selected_id(active_profile.as_str().into());
    ui.set_profile_picker_selected_index(selected_index);
    ui.set_profile_picker_can_close(false);
    let active_exists = current_profiles
        .iter()
        .any(|profile| profile.id == active_profile);
    let initial_preflight = if active_exists {
        preflight_profile(&active_profile).await
    } else {
        Err(anyhow::anyhow!("the active local profile no longer exists"))
    };
    ui.set_profile_picker_error(
        initial_preflight
            .as_ref()
            .err()
            .map(|error| error.to_string())
            .unwrap_or_default()
            .into(),
    );
    // Normal launches resume the active profile straight into the Home board.
    // The full chooser remains a fallback for missing/broken profiles and for
    // explicit profile switching from the profile menu.
    if should_auto_select_startup_profile(active_exists, initial_preflight.is_ok()) {
        ui.set_show_profile_picker(false);
        return Ok((active_profile, None));
    }
    ui.set_show_profile_picker(true);

    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<PickerStartupEvent>();
    {
        let sender = sender.clone();
        ui.on_profile_picker_selected(move |profile_id| {
            let _ = sender.send(PickerStartupEvent::Select(profile_id.to_string()));
        });
    }
    {
        let sender = sender.clone();
        ui.on_profile_picker_add(move || {
            let _ = sender.send(PickerStartupEvent::Add);
        });
    }
    {
        let sender = sender.clone();
        ui.on_profile_picker_edit(move |profile_id| {
            let _ = sender.send(PickerStartupEvent::Edit(profile_id.to_string()));
        });
    }
    {
        let sender = sender.clone();
        ui.on_profile_picker_remove(move |profile_id| {
            let _ = sender.send(PickerStartupEvent::Remove(profile_id.to_string()));
        });
    }
    {
        let sender = sender.clone();
        ui.on_profile_picker_quit(move || {
            let _ = sender.send(PickerStartupEvent::Quit);
        });
    }

    while let Some(event) = receiver.recv().await {
        match event {
            PickerStartupEvent::Select(profile_id) => {
                let Some(profile) = current_profiles
                    .iter()
                    .find(|profile| profile.id.as_str() == profile_id)
                else {
                    ui.set_profile_picker_error("That profile no longer exists".into());
                    continue;
                };
                match preflight_profile(&profile.id).await {
                    Ok(()) => {
                        profiles::set_active_profile(&profile.id)
                            .await
                            .context("could not persist the active local profile")?;
                        ui.set_profile_picker_error("".into());
                        ui.set_profile_picker_can_close(false);
                        selected_index = current_profiles
                            .iter()
                            .position(|candidate| candidate.id.as_str() == profile.id.as_str())
                            .unwrap_or(0) as i32;
                        ui.set_profile_picker_selected_index(selected_index);
                        ui.set_show_profile_picker(false);
                        return Ok((profile.id.clone(), None));
                    }
                    Err(error) => {
                        core_env::set_active_profile_scope(active_profile.as_str());
                        ui.set_profile_picker_error(
                            format!("{error}. Retry or select another profile.").into(),
                        );
                    }
                }
            }
            PickerStartupEvent::Add => {
                ui.set_profile_picker_error("".into());
                ui.set_profile_picker_can_close(false);
                ui.set_show_profile_picker(false);
                return Ok((active_profile, Some(PickerPendingAction::Add)));
            }
            PickerStartupEvent::Edit(profile_id) => {
                ui.set_profile_picker_error("".into());
                ui.set_profile_picker_can_close(false);
                ui.set_show_profile_picker(false);
                return Ok((active_profile, Some(PickerPendingAction::Edit(profile_id))));
            }
            PickerStartupEvent::Remove(profile_id) => {
                let Ok(profile_id) = profiles::ProfileId::parse(profile_id) else {
                    continue;
                };
                match remove_profile_for_picker(&profile_id).await {
                    Ok(()) => {
                        if let Ok(updated) = profiles::list_profiles().await {
                            current_profiles = updated;
                            let items = profile_items(&current_profiles);
                            ui.set_local_profiles(slint::ModelRc::new(slint::VecModel::from(
                                items,
                            )));
                            selected_index = current_profiles
                                .iter()
                                .position(|profile| profile.id.as_str() == active_profile.as_str())
                                .unwrap_or(0) as i32;
                            ui.set_profile_picker_selected_index(selected_index);
                            ui.set_profile_picker_selected_id(
                                current_profiles
                                    .get(selected_index as usize)
                                    .map(|profile| profile.id.as_str())
                                    .unwrap_or(active_profile.as_str())
                                    .into(),
                            );
                            ui.set_profile_picker_error("".into());
                        }
                    }
                    Err(message) => ui.set_profile_picker_error(message.into()),
                }
            }
            PickerStartupEvent::Quit => {
                ui.set_show_profile_picker(false);
                tracing::info!("quit requested from profile chooser");
                if let Err(error) = slint::quit_event_loop() {
                    tracing::warn!(%error, "failed to request UI event-loop shutdown");
                }
                std::future::pending::<()>().await;
            }
        }
    }
    Err(anyhow::anyhow!(
        "profile picker closed before a profile was selected"
    ))
}

pub(super) fn profile_items(profiles: &[profiles::LocalProfile]) -> Vec<ProfileItem> {
    profiles
        .iter()
        .map(|profile| {
            let key = avatars::normalized_key(profile.avatar.as_deref());
            let avatar_image = key
                .and_then(|key| avatars::image(key, 192))
                .unwrap_or_default();
            let initial = profile
                .name
                .chars()
                .next()
                .map(|character| character.to_uppercase().collect::<String>())
                .unwrap_or_else(|| "?".to_owned());
            ProfileItem {
                id: profile.id.as_str().into(),
                name: profile.name.as_str().into(),
                avatar: key.unwrap_or_default().into(),
                role: match profile.role {
                    profiles::ProfileRole::Owner => "Owner",
                    profiles::ProfileRole::Standard => "Standard",
                }
                .into(),
                avatar_image,
                has_avatar: key.is_some(),
                initial: initial.into(),
            }
        })
        .collect()
}

async fn preflight_profile(profile_id: &profiles::ProfileId) -> anyhow::Result<()> {
    core_env::set_active_profile_scope(profile_id.as_str());
    DesktopEnv::get_storage::<stremio_core::types::profile::Profile>(PROFILE_STORAGE_KEY)
        .await
        .map(|_| ())
        .map_err(|error| anyhow::anyhow!(error.to_string()))
}

pub(super) struct StartupStorage {
    pub(super) profile: stremio_core::types::profile::Profile,
    pub(super) library: stremio_core::types::library::LibraryBucket,
    pub(super) streams_bucket: stremio_core::types::streams::StreamsBucket,
    pub(super) server_urls: stremio_core::types::server_urls::ServerUrlsBucket,
    pub(super) notifications: stremio_core::types::notifications::NotificationsBucket,
    pub(super) search_history: stremio_core::types::search_history::SearchHistoryBucket,
    pub(super) dismissed_events: stremio_core::types::events::DismissedEventsBucket,
}

#[tracing::instrument]
pub(super) async fn load_startup_storage() -> anyhow::Result<StartupStorage> {
    let (
        profile_result,
        library_recent_result,
        library_result,
        streams_result,
        server_urls_result,
        legacy_server_urls_result,
        notifications_result,
        search_history_result,
        dismissed_events_result,
    ) = tokio::join!(
        DesktopEnv::get_storage::<stremio_core::types::profile::Profile>(PROFILE_STORAGE_KEY),
        DesktopEnv::get_storage::<stremio_core::types::library::LibraryBucket>(
            LIBRARY_RECENT_STORAGE_KEY
        ),
        DesktopEnv::get_storage::<stremio_core::types::library::LibraryBucket>(LIBRARY_STORAGE_KEY),
        DesktopEnv::get_storage::<stremio_core::types::streams::StreamsBucket>(STREAMS_STORAGE_KEY),
        DesktopEnv::get_storage::<stremio_core::types::server_urls::ServerUrlsBucket>(
            STREAMING_SERVER_URLS_STORAGE_KEY
        ),
        DesktopEnv::get_storage::<stremio_core::types::server_urls::ServerUrlsBucket>(
            "server_urls"
        ),
        DesktopEnv::get_storage::<stremio_core::types::notifications::NotificationsBucket>(
            NOTIFICATIONS_STORAGE_KEY
        ),
        DesktopEnv::get_storage::<stremio_core::types::search_history::SearchHistoryBucket>(
            SEARCH_HISTORY_STORAGE_KEY
        ),
        DesktopEnv::get_storage::<stremio_core::types::events::DismissedEventsBucket>(
            DISMISSED_EVENTS_STORAGE_KEY
        ),
    );

    let profile = storage_value(PROFILE_STORAGE_KEY, profile_result)?.unwrap_or_default();
    let mut library = stremio_core::types::library::LibraryBucket::new(profile.uid(), vec![]);
    if let Some(recent_bucket) = storage_value(LIBRARY_RECENT_STORAGE_KEY, library_recent_result)? {
        library.merge_bucket(recent_bucket);
    }
    if let Some(other_bucket) = storage_value(LIBRARY_STORAGE_KEY, library_result)? {
        library.merge_bucket(other_bucket);
    }
    let streams_bucket = storage_value(STREAMS_STORAGE_KEY, streams_result)?
        .unwrap_or_else(|| stremio_core::types::streams::StreamsBucket::new(profile.uid()));
    let server_urls = match storage_value(STREAMING_SERVER_URLS_STORAGE_KEY, server_urls_result)? {
        Some(urls) => urls,
        None => storage_value("server_urls", legacy_server_urls_result)?.unwrap_or_else(|| {
            stremio_core::types::server_urls::ServerUrlsBucket::new::<DesktopEnv>(profile.uid())
        }),
    };
    let notifications = storage_value(NOTIFICATIONS_STORAGE_KEY, notifications_result)?
        .unwrap_or_else(|| {
            stremio_core::types::notifications::NotificationsBucket::new::<DesktopEnv>(
                profile.uid(),
                vec![],
            )
        });
    let search_history = storage_value(SEARCH_HISTORY_STORAGE_KEY, search_history_result)?
        .unwrap_or_else(|| {
            stremio_core::types::search_history::SearchHistoryBucket::new(profile.uid())
        });
    let dismissed_events = storage_value(DISMISSED_EVENTS_STORAGE_KEY, dismissed_events_result)?
        .unwrap_or_else(|| stremio_core::types::events::DismissedEventsBucket::new(profile.uid()));

    tracing::info!(
        addons_count = profile.addons.len(),
        library_items_count = library.items.len(),
        notifications_count = notifications.items.len(),
        search_history_count = search_history.items.len(),
        "startup storage hydrated"
    );

    Ok(StartupStorage {
        profile,
        library,
        streams_bucket,
        server_urls,
        notifications,
        search_history,
        dismissed_events,
    })
}

fn storage_value<T>(
    key: &str,
    result: Result<Option<T>, stremio_core::runtime::EnvError>,
) -> anyhow::Result<Option<T>> {
    match result {
        Ok(value) => Ok(value),
        Err(error) => {
            tracing::error!(%error, key, "startup storage bucket could not be read");
            Err(anyhow::anyhow!(
                "startup storage bucket `{key}` could not be read; refusing to overwrite it with defaults"
            ))
        }
    }
}
