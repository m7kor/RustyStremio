use playback_mpv::HdrMode;

pub(crate) fn hdr_mode_index(mode: HdrMode) -> i32 {
    match mode {
        HdrMode::Auto => 0,
        HdrMode::Passthrough => 1,
        HdrMode::ToneMap => 2,
        HdrMode::Disabled => 3,
    }
}

pub(crate) fn format_discord_time(seconds: i64) -> String {
    let hours = seconds / 3600;
    let minutes = (seconds / 60) % 60;
    let remaining_seconds = seconds % 60;
    if hours > 0 {
        format!("{:02}:{:02}:{:02}", hours, minutes, remaining_seconds)
    } else {
        format!("{:02}:{:02}", minutes, remaining_seconds)
    }
}

pub(crate) fn format_time(seconds: f64) -> String {
    let total = seconds.round().max(0.0) as u64;
    let hours = total / 3_600;
    let minutes = (total % 3_600) / 60;
    let seconds = total % 60;
    if hours > 0 {
        format!("{hours:02}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes:02}:{seconds:02}")
    }
}

pub(crate) fn track_label<'a>(
    title: &'a Option<String>,
    language: &'a Option<String>,
    codec: &'a Option<String>,
) -> &'a str {
    title
        .as_deref()
        .or(language.as_deref())
        .or(codec.as_deref())
        .unwrap_or("Unknown track")
}

/// stremio-web treats a subtitle label as usable only when it is non-empty and
/// is not a URL (`hasValidLabel`), otherwise it shows the language name.
pub(crate) fn subtitle_track_label(track: &playback_mpv::SubtitleTrack) -> String {
    track
        .title
        .as_deref()
        .map(str::trim)
        .filter(|title| {
            !title.is_empty() && !title.starts_with("http://") && !title.starts_with("https://")
        })
        .map_or_else(
            || language_label(track.language.as_deref()),
            ToOwned::to_owned,
        )
}

pub(crate) fn language_label(language: Option<&str>) -> String {
    let raw = language.map(str::trim).filter(|value| !value.is_empty());
    let Some(raw) = raw else {
        return "Unknown".to_owned();
    };
    let normalized = raw
        .split(['-', '_'])
        .next()
        .unwrap_or(raw)
        .to_ascii_lowercase();
    match normalized.as_str() {
        "ar" | "ara" => "Arabic",
        "bg" | "bul" => "Bulgarian",
        "cs" | "ces" | "cze" => "Czech",
        "da" | "dan" => "Danish",
        "de" | "deu" | "ger" => "German",
        "el" | "ell" | "gre" => "Greek",
        "en" | "eng" => "English",
        "es" | "spa" => "Spanish",
        "et" | "est" => "Estonian",
        "fa" | "fas" | "per" => "Persian",
        "fi" | "fin" => "Finnish",
        "fr" | "fra" | "fre" => "French",
        "he" | "heb" => "Hebrew",
        "hi" | "hin" => "Hindi",
        "hr" | "hrv" => "Croatian",
        "hu" | "hun" => "Hungarian",
        "id" | "ind" => "Indonesian",
        "it" | "ita" => "Italian",
        "ja" | "jpn" => "Japanese",
        "ko" | "kor" => "Korean",
        "lt" | "lit" => "Lithuanian",
        "lv" | "lav" => "Latvian",
        "nl" | "nld" | "dut" => "Dutch",
        "no" | "nor" => "Norwegian",
        "pl" | "pol" => "Polish",
        "pt" | "por" => "Portuguese",
        "ro" | "ron" | "rum" => "Romanian",
        "ru" | "rus" => "Russian",
        "sk" | "slk" | "slo" => "Slovak",
        "sl" | "slv" => "Slovenian",
        "sr" | "srp" => "Serbian",
        "sv" | "swe" => "Swedish",
        "th" | "tha" => "Thai",
        "tr" | "tur" => "Turkish",
        "uk" | "ukr" => "Ukrainian",
        "vi" | "vie" => "Vietnamese",
        "zh" | "zho" | "chi" => "Chinese",
        "und" | "unknown" => "Unknown",
        "other" => "Other",
        _ if raw.chars().count() > 3 => raw,
        _ => return raw.to_ascii_uppercase(),
    }
    .to_owned()
}

pub(crate) fn expand_language_code(code: &str) -> String {
    let code_lower = code.to_lowercase();
    match code_lower.as_str() {
        "eng" | "en" | "english" => "eng,en,english".to_string(),
        "ara" | "ar" | "arabic" => "ara,ar,arabic".to_string(),
        "fre" | "fra" | "fr" | "french" => "fre,fra,fr,french".to_string(),
        "ger" | "deu" | "de" | "german" => "ger,deu,de,german".to_string(),
        "spa" | "es" | "spanish" => "spa,es,spanish".to_string(),
        "ita" | "it" | "italian" => "ita,it,italian".to_string(),
        "por" | "pt" | "portuguese" => "por,pt,portuguese".to_string(),
        "rus" | "ru" | "russian" => "rus,ru,russian".to_string(),
        "zho" | "chi" | "zh" | "chinese" => "zho,chi,zh,chinese".to_string(),
        "tur" | "tr" | "turkish" => "tur,tr,turkish".to_string(),
        "fas" | "per" | "fa" | "persian" | "farsi" => "fas,per,fa,persian,farsi".to_string(),
        "pol" | "pl" | "polish" => "pol,pl,polish".to_string(),
        "nld" | "dut" | "nl" | "dutch" => "nld,dut,nl,dutch".to_string(),
        "ces" | "cze" | "cs" | "czech" => "ces,cze,cs,czech".to_string(),
        "heb" | "he" | "hebrew" => "heb,he,hebrew".to_string(),
        "hin" | "hi" | "hindi" => "hin,hi,hindi".to_string(),
        "mal" | "ml" | "malayalam" => "mal,ml,malayalam".to_string(),
        "tam" | "ta" | "tamil" => "tam,ta,tamil".to_string(),
        "tel" | "te" | "telugu" => "tel,te,telugu".to_string(),
        "jpn" | "ja" | "japanese" => "jpn,ja,japanese".to_string(),
        "kor" | "ko" | "korean" => "kor,ko,korean".to_string(),
        other => {
            if other.len() == 3
                && let Some(short) = other.get(..2)
            {
                format!("{other},{short}")
            } else {
                other.to_string()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expand_language_code_supports_arabic_and_common_pairs() {
        assert_eq!(expand_language_code("ar"), "ara,ar,arabic");
        assert_eq!(expand_language_code("ara"), "ara,ar,arabic");
        assert_eq!(expand_language_code("tr"), "tur,tr,turkish");
        assert_eq!(expand_language_code("fa"), "fas,per,fa,persian,farsi");
    }

    #[test]
    fn formats_timestamps_consistently() {
        assert_eq!(format_time(0.0), "00:00");
        assert_eq!(format_time(125.0), "02:05");
        assert_eq!(format_time(3661.0), "01:01:01");
        assert_eq!(format_discord_time(75), "01:15");
        assert_eq!(format_discord_time(3600), "01:00:00");
    }
}
