use std::sync::Arc;

use core_env::DesktopEnv;
use slint::{ComponentHandle, ModelRc, VecModel};
use stremio_core::runtime::Runtime;

use crate::{AppModel, CommandPaletteItem, MainWindow, NavigationController};

const MAX_RESULTS: usize = 15;

#[derive(Clone, Debug, Eq, PartialEq)]
struct PaletteEntry {
    id: String,
    title: String,
    subtitle: String,
    category: &'static str,
    shortcut: &'static str,
    keywords: &'static str,
    default_order: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct LibraryCandidate {
    id: String,
    title: String,
    media_type: String,
}

fn static_entries() -> Vec<PaletteEntry> {
    let nav = |id: &str, title: &str, subtitle: &str, keywords: &'static str, order| PaletteEntry {
        id: id.to_owned(),
        title: title.to_owned(),
        subtitle: subtitle.to_owned(),
        category: "NAV",
        shortcut: "",
        keywords,
        default_order: order,
    };
    let action = |id: &str,
                  title: &str,
                  subtitle: &str,
                  shortcut: &'static str,
                  keywords: &'static str,
                  order| {
        PaletteEntry {
            id: id.to_owned(),
            title: title.to_owned(),
            subtitle: subtitle.to_owned(),
            category: "ACT",
            shortcut,
            keywords,
            default_order: order,
        }
    };
    let mut entries = vec![
        nav(
            "tab:0",
            "Home",
            "Continue watching and featured catalogs",
            "board home start",
            0,
        ),
        nav(
            "tab:1",
            "Discover",
            "Browse catalog rows",
            "explore catalogs discover",
            1,
        ),
        nav("tab:8", "Movies", "Discover movies", "films movie", 2),
        nav("tab:9", "Shows", "Discover series", "tv series shows", 3),
        nav("tab:10", "Anime", "Discover anime", "anime", 4),
        nav(
            "tab:11",
            "Kids",
            "Family-friendly catalog",
            "children family kids",
            5,
        ),
        nav(
            "tab:2",
            "Library",
            "Your saved movies and series",
            "saved watchlist library",
            6,
        ),
        nav(
            "tab:3",
            "Add-ons",
            "Manage installed and community add-ons",
            "extensions addons plugins",
            7,
        ),
        nav(
            "tab:5",
            "Calendar",
            "Upcoming episodes",
            "schedule episodes calendar",
            8,
        ),
        nav(
            "tab:7",
            "Downloads",
            "Download queue and history",
            "downloads transfers",
            9,
        ),
        nav(
            "tab:4",
            "Settings",
            "App preferences and playback options",
            "preferences config settings",
            10,
        ),
        action(
            "action:shortcuts",
            "Keyboard Shortcuts",
            "View and customize shortcuts",
            "Ctrl + /",
            "keys hotkeys shortcuts help",
            11,
        ),
        action(
            "action:fullscreen",
            "Toggle Fullscreen",
            "Switch the window between windowed and fullscreen",
            "F",
            "fullscreen window maximize",
            12,
        ),
        action(
            "action:clipboard",
            "Play Link from Clipboard",
            "Open a magnet or URL currently on the clipboard",
            "",
            "magnet url clipboard paste play stream",
            13,
        ),
        action(
            "action:theme",
            "Theme Studio",
            "Customize colors, fonts, and appearance",
            "",
            "theme colors appearance customization",
            14,
        ),
        action(
            "action:switch-profile",
            "Switch Profile",
            "Open the Who's Watching profile chooser",
            "",
            "profile account user switch picker who watching",
            15,
        ),
        action(
            "action:rustysubs",
            "RustySubs Subtitles",
            "SubDL auto-download, local Arabic library and voice sync",
            "",
            "subtitles subdl arabic sync translation subtitle library",
            16,
        ),
    ];
    // Every catalog preset can be applied straight from the palette. They are
    // appended after the curated defaults so an empty query keeps its stable
    // 15-entry overview while searches like "tokyo night" or "matte" hit them.
    for (index, preset) in crate::theme_presets::PRESETS.iter().enumerate() {
        entries.push(PaletteEntry {
            id: format!("theme:{}", preset.id),
            title: format!("Theme: {}", preset.name),
            subtitle: format!("{} · {} · apply instantly", preset.family, preset.mode),
            category: "THEME",
            shortcut: "",
            keywords: "theme palette colors color wallpaper appearance style",
            default_order: 200 + index,
        });
    }
    entries
}

fn normalize(value: &str) -> String {
    value.chars().flat_map(char::to_lowercase).collect()
}

fn token_score(haystack: &str, token: &str) -> Option<i32> {
    let position = haystack.find(token)?;
    let boundary = position == 0
        || haystack[..position]
            .chars()
            .next_back()
            .is_some_and(|character| !character.is_alphanumeric());
    let mut score = 60 - (position.min(30) as i32);
    if boundary {
        score += 20;
    }
    if position == 0 {
        score += 15;
    }
    Some(score)
}

fn fuzzy_score(query: &str, haystack: &str) -> Option<i32> {
    let haystack = normalize(haystack);
    let mut total = 0i32;
    let mut matched = false;
    for token in query.split_whitespace() {
        let token = normalize(token);
        if token.is_empty() {
            continue;
        }
        total += token_score(&haystack, &token)?;
        matched = true;
    }
    matched.then_some(total)
}

fn entry_haystack(entry: &PaletteEntry) -> String {
    format!(
        "{} {} {} {}",
        entry.title, entry.subtitle, entry.category, entry.keywords
    )
}

fn search_entries(query: &str, library: &[LibraryCandidate]) -> Vec<PaletteEntry> {
    let trimmed = query.trim();
    let static_entries = static_entries();
    if trimmed.is_empty() {
        return static_entries.into_iter().take(MAX_RESULTS).collect();
    }

    let mut scored: Vec<(i32, PaletteEntry)> = static_entries
        .into_iter()
        .filter_map(|entry| {
            let score = fuzzy_score(trimmed, &entry_haystack(&entry));
            score.map(|score| (score, entry))
        })
        .collect();

    for candidate in library {
        let entry = PaletteEntry {
            id: format!("library:{}", candidate.id),
            title: candidate.title.clone(),
            subtitle: format!("{} · Library", candidate.media_type),
            category: "LIB",
            shortcut: "",
            keywords: "",
            default_order: 1000,
        };
        let haystack = format!("{} {}", entry.title, entry.subtitle);
        if let Some(score) = fuzzy_score(trimmed, &haystack) {
            scored.push((score, entry));
        }
    }

    scored.sort_by(|(left_score, left), (right_score, right)| {
        right_score
            .cmp(left_score)
            .then_with(|| left.default_order.cmp(&right.default_order))
            .then_with(|| left.title.cmp(&right.title))
    });

    let mut results = scored
        .into_iter()
        .take(MAX_RESULTS.saturating_sub(1))
        .map(|(_, entry)| entry)
        .collect::<Vec<_>>();

    if results.len() < MAX_RESULTS {
        results.push(PaletteEntry {
            id: format!("search:{trimmed}"),
            title: format!("Search Stremio for \"{trimmed}\""),
            subtitle: "Search across installed catalogs".to_owned(),
            category: "SEARCH",
            shortcut: "",
            keywords: "",
            default_order: 10_000,
        });
    }
    results
}

fn library_candidates(runtime: &Arc<Runtime<DesktopEnv, AppModel>>) -> Vec<LibraryCandidate> {
    let Ok(model) = runtime.model() else {
        return Vec::new();
    };
    let mut candidates = model
        .ctx
        .library
        .items
        .values()
        .filter(|item| !item.removed && !item.name.trim().is_empty())
        .map(|item| LibraryCandidate {
            id: item.id.clone(),
            title: item.name.clone(),
            media_type: match item.r#type.as_str() {
                "movie" => "Movie".to_owned(),
                "series" => "Series".to_owned(),
                other => {
                    let mut chars = other.chars();
                    match chars.next() {
                        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                        None => "Item".to_owned(),
                    }
                }
            },
        })
        .collect::<Vec<_>>();
    candidates.sort_by(|left, right| {
        left.title
            .to_lowercase()
            .cmp(&right.title.to_lowercase())
            .then_with(|| left.id.cmp(&right.id))
    });
    candidates
}

fn project_entries(ui: &MainWindow, query: &str, runtime: &Arc<Runtime<DesktopEnv, AppModel>>) {
    let entries = search_entries(query, &library_candidates(runtime));
    let items = entries
        .into_iter()
        .map(|entry| CommandPaletteItem {
            id: entry.id.into(),
            title: entry.title.into(),
            subtitle: entry.subtitle.into(),
            category: entry.category.into(),
            shortcut: entry.shortcut.into(),
        })
        .collect::<Vec<_>>();
    ui.set_command_palette_items(ModelRc::new(VecModel::from(items)));
}

fn execute_entry(
    ui: &MainWindow,
    runtime: &Arc<Runtime<DesktopEnv, AppModel>>,
    navigation: &NavigationController,
    entry_id: &str,
) {
    if let Some(index) = entry_id
        .strip_prefix("tab:")
        .and_then(|value| value.parse::<i32>().ok())
    {
        ui.set_theme_studio_open(false);
        ui.invoke_tab_changed(index);
    } else if let Some(query) = entry_id.strip_prefix("search:") {
        ui.set_theme_studio_open(false);
        crate::models::search::submit_search(ui, runtime, navigation, query);
    } else if let Some(media_id) = entry_id.strip_prefix("library:") {
        ui.set_theme_studio_open(false);
        crate::models::details::open_details_route(ui, runtime, navigation, media_id);
        crate::models::details::load_meta_details_for_video(
            runtime,
            media_id.to_owned(),
            None,
            None,
        );
    } else if let Some(preset_id) = entry_id.strip_prefix("theme:") {
        if let Some(preset) = crate::theme_presets::find_by_id(preset_id) {
            crate::theme_studio::apply_quick_theme(ui, preset.name);
        }
    } else if let Some(action) = entry_id.strip_prefix("action:") {
        match action {
            "shortcuts" => {
                ui.set_theme_studio_open(false);
                ui.set_shortcuts_modal_open(true);
            }
            "fullscreen" => {
                ui.set_theme_studio_open(false);
                if ui.get_show_player() {
                    ui.invoke_player_toggle_fullscreen();
                } else {
                    ui.invoke_toggle_fullscreen();
                }
            }
            "clipboard" => {
                ui.set_theme_studio_open(false);
                ui.invoke_play_url_magnet_from_clipboard();
            }
            "theme" => ui.set_theme_studio_open(true),
            "rustysubs" => {
                ui.set_rustysubs_open(true);
                ui.invoke_rustysubs_refresh();
            }
            "switch-profile" => {
                ui.set_theme_studio_open(false);
                ui.invoke_profile_picker_open("".into());
            }
            _ => {}
        }
    }
}

pub fn install(
    ui: &MainWindow,
    runtime: &Arc<Runtime<DesktopEnv, AppModel>>,
    navigation: NavigationController,
) {
    project_entries(ui, "", runtime);

    {
        let ui_weak = ui.as_weak();
        let runtime = runtime.clone();
        ui.on_command_palette_query_changed(move |query| {
            if let Some(ui) = ui_weak.upgrade() {
                project_entries(&ui, query.as_str(), &runtime);
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        let navigation = navigation.clone();
        let runtime = runtime.clone();
        ui.on_command_palette_activate(move |entry_id| {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_command_palette_open(false);
                ui.set_command_palette_query("".into());
                ui.invoke_focus_app_shortcuts();
                execute_entry(&ui, &runtime, &navigation, entry_id.as_str());
            }
        });
    }

    {
        let ui_weak = ui.as_weak();
        ui.on_command_palette_dismiss(move || {
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_command_palette_query("".into());
                ui.set_command_palette_items(ModelRc::new(VecModel::from(
                    Vec::<CommandPaletteItem>::new(),
                )));
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(id: &str, title: &str, media_type: &str) -> LibraryCandidate {
        LibraryCandidate {
            id: id.to_owned(),
            title: title.to_owned(),
            media_type: media_type.to_owned(),
        }
    }

    #[test]
    fn empty_query_returns_curated_commands_in_stable_order() {
        let results = search_entries("  ", &[]);
        assert_eq!(results.len(), 15);
        assert_eq!(results[0].id, "tab:0");
        assert_eq!(results[0].title, "Home");
        assert_eq!(results[14].id, "action:theme");
    }

    #[test]
    fn fuzzy_search_prefers_title_prefix_and_matches_multiple_tokens() {
        let results = search_entries("lib", &[]);
        assert_eq!(results[0].id, "tab:2");

        let multi = search_entries("key shortcuts", &[]);
        assert_eq!(multi[0].id, "action:shortcuts");
        assert!(multi.iter().any(|entry| entry.id.starts_with("search:")));
    }

    #[test]
    fn library_items_are_searchable_and_encoded_as_library_ids() {
        let library = vec![
            candidate("tt0133093", "The Matrix", "Movie"),
            candidate("tt0903747", "Breaking Bad", "Series"),
        ];
        let results = search_entries("matrix", &library);
        assert_eq!(results[0].id, "library:tt0133093");
        assert_eq!(results[0].category, "LIB");
        assert_eq!(results[0].subtitle, "Movie · Library");
        assert_eq!(
            results.last().map(|entry| entry.id.as_str()),
            Some("search:matrix")
        );
    }

    #[test]
    fn theme_presets_are_searchable_and_encoded_as_theme_ids() {
        let results = search_entries("tokyo night", &[]);
        assert!(
            results
                .iter()
                .all(|entry| entry.category == "THEME" || entry.category == "SEARCH")
        );
        assert!(
            results
                .iter()
                .any(|entry| entry.id == "theme:tokyo-night-classic")
        );
        assert!(
            results
                .iter()
                .any(|entry| entry.id == "theme:selene-tokyo-night")
        );
        let matte = search_entries("matte black", &[]);
        assert!(
            matte
                .iter()
                .any(|entry| entry.id == "theme:selene-matte-black")
        );
    }

    #[test]
    fn switch_profile_action_is_discoverable() {
        let results = search_entries("switch profile", &[]);
        assert!(
            results
                .iter()
                .any(|entry| entry.id == "action:switch-profile")
        );
    }

    #[test]
    fn unmatched_query_falls_back_to_catalog_search_entry() {
        let results = search_entries("zzzzzz-no-command", &[]);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].category, "SEARCH");
        assert_eq!(results[0].id, "search:zzzzzz-no-command");
        assert!(results[0].title.contains("zzzzzz-no-command"));
    }

    #[test]
    fn results_are_bounded_to_maximum() {
        let library = (0..50)
            .map(|index| candidate(&format!("id{index}"), &format!("Matrix {index}"), "Movie"))
            .collect::<Vec<_>>();
        let results = search_entries("matrix", &library);
        assert_eq!(results.len(), MAX_RESULTS);
        assert_eq!(results.last().map(|entry| entry.category), Some("SEARCH"));
    }
}
