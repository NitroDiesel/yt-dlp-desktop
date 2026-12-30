# Architecture

## Decision record

The app uses a React/TypeScript view layer and a Rust application core inside Tauri 2. React owns presentation and short-lived form state. Rust owns validation, process execution, cancellation, persistence, dependency discovery, and platform actions. SQLite is the durable source of truth.

This split is intentional: URLs and user options cross a small typed command boundary, while executable paths, process handles, queue scheduling, logs, and filesystem actions never live in the web view.

```text
React views + Zustand store
          │ typed Tauri commands/events
          ▼
Application service ───── Queue scheduler
          │                    │
          ├── SQLite           ├── typed argv builder
          ├── dependency scan  ├── child-process runner
          └── platform adapter └── sentinel/progress parser
                                  │
                                  ▼
                      yt-dlp + Deno + FFmpeg
```

## Modules

- `domain`: serialized contracts, job state machine, settings, dependency metadata, and error categories.
- `application`: app startup, commands, persistent queue scheduling, recovery, event emission, and app updates.
- `integration/yt_dlp`: typed argument construction, metadata probing, line protocol parsing, redaction, and the child-process lifecycle.
- `integration/ffmpeg`: runtime NVENC/AMF capability probes and the cancellation-safe, non-destructive GPU conversion stage.
- `integration/dependencies`: bundled and explicitly selected custom executable discovery and version checks.
- `persistence`: migrations and SQLite queries. Migration `0001_initial.sql` is applied from the first release; `0002_app_state.sql` adds a small key-value table for app state that is not a user setting, such as a paused queue.
- `platform` handles open, reveal, and move-to-trash actions for a validated completed job. Reveal selects the file with `open -R` on macOS, `SHOpenFolderAndSelectItems` on a blocking COM thread on Windows, or the file manager's D-Bus `ShowItems` call on Linux. It opens the folder if no Linux file manager answers, Windows selection fails, or the Windows path exceeds 259 UTF-16 units.
- `window`: opens the main window once the settings are read, hidden until its page has loaded. A script gives the page its saved theme, accent and motion setting before the first paint, so another theme never flashes at launch.
- `commands`: the only Tauri command surface exposed to the frontend.

## Single instance

Launching the app again focuses the open window, because a second copy would claim the same queued downloads. On Linux the lock is a name on the D-Bus session bus. Without a session bus, or with one at a `unixexec:` address, the app still starts but can't find another copy.

The plugin comes from a pinned commit of tauri-apps/plugins-workspace#3759, not yet merged, because its 2.5.5 release uses a zbus version with RUSTSEC-2026-0724. Return to the published plugin once a release uses zbus 6.9 or later: remove `[patch.crates-io]` from `src-tauri/Cargo.toml`.

## Process lifecycle

1. The UI asks Rust to probe a URL. Rust validates the input and invokes the selected yt-dlp executable directly, never through a shell.
2. The probe response is normalized into a small media contract. Stale or cancelled responses are ignored in the UI.
3. Enqueue validates the destination and options, stores the job, and notifies the scheduler.
4. The scheduler claims jobs up to the configured concurrency (1-4) with a conditional update, so a job starts once, and tells the UI at once. Starting, cancelling, and removing a download hold one lock, so they never interleave, and removing a running download is refused. Arguments are assembled as an array; conflicting expert flags are rejected. Only one copy of the app runs: a second launch focuses the open window, since two would claim the same queue.
5. yt-dlp emits a machine-readable sentinel protocol: download progress and finished files on stdout, post-processing steps on stderr. `--print` implies `--quiet`, so `--progress` is passed to keep the progress records. Both pipes are consumed concurrently to prevent deadlocks, invalid UTF-8 is replaced rather than ending the stream, and once the process has exited a pipe held open by a surviving descendant is abandoned after a bounded wait. Structured progress is emitted to the UI at most four times a second and persisted at most every two seconds; status changes and reported output files are written and emitted immediately.
6. Cancellation targets the whole process group or tree. On Unix it interrupts gracefully, then kills after a bounded wait; on Windows a windowless process ignores a graceful `taskkill`, so the tree is ended at once. On Windows every yt-dlp and FFmpeg process also joins a kill-on-close job object, so nothing it started outlives the app, even after a crash. Exiting cancels running downloads, waits up to five seconds, and records them as interrupted.
7. Optional GPU conversion re-checks the driver, automatically selects a working NVENC or AMF encoder for the requested codec, and writes a unique temporary MKV beside the source. The main video is encoded; audio, subtitles, cover images, and attachments are copied, except that MP4 text subtitles become SRT, data streams are dropped (Matroska can't hold either), and 10-bit video is reduced to 8 bits for H.264. The output takes the first free name and never replaces a file. The source is removed only after the GPU output is finalized and only if this job downloaded it; if it can't be deleted, the job still completes with a warning in its details. Failures and cancellation preserve the source and remove the temporary file.
8. Output paths are accepted only from successful child-process output, persisted, and used for open, reveal, and delete actions.

Queue moves run in click order. The swap transaction returns only waiting job IDs in queue order. The UI reorders matching rows in its current list, preserving progress events, additions and removals that arrived during the move.

### Output files

A new job never reuses, changes, or replaces a file it didn't create, unless **Replace a file that already exists** is on. yt-dlp alone can't guarantee that: it accepts an existing file with the right name as the finished download, post-processes it in place, and deletes it as the source of an audio conversion.

- A single-media job therefore runs in its own folder in the destination, `.yt-dlp-desktop-<request hash>`. Finished files are then moved out together under the first free name ("name.mp4", "name (2).mp4", and so on; "name_2.mp4" with restricted names). Names are claimed by creating them, so concurrent jobs can't pick the same one.
- The folder name depends only on the request, so a retry continues the partial download. The folder is removed after success; a failed or cancelled download keeps its partial files there until it is retried or removed from the list. Removing it deletes the folder in the background, claiming it first so a new job for the same request takes a fresh folder instead.
- Clips add their section to the name: `Title [id] [clip 1m05s-1m30s].mp4`.
- Playlist jobs download straight into the destination and skip items that already exist, so a retry or a repeat run continues instead of downloading everything again. The runner reports such an item as not created by the job. This is yt-dlp's own behavior, so a repeat run in another quality also skips the items already there.
- A playlist that converts its files (audio, or video with a chosen container) also saves straight into the destination, but downloads and converts in a `.yt-dlp-desktop-<request hash>` folder there, passed as yt-dlp's `temp` path. Downloads that aren't in the chosen format yet get the extension `uncut`, so yt-dlp can't take an existing file with the same name for one and delete it after the conversion. The last extension has to be the real one for that, so a filename template with another fixed ending gets it added (`Title.mp4.mp3`). FFmpeg doesn't know `uncut`, so yt-dlp's repairs of downloads are told which kind of file to write. Files in the chosen format that already exist are still skipped, and are never replaced unless **Replace a file that already exists** is on. A retry continues downloads left in the private folder, but starts conversions again. A conversion that fails leaves nothing in the destination. Kept videos keep their own names, because yt-dlp doesn't delete them.
- Original audio in a playlist is saved as it is where the site offers it separately. Otherwise the sound is copied out of the combined file without converting it, and a codec yt-dlp has no audio file type for (such as AC-3) fails. The final type isn't known beforehand, so adding such a playlist again downloads those items again and then keeps the audio that is already there. Retry skips them as described below.
- An eligible playlist job records files it downloaded in `<app data>/finished-items/<job id>.jsonl`. Only Retry inherits the selected job's record. Adding a playlist again always looks up its items, even with the same settings and destination. Removing a job (including bulk removal and clearing completed jobs) prunes its record. Startup also cleans up orphan records and temporary lists left by a crash.
- Before Retry, the app builds a temporary `--download-archive` from unambiguous IDs whose nonempty files still match their recorded file identity, size, modification time and change time. Missing or unreadable information means a normal lookup. The app rechecks those files after the run and retries without the list if they changed, a generic or ambiguous item appeared, or the run reported neither output nor a recognized skip. If every item was skipped, the last recognized skip provides the output path. A retry assumes the same extractor ID still names the same remote media. It cannot detect a new upload or better formats under that ID.
- Only single-file outputs with position-independent names qualify. Numbered names, exact formats, side files, subtitles, split chapters, kept videos, **Replace a file that already exists**, item limits and expert arguments disable skipping. Generic extractor IDs and live recordings are never saved.
- With `--max-downloads`, yt-dlp exits with code 101 at the limit. That is a success if a file was reported.

### Checking Show in folder on Windows

Use a new destination containing a decoy file named `Aardvark.mp4`. Download a file named `One, two.mp4` there, then click **Show in folder**. Check that Explorer selects only the downloaded file. Select the decoy and repeat with the folder still open. Repeat in a fresh folder with a non-ASCII filename. For a full path longer than 259 UTF-16 units in a shorter folder, check that Explorer opens the correct folder.

## Persistence and recovery

The database lives in the per-user Tauri application-data directory. Jobs, settings, dependency metadata, and the bounded diagnostic tail are transactional. At startup, work left in an active state is marked `interrupted`; queued work is scheduled again, unless the user paused the queue, which stays paused across restarts. A record or settings document this version cannot read, for example after a downgrade, is skipped or set aside instead of stopping startup. Completed and failed records remain in history until the user removes them. A download removed from every list is deleted from the database, with its URL, path, and diagnostics; startup also deletes records that older versions only hid, and renumbers the listed downloads only when some share a position or have an unusable one. Removing several downloads and keeping their files takes the completed and waiting ones off in transactions of at most 500, each under the scheduling lock, and reports an outcome per download; running ones stay, and stopped ones are removed one by one because their partial files are cleaned up too. The UI shows the queue and history as one downloads list; "Clear list" in the Completed view removes completed records from both, never the files. Removing one completed single download asks whether to keep its file or delete it too; deleting re-validates the recorded path inside the job's destination and moves the file to the Recycle Bin or Trash (the `trash` crate), never a permanent delete. A playlist records only one of its files, so its files are never deleted this way. A file that another listed download also records is kept, and a file in a folder that cannot be reached (an unplugged drive) is reported, not treated as already gone.

Settings are one JSON document; fields added after a release carry serde defaults, so older saved settings still load (for example, a missing accent color reads as Blue). The one exception to SQLite is whether the sidebar is collapsed to its icon rail: it is a window-layout preference, kept in the webview's local storage and never sent to Rust.

## Resource use

- Startup thumbnail sync reads only the ID and optional image URL of each listed download, once even if it appears in both lists. It keeps cached images for listed IDs with unreadable requests and drops cached URLs before fetching missing images.
- The window subscribes to job events before requesting settings, queue, history and pause state. It keeps the latest event for each job while that snapshot loads. The snapshot never looks up tool paths or starts processes.
- The window then requests tool versions in the background. Rust checks all four concurrently. "Check again", a changed tool path or a successful engine update starts a fresh scan. Only the latest scan updates the window. Reading a link doesn't wait for the check. It is blocked only once yt-dlp is known to be missing.
- GPU detection runs real test encodes, so it is deferred until something needs it (opening New download or Settings, or a GPU conversion job) and cached per FFmpeg binary for the session.
- The UI subscribes to narrow store slices and memoizes download rows, so a progress event re-renders only the affected row, the status bar, and an open details panel.
- Long downloads lists mount rows near the viewport, both ends, and the last focused row with its neighbours for keyboard navigation. Gaps use measured row heights where available. Selection and actions still use the entire filtered list. An off-screen button builds every row for screen readers.
- No continuously running CSS animation: status icons are static, progress moves with `transform`, and the analysis skeleton uses a stepped pulse only while a link is being read. The clip playhead follows the preview with `requestAnimationFrame` only while it plays.
- Backdrop blur is drawn only behind an open modal.
- Sidebar counts are tallied without sorting, since they recompute on every progress event.
- Analysis picks the smallest thumbnail at least 240px wide, and rows load it lazily, so a long list decodes small images. The clip preview attaches its stream only while the clip editor is open and releases the buffers when it closes.
- At launch each candidate download folder gets one second to answer. A missing folder is skipped. If a check times out, the app keeps that folder and saves any untried folders from older settings in SQLite for the next launch. Confirming a folder or choosing a new destination clears those fallbacks.
- Release builds use link-time optimization, one codegen unit, and stripped symbols for a smaller binary.

Schema changes must be additive migrations. Released migrations are immutable. A future change that cannot be rolled back must include a backup/export path before the migration ships.

The initial queue and history snapshot uses `null` for deferred diagnostic lines and `[]` for an empty log. Rust validates each record while streaming it. Expanding Technical details fetches the saved lines for that listed job ID. Live events and database writes still carry full logs.

## Security boundaries

- No shell command strings are constructed.
- User expert arguments are one argv element per line and pass an allow/deny validation layer.
- Proxy URLs containing embedded credentials are rejected so secrets are not stored as plaintext settings.
- Cookie files are referenced by path; their contents are not copied into the database or diagnostics.
- Diagnostics are bounded in lines and line length, and redact URL credentials, query strings, signed path segments, named secrets such as `access_token=`, authorization/cookie-like values, and local user-directory prefixes.
- The content security policy allows only bundled UI resources and Tauri IPC.
- Bundled sidecars are pinned to exact versions and verified before packaging.
- yt-dlp is the one tool that updates after installation, because sites break old releases quickly and yt-dlp itself warns once a build is 90 days old. The app keeps a copy in `<app data>/engine/`, which is writable even where the bundled copy is not (Linux packages, macOS app bundles). It seeds that copy from the bundled build, or replaces it whenever the bundled build is newer, by copying beside it and renaming, so a half-copied file never becomes the engine; then it runs `yt-dlp --update` on it. yt-dlp's own updater fetches the latest stable release from github.com/yt-dlp/yt-dlp and refuses a binary whose SHA-256 does not match the release's `SHA2-256SUMS`. Lookup order is: custom path, then the updated copy, then the bundled build. Automatic updates run in the background at launch, at most every 20 hours (`engine/last-update-check`), and never touch a custom yt-dlp. Every yt-dlp run passes `--no-update`, so the command-line "older than 90 days" warning does not reach the UI.
- Deno is passed explicitly to yt-dlp as the JavaScript runtime; it is not exposed as a general-purpose UI command.

## Thumbnails and clip preview

Analysis returns an https thumbnail and, when the site offers them, single-file https streams up to 720p for the clip preview, one per video codec. Streams with sound come first, then H.264, because macOS and Linux can't play every codec. The clip editor tries the next stream when one fails. HLS, DASH, and other segmented protocols are skipped because a plain video element can't play them. The thumbnail link is saved in the job's request (a serde-default field, so older jobs still load); enqueue drops anything that isn't a plain https link. Rust then downloads the image in the background, through the configured proxy, to `<app data>/thumbnails/<job id>`, keeping only JPEG, PNG, or WebP files up to 2 MB. The list loads it through the `thumb` protocol, which serves files by job ID only, so the list works offline and after a site removes the image. If the saved copy is missing, the row uses the site's image, then the file icon. The window's own requests don't use the configured proxy, so with one set it never loads thumbnails or previews from the site. At launch, thumbnails of removed downloads are deleted and missing ones are fetched again. The content security policy allows that protocol plus https images and media for these uses only; scripts, styles, and connections stay local. The preview URL is never persisted or logged.

## App updates

The app updates itself with the Tauri updater plugin. When **Update automatically** is on, the UI asks Rust to check at launch and every six hours; Rust fetches `releases/latest/download/latest.json` from GitHub through the configured proxy. A found update installs when nothing would be interrupted: no download running or about to start, and no dialog open. The user can also install it from the status bar or Settings, and Rust refuses while a download runs. From then until the update finishes or fails, no queued download starts; waiting downloads stay queued and resume after the restart. A package download that makes no progress for a minute is abandoned, and the queue carries on. A failed install is tried again at later checks, up to three times per release, and then waits for the user. Development builds never check.

Every package is signed with the project's updater key (minisign; the public key is in `tauri.conf.json`), and each signature carries the version it was signed for. With `requireSignedVersion`, a tampered manifest can't pair a newer version number with an older signed package. Windows runs the NSIS installer in passive mode and it starts the app again; macOS replaces the `.app`; an AppImage replaces itself; a `.deb` installs through pkexec. Progress reaches the UI at most four times a second.

## Bundled-tools decision

Official standalone yt-dlp and Deno executables plus FFmpeg and FFprobe are packaged as Tauri sidecars. On Windows, FFmpeg and FFprobe share one set of FFmpeg DLLs instead of each containing its own copy. `src-tauri/tauri.windows.conf.json` installs the DLLs beside the app, and the Tauri build script copies them beside development builds; Windows looks in a program's own folder first, so a custom FFmpeg keeps using its own libraries. A fresh installation therefore supports best-stream merging and post-processing without asking the user to install developer tooling. Each target uses an immutable archive URL and SHA-256 digest; the packaged notices record the exact sources and build recipes. Explicitly selected custom paths remain optional expert overrides; PATH executables are never run automatically.

NVENC and AMF are runtime capabilities, not bundled drivers. The app first checks the codecs compiled into FFmpeg, then performs a real one-frame encode before showing an option. NVIDIA is preferred only when both vendors pass for the same codec; otherwise the working backend is selected automatically. GPU decoding is independently tested and remains opt-in because source codec/profile support differs by GPU. When it is on, each conversion first decodes one frame of the downloaded file on the GPU. If that fails, as AV1 does on NVIDIA cards before the RTX 30 series, the CPU decodes the file and the GPU still encodes it; FFmpeg's AV1 decoder runs only on the GPU and can't fall back on its own. The pinned component manifest is `packaging/components.json`; notices are shipped inside every app package.
