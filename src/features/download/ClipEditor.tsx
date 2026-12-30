import { useEffect, useRef, useState, type RefObject } from "react";
import { Pause, Play } from "lucide-react";
import { Toggle } from "../../components/Toggle";
import {
  formatTimecode,
  validateClipDraft,
  type ClipDraft,
} from "../../lib/timecode";
import type { MediaPreview } from "../../types/contracts";

function selectionLabel(seconds: number): string {
  if (seconds < 60) {
    const rounded = Math.round(seconds * 1000) / 1000;
    return `${rounded} ${rounded === 1 ? "second" : "seconds"} selected`;
  }
  return `${formatTimecode(seconds)} selected`;
}

/**
 * Horizontal position on the trim track. The handles are range thumbs, which
 * travel the track width minus their own width, so the selection frame and the
 * playhead use the same mapping to line up with them.
 */
function trackPosition(fraction: number): string {
  return `calc((100% - var(--clip-handle)) * ${fraction})`;
}

/**
 * Plays only the selected part of the video, looping from start to end, with a
 * playhead on the trim track. Dragging a handle shows the frame at that edge.
 * When a stream can't play on this system, the next one is tried.
 */
function ClipPreview({
  previews,
  poster,
  start,
  end,
  duration,
  playheadRef,
}: {
  previews: MediaPreview[];
  poster?: string;
  start: number;
  end: number;
  duration: number;
  playheadRef: RefObject<HTMLSpanElement | null>;
}) {
  const videoRef = useRef<HTMLVideoElement>(null);
  const bounds = useRef({ start, end });
  const [playing, setPlaying] = useState(false);
  const [stream, setStream] = useState(0);
  // The stream can't reach the chosen start. Another start may still work.
  const [unreachable, setUnreachable] = useState(false);
  const preview: MediaPreview | undefined = previews[stream];
  const portrait = (preview?.height ?? 0) > (preview?.width ?? 0);

  /** An error and a rejected play() can report the same failure, which counts once. */
  function tryNextStream() {
    setPlaying(false);
    setUnreachable(false);
    setStream((current) => (current === stream ? stream + 1 : current));
  }

  function showTime(seconds: number) {
    const playhead = playheadRef.current;
    if (playhead) playhead.style.insetInlineStart = trackPosition(seconds / duration);
  }

  function seek(seconds: number) {
    const video = videoRef.current;
    if (!video) return;
    video.currentTime = seconds;
    showTime(seconds);
  }

  function loop(video: HTMLVideoElement) {
    const { start: from, end: to } = bounds.current;
    if (!video.paused && !video.seeking && video.currentTime >= to) video.currentTime = from;
  }

  // Scrub to whichever edge moved; playback restarts from the start.
  useEffect(() => {
    const previous = bounds.current;
    bounds.current = { start, end };
    const video = videoRef.current;
    if (!video || video.readyState === 0) return;
    if (end !== previous.end && start === previous.start) {
      setPlaying(false);
      video.pause();
      seek(end);
    } else if (start !== previous.start) {
      seek(start);
    }
    // seek only touches refs.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [start, end]);

  // Loops inside the selection. Runs only while the video plays.
  useEffect(() => {
    if (!playing) return;
    let frame = 0;
    const tick = () => {
      const video = videoRef.current;
      if (!video) return;
      loop(video);
      showTime(video.currentTime);
      frame = requestAnimationFrame(tick);
    };
    frame = requestAnimationFrame(tick);
    return () => cancelAnimationFrame(frame);
    // showTime only touches refs.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [playing]);

  // Attaches the stream here, not in JSX, so closing the clip editor can release
  // its buffers.
  const url = preview?.url;
  useEffect(() => {
    const video = videoRef.current;
    if (!video || !url) return;
    video.src = url;
    return () => {
      video.pause();
      video.removeAttribute("src");
      video.load();
    };
  }, [url]);

  function toggle() {
    const video = videoRef.current;
    if (!video) return;
    if (!video.paused) return video.pause();
    const { start: from, end: to } = bounds.current;
    if (video.currentTime < from || video.currentTime >= to) seek(from);
    play(video);
  }

  function play(video: HTMLVideoElement) {
    void video.play().catch((error: unknown) => {
      // Pausing before enough has loaded rejects play(); the site is not at fault.
      if (!(error instanceof DOMException && error.name === "AbortError")) tryNextStream();
    });
  }

  const note = (
    <p className="clip__preview-note">The preview can't play here. The clip still downloads.</p>
  );
  if (!preview) return note;

  return (
    <>
      {unreachable && note}
      <div className={`clip__frame ${portrait ? "clip__frame--portrait" : ""}`} hidden={unreachable}>
        <video
          ref={videoRef}
          poster={poster}
          preload="metadata"
          playsInline
          aria-label="Clip preview"
          onClick={toggle}
          onLoadedMetadata={({ currentTarget }) => {
            const { start: from } = bounds.current;
            seek(from);
            setUnreachable(currentTarget.duration <= from);
          }}
          // A minimized window can play on without animation frames.
          onTimeUpdate={({ currentTarget }) => loop(currentTarget)}
          onPlay={() => setPlaying(true)}
          onPause={({ currentTarget }) => {
            // At the end of the source, pause fires just before ended.
            if (!currentTarget.ended) setPlaying(false);
          }}
          onEnded={({ currentTarget }) => {
            if (!playing) return;
            seek(bounds.current.start);
            play(currentTarget);
          }}
          onSeeked={({ currentTarget }) => {
            if (currentTarget.seeking) return;
            // A server without range support can send every seek back to zero, and
            // the preview stream can be shorter than the video.
            const { start: from } = bounds.current;
            const missed =
              currentTarget.duration <= from || currentTarget.currentTime < from - 0.25;
            if (missed) {
              setPlaying(false);
              currentTarget.pause();
            }
            setUnreachable(missed);
          }}
          onError={tryNextStream}
        />
        <button
          type="button"
          className={`clip__play ${playing ? "clip__play--playing" : ""}`}
          aria-label={playing ? "Pause preview" : "Play preview"}
          onClick={toggle}
        >
          {playing ? <Pause aria-hidden="true" /> : <Play aria-hidden="true" />}
        </button>
      </div>
    </>
  );
}

/** Optional timeframe: a preview of the selection, a trim track, and exact start/end fields. */
export function ClipEditor({
  value,
  durationSeconds,
  disabledReason,
  previews = [],
  previewNote,
  poster,
  onChange,
}: {
  value?: ClipDraft;
  durationSeconds?: number;
  disabledReason?: string;
  previews?: MediaPreview[];
  /** Why the preview of a video that has one is left out. */
  previewNote?: string;
  poster?: string;
  onChange: (value?: ClipDraft) => void;
}) {
  const playheadRef = useRef<HTMLSpanElement>(null);
  const validation = value
    ? validateClipDraft(value, durationSeconds)
    : undefined;
  const valid = validation?.kind === "valid" ? validation : undefined;
  // A half-typed time keeps the last good selection on the track and in the
  // preview, so the video isn't unloaded and loaded again while typing.
  const [lastValid, setLastValid] = useState(valid);
  if (
    valid
      ? valid.startSeconds !== lastValid?.startSeconds ||
        valid.endSeconds !== lastValid.endSeconds
      : !value && lastValid
  )
    setLastValid(valid);
  const selection = valid ?? (value ? lastValid : undefined);
  const timeline =
    selection && durationSeconds != null && durationSeconds > 0
      ? {
          duration: durationSeconds,
          start: selection.startSeconds / durationSeconds,
          end: selection.endSeconds / durationSeconds,
        }
      : undefined;

  /** Moves one edge; a half-typed time goes back to the selection on the track. */
  function moveEdge(edge: "start" | "end", seconds: number) {
    if (!value || !selection) return;
    const typed = valid
      ? value
      : {
          ...value,
          start: formatTimecode(selection.startSeconds),
          end: formatTimecode(selection.endSeconds),
        };
    onChange({ ...typed, [edge]: formatTimecode(seconds) });
  }

  function enable(checked: boolean) {
    if (!checked) return onChange(undefined);
    const end =
      durationSeconds != null && durationSeconds > 0 ? durationSeconds : 30;
    onChange({ start: "0:00", end: formatTimecode(end), precise: true });
  }

  return (
    <div className="option-block">
      <Toggle
        label="Download only a selected timeframe"
        description={disabledReason ?? "Save just the part you need."}
        checked={Boolean(value)}
        disabled={Boolean(disabledReason)}
        onChange={enable}
      />

      {value && (
        <div className="option-block__body clip">
          {previews.length === 0 && previewNote && <p className="clip__preview-note">{previewNote}</p>}
          {timeline && selection && previews.length > 0 && (
            <ClipPreview
              previews={previews}
              poster={poster}
              start={selection.startSeconds}
              end={selection.endSeconds}
              duration={timeline.duration}
              playheadRef={playheadRef}
            />
          )}

          {timeline && selection && (
            <div className="clip__timeline">
              <div className="clip__track">
                <span
                  className="clip__selection"
                  style={{
                    insetInlineStart: trackPosition(timeline.start),
                    width: `calc((100% - var(--clip-handle)) * ${timeline.end - timeline.start} + var(--clip-handle))`,
                  }}
                />
                {previews.length > 0 && (
                  <span
                    ref={playheadRef}
                    className="clip__playhead"
                    style={{ insetInlineStart: trackPosition(timeline.start) }}
                  />
                )}
                <input
                  className="clip__range"
                  type="range"
                  min={0}
                  max={timeline.duration}
                  step={0.1}
                  value={selection.startSeconds}
                  aria-label="Clip start position"
                  onChange={(event) =>
                    moveEdge(
                      "start",
                      Math.min(event.currentTarget.valueAsNumber, selection.endSeconds - 0.1),
                    )
                  }
                />
                <input
                  className="clip__range"
                  type="range"
                  min={0}
                  max={timeline.duration}
                  step={0.1}
                  value={selection.endSeconds}
                  aria-label="Clip end position"
                  onChange={(event) =>
                    moveEdge(
                      "end",
                      Math.max(event.currentTarget.valueAsNumber, selection.startSeconds + 0.1),
                    )
                  }
                />
              </div>
              <div className="clip__scale mono" aria-hidden="true">
                <span>0:00</span>
                <span>{formatTimecode(timeline.duration)}</span>
              </div>
            </div>
          )}

          <div className="clip__fields">
            <label className="field">
              <span className="field__label">Start</span>
              <input
                className="mono"
                type="text"
                inputMode="decimal"
                aria-label="Clip start time"
                aria-invalid={validation?.kind === "invalid"}
                value={value.start}
                placeholder="0:00"
                onChange={(event) =>
                  onChange({ ...value, start: event.target.value })
                }
              />
            </label>
            <label className="field">
              <span className="field__label">End</span>
              <input
                className="mono"
                type="text"
                inputMode="decimal"
                aria-label="Clip end time"
                aria-invalid={validation?.kind === "invalid"}
                value={value.end}
                placeholder="0:30"
                onChange={(event) =>
                  onChange({ ...value, end: event.target.value })
                }
              />
            </label>
          </div>
          {valid ? (
            <output
              className="clip__duration"
              aria-label="Selected clip duration"
              aria-live="polite"
            >
              {selectionLabel(valid.endSeconds - valid.startSeconds)}
            </output>
          ) : (
            validation?.kind === "invalid" && (
              <p className="field__error" role="alert">
                {validation.message}
              </p>
            )
          )}

          <div className="field">
            <span className="field__label" id="clip-method-label">
              Cut method
            </span>
            <div
              className="segmented"
              role="radiogroup"
              aria-labelledby="clip-method-label"
            >
              <button
                type="button"
                role="radio"
                aria-checked={value.precise}
                onClick={() => onChange({ ...value, precise: true })}
              >
                Accurate
              </button>
              <button
                type="button"
                role="radio"
                aria-checked={!value.precise}
                onClick={() => onChange({ ...value, precise: false })}
              >
                Fast
              </button>
            </div>
            <span className="field__help">
              {value.precise
                ? "Re-encodes around the cut for exact boundaries."
                : "Cuts at nearby keyframes. Quicker, but edges may shift slightly."}
            </span>
          </div>
        </div>
      )}
    </div>
  );
}
