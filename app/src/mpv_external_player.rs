#[cfg(target_os = "windows")]
use std::path::PathBuf;

#[cfg(any(target_os = "windows", test))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ExternalPlayerKind {
    Mpv,
    Vlc,
    PotPlayer,
    MpcHc,
}

#[cfg(any(target_os = "windows", test))]
pub(crate) fn external_player_args(
    kind: ExternalPlayerKind,
    url: &str,
    start_secs: f64,
    subtitle_url: Option<&str>,
) -> Vec<String> {
    let start_whole = start_secs.max(0.0).floor() as u64;
    let sub = subtitle_url.filter(|s| is_safe_external_stream_url(s));
    match kind {
        ExternalPlayerKind::Mpv => {
            let mut args = Vec::new();
            if start_whole > 0 {
                args.push(format!("--start={start_whole}"));
            }
            if let Some(sub) = sub {
                args.push(format!("--sub-file={sub}"));
            }
            args.push(url.to_owned());
            args
        }
        ExternalPlayerKind::Vlc => {
            let mut args = Vec::new();
            if start_whole > 0 {
                args.push(format!("--start-time={start_whole}"));
            }
            if let Some(sub) = sub {
                args.push(format!("--sub-file={sub}"));
            }
            args.push(url.to_owned());
            args
        }
        ExternalPlayerKind::PotPlayer => {
            let mut args = vec![url.to_owned()];
            if start_whole > 0 {
                let h = start_whole / 3600;
                let m = (start_whole % 3600) / 60;
                let s = start_whole % 60;
                args.push(format!("/seek={h:02}:{m:02}:{s:02}"));
            }
            if let Some(sub) = sub {
                args.push(format!("/sub={sub}"));
            }
            args
        }
        ExternalPlayerKind::MpcHc => {
            let mut args = vec![url.to_owned()];
            if start_whole > 0 {
                args.push("/start".to_owned());
                args.push((start_whole * 1000).to_string());
            }
            if let Some(sub) = sub {
                args.push("/sub".to_owned());
                args.push(sub.to_owned());
            }
            args
        }
    }
}

pub(crate) fn is_safe_external_stream_url(raw: &str) -> bool {
    !raw.starts_with('-')
        && !raw.chars().any(char::is_control)
        && url::Url::parse(raw).is_ok_and(|parsed| {
            matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_some()
        })
}

#[cfg(target_os = "windows")]
fn find_external_player_executable(
    preferred: Option<&str>,
) -> Option<(ExternalPlayerKind, PathBuf)> {
    let pf = std::env::var_os("ProgramFiles").map(PathBuf::from);
    let pf86 = std::env::var_os("ProgramFiles(x86)").map(PathBuf::from);
    let local = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);

    let candidates: &[(ExternalPlayerKind, &[&str], &[&str])] = &[
        (
            ExternalPlayerKind::Mpv,
            &["mpv"],
            &["mpv.exe", r"mpv\mpv.exe", r"Programs\mpv\mpv.exe"],
        ),
        (
            ExternalPlayerKind::Vlc,
            &["vlc"],
            &[r"VideoLAN\VLC\vlc.exe"],
        ),
        (
            ExternalPlayerKind::PotPlayer,
            &["potplayer", "pot"],
            &[
                r"DAUM\PotPlayer\PotPlayerMini64.exe",
                r"DAUM\PotPlayer\PotPlayerMini.exe",
            ],
        ),
        (
            ExternalPlayerKind::MpcHc,
            &["mpc", "mpc-hc"],
            &[
                r"MPC-HC\mpc-hc64.exe",
                r"MPC-HC\mpc-hc.exe",
                r"K-Lite Codec Pack\MPC-HC64\mpc-hc64.exe",
            ],
        ),
    ];

    let preferred_lower = preferred
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());

    let mut ordered: Vec<&(ExternalPlayerKind, &[&str], &[&str])> = candidates.iter().collect();
    if let Some(ref pref) = preferred_lower {
        ordered.sort_by_key(|(_, aliases, _)| {
            if aliases.iter().any(|a| pref.contains(a)) {
                0
            } else {
                1
            }
        });
    }

    for (kind, _, rel_paths) in ordered {
        for base in [pf.as_deref(), pf86.as_deref(), local.as_deref()]
            .into_iter()
            .flatten()
        {
            for rel in *rel_paths {
                let candidate = base.join(rel);
                if candidate.is_file() {
                    return Some((*kind, candidate));
                }
            }
        }
        let exe_name = match kind {
            ExternalPlayerKind::Mpv => "mpv.exe",
            ExternalPlayerKind::Vlc => "vlc.exe",
            ExternalPlayerKind::PotPlayer => "PotPlayerMini64.exe",
            ExternalPlayerKind::MpcHc => "mpc-hc64.exe",
        };
        if let Some(path_var) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path_var) {
                let candidate = dir.join(exe_name);
                if candidate.is_file() {
                    return Some((*kind, candidate));
                }
            }
        }
    }
    None
}

pub(crate) fn launch_external_player(
    preferred: Option<&str>,
    url: &str,
    start_secs: f64,
    subtitle_url: Option<&str>,
) -> std::io::Result<bool> {
    if !is_safe_external_stream_url(url) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "refusing non-HTTP(S) external stream URL",
        ));
    }
    #[cfg(target_os = "windows")]
    {
        let Some((kind, exe)) = find_external_player_executable(preferred) else {
            return Ok(false);
        };
        let args = external_player_args(kind, url, start_secs, subtitle_url);
        std::process::Command::new(exe).args(args).spawn()?;
        return Ok(true);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (preferred, start_secs, subtitle_url);
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::{ExternalPlayerKind, external_player_args, is_safe_external_stream_url};

    #[test]
    fn external_player_args_preserve_start_time_and_http_subtitles() {
        assert!(is_safe_external_stream_url("https://example.com/v.mp4"));
        assert!(!is_safe_external_stream_url(
            "file:///C:/Windows/System32/cmd.exe"
        ));
        assert!(!is_safe_external_stream_url("--script=evil.lua"));
        assert!(!is_safe_external_stream_url("https://example.com/a\nb"));
        assert_eq!(
            external_player_args(
                ExternalPlayerKind::Mpv,
                "http://127.0.0.1:11470/stream",
                125.7,
                Some("https://subs.example/ar.srt"),
            ),
            vec![
                "--start=125",
                "--sub-file=https://subs.example/ar.srt",
                "http://127.0.0.1:11470/stream",
            ]
        );
        assert_eq!(
            external_player_args(
                ExternalPlayerKind::Vlc,
                "http://127.0.0.1:11470/stream",
                65.0,
                Some("file:///etc/passwd"),
            ),
            vec!["--start-time=65", "http://127.0.0.1:11470/stream"]
        );
        assert_eq!(
            external_player_args(
                ExternalPlayerKind::PotPlayer,
                "http://127.0.0.1:11470/stream",
                3661.0,
                None,
            ),
            vec!["http://127.0.0.1:11470/stream", "/seek=01:01:01"]
        );
        assert_eq!(
            external_player_args(
                ExternalPlayerKind::MpcHc,
                "http://127.0.0.1:11470/stream",
                12.0,
                Some("https://subs.example/ar.srt"),
            ),
            vec![
                "http://127.0.0.1:11470/stream",
                "/start",
                "12000",
                "/sub",
                "https://subs.example/ar.srt",
            ]
        );
    }
}
