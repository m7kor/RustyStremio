/// Sites whose streams MPV can only play by way of `ytdl_hook`.
///
/// YouTube hands out one signed URL per track, so the hook stitches the chosen
/// video and audio back together as an EDL. Those URLs also reject the
/// open-ended range requests FFmpeg issues when nothing buffers ahead of it,
/// which is why the demuxer cache has to be forced on for them even though
/// local streams are better off without it.
fn needs_ytdl(url: &str) -> bool {
    const HOSTS: [&str; 4] = [
        "youtube.com/",
        "youtu.be/",
        "www.youtube.com/",
        "m.youtube.com/",
    ];
    let trimmed = url
        .trim_start_matches("https://")
        .trim_start_matches("http://");
    HOSTS.iter().any(|host| trimmed.starts_with(host))
}

/// Per-file `loadfile` options, or [`None`] when the defaults already suffice.
pub(super) fn load_file_options(
    url: &str,
    start_at: Option<f64>,
    auth_token: Option<&str>,
) -> Option<String> {
    let mut options = Vec::new();
    if needs_ytdl(url) {
        options.push("cache=yes".to_owned());
    }
    if let Some(start_at) = start_at.filter(|time| time.is_finite() && *time > 0.0) {
        options.push(format!("start={start_at:.3}"));
    }
    if let Some(token) = auth_token.filter(|token| {
        !token.is_empty()
            && token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    }) {
        let header = format!("x-stremio-token: {token}");
        options.push(format!("http-header-fields=%{}%{}", header.len(), header));
    }
    (!options.is_empty()).then(|| options.join(","))
}

/// Formats an explicit extractor path as an MPV `script-opts` entry.
///
/// The `%len%` prefix is MPV's escaping for key/value list entries; without it a
/// comma anywhere in the path would be read as the start of another option.
pub(crate) fn ytdl_script_opt(path: &std::path::Path) -> String {
    let path = path.to_string_lossy();
    format!("ytdl_hook-ytdl_path=%{}%{}", path.len(), path)
}

pub(super) fn hardware_decoding_option(enabled: bool) -> &'static str {
    if !enabled {
        return "no";
    }
    #[cfg(target_os = "windows")]
    {
        "d3d11va-copy,auto-copy"
    }
    #[cfg(not(target_os = "windows"))]
    {
        "auto-copy"
    }
}

pub(super) fn prepend_decoder(base: &str, decoder: &str) -> String {
    if base.split(',').any(|item| item.trim() == decoder) {
        base.to_owned()
    } else if base.trim().is_empty() {
        decoder.to_owned()
    } else {
        format!("{decoder},{base}")
    }
}

pub(super) fn append_filter(base: &str, filter: &str) -> String {
    if base.trim().is_empty() {
        filter.to_owned()
    } else {
        format!("{base},{filter}")
    }
}

pub(super) fn escape_lavfi_value(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace(':', "\\:")
        .replace('\'', "\\'")
}
