use std::process::Stdio;
use std::time::Duration;

use tokio::io::AsyncReadExt;

use super::formats::subtitle_cue_marks;
use crate::subtitle_sync::{SyncEstimate, read_subtitle_source};

const SAMPLE_RATE: f64 = 16_000.0;
const FRAME_RATE: f64 = 50.0;
const FRAMES: usize = 6_000;
const MAX_PCM_BYTES: usize = 16_000 * 2 * 110;
const MAX_LAG_FRAMES: i32 = 500;
const AUDIO_WINDOW_SECS: &str = "110";

pub(crate) async fn voice_sync_offset(
    media_url: &str,
    target_source: &str,
    start_secs: f64,
) -> Result<SyncEstimate, String> {
    let media_url = normalized_media_source(media_url)?;
    let bytes = read_subtitle_source(target_source).await?;
    let marks = subtitle_cue_marks(&bytes, start_secs, FRAMES, FRAME_RATE);
    if marks.iter().filter(|mark| **mark > 0.5).count() < 45 {
        return Err("Not enough subtitle dialogue to analyze".to_owned());
    }
    let speech = extract_speech_marks(&media_url, start_secs).await?;
    align_marks(&marks, &speech, true)
        .map(|estimate| SyncEstimate {
            offset_ms: estimate.offset_ms.clamp(-10_000, 10_000),
            matched_cues: estimate.matched_cues,
            confidence: estimate.confidence,
        })
        .ok_or_else(|| "Voice sync could not find a reliable alignment".to_owned())
}

fn normalized_media_source(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("No media source is available for voice sync".to_owned());
    }
    // Check native file paths before URL parsing: on Windows `C:\...` parses
    // as a URL with scheme "c".
    if std::path::Path::new(trimmed).is_file() {
        return Ok(trimmed.to_owned());
    }
    if let Ok(parsed) = url::Url::parse(trimmed) {
        match parsed.scheme() {
            "file" => {
                let path = parsed
                    .to_file_path()
                    .map_err(|()| "Invalid local media path".to_owned())?;
                if path.is_file() {
                    return Ok(path.to_string_lossy().into_owned());
                }
                return Err("Local playback file is not accessible".to_owned());
            }
            "http" | "https" => {
                let host = parsed.host_str().unwrap_or_default();
                let loopback = host.eq_ignore_ascii_case("localhost")
                    || host
                        .trim_matches(['[', ']'])
                        .parse::<std::net::IpAddr>()
                        .is_ok_and(|address| address.is_loopback());
                if !loopback {
                    return Err(
                        "Voice sync only reads local or loopback playback sources".to_owned()
                    );
                }
                return Ok(trimmed.to_owned());
            }
            _ if trimmed.len() >= 2 && trimmed.as_bytes()[1] == b':' => {
                return Err("Local playback file is not accessible".to_owned());
            }
            _ => return Err("Unsupported media source scheme".to_owned()),
        }
    }
    Err("Playback source is not an accessible local file or loopback stream".to_owned())
}

async fn extract_speech_marks(media_url: &str, start_secs: f64) -> Result<Vec<f64>, String> {
    let ffmpeg = crate::subtitle_sync::find_ffmpeg_executable()
        .ok_or_else(|| "ffmpeg is not available for voice sync".to_owned())?;
    let is_remote = media_url.starts_with("http://") || media_url.starts_with("https://");
    let mut command = tokio::process::Command::new(ffmpeg);
    command.arg("-nostdin").arg("-loglevel").arg("error");
    if is_remote {
        command
            .arg("-protocol_whitelist")
            .arg("http,tcp,tls,crypto")
            .arg("-rw_timeout")
            .arg("6000000");
    }
    let start = start_secs.max(0.0);
    if start > 0.5 {
        command.arg("-ss").arg(format!("{start:.3}"));
    }
    if is_remote && let Some(token) = core_env::embedded_server_token_for(media_url) {
        command
            .arg("-headers")
            .arg(format!("x-stremio-token: {token}\r\n"));
    }
    command
        .arg("-t")
        .arg(AUDIO_WINDOW_SECS)
        .arg("-i")
        .arg(media_url)
        .arg("-vn")
        .arg("-map")
        .arg("0:a:0")
        .arg("-ac")
        .arg("1")
        .arg("-ar")
        .arg("16000")
        .arg("-f")
        .arg("s16le")
        .arg("pipe:1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let mut child = command
        .spawn()
        .map_err(|error| format!("failed to start ffmpeg for voice sync: {error}"))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| "ffmpeg audio pipe unavailable".to_owned())?;
    let pcm = tokio::time::timeout(Duration::from_secs(26), async {
        let mut buffer = Vec::new();
        let mut chunk = [0_u8; 32 * 1024];
        loop {
            let read = stdout
                .read(&mut chunk)
                .await
                .map_err(|error| error.to_string())?;
            if read == 0 {
                break;
            }
            if buffer.len().saturating_add(read) > MAX_PCM_BYTES {
                return Err("Audio sample exceeded the analysis limit".to_owned());
            }
            buffer.extend_from_slice(&chunk[..read]);
        }
        let _ = child.wait().await;
        Ok::<Vec<u8>, String>(buffer)
    })
    .await
    .map_err(|_| "Audio analysis timed out".to_owned())??;
    if pcm.len() < 640 * 100 {
        return Err("Not enough audio was decoded for voice sync".to_owned());
    }
    Ok(speech_energies_to_marks(&pcm, FRAMES))
}

fn speech_energies_to_marks(pcm: &[u8], frames: usize) -> Vec<f64> {
    let frame_bytes = (SAMPLE_RATE / FRAME_RATE) as usize * 2;
    let mut energies = Vec::with_capacity(frames);
    for chunk in pcm.chunks_exact(frame_bytes).take(frames) {
        let mut sum = 0.0_f64;
        let mut count = 0.0_f64;
        for sample in chunk.as_chunks::<2>().0 {
            let value = i16::from_le_bytes(*sample) as f64;
            sum += value * value;
            count += 1.0;
        }
        energies.push((sum / count.max(1.0)).sqrt() as f32);
    }
    let mut sorted = energies.clone();
    sorted.sort_by(|left, right| left.total_cmp(right));
    let percentile = |ratio: f32| {
        let index = ((sorted.len().saturating_sub(1)) as f32 * ratio).round() as usize;
        sorted.get(index).copied().unwrap_or_default()
    };
    let low = percentile(0.30);
    let high = percentile(0.85);
    let threshold = (low * 1.18).max(low + (high - low) * 0.10).max(22.0);
    let mut marks = vec![0.0; frames];
    for (index, energy) in energies.into_iter().enumerate().take(frames) {
        if energy > threshold {
            marks[index] = 1.0;
        }
    }
    marks
}

fn rise_count(marks: &[f64]) -> usize {
    let mut previous = 0.0;
    let mut count = 0;
    for &mark in marks {
        if mark > 0.5 && previous <= 0.5 {
            count += 1;
        }
        previous = mark;
    }
    count
}

pub(crate) fn align_marks(target: &[f64], reference: &[f64], audio: bool) -> Option<SyncEstimate> {
    let n = target.len().min(reference.len());
    if n < 1000 {
        return None;
    }
    let target = &target[..n];
    let reference = &reference[..n];
    let target_rises = rise_count(target);
    if target_rises < 9 {
        return None;
    }
    let mut scores = vec![f64::NEG_INFINITY; (MAX_LAG_FRAMES * 2 + 1) as usize];
    for lag in -MAX_LAG_FRAMES..=MAX_LAG_FRAMES {
        let (i_start, i_end, j_start) = if lag >= 0 {
            (0usize, n - lag as usize, lag as usize)
        } else {
            ((-lag) as usize, n, 0usize)
        };
        let overlap = i_end - i_start;
        if overlap < 800 {
            continue;
        }
        let mut sum_x = 0.0;
        let mut sum_y = 0.0;
        let mut sum_xx = 0.0;
        let mut sum_yy = 0.0;
        let mut sum_xy = 0.0;
        for offset in 0..overlap {
            let x = target[i_start + offset];
            let y = reference[j_start + offset];
            sum_x += x;
            sum_y += y;
            sum_xx += x * x;
            sum_yy += y * y;
            sum_xy += x * y;
        }
        let count = overlap as f64;
        let covariance = sum_xy - sum_x * sum_y / count;
        let variance_x = sum_xx - sum_x * sum_x / count;
        let variance_y = sum_yy - sum_y * sum_y / count;
        let denominator = (variance_x.max(0.0) * variance_y.max(0.0)).sqrt();
        scores[(lag + MAX_LAG_FRAMES) as usize] = if denominator > 1e-6 {
            covariance / denominator
        } else {
            0.0
        };
    }
    let (best_index, &best_score) = scores
        .iter()
        .enumerate()
        .max_by(|left, right| left.1.total_cmp(right.1))?;
    if !best_score.is_finite() {
        return None;
    }
    let best_lag = best_index as i32 - MAX_LAG_FRAMES;
    let threshold = if audio { 0.31 } else { 0.49 };
    if best_lag.abs() >= MAX_LAG_FRAMES - 2 || best_score < threshold {
        return None;
    }
    let outside_peak = scores
        .iter()
        .enumerate()
        .filter(|(index, _)| ((*index as i32 - MAX_LAG_FRAMES) - best_lag).abs() > 40)
        .map(|(_, score)| *score)
        .fold(f64::NEG_INFINITY, f64::max);
    if best_score - outside_peak < 0.07 {
        return None;
    }
    if best_score < 0.88 {
        let block = n / 3;
        let mut hits = 0usize;
        if block > 600 {
            for part in 0..3 {
                let start = part * block;
                let end = if part == 2 { n } else { start + block };
                let max_lag = 40i32;
                let mut best = f64::NEG_INFINITY;
                let mut best_part_lag = 0i32;
                for lag in (best_lag - 18).max(-max_lag)..=(best_lag + 18).min(max_lag) {
                    let (i0, i1, j0) = if lag >= 0 {
                        (start, end - lag as usize, start + lag as usize)
                    } else {
                        ((start as i32 - lag) as usize, end, start)
                    };
                    if i1 <= i0 || i1 > n || j0 + (i1 - i0) > n {
                        continue;
                    }
                    let score = block_corr(&target[i0..i1], &reference[j0..j0 + (i1 - i0)]);
                    if score > best {
                        best = score;
                        best_part_lag = lag;
                    }
                }
                if best > 0.20 && (best_part_lag - best_lag).abs() < 19 {
                    hits += 1;
                }
            }
        }
        if hits < 2 {
            return None;
        }
    }
    let seconds = best_lag as f64 / FRAME_RATE;
    let deadband = if audio { 0.22 } else { 0.09 };
    let rounded = if seconds.abs() < deadband {
        0.0
    } else {
        (seconds * 100.0).round() / 100.0
    };
    Some(SyncEstimate {
        offset_ms: (rounded * 1000.0).round() as i64,
        matched_cues: target_rises,
        confidence: best_score,
    })
}

fn block_corr(a: &[f64], b: &[f64]) -> f64 {
    let n = a.len().min(b.len()) as f64;
    if n <= 1.0 {
        return 0.0;
    }
    let mut sx = 0.0;
    let mut sy = 0.0;
    let mut sxx = 0.0;
    let mut syy = 0.0;
    let mut sxy = 0.0;
    for (&x, &y) in a.iter().zip(b.iter()) {
        sx += x;
        sy += y;
        sxx += x * x;
        syy += y * y;
        sxy += x * y;
    }
    let cov = sxy - sx * sy / n;
    let vx = sxx - sx * sx / n;
    let vy = syy - sy * sy / n;
    let den = (vx.max(0.0) * vy.max(0.0)).sqrt();
    if den > 1e-6 { cov / den } else { 0.0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aligns_synthetic_dialogue_with_positive_and_negative_offsets() {
        let mut reference = vec![0.0_f64; 3000];
        // Use irregular dialogue-like bursts so the correlation peak is unique
        // instead of a periodic pulse train with aliases.
        let mut position = 90usize;
        let mut step = 0usize;
        while position + 25 < 2800 {
            for offset in 0..25 {
                reference[position + offset] = 1.0;
            }
            step += 1;
            position += 70 + ((step * 53) % 90);
        }
        for shift in [-47_i32, 63] {
            let mut target = vec![0.0_f64; 3000];
            for (index, value) in target.iter_mut().enumerate() {
                let source = index as i32 + shift;
                if (0..3000).contains(&source) {
                    *value = reference[source as usize];
                }
            }
            let estimate = align_marks(&target, &reference, false).expect("aligned");
            let expected = (-(shift as i64) * 20).abs();
            assert!(
                (estimate.offset_ms.abs() - expected).abs() <= 40,
                "got {}",
                estimate.offset_ms
            );
        }
    }

    fn write_pcm_wav(path: &std::path::Path, samples: &[i16], sample_rate: u32) {
        let data_len = (samples.len() * 2) as u32;
        let mut bytes = Vec::with_capacity(44 + data_len as usize);
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&sample_rate.to_le_bytes());
        bytes.extend_from_slice(&(sample_rate * 2).to_le_bytes());
        bytes.extend_from_slice(&2u16.to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&data_len.to_le_bytes());
        for sample in samples {
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        std::fs::write(path, bytes).expect("write wav");
    }

    #[tokio::test]
    #[ignore = "requires ffmpeg on PATH"]
    async fn live_voice_sync_aligns_shifted_subtitles() {
        let nonce = uuid::Uuid::new_v4();
        let dir = std::env::temp_dir().join(format!("rustysubs-voice-{nonce}"));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let wav = dir.join("media.wav");
        let srt = dir.join("subs.srt");
        let sample_rate = 16_000u32;
        let total_secs = 95usize;
        let mut samples = vec![0i16; sample_rate as usize * total_secs];
        let cue_starts = [6usize, 13, 21, 28, 36, 43, 52, 59, 67, 75, 83, 91];
        let mut subtitle = String::new();
        for (index, start) in cue_starts.iter().enumerate() {
            let audio_start = start - 2;
            let start_sample = audio_start * sample_rate as usize;
            let burst_samples = (1.2 * sample_rate as f64) as usize;
            for offset in 0..burst_samples {
                let t = offset as f32 / sample_rate as f32;
                let value = ((t * 2.0 * std::f32::consts::PI * 440.0).sin() * 12_000.0) as i16;
                if let Some(slot) = samples.get_mut(start_sample + offset) {
                    *slot = value;
                }
            }
            let end = start + 1;
            subtitle.push_str(&format!(
                "{}\n00:{:02}:{:02},000 --> 00:{:02}:{:02},200\nمرحبا بكم في اختبار المزامنة الصوتية\n\n",
                index + 1,
                start / 60,
                start % 60,
                end / 60,
                end % 60
            ));
        }
        write_pcm_wav(&wav, &samples, sample_rate);
        std::fs::write(&srt, subtitle).expect("write srt");
        let estimate = voice_sync_offset(&wav.to_string_lossy(), &srt.to_string_lossy(), 0.0)
            .await
            .expect("voice sync estimate");
        assert!(
            (estimate.offset_ms + 2_000).abs() <= 120,
            "expected about -2000 ms, got {}",
            estimate.offset_ms
        );
        assert!(estimate.confidence > 0.3);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validates_voice_sync_media_sources() {
        assert!(normalized_media_source("").is_err());
        assert!(normalized_media_source("https://example.com/movie.mp4").is_err());
        assert!(normalized_media_source("http://127.0.0.1:11470/abc/0").is_ok());
        assert!(normalized_media_source("http://localhost:8080/stream").is_ok());
        assert!(normalized_media_source("rtmp://127.0.0.1/live").is_err());
    }

    #[test]
    fn speech_threshold_marks_speech_frames() {
        let mut pcm = Vec::new();
        for frame in 0..200 {
            let amplitude: i16 = if (60..140).contains(&frame) { 4000 } else { 20 };
            for _ in 0..320 {
                pcm.extend_from_slice(&amplitude.to_le_bytes());
            }
        }
        let marks = speech_energies_to_marks(&pcm, 200);
        assert_eq!(marks[100], 1.0);
        assert_eq!(marks[20], 0.0);
    }
}
