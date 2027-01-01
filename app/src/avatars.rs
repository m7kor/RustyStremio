//! Curated profile avatar catalog bundled from Selene's `theme/Avatars` plus
//! user-supplied bonus avatars. The gallery is intentionally trimmed to a
//! small hand-picked selection (34 avatars) to keep the picker fast and tidy.
//!
//! The JPEG files are packed into one archive at build time so the installed
//! and portable editions stay self-contained (no loose asset directory to lose
//! or overwrite). Images are decoded lazily and downscaled to the size the UI
//! actually needs; the full set of 512px gamerpics is never decoded at once.

use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
};

use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

const ARCHIVE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/avatars.bin"));
const MAGIC: &[u8; 8] = b"SNAVAT01";
pub const DEFAULT_AVATAR_KEY: &str = "00016-00008";
pub const THUMBNAIL_SIZE: u32 = 80;
const IMAGE_CACHE_MAX_ENTRIES: usize = 48;
const IMAGE_CACHE_MAX_BYTES: usize = 8 * 1024 * 1024;

struct CachedAvatar {
    buffer: SharedPixelBuffer<Rgba8Pixel>,
    bytes: usize,
    last_used: u64,
}

#[derive(Default)]
struct AvatarImageCache {
    entries: HashMap<(String, u32), CachedAvatar>,
    total_bytes: usize,
    clock: u64,
}

impl AvatarImageCache {
    fn get(&mut self, key: &str, size: u32) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
        let cache_key = (key.to_owned(), size);
        self.clock = self.clock.wrapping_add(1);
        let clock = self.clock;
        let entry = self.entries.get_mut(&cache_key)?;
        entry.last_used = clock;
        Some(entry.buffer.clone())
    }

    fn insert(&mut self, key: &str, size: u32, buffer: &SharedPixelBuffer<Rgba8Pixel>) {
        let bytes = image_buffer_bytes(buffer);
        let cache_key = (key.to_owned(), size);
        self.clock = self.clock.wrapping_add(1);
        let last_used = self.clock;
        if let Some(previous) = self.entries.insert(
            cache_key,
            CachedAvatar {
                buffer: buffer.clone(),
                bytes,
                last_used,
            },
        ) {
            self.total_bytes = self.total_bytes.saturating_sub(previous.bytes);
        }
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        while !avatar_cache_within_limits(self.entries.len(), self.total_bytes) {
            let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            if let Some(removed) = self.entries.remove(&oldest_key) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
            }
        }
    }
}

fn avatar_image_cache() -> &'static Mutex<AvatarImageCache> {
    static CACHE: OnceLock<Mutex<AvatarImageCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(AvatarImageCache::default()))
}

fn image_buffer_bytes(buffer: &SharedPixelBuffer<Rgba8Pixel>) -> usize {
    usize::try_from(buffer.width())
        .unwrap_or(usize::MAX)
        .saturating_mul(usize::try_from(buffer.height()).unwrap_or(usize::MAX))
        .saturating_mul(4)
}

fn avatar_cache_within_limits(entries: usize, total_bytes: usize) -> bool {
    entries <= IMAGE_CACHE_MAX_ENTRIES && total_bytes <= IMAGE_CACHE_MAX_BYTES
}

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

/// Decodes a square image for `key` at `size` pixels on demand. Recently used
/// buffers are cached in a small bounded LRU so profile lists and active-profile
/// projections do not repeatedly decode and Lanczos-resize the same JPEG.
pub fn image(key: &str, size: u32) -> Option<Image> {
    let entry = entry(key)?;
    let size = size.clamp(16, 512);
    if let Some(buffer) = avatar_image_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(key, size)
    {
        return Some(Image::from_rgba8(buffer));
    }
    let buffer = decode_entry(entry, size)?;
    avatar_image_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(key, size, &buffer);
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

    #[test]
    fn decoded_avatar_cache_stays_within_its_limits() {
        assert!(avatar_cache_within_limits(
            IMAGE_CACHE_MAX_ENTRIES,
            IMAGE_CACHE_MAX_BYTES
        ));
        assert!(!avatar_cache_within_limits(IMAGE_CACHE_MAX_ENTRIES + 1, 0));
        assert!(!avatar_cache_within_limits(1, IMAGE_CACHE_MAX_BYTES + 1));
        let _ = image(DEFAULT_AVATAR_KEY, 128).expect("avatar image");
        let cache = avatar_image_cache()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(avatar_cache_within_limits(
            cache.entries.len(),
            cache.total_bytes
        ));
    }
}
