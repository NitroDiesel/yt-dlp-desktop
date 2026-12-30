use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex, MutexGuard, OnceLock},
};

use serde_json::Value;
use tokio::{
    process::Command,
    time::{Duration, timeout},
};
use tokio_util::sync::CancellationToken;

use crate::{
    domain::DownloadProgress,
    error::{AppError, AppResult},
    integration::{
        child_output::{drain, read_lines},
        process::{configure_grouped_background_process, terminate_process_tree},
    },
};

use super::{
    args::DownloadPlan,
    finished_items::FinishedItems,
    parser::{ProtocolEvent, parse_protocol_line},
    probe::redact,
    staging::StagingFolder,
};

/// yt-dlp's exit code for "stopped because --max-downloads was reached".
const MAX_DOWNLOADS_REACHED: i32 = 101;
const MAX_DIAGNOSTIC_LINES: usize = 250;
const MAX_DIAGNOSTIC_CHARS: usize = 1000;

#[derive(Debug, Clone)]
pub enum RunnerEvent {
    Progress(DownloadProgress),
    PostProcess(String),
    Output { path: String, title: Option<String> },
    Diagnostic(String),
}

#[derive(Debug)]
pub struct RunnerOutcome {
    pub cancelled: bool,
    pub output_path: Option<String>,
    /// True when this job downloaded `output_path`. False when yt-dlp reported a
    /// file that was already there, which happens only for playlist items.
    pub output_created: bool,
    pub title: Option<String>,
    pub diagnostics: Vec<String>,
    pub error: Option<String>,
}

pub async fn run_download(
    executable: &Path,
    plan: impl Into<DownloadPlan>,
    cancel: CancellationToken,
    events: tokio::sync::mpsc::UnboundedSender<RunnerEvent>,
) -> AppResult<RunnerOutcome> {
    let mut plan = plan.into();
    let audio_fallback = plan.audio_fallback.take();
    let (mut outcome, mut trusted) = run_once(executable, plan.clone(), &cancel, &events).await?;
    if let Some(args) = audio_fallback
        && !outcome.cancelled
        && outcome.output_path.is_none()
        && outcome
            .diagnostics
            .iter()
            .any(|line| line.contains("Requested format is not available"))
    {
        plan.args = args;
        (outcome, trusted) = run_once(executable, plan.clone(), &cancel, &events).await?;
    }
    if trusted || outcome.cancelled {
        return Ok(outcome);
    }
    plan.finished = plan
        .finished
        .map(|finished| Arc::new(finished.without_skipping()));
    Ok(run_once(executable, plan, &cancel, &events).await?.0)
}

/// Returns false with the outcome when yt-dlp may have skipped an item that was
/// never downloaded: given a list, it also adds every item it finishes, and then
/// skips later ones with the same key. That is only right for unique keys.
async fn run_once(
    executable: &Path,
    plan: DownloadPlan,
    cancel: &CancellationToken,
    events: &tokio::sync::mpsc::UnboundedSender<RunnerEvent>,
) -> AppResult<(RunnerOutcome, bool)> {
    let playlist = plan
        .staging
        .as_ref()
        .is_some_and(|options| options.playlist);
    let log = Arc::new(Log {
        state: Mutex::default(),
        events: events.clone(),
        staged: plan.staging.is_some() && !playlist,
        work_folder: OnceLock::new(),
        finished: plan.finished.clone(),
    });
    let staging = match (&plan.destination, plan.staging) {
        (Some(destination), Some(options)) => {
            match StagingFolder::claim(destination, options).await {
                Ok(folder) => Some(folder),
                Err(error) => {
                    log.diagnostic(&format!(
                        "The download could not start in the destination: {error}"
                    ));
                    let category = file_error_category(&error, destination).await;
                    return Ok((log.outcome(false, Some(category)), true));
                }
            }
        }
        _ => None,
    };
    let mut command = Command::new(executable);
    if let Some(folder) = staging
        .as_ref()
        .filter(|_| !playlist)
        .map(StagingFolder::path)
        .or(plan.destination.as_deref())
    {
        command.arg("-P").arg(folder);
    }
    if let Some(folder) = staging.as_ref().filter(|_| playlist) {
        let mut temporary = OsString::from("temp:");
        temporary.push(folder.path());
        command.arg("-P").arg(temporary);
        let _ = log.work_folder.set(folder.path().to_path_buf());
    }
    let skip_list = plan.finished.as_deref().and_then(FinishedItems::skip_list);
    if let Some(list) = skip_list {
        // Without quiet mode yt-dlp names each item it skips, on stdout.
        command.args(["--no-quiet", "--download-archive"]).arg(list);
    }
    command
        .args(plan.args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    configure_grouped_background_process(&mut command);
    let mut child = command
        .spawn()
        .map_err(|e| AppError::Process(e.to_string()))?;
    crate::integration::process::tie_to_app(&child);
    let pid = child.id().ok_or_else(|| {
        AppError::Process("The download process has no process identifier".into())
    })?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| AppError::Process("yt-dlp stdout is unavailable".into()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| AppError::Process("yt-dlp stderr is unavailable".into()))?;
    let stdout_log = log.clone();
    let stdout_task = tokio::spawn(read_lines(stdout, move |line| stdout_log.line(&line, true)));
    let stderr_log = log.clone();
    let stderr_task = tokio::spawn(read_lines(stderr, move |line| {
        stderr_log.line(&line, false)
    }));
    let status = tokio::select! {
        status = child.wait() => Some(status?),
        _ = cancel.cancelled() => {
            terminate_process_tree(pid, true).await;
            if timeout(Duration::from_secs(2), child.wait()).await.is_err() {
                terminate_process_tree(pid, false).await;
                let _ = child.wait().await;
            }
            None
        }
    };
    tokio::join!(drain(pid, stdout_task), drain(pid, stderr_task));

    let Some(status) = status else {
        if let Some(folder) = &staging {
            folder.remove_if_empty().await;
        }
        return Ok((log.outcome(true, None), true));
    };
    let reported = log.lock().outputs.clone();
    let complete = status.success()
        || (plan.max_downloads
            && status.code() == Some(MAX_DOWNLOADS_REACHED)
            && !reported.is_empty());
    let mut error = (!complete).then(|| classify_error(&log.lock().diagnostics));
    if error.as_deref() == Some(DESTINATION_PERMISSION)
        && let Some(destination) = &plan.destination
        && is_unreachable(destination).await
    {
        error = Some(FOLDER_UNAVAILABLE.into());
    }
    if let Some(folder) = &staging {
        if playlist && complete {
            folder.remove().await;
        } else if !playlist && (complete || !reported.is_empty()) {
            match folder.publish(&reported, complete).await {
                Ok(Some(path)) => log.published(path),
                Ok(None) => {}
                Err(problem) => {
                    log.diagnostic(&format!(
                        "The finished download could not be moved into the destination: {problem}"
                    ));
                    error = Some(match &plan.destination {
                        Some(destination) => file_error_category(&problem, destination).await,
                        None => "download_failed".into(),
                    });
                }
            }
        } else {
            folder.remove_if_empty().await;
        }
    }
    let current = if let Some(items) = plan
        .finished
        .clone()
        .filter(|items| items.skip_list().is_some())
    {
        tokio::task::spawn_blocking(move || items.still_current())
            .await
            .unwrap_or(false)
    } else {
        true
    };
    let mut outcome = log.outcome(false, error);
    let state = log.lock();
    // A run without any result, such as a playlist that is now empty, is judged
    // without the list as well.
    let trusted = skip_list.is_none()
        || current
            && !state.ambiguous_item
            && (outcome.error.is_some() || !state.outputs.is_empty() || state.skipped.is_some());
    if outcome.error.is_none() && outcome.output_path.is_none() {
        outcome.output_path = state
            .skipped
            .as_ref()
            .map(|path| path.to_string_lossy().into_owned());
    }
    Ok((outcome, trusted))
}

/// What the child reported so far, shared by the stdout and stderr readers.
struct Log {
    state: Mutex<LogState>,
    events: tokio::sync::mpsc::UnboundedSender<RunnerEvent>,
    /// Reported files are still in the staging folder, so they are announced
    /// only once they have been moved.
    staged: bool,
    /// Where a converting playlist's files are kept until yt-dlp moves them out.
    work_folder: OnceLock<PathBuf>,
    finished: Option<Arc<FinishedItems>>,
}

#[derive(Default)]
struct LogState {
    /// Files as yt-dlp reported them.
    outputs: Vec<String>,
    output_path: Option<String>,
    output_created: bool,
    /// ID of the item whose bytes arrived last, until its file is reported.
    transferred: Option<Value>,
    /// A finished item whose key may also belong to another item.
    ambiguous_item: bool,
    /// File of the last item yt-dlp reported as skipped.
    skipped: Option<PathBuf>,
    title: Option<String>,
    diagnostics: Vec<String>,
}

impl Log {
    fn lock(&self) -> MutexGuard<'_, LogState> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// Takes the plain messages yt-dlp prints to stdout when it has a skip list.
    fn skipped(&self, line: &str) -> bool {
        let Some(finished) = self
            .finished
            .as_ref()
            .filter(|finished| finished.skip_list().is_some())
        else {
            return false;
        };
        if let Some(file) = finished.skipped_file(line) {
            self.lock().skipped = Some(file);
        } else if line.ends_with("has already been recorded in the archive") {
            self.lock().ambiguous_item = true;
        }
        true
    }

    /// Handles a line from either pipe: yt-dlp writes download progress to stdout
    /// but post-processing progress to stderr.
    fn line(&self, line: &str, stdout: bool) {
        match parse_protocol_line(line) {
            Ok(Some(ProtocolEvent::Download { progress, id })) => {
                // A file that already exists is reported as finished without a
                // downloaded size.
                if progress.downloaded_bytes.is_some() {
                    self.lock().transferred = Some(id);
                }
                let _ = self.events.send(RunnerEvent::Progress(progress));
            }
            Ok(Some(ProtocolEvent::PostProcess { stage, .. })) => {
                let _ = self.events.send(RunnerEvent::PostProcess(stage));
            }
            Ok(Some(ProtocolEvent::AfterMove {
                filepath,
                title,
                item,
            })) => {
                // When the destination already has a file with this name, yt-dlp
                // reports that one and leaves its own behind.
                let existed = self
                    .work_folder
                    .get()
                    .zip(Path::new(&filepath).file_name())
                    .is_some_and(|(folder, name)| std::fs::remove_file(folder.join(name)).is_ok());
                let mut state = self.lock();
                state.outputs.push(filepath.clone());
                state.title = title.clone();
                if !self.staged {
                    state.output_path = Some(filepath.clone());
                    state.output_created =
                        state.transferred.take().as_ref() == Some(&item.id) && !existed;
                    state.ambiguous_item |= !item.is_unique();
                    let created = state.output_created;
                    // The destination may be on a slow drive. Keep the other
                    // pipe and the runner free while checking the file.
                    drop(state);
                    if let Some(finished) = &self.finished
                        && created
                    {
                        finished.add(&item, Path::new(&filepath));
                    }
                    let _ = self.events.send(RunnerEvent::Output {
                        path: filepath,
                        title,
                    });
                }
            }
            Ok(None) if stdout && self.skipped(line) => {}
            Ok(None) => self.diagnostic(line),
            Err(error) => self.diagnostic(&format!("Progress record ignored: {error}")),
        }
    }

    /// The only way into the stored diagnostics, so nothing skips redaction.
    fn diagnostic(&self, line: &str) {
        let line: String = redact(line).chars().take(MAX_DIAGNOSTIC_CHARS).collect();
        let mut state = self.lock();
        if state.diagnostics.len() >= MAX_DIAGNOSTIC_LINES {
            state.diagnostics.remove(0);
        }
        state.diagnostics.push(line.clone());
        let _ = self.events.send(RunnerEvent::Diagnostic(line));
    }

    fn published(&self, path: PathBuf) {
        let path = path.to_string_lossy().into_owned();
        let mut state = self.lock();
        state.output_path = Some(path.clone());
        state.output_created = true;
        let _ = self.events.send(RunnerEvent::Output {
            path,
            title: state.title.clone(),
        });
    }

    fn outcome(&self, cancelled: bool, error: Option<String>) -> RunnerOutcome {
        let state = self.lock();
        RunnerOutcome {
            cancelled,
            output_path: state.output_path.clone(),
            output_created: state.output_created,
            title: state.title.clone(),
            diagnostics: state.diagnostics.clone(),
            error,
        }
    }
}

const DESTINATION_PERMISSION: &str = "destination_permission";
/// The download folder is gone, usually because its drive is disconnected.
pub const FOLDER_UNAVAILABLE: &str = "folder_unavailable";

/// True when the folder doesn't answer. One that only refuses access is there.
async fn is_unreachable(folder: &Path) -> bool {
    match tokio::fs::metadata(folder).await {
        Ok(metadata) => !metadata.is_dir(),
        Err(error) => error.kind() != std::io::ErrorKind::PermissionDenied,
    }
}

/// macOS and Linux refuse to create the folder of a disconnected drive, so a
/// missing folder is checked first and not reported as a permission problem.
async fn file_error_category(error: &std::io::Error, destination: &Path) -> String {
    match error.kind() {
        std::io::ErrorKind::StorageFull => "disk_full",
        _ if is_unreachable(destination).await => FOLDER_UNAVAILABLE,
        std::io::ErrorKind::PermissionDenied => DESTINATION_PERMISSION,
        _ => "download_failed",
    }
    .into()
}

fn classify_error(lines: &[String]) -> String {
    let text = lines.join("\n").to_lowercase();
    if text.contains("unsupported url") {
        "unsupported_site"
    } else if text.contains("private") || text.contains("sign in") || text.contains("login") {
        "authentication_required"
    } else if text.contains("http error 429") || text.contains("rate limit") {
        "rate_limited"
    } else if text.contains("no space left") || text.contains("disk full") {
        "disk_full"
    } else if text.contains("permission denied") || text.contains("unable to create directory") {
        DESTINATION_PERMISSION
    } else if text.contains("ffmpeg") || text.contains("ffprobe") {
        "post_processing_failure"
    } else if text.contains("timed out") || text.contains("network") {
        "network_failure"
    } else {
        "download_failed"
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostics_from_either_pipe_are_redacted_and_bounded() {
        let (events, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let log = Log {
            state: Mutex::default(),
            events,
            staged: false,
            work_folder: OnceLock::new(),
            finished: None,
        };
        log.line("fetching access_token=private-value", false);
        log.line(&"x".repeat(100_000), false);
        for index in 0..MAX_DIAGNOSTIC_LINES {
            log.diagnostic(&index.to_string());
        }
        while let Ok(RunnerEvent::Diagnostic(line)) = receiver.try_recv() {
            assert!(!line.contains("private-value"));
            assert!(line.len() <= MAX_DIAGNOSTIC_CHARS);
        }
        assert_eq!(log.lock().diagnostics.len(), MAX_DIAGNOSTIC_LINES);
    }

    #[tokio::test]
    async fn a_folder_that_could_not_be_created_is_checked_for_its_drive() {
        for line in [
            "ERROR: unable to create directory [Errno 13] Permission denied: '/Volumes/Gone'",
            "ERROR: unable to create directory [WinError 3] The system cannot find the path",
        ] {
            assert_eq!(classify_error(&[line.into()]), DESTINATION_PERMISSION);
        }
        let folder = tempfile::tempdir().unwrap();
        assert!(!is_unreachable(folder.path()).await);
        assert!(is_unreachable(&folder.path().join("gone")).await);
    }
}
