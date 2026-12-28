import { useState } from "react";
import { fireEvent, render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { ClipDraft } from "../../lib/timecode";
import { ClipEditor } from "./ClipEditor";

const preview = { url: "https://v.example/abc.mp4", hasAudio: true };

function Editor() {
  const [clip, setClip] = useState<ClipDraft | undefined>({
    start: "0:10",
    end: "0:30",
    precise: true,
  });
  return <ClipEditor value={clip} durationSeconds={60} preview={preview} onChange={setClip} />;
}

describe("ClipEditor", () => {
  afterEach(() => vi.restoreAllMocks());

  it("does not blame the site when a loading preview is paused", async () => {
    const user = userEvent.setup();
    const play = vi
      .spyOn(HTMLMediaElement.prototype, "play")
      .mockRejectedValueOnce(new DOMException("interrupted by pause()", "AbortError"))
      .mockRejectedValueOnce(new DOMException("no source", "NotSupportedError"));
    render(<Editor />);

    await user.click(screen.getByRole("button", { name: "Play preview" }));
    expect(play).toHaveBeenCalledOnce();
    expect(screen.queryByText(/doesn't allow a preview/)).not.toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "Play preview" }));
    expect(screen.getByText(/doesn't allow a preview/)).toBeVisible();
  });

  it("keeps the video loaded while a time is half typed", () => {
    const { unmount } = render(<Editor />);
    const video = screen.getByLabelText<HTMLVideoElement>("Clip preview");
    const end = screen.getByLabelText("Clip end time");

    fireEvent.change(end, { target: { value: "0:" } });
    expect(screen.getByRole("alert")).toBeVisible();
    expect(screen.getByLabelText("Clip preview")).toBe(video);
    expect(video).toHaveAttribute("src", preview.url);
    expect(screen.getByLabelText("Clip end position")).toHaveValue("30");

    // Dragging a handle replaces the half-typed time.
    fireEvent.change(screen.getByLabelText("Clip start position"), { target: { value: "20" } });
    expect(screen.getByLabelText("Clip start time")).toHaveValue("0:20");
    expect(end).toHaveValue("0:30");
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();

    const pause = vi.spyOn(video, "pause");
    const load = vi.spyOn(video, "load");
    unmount();
    expect(pause).toHaveBeenCalledOnce();
    expect(video).not.toHaveAttribute("src");
    expect(load).toHaveBeenCalledOnce();
  });

  it("loops a playing preview when the source ends", () => {
    const play = vi.spyOn(HTMLMediaElement.prototype, "play").mockResolvedValue();
    render(<Editor />);
    const video = screen.getByLabelText<HTMLVideoElement>("Clip preview");
    const state = { ended: false };
    Object.defineProperty(video, "ended", { get: () => state.ended });

    fireEvent.play(video);
    video.currentTime = 60;
    state.ended = true;
    fireEvent.pause(video);
    fireEvent.ended(video);

    expect(video.currentTime).toBe(10);
    expect(play).toHaveBeenCalledOnce();
    expect(screen.getByRole("button", { name: "Pause preview" })).toBeVisible();
  });

  it("stays paused when the end handle is dragged to the end of the source", () => {
    const play = vi.spyOn(HTMLMediaElement.prototype, "play").mockResolvedValue();
    const pause = vi.spyOn(HTMLMediaElement.prototype, "pause").mockReturnValue();
    render(<Editor />);
    const video = screen.getByLabelText<HTMLVideoElement>("Clip preview");
    Object.defineProperty(video, "readyState", { value: 4 });
    Object.defineProperty(video, "ended", { value: true });

    fireEvent.play(video);
    fireEvent.change(screen.getByLabelText("Clip end position"), { target: { value: "60" } });
    fireEvent.pause(video);
    fireEvent.ended(video);

    expect(pause).toHaveBeenCalled();
    expect(video.currentTime).toBe(60);
    expect(play).not.toHaveBeenCalled();
    expect(screen.getByRole("button", { name: "Play preview" })).toBeVisible();
  });

  it("stops a stream that seeks back to zero", () => {
    vi.spyOn(HTMLMediaElement.prototype, "pause").mockReturnValue();
    render(<Editor />);
    const video = screen.getByLabelText<HTMLVideoElement>("Clip preview");

    video.currentTime = 10;
    fireEvent.seeked(video);
    expect(video).toBeInTheDocument();

    video.currentTime = 0;
    fireEvent.seeked(video);
    expect(screen.getByText(/doesn't allow a preview/)).toBeVisible();
  });

  it("does not play a stream that is shorter than the chosen start", () => {
    vi.spyOn(HTMLMediaElement.prototype, "pause").mockReturnValue();
    render(<Editor />);
    const video = screen.getByLabelText<HTMLVideoElement>("Clip preview");
    Object.defineProperty(video, "duration", { value: 5 });

    fireEvent.loadedMetadata(video);
    expect(screen.getByText(/doesn't allow a preview/)).toBeVisible();
  });
});
