use std::{cmp::Reverse, ffi::OsString, path::Path, process::Stdio, sync::LazyLock};

use serde_json::Value;
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    time::{Duration, sleep},
};
use tokio_util::sync::CancellationToken;

use crate::{
    domain::{MediaFormat, MediaPreview, MediaProbe, SubtitleTrack},
    error::{AppError, AppResult},
    integration::{
        child_output::drain,
        process::{configure_grouped_background_process, terminate_process_tree},
    },
};

/// Reads a link's metadata. `no_playlist` analyzes only the video when the
/// link also names a playlist; `network` carries proxy, cookie, and other
/// access settings so analysis sees what the download will see.
pub async fn probe(
    executable: &Path,
    deno: Option<&Path>,
    url: &str,
    no_playlist: bool,
    network: Vec<OsString>,
    cancel: CancellationToken,
) -> AppResult<MediaProbe> {
    let parsed = url::Url::parse(url)
        .map_err(|_| AppError::Validation("Enter a valid media address".into()))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(AppError::Validation(
            "Only http and https links are supported".into(),
        ));
    }
    let mut command = Command::new(executable);
    command.args(["--ignore-config", "--no-update"]);
    if let Some(deno) = deno {
        command
            .arg("--js-runtimes")
            .arg(format!("deno:{}", deno.to_string_lossy()));
    }
    command
        .args(network)
        .args([
            "--dump-single-json",
            "--flat-playlist",
            if no_playlist {
                "--no-playlist"
            } else {
                "--yes-playlist"
            },
            "--playlist-items",
            ":200",
            "--color",
            "never",
            url,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    configure_grouped_background_process(&mut command);
    let mut child = command
        .spawn()
        .map_err(|error| AppError::Process(error.to_string()))?;
    crate::integration::process::tie_to_app(&child);
    let pid = child
        .id()
        .ok_or_else(|| AppError::Process("yt-dlp has no process identifier".into()))?;
    let stdout = child.stdout.take().expect("piped probe stdout");
    let stderr = child.stderr.take().expect("piped probe stderr");
    let stdout_task = tokio::spawn(read_limited(stdout, 32 * 1024 * 1024));
    let stderr_task = tokio::spawn(read_limited(stderr, 2 * 1024 * 1024));
    let status = tokio::select! {
        status = child.wait() => Ok(status?),
        _ = cancel.cancelled() => {
            terminate_process_tree(pid, false).await;
            let _ = child.wait().await;
            Err("Analysis cancelled")
        },
        _ = sleep(Duration::from_secs(90)) => {
            terminate_process_tree(pid, false).await;
            let _ = child.wait().await;
            Err("Analysis timed out")
        }
    };
    let (stdout, stderr) = tokio::join!(drain(pid, stdout_task), drain(pid, stderr_task));
    let status = status.map_err(|message| AppError::Analysis(message.into()))?;
    let unfinished = || AppError::Analysis("yt-dlp did not finish its output".into());
    let (stdout, stdout_truncated) = stdout.ok_or_else(unfinished)??;
    let (stderr, _) = stderr.ok_or_else(unfinished)??;
    if stdout_truncated {
        return Err(AppError::Parse(
            "The collection metadata is too large to analyze safely".into(),
        ));
    }
    if !status.success() {
        let stderr = redact(&String::from_utf8_lossy(&stderr));
        return Err(classify_probe_error(&stderr));
    }
    let value: Value = serde_json::from_slice(&stdout)?;
    Ok(from_json(value, url, &String::from_utf8_lossy(&stderr)))
}

async fn read_limited(
    mut reader: impl AsyncRead + Unpin,
    limit: usize,
) -> std::io::Result<(Vec<u8>, bool)> {
    let mut output = Vec::with_capacity(limit.min(8192));
    let mut buffer = [0_u8; 8192];
    let mut truncated = false;
    loop {
        let read = reader.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        let retained = read.min(limit.saturating_sub(output.len()));
        output.extend_from_slice(&buffer[..retained]);
        truncated |= retained < read;
    }
    Ok((output, truncated))
}

fn from_json(value: Value, input_url: &str, stderr: &str) -> MediaProbe {
    let entries = value.get("entries").and_then(Value::as_array);
    let is_playlist = entries.is_some();
    let formats = value
        .get("formats")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|format| MediaFormat {
            format_id: text(format, "format_id").unwrap_or_default(),
            extension: text(format, "ext").unwrap_or_else(|| "unknown".into()),
            width: number_u32(format, "width"),
            height: number_u32(format, "height"),
            fps: format.get("fps").and_then(Value::as_f64),
            video_codec: text(format, "vcodec"),
            audio_codec: text(format, "acodec"),
            bitrate_kbps: format.get("tbr").and_then(Value::as_f64),
            file_size: format
                .get("filesize")
                .or_else(|| format.get("filesize_approx"))
                .and_then(Value::as_u64),
            note: text(format, "format_note"),
            hdr: text(format, "dynamic_range").is_some_and(|v| !matches!(v.as_str(), "SDR" | "")),
            language: text(format, "language"),
        })
        .collect();
    let mut subtitles = Vec::new();
    collect_subtitles(&mut subtitles, value.get("subtitles"), false);
    collect_subtitles(&mut subtitles, value.get("automatic_captions"), true);
    let playlist_count = value
        .get("n_entries")
        .and_then(Value::as_u64)
        .or_else(|| entries.map(|e| e.len() as u64))
        .map(|v| v.min(u32::MAX as u64) as u32);
    let mut warnings: Vec<String> = stderr
        .lines()
        .filter(|line| line.contains("WARNING:"))
        .take(5)
        .map(redact)
        .collect();
    if playlist_count == Some(200) {
        warnings.push("This collection preview is limited to 200 items. Choose a narrower item range for very large channels.".into());
    }
    MediaProbe {
        id: text(&value, "id").unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
        url: text(&value, "webpage_url").unwrap_or_else(|| input_url.into()),
        title: text(&value, "title").unwrap_or_else(|| "Untitled media".into()),
        creator: text(&value, "uploader").or_else(|| text(&value, "channel")),
        duration_seconds: value.get("duration").and_then(Value::as_f64),
        is_playlist,
        playlist_count,
        is_live: value
            .get("is_live")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        thumbnail: thumbnail(&value).or_else(|| {
            entries
                .and_then(|entries| entries.first())
                .and_then(thumbnail)
        }),
        previews: previews(&value),
        formats,
        subtitles,
        warnings,
    }
}

fn https_url(value: &Value, key: &str) -> Option<String> {
    text(value, key).filter(|url| url.starts_with("https://") && url.len() <= 4096)
}

/// The smallest thumbnail at least 240px wide, so a long list decodes small
/// images; falls back to the main thumbnail when sizes are unknown.
fn thumbnail(value: &Value) -> Option<String> {
    let sized = value
        .get("thumbnails")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|thumb| Some((number_u32(thumb, "width")?, https_url(thumb, "url")?)))
        .filter(|(width, _)| *width >= 240)
        .min_by_key(|(width, _)| *width)
        .map(|(_, url)| url);
    sized.or_else(|| https_url(value, "thumbnail"))
}

/// Single-file https streams up to 720p for the clip preview, best first. Which
/// codecs play depends on the system, so there is one stream per kind and the
/// window tries the next when one fails. Streams with sound come first, then
/// H.264, which plays on the most systems. HLS, DASH, and other segmented
/// protocols can't play in a plain video element.
fn previews(value: &Value) -> Vec<MediaPreview> {
    let mut found = value
        .get("formats")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|format| text(format, "protocol").as_deref() == Some("https"))
        .filter(|format| matches!(text(format, "ext").as_deref(), Some("mp4" | "webm")))
        .filter(|format| number_u32(format, "height").is_some_and(|height| height <= 720))
        .filter_map(|format| {
            // Some sites, such as archive.org, don't name the codecs.
            let video = text(format, "vcodec");
            if video.as_deref() == Some("none") {
                return None;
            }
            let has_audio = has_codec(format, "acodec")
                || (video.is_none() && text(format, "acodec").is_none());
            let preview = MediaPreview {
                url: https_url(format, "url")?,
                width: number_u32(format, "width"),
                height: number_u32(format, "height"),
                has_audio,
            };
            Some((!has_audio, codec_rank(video.as_deref()), preview))
        })
        .collect::<Vec<_>>();
    found.sort_by_key(|(silent, codec, preview)| (*silent, *codec, Reverse(preview.height)));
    found.dedup_by_key(|(silent, codec, _)| (*silent, *codec));
    found.into_iter().map(|(_, _, preview)| preview).collect()
}

/// Lower plays on more systems.
fn codec_rank(codec: Option<&str>) -> u8 {
    match codec {
        Some(codec) if codec.starts_with("avc") || codec.starts_with("h264") => 0,
        None => 1,
        Some(codec) if codec.starts_with("vp") => 2,
        Some(codec) if codec.starts_with("av01") || codec.starts_with("av1") => 3,
        Some(_) => 4,
    }
}

fn has_codec(format: &Value, key: &str) -> bool {
    text(format, key).is_some_and(|codec| codec != "none")
}

fn collect_subtitles(target: &mut Vec<SubtitleTrack>, value: Option<&Value>, automatic: bool) {
    if let Some(map) = value.and_then(Value::as_object) {
        for (language, tracks) in map {
            let extensions = tracks
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|track| text(track, "ext"))
                .collect();
            target.push(SubtitleTrack {
                language: language.clone(),
                name: None,
                extensions,
                automatic,
            });
        }
    }
}
fn text(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_owned)
}
fn number_u32(value: &Value, key: &str) -> Option<u32> {
    value
        .get(key)
        .and_then(Value::as_u64)
        .map(|v| v.min(u32::MAX as u64) as u32)
}
fn classify_probe_error(stderr: &str) -> AppError {
    // Earlier retries can warn about a different HTTP failure.
    let failure = stderr
        .lines()
        .rfind(|line| line.trim_start().starts_with("ERROR:"))
        .unwrap_or(stderr);
    let mut lower = failure.to_lowercase();
    // YouTube can put the player request's status only in the retry warnings.
    if lower.contains("failed to extract any player response")
        && !lower.contains("http error")
        && let Some(warning) = stderr
            .lines()
            .rfind(|line| line.trim_start().starts_with("WARNING:") && line.contains("HTTP Error"))
    {
        lower = warning.to_lowercase();
    }
    let message = if lower.contains("http error 404") {
        "The site couldn't find this media (HTTP 404). Check the link."
    } else if lower.contains("http error 429") {
        "The site received too many requests (HTTP 429). Try again later."
    } else if lower.contains("unsupported url") {
        "This site or link is not supported"
    } else if lower.contains("private") || lower.contains("sign in") || lower.contains("login") {
        "This media requires authentication. Configure browser cookies in Settings."
    } else if lower.contains("http error 403") {
        "The site denied access to this media (HTTP 403)."
    } else if lower.contains("not available") || lower.contains("unavailable") {
        "This media is unavailable"
    } else if lower.contains("timed out") || lower.contains("network") {
        "The network request failed or timed out"
    } else {
        "yt-dlp could not analyze this link. Check the link or try again later."
    };
    AppError::Analysis(message.into())
}
pub fn redact(value: &str) -> String {
    static URL_CREDENTIALS: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"(?i)\b([a-z][a-z0-9+.-]*://)[^\s/@:]+:[^\s/@]+@").unwrap()
    });
    // Media addresses carry their access grant in the query under names that
    // differ by site, so the whole query goes.
    static URL_QUERY: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r#"(?i)\b(https?://[^\s?#"'<>]+)[?#][^\s"'<>]+"#).unwrap()
    });
    // Streaming manifests put the same values in the path: /sig/<value>/.
    static PATH_SECRETS: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r#"(?i)/(l?sig|signature|token|hdnt[sl]|hdnea)([/=])[^/\s?"']+"#).unwrap()
    });
    // Query strings and quoted fields outside a full address. Short names must
    // stand alone or follow a separator ("access_token", "Key-Pair-Id").
    static NAMED_SECRETS: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r#"(?i)\b((?:[\w-]*[_-])?(?:token|key|key-pair-id|api-?key|l?sig|signature|auth|authorization|policy|password|passwd|pwd|secret|credentials?|session|session-?id|hmac|hdnt[sl]|hdnea|expires?)|x-(?:amz|goog)-[a-z-]+)(=|["']\s*[:=]\s*["']?)[^&\s"']+"#,
        )
        .unwrap()
    });
    static BEARER: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(?i)\b(bearer)\s+[\w.~+/=-]+").unwrap());
    static PRIVATE_HEADERS: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"(?i)\b(authorization|proxy-authorization|cookie|set-cookie)\s*:\s*[^\r\n]+",
        )
        .unwrap()
    });
    static HOME_PATH: LazyLock<Option<regex::Regex>> = LazyLock::new(|| {
        dirs::home_dir().and_then(|path| {
            path.to_str().map(|path| {
                let prefix = if cfg!(windows) { "(?i)" } else { "" };
                // Python prints Windows paths in errors with doubled separators.
                let pattern = path
                    .split(['/', '\\'])
                    .map(regex::escape)
                    .collect::<Vec<_>>()
                    .join(r"[\\/]+");
                regex::Regex::new(&format!("{prefix}{pattern}")).unwrap()
            })
        })
    });
    let value = URL_CREDENTIALS.replace_all(value, "$1[redacted]@");
    let value = URL_QUERY.replace_all(&value, "$1?[redacted]");
    let value = PATH_SECRETS.replace_all(&value, "/$1$2[redacted]");
    let value = NAMED_SECRETS.replace_all(&value, "$1$2[redacted]");
    let value = BEARER.replace_all(&value, "$1 [redacted]");
    let value = PRIVATE_HEADERS
        .replace_all(&value, "$1: [redacted]")
        .into_owned();
    match HOME_PATH.as_ref() {
        Some(pattern) => pattern.replace_all(&value, "[home]").into_owned(),
        None => value,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_player_response_uses_the_last_http_warning() {
        let error = classify_probe_error(
            "WARNING: HTTP Error 403\nWARNING: HTTP Error 429\nERROR: [youtube] Failed to extract any player response.",
        );
        assert!(error.to_string().contains("HTTP 429"));
    }

    #[test]
    fn retry_warnings_do_not_mask_the_final_sign_in_error() {
        let error = classify_probe_error(
            "WARNING: HTTP Error 404\nWARNING: HTTP Error 429\nERROR: Sign in to view this video",
        );
        assert!(error.to_string().contains("browser cookies"));
    }

    #[test]
    fn analysis_errors_report_the_site_response_without_exposing_the_link() {
        for status in [403, 404, 429] {
            let error = classify_probe_error(&format!(
                "ERROR: [generic] Unable to download webpage: HTTP Error {status} https://example.org/video"
            ));
            let displayed = error.to_string();
            assert!(displayed.contains(&format!("HTTP {status}")));
            assert!(!displayed.contains("example.org"));
            assert!(!displayed.contains("could not be started"));
        }
        assert!(matches!(
            classify_probe_error("unknown"),
            AppError::Analysis(_)
        ));
    }

    #[test]
    fn redacts_proxy_and_query_secrets() {
        let value =
            redact("https://user:pass@proxy.test token=abc&sig=private Authorization: Bearer 123");
        assert!(!value.contains("pass"));
        assert!(!value.contains("abc"));
        assert!(!value.contains("private"));
        assert!(!value.contains("Bearer"));
        if let Some(home) = dirs::home_dir().and_then(|path| path.to_str().map(str::to_owned)) {
            assert_eq!(redact(&format!("failed at {home}")), "failed at [home]");
        }
    }

    #[test]
    fn redacts_signed_media_addresses_and_named_secrets() {
        for value in [
            "https://cdn.test/v.mp4?Policy=private&Signature=private&Key-Pair-Id=private",
            "https://cdn.test/v.mp4?anything=private",
            "https://site.test/cb#access_token=private",
            "https://m.test/api/manifest/expire/1/sig/private/lsig/private/index.m3u8",
            "https://cdn.test/hdntl=private/v.m3u8",
            "access_token=private",
            "refresh-token=private",
            "Policy=private Key-Pair-Id=private X-Amz-Signature=private",
            r#"{"access_token": "private"}"#,
            "sent Bearer private",
            "socks5://user:private@proxy.test:1080",
        ] {
            let redacted = redact(value);
            assert!(!redacted.contains("private"), "{redacted}");
        }
        for value in [
            "ERROR: [youtube] abc: Video unavailable. monkey=1",
            "HTTP Error 403 for https://cdn.test/path/video.mp4",
            "Unable to extract signature function",
        ] {
            assert_eq!(redact(value), value);
        }
        if let Some(home) = dirs::home_dir().and_then(|path| path.to_str().map(str::to_owned)) {
            let doubled = home.replace('\\', r"\\");
            assert_eq!(redact(&format!("denied: {doubled}")), "denied: [home]");
        }
    }

    #[test]
    fn picks_a_small_https_thumbnail_and_a_playable_preview() {
        let probe = from_json(
            serde_json::json!({
                "id": "abc",
                "title": "Clip",
                "thumbnail": "https://i.example/max.jpg",
                "thumbnails": [
                    { "url": "https://i.example/small.jpg", "width": 120 },
                    { "url": "https://i.example/medium.jpg", "width": 320 },
                    { "url": "http://i.example/insecure.jpg", "width": 250 },
                    { "url": "https://i.example/max.jpg", "width": 1280 }
                ],
                "formats": [
                    { "format_id": "hls", "ext": "mp4", "protocol": "m3u8_native", "url": "https://v.example/hls", "vcodec": "avc1", "acodec": "mp4a", "height": 360 },
                    { "format_id": "137", "ext": "mp4", "protocol": "https", "url": "https://v.example/1080", "vcodec": "avc1", "acodec": "none", "height": 1080 },
                    { "format_id": "134", "ext": "mp4", "protocol": "https", "url": "https://v.example/360-silent", "vcodec": "avc1", "acodec": "none", "height": 360 },
                    { "format_id": "18", "ext": "mp4", "protocol": "https", "url": "https://v.example/360", "vcodec": "avc1", "acodec": "mp4a", "width": 640, "height": 360 },
                    { "format_id": "140", "ext": "m4a", "protocol": "https", "url": "https://v.example/audio", "vcodec": "none", "acodec": "mp4a" }
                ]
            }),
            "https://example.com/watch?v=abc",
            "",
        );
        assert_eq!(
            probe.thumbnail.as_deref(),
            Some("https://i.example/medium.jpg")
        );
        assert_eq!(preview_names(&probe), ["360", "360-silent"]);
        let preview = &probe.previews[0];
        assert!(preview.has_audio);
        assert_eq!((preview.width, preview.height), (Some(640), Some(360)));
    }

    #[test]
    fn has_no_preview_when_only_segmented_streams_exist() {
        let probe = from_json(
            serde_json::json!({
                "title": "Live",
                "thumbnail": "https://i.example/live.jpg",
                "formats": [
                    { "ext": "mp4", "protocol": "m3u8_native", "url": "https://v.example/hls", "vcodec": "avc1", "acodec": "mp4a", "height": 720 }
                ]
            }),
            "https://example.com/live",
            "",
        );
        assert_eq!(
            probe.thumbnail.as_deref(),
            Some("https://i.example/live.jpg")
        );
        assert!(probe.previews.is_empty());
    }

    fn preview_names(probe: &MediaProbe) -> Vec<&str> {
        probe
            .previews
            .iter()
            .map(|preview| preview.url.rsplit('/').next().unwrap())
            .collect()
    }

    #[test]
    fn offers_one_preview_per_codec_with_the_most_playable_first() {
        // yt-dlp lists the best quality last, which can be AV1.
        let format = |name: &str, ext: &str, codec: &str, height: u32| {
            serde_json::json!({
                "ext": ext, "protocol": "https", "url": format!("https://v.example/{name}"),
                "vcodec": codec, "acodec": "none", "height": height
            })
        };
        let probe = from_json(
            serde_json::json!({
                "title": "Video",
                "formats": [
                    format("h264-480", "mp4", "avc1.4d401e", 480),
                    format("h264-720", "mp4", "avc1.4d401f", 720),
                    format("vp9-720", "webm", "vp09.00.31.08", 720),
                    format("av1-720", "mp4", "av01.0.05M.08", 720),
                    format("av1-1080", "mp4", "av01.0.08M.08", 1080)
                ]
            }),
            "https://example.com/watch?v=abc",
            "",
        );
        assert_eq!(preview_names(&probe), ["h264-720", "vp9-720", "av1-720"]);
    }

    #[test]
    fn offers_a_preview_when_the_site_does_not_name_codecs() {
        let probe = from_json(
            serde_json::json!({
                "title": "Film",
                "formats": [
                    { "ext": "ogv", "protocol": "https", "url": "https://v.example/ogv", "height": 304 },
                    { "ext": "mp4", "protocol": "https", "url": "https://v.example/mp4", "height": 480, "vcodec": null, "acodec": null },
                    { "ext": "mp4", "protocol": "https", "url": "https://v.example/unknown-size" }
                ]
            }),
            "https://example.com/film",
            "",
        );
        assert_eq!(preview_names(&probe), ["mp4"]);
        assert!(probe.previews[0].has_audio);
    }
}
