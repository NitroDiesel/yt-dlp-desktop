//! Places finished files without ever replacing one that is already there.

use std::{
    io::{Error, ErrorKind, Result},
    path::{Path, PathBuf},
};

use tokio::{
    fs,
    time::{Duration, sleep},
};

const MAX_NAME_ATTEMPTS: u32 = 10_000;

/// Moves `files` into `directory`. `name` gives each file's name for attempt
/// 1, 2, 3, ...; the first attempt where every name is free is used for all of
/// them. Names are claimed by creating them, so concurrent jobs can't pick the
/// same one. Returns the new paths in order.
pub(crate) async fn move_without_replacing(
    files: &[PathBuf],
    directory: &Path,
    name: impl Fn(&Path, u32) -> String,
) -> Result<Vec<PathBuf>> {
    for attempt in 1..=MAX_NAME_ATTEMPTS {
        let targets = files
            .iter()
            .map(|file| directory.join(name(file, attempt)))
            .collect::<Vec<_>>();
        if !claim(&targets).await? {
            continue;
        }
        for (index, (file, target)) in files.iter().zip(&targets).enumerate() {
            if let Err(error) = rename(file, target).await {
                // Files already moved stay; only the unused claims go.
                release(&targets[index..]).await;
                return Err(error);
            }
        }
        return Ok(targets);
    }
    Err(Error::new(
        ErrorKind::AlreadyExists,
        "Could not choose an unused file name",
    ))
}

async fn claim(targets: &[PathBuf]) -> Result<bool> {
    for (index, target) in targets.iter().enumerate() {
        let claimed = if fs::symlink_metadata(target).await.is_ok() {
            Err(ErrorKind::AlreadyExists.into())
        } else {
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(target)
                .await
        };
        if let Err(error) = claimed {
            release(&targets[..index]).await;
            return if error.kind() == ErrorKind::AlreadyExists {
                Ok(false)
            } else {
                Err(error)
            };
        }
    }
    Ok(true)
}

async fn release(claims: &[PathBuf]) {
    for claim in claims {
        let _ = fs::remove_file(claim).await;
    }
}

/// Renames over `target`. Virus scanners briefly lock new files on Windows, so
/// a refused rename is tried again for a moment.
pub(crate) async fn rename(file: &Path, target: &Path) -> Result<()> {
    let mut attempt = 0;
    loop {
        match fs::rename(file, target).await {
            Err(error)
                if cfg!(windows) && error.kind() == ErrorKind::PermissionDenied && attempt < 10 =>
            {
                attempt += 1;
                sleep(Duration::from_millis(100)).await;
            }
            result => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn numbered(file: &Path, attempt: u32) -> String {
        format!("{attempt} {}", file.file_name().unwrap().to_str().unwrap())
    }

    #[tokio::test]
    async fn skips_a_number_when_any_file_of_the_group_is_taken() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source");
        std::fs::create_dir(&source).unwrap();
        let files = ["a", "b"].map(|name| source.join(name));
        for file in &files {
            std::fs::write(file, "new").unwrap();
        }
        std::fs::write(directory.path().join("1 b"), "old").unwrap();

        let moved = move_without_replacing(&files, directory.path(), numbered)
            .await
            .unwrap();
        assert_eq!(
            moved,
            ["2 a", "2 b"].map(|name| directory.path().join(name))
        );
        assert_eq!(
            std::fs::read_to_string(directory.path().join("1 b")).unwrap(),
            "old"
        );
        assert!(!directory.path().join("1 a").exists());
    }

    #[tokio::test]
    async fn concurrent_moves_never_share_a_name() {
        let directory = tempfile::tempdir().unwrap();
        let moves = (0..8).map(|index| {
            let root = directory.path().to_path_buf();
            async move {
                let source = root.join(format!("source-{index}"));
                std::fs::write(&source, index.to_string()).unwrap();
                let target = move_without_replacing(&[source], &root, |_, attempt| {
                    format!("video {attempt}")
                })
                .await
                .unwrap()
                .remove(0);
                assert_eq!(std::fs::read_to_string(&target).unwrap(), index.to_string());
                target
            }
        });
        let targets = futures::future::join_all(moves).await;
        let unique = targets.iter().collect::<std::collections::HashSet<_>>();
        assert_eq!(unique.len(), 8);
        assert!(targets.iter().all(|target| target.exists()));
    }
}
