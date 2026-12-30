// The fake engine is a binary built only with this feature, so installers never ship it.
#![cfg(feature = "test-fixtures")]

use std::{
    ffi::OsString,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    time::Duration,
};

use tokio_util::sync::CancellationToken;
use yt_dlp_desktop_lib::{
    domain::{
        AppSettings, ClipOptions, CodecPreference, DownloadOptions, DownloadRequest, MediaMode,
    },
    integration::{
        dependencies::DependencyManager,
        yt_dlp::{DownloadPlan, RunnerEvent, RunnerOutcome, build_download_args, run_download},
    },
};
fn fake_engine() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_fake-ytdlp"))
}

#[tokio::test]
async fn streams_progress_and_final_output_from_controlled_engine() {
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    let outcome = run_download(
        &fake_engine(),
        vec![OsString::from("https://example.test/success")],
        CancellationToken::new(),
        sender,
    )
    .await
    .unwrap();
    let mut saw_progress = false;
    let mut saw_post_process = false;
    while let Ok(event) = receiver.try_recv() {
        match event {
            RunnerEvent::Progress(progress) => saw_progress = progress.percent == Some(25.0),
            RunnerEvent::PostProcess(stage) => {
                saw_post_process = stage == "Merging video and audio"
            }
            _ => {}
        }
    }
    assert!(saw_progress);
    assert!(saw_post_process);
    assert_eq!(outcome.output_path.as_deref(), Some("fixture.webm"));
    assert_eq!(outcome.title.as_deref(), Some("Fixture media"));
    assert!(outcome.error.is_none());
}

#[tokio::test]
async fn cancellation_stops_a_controlled_engine() {
    let token = CancellationToken::new();
    let cancel = token.clone();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    let ready = tokio::spawn(async move {
        assert!(matches!(
            receiver.recv().await,
            Some(RunnerEvent::Diagnostic(line)) if line == "waiting for cancellation"
        ));
        cancel.cancel();
    });
    let outcome = tokio::time::timeout(
        Duration::from_secs(6),
        run_download(
            &fake_engine(),
            vec![OsString::from("https://example.test/cancel")],
            token,
            sender,
        ),
    )
    .await
    .expect("cancellation timed out")
    .unwrap();
    ready.await.unwrap();
    assert!(outcome.cancelled);
}

#[tokio::test]
async fn classifies_and_redacts_controlled_failures() {
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
    let outcome = run_download(
        &fake_engine(),
        vec![OsString::from("https://example.test/failure")],
        CancellationToken::new(),
        sender,
    )
    .await
    .unwrap();
    assert_eq!(outcome.error.as_deref(), Some("rate_limited"));
    assert_eq!(
        outcome.diagnostics,
        ["ERROR: HTTP Error 429: Too Many Requests token=[redacted]"]
    );
}

fn request(destination: &Path, url: &str, is_playlist: bool) -> DownloadRequest {
    DownloadRequest {
        url: url.into(),
        destination: destination.to_string_lossy().into_owned(),
        filename_template: "%(title)s.%(ext)s".into(),
        thumbnail: None,
        is_playlist,
        options: DownloadOptions {
            mode: MediaMode::Video,
            quality: "best".into(),
            ..DownloadOptions::default()
        },
    }
}

async fn run(engine: &Path, plan: impl Into<DownloadPlan>) -> (RunnerOutcome, Vec<RunnerEvent>) {
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    let outcome = run_download(engine, plan, CancellationToken::new(), sender)
        .await
        .unwrap();
    let mut events = Vec::new();
    while let Ok(event) = receiver.try_recv() {
        events.push(event);
    }
    (outcome, events)
}

async fn run_fake(request: &DownloadRequest) -> RunnerOutcome {
    let plan = build_download_args(request, &AppSettings::default()).unwrap();
    run(&fake_engine(), plan).await.0
}

fn files_in(folder: &Path) -> Vec<String> {
    let mut names = std::fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect::<Vec<_>>();
    names.sort();
    names
}

#[tokio::test]
async fn a_new_job_never_reuses_or_replaces_an_existing_file() {
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(folder.path().join("fixture.webm"), "earlier job").unwrap();
    let url = "https://example.test/collision";
    let outcome = run_fake(&request(folder.path(), url, false)).await;
    assert!(outcome.error.is_none());
    assert!(outcome.output_created);
    let output = folder.path().join("fixture (2).webm");
    assert_eq!(outcome.output_path.as_deref(), output.to_str());
    assert_eq!(std::fs::read_to_string(&output).unwrap(), url);
    assert_eq!(
        std::fs::read_to_string(folder.path().join("fixture.webm")).unwrap(),
        "earlier job"
    );
    assert_eq!(
        files_in(folder.path()),
        ["fixture (2).webm", "fixture.webm"]
    );
}

#[tokio::test]
async fn simultaneous_jobs_get_separate_files() {
    let folder = tempfile::tempdir().unwrap();
    let request = request(folder.path(), "https://example.test/same", false);
    let (first, second) = tokio::join!(run_fake(&request), run_fake(&request));
    assert_ne!(first.output_path, second.output_path);
    assert_eq!(
        files_in(folder.path()),
        ["fixture (2).webm", "fixture.webm"]
    );
}

#[tokio::test]
async fn playlists_skip_existing_items_without_claiming_them() {
    let folder = tempfile::tempdir().unwrap();
    let request = request(folder.path(), "https://example.test/list", true);
    assert!(run_fake(&request).await.output_created);
    let repeat = run_fake(&request).await;
    assert!(repeat.error.is_none());
    assert!(!repeat.output_created);
    assert_eq!(files_in(folder.path()), ["fixture.webm"]);
}

#[tokio::test]
async fn reaching_the_item_limit_is_a_success() {
    let folder = tempfile::tempdir().unwrap();
    let mut value = request(folder.path(), "https://example.test/limit", true);
    assert!(run_fake(&value).await.error.is_some());
    value.options.max_downloads = Some(1);
    assert!(run_fake(&value).await.error.is_none());
    value.url = "https://example.test/no-output".into();
    assert!(run_fake(&value).await.error.is_some());
}

#[tokio::test]
async fn invalid_utf8_does_not_stop_the_readers() {
    let args = vec![OsString::from("https://example.test/invalid-bytes")];
    let (outcome, _) = run(&fake_engine(), args).await;
    assert_eq!(outcome.output_path.as_deref(), Some("fixture.webm"));
    for line in ["broken \u{FFFD} line", "after"] {
        let count = outcome.diagnostics.iter().filter(|value| *value == line);
        assert_eq!(count.count(), 2, "{line}");
    }
}

#[tokio::test]
async fn a_surviving_grandchild_does_not_block_completion() {
    let folder = tempfile::tempdir().unwrap();
    let args = vec![
        OsString::from("-P"),
        folder.path().into(),
        OsString::from("https://example.test/lingering"),
    ];
    // Waiting for one pipe takes up to 4 seconds; both must be waited for at once.
    let (outcome, _) = tokio::time::timeout(Duration::from_secs(7), run(&fake_engine(), args))
        .await
        .expect("the runner waited for the grandchild");
    assert!(outcome.error.is_none());
    let output = folder.path().join("fixture.webm");
    assert_eq!(outcome.output_path.as_deref(), output.to_str());
    // Release the grandchild before Tokio waits for pending pipe reads at shutdown.
    folder.close().unwrap();
}

/// The bundled yt-dlp, when the sidecars have been prepared (always in CI).
fn bundled_engine() -> Option<PathBuf> {
    std::fs::read_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("binaries"))
        .ok()?
        .filter_map(|entry| Some(entry.ok()?.path()))
        .find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.starts_with("yt-dlp-") && name.contains(std::env::consts::ARCH)
                })
        })
}

/// Each start of the real engine takes over a second on Windows. The checks must
/// not overlap either: the updated copy is only replaced after its own check.
#[tokio::test]
async fn an_engine_update_starts_the_engine_three_times_one_after_another() {
    // A hard link has to stay on the same drive as the fake engine.
    let root = tempfile::tempdir_in(fake_engine().parent().unwrap()).unwrap();
    let name = format!("yt-dlp{}", std::env::consts::EXE_SUFFIX);
    for folder in ["bundled", "engine"] {
        std::fs::create_dir(root.path().join(folder)).unwrap();
        std::fs::hard_link(fake_engine(), root.path().join(folder).join(&name)).unwrap();
    }
    DependencyManager::new(root.path().join("bundled"), root.path().join("engine"))
        .update_yt_dlp(None)
        .await
        .unwrap();
    let calls = std::fs::read_to_string(root.path().join("calls.txt")).unwrap();
    assert_eq!(
        calls.lines().collect::<Vec<_>>(),
        [
            "bundled --version start",
            "bundled --version end",
            "engine --version start",
            "engine --version end",
            "engine --update start",
            "engine --update end",
        ]
    );
}

/// Serves the same small "video" for every request on this computer.
fn serve_media() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut head = false;
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok_and(|read| read > 2) {
                head |= line.starts_with("HEAD");
                line.clear();
            }
            let body = vec![b'x'; 200_000];
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            if !head {
                let _ = stream.write_all(&body);
            }
        }
    });
    format!("http://{address}/video.mp4")
}

/// Checks the assumptions about yt-dlp itself that the fake engine can't.
#[tokio::test]
async fn the_bundled_engine_reports_progress_and_keeps_existing_files() {
    let Some(engine) = bundled_engine() else {
        return;
    };
    let folder = tempfile::tempdir().unwrap();
    std::fs::write(folder.path().join("video.mp4"), "earlier job").unwrap();
    let mut value = request(folder.path(), &serve_media(), false);
    // The served bytes are not a real video, so FFmpeg must not touch them.
    value.options.embed_metadata = false;
    value.options.max_downloads = Some(1);
    let plan = build_download_args(&value, &AppSettings::default()).unwrap();
    let (outcome, events) = run(&engine, plan).await;
    assert!(outcome.error.is_none(), "{:?}", outcome.diagnostics);
    assert!(events.iter().any(|event| matches!(
        event,
        RunnerEvent::Progress(progress) if progress.total_bytes == Some(200_000)
    )));
    assert!(
        events
            .iter()
            .any(|event| matches!(event, RunnerEvent::PostProcess(_)))
    );
    let output = folder.path().join("video (2).mp4");
    assert_eq!(outcome.output_path.as_deref(), output.to_str());
    assert_eq!(std::fs::metadata(&output).unwrap().len(), 200_000);
    assert_eq!(files_in(folder.path()), ["video (2).mp4", "video.mp4"]);

    // An existing playlist item must not count as created by the job.
    value.is_playlist = true;
    let plan = build_download_args(&value, &AppSettings::default()).unwrap();
    let (outcome, _) = run(&engine, plan).await;
    assert!(outcome.error.is_none(), "{:?}", outcome.diagnostics);
    assert!(!outcome.output_created);
}

fn bundled_tool(tool: &str) -> Option<PathBuf> {
    let engine = bundled_engine()?;
    let name = engine.file_name()?.to_str()?.replacen("yt-dlp", tool, 1);
    Some(engine.with_file_name(name)).filter(|path| path.exists())
}

/// Serves one file with the range requests FFmpeg needs for seeking.
fn serve_file(name: &str, body: Vec<u8>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let body = std::sync::Arc::new(body);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let body = body.clone();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let (mut head, mut from) = (false, 0);
                let mut line = String::new();
                while reader.read_line(&mut line).is_ok_and(|read| read > 2) {
                    head |= line.starts_with("HEAD");
                    if let Some(range) = line.to_lowercase().strip_prefix("range: bytes=") {
                        from = range.split('-').next().unwrap().parse().unwrap();
                    }
                    line.clear();
                }
                let (length, last) = (body.len() - from, body.len() - 1);
                let _ = write!(
                    stream,
                    "HTTP/1.1 206 Partial Content\r\nContent-Type: video/webm\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {from}-{last}/{}\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                if !head {
                    let _ = stream.write_all(&body[from..]);
                }
            });
        }
    });
    format!("http://{address}/{name}")
}

fn ffmpeg(tool: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new(tool)
        .args(["-hide_banner", "-nostdin"])
        .args(args)
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{log}");
    String::from_utf8(output.stdout).unwrap() + &log
}

/// Size and checksum of every video packet. Checks that the first one starts
/// the file: the source has a frame exactly at the clip's start.
fn video_packets(tool: &Path, file: &Path) -> Vec<String> {
    let file = file.to_str().unwrap();
    let listing = ffmpeg(
        tool,
        &[
            "-i", file, "-map", "0:v", "-c", "copy", "-f", "framecrc", "-",
        ],
    );
    let packets = listing
        .lines()
        .filter(|line| line.starts_with("0,"))
        .collect::<Vec<_>>();
    assert_eq!(
        packets[0].split(',').nth(2).unwrap().trim(),
        "0",
        "{listing}"
    );
    packets
        .iter()
        .map(|line| line.split(',').skip(4).take(2).collect())
        .collect()
}

/// Two seconds of 30 fps video from 2.5 s, with a keyframe every second.
async fn exact_clip(
    encoder: &[&str],
    name: &str,
    preference: CodecPreference,
) -> Option<(Vec<String>, Vec<String>, String)> {
    let (engine, tool) = (bundled_engine()?, bundled_tool("ffmpeg")?);
    let folder = tempfile::tempdir().unwrap();
    let source = folder.path().join(name);
    let mut args = vec!["-f", "lavfi", "-i", "testsrc2=s=320x180:r=30:d=6"];
    args.extend([
        "-f", "lavfi", "-i", "sine=d=6", "-pix_fmt", "yuv420p", "-g", "30",
    ]);
    args.extend(encoder);
    args.push(source.to_str().unwrap());
    ffmpeg(&tool, &args);

    let destination = folder.path().join("downloads");
    std::fs::create_dir(&destination).unwrap();
    let url = serve_file(name, std::fs::read(&source).unwrap());
    let mut value = request(&destination, &url, false);
    value.options.embed_metadata = true;
    value.options.codec_preference = Some(preference);
    value.options.clip = Some(ClipOptions {
        start_seconds: 2.5,
        duration_seconds: 2.0,
        precise: true,
    });
    let settings = AppSettings {
        ffmpeg_path: Some(tool.to_string_lossy().into_owned()),
        ..AppSettings::default()
    };
    let plan = build_download_args(&value, &settings).unwrap();
    let (outcome, _) = run(&engine, plan).await;
    assert!(outcome.error.is_none(), "{:?}", outcome.diagnostics);
    let output = PathBuf::from(outcome.output_path.unwrap());
    // Nothing but the clip is left, the working folder included.
    assert_eq!(files_in(&destination).len(), 1);
    assert_eq!(output.parent(), Some(destination.as_path()));
    Some((
        video_packets(&tool, &source),
        video_packets(&tool, &output),
        outcome.diagnostics.join("\n"),
    ))
}

#[tokio::test]
async fn an_exact_vp9_clip_encodes_only_the_frames_before_a_keyframe() {
    let encoder = [
        "-c:v",
        "libvpx-vp9",
        "-deadline",
        "realtime",
        "-cpu-used",
        "8",
    ];
    let Some((source, clip, log)) = exact_clip(&encoder, "video.webm", CodecPreference::Vp9).await
    else {
        return;
    };
    assert_eq!(clip.len(), 60, "{log}");
    assert_ne!(clip[..15], source[75..90]);
    assert_eq!(clip[15..], source[90..135], "{log}");
}

#[tokio::test]
async fn an_exact_av1_clip_keeps_packets_after_the_first_keyframe() {
    let Some(tool) = bundled_tool("ffmpeg") else {
        return;
    };
    if !ffmpeg(&tool, &["-encoders"]).contains("libsvtav1") {
        return;
    }
    let encoder = [
        "-c:v",
        "libsvtav1",
        "-preset",
        "10",
        "-force_key_frames",
        "2,3,4",
    ];
    let Some((source, clip, log)) = exact_clip(&encoder, "video.webm", CodecPreference::Av1).await
    else {
        return;
    };
    assert_eq!(clip.len(), 60, "{log}");
    assert_ne!(clip[..15], source[75..90]);
    assert_eq!(clip[15..], source[90..135], "{log}");
}

#[tokio::test]
async fn an_exact_h264_clip_is_encoded_in_full() {
    let encoder = ["-c:v", "libx264", "-preset", "ultrafast"];
    let Some((_, clip, log)) = exact_clip(&encoder, "video.mp4", CodecPreference::Vp9).await else {
        return;
    };
    assert_eq!(clip.len(), 60);
    assert!(log.contains("The whole clip was encoded again"), "{log}");
}

/// Without a working FFmpeg the copied section can't be cut, so yt-dlp runs
/// again with its own exact cut.
#[tokio::test]
async fn a_clip_that_cannot_be_cut_is_downloaded_the_usual_way() {
    let folder = tempfile::tempdir().unwrap();
    let mut value = request(folder.path(), "https://example.test/clip", false);
    value.options.codec_preference = Some(CodecPreference::Vp9);
    value.options.clip = Some(ClipOptions {
        start_seconds: 1.0,
        duration_seconds: 2.0,
        precise: true,
    });
    let settings = AppSettings {
        ffmpeg_path: Some(folder.path().join("missing").to_string_lossy().into_owned()),
        ..AppSettings::default()
    };
    let plan = build_download_args(&value, &settings).unwrap();
    // A section that isn't exact yet, left when the app ended during an attempt.
    let key = &plan.staging.as_ref().unwrap().key;
    let interrupted = folder
        .path()
        .join(format!(".yt-dlp-desktop-{key}/.clip-0123abcd"));
    std::fs::create_dir_all(&interrupted).unwrap();
    std::fs::write(interrupted.join(".yt-dlp-desktop-clip"), ".clip-0123abcd").unwrap();
    std::fs::write(interrupted.join("fixture.webm"), "not exact").unwrap();

    let (outcome, events) = run(&fake_engine(), plan).await;
    assert!(outcome.error.is_none(), "{:?}", outcome.diagnostics);
    assert_eq!(files_in(folder.path()), ["fixture.webm"]);
    assert_eq!(
        std::fs::read_to_string(folder.path().join("fixture.webm")).unwrap(),
        value.url
    );
    let starts = events.iter().filter(
        |event| matches!(event, RunnerEvent::PostProcess(stage) if stage == "Merging video and audio"),
    );
    assert_eq!(starts.count(), 2);
}

#[tokio::test]
async fn cancelling_a_clip_leaves_nothing_behind() {
    let folder = tempfile::tempdir().unwrap();
    let mut value = request(folder.path(), "https://example.test/cancel", false);
    value.options.codec_preference = Some(CodecPreference::Vp9);
    value.options.clip = Some(ClipOptions {
        start_seconds: 1.0,
        duration_seconds: 2.0,
        precise: true,
    });
    let settings = AppSettings {
        ffmpeg_path: Some("ffmpeg".into()),
        ..AppSettings::default()
    };
    let plan = build_download_args(&value, &settings).unwrap();
    let token = CancellationToken::new();
    let cancel = token.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        cancel.cancel();
    });
    let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
    let outcome = run_download(&fake_engine(), plan, token, sender)
        .await
        .unwrap();
    assert!(outcome.cancelled);
    assert!(files_in(folder.path()).is_empty());
}

#[tokio::test]
async fn cancelling_while_a_clip_is_cut_stops_ffmpeg() {
    let folder = tempfile::tempdir().unwrap();
    let mut value = request(folder.path(), "https://example.test/clip", false);
    value.options.codec_preference = Some(CodecPreference::Vp9);
    value.options.clip = Some(ClipOptions {
        start_seconds: 1.0,
        duration_seconds: 2.0,
        precise: true,
    });
    let settings = AppSettings {
        ffmpeg_path: Some(fake_engine().to_string_lossy().into_owned()),
        ..AppSettings::default()
    };
    let plan = build_download_args(&value, &settings).unwrap();
    let token = CancellationToken::new();
    let cancel = token.clone();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(event) = receiver.recv().await {
            if matches!(event, RunnerEvent::PostProcess(stage) if stage == "Cutting the clip") {
                tokio::time::sleep(Duration::from_millis(300)).await;
                cancel.cancel();
            }
        }
    });
    let outcome = tokio::time::timeout(
        Duration::from_secs(6),
        run_download(&fake_engine(), plan, token, sender),
    )
    .await
    .expect("FFmpeg kept running after the cancellation")
    .unwrap();
    assert!(outcome.cancelled);
    assert!(files_in(folder.path()).is_empty());
}
