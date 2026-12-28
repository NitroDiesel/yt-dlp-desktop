use std::{
    path::{Path, PathBuf},
    process::Stdio,
};

use tokio::process::Command;

use crate::error::{AppError, AppResult};

/// Moves a file to the Recycle Bin (Windows) or Trash (macOS and Linux), so it can
/// be restored.
pub async fn move_to_trash(path: PathBuf) -> AppResult<()> {
    tokio::task::spawn_blocking(move || trash::delete(&path))
        .await
        .map_err(|error| AppError::Process(error.to_string()))?
        .map_err(|error| {
            AppError::Process(format!("The file couldn't be moved to the trash: {error}"))
        })
}

pub async fn open_path(path: &Path) -> AppResult<()> {
    if !path.exists() {
        return Err(AppError::Validation(
            "The downloaded file no longer exists".into(),
        ));
    }
    let mut command = platform_command(path);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    Ok(())
}

/// Shows a downloaded file selected in its folder.
pub async fn reveal_path(path: &Path, folder: &Path) -> AppResult<()> {
    #[cfg(target_os = "linux")]
    {
        // Without a file manager that can select it, open the folder instead.
        let shown = tokio::time::timeout(FILE_MANAGER_TIMEOUT, async {
            select_in_file_manager(&zbus::Connection::session().await?, path).await
        });
        if !matches!(shown.await, Ok(Ok(()))) {
            return open_path(folder).await;
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let Some(mut command) = reveal_command(path) else {
            return open_path(folder).await;
        };
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
    }
    Ok(())
}

#[cfg(windows)]
fn reveal_command(path: &Path) -> Option<Command> {
    let mut command = Command::new("explorer.exe");
    // Explorer parses its own command line: it wants the quotes around the path
    // alone, and would split an unquoted path at a comma. A path can't hold quotes.
    command.raw_arg(select_argument(path)?);
    Some(command)
}

/// None when Explorer can't select the file: it starts, but shows nothing useful.
#[cfg(any(windows, test))]
fn select_argument(path: &Path) -> Option<String> {
    /// Windows' MAX_PATH without the closing null.
    const LONGEST: usize = 259;

    // Explorer doesn't select files given in the `\\?\` form that canonical paths have.
    let text = path.to_str()?;
    let plain = match text.strip_prefix(r"\\?\UNC\") {
        Some(share) => format!(r"\\{share}"),
        None => text.strip_prefix(r"\\?\").unwrap_or(text).to_owned(),
    };
    (plain.encode_utf16().count() <= LONGEST).then(|| format!("/select,\"{plain}\""))
}

#[cfg(target_os = "macos")]
fn reveal_command(path: &Path) -> Option<Command> {
    let mut command = Command::new("open");
    command.arg("-R").arg(path);
    Some(command)
}

/// Starting a file manager can take a moment, but a click must do something.
#[cfg(target_os = "linux")]
const FILE_MANAGER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// The interface file managers share: https://www.freedesktop.org/wiki/Specifications/file-manager-interface/
#[cfg(target_os = "linux")]
async fn select_in_file_manager(connection: &zbus::Connection, path: &Path) -> zbus::Result<()> {
    let uri = url::Url::from_file_path(path)
        .map_err(|()| zbus::Error::Failure("The path is not absolute".into()))?;
    connection
        .call_method(
            Some("org.freedesktop.FileManager1"),
            "/org/freedesktop/FileManager1",
            Some("org.freedesktop.FileManager1"),
            "ShowItems",
            &(vec![uri.as_str()], ""),
        )
        .await?;
    Ok(())
}

#[cfg(windows)]
fn platform_command(path: &Path) -> Command {
    let mut command = Command::new("explorer.exe");
    command.arg(path);
    command
}
#[cfg(target_os = "macos")]
fn platform_command(path: &Path) -> Command {
    let mut command = Command::new("open");
    command.arg(path);
    command
}
#[cfg(all(unix, not(target_os = "macos")))]
fn platform_command(path: &Path) -> Command {
    let mut command = Command::new("xdg-open");
    command.arg(path);
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explorer_selects_paths_with_spaces_and_commas() {
        for (path, argument) in [
            (
                r"\\?\C:\My Videos\One, two.mp4",
                r#"/select,"C:\My Videos\One, two.mp4""#,
            ),
            (
                r"\\?\UNC\server\share\clip.mp4",
                r#"/select,"\\server\share\clip.mp4""#,
            ),
            (r"D:\clip.mp4", r#"/select,"D:\clip.mp4""#),
        ] {
            assert_eq!(select_argument(Path::new(path)).unwrap(), argument);
        }
    }

    #[test]
    fn a_path_too_long_for_explorer_opens_the_folder_instead() {
        let path = |length: usize| format!(r"\\?\C:\{}", "é".repeat(length - 3));
        assert!(select_argument(Path::new(&path(259))).is_some());
        assert!(select_argument(Path::new(&path(260))).is_none());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn finder_selects_the_file() {
        let command = reveal_command(Path::new("/tmp/One, two.mp4")).unwrap();
        let command = command.as_std();
        assert_eq!(command.get_program(), "open");
        assert!(command.get_args().eq(["-R", "/tmp/One, two.mp4"]));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_file_manager_is_asked_to_select_the_file() {
        use tokio::sync::mpsc;

        struct FileManager(mpsc::UnboundedSender<Vec<String>>);
        #[zbus::interface(name = "org.freedesktop.FileManager1")]
        impl FileManager {
            fn show_items(&self, uris: Vec<String>, _startup_id: &str) {
                self.0.send(uris).unwrap();
            }
        }

        let (sender, mut shown) = mpsc::unbounded_channel();
        let (app, desktop) = std::os::unix::net::UnixStream::pair().unwrap();
        let guid = zbus::Guid::generate();
        let desktop = zbus::connection::Builder::unix_stream(desktop)
            .server(guid)
            .p2p()
            .serve_at("/org/freedesktop/FileManager1", FileManager(sender))
            .build();
        let app = zbus::connection::Builder::unix_stream(app).p2p().build();
        let (_desktop, app) = tokio::try_join!(desktop, app).unwrap();

        select_in_file_manager(&app, Path::new("/tmp/One, two #1 é.mp4"))
            .await
            .unwrap();
        assert_eq!(
            shown.recv().await.unwrap(),
            ["file:///tmp/One,%20two%20%231%20%C3%A9.mp4"]
        );
    }
}
