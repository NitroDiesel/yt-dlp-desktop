#[cfg(windows)]
use std::process::Stdio;

use tokio::process::Command;

#[cfg(windows)]
const BACKGROUND_PROCESS_FLAGS: u32 = windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

#[cfg(windows)]
const GROUPED_BACKGROUND_PROCESS_FLAGS: u32 =
    BACKGROUND_PROCESS_FLAGS | windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP;

pub(crate) fn configure_background_process(command: &mut Command) {
    #[cfg(windows)]
    command.creation_flags(BACKGROUND_PROCESS_FLAGS);

    #[cfg(not(windows))]
    let _ = command;
}

pub(crate) fn configure_grouped_background_process(command: &mut Command) {
    #[cfg(windows)]
    command.creation_flags(GROUPED_BACKGROUND_PROCESS_FLAGS);

    #[cfg(unix)]
    unsafe {
        command.pre_exec(|| {
            if libc::setpgid(0, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

/// Windows: puts a download, analysis, or conversion process in a job object
/// that closes with the app. The system then ends it, and anything it started
/// such as FFmpeg, even when the app crashes or is ended from Task Manager.
/// Elsewhere a no-op; exiting stops running downloads instead.
#[cfg(windows)]
pub(crate) fn tie_to_app(child: &tokio::process::Child) {
    if let (Some(job), Some(process)) = (app_job(), child.raw_handle()) {
        // SAFETY: both handles are valid; the child was just spawned and not reaped.
        unsafe {
            windows_sys::Win32::System::JobObjects::AssignProcessToJobObject(
                job as windows_sys::Win32::Foundation::HANDLE,
                process as windows_sys::Win32::Foundation::HANDLE,
            );
        }
    }
}

#[cfg(not(windows))]
pub(crate) fn tie_to_app(_child: &tokio::process::Child) {}

/// The app-wide kill-on-close job object, created on first use and kept open
/// for the life of the process.
#[cfg(windows)]
fn app_job() -> Option<usize> {
    use windows_sys::Win32::System::JobObjects::{
        CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation, SetInformationJobObject,
    };
    static JOB: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    *JOB.get_or_init(|| {
        // SAFETY: plain Win32 calls with a zeroed limits struct of the right size.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return None;
            }
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let set = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const limits).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            (set != 0).then_some(job as usize)
        }
    })
}

/// Windowless console processes ignore a graceful `taskkill`, so Windows always
/// forces; `graceful` matters only on Unix.
#[cfg(windows)]
pub(crate) async fn terminate_process_tree(pid: u32, _graceful: bool) {
    let args = [
        "/PID".to_string(),
        pid.to_string(),
        "/T".into(),
        "/F".into(),
    ];
    let mut command = Command::new("taskkill.exe");
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    configure_background_process(&mut command);
    let _ = command.status().await;
}

#[cfg(unix)]
pub(crate) async fn terminate_process_tree(pid: u32, graceful: bool) {
    unsafe {
        libc::kill(
            -(pid as i32),
            if graceful {
                libc::SIGINT
            } else {
                libc::SIGKILL
            },
        );
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn background_processes_never_create_console_windows() {
        let no_window = windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        let new_group = windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP;

        assert_ne!(BACKGROUND_PROCESS_FLAGS & no_window, 0);
        assert_ne!(GROUPED_BACKGROUND_PROCESS_FLAGS & no_window, 0);
        assert_ne!(GROUPED_BACKGROUND_PROCESS_FLAGS & new_group, 0);
    }

    #[tokio::test]
    async fn spawned_processes_join_the_kill_on_close_job() {
        let mut command = Command::new("cmd.exe");
        command
            .args(["/C", "ping -n 30 127.0.0.1 >NUL"])
            .kill_on_drop(true);
        configure_background_process(&mut command);
        let mut child = command.spawn().unwrap();
        tie_to_app(&child);

        let mut inside = 0;
        // SAFETY: valid handles for a live child and the app job.
        unsafe {
            windows_sys::Win32::System::JobObjects::IsProcessInJob(
                child.raw_handle().unwrap() as windows_sys::Win32::Foundation::HANDLE,
                app_job().unwrap() as windows_sys::Win32::Foundation::HANDLE,
                &mut inside,
            );
        }
        assert_ne!(inside, 0);
        child.kill().await.unwrap();
    }
}
