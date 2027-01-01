use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct SubtitleStats {
    pub format: String,
    pub cues: usize,
    pub bad_cues: usize,
    pub first_secs: f64,
    pub last_secs: f64,
    pub span_secs: f64,
    pub arabic_cues: usize,
}

impl SubtitleStats {
    pub(crate) fn arabic_ratio(&self) -> f32 {
        if self.cues == 0 {
            0.0
        } else {
            self.arabic_cues as f32 / self.cues as f32
        }
    }
}

pub(crate) struct InspectedSubtitle {
    pub(crate) format: String,
    pub(crate) text: String,
    pub(crate) stats: SubtitleStats,
}

pub(crate) struct AssessedSubtitle {
    pub(crate) grade: i32,
    pub(crate) format: String,
    pub(crate) bytes: Vec<u8>,
    pub(crate) stats: SubtitleStats,
}

pub(crate) fn decode_subtitle_text(bytes: &[u8]) -> Result<String, String> {
    if bytes.is_empty() {
        return Err("empty subtitle".to_owned());
    }
    if bytes.len() > 16 * 1024 * 1024 {
        return Err("subtitle exceeds 16 MiB limit".to_owned());
    }
    let text = if bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF]) {
        let encoding = if bytes.starts_with(&[0xFF, 0xFE]) {
            encoding_rs::UTF_16LE
        } else {
            encoding_rs::UTF_16BE
        };
        let (decoded, _, _) = encoding.decode(&bytes[2..]);
        decoded.into_owned()
    } else {
        let (decoded, had_errors) = encoding_rs::UTF_8.decode_without_bom_handling(bytes);
        if had_errors {
            let (fallback, _) = encoding_rs::WINDOWS_1256.decode_without_bom_handling(bytes);
            fallback.into_owned()
        } else {
            decoded.into_owned()
        }
    };
    Ok(text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned())
}

pub(crate) fn parse_timestamp(raw: &str) -> Option<f64> {
    let cleaned = raw.trim().replace(',', ".");
    let mut parts = cleaned.split(':');
    let first = parts.next()?;
    let second = parts.next()?;
    let (hours, minutes, seconds) = match parts.next() {
        Some(third) => (
            first.parse::<f64>().ok()?,
            second.parse::<f64>().ok()?,
            third.parse::<f64>().ok()?,
        ),
        None => (0.0, first.parse::<f64>().ok()?, second.parse::<f64>().ok()?),
    };
    if !hours.is_finite() || !minutes.is_finite() || !seconds.is_finite() {
        return None;
    }
    Some(hours * 3600.0 + minutes * 60.0 + seconds)
}

pub(crate) fn cue_intervals(text: &str) -> Vec<(f64, f64, String)> {
    let mut cues = Vec::new();
    let lines: Vec<&str> = text.lines().collect();
    let lower = text.to_ascii_lowercase();
    let ass = lower.contains("[events]") && lower.contains("dialogue:");
    for (index, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if ass {
            // Never slice a non-ASCII line by a fixed byte offset: a malformed
            // or unknown section can contain arbitrary UTF-8 text of length >= 9.
            let Some(prefix) = trimmed.get(..9) else {
                continue;
            };
            if !prefix.eq_ignore_ascii_case("dialogue:") {
                continue;
            }
            let payload = trimmed.get(9..).unwrap_or_default().trim_start();
            let fields: Vec<&str> = payload.splitn(10, ',').collect();
            if fields.len() < 10 {
                continue;
            }
            if let (Some(start), Some(end)) =
                (parse_timestamp(fields[1]), parse_timestamp(fields[2]))
            {
                cues.push((start, end, fields[9].to_owned()));
            }
        } else if let Some((left, right)) = trimmed.split_once("-->") {
            let right_token = right.split_whitespace().next().unwrap_or(right);
            if let (Some(start), Some(end)) = (parse_timestamp(left), parse_timestamp(right_token))
            {
                let mut body = String::new();
                for next in lines.iter().skip(index + 1).take(2) {
                    let next = next.trim();
                    if next.is_empty() {
                        break;
                    }
                    if !body.is_empty() {
                        body.push(' ');
                    }
                    body.push_str(next);
                }
                cues.push((start, end, body));
            }
        }
    }
    cues
}

pub(crate) fn inspect_subtitle_bytes(bytes: &[u8]) -> Result<InspectedSubtitle, String> {
    let text = decode_subtitle_text(bytes)?;
    let lower = text.to_ascii_lowercase();
    if text.contains('\0') || text.contains('\u{fffd}') {
        return Err("subtitle contains invalid characters".to_owned());
    }
    if lower.contains("[fonts]") || lower.contains("[graphics]") {
        return Err("subtitle embeds font or graphic attachments".to_owned());
    }
    let format = if lower.contains("[script info]") && lower.contains("[events]") {
        if lower.contains("[v4+ styles]") {
            if lower.contains("style:") {
                "ass".to_owned()
            } else {
                return Err("ASS subtitle has no styles".to_owned());
            }
        } else if lower.contains("[v4 styles]") {
            if lower.contains("style:") {
                "ssa".to_owned()
            } else {
                return Err("SSA subtitle has no styles".to_owned());
            }
        } else {
            return Err("ASS subtitle is missing styles".to_owned());
        }
    } else if lower.trim_start().starts_with("webvtt") {
        "vtt".to_owned()
    } else {
        "srt".to_owned()
    };
    let mut stats = SubtitleStats {
        format: format.clone(),
        first_secs: f64::INFINITY,
        ..SubtitleStats::default()
    };
    let tag_re = tag_regex();
    for (start, end, body) in cue_intervals(&text) {
        if !start.is_finite() || !end.is_finite() || end <= start || end > 86_400.0 {
            stats.bad_cues += 1;
            continue;
        }
        stats.cues += 1;
        stats.first_secs = stats.first_secs.min(start);
        stats.last_secs = stats.last_secs.max(end);
        stats.span_secs += (end - start).min(8.0);
        let plain = tag_re.replace_all(&body, "");
        if plain.chars().any(is_arabic_char) {
            stats.arabic_cues += 1;
        }
    }
    if stats.cues == 0 {
        return Err("subtitle has no timed cues".to_owned());
    }
    if !stats.first_secs.is_finite() {
        stats.first_secs = 0.0;
    }
    Ok(InspectedSubtitle {
        format,
        text,
        stats,
    })
}

pub(crate) fn assess_subdl_subtitle(bytes: &[u8], duration: f64) -> Option<AssessedSubtitle> {
    let inspected = inspect_subtitle_bytes(bytes).ok()?;
    let stats = &inspected.stats;
    if stats.cues < 12
        || (stats.arabic_cues as f32) < (stats.cues as f32) * 0.55
        || (stats.bad_cues as f32) > (stats.cues as f32) * 0.08
    {
        return None;
    }
    if duration > 180.0 {
        if stats.last_secs > duration + 60.0 || stats.last_secs < duration * 0.65 {
            return None;
        }
        let covered_minutes = covered_minutes(&inspected.text);
        if (covered_minutes as f64) < duration / 240.0 {
            return None;
        }
    }
    let covered_minutes = covered_minutes(&inspected.text) as f64;
    let denominator = if duration > 0.0 {
        duration
    } else {
        stats.last_secs.max(1.0)
    };
    let arabic_ratio = if stats.cues == 0 {
        0.0
    } else {
        stats.arabic_cues as f64 / stats.cues as f64
    };
    let mut grade = (covered_minutes * 900.0 / denominator).min(15.0)
        + (stats.arabic_cues as f64 / 25.0).min(8.0)
        + (arabic_ratio * 8.0).min(8.0)
        - stats.bad_cues as f64;
    if duration > 0.0 {
        grade -= ((stats.last_secs - duration).abs() / 15.0).min(15.0);
    }
    if inspected.format == "ass" || inspected.format == "ssa" {
        grade += 10.0;
    }
    Some(AssessedSubtitle {
        grade: grade.round() as i32,
        format: inspected.format,
        bytes: inspected.text.into_bytes(),
        stats: inspected.stats,
    })
}

fn covered_minutes(text: &str) -> usize {
    let mut minutes = std::collections::HashSet::new();
    for (start, end, _) in cue_intervals(text) {
        if start.is_finite() && end > start {
            let first = (start / 60.0).floor() as i64;
            let last = ((end - 0.001) / 60.0).floor() as i64;
            for minute in first..=last {
                minutes.insert(minute);
            }
        }
    }
    minutes.len()
}

pub(crate) fn subtitle_cue_marks(
    bytes: &[u8],
    start_secs: f64,
    frames: usize,
    frame_rate: f64,
) -> Vec<f64> {
    let mut marks = vec![0.0; frames];
    let Ok(inspected) = inspect_subtitle_bytes(bytes) else {
        return marks;
    };
    for (start, end, _) in cue_intervals(&inspected.text) {
        let mut first = ((start - start_secs) * frame_rate).round() as i64;
        let mut last = ((end - start_secs) * frame_rate).round() as i64;
        if last <= first {
            last = first + 1;
        }
        first = first.max(0);
        last = last.min(frames as i64);
        if last <= first {
            continue;
        }
        for mark in &mut marks[first as usize..last as usize] {
            *mark = 1.0;
        }
    }
    marks
}

pub(crate) fn is_arabic_char(character: char) -> bool {
    ('\u{0600}'..='\u{06FF}').contains(&character)
        || ('\u{0750}'..='\u{077F}').contains(&character)
        || ('\u{08A0}'..='\u{08FF}').contains(&character)
        || ('\u{FB50}'..='\u{FDFF}').contains(&character)
        || ('\u{FE70}'..='\u{FEFF}').contains(&character)
}

pub(crate) fn contains_arabic(text: &str) -> bool {
    text.chars().any(is_arabic_char)
}

fn tag_regex() -> &'static Regex {
    static TAGS: OnceLock<Regex> = OnceLock::new();
    TAGS.get_or_init(|| Regex::new(r"\{[^}]*\}|<[^>]*>").expect("valid subtitle tag regex"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_non_ascii_lines_in_ass_like_subtitles_without_panicking() {
        let bom = "\u{feff}";
        let text = format!(
            "{bom}[Script Info]\nTitle: test\n[Events]\nDialogue: 0,0:00:01.00,0:00:03.00,Default,,0,0,0,,مرحباً بالعالم\nمرحبا بالعالم\nسطر عربي طويل بلا فواصل\n"
        );
        let cues = cue_intervals(&text);
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].2, "مرحباً بالعالم");
    }

    #[test]
    fn inspects_and_assesses_arabic_srt() {
        let mut srt = String::new();
        for index in 1..=20 {
            let start = index * 10;
            srt.push_str(&format!(
                "{index}\n00:{:02}:{:02},000 --> 00:{:02}:{:02},900\nمرحبا بالعالم\n\n",
                (start / 60) % 60,
                start % 60,
                (start / 60) % 60,
                (start + 3) % 60
            ));
        }
        let bytes = srt.as_bytes();
        let inspected = inspect_subtitle_bytes(bytes).expect("valid srt");
        assert_eq!(inspected.format, "srt");
        assert_eq!(inspected.stats.cues, 20);
        assert_eq!(inspected.stats.arabic_cues, 20);
        let assessed = assess_subdl_subtitle(bytes, 120.0).expect("assessed");
        assert!(assessed.grade > 0);
    }

    #[test]
    fn decodes_windows_1256_arabic_subtitles() {
        let bytes = b"1\n00:00:01,000 --> 00:00:03,000\n\xc7\xe1\xd3\xe1\xc7\xe3\n";
        let text = decode_subtitle_text(bytes).expect("decoded");
        assert!(text.contains("السلام"));
    }

    #[test]
    fn builds_cue_marks_at_fifty_hertz() {
        let srt = b"1\n00:00:01,000 --> 00:00:02,000\nHello\n";
        let marks = subtitle_cue_marks(srt, 0.0, 150, 50.0);
        assert_eq!(marks[50], 1.0);
        assert_eq!(marks[99], 1.0);
        assert_eq!(marks[100], 0.0);
    }
}
