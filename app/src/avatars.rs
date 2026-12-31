//! Curated profile avatar catalog bundled from Selene's `theme/Avatars` plus
//! user-supplied bonus avatars. The gallery is intentionally trimmed to a
//! small hand-picked selection (34 avatars) to keep the picker fast and tidy.
//!
//! The JPEG files are packed into one archive at build time so the installed
//! and portable editions stay self-contained (no loose asset directory to lose
//! or overwrite). Images are decoded lazily and downscaled to the size the UI
//! actually needs; the full set of 512px gamerpics is never decoded at once.

use std::sync::OnceLock;

use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

const ARCHIVE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/avatars.bin"));
const MAGIC: &[u8; 8] = b"SNAVAT01";
pub const DEFAULT_AVATAR_KEY: &str = "00016-00008";
pub const THUMBNAIL_SIZE: u32 = 80;

#[derive(Clone, Copy)]
struct AvatarEntry {
    key: &'static str,
    bytes: &'static [u8],
}

struct AvatarArchive {
    entries: Vec<AvatarEntry>,
}

fn archive() -> &'static AvatarArchive {
    static ARCHIVE_DATA: OnceLock<AvatarArchive> = OnceLock::new();
    ARCHIVE_DATA.get_or_init(|| {
        parse_archive(ARCHIVE).unwrap_or_else(|error| {
            tracing::error!(%error, "bundled avatar archive is invalid");
            AvatarArchive {
                entries: Vec::new(),
            }
        })
    })
}

fn parse_archive(bytes: &'static [u8]) -> Result<AvatarArchive, &'static str> {
    if bytes.len() < 12 || &bytes[..8] != MAGIC {
        return Err("bad avatar archive header");
    }
    let count = u32::from_le_bytes(bytes[8..12].try_into().map_err(|_| "bad count")?) as usize;
    let mut offset = 12usize;
    let mut entries = Vec::with_capacity(count);
    for _ in 0..count {
        let key_len = read_u16(bytes, &mut offset)? as usize;
        let key_bytes = read_slice(bytes, &mut offset, key_len)?;
        let key = std::str::from_utf8(key_bytes).map_err(|_| "avatar key is not UTF-8")?;
        let data_len = read_u32(bytes, &mut offset)? as usize;
        let data = read_slice(bytes, &mut offset, data_len)?;
        entries.push(AvatarEntry { key, bytes: data });
    }
    Ok(AvatarArchive { entries })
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
        .ok_or("avatar archive offset overflow")?;
    if end > bytes.len() {
        return Err("avatar archive entry exceeds payload");
    }
    let slice = &bytes[*offset..end];
    *offset = end;
    Ok(slice)
}

fn entry(key: &str) -> Option<AvatarEntry> {
    archive()
        .entries
        .iter()
        .copied()
        .find(|entry| entry.key == key)
}

#[cfg(test)]
pub fn all_keys() -> Vec<&'static str> {
    archive().entries.iter().map(|entry| entry.key).collect()
}

pub fn is_valid_key(key: &str) -> bool {
    entry(key).is_some()
}

pub fn normalized_key(key: Option<&str>) -> Option<&str> {
    let key = key?;
    is_valid_key(key).then_some(key)
}

fn decode_entry(entry: AvatarEntry, size: u32) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    let decoded = image::load_from_memory(entry.bytes).ok()?;
    let rgba = decoded.to_rgba8();
    let size = size.clamp(16, 512);
    let resized = if rgba.width() != size || rgba.height() != size {
        image::imageops::resize(&rgba, size, size, image::imageops::FilterType::Lanczos3)
    } else {
        rgba
    };
    Some(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
        resized.as_raw(),
        resized.width(),
        resized.height(),
    ))
}

/// Decodes a square image for `key` at `size` pixels on demand. The result is
/// owned by the Slint image/model referencing it; no unbounded global cache is
/// kept, so memory stays proportional to the profiles actually on screen.
pub fn image(key: &str, size: u32) -> Option<Image> {
    let entry = entry(key)?;
    let buffer = decode_entry(entry, size)?;
    Some(Image::from_rgba8(buffer))
}

/// Decoded thumbnail buffers for every bundled avatar, built once on first use.
/// The caller can move this work to a blocking thread and then construct Slint
/// images on the event loop.
pub fn thumbnail_buffers() -> &'static [(String, SharedPixelBuffer<Rgba8Pixel>)] {
    static THUMBNAILS: OnceLock<Vec<(String, SharedPixelBuffer<Rgba8Pixel>)>> = OnceLock::new();
    THUMBNAILS.get_or_init(|| {
        archive()
            .entries
            .iter()
            .filter_map(|entry| {
                decode_entry(*entry, THUMBNAIL_SIZE).map(|buffer| (entry.key.to_owned(), buffer))
            })
            .collect()
    })
}

pub fn image_from_buffer(buffer: &SharedPixelBuffer<Rgba8Pixel>) -> Image {
    Image::from_rgba8(buffer.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archives_the_curated_avatar_set_with_unique_keys() {
        let keys = all_keys();
        assert_eq!(keys.len(), 34);
        let unique = keys
            .iter()
            .copied()
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(unique.len(), keys.len());
        assert!(is_valid_key(DEFAULT_AVATAR_KEY));
        assert!(!is_valid_key("99999-99999"));
        assert!(!is_valid_key("../escape"));
    }

    #[test]
    fn decodes_a_thumbnail_from_the_bundled_archive() {
        let buffer = decode_entry(
            entry(DEFAULT_AVATAR_KEY).expect("default avatar"),
            THUMBNAIL_SIZE,
        )
        .expect("jpeg should decode");
        assert_eq!(buffer.width(), THUMBNAIL_SIZE);
        assert_eq!(buffer.height(), THUMBNAIL_SIZE);
        assert_eq!(
            buffer.as_bytes().len(),
            (THUMBNAIL_SIZE * THUMBNAIL_SIZE * 4) as usize
        );
    }

    #[test]
    fn decodes_display_images_at_the_requested_size() {
        let first = image(DEFAULT_AVATAR_KEY, 128).expect("avatar image");
        let second = image(DEFAULT_AVATAR_KEY, 128).expect("avatar image again");
        assert_eq!(first.size(), second.size());
        assert_eq!(first.size().width, 128);
        assert!(image("missing", 128).is_none());
    }
}
