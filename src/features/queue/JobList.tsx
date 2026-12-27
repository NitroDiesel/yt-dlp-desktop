import { Fragment, useCallback, useLayoutEffect, useMemo, useRef, useState } from "react";
import { flushSync } from "react-dom";
import { useAppStore } from "../../app/store";
import type { DownloadJob } from "../../types/contracts";
import { JobRow } from "./JobRow";

// The select button's minimum height plus the row separator. Keep natural
// heights, including rows enlarged by the user's font settings.
const estimatedHeight = 61;
const overscan = 10;
// Reconcile in batches instead of on every pixel of a smooth scroll.
const step = 5 * estimatedHeight;

function useRowSizes(jobs: DownloadJob[], enabled: boolean) {
  const [sizes, setSizes] = useState(() => new Map<string, number>());
  const observer = useMemo(() => {
    if (!enabled) return;
    return new ResizeObserver((entries) => {
      setSizes((previous) => {
        let next = previous;
        for (const entry of entries) {
          const row = entry.target as HTMLLIElement;
          const id = row.dataset.jobId!;
          const height = entry.borderBoxSize?.[0]?.blockSize ?? row.offsetHeight;
          if (!height || height === (next.get(id) ?? estimatedHeight)) continue;
          if (next === previous) next = new Map(previous);
          if (height === estimatedHeight) next.delete(id);
          else next.set(id, height);
        }
        return next;
      });
    });
  }, [enabled]);
  const measure = useCallback((row: HTMLLIElement | null) => {
    if (!observer || !row) return;
    observer.observe(row, { box: "border-box" });
    return () => observer.unobserve(row);
  }, [observer]);

  // Only build an offset table when some rows differ from the estimate.
  const offsets = useMemo(() => {
    if (!sizes.size) return;
    const positions = [0];
    for (const job of jobs) {
      positions.push(positions.at(-1)! + (sizes.get(job.id) ?? estimatedHeight));
    }
    return positions;
  }, [jobs, sizes]);
  const offset = (index: number) => offsets?.[index] ?? index * estimatedHeight;
  return { measure, offset };
}

function rowAt(y: number, count: number, offset: (index: number) => number) {
  let low = 0;
  let high = count;
  while (low + 1 < high) {
    const mid = Math.floor((low + high) / 2);
    if (offset(mid) <= y) low = mid;
    else high = mid;
  }
  return low;
}

function useViewport(enabled: boolean) {
  const list = useRef<HTMLUListElement>(null);
  const [view, setView] = useState({ top: 0, height: 1000 });
  useLayoutEffect(() => {
    if (!enabled) return;
    const table = list.current!.parentElement!;
    const update = () => {
      const height = table.clientHeight;
      const top = Math.floor(table.scrollTop / step) * step;
      setView((old) => old.top === top && old.height === height ? old : { top, height });
    };
    // A scrollbar jump can skip the entire buffer in one frame.
    const scroll = () => flushSync(update);
    const observer = new ResizeObserver(update);
    observer.observe(table);
    table.addEventListener("scroll", scroll);
    update();
    return () => {
      table.removeEventListener("scroll", scroll);
      observer.disconnect();
    };
  }, [enabled]);
  return { list, ...view };
}

export function JobList({
  jobs,
  label,
  pickedIds,
  selectedId,
  picking,
}: {
  jobs: DownloadJob[];
  label: string;
  pickedIds: Set<string>;
  selectedId?: string;
  picking: boolean;
}) {
  const selectJob = useAppStore((state) => state.selectJob);
  const cancel = useAppStore((state) => state.cancel);
  const retry = useAppStore((state) => state.retry);
  const requestRemove = useAppStore((state) => state.requestRemove);
  const [showAll, setShowAll] = useState(false);
  const windowed = !showAll && jobs.length > 60 && typeof ResizeObserver !== "undefined";
  const { list, top, height } = useViewport(windowed);
  const { measure, offset } = useRowSizes(jobs, windowed);
  const [focusedId, setFocusedId] = useState<string>();
  const focused = useMemo(
    () => focusedId ? jobs.findIndex((job) => job.id === focusedId) : -1,
    [jobs, focusedId],
  );
  const count = jobs.length;

  // Removing many downloads above the view moves the rows being read far from the
  // current scroll position. Keep them, so the browser can scroll along with them.
  const [shown, setShown] = useState(jobs);
  const [readingId, setReadingId] = useState<string>();
  // Only a changed length: a progress event replaces the list too, several times a second.
  if (shown.length !== count) {
    setShown(jobs);
    setReadingId(shown[rowAt(top, shown.length, offset)]?.id);
  }
  const reading = useMemo(
    () => readingId ? jobs.findIndex((job) => job.id === readingId) : -1,
    [jobs, readingId],
  );
  const y = Math.min(top, Math.max(0, offset(count) - height));
  const start = !windowed ? 0 : Math.max(0, rowAt(y, count, offset) - overscan);
  const end = windowed
    ? Math.min(count - 1, rowAt(y + height + step, count, offset) + overscan)
    : count - 1;

  // Keep both Tab entry points and the last focused row with its neighbours.
  // This also lets a dialog restore focus after the list scrolls away.
  const mounted = new Set([0, count - 1]);
  if (focused >= 0) {
    if (focused > 0) mounted.add(focused - 1);
    mounted.add(focused);
    if (focused < count - 1) mounted.add(focused + 1);
  }
  if (windowed && reading >= 0) {
    const last = Math.min(count - 1, reading + Math.ceil((height + step) / estimatedHeight));
    for (let i = reading; i <= last; i++) mounted.add(i);
  }
  for (let i = start; i <= end; i++) mounted.add(i);
  const rows = [...mounted].sort((a, b) => a - b);

  function buildAll() {
    flushSync(() => setShowAll(true));
    list.current?.querySelector("button")?.focus();
  }

  return (
    <>
      {/* A screen reader can search and jump only between built rows. Browsing
          reaches the others as the list scrolls; this builds them all at once. */}
      {windowed && (
        <button type="button" className="job-list__show-all" tabIndex={-1} onClick={buildAll}>
          Show all {count} downloads
        </button>
      )}
      {/* WebKit drops the list role from an unstyled list, so it is stated here. */}
      <ul
        ref={list}
        role="list"
        className="job-list"
        aria-label={label}
      >
        {rows.map((index, position) => {
          const job = jobs[index];
          const gap = position ? offset(index) - offset(rows[position - 1] + 1) : 0;
          return (
            <Fragment key={job.id}>
              {gap > 0 && (
                <li aria-hidden="true" role="presentation" style={{ height: gap }} />
              )}
              <JobRow
                ref={windowed ? measure : undefined}
                job={job}
                position={index + 1}
                total={count}
                selected={picking ? pickedIds.has(job.id) : job.id === selectedId}
                picking={picking}
                onFocus={setFocusedId}
                onSelect={selectJob}
                onCancel={cancel}
                onRetry={retry}
                onRemove={requestRemove}
              />
            </Fragment>
          );
        })}
      </ul>
    </>
  );
}
