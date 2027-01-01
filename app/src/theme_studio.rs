//! Persistence for the theme studio.
//!
//! The page mutates the Slint `Theme` global directly so edits are instant;
//! these handlers mirror the same edits into the stored palette so they survive
//! a restart. Derived tokens (text tints, overlays, dividers) are recomputed
//! here exactly as `ThemePage.apply-theme` computes them.

use slint::{Color, ComponentHandle};

use crate::{MainWindow, Theme, config};

pub fn install(ui: &MainWindow) {
    ui.on_update_theme_color(|key, value| {
        let key = key.to_string();
        config::update_config(|current| {
            assign(&mut current.theme, &key, value);
        });
    });

    ui.on_update_theme_gradient(|key, start, end| {
        let key = key.to_string();
        if key != "background" && key != "secondary_background" {
            return;
        }
        config::update_config(|current| {
            current.theme.background = hex(start);
            current.theme.secondary_background = hex(end);
        });
    });

    ui.on_persist_theme_font(|value| {
        if value.is_empty() {
            return;
        }
        let value = value.to_string();
        config::update_config(|current| {
            current.theme.font_family = value;
        });
    });

    ui.on_persist_theme_ui_scale(|value| {
        config::update_config(|current| {
            current.theme.ui_scale = value.clamp(12, 20) as f32;
        });
    });

    ui.on_persist_theme_radius(|value| {
        config::update_config(|current| {
            current.theme.border_radius = value.clamp(0, 24) as f32;
        });
    });

    ui.on_persist_theme_glow(|value| {
        config::update_config(|current| {
            current.theme.outer_glow_blur = value.clamp(0, 40) as f32;
        });
    });

    let handle_preset = ui.as_weak();
    ui.on_apply_theme_preset(
        move |accent,
              background,
              secondary,
              card,
              border,
              text,
              success,
              warning,
              danger,
              info,
              wallpaper| {
            let Some(ui) = handle_preset.upgrade() else {
                return;
            };
            let theme_global = ui.global::<Theme>();
            let active_idx = theme_global.get_active_preset_idx();
            if let Ok(index) = usize::try_from(active_idx)
                && let Some(preset) = crate::theme_presets::PRESETS.get(index)
            {
                let slug = if wallpaper.is_empty() {
                    preset.wallpaper
                } else {
                    wallpaper.as_str()
                };
                theme_global.set_wallpaper_id(slug.into());
                theme_global.set_wallpaper(crate::wallpapers::image(slug).unwrap_or_default());
                ui.set_active_theme_name(preset.name.into());
            }
            config::update_config(|current| {
                current.theme.active_preset_idx = active_idx;
                current.theme.wallpaper.clear();
                apply_preset_tokens(
                    &mut current.theme,
                    accent,
                    background,
                    secondary,
                    card,
                    border,
                    text,
                    success,
                    warning,
                    danger,
                    info,
                );
            });
            ui.set_active_wallpaper(crate::wallpapers::THEME_WALLPAPER_LABEL.into());
        },
    );

    let handle_wallpaper = ui.as_weak();
    ui.on_change_wallpaper(move |label| {
        let Some(ui) = handle_wallpaper.upgrade() else {
            return;
        };
        let slug = crate::wallpapers::slug_for_label(label.as_str())
            .unwrap_or_default()
            .to_owned();
        let updated = config::update_config(|current| {
            current.theme.wallpaper = slug;
            current.clone()
        });
        crate::apply_theme(&ui, &updated);
    });

    let handle_quick = ui.as_weak();
    ui.on_apply_quick_theme(move |name| {
        let Some(ui) = handle_quick.upgrade() else {
            return;
        };
        apply_quick_theme(&ui, name.as_str());
    });

    let handle = ui.as_weak();
    ui.on_reset_theme_defaults(move || {
        let Some(ui) = handle.upgrade() else { return };
        // The saved palettes belong to the colour picker, not to the theme, so
        // resetting the look doesn't throw away swatches the user collected.
        let updated = config::update_config(|current| {
            let defaults = config::ThemeConfig {
                saved_colors: current.theme.saved_colors.clone(),
                saved_gradients: current.theme.saved_gradients.clone(),
                ..config::ThemeConfig::default()
            };
            current.theme = defaults;
            current.clone()
        });
        crate::apply_theme(&ui, &updated);
    });
}

/// Applies a named catalog preset (palette + its default wallpaper) and
/// persists every derived token. Shared by Settings quick cards and the
/// command palette's `Theme:` commands. Returns false for unknown names.
pub fn apply_quick_theme(ui: &MainWindow, name: &str) -> bool {
    let Some(preset) = crate::theme_presets::find_by_name(name) else {
        return false;
    };
    let Some(index) = crate::theme_presets::PRESETS
        .iter()
        .position(|candidate| candidate.name == preset.name)
        .and_then(|index| i32::try_from(index).ok())
    else {
        return false;
    };
    let color = |value| config::parse_color(value).unwrap_or_default();
    let updated = config::update_config(|current| {
        current.theme.active_preset_idx = index;
        current.theme.wallpaper.clear();
        apply_preset_tokens(
            &mut current.theme,
            color(preset.accent),
            color(preset.background),
            color(preset.secondary),
            color(preset.card),
            color(preset.border),
            color(preset.text),
            color(preset.success),
            color(preset.warning),
            color(preset.danger),
            color(preset.info),
        );
        current.clone()
    });
    crate::apply_theme(ui, &updated);
    true
}

/// Applies a catalog palette to the persisted theme contract. This mirrors the
/// token derivation in `ThemePage.apply-theme` so the live UI and the value
/// restored on next launch are byte-for-byte identical.
#[allow(clippy::too_many_arguments)]
fn apply_preset_tokens(
    theme: &mut config::ThemeConfig,
    accent: Color,
    background: Color,
    secondary: Color,
    card: Color,
    border: Color,
    text: Color,
    success: Color,
    warning: Color,
    danger: Color,
    info: Color,
) {
    theme.accent = hex(accent);
    theme.accent_hover = hex(accent);
    theme.background = hex(background);
    theme.secondary_background = hex(secondary);
    theme.modal_background = hex(card);
    theme.sidebar_background = hex(with_alpha_rounded(card, 0.85));
    theme.control_background = hex(with_alpha_rounded(text, 0.08));
    theme.overlay = hex(with_alpha_rounded(text, 0.08));
    theme.overlay_hover = hex(with_alpha_rounded(text, 0.14));
    theme.overlay_pressed = hex(with_alpha_rounded(text, 0.20));
    theme.divider = hex(with_alpha_rounded(text, 0.12));
    theme.card_background = hex(card);
    theme.card_border = hex(border);
    theme.title_bar = hex(card);
    theme.text_primary = hex(text);
    theme.text_secondary = hex(with_alpha_rounded(text, 0.7));
    theme.text_muted = hex(with_alpha_rounded(text, 0.5));
    theme.skeleton_base = hex(secondary);
    theme.skeleton_shimmer = hex(card);
    theme.success = hex(success);
    theme.warning = hex(warning);
    theme.danger = hex(danger);
    theme.info = hex(info);
}

fn assign(theme: &mut config::ThemeConfig, key: &str, value: Color) -> bool {
    let encoded = hex(value);
    match key {
        "accent" => {
            theme.accent = encoded.clone();
            theme.accent_hover = encoded;
        }
        "accent_hover" => theme.accent_hover = encoded,
        "secondary_accent" => theme.success = encoded,
        "tertiary_accent" => theme.warning = encoded,
        "quaternary_accent" => theme.info = encoded,
        "background" => theme.background = encoded,
        "secondary_background" => theme.secondary_background = encoded,
        "card_background" => {
            theme.modal_background = encoded.clone();
            theme.title_bar = encoded.clone();
            theme.card_background = encoded;
        }
        "card_border" => theme.card_border = encoded,
        "modal_background" => theme.modal_background = encoded,
        "sidebar_background" => theme.sidebar_background = encoded,
        "title_bar" => theme.title_bar = encoded,
        "text_primary" => {
            theme.text_secondary = hex(with_alpha_rounded(value, 0.7));
            theme.text_muted = hex(with_alpha_rounded(value, 0.5));
            theme.text_primary = encoded;
        }
        "text_secondary" => theme.text_secondary = encoded,
        "text_muted" => theme.text_muted = encoded,
        "overlay" => {
            theme.overlay = encoded.clone();
            theme.control_background = encoded;
        }
        "divider" => theme.divider = encoded,
        "danger" => theme.danger = encoded,
        _ => return false,
    }
    true
}

fn with_alpha_rounded(color: Color, factor: f32) -> Color {
    let alpha = (f32::from(color.alpha()) * factor)
        .round()
        .clamp(0.0, 255.0) as u8;
    Color::from_argb_u8(alpha, color.red(), color.green(), color.blue())
}

fn hex(color: Color) -> String {
    format!(
        "#{:02X}{:02X}{:02X}{:02X}",
        color.red(),
        color.green(),
        color.blue(),
        color.alpha()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assigns_known_keys_only() {
        let mut theme = config::ThemeConfig::default();
        assert!(assign(&mut theme, "accent", Color::from_rgb_u8(1, 2, 3)));
        assert_eq!(theme.accent, "#010203FF");
        assert_eq!(theme.accent_hover, "#010203FF");
        assert!(!assign(
            &mut theme,
            "not_a_token",
            Color::from_rgb_u8(1, 2, 3)
        ));
    }

    #[test]
    fn text_primary_also_refreshes_its_tints() {
        let mut theme = config::ThemeConfig::default();
        assign(
            &mut theme,
            "text_primary",
            Color::from_rgb_u8(0xff, 0xff, 0xff),
        );
        assert_eq!(theme.text_primary, "#FFFFFFFF");
        assert_eq!(theme.text_secondary, "#FFFFFFB3");
        assert_eq!(theme.text_muted, "#FFFFFF80");
    }

    #[test]
    fn preset_application_derives_every_persisted_token() {
        let mut theme = config::ThemeConfig::default();
        let accent = Color::from_rgb_u8(0x9c, 0xcb, 0xff);
        let background = Color::from_rgb_u8(0x0a, 0x14, 0x2c);
        let secondary = Color::from_rgb_u8(0x1a, 0x2a, 0x4a);
        let card = Color::from_rgb_u8(0x14, 0x22, 0x3f);
        let border = Color::from_rgb_u8(0x3b, 0x46, 0x5e);
        let text = Color::from_rgb_u8(0xeb, 0xeb, 0xeb);
        apply_preset_tokens(
            &mut theme,
            accent,
            background,
            secondary,
            card,
            border,
            text,
            Color::from_rgb_u8(0x3d, 0xdc, 0x84),
            Color::from_rgb_u8(0xf6, 0xc7, 0x00),
            Color::from_rgb_u8(0xff, 0x6b, 0x6b),
            accent,
        );
        assert_eq!(theme.background, "#0A142CFF");
        assert_eq!(theme.secondary_background, "#1A2A4AFF");
        assert_eq!(theme.card_background, "#14223FFF");
        assert_eq!(theme.modal_background, "#14223FFF");
        assert_eq!(theme.title_bar, "#14223FFF");
        assert_eq!(theme.card_border, "#3B465EFF");
        assert_eq!(theme.text_primary, "#EBEBEBFF");
        assert_eq!(theme.text_secondary, "#EBEBEBB3");
        assert_eq!(theme.text_muted, "#EBEBEB80");
        assert_eq!(theme.sidebar_background, "#14223FD9");
        assert_eq!(theme.overlay, "#EBEBEB14");
        assert_eq!(theme.overlay_hover, "#EBEBEB24");
        assert_eq!(theme.overlay_pressed, "#EBEBEB33");
        assert_eq!(theme.divider, "#EBEBEB1F");
        assert_eq!(theme.success, "#3DDC84FF");
        assert_eq!(theme.warning, "#F6C700FF");
        assert_eq!(theme.danger, "#FF6B6BFF");
        assert_eq!(theme.info, "#9CCBFFFF");
    }

    #[test]
    fn catalog_has_unique_ids_and_complete_selene_coverage() {
        let presets = crate::theme_presets::PRESETS;
        let mut ids = std::collections::HashSet::new();
        for preset in presets {
            assert!(ids.insert(preset.id), "duplicate preset id {}", preset.id);
            for color in [
                preset.accent,
                preset.background,
                preset.secondary,
                preset.card,
                preset.border,
                preset.text,
            ] {
                assert!(
                    config::parse_color(color).is_some(),
                    "invalid color {color} in {}",
                    preset.id
                );
            }
        }
        let selene = presets
            .iter()
            .filter(|preset| preset.family == "Selene")
            .count();
        assert_eq!(selene, 23);
        assert!(ids.contains("selene-selene"));
        assert!(ids.contains("selene-lumon"));
        assert!(ids.contains("selene-white"));
    }
}
