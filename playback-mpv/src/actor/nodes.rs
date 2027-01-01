use std::ffi::{CStr, c_char, c_int};

use crate::{
    Chapter, SubtitleTrack,
    ffi::{
        FORMAT_DOUBLE, FORMAT_FLAG, FORMAT_INT64, FORMAT_NODE_ARRAY, FORMAT_NODE_MAP,
        FORMAT_STRING, MpvNode, MpvNodeList,
    },
};

use super::{AudioTrack, MAX_MPV_NODE_LIST_ENTRIES};

pub(super) fn parse_tracks(node: &MpvNode) -> (Vec<AudioTrack>, Vec<SubtitleTrack>) {
    let Some(entries) = node_list(node, FORMAT_NODE_ARRAY) else {
        return (Vec::new(), Vec::new());
    };
    let mut audio = Vec::new();
    let mut subtitles = Vec::new();
    for entry in entries {
        let Some(map) = node_map(entry) else {
            continue;
        };
        let Some((keys, values)) = node_map_entries(map) else {
            continue;
        };

        let mut kind = None;
        let mut id = None;
        let mut title = None;
        let mut language = None;
        let mut codec = None;
        let mut selected = false;
        let mut external = false;
        let mut source_url = None;
        for (key_ptr, value) in keys.iter().zip(values.iter()) {
            if key_ptr.is_null() {
                continue;
            }
            // SAFETY: Non-null map key pointer from MPV; valid and NUL-terminated
            // for the lifetime of the property event being parsed.
            let key = unsafe { CStr::from_ptr(*key_ptr) }.to_bytes();
            match key {
                b"type" => {
                    kind = node_string_bytes(value).and_then(|value| match value {
                        b"audio" => Some(TrackKind::Audio),
                        b"sub" => Some(TrackKind::Subtitle),
                        _ => None,
                    });
                }
                b"id" => id = node_int(value).map(|id| id.to_string()),
                b"title" => title = node_string(value),
                b"lang" => language = node_string(value),
                b"codec" => codec = node_string(value),
                b"selected" => selected = node_flag(value).unwrap_or(false),
                b"external" => external = node_flag(value).unwrap_or(false),
                b"external-filename" => source_url = node_string(value),
                _ => {}
            }
        }

        let Some(id) = id else { continue };
        match kind {
            Some(TrackKind::Audio) => audio.push(AudioTrack {
                id,
                title,
                language,
                codec,
                selected,
            }),
            Some(TrackKind::Subtitle) => subtitles.push(SubtitleTrack {
                id,
                title,
                language,
                codec,
                selected,
                external,
                source_url,
            }),
            _ => {}
        }
    }
    (audio, subtitles)
}

pub(super) fn parse_chapters(node: &MpvNode) -> Vec<Chapter> {
    let Some(entries) = node_list(node, FORMAT_NODE_ARRAY) else {
        return Vec::new();
    };
    let mut chapters = Vec::with_capacity(entries.len());
    for entry in entries {
        let Some(map) = node_map(entry) else {
            continue;
        };
        let Some((keys, values)) = node_map_entries(map) else {
            continue;
        };

        let mut start = None;
        let mut title = None;
        for (key_ptr, value) in keys.iter().zip(values.iter()) {
            if key_ptr.is_null() {
                continue;
            }
            // SAFETY: Non-null map key pointer from MPV; valid and NUL-terminated
            // for the lifetime of the property event being parsed.
            let key = unsafe { CStr::from_ptr(*key_ptr) }.to_bytes();
            match key {
                b"time" => start = node_double(value),
                b"title" => title = node_string(value),
                _ => {}
            }
        }
        let Some(start) = start.filter(|value| value.is_finite() && *value >= 0.0) else {
            continue;
        };
        let index = chapters.len();
        chapters.push(Chapter {
            index,
            title: title
                .filter(|title| !title.trim().is_empty())
                .unwrap_or_else(|| format!("Chapter {}", index + 1)),
            start,
            end: start,
        });
    }
    chapters.sort_by(|left, right| left.start.total_cmp(&right.start));
    for (index, chapter) in chapters.iter_mut().enumerate() {
        chapter.index = index;
    }
    chapters
}

pub(super) fn normalize_chapter_ends(chapters: &mut [Chapter], duration: f64) {
    for index in 0..chapters.len() {
        let start = chapters[index].start;
        let end = chapters
            .get(index + 1)
            .map(|next| next.start)
            .unwrap_or(duration)
            .max(start);
        chapters[index].end = end;
    }
}

#[derive(Clone, Copy)]
enum TrackKind {
    Audio,
    Subtitle,
}

fn node_list(node: &MpvNode, expected_format: c_int) -> Option<&[MpvNode]> {
    if node.format != expected_format {
        return None;
    }
    // SAFETY: The active union member for NODE_ARRAY/NODE_MAP is `list`.
    let list = unsafe { node.value.list };
    if list.is_null() {
        return Some(&[]);
    }
    // SAFETY: MPV guarantees num non-negative and values contains num entries;
    // the bound below rejects corrupt/pathological counts before slicing.
    let list = unsafe { &*list };
    let len = usize::try_from(list.num).ok()?;
    if len > MAX_MPV_NODE_LIST_ENTRIES {
        return None;
    }
    if len == 0 {
        Some(&[])
    } else if list.values.is_null() {
        None
    } else {
        // SAFETY: Validated non-null pointer and bounded length.
        Some(unsafe { std::slice::from_raw_parts(list.values, len) })
    }
}

fn node_map(node: &MpvNode) -> Option<&MpvNodeList> {
    if node.format != FORMAT_NODE_MAP {
        return None;
    }
    // SAFETY: The active union member for NODE_MAP is `list`.
    let list = unsafe { node.value.list };
    (!list.is_null()).then(|| unsafe { &*list })
}

/// Validates an MPV node map and returns paired key/value slices bounded by
/// `MAX_MPV_NODE_LIST_ENTRIES`. Rejects null arrays and negative/huge counts
/// before constructing any slice.
fn node_map_entries(map: &MpvNodeList) -> Option<(&[*mut c_char], &[MpvNode])> {
    let len = usize::try_from(map.num).ok()?;
    if len > MAX_MPV_NODE_LIST_ENTRIES {
        return None;
    }
    if len == 0 {
        return Some((&[], &[]));
    }
    if map.values.is_null() || map.keys.is_null() {
        return None;
    }
    // SAFETY: MPV guarantees both arrays contain `num` entries; the count was
    // validated non-negative, bounded, and both pointers are non-null.
    let keys = unsafe { std::slice::from_raw_parts(map.keys, len) };
    // SAFETY: Same MPV map guarantee as `keys` above.
    let values = unsafe { std::slice::from_raw_parts(map.values, len) };
    Some((keys, values))
}

fn node_string_bytes(node: &MpvNode) -> Option<&[u8]> {
    if node.format != FORMAT_STRING {
        return None;
    }
    // SAFETY: Active union member for FORMAT_STRING is a string pointer.
    let value = unsafe { node.value.string };
    if value.is_null() {
        return None;
    }
    // SAFETY: MPV string node values are NUL-terminated for the event lifetime.
    Some(unsafe { CStr::from_ptr(value) }.to_bytes())
}

fn node_string(node: &MpvNode) -> Option<String> {
    node_string_bytes(node).map(|value| String::from_utf8_lossy(value).into_owned())
}

fn node_int(node: &MpvNode) -> Option<i64> {
    if node.format != FORMAT_INT64 {
        return None;
    }
    // SAFETY: FORMAT_INT64 guarantees the `int64` union member is initialized.
    Some(unsafe { node.value.int64 })
}

fn node_double(node: &MpvNode) -> Option<f64> {
    if node.format != FORMAT_DOUBLE {
        return None;
    }
    // SAFETY: FORMAT_DOUBLE guarantees the `double_` union member is initialized.
    Some(unsafe { node.value.double_ })
}

fn node_flag(node: &MpvNode) -> Option<bool> {
    if node.format != FORMAT_FLAG {
        return None;
    }
    // SAFETY: FORMAT_FLAG guarantees the `flag` union member is initialized.
    Some(unsafe { node.value.flag != 0 })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ffi::{FORMAT_NODE, FORMAT_NONE, MpvNodeValue};

    fn empty_node(format: c_int) -> MpvNode {
        MpvNode {
            value: MpvNodeValue { int64: 0 },
            format,
        }
    }

    #[test]
    fn malformed_node_formats_and_null_lists_are_rejected() {
        assert!(node_list(&empty_node(99), FORMAT_NODE_ARRAY).is_none());
        assert!(node_list(&empty_node(FORMAT_NODE_ARRAY), FORMAT_NODE_ARRAY).is_some());
        assert!(node_map(&empty_node(FORMAT_STRING)).is_none());

        let mut map = MpvNodeList {
            num: 1,
            values: std::ptr::null_mut(),
            keys: std::ptr::null_mut(),
        };
        assert!(node_map_entries(&map).is_none());
        map.values = std::ptr::NonNull::<MpvNode>::dangling().as_ptr();
        map.keys = std::ptr::NonNull::<*mut c_char>::dangling().as_ptr();
        map.num = -1;
        assert!(node_map_entries(&map).is_none());
        map.num = MAX_MPV_NODE_LIST_ENTRIES as c_int + 1;
        assert!(node_map_entries(&map).is_none());
        map.num = 0;
        assert!(node_map_entries(&map).is_some());
    }

    #[test]
    fn zero_entry_map_accepts_null_arrays() {
        let map = MpvNodeList {
            num: 0,
            values: std::ptr::null_mut(),
            keys: std::ptr::null_mut(),
        };
        let (keys, values) = node_map_entries(&map).expect("empty map should be valid");
        assert!(keys.is_empty());
        assert!(values.is_empty());
    }

    #[test]
    fn null_strings_and_empty_lists_are_safe() {
        let null_string = MpvNode {
            value: MpvNodeValue {
                string: std::ptr::null_mut(),
            },
            format: FORMAT_STRING,
        };
        assert_eq!(node_string(&null_string), None);

        let none_node = empty_node(FORMAT_NONE);
        assert_eq!(node_int(&none_node), None);
        assert_eq!(node_double(&none_node), None);
        assert_eq!(node_flag(&none_node), None);
        assert_eq!(node_string(&none_node), None);
        assert!(node_map(&empty_node(FORMAT_NODE)).is_none());
    }

    #[test]
    fn normalize_chapter_ends_clamps_between_neighbors() {
        let mut chapters = vec![
            Chapter {
                index: 0,
                title: "A".to_owned(),
                start: 0.0,
                end: 0.0,
            },
            Chapter {
                index: 1,
                title: "B".to_owned(),
                start: 30.0,
                end: 30.0,
            },
        ];
        normalize_chapter_ends(&mut chapters, 25.0);
        assert_eq!(chapters[0].end, 30.0);
        assert_eq!(chapters[1].end, 30.0);
        normalize_chapter_ends(&mut chapters, 90.0);
        assert_eq!(chapters[1].end, 90.0);
    }
}
