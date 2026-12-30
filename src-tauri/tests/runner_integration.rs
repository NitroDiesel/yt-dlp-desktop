// The fake engine is a binary built only with this feature, so installers never ship it.
#![cfg(feature = "test-fixtures")]

use std::{
    ffi::OsString,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio_util::sync::CancellationToken;
use yt_dlp_desktop_lib::{
    domain::{
        AppSettings, AudioFormat, DownloadOptions, DownloadRequest, MediaMode, VideoContainer,
    },
    integration::{
        dependencies::DependencyManager,
        yt_dlp::{
            DownloadPlan, FinishedStore, RunnerEvent, RunnerOutcome, build_download_args,
            discard_leftovers, run_download,
        },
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

/// A folder on a drive that isn't connected.
fn disconnected_folder() -> PathBuf {
    if cfg!(windows) {
        ('D'..='Z')
            .map(|letter| PathBuf::from(format!(r"{letter}:\")))
            .find(|drive| !drive.exists())
            .expect("a free drive letter")
            .join("Videos")
    } else if cfg!(target_os = "macos") {
        "/Volumes/yt-dlp-desktop-disconnected".into()
    } else {
        "/proc/yt-dlp-desktop-disconnected".into()
    }
}

#[tokio::test]
async fn a_disconnected_drive_is_not_reported_as_a_permission_problem() {
    let outcome = run_fake(&request(
        &disconnected_folder(),
        "https://example.test/video",
        false,
    ))
    .await;
    assert_eq!(outcome.error.as_deref(), Some("folder_unavailable"));
}

#[cfg(unix)]
#[tokio::test]
async fn a_folder_that_refuses_access_is_still_a_permission_problem() {
    use std::os::unix::fs::PermissionsExt;

    let folder = tempfile::tempdir().unwrap();
    let locked = folder.path().join("locked");
    std::fs::create_dir(&locked).unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
    if std::fs::write(locked.join("probe"), "").is_ok() {
        return; // Root ignores the permissions.
    }
    let outcome = run_fake(&request(&locked, "https://example.test/video", false)).await;
    assert_eq!(outcome.error.as_deref(), Some("destination_permission"));
}

#[tokio::test]
async fn original_audio_is_taken_from_a_combined_file_when_there_is_no_other() {
    let settings = AppSettings {
        ffmpeg_path: Some("ffmpeg".into()),
        ..AppSettings::default()
    };
    let folder = tempfile::tempdir().unwrap();
    let mut request = request(folder.path(), "https://example.test/combined-only", false);
    request.options.mode = MediaMode::Audio;
    let plan = build_download_args(&request, &settings).unwrap();
    let (outcome, _) = run(&fake_engine(), plan).await;
    assert_eq!(outcome.error, None);
    assert_eq!(files_in(folder.path()), ["fixture.webm"]);

    // Without FFmpeg the sound can't be taken out, so nothing is saved.
    let folder = tempfile::tempdir().unwrap();
    request.destination = folder.path().to_string_lossy().into_owned();
    let outcome = run_fake(&request).await;
    assert_eq!(outcome.error.as_deref(), Some("download_failed"));
    assert!(files_in(folder.path()).is_empty());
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

const FIRST_RUN: &str = "11111111-1111-4111-8111-111111111111";
const RETRY: &str = "22222222-2222-4222-8222-222222222222";

/// Runs a playlist the way the app does. Returns the items yt-dlp looked up.
async fn run_items(
    store: &FinishedStore,
    job_id: &str,
    folder: &Path,
    items: &str,
) -> (RunnerOutcome, Vec<String>) {
    let request = request(folder, &format!("https://example.test/items/{items}"), true);
    let settings = AppSettings {
        ffmpeg_path: Some("ffmpeg".into()),
        ..AppSettings::default()
    };
    let mut plan = build_download_args(&request, &settings).unwrap();
    plan.finished = store.begin(job_id, &request, &settings);
    let (outcome, _) = run(&fake_engine(), plan).await;
    let lookups = outcome
        .diagnostics
        .iter()
        .filter_map(|line| line.strip_prefix("looking up "))
        .map(str::to_owned)
        .collect();
    (outcome, lookups)
}

#[tokio::test]
async fn a_retry_looks_up_only_items_without_their_finished_file() {
    let folder = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let store = FinishedStore::new(data.path().into());
    std::fs::write(folder.path().join("theirs.webm"), "not from this job").unwrap();

    let (first, lookups) = run_items(&store, FIRST_RUN, folder.path(), "a,b,c,d,bad,theirs").await;
    assert!(first.error.is_some());
    assert_eq!(lookups, ["a", "b", "c", "d", "bad", "theirs"]);

    std::fs::remove_file(folder.path().join("b.webm")).unwrap();
    std::fs::write(folder.path().join("c.webm"), "").unwrap();
    std::fs::write(folder.path().join("d.webm"), "longer than before").unwrap();
    store.carry_over(FIRST_RUN, RETRY);
    let (retry, lookups) = run_items(&store, RETRY, folder.path(), "new,d,c,b,a,bad,theirs").await;
    assert!(retry.error.is_some());
    assert_eq!(lookups, ["new", "d", "c", "b", "bad", "theirs"]);
    assert!(folder.path().join("b.webm").exists());
    assert!(
        files_in(data.path())
            .iter()
            .all(|name| name.ends_with(".jsonl")),
        "the temporary list is deleted after a failed run"
    );
}

#[tokio::test]
async fn a_run_that_skips_everything_succeeds_with_the_last_file() {
    let folder = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let store = FinishedStore::new(data.path().into());
    run_items(&store, FIRST_RUN, folder.path(), "a,b").await;
    store.carry_over(FIRST_RUN, RETRY);
    let (outcome, lookups) = run_items(&store, RETRY, folder.path(), "a,b").await;
    assert!(lookups.is_empty());
    assert!(outcome.error.is_none());
    assert!(!outcome.output_created);
    assert_eq!(
        outcome.output_path.as_deref(),
        folder.path().join("b.webm").to_str()
    );
}

#[tokio::test]
async fn an_emptied_playlist_is_not_reported_as_a_skipped_one() {
    let folder = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let store = FinishedStore::new(data.path().into());
    run_items(&store, FIRST_RUN, folder.path(), "a").await;
    store.carry_over(FIRST_RUN, RETRY);
    let (outcome, _) = run_items(&store, RETRY, folder.path(), "").await;
    assert_eq!(outcome.output_path, None);
}

#[tokio::test]
async fn items_that_share_an_id_are_all_downloaded_on_a_retry() {
    let folder = tempfile::tempdir().unwrap();
    let data = tempfile::tempdir().unwrap();
    let store = FinishedStore::new(data.path().into());
    run_items(&store, FIRST_RUN, folder.path(), "a").await;
    store.carry_over(FIRST_RUN, RETRY);
    let (outcome, _) = run_items(&store, RETRY, folder.path(), "a,same1,same2").await;
    assert!(outcome.error.is_none());
    assert_eq!(
        files_in(folder.path()),
        ["a.webm", "same1.webm", "same2.webm"]
    );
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

/// The bundled FFmpeg beside the engine.
fn bundled_ffmpeg(engine: &Path) -> PathBuf {
    let name = engine.file_name().unwrap().to_str().unwrap();
    engine.with_file_name(name.replacen("yt-dlp", "ffmpeg", 1))
}

/// A page with a playlist of real media: two videos with sound, a separate audio
/// file, audio in two parts that yt-dlp has to repair, and a missing video.
/// Returns its link and the files requested so far.
/// Links that start with /slow/ never send the end of a video.
fn serve_playlist(ffmpeg: &Path, media: &Path) -> (String, Arc<Mutex<Vec<String>>>) {
    for (name, codecs) in [
        ("one.mp4", ["-c:v", "mpeg4", "-c:a", "aac"].as_slice()),
        ("two.mp4", &["-c:v", "mpeg4", "-c:a", "aac", "-g", "1"]),
        ("three.m4a", &["-vn", "-c:a", "aac"]),
        (
            "part.m4a",
            &[
                "-vn",
                "-c:a",
                "aac",
                "-movflags",
                "frag_keyframe+empty_moov",
            ],
        ),
    ] {
        let status = Command::new(ffmpeg)
            .args(["-v", "error", "-f", "lavfi", "-i", "testsrc=d=2:s=320x180"])
            .args(["-f", "lavfi", "-i", "sine=d=2"])
            .args(codecs)
            .arg(media.join(name))
            .status()
            .unwrap();
        assert!(status.success());
    }
    let page = r#"<title>List</title>
        <video><source src="one.mp4" type="video/mp4"></video>
        <video><source src="two.mp4" type="video/mp4"></video>
        <audio><source src="three.m4a" type="audio/mp4"></audio>
        <audio><source src="four.mpd" type="application/dash+xml"></audio>
        <video><source src="missing.mp4" type="video/mp4"></video>"#;
    let period = r#"<Period duration="PT2S"><AdaptationSet mimeType="audio/mp4">
        <Representation id="1" codecs="mp4a.40.2" bandwidth="69000"><SegmentList duration="2">
        <SegmentURL media="part.m4a"/></SegmentList></Representation></AdaptationSet></Period>"#;
    let manifest = format!(
        r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static">{period}{period}</MPD>"#
    );
    std::fs::write(media.join("four.mpd"), manifest).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let (media, log) = (media.to_path_buf(), requests.clone());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut first = String::new();
            let _ = reader.read_line(&mut first);
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok_and(|read| read > 2) {
                line.clear();
            }
            let mut words = first.split_whitespace();
            let (method, path) = (words.next().unwrap_or(""), words.next().unwrap_or(""));
            let (folder, name) = path.rsplit_once('/').unwrap_or_default();
            let (kind, body) = if name == "list.html" {
                ("text/html", Some(page.as_bytes().to_vec()))
            } else {
                log.lock().unwrap().push(name.to_owned());
                ("video/mp4", std::fs::read(media.join(name)).ok())
            };
            let status = if body.is_some() {
                "200 OK"
            } else {
                "404 Not Found"
            };
            let body = body.unwrap_or_default();
            let _ = write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            if method == "HEAD" {
                continue;
            }
            if folder == "/slow" && name.ends_with(".mp4") {
                let _ = stream.write_all(&body[..body.len() / 2]);
                let _ = stream.flush();
                // Kept open: the download waits until it is cancelled.
                std::mem::forget(stream);
            } else {
                let _ = stream.write_all(&body);
            }
        }
    });
    (format!("http://{address}/list.html"), requests)
}

/// yt-dlp takes a video with the right name for its download and deletes it after
/// converting it. Only the real engine can show that ours survive.
#[tokio::test]
async fn converting_playlists_leave_existing_videos_alone() {
    let Some(engine) = bundled_engine() else {
        return;
    };
    let ffmpeg = bundled_ffmpeg(&engine);
    let media = tempfile::tempdir().unwrap();
    let (link, requests) = serve_playlist(&ffmpeg, media.path());
    let slow_link = link.replace("/list.html", "/slow/list.html");
    let settings = AppSettings {
        ffmpeg_path: Some(ffmpeg.to_string_lossy().into_owned()),
        ..AppSettings::default()
    };

    let audio = |audio_format| DownloadOptions {
        mode: MediaMode::Audio,
        audio_format,
        ..DownloadOptions::default()
    };
    let video = |container| DownloadOptions {
        mode: MediaMode::Custom,
        custom_format: Some("b/ba".into()),
        container: Some(container),
        ..DownloadOptions::default()
    };
    for (options, extension, start) in [
        (audio(AudioFormat::Mp3), "mp3", None),
        (audio(AudioFormat::Best), "m4a", Some((4, "ftyp"))),
        (video(VideoContainer::Mkv), "mkv", Some((0, "\x1aE"))),
    ] {
        let folder = tempfile::tempdir().unwrap();
        let videos = ["list-1.mp4", "list-2.mp4"].map(|name| folder.path().join(name));
        for video in &videos {
            std::fs::copy(media.path().join("one.mp4"), video).unwrap();
        }
        let original = std::fs::read(&videos[0]).unwrap();
        let unchanged = || {
            videos
                .iter()
                .all(|video| std::fs::read(video).is_ok_and(|bytes| bytes == original))
        };
        let mut value = request(folder.path(), &slow_link, true);
        value.filename_template = "%(id)s.%(ext)s".into();
        value.options = options;
        // Adding tags would write the files again and hide a wrong type.
        value.options.embed_metadata = false;

        // Cancelled during a download.
        let cancel = CancellationToken::new();
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let plan = build_download_args(&value, &settings).unwrap();
        let started = tokio::spawn({
            let cancel = cancel.clone();
            async move {
                while let Some(event) = receiver.recv().await {
                    if matches!(event, RunnerEvent::Progress(_)) {
                        cancel.cancel();
                    }
                }
            }
        });
        let outcome = run_download(&engine, plan, cancel, sender).await.unwrap();
        started.await.unwrap();
        assert!(outcome.cancelled, "{:?}", outcome.diagnostics);
        assert!(unchanged(), "after cancelling as {extension}");
        discard_leftovers(&value).await;
        assert_eq!(files_in(folder.path()), ["list-1.mp4", "list-2.mp4"]);

        // The last item is missing, so the run fails after saving the others.
        value.url = link.clone();
        let data = tempfile::tempdir().unwrap();
        let store = FinishedStore::new(data.path().into());
        let mut plan = build_download_args(&value, &settings).unwrap();
        plan.finished = store.begin(FIRST_RUN, &value, &settings);
        let (outcome, _) = run(&engine, plan).await;
        assert!(outcome.error.is_some());
        assert!(outcome.output_created);
        assert!(unchanged(), "after a failure as {extension}");
        let saved = [1, 2, 3, 4].map(|item| format!("list-{item}.{extension}"));
        let mut expected = Vec::from(saved.clone());
        expected.extend(["list-1.mp4".into(), "list-2.mp4".into()]);
        expected.sort();
        assert_eq!(files_in(folder.path()), expected);

        if let Some((offset, start)) = start {
            for name in &saved {
                let bytes = std::fs::read(folder.path().join(name)).unwrap();
                let found = &bytes[offset..offset + start.len()];
                assert_eq!(found, start.as_bytes(), "{name} has another type");
            }
        }

        // A retry requests only what is not there yet.
        std::fs::remove_file(folder.path().join(&saved[1])).unwrap();
        requests.lock().unwrap().clear();
        store.carry_over(FIRST_RUN, RETRY);
        let mut plan = build_download_args(&value, &settings).unwrap();
        plan.finished = store.begin(RETRY, &value, &settings);
        run(&engine, plan).await;
        assert!(unchanged(), "after a retry as {extension}");
        assert_eq!(files_in(folder.path()), expected);
        let requested = requests.lock().unwrap().clone();
        assert!(requested.contains(&"two.mp4".into()), "{requested:?}");
        assert!(!requested.contains(&"one.mp4".into()), "{requested:?}");

        // Adding the playlist again keeps the files that are there.
        let kept = folder.path().join(&saved[0]);
        let mut mine = std::fs::read(&kept).unwrap();
        mine.extend(b"mine");
        std::fs::write(&kept, &mine).unwrap();
        let plan = build_download_args(&value, &settings).unwrap();
        run(&engine, plan).await;
        assert!(unchanged(), "after a repeat as {extension}");
        assert!(
            std::fs::read(&kept).unwrap() == mine,
            "{extension} replaced"
        );
        assert_eq!(files_in(folder.path()), expected);
    }

    // WebM can't hold these videos. The broken result stays out of the folder,
    // where a retry would take it for a finished file.
    let folder = tempfile::tempdir().unwrap();
    let mine = folder.path().join("list-1.mp4");
    std::fs::copy(media.path().join("two.mp4"), &mine).unwrap();
    let mut value = request(folder.path(), &link, true);
    value.filename_template = "%(id)s.%(ext)s".into();
    value.options = video(VideoContainer::Webm);
    let plan = build_download_args(&value, &settings).unwrap();
    let (outcome, _) = run(&engine, plan).await;
    assert!(outcome.error.is_some());
    discard_leftovers(&value).await;
    assert_eq!(files_in(folder.path()), ["list-1.mp4"]);
    let original = std::fs::read(media.path().join("two.mp4")).unwrap();
    assert!(std::fs::read(&mine).unwrap() == original);
}
