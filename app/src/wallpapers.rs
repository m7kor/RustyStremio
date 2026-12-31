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
}
