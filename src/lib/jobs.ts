import type { DownloadJob, JobStatus } from "../types/contracts";
import { hostname } from "./format";
import { formatTimecode } from "./timecode";

export type DownloadFilter = "all" | "downloading" | "completed" | "stopped";

export const filterLabels: Record<DownloadFilter, string> = {
  all: "All downloads",
  downloading: "Downloading",
  completed: "Completed",
  stopped: "Stopped",
};

const runningStatuses: ReadonlySet<JobStatus> = new Set([
  "analyzing",
  "downloading",
  "post_processing",
]);

export function isRunning(status: JobStatus): boolean {
  return runningStatuses.has(status);
}

/** A finished single download whose file Remove can also move to the trash. */
export function hasDeletableFile(job: DownloadJob): boolean {
  return job.status === "completed" && Boolean(job.outputPath) && !job.request.isPlaylist;
}

/** The same file can be written with either slash or another case on Windows. */
function pathKey(path: string): string {
  return /^(?:[a-z]:[\\/]|\\\\)/i.test(path)
    ? path.replaceAll("/", "\\").toLowerCase()
    : path;
}

/**
 * The files that removing `leaving` may also move to the trash, each once with
 * every leaving download that recorded it; the last of those may delete it. A file
 * that a download outside `leaving` still uses is only counted in `kept`.
 */
export function removableFiles(
  leaving: DownloadJob[],
  queue: DownloadJob[],
  history: DownloadJob[],
): { files: string[][]; kept: number } {
  const leavingIds = new Set(leaving.map((job) => job.id));
  const stillUsed = new Set(
    [...queue, ...history].flatMap((job) =>
      job.outputPath && !leavingIds.has(job.id) ? [pathKey(job.outputPath)] : [],
    ),
  );
  const byPath = new Map<string, string[]>();
  for (const job of leaving) {
    if (!job.outputPath || !hasDeletableFile(job)) continue;
    const key = pathKey(job.outputPath);
    byPath.set(key, [...(byPath.get(key) ?? []), job.id]);
  }
  // A playlist records one of its files but can't delete it, so it only goes along.
  for (const job of leaving) {
    const sharing = job.outputPath && byPath.get(pathKey(job.outputPath));
    if (sharing && !sharing.includes(job.id)) sharing.unshift(job.id);
  }
  const files = [...byPath].filter(([key]) => !stillUsed.has(key)).map(([, ids]) => ids);
  return { files, kept: byPath.size - files.length };
}

export function isStopped(status: JobStatus): boolean {
  return (
    status === "failed" || status === "cancelled" || status === "interrupted"
  );
}

export function filterFor(status: JobStatus): Exclude<DownloadFilter, "all"> {
  if (status === "completed") return "completed";
  if (isStopped(status)) return "stopped";
  return "downloading";
}

/**
 * One downloads list built from the persisted queue and history. Running and
 * waiting jobs keep their queue order; finished ones follow, newest first.
 */
export function mergeDownloads(
  queue: DownloadJob[],
  history: DownloadJob[],
): DownloadJob[] {
  const inProgress: DownloadJob[] = [];
  const finished = new Map<string, DownloadJob>();
  for (const job of queue) {
    if (filterFor(job.status) === "downloading") inProgress.push(job);
    else finished.set(job.id, job);
  }
  const inProgressIds = new Set(inProgress.map((job) => job.id));
  for (const job of history) {
    if (!finished.has(job.id) && !inProgressIds.has(job.id))
      finished.set(job.id, job);
  }
  const done = [...finished.values()].sort((a, b) =>
    (b.finishedAt ?? b.createdAt).localeCompare(a.finishedAt ?? a.createdAt),
  );
  return [...inProgress, ...done];
}

/** The rows a sidebar filter shows, in table order. */
export function visibleDownloads(
  queue: DownloadJob[],
  history: DownloadJob[],
  filter: DownloadFilter,
): DownloadJob[] {
  // History only records terminal jobs. Progress ticks in Downloading
  // need the live queue in its existing order, without a history sort.
  if (filter === "downloading")
    return queue.filter((job) => filterFor(job.status) === "downloading");
  const all = mergeDownloads(queue, history);
  return filter === "all" ? all : all.filter((job) => filterFor(job.status) === filter);
}

/**
 * The picked rows the current filter shows, in table order. A picked download
 * can leave the filter by finishing; it then no longer counts as picked.
 */
export function visiblePicks(state: {
  queue: DownloadJob[];
  history: DownloadJob[];
  filter: DownloadFilter;
  picked: string[];
}): string[] {
  if (state.picked.length === 0) return [];
  const picked = new Set(state.picked);
  return visibleDownloads(state.queue, state.history, state.filter)
    .filter((job) => picked.has(job.id))
    .map((job) => job.id);
}

/**
 * Counts per sidebar filter, plus `failed`, the part of `stopped` that really
 * failed. Runs on every progress event, so it skips the sort in mergeDownloads;
 * the queue's copy of a job wins, as it does there.
 */
export function countDownloads(
  queue: DownloadJob[],
  history: DownloadJob[],
): Record<DownloadFilter | "failed", number> {
  const counts = { all: 0, downloading: 0, completed: 0, stopped: 0, failed: 0 };
  const seen = new Set<string>();
  for (const list of [queue, history]) {
    for (const job of list) {
      if (seen.has(job.id)) continue;
      seen.add(job.id);
      counts.all += 1;
      counts[filterFor(job.status)] += 1;
      if (job.status === "failed") counts.failed += 1;
    }
  }
  return counts;
}

export function findJob(
  queue: DownloadJob[],
  history: DownloadJob[],
  id: string,
): DownloadJob | undefined {
  return (
    queue.find((job) => job.id === id) ?? history.find((job) => job.id === id)
  );
}

/** "Video, up to 1080p", "MP3, 320 kbps", "Exact format 137+140". */
export function formatSummary(job: DownloadJob): string {
  const { options } = job.request;
  if (options.mode === "audio") {
    if (options.audioFormat === "best") return "Audio, original format";
    const bitrate =
      options.audioQuality === "best"
        ? ""
        : `, ${options.audioQuality.replace("K", " kbps")}`;
    return `${options.audioFormat.toUpperCase()}${bitrate}`;
  }
  if (options.mode === "custom")
    return options.customFormat
      ? `Exact format ${options.customFormat}`
      : "Exact format";
  const quality =
    options.quality === "best"
      ? "best quality"
      : options.quality === "single"
        ? "single file"
        : `up to ${options.quality}p`;
  return `Video, ${quality}`;
}

export function clipSummary(job: DownloadJob): string | undefined {
  const clip = job.request.options.clip;
  if (!clip) return undefined;
  return `${formatTimecode(clip.startSeconds)} to ${formatTimecode(clip.startSeconds + clip.durationSeconds)}`;
}

export function jobMeta(job: DownloadJob): string {
  const clip = clipSummary(job);
  const format = clip ? `${formatSummary(job)}, clip ${clip}` : formatSummary(job);
  return `${format} · ${hostname(job.request.url)}`;
}

export function jobTitle(job: DownloadJob): string {
  return job.title || hostname(job.request.url);
}

export function formatWhen(iso?: string): string {
  if (!iso) return "";
  const date = new Date(iso);
  const now = new Date();
  const sameDay = date.toDateString() === now.toDateString();
  return sameDay
    ? date.toLocaleTimeString(undefined, { hour: "numeric", minute: "2-digit" })
    : date.toLocaleDateString(undefined, { month: "short", day: "numeric" });
}

/** Extracts the first web link from pasted text, if any. */
export function linkFromText(text: string): string | undefined {
  const match = text.trim().match(/https?:\/\/[^\s<>"']+/i);
  return match?.[0];
}

/** A link like watch?v=ID&list=ID points at one video inside a playlist. */
export function isVideoInPlaylist(link: string): boolean {
  try {
    const url = new URL(link);
    return (
      url.searchParams.has("list") &&
      (url.searchParams.has("v") || url.hostname.endsWith("youtu.be"))
    );
  } catch {
    return false;
  }
}
