use std::ffi::{CStr, c_char, c_int};

use crate::{
    PlaybackState,
    ffi::{
        FORMAT_DOUBLE, FORMAT_FLAG, FORMAT_INT64, FORMAT_NODE, FORMAT_NONE, FORMAT_STRING,
        MpvEvent, MpvEventProperty, MpvNode,
    },
};

use super::nodes::{normalize_chapter_ends, parse_chapters, parse_tracks};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum PropertyUpdate {
    StateOnly,
    Timing,
    Chapters,
    Hdr,
}

pub(super) fn update_property(event: &MpvEvent, state: &mut PlaybackState) -> PropertyUpdate {
    if event.data.is_null() {
        return PropertyUpdate::StateOnly;
    }
    // SAFETY: PROPERTY_CHANGE data has this layout for the event lifetime.
    let property = unsafe { &*(event.data as *const MpvEventProperty) };
    if property.name.is_null() || property.format == FORMAT_NONE {
        return PropertyUpdate::StateOnly;
    }
    // SAFETY: MPV property names are null-terminated strings.
    let name = unsafe { CStr::from_ptr(property.name) }.to_string_lossy();
    match name.as_ref() {
        "pause" => state.paused = property_flag(property).unwrap_or(state.paused),
        "time-pos" => {
            state.time = property_double(property).unwrap_or(state.time).max(0.0);
            return PropertyUpdate::Timing;
        }
        "duration" => {
            state.duration = property_double(property).unwrap_or(state.duration).max(0.0);
            if !state.chapters.is_empty() {
                let mut chapters = state.chapters.to_vec();
                normalize_chapter_ends(&mut chapters, state.duration);
                state.chapters = chapters.into();
                return PropertyUpdate::Chapters;
            }
        }
        "demuxer-cache-time" => {
            state.buffered_until = property_double(property)
                .unwrap_or(state.buffered_until)
                .max(0.0);
            return PropertyUpdate::Timing;
        }
        "paused-for-cache" => state.buffering = property_flag(property).unwrap_or(state.buffering),
        "seeking" => state.seeking = property_flag(property).unwrap_or(state.seeking),
        "volume" => {
            state.volume =
                (property_double(property).unwrap_or(state.volume * 100.0) / 100.0).clamp(0.0, 2.0)
        }
        "mute" => state.muted = property_flag(property).unwrap_or(state.muted),
        "speed" => state.speed = property_double(property).unwrap_or(state.speed),
        "aid" => state.active_audio_track = property_track_id(property),
        "sid" => state.active_subtitle_track = property_track_id(property),
        "secondary-sid" => state.active_secondary_subtitle_track = property_track_id(property),
        "filename" => state.filename = property_string(property),
        "file-size" => {
            state.file_size = property_int64(property).and_then(|size| u64::try_from(size).ok())
        }
        "file-format" => state.file_format = property_string(property),
        "video-format" => state.video_format = property_string(property),
        "audio-codec-name" => state.audio_format = property_string(property),
        "hwdec-current" => state.hardware_decoder = property_string(property),
        "cache-buffering-state" => {
            state.cache_buffering_percent = property_int64(property)
                .map(|percent| percent as f64)
                .unwrap_or(state.cache_buffering_percent)
                .clamp(0.0, 100.0)
        }
        "chapter-list" => {
            if let Some(node) = property_node(property) {
                let mut chapters = parse_chapters(node);
                normalize_chapter_ends(&mut chapters, state.duration);
                state.chapters = chapters.into();
                return PropertyUpdate::Chapters;
            }
        }
        "video-params/primaries" => {
            state.video_primaries = property_string(property);
            update_hdr_content(state);
            return PropertyUpdate::Hdr;
        }
        "video-params/gamma" => {
            state.video_transfer = property_string(property);
            update_hdr_content(state);
            return PropertyUpdate::Hdr;
        }
        "track-list" => {
            if let Some(node) = property_node(property) {
                let (audio, subtitles) = parse_tracks(node);
                state.audio_tracks = audio.into();
                state.subtitle_tracks = subtitles.into();
            }
        }
        "sub-text" => state.subtitle_text = property_string(property).unwrap_or_default(),
        _ => {}
    }
    PropertyUpdate::StateOnly
}

fn property_track_id(property: &MpvEventProperty) -> Option<String> {
    property_string(property).filter(|value| value != "no" && value != "auto")
}

fn update_hdr_content(state: &mut PlaybackState) {
    let wide_primaries = state.video_primaries.as_deref().is_some_and(|value| {
        value.eq_ignore_ascii_case("bt.2020") || value.eq_ignore_ascii_case("bt.2020-ncl")
    });
    let hdr_transfer = state.video_transfer.as_deref().is_some_and(|value| {
        value.eq_ignore_ascii_case("pq")
            || value.eq_ignore_ascii_case("smpte2084")
            || value.eq_ignore_ascii_case("hlg")
            || value.eq_ignore_ascii_case("arib-std-b67")
    });
    state.hdr_content = wide_primaries && hdr_transfer;
}

fn property_flag(property: &MpvEventProperty) -> Option<bool> {
    if property.format != FORMAT_FLAG || property.data.is_null() {
        return None;
    }
    // SAFETY: FORMAT_FLAG data points to a C int for this event lifetime.
    Some(unsafe { *(property.data as *const c_int) } != 0)
}

fn property_double(property: &MpvEventProperty) -> Option<f64> {
    if property.format != FORMAT_DOUBLE || property.data.is_null() {
        return None;
    }
    // SAFETY: FORMAT_DOUBLE data points to a double for this event lifetime.
    Some(unsafe { *(property.data as *const f64) })
}

fn property_int64(property: &MpvEventProperty) -> Option<i64> {
    if property.format != FORMAT_INT64 || property.data.is_null() {
        return None;
    }
    // SAFETY: FORMAT_INT64 data points to int64_t for this event lifetime.
    Some(unsafe { *(property.data as *const i64) })
}

pub(super) fn property_string(property: &MpvEventProperty) -> Option<String> {
    if property.format != FORMAT_STRING || property.data.is_null() {
        return None;
    }
    // SAFETY: FORMAT_STRING event data points to a char pointer.
    let value = unsafe { *(property.data as *const *const c_char) };
    if value.is_null() {
        None
    } else {
        // SAFETY: MPV provides a null-terminated string for the event lifetime.
        Some(
            unsafe { CStr::from_ptr(value) }
                .to_string_lossy()
                .into_owned(),
        )
    }
}

fn property_node(property: &MpvEventProperty) -> Option<&MpvNode> {
    if property.format != FORMAT_NODE || property.data.is_null() {
        None
    } else {
        // SAFETY: FORMAT_NODE data points to an mpv_node for the event lifetime.
        Some(unsafe { &*(property.data as *const MpvNode) })
    }
}
