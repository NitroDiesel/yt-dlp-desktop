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
    domain::{AppSettings, DownloadOptions, DownloadRequest, MediaMode},
    integration::{
        dependencies::DependencyManager,
        yt_dlp::{
            DownloadPlan, FinishedStore, RunnerEvent, RunnerOutcome, build_download_args,
            run_download,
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
    for is_playlist in [false, true] {
        let folder = tempfile::tempdir().unwrap();
        let mut request = request(
            folder.path(),
            "https://example.test/combined-only",
            is_playlist,
        );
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
