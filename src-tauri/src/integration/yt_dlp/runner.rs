use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::{ExitStatus, Stdio},
    sync::{Arc, Mutex, MutexGuard},
};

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
    clip::{ClipCut, Cut, OwnedFolder},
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
    let plan = plan.into();
    let log = Arc::new(Log {
        state: Mutex::default(),
        events,
        staged: plan.staging.is_some(),
    });
    let staging = match (&plan.destination, plan.staging) {
        (Some(destination), Some(options)) => {
            match StagingFolder::claim(destination, options).await {
                Ok(folder) => Some(folder),
                Err(error) => {
                    log.diagnostic(&format!(
                        "The download could not start in the destination: {error}"
                    ));
                    return Ok(log.outcome(false, Some(file_error_category(&error))));
                }
            }
        }
        _ => None,
    };
    let folder = staging
        .as_ref()
        .map(StagingFolder::path)
        .or(plan.destination.as_deref());
    let status = match (&plan.clip, staging.as_ref()) {
        (Some(clip), Some(staged)) => {
            let folder = staged.path();
            match copy_and_cut(executable, folder, &plan.args, clip, &cancel, &log).await? {
                ClipResult::Finished(status) => status,
                ClipResult::StartOver if cancel.is_cancelled() => None,
                ClipResult::StartOver => {
                    log.lock().outputs.clear();
                    let args = &clip.fallback_args;
                    run_engine(executable, Some(folder), args, &cancel, &log).await?
                }
            }
        }
        (Some(clip), None) => {
            run_engine(executable, folder, &clip.fallback_args, &cancel, &log).await?
        }
        (None, _) => run_engine(executable, folder, &plan.args, &cancel, &log).await?,
    };

    let Some(status) = status else {
        if let Some(folder) = &staging {
            folder.remove_if_empty().await;
        }
        return Ok(log.outcome(true, None));
    };
    let reported = log.lock().outputs.clone();
    let complete = status.success()
        || (plan.max_downloads
            && status.code() == Some(MAX_DOWNLOADS_REACHED)
            && !reported.is_empty());
    let mut error = (!complete).then(|| classify_error(&log.lock().diagnostics));
    if let Some(folder) = &staging {
        if complete || !reported.is_empty() {
            match folder.publish(&reported, complete).await {
                Ok(Some(path)) => log.published(path),
                Ok(None) => {}
                Err(problem) => {
                    log.diagnostic(&format!(
                        "The finished download could not be moved into the destination: {problem}"
                    ));
                    error = Some(file_error_category(&problem));
                }
            }
        } else {
            folder.remove_if_empty().await;
        }
    }
    Ok(log.outcome(false, error))
}

enum ClipResult {
    /// The exact clip is in the job's folder, the download failed, or (`None`)
    /// it was cancelled.
    Finished(Option<ExitStatus>),
    /// Download the clip again and let yt-dlp cut it.
    StartOver,
}

/// Lets yt-dlp copy the section into a folder of its own and makes it exact. The
/// job's folder receives it only then.
async fn copy_and_cut(
    executable: &Path,
    job_folder: &Path,
    args: &[OsString],
    clip: &ClipCut,
    cancel: &CancellationToken,
    log: &Arc<Log>,
) -> AppResult<ClipResult> {
    let start_over = |error: std::io::Error| {
        log.diagnostic(&format!(
            "The clip could not be cut after the download, so yt-dlp cuts it: {error}"
        ));
        Ok(ClipResult::StartOver)
    };
    let folder = match OwnedFolder::for_copy(job_folder).await {
        Ok(folder) => folder,
        Err(error) => return start_over(error),
    };
    let Some(status) = run_engine(executable, Some(folder.path()), args, cancel, log).await? else {
        return Ok(ClipResult::Finished(None));
    };
    let files = std::mem::take(&mut log.lock().outputs);
    if !status.success() {
        // FFmpeg, which downloads clips, can fail to copy what it can encode.
        let copying = log.lock().diagnostics.iter().any(|line| {
            [
                "ffmpeg exited with code",
                "unable to open",
                "Postprocessing:",
            ]
            .iter()
            .any(|text| line.contains(text))
        });
        return Ok(if copying {
            ClipResult::StartOver
        } else {
            ClipResult::Finished(Some(status))
        });
    }
    let _ = log
        .events
        .send(RunnerEvent::PostProcess("Cutting the clip".into()));
    let (result, output) = match folder.finish(&files, clip, cancel).await {
        Ok(finished) => finished,
        Err(error) => return start_over(error),
    };
    match result {
        Cut::Joined => {}
        Cut::Encoded(reason) => {
            log.diagnostic(&format!("The whole clip was encoded again: {reason}"));
        }
        Cut::Cancelled => return Ok(ClipResult::Finished(None)),
    }
    log.lock()
        .outputs
        .push(output.to_string_lossy().into_owned());
    Ok(ClipResult::Finished(Some(status)))
}

/// Runs yt-dlp to the end; `None` when cancelled.
async fn run_engine(
    executable: &Path,
    folder: Option<&Path>,
    args: &[OsString],
    cancel: &CancellationToken,
    log: &Arc<Log>,
) -> AppResult<Option<ExitStatus>> {
    let mut command = Command::new(executable);
    if let Some(folder) = folder {
        command.arg("-P").arg(folder);
    }
    command
        .args(args)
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
    let stdout_task = tokio::spawn(read_lines(stdout, move |line| stdout_log.line(&line)));
    let stderr_log = log.clone();
    let stderr_task = tokio::spawn(read_lines(stderr, move |line| stderr_log.line(&line)));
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
    drain(pid, stdout_task).await;
    drain(pid, stderr_task).await;
    Ok(status)
}

/// What the child reported so far, shared by the stdout and stderr readers.
struct Log {
    state: Mutex<LogState>,
    events: tokio::sync::mpsc::UnboundedSender<RunnerEvent>,
    /// Reported files are still in the staging folder, so they are announced
    /// only once they have been moved.
    staged: bool,
}

#[derive(Default)]
struct LogState {
    /// Files as yt-dlp reported them.
    outputs: Vec<String>,
    output_path: Option<String>,
    output_created: bool,
    /// Bytes arrived since the previous reported file.
    transferred: bool,
    title: Option<String>,
    diagnostics: Vec<String>,
}

impl Log {
    fn lock(&self) -> MutexGuard<'_, LogState> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    /// Handles a line from either pipe: yt-dlp writes download progress to stdout
    /// but post-processing progress to stderr.
    fn line(&self, line: &str) {
        match parse_protocol_line(line) {
            Ok(Some(ProtocolEvent::Download(progress))) => {
                // A file that already exists is reported as finished without a
                // downloaded size.
                self.lock().transferred |= progress.downloaded_bytes.is_some();
                let _ = self.events.send(RunnerEvent::Progress(progress));
            }
            Ok(Some(ProtocolEvent::PostProcess { stage, .. })) => {
                let _ = self.events.send(RunnerEvent::PostProcess(stage));
            }
            Ok(Some(ProtocolEvent::AfterMove { filepath, title })) => {
                let mut state = self.lock();
                state.outputs.push(filepath.clone());
                state.title = title.clone();
                if !self.staged {
                    state.output_path = Some(filepath.clone());
                    state.output_created = std::mem::take(&mut state.transferred);
                    let _ = self.events.send(RunnerEvent::Output {
                        path: filepath,
                        title,
                    });
                }
            }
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

fn file_error_category(error: &std::io::Error) -> String {
    match error.kind() {
        std::io::ErrorKind::PermissionDenied => "destination_permission",
        std::io::ErrorKind::StorageFull => "disk_full",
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
    } else if text.contains("permission denied") {
        "destination_permission"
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
        };
        log.line("fetching access_token=private-value");
        log.line(&"x".repeat(100_000));
        for index in 0..MAX_DIAGNOSTIC_LINES {
            log.diagnostic(&index.to_string());
        }
        while let Ok(RunnerEvent::Diagnostic(line)) = receiver.try_recv() {
            assert!(!line.contains("private-value"));
            assert!(line.len() <= MAX_DIAGNOSTIC_CHARS);
        }
        assert_eq!(log.lock().diagnostics.len(), MAX_DIAGNOSTIC_LINES);
    }
}
