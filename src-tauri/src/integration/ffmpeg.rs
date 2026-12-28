use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    process::{Output, Stdio},
    sync::{Arc, LazyLock, Mutex},
};

#[cfg(not(target_os = "macos"))]
use futures::future::join_all;
use tokio::{
    process::Command,
    time::{Duration, timeout},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    domain::{
        DownloadProgress, HardwareAccelerationInfo, HardwareCodec, HardwareEncoderInfo,
        HardwareEncoderProvider, VideoConversionOptions,
    },
    error::{AppError, AppResult},
    integration::{
        child_output::{drain, read_lines},
        output_files::move_without_replacing,
        process::{
            configure_background_process, configure_grouped_background_process,
            terminate_process_tree,
        },
        yt_dlp::{RunnerEvent, redact},
    },
};

const PROBE_TIMEOUT: Duration = Duration::from_secs(8);

pub async fn inspect_hardware_acceleration(ffmpeg: Option<&Path>) -> HardwareAccelerationInfo {
    #[cfg(target_os = "macos")]
    {
        let _ = ffmpeg;
        HardwareAccelerationInfo::unavailable(
            "unsupported_platform",
            "Automatic NVENC and AMF acceleration is supported on Windows and Linux. The bundled macOS engine uses software conversion in this release.",
        )
    }

    #[cfg(not(target_os = "macos"))]
    {
        let Some(ffmpeg) = ffmpeg else {
            return HardwareAccelerationInfo::unavailable(
                "build_missing",
                "FFmpeg is unavailable, so GPU acceleration cannot be checked.",
            );
        };
        let encoders_output = match run_probe(ffmpeg, &["-hide_banner", "-encoders"]).await {
            Ok(value) => {
                String::from_utf8_lossy(&value.stdout).into_owned()
                    + &String::from_utf8_lossy(&value.stderr)
            }
            Err(message) => {
                return HardwareAccelerationInfo::unavailable("probe_failed", message);
            }
        };
        let hwaccels_output = match run_probe(ffmpeg, &["-hide_banner", "-hwaccels"]).await {
            Ok(value) => {
                String::from_utf8_lossy(&value.stdout).into_owned()
                    + &String::from_utf8_lossy(&value.stderr)
            }
            Err(message) => {
                return HardwareAccelerationInfo::unavailable("probe_failed", message);
            }
        };
        let cuda_decode_compiled = hwaccels_output
            .lines()
            .any(|line| line.trim().eq_ignore_ascii_case("cuda"));
        let d3d11_decode_compiled = cfg!(windows)
            && hwaccels_output
                .lines()
                .any(|line| line.trim().eq_ignore_ascii_case("d3d11va"));
        let candidates = [HardwareEncoderProvider::Nvenc, HardwareEncoderProvider::Amf]
            .into_iter()
            .flat_map(|provider| {
                [HardwareCodec::H264, HardwareCodec::Hevc, HardwareCodec::Av1]
                    .into_iter()
                    .map(move |codec| (provider.clone(), codec))
            });
        let probes = join_all(candidates.map(|(provider, codec)| async {
            let encoder = provider.encoder_name(&codec).to_string();
            let compiled = encoder_line_present(&encoders_output, &encoder);
            let (available, message, probe_file) = if compiled {
                runtime_encoder_probe(ffmpeg, &provider, &codec).await
            } else {
                (
                    false,
                    Some(format!("{encoder} is not included in this FFmpeg build.")),
                    None,
                )
            };
            (
                provider, codec, encoder, compiled, available, message, probe_file,
            )
        }))
        .await;
        let mut encoders = Vec::new();
        for (provider, codec, encoder, compiled, available, message, probe_file) in probes {
            let decode_backend = match provider {
                HardwareEncoderProvider::Nvenc if cuda_decode_compiled => Some("cuda"),
                HardwareEncoderProvider::Amf if d3d11_decode_compiled => Some("d3d11va"),
                _ => None,
            };
            let decode_available = if available && codec == HardwareCodec::H264 {
                match (decode_backend, probe_file.as_deref()) {
                    (Some(backend), Some(path)) => decodes_on_gpu(ffmpeg, path, backend).await,
                    _ => false,
                }
            } else {
                false
            };
            if let Some(path) = probe_file {
                let _ = tokio::fs::remove_file(path).await;
            }
            encoders.push(HardwareEncoderInfo {
                provider: provider.clone(),
                codec,
                encoder,
                compiled,
                available,
                decode_backend: decode_backend.map(str::to_string),
                decode_available,
                message,
            });
        }
        for provider in [HardwareEncoderProvider::Nvenc, HardwareEncoderProvider::Amf] {
            let provider_decode_available = encoders.iter().any(|encoder| {
                encoder.provider == provider
                    && encoder.codec == HardwareCodec::H264
                    && encoder.decode_available
            });
            for encoder in encoders
                .iter_mut()
                .filter(|encoder| encoder.provider == provider && encoder.available)
            {
                encoder.decode_available = provider_decode_available;
            }
        }
        let any_available = encoders.iter().any(|encoder| encoder.available);
        let nvenc_ready = encoders
            .iter()
            .any(|encoder| encoder.provider == HardwareEncoderProvider::Nvenc && encoder.available);
        let amf_ready = encoders
            .iter()
            .any(|encoder| encoder.provider == HardwareEncoderProvider::Amf && encoder.available);
        HardwareAccelerationInfo {
            status: if any_available {
                "available"
            } else if encoders.iter().any(|encoder| encoder.compiled) {
                "driver_or_gpu_missing"
            } else {
                "build_missing"
            }
            .into(),
            encoders,
            message: if nvenc_ready && amf_ready {
                "NVIDIA NVENC and AMD AMF are ready. The app selects the available encoder automatically."
            } else if nvenc_ready {
                "NVIDIA NVENC is ready and will be selected automatically."
            } else if amf_ready {
                "AMD AMF is ready and will be selected automatically."
            } else {
                "The bundled engine supports NVENC and AMF, but no compatible GPU and installed driver were detected."
            }
            .into(),
        }
    }
}

#[cfg(any(not(target_os = "macos"), test))]
fn encoder_line_present(output: &str, encoder: &str) -> bool {
    output.lines().any(|line| {
        let mut fields = line.split_whitespace();
        let flags = fields.next().unwrap_or_default();
        let name = fields.next().unwrap_or_default();
        flags.len() >= 6 && name == encoder
    })
}

#[cfg(not(target_os = "macos"))]
async fn runtime_encoder_probe(
    ffmpeg: &Path,
    provider: &HardwareEncoderProvider,
    codec: &HardwareCodec,
) -> (bool, Option<String>, Option<PathBuf>) {
    let encoder = provider.encoder_name(codec);
    let probe_file = if *codec == HardwareCodec::H264 {
        Some(std::env::temp_dir().join(format!("yt-dlp-desktop-gpu-probe-{}.h264", Uuid::new_v4())))
    } else {
        None
    };
    let mut args = vec![
        "-hide_banner".to_string(),
        "-nostdin".to_string(),
        "-loglevel".to_string(),
        "error".to_string(),
        "-f".to_string(),
        "lavfi".to_string(),
        "-i".to_string(),
        "color=c=black:s=256x256:r=1".to_string(),
        "-frames:v".to_string(),
        if probe_file.is_some() { "2" } else { "1" }.to_string(),
        "-an".to_string(),
        "-c:v".to_string(),
        encoder.to_string(),
    ];
    append_encoder_options(&mut args, provider, 23);
    if let Some(path) = probe_file.as_ref() {
        args.extend([
            "-f".into(),
            "h264".into(),
            "-y".into(),
            path.to_string_lossy().into_owned(),
        ]);
    } else {
        args.extend(["-f".into(), "null".into(), "-".into()]);
    }
    let refs = args.iter().map(String::as_str).collect::<Vec<_>>();
    match run_probe(ffmpeg, &refs).await {
        Ok(output) if output.status.success() => (true, None, probe_file),
        Ok(output) => {
            if let Some(path) = probe_file.as_ref() {
                let _ = tokio::fs::remove_file(path).await;
            }
            (
                false,
                Some(short_process_message(&output, "The encoder probe failed.")),
                None,
            )
        }
        Err(message) => {
            if let Some(path) = probe_file.as_ref() {
                let _ = tokio::fs::remove_file(path).await;
            }
            (false, Some(message), None)
        }
    }
}

/// The format of frames decoded by `backend`, which keeps them on the GPU.
fn hardware_frames(backend: &str) -> &'static str {
    if backend == "cuda" { "cuda" } else { "d3d11" }
}

/// Whether `backend` decodes the first frame of `input`. `-xerror` stops at the
/// first error: without it FFmpeg retries the GPU on every frame of a format the
/// GPU can't decode, which takes minutes.
async fn decodes_on_gpu(ffmpeg: &Path, input: &Path, backend: &str) -> bool {
    let args = [
        "-hide_banner",
        "-nostdin",
        "-loglevel",
        "error",
        "-xerror",
        "-hwaccel",
        backend,
        "-hwaccel_output_format",
        hardware_frames(backend),
        "-i",
    ]
    .map(OsStr::new)
    .into_iter()
    .chain([input.as_os_str()])
    .chain(["-frames:v", "1", "-an", "-sn", "-dn", "-f", "null", "-"].map(OsStr::new))
    .collect::<Vec<_>>();
    run_probe(ffmpeg, &args)
        .await
        .is_ok_and(|output| output.status.success())
}

fn append_encoder_options(args: &mut Vec<String>, provider: &HardwareEncoderProvider, quality: u8) {
    match provider {
        HardwareEncoderProvider::Nvenc => args.extend([
            "-preset".into(),
            "p5".into(),
            "-tune".into(),
            "hq".into(),
            "-rc".into(),
            "vbr".into(),
            "-cq".into(),
            quality.to_string(),
            "-b:v".into(),
            "0".into(),
        ]),
        HardwareEncoderProvider::Amf => args.extend([
            "-usage".into(),
            "transcoding".into(),
            "-quality".into(),
            "quality".into(),
            "-rc".into(),
            "qvbr".into(),
            "-qvbr_quality_level".into(),
            quality.to_string(),
        ]),
    }
}

async fn run_probe(executable: &Path, args: &[impl AsRef<OsStr>]) -> Result<Output, String> {
    let mut command = Command::new(executable);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    configure_background_process(&mut command);
    match timeout(PROBE_TIMEOUT, command.output()).await {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(error)) => Err(format!("FFmpeg could not be started: {error}")),
        Err(_) => Err("FFmpeg did not answer in time.".into()),
    }
}

#[cfg(not(target_os = "macos"))]
fn short_process_message(output: &Output, fallback: &str) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let message = stderr
        .lines()
        .rfind(|line| !line.trim().is_empty())
        .unwrap_or(fallback)
        .trim();
    message.chars().take(240).collect()
}

#[derive(Debug, Clone, PartialEq)]
enum StreamKind {
    Video,
    Audio,
    Subtitle,
    Other,
}

#[derive(Debug, Clone, PartialEq)]
struct InputStream {
    kind: StreamKind,
    codec: String,
    /// A cover image stored as a video stream.
    cover: bool,
    /// More than 8 bits per color channel.
    high_bit_depth: bool,
}

/// Reads the streams of `input` from FFmpeg's own listing, because a custom
/// FFmpeg may come without FFprobe. Empty when the listing can't be read.
async fn inspect_streams(ffmpeg: &Path, input: &Path) -> Vec<InputStream> {
    let args = [
        OsStr::new("-hide_banner"),
        OsStr::new("-nostdin"),
        OsStr::new("-i"),
        input.as_os_str(),
    ];
    // FFmpeg exits with an error here because no output was requested.
    match run_probe(ffmpeg, &args).await {
        Ok(output) => parse_streams(&String::from_utf8_lossy(&output.stderr)),
        Err(_) => Vec::new(),
    }
}

fn parse_streams(listing: &str) -> Vec<InputStream> {
    static STREAM: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"^\s*Stream #0:\d+\S*: (\w+): ([^\s,]+)(.*)$").unwrap()
    });
    static HIGH_BIT_DEPTH: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"\b(\w*p(9|1[0246])(le|be)|p01[026])\b").unwrap());
    listing
        .lines()
        .filter_map(|line| STREAM.captures(line))
        .map(|stream| InputStream {
            kind: match &stream[1] {
                "Video" => StreamKind::Video,
                "Audio" => StreamKind::Audio,
                "Subtitle" => StreamKind::Subtitle,
                _ => StreamKind::Other,
            },
            codec: stream[2].to_owned(),
            cover: stream[3].contains("(attached pic)"),
            high_bit_depth: HIGH_BIT_DEPTH.is_match(&stream[3]),
        })
        .collect()
}

/// The main video is encoded and everything else is copied. Data streams (MP4
/// chapter tracks and timecodes) are left out because Matroska can't hold them;
/// chapters themselves are carried over separately. MP4's own subtitle format
/// becomes SRT for the same reason.
fn stream_args(
    streams: &[InputStream],
    codec: &HardwareCodec,
    encoder: &str,
    encoder_options: Vec<String>,
) -> Vec<String> {
    let video = main_video(streams).map_or(0, |(index, _)| index);
    let mut args = [
        "-map", "0:v", "-map", "0:a?", "-map", "0:s?", "-map", "0:t?", "-c", "copy",
    ]
    .map(String::from)
    .to_vec();
    args.extend([format!("-c:v:{video}"), encoder.to_owned()]);
    args.extend(encoder_options);
    if needs_8_bit(streams, codec) {
        args.extend([format!("-pix_fmt:v:{video}"), "yuv420p".into()]);
    }
    for (index, subtitle) in streams
        .iter()
        .filter(|stream| stream.kind == StreamKind::Subtitle)
        .enumerate()
    {
        if subtitle.codec == "mov_text" {
            args.extend([format!("-c:s:{index}"), "srt".into()]);
        }
    }
    args
}

/// The first real video stream, with its index among the video streams.
fn main_video(streams: &[InputStream]) -> Option<(usize, &InputStream)> {
    streams
        .iter()
        .filter(|stream| stream.kind == StreamKind::Video)
        .enumerate()
        .find(|(_, stream)| !stream.cover)
}

/// The GPU H.264 encoders accept only 8-bit video.
fn needs_8_bit(streams: &[InputStream], codec: &HardwareCodec) -> bool {
    *codec == HardwareCodec::H264
        && main_video(streams).is_some_and(|(_, stream)| stream.high_bit_depth)
}

/// Deletes the unfinished output however the conversion ends.
struct TemporaryFile(PathBuf);

impl Drop for TemporaryFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

pub struct ConversionOutcome {
    pub output_path: PathBuf,
    pub diagnostics: Vec<String>,
    pub cancelled: bool,
}

/// Converts `input` into a new MKV beside it. `remove_input` is for a source
/// this job downloaded; any other file is kept.
pub async fn run_hardware_conversion(
    ffmpeg: &Path,
    input: &Path,
    remove_input: bool,
    options: &VideoConversionOptions,
    encoder: &HardwareEncoderInfo,
    cancel: CancellationToken,
    events: tokio::sync::mpsc::UnboundedSender<RunnerEvent>,
) -> AppResult<ConversionOutcome> {
    let input = tokio::fs::canonicalize(input).await?;
    if !tokio::fs::metadata(&input).await?.is_file() {
        return Err(AppError::Validation(
            "The downloaded source is not a regular file".into(),
        ));
    }
    let parent = input
        .parent()
        .ok_or_else(|| AppError::Validation("The download has no parent folder".into()))?;
    // Only the identifier: adding it to a long title could exceed the limit on
    // file name length.
    let temporary = TemporaryFile(parent.join(format!(".{}.part.mkv", Uuid::new_v4())));
    let streams = inspect_streams(ffmpeg, &input).await;
    let diagnostics = Arc::new(Mutex::new(Vec::<String>::new()));
    let diagnostic_state = diagnostics.clone();
    let diagnostic_events = events.clone();
    let push_diagnostic = move |line: &str| {
        let line: String = redact(line).chars().take(1000).collect();
        let mut lines = diagnostic_state
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if lines.len() >= 150 {
            lines.remove(0);
        }
        lines.push(line.clone());
        let _ = diagnostic_events.send(RunnerEvent::Diagnostic(line));
    };
    let push_warning = push_diagnostic.clone();
    let mut command = Command::new(ffmpeg);
    command
        .arg("-hide_banner")
        .arg("-nostdin")
        .arg("-loglevel")
        .arg("warning")
        .arg("-y");
    // Frames decoded on the GPU stay there, where they can't be reduced to 8 bits.
    if let Some(backend) = encoder.decode_backend.as_deref()
        && options.use_hardware_decode
        && encoder.decode_available
        && !needs_8_bit(&streams, &encoder.codec)
    {
        // A GPU decodes only some formats, and for some, AV1 among them, FFmpeg
        // can't fall back to the CPU, so the GPU first tries this file.
        if decodes_on_gpu(ffmpeg, &input, backend).await {
            command
                .arg("-hwaccel")
                .arg(backend)
                .arg("-hwaccel_output_format")
                .arg(hardware_frames(backend));
        } else {
            let format = main_video(&streams)
                .map(|(_, stream)| format!("{} video", stream.codec.to_uppercase()))
                .unwrap_or_else(|| "this video".into());
            push_warning(&format!(
                "This GPU can't decode {format}, so the CPU decodes it and {} encodes it.",
                encoder.provider.label()
            ));
        }
    }
    command.arg("-i").arg(&input);
    let mut encoder_args = Vec::new();
    append_encoder_options(&mut encoder_args, &encoder.provider, options.quality);
    command
        .args(stream_args(
            &streams,
            &encoder.codec,
            &encoder.encoder,
            encoder_args,
        ))
        .args([
            "-map_metadata",
            "0",
            "-max_muxing_queue_size",
            "4096",
            "-progress",
            "pipe:1",
            "-nostats",
        ])
        .arg(&temporary.0)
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
        .ok_or_else(|| AppError::Process("FFmpeg has no process identifier".into()))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| AppError::Process("FFmpeg progress output is unavailable".into()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| AppError::Process("FFmpeg diagnostic output is unavailable".into()))?;
    let stderr_task = tokio::spawn(read_lines(stderr, move |line| push_diagnostic(&line)));
    let progress_events = events.clone();
    let conversion_stage = format!("{} GPU conversion", encoder.provider.label());
    let stdout_task = tokio::spawn(read_lines(stdout, move |line| {
        if line == "progress=continue" {
            let _ = progress_events.send(RunnerEvent::Progress(DownloadProgress {
                stage: Some(conversion_stage.clone()),
                ..DownloadProgress::default()
            }));
        }
    }));
    let status = tokio::select! {
        result = child.wait() => Some(result?),
        _ = cancel.cancelled() => {
            terminate_process_tree(pid, true).await;
            if timeout(Duration::from_secs(2), child.wait()).await.is_err() {
                terminate_process_tree(pid, false).await;
                let _ = child.wait().await;
            }
            None
        }
    };
    drain(pid, stdout_task).await;
    drain(pid, stderr_task).await;
    let captured = || {
        diagnostics
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    };
    let Some(status) = status else {
        return Ok(ConversionOutcome {
            output_path: input,
            diagnostics: captured(),
            cancelled: true,
        });
    };
    if !status.success() {
        return Err(AppError::Conversion(format!(
            "{} conversion exited with {status}. The original download was kept.",
            encoder.provider.label()
        )));
    }
    let current_input = tokio::fs::canonicalize(&input).await?;
    if current_input != input || !tokio::fs::metadata(&current_input).await?.is_file() {
        return Err(AppError::Validation(
            "The downloaded source changed while it was being converted".into(),
        ));
    }
    let output_path =
        move_without_replacing(std::slice::from_ref(&temporary.0), parent, |_, attempt| {
            converted_name(&input, &encoder.provider, attempt)
        })
        .await?
        .remove(0);
    // The conversion is complete either way; on Windows a source that is open in
    // a player can't be deleted.
    if remove_input && let Err(error) = tokio::fs::remove_file(&input).await {
        push_warning(&format!(
            "The converted video is ready, but the original could not be deleted: {error}"
        ));
    }
    Ok(ConversionOutcome {
        output_path,
        diagnostics: captured(),
        cancelled: false,
    })
}

fn converted_name(input: &Path, provider: &HardwareEncoderProvider, attempt: u32) -> String {
    let stem = input
        .file_stem()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty())
        .unwrap_or("download");
    let label = match provider {
        HardwareEncoderProvider::Nvenc => "NVENC",
        HardwareEncoderProvider::Amf => "AMF",
    };
    if attempt == 1 {
        format!("{stem} [{label}].mkv")
    } else {
        format!("{stem} [{label} {attempt}].mkv")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_encoder_names_as_fields_not_substrings() {
        let fixture = " V....D h264_nvenc NVIDIA NVENC H.264 encoder\n V....D hevc_nvenc encoder\n V....D h264_amf AMD AMF H.264 encoder\n V....D av1_nvenc_extra encoder";
        assert!(encoder_line_present(fixture, "h264_nvenc"));
        assert!(encoder_line_present(fixture, "hevc_nvenc"));
        assert!(encoder_line_present(fixture, "h264_amf"));
        assert!(!encoder_line_present(fixture, "av1_nvenc"));
    }

    #[test]
    fn uses_provider_specific_encoder_options() {
        let mut nvenc = Vec::new();
        append_encoder_options(&mut nvenc, &HardwareEncoderProvider::Nvenc, 21);
        assert!(nvenc.windows(2).any(|pair| pair == ["-cq", "21"]));
        assert!(!nvenc.iter().any(|value| value == "-qvbr_quality_level"));

        let mut amf = Vec::new();
        append_encoder_options(&mut amf, &HardwareEncoderProvider::Amf, 24);
        assert!(amf.windows(2).any(|pair| pair == ["-usage", "transcoding"]));
        assert!(
            amf.windows(2)
                .any(|pair| pair == ["-qvbr_quality_level", "24"])
        );
        assert!(!amf.iter().any(|value| value == "-cq"));
    }

    #[test]
    fn names_the_output_after_the_source_and_encoder() {
        let input = Path::new("folder/video.webm");
        assert_eq!(
            converted_name(input, &HardwareEncoderProvider::Amf, 1),
            "video [AMF].mkv"
        );
        assert_eq!(
            converted_name(input, &HardwareEncoderProvider::Nvenc, 2),
            "video [NVENC 2].mkv"
        );
    }

    const LISTING: &str = "Input #0, mov,mp4,m4a, from 'video.mp4':
  Metadata:
    title           : Stream #0:9: Video: fake, yuv420p
  Stream #0:0[0x0]: Video: png, rgb24(pc), 320x180, 90k tbr, 90k tbn (attached pic)
  Stream #0:1[0x1](und): Video: h264 (High 10) (avc1 / 0x31637661), yuv420p10le(tv, bt709, progressive), 320x240, 72 kb/s, 25 fps (default)
  Stream #0:2[0x2](eng): Audio: aac (LC) (mp4a / 0x6134706D), 44100 Hz, mono, fltp, 69 kb/s (default)
  Stream #0:3[0x3](eng): Subtitle: mov_text (tx3g / 0x67337874), 0 kb/s (default)
  Stream #0:4[0x4](eng): Subtitle: subrip, 0 kb/s
  Stream #0:5[0x5](eng): Data: bin_data (text / 0x74786574)
At least one output file must be specified";

    #[test]
    fn maps_mp4_streams_that_matroska_accepts() {
        let streams = parse_streams(LISTING);
        assert_eq!(streams.len(), 6);
        assert!(!streams[0].high_bit_depth && streams[1].high_bit_depth);
        let args = stream_args(&streams, &HardwareCodec::H264, "h264_nvenc", vec![]);
        for pair in [
            ["-map", "0:v"],
            ["-map", "0:a?"],
            ["-map", "0:s?"],
            ["-c", "copy"],
            // The cover image is copied; the real video is encoded.
            ["-c:v:1", "h264_nvenc"],
            ["-pix_fmt:v:1", "yuv420p"],
            ["-c:s:0", "srt"],
        ] {
            assert!(args.windows(2).any(|window| window == pair), "{pair:?}");
        }
        // No data streams, and SRT subtitles are copied as they are.
        assert!(!args.iter().any(|value| value == "0" || value == "0:d"));
        assert!(!args.iter().any(|value| value == "-c:s:1"));

        let hevc = stream_args(&streams, &HardwareCodec::Hevc, "hevc_nvenc", vec![]);
        assert!(!hevc.iter().any(|value| value.starts_with("-pix_fmt")));
    }

    #[test]
    fn keeps_the_pixel_format_of_8_bit_video() {
        let streams = parse_streams("  Stream #0:0: Video: vp9 (Profile 0), yuv420p(tv), 320x240");
        let args = stream_args(&streams, &HardwareCodec::H264, "h264_amf", vec![]);
        assert!(!args.iter().any(|value| value.starts_with("-pix_fmt")));
        assert!(args.windows(2).any(|pair| pair == ["-c:v:0", "h264_amf"]));
    }

    /// The bundled FFmpeg, when the sidecars have been prepared (always in CI).
    fn bundled_ffmpeg() -> Option<PathBuf> {
        let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("binaries");
        std::fs::read_dir(folder)
            .ok()?
            .filter_map(|entry| Some(entry.ok()?.path()))
            .find(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| {
                        name.starts_with("ffmpeg-") && name.contains(std::env::consts::ARCH)
                    })
            })
    }

    /// A 10-bit MP4 with a chapter track and a text subtitle, which a plain
    /// stream copy into Matroska rejects.
    async fn make_mp4(ffmpeg: &Path, folder: &Path) -> PathBuf {
        let subtitles = folder.join("subtitles.srt");
        std::fs::write(&subtitles, "1\n00:00:00,000 --> 00:00:01,000\nHello\n").unwrap();
        let chapters = folder.join("chapters.txt");
        std::fs::write(
            &chapters,
            ";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1\nSTART=0\nEND=1\ntitle=Intro\n",
        )
        .unwrap();
        let output = folder.join("video.mp4");
        let status = Command::new(ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-nostdin"])
            .args(["-f", "lavfi", "-i", "testsrc2=s=320x240:r=10:d=1"])
            .args(["-f", "lavfi", "-i", "sine=d=1", "-i"])
            .arg(&subtitles)
            .arg("-i")
            .arg(&chapters)
            .args(["-map", "0:v", "-map", "1:a", "-map", "2:s"])
            .args(["-map_chapters", "3", "-c:v", "libx265"])
            .args(["-x265-params", "log-level=none", "-pix_fmt", "yuv420p10le"])
            .args(["-c:a", "aac", "-c:s", "mov_text"])
            .arg(&output)
            .status()
            .await
            .unwrap();
        assert!(status.success());
        output
    }

    #[tokio::test]
    async fn converts_an_mp4_with_chapters_and_text_subtitles() {
        let Some(ffmpeg) = bundled_ffmpeg() else {
            return;
        };
        let folder = tempfile::tempdir().unwrap();
        let input = make_mp4(&ffmpeg, folder.path()).await;
        let streams = inspect_streams(&ffmpeg, &input).await;
        assert!(
            streams
                .iter()
                .any(|stream| stream.kind == StreamKind::Other)
        );
        assert!(needs_8_bit(&streams, &HardwareCodec::H264));

        let output = folder.path().join("output.mkv");
        let result = Command::new(&ffmpeg)
            .args(["-hide_banner", "-nostdin", "-i"])
            .arg(&input)
            .args(stream_args(&streams, &HardwareCodec::H264, "mpeg4", vec![]))
            .arg(&output)
            .output()
            .await
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let converted = inspect_streams(&ffmpeg, &output).await;
        assert_eq!(converted.len(), 3);
        assert!(converted.iter().any(|stream| stream.codec == "subrip"));
        assert!(!needs_8_bit(&converted, &HardwareCodec::H264));
    }

    /// Runs only on a computer with a working GPU encoder.
    #[tokio::test]
    async fn gpu_conversion_removes_only_its_own_source() {
        let Some(ffmpeg) = bundled_ffmpeg() else {
            return;
        };
        let info = inspect_hardware_acceleration(Some(&ffmpeg)).await;
        let Some(encoder) = info.encoder_for(&HardwareCodec::H264) else {
            return;
        };
        let folder = tempfile::tempdir().unwrap();
        let input = make_mp4(&ffmpeg, folder.path()).await;
        let options = VideoConversionOptions {
            codec: HardwareCodec::H264,
            quality: 30,
            use_hardware_decode: true,
        };
        let mut outputs = Vec::new();
        for remove_input in [false, true] {
            let (events, _receiver) = tokio::sync::mpsc::unbounded_channel();
            let outcome = run_hardware_conversion(
                &ffmpeg,
                &input,
                remove_input,
                &options,
                encoder,
                CancellationToken::new(),
                events,
            )
            .await
            .unwrap();
            assert_eq!(input.exists(), !remove_input);
            outputs.push(outcome.output_path);
        }
        assert_ne!(outputs[0], outputs[1]);
        assert!(outputs.iter().all(|output| output.exists()));
    }

    /// NVIDIA cards before the RTX 30 series encode on the GPU but can't decode
    /// AV1 there, which is what YouTube often serves. Runs only on a computer
    /// with a working GPU encoder.
    #[tokio::test]
    async fn gpu_conversion_converts_a_video_the_gpu_cannot_decode() {
        let Some(ffmpeg) = bundled_ffmpeg() else {
            return;
        };
        let info = inspect_hardware_acceleration(Some(&ffmpeg)).await;
        let Some(encoder) = info.encoder_for(&HardwareCodec::H264) else {
            return;
        };
        let folder = tempfile::tempdir().unwrap();
        let input = folder.path().join("video.mp4");
        let status = Command::new(&ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-nostdin"])
            .args(["-f", "lavfi", "-i", "testsrc2=s=320x240:r=10:d=1"])
            .args(["-c:v", "libsvtav1"])
            .arg(&input)
            .status()
            .await
            .unwrap();
        assert!(status.success());
        let options = VideoConversionOptions {
            codec: HardwareCodec::H264,
            quality: 30,
            use_hardware_decode: true,
        };
        let (events, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let outcome = run_hardware_conversion(
            &ffmpeg,
            &input,
            false,
            &options,
            encoder,
            CancellationToken::new(),
            events,
        )
        .await
        .unwrap();
        assert!(outcome.output_path.exists());
    }

    #[tokio::test]
    async fn a_failed_conversion_leaves_only_the_source() {
        let Some(ffmpeg) = bundled_ffmpeg() else {
            return;
        };
        let folder = tempfile::tempdir().unwrap();
        let input = folder.path().join("broken.mp4");
        std::fs::write(&input, "not a video").unwrap();
        let encoder = HardwareEncoderInfo {
            provider: HardwareEncoderProvider::Nvenc,
            codec: HardwareCodec::H264,
            encoder: "h264_nvenc".into(),
            compiled: true,
            available: true,
            decode_backend: None,
            decode_available: false,
            message: None,
        };
        let options = VideoConversionOptions {
            codec: HardwareCodec::H264,
            quality: 30,
            use_hardware_decode: false,
        };
        let (events, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let result = run_hardware_conversion(
            &ffmpeg,
            &input,
            true,
            &options,
            &encoder,
            CancellationToken::new(),
            events,
        )
        .await;
        assert!(result.is_err());
        assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 1);
        assert!(input.exists());
    }
}
