//! Theme wallpapers bundled from Selene's default palette wallpapers.
//!
//! Each palette points at a pre-scaled 1600x900 wallpaper embedded in a compact
//! build-time archive. Only the active theme's wallpaper is decoded, so memory
//! usage stays bounded regardless of how many themes are installed.

use std::sync::OnceLock;

use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

const ARCHIVE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/wallpapers.bin"));
const MAGIC: &[u8; 8] = b"SNWALL01";

#[derive(Clone, Copy)]
struct WallpaperEntry {
    slug: &'static str,
    bytes: &'static [u8],
}

struct WallpaperArchive {
    entries: Vec<WallpaperEntry>,
}

fn archive() -> &'static WallpaperArchive {
    static ARCHIVE_DATA: OnceLock<WallpaperArchive> = OnceLock::new();
    ARCHIVE_DATA.get_or_init(|| {
        parse_archive(ARCHIVE).unwrap_or_else(|error| {
            tracing::error!(%error, "bundled theme wallpaper archive is invalid");
            WallpaperArchive {
                entries: Vec::new(),
            }
        })
    })
}

fn parse_archive(bytes: &'static [u8]) -> Result<WallpaperArchive, &'static str> {
    if bytes.len() < 12 || &bytes[..8] != MAGIC {
        return Err("bad wallpaper archive header");
    }
    let count = u32::from_le_bytes(bytes[8..12].try_into().map_err(|_| "bad count")?) as usize;
    let mut offset = 12usize;
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        let slug_len = read_u16(bytes, &mut offset)? as usize;
        let slug_bytes = read_slice(bytes, &mut offset, slug_len)?;
        let slug = std::str::from_utf8(slug_bytes).map_err(|_| "wallpaper slug is not UTF-8")?;
        let data_len = read_u32(bytes, &mut offset)? as usize;
        let data = read_slice(bytes, &mut offset, data_len)?;
        entries.push(WallpaperEntry { slug, bytes: data });
    }
    Ok(WallpaperArchive { entries })
}

fn read_u16(bytes: &'static [u8], offset: &mut usize) -> Result<u16, &'static str> {
    let slice = read_slice(bytes, offset, 2)?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32(bytes: &'static [u8], offset: &mut usize) -> Result<u32, &'static str> {
    let slice = read_slice(bytes, offset, 4)?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_slice(
    bytes: &'static [u8],
    offset: &mut usize,
    length: usize,
) -> Result<&'static [u8], &'static str> {
    let end = offset
        .checked_add(length)
        .ok_or("wallpaper archive offset overflow")?;
    if end > bytes.len() {
        return Err("wallpaper archive entry exceeds payload");
    }
    let slice = &bytes[*offset..end];
    *offset = end;
    Ok(slice)
}

fn entry(slug: &str) -> Option<WallpaperEntry> {
    archive()
        .entries
        .iter()
        .copied()
        .find(|entry| entry.slug == slug)
}

pub const THEME_WALLPAPER_LABEL: &str = "Match theme preset";

fn humanize_slug(slug: &str) -> String {
    let (collection, scene) = slug.split_once("__").unwrap_or(("", slug));
    let scene =
        scene.trim_start_matches(|character: char| character.is_ascii_digit() || character == '-');
    let title_case = |value: &str| {
        value
            .split('-')
            .filter(|word| !word.is_empty())
            .map(|word| {
                let mut characters = word.chars();
                match characters.next() {
                    Some(first) => first.to_uppercase().collect::<String>() + characters.as_str(),
                    None => String::new(),
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    };
    let collection = title_case(collection);
    let scene = title_case(scene);
    match (collection.is_empty(), scene.is_empty()) {
        (false, false) => format!("{collection} - {scene}"),
        (false, true) => collection,
        (true, false) => scene,
        (true, true) => slug.to_owned(),
    }
}

fn catalog() -> &'static [(String, &'static str)] {
    static CATALOG: OnceLock<Vec<(String, &'static str)>> = OnceLock::new();
    CATALOG.get_or_init(|| {
        let mut seen = std::collections::HashSet::new();
        archive()
            .entries
            .iter()
            .map(|entry| {
                let base = humanize_slug(entry.slug);
                let mut label = base.clone();
                let mut suffix = 2;
                while !seen.insert(label.clone()) {
                    label = format!("{base} ({suffix})");
                    suffix += 1;
                }
                (label, entry.slug)
            })
            .collect()
    })
}

pub fn contains_slug(slug: &str) -> bool {
    entry(slug).is_some()
}

/// Human-readable labels for the wallpaper override picker, led by the
/// "follow the active theme preset" option.
pub fn labels() -> Vec<String> {
    let mut labels = Vec::with_capacity(catalog().len() + 1);
    labels.push(THEME_WALLPAPER_LABEL.to_owned());
    labels.extend(catalog().iter().map(|(label, _)| label.clone()));
    labels
}

/// Resolves a picker label back to a bundled slug. The leading option maps to
/// `None`, meaning "clear the override and follow the theme preset".
pub fn slug_for_label(label: &str) -> Option<&'static str> {
    if label == THEME_WALLPAPER_LABEL {
        return None;
    }
    catalog()
        .iter()
        .find(|(candidate, _)| candidate == label)
        .map(|(_, slug)| *slug)
}

pub fn label_for_slug(slug: Option<&str>) -> String {
    let Some(slug) = slug.map(str::trim).filter(|slug| !slug.is_empty()) else {
        return THEME_WALLPAPER_LABEL.to_owned();
    };
    catalog()
        .iter()
        .find(|(_, candidate)| *candidate == slug)
        .map(|(label, _)| label.clone())
        .unwrap_or_else(|| THEME_WALLPAPER_LABEL.to_owned())
}

pub fn image(slug: &str) -> Option<Image> {
    let entry = entry(slug)?;
    let decoded = image::load_from_memory(entry.bytes).ok()?;
    let rgba = decoded.to_rgba8();
    let buffer = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
        rgba.as_raw(),
        rgba.width(),
        rgba.height(),
    );
    Some(Image::from_rgba8(buffer))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundles_default_wallpapers_for_the_theme_catalog() {
        let archive = archive();
        assert!(archive.entries.len() >= 20);
        let slugs = archive
            .entries
            .iter()
            .map(|entry| entry.slug)
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(slugs.len(), archive.entries.len());
        assert!(slugs.contains("matte-black__0-ship-at-sea"));
        assert!(entry("missing").is_none());
    }

    #[test]
    fn every_theme_preset_has_a_bundled_wallpaper() {
        assert_eq!(crate::theme_presets::PRESETS.len(), 37);
        for preset in crate::theme_presets::PRESETS {
            assert!(
                entry(preset.wallpaper).is_some(),
                "theme '{}' references missing wallpaper '{}'",
                preset.name,
                preset.wallpaper
            );
        }
    }

    #[test]
    fn decodes_the_ship_at_sea_reference_wallpaper() {
        let image = image("matte-black__0-ship-at-sea").expect("reference wallpaper decodes");
        assert_eq!(image.size().width, 1600);
        assert_eq!(image.size().height, 900);
    }

    #[test]
    fn wallpaper_labels_are_unique_and_round_trip_to_slugs() {
        let labels = labels();
        assert_eq!(
            labels.first().map(String::as_str),
            Some(THEME_WALLPAPER_LABEL)
        );
        let unique = labels.iter().collect::<std::collections::HashSet<_>>();
        assert_eq!(unique.len(), labels.len());
        assert_eq!(slug_for_label(THEME_WALLPAPER_LABEL), None);
        let label = label_for_slug(Some("matte-black__0-ship-at-sea"));
        assert_eq!(label, "Matte Black - Ship At Sea");
        assert_eq!(slug_for_label(&label), Some("matte-black__0-ship-at-sea"));
        assert_eq!(label_for_slug(Some("missing")), THEME_WALLPAPER_LABEL);
        assert_eq!(label_for_slug(None), THEME_WALLPAPER_LABEL);
        assert!(contains_slug("matte-black__0-ship-at-sea"));
        assert!(!contains_slug("missing"));
    }
}
