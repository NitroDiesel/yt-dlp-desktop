import { memo, useState, type Ref } from "react";
import {
  FileAudio,
  FileVideo,
  FolderOpen,
  ListVideo,
  RotateCcw,
  Trash2,
  X,
} from "lucide-react";
import { StatusPill } from "../../components/StatusPill";
import { appApi } from "../../lib/api";
import { formatBytes, formatDuration } from "../../lib/format";
import { savedThumbnail } from "../../lib/platform";
import { isRunning, isStopped, jobMeta, jobTitle } from "../../lib/jobs";
import type { DownloadJob } from "../../types/contracts";
import { attempt, useAppStore, type SelectMode } from "../../app/store";

function percentOf(job: DownloadJob): number {
  if (job.status === "completed" || job.status === "post_processing") return 100;
  return Math.max(0, Math.min(100, job.progress.percent ?? 0));
}

/**
 * The saved copy first, then the site's own image, then the file icon. With a
 * proxy set the site is never asked directly, because the window's own requests
 * don't go through that proxy.
 */
function Thumbnail({ job }: { job: DownloadJob }) {
  const proxied = useAppStore((state) => Boolean(state.settings?.proxy?.trim()));
  const [failedSources, setFailedSources] = useState(0);
  const remote = job.request.thumbnail;
  const sources = remote
    ? [savedThumbnail(job.id), proxied ? undefined : remote].filter(Boolean)
    : [];
  const source = sources[failedSources];
  const Icon = job.request.isPlaylist
    ? ListVideo
    : job.request.options.mode === "audio"
      ? FileAudio
      : FileVideo;
  return (
    <span className="job-thumb" aria-hidden="true">
      {source ? (
        <img
          src={source}
          alt=""
          loading="lazy"
          decoding="async"
          referrerPolicy="no-referrer"
          onError={() => setFailedSources((count) => count + 1)}
        />
      ) : (
        <Icon />
      )}
    </span>
  );
}

/**
 * One download in the table. Memoized: a progress event re-renders only the row
 * whose job object changed.
 */
export const JobRow = memo(function JobRow({
  job,
  ref,
  position,
  total,
  onFocus,
  selected,
  picking = false,
  onSelect,
  onCancel,
  onRetry,
  onRemove,
}: {
  job: DownloadJob;
  ref?: Ref<HTMLLIElement>;
  position?: number;
  total?: number;
  onFocus?: (id: string) => void;
  selected: boolean;
  /** Rows are being picked together, so each one reports whether it is picked. */
  picking?: boolean;
  /** Pass stable store actions so the memo holds. */
  onSelect: (jobId: string, mode: SelectMode) => void;
  onCancel: (jobId: string) => Promise<void>;
  onRetry: (jobId: string) => Promise<void>;
  onRemove: (jobId: string) => void;
}) {
  const title = jobTitle(job);
  const running = isRunning(job.status);
  const downloading = job.status === "downloading";
  const percent = percentOf(job);
  const { progress } = job;
  const size = progress.totalBytes;
  const detail =
    job.status === "failed" || job.status === "interrupted"
      ? job.errorMessage || "Download failed"
      : job.status === "post_processing"
        ? progress.stage || "Processing media"
        : jobMeta(job);

  return (
    <li
      ref={ref}
      data-job-id={job.id}
      aria-posinset={position}
      aria-setsize={total}
      onFocus={() => onFocus?.(job.id)}
      className={`job-row ${selected ? "job-row--selected" : ""}`}
    >
      <button
        type="button"
        className="job-row__select"
        aria-current={selected && !picking ? "true" : undefined}
        aria-pressed={picking ? selected : undefined}
        aria-label={`${title}, ${job.status.replaceAll("_", " ")}`}
        onClick={(event) =>
          onSelect(
            job.id,
            event.shiftKey ? "range" : event.ctrlKey || event.metaKey ? "toggle" : "only",
          )
        }
      >
        <span className="job-cell job-cell--name">
          {/* Keyed by status: the saved copy can arrive after the row does. */}
          <Thumbnail key={job.status} job={job} />
          <span className="job-row__text">
            <span className="job-row__title" title={title}>
              {title}
            </span>
            <span
              className={`job-row__meta ${isStopped(job.status) ? "job-row__meta--error" : ""}`}
              title={detail}
            >
              {detail}
            </span>
          </span>
        </span>
        <span className="job-cell job-cell--size mono">
          {size ? formatBytes(size) : ""}
        </span>
        <span className="job-cell job-cell--progress">
          <span
            className={`progress-line progress-line--${job.status}`}
            role="progressbar"
            aria-label={`${title} progress`}
            aria-valuenow={Math.round(percent)}
            aria-valuemin={0}
            aria-valuemax={100}
          >
            <span style={{ transform: `translateX(${percent - 100}%)` }} />
          </span>
          <span className="progress-line__percent mono">
            {percent.toFixed(downloading && percent < 10 ? 1 : 0)}%
          </span>
        </span>
        <span className="job-cell job-cell--status">
          <StatusPill status={job.status} variant="pill" />
        </span>
        <span className="job-cell job-cell--speed mono">
          {downloading && progress.speedBytesPerSecond
            ? `${formatBytes(progress.speedBytesPerSecond)}/s`
            : ""}
        </span>
        <span className="job-cell job-cell--eta mono">
          {downloading && progress.etaSeconds != null
            ? formatDuration(progress.etaSeconds)
            : ""}
        </span>
      </button>
      <div className="job-row__actions">
        {job.status === "completed" && job.outputPath && (
          <button
            type="button"
            className="icon-button"
            aria-label="Show in folder"
            title="Show in folder"
            onClick={() =>
              void attempt("Couldn't show the file", () => appApi.revealJobOutput(job.id))
            }
          >
            <FolderOpen />
          </button>
        )}
        {(running || job.status === "queued") && (
          <button
            type="button"
            className="icon-button"
            aria-label="Cancel"
            title="Cancel"
            onClick={() => void attempt("Couldn't cancel the download", () => onCancel(job.id))}
          >
            <X />
          </button>
        )}
        {isStopped(job.status) && (
          <button
            type="button"
            className="icon-button"
            aria-label="Retry"
            title="Retry"
            onClick={() => void attempt("Couldn't retry the download", () => onRetry(job.id))}
          >
            <RotateCcw />
          </button>
        )}
        {!running && (
          <button
            type="button"
            className="icon-button"
            aria-label="Remove"
            title="Remove"
            onClick={() => onRemove(job.id)}
          >
            <Trash2 />
          </button>
        )}
      </div>
    </li>
  );
});
