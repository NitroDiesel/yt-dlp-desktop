//! Exact clips without encoding the whole clip again.
//!
//! yt-dlp's own exact cut encodes every frame, on the CPU and in the container's
//! default codec. VP9 and AV1 allow a shortcut: only the frames before the first
//! keyframe inside the clip depend on what was cut off. yt-dlp therefore copies
//! the section, starting at the keyframe before it and keeping the original
//! timestamps; here those first frames are encoded again in the same codec and
//! everything after them is copied. Other formats are encoded in full, as before.

use std::{
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    process::{Output, Stdio},
    sync::LazyLock,
};

use tokio::{fs, process::Command};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::domain::CodecPreference;
use crate::integration::{
    output_files::rename,
    process::{configure_grouped_background_process, terminate_process_tree, tie_to_app},
};

/// Less than half a frame at any usual rate, and more than the rounding of
/// timestamps in WebM (1 ms) and in FFmpeg's own options (1 µs).
const TOLERANCE: f64 = 0.0006;

/// The exact section of a precise clip.
#[derive(Debug, Clone)]
pub struct ClipCut {
    pub ffmpeg: PathBuf,
    pub codec: CodecPreference,
    pub start: f64,
    pub end: f64,
    /// yt-dlp arguments for its own exact cut, used when this one fails.
    pub fallback_args: Vec<OsString>,
}

#[derive(Debug)]
pub enum Cut {
    /// Only the first frames were encoded again.
    Joined,
    /// Every frame was encoded, for this reason.
    Encoded(io::Error),
    Cancelled,
}

const FOLDER_PREFIX: &str = ".clip-";
const OWNER: &str = ".yt-dlp-desktop-clip";

/// A folder this attempt created and nothing else uses. It is deleted however
/// the attempt ends.
pub struct OwnedFolder(PathBuf);

impl OwnedFolder {
    /// The folder yt-dlp copies the section into, inside the job's own folder.
    /// The section isn't exact yet, so it must never be where a retry, or
    /// yt-dlp's own cut, would take it for the finished clip.
    pub async fn for_copy(job_folder: &Path) -> io::Result<Self> {
        // Left by an attempt that ended with the app. The job's folder is
        // claimed, so no other attempt is using them.
        let mut entries = fs::read_dir(job_folder).await?;
        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name().to_string_lossy().into_owned();
            let ours = name
                .strip_prefix(FOLDER_PREFIX)
                .is_some_and(|id| id.len() == 8 && id.bytes().all(|byte| byte.is_ascii_hexdigit()));
            let marker = entry.path().join(OWNER);
            if ours
                && entry.file_type().await?.is_dir()
                && fs::symlink_metadata(&marker)
                    .await
                    .is_ok_and(|m| m.is_file() && m.len() == name.len() as u64)
                && fs::read(&marker)
                    .await
                    .is_ok_and(|bytes| bytes == name.as_bytes())
            {
                let _ = fs::remove_dir_all(entry.path()).await;
            }
        }
        // Short, because the title after it may already be long for Windows.
        let id = Uuid::new_v4().simple().to_string();
        let name = format!("{FOLDER_PREFIX}{}", &id[..8]);
        let folder = Self::create(job_folder.join(&name)).await?;
        fs::write(folder.path().join(OWNER), name).await?;
        Ok(folder)
    }

    /// Fails when anything with this name exists.
    async fn create(path: PathBuf) -> io::Result<Self> {
        fs::create_dir(&path).await?;
        Ok(Self(path))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    /// Never act on a child-reported path outside this attempt. Only the
    /// single, verified media file can leave the temporary directory.
    pub async fn finish(
        &self,
        outputs: &[String],
        clip: &ClipCut,
        cancel: &CancellationToken,
    ) -> io::Result<(Cut, PathBuf)> {
        let [output] = outputs else {
            return Err(failed("expected a single clip"));
        };
        let file = Path::new(output);
        let name = file
            .file_name()
            .ok_or_else(|| failed("missing clip name"))?;
        if file.parent() != Some(self.path())
            || !fs::symlink_metadata(self.path()).await?.is_dir()
            || !matches!(
                file.extension().and_then(|ext| ext.to_str()),
                Some("webm" | "mp4" | "mkv")
            )
            || !fs::symlink_metadata(file).await?.is_file()
        {
            return Err(failed("unexpected clip output"));
        }
        let target = self
            .path()
            .parent()
            .ok_or_else(|| failed("missing job folder"))?
            .join(name);
        // A previous attempt may already have staged an exact clip. Leave
        // that file to yt-dlp's usual retry and overwrite handling.
        match fs::symlink_metadata(&target).await {
            Ok(_) => return Err(failed("clip is already staged")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let result = cut(file, clip, cancel).await?;
        if !matches!(result, Cut::Cancelled) && !cancel.is_cancelled() {
            rename(file, &target).await?;
            Ok((result, target))
        } else {
            Ok((Cut::Cancelled, target))
        }
    }
}

impl Drop for OwnedFolder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Replaces `file`, a section copied with its original timestamps, with the
/// exact clip. `file` is in a folder only this attempt uses.
async fn cut(file: &Path, clip: &ClipCut, cancel: &CancellationToken) -> io::Result<Cut> {
    let folder = OwnedFolder::create(file.with_file_name(".cut")).await?;
    let folder = folder.path();
    // Plain names also need no quoting in the list of files to join.
    let extension = file.extension().unwrap_or_default().to_string_lossy();
    let work = Work {
        clip,
        cancel,
        source: format!("source.{extension}"),
        output: format!("output.{extension}"),
        head: format!("head.{extension}"),
        folder,
    };
    rename(file, &folder.join(&work.source)).await?;
    let result = work.run().await;
    if result.is_err() && cancel.is_cancelled() {
        return Ok(Cut::Cancelled);
    }
    if result.is_ok() {
        rename(&folder.join(&work.output), file).await?;
    }
    result
}

struct Work<'a> {
    clip: &'a ClipCut,
    cancel: &'a CancellationToken,
    folder: &'a Path,
    source: String,
    output: String,
    head: String,
}

impl Work<'_> {
    async fn run(&self) -> io::Result<Cut> {
        let listing = self.packets(&self.source, &[]).await?;
        if !covers(&listing.packets, self.clip.start, self.clip.end) {
            return Err(failed("the download has other timestamps"));
        }
        match self.join(&listing).await {
            Ok(()) => Ok(Cut::Joined),
            Err(reason) => self.encode_all().await.map(|()| Cut::Encoded(reason)),
        }
    }

    /// Encodes the frames before the first keyframe and copies the rest.
    async fn join(&self, listing: &Listing) -> io::Result<()> {
        let ClipCut { start, end, .. } = *self.clip;
        let (codec, encoder) = head_encoder(&listing.streams)
            .ok_or_else(|| failed("only 8-bit VP9 and AV1 can be joined"))?;
        if !self.source.ends_with(".webm") || codec != self.clip.codec {
            return Err(failed("the selected WebM codec was not available"));
        }
        let plan = JoinPlan::new(&listing.packets, start, end)
            .ok_or_else(|| failed("the frames of the clip were not found in order"))?;
        if plan.key.is_some() && codec == CodecPreference::Av1 {
            // An AV1 file may keep the decoder settings only in its header, which
            // the joined file takes from the encoded part.
            let headers = self
                .packets(&self.source, &["-bsf:v", "filter_units=pass_types=1"])
                .await?;
            if !headers
                .packets
                .iter()
                .any(|packet| plan.key.is_some_and(|key| same_time(packet.time, key)))
            {
                return Err(failed("the first keyframe has no decoder settings"));
            }
        }

        // The first frame may be a rounding error before the start, and an output
        // can't begin before zero.
        let start = start.min(plan.first);
        let mut list = String::from("ffconcat version 1.0\n");
        let mut offset = plan.first - start;
        if plan.key != Some(plan.first) {
            let head_end = plan.key.unwrap_or(end) - TOLERANCE;
            let filter = format!("trim=start={:.6}:end={head_end:.6}", plan.first - TOLERANCE);
            let mut args = vec!["-copyts", "-noautorotate", "-i", &self.source];
            args.extend(["-map", "0:v:0", "-vf", &filter]);
            args.extend(encoder);
            args.extend(["-fps_mode", "passthrough", "-enc_time_base", "demux"]);
            args.push(&self.head);
            self.ffmpeg(&args).await?;
            list += &format!("file {}\n", self.head);
        }
        if let Some(key) = plan.key {
            // Slightly after the keyframe, so rounding can't select the previous one.
            let from = key + TOLERANCE;
            if key == plan.first {
                offset += TOLERANCE;
            } else {
                list += &format!("duration {:.6}\n", from - plan.first);
            }
            list += &format!("file {}\ninpoint {from:.6}\n", self.source);
        }
        fs::write(self.folder.join("list.txt"), list).await?;

        let (offset, start, length) = (
            format!("{offset:.6}"),
            format!("{start:.6}"),
            format!("{:.6}", end - TOLERANCE - start),
        );
        self.ffmpeg(&[
            "-itsoffset",
            &offset,
            "-f",
            "concat",
            "-i",
            "list.txt",
            "-seek_timestamp",
            "1",
            "-ss",
            &start,
            "-i",
            &self.source,
            "-map",
            "0:v:0",
            "-map",
            "1:a?",
            "-c",
            "copy",
            // Audio before the cut would play ahead of the first frame.
            "-copypriorss:a",
            "0",
            "-map_metadata",
            "1",
            "-map_metadata:s:v:0",
            "1:s:v:0",
            "-map_chapters",
            "1",
            "-movflags",
            "+faststart",
            "-t",
            &length,
            &self.output,
        ])
        .await?;

        let joined = self.packets(&self.output, &[]).await?.packets;
        let in_order = joined.windows(2).all(|pair| pair[0].time < pair[1].time);
        if !in_order || joined.len() != plan.frames {
            return Err(failed("the joined clip misses frames"));
        }
        Ok(())
    }

    /// yt-dlp's exact cut on the copied section: every stream is encoded with
    /// the container's default codec.
    async fn encode_all(&self) -> io::Result<()> {
        // A frame at the start may be stored slightly before it.
        let start = format!("{:.6}", (self.clip.start - TOLERANCE).max(0.0));
        let length = format!("{:.6}", self.clip.end - self.clip.start);
        self.ffmpeg(&[
            "-seek_timestamp",
            "1",
            "-ss",
            &start,
            "-t",
            &length,
            "-i",
            &self.source,
            "-map",
            "0:v:0",
            "-map",
            "0:a?",
            "-movflags",
            "+faststart",
            &self.output,
        ])
        .await
        .map(|_| ())
    }

    /// Lists the video packets of `file`, after an optional bitstream filter.
    async fn packets(&self, file: &str, filter: &[&str]) -> io::Result<Listing> {
        let mut args = vec!["-loglevel", "info", "-copyts", "-i", file, "-map", "0:v:0"];
        args.extend(["-c", "copy"]);
        args.extend(filter);
        args.extend(["-f", "framecrc", "-"]);
        let output = self.ffmpeg(&args).await?;
        Ok(Listing {
            packets: parse_packets(&String::from_utf8_lossy(&output.stdout)),
            streams: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }

    async fn ffmpeg(&self, args: &[&str]) -> io::Result<Output> {
        if self.cancel.is_cancelled() {
            return Err(failed("cancelled"));
        }
        let mut command = Command::new(&self.clip.ffmpeg);
        command
            .args([
                "-hide_banner",
                "-nostdin",
                "-nostats",
                "-y",
                "-loglevel",
                "error",
            ])
            .args(args)
            .current_dir(self.folder)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        configure_grouped_background_process(&mut command);
        let child = command.spawn()?;
        tie_to_app(&child);
        let pid = child.id();
        let output = child.wait_with_output();
        tokio::pin!(output);
        let output = tokio::select! {
            output = &mut output => output?,
            _ = self.cancel.cancelled() => {
                if let Some(pid) = pid {
                    terminate_process_tree(pid, false).await;
                }
                // Its files can be deleted only once it is gone.
                let _ = output.await;
                return Err(failed("cancelled"));
            }
        };
        if output.status.success() {
            return Ok(output);
        }
        let message = String::from_utf8_lossy(&output.stderr);
        let last = message.lines().rfind(|line| !line.trim().is_empty());
        Err(io::Error::other(last.unwrap_or("FFmpeg failed").to_owned()))
    }
}

fn failed(reason: &str) -> io::Error {
    io::Error::other(reason)
}

struct Listing {
    /// FFmpeg's description of the file.
    streams: String,
    packets: Vec<Packet>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Packet {
    time: f64,
    key: bool,
}

/// Reads FFmpeg's `framecrc` format: `stream, dts, pts, duration, size, crc`,
/// followed by flags for anything but a plain keyframe.
fn parse_packets(listing: &str) -> Vec<Packet> {
    let mut time_base = None;
    let mut packets = Vec::new();
    for line in listing.lines() {
        if let Some(value) = line.strip_prefix("#tb 0:") {
            time_base = value
                .trim()
                .split_once('/')
                .and_then(|(num, den)| Some(num.parse::<f64>().ok()? / den.parse::<f64>().ok()?));
        } else if let Some(fields) = line.strip_prefix("0,") {
            let mut fields = fields.split(',').map(str::trim);
            let pts = fields.nth(1).and_then(|pts| pts.parse::<f64>().ok());
            if let (Some(time_base), Some(pts)) = (time_base, pts) {
                packets.push(Packet {
                    time: pts * time_base,
                    key: !fields.any(|field| field.starts_with("F=")),
                });
            }
        }
    }
    packets
}

#[derive(Debug, PartialEq)]
struct JoinPlan {
    /// Time of the clip's first frame.
    first: f64,
    /// Time of the first keyframe in the clip, from which frames are copied.
    /// Without one every frame is encoded.
    key: Option<f64>,
    frames: usize,
}

impl JoinPlan {
    /// `None` when the frames are not stored in the order they are shown.
    fn new(packets: &[Packet], start: f64, end: f64) -> Option<Self> {
        if packets.windows(2).any(|pair| pair[0].time >= pair[1].time) {
            return None;
        }
        let mut clip = packets
            .iter()
            .filter(|packet| packet.time >= start - TOLERANCE && packet.time < end - TOLERANCE);
        Some(Self {
            first: clip.clone().next()?.time,
            key: clip
                .clone()
                .find(|packet| packet.key)
                .map(|packet| packet.time),
            frames: clip.by_ref().count(),
        })
    }
}

/// Whether the copied section has the times of the full video, so the clip can be
/// found in it. Leave short sections to yt-dlp rather than accepting a missing tail.
fn covers(packets: &[Packet], start: f64, end: f64) -> bool {
    let times = || packets.iter().map(|packet| packet.time);
    times().any(|time| time <= start + 0.1)
        && times().any(|time| time >= start && time >= end - 0.1)
}

fn same_time(left: f64, right: f64) -> bool {
    (left - right).abs() < TOLERANCE
}

/// Encoder arguments for the codec of the first video stream in FFmpeg's
/// listing, for the formats whose keyframes can follow frames of another
/// encoder. The quality is above that of yt-dlp's cut: only a few frames are
/// encoded, so their size hardly matters.
fn head_encoder(streams: &str) -> Option<(CodecPreference, &'static [&'static str])> {
    static VIDEO: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"(?m)^\s*Stream #0:\d+\S*: Video: (.*)$").unwrap());
    static FORMAT: LazyLock<regex::Regex> = LazyLock::new(|| {
        regex::Regex::new(r"^(vp9 \(Profile 0\)|av1 .*\(Main\)).*, yuv420p[(,]").unwrap()
    });
    let video = VIDEO.captures(streams)?.get(1)?.as_str();
    match FORMAT.captures(video)?.get(1)?.as_str() {
        codec if codec.starts_with("vp9") => Some((
            CodecPreference::Vp9,
            &[
                "-c:v",
                "libvpx-vp9",
                "-deadline",
                "realtime",
                "-cpu-used",
                "6",
                "-row-mt",
                "1",
                "-crf",
                "20",
                "-b:v",
                "0",
            ],
        )),
        _ => Some((
            CodecPreference::Av1,
            &["-c:v", "libsvtav1", "-preset", "8", "-crf", "20"],
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LISTING: &str = "#tb 0: 1/1000\n#codec_id 0: vp9\n\
        0,      60471,      60471,       16,    73675, 0x99f82825\n\
        0,      60504,      60504,       16,     1179, 0x543b375f, F=0x0\n\
        0,      60537,      60537,       16,       91, 0xf03e2284, F=0x0\n\
        0,      60571,      60571,       16,    86957, 0xed4e2362\n\
        0,      60604,      60604,       16,       76, 0xc5d61b05, F=0x0\n";

    #[test]
    fn copies_from_the_first_keyframe_inside_the_clip() {
        let packets = parse_packets(LISTING);
        assert_eq!(packets.len(), 5);
        let plan = JoinPlan::new(&packets, 60.5, 60.604).unwrap();
        assert!(same_time(plan.first, 60.504));
        assert!(plan.key.is_some_and(|key| same_time(key, 60.571)));
        assert_eq!(
            plan.frames, 3,
            "a frame at the end time is not part of the clip"
        );

        // Containers round the time of the frame at 60.5043.
        let rounded = JoinPlan::new(&packets, 60.5043, 60.6043).unwrap();
        assert_eq!((rounded.first, rounded.frames), (plan.first, 3));

        let short = JoinPlan::new(&packets, 60.5, 60.55).unwrap();
        assert_eq!((short.key, short.frames), (None, 2));
        let whole = JoinPlan::new(&packets, 60.471, 61.0).unwrap();
        assert_eq!(whole.key, Some(whole.first));
    }

    #[test]
    fn refuses_reordered_frames_and_other_times() {
        let packet = |time, key| Packet { time, key };
        let reordered = [packet(0.0, true), packet(0.12, false), packet(0.04, false)];
        assert_eq!(JoinPlan::new(&reordered, 0.0, 1.0), None);

        let section = [packet(58.0, true), packet(64.0, false)];
        assert!(covers(&section, 60.0, 64.03));
        assert!(!covers(&section, 60.0, 64.5));
        assert!(!covers(&section, 60.0, 70.0));
        assert!(!covers(&section, 57.0, 64.5));
        // Timestamps that start again at zero.
        let shifted = section.map(|item| packet(item.time - 58.0, item.key));
        assert!(!covers(&shifted, 60.0, 64.5));
        assert!(!covers(&shifted, 2.0, 8.0));
    }

    #[test]
    fn joins_only_8_bit_vp9_and_av1() {
        let encoder = |video: &str| {
            head_encoder(&format!(
                "Input #0\n  Stream #0:0[0x1](und): Video: {video}\n"
            ))
            .map(|(_, args)| args[1])
        };
        assert_eq!(
            encoder("vp9 (Profile 0), yuv420p(tv, bt709), 1920x1080"),
            Some("libvpx-vp9")
        );
        assert_eq!(
            encoder("av1 (libdav1d) (Main) (av01 / 0x31307661), yuv420p, 1920x1080"),
            Some("libsvtav1")
        );
        for other in [
            "h264 (High) (avc1 / 0x31637661), yuv420p(progressive), 1920x1080",
            "vp9 (Profile 2), yuv420p10le(tv, bt2020nc/bt2020/smpte2084), 3840x2160",
            "av1 (libdav1d) (Main), yuv420p10le(tv), 1920x1080",
        ] {
            assert_eq!(encoder(other), None, "{other}");
        }
    }

    #[tokio::test]
    async fn works_only_in_folders_it_created() {
        let job = tempfile::tempdir().unwrap();
        let path = |name: &str| job.path().join(name);
        for name in [".clip-0123abcd", ".clip-notes", "cut"] {
            std::fs::create_dir(path(name)).unwrap();
            std::fs::write(path(name).join("file"), "kept").unwrap();
        }
        let folder = OwnedFolder::for_copy(job.path()).await.unwrap();
        assert!(path(".clip-0123abcd").join("file").exists());
        assert!(path(".clip-notes").join("file").exists());
        assert!(OwnedFolder::create(path("cut")).await.is_err());
        assert!(path("cut").join("file").exists());

        // A cut that can't run changes nothing it doesn't own.
        let file = folder.path().join("T.webm");
        std::fs::write(&file, "section").unwrap();
        let clip = ClipCut {
            ffmpeg: path("missing"),
            codec: CodecPreference::Vp9,
            start: 1.0,
            end: 2.0,
            fallback_args: Vec::new(),
        };
        let outside = path("outside.webm");
        std::fs::write(&outside, "kept").unwrap();
        let token = CancellationToken::new();
        for reported in [outside.clone(), folder.path().join("../outside.webm")] {
            assert!(
                folder
                    .finish(&[reported.to_string_lossy().into_owned()], &clip, &token)
                    .await
                    .is_err()
            );
            assert_eq!(std::fs::read_to_string(&outside).unwrap(), "kept");
        }
        assert!(folder.finish(&[], &clip, &token).await.is_err());
        std::fs::write(path("T.webm"), "exact").unwrap();
        assert!(
            folder
                .finish(&[file.to_string_lossy().into_owned()], &clip, &token)
                .await
                .is_err()
        );
        assert_eq!(std::fs::read_to_string(path("T.webm")).unwrap(), "exact");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "section");
        std::fs::create_dir(folder.path().join(".cut")).unwrap();
        assert!(cut(&file, &clip, &CancellationToken::new()).await.is_err());
        assert!(file.exists() && folder.path().join(".cut").exists());
        std::fs::remove_dir(folder.path().join(".cut")).unwrap();
        assert!(cut(&file, &clip, &CancellationToken::new()).await.is_err());
        assert!(!folder.path().join(".cut").exists());

        let own = folder.path().to_path_buf();
        drop(folder);
        assert!(!own.exists());
        assert_eq!(std::fs::read_to_string(path("T.webm")).unwrap(), "exact");
    }
}
