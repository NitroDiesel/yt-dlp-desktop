//! A private folder per single-media or converting job, inside the chosen destination.
//!
//! yt-dlp treats a file that already has the right name as its own: it skips
//! the download, post-processes the file in place, and deletes it as the
//! "source" of an audio conversion. Working in a folder that only this job uses
//! keeps every other file out of reach; finished files are moved out afterwards
//! under names that are free. The folder name depends only on the request, so a
//! retry continues the partial download.
//!
//! A playlist that converts its files only downloads and converts them here. yt-dlp moves each finished
//! file to the destination itself, so the items already there can be skipped.

use std::{
    collections::HashSet,
    io,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
};

use tokio::fs;

use super::args::SOURCE_EXTENSION;
use crate::{
    domain::DownloadRequest,
    integration::output_files::{move_without_replacing, rename},
};

static IN_USE: LazyLock<Mutex<HashSet<PathBuf>>> = LazyLock::new(Mutex::default);

#[derive(Debug, Clone)]
pub struct StagingOptions {
    /// Same for every attempt at the same request.
    pub key: String,
    /// The user asked to replace files that already exist.
    pub replace: bool,
    /// Number file names without spaces or parentheses.
    pub restricted: bool,
    /// yt-dlp moves each finished file out itself, and never over another one.
    pub playlist: bool,
}

impl StagingOptions {
    pub fn new(request: &DownloadRequest) -> Self {
        // Thumbnail links are often signed and differ between two analyses.
        let request = DownloadRequest {
            thumbnail: None,
            ..request.clone()
        };
        let identity = serde_json::to_vec(&request).unwrap_or_default();
        // FNV-1a: unlike the standard hasher, stable across app versions.
        let hash = identity.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3_u64)
        });
        Self {
            key: format!("{hash:016x}"),
            replace: request.options.force_overwrites,
            restricted: request.options.restrict_filenames,
            playlist: request.is_playlist,
        }
    }
}

/// Holds the folder for one running job; dropping it lets a retry use it again.
pub struct StagingFolder {
    path: PathBuf,
    destination: PathBuf,
    options: StagingOptions,
}

impl StagingFolder {
    pub async fn claim(destination: &Path, options: StagingOptions) -> io::Result<Self> {
        let path = {
            let mut in_use = IN_USE.lock().unwrap_or_else(|error| error.into_inner());
            (1..)
                .map(|copy| {
                    let suffix = if copy == 1 {
                        String::new()
                    } else {
                        format!("-{copy}")
                    };
                    destination.join(format!(".yt-dlp-desktop-{}{suffix}", options.key))
                })
                .find(|path| in_use.insert(path.clone()))
                .expect("an unbounded range always has a free name")
        };
        let folder = Self {
            path,
            destination: destination.to_path_buf(),
            options,
        };
        fs::create_dir_all(&folder.path).await?;
        if folder.options.playlist {
            folder.remove_unfinished_conversions().await?;
        }
        Ok(folder)
    }

    /// A conversion that was stopped halfway has the name of a finished one, so
    /// yt-dlp would accept it. Only downloads, whole or partial, are continued.
    /// Those of a video and its separate sound are named like "Title.f137.mp4".
    async fn remove_unfinished_conversions(&self) -> io::Result<()> {
        static DOWNLOAD: LazyLock<regex::Regex> = LazyLock::new(|| {
            let source = SOURCE_EXTENSION;
            regex::Regex::new(&format!(r"\.({source}|part|ytdl|part-Frag\d+(\.part)?)$")).unwrap()
        });
        static PART_OF_VIDEO: LazyLock<regex::Regex> =
            LazyLock::new(|| regex::Regex::new(r"\.f[^.]+\.\w+$").unwrap());
        let mut entries = fs::read_dir(&self.path).await?;
        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            // A title can end like that too, but then its source is still there.
            let source = entry.path().with_extension(SOURCE_EXTENSION);
            let download = DOWNLOAD.is_match(&name)
                || PART_OF_VIDEO.is_match(&name) && !fs::try_exists(source).await?;
            if !download && entry.file_type().await?.is_file() {
                fs::remove_file(entry.path()).await?;
            }
        }
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Moves the finished files into the destination and returns the new path
    /// of the last entry in `outputs`, the files yt-dlp reported. A complete
    /// download also clears leftovers; a failed one keeps them for a retry.
    pub async fn publish(&self, outputs: &[String], complete: bool) -> io::Result<Option<PathBuf>> {
        let stems = outputs
            .iter()
            .filter_map(|output| Path::new(output).file_stem()?.to_str().map(str::to_owned))
            .collect::<Vec<_>>();
        let mut finished = Vec::new();
        let mut entries = fs::read_dir(&self.path).await?;
        while let Some(entry) = entries.next_entry().await? {
            if !entry.file_type().await?.is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if !is_leftover(&name, &stems) {
                finished.push(entry.path());
            } else if complete {
                let _ = fs::remove_file(entry.path()).await;
            }
        }
        let moved = if self.options.replace {
            let mut moved = Vec::new();
            for file in &finished {
                let target = self.destination.join(file.file_name().unwrap_or_default());
                rename(file, &target).await?;
                moved.push(target);
            }
            moved
        } else {
            move_without_replacing(&finished, &self.destination, |file, attempt| {
                let name = file.file_name().unwrap_or_default().to_string_lossy();
                numbered_name(&name, &stems, attempt, self.options.restricted)
            })
            .await?
        };
        self.remove_if_empty().await;
        let last = outputs
            .last()
            .and_then(|output| Path::new(output).file_name());
        Ok(finished
            .iter()
            .position(|file| file.file_name() == last)
            .map(|index| moved[index].clone()))
    }

    /// Removes the folder with whatever is left after a complete playlist.
    pub async fn remove(&self) {
        let _ = fs::remove_dir_all(&self.path).await;
    }

    /// Never removes contents, so a partial download survives for a retry.
    pub async fn remove_if_empty(&self) {
        let _ = fs::remove_dir(&self.path).await;
    }
}

impl Drop for StagingFolder {
    fn drop(&mut self) {
        IN_USE
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&self.path);
    }
}

/// Deletes the private folders a stopped download left in its destination, once
/// its entry is gone. Each folder is claimed first, so a job starting the same
/// request meanwhile takes a fresh one instead. Only names this module creates
/// are touched.
pub async fn discard_leftovers(request: &DownloadRequest) {
    let base = format!(".yt-dlp-desktop-{}", StagingOptions::new(request).key);
    let Ok(mut entries) = fs::read_dir(&request.destination).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let name = entry.file_name().to_string_lossy().into_owned();
        let ours = name == base
            || name
                .strip_prefix(base.as_str())
                .and_then(|rest| rest.strip_prefix('-'))
                .is_some_and(|copy| copy.parse::<u32>().is_ok());
        let path = entry.path();
        if !ours || !entry.file_type().await.is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let claimed = IN_USE
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(path.clone());
        if claimed {
            let _ = fs::remove_dir_all(&path).await;
            IN_USE
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .remove(&path);
        }
    }
}

/// Partial files, and single streams or temporary files left by an attempt that
/// stopped before merging.
fn is_leftover(name: &str, stems: &[String]) -> bool {
    static PARTIAL: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"\.(part|ytdl|part-Frag\d+(\.part)?)$").unwrap());
    static INTERMEDIATE: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"^\.(f[\w-]+|temp)\.(mp4|m4v|m4a|webm|weba|mkv|mka|mp3|aac|opus|ogg|flv|mov|3gp|ts)$",
        )
        .unwrap()
    });
    PARTIAL.is_match(name)
        || stems.iter().any(|stem| {
            name.strip_prefix(stem.as_str())
                .is_some_and(|rest| INTERMEDIATE.is_match(rest))
        })
}

/// "Title [id].en.vtt" becomes "Title [id] (2).en.vtt": the number follows the
/// media file's name, so files that belong together keep matching names.
fn numbered_name(name: &str, stems: &[String], attempt: u32, restricted: bool) -> String {
    if attempt == 1 {
        return name.to_owned();
    }
    let split = stems
        .iter()
        .filter(|stem| {
            name.strip_prefix(stem.as_str())
                .is_some_and(|rest| rest.starts_with('.'))
        })
        .map(String::len)
        .max()
        .or_else(|| name.rfind('.').filter(|index| *index > 0))
        .unwrap_or(name.len());
    let (stem, rest) = name.split_at(split);
    if restricted {
        format!("{stem}_{attempt}{rest}")
    } else {
        format!("{stem} ({attempt}){rest}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options() -> StagingOptions {
        StagingOptions {
            key: "test".into(),
            replace: false,
            restricted: false,
            playlist: false,
        }
    }

    #[test]
    fn numbers_companion_files_like_the_media_file() {
        let stems = vec!["A. Title [id]".to_string()];
        for (name, expected) in [
            ("A. Title [id].mp4", "A. Title [id] (2).mp4"),
            ("A. Title [id].en.vtt", "A. Title [id] (2).en.vtt"),
            (
                "A. Title - 001 Intro [id].mp4",
                "A. Title - 001 Intro [id] (2).mp4",
            ),
        ] {
            assert_eq!(numbered_name(name, &stems, 1, false), name);
            assert_eq!(numbered_name(name, &stems, 2, false), expected);
        }
        assert_eq!(
            numbered_name("Title.mp4", &["Title".into()], 3, true),
            "Title_3.mp4"
        );
    }

    #[test]
    fn recognizes_leftovers_but_keeps_french_subtitles() {
        let stems = vec!["T".to_string()];
        for name in ["T.f137.mp4", "T.mp4.part", "T.temp.mp4", "T.f251.webm.ytdl"] {
            assert!(is_leftover(name, &stems), "{name}");
        }
        for name in ["T.mp4", "T.fr.vtt", "T.info.json", "T.jpg"] {
            assert!(!is_leftover(name, &stems), "{name}");
        }
    }

    #[tokio::test]
    async fn publishes_beside_existing_files_and_removes_the_folder() {
        let destination = tempfile::tempdir().unwrap();
        std::fs::write(destination.path().join("T.mp4"), "old").unwrap();
        let folder = StagingFolder::claim(destination.path(), options())
            .await
            .unwrap();
        let output = folder.path().join("T.mp4");
        std::fs::write(&output, "new").unwrap();
        std::fs::write(folder.path().join("T.en.vtt"), "subs").unwrap();
        std::fs::write(folder.path().join("T.f137.mp4"), "stale").unwrap();

        let published = folder
            .publish(&[output.to_string_lossy().into_owned()], true)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(published, destination.path().join("T (2).mp4"));
        assert_eq!(std::fs::read_to_string(&published).unwrap(), "new");
        assert!(destination.path().join("T (2).en.vtt").exists());
        assert_eq!(
            std::fs::read_to_string(destination.path().join("T.mp4")).unwrap(),
            "old"
        );
        assert!(!folder.path().exists());
    }

    #[tokio::test]
    async fn replaces_only_when_asked() {
        let destination = tempfile::tempdir().unwrap();
        std::fs::write(destination.path().join("T.mp4"), "old").unwrap();
        let folder = StagingFolder::claim(
            destination.path(),
            StagingOptions {
                replace: true,
                ..options()
            },
        )
        .await
        .unwrap();
        let output = folder.path().join("T.mp4");
        std::fs::write(&output, "new").unwrap();
        folder
            .publish(&[output.to_string_lossy().into_owned()], true)
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(destination.path().join("T.mp4")).unwrap(),
            "new"
        );
    }

    #[tokio::test]
    async fn running_jobs_never_share_a_folder_and_a_retry_reuses_it() {
        let destination = tempfile::tempdir().unwrap();
        let first = StagingFolder::claim(destination.path(), options())
            .await
            .unwrap();
        let second = StagingFolder::claim(destination.path(), options())
            .await
            .unwrap();
        assert_ne!(first.path(), second.path());
        let path = first.path().to_path_buf();
        drop(first);
        let retry = StagingFolder::claim(destination.path(), options())
            .await
            .unwrap();
        assert_eq!(retry.path(), path);
    }

    #[tokio::test]
    async fn a_playlist_continues_downloads_but_not_conversions() {
        let destination = tempfile::tempdir().unwrap();
        let playlist = StagingOptions {
            playlist: true,
            ..options()
        };
        let folder = StagingFolder::claim(destination.path(), playlist.clone())
            .await
            .unwrap();
        for name in [
            "A.uncut",
            "B.uncut.part",
            "B.uncut.part-Frag3.part",
            "A.mp3",
            "C.jpg",
            "D.f137.mp4",
            "D.f140.m4a.part",
            "E.final.uncut",
            "E.final.mkv",
        ] {
            std::fs::write(folder.path().join(name), "data").unwrap();
        }
        drop(folder);

        let folder = StagingFolder::claim(destination.path(), playlist)
            .await
            .unwrap();
        let mut names = std::fs::read_dir(folder.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect::<Vec<_>>();
        names.sort();
        assert_eq!(
            names,
            [
                "A.uncut",
                "B.uncut.part",
                "B.uncut.part-Frag3.part",
                "D.f137.mp4",
                "D.f140.m4a.part",
                "E.final.uncut",
            ]
        );
        folder.remove().await;
        assert!(!folder.path().exists());
    }

    #[tokio::test]
    async fn removing_a_stopped_download_deletes_only_its_own_folders() {
        let destination = tempfile::tempdir().unwrap();
        let request = DownloadRequest {
            url: "https://example.com/video".into(),
            destination: destination.path().to_string_lossy().into_owned(),
            filename_template: "%(title)s.%(ext)s".into(),
            thumbnail: None,
            is_playlist: false,
            options: Default::default(),
        };
        let key = StagingOptions::new(&request).key;
        let own = destination.path().join(format!(".yt-dlp-desktop-{key}"));
        let copy = destination.path().join(format!(".yt-dlp-desktop-{key}-2"));
        let other = destination.path().join(".yt-dlp-desktop-0000000000000000");
        for folder in [&own, &copy, &other] {
            std::fs::create_dir(folder).unwrap();
            std::fs::write(folder.join("T.mp4.part"), "partial").unwrap();
        }
        let running = destination.path().join(format!(".yt-dlp-desktop-{key}-3"));
        std::fs::create_dir(&running).unwrap();
        IN_USE.lock().unwrap().insert(running.clone());

        discard_leftovers(&request).await;

        assert!(!own.exists() && !copy.exists());
        assert!(other.exists(), "another request's folder stays");
        assert!(running.exists(), "a folder in use stays");
        IN_USE.lock().unwrap().remove(&running);
    }
}
