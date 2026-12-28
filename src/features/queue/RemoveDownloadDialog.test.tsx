import { act, fireEvent, render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";
import { useAppStore } from "../../app/store";
import type { DownloadJob } from "../../types/contracts";
import { RemoveDownloadDialog } from "./RemoveDownloadDialog";

const mocks = vi.hoisted(() => ({
  removeQueueJob: vi.fn().mockResolvedValue(undefined),
  removeUnstoppedJobs: vi.fn(async (jobIds: string[]) =>
    jobIds.map((jobId) => ({ jobId, outcome: "removed" })),
  ),
  removeHistory: vi.fn().mockResolvedValue(undefined),
  trashJobOutput: vi.fn().mockResolvedValue(undefined),
}));

vi.mock("../../lib/api", () => ({ appApi: mocks }));

const finished: DownloadJob = {
  id: "finished",
  request: {
    url: "https://www.tiktok.com/@creator/video/1",
    destination: "D:\\Downloads",
    filenameTemplate: "%(title)s.%(ext)s",
    isPlaylist: false,
    options: {
      mode: "video",
      quality: "best",
      audioFormat: "best",
      audioQuality: "best",
      subtitleLanguages: [],
      writeSubtitles: false,
      writeAutomaticSubtitles: false,
      embedSubtitles: false,
      embedMetadata: true,
      embedThumbnail: false,
      customArguments: [],
    },
  },
  title: "Dance clip",
  status: "completed",
  progress: { percent: 100 },
  createdAt: "2026-10-10T00:00:00Z",
  outputPath: "D:\\Downloads\\Dance clip.mp4",
  diagnostics: [],
};

const second: DownloadJob = {
  ...finished,
  id: "second",
  title: "Second clip",
  outputPath: "D:\\Downloads\\Second clip.mp4",
};
const failed: DownloadJob = { ...finished, id: "failed", status: "failed", outputPath: undefined };
const playlist: DownloadJob = {
  ...finished,
  id: "playlist",
  outputPath: "D:\\Downloads\\Mix\\01.mp4",
  request: { ...finished.request, isPlaylist: true },
};
const running: DownloadJob = {
  ...finished,
  id: "running",
  status: "downloading",
  outputPath: undefined,
};

/** Opens the dialog the way the app does: through requestRemove. */
function openRemove(jobIds: string | string[]) {
  useAppStore.getState().requestRemove(jobIds);
  const removal = useAppStore.getState().removing;
  expect(removal).toBeDefined();
  return render(<RemoveDownloadDialog removal={removal!} />);
}

describe("Removing a download", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    useAppStore.setState({
      queue: [],
      history: [finished],
      removing: undefined,
      picked: [],
      inspector: { kind: "job", id: "finished" },
    });
  });

  it("asks before removing a finished download and keeps its file by default", async () => {
    const user = userEvent.setup();
    openRemove("finished");

    expect(screen.getByRole("dialog", { name: "Remove download" })).toBeVisible();
    expect(screen.getByRole("checkbox", { name: /Also delete the file/ })).not.toBeChecked();
    expect(screen.getByText(/where you can restore it/)).toBeVisible();
    await user.click(screen.getByRole("button", { name: "Remove" }));

    expect(mocks.trashJobOutput).not.toHaveBeenCalled();
    expect(mocks.removeHistory).toHaveBeenCalledWith("finished");
    expect(useAppStore.getState().history).toEqual([]);
    expect(useAppStore.getState().removing).toBeUndefined();
    expect(useAppStore.getState().inspector).toBeNull();
  });

  it("moves the file to the trash before removing the entry when asked", async () => {
    const user = userEvent.setup();
    openRemove("finished");

    await user.click(screen.getByRole("checkbox", { name: /Also delete the file/ }));
    await user.click(screen.getByRole("button", { name: "Remove and delete file" }));

    expect(mocks.trashJobOutput).toHaveBeenCalledWith("finished");
    expect(mocks.trashJobOutput.mock.invocationCallOrder[0]).toBeLessThan(
      mocks.removeHistory.mock.invocationCallOrder[0],
    );
    expect(useAppStore.getState().history).toEqual([]);
  });

  it("keeps the entry and explains why when the file can't be deleted", async () => {
    const user = userEvent.setup();
    mocks.trashJobOutput.mockRejectedValueOnce("The file couldn't be moved to the trash: in use");
    openRemove("finished");

    await user.click(screen.getByRole("checkbox", { name: /Also delete the file/ }));
    await user.click(screen.getByRole("button", { name: "Remove and delete file" }));

    expect(screen.getByRole("alert")).toHaveTextContent("in use");
    expect(mocks.removeHistory).not.toHaveBeenCalled();
    expect(useAppStore.getState().history).toEqual([finished]);
    expect(useAppStore.getState().removing?.jobIds).toEqual(["finished"]);
  });

  it("reports a removal that fails without a dialog", async () => {
    mocks.removeHistory.mockRejectedValueOnce("Local data is locked");
    useAppStore.setState({ history: [failed], actionError: undefined });
    useAppStore.getState().requestRemove("failed");

    await vi.waitFor(() =>
      expect(useAppStore.getState().actionError).toBe(
        "Couldn't remove the download. Local data is locked.",
      ),
    );
    expect(useAppStore.getState().history).toEqual([failed]);
  });

  it("follows a dialog the browser closed by itself", () => {
    openRemove("finished");
    fireEvent(screen.getByRole("dialog"), new Event("close"));
    expect(useAppStore.getState().removing).toBeUndefined();
  });

  it("can be cancelled without changing anything", async () => {
    const user = userEvent.setup();
    openRemove("finished");

    await user.click(screen.getByRole("button", { name: "Cancel" }));

    expect(useAppStore.getState().removing).toBeUndefined();
    expect(mocks.removeHistory).not.toHaveBeenCalled();
  });

  it("removes a failed download or a playlist at once, with nothing to delete", () => {
    useAppStore.setState({ history: [failed, playlist] });

    useAppStore.getState().requestRemove("failed");
    useAppStore.getState().requestRemove("playlist");

    expect(useAppStore.getState().removing).toBeUndefined();
    expect(mocks.removeHistory).toHaveBeenCalledWith("failed");
    expect(mocks.removeHistory).toHaveBeenCalledWith("playlist");
  });
});

describe("Removing several downloads", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    useAppStore.setState({
      queue: [running],
      history: [finished, second, failed, playlist],
      removing: undefined,
      picked: ["finished", "second", "failed", "playlist", "running"],
      inspector: null,
    });
  });

  it("asks once, leaves running downloads out, and keeps files by default", async () => {
    const user = userEvent.setup();
    openRemove(["finished", "second", "failed", "playlist", "running"]);

    expect(screen.getByRole("dialog", { name: "Remove 4 downloads" })).toBeVisible();
    expect(screen.getByText(/1 active download stays/)).toBeVisible();
    expect(screen.getByRole("checkbox", { name: /Also delete 2 files/ })).not.toBeChecked();
    expect(screen.getByText(/Playlist files stay in their folders/)).toBeVisible();
    await user.click(screen.getByRole("button", { name: "Remove" }));

    expect(mocks.trashJobOutput).not.toHaveBeenCalled();
    expect(mocks.removeUnstoppedJobs.mock.calls).toEqual([[["finished", "second", "playlist"]]]);
    // A stopped download goes on its own, which cleans up its partial files.
    expect(mocks.removeHistory.mock.calls).toEqual([["failed"]]);
    expect(mocks.removeQueueJob).not.toHaveBeenCalled();
    expect(useAppStore.getState().history).toEqual([]);
    expect(useAppStore.getState().queue).toEqual([running]);
    expect(useAppStore.getState().picked).toEqual(["running"]);
    expect(useAppStore.getState().removing).toBeUndefined();
  });

  it("does bounded work per row when opening and confirming a large selection", async () => {
    // Count ID reads instead of timing the test. A scan per selection grows quadratically.
    const ids = Array.from({ length: 500 }, (_, i) => String(i));
    let reads = 0;
    const entry = (id: string) => ({
      ...finished,
      outputPath: `/downloads/${id}.mp4`,
      get id() {
        reads++;
        return id;
      },
    });
    useAppStore.setState({ queue: ids.map(entry), history: ids.map(entry).reverse(), picked: ids });
    openRemove(ids);
    expect(screen.getByRole("checkbox", { name: /Also delete 500 files/ })).toBeVisible();
    await userEvent.setup().click(screen.getByRole("button", { name: "Remove" }));

    expect(mocks.removeUnstoppedJobs.mock.calls).toEqual([[ids]]);
    expect(useAppStore.getState()).toMatchObject({ queue: [], history: [], picked: [] });
    expect(reads).toBeLessThan(100 * ids.length);
  });

  it("blocks only the failed file group and retries in selection order", async () => {
    const copy = { ...finished, id: "copy" };
    const active = { ...running, id: "second" };
    const ids = ["copy", "failed", "finished", "missing", "second"];
    useAppStore.setState({
      queue: [finished, active, copy],
      history: [finished, second, copy, failed],
      picked: ids,
    });
    mocks.removeQueueJob.mockRejectedValueOnce("Download just started");
    openRemove(ids);
    expect(screen.getByText(/1 active download stays/)).toBeVisible();
    const user = userEvent.setup();
    await user.click(screen.getByRole("checkbox", { name: /Also delete 1 file/ }));
    await user.click(screen.getByRole("button", { name: "Remove and delete 1 file" }));

    expect(screen.getByRole("alert")).toHaveTextContent("2 downloads couldn't be removed");
    expect(mocks.removeQueueJob.mock.calls).toEqual([["copy"]]);
    expect(mocks.removeHistory.mock.calls).toEqual([["failed"]]);
    expect(mocks.trashJobOutput).not.toHaveBeenCalled();
    expect(useAppStore.getState().removing?.jobIds).toEqual(["copy", "finished"]);
    expect(useAppStore.getState().history).toEqual([finished, second, copy]);

    await act(() => useAppStore.getState().removeJobs(["copy", "finished"], true));
    expect(mocks.trashJobOutput.mock.calls).toEqual([["finished"]]);
    expect(mocks.removeHistory.mock.calls).toEqual([["failed"], ["copy"], ["finished"]]);
    expect(useAppStore.getState()).toMatchObject({ queue: [active], history: [second] });
  });

  it("moves only finished single files to the trash", async () => {
    const user = userEvent.setup();
    openRemove(["finished", "second", "failed", "playlist"]);

    await user.click(screen.getByRole("checkbox", { name: /Also delete 2 files/ }));
    await user.click(screen.getByRole("button", { name: "Remove and delete 2 files" }));

    expect(mocks.trashJobOutput.mock.calls.map(([id]) => id).sort()).toEqual([
      "finished",
      "second",
    ]);
    expect(mocks.removeUnstoppedJobs).not.toHaveBeenCalled();
    expect(useAppStore.getState().history).toEqual([]);
  });

  it("removes the rest and keeps the downloads whose files couldn't be moved", async () => {
    const user = userEvent.setup();
    mocks.trashJobOutput.mockImplementation(async (id: string) => {
      if (id === "second") throw "The file couldn't be moved to the trash: in use";
    });
    openRemove(["finished", "second", "failed"]);

    await user.click(screen.getByRole("checkbox", { name: /Also delete 2 files/ }));
    await user.click(screen.getByRole("button", { name: "Remove and delete 2 files" }));

    expect(screen.getByRole("alert")).toHaveTextContent("in use");
    expect(useAppStore.getState().history.map((job) => job.id)).toEqual(["second", "playlist"]);
    expect(useAppStore.getState().removing).toEqual({ jobIds: ["second"], skipped: 0 });
    mocks.trashJobOutput.mockReset();
  });

  it("leaves out a download that starts while the dialog is open, and says so", async () => {
    const user = userEvent.setup();
    const waiting: DownloadJob = { ...finished, id: "waiting", status: "queued", outputPath: undefined };
    useAppStore.setState({ queue: [waiting], history: [finished, second], actionError: undefined });
    openRemove(["waiting", "finished", "second"]);

    act(() => useAppStore.getState().updateJob({ ...waiting, status: "downloading" }));
    expect(screen.getByRole("dialog", { name: "Remove 2 downloads" })).toBeVisible();
    expect(screen.getByText(/1 active download stays/)).toBeVisible();
    await user.click(screen.getByRole("button", { name: "Remove" }));

    expect(mocks.removeQueueJob).not.toHaveBeenCalled();
    expect(useAppStore.getState().queue.map((job) => job.id)).toEqual(["waiting"]);
    expect(useAppStore.getState().history).toEqual([]);
    expect(useAppStore.getState().actionError).toMatch(/has started, so it stays/);
  });

  it("closes with an explanation when everything it asks about has started", async () => {
    const waiting = ["w1", "w2"].map(
      (id): DownloadJob => ({ ...finished, id, status: "queued", outputPath: undefined }),
    );
    useAppStore.setState({ queue: waiting, history: [], actionError: undefined });
    openRemove(["w1", "w2"]);

    await act(async () =>
      waiting.forEach((job) => useAppStore.getState().updateJob({ ...job, status: "downloading" })),
    );
    expect(useAppStore.getState().removing).toBeUndefined();
    expect(useAppStore.getState().actionError).toBe(
      "2 downloads have started, so they stay in the list.",
    );
  });

  it("trashes a file two entries share once, after the other entry is gone", async () => {
    const user = userEvent.setup();
    const copy = { ...finished, id: "copy" };
    useAppStore.setState({ queue: [], history: [finished, copy] });
    openRemove(["finished", "copy"]);

    await user.click(screen.getByRole("checkbox", { name: /Also delete 1 file/ }));
    await user.click(screen.getByRole("button", { name: "Remove and delete 1 file" }));

    expect(mocks.trashJobOutput.mock.calls).toEqual([["copy"]]);
    expect(mocks.removeHistory.mock.calls).toEqual([["finished"], ["copy"]]);
    const [first, last] = mocks.removeHistory.mock.invocationCallOrder;
    const [trashed] = mocks.trashJobOutput.mock.invocationCallOrder;
    expect(first).toBeLessThan(trashed);
    expect(trashed).toBeLessThan(last);
    expect(useAppStore.getState().history).toEqual([]);
  });

  it("keeps a file that an entry staying in the list uses", async () => {
    const user = userEvent.setup();
    const copy = { ...finished, id: "copy" };
    useAppStore.setState({ queue: [], history: [finished, second, copy] });
    openRemove(["finished", "second"]);

    expect(screen.getByText(/1 file stays, because another download/)).toBeVisible();
    await user.click(screen.getByRole("checkbox", { name: /Also delete 1 file/ }));
    await user.click(screen.getByRole("button", { name: "Remove and delete 1 file" }));

    expect(mocks.trashJobOutput.mock.calls).toEqual([["second"]]);
    expect(useAppStore.getState().history).toEqual([copy]);
  });

  it("does nothing when every selected download is still running", () => {
    useAppStore.getState().requestRemove(["running"]);

    expect(useAppStore.getState().removing).toBeUndefined();
    expect(mocks.removeQueueJob).not.toHaveBeenCalled();
  });
});
