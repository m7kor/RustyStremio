use std::{
    ffi::CStr,
    sync::Arc,
    time::{Duration, Instant},
};

use crate::{
    PlaybackEvent, PlaybackState,
    ffi::{FORMAT_STRING, MpvClient, MpvEvent, MpvEventProperty},
};

use super::properties::property_string;

const SILENCE_DETECT_LABEL: &str = "stremio_silencedetect";
const SILENCE_BLACKOUT_LABEL: &str = "stremio_blackout";
const SILENCE_SKIP_MIN_OFFSET_SECS: f64 = 1.0;
const SILENCE_SKIP_TIMEOUT: Duration = Duration::from_secs(20);
const SILENCE_SKIP_SPEED: f64 = 100.0;

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) enum SilenceSkipState {
    #[default]
    Idle,
    Scanning {
        start_pos: f64,
        saved_mute: bool,
        saved_speed: f64,
        deadline: Instant,
        min_skip_target: f64,
    },
}

pub(super) fn blackout_filter(width: Option<i64>, height: Option<i64>) -> String {
    if let (Some(w), Some(h)) = (width, height)
        && w > 0
        && h > 0
    {
        format!("@{SILENCE_BLACKOUT_LABEL}:lavfi=[nullsink,color=c=black:s={w}x{h}]")
    } else {
        format!("@{SILENCE_BLACKOUT_LABEL}:lavfi=[drawbox=c=black:t=fill]")
    }
}

pub(super) fn validate_silence_target(
    target: f64,
    min_skip_target: f64,
    duration: f64,
) -> Option<f64> {
    if !target.is_finite() || target < min_skip_target {
        return None;
    }
    if duration > 0.0 && target > duration + 1.0 {
        return None;
    }
    Some(target)
}

pub(super) fn check_silence_metadata_event(
    event: &MpvEvent,
    silence_skip: &SilenceSkipState,
    duration: f64,
) -> Option<f64> {
    let SilenceSkipState::Scanning {
        min_skip_target, ..
    } = *silence_skip
    else {
        return None;
    };
    if event.data.is_null() {
        return None;
    }
    // SAFETY: EVENT_PROPERTY_CHANGE data is MpvEventProperty for this event lifetime.
    let property = unsafe { &*(event.data as *const MpvEventProperty) };
    if property.name.is_null() || property.format != FORMAT_STRING {
        return None;
    }
    // SAFETY: MPV property names are NUL-terminated strings.
    let name = unsafe { CStr::from_ptr(property.name) }.to_bytes();
    let expected = format!("af-metadata/{SILENCE_DETECT_LABEL}");
    if name != expected.as_bytes() {
        return None;
    }
    let raw = property_string(property)?;
    let silence_end = parse_silence_end(&raw)?;
    validate_silence_target(silence_end, min_skip_target, duration)
}

/// Parses `lavfi.silence_end` strictly from MPV's `af-metadata/<label>` string.
/// Ignores `silence_start`, empty objects, and invalid numbers.
pub(super) fn parse_silence_end(metadata: &str) -> Option<f64> {
    let key = "\"lavfi.silence_end\"";
    if let Some(pos) = metadata.find(key) {
        let rest = metadata[pos + key.len()..].trim_start();
        let rest = rest.strip_prefix(':')?.trim_start();
        let rest = rest.strip_prefix('"').unwrap_or(rest);
        let num_end = rest
            .find(|ch: char| !(ch.is_ascii_digit() || ch == '.' || ch == '-'))
            .unwrap_or(rest.len());
        let value = rest[..num_end].parse::<f64>().ok()?;
        return (value.is_finite() && value >= 0.0).then_some(value);
    }
    None
}

pub(super) fn restore_silence_skip(
    client: &MpvClient,
    silence_skip: &mut SilenceSkipState,
    seek_to: Option<f64>,
    message: Option<String>,
    sink: &Arc<dyn Fn(PlaybackEvent) + Send + Sync>,
) {
    let prev = std::mem::take(silence_skip);
    let SilenceSkipState::Scanning {
        saved_mute,
        saved_speed,
        ..
    } = prev
    else {
        return;
    };
    let _ = client.command(&["af", "remove", &format!("@{SILENCE_DETECT_LABEL}")]);
    let _ = client.command(&["vf", "remove", &format!("@{SILENCE_BLACKOUT_LABEL}")]);
    let _ = client.set_flag("mute", saved_mute);
    let _ = client.set_double("speed", saved_speed.clamp(0.25, 4.0));
    if let Some(target) = seek_to.filter(|value| value.is_finite() && *value >= 0.0) {
        let _ = client.command(&["seek", &target.to_string(), "absolute+exact"]);
    }
    sink(PlaybackEvent::SilenceSkipChanged {
        active: false,
        message,
    });
}

pub(super) fn start_silence_skip(
    client: &MpvClient,
    state: &PlaybackState,
    silence_skip: &mut SilenceSkipState,
    threshold_db: i32,
    min_duration_secs: f64,
    sink: &Arc<dyn Fn(PlaybackEvent) + Send + Sync>,
) {
    if !state.loaded {
        return;
    }
    let threshold = threshold_db.clamp(-80, -5);
    let min_dur = if min_duration_secs.is_finite() {
        min_duration_secs.clamp(0.1, 5.0)
    } else {
        0.5
    };
    let start_pos = state.time.max(0.0);
    let saved_mute = state.muted;
    let saved_speed = state.speed.clamp(0.25, 4.0);
    let af_entry =
        format!("@{SILENCE_DETECT_LABEL}:lavfi=[silencedetect=noise={threshold}dB:d={min_dur:.2}]");
    let width = client
        .get_string("width")
        .ok()
        .and_then(|s| s.parse::<i64>().ok());
    let height = client
        .get_string("height")
        .ok()
        .and_then(|s| s.parse::<i64>().ok());
    let vf_entry = blackout_filter(width, height);

    let _ = client.command(&["af", "remove", &format!("@{SILENCE_DETECT_LABEL}")]);
    let _ = client.command(&["vf", "remove", &format!("@{SILENCE_BLACKOUT_LABEL}")]);
    if client.command(&["af", "add", &af_entry]).is_err() {
        sink(PlaybackEvent::SilenceSkipChanged {
            active: false,
            message: Some("Could not start silence detector".to_owned()),
        });
        return;
    }
    if client.command(&["vf", "add", &vf_entry]).is_err() {
        let _ = client.command(&["af", "remove", &format!("@{SILENCE_DETECT_LABEL}")]);
        sink(PlaybackEvent::SilenceSkipChanged {
            active: false,
            message: Some("Could not start blackout filter".to_owned()),
        });
        return;
    }
    let _ = client.set_flag("pause", false);
    let _ = client.set_flag("mute", true);
    let _ = client.set_double("speed", SILENCE_SKIP_SPEED);
    *silence_skip = SilenceSkipState::Scanning {
        start_pos,
        saved_mute,
        saved_speed,
        deadline: Instant::now() + SILENCE_SKIP_TIMEOUT,
        min_skip_target: start_pos + SILENCE_SKIP_MIN_OFFSET_SECS,
    };
    sink(PlaybackEvent::SilenceSkipChanged {
        active: true,
        message: Some("Skipping to silence… press Tab to cancel".to_owned()),
    });
}
