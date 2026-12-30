//! Lets a retry of the same playlist skip the items it already downloaded.
//!
//! yt-dlp notices an existing file only after looking the item up again, which
//! takes seconds per item. So each finished item is noted in a small file per
//! job, and an explicit retry of that job hands yt-dlp a temporary list
//! (`--download-archive`) of the items whose files are still there, unchanged.
//! Everything uncertain is left off the list and runs as if there were none.

use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fs,
    io::Write,
    path::{Component, Path, PathBuf},
    sync::{Arc, LazyLock},
    time::UNIX_EPOCH,
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::domain::{AppSettings, DownloadRequest, MediaMode};

/// Room for tens of thousands of items; anything larger is not read or extended.
const MAX_RECORD_BYTES: u64 = 8 * 1024 * 1024;
const MAX_KEY_CHARS: usize = 512;

/// What yt-dlp says about the item it is working on.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct ItemIdentity {
    pub id: Value,
    extractor_key: Value,
    playlist_id: Value,
    is_live: Value,
}

impl ItemIdentity {
    /// The key yt-dlp uses in its archive, when it names exactly one item. It
    /// does not for the generic extractor, which uses the file name in the link
    /// ("video"), nor for a part that shares its ID with the entry it is part of.
    fn key(&self) -> Option<String> {
        let id = self.id.as_str().filter(|id| !id.is_empty())?;
        let extractor = self.extractor_key.as_str()?.to_lowercase();
        let playlist = self.playlist_id.as_str()?;
        let key = format!("{extractor} {id}");
        (extractor != "generic"
            && playlist != id
            && key.len() <= MAX_KEY_CHARS
            && key.trim() == key
            && !key.chars().any(char::is_control))
        .then_some(key)
    }

    pub fn is_unique(&self) -> bool {
        self.key().is_some()
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct FinishedItem {
    key: String,
    /// Name only: playlist files are always directly in the destination.
    file: String,
    #[serde(flatten)]
    stamp: Stamp,
}

/// Tells whether a file was changed or replaced since it was recorded.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
struct Stamp {
    size: u64,
    /// Nanoseconds since 1970.
    modified: u64,
    // Copying a replacement can preserve both length and modification time.
    identity: FileIdentity,
}

pub struct FinishedStore {
    dir: PathBuf,
}

impl FinishedStore {
    /// Also deletes the temporary lists a crash left behind.
    pub fn new(dir: PathBuf) -> Self {
        let store = Self { dir };
        for (path, _) in store.files() {
            if path
                .extension()
                .is_some_and(|extension| extension == "skip")
            {
                let _ = fs::remove_file(path);
            }
        }
        store
    }

    /// The files this store creates, with their job IDs. Anything else in the
    /// folder is left alone.
    fn files(&self) -> impl Iterator<Item = (PathBuf, String)> {
        let own = |entry: fs::DirEntry| {
            let name = entry.file_name().into_string().ok()?;
            let id = name
                .strip_suffix(".jsonl")
                .or_else(|| name.strip_suffix(".skip"))?;
            let ours = uuid::Uuid::parse_str(id).is_ok_and(|uuid| uuid.to_string() == id)
                && entry.file_type().ok()?.is_file();
            ours.then(|| (entry.path(), id.to_owned()))
        };
        fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(own)
    }

    /// Only job IDs (UUIDs) name files, so nothing else in the folder is reached.
    fn record(&self, job_id: &str) -> Option<PathBuf> {
        uuid::Uuid::parse_str(job_id).ok()?;
        Some(self.dir.join(format!("{job_id}.jsonl")))
    }

    /// A retry inherits only the selected job's own record.
    pub fn carry_over(&self, previous: &str, job_id: &str) {
        let source = self.record(previous).filter(|path| {
            fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.len() <= MAX_RECORD_BYTES)
        });
        // Another scheduling pass may have started writing the new record.
        // Never truncate it, even if the older job was still finishing.
        if let (Some(source), Some(target)) = (source, self.record(job_id))
            && let Ok(bytes) = fs::read(source)
            && let Ok(mut file) = fs::File::create_new(target)
        {
            let _ = file.write_all(&bytes);
        }
    }

    /// Snapshot records before asking the database which jobs still exist.
    /// A job added during the query must not lose its new record.
    pub fn recorded_jobs(&self) -> Vec<String> {
        self.files()
            .filter(|(path, _)| path.extension().is_some_and(|ext| ext == "jsonl"))
            .map(|(_, id)| id)
            .collect()
    }

    pub fn forget(&self, id: &str) {
        if let Some(path) = self.record(id) {
            let _ = fs::remove_file(path);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.files().next().is_none()
    }

    /// Prepares a run. None when the request's results can't be tracked safely.
    pub fn begin(
        &self,
        job_id: &str,
        request: &DownloadRequest,
        settings: &AppSettings,
    ) -> Option<Arc<FinishedItems>> {
        if !one_fixed_file_per_item(request, settings) {
            return None;
        }
        let record = self.record(job_id)?;
        let destination = PathBuf::from(&request.destination);
        let present = still_present(&record, &destination);
        Some(Arc::new(FinishedItems {
            skip: SkipList::write(record.with_extension("skip"), &present),
            skippable: present
                .into_iter()
                .filter_map(|item| Some((item.key.split_once(' ')?.1.to_owned(), item)))
                .collect(),
            record,
            destination,
        }))
    }
}

/// One playlist run: which items it may skip, and where it notes new ones.
#[derive(Debug)]
pub struct FinishedItems {
    record: PathBuf,
    destination: PathBuf,
    skip: Option<SkipList>,
    /// The original file for each ID, before yt-dlp extends the archive.
    skippable: HashMap<String, FinishedItem>,
}

impl FinishedItems {
    pub fn skip_list(&self) -> Option<&Path> {
        self.skip.as_ref().map(|list| list.0.as_path())
    }

    /// The file of the item that yt-dlp says it skipped in this line of output.
    pub fn skipped_file(&self, line: &str) -> Option<PathBuf> {
        let (id, _) = line
            .strip_suffix("has already been recorded in the archive")?
            .strip_prefix("[download] ")?
            .split_once(": ")?;
        Some(self.destination.join(&self.skippable.get(id)?.file))
    }

    /// A shared folder can change while yt-dlp is still processing the list.
    pub fn still_current(&self) -> bool {
        self.skippable
            .values()
            .all(|item| stamp(&self.destination, &item.file) == Some(item.stamp))
    }

    /// The same job without skipping anything.
    pub fn without_skipping(&self) -> Self {
        Self {
            record: self.record.clone(),
            destination: self.destination.clone(),
            skip: None,
            skippable: HashMap::new(),
        }
    }

    /// Notes an item this job downloaded, once yt-dlp has completely finished it.
    /// A failure only means that the item is looked up again next time.
    pub fn add(&self, item: &ItemIdentity, output: &Path) {
        let _ = self.try_add(item, output);
    }

    fn try_add(&self, item: &ItemIdentity, output: &Path) -> Option<()> {
        // A stream recorded live can later be replaced by the full video.
        if item.is_live == Value::Bool(true) {
            return None;
        }
        let file = output.strip_prefix(&self.destination).ok()?.to_str()?;
        let line = serde_json::to_string(&FinishedItem {
            key: item.key()?,
            file: file.to_owned(),
            stamp: stamp(&self.destination, file)?,
        })
        .ok()?;
        fs::create_dir_all(self.record.parent()?).ok()?;
        let mut record = match fs::symlink_metadata(&self.record) {
            Ok(metadata) if metadata.is_file() => fs::OpenOptions::new()
                .append(true)
                .open(&self.record)
                .ok()?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                fs::File::create_new(&self.record).ok()?
            }
            _ => return None,
        };
        if record.metadata().ok()?.len() + line.len() as u64 >= MAX_RECORD_BYTES {
            return None;
        }
        // Starting with the line break keeps a half-written line separate.
        record.write_all(format!("\n{line}").as_bytes()).ok()
    }
}

/// Deleted when the run ends, however it ends.
#[derive(Debug)]
struct SkipList(PathBuf);

impl SkipList {
    fn write(path: PathBuf, items: &[FinishedItem]) -> Option<Self> {
        // yt-dlp expands variables in this path.
        if items.is_empty() || path.to_str()?.contains(['$', '%']) {
            return None;
        }
        let keys = items.iter().map(|item| item.key.as_str());
        let keys = keys.collect::<BTreeSet<_>>();
        let mut file = fs::File::create_new(&path).ok()?;
        let list = Self(path);
        let contents = keys.into_iter().collect::<Vec<_>>().join("\n") + "\n";
        file.write_all(contents.as_bytes()).ok()?;
        Some(list)
    }
}

impl Drop for SkipList {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Recorded items whose files all still exist and were not changed, oldest first. Unreadable lines are ignored.
fn still_present(record: &Path, destination: &Path) -> Vec<FinishedItem> {
    let small = fs::symlink_metadata(record)
        .is_ok_and(|metadata| metadata.is_file() && metadata.len() <= MAX_RECORD_BYTES);
    let text = small.then(|| fs::read(record).ok()).flatten();
    let mut items = Vec::<FinishedItem>::new();
    let mut known = HashMap::new();
    for line in text.unwrap_or_default().split(|byte| *byte == b'\n') {
        let Ok(item) = serde_json::from_slice::<FinishedItem>(line) else {
            continue;
        };
        match known.entry((item.key.clone(), item.file.clone())) {
            std::collections::hash_map::Entry::Occupied(at) => items[*at.get()] = item,
            std::collections::hash_map::Entry::Vacant(at) => {
                at.insert(items.len());
                items.push(item);
            }
        }
    }
    // The skip message only contains the ID. Don't infer which file was
    // skipped if multiple files or extractors share that ID.
    let mut ids = HashSet::new();
    let mut ambiguous = HashSet::new();
    for item in &items {
        if let Some((_, id)) = item.key.split_once(' ')
            && !ids.insert(id)
        {
            ambiguous.insert(id.to_owned());
        }
    }
    items.retain(|item| {
        item.key
            .split_once(' ')
            .is_some_and(|(_, id)| !ambiguous.contains(id))
            && !item.key.chars().any(char::is_control)
            && stamp(destination, &item.file) == Some(item.stamp)
    });
    items
}

/// For a regular, non-empty file directly inside `destination`.
fn stamp(destination: &Path, file: &str) -> Option<Stamp> {
    let mut parts = Path::new(file).components();
    if !matches!(
        (parts.next(), parts.next()),
        (Some(Component::Normal(_)), None)
    ) {
        return None;
    }
    let path = destination.join(file);
    let (metadata, identity) = identify(&path)?;
    let modified = metadata.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    (metadata.is_file() && metadata.len() > 0).then_some(Stamp {
        identity,
        size: metadata.len(),
        modified: modified.as_nanos().try_into().ok()?,
    })
}

/// True when each item becomes exactly one file whose name does not depend on
/// the item's place in the playlist, and skipping it can't change what happens
/// to the others.
fn one_fixed_file_per_item(request: &DownloadRequest, settings: &AppSettings) -> bool {
    static FIELDS: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(
            r"%\((title|id|ext|uploader|uploader_id|channel|channel_id|upload_date|extractor|extractor_key)(>[^)|&,]*)?\)(\.\d+)?[sB]",
        )
        .unwrap()
    });
    let options = &request.options;
    request.is_playlist
        // Without FFmpeg other formats are chosen, so results are not comparable.
        && settings.ffmpeg_path.is_some()
        && !FIELDS
            .replace_all(&request.filename_template, "")
            .contains('%')
        // A picked format list can name several files per item.
        && options.mode != MediaMode::Custom
        && options.custom_arguments.is_empty()
        // Items that are already there count toward the limit, skipped ones don't.
        && options.max_downloads.is_none()
        && options.clip.is_none()
        && options.video_conversion.is_none()
        && !(options.force_overwrites
            || options.split_chapters
            || options.keep_video
            || options.live_from_start
            || options.write_subtitles
            || options.write_automatic_subtitles
            || options.embed_subtitles
            || options.write_thumbnail
            || options.write_description
            || options.write_info_json
            || options.write_comments
            || options.write_link)
}

#[cfg(unix)]
type FileIdentity = (u64, u64, i64, i64);

#[cfg(unix)]
fn identify(path: &Path) -> Option<(fs::Metadata, FileIdentity)> {
    use std::os::unix::fs::MetadataExt;
    let meta = fs::symlink_metadata(path).ok()?;
    let identity = (meta.dev(), meta.ino(), meta.ctime(), meta.ctime_nsec());
    Some((meta, identity))
}

#[cfg(windows)]
type FileIdentity = (u64, [u8; 16], i64);

#[cfg(windows)]
fn identify(path: &Path) -> Option<(fs::Metadata, FileIdentity)> {
    use std::os::windows::{fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_BASIC_INFO, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO, FILE_READ_ATTRIBUTES,
        FileBasicInfo, FileIdInfo, GetFileInformationByHandleEx,
    };

    let file = fs::File::options()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .ok()?;
    let mut id = FILE_ID_INFO::default();
    let mut basic = FILE_BASIC_INFO::default();
    // SAFETY: the handle stays open and both writable buffers have the type
    // and size required by their information class.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&raw mut id).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        ) != 0
            && GetFileInformationByHandleEx(
                file.as_raw_handle(),
                FileBasicInfo,
                (&raw mut basic).cast(),
                size_of::<FILE_BASIC_INFO>() as u32,
            ) != 0
    };
    if !ok || basic.ChangeTime == 0 || id.FileId.Identifier == [0; 16] {
        return None;
    }
    Some((
        file.metadata().ok()?,
        (
            id.VolumeSerialNumber,
            id.FileId.Identifier,
            basic.ChangeTime,
        ),
    ))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::domain::DownloadOptions;

    const JOB: &str = "11111111-1111-4111-8111-111111111111";
    const RETRY: &str = "22222222-2222-4222-8222-222222222222";

    struct Fixture {
        data: tempfile::TempDir,
        folder: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            Self {
                data: tempfile::tempdir().unwrap(),
                folder: tempfile::tempdir().unwrap(),
            }
        }

        fn begin(&self, job_id: &str) -> Arc<FinishedItems> {
            FinishedStore::new(self.data.path().into())
                .begin(job_id, &request(self.folder.path()), &settings())
                .unwrap()
        }

        fn finish(&self, items: &FinishedItems, id: &str, file: &str) {
            let path = self.folder.path().join(file);
            fs::write(&path, "media").unwrap();
            items.add(&identity("Site", id, "list"), &path);
        }

        fn skipped(&self) -> Vec<String> {
            self.begin(JOB)
                .skip_list()
                .map(|list| fs::read_to_string(list).unwrap())
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect()
        }
    }

    fn settings() -> AppSettings {
        AppSettings {
            ffmpeg_path: Some("ffmpeg".into()),
            ..AppSettings::default()
        }
    }

    fn request(destination: &Path) -> DownloadRequest {
        DownloadRequest {
            url: "https://example.com/list".into(),
            destination: destination.to_string_lossy().into_owned(),
            filename_template: "%(title).200B [%(id)s].%(ext)s".into(),
            thumbnail: None,
            is_playlist: true,
            options: DownloadOptions::default(),
        }
    }

    fn identity(extractor: &str, id: &str, playlist: &str) -> ItemIdentity {
        ItemIdentity {
            id: id.into(),
            extractor_key: extractor.into(),
            playlist_id: playlist.into(),
            is_live: Value::Null,
        }
    }

    #[test]
    fn lists_only_items_whose_file_is_unchanged() {
        let fixture = Fixture::new();
        let run = fixture.begin(JOB);
        assert!(run.skip_list().is_none(), "a first run gets no list");
        for id in [
            "kept",
            "deleted",
            "emptied",
            "truncated",
            "replaced",
            "folder",
        ] {
            fixture.finish(&run, id, &format!("{id}.mp4"));
        }
        let path = |id: &str| fixture.folder.path().join(format!("{id}.mp4"));
        fs::remove_file(path("deleted")).unwrap();
        fs::write(path("emptied"), "").unwrap();
        fs::write(path("truncated"), "med").unwrap();
        fs::write(path("replaced"), "other").unwrap();
        fs::File::options()
            .write(true)
            .open(path("replaced"))
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(1))
            .unwrap();
        fs::remove_file(path("folder")).unwrap();
        fs::create_dir(path("folder")).unwrap();
        assert_eq!(fixture.skipped(), ["site kept"]);
    }

    #[test]
    fn replacing_a_file_and_preserving_its_modified_time_requires_a_lookup() {
        let fixture = Fixture::new();
        let run = fixture.begin(JOB);
        fixture.finish(&run, "a", "a.mp4");
        let path = fixture.folder.path().join("a.mp4");
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        fs::rename(&path, path.with_extension("old")).unwrap();
        fs::write(&path, "other").unwrap();
        fs::File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        assert!(fixture.skipped().is_empty());
    }

    #[test]
    fn an_ambiguous_id_is_never_skipped() {
        let fixture = Fixture::new();
        let run = fixture.begin(JOB);
        fixture.finish(&run, "a", "a1.mp4");
        fixture.finish(&run, "a", "a2.mp4");

        assert!(fixture.skipped().is_empty());
    }

    #[test]
    fn changing_a_shared_file_during_the_run_invalidates_the_skip_list() {
        let fixture = Fixture::new();
        fixture.finish(&fixture.begin(JOB), "a", "a.mp4");
        let run = fixture.begin(JOB);
        assert!(run.skip_list().is_some() && run.still_current());
        fs::remove_file(fixture.folder.path().join("a.mp4")).unwrap();
        assert!(!run.still_current());
    }

    #[test]
    fn a_damaged_record_counts_as_missing() {
        let fixture = Fixture::new();
        let run = fixture.begin(JOB);
        fixture.finish(&run, "a", "a.mp4");
        let record = fixture.data.path().join(format!("{JOB}.jsonl"));
        let mut text = fs::read(&record).unwrap();
        text.extend(b"\n\xFF\0garbage\n{\"key\":\"site x\",\"fi");
        fs::write(&record, text).unwrap();
        fixture.finish(&run, "b", "b.mp4");
        assert_eq!(fixture.skipped(), ["site a", "site b"]);

        let outside = fixture.data.path().join("outside.mp4");
        fs::write(&outside, "media").unwrap();
        let stamp = stamp(fixture.data.path(), "outside.mp4").unwrap();
        for file in ["../outside.mp4", outside.to_str().unwrap(), "", "."] {
            let line = serde_json::to_value(FinishedItem {
                key: "site x".into(),
                file: file.into(),
                stamp,
            })
            .unwrap();
            fs::write(&record, line.to_string()).unwrap();
            assert!(fixture.skipped().is_empty(), "{file}");
        }
        fs::write(&record, vec![b'\n'; MAX_RECORD_BYTES as usize + 1]).unwrap();
        assert!(fixture.skipped().is_empty());
    }

    #[test]
    fn records_only_keys_that_name_one_item() {
        assert_eq!(
            identity("YoutubeTab", "aB-_1", "list").key().as_deref(),
            Some("youtubetab aB-_1")
        );
        for item in [
            identity("Generic", "video", "list"),
            identity("Site", "part", "part"),
            identity("Site", "", "list"),
            identity("Site", "two\nlines", "list"),
            ItemIdentity::default(),
        ] {
            assert!(!item.is_unique(), "{item:?}");
        }
        let fixture = Fixture::new();
        let run = fixture.begin(JOB);
        let path = fixture.folder.path().join("live.mp4");
        fs::write(&path, "media").unwrap();
        let live = ItemIdentity {
            is_live: true.into(),
            ..identity("Site", "live", "list")
        };
        run.add(&live, &path);
        assert!(fixture.skipped().is_empty());
    }

    #[test]
    fn tracks_only_requests_with_one_fixed_file_per_item() {
        type Change = fn(&mut DownloadRequest);
        let folder = std::env::temp_dir();
        let allowed = |change: Change| {
            let mut value = request(&folder);
            change(&mut value);
            one_fixed_file_per_item(&value, &settings())
        };
        let safe: [Change; 5] = [
            |_| {},
            |r| r.filename_template = "%(upload_date>%Y-%m-%d)s %(title).180B.%(ext)s".into(),
            |r| r.filename_template = "%(uploader).80B - %(title).150B.%(ext)s".into(),
            |r| r.options.mode = MediaMode::Audio,
            |r| r.options.playlist_items = Some("1-5".into()),
        ];
        for (index, change) in safe.into_iter().enumerate() {
            assert!(allowed(change), "safe {index}");
        }
        let unsafe_changes: [Change; 18] = [
            |r| r.is_playlist = false,
            |r| r.filename_template = "%(playlist_index)03d - %(title).180B.%(ext)s".into(),
            |r| r.filename_template = "%(autonumber)s %(title)s.%(ext)s".into(),
            |r| r.filename_template = "%(title,playlist_index)s.%(ext)s".into(),
            |r| r.options.mode = MediaMode::Custom,
            |r| r.options.custom_arguments = vec!["--break-on-existing".into()],
            |r| r.options.max_downloads = Some(5),
            |r| r.options.force_overwrites = true,
            |r| r.options.split_chapters = true,
            |r| r.options.keep_video = true,
            |r| r.options.live_from_start = true,
            |r| r.options.write_subtitles = true,
            |r| r.options.write_automatic_subtitles = true,
            |r| r.options.embed_subtitles = true,
            |r| r.options.write_thumbnail = true,
            |r| r.options.write_info_json = true,
            |r| r.options.write_description = true,
            |r| r.options.write_link = true,
        ];
        for (index, change) in unsafe_changes.into_iter().enumerate() {
            assert!(!allowed(change), "unsafe {index}");
        }
        assert!(!one_fixed_file_per_item(
            &request(&folder),
            &AppSettings::default()
        ));
    }

    #[test]
    fn a_retry_continues_the_record_and_cleanup_follows_the_job() {
        let fixture = Fixture::new();
        let run = fixture.begin(JOB);
        fixture.finish(&run, "a", "a.mp4");
        let store = FinishedStore::new(fixture.data.path().into());
        store.carry_over(JOB, RETRY);
        let retry = fixture.begin(RETRY);
        let list = retry.skip_list().unwrap().to_owned();
        assert!(list.is_file());
        store.forget(JOB);
        assert_eq!(store.recorded_jobs(), [RETRY]);
        assert!(!fixture.data.path().join(format!("{JOB}.jsonl")).exists());
        assert!(list.is_file(), "a running job keeps its list");
        drop(retry);
        assert!(!list.exists());

        // What a crash leaves behind is deleted at the next start.
        fs::write(&list, "site a").unwrap();
        let others = ["notes.jsonl", "notes.skip", "workspace.sqlite3"]
            .map(|name| fixture.data.path().join(name));
        for other in &others {
            fs::write(other, "not ours").unwrap();
        }
        let store = FinishedStore::new(fixture.data.path().into());
        assert!(!list.exists());
        store.forget(RETRY);
        assert!(store.is_empty());
        assert!(others.iter().all(|other| other.exists()));
    }

    #[test]
    fn cleanup_and_carry_over_leave_newer_records_alone() {
        let fixture = Fixture::new();
        let store = FinishedStore::new(fixture.data.path().into());
        fixture.finish(&fixture.begin(JOB), "a", "a.mp4");
        let before = store.recorded_jobs();
        fixture.finish(&fixture.begin(RETRY), "b", "b.mp4");
        store.carry_over(JOB, RETRY);
        for id in before {
            store.forget(&id);
        }
        let run = fixture.begin(RETRY);
        assert_eq!(
            fs::read_to_string(run.skip_list().unwrap()).unwrap(),
            "site b\n"
        );
        let second = store
            .begin(RETRY, &request(fixture.folder.path()), &settings())
            .unwrap();
        assert!(second.skip_list().is_none());
        assert!(run.skip_list().unwrap().exists());
    }
}
